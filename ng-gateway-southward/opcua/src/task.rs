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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    #[tokio::test]
    async fn cancelled_shutdown_waiter_keeps_the_original_join() -> DriverResult<()> {
        let (release, blocked) = tokio::sync::oneshot::channel();
        let join = tokio::spawn(async move {
            let _ = blocked.await;
        });
        let mut owner = OwnedTask::new(join, CancellationToken::new(), "test native task");
        assert!(
            tokio::time::timeout(Duration::from_millis(1), owner.shutdown())
                .await
                .is_err()
        );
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
