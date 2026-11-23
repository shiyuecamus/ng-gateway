//! Host registration of immutable, process-resident southward artifacts.

use dashmap::{mapref::entry::Entry, DashMap};
use ng_gateway_common::log::{
    control as log_control,
    driver::{create_sink, ensure_ingest_started},
};
use ng_gateway_models::domain::{driver::DriverArtifactIdentity, system_settings::LogLevel};
use ng_gateway_runtime::allocation::Shared;
use ng_gateway_sdk::ffi::runtime::Bootstrap;
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    log::LogSink,
    plugin_identity::{
        resident::{ExpectedImage, NativeImageError, NativeImageRegistry},
        PluginKind,
    },
    southward::{probe::DriverProbeInfo, DriverFactory},
};
use std::{ffi::c_void, io, path::Path, sync::Arc};

type SetMaxLevel = unsafe extern "C" fn(u8) -> u32;

/// One factory paired with the verified immutable artifact that created it.
pub struct SouthwardRegistration {
    factory: Shared<dyn DriverFactory>,
    identity: DriverArtifactIdentity,
    set_max_level: SetMaxLevel,
}
impl SouthwardRegistration {
    /// Borrow the factory retained by the process-owned image runtime.
    pub fn factory(&self) -> &Shared<dyn DriverFactory> {
        &self.factory
    }
    /// Return the actual loaded identity, rather than mutable registry metadata.
    pub fn identity(&self) -> &DriverArtifactIdentity {
        &self.identity
    }

    #[cfg(test)]
    pub(crate) fn fixture(
        factory: Shared<dyn DriverFactory>,
        identity: DriverArtifactIdentity,
    ) -> Arc<Self> {
        unsafe extern "C" fn fixture_level(_: u8) -> u32 {
            0
        }
        Arc::new(Self {
            factory,
            identity,
            set_max_level: fixture_level,
        })
    }
}

/// Discoverable registrations; removal does not release native image ownership.
pub type SouthwardRegistry = Arc<DashMap<i32, Arc<SouthwardRegistration>>>;

/// Bounded native registration service sharing the host process image owner.
#[derive(Clone)]
pub struct SouthwardLoader {
    registry: SouthwardRegistry,
    images: Arc<NativeImageRegistry>,
}
impl SouthwardLoader {
    /// Construct a loader using the explicit startup residency policy.
    pub fn new(registry: SouthwardRegistry, images: Arc<NativeImageRegistry>) -> Self {
        Self { registry, images }
    }

    /// Remove discovery only. The process retains image, runtime, factory and callback context.
    pub async fn unregister(&self, driver_id: i32) {
        let publication_guard = self
            .images
            .registration_mutex(PluginKind::Southward)
            .lock_owned()
            .await;
        self.registry.remove(&driver_id);
        drop(publication_guard);
    }

    /// Apply a log threshold to a registered native image.
    pub fn set_max_level(&self, driver_id: i32, level: u8) -> bool {
        self.registry
            .get(&driver_id)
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
    pub async fn load_driver_library(
        &self,
        path: &Path,
        driver_id: i32,
        expected: &DriverArtifactIdentity,
    ) -> DriverResult<DriverProbeInfo> {
        expected
            .validate()
            .map_err(|error| DriverError::LoadError(error.to_string()))?;
        let publication = self
            .images
            .registration_mutex(PluginKind::Southward)
            .try_lock_owned()
            .map_err(|_| DriverError::LoadError("native registration is busy".into()))?;
        let source = ExpectedImage::try_from((expected.checksum.as_str(), expected.size))
            .map_err(load_error)?;
        let expected = expected.clone();
        let registry = Arc::clone(&self.registry);
        let images = Arc::clone(&self.images);
        self.images
            .with_image(path, Some(source), move |image| {
                let publication_guard = publication;
                let probe = DriverProbeInfo::try_from(image.as_ref())
                    .map_err(|error| NativeImageError::Identity(error.to_string()))?;
                let identity = DriverArtifactIdentity {
                    checksum: probe.checksum.clone(),
                    driver_type: probe.driver_type.clone(),
                    version: probe.version.clone(),
                    boot_contract: probe.boot_contract.clone(),
                    sdk_version: probe.sdk_version.clone(),
                    os_type: probe.os_type.into(),
                    os_arch: probe.os_arch.into(),
                    size: probe.size,
                };
                identity
                    .validate()
                    .map_err(|error| NativeImageError::Identity(error.to_string()))?;
                if identity != expected {
                    return Err(NativeImageError::Identity(
                        "loaded driver metadata differs from the persisted artifact identity"
                            .into(),
                    ));
                }
                let registration = images.initialize(
                    image.as_ref(),
                    PluginKind::Southward,
                    driver_id,
                    |image, resources| {
                        image.verify_exports(&[
                            b"ng_driver_set_log_sink",
                            b"ng_driver_initialize_factory",
                            b"ng_driver_set_max_level",
                        ])?;
                        let library = image.library();
                        // Read every required symbol before installing a callback or starting a runtime.
                        let set_sink = *unsafe {
                            library.get::<unsafe extern "C" fn(LogSink)>(b"ng_driver_set_log_sink")
                        }
                        .map_err(symbol_error)?;
                        let initialize = *unsafe {
                            library.get::<unsafe extern "C" fn(*const c_void, bool, *mut c_void)>(
                                b"ng_driver_initialize_factory",
                            )
                        }
                        .map_err(symbol_error)?;
                        let set_max_level =
                            *unsafe { library.get::<SetMaxLevel>(b"ng_driver_set_max_level") }
                                .map_err(symbol_error)?;
                        ensure_ingest_started();
                        let context = create_sink(driver_id, probe.driver_type.clone());
                        let sink = context.sink();
                        resources.retain_callback(context)?;
                        unsafe { set_sink(sink) };
                        let original = Bootstrap::new(
                            images.allocation_budget().clone(),
                            images.worker_threads(),
                        );
                        let mut result: Option<io::Result<Shared<dyn DriverFactory>>> = None;
                        // SAFETY: Every symbol, complete image identity and exact SDK cohort
                        // were verified before these live typed stack values cross the seam.
                        unsafe {
                            initialize(
                                (&original as *const Bootstrap).cast(),
                                cfg!(debug_assertions),
                                (&mut result as *mut Option<io::Result<Shared<dyn DriverFactory>>>)
                                    .cast(),
                            );
                        }
                        let factory = result
                            .ok_or_else(|| {
                                NativeImageError::Initialization(
                                    "driver initialization did not return a typed result".into(),
                                )
                            })?
                            .map_err(|error| {
                                NativeImageError::Initialization(format!(
                                    "driver original-domain initialization failed ({:?}): {error}",
                                    error.kind()
                                ))
                            })?;
                        let desired = log_control::global()
                            .map_or(u8::from(LogLevel::Info), |runtime| {
                                runtime.overrides().effective_global_level().into()
                            });
                        if unsafe { set_max_level(desired) } != 0 {
                            return Err(NativeImageError::Initialization(
                                "driver rejected its initial log level".into(),
                            ));
                        }
                        Ok(SouthwardRegistration {
                            factory,
                            identity: identity.clone(),
                            set_max_level,
                        })
                    },
                )?;
                match registry.entry(driver_id) {
                    Entry::Vacant(entry) => {
                        entry.insert(registration);
                    }
                    Entry::Occupied(entry) if entry.get().identity() == &identity => {}
                    Entry::Occupied(_) => {
                        return Err(NativeImageError::Identity(
                            "driver registration identity changed".into(),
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
fn load_error(error: NativeImageError) -> DriverError {
    DriverError::LoadError(error.to_string())
}
