use clap::Parser;
use ng_gateway_app::{
    application::{deadline::ProcessDeadline, Application},
    installation,
    observations::ObservationRun,
};
use ng_gateway_domain::{
    error::{lifecycle::StartupInterrupted, NGError, NGResult},
    lifecycle::host_build::HostBuildFingerprint,
    settings::{Settings, DEFAULT_CONFIG_FILE_NAME},
};
use ng_gateway_runtime::execution::{ProcessMemory, RuntimeOwner};
use ng_gateway_sdk::{ffi::allocation_observation::ObservedAllocator, sdk::SDK_BUILD_ID};
#[cfg(not(target_os = "linux"))]
use std::alloc::System;
use std::{
    env::current_dir,
    fs,
    io::Error as IoError,
    path::{Path, PathBuf},
    process,
    sync::Arc,
    thread::Builder as ThreadBuilder,
};
#[cfg(target_os = "linux")]
use tikv_jemallocator::Jemalloc;
use tokio::runtime::Builder;

/// Use jemalloc as the global memory allocator on Linux.
///
/// This replaces glibc's default malloc, which is known for aggressive arena
/// pre-allocation (up to 8 × CPU cores × 64 MB), causing inflated RSS in
/// containerized (Docker/Linux) environments.
///
/// The `unprefixed_malloc_on_supported_platforms` feature ensures that
/// jemalloc also exports global `malloc`/`free` symbols, so all dynamically
/// loaded cdylib drivers and plugins (via `dlopen`) transparently inherit
/// jemalloc through the linker's symbol resolution order.
///
/// On macOS this is intentionally **disabled** because macOS uses two-level
/// namespaces for dylib symbol resolution — `.dylib` plugins always bind
/// `malloc`/`free` to `libSystem.B.dylib` regardless of what the host
/// exports. Enabling jemalloc on macOS would cause a cross-allocator
/// mismatch (host frees with jemalloc what the cdylib allocated with
/// system malloc), leading to immediate SEGFAULT on driver/plugin load.
/// macOS's built-in allocator is already efficient, so no action is needed.
#[cfg(target_os = "linux")]
#[global_allocator]
static GLOBAL: ObservedAllocator<Jemalloc> = ObservedAllocator::host(Jemalloc);

#[cfg(not(target_os = "linux"))]
#[global_allocator]
static GLOBAL: ObservedAllocator<System> = ObservedAllocator::host(System);

/// NG Gateway - High-performance IoT gateway platform
///
/// A high-throughput, high-concurrency IoT gateway that supports multiple
/// southbound protocols (Modbus, S7, IEC104, OPC UA) and northbound
/// communication via MQTT v5.
#[derive(Parser)]
#[command(name = "ng-gateway")]
#[command(version = env!("CARGO_PKG_VERSION"))]
#[command(about = "NG Gateway", long_about = None)]
struct Cli {
    /// Sets a custom config file with full path
    ///
    /// If not specified, the gateway will look for 'gateway.toml'
    /// in the current working directory.
    #[arg(short, long, env = "NG_CONFIG")]
    config: Option<PathBuf>,
    /// Validate the selected TOML and environment before constructing any runtime owners.
    #[arg(long)]
    check_config: bool,
    /// Install the Gateway schema in an empty database, then exit.
    #[arg(long, conflicts_with = "check_config")]
    init_empty: bool,
}

/// Load the original process policy before constructing its asynchronous runtime.
///
/// Initializes the application context, loads configuration, and starts
/// all gateway services including web server, data collection, and
/// northbound communication.
///
/// # Returns
/// * `NGResult<()>` - Returns `Ok(())` on successful execution, or an error
///   if initialization or runtime fails.
fn main() -> NGResult<()> {
    let cli = Cli::parse();

    // Determine the configuration file path
    // If not provided via CLI or environment variable, use default path
    let config_path = match cli.config {
        Some(p) => p,
        None => {
            let dir = current_dir()
                .map_err(|e| NGError::from(format!("Failed to get current directory: {e}")))?;
            dir.join(DEFAULT_CONFIG_FILE_NAME)
        }
    };

    if cli.check_config {
        return check_configuration(&config_path);
    }
    let settings = Settings::new(config_path.to_string_lossy().into_owned())?;
    let host_build = SDK_BUILD_ID
        .parse::<HostBuildFingerprint>()
        .map_err(|cause| NGError::StdError(Box::new(cause)))?;
    if cli.init_empty {
        let (owner, memory) = build_runtime(&settings)?;
        return owner.runtime().block_on(installation::initialize_empty(
            &settings,
            owner.context(),
            host_build,
            memory,
        ));
    }
    let deadline = Arc::new(ProcessDeadline::new(&settings.general)?);
    with_process_deadline(deadline, |deadline| serve(settings, host_build, deadline))
}

/// The OS thread remains independent of Tokio blocking jobs and runtime destruction.
fn with_process_deadline<T>(
    deadline: Arc<ProcessDeadline>,
    work: impl FnOnce(Arc<ProcessDeadline>) -> NGResult<T>,
) -> NGResult<T> {
    let watched = Arc::clone(&deadline);
    let watchdog = ThreadBuilder::new()
        .name("gateway-exit-deadline".into())
        .spawn(move || {
            if let Some(expired) = watched.wait() {
                process::exit(expired.exit_code());
            }
        })?;
    let result = work(Arc::clone(&deadline));
    deadline.retired();
    watchdog
        .join()
        .map_err(|_| IoError::other("process deadline observer panicked"))?;
    result
}

fn build_runtime(settings: &Settings) -> NGResult<(RuntimeOwner, ProcessMemory)> {
    let memory = ProcessMemory::with_limits(
        settings.general.runtime.managed_bytes,
        settings.general.runtime.storage_bytes,
    )?;
    let owner = RuntimeOwner::build(
        Builder::new_multi_thread()
            .worker_threads(settings.general.runtime.worker_threads)
            .max_blocking_threads(settings.general.runtime.max_blocking_threads)
            .enable_all(),
        memory.runtime().clone(),
    )?;
    Ok((owner, memory))
}

fn serve(
    settings: Settings,
    host_build: HostBuildFingerprint,
    deadline: Arc<ProcessDeadline>,
) -> NGResult<()> {
    let (owner, memory) = build_runtime(&settings)?;
    let execution = owner.context().clone();
    let observations = ObservationRun::start();
    let outcome = owner.runtime().block_on(async {
        let application = Application::start(
            settings,
            execution,
            host_build,
            Arc::clone(&deadline),
            memory,
        )
        .await;
        match application {
            Ok(application) => application.wait_for_exit().await?.into_result(),
            Err(NGError::StartupInterrupted(StartupInterrupted::RetiredAfterReady)) => Ok(()),
            Err(error) => Err(error),
        }
    });
    drop(owner);
    let publication = deadline.publish_exit(outcome.is_ok());
    let outcome = match (outcome, publication) {
        (outcome, Ok(())) => outcome,
        (Ok(()), Err(publication)) => Err(publication.into()),
        (Err(primary), Err(publication)) => Err(IoError::other(format!(
            "process failed ({primary}); its terminal receipt could not be published ({publication})"
        )).into()),
    };
    if let Some(observations) = observations {
        if let Some(until) = deadline.retired() {
            observations.finish_before(outcome.is_ok(), until);
        }
    }
    outcome
}

/// Validate one concrete configuration file through the startup settings loader.
fn check_configuration(path: &Path) -> NGResult<()> {
    if !fs::metadata(path)?.is_file() {
        return Err(NGError::ConfigurationError(format!(
            "Configuration input must be a regular file: {}",
            path.display()
        )));
    }
    let contents = fs::read_to_string(path)?;
    Settings::from_toml(path.to_path_buf(), &contents)?;
    println!("Configuration is valid");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        Application, Arc, Builder, NGError, NGResult, ProcessDeadline, RuntimeOwner, Settings,
    };
    use ng_gateway_domain::error::lifecycle::ProcessStateError;
    use ng_gateway_runtime::admission::ByteBudget;
    use ng_gateway_sdk::ffi::allocation_observation::HostAllocationScope;
    use std::{env, hint::black_box, io::Error as IoError};
    use uuid::Uuid;

    #[test]
    fn host_counts_original_allocations() -> NGResult<()> {
        let mut bytes = Vec::<u8>::new();
        let outer = HostAllocationScope::begin();
        bytes.try_reserve_exact(8).map_err(IoError::other)?;
        let initial_capacity = bytes.capacity();
        bytes.extend_from_slice(&[7, 3, 9, 2]);
        let inner = HostAllocationScope::begin();
        bytes.try_reserve_exact(64).map_err(IoError::other)?;
        black_box(&bytes);
        let inner = inner.finish();
        let outer = outer.finish();

        assert_eq!(bytes, [7, 3, 9, 2]);
        assert_eq!(inner.counts.requests, 1);
        assert_eq!(outer.counts.requests, 2);
        assert_eq!(inner.counts.bytes, bytes.capacity() as u64);
        assert_eq!(
            outer.counts.bytes,
            inner.counts.bytes + initial_capacity as u64
        );
        assert!(outer.started <= inner.started && inner.finished <= outer.finished);
        Ok(())
    }

    /// The wrong execution context is refused before process claim or filesystem effects.
    #[test]
    fn process_startup_rejects_ordinary_and_foreign_runtime_contexts() -> NGResult<()> {
        let path = env::temp_dir().join(format!("ng-process-domain-{}.toml", Uuid::new_v4()));
        let settings = Settings::new(path.to_string_lossy().into_owned())?;
        let original = ByteBudget::try_new(settings.general.runtime.storage_bytes)?;
        let owner = RuntimeOwner::build(&mut Builder::new_current_thread(), original.clone())?;
        let ordinary = Builder::new_current_thread().build()?;
        let deadline = Arc::new(ProcessDeadline::new(&settings.general)?);
        let refused = ordinary.block_on(Application::start(
            settings.clone(),
            owner.context().clone(),
            [0x41; 32].into(),
            Arc::clone(&deadline),
            original.clone().into(),
        ));
        assert!(matches!(
            refused,
            Err(NGError::ProcessState(
                ProcessStateError::AdmissionOwnerMismatch
            ))
        ));
        let foreign = ByteBudget::try_new(original.limit())?;
        let other = RuntimeOwner::build(&mut Builder::new_current_thread(), foreign)?;
        let refused = owner.runtime().block_on(Application::start(
            settings,
            other.context().clone(),
            [0x41; 32].into(),
            Arc::clone(&deadline),
            original.clone().into(),
        ));
        assert!(matches!(
            refused,
            Err(NGError::ProcessState(
                ProcessStateError::AdmissionOwnerMismatch
            ))
        ));
        drop((ordinary, other, owner));
        assert_eq!(original.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }
}

#[cfg(test)]
#[path = "../tests/unit/exit_deadline.rs"]
mod exit_deadline;
