//! Host ownership of an opaque factory and its verified original-image release.

use crate::{
    artifact_abi::ArtifactApi,
    budget::HostBudgetProvider,
    capability_manifest::{CapabilityManifest, VisitCapabilities},
    driver_conversion::{Convert, Converter},
    driver_properties::{DriverProperties, Project},
    northward_instance::NorthwardServices,
    operation::{
        NativeObject, NativeOperation, OperationCallbacks, OperationInput, OperationOutcome,
    },
    plugin_identity::resident::{ResidentImage, RuntimeGrant},
    revocation::RevocationProvider,
    southward_instance::{SouthwardServices, SouthwardTopology},
    southward_material::{MaterialRequest, MaterialServices},
    wire,
};
use ng_gateway_domain::domain::native_artifact::PluginKind;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::{BackingOwner, Buffer, Shared},
};
use ng_gateway_sdk::{
    ffi::{
        abi::{
            NgByteSlice, NgDriverModelIdentity, NgFactoryBootstrap, NgFactoryHandle,
            NgFactoryResult, NgNativeObject, NgOperationKey, NG_FACTORY_COMMISSIONING_COMMAND,
            NG_FACTORY_COMMISSIONING_SESSION, NG_FACTORY_DEBUG, NG_OBJECT_COMMISSIONING_SESSION,
            NG_OBJECT_DRIVER_ACTION, NG_OBJECT_DRIVER_CHANNEL, NG_OBJECT_DRIVER_DEVICE,
            NG_OBJECT_DRIVER_POINT, NG_OBJECT_PREPARED_MATERIAL, NG_OBJECT_SOUTHWARD_INSTANCE,
            NG_STATUS_INVALID_BUFFER, NG_STATUS_NATIVE_IO, NG_STATUS_OK, NG_STATUS_RESOURCE_LIMIT,
        },
        northward_instance::NorthwardIdentity,
    },
    southward::{
        commissioning::{Command, Features, Setup},
        model::{ActionModel, ChannelModel, DeviceModel, PointModel},
    },
};
use serde_json::Value;
use std::{
    ffi::c_void,
    io::{Error as IoError, ErrorKind as StdErrorKind},
    num::NonZeroU64,
    ptr::{self, NonNull},
    sync::Arc,
    time::Instant,
};
use thiserror::Error;

type Release = unsafe extern "C" fn(NgFactoryHandle) -> u32;
type ValidateModels = unsafe extern "C" fn(NgFactoryHandle, *const NgNativeObject, u64) -> u32;
type PreparationBytes =
    unsafe extern "C" fn(NgFactoryHandle, NgNativeObject, NgNativeObject, *mut u64) -> u32;

pub(crate) struct FactoryCallbacks {
    pub(crate) create: unsafe extern "C" fn(NgFactoryBootstrap, *mut NgFactoryResult) -> u32,
    pub(crate) release: Release,
    pub(crate) visit_capabilities: VisitCapabilities,
    pub(crate) preparation: Option<PreparationBytes>,
    pub(crate) project_driver_properties: Option<Project>,
    pub(crate) convert_driver_model: Option<Convert>,
    pub(crate) validate_driver_models: Option<ValidateModels>,
    pub(crate) operations: OperationCallbacks,
}

/// A factory failed admission or reported a terminal native error.
#[derive(Debug, Error)]
pub enum FactoryError {
    #[error("native factory table refused: {0}")]
    Table(String),
    #[error("native factory returned status {0}")]
    Status(u32),
    /// A configuration rejection retained in the original binding receiver's byte domain.
    #[error("{0}")]
    BindingDiagnostic(BackingOwner<String, ByteLease>),
    #[error("native factory reported an operating system error: {0}")]
    Io(#[source] IoError),
    #[error("native factory returned an inconsistent output")]
    InvalidOutput,
}

/// The existing host configuration sent to the corresponding native driver converter.
pub enum DriverConfiguration<'a> {
    Channel(&'a ChannelModel),
    Device(&'a DeviceModel),
    Point(&'a PointModel),
    Action(&'a ActionModel),
}

/// Only the first call can accept a production object. Further calls require
/// the specific opaque session returned by its own verified factory.
pub enum CommissioningCall<'a> {
    /// Create a dormant session. The installed instance is mandatory for live observation.
    Prepare {
        /// Authorized target and limits.
        setup: &'a Setup,
        /// Original driver for passive use, absent for an isolated target.
        installed: Option<Shared<NativeObject>>,
        /// Retained floor owner. Only a synchronous comparison may cross this boundary.
        revocations: Option<Shared<RevocationProvider>>,
    },
    /// A previously accepted, generation-scoped command.
    Execute {
        /// Same-image opaque engineering session.
        session: Shared<NativeObject>,
        /// No direct native service or byte-oriented operation is allowed.
        command: &'a Command,
    },
}

/// Unique responsibility to release a factory through its creating image.
pub struct NativeFactory {
    raw: Option<NonNull<c_void>>,
    release: Release,
    visit_capabilities: VisitCapabilities,
    preparation: Option<PreparationBytes>,
    project_driver_properties: Option<Project>,
    convert_driver_model: Option<Convert>,
    validate_driver_models: Option<ValidateModels>,
    image: Arc<ResidentImage>,
    original: ByteBudget,
    models: ByteBudget,
    operations: OperationCallbacks,
    kind: PluginKind,
}

// SAFETY: The ABI creates a thread-safe factory and this unique owner may retire it on any worker.
unsafe impl Send for NativeFactory {}
// SAFETY: The immutable handle can only be released after its exclusive owner is consumed.
unsafe impl Sync for NativeFactory {}

impl NativeFactory {
    /// Query the installed image's exact capabilities without establishing a protocol connection.
    pub fn commissioning_features(&self) -> Result<Features, FactoryError> {
        let api = self
            .operations
            .commissioning
            .ok_or(FactoryError::InvalidOutput)?;
        let raw = self.raw.ok_or(FactoryError::InvalidOutput)?;
        let mut flags = 0;
        // SAFETY: The verified same-image factory is still retained and flags is an exclusive local output.
        let status = unsafe { (api.features)(raw.as_ptr(), &mut flags) };
        if status != NG_STATUS_OK {
            return Err(FactoryError::Status(status));
        }
        Features::try_from(flags).map_err(|_| FactoryError::InvalidOutput)
    }

    /// Retain the exact operand, authorized budget and deadline through the terminal receipt.
    pub fn start_commissioning(
        &self,
        key: NgOperationKey,
        call: CommissioningCall<'_>,
        deadline: Instant,
        receiving: &ByteBudget,
        max_response_bytes: usize,
    ) -> Result<NativeOperation, FactoryError> {
        if self.kind != PluginKind::Southward
            || self.operations.commissioning.is_none()
            || key.generation == 0
            || key.id == 0
            || deadline <= Instant::now()
            || !(256..=4 * 1024 * 1024).contains(&max_response_bytes)
        {
            return Err(FactoryError::Status(NG_STATUS_INVALID_BUFFER));
        }
        let (opcode, operand, bytes, revocations) = match call {
            CommissioningCall::Prepare {
                setup,
                installed,
                revocations,
            } => {
                if matches!(setup, Setup::Live(_)) != installed.is_some()
                    || installed.is_some() && revocations.is_some()
                    || installed.as_ref().is_some_and(|object| {
                        !object.is_driver_model_of(&self.image, NG_OBJECT_SOUTHWARD_INSTANCE)
                    })
                {
                    return Err(FactoryError::Status(NG_STATUS_INVALID_BUFFER));
                }
                (
                    NG_FACTORY_COMMISSIONING_SESSION,
                    installed,
                    wire::bounded_json(receiving, 262144, setup),
                    revocations,
                )
            }
            CommissioningCall::Execute { session, command } => {
                if !session.is_driver_model_of(&self.image, NG_OBJECT_COMMISSIONING_SESSION) {
                    return Err(FactoryError::Status(NG_STATUS_INVALID_BUFFER));
                }
                (
                    NG_FACTORY_COMMISSIONING_COMMAND,
                    Some(session),
                    wire::bounded_json(receiving, 262144, command),
                    None,
                )
            }
        };
        self.start_operation(
            key,
            OperationInput::Commissioning {
                opcode,
                revocations,
                operand,
                bytes: bytes.map_err(FactoryError::Io)?,
                deadline,
                max_response_bytes,
                receiving: HostBudgetProvider::new(receiving).map_err(FactoryError::Io)?,
            },
        )
    }

    /// Invoke only verified factory operations from this admitted resident image.
    pub fn create(
        grant: RuntimeGrant<'_>,
        budget: &HostBudgetProvider,
        debug: bool,
    ) -> Result<Self, FactoryError> {
        let original = budget.original();
        if !ByteBudget::is_same_domain(grant.owner, &original) {
            return Err(FactoryError::Status(NG_STATUS_INVALID_BUFFER));
        }
        let image = Arc::clone(grant.image);
        let kind = grant.kind;
        let api = ArtifactApi::load(&image, kind, grant.source)
            .map_err(|error| FactoryError::Table(error.to_string()))?;
        let callbacks = api
            .factory_callbacks()
            .map_err(|error| FactoryError::Table(error.to_string()))?;
        let logs = api
            .log_callbacks()
            .map_err(|error| FactoryError::Table(error.to_string()))?;
        grant
            .remember_log_retirement(logs.poll_retirement)
            .map_err(|error| FactoryError::Table(error.to_string()))?;
        let mut output = NgFactoryResult {
            handle: ptr::null_mut(),
            os_error: 0,
            reserved: 0,
        };
        let model_budget = HostBudgetProvider::new(grant.models).map_err(FactoryError::Io)?;
        let bootstrap = NgFactoryBootstrap {
            model_budget: model_budget.callbacks(),
            budget: budget.callbacks(),
            installation_root: {
                let root = grant.installation_root.as_os_str().as_encoded_bytes();
                NgByteSlice {
                    data: root.as_ptr(),
                    len: root.len() as u64,
                }
            },
            worker_threads: u32::from(grant.limits.worker_threads),
            max_blocking_threads: u32::from(grant.limits.max_blocking_threads),
            flags: if debug { NG_FACTORY_DEBUG } else { 0 },
            reserved: 0,
        };
        // SAFETY: Both functions were verified in the retained image. The output
        // is exclusively owned and the host budget remains available for retention.
        let status = unsafe { (callbacks.create)(bootstrap, &mut output) };
        // Retained models can outlive their creating factory and still own
        // credit in the delegated account until the last object is released.
        model_budget.retire_on_last_reference();
        let raw = NonNull::new(output.handle);
        if output.reserved != 0 || (status != NG_STATUS_OK && raw.is_some()) {
            return Err(FactoryError::InvalidOutput);
        }
        match (status, output.os_error, raw) {
            (NG_STATUS_OK, 0, Some(raw)) => Ok(Self {
                raw: Some(raw),
                release: callbacks.release,
                visit_capabilities: callbacks.visit_capabilities,
                preparation: callbacks.preparation,
                project_driver_properties: callbacks.project_driver_properties,
                convert_driver_model: callbacks.convert_driver_model,
                validate_driver_models: callbacks.validate_driver_models,
                image,
                original,
                models: grant.models.clone(),
                operations: callbacks.operations,
                kind,
            }),
            (NG_STATUS_NATIVE_IO, errno, None) if errno != 0 => {
                Err(FactoryError::Io(IoError::from_raw_os_error(errno)))
            }
            (code, 0, None) if code != NG_STATUS_OK && code != NG_STATUS_NATIVE_IO => {
                Err(FactoryError::Status(code))
            }
            _ => Err(FactoryError::InvalidOutput),
        }
    }

    /// Copy the exact installed factory's observational contracts into the host budget.
    pub fn capability_manifest(&self) -> Result<CapabilityManifest, FactoryError> {
        let handle = self.raw.ok_or(FactoryError::InvalidOutput)?;
        // SAFETY: This borrow retains the factory and its verified image through every visit.
        unsafe { CapabilityManifest::read(&self.original, handle, self.visit_capabilities) }
    }

    /// Copy the exact effective model while the issuing image retains its protocol object.
    pub fn driver_properties(
        &self,
        model: &NativeObject,
        identity: NgDriverModelIdentity,
        maximum: usize,
    ) -> Result<Shared<DriverProperties>, FactoryError> {
        if !matches!(
            model.kind(),
            NG_OBJECT_DRIVER_CHANNEL
                | NG_OBJECT_DRIVER_DEVICE
                | NG_OBJECT_DRIVER_POINT
                | NG_OBJECT_DRIVER_ACTION
        ) || !model.is_driver_model_of(&self.image, model.kind())
        {
            return Err(FactoryError::Status(NG_STATUS_INVALID_BUFFER));
        }
        let project = self
            .project_driver_properties
            .ok_or(FactoryError::InvalidOutput)?;
        let factory = self.raw.ok_or(FactoryError::InvalidOutput)?;
        // SAFETY: Both opaque objects and the already verified projection function belong to this image.
        unsafe {
            DriverProperties::read(
                &self.models,
                project,
                factory.as_ptr(),
                model.borrow(),
                identity,
                maximum,
            )
        }
    }

    /// Measure the actual requirement and synchronously verify any already prepared material policy.
    pub fn southward_preparation_bytes(
        &self,
        channel: &NativeObject,
        prepared: Option<&NativeObject>,
    ) -> Result<usize, FactoryError> {
        if !channel.is_driver_model_of(&self.image, NG_OBJECT_DRIVER_CHANNEL)
            || prepared.is_some_and(|value| {
                !value.is_driver_model_of(&self.image, NG_OBJECT_PREPARED_MATERIAL)
            })
        {
            return Err(FactoryError::Status(NG_STATUS_INVALID_BUFFER));
        }
        let measure = self.preparation.ok_or(FactoryError::InvalidOutput)?;
        let factory = self.raw.ok_or(FactoryError::InvalidOutput)?;
        let mut bytes = 0;
        // SAFETY: The verified issuing factory and exact channel are retained through this call.
        let status = unsafe {
            measure(
                factory.as_ptr(),
                channel.borrow(),
                prepared.map_or_else(NgNativeObject::absent, NativeObject::borrow),
                &mut bytes,
            )
        };
        if status != NG_STATUS_OK {
            return Err(FactoryError::Status(status));
        }
        usize::try_from(bytes).map_err(|_| FactoryError::InvalidOutput)
    }

    /// Start exact material preparation or verification in the issuing driver.
    pub fn start_southward_material(
        &self,
        key: NgOperationKey,
        channel: Shared<NativeObject>,
        request: MaterialRequest,
        services: MaterialServices,
    ) -> Result<NativeOperation, FactoryError> {
        if self.kind != PluginKind::Southward
            || !channel.is_driver_model_of(&self.image, NG_OBJECT_DRIVER_CHANNEL)
            || matches!(&request, MaterialRequest::Verify { material }
                if !material.is_driver_model_of(&self.image, NG_OBJECT_PREPARED_MATERIAL))
        {
            return Err(FactoryError::Status(NG_STATUS_INVALID_BUFFER));
        }
        let generation = NonZeroU64::new(key.generation)
            .ok_or(FactoryError::Status(NG_STATUS_INVALID_BUFFER))?;
        let services = services
            .bind(&self.original, generation, Arc::clone(&self.image))
            .map_err(FactoryError::Io)?;
        self.start_operation(
            key,
            OperationInput::Material {
                channel,
                request,
                services,
            },
        )
    }

    /// Submit the existing northward configuration under the original allocation domain.
    pub fn start_configuration(
        &self,
        key: NgOperationKey,
        input: &Value,
    ) -> Result<NativeOperation, FactoryError> {
        if self.kind != PluginKind::Northward {
            return Err(FactoryError::Status(NG_STATUS_INVALID_BUFFER));
        }
        let bytes = wire::json(&self.original, input).map_err(|error| match error.kind() {
            StdErrorKind::OutOfMemory => FactoryError::Status(NG_STATUS_RESOURCE_LIMIT),
            _ => FactoryError::Io(error),
        })?;
        self.start_operation(key, OperationInput::Convert { bytes })
    }

    /// Check the issuing converter's channel-wide rules against a borrowed
    /// sequence. A converter having no cross-row rules never walks the models.
    pub fn validate_driver_models<'a, I>(&self, count: usize, models: I) -> Result<(), FactoryError>
    where
        I: IntoIterator<Item = Result<&'a NativeObject, FactoryError>>,
    {
        let Some(validate) = self.validate_driver_models else {
            return Ok(());
        };
        let mut table = Buffer::try_with_capacity(&self.models, count).map_err(FactoryError::Io)?;
        for object in models {
            let object = object?;
            if !matches!(
                object.kind(),
                NG_OBJECT_DRIVER_CHANNEL
                    | NG_OBJECT_DRIVER_DEVICE
                    | NG_OBJECT_DRIVER_POINT
                    | NG_OBJECT_DRIVER_ACTION
            ) || !object.is_driver_model_of(&self.image, object.kind())
            {
                return Err(FactoryError::InvalidOutput);
            }
            table
                .try_push_with(|| object.borrow())
                .map_err(FactoryError::Io)?;
        }
        if table.len() != count || count == 0 {
            return Err(FactoryError::InvalidOutput);
        }
        let factory = self.raw.ok_or(FactoryError::InvalidOutput)?;
        // SAFETY: All immutable handles were checked against this retained
        // image. The caller lends their owners for this entire invocation.
        let status = unsafe { validate(factory.as_ptr(), table.as_ptr(), count as u64) };
        if status == NG_STATUS_OK {
            Ok(())
        } else {
            Err(FactoryError::Status(status))
        }
    }

    /// Run the original pure converter in the caller's admitted validation phase.
    pub fn convert_driver_model(
        &self,
        model: DriverConfiguration<'_>,
    ) -> Result<OperationOutcome, FactoryError> {
        let converter = Converter {
            object: self.raw.ok_or(FactoryError::InvalidOutput)?.as_ptr(),
            convert: self
                .convert_driver_model
                .ok_or(FactoryError::InvalidOutput)?,
            release: self.operations.release_object,
            image: &self.image,
            original: &self.models,
        };
        // SAFETY: The retained verified factory and its callbacks all belong to one resident image.
        unsafe { converter.execute(model) }
    }

    /// Validate a new northward configuration against the previously installed identity.
    pub fn validate_configuration_transition(
        &self,
        key: NgOperationKey,
        previous: Shared<NativeObject>,
        candidate: Shared<NativeObject>,
    ) -> Result<NativeOperation, FactoryError> {
        if !matches!(self.kind, PluginKind::Northward)
            || !previous.is_plugin_config_of(&self.image)
            || !candidate.is_plugin_config_of(&self.image)
        {
            return Err(FactoryError::Status(NG_STATUS_INVALID_BUFFER));
        }
        self.start_operation(
            key,
            OperationInput::ValidateTransition {
                previous,
                candidate,
            },
        )
    }

    fn start_operation(
        &self,
        key: NgOperationKey,
        input: OperationInput,
    ) -> Result<NativeOperation, FactoryError> {
        let raw = self.raw.ok_or(FactoryError::InvalidOutput)?;
        // The factory lives as long as its image. A directory, passive page
        // or temporary MMS session has a separate, short-lived task owner.
        let task;
        let original = match &input {
            OperationInput::Commissioning { receiving, .. } => {
                task = receiving.original();
                &task
            }
            _ => &self.original,
        };
        NativeOperation::start(
            Arc::clone(&self.image),
            self.operations,
            original,
            raw,
            key,
            input,
        )
    }

    /// Construct the driver with original same-image models and the installed channel services.
    pub fn create_southward_instance(
        &self,
        key: NgOperationKey,
        topology: SouthwardTopology,
        services: Shared<SouthwardServices>,
        prepared: Option<Shared<NativeObject>>,
    ) -> Result<NativeOperation, FactoryError> {
        if self.kind != PluginKind::Southward
            || !services.is_admitted_by(&self.original)
            || prepared.as_ref().is_some_and(|material| {
                !material.is_driver_model_of(&self.image, NG_OBJECT_PREPARED_MATERIAL)
            })
        {
            return Err(FactoryError::Status(NG_STATUS_INVALID_BUFFER));
        }
        topology
            .validate_image(&self.image)
            .map_err(FactoryError::Status)?;
        self.start_operation(
            key,
            OperationInput::CreateSouthward {
                topology: Shared::try_new(&self.original, || topology).map_err(FactoryError::Io)?,
                services,
                prepared,
            },
        )
    }

    /// Construct a plugin bound to the original app's installed services.
    pub fn create_northward_instance(
        &self,
        key: NgOperationKey,
        configuration: Shared<NativeObject>,
        identity: &NorthwardIdentity<&str>,
        services: Shared<NorthwardServices>,
    ) -> Result<NativeOperation, FactoryError> {
        if !matches!(self.kind, PluginKind::Northward)
            || !configuration.is_plugin_config_of(&self.image)
            || !services.is_admitted_by(&self.original)
            || services.app_id <= 0
        {
            return Err(FactoryError::Status(NG_STATUS_INVALID_BUFFER));
        }
        let identity = wire::json(&self.original, identity).map_err(FactoryError::Io)?;
        self.start_operation(
            key,
            OperationInput::CreateNorthward {
                identity,
                configuration,
                services,
            },
        )
    }

    /// Observe the original plugin's terminal release result.
    pub fn retire(mut self) -> Result<(), FactoryError> {
        self.release()
    }

    fn release(&mut self) -> Result<(), FactoryError> {
        if let Some(raw) = self.raw.take() {
            // SAFETY: Only this owner releases the issued address, with the image still retained.
            let status = unsafe { (self.release)(raw.as_ptr()) };
            if status != NG_STATUS_OK {
                return Err(FactoryError::Status(status));
            }
        }
        Ok(())
    }
}

impl Drop for NativeFactory {
    fn drop(&mut self) {
        if let Err(error) = self.release() {
            tracing::error!(%error, "native factory release failed");
        }
    }
}
