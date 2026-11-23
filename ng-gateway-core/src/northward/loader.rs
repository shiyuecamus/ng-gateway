//! Host registration of immutable, process-resident northward artifacts.

use dashmap::{mapref::entry::Entry, DashMap};
use ng_gateway_common::log::{
    control as log_control,
    plugin::{create_sink, ensure_ingest_started},
};
use ng_gateway_models::{
    domain::system_settings::LogLevel,
    entities::plugin::Model as PluginModel,
    enums::common::{OsArch, OsType},
};
use ng_gateway_runtime::allocation::Shared;
use ng_gateway_sdk::ffi::runtime::Bootstrap;
use ng_gateway_sdk::{
    error::NorthwardError,
    log::LogSink,
    northward::{probe::NorthwardProbeInfo, PluginFactory},
    plugin_identity::{
        resident::{ExpectedImage, NativeImageError, NativeImageRegistry},
        PluginKind,
    },
};
use std::{ffi::c_void, io, path::Path, sync::Arc};

type SetMaxLevel = unsafe extern "C" fn(u8) -> u32;

/// One factory paired with the verified immutable artifact that created it.
pub struct NorthwardRegistration {
    factory: Shared<dyn PluginFactory>,
    identity: NorthwardProbeInfo,
    set_max_level: SetMaxLevel,
}
impl NorthwardRegistration {
    /// Borrow the factory retained by the process-owned image runtime.
    pub fn factory(&self) -> &Shared<dyn PluginFactory> {
        &self.factory
    }
    /// Return the actual loaded identity, rather than mutable registry metadata.
    pub fn identity(&self) -> &NorthwardProbeInfo {
        &self.identity
    }

    /// Construct a host-only test registration without loading foreign code.
    #[cfg(test)]
    pub(crate) fn fixture(
        factory: Shared<dyn PluginFactory>,
        identity: NorthwardProbeInfo,
    ) -> Arc<Self> {
        unsafe extern "C" fn set_max_level(_: u8) -> u32 {
            0
        }
        Arc::new(Self {
            factory,
            identity,
            set_max_level,
        })
    }
}

/// Discoverable registrations; removal does not release native image ownership.
pub type NorthwardRegistry = Arc<DashMap<i32, Arc<NorthwardRegistration>>>;

/// Bounded native registration service sharing the host process image owner.
#[derive(Clone)]
pub struct NorthwardLoader {
    registry: NorthwardRegistry,
    images: Arc<NativeImageRegistry>,
}
impl NorthwardLoader {
    /// Construct a loader using the explicit startup residency policy.
    pub fn new(registry: NorthwardRegistry, images: Arc<NativeImageRegistry>) -> Self {
        Self { registry, images }
    }
    /// Remove discovery after any admitted publication finishes; never unload code.
    pub async fn unregister(&self, plugin_id: i32) {
        let publication_guard = self
            .images
            .registration_mutex(PluginKind::Northward)
            .lock_owned()
            .await;
        self.registry.remove(&plugin_id);
        drop(publication_guard);
    }
    /// Apply a log threshold to a registered native image.
    pub fn set_max_level(&self, plugin_id: i32, level: u8) -> bool {
        self.registry
            .get(&plugin_id)
            .is_some_and(|entry| unsafe { (entry.set_max_level)(level) == 0 })
    }
    /// Apply a log threshold and count images that accepted it.
    pub fn set_max_level_all(&self, level: u8) -> usize {
        self.registry
            .iter()
            .filter(|entry| unsafe { (entry.set_max_level)(level) == 0 })
            .count()
    }

    /// Verify persisted identity before any runtime, callback or factory initialization.
    /// An admitted blocking owner retains publication responsibility if its waiter leaves.
    pub async fn load_library(
        &self,
        path: &Path,
        plugin_id: i32,
        expected: &PluginModel,
    ) -> Result<NorthwardProbeInfo, NorthwardError> {
        if expected.id != plugin_id {
            return Err(NorthwardError::LoadError(
                "plugin id differs from its persisted model".into(),
            ));
        }
        let publication = self
            .images
            .registration_mutex(PluginKind::Northward)
            .try_lock_owned()
            .map_err(|_| NorthwardError::LoadError("native registration is busy".into()))?;
        let source = ExpectedImage::try_from((expected.checksum.as_str(), expected.size))
            .map_err(load_error)?;
        let expected = expected.clone();
        let registry = Arc::clone(&self.registry);
        let images = Arc::clone(&self.images);
        self.images
            .with_image(path, Some(source), move |image| {
                let publication_guard = publication;
                let probe = NorthwardProbeInfo::try_from(image.as_ref())
                    .map_err(|error| NativeImageError::Identity(error.to_string()))?;
                if probe.checksum != expected.checksum
                    || probe.size != expected.size
                    || probe.plugin_type != expected.plugin_type
                    || probe.version != expected.version
                    || probe.boot_contract != expected.boot_contract
                    || probe.sdk_version != expected.sdk_version
                    || OsType::from(probe.os_type) != expected.os_type
                    || OsArch::from(probe.os_arch) != expected.os_arch
                {
                    return Err(NativeImageError::Identity(
                        "loaded plugin metadata differs from the persisted artifact identity"
                            .into(),
                    ));
                }
                let registration = images.initialize(
                    image.as_ref(),
                    PluginKind::Northward,
                    plugin_id,
                    |image, resources| {
                        image.verify_exports(&[
                            b"ng_plugin_set_log_sink",
                            b"ng_plugin_initialize_factory",
                            b"ng_plugin_set_max_level",
                        ])?;
                        let library = image.library();
                        let set_sink = *unsafe {
                            library.get::<unsafe extern "C" fn(LogSink)>(b"ng_plugin_set_log_sink")
                        }
                        .map_err(symbol_error)?;
                        let initialize = *unsafe {
                            library.get::<unsafe extern "C" fn(*const c_void, bool, *mut c_void)>(
                                b"ng_plugin_initialize_factory",
                            )
                        }
                        .map_err(symbol_error)?;
                        let set_max_level =
                            *unsafe { library.get::<SetMaxLevel>(b"ng_plugin_set_max_level") }
                                .map_err(symbol_error)?;
                        ensure_ingest_started();
                        let context = create_sink(plugin_id, probe.plugin_type.clone());
                        let sink = context.sink();
                        resources.retain_callback(context)?;
                        unsafe { set_sink(sink) };
                        let original = Bootstrap::new(
                            images.allocation_budget().clone(),
                            images.worker_threads(),
                        );
                        let mut result: Option<io::Result<Shared<dyn PluginFactory>>> = None;
                        // SAFETY: Every symbol, complete image identity and exact SDK cohort
                        // were verified before these live typed stack values cross the seam.
                        unsafe {
                            initialize(
                                (&original as *const Bootstrap).cast(),
                                cfg!(debug_assertions),
                                (&mut result as *mut Option<io::Result<Shared<dyn PluginFactory>>>)
                                    .cast(),
                            );
                        }
                        let factory = result
                            .ok_or_else(|| {
                                NativeImageError::Initialization(
                                    "plugin initialization did not return a typed result".into(),
                                )
                            })?
                            .map_err(|error| {
                                NativeImageError::Initialization(format!(
                                    "plugin original-domain initialization failed ({:?}): {error}",
                                    error.kind()
                                ))
                            })?;
                        let desired = log_control::global()
                            .map_or(u8::from(LogLevel::Info), |runtime| {
                                runtime.overrides().effective_global_level().into()
                            });
                        if unsafe { set_max_level(desired) } != 0 {
                            return Err(NativeImageError::Initialization(
                                "plugin rejected its initial log level".into(),
                            ));
                        }
                        Ok(NorthwardRegistration {
                            factory,
                            identity: probe.clone(),
                            set_max_level,
                        })
                    },
                )?;
                match registry.entry(plugin_id) {
                    Entry::Vacant(entry) => {
                        entry.insert(registration);
                    }
                    Entry::Occupied(entry) if entry.get().identity().checksum == probe.checksum => {
                    }
                    Entry::Occupied(_) => {
                        return Err(NativeImageError::Identity(
                            "plugin registration identity changed".into(),
                        ))
                    }
                }
                drop(publication_guard);
                Ok(probe)
            })
            .await
            .map_err(load_error)
    }
}
fn symbol_error(error: libloading::Error) -> NativeImageError {
    NativeImageError::Initialization(error.to_string())
}
fn load_error(error: NativeImageError) -> NorthwardError {
    NorthwardError::LoadError(error.to_string())
}
