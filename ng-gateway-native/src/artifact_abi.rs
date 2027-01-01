//! Synchronous discovery and borrowing at the native artifact boundary.

use crate::{
    capability_invoke::CapabilityCallbacks,
    collection::CollectionCallbacks,
    factory::FactoryCallbacks,
    operation::{CommissioningCallbacks, OperationCallbacks},
    plugin_identity::{
        resident::{NativeLogCallbacks, ResidentImage},
        PluginBuildIdentity, PluginIdentityError,
    },
    southward_material::MaterialCallbacks,
};
use ng_gateway_domain::{
    domain::native_artifact::{NativeImageError, PluginKind},
    enums::common::SourceType,
};
use ng_gateway_sdk::{
    ffi::abi::{
        platform, NgByteSlice, NgIdentityReceiver, NgMetadataReceiver, NgPluginApiV5,
        NgPluginDescriptor, NgPluginEntryV5, NgPluginIdentityV5, NgPluginMetadataV5, NgSdkContract,
        NG_ABI_MAJOR, NG_ABI_MINOR, NG_CAPABILITY_FACTORY, NG_CAPABILITY_FACTORY_MANIFEST,
        NG_CAPABILITY_LOG, NG_CAPABILITY_METADATA, NG_CAPABILITY_NORTHWARD_INSTANCE,
        NG_CAPABILITY_OBSERVATION, NG_CAPABILITY_OPERATIONS, NG_CAPABILITY_SOUTHWARD_INSTANCE,
        NG_PLUGIN_NORTHWARD, NG_PLUGIN_SOUTHWARD, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK,
        NG_STATUS_PLUGIN_FAILURE,
    },
    sdk::{NATIVE_ABI_FINGERPRINT, SDK_BOOT_CONTRACT, SDK_VERSION},
};
use serde::de::DeserializeOwned;
use serde_json::Error as JsonError;
use std::{
    ffi::c_void,
    mem::{offset_of, size_of},
    panic::{catch_unwind, AssertUnwindSafe},
    ptr, slice, str,
};
use thiserror::Error;

pub(crate) const ENTRY_V5: &[u8] = b"ng_gateway_plugin_v5\0";

#[derive(Debug, Error)]
pub(crate) enum ReadError {
    #[error(transparent)]
    Origin(#[from] NativeImageError),
    #[error("invalid native ABI descriptor: {0}")]
    Descriptor(&'static str),
    #[error(transparent)]
    Identity(#[from] PluginIdentityError),
    #[error("missing native metadata field {0}")]
    Required(&'static str),
    #[error("invalid native metadata field {0}")]
    Invalid(&'static str),
    #[error("native metadata field {field} exceeds its {limit} byte limit")]
    Limit { field: &'static str, limit: u64 },
    #[error("native {name} callback failed with status {status}")]
    Status { name: &'static str, status: u32 },
    #[error("native artifact sent more than one synchronous reply")]
    DuplicateReply,
    #[error("native metadata receiver panicked")]
    ReceiverPanic,
    #[error("failed to parse native schema JSON: {0}")]
    Json(#[source] JsonError),
}

impl ReadError {
    pub(crate) fn configuration(&self) -> bool {
        matches!(self, Self::Descriptor(_) | Self::Identity(_))
    }
}

/// Table and borrowed code remain available through the verified resident image.
pub(crate) struct ArtifactApi<'image> {
    image: &'image ResidentImage,
    table: &'image NgPluginApiV5,
    identity: PluginBuildIdentity,
}

pub(crate) struct ArtifactMetadata<Schemas> {
    pub(crate) version: String,
    pub(crate) component_type: String,
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    pub(crate) schemas: Schemas,
}

impl<'image> ArtifactApi<'image> {
    pub(crate) fn load(
        image: &'image ResidentImage,
        kind: PluginKind,
        source: SourceType,
    ) -> Result<Self, ReadError> {
        image.verify_exports(&[ENTRY_V5])?;
        // SAFETY: The trusted artifact's export was verified against the retained mapping.
        let entry = unsafe { image.library().get::<NgPluginEntryV5>(ENTRY_V5) }
            .map_err(|error| NativeImageError::Identity(error.to_string()))?;
        let required = size_of::<NgPluginApiV5>() as u32;
        // SAFETY: The symbol belongs to this image and has the negotiated v5 entry signature.
        let pointer = unsafe { entry(NG_ABI_MAJOR, required) };
        if pointer.is_null() || !pointer.is_aligned() {
            return Err(ReadError::Descriptor("missing or unaligned v5 table"));
        }
        image.verify_address(pointer.cast())?;
        let base = pointer.cast::<u8>();
        let header_size = offset_of!(NgPluginApiV5, identity);
        image.verify_address(base.wrapping_add(header_size - 1).cast())?;
        // SAFETY: A non-null trusted v3 result lends its descriptor and size header.
        // Read only that header before considering the full callback table.
        let descriptor = unsafe { pointer.cast::<NgPluginDescriptor>().read() };
        // SAFETY: The entry contract guarantees a readable fixed prefix through table_size.
        let table_size = unsafe {
            base.add(offset_of!(NgPluginApiV5, table_size))
                .cast::<u32>()
                .read()
        };
        // SAFETY: The original bootstrap prefix includes the reserved field at its C offset.
        let reserved = unsafe {
            base.add(offset_of!(NgPluginApiV5, reserved))
                .cast::<u32>()
                .read()
        };
        let expected_kind = match kind {
            PluginKind::Southward => NG_PLUGIN_SOUTHWARD,
            PluginKind::Northward => NG_PLUGIN_NORTHWARD,
        };
        if descriptor.struct_size != size_of::<NgPluginDescriptor>() as u32
            || table_size != required
            || reserved != 0
        {
            return Err(ReadError::Descriptor(
                "unexpected table extent or reserved data",
            ));
        }
        if (descriptor.abi_major, descriptor.abi_minor) != (NG_ABI_MAJOR, NG_ABI_MINOR)
            || descriptor.sdk != NgSdkContract::CURRENT
        {
            return Err(ReadError::Descriptor(
                "incompatible ABI or SDK contract version",
            ));
        }
        if platform() == 0 || descriptor.platform != platform() || descriptor.kind != expected_kind
        {
            return Err(ReadError::Descriptor(
                "incompatible artifact role or target",
            ));
        }
        if descriptor.abi_fingerprint != NATIVE_ABI_FINGERPRINT
            || descriptor.capabilities & NG_CAPABILITY_METADATA != NG_CAPABILITY_METADATA
        {
            return Err(ReadError::Descriptor(
                "incompatible fingerprint or missing metadata capability",
            ));
        }
        image.verify_address(base.wrapping_add(required as usize - 1).cast())?;
        // SAFETY: The accepted header declares the full v2 extent. The trusted entry
        // guarantees the complete table in the retained image for this borrow.
        let table = unsafe { &*pointer };
        let identity = Self::read_identity(image, table)?;
        identity.verify_cohort(source)?;
        Ok(Self {
            image,
            table,
            identity,
        })
    }

    fn read_identity(
        image: &ResidentImage,
        table: &NgPluginApiV5,
    ) -> Result<PluginBuildIdentity, ReadError> {
        let callback = table
            .identity
            .ok_or(ReadError::Required("identity callback"))?;
        image.verify_address(callback as *const c_void)?;
        let mut state = Receive {
            limit: image.metadata_byte_limit(),
            result: None,
        };
        // SAFETY: This receiver and its identity state stay live through the synchronous call.
        let status = unsafe {
            callback(NgIdentityReceiver {
                context: ptr::from_mut(&mut state).cast(),
                receive: Some(receive_identity),
            })
        };
        state.finish("identity", status)
    }

    pub(crate) fn log_callbacks(&self) -> Result<NativeLogCallbacks, ReadError> {
        if self.table.descriptor.capabilities & NG_CAPABILITY_LOG != NG_CAPABILITY_LOG {
            return Err(ReadError::Descriptor("missing log capability"));
        }
        let set_log_sink = self
            .table
            .set_log_sink
            .ok_or(ReadError::Required("log sink callback"))?;
        let set_max_level = self
            .table
            .set_max_log_level
            .ok_or(ReadError::Required("log level callback"))?;
        self.image.verify_address(set_log_sink as *const c_void)?;
        self.image.verify_address(set_max_level as *const c_void)?;
        let poll_retirement = self
            .table
            .poll_log_retirement
            .ok_or(ReadError::Required("log retirement callback"))?;
        self.image
            .verify_address(poll_retirement as *const c_void)?;
        Ok(NativeLogCallbacks {
            set_log_sink,
            set_max_level,
            poll_retirement,
        })
    }

    pub(crate) fn factory_callbacks(&self) -> Result<FactoryCallbacks, ReadError> {
        let required = NG_CAPABILITY_FACTORY
            | NG_CAPABILITY_OPERATIONS
            | NG_CAPABILITY_FACTORY_MANIFEST
            | NG_CAPABILITY_OBSERVATION;
        if self.table.descriptor.capabilities & required != required {
            return Err(ReadError::Descriptor(
                "missing factory or operation capability",
            ));
        }
        let create = self
            .table
            .create_factory
            .ok_or(ReadError::Required("factory creation callback"))?;
        let release = self
            .table
            .release_factory
            .ok_or(ReadError::Required("factory release callback"))?;
        self.image.verify_address(create as *const c_void)?;
        self.image.verify_address(release as *const c_void)?;
        let start = match (
            self.table.descriptor.kind,
            self.table.start_factory_operation,
        ) {
            (NG_PLUGIN_NORTHWARD, Some(start)) => {
                self.image.verify_address(start as *const c_void)?;
                Some(start)
            }
            (NG_PLUGIN_SOUTHWARD, None) => None,
            _ => return Err(ReadError::Descriptor("invalid factory operation callback")),
        };
        let cancel = self
            .table
            .cancel_operation
            .ok_or(ReadError::Required("operation cancel callback"))?;
        let release_operation = self
            .table
            .release_operation
            .ok_or(ReadError::Required("operation release callback"))?;
        let release_object = self
            .table
            .release_object
            .ok_or(ReadError::Required("object release callback"))?;
        let capability = CapabilityCallbacks {
            invoke: self
                .table
                .invoke_capability
                .ok_or(ReadError::Required("capability invocation callback"))?,
            body: self
                .table
                .borrow_capability_reply
                .ok_or(ReadError::Required("capability immutable reply callback"))?,
        };
        self.image
            .verify_address(capability.invoke as *const c_void)?;
        self.image
            .verify_address(capability.body as *const c_void)?;
        self.image.verify_address(cancel as *const c_void)?;
        self.image
            .verify_address(release_operation as *const c_void)?;
        self.image.verify_address(release_object as *const c_void)?;
        let visit_capabilities = self
            .table
            .visit_factory_capabilities
            .ok_or(ReadError::Required("factory capability visitor"))?;
        self.image
            .verify_address(visit_capabilities as *const c_void)?;
        let (create_northward, run_northward) = if self.table.descriptor.kind == NG_PLUGIN_NORTHWARD
        {
            if self.table.descriptor.capabilities & NG_CAPABILITY_NORTHWARD_INSTANCE == 0 {
                return Err(ReadError::Descriptor(
                    "missing northward instance capability",
                ));
            }
            let callback = self
                .table
                .create_northward_instance
                .ok_or(ReadError::Required("northward instance creation callback"))?;
            self.image.verify_address(callback as *const c_void)?;
            let run = self
                .table
                .start_northward_operation
                .ok_or(ReadError::Required("northward operation callback"))?;
            self.image.verify_address(run as *const c_void)?;
            (Some(callback), Some(run))
        } else {
            if self.table.create_northward_instance.is_some()
                || self.table.start_northward_operation.is_some()
            {
                return Err(ReadError::Descriptor(
                    "unexpected northward instance callback",
                ));
            }
            (None, None)
        };
        let (
            create_southward,
            run_southward,
            southward_schedule,
            southward_session_capabilities,
            collection,
            control_binding,
            start_control,
        ) =
            if self.table.descriptor.kind == NG_PLUGIN_SOUTHWARD {
                if self.table.descriptor.capabilities & NG_CAPABILITY_SOUTHWARD_INSTANCE == 0 {
                    return Err(ReadError::Descriptor(
                        "missing southward instance capability",
                    ));
                }
                let callback = self
                    .table
                    .create_southward_instance
                    .ok_or(ReadError::Required("southward instance creation callback"))?;
                self.image.verify_address(callback as *const c_void)?;
                let run = self
                    .table
                    .start_southward_operation
                    .ok_or(ReadError::Required("southward operation callback"))?;
                self.image.verify_address(run as *const c_void)?;
                let schedule = self.table.southward_schedule.ok_or(ReadError::Required(
                    "southward collection schedule callback",
                ))?;
                self.image.verify_address(schedule as *const c_void)?;
                let session_capabilities =
                    self.table
                        .southward_session_capabilities
                        .ok_or(ReadError::Required(
                            "southward session capabilities callback",
                        ))?;
                self.image
                    .verify_address(session_capabilities as *const c_void)?;
                let collection =
                    CollectionCallbacks {
                        prepare: self.table.prepare_southward_collection.ok_or(
                            ReadError::Required("southward collection preparation callback"),
                        )?,
                        start: self
                            .table
                            .start_southward_collection
                            .ok_or(ReadError::Required(
                                "southward collection operation callback",
                            ))?,
                        visit: self
                            .table
                            .visit_collection
                            .ok_or(ReadError::Required("southward collection outcome callback"))?,
                    };
                for address in [
                    collection.prepare as *const c_void,
                    collection.start as *const c_void,
                    collection.visit as *const c_void,
                ] {
                    self.image.verify_address(address)?;
                }
                let control = self
                    .table
                    .resolve_southward_control
                    .ok_or(ReadError::Required(
                        "southward physical control binding callback",
                    ))?;
                self.image.verify_address(control as *const c_void)?;
                let execute = self
                    .table
                    .start_southward_control
                    .ok_or(ReadError::Required("southward control execution callback"))?;
                self.image.verify_address(execute as *const c_void)?;
                (
                    Some(callback),
                    Some(run),
                    Some(schedule),
                    Some(session_capabilities),
                    Some(collection),
                    Some(control),
                    Some(execute),
                )
            } else {
                if self.table.create_southward_instance.is_some()
                    || self.table.start_southward_operation.is_some()
                    || self.table.southward_schedule.is_some()
                    || self.table.southward_session_capabilities.is_some()
                    || self.table.prepare_southward_collection.is_some()
                    || self.table.start_southward_collection.is_some()
                    || self.table.visit_collection.is_some()
                    || self.table.resolve_southward_control.is_some()
                    || self.table.start_southward_control.is_some()
                {
                    return Err(ReadError::Descriptor(
                        "unexpected southward instance callback",
                    ));
                }
                (None, None, None, None, None, None, None)
            };
        let preparation = match (
            self.table.descriptor.kind,
            self.table.southward_preparation_bytes,
        ) {
            (NG_PLUGIN_SOUTHWARD, Some(callback)) => {
                self.image.verify_address(callback as *const c_void)?;
                Some(callback)
            }
            (NG_PLUGIN_NORTHWARD, None) => None,
            _ => {
                return Err(ReadError::Descriptor(
                    "invalid southward material measurement callback",
                ))
            }
        };
        let material = match (
            self.table.descriptor.kind,
            self.table.start_southward_material,
            self.table.retained_material_bytes,
        ) {
            (NG_PLUGIN_SOUTHWARD, Some(start), Some(retained)) => {
                self.image.verify_address(start as *const c_void)?;
                self.image.verify_address(retained as *const c_void)?;
                Some(MaterialCallbacks { start, retained })
            }
            (NG_PLUGIN_NORTHWARD, None, None) => None,
            _ => {
                return Err(ReadError::Descriptor(
                    "invalid southward material operation callbacks",
                ))
            }
        };
        let commissioning = match (
            self.table.descriptor.kind,
            self.table.commissioning_features,
            self.table.start_commissioning,
            self.table.extend_southward_reads,
        ) {
            (NG_PLUGIN_SOUTHWARD, Some(features), Some(start), Some(extend)) => {
                self.image.verify_address(features as *const c_void)?;
                self.image.verify_address(start as *const c_void)?;
                self.image.verify_address(extend as *const c_void)?;
                Some(CommissioningCallbacks {
                    features,
                    start,
                    extend,
                })
            }
            (NG_PLUGIN_NORTHWARD, None, None, None) => None,
            _ => {
                return Err(ReadError::Descriptor(
                    "invalid commissioning callback roles",
                ))
            }
        };
        let project_driver_properties = match (
            self.table.descriptor.kind,
            self.table.project_driver_properties,
        ) {
            (NG_PLUGIN_SOUTHWARD, Some(project)) => {
                self.image.verify_address(project as *const c_void)?;
                Some(project)
            }
            (NG_PLUGIN_NORTHWARD, None) => None,
            _ => {
                return Err(ReadError::Descriptor(
                    "invalid driver property projection callback",
                ))
            }
        };
        let convert_driver_model =
            match (self.table.descriptor.kind, self.table.convert_driver_model) {
                (NG_PLUGIN_SOUTHWARD, Some(convert)) => {
                    self.image.verify_address(convert as *const c_void)?;
                    Some(convert)
                }
                (NG_PLUGIN_NORTHWARD, None) => None,
                _ => {
                    return Err(ReadError::Descriptor(
                        "invalid synchronous model conversion callback",
                    ))
                }
            };
        let validate_driver_models = match (
            self.table.descriptor.kind,
            self.table.validate_driver_models,
        ) {
            (NG_PLUGIN_SOUTHWARD, Some(check)) => {
                self.image.verify_address(check as *const c_void)?;
                Some(check)
            }
            (_, None) => None,
            _ => {
                return Err(ReadError::Descriptor(
                    "invalid driver aggregate validation callback",
                ))
            }
        };
        Ok(FactoryCallbacks {
            validate_driver_models,
            create,
            release,
            visit_capabilities,
            preparation,
            project_driver_properties,
            convert_driver_model,
            operations: OperationCallbacks {
                start,
                cancel,
                release: release_operation,
                release_object,
                create_northward,
                create_southward,
                run_southward,
                southward_schedule,
                southward_session_capabilities,
                collection,
                control_binding,
                start_control,
                capability,
                commissioning,
                material,
                run_northward,
            },
        })
    }

    pub(crate) fn into_identity(self) -> PluginBuildIdentity {
        self.identity
    }

    pub(crate) fn metadata<Schemas: DeserializeOwned>(
        &self,
    ) -> Result<ArtifactMetadata<Schemas>, ReadError> {
        let callback = self
            .table
            .metadata
            .ok_or(ReadError::Required("metadata callback"))?;
        self.image.verify_address(callback as *const c_void)?;
        let mut state = Receive {
            limit: self.image.metadata_byte_limit(),
            result: None,
        };
        // SAFETY: The library only borrows the host receiver through the synchronous call.
        let status = unsafe {
            callback(NgMetadataReceiver {
                context: ptr::from_mut(&mut state).cast(),
                receive: Some(receive_metadata::<Schemas>),
            })
        };
        state.finish("metadata", status)
    }
}

struct Receive<T> {
    limit: u64,
    result: Option<Result<T, ReadError>>,
}

impl<T> Receive<T> {
    fn finish(self, name: &'static str, status: u32) -> Result<T, ReadError> {
        match (status, self.result) {
            (_, Some(Err(error))) => Err(error),
            (NG_STATUS_OK, Some(Ok(value))) => Ok(value),
            (status, _) => Err(ReadError::Status { name, status }),
        }
    }
}

unsafe extern "C" fn receive_identity(
    context: *mut c_void,
    data: *const NgPluginIdentityV5,
) -> u32 {
    // SAFETY: ArtifactApi::read_identity supplies this exact receiver state and a synchronous reply.
    let decoder = |view: &NgPluginIdentityV5, limit| unsafe { decode_identity(view, limit) };
    // SAFETY: The caller lends the reply buffers and exclusive decoder until this callback returns.
    unsafe { accept_reply(context, data, decoder) }
}

unsafe extern "C" fn receive_metadata<Schemas: DeserializeOwned>(
    context: *mut c_void,
    data: *const NgPluginMetadataV5,
) -> u32 {
    // SAFETY: ArtifactApi::metadata supplies this exact receiver state and a synchronous reply.
    let decoder =
        |view: &NgPluginMetadataV5, limit| unsafe { decode_metadata::<Schemas>(view, limit) };
    // SAFETY: The original receiver and decoder remain live for the synchronous reply.
    unsafe { accept_reply(context, data, decoder) }
}

unsafe fn accept_reply<View, T>(
    context: *mut c_void,
    data: *const View,
    decode: impl FnOnce(&View, u64) -> Result<T, ReadError>,
) -> u32 {
    let state = context.cast::<Receive<T>>();
    if state.is_null() || !state.is_aligned() || data.is_null() || !data.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The ABI grants one exclusive call-scoped use of the original host state.
    let state = unsafe { &mut *state };
    if state.result.is_some() {
        state.result = Some(Err(ReadError::DuplicateReply));
        return NG_STATUS_PLUGIN_FAILURE;
    }
    // SAFETY: The trusted artifact keeps the reply alive through its synchronous callback.
    let result = catch_unwind(AssertUnwindSafe(|| decode(unsafe { &*data }, state.limit)));
    state.result = Some(result.unwrap_or(Err(ReadError::ReceiverPanic)));
    if matches!(state.result, Some(Ok(_))) {
        NG_STATUS_OK
    } else {
        NG_STATUS_PLUGIN_FAILURE
    }
}

unsafe fn bytes<'call>(
    field: &'static str,
    value: &'call NgByteSlice,
    limit: u64,
) -> Result<Option<&'call [u8]>, ReadError> {
    if value.data.is_null() {
        return if value.len == 0 {
            Ok(None)
        } else {
            Err(ReadError::Invalid(field))
        };
    }
    if value.len > limit || value.len > isize::MAX as u64 {
        return Err(ReadError::Limit { field, limit });
    }
    // SAFETY: The ABI guarantees readable borrowed bytes until the receiver returns.
    let source = unsafe { slice::from_raw_parts(value.data, value.len as usize) };
    Ok(Some(source))
}

unsafe fn strict_text(
    field: &'static str,
    value: &NgByteSlice,
    limit: u64,
) -> Result<String, ReadError> {
    // SAFETY: The caller lends the complete field and bytes checks its declared bound.
    let data = unsafe { bytes(field, value, limit) }?.ok_or(ReadError::Required(field))?;
    str::from_utf8(data)
        .map(str::to_owned)
        .map_err(|_| PluginIdentityError::InvalidField(field.into()).into())
}

unsafe fn decode_identity(
    data: &NgPluginIdentityV5,
    limit: u64,
) -> Result<PluginBuildIdentity, ReadError> {
    // SAFETY: The descriptor owns the boot text throughout this synchronous identity check.
    let boot = unsafe { strict_text("boot_contract", &data.boot_contract, limit) }?;
    if boot != SDK_BOOT_CONTRACT {
        return Err(PluginIdentityError::BootContract {
            plugin: boot,
            host: SDK_BOOT_CONTRACT.into(),
        }
        .into());
    }
    // SAFETY: The same retained descriptor backs the SDK version bytes.
    let sdk = unsafe { strict_text("sdk_version", &data.sdk_version, limit) }?;
    if sdk != SDK_VERSION {
        return Err(PluginIdentityError::SdkVersion {
            plugin: sdk,
            host: SDK_VERSION.into(),
        }
        .into());
    }
    let identity = PluginBuildIdentity {
        boot_contract: boot,
        sdk_version: sdk,
        // SAFETY: The descriptor remains borrowed until the build identifier has been copied.
        build_id: unsafe { strict_text("build_id", &data.build_id, limit) }?,
    };
    identity.validate()?;
    Ok(identity)
}

unsafe fn label(field: &'static str, value: &NgByteSlice, limit: u64) -> Result<String, ReadError> {
    // SAFETY: The incoming field storage remains live until the owned label has been constructed.
    let source = unsafe { bytes(field, value, limit) }?.ok_or(ReadError::Required(field))?;
    Ok(String::from_utf8_lossy(source).into_owned())
}

unsafe fn decode_metadata<Schemas: DeserializeOwned>(
    data: &NgPluginMetadataV5,
    limit: u64,
) -> Result<ArtifactMetadata<Schemas>, ReadError> {
    // SAFETY: The borrowed descriptor holds the component type through the label copy.
    let component_type = unsafe { label("type", &data.component_type, limit) }?;
    // SAFETY: The descriptor retains the name bytes until the copy completes.
    let name = unsafe { label("name", &data.name, limit) }?;
    // SAFETY: The optional description refers to the same live descriptor storage.
    let description = unsafe { bytes("description", &data.description, limit) }?
        .map(|text| String::from_utf8_lossy(text).into_owned());
    // SAFETY: The descriptor retains the version bytes for the duration of this call.
    let version = unsafe { label("version", &data.version, limit) }?;
    // SAFETY: The descriptor owns the bounded schema payload until parsing finishes.
    let json = unsafe { bytes("schemas_json", &data.schemas_json, limit) }?
        .filter(|source| !source.is_empty())
        .ok_or(ReadError::Required("schemas_json"))?;
    let schemas = serde_json::from_slice(json).map_err(ReadError::Json)?;
    Ok(ArtifactMetadata {
        component_type,
        name,
        description,
        version,
        schemas,
    })
}
