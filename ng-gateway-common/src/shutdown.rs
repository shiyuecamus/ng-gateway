//! Retire both database users before closing their durable journal.

use ng_gateway_error::{
    lifecycle::{
        ApplicationShutdownFailure, ShutdownComponent, ShutdownFailure, ShutdownStageFailure,
    },
    NGError, NGResult,
};
use ng_gateway_models::lifecycle::{DatabaseUse, RetirementReport};
use ng_gateway_runtime::admission::ByteBudget;
use std::future::Future;
use tokio::time::{timeout_at, Instant};

/// The app mutex retains stage evidence and the first deadline across cancellation.
pub(crate) struct ShutdownProgress {
    deadline: Option<Instant>,
    web: Option<Result<(), ShutdownStageFailure>>,
    web_database_users_retired: bool,
    gateway: Option<Result<(), ShutdownStageFailure>>,
    database: Option<Result<(), ShutdownStageFailure>>,
    logging: Option<Result<(), ShutdownStageFailure>>,
    result: Option<Result<(), ApplicationShutdownFailure>>,
    /// Actual aggregate backing is retained before any cleanup failure occurs.
    failure: ApplicationShutdownFailure,
}

impl ShutdownProgress {
    /// Admit all stage evidence in the original process domain before activation.
    pub(crate) fn new(original: &ByteBudget) -> NGResult<Self> {
        Ok(Self {
            deadline: None,
            web: None,
            web_database_users_retired: false,
            gateway: None,
            database: None,
            logging: None,
            result: None,
            failure: ApplicationShutdownFailure::new(original)?,
        })
    }

    /// Stop ingress, then field/control owners, and finally their durable journal.
    pub(crate) async fn drain(
        &mut self,
        requested: Instant,
        web: impl Future<Output = RetirementReport>,
        gateway: impl Future<Output = NGResult<()>>,
        database: impl Future<Output = NGResult<()>>,
        logging: impl Future<Output = NGResult<()>>,
    ) -> NGResult<()> {
        if let Some(result) = &self.result {
            return result.clone().map_err(NGError::ApplicationShutdown);
        }
        let deadline = *self.deadline.get_or_insert(requested);
        if self.web.is_none() {
            let retired = &mut self.web_database_users_retired;
            self.web = Some(
                settle(ShutdownComponent::Web, deadline, async {
                    let report = web.await;
                    *retired = report.database_use == DatabaseUse::Retired;
                    report.result
                })
                .await,
            );
        }
        if self.gateway.is_none() {
            self.gateway = Some(settle(ShutdownComponent::Gateway, deadline, gateway).await);
        }
        // An unconfirmed HTTP request can still use the database even if the
        // field/control owner has retired. Both confirmations are required.
        if self.web_database_users_retired
            && matches!(self.gateway, Some(Ok(())))
            && self.database.is_none()
        {
            self.database = Some(settle(ShutdownComponent::Database, deadline, database).await);
        }
        if self.logging.is_none() {
            self.logging = Some(settle(ShutdownComponent::Logging, deadline, logging).await);
        }
        let failed = |stage: &mut Option<Result<(), ShutdownStageFailure>>| {
            stage.take().and_then(Result::err)
        };
        let failure = ShutdownFailure {
            web: failed(&mut self.web),
            gateway: failed(&mut self.gateway),
            database: failed(&mut self.database),
            logging: failed(&mut self.logging),
        };
        let result = if failure.web.is_none()
            && failure.gateway.is_none()
            && failure.database.is_none()
            && failure.logging.is_none()
        {
            Ok(())
        } else {
            Err(self.failure.record(failure))
        };
        self.result = Some(result.clone());
        result.map_err(NGError::ApplicationShutdown)
    }
}

async fn settle(
    component: ShutdownComponent,
    deadline: Instant,
    future: impl Future<Output = NGResult<()>>,
) -> Result<(), ShutdownStageFailure> {
    // Do not start durable pool close after its original deadline. Cleanup of
    // the resource users is still polled so their cancellation can be signalled.
    if component == ShutdownComponent::Database && Instant::now() >= deadline {
        return Err(ShutdownStageFailure::Deadline {
            component,
            deadline,
        });
    }
    match timeout_at(deadline, future).await {
        Ok(Ok(())) if Instant::now() < deadline => Ok(()),
        Ok(Err(cause)) => Err(ShutdownStageFailure::Failed { component, cause }),
        Ok(Ok(())) | Err(_) => Err(ShutdownStageFailure::Deadline {
            component,
            deadline,
        }),
    }
}

#[cfg(test)]
#[path = "../tests/unit/shutdown.rs"]
mod tests;
