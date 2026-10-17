//! Southward lifecycle management.
//!
//! This module contains channel lifecycle operations for `NGSouthwardManager`:
//! - start/stop/restart channels
//! - wait for connection final state
//! - shutdown the southward runtime
//!
//! # Concurrency & safety
//! - Never hold a `DashMap` guard across `.await`.
//! - Prefer snapshotting `Arc` handles (driver, labels) before awaiting.

use super::{super::lifecycle::StartPolicy, NGSouthwardManager};
use chrono::Utc;
use ng_gateway_error::{NGError, NGResult};
use ng_gateway_sdk::{southward::Driver, supervision::state::Phase};
use std::{sync::Arc, time::Duration};
use tokio::time::timeout;

impl NGSouthwardManager {
    /// Wait until a driver's connection reaches Connected or Failed, with timeout.
    ///
    /// This is a thin wrapper used by lifecycle helpers to provide a unified "start + wait" semantic.
    pub async fn wait_for_final(&self, driver: &Arc<dyn Driver>, timeout_ms: u64) -> NGResult<()> {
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
            .map(|c| Arc::clone(&c.driver));
        let Some(driver) = driver else {
            return Ok(());
        };

        // Bridge driver lifecycle into the generic start helper.
        let driver_for_start = Arc::clone(&driver);
        let start_fn = move || async move {
            driver_for_start
                .start()
                .await
                .map_err(|e| NGError::DriverError(e.to_string()))
        };

        let this = self;
        let driver_for_wait = Arc::clone(&driver);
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

    /// Stop all installed and quarantined drivers. A failed stop retains its
    /// fenced runtime owner and diagnostics; no failure can authorize replacement.
    pub async fn shutdown(&self) -> NGResult<()> {
        self.runtime.snapshot_gc.shutdown.cancel();
        let mut failures = Vec::new();
        let channel_ids = self.get_channel_ids();
        // Close every source before awaiting any individual resource cleanup.
        for channel_id in &channel_ids {
            if let Err(error) = self.revoke_channel_ingress(*channel_id) {
                failures.push(format!("channel {channel_id}: {error}"));
            }
        }
        if let Err(error) = self.stop_quarantined_candidates().await {
            failures.push(error.to_string());
        }
        for channel_id in channel_ids {
            let result = async {
                let timeout_ms = self
                    .runtime
                    .index
                    .channels
                    .get(&channel_id)
                    .map(|channel| channel.config.connection_policy().connect_timeout_ms.max(1))
                    .ok_or_else(|| {
                        NGError::InvalidStateError(format!(
                            "Channel {channel_id} disappeared during shutdown"
                        ))
                    })?;
                timeout(
                    Duration::from_millis(timeout_ms),
                    self.stop_revoked_channel(channel_id),
                )
                .await
                .map_err(|_| {
                    NGError::ShutdownError(format!(
                        "Channel {channel_id} shutdown timed out after {timeout_ms} ms"
                    ))
                })??;
                self.remove_revoked_channels(&[channel_id])
            }
            .await;
            if let Err(error) = result {
                failures.push(format!("channel {channel_id}: {error}"));
            }
        }
        self.refresh_manager_snapshot_from_index().await;
        if failures.is_empty() {
            Ok(())
        } else {
            Err(NGError::ShutdownError(format!(
                "Quarantined southward instances remain: {}",
                failures.join("; ")
            )))
        }
    }
}
