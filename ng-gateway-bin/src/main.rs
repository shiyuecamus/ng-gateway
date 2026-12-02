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
#[cfg(all(target_os = "linux", not(feature = "phase01-observation")))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[cfg(all(target_os = "linux", feature = "phase01-observation"))]
#[global_allocator]
static GLOBAL: ng_gateway_core::performance_observer::ObservedAllocator<
    tikv_jemallocator::Jemalloc,
> = ng_gateway_core::performance_observer::ObservedAllocator::new(tikv_jemallocator::Jemalloc);

#[cfg(all(not(target_os = "linux"), feature = "phase01-observation"))]
#[global_allocator]
static GLOBAL: ng_gateway_core::performance_observer::ObservedAllocator<std::alloc::System> =
    ng_gateway_core::performance_observer::ObservedAllocator::new(std::alloc::System);

use clap::Parser;
use ng_gateway_app::application::Application;
use ng_gateway_domain::{
    error::{lifecycle::StartupInterrupted, NGError, NGResult},
    lifecycle::host_build::HostBuildFingerprint,
    settings::{Settings, DEFAULT_CONFIG_FILE_NAME},
};
use ng_gateway_runtime::{admission::ByteBudget, execution::RuntimeOwner};
use ng_gateway_sdk::sdk::SDK_BUILD_ID;
use std::{
    env::current_dir,
    fs,
    path::{Path, PathBuf},
};
use tokio::runtime::Builder;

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
    #[cfg(feature = "phase01-observation")]
    ng_gateway_core::collector::preparation_observer::initialize()
        .map_err(|cause| NGError::StdError(Box::new(cause)))?;
    let host_build = SDK_BUILD_ID
        .parse::<HostBuildFingerprint>()
        .map_err(|cause| NGError::StdError(Box::new(cause)))?;
    let runtime_storage = ByteBudget::try_new(settings.general.runtime.storage_bytes)?;
    let owner = RuntimeOwner::build(Builder::new_multi_thread().enable_all(), runtime_storage)?;
    let execution = owner.context().clone();
    let outcome = owner.runtime().block_on(async {
        let application = Application::start(settings, execution, host_build).await;
        match application {
            Ok(application) => application.wait_for_exit().await?.into_result(),
            Err(NGError::StartupInterrupted(StartupInterrupted::RetiredAfterReady)) => Ok(()),
            Err(error) => Err(error),
        }
    });
    drop(owner);
    #[cfg(feature = "phase01-observation")]
    if outcome.is_ok() {
        ng_gateway_app::observations::write()
            .map_err(|cause| NGError::StdError(Box::new(cause)))?;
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
    use super::*;

    /// The wrong execution context is refused before process claim or filesystem effects.
    #[test]
    fn process_startup_rejects_ordinary_and_foreign_runtime_contexts() -> NGResult<()> {
        let path =
            std::env::temp_dir().join(format!("ng-process-domain-{}.toml", uuid::Uuid::new_v4()));
        let settings = Settings::new(path.to_string_lossy().into_owned())?;
        let original = ByteBudget::try_new(settings.general.runtime.storage_bytes)?;
        let owner = RuntimeOwner::build(&mut Builder::new_current_thread(), original.clone())?;
        let ordinary = Builder::new_current_thread().build()?;
        let refused = ordinary.block_on(Application::start(
            settings.clone(),
            owner.context().clone(),
            [0x41; 32].into(),
        ));
        assert!(matches!(
            refused,
            Err(NGError::ProcessState(
                ng_gateway_domain::error::lifecycle::ProcessStateError::AdmissionOwnerMismatch
            ))
        ));
        let foreign = ByteBudget::try_new(original.limit())?;
        let other = RuntimeOwner::build(&mut Builder::new_current_thread(), foreign)?;
        let refused = owner.runtime().block_on(Application::start(
            settings,
            other.context().clone(),
            [0x41; 32].into(),
        ));
        assert!(matches!(
            refused,
            Err(NGError::ProcessState(
                ng_gateway_domain::error::lifecycle::ProcessStateError::AdmissionOwnerMismatch
            ))
        ));
        drop((ordinary, other, owner));
        assert_eq!(original.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }
}
