//! Host registration of immutable, process-resident southward artifacts.

use crate::native_operation::ComponentBackend;
use dashmap::{mapref::entry::Entry, DashMap};
use log_control::LogControlRuntime;
use ng_gateway_common::log::{control as log_control, driver::create_sink};
use ng_gateway_domain::{
    domain::{
        driver::DriverArtifactIdentity,
        native_artifact::{DriverProbeInfo, NativeImageError, PluginKind},
    },
    enums::common::SourceType,
};
use ng_gateway_native::{
    budget::HostBudgetProvider,
    capability_manifest::CapabilityManifest,
    factory::NativeFactory,
    plugin_identity::resident::{ExpectedImage, NativeImageRegistry},
};
use ng_gateway_runtime::allocation::Shared;
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    ffi::abi::NG_STATUS_OK,
    southward::DriverFactory,
};
use std::{path::Path, sync::Arc};
use tokio::runtime::Handle;

type SetMaxLevel = unsafe extern "C" fn(u8) -> u32;

/// One factory paired with the verified immutable artifact that created it.
pub struct SouthwardRegistration {
    pub(super) factory: RegisteredFactory,
    identity: DriverArtifactIdentity,
    /// Display name supplied by the same verified image as the factory.
    pub(super) display_name: String,
    set_max_level: SetMaxLevel,
}

#[derive(Clone)]
pub(super) struct RegisteredFactory(
    ComponentBackend<Shared<NativeRegistration>, Shared<dyn DriverFactory>>,
);

impl RegisteredFactory {
    pub(super) fn backend(
        &self,
    ) -> ComponentBackend<&Shared<NativeRegistration>, &Shared<dyn DriverFactory>> {
        self.0.as_ref()
    }
}

pub(super) struct NativeRegistration {
    pub(super) factory: NativeFactory,
    pub(super) capabilities: Arc<CapabilityManifest>,
    _budget: HostBudgetProvider,
}

impl SouthwardRegistration {
    /// Return the actual loaded identity, rather than mutable registry metadata.
    pub fn identity(&self) -> &DriverArtifactIdentity {
        &self.identity
    }

    #[cfg(test)]
    pub(crate) fn fixture(
        factory: Shared<dyn DriverFactory>,
        identity: DriverArtifactIdentity,
    ) -> Arc<Self> {
        extern "C" fn fixture_level(_: u8) -> u32 {
            0
        }
        Arc::new(Self {
            factory: RegisteredFactory(ComponentBackend::Fixture(factory)),
            display_name: "Fixture driver".into(),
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
    logging: Arc<LogControlRuntime>,
    registry: SouthwardRegistry,
    images: Arc<NativeImageRegistry>,
    host_runtime: Handle,
}
impl SouthwardLoader {
    /// Bind native registrations to the original host log executor and residency policy.
    pub fn new(
        registry: SouthwardRegistry,
        images: Arc<NativeImageRegistry>,
        host_runtime: Handle,
        logging: Arc<LogControlRuntime>,
    ) -> Self {
        Self {
            logging,
            registry,
            images,
            host_runtime,
        }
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
            // SAFETY: The registry entry retains the verified image while invoking its level callback.
            .is_some_and(|entry| unsafe { (entry.set_max_level)(level) == 0 })
    }
    /// Apply a log threshold and count images that accepted it.
    pub fn set_max_level_all(&self, level: u8) -> usize {
        self.registry
            .iter()
            // SAFETY: The registry entry retains the verified image while invoking its level callback.
            .filter(|entry| unsafe { (entry.set_max_level)(level) == 0 })
            .count()
    }

    /// Verify persisted identity before any runtime, callback or factory initialization.
    /// An admitted blocking owner retains publication responsibility if its waiter leaves.
    pub async fn load_driver_library(
        &self,
        path: &Path,
        driver_id: i32,
        source: SourceType,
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
        let expected_image = ExpectedImage::try_from((expected.checksum.as_str(), expected.size))
            .map_err(load_error)?;
        let expected = expected.clone();
        let registry = Arc::clone(&self.registry);
        let images = Arc::clone(&self.images);
        let host_runtime = self.host_runtime.clone();
        let logging = Arc::clone(&self.logging);
        self.images
            .with_image(path, Some(expected_image), move |image| {
                let publication_guard = publication;
                let probe = image
                    .driver_metadata(source)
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
                    &image,
                    PluginKind::Southward,
                    source,
                    driver_id,
                    |grant, resources| {
                        let callbacks = grant.log_callbacks()?;
                        let set_max_level = callbacks.set_max_level;
                        let context = create_sink(
                            &logging,
                            driver_id,
                            probe.driver_type.clone(),
                            images.allocation_budget(),
                            &host_runtime,
                        );
                        let sink = context.sink();
                        resources.retain_callback(context)?;
                        // SAFETY: This retained host context outlives the image's log worker.
                        if unsafe { (callbacks.set_log_sink)(sink) } != NG_STATUS_OK {
                            return Err(NativeImageError::Initialization(
                                "driver rejected the verified log sink".into(),
                            ));
                        }
                        let budget = HostBudgetProvider::new(images.allocation_budget())
                            .map_err(|error| NativeImageError::Resource(error.kind()))?;
                        let factory = NativeFactory::create(grant, &budget, cfg!(debug_assertions))
                            .map_err(|error| NativeImageError::Initialization(error.to_string()))?;
                        let capabilities = factory
                            .capability_manifest()
                            .map_err(|error| NativeImageError::Initialization(error.to_string()))?;
                        let desired = u8::from(logging.overrides().effective_global_level());
                        // SAFETY: The verified factory image is still resident and desired is a valid logging level.
                        if unsafe { set_max_level(desired) } != 0 {
                            return Err(NativeImageError::Initialization(
                                "driver rejected its initial log level".into(),
                            ));
                        }
                        let factory =
                            Shared::try_new(images.allocation_budget(), || NativeRegistration {
                                factory,
                                capabilities: Arc::new(capabilities),
                                _budget: budget,
                            })
                            .map_err(|error| NativeImageError::Resource(error.kind()))?;
                        Ok(SouthwardRegistration {
                            factory: RegisteredFactory(ComponentBackend::Native(factory)),
                            identity: identity.clone(),
                            display_name: probe.name.clone(),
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

fn load_error(error: NativeImageError) -> DriverError {
    match error {
        NativeImageError::RuntimeSlots { .. } => DriverError::ResourceExhausted {
            resource: error.to_string(),
        },
        other => DriverError::LoadError(other.to_string()),
    }
}
