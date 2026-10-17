//! Session-owned Unix capture and source group, with no detached reader or frame queue.

use super::{
    capture::{Owner, Stop},
    group::Sources,
};
use crate::config::config_error;
use ng_gateway_sdk::error::{DriverError, DriverResult};
use ng_proto_iec61850::goose::source::Status;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// The source state and its host memory leases end before the physical capture lease.
pub struct Runtime {
    sources: Option<Sources>,
    capture: Option<Owner>,
    health_interval: Duration,
    /// Initialization, live delivery and retirement have one concrete owner state.
    phase: Phase,
    /// A dropped stop waiter cannot renew its original absolute deadline.
    stop_deadline: Option<Instant>,
    /// Unconfirmed physical close remains sticky through subsequent stop calls.
    shutdown_failure: Option<String>,
}

/// A dropped initialization waiter retains the first absolute budget and all native owners.
#[derive(Clone, Copy)]
enum Phase {
    /// No initialization attempt has acquired a complete source-group baseline.
    Created,
    /// A later waiter may shorten this deadline, but can never renew it.
    Initializing {
        /// Original monotonic initialization deadline.
        deadline: Instant,
        /// First admitted wait allowance, retained for the typed timeout outcome.
        timeout: Duration,
    },
    /// Every required source has an actual live, host-receipted baseline.
    Active,
    /// No packet may restore Current in this physical capture generation.
    Retiring,
}

impl Runtime {
    /// Bind one already admitted source group to its unique retained capture owner.
    pub fn new(sources: Sources, capture: Owner, health_interval: Duration) -> DriverResult<Self> {
        if health_interval < Duration::from_millis(1) || health_interval > Duration::from_secs(30) {
            return Err(config_error(
                "GOOSE capture health interval must be within 1ms..=30s",
            ));
        }
        Ok(Self {
            sources: Some(sources),
            capture: Some(capture),
            health_interval,
            phase: Phase::Created,
            stop_deadline: None,
            shutdown_failure: None,
        })
    }

    /// Inspect this exact retained group; it stays owned if a run waiter is dropped.
    pub fn sources(&self) -> Option<&Sources> {
        self.sources.as_ref()
    }

    /// Admit initialization only after every complete source is live through genuine
    /// ingress receipts. The same retained read engine continues in `run`; no capture
    /// is reopened, and a dropped waiter cannot create another initialization budget.
    pub async fn initialize(
        &mut self,
        cancel: &CancellationToken,
        requested_deadline: Instant,
    ) -> DriverResult<()> {
        let (deadline, timeout) = match self.phase {
            Phase::Created => (
                requested_deadline,
                requested_deadline.saturating_duration_since(Instant::now()),
            ),
            Phase::Initializing { deadline, timeout } => {
                (deadline.min(requested_deadline), timeout)
            }
            Phase::Active => return Err(config_error("GOOSE capture is already initialized")),
            Phase::Retiring => {
                return Err(config_error(
                    "GOOSE capture cannot initialize after retirement",
                ))
            }
        };
        self.phase = Phase::Initializing { deadline, timeout };
        match self.drive(cancel, Some((deadline, timeout))).await {
            Ok(()) => {
                self.phase = Phase::Active;
                Ok(())
            }
            Err(error) => self.retire(Err(error)),
        }
    }

    /// Run to cancellation or physical/host retirement, scheduling TAL during saturated input.
    pub async fn run(&mut self, cancel: &CancellationToken) -> DriverResult<()> {
        if !matches!(self.phase, Phase::Active) {
            return Err(config_error(
                "GOOSE capture requires complete initialization before running",
            ));
        }
        let result = self.drive(cancel, None).await;
        self.retire(result)
    }

    /// Every failed initialization or completed run first fences and withdraws Current.
    fn retire(&mut self, result: DriverResult<()>) -> DriverResult<()> {
        self.phase = Phase::Retiring;
        let withdrawal = self
            .sources
            .as_mut()
            .ok_or_else(|| config_error("GOOSE sources already closed"))?
            .retire_generation(chrono::Utc::now());
        match (result, withdrawal) {
            (result, Ok(())) => result,
            (Ok(()), Err(freshness)) => Err(DriverError::ShutdownIncomplete {
                reason: format!(
                    "GOOSE cancellation did not confirm source withdrawal: {freshness}"
                ),
            }),
            (Err(cause), Err(freshness)) => Err(DriverError::ShutdownIncomplete {
                reason: format!(
                    "GOOSE capture failed: {cause}; source withdrawal remains pending: {freshness}"
                ),
            }),
        }
    }

    async fn drive(
        &mut self,
        cancel: &CancellationToken,
        initialization: Option<(Instant, Duration)>,
    ) -> DriverResult<()> {
        let sources = self
            .sources
            .as_mut()
            .ok_or_else(|| config_error("GOOSE sources already closed"))?;
        let capture = self
            .capture
            .as_mut()
            .ok_or_else(|| config_error("GOOSE capture already closed"))?;
        let mut next_health = Instant::now();
        loop {
            if cancel.is_cancelled() {
                return if initialization.is_some() {
                    Err(DriverError::ServiceUnavailable)
                } else {
                    Ok(())
                };
            }
            let now = Instant::now();
            if let Some((deadline, timeout)) = initialization {
                if now >= deadline {
                    return Err(DriverError::Timeout(timeout));
                }
            }
            if now >= next_health {
                sources.check_generation()?;
                capture.check_interface()?;
                next_health = now
                    .checked_add(self.health_interval)
                    .ok_or_else(|| config_error("GOOSE capture health deadline overflow"))?;
            }
            sources.advance_due(now, chrono::Utc::now())?;
            if let Some((initialization_deadline, timeout)) = initialization {
                sources.check_generation()?;
                capture.check_interface()?;
                let completed_at = Instant::now();
                if completed_at >= initialization_deadline {
                    return Err(DriverError::Timeout(timeout));
                }
                sources.advance_due(completed_at, chrono::Utc::now())?;
                if sources.inspect().all(|source| {
                    source.status == Status::Active
                        && source.source_epoch > 0
                        && !source.freshness_pending
                }) {
                    // Readiness follows physical/generation checks and a final
                    // due-expiry pass; counter progress alone cannot grant it.
                    return Ok(());
                }
            }
            let mut deadline = sources
                .next_deadline()
                .map_or(next_health, |deadline| deadline.min(next_health));
            if let Some((initialization_deadline, _)) = initialization {
                deadline = deadline.min(initialization_deadline);
            }
            let batch = capture
                .read_batch(cancel, deadline.into(), |frame| {
                    sources.receive(frame.bytes, frame.wire_len as usize, frame.reception)
                })
                .await?;
            if batch.stop == Stop::Cancelled {
                return if initialization.is_some() {
                    Err(DriverError::ServiceUnavailable)
                } else {
                    Ok(())
                };
            }
        }
    }

    /// Fence and withdraw Current before releasing the complete source owners and
    /// physical interface. A timeout/cancelled waiter leaves all unresolved owners
    /// retained in this object; a later waiter uses the same absolute stop deadline.
    pub async fn shutdown(&mut self, deadline: Instant) -> DriverResult<()> {
        self.phase = Phase::Retiring;
        let original = self.stop_deadline.get_or_insert(deadline);
        *original = (*original).min(deadline);
        let deadline = *original;
        loop {
            if let Some(reason) = &self.shutdown_failure {
                return Err(DriverError::ShutdownIncomplete {
                    reason: reason.clone(),
                });
            }
            let Some(sources) = self.sources.as_mut() else {
                return Ok(());
            };
            if Instant::now() >= deadline {
                return Err(DriverError::ShutdownIncomplete {
                    reason: "GOOSE absolute shutdown deadline elapsed with retained source/capture owners".into(),
                });
            }
            if let Err(cause) = sources.retire_generation(chrono::Utc::now()) {
                let delay = sources.retirement_retry_interval();
                if Instant::now() >= deadline {
                    return Err(DriverError::ShutdownIncomplete {
                        reason: format!(
                            "GOOSE host retirement unconfirmed at the original deadline: {cause}"
                        ),
                    });
                }
                let wake = Instant::now()
                    .checked_add(delay)
                    .ok_or_else(|| config_error("GOOSE retirement retry deadline overflow"))?;
                tokio::time::sleep_until(wake.min(deadline).into()).await;
                continue;
            }
            if let Some(capture) = self.capture.take() {
                if let Err(cause) = capture.close() {
                    let reason =
                        format!("GOOSE physical close did not confirm completion: {cause}");
                    self.shutdown_failure = Some(reason.clone());
                    return Err(DriverError::ShutdownIncomplete { reason });
                }
            }
            self.sources.take();
            if Instant::now() >= deadline {
                let reason =
                    "GOOSE cleanup completed after its original absolute deadline".to_owned();
                self.shutdown_failure = Some(reason.clone());
                return Err(DriverError::ShutdownIncomplete { reason });
            }
            return Ok(());
        }
    }
}
