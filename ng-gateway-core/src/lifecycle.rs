//! Two-phase startup: establish the owned task first, then optionally await connection readiness.

use std::future::Future;

/// Connection waiting policy; starting an owner is always ordered and fallible.
#[derive(Clone, Copy, Debug)]
pub enum StartPolicy {
    /// Return after the component retains its tasks; connection establishment continues inside them.
    BackgroundConnection,
    /// Also wait for a connected state within the specified readiness budget.
    SyncWaitConnected { timeout_ms: u64 },
}

impl StartPolicy {
    /// Start without detaching a task or hiding admission errors from its lifecycle owner.
    pub async fn start<E, SFut, WFut>(
        self,
        start: impl FnOnce() -> SFut,
        wait: impl FnOnce(u64) -> WFut,
    ) -> Result<(), E>
    where
        SFut: Future<Output = Result<(), E>>,
        WFut: Future<Output = Result<(), E>>,
    {
        start().await?;
        match self {
            Self::BackgroundConnection => Ok(()),
            Self::SyncWaitConnected { timeout_ms } => wait(timeout_ms).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[tokio::test]
    async fn background_connection_propagates_start_failure_without_a_detached_waiter() {
        let waited = Cell::new(false);
        let result = StartPolicy::BackgroundConnection
            .start(
                || async { Err::<(), _>("cannot own worker") },
                |_| async {
                    waited.set(true);
                    Ok(())
                },
            )
            .await;
        assert_eq!(result, Err("cannot own worker"));
        assert!(!waited.get());
    }
}
