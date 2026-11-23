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
pub mod plugin;
pub mod span_ext;
pub mod split_file;

use cleanup::CleanupWorker;
use ng_gateway_error::NGResult;
use ng_gateway_models::settings::Settings;
use ng_gateway_runtime::{cancellation::Cancellation, execution::RuntimeContext};

/// Initialize logging subsystem (control + output + cleanup worker).
///
/// # Important
/// This must run exactly once per process, before any heavy subsystems start.
#[inline]
pub fn init_log(
    logger: &mut host::Logger,
    settings: &Settings,
    shutdown: Cancellation,
    execution: &RuntimeContext,
) -> NGResult<CleanupWorker> {
    control::init(settings.logging.control.clone().into())?;
    let output = settings.logging.output.get();
    logger.initialize(&output)?;

    CleanupWorker::start(settings.clone(), shutdown, execution)
}
