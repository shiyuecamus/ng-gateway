//! Process-lifetime ownership for every host-mapped native image, including probes.
//!
//! File byte budgets are artifact admission limits, not native heap or RSS limits.
//! All foreign execution runs in bounded blocking jobs. Cancelling a waiter does
//! not detach the library's lifetime from the process-owned registry.

use super::log_retirement::{Callback as LogCallback, CallbackBatch, LogRetirement};
use crate::{
    artifact_abi::{ArtifactApi, ENTRY_V5},
    bin_inspect::{check_platform_bytes, inspect_binary},
    plugin_identity::PluginBuildIdentity,
};
use libc::c_void;
#[cfg(unix)]
use libc::Dl_info;
use libloading::Library;
use ng_gateway_domain::{
    domain::native_artifact::{
        NativeImageError, NativeImageLimits, PluginKind, PluginRuntimeLimits,
    },
    enums::common::SourceType,
    lifecycle::installation::RuntimePaths,
};
use ng_gateway_models::artifact_platform::{BinaryArch, BinaryOsType};
use ng_gateway_runtime::{
    admission::{
        blocking::{BlockingCompletion, BlockingJob, BlockingWork},
        ByteBudget,
    },
    allocation::Shared,
    execution::ProcessMemory,
};
use ng_gateway_sdk::ffi::abi::NgLogSink;
use once_cell::sync::OnceCell;
use sha2::{Digest, Sha256};
use std::{
    any::Any,
    collections::HashMap,
    env::{self, consts},
    ffi::OsStr,
    fs::{self, DirBuilder, File, OpenOptions, Permissions, TryLockError},
    io::{ErrorKind as StdErrorKind, Read, Seek, SeekFrom, Write},
    mem::ManuallyDrop,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
};
#[cfg(unix)]
use std::{
    ffi::CStr,
    mem::MaybeUninit,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
};
use tempfile::Builder;
use tokio::{
    runtime::{Handle, PreparedBlockingTask},
    sync::{Mutex as SyncMutex, OwnedSemaphorePermit, Semaphore},
    time::Instant,
};
use uuid::Uuid;

/// Immutable source expectation captured from persisted artifact metadata.
#[derive(Clone, Debug)]
pub struct ExpectedImage {
    /// Canonical lowercase SHA-256 digest recorded by the host.
    pub checksum: String,
    /// Exact length of the artifact corresponding to the digest.
    pub size: u64,
}

impl TryFrom<(&str, i64)> for ExpectedImage {
    type Error = NativeImageError;
    fn try_from((checksum, size): (&str, i64)) -> Result<Self, Self::Error> {
        if checksum.len() != 64
            || !checksum
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            || size <= 0
        {
            return Err(NativeImageError::Identity(
                "expected image must have a lowercase SHA-256 digest and positive byte length"
                    .into(),
            ));
        }
        Ok(Self {
            checksum: checksum.into(),
            size: size as u64,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct RegistrationKey {
    kind: PluginKind,
    id: i32,
}

/// Native log commands verified to belong to a lifetime-retained image.
pub struct NativeLogCallbacks {
    /// Install a host-owned sink that remains live through all plugin logging.
    pub set_log_sink: unsafe extern "C" fn(NgLogSink) -> u32,
    /// Apply the maximum allowed logging level for this image.
    pub set_max_level: unsafe extern "C" fn(u8) -> u32,
    pub(crate) poll_retirement: unsafe extern "C" fn() -> u32,
}

/// Authority to construct a factory on this exact admitted image and host owner.
pub struct RuntimeGrant<'a> {
    registry: &'a NativeImageRegistry,
    key: RegistrationKey,
    pub(crate) image: &'a Arc<ResidentImage>,
    pub(crate) owner: &'a ByteBudget,
    pub(crate) models: &'a ByteBudget,
    pub(crate) kind: PluginKind,
    pub(crate) source: SourceType,
    pub(crate) limits: PluginRuntimeLimits,
    pub(crate) installation_root: &'a Path,
}

impl RuntimeGrant<'_> {
    /// Resolve the log table only after runtime-slot admission.
    pub fn log_callbacks(&self) -> Result<NativeLogCallbacks, NativeImageError> {
        let callbacks = ArtifactApi::load(self.image, self.kind, self.source)
            .and_then(|api| api.log_callbacks())
            .map_err(|error| NativeImageError::Identity(error.to_string()))?;
        self.remember_log_retirement(callbacks.poll_retirement)?;
        Ok(callbacks)
    }

    pub(crate) fn remember_log_retirement(
        &self,
        poll: unsafe extern "C" fn() -> u32,
    ) -> Result<(), NativeImageError> {
        let mut state =
            self.registry.state.lock().map_err(|_| {
                NativeImageError::Owner("native log ownership lock poisoned".into())
            })?;
        let binding = state.ids.get_mut(&self.key).ok_or_else(|| {
            NativeImageError::Owner("native log producer lacks a runtime slot".into())
        })?;
        binding.log = Some(poll);
        Ok(())
    }
}

/// Callback storage is installed before a raw callback pointer is handed to a DLL.
/// At most one log context belongs to one image runtime binding.
#[derive(Default)]
pub struct RuntimeResources {
    callback: Option<Box<dyn Any + Send + Sync>>,
}
impl RuntimeResources {
    /// Retain the sole callback context before exposing its raw pointer to native code.
    pub fn retain_callback<T: Any + Send + Sync>(
        &mut self,
        callback: T,
    ) -> Result<(), NativeImageError> {
        if self.callback.is_some() {
            return Err(NativeImageError::Initialization(
                "native callback context cannot be replaced in-process".into(),
            ));
        }
        self.callback = Some(Box::new(callback));
        Ok(())
    }
}

struct RuntimeBinding {
    key: RegistrationKey,
    resources: RuntimeResources,
    result: Option<Result<Arc<dyn Any + Send + Sync>, NativeImageError>>,
}

/// The only object that may expose native symbols to a host loader.
/// It is permanently rooted in the process registry before foreign callbacks run.
pub struct ResidentImage {
    library: ManuallyDrop<Library>,
    snapshot: File,
    source: PathBuf,
    mapped_path: PathBuf,
    checksum: String,
    size: u64,
    os_type: BinaryOsType,
    os_arch: BinaryArch,
    limits: NativeImageLimits,
    runtime: Mutex<Option<RuntimeBinding>>,
}
impl ResidentImage {
    /// Reject symbol resolution through a dependency or loader override.
    pub fn verify_exports(&self, names: &[&[u8]]) -> Result<(), NativeImageError> {
        let snapshot_size = self
            .snapshot
            .metadata()
            .map_err(|error| {
                NativeImageError::Identity(format!("native snapshot is unreadable: {error}"))
            })?
            .len();
        if snapshot_size != self.size {
            return Err(NativeImageError::Identity(
                "native snapshot size changed after verification".into(),
            ));
        }
        for name in names {
            let pointer =
                // SAFETY: The image stays mapped and this lookup treats the export as an opaque address.
                *unsafe { self.library.get::<*const c_void>(*name) }.map_err(|error| {
                    NativeImageError::Identity(format!(
                        "Missing native export {}: {error}",
                        String::from_utf8_lossy(name)
                    ))
                })?;
            self.verify_address(pointer)?;
        }
        Ok(())
    }

    pub(crate) fn verify_address(&self, address: *const c_void) -> Result<(), NativeImageError> {
        verify_address_origin(address, &self.mapped_path)
    }

    /// Borrow the process-owned mapping. Verify each export's origin before invoking it.
    pub(crate) fn library(&self) -> &Library {
        &self.library
    }
    /// Read identity from the verified v2 table without querying schema metadata.
    pub fn artifact_identity(
        &self,
        kind: PluginKind,
        source: SourceType,
    ) -> Result<PluginBuildIdentity, NativeImageError> {
        ArtifactApi::load(self, kind, source)
            .map(ArtifactApi::into_identity)
            .map_err(|error| NativeImageError::Identity(error.to_string()))
    }

    /// Original request path for diagnostics only; it is not an identity witness.
    pub fn source_path(&self) -> &Path {
        &self.source
    }
    /// Digest of the immutable snapshot admitted by the host.
    pub fn checksum(&self) -> &str {
        &self.checksum
    }
    /// Exact artifact file length charged to the admission budget.
    pub fn size(&self) -> u64 {
        self.size
    }
    /// Operating system inspected from the same snapshot that was mapped.
    pub fn os_type(&self) -> BinaryOsType {
        self.os_type
    }
    /// Machine architecture inspected from the mapped snapshot.
    pub fn os_arch(&self) -> BinaryArch {
        self.os_arch
    }
    /// Maximum metadata payload copied across one plugin export boundary.
    pub fn metadata_byte_limit(&self) -> u64 {
        self.limits.max_image_bytes
    }

    /// Initialize one logical runtime identity once, retaining failed callback installs.
    fn initialize<T: Any + Send + Sync>(
        self: &Arc<Self>,
        registry: &NativeImageRegistry,
        kind: PluginKind,
        source: SourceType,
        id: i32,
        initialize: impl FnOnce(RuntimeGrant<'_>, &mut RuntimeResources) -> Result<T, NativeImageError>,
    ) -> Result<Arc<T>, NativeImageError> {
        let key = RegistrationKey { kind, id };
        let mut state = self
            .runtime
            .lock()
            .map_err(|_| NativeImageError::Owner("image runtime ownership lock poisoned".into()))?;
        if let Some(binding) = state.as_ref() {
            if binding.key != key {
                return Err(NativeImageError::Identity("this image already owns another logical runtime id; reuse its registration or restart".into()));
            }
        } else {
            registry.bind_id(kind, id, self.checksum())?;
            *state = Some(RuntimeBinding {
                key,
                resources: RuntimeResources::default(),
                result: None,
            });
        }
        let binding = state
            .as_mut()
            .ok_or_else(|| NativeImageError::Owner("missing image runtime binding".into()))?;
        if binding.result.is_none() {
            let _initialization = InProgress { registry, key };
            binding.result = Some(
                initialize(
                    RuntimeGrant {
                        registry,
                        key,
                        image: self,
                        owner: &registry.original,
                        models: &registry.models,
                        kind,
                        source,
                        limits: registry.runtime_limits,
                        installation_root: registry.paths.root(),
                    },
                    &mut binding.resources,
                )
                .map(|value| Arc::new(value) as Arc<dyn Any + Send + Sync>),
            );
        }
        match binding.result.as_ref() {
            Some(Ok(value)) => Arc::clone(value).downcast::<T>().map_err(|_| {
                NativeImageError::Identity("native runtime registration type changed".into())
            }),
            Some(Err(error)) => Err(error.clone()),
            None => Err(NativeImageError::Owner(
                "native initialization did not complete".into(),
            )),
        }
    }
}

#[derive(Default)]
struct ImageCompletion {
    retained: Option<Arc<ResidentImage>>,
    result: Option<Result<Arc<ResidentImage>, NativeImageError>>,
}
struct ImageCell {
    result: Mutex<ImageCompletion>,
    ready: Condvar,
}
impl ImageCell {
    fn new() -> Self {
        Self {
            result: Mutex::new(ImageCompletion::default()),
            ready: Condvar::new(),
        }
    }
    fn wait(&self) -> Result<Arc<ResidentImage>, NativeImageError> {
        let mut result = self
            .result
            .lock()
            .map_err(|_| NativeImageError::Owner("image completion lock poisoned".into()))?;
        while result.result.is_none() {
            result = self
                .ready
                .wait(result)
                .map_err(|_| NativeImageError::Owner("image completion wait poisoned".into()))?;
        }
        result
            .result
            .as_ref()
            .ok_or_else(|| NativeImageError::Owner("missing image completion".into()))?
            .clone()
    }
    fn retain(&self, image: Arc<ResidentImage>) {
        let mut state = match self.result.lock() {
            Ok(state) => state,
            Err(poison) => poison.into_inner(),
        };
        state.retained = Some(image);
    }
    fn has_mapped_image(&self) -> bool {
        match self.result.lock() {
            Ok(state) => state.retained.is_some(),
            Err(poison) => poison.into_inner().retained.is_some(),
        }
    }
    fn complete(&self, result: Result<Arc<ResidentImage>, NativeImageError>) {
        // Retaining a mapped image takes precedence over lock-poison reporting.
        let mut state = match self.result.lock() {
            Ok(state) => state,
            Err(poison) => {
                tracing::error!("native image completion lock poisoned; retaining mapped owner");
                poison.into_inner()
            }
        };
        state.result = Some(result);
        self.ready.notify_all();
    }
}

#[derive(Default)]
struct RegistryState {
    images: HashMap<String, Arc<ImageCell>>,
    bytes: u64,
    ids: HashMap<RegistrationKey, RegisteredRuntime>,
    draining_logs: bool,
    peak_images: usize,
    peak_bytes: u64,
    peak_loads: usize,
    refused_count: u64,
    refused_total_bytes: u64,
    refused_image_bytes: u64,
    refused_loads: u64,
    refused_runtimes: u64,
}

struct InProgress<'a> {
    registry: &'a NativeImageRegistry,
    key: RegistrationKey,
}

impl Drop for InProgress<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.registry.state.lock() {
            if let Some(runtime) = state.ids.get_mut(&self.key) {
                runtime.initializing = false;
            }
        }
    }
}

struct RegisteredRuntime {
    initializing: bool,
    checksum: String,
    log: Option<unsafe extern "C" fn() -> u32>,
}

/// Artifact accounting includes mapped images and reserved mapping jobs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeImageStats {
    /// Distinct resident or admitted top-level artifact digests.
    pub images: usize,
    /// Total artifact length charged to the process policy, not RSS.
    pub artifact_bytes: u64,
    /// Blocking owner jobs that have not completed, including cancelled waiters.
    pub active_loads: usize,
    /// Runtime slots bound before first initialization, including sticky failures.
    pub bound_runtimes: usize,
}

/// Observation of the process owner used for both native directions and metadata probes.
#[derive(Clone, Debug)]
pub struct NativeImageObservation {
    /// Exact running owner identity.
    pub owner_id: Uuid,
    /// Policy captured by the original owner at startup.
    pub limits: NativeImageLimits,
    /// Immutable runtime policy for both native directions.
    pub runtime_limits: PluginRuntimeLimits,
    /// Original lease and file reservation readings.
    pub active: NativeImageStats,
    /// Peak distinct native artifacts admitted for mapping.
    pub peak_images: usize,
    /// Peak aggregate admitted artifact file lengths.
    pub peak_bytes: u64,
    /// Peak admitted original blocking jobs.
    pub peak_loads: usize,
    /// Distinct mapping reservations refused at the image count limit.
    pub refused_count: u64,
    /// Mapping reservations refused at the aggregate byte limit.
    pub refused_total_bytes: u64,
    /// Original file fingerprints refused at the per-image size limit.
    pub refused_image_bytes: u64,
    /// Loads or probes refused before accepting a native job.
    pub refused_loads: u64,
    /// New runtime identities refused at the process slot limit.
    pub refused_runtimes: u64,
}

/// One process-wide native image owner; there is deliberately no unload operation.
pub struct NativeImageRegistry {
    log_retirement: LogRetirement,
    paths: RuntimePaths,
    owner_id: Uuid,
    /// Actual process authority shared by load tasks and all initialized libraries.
    original: ByteBudget,
    models: ByteBudget,
    runtime_limits: PluginRuntimeLimits,
    limits: NativeImageLimits,
    slots: Arc<Semaphore>,
    state: Mutex<RegistryState>,
    cache_ready: OnceCell<PathBuf>,
    southward_registration: Arc<SyncMutex<()>>,
    northward_registration: Arc<SyncMutex<()>>,
}
static PROCESS_IMAGES: OnceCell<Arc<NativeImageRegistry>> = OnceCell::new();

/// Preserve the original permit through the actual native job, even after a waiter leaves.
struct LoadPermit {
    registry: Arc<NativeImageRegistry>,
    permit: Option<OwnedSemaphorePermit>,
}

impl Drop for LoadPermit {
    fn drop(&mut self) {
        let _observation = self.registry.state.lock();
        drop(self.permit.take());
    }
}

impl NativeImageRegistry {
    /// Installation whose relocatable artifact identities and factory paths this registry owns.
    pub fn paths(&self) -> &RuntimePaths {
        &self.paths
    }

    /// Freeze explicit startup limits. All subsequent callers must present the same policy.
    pub fn process(
        limits: NativeImageLimits,
        memory: &ProcessMemory,
        runtime_limits: PluginRuntimeLimits,
        paths: &RuntimePaths,
    ) -> Result<Arc<Self>, NativeImageError> {
        limits.validate()?;
        runtime_limits.validate()?;
        let original = memory.runtime();
        let registry = PROCESS_IMAGES.get_or_try_init(|| {
            Ok::<_, NativeImageError>(Arc::new(Self {
                log_retirement: LogRetirement::new(),
                owner_id: Uuid::new_v4(),
                paths: paths.clone(),
                original: original.clone(),
                models: memory.models().clone(),
                runtime_limits,
                slots: Arc::new(Semaphore::new(limits.max_concurrent_loads)),
                limits: limits.clone(),
                state: Mutex::new(RegistryState::default()),
                cache_ready: OnceCell::new(),
                southward_registration: Arc::new(SyncMutex::new(())),
                northward_registration: Arc::new(SyncMutex::new(())),
            }))
        })?;
        if registry.paths.root() != paths.root()
            || registry.limits != limits
            || !ByteBudget::is_same_domain(&registry.original, original)
            || !registry.models.is_same_domain(memory.models())
            || registry.runtime_limits != runtime_limits
        {
            return Err(NativeImageError::Configuration(
                "native policy, applied workers and original process owner are frozen until process restart".into(),
            ));
        }
        Ok(Arc::clone(registry))
    }

    /// Borrow the exact original owner before handing resources to verified code.
    pub fn allocation_budget(&self) -> &ByteBudget {
        &self.original
    }

    /// Return current admission accounting without inspecting foreign runtime state.
    pub fn stats(&self) -> Result<NativeImageStats, NativeImageError> {
        let state = self
            .state
            .lock()
            .map_err(|_| NativeImageError::Owner("native registry lock poisoned".into()))?;
        Ok(self.stats_from(&state))
    }

    fn stats_from(&self, state: &RegistryState) -> NativeImageStats {
        NativeImageStats {
            images: state.images.len(),
            bound_runtimes: state.ids.len(),
            artifact_bytes: state.bytes,
            active_loads: self.limits.max_concurrent_loads - self.slots.available_permits(),
        }
    }

    /// Read policy, original usage and categorized refusals in one sample.
    pub fn observation(&self) -> Result<NativeImageObservation, NativeImageError> {
        let state = self
            .state
            .lock()
            .map_err(|_| NativeImageError::Owner("native registry lock poisoned".into()))?;
        Ok(NativeImageObservation {
            owner_id: self.owner_id,
            limits: self.limits.clone(),
            runtime_limits: self.runtime_limits,
            active: self.stats_from(&state),
            peak_images: state.peak_images,
            peak_bytes: state.peak_bytes,
            peak_loads: state.peak_loads,
            refused_count: state.refused_count,
            refused_total_bytes: state.refused_total_bytes,
            refused_image_bytes: state.refused_image_bytes,
            refused_loads: state.refused_loads,
            refused_runtimes: state.refused_runtimes,
        })
    }

    fn admit_load(self: &Arc<Self>) -> Result<LoadPermit, NativeImageError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| NativeImageError::Owner("native registry lock poisoned".into()))?;
        if state.draining_logs {
            return Err(NativeImageError::Owner(
                "native load admission closed for shutdown".into(),
            ));
        }
        let permit = Arc::clone(&self.slots).try_acquire_owned().map_err(|_| {
            state.refused_loads = state.refused_loads.saturating_add(1);
            NativeImageError::Limit("native loading/probing concurrency is exhausted".into())
        })?;
        let active = self.limits.max_concurrent_loads - self.slots.available_permits();
        state.peak_loads = state.peak_loads.max(active);
        Ok(LoadPermit {
            registry: Arc::clone(self),
            permit: Some(permit),
        })
    }

    /// Fence new native work and join image log producers without unloading any retained mapping.
    pub async fn retire_log_producers(
        self: &Arc<Self>,
        deadline: Instant,
    ) -> Result<(), NativeImageError> {
        self.log_retirement.wait(self, deadline).await
    }

    pub(super) fn close_native_admission(&self) -> Result<(), NativeImageError> {
        self.state
            .lock()
            .map_err(|_| NativeImageError::Owner("native admission lock poisoned".into()))?
            .draining_logs = true;
        Ok(())
    }

    pub(super) fn log_snapshot(&self) -> Result<Option<CallbackBatch>, NativeImageError> {
        let state = self
            .state
            .lock()
            .map_err(|_| NativeImageError::Owner("native admission lock poisoned".into()))?;
        if self.slots.available_permits() != self.limits.max_concurrent_loads
            || state.ids.values().any(|runtime| runtime.initializing)
        {
            return Ok(None);
        }
        let count = state
            .ids
            .values()
            .filter(|binding| binding.log.is_some())
            .count();
        let credit = self
            .original
            .reserve(
                count
                    .checked_mul(size_of::<LogCallback>())
                    .ok_or(NativeImageError::Resource(StdErrorKind::OutOfMemory))?,
            )
            .ok_or(NativeImageError::Resource(StdErrorKind::OutOfMemory))?;
        let mut callbacks = Vec::new();
        callbacks
            .try_reserve_exact(count)
            .map_err(|_| NativeImageError::Resource(StdErrorKind::OutOfMemory))?;
        for (key, binding) in &state.ids {
            if let Some(poll) = binding.log {
                callbacks.push(LogCallback {
                    kind: key.kind,
                    id: key.id,
                    poll,
                });
            }
        }
        let slot = if callbacks.is_empty() {
            None
        } else {
            Some(Arc::clone(&self.slots).try_acquire_owned().map_err(|_| {
                NativeImageError::Owner("native log worker permit unavailable".into())
            })?)
        };
        Ok(Some(CallbackBatch {
            callbacks,
            backing: credit,
            slot,
        }))
    }

    /// Shared publication/removal boundary, including across loader instances.
    /// A load owner retains its guard through publication even if its waiter leaves.
    pub fn registration_mutex(&self, kind: PluginKind) -> Arc<SyncMutex<()>> {
        match kind {
            PluginKind::Southward => Arc::clone(&self.southward_registration),
            PluginKind::Northward => Arc::clone(&self.northward_registration),
        }
    }

    /// Snapshot, verify and use an image in one bounded, cancellation-independent owner.
    pub async fn with_image<R: Send + 'static>(
        self: &Arc<Self>,
        source: &Path,
        expected: Option<ExpectedImage>,
        use_image: impl FnOnce(Arc<ResidentImage>) -> Result<R, NativeImageError> + Send + 'static,
    ) -> Result<R, NativeImageError> {
        if !cfg!(any(target_os = "linux", target_os = "macos")) {
            return Err(NativeImageError::Configuration(
                "native mapped-origin verification is not implemented for this platform".into(),
            ));
        }
        let permit = self.admit_load()?;
        let runtime =
            Handle::try_current().map_err(|error| NativeImageError::Owner(error.to_string()))?;
        let source = self.paths.resolve(source);
        let source =
            Shared::<[u8]>::try_from_slice(&self.original, source.as_os_str().as_encoded_bytes())
                .map_err(|error| NativeImageError::Resource(error.kind()))?;
        let (work, result) = BlockingWork::new(&self.original, move || {
            move || {
                let load_permit = permit;
                // SAFETY: These are unchanged as_encoded_bytes from one live OsStr
                // in this same process/platform; no transcoding or mutation occurs.
                let source = Path::new(unsafe { OsStr::from_encoded_bytes_unchecked(&source) });
                let result = load_permit
                    .registry
                    .load_snapshot(source, expected.as_ref())
                    .and_then(use_image);
                drop(load_permit);
                Ok(result)
            }
        })
        .map_err(|error| NativeImageError::Resource(error.kind()))?;
        let (job, completed): (BlockingJob, BlockingCompletion) = work.into();
        PreparedBlockingTask::new(&runtime, move || job.run_to_completion())
            .try_spawn()
            .map_err(|(error, refused)| {
                drop(refused);
                NativeImageError::Resource(error.kind())
            })?
            .await
            .map_err(|error| {
                NativeImageError::Owner(format!("native load owner failed: {error}"))
            })?;
        completed.finish();
        result
            .await
            .map_err(|error| NativeImageError::Resource(error.kind()))?
    }

    /// Bind a validated native runtime once, under the process identity fence.
    pub fn initialize<T: Any + Send + Sync>(
        &self,
        image: &Arc<ResidentImage>,
        kind: PluginKind,
        source: SourceType,
        id: i32,
        initialize: impl FnOnce(RuntimeGrant<'_>, &mut RuntimeResources) -> Result<T, NativeImageError>,
    ) -> Result<Arc<T>, NativeImageError> {
        image.artifact_identity(kind, source)?;
        if id <= 0 {
            return Err(NativeImageError::Identity(
                "native runtime id must be positive".into(),
            ));
        }
        image.initialize(self, kind, source, id, initialize)
    }

    /// A logical id cannot be rebound, even after its discoverable entry is removed.
    fn bind_id(&self, kind: PluginKind, id: i32, checksum: &str) -> Result<(), NativeImageError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| NativeImageError::Owner("native registry lock poisoned".into()))?;
        let key = RegistrationKey { kind, id };
        if state.draining_logs {
            return Err(NativeImageError::Owner(
                "native runtime initialization closed for shutdown".into(),
            ));
        }
        if let Some(bound) = state.ids.get(&key) {
            if bound.checksum != checksum {
                return Err(NativeImageError::Identity(
                    "logical native id cannot be rebound to different bytes before process restart"
                        .into(),
                ));
            }
        } else {
            if state.ids.len() >= usize::from(self.runtime_limits.max_runtimes) {
                state.refused_runtimes = state.refused_runtimes.saturating_add(1);
                return Err(NativeImageError::RuntimeSlots {
                    limit: self.runtime_limits.max_runtimes,
                });
            }
            state
                .ids
                .try_reserve(1)
                .map_err(|_| NativeImageError::Resource(StdErrorKind::OutOfMemory))?;
            state.ids.insert(
                key,
                RegisteredRuntime {
                    initializing: true,
                    checksum: checksum.into(),
                    log: None,
                },
            );
        }
        Ok(())
    }

    fn load_snapshot(
        &self,
        source: &Path,
        expected: Option<&ExpectedImage>,
    ) -> Result<Arc<ResidentImage>, NativeImageError> {
        if let Some(expected) = expected {
            let cached = self
                .state
                .lock()
                .map_err(|_| NativeImageError::Owner("native registry lock poisoned".into()))?
                .images
                .get(&expected.checksum)
                .cloned();
            if let Some(cached) = cached {
                let image = cached.wait()?;
                if image.size() != expected.size {
                    return Err(NativeImageError::Identity(
                        "resident image size differs from persisted identity".into(),
                    ));
                }
                return Ok(image);
            }
        }
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        options.custom_flags(libc::O_NONBLOCK);
        let mut input = options.open(source)?;
        if !input.metadata()?.is_file() {
            return Err(NativeImageError::Identity(
                "native source is not a regular file".into(),
            ));
        }
        let (checksum, size) = fingerprint(&mut input, self.limits.max_image_bytes, None)
            .inspect_err(|error| {
                if matches!(error, NativeImageError::Limit(_)) {
                    if let Ok(mut state) = self.state.lock() {
                        state.refused_image_bytes = state.refused_image_bytes.saturating_add(1);
                    }
                }
            })?;
        if let Some(expected) = expected {
            if expected.checksum != checksum || expected.size != size {
                return Err(NativeImageError::Identity(
                    "artifact bytes do not match the persisted checksum/size".into(),
                ));
            }
        }
        let (cell, owner) = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| NativeImageError::Owner("native registry lock poisoned".into()))?;
            if let Some(cell) = state.images.get(&checksum) {
                (Arc::clone(cell), false)
            } else {
                if state.images.len() >= self.limits.max_images {
                    state.refused_count = state.refused_count.saturating_add(1);
                    return Err(NativeImageError::Limit("resident native image count or artifact bytes exhausted; deletion does not free loaded images".into()));
                }
                if size > self.limits.max_total_bytes.saturating_sub(state.bytes) {
                    state.refused_total_bytes = state.refused_total_bytes.saturating_add(1);
                    return Err(NativeImageError::Limit("resident native image count or artifact bytes exhausted; deletion does not free loaded images".into()));
                }
                let cell = Arc::new(ImageCell::new());
                state.images.insert(checksum.clone(), Arc::clone(&cell));
                state.bytes += size;
                state.peak_images = state.peak_images.max(state.images.len());
                state.peak_bytes = state.peak_bytes.max(state.bytes);
                (cell, true)
            }
        };
        if !owner {
            return cell.wait();
        }
        let result = self.map_snapshot(source, &mut input, &checksum, size, &cell);
        cell.complete(result.clone());
        if result.is_err() && !cell.has_mapped_image() {
            let mut state = self
                .state
                .lock()
                .map_err(|_| NativeImageError::Owner("native registry lock poisoned".into()))?;
            state.images.remove(&checksum);
            state.bytes = state.bytes.saturating_sub(size);
        }
        result
    }

    fn map_snapshot(
        &self,
        source: &Path,
        input: &mut File,
        checksum: &str,
        size: u64,
        cell: &ImageCell,
    ) -> Result<Arc<ResidentImage>, NativeImageError> {
        let cache = self.cache_ready.get_or_try_init(prepare_cache)?;
        let coordination = coordinate(cache)?;
        let mut builder = Builder::new();
        builder.prefix("load-");
        #[cfg(unix)]
        builder.permissions(Permissions::from_mode(0o700));
        let directory = builder.tempdir_in(cache)?;
        let lease = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(directory.path().join("owner.lock"))?;
        lease.lock()?;
        drop(coordination);
        let snapshot_path = directory
            .path()
            .join(format!("{checksum}{}", consts::DLL_SUFFIX));
        let mut snapshot = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&snapshot_path)?;
        input.seek(SeekFrom::Start(0))?;
        let (copied, copied_size) = fingerprint(input, size, Some(&mut snapshot))?;
        if copied != checksum || copied_size != size {
            return Err(NativeImageError::Identity(
                "native source changed while snapshotting".into(),
            ));
        }
        snapshot.flush()?;
        snapshot.seek(SeekFrom::Start(0))?;
        let mut bytes = Vec::with_capacity(
            usize::try_from(size)
                .map_err(|_| NativeImageError::Limit("image is too large for this host".into()))?,
        );
        snapshot.read_to_end(&mut bytes)?;
        check_platform_bytes(&bytes)
            .map_err(|error| NativeImageError::PlatformMismatch(error.to_string()))?;
        let platform = inspect_binary(&bytes);
        drop(bytes);
        let mut permissions = snapshot.metadata()?.permissions();
        permissions.set_readonly(true);
        #[cfg(unix)]
        {
            permissions.set_mode(0o500);
        }
        snapshot.set_permissions(permissions)?;
        drop(snapshot);
        let snapshot = File::open(&snapshot_path)?;
        // SAFETY: only explicitly trusted artifacts reach this boundary. Every
        // returned Library is rooted before metadata or runtime code is invoked.
        let mapped_path = snapshot_path.canonicalize()?;
        // SAFETY: The selected immutable image stays owned by this resident through all symbol use.
        let library = unsafe { Library::new(&mapped_path) }
            .map_err(|error| NativeImageError::Load(error.to_string()))?;
        let image = Arc::new(ResidentImage {
            library: ManuallyDrop::new(library),
            snapshot,
            source: source.into(),
            mapped_path,
            checksum: checksum.into(),
            size,
            os_type: platform.os_type,
            os_arch: platform.arch,
            limits: self.limits.clone(),
            runtime: Mutex::new(None),
        });
        // Pin before any fallible filesystem cleanup: a mapped foreign image
        // may already have initialized native state.
        cell.retain(Arc::clone(&image));
        validate_mapped_origin(image.library(), &snapshot_path)?;
        #[cfg(unix)]
        {
            if let Err(error) = fs::remove_file(&snapshot_path).and_then(|()| directory.close()) {
                // The image stays charged and pinned. A later process removes
                // the unlocked orphan before it can create any new snapshots.
                tracing::error!(%error, "native snapshot cleanup failed; mapped owner retained");
            }
        }
        #[cfg(not(unix))]
        {
            // Keep the owner lock with the loaded image on platforms where the
            // OS retains a pathname for mapped modules. Stale process cleanup
            // uses this lock, never PID guesses or a static destructor.
            std::mem::forget(directory);
            std::mem::forget(lease);
        }
        Ok(image)
    }
}

fn fingerprint(
    input: &mut File,
    limit: u64,
    mut output: Option<&mut File>,
) -> Result<(String, u64), NativeImageError> {
    let mut digest = Sha256::new();
    let mut length = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = input.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        length = length
            .checked_add(read as u64)
            .ok_or_else(|| NativeImageError::Limit("native image length overflow".into()))?;
        if length > limit {
            return Err(NativeImageError::Limit(
                "native image exceeds its admitted byte limit".into(),
            ));
        }
        digest.update(&buffer[..read]);
        if let Some(output) = output.as_mut() {
            output.write_all(&buffer[..read])?;
        }
    }
    if length == 0 {
        return Err(NativeImageError::Identity("native image is empty".into()));
    }
    Ok((hex::encode(digest.finalize()), length))
}

fn coordinate(root: &Path) -> Result<File, NativeImageError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("coordination.lock"))?;
    file.lock()?;
    Ok(file)
}

fn prepare_cache() -> Result<PathBuf, NativeImageError> {
    #[cfg(unix)]
    // SAFETY: Reading the effective user ID takes no pointers or ownership.
    let root = env::temp_dir().join(format!("ng-gateway-native-images-{}", unsafe {
        libc::geteuid()
    }));
    #[cfg(not(unix))]
    let root = std::env::temp_dir().join("ng-gateway-native-images");
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    match builder.create(&root) {
        Ok(()) => {}
        Err(error) if error.kind() == StdErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let metadata = fs::symlink_metadata(&root)?;
    if !metadata.is_dir() {
        return Err(NativeImageError::Owner(
            "native snapshot cache is not a directory".into(),
        ));
    }
    #[cfg(unix)]
    // SAFETY: The process credential query has no pointer or initialization requirements.
    if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0 {
        return Err(NativeImageError::Owner(
            "native snapshot cache must be owned by the current user with private permissions"
                .into(),
        ));
    }
    let coordination = coordinate(&root)?;
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        if !entry.file_name().to_string_lossy().starts_with("load-") || !entry.file_type()?.is_dir()
        {
            continue;
        }
        let directory = entry.path();
        match OpenOptions::new()
            .read(true)
            .write(true)
            .open(directory.join("owner.lock"))
        {
            Ok(owner) => match owner.try_lock() {
                Ok(()) => {
                    remove_stale_directory(&directory)?;
                }
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(error)) => return Err(error.into()),
            },
            Err(error) if error.kind() == StdErrorKind::NotFound => {
                remove_stale_directory(&directory)?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    drop(coordination);
    Ok(root)
}

fn remove_stale_directory(directory: &Path) -> Result<(), NativeImageError> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            #[cfg(windows)]
            {
                let mut permissions = entry.metadata()?.permissions();
                permissions.set_readonly(false);
                fs::set_permissions(entry.path(), permissions)?;
            }
            fs::remove_file(entry.path())?;
        } else {
            return Err(NativeImageError::Owner(
                "unexpected entry in native snapshot cache".into(),
            ));
        }
    }
    fs::remove_dir(directory)?;
    Ok(())
}

#[cfg(unix)]
fn validate_mapped_origin(library: &Library, snapshot: &Path) -> Result<(), NativeImageError> {
    let expected = snapshot.canonicalize()?;
    // SAFETY: The retained library owns the entry and the lookup only reads its address.
    let pointer = *unsafe { library.get::<*const c_void>(ENTRY_V5) }.map_err(|error| {
        NativeImageError::Identity(format!(
            "Missing native export ng_gateway_plugin_v5: {error}"
        ))
    })?;
    verify_address_origin(pointer, &expected)
}

#[cfg(unix)]
fn verify_address_origin(pointer: *const c_void, expected: &Path) -> Result<(), NativeImageError> {
    let mut information = MaybeUninit::<Dl_info>::uninit();
    // SAFETY: The pointer belongs to the retained image and information is writable output storage.
    if unsafe { libc::dladdr(pointer, information.as_mut_ptr()) } == 0 {
        return Err(NativeImageError::Identity(
            "the native export has no mapped image origin".into(),
        ));
    }
    // SAFETY: A successful dladdr call initializes its output record.
    let information = unsafe { information.assume_init() };
    if information.dli_fname.is_null() {
        return Err(NativeImageError::Identity(
            "native loader returned an empty image origin".into(),
        ));
    }
    // SAFETY: The loader owns the non-null terminated filename while this image is resident.
    let bytes = unsafe { CStr::from_ptr(information.dli_fname) }.to_bytes();
    let actual = Path::new(OsStr::from_bytes(bytes));
    // The loader received a canonical absolute path. It remains a witness after
    // unlink; re-reading a mutable source pathname would not provide one.
    if actual != expected {
        return Err(NativeImageError::Identity(format!("native loader mapped {} instead of the immutable snapshot {}; restart after correcting loader search overrides", actual.display(),expected.display())));
    }
    Ok(())
}

#[cfg(not(unix))]
fn verify_address_origin(_: *const c_void, _: &Path) -> Result<(), NativeImageError> {
    Err(NativeImageError::Configuration(
        "native mapped-origin verification is not implemented for this platform".into(),
    ))
}

#[cfg(not(unix))]
fn validate_mapped_origin(_: &Library, _: &Path) -> Result<(), NativeImageError> {
    Err(NativeImageError::Configuration(
        "native mapped-origin verification is not implemented for this platform".into(),
    ))
}
