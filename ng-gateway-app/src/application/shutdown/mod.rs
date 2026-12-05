//! Retain database and logging retirement under one application deadline.

use ng_gateway_domain::{
    error::{
        lifecycle::{
            ApplicationShutdownFailure, ShutdownComponent, ShutdownFailure, ShutdownStageFailure,
        },
        NGError, NGResult,
    },
    lifecycle::{DatabaseUse, RetirementReport},
};
use ng_gateway_runtime::{admission::ByteBudget, cpu::CpuPool};
use std::{future::Future, sync::Arc};
use tokio::time::{timeout_at, Instant};

/// The synchronous ingress fence and each logging owner have separate retirement work.
pub(crate) struct LoggingDrain<Close, Cleanup, Driver, Plugin, File> {
    /// Close both role ingress endpoints before awaiting any logging task.
    pub(crate) close_ingress: Close,
    /// Confirm the original log file cleanup task has retired.
    pub(crate) cleanup: Cleanup,
    /// Observe the retained southward log ingress task.
    pub(crate) driver: Driver,
    /// Observe the retained northward log ingress task.
    pub(crate) plugin: Plugin,
    /// Flush and join the run-owned file worker after all producers retire.
    pub(crate) file: File,
}

/// The app mutex retains stage evidence and the first deadline across cancellation.
pub(crate) struct ShutdownProgress {
    deadline: Option<Instant>,
    web: Option<Result<(), ShutdownStageFailure>>,
    web_database_users_retired: bool,
    gateway: Option<Result<(), ShutdownStageFailure>>,
    cpu_pool: Option<Arc<CpuPool>>,
    cpu: Option<Result<(), ShutdownStageFailure>>,
    database: Option<Result<(), ShutdownStageFailure>>,
    logging: Option<Result<(), ShutdownStageFailure>>,
    file_writer: Option<Result<(), ShutdownStageFailure>>,
    log_ingress_closed: bool,
    driver_log_ingress: Option<Result<(), ShutdownStageFailure>>,
    plugin_log_ingress: Option<Result<(), ShutdownStageFailure>>,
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
            cpu_pool: None,
            cpu: None,
            database: None,
            logging: None,
            file_writer: None,
            log_ingress_closed: false,
            driver_log_ingress: None,
            plugin_log_ingress: None,
            result: None,
            failure: ApplicationShutdownFailure::new(original)?,
        })
    }

    /// Retain the original CPU workers before another initializer can fail or be cancelled.
    pub(crate) fn install_cpu(&mut self, pool: Arc<CpuPool>) {
        self.cpu_pool = Some(pool);
    }

    /// Retire service owners and their journal before closing native log ingress.
    pub(crate) async fn drain(
        &mut self,
        requested: Instant,
        web: impl Future<Output = RetirementReport>,
        gateway: impl Future<Output = NGResult<()>>,
        database: impl Future<Output = NGResult<()>>,
        logging: LoggingDrain<
            impl FnOnce(),
            impl Future<Output = NGResult<()>>,
            impl Future<Output = NGResult<bool>>,
            impl Future<Output = NGResult<bool>>,
            impl Future<Output = NGResult<bool>>,
        >,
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
        if self.cpu.is_none() {
            if let Some(pool) = &self.cpu_pool {
                self.cpu = Some(
                    settle(ShutdownComponent::Cpu, deadline, async {
                        pool.shutdown().await.map_err(NGError::from)
                    })
                    .await,
                );
            }
        }
        // An unconfirmed HTTP request can still use the database even if the
        // field/control owner has retired. Both confirmations are required.
        if self.web_database_users_retired
            && matches!(self.gateway, Some(Ok(())))
            && !matches!(self.cpu, Some(Err(_)))
            && self.database.is_none()
        {
            self.database = Some(settle(ShutdownComponent::Database, deadline, database).await);
        }
        let LoggingDrain {
            close_ingress,
            cleanup,
            driver,
            plugin,
            file,
        } = logging;
        if !self.log_ingress_closed {
            close_ingress();
            self.log_ingress_closed = true;
        }
        let cleanup_result = &mut self.logging;
        let driver_result = &mut self.driver_log_ingress;
        let plugin_result = &mut self.plugin_log_ingress;
        // Commit each terminal in its own future so cancellation cannot erase a completed sibling.
        tokio::join!(
            async {
                if cleanup_result.is_none() {
                    *cleanup_result =
                        Some(settle(ShutdownComponent::Logging, deadline, cleanup).await);
                }
            },
            async {
                if driver_result.is_none() {
                    *driver_result = Some(
                        settle_optional(ShutdownComponent::DriverLogIngress, deadline, driver)
                            .await,
                    );
                }
            },
            async {
                if plugin_result.is_none() {
                    *plugin_result = Some(
                        settle_optional(ShutdownComponent::PluginLogIngress, deadline, plugin)
                            .await,
                    );
                }
            },
        );
        let retired = |stage: &Option<Result<(), ShutdownStageFailure>>| {
            matches!(
                stage,
                Some(Ok(()) | Err(ShutdownStageFailure::Failed { .. }))
            )
        };
        if self.file_writer.is_none()
            && retired(&self.logging)
            && retired(&self.driver_log_ingress)
            && retired(&self.plugin_log_ingress)
        {
            self.file_writer =
                Some(settle_optional(ShutdownComponent::LogFileWriter, deadline, file).await);
        }
        let failed = |stage: &mut Option<Result<(), ShutdownStageFailure>>| {
            stage.take().and_then(Result::err)
        };
        let failure = ShutdownFailure {
            web: failed(&mut self.web),
            gateway: failed(&mut self.gateway),
            cpu: failed(&mut self.cpu),
            database: failed(&mut self.database),
            logging: failed(&mut self.logging),
            file_writer: failed(&mut self.file_writer),
            driver_log_ingress: failed(&mut self.driver_log_ingress),
            plugin_log_ingress: failed(&mut self.plugin_log_ingress),
        };
        let result = if failure.web.is_none()
            && failure.gateway.is_none()
            && failure.cpu.is_none()
            && failure.database.is_none()
            && failure.logging.is_none()
            && failure.file_writer.is_none()
            && failure.driver_log_ingress.is_none()
            && failure.plugin_log_ingress.is_none()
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

/// Account for a never-started role as idle, including at the original deadline.
async fn settle_optional(
    component: ShutdownComponent,
    deadline: Instant,
    future: impl Future<Output = NGResult<bool>>,
) -> Result<(), ShutdownStageFailure> {
    match timeout_at(deadline, future).await {
        Ok(Ok(false)) => Ok(()),
        Ok(Ok(true)) if Instant::now() < deadline => Ok(()),
        Ok(Err(cause)) => Err(ShutdownStageFailure::Failed { component, cause }),
        Ok(Ok(true)) | Err(_) => Err(ShutdownStageFailure::Deadline {
            component,
            deadline,
        }),
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/shutdown.rs"]
mod tests;
