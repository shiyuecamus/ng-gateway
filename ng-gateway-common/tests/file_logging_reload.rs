//! Exercise file output changes with the actual registered subscriber and a live span.

use ng_gateway_common::log::{control::LogControlRuntime, host::Logger};
use ng_gateway_domain::{
    lifecycle::installation::RuntimePaths,
    ports::logging::HostLogging,
    settings::{FileLogLimits, LoggingControl, LoggingOutput},
};
use ng_gateway_runtime::admission::ByteBudget;
use std::{error::Error, fs, io::Result as StdResult, path::Path};
use tokio::runtime::Builder;
use tracing::{debug, info, info_span, Level};

#[test]
fn file_reload_retains_filter() -> Result<(), Box<dyn Error>> {
    let first = tempfile::tempdir()?;
    let second = tempfile::tempdir()?;
    let mut output = LoggingOutput::default();
    output.file.enabled = false;
    output.file.dir = first.path().display().to_string();
    let runtime = Builder::new_current_thread().enable_all().build()?;
    let original = ByteBudget::try_new(8 * 1024 * 1024)?;
    let logger = Logger::new(
        Some(Level::INFO),
        RuntimePaths::capture(".")?,
        FileLogLimits::default(),
        &original,
    );
    runtime.block_on(logger.initialize(
        &output,
        LogControlRuntime::new(LoggingControl::default().into()),
    ))?;
    assert!(!logger.file_enabled());

    let span = info_span!("file_reload");
    let entered = span.enter();
    info!("before-first-file");
    output.file.enabled = true;
    logger.reload_output(&output)?;
    assert!(logger.file_enabled());
    debug!("excluded-debug-message");
    info!("first-file-generation");

    output.file.dir = second.path().display().to_string();
    logger.reload_output(&output)?;
    info!("second-file-generation");
    output.file.enabled = false;
    logger.reload_output(&output)?;
    info!("after-last-file");
    drop(entered);
    assert!(!logger.file_enabled());

    let initial = read_logs(first.path())?;
    let replacement = read_logs(second.path())?;
    assert!(initial.contains("first-file-generation"));
    assert!(replacement.contains("second-file-generation"));
    assert!(!initial.contains("second-file-generation"));
    assert!(!replacement.contains("first-file-generation"));
    assert!(!initial.contains("excluded-debug-message"));
    assert!(!initial.contains("before-first-file"));
    assert!(!replacement.contains("after-last-file"));
    assert!(runtime.block_on(logger.retire())?);
    let next = Logger::new(
        Some(Level::INFO),
        RuntimePaths::capture(".")?,
        FileLogLimits::default(),
        &original,
    );
    output.file.enabled = true;
    output.file.dir = first.path().display().to_string();
    runtime.block_on(next.initialize(
        &output,
        LogControlRuntime::new(LoggingControl::default().into()),
    ))?;
    info!("second-host-run");
    assert!(runtime.block_on(next.retire())?);
    assert!(read_logs(first.path())?.contains("second-host-run"));
    let cold = Logger::new(
        None,
        RuntimePaths::capture(".")?,
        FileLogLimits::default(),
        &original,
    );
    assert!(!runtime.block_on(cold.retire())?);
    Ok(())
}

fn read_logs(directory: &Path) -> StdResult<String> {
    let mut logs = String::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            logs.push_str(&fs::read_to_string(entry.path())?);
        }
    }
    Ok(logs)
}
