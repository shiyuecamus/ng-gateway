//! Unified logging module entrypoint (single source of truth).
//!
//! This module defines the process-wide logging subsystem for the gateway:
//! - Console + rolling file
//! - Runtime log level control (global + per-channel with TTL)
//! - Split file logging by driver type

use crate::log::{
    control::LogControlRuntime, driver::HostBridge, host::Logger,
    plugin::HostBridge as PluginHostBridge,
};
use ng_gateway_models::lifecycle::{StartupStage, TaskRole};
use tokio_util::sync::CancellationToken;
pub mod cleanup;
pub mod control;
pub mod driver;
mod files;
pub mod host;
mod ingress;
pub mod plugin;
mod queue;
pub mod span_ext;
pub mod split_file;

use cleanup::CleanupWorker;
use ng_gateway_domain::{
    error::{NGError, NGResult},
    lifecycle::tasks::ProcessTasks,
    settings::Settings,
};
use ng_gateway_runtime::{
    cancellation::Cancellation, execution::RuntimeContext, supervision::TaskTicket,
};
use std::sync::Arc;

/// Owners installed at the logging stage of process startup.
pub struct InstalledLogging {
    /// Original log file cleanup worker retained through shutdown.
    cleanup: CleanupWorker,
    expiry: TaskTicket<NGError>,
    expiry_stop: CancellationToken,
    /// Original log controller used for runtime overrides.
    control: Arc<LogControlRuntime>,
    driver: Arc<HostBridge>,
    plugin: Arc<PluginHostBridge>,
}

impl InstalledLogging {
    /// Install the original logging control, output, and cleanup task during startup.
    pub async fn install(
        logger: &mut Logger,
        settings: &Settings,
        shutdown: Cancellation,
        execution: &RuntimeContext,
        tasks: &ProcessTasks,
    ) -> NGResult<Self> {
        let setup = Self::install_stages(logger, settings, shutdown, execution, tasks).await;
        match setup {
            Err(primary) => match logger.retire().await {
                Ok(_) => Err(primary),
                Err(retire) => Err(NGError::ShutdownError(format!(
                    "logging setup failed ({primary}); file retirement failed ({retire})"
                ))),
            },
            success => success,
        }
    }

    async fn install_stages(
        logger: &Logger,
        settings: &Settings,
        shutdown: Cancellation,
        execution: &RuntimeContext,
        tasks: &ProcessTasks,
    ) -> NGResult<Self> {
        let control = LogControlRuntime::new(settings.logging.control.clone().into());
        let output = settings.logging.output.get();
        logger.initialize(&output, Arc::clone(&control)).await?;

        let expiry_stop = CancellationToken::new();
        let token = expiry_stop.clone();
        let overrides = control.overrides();
        let expiry = tasks.resident(
            TaskRole::LogOverrideExpiry,
            StartupStage::Logging,
            move || async move {
                overrides.expire(token).await;
                Ok(())
            },
        )?;
        let cleanup = match CleanupWorker::start(settings.clone(), shutdown, execution) {
            Ok(cleanup) => cleanup,
            Err(primary) => {
                expiry.expect_stop();
                expiry_stop.cancel();
                if let Err(retirement) = expiry.wait().await {
                    return Err(NGError::ShutdownError(format!("logging startup failed ({primary}); lease expiry retirement failed ({retirement})")));
                }
                return Err(primary);
            }
        };
        Ok(Self {
            cleanup,
            expiry,
            expiry_stop,
            driver: Arc::clone(&control.driver),
            plugin: Arc::clone(&control.plugin),
            control,
        })
    }

    /// Give the Web composition root the originally installed logging controller.
    pub fn controller(&self) -> Arc<LogControlRuntime> {
        Arc::clone(&self.control)
    }

    /// Join the originally installed log file cleanup worker.
    pub async fn join_cleanup(&self) -> NGResult<()> {
        let (files, expiry) = tokio::join!(self.cleanup.stop(), self.expiry.wait());
        match (files, expiry) {
            (Ok(()), Ok(_)) => Ok(()),
            (Err(error), Ok(_)) => Err(error),
            (Ok(()), Err(error)) => Err(NGError::StdError(Box::new(error))),
            (Err(files), Err(expiry)) => Err(NGError::ShutdownError(format!(
                "log file cleanup failed ({files}); log expiry failed ({expiry})"
            ))),
        }
    }

    /// Seal both callback gates before awaiting any logging task.
    pub fn close_ingress(&self) {
        self.expiry.expect_stop();
        self.expiry_stop.cancel();
        self.driver.close();
        self.plugin.close();
    }

    /// Observe the southward receiver's retained worker.
    pub async fn join_driver(&self) -> NGResult<bool> {
        let retired = self.driver.join().await.map_err(NGError::JoinError)?;
        if retired {
            tracing::info!("Driver log ingress worker retired");
        }
        Ok(retired)
    }

    /// Observe the northward receiver's retained worker.
    pub async fn join_plugin(&self) -> NGResult<bool> {
        let retired = self.plugin.join().await.map_err(NGError::JoinError)?;
        if retired {
            tracing::info!("Plugin log ingress worker retired");
        }
        Ok(retired)
    }
}
