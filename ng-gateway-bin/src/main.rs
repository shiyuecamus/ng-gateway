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
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

use clap::Parser;
use ng_gateway_common::{permission::NGPermChecker, NGAppContext};
use ng_gateway_core::gateway::NGGateway;
use ng_gateway_error::{NGError, NGResult};
use ng_gateway_models::{constants::DEFAULT_CONFIG_FILE_NAME, settings::Settings};
use ng_gateway_runtime::{admission::ByteBudget, execution::RuntimeOwner};
use ng_gateway_storage::{NGCacheProvider, NGDbManager};
use ng_gateway_web::NGWebServer;
use std::{env::current_dir, path::PathBuf};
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

    let settings = Settings::new(config_path.to_string_lossy().into_owned())?;
    let runtime_storage = ByteBudget::try_new(settings.general.runtime.storage_bytes)?;
    let owner = RuntimeOwner::build(Builder::new_multi_thread().enable_all(), runtime_storage)?;
    let execution = owner.context().clone();
    owner.runtime().block_on(async {
        NGAppContext::init::<NGDbManager, NGCacheProvider, NGWebServer, NGGateway, NGPermChecker>(
            settings, execution,
        )
        .await?;
        NGAppContext::wait_for_exit().await
    })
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
        let refused = ordinary.block_on(NGAppContext::init::<
            NGDbManager,
            NGCacheProvider,
            NGWebServer,
            NGGateway,
            NGPermChecker,
        >(settings.clone(), owner.context().clone()));
        assert!(matches!(
            refused,
            Err(NGError::ProcessState(
                ng_gateway_error::lifecycle::ProcessStateError::AdmissionOwnerMismatch
            ))
        ));
        let foreign = ByteBudget::try_new(original.limit())?;
        let other = RuntimeOwner::build(&mut Builder::new_current_thread(), foreign)?;
        let refused = owner.runtime().block_on(NGAppContext::init::<
            NGDbManager,
            NGCacheProvider,
            NGWebServer,
            NGGateway,
            NGPermChecker,
        >(settings, other.context().clone()));
        assert!(matches!(
            refused,
            Err(NGError::ProcessState(
                ng_gateway_error::lifecycle::ProcessStateError::AdmissionOwnerMismatch
            ))
        ));
        drop((ordinary, other, owner));
        assert_eq!(original.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }
}
