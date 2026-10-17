//! Application shutdown ordering preserves the database until control owners have stopped.

use ng_gateway_error::{NGError, NGResult};
use std::{future::Future, time::Duration};
use tokio::time::{timeout_at, Instant};

/// The app mutex retains stage evidence and the first absolute deadline across caller cancellation.
#[derive(Default)]
pub(crate) struct ShutdownProgress {
    deadline: Option<Instant>,
    web: Option<Result<(), String>>,
    gateway: Option<Result<(), String>>,
    database: Option<Result<(), String>>,
    result: Option<Result<(), String>>,
}

impl ShutdownProgress {
    /// Stop ingress, then field/control owners, and finally their durable journal.
    pub(crate) async fn drain(
        &mut self,
        budget: Duration,
        web: impl Future<Output = NGResult<()>>,
        gateway: impl Future<Output = NGResult<()>>,
        database: impl Future<Output = NGResult<()>>,
    ) -> NGResult<()> {
        if let Some(result) = &self.result {
            return result.clone().map_err(NGError::ShutdownError);
        }
        let deadline = *self.deadline.get_or_insert_with(|| Instant::now() + budget);
        if self.web.is_none() {
            self.web = Some(settle("web", deadline, web).await);
        }
        if self.gateway.is_none() {
            self.gateway = Some(settle("gateway", deadline, gateway).await);
        }
        if matches!(self.gateway, Some(Ok(()))) && self.database.is_none() {
            self.database = Some(settle("database", deadline, database).await);
        }
        let failures = [&self.web, &self.gateway, &self.database]
            .into_iter()
            .filter_map(|result| result.as_ref().and_then(|result| result.as_ref().err()))
            .cloned()
            .collect::<Vec<_>>();
        let result = if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; "))
        };
        self.result = Some(result.clone());
        result.map_err(NGError::ShutdownError)
    }
}

async fn settle(
    component: &str,
    deadline: Instant,
    future: impl Future<Output = NGResult<()>>,
) -> Result<(), String> {
    match timeout_at(deadline, future).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(format!("{component} shutdown failed: {error}")),
        Err(_) => Err(format!(
            "{component} shutdown deadline exceeded; resource owner retained"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, future::pending};

    #[tokio::test]
    async fn journal_closes_only_after_ingress_and_control_shutdown() -> NGResult<()> {
        let order = RefCell::new(Vec::new());
        let mut progress = ShutdownProgress::default();
        progress
            .drain(
                Duration::from_secs(1),
                async {
                    order.borrow_mut().push("web");
                    Ok(())
                },
                async {
                    order.borrow_mut().push("gateway");
                    Ok(())
                },
                async {
                    order.borrow_mut().push("database");
                    Ok(())
                },
            )
            .await?;
        assert_eq!(*order.borrow(), ["web", "gateway", "database"]);
        Ok(())
    }

    #[tokio::test]
    async fn failed_control_cleanup_keeps_journal_open_and_never_reports_success() {
        let closed = RefCell::new(false);
        let mut progress = ShutdownProgress::default();
        let first = progress
            .drain(
                Duration::from_secs(1),
                async { Ok(()) },
                async {
                    Err(NGError::ShutdownError(
                        "native write still owns its transport".into(),
                    ))
                },
                async {
                    *closed.borrow_mut() = true;
                    Ok(())
                },
            )
            .await;
        let second = progress
            .drain(
                Duration::from_secs(1),
                async { Ok(()) },
                async { Ok(()) },
                async {
                    *closed.borrow_mut() = true;
                    Ok(())
                },
            )
            .await;
        assert!(
            matches!(&first, Err(NGError::ShutdownError(reason)) if reason.contains("native write"))
        );
        assert_eq!(
            first.err().map(|e| e.to_string()),
            second.err().map(|e| e.to_string())
        );
        assert!(!*closed.borrow());
    }

    #[tokio::test]
    async fn cancelled_shutdown_does_not_renew_its_deadline_or_close_the_journal_early() {
        let closed = RefCell::new(false);
        let mut progress = ShutdownProgress::default();
        assert!(tokio::time::timeout(
            Duration::from_millis(10),
            progress.drain(
                Duration::from_millis(20),
                async { Ok(()) },
                pending(),
                async {
                    *closed.borrow_mut() = true;
                    Ok(())
                },
            )
        )
        .await
        .is_err());
        let original_deadline = progress.deadline;
        let result = progress
            .drain(
                Duration::from_secs(100),
                async { Ok(()) },
                pending(),
                async {
                    *closed.borrow_mut() = true;
                    Ok(())
                },
            )
            .await;
        assert_eq!(progress.deadline, original_deadline);
        assert!(
            matches!(result, Err(NGError::ShutdownError(reason)) if reason.contains("deadline"))
        );
        assert!(!*closed.borrow());
    }
}
