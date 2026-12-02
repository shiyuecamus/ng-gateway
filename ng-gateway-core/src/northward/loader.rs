//! Host registration of immutable, process-resident northward artifacts.

use dashmap::{mapref::entry::Entry, DashMap};
use ng_gateway_common::log::{control as log_control, plugin::create_sink};
use ng_gateway_domain::{
    domain::{
        native_artifact::{NativeImageError, NorthwardProbeInfo, PluginKind},
        plugin::PluginArtifact,
        system_settings::LogLevel,
    },
    enums::common::{OsArch, OsType},
};
use ng_gateway_native::{
    budget::HostBudgetProvider,
    capability_manifest::CapabilityManifest,
    factory::NativeFactory,
    plugin_identity::resident::{ExpectedImage, NativeImageRegistry},
};
use ng_gateway_runtime::allocation::Shared;
#[cfg(test)]
use ng_gateway_sdk::northward::PluginFactory;
use ng_gateway_sdk::{error::NorthwardError, ffi::abi::NG_STATUS_OK};
use std::{num::NonZeroU32, path::Path, sync::Arc};
use tokio::runtime::Handle;

type SetMaxLevel = unsafe extern "C" fn(u8) -> u32;

/// One factory paired with the verified immutable artifact that created it.
pub struct NorthwardRegistration {
    pub(super) factory: RegisteredFactory,
    identity: NorthwardProbeInfo,
    set_max_level: SetMaxLevel,
}

pub(super) enum RegisteredFactory {
    Native(Shared<NativeRegistration>),
    #[cfg(test)]
    Linked(Shared<dyn PluginFactory>),
}

pub(super) struct NativeRegistration {
    pub(super) factory: NativeFactory,
    pub(super) capabilities: Arc<CapabilityManifest>,
    _budget: HostBudgetProvider,
}

impl NorthwardRegistration {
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
        extern "C" fn set_max_level(_: u8) -> u32 {
            0
        }
        Arc::new(Self {
            factory: RegisteredFactory::Linked(factory),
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
    host_runtime: Handle,
}
impl NorthwardLoader {
    /// Bind native registrations to the original host log executor and residency policy.
    pub fn new(
        registry: NorthwardRegistry,
        images: Arc<NativeImageRegistry>,
        host_runtime: Handle,
    ) -> Self {
        Self {
            registry,
            images,
            host_runtime,
        }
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
        expected: &PluginArtifact,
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
        let expected_image = ExpectedImage::try_from((expected.checksum.as_str(), expected.size))
            .map_err(load_error)?;
        let source = expected.source;
        let expected = expected.clone();
        let registry = Arc::clone(&self.registry);
        let images = Arc::clone(&self.images);
        let host_runtime = self.host_runtime.clone();
        self.images
            .with_image(path, Some(expected_image), move |image| {
                let publication_guard = publication;
                let probe = image
                    .northward_metadata(source)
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
                    source,
                    plugin_id,
                    |mapped, resources| {
                        let workers = u32::try_from(images.worker_threads().get())
                            .ok()
                            .and_then(NonZeroU32::new)
                            .ok_or_else(|| {
                                NativeImageError::Initialization(
                                    "northward worker count is not representable by the native ABI"
                                        .into(),
                                )
                            })?;
                        let callbacks = mapped.log_callbacks(PluginKind::Northward, source)?;
                        let set_max_level = callbacks.set_max_level;
                        let context = create_sink(
                            plugin_id,
                            probe.plugin_type.clone(),
                            images.allocation_budget(),
                            &host_runtime,
                        );
                        let sink = context.sink();
                        resources.retain_callback(context)?;
                        // SAFETY: This retained host context outlives the image's log worker.
                        if unsafe { (callbacks.set_log_sink)(sink) } != NG_STATUS_OK {
                            return Err(NativeImageError::Initialization(
                                "plugin rejected the verified log sink".into(),
                            ));
                        }
                        let budget = HostBudgetProvider::new(images.allocation_budget())
                            .map_err(|error| NativeImageError::Resource(error.kind()))?;
                        let factory = NativeFactory::create(
                            Arc::clone(&image),
                            PluginKind::Northward,
                            source,
                            &budget,
                            workers,
                            cfg!(debug_assertions),
                        )
                        .map_err(|error| NativeImageError::Initialization(error.to_string()))?;
                        let capabilities = factory
                            .capability_manifest()
                            .map_err(|error| NativeImageError::Initialization(error.to_string()))?;
                        let desired = log_control::global()
                            .map_or(u8::from(LogLevel::Info), |runtime| {
                                runtime.overrides().effective_global_level().into()
                            });
                        if unsafe { set_max_level(desired) } != 0 {
                            return Err(NativeImageError::Initialization(
                                "plugin rejected its initial log level".into(),
                            ));
                        }
                        let factory =
                            Shared::try_new(images.allocation_budget(), || NativeRegistration {
                                factory,
                                capabilities: Arc::new(capabilities),
                                _budget: budget,
                            })
                            .map_err(|error| NativeImageError::Resource(error.kind()))?;
                        Ok(NorthwardRegistration {
                            factory: RegisteredFactory::Native(factory),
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
fn load_error(error: NativeImageError) -> NorthwardError {
    NorthwardError::LoadError(error.to_string())
}
