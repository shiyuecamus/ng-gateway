//! Admitted status and producer retirement for the one attempt-owned native loop.

use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{error::DriverError, supervision::protocol::RunOutcome};
use opcua_types::{
    admission::{shared::SharedDecoded, DecodeScope},
    EncodingResult, StatusCode,
};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum LoopEvent {
    Initializing,
    Active,
    Failed,
}

pub(super) struct LoopStatus {
    event: AtomicU8,
    closed: AtomicBool,
    /// Original native failure is stored before its terminal event is published.
    failure_status: AtomicU32,
    changed: Notify,
}

impl LoopStatus {
    pub(super) fn new(budget: &ByteBudget) -> EncodingResult<SharedDecoded<Self>> {
        SharedDecoded::build(DecodeScope::new(budget), |_| {
            Ok(Self {
                event: AtomicU8::new(LoopEvent::Initializing as u8),
                closed: AtomicBool::new(false),
                failure_status: AtomicU32::new(StatusCode::Good.bits()),
                changed: Notify::new(),
            })
        })
    }

    fn current(&self) -> LoopEvent {
        match self.event.load(Ordering::Acquire) {
            0 => LoopEvent::Initializing,
            1 => LoopEvent::Active,
            _ => LoopEvent::Failed,
        }
    }

    pub(super) fn publish_active(&self) {
        // One task owns publication and closes it when that same producer retires.
        if !self.closed.load(Ordering::Acquire) && self.current() != LoopEvent::Failed {
            self.event.store(LoopEvent::Active as u8, Ordering::Release);
            self.changed.notify_waiters();
        }
    }

    /// Retain the producer's first native cause; every failure uses SDK retry classification.
    pub(super) fn fail(&self, status: StatusCode) {
        if self.closed.load(Ordering::Acquire) || self.current() == LoopEvent::Failed {
            return;
        }
        self.failure_status.store(status.bits(), Ordering::Release);
        self.event.store(LoopEvent::Failed as u8, Ordering::Release);
        self.changed.notify_waiters();
    }

    /// Preserve the original typed cause through native loop retirement and host supervision.
    fn check_failure(&self) -> Result<(), DriverError> {
        if self.current() == LoopEvent::Failed {
            let code = StatusCode::from(self.failure_status.load(Ordering::Acquire));
            return Err(DriverError::SessionError(format!(
                "OPC UA native loop failed: {code} ({:#010x})",
                code.bits(),
            )));
        }
        Ok(())
    }

    pub(super) async fn wait_first_active(
        &self,
        cancel: &CancellationToken,
    ) -> Result<(), DriverError> {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if cancel.is_cancelled() {
                return Err(DriverError::ServiceUnavailable);
            }
            self.check_failure()?;
            if self.closed.load(Ordering::Acquire) {
                self.check_failure()?;
                return Err(DriverError::SessionError(
                    "OPC UA event loop retired before initialization completed".into(),
                ));
            }
            match self.current() {
                LoopEvent::Active => return Ok(()),
                LoopEvent::Failed => self.check_failure()?,
                LoopEvent::Initializing => {}
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(DriverError::ServiceUnavailable),
                _ = notified => {}
            }
        }
    }

    /// A recorded failure wins over producer closure regardless of waiter scheduling.
    pub(super) async fn wait_end(
        &self,
        cancel: &CancellationToken,
    ) -> Result<RunOutcome, DriverError> {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if cancel.is_cancelled() {
                return Ok(RunOutcome::Disconnected);
            }
            self.check_failure()?;
            if self.closed.load(Ordering::Acquire) {
                // Acquire of the producer's final close also orders every earlier
                // cause store. A close cannot turn its failure into Disconnected.
                self.check_failure()?;
                return Ok(RunOutcome::Disconnected);
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(RunOutcome::Disconnected),
                _ = notified => {}
            }
        }
    }
}

/// Its actual task capture closes the status even if the task never gets its first poll.
pub(super) struct LoopPublisher {
    pub(super) status: SharedDecoded<LoopStatus>,
}
impl Drop for LoopPublisher {
    fn drop(&mut self) {
        self.status.closed.store(true, Ordering::Release);
        self.status.changed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;
    use std::future;

    /// Keep-alive activity and producer destruction cannot revive a failed baseline.
    #[tokio::test]
    async fn native_failure_preserves_its_first_cause_and_cannot_become_active(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let status = LoopStatus::new(&budget)?;
        let publisher = LoopPublisher {
            status: status.clone(),
        };
        status.publish_active();
        status.fail(StatusCode::BadUnexpectedError);
        status.publish_active();
        status.fail(StatusCode::BadDecodingError);
        assert_eq!(status.current(), LoopEvent::Failed);
        assert!(
            matches!(status.check_failure(), Err(DriverError::SessionError(reason))
            if reason.contains("BadUnexpectedError"))
        );
        assert!(status
            .wait_first_active(&CancellationToken::new())
            .await
            .is_err());
        drop(publisher);
        assert!(
            matches!(status.check_failure(), Err(DriverError::SessionError(reason))
            if reason.contains("BadUnexpectedError"))
        );
        assert!(matches!(
            status.wait_first_active(&CancellationToken::new()).await,
            Err(DriverError::SessionError(reason)) if reason.contains("BadUnexpectedError")
        ));
        drop(status);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[tokio::test]
    async fn last_observer_preserves_status_in_the_original_payload_domain() -> EncodingResult<()> {
        let budget = ByteBudget::try_new(65536).expect("test budget admission");
        let baseline = budget.used_bytes();
        let full = budget
            .reserve(budget.limit() - baseline)
            .expect("fixture fills the original payload credit");
        let status = LoopStatus::new(&budget)?;
        let publisher = LoopPublisher {
            status: status.clone(),
        };
        assert!(status.is_admitted_by(&budget));
        assert!(SharedDecoded::ptr_eq(&status, &publisher.status));
        let cancel = CancellationToken::new();
        assert!(status.wait_end(&cancel).now_or_never().is_none());
        status.publish_active();
        status
            .wait_first_active(&CancellationToken::new())
            .await
            .expect("active live original producer");
        drop(publisher);
        assert!(matches!(
            status.wait_end(&cancel).await,
            Ok(RunOutcome::Disconnected)
        ));
        assert!(status
            .wait_first_active(&CancellationToken::new())
            .await
            .is_err());
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(full);
        assert_eq!(budget.used_bytes(), baseline);
        drop(status);
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }

    /// Exercise both native failure sources, waiter orderings and producer retirement orderings.
    #[tokio::test]
    async fn native_cause_survives_every_waiter_and_close_order() -> EncodingResult<()> {
        for code in [
            StatusCode::BadSecureChannelTokenUnknown,
            StatusCode::BadUnexpectedError,
        ] {
            for waiter_first in [false, true] {
                for close_first in [false, true] {
                    let budget = {
                        let root = ByteBudget::control_bytes().expect("test root layout");
                        ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                            .expect("test budget admission")
                    };
                    let status = LoopStatus::new(&budget)?;
                    let publisher = LoopPublisher {
                        status: status.clone(),
                    };
                    status.publish_active();
                    let cancel = CancellationToken::new();
                    let end = status.wait_end(&cancel);
                    tokio::pin!(end);
                    if waiter_first {
                        assert!(end.as_mut().now_or_never().is_none());
                    }
                    status.fail(code);
                    let mut publisher = Some(publisher);
                    if close_first {
                        drop(publisher.take());
                    }
                    assert!(matches!(end.await, Err(DriverError::SessionError(reason))
                        if reason.contains(&code.to_string()) && reason.contains(&format!("{:#010x}", code.bits()))));
                    drop(publisher);
                    assert!(matches!(status.wait_first_active(&cancel).await,
                        Err(DriverError::SessionError(reason)) if reason.contains(&code.to_string())));
                }
            }
        }
        Ok(())
    }

    /// Operator cancellation ends a live native owner without synthesizing an error.
    #[tokio::test]
    async fn cancellation_wakes_a_registered_terminal_waiter() -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let status = LoopStatus::new(&budget)?;
        let publisher = LoopPublisher {
            status: status.clone(),
        };
        status.publish_active();
        let cancel = CancellationToken::new();
        let end = status.wait_end(&cancel);
        tokio::pin!(end);
        assert!(end.as_mut().now_or_never().is_none());
        cancel.cancel();
        assert!(matches!(end.await, Ok(RunOutcome::Disconnected)));
        assert!(status.check_failure().is_ok());
        drop(publisher);
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_or_never_polled_producer_cannot_leave_initialization_waiting(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let status = LoopStatus::new(&budget)?;
        let publisher = LoopPublisher {
            status: status.clone(),
        };
        let task = async move {
            let _publisher = publisher;
            future::pending::<()>().await
        };
        drop(task);
        assert!(status
            .wait_first_active(&CancellationToken::new())
            .await
            .is_err());
        drop(status);
        let status = LoopStatus::new(&budget)?;
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(matches!(
            status.wait_first_active(&cancel).await,
            Err(DriverError::ServiceUnavailable)
        ));
        drop(status);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
