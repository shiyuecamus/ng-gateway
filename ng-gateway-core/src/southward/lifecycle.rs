//! Southward lifecycle management.
//!
//! This module contains channel lifecycle operations for `NGSouthwardManager`:
//! - start/stop/restart channels
//! - wait for connection final state
//! - shutdown the southward runtime
//!
//! # Concurrency & safety
//! - Never hold a `DashMap` guard across `.await`.
//! - Prefer snapshotting owned driver handles before awaiting.

use super::{super::lifecycle::StartPolicy, NGSouthwardManager};
use crate::southward::native_driver::RuntimeDriver;
use chrono::Utc;
use ng_gateway_domain::error::{
    lifecycle::{ShutdownComponent, ShutdownStageFailure},
    NGError, NGResult,
};
use ng_gateway_sdk::supervision::state::Phase;
use std::{sync::Arc, time::Duration};
use tokio::time::{timeout, timeout_at, Instant};

impl NGSouthwardManager {
    /// Wait until a driver's connection reaches Connected or Failed, with timeout.
    ///
    /// This is a thin wrapper used by lifecycle helpers to provide a unified "start + wait" semantic.
    async fn wait_for_final(&self, driver: &RuntimeDriver, timeout_ms: u64) -> NGResult<()> {
        let mut rx = driver.subscribe_connection_state();

        match timeout(Duration::from_millis(timeout_ms), async move {
            rx.wait_for(|state| matches!(state.phase, Phase::Connected | Phase::Failed))
                .await
                .map(|r| r.clone())
        })
        .await
        {
            Ok(Ok(state)) => {
                if state.phase == Phase::Connected {
                    return Ok(());
                }
                if state.phase == Phase::Failed {
                    let reason = state
                        .last_failure
                        .as_ref()
                        .map(|r| r.summary.as_ref())
                        .unwrap_or("unknown failure");
                    return Err(NGError::DriverError(format!(
                        "Driver connection failed: {reason}"
                    )));
                }
                Err(NGError::DriverError("Invalid connection phase".to_string()))
            }
            Ok(Err(_)) => Err(NGError::DriverError(
                "Driver connection state channel closed".to_string(),
            )),
            Err(_) => Err(NGError::DriverError(format!(
                "Driver connection timeout after {} ms",
                timeout_ms
            ))),
        }
    }

    /// Start a channel by id using its current runtime context.
    pub async fn start_channel(&self, channel_id: i32, policy: StartPolicy) -> NGResult<()> {
        // Snapshot the driver handle first; NEVER hold DashMap guards across `.await`.
        let driver = self
            .runtime
            .index
            .channels
            .get(&channel_id)
            .map(|c| c.driver.clone());
        let Some(driver) = driver else {
            return Ok(());
        };

        // Bridge driver lifecycle into the generic start helper.
        let driver_for_start = driver.clone();
        let start_fn = move || async move {
            driver_for_start
                .start()
                .await
                .map_err(|e| NGError::DriverError(e.to_string()))
        };

        let this = self;
        let driver_for_wait = driver.clone();
        let wait_fn = move |timeout_ms: u64| async move {
            this.wait_for_final(&driver_for_wait, timeout_ms).await
        };

        policy.start(start_fn, wait_fn).await?;

        // Update bookkeeping (last_activity) after start operation.
        if let Some(mut entry) = self.runtime.index.channels.get_mut(&channel_id) {
            entry.touch_activity(Utc::now());
        }

        Ok(())
    }

    /// Stop snapshot maintenance and all installed or quarantined drivers.
    /// Retain the fenced runtime owner and diagnostics if retirement fails.
    /// Every wait uses the caller's original deadline, independent of connection establishment.
    pub async fn shutdown(&self, deadline: Instant) -> NGResult<()> {
        self.quiesce(deadline).await?;
        self.release_quiescent_channels()
    }

    /// Keep final snapshots and channel metadata readable until the forwarder seals its prefix.
    pub(crate) fn release_quiescent_channels(&self) -> NGResult<()> {
        self.remove_revoked_channels(&self.get_channel_ids())
    }

    /// Close and join every producer without releasing the last published snapshots.
    pub(crate) async fn quiesce(&self, deadline: Instant) -> NGResult<()> {
        self.runtime.snapshot_gc.request_stop(deadline);
        let mut failures = Vec::new();
        let channel_ids = self.get_channel_ids();
        // Close every source before awaiting any individual resource cleanup.
        for channel_id in &channel_ids {
            if let Err(error) = self.revoke_channel_ingress(*channel_id) {
                failures.push(format!("channel {channel_id}: {error}"));
            }
        }
        let channels = async {
            if let Err(error) = self.stop_quarantined_candidates(deadline).await {
                failures.push(error.to_string());
            }
            for channel_id in channel_ids {
                let result = async {
                    timeout_at(deadline, self.stop_revoked_channel(channel_id))
                        .await
                        .map_err(|_| {
                            NGError::ShutdownError(format!(
                                "Channel {channel_id} did not retire before the original process shutdown deadline"
                            ))
                        })??;
                    Ok::<(), NGError>(())
                }
                .await;
                if let Err(error) = result {
                    failures.push(format!("channel {channel_id}: {error}"));
                }
            }
            if failures.is_empty() {
                Ok(())
            } else {
                Err(NGError::ShutdownError(format!(
                    "Quarantined southward instances remain: {}",
                    failures.join("; ")
                )))
            }
        };
        let (channels, maintenance) =
            tokio::join!(channels, self.runtime.snapshot_gc.join(deadline));
        match (channels, maintenance) {
            (channels, Ok(())) => channels,
            (Ok(()), maintenance) => maintenance,
            (Err(cause), Err(retirement)) => Err(NGError::StdError(Box::new(
                ShutdownStageFailure::Retirement {
                    primary: Arc::new(ShutdownStageFailure::Failed {
                        component: ShutdownComponent::GatewaySouthward,
                        cause,
                    }),
                    retirement,
                },
            ))),
        }
    }
}
