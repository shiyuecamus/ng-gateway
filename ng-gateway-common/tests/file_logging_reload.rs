//! Exercise file output changes with the actual registered subscriber and a live span.

use ng_gateway_common::log::host::Logger;
use ng_gateway_domain::{ports::logging::HostLogging, settings::LoggingOutput};
use std::{error::Error, fs, io, path::Path};
use tracing::{debug, info, info_span, Level};

#[test]
fn file_reload_retains_filter() -> Result<(), Box<dyn Error>> {
    let first = tempfile::tempdir()?;
    let second = tempfile::tempdir()?;
    let mut output = LoggingOutput::default();
    output.file.enabled = false;
    output.file.dir = first.path().display().to_string();
    let mut logger = Logger::new(Some(Level::INFO));
    logger.initialize(&output)?;
    assert!(logger.split_file_registry().is_none());

    let span = info_span!("file_reload");
    let entered = span.enter();
    info!("before-first-file");
    output.file.enabled = true;
    logger.reload_output(&output)?;
    assert!(logger.split_file_registry().is_some());
    debug!("excluded-debug-message");
    info!("first-file-generation");

    output.file.dir = second.path().display().to_string();
    logger.reload_output(&output)?;
    info!("second-file-generation");
    output.file.enabled = false;
    logger.reload_output(&output)?;
    info!("after-last-file");
    drop(entered);
    assert!(logger.split_file_registry().is_none());

    let initial = read_logs(first.path())?;
    let replacement = read_logs(second.path())?;
    assert!(initial.contains("first-file-generation"));
    assert!(replacement.contains("second-file-generation"));
    assert!(!initial.contains("second-file-generation"));
    assert!(!replacement.contains("first-file-generation"));
    assert!(!initial.contains("excluded-debug-message"));
    assert!(!initial.contains("before-first-file"));
    assert!(!replacement.contains("after-last-file"));
    Ok(())
}

fn read_logs(directory: &Path) -> io::Result<String> {
    let mut logs = String::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            logs.push_str(&fs::read_to_string(entry.path())?);
        }
    }
    Ok(logs)
}
