//! Real directory, stale-callback and descriptor bounds for installed host logging.

use ng_gateway_common::log::{control::LogControlRuntime, host::Logger};
use ng_gateway_domain::{
    lifecycle::installation::RuntimePaths,
    ports::logging::HostLogging,
    settings::{FileLogLimits, LoggingControl, LoggingOutput, RotationMode},
};
use ng_gateway_runtime::admission::ByteBudget;
use std::{error::Error, fs, io::Result as StdResult, path::Path};
#[cfg(target_os = "macos")]
use std::{
    process::{self, Command},
    str,
};
use tokio::runtime::Builder;
use tracing::{info, Level};

fn collect_files(dir: &Path) -> StdResult<String> {
    let mut text = String::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            text.push_str(&fs::read_to_string(entry.path())?);
        }
    }
    Ok(text)
}

#[test]
fn a_failed_file_never_truncates_an_existing_entry_and_does_not_hide_the_worker_failure(
) -> Result<(), Box<dyn Error>> {
    let root = tempfile::tempdir()?;
    let source = RuntimePaths::capture(root.path().to_str().ok_or("test directory")?)?;
    let original = ByteBudget::try_new(8 * 1024 * 1024)?;
    let runtime = Builder::new_current_thread().enable_all().build()?;
    let limits = FileLogLimits {
        max_open_files: 2,
        max_events: 32,
        max_event_bytes: 1024,
        max_bytes: 64 * 1024,
    };
    let mut output = LoggingOutput::default();
    output.file.rotation.mode = RotationMode::Size;
    output.file.enabled = true;
    output.file.dir = "obstructed".into();
    let prior = b"operator-owned pre-existing bytes";
    fs::write(root.path().join("obstructed"), prior)?;
    let log = Logger::new(Some(Level::INFO), source.clone(), limits, &original);
    let control = LogControlRuntime::new(LoggingControl::default().into());
    assert!(runtime.block_on(log.initialize(&output, control)).is_err());
    runtime.block_on(log.retire())?;
    assert_eq!(fs::read(root.path().join("obstructed"))?, prior);

    output.file.dir = "logs".into();
    let log = Logger::new(Some(Level::INFO), source.clone(), limits, &original);
    let control = LogControlRuntime::new(LoggingControl::default().into());
    runtime.block_on(log.initialize(&output, control))?;
    let logs = root.path().join("logs");
    // A real EISDIR affects only this sink. A later healthy route must still drain.
    fs::create_dir(logs.join("driver_blocked.log"))?;
    info!(
        source = "driver",
        driver_type = "blocked",
        "this path is a directory"
    );
    info!("healthy-after-file-failure");
    assert!(runtime.block_on(log.retire()).is_err());
    assert!(collect_files(&logs)?.contains("healthy-after-file-failure"));
    assert!(logs.join("driver_blocked.log").is_dir());
    // Process registration can be acquired again even after a physically failed prior generation.
    output.file.dir = "current".into();
    let current = root.path().join("current");
    let baseline = original.used_bytes();
    let next = Logger::new(Some(Level::INFO), source, limits, &original);
    runtime.block_on(next.initialize(
        &output,
        LogControlRuntime::new(LoggingControl::default().into()),
    ))?;
    for id in 0..16 {
        let kind = format!("field_{id}");
        info!(
            source = "driver",
            driver_type = kind.as_str(),
            "accepted route"
        );
    }
    let oversize = "overflow-file-record".repeat(100);
    info!(message = oversize.as_str());
    info!("accepted-after-oversize");
    HostLogging::reload_output(&next, &output)?;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    assert!(open_log_descriptors(&current)? <= limits.max_open_files);
    runtime.block_on(next.retire())?;
    assert_eq!(
        original.used_bytes(),
        baseline,
        "retired worker kept run-owned backing"
    );
    for id in 0..16 {
        assert!(
            fs::read_to_string(current.join(format!("driver_field_{id}.log")))?
                .contains("accepted route")
        );
    }
    let contents = collect_files(&current)?;
    assert!(!contents.contains("overflow-file-record"));
    assert!(contents.contains("accepted-after-oversize"));
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    assert_eq!(open_log_descriptors(&current)?, 0);
    Ok(())
}

#[cfg(target_os = "linux")]
fn open_log_descriptors(directory: &Path) -> Result<usize, Box<dyn Error>> {
    let root = fs::canonicalize(directory)?;
    let mut count = 0;
    for descriptor in fs::read_dir("/proc/self/fd")? {
        if fs::read_link(descriptor?.path()).is_ok_and(|p| p.starts_with(&root)) {
            count += 1;
        }
    }
    Ok(count)
}

#[cfg(target_os = "macos")]
fn open_log_descriptors(directory: &Path) -> Result<usize, Box<dyn Error>> {
    let root = fs::canonicalize(directory)?;
    let child = Command::new("/usr/sbin/lsof")
        .args(["-a", "-p", &process::id().to_string(), "-Fn"])
        .output()?;
    if !child.status.success() {
        return Err("could not inspect actual open descriptors".into());
    }
    Ok(str::from_utf8(&child.stdout)?
        .lines()
        .filter_map(|s| s.strip_prefix('n'))
        .filter(|p| Path::new(p).starts_with(&root))
        .count())
}
