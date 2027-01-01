use crate::{
    domain::{
        commissioning::limits::CommissioningSettings,
        control::ControlCapacity,
        native_artifact::{NativeImageLimits, PluginRuntimeLimits},
        resource_quota::northward_queue::NorthwardEventQueueLimit,
        revocation::RevocationLimits,
        system_settings::{
            LoggingOutputFormat as ApiLoggingOutputFormat,
            LoggingRotationMode as ApiLoggingRotationMode,
            LoggingTimeRotation as ApiLoggingTimeRotation, PatchCollectorSettingsRequest,
            PatchLoggingCleanupSettingsRequest, PatchLoggingOutputSettingsRequest,
            PatchNorthwardSettingsRequest, PatchSouthwardSettingsRequest, RuntimeSettingKey,
        },
    },
    error::{auth::AuthError, NGError, NGResult},
    lifecycle::{installation::RuntimePaths, tasks::ProcessTasks},
};
use arc_swap::ArcSwapAny;
use config::{builder::DefaultState, Config, ConfigBuilder, Environment, File, FileFormat};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    error::DriverError, retry::RetryPolicy, ui_schema::workbook::TemplateReadLimits,
};
use ng_gateway_ui_manifest::UiManifestLimits;
use ng_gateway_xsd::wire as xsd_wire;
use rustls_pki_types::DnsName;
use serde::{self, de::Error as DeserializeError, Deserialize, Deserializer, Serialize};
use std::{
    env, fs,
    io::ErrorKind as StdErrorKind,
    mem,
    net::IpAddr,
    ops::{Deref, RangeInclusive},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, RwLock,
    },
};
use tokio::sync::Semaphore;

/// Configuration file selected without an explicit startup path.
pub const DEFAULT_CONFIG_FILE_NAME: &str = "gateway.toml";

/// Prefix used by the existing gateway configuration environment overlay.
pub const ENV_PREFIX: &str = "NG";

/// Separator between serialized configuration path segments.
pub const ENV_SEPARATOR: &str = "__";

/// Default directory for gateway-owned log files.
pub const LOG_DIR: &str = "./logs";

/// Default directory for persistent application state.
pub const DATA_DIR: &str = "./data";

/// Default directory for imported certificate material.
pub const CERT_DIR: &str = "./certs";

/// Default directory for gateway-owned PKI state.
pub const PKI_DIR: &str = "./pki";

/// Root for installed southward driver artifacts.
pub const DRIVER_DIR: &str = "./drivers";

/// Root for installed northward plugin artifacts.
pub const PLUGIN_DIR: &str = "./plugins";

/// Package-owned module directory below the driver or plugin root.
pub const BUILTIN_DIR: &str = "builtin";

/// Operator-installed module directory below the driver or plugin root.
pub const CUSTOM_DIR: &str = "custom";

#[derive(Debug, Clone)]
pub struct Settings {
    inner: Arc<Inner>,
    paths: RuntimePaths,
    /// The config path used to initialize this settings instance (typically `gateway.toml`).
    ///
    /// This is required for runtime apply + persistence (atomic rewrite).
    config_path: Arc<PathBuf>,
}

impl Deref for Settings {
    type Target = Inner;
    fn deref(&self) -> &Self::Target {
        self.inner.as_ref()
    }
}

impl Settings {
    /// Load the exact operator-selected TOML file, even when its name has no extension.
    pub fn new(config_path: impl AsRef<Path>) -> NGResult<Self> {
        let config_path = config_path.as_ref();
        let path = if config_path.is_absolute() {
            config_path.to_path_buf()
        } else {
            env::current_dir()?.join(config_path)
        };
        Self::read_file(path, false)
    }

    /// Load the default TOML if present, allowing a deployment driven only by environment.
    pub fn from_default_file() -> NGResult<Self> {
        Self::read_file(env::current_dir()?.join(DEFAULT_CONFIG_FILE_NAME), true)
    }

    fn read_file(path: PathBuf, optional: bool) -> NGResult<Self> {
        match fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => {
                let contents = fs::read_to_string(&path)?;
                Self::from_toml(path, &contents)
            }
            Ok(_) => Err(NGError::ConfigurationError(format!(
                "Configuration input must be a regular file: {}",
                path.display()
            ))),
            Err(error) if optional && error.kind() == StdErrorKind::NotFound => {
                Self::load(path, Config::builder())
            }
            Err(error) => Err(NGError::ConfigurationError(format!(
                "Cannot open configuration file {}: {error}",
                path.display()
            ))),
        }
    }

    /// Validate captured TOML with the same environment and constraints as process startup.
    pub fn from_toml(config_path: PathBuf, content: &str) -> NGResult<Self> {
        Self::load(
            config_path,
            Config::builder().add_source(File::from_str(content, FileFormat::Toml)),
        )
    }

    /// Load the canonical environment overlay after the selected file source.
    fn load(config_path: PathBuf, builder: ConfigBuilder<DefaultState>) -> NGResult<Self> {
        let builder = builder.add_source(
            Environment::with_prefix(ENV_PREFIX)
                .separator(ENV_SEPARATOR)
                .try_parsing(true)
                .list_separator(",")
                .with_list_parse_key("web.cors.whitelist.origins")
                .with_list_parse_key("web.authentication.allowed_ws_origins")
                .with_list_parse_key("web.tls.dns_names")
                .with_list_parse_key("web.tls.ip_addresses")
                .with_list_parse_key("web.cors.whitelist.methods")
                .with_list_parse_key("web.cors.whitelist.headers")
                .with_list_parse_key("web.cors.whitelist.expose_headers"),
        );
        let mut inner: Inner = builder.build()?.try_deserialize()?;
        let paths = RuntimePaths::capture(&inner.general.runtime_dir)?;
        inner.db.sqlite.path = paths.resolve(PathBuf::from(DATA_DIR).join(&inner.db.sqlite.path));
        inner.general.southward.validate_ingress_limits()?;
        inner.general.northward.validate_event_limits()?;
        NorthwardEventQueueLimit(inner.general.northward.queue_capacity()).validate()?;
        inner.general.northward.extension_store.validate()?;
        inner.general.control.validate()?;
        inner.logging.file_writer.validate()?;
        inner.general.engineering.validate()?;
        inner.general.commissioning.validate()?;
        inner.general.engineering.asset_dir = paths.resolve(&inner.general.engineering.asset_dir);
        inner.general.native_libraries.validate()?;
        inner.general.capabilities.validate()?;
        inner.general.runtime.validate(&inner.web)?;
        inner.general.network_probe.validate()?;
        inner.general.network_status.validate()?;
        inner.general.network_service.validate()?;
        inner.general.network_probe.intent_path =
            paths.resolve(&inner.general.network_probe.intent_path);
        inner.general.network_service.intent_path =
            paths.resolve(&inner.general.network_service.intent_path);
        inner.general.network_bus.validate()?;
        inner
            .web
            .authentication
            .validate(&inner.web.jwt)
            .map_err(|err| NGError::ConfigurationError(err.to_string()))?;
        inner.web.ui.validate()?;
        inner.web.tls.validate(inner.web.port)?;
        match &mut inner.web.tls {
            WebTls::Disabled => {}
            WebTls::Provided(tls) => {
                tls.certificate = paths.resolve(&tls.certificate);
                tls.private_key = paths.resolve(&tls.private_key);
            }
            WebTls::Managed(tls) => tls.store = paths.resolve(&tls.store),
        }

        inner.web.validate_json_limits()?;
        inner.db.sqlite.validate()?;
        if !(1..=900_000).contains(&inner.general.startup_timeout_ms) {
            return Err(NGError::ConfigurationError(
                "general.startup_timeout_ms must be in 1..=900000".into(),
            ));
        }
        if !(1..=300_000).contains(&inner.general.shutdown_timeout_ms) {
            return Err(NGError::ConfigurationError(
                "general.shutdown_timeout_ms must be in 1..=300000".into(),
            ));
        }
        Ok(Self {
            inner: Arc::new(inner),
            paths,
            config_path: Arc::new(config_path),
        })
    }

    /// Installation paths captured before initialization or command dispatch.
    pub fn paths(&self) -> &RuntimePaths {
        &self.paths
    }

    /// Returns the config path used to load settings (typically `gateway.toml`).
    pub fn config_path(&self) -> &PathBuf {
        &self.config_path
    }
}

/// Atomic runtime setting wrapper for `u64` values.
///
/// # Design
/// - Clone is cheap and shares the same atomic value (`Arc<AtomicU64>`).
/// - Deserializes from a plain integer in config files and env vars.
#[derive(Debug, Clone)]
pub struct AtomicU64Setting(Arc<AtomicU64>);

impl AtomicU64Setting {
    pub fn new(value: u64) -> Self {
        Self(Arc::new(AtomicU64::new(value)))
    }

    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    fn set(&self, value: u64) {
        self.0.store(value, Ordering::Relaxed);
    }
}

impl<'de> Deserialize<'de> for AtomicU64Setting {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let v = u64::deserialize(deserializer)?;
        Ok(Self::new(v))
    }
}

/// Atomic runtime setting wrapper for `usize` values.
#[derive(Debug, Clone)]
pub struct AtomicUsizeSetting(Arc<AtomicUsize>);

impl AtomicUsizeSetting {
    pub fn new(value: usize) -> Self {
        Self(Arc::new(AtomicUsize::new(value)))
    }

    pub fn get(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }

    fn set(&self, value: usize) {
        self.0.store(value, Ordering::Relaxed);
    }
}

impl<'de> Deserialize<'de> for AtomicUsizeSetting {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let v = usize::deserialize(deserializer)?;
        Ok(Self::new(v))
    }
}

/// Canonical snake_case configuration input, separate from the SDK JSON contract.
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct CollectorRetryPolicyInput {
    max_attempts: Option<u32>,
    initial_interval_ms: u64,
    max_interval_ms: u64,
    randomization_factor: f64,
    multiplier: f64,
    max_elapsed_time_ms: Option<u64>,
}

impl Default for CollectorRetryPolicyInput {
    fn default() -> Self {
        let policy = RetryPolicy::default();
        Self {
            max_attempts: policy.max_attempts,
            initial_interval_ms: policy.initial_interval_ms,
            max_interval_ms: policy.max_interval_ms,
            randomization_factor: policy.randomization_factor,
            multiplier: policy.multiplier,
            max_elapsed_time_ms: policy.max_elapsed_time_ms,
        }
    }
}

impl TryFrom<CollectorRetryPolicyInput> for RetryPolicy {
    type Error = DriverError;

    fn try_from(input: CollectorRetryPolicyInput) -> Result<Self, Self::Error> {
        let policy = Self {
            max_attempts: input.max_attempts,
            initial_interval_ms: input.initial_interval_ms,
            max_interval_ms: input.max_interval_ms,
            randomization_factor: input.randomization_factor,
            multiplier: input.multiplier,
            max_elapsed_time_ms: input.max_elapsed_time_ms,
        };
        policy.validate()?;
        Ok(policy)
    }
}

/// Coherent runtime setting wrapper for structured `RetryPolicy`.
/// Uses the official reader-lock strategy; no debt node is created on retirement.
///
/// # Design
/// - Clone is cheap (internally swaps an `Arc<RetryPolicy>`).
/// - Decodes snake_case TOML/env through the checked SDK policy boundary.
#[derive(Debug)]
pub struct RetryPolicySetting(ArcSwapAny<Arc<RetryPolicy>, RwLock<()>>);

impl Default for RetryPolicySetting {
    fn default() -> Self {
        Self(ArcSwapAny::with_strategy(
            Arc::new(RetryPolicy::default()),
            RwLock::new(()),
        ))
    }
}

impl RetryPolicySetting {
    pub fn get(&self) -> RetryPolicy {
        *self.0.load().as_ref()
    }

    fn set(&self, value: RetryPolicy) {
        self.0.store(Arc::new(value));
    }
}

impl Clone for RetryPolicySetting {
    fn clone(&self) -> Self {
        Self(ArcSwapAny::with_strategy(
            self.0.load_full(),
            RwLock::new(()),
        ))
    }
}

impl<'de> Deserialize<'de> for RetryPolicySetting {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let input = CollectorRetryPolicyInput::deserialize(deserializer)?;
        let policy = RetryPolicy::try_from(input).map_err(DeserializeError::custom)?;
        Ok(Self(ArcSwapAny::with_strategy(
            Arc::new(policy),
            RwLock::new(()),
        )))
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Inner {
    #[serde(default)]
    pub general: General,
    #[serde(default)]
    pub logging: Logging,
    #[serde(default)]
    pub web: Web,
    #[serde(default)]
    pub db: Db,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct General {
    /// Original process runtime storage admission, loaded before runtime creation.
    #[serde(default)]
    pub runtime: RuntimeSettings,
    /// Persistent issuer/scope revocation knowledge and owned admission budgets.
    #[serde(default)]
    pub revocation: RevocationLimits,
    /// Offline engineering admission, schema validation and immutable asset budgets.
    #[serde(default)]
    pub engineering: EngineeringSettings,
    /// Startup-only engineering resource limits and trusted isolated routes.
    #[serde(default)]
    pub commissioning: CommissioningSettings,
    /// Startup-only registered observation admission.
    #[serde(default)]
    pub capabilities: CapabilitySettings,
    /// Process-resident native artifact admission limits. These are not RSS limits.
    #[serde(default)]
    pub native_libraries: NativeLibrarySettings,
    /// Native temporary-AP probe deadlines and durable uncertainty fence.
    #[serde(default)]
    pub network_probe: NetworkProbeSettings,
    /// Read-only AP status query deadlines and admitted complete control replies.
    #[serde(default)]
    pub network_status: NetworkStatusSettings,
    /// Startup-only AP native service job/deadline/receive and durable uncertainty limits.
    #[serde(default)]
    pub network_service: NetworkServiceSettings,
    /// Shared native bus admission, authentication and complete wire-message limits.
    #[serde(default)]
    pub network_bus: NetworkBusSettings,
    /// Durable control admission and execution limits; there is no global enable switch.
    #[serde(default)]
    pub control: ControlSettings,
    /// One process startup deadline; late activation can never become ready.
    #[serde(default = "General::startup_timeout_ms_default")]
    pub startup_timeout_ms: u64,
    /// Total gateway shutdown budget; timeout preserves unconfirmed runtime owners.
    #[serde(default = "General::shutdown_timeout_ms_default")]
    pub shutdown_timeout_ms: u64,
    /// Runtime root directory for all relative paths.
    ///
    /// # What this controls
    /// The gateway uses many relative paths by design (e.g. `./data`, `./drivers`, `./plugins`,
    /// `./certs`, `./pki`). This field defines the directory that those relative paths are
    /// resolved from independently of the launching process working directory.
    ///
    /// # Best practice
    /// - Linux packages may use `runtime_dir="."` to select their systemd launch directory.
    /// - Containers/K8s: set an absolute path (e.g. `/var/lib/ng-gateway`) via config or env.
    ///
    /// # Environment override
    /// - `NG__GENERAL__RUNTIME_DIR=/var/lib/ng-gateway`
    #[serde(default = "General::runtime_dir_default")]
    pub runtime_dir: String,
    /// ISO 3166-1 alpha-2 Wi-Fi regulatory country code (e.g. "CN", "US", "JP").
    ///
    /// This is passed to `hostapd` as `country_code` + `ieee80211d=1` when the AP
    /// hotspot is configured. Without a valid country code, the kernel stays in the
    /// "world" regulatory domain where all frequencies are `PASSIVE-SCAN`, potentially
    /// making the AP invisible to nearby devices.
    ///
    /// # Environment override
    /// - `NG__GENERAL__WIFI_COUNTRY_CODE=US`
    #[serde(default = "General::wifi_country_code_default")]
    pub wifi_country_code: String,
    /// Collection engine configuration
    #[serde(default)]
    pub collector: Collector,
    /// Northward manager configuration
    #[serde(default)]
    pub northward: Northward,
    /// Southward communication configuration
    #[serde(default)]
    pub southward: Southward,
}

impl Default for General {
    fn default() -> Self {
        General {
            runtime: RuntimeSettings::default(),
            revocation: RevocationLimits::default(),
            engineering: EngineeringSettings::default(),
            commissioning: CommissioningSettings::default(),
            capabilities: CapabilitySettings::default(),
            native_libraries: NativeLibrarySettings::default(),
            network_probe: NetworkProbeSettings::default(),
            network_status: NetworkStatusSettings::default(),
            network_service: NetworkServiceSettings::default(),
            network_bus: NetworkBusSettings::default(),
            control: ControlSettings::default(),
            startup_timeout_ms: General::startup_timeout_ms_default(),
            shutdown_timeout_ms: General::shutdown_timeout_ms_default(),
            runtime_dir: General::runtime_dir_default(),
            wifi_country_code: General::wifi_country_code_default(),
            collector: Collector::default(),
            northward: Northward::default(),
            southward: Southward::default(),
        }
    }
}

/// Startup-only aggregate admission for explicitly managed process runtime storage.
/// This is independent of request domains and is not a process RSS/stack limit.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RuntimeSettings {
    /// Aggregate of explicitly managed allocations across all categories and generations.
    pub managed_bytes: usize,
    /// Local ceiling for registry/control/task backing, within the managed aggregate.
    pub storage_bytes: usize,
    /// Threads running the host Tokio scheduler.
    pub worker_threads: usize,
    /// Maximum concurrent threads in the host Tokio blocking pool.
    pub max_blocking_threads: usize,
    /// Number of worker threads in each admitted resident plugin runtime.
    pub plugin_worker_threads: u16,
    /// Maximum additional blocking threads in each admitted resident plugin runtime.
    pub plugin_max_blocking_threads: u16,
    /// Reserved plugin runtime slots retained until process exit.
    pub max_plugin_runtimes: u16,
    /// Dedicated threads for bounded synchronous CPU work.
    pub cpu_threads: usize,
    /// Fixed slots for live root owners and retained fault terminals.
    pub supervised_task_limit: usize,
    /// Shared ceiling for managed executor threads, excluding independently measured native clients.
    pub max_executor_threads: u16,
}

impl Default for RuntimeSettings {
    fn default() -> Self {
        let plugins = PluginRuntimeLimits::default();
        Self {
            managed_bytes: 512 * 1024 * 1024,
            storage_bytes: 64 * 1024 * 1024,
            worker_threads: 4,
            max_blocking_threads: 8,
            cpu_threads: 2,
            supervised_task_limit: 32,
            max_executor_threads: 68,
            plugin_worker_threads: plugins.worker_threads,
            plugin_max_blocking_threads: plugins.max_blocking_threads,
            max_plugin_runtimes: plugins.max_runtimes,
        }
    }
}

impl RuntimeSettings {
    /// Reject an invalid policy before constructing any runtime or worker.
    pub fn validate(&self, web: &Web) -> NGResult<()> {
        if self.managed_bytes > isize::MAX as usize || self.managed_bytes < self.storage_bytes {
            return Err(NGError::ConfigurationError(
                "general.runtime.managed_bytes must cover the runtime storage category".into(),
            ));
        }
        if !(1..=isize::MAX as usize).contains(&self.storage_bytes) {
            return Err(NGError::ConfigurationError(
                "general.runtime.storage_bytes must be in 1..=isize::MAX".into(),
            ));
        }
        let required_tasks = ProcessTasks::REQUIRED_RESIDENTS.len();
        if !(required_tasks..=1024).contains(&self.supervised_task_limit) {
            return Err(NGError::ConfigurationError(format!(
                "general.runtime.supervised_task_limit is {}; requires {required_tasks}..=1024",
                self.supervised_task_limit
            )));
        }
        if self.cpu_threads == 0
            || self.worker_threads == 0
            || self.max_blocking_threads == 0
            || web.workers == 0
            || web.worker_max_blocking_threads == 0
        {
            return Err(NGError::ConfigurationError(
                "host and HTTP worker and blocking pool sizes must be positive".into(),
            ));
        }
        let plugins = PluginRuntimeLimits::from(self);
        plugins
            .validate()
            .map_err(|cause| NGError::ConfigurationError(cause.to_string()))?;
        let plugin_threads = (usize::from(plugins.worker_threads)
            + usize::from(plugins.max_blocking_threads))
        .checked_mul(usize::from(plugins.max_runtimes));
        // Actix and each admitted plugin own independent blocking pools.
        let required = web
            .worker_max_blocking_threads
            .checked_add(1)
            .and_then(|per_worker| web.workers.checked_mul(per_worker))
            .and_then(|threads| threads.checked_add(self.worker_threads))
            .and_then(|threads| threads.checked_add(self.max_blocking_threads))
            .and_then(|threads| threads.checked_add(self.cpu_threads))
            .and_then(|threads| threads.checked_add(plugin_threads?));
        if required.is_none_or(|threads| threads > usize::from(self.max_executor_threads)) {
            return Err(NGError::ConfigurationError(
                "managed executor threads exceed general.runtime.max_executor_threads".into(),
            ));
        }
        Ok(())
    }
}

impl From<&RuntimeSettings> for PluginRuntimeLimits {
    fn from(settings: &RuntimeSettings) -> Self {
        Self {
            max_runtimes: settings.max_plugin_runtimes,
            worker_threads: settings.plugin_worker_threads,
            max_blocking_threads: settings.plugin_max_blocking_threads,
        }
    }
}

/// Observational admission is independent of telemetry and physical control queues.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct CapabilitySettings {
    /// Queued, active and uncollected responses share this operation count.
    pub max_pending: usize,
    /// Encoded input plus reserved output bytes share this boundary.
    pub max_pending_bytes: usize,
}
impl Default for CapabilitySettings {
    fn default() -> Self {
        Self {
            max_pending: 8,
            max_pending_bytes: 16 * 1024 * 1024,
        }
    }
}
impl CapabilitySettings {
    /// Reject invalid admission arithmetic before accepting HTTP work.
    pub fn validate(&self) -> NGResult<()> {
        if !(1..=64).contains(&self.max_pending)
            || !(1024..=u32::MAX as usize).contains(&self.max_pending_bytes)
        {
            return Err(NGError::ConfigurationError(
                "invalid general.capabilities admission limits".into(),
            ));
        }
        Ok(())
    }
}

/// Startup-only limits for complete offline engineering jobs and durable assets.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct EngineeringSettings {
    /// Private immutable source directory, relative to the runtime root when needed.
    pub asset_dir: PathBuf,
    /// Absolute Linux resource-limit launcher applied before exec of the validator.
    pub prlimit_path: PathBuf,
    /// Maximum owned jobs; each job retains its slot through cleanup and join.
    pub max_jobs: usize,
    /// Maximum retained models in the content-addressed memory cache.
    pub max_cached_models: usize,
    /// Shared logical model allocation budget, retained through the last model owner.
    pub model_pool_bytes: usize,
    /// Original and canonical UTF-8 byte bound for one source document.
    pub max_input_bytes: usize,
    /// Per-model logical allocation reservation; not a process RSS promise.
    pub max_model_bytes: usize,
    /// Absolute request lifetime including parsing, validation and publication.
    pub request_timeout_ms: u64,
    /// Child-validation lifetime; expiration must kill, reap and close its pipes.
    pub validator_timeout_ms: u64,
    /// Aggregate stdout/stderr byte bound; excess output rejects the job.
    pub max_diagnostic_bytes: usize,
    /// Heap allocation ceiling enforced by the isolated Rust XSD worker.
    pub validator_heap_bytes: u64,
    /// Linux RLIMIT_AS ceiling including code, mappings, libraries and heap.
    pub validator_address_space_bytes: u64,
    /// Maximum immutable catalog assets, including unused imported sources.
    pub max_assets: usize,
    /// Original source bytes allowed on disk, independent of in-flight/model budgets.
    pub max_asset_bytes: u64,
    /// Maximum items in one source-selection page.
    pub max_preview_page: usize,
    /// Conservative JSON byte budget for one browsed page, charged before allocation.
    pub max_browse_bytes: usize,
    /// Cumulative compact index/result descriptors per retained comparison job.
    pub max_comparison_items: usize,
    /// Logical scratch admission per comparison, independent of resident models and page output.
    pub max_comparison_bytes: usize,
    /// Semantic traversal bound including native selectors and source string comparisons.
    pub max_comparison_work: usize,
    /// Cumulative NSD compilation and source relationship/type work per admitted job.
    pub max_source_work: usize,
    /// Independent scratch and retained-output byte ceiling for one source preflight.
    pub max_source_bytes: usize,
    /// Maximum complete point/report intents in one engineering proposal.
    pub max_mapping_points: usize,
    /// Retained complete proposal bytes, independently admitted from browse pages.
    pub max_mapping_bytes: usize,
    /// Maximum retained source/revision publication records across all channels.
    pub max_publications: usize,
    /// Logical durable publication charge, including complete reviewed request bytes.
    pub max_publication_bytes: u64,
}

impl Default for EngineeringSettings {
    fn default() -> Self {
        Self {
            asset_dir: PathBuf::from(DATA_DIR).join("engineering"),
            prlimit_path: PathBuf::from("/usr/bin/prlimit"),
            max_jobs: 2,
            max_cached_models: 8,
            model_pool_bytes: 256 * 1024 * 1024,
            max_input_bytes: 16 * 1024 * 1024,
            max_model_bytes: 64 * 1024 * 1024,
            request_timeout_ms: 15_000,
            validator_timeout_ms: 8_000,
            max_diagnostic_bytes: 16 * 1024,
            validator_heap_bytes: 128 * 1024 * 1024,
            validator_address_space_bytes: 256 * 1024 * 1024,
            max_assets: 128,
            max_asset_bytes: 256 * 1024 * 1024,
            max_preview_page: 64,
            max_browse_bytes: 256 * 1024,
            max_comparison_items: 1_000_000,
            max_comparison_bytes: 16 * 1024 * 1024,
            max_comparison_work: 4 * 1024 * 1024,
            max_source_work: 1024 * 1024,
            max_source_bytes: 16 * 1024 * 1024,
            max_mapping_points: 8192,
            max_mapping_bytes: 16 * 1024 * 1024,
            max_publications: 16384,
            max_publication_bytes: 256 * 1024 * 1024,
        }
    }
}

impl EngineeringSettings {
    /// Validate arithmetic, process boundaries and storage admission before startup.
    pub fn validate(&self) -> NGResult<()> {
        EngineeringAdmissionQuotaLimits::from(self).validate()?;
        EngineeringAssetQuotaLimits::from(self).validate()?;
        EngineeringBrowseQuotaLimits::from(self).validate()?;
        EngineeringComparisonQuotaLimits::from(self).validate()?;
        EngineeringMappingQuotaLimits::from(self).validate()?;
        EngineeringPublicationQuotaLimits::from(self).validate()?;
        EngineeringSourceQuotaLimits::from(self).validate()?;
        EngineeringValidatorQuotaLimits::from(self).validate()?;
        if self.asset_dir.as_os_str().is_empty()
            || !self.prlimit_path.is_absolute()
            || [
                self.max_input_bytes,
                self.max_browse_bytes,
                self.max_mapping_bytes,
                self.max_source_bytes,
            ]
            .into_iter()
            .any(|bytes| {
                bytes
                    .checked_mul(self.max_jobs)
                    .is_none_or(|pool| pool > Semaphore::MAX_PERMITS)
            })
        {
            return Err(NGError::ConfigurationError(
                "invalid general.engineering resource or path limits".into(),
            ));
        }
        Ok(())
    }
}

/// Per-request and isolated Rust XSD worker resource policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EngineeringValidatorQuotaLimits {
    /// Absolute engineering request lifetime, including work outside validation.
    pub request_timeout_ms: u64,
    /// Maximum lifetime of the validator child before cleanup and reap.
    pub validator_timeout_ms: u64,
    /// Shared ceiling for captured stdout and stderr.
    pub max_diagnostic_bytes: usize,
    /// Configured allocation ceiling for the trusted validator.
    pub validator_heap_bytes: u64,
    /// Configured address-space ceiling used by the Linux launcher.
    pub validator_address_space_bytes: u64,
}

impl From<&EngineeringSettings> for EngineeringValidatorQuotaLimits {
    fn from(settings: &EngineeringSettings) -> Self {
        Self {
            request_timeout_ms: settings.request_timeout_ms,
            validator_timeout_ms: settings.validator_timeout_ms,
            max_diagnostic_bytes: settings.max_diagnostic_bytes,
            validator_heap_bytes: settings.validator_heap_bytes,
            validator_address_space_bytes: settings.validator_address_space_bytes,
        }
    }
}

impl EngineeringValidatorQuotaLimits {
    /// The original portable engineering lifetime ceiling in milliseconds.
    pub const MAX_TIMEOUT_MS: u64 = 300_000;
    /// The original maximum total diagnostic capture size.
    pub const MAX_DIAGNOSTIC_BYTES: usize = xsd_wire::MAX_DIAGNOSTIC_BYTES;
    /// The configured and editable worker heap share one ceiling.
    pub const MAX_HEAP_BYTES: u64 = xsd_wire::MAX_HEAP_BYTES;

    /// Enforce the same worker bounds at startup and when editing its quota.
    pub fn validate(self) -> NGResult<()> {
        if !(1..=Self::MAX_TIMEOUT_MS).contains(&self.request_timeout_ms)
            || !(1..=self.request_timeout_ms).contains(&self.validator_timeout_ms)
            || !(1..=Self::MAX_DIAGNOSTIC_BYTES).contains(&self.max_diagnostic_bytes)
            || !(1..=Self::MAX_HEAP_BYTES).contains(&self.validator_heap_bytes)
            || self.validator_address_space_bytes < self.validator_heap_bytes
        {
            return Err(NGError::ConfigurationError(
                "invalid engineering request or XSD validator resource limits".into(),
            ));
        }
        Ok(())
    }
}

/// Original engineering upload limit and durable asset admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EngineeringAssetQuotaLimits {
    /// Maximum raw and canonical bytes of one newly imported original.
    pub max_input_bytes: usize,
    /// Maximum distinct durable original assets.
    pub max_assets: usize,
    /// Maximum logical durable original bytes in the catalog.
    pub max_asset_bytes: u64,
}

impl From<&EngineeringSettings> for EngineeringAssetQuotaLimits {
    fn from(settings: &EngineeringSettings) -> Self {
        Self {
            max_input_bytes: settings.max_input_bytes,
            max_assets: settings.max_assets,
            max_asset_bytes: settings.max_asset_bytes,
        }
    }
}

impl EngineeringAssetQuotaLimits {
    /// The original portable bound for a complete newly admitted input.
    pub const MAX_INPUT_BYTES: usize = xsd_wire::MAX_INPUT_BYTES;
    /// The original hard ceiling on the number of retained catalog records.
    pub const MAX_ASSETS: usize = 100_000;

    /// Validate the original cross-field relationship before saving or creating an owner.
    pub fn validate(self) -> NGResult<()> {
        if !(1..=Self::MAX_INPUT_BYTES).contains(&self.max_input_bytes)
            || !(1..=Self::MAX_ASSETS).contains(&self.max_assets)
            || self.max_asset_bytes < self.max_input_bytes as u64
        {
            return Err(NGError::ConfigurationError(
                "invalid engineering asset count or bytes; durable capacity must cover one original input".into(),
            ));
        }
        Ok(())
    }
}

/// Installed bounds shared by engineering preview, browse and comparison output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EngineeringBrowseQuotaLimits {
    /// Maximum records selected by one page request.
    pub max_preview_page: usize,
    /// Maximum output bytes reserved for one page.
    pub max_browse_bytes: usize,
}

impl From<&EngineeringSettings> for EngineeringBrowseQuotaLimits {
    fn from(settings: &EngineeringSettings) -> Self {
        Self {
            max_preview_page: settings.max_preview_page,
            max_browse_bytes: settings.max_browse_bytes,
        }
    }
}

impl EngineeringBrowseQuotaLimits {
    /// Maximum supported count in an original engineering page.
    pub const MAX_PAGE_ITEMS: usize = 256;
    /// Minimum encoded page reservation.
    pub const MIN_PAGE_BYTES: usize = 4096;
    /// Maximum encoded page reservation.
    pub const MAX_PAGE_BYTES: usize = 1024 * 1024;

    /// Check the same page bounds for startup settings and quota edits.
    pub fn validate(self) -> NGResult<()> {
        if !(1..=Self::MAX_PAGE_ITEMS).contains(&self.max_preview_page)
            || !(Self::MIN_PAGE_BYTES..=Self::MAX_PAGE_BYTES).contains(&self.max_browse_bytes)
        {
            return Err(NGError::ConfigurationError(
                "invalid general.engineering resource or path limits".into(),
            ));
        }
        Ok(())
    }
}

/// Installed bounds for complete engineering mappings and publication preparation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EngineeringMappingQuotaLimits {
    /// Maximum point or report intents admitted in one mapping.
    pub max_mapping_points: usize,
    /// Per-operation mapping result and publication snapshot reservation.
    pub max_mapping_bytes: usize,
}

impl From<&EngineeringSettings> for EngineeringMappingQuotaLimits {
    fn from(settings: &EngineeringSettings) -> Self {
        Self {
            max_mapping_points: settings.max_mapping_points,
            max_mapping_bytes: settings.max_mapping_bytes,
        }
    }
}

impl EngineeringMappingQuotaLimits {
    /// Maximum point and report intents admitted by the original policy.
    pub const MAX_POINTS: usize = 65_536;
    /// Minimum original mapping reservation.
    pub const MIN_BYTES: usize = 4096;
    /// Maximum original mapping reservation.
    pub const MAX_BYTES: usize = 64 * 1024 * 1024;

    /// Check the installed native policy and the exact settings editor bounds.
    pub fn validate(self) -> NGResult<()> {
        if !(1..=Self::MAX_POINTS).contains(&self.max_mapping_points)
            || !(Self::MIN_BYTES..=Self::MAX_BYTES).contains(&self.max_mapping_bytes)
        {
            return Err(NGError::ConfigurationError(
                "invalid general.engineering resource or path limits".into(),
            ));
        }
        Ok(())
    }
}

/// Original per-job SCL versus MMS comparison bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EngineeringComparisonQuotaLimits {
    /// Descriptor count reserved while comparing both complete sources.
    pub max_comparison_items: usize,
    /// Scratch bytes including admitted documentary applicability.
    pub max_comparison_bytes: usize,
    /// Cumulative native and documentary semantic work.
    pub max_comparison_work: usize,
}

impl From<&EngineeringSettings> for EngineeringComparisonQuotaLimits {
    fn from(settings: &EngineeringSettings) -> Self {
        Self {
            max_comparison_items: settings.max_comparison_items,
            max_comparison_bytes: settings.max_comparison_bytes,
            max_comparison_work: settings.max_comparison_work,
        }
    }
}

impl EngineeringComparisonQuotaLimits {
    /// Largest accepted comparison descriptor count.
    pub const MAX_ITEMS: usize = 1_000_000;
    /// Smallest accepted comparison scratch capacity.
    pub const MIN_BYTES: usize = 4096;
    /// Largest accepted comparison scratch capacity.
    pub const MAX_BYTES: usize = 64 * 1024 * 1024;
    /// Largest accepted comparison semantic work allowance.
    pub const MAX_WORK: usize = 64 * 1024 * 1024;

    /// Validate the same independent bounds for startup and persisted quota intents.
    pub fn validate(&self) -> NGResult<()> {
        if !(1..=Self::MAX_ITEMS).contains(&self.max_comparison_items)
            || !(Self::MIN_BYTES..=Self::MAX_BYTES).contains(&self.max_comparison_bytes)
            || !(1..=Self::MAX_WORK).contains(&self.max_comparison_work)
        {
            return Err(NGError::ConfigurationError(
                "invalid general.engineering comparison descriptor, scratch or work limits".into(),
            ));
        }
        Ok(())
    }
}

/// Original durable engineering publication limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EngineeringPublicationQuotaLimits {
    /// Maximum number of stored publication revisions.
    pub max_publications: usize,
    /// Maximum total logical byte charge of stored publication records.
    pub max_publication_bytes: u64,
}

impl From<&EngineeringSettings> for EngineeringPublicationQuotaLimits {
    fn from(settings: &EngineeringSettings) -> Self {
        Self {
            max_publications: settings.max_publications,
            max_publication_bytes: settings.max_publication_bytes,
        }
    }
}

impl EngineeringPublicationQuotaLimits {
    /// Original maximum count that can enter the SQLite predicate.
    pub const MAX_PUBLICATIONS: usize = 1_000_000;
    /// Original minimum durable byte allowance.
    pub const MIN_BYTES: u64 = 4096;
    /// Maximum exactly representable by the SQLite integer charge.
    pub const MAX_BYTES: u64 = i64::MAX as u64;

    /// Verify one exact policy for the writer and startup comparison.
    pub fn validate(&self) -> NGResult<()> {
        if !(1..=Self::MAX_PUBLICATIONS).contains(&self.max_publications)
            || !(Self::MIN_BYTES..=Self::MAX_BYTES).contains(&self.max_publication_bytes)
        {
            return Err(NGError::ConfigurationError(
                "invalid durable engineering publication limits".into(),
            ));
        }
        Ok(())
    }
}

/// Original per-job source compilation and preflight bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EngineeringSourceQuotaLimits {
    /// Maximum semantic work for a complete NSD compilation or source preflight.
    pub max_source_work: usize,
    /// Maximum scratch and retained-output bytes for one source preflight.
    pub max_source_bytes: usize,
}

impl From<&EngineeringSettings> for EngineeringSourceQuotaLimits {
    fn from(settings: &EngineeringSettings) -> Self {
        Self {
            max_source_work: settings.max_source_work,
            max_source_bytes: settings.max_source_bytes,
        }
    }
}

impl EngineeringSourceQuotaLimits {
    /// Maximum source work under the original settings contract.
    pub const MAX_WORK: usize = 64 * 1024 * 1024;
    /// Minimum source preflight allowance.
    pub const MIN_BYTES: usize = 4096;
    /// Maximum source preflight allowance.
    pub const MAX_BYTES: usize = 64 * 1024 * 1024;

    /// Enforce the same per-job limits for startup and the settings editor.
    pub fn validate(&self) -> NGResult<()> {
        if !(1..=Self::MAX_WORK).contains(&self.max_source_work)
            || !(Self::MIN_BYTES..=Self::MAX_BYTES).contains(&self.max_source_bytes)
        {
            return Err(NGError::ConfigurationError(
                "Invalid general.engineering source work or scratch limits".into(),
            ));
        }
        Ok(())
    }
}

/// Original job, cache and model settings editable through the startup quota policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EngineeringAdmissionQuotaLimits {
    /// Actual simultaneous original jobs.
    pub max_jobs: usize,
    /// Cached graph entries independent of external readers.
    pub max_cached_models: usize,
    /// Total original model and construction allowance.
    pub model_pool_bytes: usize,
    /// Complete bytes reserved for a single model or construction.
    pub max_model_bytes: usize,
}

impl From<&EngineeringSettings> for EngineeringAdmissionQuotaLimits {
    fn from(settings: &EngineeringSettings) -> Self {
        Self {
            max_jobs: settings.max_jobs,
            max_cached_models: settings.max_cached_models,
            model_pool_bytes: settings.model_pool_bytes,
            max_model_bytes: settings.max_model_bytes,
        }
    }
}

impl EngineeringAdmissionQuotaLimits {
    /// Original maximum job concurrency.
    pub const MAX_JOBS: usize = 16;
    /// Original maximum number of cached graph entries.
    pub const MAX_CACHED_MODELS: usize = 1024;
    /// Original constructor's compatible model pool limit.
    pub const MAX_POOL_BYTES: usize = if Semaphore::MAX_PERMITS < u32::MAX as usize {
        Semaphore::MAX_PERMITS
    } else {
        u32::MAX as usize
    };
    /// Original individual graph construction ceiling.
    pub const MAX_MODEL_BYTES: usize = 512 * 1024 * 1024;

    /// Check the same constructor arithmetic before a startup policy is persisted.
    pub fn validate(&self) -> NGResult<()> {
        if !(1..=Self::MAX_JOBS).contains(&self.max_jobs)
            || !(1..=Self::MAX_CACHED_MODELS).contains(&self.max_cached_models)
            || !(1..=Self::MAX_MODEL_BYTES).contains(&self.max_model_bytes)
            || self.model_pool_bytes < self.max_model_bytes
            || self.model_pool_bytes > Self::MAX_POOL_BYTES
        {
            return Err(NGError::ConfigurationError(
                "invalid general.engineering resource or path limits".into(),
            ));
        }
        Ok(())
    }
}

/// Startup limits shared by all native driver/plugin loads and metadata probes.
/// Successfully mapped images remain resident until process exit, including
/// rejected ABI probes, because foreign initialization may already have run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct NativeLibrarySettings {
    /// Maximum distinct resident artifact digests, including admitted loads.
    pub max_images: usize,
    /// Sum of admitted artifact file lengths; not a bound on native heaps/RSS.
    pub max_total_bytes: u64,
    /// Largest single native artifact accepted for snapshotting or loading.
    pub max_image_bytes: u64,
    /// Bound on blocking snapshot/hash/dlopen operations in progress.
    pub max_concurrent_loads: usize,
}

impl Default for NativeLibrarySettings {
    fn default() -> Self {
        Self {
            max_images: 64,
            max_total_bytes: 512 * 1024 * 1024,
            max_image_bytes: 128 * 1024 * 1024,
            max_concurrent_loads: 2,
        }
    }
}

impl From<&NativeLibrarySettings> for NativeImageLimits {
    fn from(value: &NativeLibrarySettings) -> Self {
        Self {
            max_images: value.max_images,
            max_total_bytes: value.max_total_bytes,
            max_image_bytes: value.max_image_bytes,
            max_concurrent_loads: value.max_concurrent_loads,
        }
    }
}

impl NativeLibrarySettings {
    /// Validate the same admission policy used by the shared native owner.
    pub fn validate(&self) -> NGResult<()> {
        NativeImageLimits::from(self)
            .validate()
            .map_err(|error| NGError::ConfigurationError(error.to_string()))
    }
}

/// Limits for the existing Linux capability probe, independent of physical-radio qualification.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct NetworkProbeSettings {
    /// Business time is measured from the original request/startup entry, never from a retry.
    pub timeout_ms: u64,
    /// Preaccepted cleanup may retire only this probe's confirmed wireless-device identity.
    pub cleanup_timeout_ms: u64,
    /// An unresolved intent blocks later probes, including after process restart.
    pub intent_path: PathBuf,
}

impl Default for NetworkProbeSettings {
    fn default() -> Self {
        Self {
            timeout_ms: 10_000,
            cleanup_timeout_ms: 2_000,
            intent_path: "data/network-capability-probe.intent".into(),
        }
    }
}

impl NetworkProbeSettings {
    /// Reject unbounded waits and unusable paths before the platform service is constructed.
    pub fn validate(&self) -> NGResult<()> {
        if !(1..=300_000).contains(&self.timeout_ms)
            || !(1..=30_000).contains(&self.cleanup_timeout_ms)
            || self.intent_path.as_os_str().is_empty()
            || self.intent_path.as_os_str().as_encoded_bytes().contains(&0)
        {
            return Err(NGError::ConfigurationError(
                "general.network_probe requires timeout_ms in 1..=300000, cleanup_timeout_ms in 1..=30000 and a nonempty NUL-free intent_path".into(),
            ));
        }
        Ok(())
    }
}

/// Startup-only limits for the real read-only hostapd status operation.
#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(default)]
pub struct NetworkStatusSettings {
    /// Total query time starts at the original request/startup entry, never at each station.
    pub timeout_ms: u64,
    /// A complete datagram must fit this admitted receiver; oversized replies are refused.
    pub max_response_bytes: usize,
}

impl Default for NetworkStatusSettings {
    fn default() -> Self {
        Self {
            timeout_ms: 30_000,
            max_response_bytes: 4096,
        }
    }
}

impl NetworkStatusSettings {
    /// Reject unbounded work and invalid receiving limits before the platform is activated.
    pub fn validate(&self) -> NGResult<()> {
        if !(1..=300_000).contains(&self.timeout_ms)
            || !(1..=1_048_576).contains(&self.max_response_bytes)
        {
            return Err(NGError::ConfigurationError(
                "general.network_status requires timeout_ms in 1..=300000 and max_response_bytes in 1..=1048576".into(),
            ));
        }
        Ok(())
    }
}

/// Startup-only native AP service operation and accepted recovery capacities.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct NetworkServiceSettings {
    /// One deadline begins at the original request/startup entry, before enqueue or authentication.
    pub timeout_ms: u64,
    /// Accepted compensation shares one grace period captured before a possible native send.
    pub cleanup_timeout_ms: u64,
    /// A complete native reply/event must fit before any business decode or text copy.
    pub max_response_bytes: usize,
    /// Fixed receiving capacity for early/unrelated job completions, independent of RSS.
    pub max_pending_events: usize,
    /// Durable control uncertainty prevents automatic replay after process restart.
    pub intent_path: PathBuf,
}

impl Default for NetworkServiceSettings {
    fn default() -> Self {
        Self {
            timeout_ms: 30_000,
            cleanup_timeout_ms: 5_000,
            max_response_bytes: 65_536,
            max_pending_events: 16,
            intent_path: "data/network-ap-service.intent".into(),
        }
    }
}

impl NetworkServiceSettings {
    /// Reject an unbounded receiver/work domain before platform activation.
    pub fn validate(&self) -> NGResult<()> {
        if !(1..=300_000).contains(&self.timeout_ms)
            || !(1..=30_000).contains(&self.cleanup_timeout_ms)
            || !(256..=1_048_576).contains(&self.max_response_bytes)
            || !(1..=64).contains(&self.max_pending_events)
            || self.intent_path.as_os_str().is_empty()
            || self.intent_path.as_os_str().as_encoded_bytes().contains(&0)
            || self.intent_path.as_os_str().len() > 4096
        {
            return Err(NGError::ConfigurationError("general.network_service requires bounded timeout_ms, cleanup_timeout_ms, response/event capacities and a nonempty NUL-free intent_path of at most4096 bytes".into()));
        }
        Ok(())
    }
}

/// Startup-only limits for the single shared NetworkManager/systemd bus connection.
#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct NetworkBusSettings {
    /// Connecting and authenticating share the original startup deadline.
    pub connect_timeout_ms: u64,
    /// Failed startup and first stop retain one bounded native socket-retirement wait.
    pub shutdown_timeout_ms: u64,
    /// A declared complete frame must fit before zbus allocates its body.
    pub max_message_bytes: usize,
    /// Total bytes received during authentication, including any initial frame prefix.
    pub max_auth_bytes: usize,
    /// Capacity of the connection's main incoming queue; filtered queues have their own limits.
    pub max_queued_messages: usize,
    /// Accepted Unix descriptors per complete message; native ancillary delivery capacity is separate.
    pub max_message_fds: usize,
}

impl Default for NetworkBusSettings {
    fn default() -> Self {
        Self {
            connect_timeout_ms: 30_000,
            shutdown_timeout_ms: 5_000,
            max_message_bytes: 1_048_576,
            max_auth_bytes: 4096,
            max_queued_messages: 16,
            max_message_fds: 16,
        }
    }
}

impl NetworkBusSettings {
    /// Refuse unbounded native input before connecting or allocating receiving storage.
    pub fn validate(&self) -> NGResult<()> {
        if !(1..=300_000).contains(&self.connect_timeout_ms)
            || !(1..=30_000).contains(&self.shutdown_timeout_ms)
            || !(256..=16_777_216).contains(&self.max_message_bytes)
            || !(256..=65_536).contains(&self.max_auth_bytes)
            || !(1..=64).contains(&self.max_queued_messages)
            || !(1..=64).contains(&self.max_message_fds)
        {
            return Err(NGError::ConfigurationError(
                "general.network_bus requires bounded connection/retirement deadlines, complete frame/authentication bytes, queue slots and Unix descriptors".into(),
            ));
        }
        Ok(())
    }
}

/// Delivery receipts are charged independently of accepted control operations.
/// Refusals must not consume the last registration receipt.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct BrokerLimits {
    pub registrations: u32,
    pub registration_bytes: u64,
    pub refusals: u32,
    pub refusal_bytes: u64,
    pub redeliveries: u32,
    pub retention_ms: u64,
    pub maximum_age_ms: u64,
    pub future_skew_ms: u64,
}

impl Default for BrokerLimits {
    fn default() -> Self {
        Self {
            registrations: 100_000,
            registration_bytes: 128 * 1024 * 1024,
            refusals: 10_000,
            refusal_bytes: 16 * 1024 * 1024,
            redeliveries: 64,
            retention_ms: 604_800_000,
            maximum_age_ms: 86_400_000,
            future_skew_ms: 30_000,
        }
    }
}

impl BrokerLimits {
    /// Reject an unprotected expiry interval or storage counter overflow.
    pub fn validate(self) -> NGResult<()> {
        if self.registrations == 0
            || self.refusals == 0
            || self.redeliveries == 0
            || !(256..=i64::MAX as u64).contains(&self.registration_bytes)
            || !(256..=i64::MAX as u64).contains(&self.refusal_bytes)
            || self.maximum_age_ms == 0
            || self.retention_ms > i64::MAX as u64
            || self
                .maximum_age_ms
                .checked_add(self.future_skew_ms)
                .is_none_or(|age| age >= self.retention_ms)
        {
            return Err(NGError::ConfigurationError(
                "invalid broker receipt capacity or retention window".into(),
            ));
        }
        Ok(())
    }
}

/// Startup limits for the shared control coordinator and retained audit.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ControlSettings {
    /// Authenticated inbound broker admission and refusal windows.
    pub broker: BrokerLimits,
    /// Short-lived validation and idempotency lookup admission, independent of active operations.
    pub max_preflight: usize,
    /// Serialized input budget retained by short-lived preflight work.
    pub max_preflight_bytes: usize,
    pub max_pending: usize,
    pub max_pending_bytes: usize,
    pub max_request_bytes: u64,
    pub max_operations: u64,
    pub max_retained_bytes: u64,
    pub max_event_bytes: u64,
    pub max_json_depth: usize,
    pub max_json_nodes: usize,
    pub max_footprints: usize,
    pub max_binding_bytes: u64,
    pub default_timeout_ms: u64,
    pub max_timeout_ms: u64,
    pub persistence_retry_ms: u64,
    pub persistence_max_attempts: usize,
}

impl Default for ControlSettings {
    fn default() -> Self {
        Self {
            broker: BrokerLimits::default(),
            max_preflight: 32,
            max_preflight_bytes: 2 * 1024 * 1024,
            max_pending: 64,
            max_pending_bytes: 16 * 1024 * 1024,
            max_request_bytes: 64 * 1024,
            max_operations: 100_000,
            max_retained_bytes: 512 * 1024 * 1024,
            max_event_bytes: 16 * 1024,
            max_json_depth: 32,
            max_json_nodes: 8192,
            max_footprints: 64,
            max_binding_bytes: 16 * 1024,
            default_timeout_ms: 10_000,
            max_timeout_ms: 120_000,
            persistence_retry_ms: 1000,
            persistence_max_attempts: 3,
        }
    }
}

impl ControlSettings {
    pub fn validate(&self) -> NGResult<()> {
        self.broker.validate()?;
        ControlAdmissionQuotaLimits::from(self).validate()?;
        if self.max_operations == 0
            || self.max_operations > i64::MAX as u64
            || self.max_retained_bytes == 0
            || self.max_retained_bytes > i64::MAX as u64
            || self.max_event_bytes == 0
            || self.max_event_bytes > self.max_retained_bytes
            || self.max_request_bytes > self.max_retained_bytes
            || !(1..=64).contains(&self.max_json_depth)
            || self.max_json_nodes == 0
            || self.max_footprints == 0
            || self.max_footprints > 1024
            || self.max_binding_bytes == 0
            || self.max_binding_bytes > self.max_request_bytes
            || self.default_timeout_ms == 0
            || self.default_timeout_ms > self.max_timeout_ms
            || self.max_timeout_ms > 300_000
            || !(1..=60_000).contains(&self.persistence_retry_ms)
            || !(1..=16).contains(&self.persistence_max_attempts)
        {
            return Err(NGError::ConfigurationError(
                "Invalid bounded control, audit or deadline settings".into(),
            ));
        }
        Ok(())
    }
}

/// Admission limits and the captured request-size contract of the original coordinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ControlAdmissionQuotaLimits {
    /// Maximum simultaneous preflight operations.
    pub max_preflight: usize,
    /// Aggregate logical preflight byte reservations.
    pub max_preflight_bytes: usize,
    /// Maximum simultaneous original control executions.
    pub max_pending: usize,
    /// Aggregate logical bytes reserved by original control execution owners.
    pub max_pending_bytes: usize,
    /// Original request reservation used by both stages.
    pub max_request_bytes: u64,
}

impl From<&ControlSettings> for ControlAdmissionQuotaLimits {
    fn from(settings: &ControlSettings) -> Self {
        Self {
            max_preflight: settings.max_preflight,
            max_preflight_bytes: settings.max_preflight_bytes,
            max_pending: settings.max_pending,
            max_pending_bytes: settings.max_pending_bytes,
            max_request_bytes: settings.max_request_bytes,
        }
    }
}

impl ControlAdmissionQuotaLimits {
    /// Existing control admission arithmetic bound on this target.
    pub const MAX: usize = if Semaphore::MAX_PERMITS < u32::MAX as usize {
        Semaphore::MAX_PERMITS
    } else {
        u32::MAX as usize
    };

    /// Validate both stage limits and their shared original request reservation.
    pub fn validate(&self) -> NGResult<()> {
        if [
            self.max_preflight,
            self.max_preflight_bytes,
            self.max_pending,
            self.max_pending_bytes,
        ]
        .into_iter()
        .any(|limit| !(1..=Self::MAX).contains(&limit))
            || self.max_request_bytes == 0
            || self.max_request_bytes > self.max_preflight_bytes.min(self.max_pending_bytes) as u64
        {
            return Err(NGError::ConfigurationError(
                "Invalid bounded control, audit or deadline settings".into(),
            ));
        }
        Ok(())
    }

    /// Required registry slots for both actual stages.
    pub fn task_capacity(self) -> NGResult<usize> {
        self.max_pending
            .checked_add(self.max_preflight)
            .ok_or_else(|| NGError::ConfigurationError("control registry layout overflow".into()))
    }
}

impl From<&ControlSettings> for ControlCapacity {
    fn from(settings: &ControlSettings) -> Self {
        Self {
            max_operations: settings.max_operations,
            max_bytes: settings.max_retained_bytes,
            max_event_bytes: settings.max_event_bytes,
            max_request_bytes: settings.max_request_bytes,
            max_json_depth: settings.max_json_depth,
            max_json_nodes: settings.max_json_nodes,
            max_footprints: settings.max_footprints,
            max_binding_bytes: settings.max_binding_bytes,
        }
    }
}

/// Top-level logging configuration.
///
/// This matches the design doc structure:
/// - `[logging.control]`: log-level override runtime knobs
/// - `[logging.output]`: output pipeline configuration (format/file/rotation/retention)
/// - `[logging.cleanup]`: auto-clean task controls
#[derive(Debug, Clone, Deserialize, Default)]
pub struct Logging {
    /// Startup-only file writer admission and descriptor policy.
    #[serde(default)]
    pub file_writer: FileLogLimits,
    #[serde(default)]
    pub control: LoggingControl,
    #[serde(default)]
    pub output: LoggingOutputSetting,
    #[serde(default)]
    pub cleanup: LoggingCleanupSetting,
}

/// Limits of one run's asynchronous split-file output. Counts include in-flight formatting and writes.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FileLogLimits {
    /// Maximum concurrently retained or queued records.
    pub max_events: usize,
    /// Total backing for formatting and queued file data.
    pub max_bytes: usize,
    /// Maximum encoded bytes of one complete log line.
    pub max_event_bytes: usize,
    /// Maximum simultaneously open log files across host, driver and plugin routes.
    pub max_open_files: usize,
}
impl Default for FileLogLimits {
    fn default() -> Self {
        Self {
            max_events: 1024,
            max_bytes: 4 * 1024 * 1024,
            max_event_bytes: 64 * 1024,
            max_open_files: 16,
        }
    }
}
impl FileLogLimits {
    /// Check count, output, working-space and open-file limits before installation.
    pub fn validate(self) -> NGResult<()> {
        if !(1..=65536).contains(&self.max_events)
            || !(1..=128).contains(&self.max_open_files)
            || !(256..=1024 * 1024).contains(&self.max_event_bytes)
            || self.max_bytes > u32::MAX as usize
            || self
                .max_event_bytes
                .checked_mul(4)
                .is_none_or(|work| work > self.max_bytes)
        {
            return Err(NGError::ConfigurationError(
                "invalid logging.file_writer limits".into(),
            ));
        }
        Ok(())
    }
}

/// Log control runtime configuration (global + per-channel overrides).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct LoggingControl {
    /// Default TTL for all override scopes (channel/app/...), in milliseconds.
    #[serde(default = "LoggingControl::default_override_ttl_ms")]
    pub override_default_ttl_ms: u64,
    /// Minimum allowed TTL for overrides (guardrail), in milliseconds.
    #[serde(default = "LoggingControl::min_override_ttl_ms")]
    pub override_min_ttl_ms: u64,
    /// Maximum allowed TTL for overrides (guardrail), in milliseconds.
    #[serde(default = "LoggingControl::max_override_ttl_ms")]
    pub override_max_ttl_ms: u64,
    #[serde(default = "LoggingControl::default_override_cleanup_ms")]
    pub override_cleanup_interval_ms: u64,
    /// Unified `cdylib -> host` ingest queue capacity (driver + plugin).
    ///
    /// This is a bounded queue at the FFI boundary; when it fills up, the oldest items are dropped
    /// to ensure new logs can still enter.
    #[serde(default = "LoggingControl::ingest_queue_capacity_default")]
    pub ingest_queue_capacity: usize,
}

impl Default for LoggingControl {
    fn default() -> Self {
        Self {
            override_default_ttl_ms: Self::default_override_ttl_ms(),
            override_min_ttl_ms: Self::min_override_ttl_ms(),
            override_max_ttl_ms: Self::max_override_ttl_ms(),
            override_cleanup_interval_ms: Self::default_override_cleanup_ms(),
            ingest_queue_capacity: Self::ingest_queue_capacity_default(),
        }
    }
}

impl LoggingControl {
    fn default_override_ttl_ms() -> u64 {
        5 * 60 * 1000
    }
    fn min_override_ttl_ms() -> u64 {
        10 * 1000
    }
    fn max_override_ttl_ms() -> u64 {
        30 * 60 * 1000
    }
    fn default_override_cleanup_ms() -> u64 {
        5_000
    }
    fn ingest_queue_capacity_default() -> usize {
        10_000
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LoggingFormat {
    Text,
    Json,
}

impl LoggingFormat {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Json => "json",
        }
    }
}

impl From<ApiLoggingOutputFormat> for LoggingFormat {
    fn from(v: ApiLoggingOutputFormat) -> Self {
        match v {
            ApiLoggingOutputFormat::Text => Self::Text,
            ApiLoggingOutputFormat::Json => Self::Json,
        }
    }
}

impl From<LoggingFormat> for ApiLoggingOutputFormat {
    fn from(v: LoggingFormat) -> Self {
        match v {
            LoggingFormat::Text => Self::Text,
            LoggingFormat::Json => Self::Json,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct LoggingOutput {
    #[serde(default = "LoggingOutput::format_default")]
    pub format: LoggingFormat,
    #[serde(default = "LoggingOutput::include_span_fields_default")]
    pub include_span_fields: bool,
    #[serde(default)]
    pub file: LoggingFileOutput,
}

impl Default for LoggingOutput {
    fn default() -> Self {
        Self {
            format: Self::format_default(),
            include_span_fields: Self::include_span_fields_default(),
            file: LoggingFileOutput::default(),
        }
    }
}

impl LoggingOutput {
    fn format_default() -> LoggingFormat {
        LoggingFormat::Text
    }
    fn include_span_fields_default() -> bool {
        true
    }
}

/// Hot-swappable logging output setting (used by runtime tuning).
#[derive(Debug)]
pub struct LoggingOutputSetting(ArcSwapAny<Arc<LoggingOutput>, RwLock<()>>);

impl LoggingOutputSetting {
    pub fn new(v: LoggingOutput) -> Self {
        Self(ArcSwapAny::with_strategy(Arc::new(v), RwLock::new(())))
    }

    pub fn get(&self) -> LoggingOutput {
        self.0.load_full().as_ref().clone()
    }

    pub fn set(&self, v: LoggingOutput) {
        self.0.store(Arc::new(v));
    }
}

impl Default for LoggingOutputSetting {
    fn default() -> Self {
        Self::new(LoggingOutput::default())
    }
}

impl Clone for LoggingOutputSetting {
    fn clone(&self) -> Self {
        Self(ArcSwapAny::with_strategy(
            self.0.load_full(),
            RwLock::new(()),
        ))
    }
}

impl<'de> Deserialize<'de> for LoggingOutputSetting {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let v = LoggingOutput::deserialize(deserializer)?;
        Ok(Self::new(v))
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct LoggingFileOutput {
    #[serde(default = "LoggingFileOutput::enabled_default")]
    pub enabled: bool,
    #[serde(default = "LoggingFileOutput::dir_default")]
    pub dir: String,
    #[serde(default)]
    pub rotation: LoggingFileRotation,
    #[serde(default)]
    pub retention: LoggingFileRetention,
}

impl Default for LoggingFileOutput {
    fn default() -> Self {
        Self {
            enabled: Self::enabled_default(),
            dir: Self::dir_default(),
            rotation: LoggingFileRotation::default(),
            retention: LoggingFileRetention::default(),
        }
    }
}

impl LoggingFileOutput {
    fn enabled_default() -> bool {
        true
    }
    fn dir_default() -> String {
        "./logs".into()
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RotationMode {
    Time,
    Size,
    Both,
}

impl RotationMode {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Time => "time",
            Self::Size => "size",
            Self::Both => "both",
        }
    }
}

impl From<ApiLoggingRotationMode> for RotationMode {
    fn from(v: ApiLoggingRotationMode) -> Self {
        match v {
            ApiLoggingRotationMode::Time => Self::Time,
            ApiLoggingRotationMode::Size => Self::Size,
            ApiLoggingRotationMode::Both => Self::Both,
        }
    }
}

impl From<RotationMode> for ApiLoggingRotationMode {
    fn from(v: RotationMode) -> Self {
        match v {
            RotationMode::Time => Self::Time,
            RotationMode::Size => Self::Size,
            RotationMode::Both => Self::Both,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TimeRotation {
    Hourly,
    Daily,
}

impl TimeRotation {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Hourly => "hourly",
            Self::Daily => "daily",
        }
    }
}

impl From<ApiLoggingTimeRotation> for TimeRotation {
    fn from(v: ApiLoggingTimeRotation) -> Self {
        match v {
            ApiLoggingTimeRotation::Hourly => Self::Hourly,
            ApiLoggingTimeRotation::Daily => Self::Daily,
        }
    }
}

impl From<TimeRotation> for ApiLoggingTimeRotation {
    fn from(v: TimeRotation) -> Self {
        match v {
            TimeRotation::Hourly => Self::Hourly,
            TimeRotation::Daily => Self::Daily,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct LoggingFileRotation {
    #[serde(default = "LoggingFileRotation::mode_default")]
    pub mode: RotationMode,
    #[serde(default = "LoggingFileRotation::time_default")]
    pub time: TimeRotation,
    #[serde(default = "LoggingFileRotation::size_mb_default")]
    pub size_mb: u64,
    #[serde(default = "LoggingFileRotation::max_files_default")]
    pub max_files: usize,
}

impl Default for LoggingFileRotation {
    fn default() -> Self {
        Self {
            mode: Self::mode_default(),
            time: Self::time_default(),
            size_mb: Self::size_mb_default(),
            max_files: Self::max_files_default(),
        }
    }
}

impl LoggingFileRotation {
    fn mode_default() -> RotationMode {
        RotationMode::Both
    }
    fn time_default() -> TimeRotation {
        TimeRotation::Daily
    }
    fn size_mb_default() -> u64 {
        100
    }
    fn max_files_default() -> usize {
        200
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct LoggingFileRetention {
    #[serde(default = "LoggingFileRetention::max_days_default")]
    pub max_days: u32,
    #[serde(default = "LoggingFileRetention::default_total_size_mb")]
    pub max_total_size_mb: u64,
}

impl Default for LoggingFileRetention {
    fn default() -> Self {
        Self {
            max_days: Self::max_days_default(),
            max_total_size_mb: Self::default_total_size_mb(),
        }
    }
}

impl LoggingFileRetention {
    fn max_days_default() -> u32 {
        7
    }
    fn default_total_size_mb() -> u64 {
        2048
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct LoggingCleanup {
    #[serde(default = "LoggingCleanup::enabled_default")]
    pub enabled: bool,
    #[serde(default = "LoggingCleanup::interval_ms_default")]
    pub interval_ms: u64,
}

impl Default for LoggingCleanup {
    fn default() -> Self {
        Self {
            enabled: Self::enabled_default(),
            interval_ms: Self::interval_ms_default(),
        }
    }
}

impl LoggingCleanup {
    fn enabled_default() -> bool {
        true
    }
    fn interval_ms_default() -> u64 {
        60_000
    }
}

/// Hot-swappable logging cleanup setting (used by runtime tuning).
#[derive(Debug)]
pub struct LoggingCleanupSetting(ArcSwapAny<Arc<LoggingCleanup>, RwLock<()>>);

impl LoggingCleanupSetting {
    pub fn new(v: LoggingCleanup) -> Self {
        Self(ArcSwapAny::with_strategy(Arc::new(v), RwLock::new(())))
    }

    pub fn get(&self) -> LoggingCleanup {
        self.0.load_full().as_ref().clone()
    }

    pub fn set(&self, v: LoggingCleanup) {
        self.0.store(Arc::new(v));
    }
}

impl Default for LoggingCleanupSetting {
    fn default() -> Self {
        Self::new(LoggingCleanup::default())
    }
}

impl Clone for LoggingCleanupSetting {
    fn clone(&self) -> Self {
        Self(ArcSwapAny::with_strategy(
            self.0.load_full(),
            RwLock::new(()),
        ))
    }
}

impl<'de> Deserialize<'de> for LoggingCleanupSetting {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let v = LoggingCleanup::deserialize(deserializer)?;
        Ok(Self::new(v))
    }
}

impl Logging {
    /// Apply logging output patch at runtime (hot swap).
    pub fn apply_output_runtime_patch(
        &self,
        req: &PatchLoggingOutputSettingsRequest,
    ) -> Vec<RuntimeSettingKey> {
        let cur = self.output.get();
        let mut next = cur.clone();
        let mut changed: Vec<RuntimeSettingKey> = Vec::new();

        if let Some(v) = req.format {
            let mapped = LoggingFormat::from(v);
            if next.format != mapped {
                next.format = mapped;
                changed.push(RuntimeSettingKey::LoggingOutputFormat);
            }
        }
        if let Some(v) = req.include_span_fields {
            if next.include_span_fields != v {
                next.include_span_fields = v;
                changed.push(RuntimeSettingKey::LoggingOutputIncludeSpanFields);
            }
        }
        if let Some(file) = &req.file {
            if let Some(v) = file.enabled {
                if next.file.enabled != v {
                    next.file.enabled = v;
                    changed.push(RuntimeSettingKey::LoggingOutputFileEnabled);
                }
            }
            if let Some(v) = &file.dir {
                if next.file.dir != *v {
                    next.file.dir = v.clone();
                    changed.push(RuntimeSettingKey::LoggingOutputFileDir);
                }
            }
            if let Some(rotation) = &file.rotation {
                if let Some(v) = rotation.mode {
                    let mapped = RotationMode::from(v);
                    if next.file.rotation.mode != mapped {
                        next.file.rotation.mode = mapped;
                        changed.push(RuntimeSettingKey::LoggingOutputFileRotationMode);
                    }
                }
                if let Some(v) = rotation.time {
                    let mapped = TimeRotation::from(v);
                    if next.file.rotation.time != mapped {
                        next.file.rotation.time = mapped;
                        changed.push(RuntimeSettingKey::LoggingOutputFileRotationTime);
                    }
                }
                if let Some(v) = rotation.size_mb {
                    if next.file.rotation.size_mb != v {
                        next.file.rotation.size_mb = v;
                        changed.push(RuntimeSettingKey::LoggingOutputFileRotationSizeMb);
                    }
                }
                if let Some(v) = rotation.max_files {
                    let v = v.min(usize::MAX as u64) as usize;
                    if next.file.rotation.max_files != v {
                        next.file.rotation.max_files = v;
                        changed.push(RuntimeSettingKey::LoggingOutputFileRotationMaxFiles);
                    }
                }
            }
            if let Some(retention) = &file.retention {
                if let Some(v) = retention.max_days {
                    let v = v.min(u32::MAX as u64) as u32;
                    if next.file.retention.max_days != v {
                        next.file.retention.max_days = v;
                        changed.push(RuntimeSettingKey::LoggingOutputFileRetentionMaxDays);
                    }
                }
                if let Some(v) = retention.max_total_size_mb {
                    if next.file.retention.max_total_size_mb != v {
                        next.file.retention.max_total_size_mb = v;
                        changed.push(RuntimeSettingKey::LoggingOutputFileRetentionMaxTotalSizeMb);
                    }
                }
            }
        }

        if !changed.is_empty() {
            self.output.set(next);
        }

        changed
    }

    /// Apply logging cleanup patch at runtime (hot swap).
    pub fn apply_cleanup_runtime_patch(
        &self,
        req: &PatchLoggingCleanupSettingsRequest,
    ) -> Vec<RuntimeSettingKey> {
        let cur = self.cleanup.get();
        let mut next = cur.clone();
        let mut changed: Vec<RuntimeSettingKey> = Vec::new();

        if let Some(v) = req.enabled {
            if next.enabled != v {
                next.enabled = v;
                changed.push(RuntimeSettingKey::LoggingCleanupEnabled);
            }
        }
        if let Some(v) = req.interval_ms {
            if next.interval_ms != v {
                next.interval_ms = v;
                changed.push(RuntimeSettingKey::LoggingCleanupIntervalMs);
            }
        }

        if !changed.is_empty() {
            self.cleanup.set(next);
        }
        changed
    }
}

impl General {
    fn startup_timeout_ms_default() -> u64 {
        60_000
    }
    fn shutdown_timeout_ms_default() -> u64 {
        60_000
    }
    fn runtime_dir_default() -> String {
        ".".into()
    }

    fn wifi_country_code_default() -> String {
        "CN".into()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Collector {
    /// Collection timeout for each device (in milliseconds)
    #[serde(default = "Collector::collection_timeout_ms_default")]
    collection_timeout_ms: AtomicU64Setting,
    /// Maximum concurrent collections per channel
    #[serde(default = "Collector::max_concurrent_collections_default")]
    max_concurrent_collections: AtomicUsizeSetting,
    /// Retry policy for failed collections (unified with SDK retry semantics).
    #[serde(default)]
    retry_policy: RetryPolicySetting,
}

impl Default for Collector {
    fn default() -> Self {
        Collector {
            collection_timeout_ms: Collector::collection_timeout_ms_default(),
            max_concurrent_collections: Collector::max_concurrent_collections_default(),
            retry_policy: RetryPolicySetting::default(),
        }
    }
}

impl Collector {
    pub fn collection_timeout_ms(&self) -> u64 {
        self.collection_timeout_ms.get()
    }

    pub fn max_concurrent_collections(&self) -> usize {
        self.max_concurrent_collections.get()
    }

    pub fn retry_policy(&self) -> RetryPolicy {
        self.retry_policy.get()
    }

    /// Apply a runtime patch for supported collector fields.
    ///
    /// # Returns
    /// The list of keys that were actually changed (value differs).
    pub fn apply_runtime_patch(
        &self,
        patch: &PatchCollectorSettingsRequest,
    ) -> NGResult<Vec<RuntimeSettingKey>> {
        let retry_change = patch
            .retry_policy
            .as_ref()
            .map(|edit| {
                let current = self.retry_policy();
                edit.apply_to(current)
                    .map(|next| (current, next))
                    .map_err(|error| NGError::ConfigurationError(error.to_string()))
            })
            .transpose()?;
        let mut changed = Vec::new();

        if let Some(v) = patch.collection_timeout_ms {
            if self.collection_timeout_ms() != v {
                self.collection_timeout_ms.set(v);
                changed.push(RuntimeSettingKey::GeneralCollectorCollectionTimeoutMs);
            }
        }
        if let Some(v) = patch.max_concurrent_collections {
            let v = v as usize;
            if self.max_concurrent_collections() != v {
                self.max_concurrent_collections.set(v);
                changed.push(RuntimeSettingKey::GeneralCollectorMaxConcurrentCollections);
            }
        }
        if let Some((current, next)) = retry_change {
            if current != next {
                self.retry_policy.set(next);
                changed.extend(changed_retry_policy_keys(current, next));
            }
        }

        Ok(changed)
    }

    fn collection_timeout_ms_default() -> AtomicU64Setting {
        AtomicU64Setting::new(30000)
    }

    fn max_concurrent_collections_default() -> AtomicUsizeSetting {
        AtomicUsizeSetting::new(200)
    }
}

fn changed_retry_policy_keys(old: RetryPolicy, new: RetryPolicy) -> Vec<RuntimeSettingKey> {
    let mut changed = Vec::new();
    if old.max_attempts != new.max_attempts {
        changed.push(RuntimeSettingKey::GeneralCollectorRetryPolicyMaxAttempts);
    }
    if old.initial_interval_ms != new.initial_interval_ms {
        changed.push(RuntimeSettingKey::GeneralCollectorRetryPolicyInitialIntervalMs);
    }
    if old.max_interval_ms != new.max_interval_ms {
        changed.push(RuntimeSettingKey::GeneralCollectorRetryPolicyMaxIntervalMs);
    }
    if old.randomization_factor != new.randomization_factor {
        changed.push(RuntimeSettingKey::GeneralCollectorRetryPolicyRandomizationFactor);
    }
    if old.multiplier != new.multiplier {
        changed.push(RuntimeSettingKey::GeneralCollectorRetryPolicyMultiplier);
    }
    if old.max_elapsed_time_ms != new.max_elapsed_time_ms {
        changed.push(RuntimeSettingKey::GeneralCollectorRetryPolicyMaxElapsedTimeMs);
    }
    changed
}

/// Immutable policy installed on the original HTTP admission and JSON reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HttpIngressQuotaLimits {
    /// Original API arrivals and their retained work and output.
    pub max_pending_requests: usize,
    /// Raw decoded bytes in the ordinary management request policy.
    pub management_json_bytes: usize,
    /// Read and decode lifetime of ordinary JSON starting at arrival.
    pub json_body_timeout_ms: u64,
}

impl From<&Web> for HttpIngressQuotaLimits {
    fn from(web: &Web) -> Self {
        Self {
            max_pending_requests: web.max_pending_requests,
            management_json_bytes: web.management_json_bytes,
            json_body_timeout_ms: web.json_body_timeout_ms,
        }
    }
}

impl HttpIngressQuotaLimits {
    /// Maximum accepted arrival slots on the original process owner.
    pub const MAX_PENDING_REQUESTS: usize = 65_536;
    /// Minimum and maximum ordinary JSON body sizes in bytes.
    pub const JSON_BYTES: RangeInclusive<usize> = 1024..=1024 * 1024;
    /// Maximum original ordinary read/parse deadline in milliseconds.
    pub const MAX_JSON_BODY_TIMEOUT_MS: u64 = 300_000;

    /// The same limits used when constructing the actual HTTP owner.
    pub fn validate(self) -> NGResult<()> {
        if !(1..=Self::MAX_PENDING_REQUESTS).contains(&self.max_pending_requests)
            || !Self::JSON_BYTES.contains(&self.management_json_bytes)
            || !(1..=Self::MAX_JSON_BODY_TIMEOUT_MS).contains(&self.json_body_timeout_ms)
        {
            return Err(NGError::ConfigurationError(
                "Invalid web JSON body policy".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Web {
    #[serde(default = "Web::router_prefix_default")]
    pub router_prefix: String,
    #[serde(default = "Web::host_default")]
    pub host: String,
    #[serde(default = "Web::port_default")]
    pub port: u16,
    /// Exact number of Actix worker runtimes for this installation.
    #[serde(default = "Web::workers_default")]
    pub workers: usize,
    /// Blocking pool ceiling on each individual Actix worker runtime.
    #[serde(default = "Web::worker_max_blocking_threads_default")]
    pub worker_max_blocking_threads: usize,
    /// Original API arrivals remain counted through accepted work and native output.
    #[serde(default = "Web::max_pending_requests_default")]
    pub max_pending_requests: usize,
    /// Original API-entry lifetime for reading and decoding ordinary JSON.
    #[serde(default = "Web::default_body_timeout_ms")]
    pub json_body_timeout_ms: u64,
    /// Raw decoded JSON bytes for ordinary management resources.
    #[serde(default = "Web::management_json_bytes_default")]
    pub management_json_bytes: usize,
    /// Bounded template upload, parsing and export policy, immutable until process restart.
    #[serde(default)]
    pub template_import: TemplateImport,
    /// Static UI (admin console) serving configuration.
    ///
    /// This enables a "single process / single container" distribution model:
    /// the gateway serves both API and the web UI on the same HTTP port.
    #[serde(default)]
    pub ui: WebUi,
    #[serde(default)]
    pub tls: WebTls,
    #[serde(default)]
    pub cors: Cors,
    #[serde(default)]
    pub jwt: Jwt,
    #[serde(default)]
    pub authentication: Authentication,
}

impl Default for Web {
    fn default() -> Self {
        Web {
            router_prefix: Web::router_prefix_default(),
            host: Web::host_default(),
            port: Web::port_default(),
            ui: Default::default(),
            tls: Default::default(),
            cors: Default::default(),
            workers: Web::workers_default(),
            worker_max_blocking_threads: Web::worker_max_blocking_threads_default(),
            max_pending_requests: Self::DEFAULT_MAX_PENDING_REQUESTS,
            json_body_timeout_ms: Self::DEFAULT_JSON_BODY_TIMEOUT_MS,
            management_json_bytes: Self::DEFAULT_MANAGEMENT_JSON_BYTES,
            template_import: TemplateImport::default(),
            jwt: Default::default(),
            authentication: Default::default(),
        }
    }
}

impl Web {
    /// One immutable count bound shared by all HTTP workers.
    pub const DEFAULT_MAX_PENDING_REQUESTS: usize = 256;
    /// The original management extractor contract, independent of framework defaults.
    pub const DEFAULT_MANAGEMENT_JSON_BYTES: usize = 32 * 1024;
    /// The original API-entry JSON read/parse lifetime, including authentication.
    pub const DEFAULT_JSON_BODY_TIMEOUT_MS: u64 = 15_000;

    fn default_body_timeout_ms() -> u64 {
        Self::DEFAULT_JSON_BODY_TIMEOUT_MS
    }
    fn max_pending_requests_default() -> usize {
        Self::DEFAULT_MAX_PENDING_REQUESTS
    }
    fn management_json_bytes_default() -> usize {
        Self::DEFAULT_MANAGEMENT_JSON_BYTES
    }

    /// Reject impossible body policies before any HTTP resource is activated.
    pub fn validate_json_limits(&self) -> NGResult<()> {
        self.template_import.validate()?;
        HttpIngressQuotaLimits::from(self).validate()
    }

    fn router_prefix_default() -> String {
        "/api".into()
    }

    fn port_default() -> u16 {
        5678
    }

    fn host_default() -> String {
        "0.0.0.0".into()
    }

    fn workers_default() -> usize {
        2
    }

    fn worker_max_blocking_threads_default() -> usize {
        2
    }
}

/// Count, lifetime and capacity reservation for the real workbook consumers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct TemplateImport {
    /// Upload/parse/export jobs, retained until their real native join finishes.
    pub max_jobs: usize,
    /// Absolute lifetime from original HTTP arrival; slow input does not renew it.
    pub timeout_ms: u64,
    /// Workbook workspace, separate from the uploaded file. The recipient retains only the
    /// measured result backing. Opaque library allocations and process RSS are accounted separately.
    pub capacity_bytes: usize,
    /// Encoded template and OPC UA point workbook bytes, enforced before writer growth.
    pub max_export_bytes: usize,
    /// Actual file/archive/XML/cell consumers use this same immutable policy.
    pub limits: TemplateReadLimits,
}

impl Default for TemplateImport {
    fn default() -> Self {
        Self {
            max_jobs: 2,
            timeout_ms: 30_000,
            capacity_bytes: 48 * 1024 * 1024,
            max_export_bytes: 4 * 1024 * 1024,
            limits: TemplateReadLimits {
                max_file_bytes: 4 * 1024 * 1024,
                max_expanded_bytes: 16 * 1024 * 1024,
                max_entry_bytes: 8 * 1024 * 1024,
                max_cells: 131_072,
                max_cell_data_bytes: 8 * 1024 * 1024,
                max_mapped_bytes: 8 * 1024 * 1024,
                max_shared_strings: 50_000,
                max_shared_string_bytes: 1024 * 1024,
                max_style_bytes: 256 * 1024,
                max_xml_nodes: 1_000_000,
                max_xml_token_bytes: 256 * 1024,
                ..Default::default()
            },
        }
    }
}

impl TemplateImport {
    /// Validate before activating the original process-backed workbook consumers.
    pub fn validate_under_storage(&self, storage_bytes: usize) -> NGResult<()> {
        self.validate()?;
        if self
            .capacity_bytes
            .checked_add(self.limits.max_file_bytes)
            .is_none_or(|required| required > storage_bytes)
        {
            return Err(NGError::ConfigurationError(
                "web.template_import capacity plus file bytes exceeds general.runtime.storage_bytes".into(),
            ));
        }
        Ok(())
    }

    /// Validate policy before any workbook/upload resource can be activated.
    pub fn validate(&self) -> NGResult<()> {
        self.limits
            .validate()
            .map_err(|error| NGError::ConfigurationError(error.to_string()))?;
        let minimum = self
            .limits
            .capacity_floor()
            .map_err(|error| NGError::ConfigurationError(error.to_string()))?;
        if !(1..=64).contains(&self.max_jobs)
            || !(1..=300_000).contains(&self.timeout_ms)
            || self.capacity_bytes == 0
            || self.max_export_bytes == 0
            || self.max_export_bytes > self.capacity_bytes
            || self.capacity_bytes < minimum
        {
            return Err(NGError::ConfigurationError(
                "Invalid web template import policy".into(),
            ));
        }
        Ok(())
    }
}

/// Web UI serving configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebUi {
    /// Enable serving UI from the gateway process.
    #[serde(default = "WebUi::enabled_default")]
    pub enabled: bool,

    /// Serving mode for UI assets.
    #[serde(default)]
    pub mode: WebUiMode,

    /// Filesystem root directory for UI assets when `mode = "filesystem"`.
    ///
    /// Must be a complete V2 UI artifact store, not a mutable frontend dist directory.
    #[serde(default = "WebUi::filesystem_root_default")]
    pub filesystem_root: String,

    /// Immutable preparation and response resource policy.
    #[serde(default)]
    pub limits: WebUiLimits,
}

impl Default for WebUi {
    fn default() -> Self {
        Self {
            enabled: WebUi::enabled_default(),
            mode: Default::default(),
            filesystem_root: WebUi::filesystem_root_default(),
            limits: WebUiLimits::default(),
        }
    }
}

impl WebUi {
    /// Validate before creating UI workers, capability handles or retained buffers.
    pub fn validate(&self) -> NGResult<()> {
        self.limits.validate()?;
        if self.filesystem_root.len() > 4096
            || self.filesystem_root.contains('\0')
            || (self.enabled
                && matches!(self.mode, WebUiMode::Filesystem)
                && self.filesystem_root.trim().is_empty())
        {
            return Err(NGError::ConfigurationError(
                "invalid web.ui.filesystem_root store path".into(),
            ));
        }
        Ok(())
    }
    fn enabled_default() -> bool {
        // Headless operation must not assume that UI assets were prepared.
        false
    }

    fn filesystem_root_default() -> String {
        // Convenient default for developer mode when building UI locally.
        "./ng-gateway-web/ui-dist".into()
    }
}

/// Resource policy for immutable UI preparation and response construction.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebUiLimits {
    pub max_files: usize,
    pub max_asset_bytes: u64,
    pub max_content_bytes: u64,
    pub max_retained_bytes: usize,
    pub max_manifest_bytes: usize,
    pub max_path_bytes: usize,
    pub max_depth: usize,
    pub prepare_timeout_ms: u64,
    pub max_work_bytes: u64,
    pub native_worker_bytes: usize,
    pub max_request_path_bytes: usize,
    pub max_conditional_header_bytes: usize,
    pub max_range_header_bytes: usize,
    pub max_ranges: usize,
    pub max_response_metadata_bytes: usize,
    pub request_timeout_ms: u64,
}

impl Default for WebUiLimits {
    fn default() -> Self {
        Self {
            max_files: 20_000,
            max_asset_bytes: 32 * 1024 * 1024,
            max_content_bytes: 256 * 1024 * 1024,
            max_retained_bytes: 384 * 1024 * 1024,
            max_manifest_bytes: 32 * 1024 * 1024,
            max_path_bytes: 1024,
            max_depth: 32,
            prepare_timeout_ms: 30_000,
            max_work_bytes: 1024 * 1024 * 1024,
            native_worker_bytes: 4 * 1024 * 1024,
            max_request_path_bytes: 8192,
            max_conditional_header_bytes: 8192,
            max_range_header_bytes: 2048,
            max_ranges: 16,
            max_response_metadata_bytes: 16_384,
            request_timeout_ms: 1000,
        }
    }
}

impl WebUiLimits {
    /// Explicit stack requested by the single native preparation worker.
    pub const NATIVE_STACK_BYTES: usize = 2 * 1024 * 1024;
    /// Validate all bounds before allocating a resource domain or spawning work.
    pub fn validate(self) -> NGResult<()> {
        let invalid =
            || NGError::ConfigurationError("invalid web.ui.limits resource policy".into());
        if self.max_files == 0
            || self.max_asset_bytes == 0
            || self.max_asset_bytes > self.max_content_bytes
            || self.max_retained_bytes == 0
            || self.max_manifest_bytes == 0
            || self.max_path_bytes == 0
            || self.max_path_bytes > 4096
            || self.max_depth == 0
            || self.max_depth > self.max_path_bytes
            || !(1..=300_000).contains(&self.prepare_timeout_ms)
            || !(1..=300_000).contains(&self.request_timeout_ms)
            || self.max_work_bytes == 0
            || self.native_worker_bytes < Self::NATIVE_STACK_BYTES + 64 * 1024
            || self.max_request_path_bytes == 0
            || self.max_conditional_header_bytes == 0
            || self.max_range_header_bytes == 0
            || self.max_ranges == 0
            || self.max_ranges > 128
            || self.max_response_metadata_bytes == 0
        {
            return Err(invalid());
        }
        self.max_path_bytes
            .checked_mul(6)
            .and_then(|n| n.checked_add(256))
            .and_then(|n| n.checked_mul(32))
            .and_then(|n| n.checked_add(16_384))
            .ok_or_else(invalid)?;
        self.max_conditional_header_bytes
            .checked_mul(64)
            .and_then(|n| n.checked_add(8192))
            .ok_or_else(invalid)?;
        self.max_request_path_bytes
            .checked_mul(4)
            .and_then(|n| n.checked_add(1024))
            .ok_or_else(invalid)?;
        self.max_files
            .checked_mul(self.max_path_bytes)
            .ok_or_else(invalid)?;
        self.max_ranges
            .checked_mul(2)
            .and_then(|n| n.checked_add(1))
            .and_then(|n| n.checked_mul(mem::size_of::<[usize; 4]>()))
            .ok_or_else(invalid)?;
        if self.max_asset_bytes > isize::MAX as u64
            || self.max_manifest_bytes > isize::MAX as usize
            || self.max_retained_bytes > isize::MAX as usize
        {
            return Err(invalid());
        }
        Ok(())
    }
}

impl From<WebUiLimits> for UiManifestLimits {
    fn from(value: WebUiLimits) -> Self {
        Self {
            max_files: value.max_files,
            max_asset_bytes: value.max_asset_bytes,
            max_content_bytes: value.max_content_bytes,
            max_path_bytes: value.max_path_bytes,
            max_depth: value.max_depth,
            max_manifest_bytes: value.max_manifest_bytes,
        }
    }
}

/// Web UI serving mode.
#[derive(Default, Debug, Clone, Copy, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WebUiMode {
    /// Serve a verified immutable public UI tree embedded at compile time.
    Embedded,
    /// Serve from filesystem directory (`web.ui.filesystem_root`).
    #[default]
    Filesystem,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SSL {
    #[serde(default = "SSL::enabled_default")]
    pub enabled: bool,
    #[serde(default = "SSL::port_default")]
    pub port: u16,
}

impl Default for SSL {
    fn default() -> Self {
        SSL {
            enabled: SSL::enabled_default(),
            port: SSL::port_default(),
        }
    }
}

impl SSL {
    fn enabled_default() -> bool {
        false
    }
    fn port_default() -> u16 {
        8443
    }
}

/// Admission for complete Web TLS PEM files before DER or native construction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct TlsPemLimits {
    /// Complete encoded bytes per original file.
    pub max_encoded_bytes: usize,
    /// Decoded bytes in one certificate or private key.
    pub max_der_block_bytes: usize,
    /// Sum of decoded bytes in one complete file.
    pub max_der_total_bytes: usize,
    /// Complete certificate-chain count; a private key remains exactly one.
    pub max_certificates: usize,
}
impl Default for TlsPemLimits {
    fn default() -> Self {
        Self {
            max_encoded_bytes: 256 * 1024,
            max_der_block_bytes: 64 * 1024,
            max_der_total_bytes: 256 * 1024,
            max_certificates: 16,
        }
    }
}
impl TlsPemLimits {
    /// Reject invalid resource policy before opening any identity material.
    pub fn validate(self) -> NGResult<()> {
        if !(1024..=1024 * 1024).contains(&self.max_encoded_bytes)
            || !(64..=self.max_encoded_bytes).contains(&self.max_der_block_bytes)
            || !(self.max_der_block_bytes..=self.max_encoded_bytes)
                .contains(&self.max_der_total_bytes)
            || !(1..=64).contains(&self.max_certificates)
        {
            return Err(NGError::from("Web TLS PEM limits are invalid".to_owned()));
        }
        Ok(())
    }
}

/// TLS identity policy is explicit; HTTP retains its independently configured listener.
#[derive(Default, Debug, Clone, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum WebTls {
    /// No HTTPS listener or identity material is opened.
    #[default]
    Disabled,
    /// Operator-provided original identity is read without mutation or automatic import.
    Provided(ProvidedTls),
    /// One private authority and leaf record store has a retained exclusive owner.
    Managed(ManagedTls),
}

/// Caller/work/native envelopes are separate from encoded material bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct TlsWorkLimits {
    /// Maximum aggregate temporary work admitted before spawning native preparation.
    pub max_work_bytes: usize,
    /// One native signing identity's retained envelope, including original cert chain.
    pub identity_bytes: usize,
    /// Minimum reservation before selecting a handshake scheme. The active
    /// key's native workspace class can require a larger reservation.
    pub signer_bytes: usize,
    /// Shared retained ceiling, including the budget root and original identity and signer leases.
    pub max_retained_bytes: usize,
}
impl Default for TlsWorkLimits {
    fn default() -> Self {
        Self {
            max_work_bytes: 16 * 1024 * 1024,
            identity_bytes: 4 * 1024 * 1024,
            signer_bytes: 16 * 1024,
            max_retained_bytes: 64 * 1024 * 1024,
        }
    }
}
impl TlsWorkLimits {
    /// Resource policy cannot bypass staging or retained-identity admission.
    pub fn validate(self, pem: TlsPemLimits) -> NGResult<()> {
        let required = pem
            .max_encoded_bytes
            .checked_mul(16)
            .and_then(|n| n.checked_add(4 * 1024 * 1024))
            .ok_or_else(|| NGError::ConfigurationError("TLS work bound overflow".into()))?;
        if self.max_work_bytes < required
            || self.max_work_bytes > 1024 * 1024 * 1024
            || !(256 * 1024..=64 * 1024 * 1024).contains(&self.identity_bytes)
            || !(4096..=1024 * 1024).contains(&self.signer_bytes)
            || self.max_retained_bytes > 1024 * 1024 * 1024
        {
            return Err(NGError::ConfigurationError(
                "TLS work or identity limits are invalid".into(),
            ));
        }
        let retained_control = ByteBudget::category_control_bytes().map_err(|error| {
            NGError::ConfigurationError(format!("Cannot size TLS retained budget root: {error}"))
        })?;
        let minimum_retained = self
            .identity_bytes
            .checked_mul(2)
            .and_then(|bytes| bytes.checked_add(retained_control))
            .ok_or_else(|| {
                NGError::ConfigurationError("TLS retained budget bound overflow".into())
            })?;
        if self.max_retained_bytes < minimum_retained {
            return Err(NGError::ConfigurationError(format!(
                "TLS retained budget requires at least {minimum_retained} bytes for two identity reservations and the budget root"
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProvidedTls {
    #[serde(default = "WebTls::default_port")]
    pub port: u16,
    pub certificate: PathBuf,
    pub private_key: PathBuf,
    #[serde(default)]
    pub pem_limits: TlsPemLimits,
    #[serde(default)]
    pub work_limits: TlsWorkLimits,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedTls {
    #[serde(default = "WebTls::default_port")]
    pub port: u16,
    /// Relative paths stay under the declared process runtime root.
    pub store: PathBuf,
    #[serde(default)]
    pub dns_names: Vec<String>,
    #[serde(default)]
    pub ip_addresses: Vec<String>,
    #[serde(default = "ManagedTls::default_authority_seconds")]
    pub authority_valid_seconds: u64,
    #[serde(default = "ManagedTls::default_leaf_seconds")]
    pub leaf_valid_seconds: u64,
    #[serde(default = "ManagedTls::default_renew_seconds")]
    pub renew_before_seconds: u64,
    #[serde(default = "ManagedTls::default_check_ms")]
    pub check_interval_ms: u64,
    #[serde(default = "ManagedTls::default_operation_ms")]
    pub operation_timeout_ms: u64,
    #[serde(default)]
    pub pem_limits: TlsPemLimits,
    #[serde(default)]
    pub work_limits: TlsWorkLimits,
}
impl ManagedTls {
    fn default_authority_seconds() -> u64 {
        315_360_000
    }
    fn default_leaf_seconds() -> u64 {
        7_776_000
    }
    fn default_renew_seconds() -> u64 {
        2_592_000
    }
    fn default_check_ms() -> u64 {
        3_600_000
    }
    fn default_operation_ms() -> u64 {
        10_000
    }
}
impl WebTls {
    fn default_port() -> u16 {
        5679
    }
    /// Bind only the HTTPS port declared by an enabled identity policy.
    pub fn port(&self) -> Option<u16> {
        match self {
            Self::Disabled => None,
            Self::Provided(p) => Some(p.port),
            Self::Managed(p) => Some(p.port),
        }
    }
    /// Reject obsolete/ambiguous security settings and invalid material/work policy.
    pub fn validate(&self, http_port: u16) -> NGResult<()> {
        let path = |p: &Path| !p.as_os_str().is_empty() && p.as_os_str().len() <= 4096;
        if self
            .port()
            .is_some_and(|port| port == 0 || port == http_port)
        {
            return Err(NGError::ConfigurationError(
                "TLS port must be nonzero and distinct from the HTTP listener".into(),
            ));
        }
        match self {
            Self::Disabled => Ok(()),
            Self::Provided(p) => {
                p.pem_limits.validate()?;
                p.work_limits.validate(p.pem_limits)?;
                if !path(&p.certificate) || !path(&p.private_key) {
                    return Err(NGError::ConfigurationError(
                        "Provided TLS requires explicit bounded original paths".into(),
                    ));
                }
                Ok(())
            }
            Self::Managed(p) => {
                p.pem_limits.validate()?;
                p.work_limits.validate(p.pem_limits)?;
                let count = p
                    .dns_names
                    .len()
                    .checked_add(p.ip_addresses.len())
                    .ok_or_else(|| NGError::ConfigurationError("TLS name count overflow".into()))?;
                if !path(&p.store)
                    || !(1..=128).contains(&count)
                    || !(10..=31_536_000).contains(&p.leaf_valid_seconds)
                    || p.authority_valid_seconds <= p.leaf_valid_seconds
                    || p.authority_valid_seconds > 630_720_000
                    || p.renew_before_seconds == 0
                    || p.renew_before_seconds >= p.leaf_valid_seconds
                    || !(1000..=86_400_000).contains(&p.check_interval_ms)
                    || p.check_interval_ms > p.renew_before_seconds.saturating_mul(1000)
                    || !(1..=300_000).contains(&p.operation_timeout_ms)
                {
                    return Err(NGError::ConfigurationError(
                        "Managed TLS lifecycle policy is invalid".into(),
                    ));
                }
                let mut total = 0usize;
                for name in &p.dns_names {
                    total = total.checked_add(name.len()).ok_or_else(|| {
                        NGError::ConfigurationError("TLS name bytes overflow".into())
                    })?;
                    if DnsName::try_from(name.as_str()).is_err() {
                        return Err(NGError::ConfigurationError(
                            "Managed TLS DNS identity is invalid".into(),
                        ));
                    }
                }
                for address in &p.ip_addresses {
                    total = total.checked_add(address.len()).ok_or_else(|| {
                        NGError::ConfigurationError("TLS address bytes overflow".into())
                    })?;
                    let ip = address.parse::<IpAddr>().map_err(|_| {
                        NGError::ConfigurationError("Managed TLS IP identity is invalid".into())
                    })?;
                    if ip.is_unspecified() || ip.is_multicast() {
                        return Err(NGError::ConfigurationError(
                            "Managed TLS IP identity is not a peer address".into(),
                        ));
                    }
                }
                if total > 8192 {
                    return Err(NGError::ConfigurationError(
                        "Managed TLS identity bytes exceed admission".into(),
                    ));
                }
                Ok(())
            }
        }
    }
}

#[derive(Default, Debug, Clone, Deserialize)]
pub struct Cors {
    #[serde(default)]
    pub mode: CorsMode,
    #[serde(default)]
    pub whitelist: Whitelist,
}

#[derive(Default, Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CorsMode {
    #[default]
    AllowAll,
    Whitelist,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Whitelist {
    #[serde(default = "Whitelist::origins_default")]
    pub origins: Vec<String>,
    #[serde(default = "Whitelist::methods_default")]
    pub methods: Vec<String>,
    #[serde(default = "Whitelist::headers_default")]
    pub headers: Vec<String>,
    #[serde(default = "Whitelist::expose_headers_default")]
    pub expose_headers: Vec<String>,
    #[serde(default = "Whitelist::credentials_default")]
    pub credentials: bool,
}

impl Default for Whitelist {
    fn default() -> Self {
        Whitelist {
            origins: Whitelist::origins_default(),
            methods: Whitelist::methods_default(),
            headers: Whitelist::headers_default(),
            expose_headers: Whitelist::expose_headers_default(),
            credentials: Whitelist::credentials_default(),
        }
    }
}

impl Whitelist {
    fn origins_default() -> Vec<String> {
        vec!["*".into()]
    }

    fn methods_default() -> Vec<String> {
        vec!["GET".into(), "POST".into(), "PUT".into(), "DELETE".into()]
    }

    fn headers_default() -> Vec<String> {
        vec![
            "Content-Type".into(),
            "AccessToken".into(),
            "X-CSRF-Token".into(),
            "Authorization".into(),
            "Token".into(),
            "X-Token".into(),
            "X-User-Id".into(),
        ]
    }

    fn expose_headers_default() -> Vec<String> {
        vec![
            "Content-Length".into(),
            "Access-Control-Allow-Origin".into(),
            "Access-Control-Allow-Headers".into(),
            "Content-Type".into(),
        ]
    }

    fn credentials_default() -> bool {
        true
    }
}

/// JWT signing material is a protected file; token lifetime is explicitly seconds.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Jwt {
    /// Optional externally provisioned raw signing-key file. Missing means a managed
    /// identity file next to the configured database; no literal secret fallback exists.
    pub signing_key_file: Option<String>,
    /// Maximum lifetime of a newly issued session in seconds.
    pub ttl_seconds: i64,
    pub issuer: String,
    pub audience: String,
}
impl Default for Jwt {
    fn default() -> Self {
        Self {
            signing_key_file: None,
            ttl_seconds: 3600,
            issuer: "ng-gateway".into(),
            audience: "ng-gateway-console".into(),
        }
    }
}

/// Startup-only limits for authentication work, live sessions and streams.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Authentication {
    pub login_burst: usize,
    pub login_refill_ms: u64,
    pub login_account_burst: usize,
    pub login_account_refill_ms: u64,
    pub max_login_accounts: usize,
    pub max_pending: usize,
    pub max_crypto_workers: usize,
    pub request_timeout_ms: u64,
    pub max_sessions: usize,
    pub max_sessions_per_user: usize,
    pub max_policy_entries: usize,
    pub max_policy_bytes: usize,
    /// Additional exact public origins for an explicitly configured reverse proxy or UI host.
    pub allowed_ws_origins: Vec<String>,
    pub max_ws_messages_per_second: usize,
    pub max_ws_tickets: usize,
    pub max_ws_tickets_per_session: usize,
    pub ws_ticket_ttl_ms: u64,
    pub max_ws_connections: usize,
    pub max_ws_connections_per_session: usize,
    pub max_ws_subscriptions: usize,
    pub max_ws_snapshot_entries: usize,
    pub max_ws_frame_bytes: usize,
    pub max_ws_batch_bytes: usize,
    pub ws_ack_timeout_ms: u64,
}
impl Default for Authentication {
    fn default() -> Self {
        Self {
            login_burst: 32,
            login_refill_ms: 250,
            login_account_burst: 5,
            login_account_refill_ms: 30000,
            max_login_accounts: 4096,
            max_pending: 32,
            max_crypto_workers: 2,
            request_timeout_ms: 5000,
            max_sessions: 4096,
            max_sessions_per_user: 8,
            max_policy_entries: 16384,
            max_policy_bytes: 8 * 1024 * 1024,
            allowed_ws_origins: Vec::new(),
            max_ws_messages_per_second: 32,
            max_ws_tickets: 512,
            max_ws_tickets_per_session: 8,
            ws_ticket_ttl_ms: 30000,
            max_ws_connections: 128,
            max_ws_connections_per_session: 8,
            max_ws_subscriptions: 128,
            max_ws_snapshot_entries: 4096,
            max_ws_frame_bytes: 65536,
            max_ws_batch_bytes: 1024 * 1024,
            ws_ack_timeout_ms: 5000,
        }
    }
}
impl Authentication {
    /// Reject policies that would create unbounded work or impossible stream frames.
    pub fn validate(&self, jwt: &Jwt) -> Result<(), AuthError> {
        AuthAdmissionQuotaLimits::from(self).validate()?;
        LoginAdmissionQuotaLimits::from(self).validate()?;
        SessionAdmissionQuotaLimits::from(self).validate()?;
        AuthorizationPolicyQuotaLimits::from(self).validate()?;
        WebSocketAdmissionQuotaLimits::from(self).validate()?;
        WebSocketTrafficQuotaLimits::from(self).validate()?;
        if !(1..=86400).contains(&jwt.ttl_seconds)
            || jwt.issuer.is_empty()
            || jwt.audience.is_empty()
        {
            return Err(AuthError::Configuration(
                "invalid authentication capacity or token lifetime".into(),
            ));
        }
        Ok(())
    }
}

/// Original owned authentication work and crypto defaults before serving.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AuthAdmissionQuotaLimits {
    /// Shared accepted auth work slots.
    pub max_pending: usize,
    /// Original native credential work slots.
    pub max_crypto_workers: usize,
    /// Request lifetime from its original arrival.
    pub request_timeout_ms: u64,
}

impl From<&Authentication> for AuthAdmissionQuotaLimits {
    fn from(settings: &Authentication) -> Self {
        Self {
            max_pending: settings.max_pending,
            max_crypto_workers: settings.max_crypto_workers,
            request_timeout_ms: settings.request_timeout_ms,
        }
    }
}

impl AuthAdmissionQuotaLimits {
    /// Original maximum indexable auth job storage.
    pub const MAX_PENDING: usize = 65536;

    /// Use the current constructor rules for file, boot and operator input.
    pub fn validate(&self) -> Result<(), AuthError> {
        if !(1..=Self::MAX_PENDING).contains(&self.max_pending)
            || !(1..=self.max_pending).contains(&self.max_crypto_workers)
            || self.request_timeout_ms == 0
        {
            return Err(AuthError::Configuration(
                "invalid authentication capacity or token lifetime".into(),
            ));
        }
        Ok(())
    }
}

/// Immutable capacities of the original login token buckets and account table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LoginAdmissionQuotaLimits {
    /// Maximum available global login tokens.
    pub login_burst: usize,
    /// Duration between replenished global tokens in milliseconds.
    pub login_refill_ms: u64,
    /// Maximum available login tokens for one account.
    pub login_account_burst: usize,
    /// Duration between replenished account tokens in milliseconds.
    pub login_account_refill_ms: u64,
    /// Maximum number of account buckets retained by the original login owner.
    pub max_login_accounts: usize,
}

impl From<&Authentication> for LoginAdmissionQuotaLimits {
    fn from(settings: &Authentication) -> Self {
        Self {
            login_burst: settings.login_burst,
            login_refill_ms: settings.login_refill_ms,
            login_account_burst: settings.login_account_burst,
            login_account_refill_ms: settings.login_account_refill_ms,
            max_login_accounts: settings.max_login_accounts,
        }
    }
}

impl LoginAdmissionQuotaLimits {
    /// Validate the same capacities for startup and the typed file writer.
    pub fn validate(&self) -> Result<(), AuthError> {
        if self.login_burst == 0
            || self.login_account_burst == 0
            || self.login_refill_ms == 0
            || self.login_account_refill_ms == 0
            || self.max_login_accounts == 0
        {
            return Err(AuthError::Configuration(
                "invalid authentication capacity or token lifetime".into(),
            ));
        }
        Ok(())
    }
}

/// Original persisted session and per-user issuance bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionAdmissionQuotaLimits {
    /// Total live sessions allowed by the SQLite issuance owner.
    pub max_sessions: usize,
    /// Live sessions allowed for each user.
    pub max_sessions_per_user: usize,
}

impl From<&Authentication> for SessionAdmissionQuotaLimits {
    fn from(settings: &Authentication) -> Self {
        Self {
            max_sessions: settings.max_sessions,
            max_sessions_per_user: settings.max_sessions_per_user,
        }
    }
}

impl SessionAdmissionQuotaLimits {
    /// Validate the original total and per-user relationship.
    pub fn validate(&self) -> Result<(), AuthError> {
        if !(1..=self.max_sessions).contains(&self.max_sessions_per_user) {
            return Err(AuthError::Configuration(
                "invalid authentication capacity or token lifetime".into(),
            ));
        }
        Ok(())
    }
}

/// Original authorization graph inputs and corresponding typed HTTP caps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorizationPolicyQuotaLimits {
    /// Maximum charged enabled identity, role, membership and policy entries.
    pub max_policy_entries: usize,
    /// Maximum charged logical bytes of the original graph inputs.
    pub max_policy_bytes: usize,
}

impl From<&Authentication> for AuthorizationPolicyQuotaLimits {
    fn from(settings: &Authentication) -> Self {
        Self {
            max_policy_entries: settings.max_policy_entries,
            max_policy_bytes: settings.max_policy_bytes,
        }
    }
}

impl AuthorizationPolicyQuotaLimits {
    /// One element may use eleven signed i32 characters plus a separator.
    pub const ROLE_ID_ELEMENT_BYTES: usize = 12;
    /// The original typed role-list JSON policy must fit in the target address space.
    pub const MAX_ENTRIES: usize = (isize::MAX as usize - 2) / Self::ROLE_ID_ELEMENT_BYTES;
    /// The original permissions body and graph input limit must fit the target address space.
    pub const MAX_BYTES: usize = isize::MAX as usize;

    /// Validate the original consumers' common representable policy.
    pub fn validate(&self) -> Result<(), AuthError> {
        if !(1..=Self::MAX_ENTRIES).contains(&self.max_policy_entries)
            || !(1..=Self::MAX_BYTES).contains(&self.max_policy_bytes)
        {
            return Err(AuthError::Configuration(
                "invalid authorization policy capacity".into(),
            ));
        }
        Ok(())
    }
}

/// Original startup limits for retained upgrade tickets and connection permits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WebSocketAdmissionQuotaLimits {
    /// Global capacity of the original ticket registry.
    pub max_ws_tickets: usize,
    /// Pending tickets permitted for one browser session.
    pub max_ws_tickets_per_session: usize,
    /// Configured maximum lifetime of an issued ticket, in milliseconds.
    pub ws_ticket_ttl_ms: u64,
    /// Global original connection permit bound.
    pub max_ws_connections: usize,
    /// Concurrent connections allowed for one browser session.
    pub max_ws_connections_per_session: usize,
}

impl From<&Authentication> for WebSocketAdmissionQuotaLimits {
    fn from(settings: &Authentication) -> Self {
        Self {
            max_ws_tickets: settings.max_ws_tickets,
            max_ws_tickets_per_session: settings.max_ws_tickets_per_session,
            ws_ticket_ttl_ms: settings.ws_ticket_ttl_ms,
            max_ws_connections: settings.max_ws_connections,
            max_ws_connections_per_session: settings.max_ws_connections_per_session,
        }
    }
}

impl WebSocketAdmissionQuotaLimits {
    /// Original upper bound of the WebSocket connection semaphore.
    pub const MAX_CONNECTIONS: usize = 65536;

    /// Validate the original ticket and connection relationships.
    pub fn validate(&self) -> Result<(), AuthError> {
        if !(1..=self.max_ws_tickets).contains(&self.max_ws_tickets_per_session)
            || self.ws_ticket_ttl_ms == 0
            || self.max_ws_connections > Self::MAX_CONNECTIONS
            || !(1..=self.max_ws_connections).contains(&self.max_ws_connections_per_session)
        {
            return Err(AuthError::Configuration(
                "invalid authentication capacity or token lifetime".into(),
            ));
        }
        Ok(())
    }
}

/// Immutable limits of the original WebSocket frame and snapshot consumers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WebSocketTrafficQuotaLimits {
    /// Per-connection message capacity in the original one-second window.
    pub max_ws_messages_per_second: usize,
    /// Maximum admitted subscriptions for one stream connection.
    pub max_ws_subscriptions: usize,
    /// Maximum rows in the bounded device-metrics snapshot.
    pub max_ws_snapshot_entries: usize,
    /// Byte bound for a standalone frame and incoming message aggregation.
    pub max_ws_frame_bytes: usize,
    /// Encoded size limit for a latest-state batch.
    pub max_ws_batch_bytes: usize,
    /// Original output and acknowledgement deadline in milliseconds.
    pub ws_ack_timeout_ms: u64,
}

impl From<&Authentication> for WebSocketTrafficQuotaLimits {
    fn from(settings: &Authentication) -> Self {
        Self {
            max_ws_messages_per_second: settings.max_ws_messages_per_second,
            max_ws_subscriptions: settings.max_ws_subscriptions,
            max_ws_snapshot_entries: settings.max_ws_snapshot_entries,
            max_ws_frame_bytes: settings.max_ws_frame_bytes,
            max_ws_batch_bytes: settings.max_ws_batch_bytes,
            ws_ack_timeout_ms: settings.ws_ack_timeout_ms,
        }
    }
}

impl WebSocketTrafficQuotaLimits {
    /// The existing minimum including normal control and error frames.
    pub const MIN_FRAME_BYTES: usize = 1024;

    /// Preserve the original checks on the startup traffic limits.
    pub fn validate(&self) -> Result<(), AuthError> {
        if self.max_ws_snapshot_entries == 0
            || self.max_ws_messages_per_second == 0
            || self.max_ws_subscriptions == 0
            || self.max_ws_frame_bytes < Self::MIN_FRAME_BYTES
            || self.max_ws_batch_bytes < self.max_ws_frame_bytes
            || self.ws_ack_timeout_ms == 0
        {
            return Err(AuthError::Configuration(
                "invalid authentication capacity or token lifetime".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct Db {
    #[serde(default)]
    pub sqlite: Sqlite,
}

/// Maximum admitted writes, including execution, plus the reservation for durable completions.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SqliteWriterSettings {
    pub max_commands: usize,
    pub max_bytes: usize,
    pub max_work: usize,
    pub completion_commands: usize,
    pub completion_bytes: usize,
    pub completion_work: usize,
    /// Maximum indexed control rows restored in one short startup transaction.
    pub recovery_batch: usize,
}

impl Default for SqliteWriterSettings {
    fn default() -> Self {
        Self {
            max_commands: 128,
            max_bytes: 32 * 1024 * 1024,
            max_work: 262_144,
            completion_commands: 16,
            completion_bytes: 4 * 1024 * 1024,
            completion_work: 32_768,
            recovery_batch: 32,
        }
    }
}

impl SqliteWriterSettings {
    /// Every class can submit at least one command and completion has independent headroom.
    pub fn validate(self) -> NGResult<()> {
        if !(1..=256).contains(&self.recovery_batch)
            || self.recovery_batch > self.max_work
            || !(1..self.max_commands).contains(&self.completion_commands)
            || self.max_commands > 4096
            || !(1..self.max_bytes).contains(&self.completion_bytes)
            || self.max_bytes > u32::MAX as usize
            || !(1..self.max_work).contains(&self.completion_work)
            || self.max_work > u32::MAX as usize
        {
            return Err(NGError::ConfigurationError(
                "Invalid SQLite writer admission or completion reservation".into(),
            ));
        }
        Ok(())
    }
}

/// Physical connection policy for the installation selected by the operator.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sqlite {
    /// Admission for all queued and running durable mutation commands.
    #[serde(default)]
    pub writer: SqliteWriterSettings,
    #[serde(default = "Sqlite::path_default")]
    pub path: PathBuf,
    #[serde(default = "Sqlite::timeout_default")]
    pub timeout: u64,
    #[serde(default = "Sqlite::idle_timeout_default")]
    pub idle_timeout: u64,
    #[serde(default = "Sqlite::max_lifetime_default")]
    pub max_lifetime: u64,
    #[serde(default = "Sqlite::max_read_connections_default")]
    pub max_read_connections: u32,
    /// Startup-only native string, BLOB, and encoded table-row byte limit.
    #[serde(default = "Sqlite::max_value_bytes_default")]
    pub max_value_bytes: u32,
    /// Startup-only row count returned by one complete query execution.
    #[serde(default = "Sqlite::max_result_rows_default")]
    pub max_result_rows: usize,
    /// Startup-only logical data bytes returned by one complete query execution.
    #[serde(default = "Sqlite::max_result_bytes_default")]
    pub max_result_bytes: usize,
    /// Shared retained native row data/capacity, separate from runtime storage and RSS.
    #[serde(default = "Sqlite::result_storage_bytes_default")]
    pub result_storage_bytes: usize,
}

impl Default for Sqlite {
    fn default() -> Self {
        Sqlite {
            writer: SqliteWriterSettings::default(),
            path: Sqlite::path_default(),
            timeout: Sqlite::timeout_default(),
            idle_timeout: Sqlite::idle_timeout_default(),
            max_lifetime: Sqlite::max_lifetime_default(),
            max_read_connections: Sqlite::max_read_connections_default(),
            max_value_bytes: Self::max_value_bytes_default(),
            max_result_rows: Self::max_result_rows_default(),
            max_result_bytes: Self::max_result_bytes_default(),
            result_storage_bytes: Self::result_storage_bytes_default(),
        }
    }
}

impl Sqlite {
    /// Effective database file anchored below this installation or at the explicit external path.
    pub fn database_file(&self) -> PathBuf {
        self.path.clone()
    }

    /// Reject impossible database data policy before opening a native connection.
    pub fn validate(&self) -> NGResult<()> {
        self.writer.validate()?;
        if self.max_read_connections == 0
            || self.max_value_bytes == 0
            || i32::try_from(self.max_value_bytes).is_err()
            || self.max_result_rows == 0
            || isize::try_from(self.max_result_rows).is_err()
            || usize::try_from(self.max_value_bytes)
                .map_or(true, |bytes| self.max_result_bytes < bytes)
            || isize::try_from(self.max_result_bytes).is_err()
            || self.result_storage_bytes < self.max_result_bytes
            || isize::try_from(self.result_storage_bytes).is_err()
        {
            return Err(NGError::ConfigurationError(
                "Invalid SQLite connection/result data policy".into(),
            ));
        }
        if i32::try_from(self.timeout).is_err() {
            return Err(NGError::ConfigurationError(
                "SQLite busy timeout must fit the signed millisecond range".into(),
            ));
        }
        Ok(())
    }

    fn max_value_bytes_default() -> u32 {
        16 * 1024 * 1024
    }

    fn max_result_rows_default() -> usize {
        1_000_000
    }

    fn max_result_bytes_default() -> usize {
        64 * 1024 * 1024
    }

    fn result_storage_bytes_default() -> usize {
        256 * 1024 * 1024
    }

    fn path_default() -> PathBuf {
        "ng-gateway.db".into()
    }

    fn timeout_default() -> u64 {
        5000
    }

    fn idle_timeout_default() -> u64 {
        5000
    }

    fn max_lifetime_default() -> u64 {
        5000
    }

    fn max_read_connections_default() -> u32 {
        4
    }
}

/// Southward communication configuration
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Southward {
    /// Maximum simultaneously retained Ethernet capture interfaces; startup-only.
    #[serde(default = "Southward::default_capture_interface_limit")]
    ethernet_capture_max_interfaces: usize,
    /// Logical bytes reserved across native capture, retained models and source runtime; startup-only.
    #[serde(default = "Southward::default_capture_bytes")]
    ethernet_capture_max_bytes: usize,
    /// Maximum accepted configuration operations, including queued activations.
    #[serde(default = "Southward::configuration_max_pending_default")]
    configuration_max_pending: usize,
    /// Maximum serialized request bytes retained by accepted configuration work.
    #[serde(default = "Southward::default_configuration_queue_bytes")]
    configuration_max_pending_bytes: usize,
    /// Concurrent immutable material compilations across preview, writes and startup recovery.
    #[serde(default = "Southward::material_max_compiling_default")]
    material_max_compiling: usize,
    /// Logical material staging and compiled bytes retained across all channel generations.
    #[serde(default = "Southward::material_max_bytes_default")]
    material_max_bytes: usize,
    /// Absolute preparation stage timeout before opening a configuration SQL writer.
    #[serde(default = "Southward::default_material_prepare_ms")]
    material_prepare_timeout_ms: u64,
    /// Retry interval for coalesced ingress wake-ups; startup-only.
    #[serde(default = "Southward::default_ingress_retry_ms")]
    ingress_retry_interval_ms: u64,
    /// Maximum retained bytes for a single sample; startup-only resource budget.
    #[serde(default = "Southward::ingress_sample_bytes")]
    ingress_max_sample_bytes: usize,
    /// Maximum retained sample bytes for a channel.
    #[serde(default = "Southward::ingress_channel_bytes")]
    ingress_max_channel_bytes: usize,
    /// Maximum retained sample bytes across the gateway.
    #[serde(default = "Southward::ingress_state_bytes")]
    ingress_max_state_bytes: usize,
    /// Shared retained collection output and concurrent report patch staging bytes.
    #[serde(default = "Southward::ingress_pending_bytes")]
    ingress_max_pending_bytes: usize,
    /// API synchronous start wait timeout for driver connection (milliseconds)
    #[serde(default = "Southward::start_timeout_ms_default")]
    start_timeout_ms: AtomicU64Setting,
    /// Snapshot GC scan interval in milliseconds.
    #[serde(default = "Southward::default_snapshot_gc_ms")]
    snapshot_gc_interval_ms: AtomicU64Setting,
    /// Number of async snapshot GC workers.
    #[serde(default = "Southward::snapshot_gc_workers_default")]
    snapshot_gc_workers: AtomicUsizeSetting,
    /// Max devices to scan per snapshot GC tick.
    #[serde(default = "Southward::default_snapshot_tick_devices")]
    max_devices_per_snapshot_tick: AtomicUsizeSetting,
}

impl Default for Southward {
    fn default() -> Self {
        Self {
            ethernet_capture_max_interfaces: Self::default_capture_interface_limit(),
            ethernet_capture_max_bytes: Self::default_capture_bytes(),
            configuration_max_pending: Self::configuration_max_pending_default(),
            configuration_max_pending_bytes: Self::default_configuration_queue_bytes(),
            material_max_compiling: Self::material_max_compiling_default(),
            material_max_bytes: Self::material_max_bytes_default(),
            material_prepare_timeout_ms: Self::default_material_prepare_ms(),
            ingress_retry_interval_ms: Self::default_ingress_retry_ms(),
            ingress_max_sample_bytes: Self::ingress_sample_bytes(),
            ingress_max_channel_bytes: Self::ingress_channel_bytes(),
            ingress_max_state_bytes: Self::ingress_state_bytes(),
            ingress_max_pending_bytes: Self::ingress_pending_bytes(),
            start_timeout_ms: Southward::start_timeout_ms_default(),
            snapshot_gc_interval_ms: Southward::default_snapshot_gc_ms(),
            snapshot_gc_workers: Southward::snapshot_gc_workers_default(),
            max_devices_per_snapshot_tick: Southward::default_snapshot_tick_devices(),
        }
    }
}

impl Southward {
    /// Global physical Ethernet capture count budget across all driver instances.
    pub fn ethernet_capture_max_interfaces(&self) -> usize {
        self.ethernet_capture_max_interfaces
    }
    const fn default_capture_interface_limit() -> usize {
        16
    }
    /// Global logical capture buffer and queue byte budget, independent of RSS.
    pub fn ethernet_capture_max_bytes(&self) -> usize {
        self.ethernet_capture_max_bytes
    }
    const fn default_capture_bytes() -> usize {
        64 * 1024 * 1024
    }
    /// Gateway-wide compilation concurrency bound, retained through actual IO completion.
    pub fn material_max_compiling(&self) -> usize {
        self.material_max_compiling
    }
    /// Logical material byte admission; immutable resources retain this reservation.
    pub fn material_max_bytes(&self) -> usize {
        self.material_max_bytes
    }
    /// Absolute pre-transaction preparation budget, independent of driver connect retries.
    pub fn material_prepare_timeout_ms(&self) -> u64 {
        self.material_prepare_timeout_ms
    }
    const fn default_material_prepare_ms() -> u64 {
        5000
    }
    const fn material_max_compiling_default() -> usize {
        4
    }
    const fn material_max_bytes_default() -> usize {
        128 * 1024 * 1024
    }
    /// Configuration-operation admission count budget.
    pub fn configuration_max_pending(&self) -> usize {
        self.configuration_max_pending
    }
    /// Serialized configuration-request byte budget.
    pub fn configuration_max_pending_bytes(&self) -> usize {
        self.configuration_max_pending_bytes
    }
    const fn configuration_max_pending_default() -> usize {
        64
    }
    const fn default_configuration_queue_bytes() -> usize {
        16 * 1024 * 1024
    }
    /// Retry interval for pending ingress notifications.
    pub fn ingress_retry_interval_ms(&self) -> u64 {
        self.ingress_retry_interval_ms
    }
    const fn default_ingress_retry_ms() -> u64 {
        1000
    }
    /// Maximum sample size accepted into authoritative state.
    pub fn ingress_max_sample_bytes(&self) -> usize {
        self.ingress_max_sample_bytes
    }
    /// Channel share of the ingress state budget.
    pub fn ingress_max_channel_bytes(&self) -> usize {
        self.ingress_max_channel_bytes
    }
    /// Gateway-wide ingress state budget.
    pub fn ingress_max_state_bytes(&self) -> usize {
        self.ingress_max_state_bytes
    }
    /// Validate resource relations before any channel starts.
    pub fn validate_ingress_limits(&self) -> NGResult<()> {
        EthernetCaptureQuotaLimits::from(self).validate()?;
        SouthwardMaterialQuotaLimits::from(self).validate()?;
        if self.ingress_retry_interval_ms == 0
            || self.ingress_retry_interval_ms > 300_000
            || self.ingress_max_pending_bytes < self.ingress_max_sample_bytes
        {
            return Err(NGError::ConfigurationError(
                "ingress budgets require 0 < sample <= channel <= gateway bytes".into(),
            ));
        }
        SouthwardConfigurationQuotaLimits::from(self).validate()?;
        SouthwardRetainedStateLimits::from(self).validate()
    }
    /// Shared collection-result and concurrent report patch staging budget.
    pub fn ingress_max_pending_bytes(&self) -> usize {
        self.ingress_max_pending_bytes
    }
    const fn ingress_pending_bytes() -> usize {
        64 * 1024 * 1024
    }
    const fn ingress_sample_bytes() -> usize {
        1024 * 1024
    }
    const fn ingress_channel_bytes() -> usize {
        32 * 1024 * 1024
    }
    const fn ingress_state_bytes() -> usize {
        256 * 1024 * 1024
    }

    pub fn start_timeout_ms(&self) -> u64 {
        self.start_timeout_ms.get()
    }

    pub fn snapshot_gc_interval_ms(&self) -> u64 {
        self.snapshot_gc_interval_ms.get()
    }

    pub fn snapshot_gc_workers(&self) -> usize {
        self.snapshot_gc_workers.get()
    }

    pub fn max_devices_per_snapshot_tick(&self) -> usize {
        self.max_devices_per_snapshot_tick.get()
    }

    pub fn apply_runtime_patch(
        &self,
        patch: &PatchSouthwardSettingsRequest,
    ) -> Vec<RuntimeSettingKey> {
        let mut changed = Vec::new();
        if let Some(v) = patch.start_timeout_ms {
            if self.start_timeout_ms() != v {
                self.start_timeout_ms.set(v);
                changed.push(RuntimeSettingKey::GeneralSouthwardStartTimeoutMs);
            }
        }
        if let Some(v) = patch.snapshot_gc_interval_ms {
            self.snapshot_gc_interval_ms.set(v);
            changed.push(RuntimeSettingKey::GeneralSouthwardSnapshotGcIntervalMs);
        }
        if let Some(v) = patch.snapshot_gc_workers {
            self.snapshot_gc_workers
                .set(v.min(usize::MAX as u64) as usize);
            changed.push(RuntimeSettingKey::GeneralSouthwardSnapshotGcWorkers);
        }
        if let Some(v) = patch.max_devices_per_snapshot_tick {
            self.max_devices_per_snapshot_tick
                .set(v.min(usize::MAX as u64) as usize);
            changed.push(RuntimeSettingKey::GeneralSouthwardMaxDevicesPerSnapshotTick);
        }
        changed
    }

    fn start_timeout_ms_default() -> AtomicU64Setting {
        AtomicU64Setting::new(5000)
    }

    fn default_snapshot_gc_ms() -> AtomicU64Setting {
        AtomicU64Setting::new(60 * 1000)
    }
    fn snapshot_gc_workers_default() -> AtomicUsizeSetting {
        AtomicUsizeSetting::new(2)
    }
    fn default_snapshot_tick_devices() -> AtomicUsizeSetting {
        AtomicUsizeSetting::new(256)
    }
}

/// Startup limits for the original host Ethernet capture registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EthernetCaptureQuotaLimits {
    /// Number of concurrent distinct retained interface owners.
    pub max_interfaces: usize,
    /// Total shared native capture, model and runtime byte reservations.
    pub max_bytes: usize,
}

impl From<&Southward> for EthernetCaptureQuotaLimits {
    fn from(settings: &Southward) -> Self {
        Self {
            max_interfaces: settings.ethernet_capture_max_interfaces(),
            max_bytes: settings.ethernet_capture_max_bytes(),
        }
    }
}

impl EthernetCaptureQuotaLimits {
    /// Actual maximum supported number of interface owners.
    pub const MAX_INTERFACES: usize = 1024;

    /// Apply the existing native capture constructor limits before touching the file.
    pub fn validate(&self) -> NGResult<()> {
        if !(1..=Self::MAX_INTERFACES).contains(&self.max_interfaces) || self.max_bytes == 0 {
            return Err(NGError::ConfigurationError(
                "Ethernet capture requires 1..=1024 interface owners and a positive byte budget"
                    .into(),
            ));
        }
        Ok(())
    }
}

/// Startup policy for original Southward compilation, verification and retained material bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SouthwardMaterialQuotaLimits {
    /// Shared compilation and verification concurrency.
    pub max_compiling: usize,
    /// Total logical reserved bytes across staging and immutable compiled envelopes.
    pub max_bytes: usize,
    /// Absolute configuration preparation allowance.
    pub prepare_timeout_ms: u64,
}

impl From<&Southward> for SouthwardMaterialQuotaLimits {
    fn from(settings: &Southward) -> Self {
        Self {
            max_compiling: settings.material_max_compiling(),
            max_bytes: settings.material_max_bytes(),
            prepare_timeout_ms: settings.material_prepare_timeout_ms(),
        }
    }
}

impl SouthwardMaterialQuotaLimits {
    /// Upper concurrency across the existing original workers.
    pub const MAX_COMPILING: usize = 64;
    /// Minimum original byte reservation domain.
    pub const MIN_BYTES: usize = 1024;
    /// Maximum original byte reservation domain.
    pub const MAX_BYTES: usize = if Semaphore::MAX_PERMITS < 1024 * 1024 * 1024 {
        Semaphore::MAX_PERMITS
    } else {
        1024 * 1024 * 1024
    };
    /// Lower configuration preparation deadline, in milliseconds.
    pub const MIN_TIMEOUT_MS: u64 = 100;
    /// Upper configuration preparation deadline, in milliseconds.
    pub const MAX_TIMEOUT_MS: u64 = 60_000;

    /// Use the original preparation bounds at setup and before accepting a file edit.
    pub fn validate(&self) -> NGResult<()> {
        if !(1..=Self::MAX_COMPILING).contains(&self.max_compiling)
            || !(Self::MIN_BYTES..=Self::MAX_BYTES).contains(&self.max_bytes)
            || !(Self::MIN_TIMEOUT_MS..=Self::MAX_TIMEOUT_MS).contains(&self.prepare_timeout_ms)
        {
            return Err(NGError::ConfigurationError(
                "Invalid Southward material count, bytes or preparation deadline".into(),
            ));
        }
        Ok(())
    }
}

/// Boot-time admission for the original serialized Southward publication owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SouthwardConfigurationQuotaLimits {
    /// Maximum simultaneous original configuration publications.
    pub max_pending: usize,
    /// Maximum total serialized operation reservations.
    pub max_pending_bytes: usize,
}

impl From<&Southward> for SouthwardConfigurationQuotaLimits {
    fn from(settings: &Southward) -> Self {
        Self {
            max_pending: settings.configuration_max_pending(),
            max_pending_bytes: settings.configuration_max_pending_bytes(),
        }
    }
}

impl SouthwardConfigurationQuotaLimits {
    /// Both actual admission bounds must reserve at least one positive unit.
    pub fn validate(&self) -> NGResult<()> {
        if self.max_pending == 0 || self.max_pending_bytes == 0 {
            return Err(NGError::ConfigurationError(
                "Southward configuration admission requires positive count and byte budgets".into(),
            ));
        }
        Ok(())
    }
}

/// Policy governing authoritative latest state, shared by every channel generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SouthwardRetainedStateLimits {
    /// Startup sample-size boundary retained through online changes.
    pub max_sample_bytes: usize,
    /// Retained-state share offered to each channel.
    pub max_channel_bytes: usize,
    /// Gateway-wide authoritative retained-state budget.
    pub max_state_bytes: usize,
}

impl From<&Southward> for SouthwardRetainedStateLimits {
    fn from(settings: &Southward) -> Self {
        Self {
            max_sample_bytes: settings.ingress_max_sample_bytes(),
            max_channel_bytes: settings.ingress_max_channel_bytes(),
            max_state_bytes: settings.ingress_max_state_bytes(),
        }
    }
}

impl SouthwardRetainedStateLimits {
    /// The original parent and per-sample constraints apply to both startup and live admission.
    pub fn validate(&self) -> NGResult<()> {
        if self.max_sample_bytes == 0
            || self.max_sample_bytes > self.max_channel_bytes
            || self.max_channel_bytes > self.max_state_bytes
        {
            return Err(NGError::ConfigurationError(
                "ingress budgets require 0 < sample <= channel <= gateway bytes".into(),
            ));
        }
        Ok(())
    }
}

/// Northward communication configuration
#[derive(Debug, Clone, Deserialize)]
pub struct Northward {
    /// Admission budget for durable application configuration publication.
    #[serde(default)]
    pub app_configuration: AppConfigurationSettings,
    /// Host-owned extension storage admission and result limits.
    #[serde(default)]
    pub extension_store: ExtensionStoreSettings,
    /// Global command/RPC event admissions, including queued and executing work.
    #[serde(default = "Northward::events_max_pending_default")]
    events_max_pending: usize,
    /// Global serialized event payload budget, shared across queue rebuilds.
    #[serde(default = "Northward::events_max_bytes_default")]
    events_max_bytes: usize,
    /// Maximum serialized size of one command/RPC event.
    #[serde(default = "Northward::event_max_bytes_default")]
    event_max_bytes: usize,
    /// Concurrent gateway command handlers across all event processors.
    #[serde(default = "Northward::default_event_concurrency")]
    events_max_in_flight: usize,
    /// Maximum nesting of command/RPC JSON, checked before cloning or serialization.
    #[serde(default = "Northward::event_max_depth_default")]
    event_max_depth: usize,
    /// Internal bounded queue capacity for northward manager
    #[serde(default = "Northward::queue_capacity_default")]
    queue_capacity: usize,
    /// API synchronous start wait timeout for northward app (milliseconds)
    #[serde(default = "Northward::start_timeout_ms_default")]
    start_timeout_ms: AtomicU64Setting,
}

impl Default for Northward {
    fn default() -> Self {
        Self {
            app_configuration: AppConfigurationSettings::default(),
            extension_store: ExtensionStoreSettings::default(),
            events_max_pending: Self::events_max_pending_default(),
            events_max_bytes: Self::events_max_bytes_default(),
            event_max_bytes: Self::event_max_bytes_default(),
            events_max_in_flight: Self::default_event_concurrency(),
            event_max_depth: Self::event_max_depth_default(),
            queue_capacity: Northward::queue_capacity_default(),
            start_timeout_ms: Northward::start_timeout_ms_default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct AppConfigurationSettings {
    pub max_pending: usize,
    pub max_request_bytes: usize,
}

impl Default for AppConfigurationSettings {
    fn default() -> Self {
        Self {
            max_pending: 8,
            max_request_bytes: 8 * 1024 * 1024,
        }
    }
}

impl AppConfigurationSettings {
    /// Maximum number of original publication tasks and permits.
    pub const MAX_PENDING: usize = 64;
    /// Smallest supported encoded app configuration.
    pub const MIN_REQUEST_BYTES: usize = 1024;
    /// Maximum individual encoded configuration.
    pub const MAX_REQUEST_BYTES: usize = 16 * 1024 * 1024;

    pub fn validate(&self) -> NGResult<()> {
        if self.max_pending == 0
            || self.max_pending > Self::MAX_PENDING
            || !(Self::MIN_REQUEST_BYTES..=Self::MAX_REQUEST_BYTES)
                .contains(&self.max_request_bytes)
            || self
                .max_pending
                .checked_mul(self.max_request_bytes)
                .is_none_or(|total| total > 128 * 1024 * 1024)
        {
            return Err(NGError::ConfigurationError(
                "Invalid northward app configuration admission budget".into(),
            ));
        }
        Ok(())
    }
}

/// Extension-storage policy loaded at boot and captured by the owner per operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExtensionStoreSettings {
    /// Maximum accepted requests whose work or response is still owned by the host.
    pub max_pending: usize,
    /// Combined request and reserved response bytes across all accepted requests.
    pub max_bytes: usize,
    /// Maximum compact serialized request size.
    pub max_request_bytes: usize,
    /// Maximum serialized result size, reserved before admission.
    pub max_result_bytes: usize,
    /// Maximum keys in one request or result.
    pub max_keys: usize,
    /// Maximum JSON nesting, up to 64 levels including the value root. The
    /// internal request envelope also consumes the decoder's nesting budget.
    pub max_json_depth: usize,
    /// Absolute request lifetime, beginning before host admission.
    pub request_timeout_ms: u64,
}

impl Default for ExtensionStoreSettings {
    fn default() -> Self {
        Self {
            max_pending: 128,
            max_bytes: 16 * 1024 * 1024,
            max_request_bytes: 256 * 1024,
            max_result_bytes: 256 * 1024,
            max_keys: 256,
            max_json_depth: 32,
            request_timeout_ms: 5000,
        }
    }
}

impl ExtensionStoreSettings {
    /// Physical upper bound of the original mailbox and all configurable count/byte limits.
    pub const MAX_PERMITS: usize = if Semaphore::MAX_PERMITS < u32::MAX as usize {
        Semaphore::MAX_PERMITS
    } else {
        u32::MAX as usize
    };
    /// Minimum result reservation, including the response envelope.
    pub const MIN_RESULT_BYTES: usize = 64;
    /// Highest supported number of keys in one admitted operation.
    pub const MAX_KEYS: usize = 1024;
    /// Highest supported JSON nesting, including the value root.
    pub const MAX_JSON_DEPTH: usize = 64;
    /// Highest supported lifetime for a single operation, in milliseconds.
    pub const MAX_REQUEST_TIMEOUT_MS: u64 = 300_000;

    /// Reject configurations that cannot reserve one bounded request and reply.
    pub fn validate(&self) -> NGResult<()> {
        if self.max_pending == 0
            || self.max_pending > Self::MAX_PERMITS
            || self.max_request_bytes == 0
            || self.max_result_bytes < Self::MIN_RESULT_BYTES
            || self
                .max_request_bytes
                .checked_add(self.max_result_bytes)
                .is_none_or(|sum| sum > self.max_bytes)
            || self.max_bytes > Self::MAX_PERMITS
            || !(1..=Self::MAX_KEYS).contains(&self.max_keys)
            || !(1..=Self::MAX_JSON_DEPTH).contains(&self.max_json_depth)
            || !(1..=Self::MAX_REQUEST_TIMEOUT_MS).contains(&self.request_timeout_ms)
        {
            return Err(NGError::ConfigurationError(
                "Invalid extension store admission, JSON, response or deadline budget".into(),
            ));
        }
        Ok(())
    }
}

impl Northward {
    pub fn event_max_depth(&self) -> usize {
        self.event_max_depth
    }
    fn event_max_depth_default() -> usize {
        32
    }
    pub fn events_max_pending(&self) -> usize {
        self.events_max_pending
    }
    pub fn events_max_bytes(&self) -> usize {
        self.events_max_bytes
    }
    pub fn event_max_bytes(&self) -> usize {
        self.event_max_bytes
    }
    pub fn events_max_in_flight(&self) -> usize {
        self.events_max_in_flight
    }

    /// Validate the same policy used by the actual event admission owner.
    pub fn validate_event_limits(&self) -> NGResult<()> {
        NorthwardEventQuotaLimits::from(self).validate()
    }

    fn events_max_pending_default() -> usize {
        1024
    }
    fn events_max_bytes_default() -> usize {
        16 * 1024 * 1024
    }
    fn event_max_bytes_default() -> usize {
        1024 * 1024
    }
    fn default_event_concurrency() -> usize {
        64
    }

    pub fn queue_capacity(&self) -> usize {
        self.queue_capacity
    }

    pub fn apply_runtime_patch(
        &self,
        patch: &PatchNorthwardSettingsRequest,
    ) -> Vec<RuntimeSettingKey> {
        let mut changed = Vec::new();
        if let Some(v) = patch.start_timeout_ms {
            if self.start_timeout_ms() != v {
                self.start_timeout_ms.set(v);
                changed.push(RuntimeSettingKey::GeneralNorthwardStartTimeoutMs);
            }
        }
        changed
    }

    pub fn start_timeout_ms(&self) -> u64 {
        self.start_timeout_ms.get()
    }

    fn queue_capacity_default() -> usize {
        10000
    }

    fn start_timeout_ms_default() -> AtomicU64Setting {
        AtomicU64Setting::new(5000)
    }
}

/// Effective validation and admission policy shared by all northward event queues.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NorthwardEventQuotaLimits {
    /// Maximum retained events across send, queue and execution stages.
    pub max_pending: usize,
    /// Maximum logical encoded bytes retained across all the events.
    pub max_bytes: usize,
    /// Maximum encoded bytes validated at the start of one submission.
    pub max_event_bytes: usize,
    /// Maximum concurrently dispatched handlers.
    pub max_in_flight: usize,
    /// Maximum JSON nesting validated at the start of one submission.
    pub max_json_depth: usize,
}

impl From<&Northward> for NorthwardEventQuotaLimits {
    fn from(settings: &Northward) -> Self {
        Self {
            max_pending: settings.events_max_pending,
            max_bytes: settings.events_max_bytes,
            max_event_bytes: settings.event_max_bytes,
            max_in_flight: settings.events_max_in_flight,
            max_json_depth: settings.event_max_depth,
        }
    }
}

impl NorthwardEventQuotaLimits {
    /// Upper bound retained from the original count and encoded-byte budgets.
    pub const MAX_AGGREGATE: usize = if (u32::MAX as usize) < Semaphore::MAX_PERMITS {
        u32::MAX as usize
    } else {
        Semaphore::MAX_PERMITS
    };

    /// Maximum JSON nesting supported by the original event parser.
    pub const MAX_JSON_DEPTH: usize = 128;

    /// Apply the same cross-field bounds to startup settings and online policy.
    pub fn validate(&self) -> NGResult<()> {
        if !(1..=Self::MAX_JSON_DEPTH).contains(&self.max_json_depth) {
            return Err(NGError::ConfigurationError(
                "Northward event JSON depth must be between 1 and 128".into(),
            ));
        }
        if self.max_in_flight == 0
            || self.max_in_flight > self.max_pending
            || self.max_event_bytes == 0
            || self.max_event_bytes > self.max_bytes
            || self.max_bytes > Self::MAX_AGGREGATE
            || self.max_pending > Self::MAX_AGGREGATE
        {
            return Err(NGError::ConfigurationError("Northward event limits require 0 < in-flight <= pending and 0 < single bytes <= total bytes, within u32 capacity".into()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tls_pem_policy_tests {
    use super::*;

    #[test]
    fn invalid_pem_resource_policy_is_rejected_before_material_io() {
        let valid = TlsPemLimits::default();
        assert!(valid.validate().is_ok());
        for invalid in [
            TlsPemLimits {
                max_encoded_bytes: usize::MAX,
                ..valid
            },
            TlsPemLimits {
                max_der_block_bytes: valid.max_encoded_bytes + 1,
                ..valid
            },
            TlsPemLimits {
                max_der_total_bytes: valid.max_der_block_bytes - 1,
                ..valid
            },
            TlsPemLimits {
                max_certificates: 0,
                ..valid
            },
            TlsPemLimits {
                max_certificates: 65,
                ..valid
            },
        ] {
            assert!(invalid.validate().is_err());
        }
    }
}

#[cfg(test)]
mod tls_identity_configuration_tests {
    use super::*;
    #[test]
    fn obsolete_security_fields_fail_instead_of_silently_disabling_tls() {
        assert!(serde_json::from_value::<Web>(serde_json::json!({})).is_ok());
        assert!(serde_json::from_value::<General>(serde_json::json!({})).is_ok());
        assert!(
            serde_json::from_value::<Web>(serde_json::json!({"ssl":{"enabled":true}})).is_err()
        );
        assert!(
            serde_json::from_value::<General>(serde_json::json!({"ca_cert_path":"old"})).is_err()
        );
        assert!(serde_json::from_value::<WebTls>(serde_json::json!({"mode":"auto"})).is_err());
    }
    #[test]
    fn explicit_managed_source_and_second_based_lifecycle_have_checked_bounds() -> NGResult<()> {
        let good=serde_json::from_value::<WebTls>(serde_json::json!({"mode":"managed","store":"pki/web","dns_names":["localhost"],"leaf_valid_seconds":10,"renew_before_seconds":4,"check_interval_ms":1000}))
            .map_err(|_|NGError::ConfigurationError("test source".into()))?;
        good.validate(5678)?;
        for value in [
            serde_json::json!({"mode":"managed","store":"pki/web","dns_names":[]}),
            serde_json::json!({"mode":"provided","certificate":"cert","private_key":"key","port":5678}),
            serde_json::json!({"mode":"managed","store":"pki/web","dns_names":["localhost"],"leaf_valid_seconds":10,"renew_before_seconds":10}),
            serde_json::json!({"mode":"managed","store":"pki/web","dns_names":["localhost"],"leaf_valid_seconds":10,"renew_before_seconds":4,"check_interval_ms":5000}),
        ] {
            let policy = serde_json::from_value::<WebTls>(value)
                .map_err(|_| NGError::ConfigurationError("test source".into()))?;
            assert!(policy.validate(5678).is_err());
        }
        Ok(())
    }
}

#[cfg(test)]
mod template_import_policy_tests {
    use super::{RuntimeSettings, TemplateImport, Web};
    use ng_gateway_sdk::ui_schema::workbook::TemplateReadLimits;
    use std::error::Error as StdError;

    #[test]
    fn template_import_defaults_fit_the_original_runtime_and_invalid_policy_fails_closed(
    ) -> Result<(), Box<dyn StdError>> {
        let policy = TemplateImport::default();
        policy.validate()?;
        // The driver integration test exercises this exact published default profile.
        let profile: TemplateReadLimits = serde_json::from_str(include_str!(
            "../../ng-gateway-southward/s7/tests/fixtures/import-profile.json"
        ))?;
        assert_eq!(
            serde_json::to_value(policy.limits)?,
            serde_json::to_value(profile)?
        );
        assert!(
            policy.capacity_bytes + policy.limits.max_file_bytes
                <= RuntimeSettings::default().storage_bytes
        );
        let mut invalid = policy;
        invalid.capacity_bytes = invalid.limits.capacity_floor()?.saturating_sub(1);
        assert!(invalid.validate().is_err());
        let mut invalid = policy;
        invalid.limits.max_errors = 0;
        assert!(invalid.validate().is_err());
        let mut invalid = policy;
        invalid.limits.max_entry_bytes = invalid.limits.max_expanded_bytes + 1;
        assert!(invalid.validate().is_err());
        assert!(serde_json::from_str::<Web>(
            r#"{"template_import":{"limits":{"unexpected_limit":1}}}"#
        )
        .is_err());
        Ok(())
    }
}
