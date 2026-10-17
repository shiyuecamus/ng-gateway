use crate::{
    constants::{CERT_DIR, DATA_DIR, ENV_PREFIX, ENV_SEPARATOR},
    domain::prelude::{
        LoggingOutputFormat as ApiLoggingOutputFormat,
        LoggingRotationMode as ApiLoggingRotationMode,
        LoggingTimeRotation as ApiLoggingTimeRotation, PatchCollectorSettingsRequest,
        PatchLoggingCleanupSettingsRequest, PatchLoggingOutputSettingsRequest,
        PatchNorthwardSettingsRequest, PatchRetryPolicyRequest, PatchSouthwardSettingsRequest,
        RuntimeSettingKey,
    },
};
use arc_swap::ArcSwap;
use config::{Config, File};
use ng_gateway_error::{NGError, NGResult};
use ng_gateway_sdk::retry::RetryPolicy;
use serde::{self, Deserialize, Serialize};
use std::{
    cmp,
    ops::Deref,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
};
use sysinfo::System;

#[derive(Debug, Clone)]
pub struct Settings {
    inner: Arc<Inner>,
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
    pub fn new(config_path: String) -> NGResult<Self> {
        let config_path_buf = PathBuf::from(config_path.clone());
        let builder = Config::builder()
            .add_source(File::with_name(config_path.as_str()).required(false)) // 加载文件配置
            .add_source(
                config::Environment::with_prefix(ENV_PREFIX)
                    .separator(ENV_SEPARATOR)
                    .try_parsing(true)
                    .list_separator(",") // list separator
                    .with_list_parse_key("db.cache.redis.cluster.nodes")
                    .with_list_parse_key("web.cors.whitelist.origins")
                    .with_list_parse_key("web.authentication.allowed_ws_origins")
                    .with_list_parse_key("web.cors.whitelist.methods")
                    .with_list_parse_key("web.cors.whitelist.headers")
                    .with_list_parse_key("web.cors.whitelist.expose_headers"),
            );
        let inner: Inner = builder.build()?.try_deserialize()?;
        inner.general.southward.validate_ingress_limits()?;
        inner.general.northward.validate_event_limits()?;
        inner.general.northward.extension_store.validate()?;
        inner.general.control.validate()?;
        inner.general.engineering.validate()?;
        inner.general.capabilities.validate()?;
        if !(1..=300_000).contains(&inner.general.shutdown_timeout_ms) {
            return Err(NGError::ConfigurationError(
                "general.shutdown_timeout_ms must be in 1..=300000".into(),
            ));
        }
        Ok(Self {
            inner: Arc::new(inner),
            config_path: Arc::new(config_path_buf),
        })
    }

    /// Returns the config path used to load settings (typically `gateway.toml`).
    #[inline]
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
    #[inline]
    pub fn new(value: u64) -> Self {
        Self(Arc::new(AtomicU64::new(value)))
    }

    #[inline]
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    #[inline]
    fn set(&self, value: u64) {
        self.0.store(value, Ordering::Relaxed);
    }
}

impl<'de> Deserialize<'de> for AtomicU64Setting {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let v = u64::deserialize(deserializer)?;
        Ok(Self::new(v))
    }
}

/// Atomic runtime setting wrapper for `usize` values.
#[derive(Debug, Clone)]
pub struct AtomicUsizeSetting(Arc<AtomicUsize>);

impl AtomicUsizeSetting {
    #[inline]
    pub fn new(value: usize) -> Self {
        Self(Arc::new(AtomicUsize::new(value)))
    }

    #[inline]
    pub fn get(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }

    #[inline]
    fn set(&self, value: usize) {
        self.0.store(value, Ordering::Relaxed);
    }
}

impl<'de> Deserialize<'de> for AtomicUsizeSetting {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let v = usize::deserialize(deserializer)?;
        Ok(Self::new(v))
    }
}

/// Lock-free runtime setting wrapper for structured `RetryPolicy`.
///
/// # Design
/// - Clone is cheap (internally swaps an `Arc<RetryPolicy>`).
/// - Deserializes from the `RetryPolicy` TOML/env structure directly.
#[derive(Debug)]
pub struct RetryPolicySetting(ArcSwap<RetryPolicy>);

impl RetryPolicySetting {
    #[inline]
    pub fn new(value: RetryPolicy) -> Self {
        Self(ArcSwap::from_pointee(value))
    }

    #[inline]
    pub fn get(&self) -> RetryPolicy {
        *self.0.load().as_ref()
    }

    #[inline]
    fn set(&self, value: RetryPolicy) {
        self.0.store(Arc::new(value));
    }
}

impl Clone for RetryPolicySetting {
    #[inline]
    fn clone(&self) -> Self {
        Self(ArcSwap::new(self.0.load_full()))
    }
}

impl<'de> Deserialize<'de> for RetryPolicySetting {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let v = RetryPolicy::deserialize(deserializer)?;
        Ok(Self::new(v))
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Inner {
    #[serde(default)]
    pub general: General,
    #[serde(default)]
    pub logging: Logging,
    #[serde(default)]
    pub web: Web,
    #[serde(default)]
    pub db: Db,
    #[serde(default)]
    pub cache: Cache,
}

#[derive(Debug, Clone, Deserialize)]
pub struct General {
    /// Persistent issuer/scope revocation knowledge and owned admission budgets.
    #[serde(default)]
    pub revocation: crate::domain::revocation::RevocationLimits,
    /// Offline engineering admission, schema validation and immutable asset budgets.
    #[serde(default)]
    pub engineering: EngineeringSettings,
    /// Startup-only registered observation admission.
    #[serde(default)]
    pub capabilities: CapabilitySettings,
    /// Process-resident native artifact admission limits. These are not RSS limits.
    #[serde(default)]
    pub native_libraries: NativeLibrarySettings,
    /// Durable control admission and execution limits; there is no global enable switch.
    #[serde(default)]
    pub control: ControlSettings,
    /// Total gateway shutdown budget; timeout preserves unconfirmed runtime owners.
    #[serde(default = "General::shutdown_timeout_ms_default")]
    pub shutdown_timeout_ms: u64,
    /// Runtime root directory for all relative paths.
    ///
    /// # What this controls
    /// The gateway uses many relative paths by design (e.g. `./data`, `./drivers`, `./plugins`,
    /// `./certs`, `./pki`). This field defines the directory that those relative paths are
    /// resolved from by changing the process working directory at startup.
    ///
    /// # Best practice
    /// - Linux packages (systemd): keep `runtime_dir="."` and rely on `WorkingDirectory=...`.
    /// - Containers/K8s: set an absolute path (e.g. `/var/lib/ng-gateway`) via config or env.
    ///
    /// # Environment override
    /// - `NG__GENERAL__RUNTIME_DIR=/var/lib/ng-gateway`
    #[serde(default = "General::runtime_dir_default")]
    pub runtime_dir: String,
    #[serde(default = "General::ca_cert_path_default")]
    pub ca_cert_path: String,
    #[serde(default = "General::ca_key_path_default")]
    pub ca_key_path: String,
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
            revocation: crate::domain::revocation::RevocationLimits::default(),
            engineering: EngineeringSettings::default(),
            capabilities: CapabilitySettings::default(),
            native_libraries: NativeLibrarySettings::default(),
            control: ControlSettings::default(),
            shutdown_timeout_ms: General::shutdown_timeout_ms_default(),
            runtime_dir: General::runtime_dir_default(),
            ca_cert_path: General::ca_cert_path_default(),
            ca_key_path: General::ca_key_path_default(),
            wifi_country_code: General::wifi_country_code_default(),
            collector: Collector::default(),
            northward: Northward::default(),
            southward: Southward::default(),
        }
    }
}

/// Observational admission is independent of telemetry and physical control queues.
#[derive(Debug, Clone, Deserialize, Serialize)]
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
    /// Absolute trusted W3C XSD validator executable.
    pub validator_path: PathBuf,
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
    /// libxml2 allocation ceiling passed to the child validator.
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
    /// Complete GOOSE source relationship/type traversal work per admitted preflight.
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
            validator_path: PathBuf::from("/usr/bin/xmllint"),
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
        if self.asset_dir.as_os_str().is_empty()
            || !self.validator_path.is_absolute()
            || !self.prlimit_path.is_absolute()
            || !(1..=16).contains(&self.max_jobs)
            || !(1..=1024).contains(&self.max_cached_models)
            || self.max_input_bytes == 0
            || self.max_input_bytes > 64 * 1024 * 1024
            || self.max_model_bytes == 0
            || self.max_model_bytes > 512 * 1024 * 1024
            || self.model_pool_bytes < self.max_model_bytes
            || self.model_pool_bytes > u32::MAX as usize
            || self.max_diagnostic_bytes == 0
            || self.max_diagnostic_bytes > 1024 * 1024
            || !(1..=300_000).contains(&self.request_timeout_ms)
            || self.validator_timeout_ms == 0
            || self.validator_timeout_ms > self.request_timeout_ms
            || self.validator_heap_bytes == 0
            || self.validator_heap_bytes > 2 * 1024 * 1024 * 1024
            || self.validator_address_space_bytes < self.validator_heap_bytes
            || self.max_assets == 0
            || self.max_assets > 100_000
            || self.max_asset_bytes < self.max_input_bytes as u64
            || !(1..=256).contains(&self.max_preview_page)
            || !(4096..=1024 * 1024).contains(&self.max_browse_bytes)
            || !(1..=1_000_000).contains(&self.max_comparison_items)
            || !(4096..=64 * 1024 * 1024).contains(&self.max_comparison_bytes)
            || !(1..=64 * 1024 * 1024).contains(&self.max_comparison_work)
            || !(1..=64 * 1024 * 1024).contains(&self.max_source_work)
            || !(4096..=64 * 1024 * 1024).contains(&self.max_source_bytes)
            || !(1..=65536).contains(&self.max_mapping_points)
            || !(4096..=64 * 1024 * 1024).contains(&self.max_mapping_bytes)
            || !(1..=1_000_000).contains(&self.max_publications)
            || !(4096..=i64::MAX as u64).contains(&self.max_publication_bytes)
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
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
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

impl From<&NativeLibrarySettings> for ng_gateway_sdk::plugin_identity::resident::NativeImageLimits {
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
        ng_gateway_sdk::plugin_identity::resident::NativeImageLimits::from(self)
            .validate()
            .map_err(|error| NGError::ConfigurationError(error.to_string()))
    }
}

/// Startup limits for the shared control coordinator and retained audit.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ControlSettings {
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
        let semaphore_limit = (u32::MAX as usize).min(tokio::sync::Semaphore::MAX_PERMITS);
        if self.max_preflight == 0
            || self.max_preflight > semaphore_limit
            || self.max_preflight_bytes == 0
            || self.max_preflight_bytes > semaphore_limit
            || self.max_request_bytes > self.max_preflight_bytes as u64
            || self.max_pending == 0
            || self.max_pending > semaphore_limit
            || self.max_pending_bytes == 0
            || self.max_pending_bytes > semaphore_limit
            || self.max_request_bytes == 0
            || self.max_request_bytes > self.max_pending_bytes as u64
            || self.max_operations == 0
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

impl From<&ControlSettings> for crate::domain::control::ControlCapacity {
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
    #[serde(default)]
    pub control: LoggingControl,
    #[serde(default)]
    pub output: LoggingOutputSetting,
    #[serde(default)]
    pub cleanup: LoggingCleanupSetting,
}

/// Log control runtime configuration (global + per-channel overrides).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct LoggingControl {
    /// Default TTL for all override scopes (channel/app/...), in milliseconds.
    #[serde(default = "LoggingControl::override_default_ttl_ms_default")]
    pub override_default_ttl_ms: u64,
    /// Minimum allowed TTL for overrides (guardrail), in milliseconds.
    #[serde(default = "LoggingControl::override_min_ttl_ms_default")]
    pub override_min_ttl_ms: u64,
    /// Maximum allowed TTL for overrides (guardrail), in milliseconds.
    #[serde(default = "LoggingControl::override_max_ttl_ms_default")]
    pub override_max_ttl_ms: u64,
    #[serde(default = "LoggingControl::override_cleanup_interval_ms_default")]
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
            override_default_ttl_ms: Self::override_default_ttl_ms_default(),
            override_min_ttl_ms: Self::override_min_ttl_ms_default(),
            override_max_ttl_ms: Self::override_max_ttl_ms_default(),
            override_cleanup_interval_ms: Self::override_cleanup_interval_ms_default(),
            ingest_queue_capacity: Self::ingest_queue_capacity_default(),
        }
    }
}

impl LoggingControl {
    fn override_default_ttl_ms_default() -> u64 {
        5 * 60 * 1000
    }
    fn override_min_ttl_ms_default() -> u64 {
        10 * 1000
    }
    fn override_max_ttl_ms_default() -> u64 {
        30 * 60 * 1000
    }
    fn override_cleanup_interval_ms_default() -> u64 {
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
    #[inline]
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
pub struct LoggingOutputSetting(ArcSwap<LoggingOutput>);

impl LoggingOutputSetting {
    #[inline]
    pub fn new(v: LoggingOutput) -> Self {
        Self(ArcSwap::from_pointee(v))
    }

    #[inline]
    pub fn get(&self) -> LoggingOutput {
        self.0.load_full().as_ref().clone()
    }

    #[inline]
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
    #[inline]
    fn clone(&self) -> Self {
        Self(ArcSwap::new(self.0.load_full()))
    }
}

impl<'de> Deserialize<'de> for LoggingOutputSetting {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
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
    #[inline]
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
    #[inline]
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
    #[serde(default = "LoggingFileRetention::max_total_size_mb_default")]
    pub max_total_size_mb: u64,
}

impl Default for LoggingFileRetention {
    fn default() -> Self {
        Self {
            max_days: Self::max_days_default(),
            max_total_size_mb: Self::max_total_size_mb_default(),
        }
    }
}

impl LoggingFileRetention {
    fn max_days_default() -> u32 {
        7
    }
    fn max_total_size_mb_default() -> u64 {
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
pub struct LoggingCleanupSetting(ArcSwap<LoggingCleanup>);

impl LoggingCleanupSetting {
    #[inline]
    pub fn new(v: LoggingCleanup) -> Self {
        Self(ArcSwap::from_pointee(v))
    }

    #[inline]
    pub fn get(&self) -> LoggingCleanup {
        self.0.load_full().as_ref().clone()
    }

    #[inline]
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
    #[inline]
    fn clone(&self) -> Self {
        Self(ArcSwap::new(self.0.load_full()))
    }
}

impl<'de> Deserialize<'de> for LoggingCleanupSetting {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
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
    fn shutdown_timeout_ms_default() -> u64 {
        60_000
    }
    fn runtime_dir_default() -> String {
        ".".into()
    }

    fn ca_cert_path_default() -> String {
        "ca.crt".into()
    }

    fn ca_key_path_default() -> String {
        "ca.key".into()
    }

    fn wifi_country_code_default() -> String {
        "CN".into()
    }

    /// Resolve CA certificate path under the runtime root.
    ///
    /// # Rules
    /// - If the configured value looks like a path (contains `/` or starts with `.`),
    ///   it is treated as an explicit path and returned as-is.
    /// - Otherwise it is treated as a file name under `CERT_DIR` (default: `./certs`).
    pub fn ca_cert_path_resolved(&self) -> String {
        resolve_cert_path(&self.ca_cert_path)
    }

    /// Resolve CA private key path under the runtime root.
    ///
    /// See `ca_cert_path_resolved()` for the resolution rules.
    pub fn ca_key_path_resolved(&self) -> String {
        resolve_cert_path(&self.ca_key_path)
    }
}

/// Resolve a certificate-related path under `CERT_DIR` when a bare file name is provided.
fn resolve_cert_path(value: &str) -> String {
    let v = value.trim();
    if v.is_empty() {
        return v.to_string();
    }
    if v.starts_with('.') || v.contains('/') {
        return v.to_string();
    }
    format!("{}/{}", CERT_DIR, v)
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
    #[serde(default = "Collector::retry_policy_default")]
    retry_policy: RetryPolicySetting,
}

impl Default for Collector {
    fn default() -> Self {
        Collector {
            collection_timeout_ms: Collector::collection_timeout_ms_default(),
            max_concurrent_collections: Collector::max_concurrent_collections_default(),
            retry_policy: Collector::retry_policy_default(),
        }
    }
}

impl Collector {
    #[inline]
    pub fn collection_timeout_ms(&self) -> u64 {
        self.collection_timeout_ms.get()
    }

    #[inline]
    pub fn max_concurrent_collections(&self) -> usize {
        self.max_concurrent_collections.get()
    }

    #[inline]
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
    ) -> Vec<RuntimeSettingKey> {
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
        if let Some(v) = &patch.retry_policy {
            let cur = self.retry_policy();
            let next = apply_retry_policy_patch(cur, v);
            if cur != next {
                self.retry_policy.set(next);
                changed.extend(changed_retry_policy_keys(cur, next));
            }
        }

        changed
    }

    fn collection_timeout_ms_default() -> AtomicU64Setting {
        AtomicU64Setting::new(30000)
    }

    fn max_concurrent_collections_default() -> AtomicUsizeSetting {
        AtomicUsizeSetting::new(200)
    }

    fn retry_policy_default() -> RetryPolicySetting {
        RetryPolicySetting::new(RetryPolicy::default())
    }
}

#[inline]
fn apply_retry_policy_patch(mut cur: RetryPolicy, patch: &PatchRetryPolicyRequest) -> RetryPolicy {
    if let Some(v) = patch.max_attempts {
        cur.max_attempts = v;
    }
    if let Some(v) = patch.initial_interval_ms {
        cur.initial_interval_ms = v;
    }
    if let Some(v) = patch.max_interval_ms {
        cur.max_interval_ms = v;
    }
    if let Some(v) = patch.randomization_factor {
        cur.randomization_factor = v;
    }
    if let Some(v) = patch.multiplier {
        cur.multiplier = v;
    }
    if let Some(v) = patch.max_elapsed_time_ms {
        cur.max_elapsed_time_ms = v;
    }
    cur
}

#[inline]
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

#[derive(Debug, Clone, Deserialize)]
pub struct Web {
    #[serde(default = "Web::router_prefix_default")]
    pub router_prefix: String,
    #[serde(default = "Web::host_default")]
    pub host: String,
    #[serde(default = "Web::port_default")]
    pub port: u16,
    #[serde(default = "Web::workers_default")]
    pub workers: i32,
    /// Static UI (admin console) serving configuration.
    ///
    /// This enables a "single process / single container" distribution model:
    /// the gateway serves both API and the web UI on the same HTTP port.
    #[serde(default)]
    pub ui: WebUi,
    #[serde(default)]
    pub ssl: SSLWithCert,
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
            ssl: Default::default(),
            cors: Default::default(),
            workers: Web::workers_default(),
            jwt: Default::default(),
            authentication: Default::default(),
        }
    }
}

impl Web {
    fn router_prefix_default() -> String {
        "/api".into()
    }

    fn port_default() -> u16 {
        5678
    }

    fn host_default() -> String {
        "0.0.0.0".into()
    }

    fn workers_default() -> i32 {
        0 // 默认使用 CPU 数量
    }

    /// Get actual number of workers based on configuration
    pub fn get_worker_count(&self) -> usize {
        match self.workers {
            0 => System::new_all().cpus().len(),
            n if n > 0 => n as usize,
            n => cmp::max(
                1,
                (System::new_all().cpus().len() as i32 / n.abs()) as usize,
            ),
        }
    }
}

/// Web UI serving configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct WebUi {
    /// Enable serving UI from the gateway process.
    #[serde(default = "WebUi::enabled_default")]
    pub enabled: bool,

    /// Serving mode for UI assets.
    #[serde(default)]
    pub mode: WebUiMode,

    /// Filesystem root directory for UI assets when `mode = "filesystem"`.
    ///
    /// Expected to contain `index.html` plus `css/`, `js/`... (Vite dist output).
    #[serde(default = "WebUi::filesystem_root_default")]
    pub filesystem_root: String,
}

impl Default for WebUi {
    fn default() -> Self {
        Self {
            enabled: WebUi::enabled_default(),
            mode: Default::default(),
            filesystem_root: WebUi::filesystem_root_default(),
        }
    }
}

impl WebUi {
    fn enabled_default() -> bool {
        // Safe default for dev/CI: don't assume UI assets are present.
        true
    }

    fn filesystem_root_default() -> String {
        // Convenient default for developer mode when building UI locally.
        "./ng-gateway-ui/apps/web-antd/dist".into()
    }
}

/// Web UI serving mode.
#[derive(Default, Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebUiMode {
    /// Serve from embedded zip (`ng-gateway-web/ui-dist.zip`) for single-binary distribution.
    EmbeddedZip,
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

#[derive(Debug, Clone, Deserialize)]
pub struct SSLWithCert {
    #[serde(default = "SSLWithCert::enabled_default")]
    pub enabled: bool,
    #[serde(default = "SSLWithCert::port_default")]
    pub port: u16,
    #[serde(default)]
    pub r#type: SSLType,
    #[serde(default)]
    pub cert: String,
    #[serde(default)]
    pub key: String,
}

impl Default for SSLWithCert {
    fn default() -> Self {
        SSLWithCert {
            enabled: SSLWithCert::enabled_default(),
            port: SSLWithCert::port_default(),
            r#type: Default::default(),
            cert: Default::default(),
            key: Default::default(),
        }
    }
}

impl SSLWithCert {
    fn enabled_default() -> bool {
        false
    }

    fn port_default() -> u16 {
        5679
    }
}

#[derive(Default, Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SSLType {
    #[default]
    Auto,
    Local,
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
    pub fn validate(&self, jwt: &Jwt) -> Result<(), ng_gateway_error::auth::AuthError> {
        if self.login_burst == 0
            || self.login_account_burst == 0
            || self.login_refill_ms == 0
            || self.login_account_refill_ms == 0
            || self.max_login_accounts == 0
            || self.max_pending == 0
            || self.max_pending > 65536
            || self.max_crypto_workers == 0
            || self.max_crypto_workers > self.max_pending
            || self.request_timeout_ms == 0
            || self.max_sessions_per_user == 0
            || self.max_sessions < self.max_sessions_per_user
            || self.max_policy_entries == 0
            || self.max_policy_bytes == 0
            || self.max_ws_tickets_per_session == 0
            || self.max_ws_tickets < self.max_ws_tickets_per_session
            || self.ws_ticket_ttl_ms == 0
            || self.max_ws_connections > 65536
            || self.max_ws_connections_per_session == 0
            || self.max_ws_connections < self.max_ws_connections_per_session
            || self.max_ws_snapshot_entries == 0
            || self.max_ws_messages_per_second == 0
            || self.max_ws_subscriptions == 0
            || self.max_ws_frame_bytes < 1024
            || self.max_ws_batch_bytes < self.max_ws_frame_bytes
            || self.ws_ack_timeout_ms == 0
            || !(1..=86400).contains(&jwt.ttl_seconds)
            || jwt.issuer.is_empty()
            || jwt.audience.is_empty()
        {
            return Err(ng_gateway_error::auth::AuthError::Configuration(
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

/// SQLite database type enum
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SqlType {
    #[default]
    Sqlite,
}

/// NGDbConfig is a trait that defines the necessary methods for database configuration.
/// It includes methods to get the database file path and connection URL for SQLite.
pub trait NGDbConfig: Send + Sync {
    /// Returns the type of SQL database.
    fn db_type(&self) -> SqlType;

    /// Returns the database file path.
    fn db_path(&self) -> String;

    /// Generates a URL for the database connection.
    fn to_url(&self) -> String;

    /// Returns the directory containing the database file.
    fn db_dir(&self) -> String;
}

#[derive(Debug, Clone, Deserialize)]
pub struct Sqlite {
    #[serde(default = "Sqlite::path_default")]
    pub path: String,
    #[serde(default = "Sqlite::timeout_default")]
    pub timeout: u64,
    #[serde(default = "Sqlite::idle_timeout_default")]
    pub idle_timeout: u64,
    #[serde(default = "Sqlite::max_lifetime_default")]
    pub max_lifetime: u64,
    #[serde(default = "Sqlite::max_connections_default")]
    pub max_connections: u32,
    #[serde(default = "Sqlite::auto_create_default")]
    pub auto_create: bool,
}

impl Default for Sqlite {
    fn default() -> Self {
        Sqlite {
            path: Sqlite::path_default(),
            timeout: Sqlite::timeout_default(),
            idle_timeout: Sqlite::idle_timeout_default(),
            max_lifetime: Sqlite::max_lifetime_default(),
            max_connections: Sqlite::max_connections_default(),
            auto_create: Sqlite::auto_create_default(),
        }
    }
}

impl NGDbConfig for Sqlite {
    fn db_type(&self) -> SqlType {
        SqlType::Sqlite
    }

    fn db_path(&self) -> String {
        self.path.clone()
    }

    fn to_url(&self) -> String {
        if self.auto_create {
            // Use mode=rwc to automatically create file if it doesn't exist
            // r = read, w = write, c = create
            format!(
                "sqlite:{}?mode=rwc",
                PathBuf::from(DATA_DIR).join(&self.path).display()
            )
        } else {
            format!(
                "sqlite:{}",
                PathBuf::from(DATA_DIR).join(&self.path).display()
            )
        }
    }

    fn db_dir(&self) -> String {
        DATA_DIR.into()
    }
}

impl Sqlite {
    fn path_default() -> String {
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

    fn max_connections_default() -> u32 {
        100
    }

    fn auto_create_default() -> bool {
        true
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Cache {
    #[serde(default)]
    pub r#type: CacheType, // only "moka"
    #[serde(default = "Cache::prefix_default")]
    pub prefix: String,
    #[serde(default = "Cache::delimiter_default")]
    pub delimiter: String,
}

impl Default for Cache {
    fn default() -> Self {
        Cache {
            r#type: Default::default(),
            prefix: Cache::prefix_default(),
            delimiter: Cache::delimiter_default(),
        }
    }
}

impl Cache {
    fn prefix_default() -> String {
        "ng".into()
    }

    fn delimiter_default() -> String {
        ":".into()
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CacheType {
    #[default]
    Moka,
}

/// Southward communication configuration
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Southward {
    /// Maximum simultaneously retained Ethernet capture interfaces; startup-only.
    #[serde(default = "Southward::ethernet_capture_max_interfaces_default")]
    ethernet_capture_max_interfaces: usize,
    /// Logical bytes reserved across native capture, retained models and source runtime; startup-only.
    #[serde(default = "Southward::ethernet_capture_max_bytes_default")]
    ethernet_capture_max_bytes: usize,
    /// Maximum accepted configuration operations, including queued activations.
    #[serde(default = "Southward::configuration_max_pending_default")]
    configuration_max_pending: usize,
    /// Maximum serialized request bytes retained by accepted configuration work.
    #[serde(default = "Southward::configuration_max_pending_bytes_default")]
    configuration_max_pending_bytes: usize,
    /// Concurrent immutable material compilations across preview, writes and startup recovery.
    #[serde(default = "Southward::material_max_compiling_default")]
    material_max_compiling: usize,
    /// Logical material staging and compiled bytes retained across all channel generations.
    #[serde(default = "Southward::material_max_bytes_default")]
    material_max_bytes: usize,
    /// Absolute preparation stage timeout before opening a configuration SQL writer.
    #[serde(default = "Southward::material_prepare_timeout_ms_default")]
    material_prepare_timeout_ms: u64,
    /// Retry interval for coalesced ingress wake-ups; startup-only.
    #[serde(default = "Southward::ingress_retry_interval_ms_default")]
    ingress_retry_interval_ms: u64,
    /// Maximum retained bytes for a single sample; startup-only resource budget.
    #[serde(default = "Southward::ingress_max_sample_bytes_default")]
    ingress_max_sample_bytes: usize,
    /// Maximum retained sample bytes for a channel.
    #[serde(default = "Southward::ingress_max_channel_bytes_default")]
    ingress_max_channel_bytes: usize,
    /// Maximum retained sample bytes across the gateway.
    #[serde(default = "Southward::ingress_max_state_bytes_default")]
    ingress_max_state_bytes: usize,
    /// Shared retained collection output and concurrent report patch staging bytes.
    #[serde(default = "Southward::ingress_max_pending_bytes_default")]
    ingress_max_pending_bytes: usize,
    /// API synchronous start wait timeout for driver connection (milliseconds)
    #[serde(default = "Southward::start_timeout_ms_default")]
    start_timeout_ms: AtomicU64Setting,
    /// Snapshot GC scan interval in milliseconds.
    #[serde(default = "Southward::snapshot_gc_interval_ms_default")]
    snapshot_gc_interval_ms: AtomicU64Setting,
    /// Number of async snapshot GC workers.
    #[serde(default = "Southward::snapshot_gc_workers_default")]
    snapshot_gc_workers: AtomicUsizeSetting,
    /// Max devices to scan per snapshot GC tick.
    #[serde(default = "Southward::max_devices_per_snapshot_tick_default")]
    max_devices_per_snapshot_tick: AtomicUsizeSetting,
}

impl Default for Southward {
    fn default() -> Self {
        Self {
            ethernet_capture_max_interfaces: Self::ethernet_capture_max_interfaces_default(),
            ethernet_capture_max_bytes: Self::ethernet_capture_max_bytes_default(),
            configuration_max_pending: Self::configuration_max_pending_default(),
            configuration_max_pending_bytes: Self::configuration_max_pending_bytes_default(),
            material_max_compiling: Self::material_max_compiling_default(),
            material_max_bytes: Self::material_max_bytes_default(),
            material_prepare_timeout_ms: Self::material_prepare_timeout_ms_default(),
            ingress_retry_interval_ms: Self::ingress_retry_interval_ms_default(),
            ingress_max_sample_bytes: Self::ingress_max_sample_bytes_default(),
            ingress_max_channel_bytes: Self::ingress_max_channel_bytes_default(),
            ingress_max_state_bytes: Self::ingress_max_state_bytes_default(),
            ingress_max_pending_bytes: Self::ingress_max_pending_bytes_default(),
            start_timeout_ms: Southward::start_timeout_ms_default(),
            snapshot_gc_interval_ms: Southward::snapshot_gc_interval_ms_default(),
            snapshot_gc_workers: Southward::snapshot_gc_workers_default(),
            max_devices_per_snapshot_tick: Southward::max_devices_per_snapshot_tick_default(),
        }
    }
}

impl Southward {
    /// Global physical Ethernet capture count budget across all driver instances.
    pub fn ethernet_capture_max_interfaces(&self) -> usize {
        self.ethernet_capture_max_interfaces
    }
    const fn ethernet_capture_max_interfaces_default() -> usize {
        16
    }
    /// Global logical capture buffer and queue byte budget, independent of RSS.
    pub fn ethernet_capture_max_bytes(&self) -> usize {
        self.ethernet_capture_max_bytes
    }
    const fn ethernet_capture_max_bytes_default() -> usize {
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
    const fn material_prepare_timeout_ms_default() -> u64 {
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
    const fn configuration_max_pending_bytes_default() -> usize {
        16 * 1024 * 1024
    }
    /// Retry interval for pending ingress notifications.
    pub fn ingress_retry_interval_ms(&self) -> u64 {
        self.ingress_retry_interval_ms
    }
    const fn ingress_retry_interval_ms_default() -> u64 {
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
        if !(1..=1024).contains(&self.ethernet_capture_max_interfaces)
            || self.ethernet_capture_max_bytes == 0
        {
            return Err(ng_gateway_error::NGError::ConfigurationError(
                "Ethernet capture requires 1..=1024 interface owners and a positive byte budget"
                    .into(),
            ));
        }
        if !(100..=60_000).contains(&self.material_prepare_timeout_ms)
            || !(1..=64).contains(&self.material_max_compiling)
            || !(1024..=1024 * 1024 * 1024).contains(&self.material_max_bytes)
            || self.configuration_max_pending == 0
            || self.configuration_max_pending_bytes == 0
            || self.ingress_retry_interval_ms == 0
            || self.ingress_retry_interval_ms > 300_000
            || self.ingress_max_sample_bytes == 0
            || self.ingress_max_pending_bytes < self.ingress_max_sample_bytes
            || self.ingress_max_sample_bytes > self.ingress_max_channel_bytes
            || self.ingress_max_channel_bytes > self.ingress_max_state_bytes
        {
            return Err(ng_gateway_error::NGError::ConfigurationError(
                "ingress budgets require 0 < sample <= channel <= gateway bytes".into(),
            ));
        }
        Ok(())
    }
    /// Shared collection-result and concurrent report patch staging budget.
    pub fn ingress_max_pending_bytes(&self) -> usize {
        self.ingress_max_pending_bytes
    }
    const fn ingress_max_pending_bytes_default() -> usize {
        64 * 1024 * 1024
    }
    const fn ingress_max_sample_bytes_default() -> usize {
        1024 * 1024
    }
    const fn ingress_max_channel_bytes_default() -> usize {
        32 * 1024 * 1024
    }
    const fn ingress_max_state_bytes_default() -> usize {
        256 * 1024 * 1024
    }

    #[inline]
    pub fn start_timeout_ms(&self) -> u64 {
        self.start_timeout_ms.get()
    }

    #[inline]
    pub fn snapshot_gc_interval_ms(&self) -> u64 {
        self.snapshot_gc_interval_ms.get()
    }

    #[inline]
    pub fn snapshot_gc_workers(&self) -> usize {
        self.snapshot_gc_workers.get()
    }

    #[inline]
    pub fn max_devices_per_snapshot_tick(&self) -> usize {
        self.max_devices_per_snapshot_tick.get()
    }

    #[inline]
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

    fn snapshot_gc_interval_ms_default() -> AtomicU64Setting {
        AtomicU64Setting::new(60 * 1000)
    }
    fn snapshot_gc_workers_default() -> AtomicUsizeSetting {
        AtomicUsizeSetting::new(2)
    }
    fn max_devices_per_snapshot_tick_default() -> AtomicUsizeSetting {
        AtomicUsizeSetting::new(256)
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
    #[serde(default = "Northward::events_max_in_flight_default")]
    events_max_in_flight: usize,
    /// Maximum nesting of command/RPC JSON, checked before cloning or serialization.
    #[serde(default = "Northward::event_max_depth_default")]
    event_max_depth: usize,
    /// Internal bounded queue capacity for northward manager
    #[serde(default = "Northward::queue_capacity_default")]
    queue_capacity: AtomicUsizeSetting,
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
            events_max_in_flight: Self::events_max_in_flight_default(),
            event_max_depth: Self::event_max_depth_default(),
            queue_capacity: Northward::queue_capacity_default(),
            start_timeout_ms: Northward::start_timeout_ms_default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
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
    pub fn validate(&self) -> NGResult<()> {
        if self.max_pending == 0
            || self.max_pending > 64
            || self.max_request_bytes < 1024
            || self.max_request_bytes > 16 * 1024 * 1024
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

/// Startup budgets for plugin storage requests, including queued work and replies.
#[derive(Debug, Clone, Deserialize)]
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
    /// Reject configurations that cannot reserve one bounded request and reply.
    pub fn validate(&self) -> NGResult<()> {
        let max_permits = (u32::MAX as usize).min(tokio::sync::Semaphore::MAX_PERMITS);
        if self.max_pending == 0
            || self.max_pending > max_permits
            || self.max_request_bytes == 0
            || self.max_result_bytes < 64
            || self
                .max_request_bytes
                .checked_add(self.max_result_bytes)
                .is_none_or(|sum| sum > self.max_bytes)
            || self.max_bytes > max_permits
            || !(1..=1024).contains(&self.max_keys)
            || !(1..=64).contains(&self.max_json_depth)
            || !(1..=300_000).contains(&self.request_timeout_ms)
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

    pub fn validate_event_limits(&self) -> NGResult<()> {
        if !(1..=128).contains(&self.event_max_depth)
            || self.events_max_in_flight == 0
            || self.events_max_in_flight > self.events_max_pending
            || self.event_max_bytes == 0
            || self.event_max_bytes > self.events_max_bytes
            || self.events_max_bytes > (u32::MAX as usize).min(tokio::sync::Semaphore::MAX_PERMITS)
            || self.events_max_pending
                > (u32::MAX as usize).min(tokio::sync::Semaphore::MAX_PERMITS)
        {
            return Err(NGError::ConfigurationError("Northward event limits require 0 < in-flight <= pending and 0 < single bytes <= total bytes, within u32 capacity".into()));
        }
        Ok(())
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
    fn events_max_in_flight_default() -> usize {
        64
    }

    #[inline]
    pub fn queue_capacity(&self) -> usize {
        self.queue_capacity.get()
    }

    #[inline]
    pub fn apply_runtime_patch(
        &self,
        patch: &PatchNorthwardSettingsRequest,
    ) -> Vec<RuntimeSettingKey> {
        let mut changed = Vec::new();
        if let Some(v) = patch.queue_capacity {
            let v = v as usize;
            if self.queue_capacity() != v {
                self.queue_capacity.set(v);
                changed.push(RuntimeSettingKey::GeneralNorthwardQueueCapacity);
            }
        }
        if let Some(v) = patch.start_timeout_ms {
            if self.start_timeout_ms() != v {
                self.start_timeout_ms.set(v);
                changed.push(RuntimeSettingKey::GeneralNorthwardStartTimeoutMs);
            }
        }
        changed
    }

    #[inline]
    pub fn start_timeout_ms(&self) -> u64 {
        self.start_timeout_ms.get()
    }

    fn queue_capacity_default() -> AtomicUsizeSetting {
        AtomicUsizeSetting::new(10000)
    }

    fn start_timeout_ms_default() -> AtomicU64Setting {
        AtomicU64Setting::new(5000)
    }
}
