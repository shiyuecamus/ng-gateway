//! Unified logging module entrypoint (single source of truth).
//!
//! This module defines the process-wide logging subsystem for the gateway:
//! - Console + rolling file
//! - Runtime log level control (global + per-channel with TTL)
//! - Split file logging by driver type

pub mod cleanup;
pub mod control;
pub mod driver;
pub mod host;
mod ingress;
pub mod plugin;
mod queue;
pub mod span_ext;
pub mod split_file;

use cleanup::CleanupWorker;
use ng_gateway_domain::{
    error::{NGError, NGResult},
    settings::Settings,
};
use ng_gateway_runtime::{cancellation::Cancellation, execution::RuntimeContext};
use std::sync::Arc;

/// Owners installed at the logging stage of process startup.
pub struct InstalledLogging {
    /// Original log file cleanup worker retained through shutdown.
    cleanup: CleanupWorker,
    /// Original log controller used for runtime overrides.
    control: Arc<control::LogControlRuntime>,
    driver: Arc<driver::HostBridge>,
    plugin: Arc<plugin::HostBridge>,
}

impl InstalledLogging {
    /// Install the original logging control, output, and cleanup task during startup.
    pub fn install(
        logger: &mut host::Logger,
        settings: &Settings,
        shutdown: Cancellation,
        execution: &RuntimeContext,
    ) -> NGResult<Self> {
        let control = control::init(settings.logging.control.clone().into())?;
        let output = settings.logging.output.get();
        logger.initialize(&output)?;

        let cleanup = CleanupWorker::start(settings.clone(), shutdown, execution)?;
        Ok(Self {
            cleanup,
            control,
            driver: driver::host_bridge(),
            plugin: plugin::host_bridge(),
        })
    }

    /// Give the Web composition root the originally installed logging controller.
    pub fn controller(&self) -> Arc<control::LogControlRuntime> {
        Arc::clone(&self.control)
    }

    /// Join the originally installed log file cleanup worker.
    pub async fn join_cleanup(&self) -> NGResult<()> {
        self.cleanup.stop().await
    }

    /// Seal both callback gates before awaiting any logging task.
    pub fn close_ingress(&self) {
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
