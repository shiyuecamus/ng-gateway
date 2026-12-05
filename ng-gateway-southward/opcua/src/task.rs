//! Attempt-owned native tasks whose joins survive shutdown future cancellation.

use ng_gateway_sdk::error::{DriverError, DriverResult};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// One task remains owned until its terminal result is observed. A terminal join
/// failure is remembered and can never become a successful no-op on retry.
pub(crate) struct OwnedTask {
    join: Option<JoinHandle<()>>,
    cancel: CancellationToken,
    label: &'static str,
    failure: Option<String>,
}
impl OwnedTask {
    pub(crate) fn new(
        join: JoinHandle<()>,
        cancel: CancellationToken,
        label: &'static str,
    ) -> Self {
        Self {
            join: Some(join),
            cancel,
            label,
            failure: None,
        }
    }
    pub(crate) async fn shutdown(&mut self) -> DriverResult<()> {
        self.cancel.cancel();
        if let Some(reason) = &self.failure {
            return Err(DriverError::ShutdownIncomplete {
                reason: reason.clone(),
            });
        }
        if let Some(join) = self.join.as_mut() {
            let result = join.await;
            // Taking ownership only after Ready keeps a cancelled waiter resumable.
            self.join = None;
            if let Err(error) = result {
                let reason = format!("{} did not finish cleanly: {error}", self.label);
                self.failure = Some(reason.clone());
                return Err(DriverError::ShutdownIncomplete { reason });
            }
        }
        Ok(())
    }
}

impl Drop for OwnedTask {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(join) = self.join.as_ref() {
            // Abort requests actual future retirement. Only explicit shutdown can claim a join.
            join.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::{sync::oneshot, time};
    #[tokio::test]
    async fn cancelled_shutdown_waiter_keeps_the_original_join() -> DriverResult<()> {
        let (release, blocked) = oneshot::channel();
        let join = tokio::spawn(async move {
            let _ = blocked.await;
        });
        let mut owner = OwnedTask::new(join, CancellationToken::new(), "test native task");
        assert!(time::timeout(Duration::from_millis(1), owner.shutdown())
            .await
            .is_err());
        assert!(owner.join.is_some());
        release
            .send(())
            .map_err(|_| DriverError::ExecutionError("join lost its task".into()))?;
        owner.shutdown().await?;
        owner.shutdown().await?;
        assert!(owner.join.is_none());
        Ok(())
    }
    #[tokio::test]
    async fn failed_join_remains_failed_on_repeated_shutdown() {
        let join = tokio::spawn(async {
            panic!("injected native owner failure");
        });
        let mut owner = OwnedTask::new(join, CancellationToken::new(), "failed fixture");
        for _ in 0..2 {
            assert!(
                matches!(owner.shutdown().await, Err(DriverError::ShutdownIncomplete { reason }) if reason.contains("failed fixture"))
            );
        }
        assert!(owner.join.is_none());
        assert!(owner.failure.is_some());
    }
}

#[cfg(test)]
mod abandonment_tests {
    use super::*;
    use oneshot::Sender;
    use std::{future, time::Duration};
    use tokio::{sync::oneshot, time};
    struct Retired(Option<Sender<()>>);
    impl Drop for Retired {
        fn drop(&mut self) {
            if let Some(done) = self.0.take() {
                let _ = done.send(());
            }
        }
    }
    #[tokio::test]
    async fn abandoned_owner_cancels_and_aborts_the_actual_pending_or_unpolled_task(
    ) -> DriverResult<()> {
        for start in [false, true] {
            let (stopped, observed) = oneshot::channel();
            let (started, ready) = oneshot::channel();
            let retired = Retired(Some(stopped));
            let join = tokio::spawn(async move {
                let _retired = retired;
                let _ = started.send(());
                future::pending::<()>().await;
            });
            let cancel = CancellationToken::new();
            let owner = OwnedTask::new(join, cancel.clone(), "abandoned actual native fixture");
            if start {
                ready
                    .await
                    .map_err(|_| DriverError::ExecutionError("fixture never started".into()))?;
            }
            drop(owner);
            assert!(cancel.is_cancelled());
            time::timeout(Duration::from_secs(1), observed)
                .await
                .map_err(|_| DriverError::ShutdownIncomplete {
                    reason: "abandoned native task still runs".into(),
                })?
                .map_err(|_| DriverError::ShutdownIncomplete {
                    reason: "actual retirement observer disappeared".into(),
                })?;
        }
        Ok(())
    }
}
