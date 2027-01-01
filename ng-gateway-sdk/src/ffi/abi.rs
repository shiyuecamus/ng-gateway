//! Fixed-layout types for the Gateway native artifact entry point.

#[cfg(target_pointer_width = "64")]
use core::mem::{align_of, offset_of, size_of};
use core::{array::TryFromSliceError, ffi::c_void, mem, ptr};
use std::borrow::Cow;

pub const NG_ABI_MAJOR: u16 = 5;
pub const NG_ABI_MINOR: u16 = 0;
pub const NG_SDK_CONTRACT_MAJOR: u16 = 0;
pub const NG_SDK_CONTRACT_MINOR: u16 = 7;
pub const NG_SDK_CONTRACT_PATCH: u16 = 0;
pub const NG_NORTHWARD_ENCODING_CANONICAL_BINARY: u32 = 1;

pub const NG_PLUGIN_SOUTHWARD: u32 = 1;
pub const NG_PLUGIN_NORTHWARD: u32 = 2;
pub const NG_PLATFORM_LINUX_X86_64: u32 = 1;
pub const NG_PLATFORM_LINUX_AARCH64: u32 = 2;
pub const NG_PLATFORM_MACOS_X86_64: u32 = 3;
pub const NG_PLATFORM_MACOS_AARCH64: u32 = 4;
pub const NG_CAPABILITY_METADATA: u64 = 1;
pub const NG_CAPABILITY_LOG: u64 = 2;
pub const NG_CAPABILITY_FACTORY: u64 = 4;
pub const NG_CAPABILITY_OPERATIONS: u64 = 8;
pub const NG_CAPABILITY_NORTHWARD_INSTANCE: u64 = 16;
pub const NG_CAPABILITY_FACTORY_MANIFEST: u64 = 32;
pub const NG_CAPABILITY_SOUTHWARD_INSTANCE: u64 = 64;
pub const NG_CAPABILITY_OBSERVATION: u64 = 128;
pub const NG_CAPABILITY_MAX_DEFINITIONS: usize = 16;
pub const NG_CAPABILITY_OS_WINDOWS: u8 = 1;
pub const NG_CAPABILITY_OS_LINUX: u8 = 2;
pub const NG_CAPABILITY_OS_MACOS: u8 = 3;
pub const NG_CAPABILITY_REQUIRES_READY: u32 = 1;

pub const NG_STATUS_OK: u32 = 0;
pub const NG_STATUS_INVALID_BUFFER: u32 = 1;
pub const NG_STATUS_PLUGIN_FAILURE: u32 = 2;
pub const NG_STATUS_RESOURCE_LIMIT: u32 = 3;
pub const NG_STATUS_RESOURCE_RETIRED: u32 = 4;
pub const NG_STATUS_BUSY: u32 = 5;
pub const NG_STATUS_NATIVE_IO: u32 = 6;
pub const NG_STATUS_CANCELLED: u32 = 7;
pub const NG_STATUS_CONFIGURATION: u32 = 8;
pub const NG_STATUS_EXPIRED: u32 = 9;
pub const NG_STATUS_SHUTDOWN_INCOMPLETE: u32 = 11;
pub const NG_STATUS_DELIVERY_DISCONNECTED: u32 = 12;
pub const NG_STATUS_DELIVERY_PAYLOAD: u32 = 13;
pub const NG_STATUS_DELIVERY_TRANSIENT: u32 = 14;
pub const NG_STATUS_DELIVERY_CAPACITY_INPUT: u32 = 15;
pub const NG_STATUS_DELIVERY_CAPACITY_OTHER: u32 = 16;
pub const NG_STATUS_SAMPLE_INACTIVE: u32 = 17;
pub const NG_STATUS_SAMPLE_UNAVAILABLE: u32 = 18;
pub const NG_STATUS_SAMPLE_RETIREMENT_UNCONFIRMED: u32 = 19;
pub const NG_STATUS_SAMPLE_REVISION_EXHAUSTED: u32 = 20;
pub const NG_STATUS_SAMPLE_UNREGISTERED_DEVICE: u32 = 21;
pub const NG_STATUS_SAMPLE_UNREGISTERED_POINT: u32 = 22;
pub const NG_STATUS_SAMPLE_INVALID: u32 = 23;
pub const NG_STATUS_SAMPLE_TYPE_MISMATCH: u32 = 24;
pub const NG_STATUS_SAMPLE_UNSUPPORTED: u32 = 25;
pub const NG_STATUS_SAMPLE_CAPACITY: u32 = 26;
pub const NG_STATUS_SAMPLE_ADMISSION_EXPIRED: u32 = 27;
pub const NG_STATUS_SAMPLE_MISSING_BASELINE: u32 = 28;
pub const NG_STATUS_REVOCATION_VALIDATION: u32 = 29;
pub const NG_STATUS_REVOCATION_CAPACITY: u32 = 30;
pub const NG_STATUS_ETHERNET_STATE: u32 = 31;
pub const NG_STATUS_CONTROL_AUTHORITY_REVOKED: u32 = 32;
pub const NG_STATUS_CONTROL_STATE: u32 = 33;
pub const NG_STATUS_CAPABILITY_UNSUPPORTED: u32 = 34;
/// The delivery was too large and the receiver performed no external operation.
pub const NG_STATUS_DELIVERY_UNSENT_TOO_LARGE: u32 = 35;
/// The effect may have occurred. The host must not schedule a blind retry.
pub const NG_STATUS_DELIVERY_UNKNOWN: u32 = 36;
pub const NG_ETHERNET_CAPTURE_LEASE: u32 = 1;
pub const NG_ETHERNET_RUNTIME_LEASE: u32 = 2;
pub const NG_REVOCATION_ADMIT: u32 = 1;
pub const NG_CRL_GENERATION_SIZE: usize = 104;
pub const NG_SAMPLE_TELEMETRY_BATCH: u32 = 1;
pub const NG_SAMPLE_ATTRIBUTE_BATCH: u32 = 2;
pub const NG_SAMPLE_WORK_RESERVE: u32 = 1;
pub const NG_SAMPLE_WORK_ROLLBACK: u32 = 2;
pub const NG_SAMPLE_WORK_ATTACHED: u32 = 1;

pub const NG_FACTORY_DEBUG: u32 = 1;
pub const NG_FACTORY_CONVERT_CONFIG: u32 = 1;
pub const NG_FACTORY_VALIDATE_TRANSITION: u32 = 2;
pub const NG_FACTORY_CREATE_NORTHWARD: u32 = 3;
pub const NG_FACTORY_CONVERT_DEVICE: u32 = 4;
pub const NG_FACTORY_CONVERT_POINT: u32 = 5;
pub const NG_FACTORY_CONVERT_ACTION: u32 = 6;
pub const NG_FACTORY_CREATE_SOUTHWARD: u32 = 7;
pub const NG_FACTORY_PREPARE_MATERIAL: u32 = 8;
pub const NG_FACTORY_VERIFY_MATERIAL: u32 = 9;
/// Allocate a dormant job. Network I/O is forbidden until the host accepts it.
pub const NG_FACTORY_COMMISSIONING_SESSION: u32 = 10;
/// Run one typed operation on a retained engineering session.
pub const NG_FACTORY_COMMISSIONING_COMMAND: u32 = 11;
pub const NG_NORTHWARD_START: u32 = 1;
pub const NG_NORTHWARD_STOP: u32 = 2;
/// Starts one operation owning both admission and its independent transport completion.
pub const NG_NORTHWARD_DELIVER: u32 = 3;
pub const NG_SOUTHWARD_START: u32 = 1;
pub const NG_SOUTHWARD_STOP: u32 = 2;
pub const NG_SOUTHWARD_COLLECT: u32 = 3;
pub const NG_SOUTHWARD_EXECUTE_CONTROL: u32 = 4;
pub const NG_COLLECTION_OBSERVED: u32 = 1;
pub const NG_COLLECTION_UNAVAILABLE: u32 = 2;
pub const NG_COLLECTION_MISSING: u32 = 3;
pub const NG_CONTROL_CLAIM_OBJECT: u32 = 1;
pub const NG_CONTROL_CLAIM_RANGE: u32 = 2;
pub const NG_CONTROL_CLAIM_WHOLE: u32 = 3;
pub const NG_CONTROL_REQUIRES_TERMINATION: u32 = 1;
pub const NG_CONTROL_REQUIRES_RELEASE: u32 = 2;
pub const NG_CONTROL_BINDING_DIAGNOSTIC_BYTES: usize = 256;
pub const NG_CONTROL_PROGRESS_PREFLIGHT: u32 = 1;
pub const NG_CONTROL_DISPATCH_PARAMETER_WRITE: u32 = 2;
pub const NG_CONTROL_DISPATCH_ACTION: u32 = 3;
pub const NG_CONTROL_DISPATCH_SELECT: u32 = 4;
pub const NG_CONTROL_DISPATCH_SELECT_WITH_VALUE: u32 = 5;
pub const NG_CONTROL_DISPATCH_OPERATE: u32 = 6;
pub const NG_CONTROL_DISPATCH_CANCEL: u32 = 7;
pub const NG_CONTROL_PROGRESS_SELECTED: u32 = 8;
pub const NG_CONTROL_PROGRESS_AWAITING_TERMINATION: u32 = 9;
pub const NG_CONTROL_TERMINATION_SUCCEEDED: u32 = 10;
pub const NG_CONTROL_TERMINATION_REJECTED: u32 = 11;
pub const NG_CONTROL_TERMINATION_PARTIAL: u32 = 12;
pub const NG_CONTROL_PROGRESS_RELEASE_PENDING: u32 = 13;
pub const NG_CONTROL_PROGRESS_SELECTION_RELEASED: u32 = 14;
pub const NG_CONTROL_PROGRESS_SELECTION_CANCELLED: u32 = 15;
pub const NG_TRANSPORT_BYTES_IN: u32 = 1;
pub const NG_TRANSPORT_BYTES_OUT: u32 = 2;
pub const NG_SCALAR_BOOLEAN: i16 = 0;
pub const NG_SCALAR_I8: i16 = 1;
pub const NG_SCALAR_U8: i16 = 2;
pub const NG_SCALAR_I16: i16 = 3;
pub const NG_SCALAR_U16: i16 = 4;
pub const NG_SCALAR_I32: i16 = 5;
pub const NG_SCALAR_U32: i16 = 6;
pub const NG_SCALAR_I64: i16 = 7;
pub const NG_SCALAR_U64: i16 = 8;
pub const NG_SCALAR_F32: i16 = 9;
pub const NG_SCALAR_F64: i16 = 10;
pub const NG_SCALAR_TEXT: i16 = 11;
pub const NG_SCALAR_BINARY: i16 = 12;
pub const NG_SCALAR_TIMESTAMP: i16 = 13;
pub const NG_SCALAR_I128: i16 = 14;
pub const NG_SAMPLE_NO_VALUE: i16 = -1;
pub const NG_SAMPLE_QUALITY_UNKNOWN: u8 = 0;
pub const NG_SAMPLE_QUALITY_GOOD: u8 = 1;
pub const NG_SAMPLE_QUALITY_QUESTIONABLE: u8 = 2;
pub const NG_SAMPLE_QUALITY_INVALID: u8 = 3;
pub const NG_SAMPLE_FRESHNESS_UNKNOWN: u8 = 0;
pub const NG_SAMPLE_FRESHNESS_CURRENT: u8 = 1;
pub const NG_SAMPLE_FRESHNESS_RECOVERING: u8 = 2;
pub const NG_SAMPLE_FRESHNESS_STALE: u8 = 3;
pub const NG_SAMPLE_OBSERVATION: u8 = 1;
pub const NG_SAMPLE_FRESHNESS_UPDATE: u8 = 2;
pub const NG_SAMPLE_SOURCE_GAP: u8 = 3;
pub const NG_SAMPLE_TIME_NOT_OBSERVED: u8 = 0;
pub const NG_SAMPLE_TIME_NOT_PROVIDED: u8 = 1;
pub const NG_SAMPLE_TIME_NOT_BOUND: u8 = 2;
pub const NG_SAMPLE_TIME_PARTIAL: u8 = 3;
pub const NG_SAMPLE_TIME_UNINTERPRETED: u8 = 4;
pub const NG_SAMPLE_TIME_INVALID: u8 = 5;
pub const NG_SAMPLE_TIME_PROVIDED: u8 = 6;
pub const NG_SAMPLE_PROTOCOL_TIME_ABSENT: u8 = 0;
pub const NG_SAMPLE_PROTOCOL_TIME_UPSTREAM: u8 = 1;
pub const NG_SAMPLE_PROTOCOL_TIME_REPORT: u8 = 2;
pub const NG_SAMPLE_PROTOCOL_TIME_DATASET: u8 = 3;
pub const NG_SAMPLE_OPTION_UNKNOWN: u8 = 0;
pub const NG_SAMPLE_OPTION_FALSE: u8 = 1;
pub const NG_SAMPLE_OPTION_TRUE: u8 = 2;
pub const NG_SAMPLE_CLOCK_PRESENT: u8 = 1;
pub const NG_SAMPLE_CLOCK_ACCURACY: u8 = 2;
pub const NG_SAMPLE_ORIGIN_CONFIG: u32 = 1;
pub const NG_SAMPLE_ORIGIN_SESSION: u32 = 2;
pub const NG_SAMPLE_ORIGIN_SOURCE: u32 = 4;
pub const NG_PATCH_SOURCE_QUALITY: u32 = 1;
pub const NG_PATCH_TIME_UNCHANGED: u8 = 0;
pub const NG_PATCH_TIME_PROVIDED: u8 = 1;
pub const NG_PATCH_TIME_UNAVAILABLE: u8 = 2;
pub const NG_DELIVERY_TRANSPORT_FLUSHED: u8 = 1;
pub const NG_DELIVERY_BROKER_ACKNOWLEDGED: u8 = 2;
pub const NG_DELIVERY_APPLIED_LOCALLY: u8 = 3;
pub const NG_DELIVERY_NOT_APPLICABLE: u8 = 4;
pub const NG_DELIVERY_RECEIPT_SIZE: usize = 17;
pub const NG_HOST_EXTENSION_EXECUTE: u32 = 1;
pub const NG_OBSERVER_STATE: u32 = 1;
pub const NG_OBSERVER_FAILURE: u32 = 2;
pub const NG_OBSERVER_BACKOFF: u32 = 3;
pub const NG_POINT_BY_ID: u32 = 1;
pub const NG_POINT_BY_PATH: u32 = 2;
pub const NG_POINT_LIST: u32 = 3;
pub const NG_POINT_MIN: u32 = 1;
pub const NG_POINT_MAX: u32 = 2;
pub const NG_POINT_SCALE: u32 = 4;
pub const NG_POINT_OFFSET: u32 = 8;
pub const NG_POINT_NEGATE: u32 = 16;
pub const NG_SCOPE_APP: u32 = 1;
pub const NG_SCOPE_ALL: u32 = 2;
pub const NG_POINT_CHANGE_BATCH: u32 = 3;
pub const NG_POINT_CHANGE_RESCAN: u32 = 4;
pub const NG_SUBSCRIBE_SCOPE: u32 = 1;
pub const NG_SUBSCRIBE_POINTS: u32 = 2;
pub const NG_HOST_NORTHWARD_SUBMIT: u32 = 1;
pub const NG_HOST_NORTHWARD_RESERVE: u32 = 2;
pub const NG_INGRESS_RECEIPT_SIZE: usize = 17;
pub const NG_INGRESS_QUEUED: u8 = 1;
pub const NG_INGRESS_REGISTERED: u8 = 2;
pub const NG_INGRESS_REJECTED: u8 = 3;
pub const NG_INGRESS_INVALID_PAYLOAD: u8 = 4;
pub const NG_INGRESS_UNKNOWN: u8 = 5;
pub const NG_INGRESS_UNAVAILABLE: u8 = 6;
pub const NG_OBJECT_NONE: u32 = 0;
pub const NG_OBJECT_DRIVER_CHANNEL: u32 = 1;
pub const NG_OBJECT_PLUGIN_CONFIG: u32 = 2;
pub const NG_OBJECT_INGRESS_RESERVATION: u32 = 3;
pub const NG_OBJECT_NORTHWARD_INSTANCE: u32 = 4;
pub const NG_OBJECT_DRIVER_DEVICE: u32 = 6;
pub const NG_OBJECT_DRIVER_POINT: u32 = 7;
pub const NG_OBJECT_DRIVER_ACTION: u32 = 8;
pub const NG_OBJECT_SOUTHWARD_INSTANCE: u32 = 9;
pub const NG_OBJECT_COLLECTION_PLAN: u32 = 10;
pub const NG_OBJECT_COLLECTION_OUTCOME: u32 = 11;
pub const NG_OBJECT_CAPABILITY_REPLY: u32 = 12;
pub const NG_OBJECT_ENGINEERING_ORIGINAL: u32 = 13;
pub const NG_OBJECT_PREPARED_MATERIAL: u32 = 14;
pub const NG_OBJECT_ENGINEERING_ARTIFACT: u32 = 15;
pub const NG_OBJECT_ENGINEERING_COMPILATION: u32 = 16;
pub const NG_OBJECT_ENGINEERING_MODEL_INPUT: u32 = 17;
/// Installation-local, generation-fenced engineering session.
pub const NG_OBJECT_COMMISSIONING_SESSION: u32 = 18;
pub const NG_CAPABILITY_INVOKE: u32 = 1;
pub const NG_ENGINEERING_READ_ORIGINAL: u32 = 1;
pub const NG_ENGINEERING_COMPILE: u32 = 2;
pub const NG_ENGINEERING_READ_MODEL_INPUT: u32 = 3;
pub const NG_ORIGINAL_DOCUMENT: u32 = 1;
pub const NG_ORIGINAL_SCL: u32 = 2;
pub const NG_ORIGINAL_NSD: u32 = 3;
pub const NG_ORIGINAL_MMS: u32 = 4;
/// An independently identified association in an uncommitted draft.
pub const NG_ORIGINAL_DRAFT_MMS: u32 = 5;
pub const NG_ORIGINAL_MMS_DECLARATION_PRESENT: u32 = 1;
pub const NG_ORIGINAL_NSD_DATA: u32 = 1;
pub const NG_ORIGINAL_NSD_SERVICE: u32 = 2;
pub const NG_ORIGINAL_NSD_APPLICABILITY: u32 = 3;

/// SDK contract checked independently of the native ABI version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct NgSdkContract {
    pub major: u16,
    pub minor: u16,
    pub patch: u16,
    pub reserved: u16,
}

impl NgSdkContract {
    pub const CURRENT: Self = Self {
        major: NG_SDK_CONTRACT_MAJOR,
        minor: NG_SDK_CONTRACT_MINOR,
        patch: NG_SDK_CONTRACT_PATCH,
        reserved: 0,
    };
}

/// Fixed prefix returned before any plugin callbacks are invoked.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct NgPluginDescriptor {
    pub struct_size: u32,
    pub abi_major: u16,
    pub abi_minor: u16,
    pub sdk: NgSdkContract,
    pub platform: u32,
    pub kind: u32,
    pub capabilities: u64,
    pub abi_fingerprint: [u8; 32],
}

impl NgPluginDescriptor {
    /// Bind the descriptor to one role and generated ABI contract.
    pub const fn new(kind: u32, abi_fingerprint: [u8; 32]) -> Self {
        Self {
            struct_size: mem::size_of::<Self>() as u32,
            abi_major: NG_ABI_MAJOR,
            abi_minor: NG_ABI_MINOR,
            sdk: NgSdkContract::CURRENT,
            platform: platform(),
            kind,
            capabilities: NG_CAPABILITY_METADATA,
            abi_fingerprint,
        }
    }
}

/// Platform of the native code compiling the descriptor.
pub const fn platform() -> u32 {
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        NG_PLATFORM_LINUX_X86_64
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        NG_PLATFORM_LINUX_AARCH64
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        NG_PLATFORM_MACOS_X86_64
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        NG_PLATFORM_MACOS_AARCH64
    } else {
        0
    }
}

/// Bytes borrowed from the same mapped plugin during a synchronous query.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct NgByteSlice {
    pub data: *const u8,
    pub len: u64,
}

/// One typed value borrowed for a synchronous call. Numbers use little-endian
/// bytes with zero padding. Text and binary use the borrowed slice and zero inline bytes.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NgScalarValue {
    pub data_type: i16,
    pub reserved: [u8; 6],
    pub inline_bytes: [u8; 16],
    pub dynamic: NgByteSlice,
}

/// One optional absolute UTC observation, preserving the nanosecond field.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct NgSampleUtc {
    pub unix_seconds: i64,
    pub nanoseconds: u32,
    pub present: u32,
}

/// Optional original protocol evidence. The complete absence has zero fields.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NgSampleRawQuality {
    pub protocol: NgByteSlice,
    pub bytes: NgByteSlice,
    pub bit_len: u16,
    pub reserved: [u8; 6],
}

/// Normalized quality and its original source representation.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NgSampleSourceQuality {
    pub raw: NgSampleRawQuality,
    pub validity: u8,
    pub test: u8,
    pub reserved: [u8; 6],
}

/// Optional clock quality and its known, unknown, or false indications.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NgSampleClockQuality {
    pub raw: NgSampleRawQuality,
    pub flags: u8,
    pub validity: u8,
    pub clock_failure: u8,
    pub clock_not_synchronized: u8,
    pub leap_seconds_known: u8,
    pub summer_time: u8,
    pub substituted: u8,
    pub accuracy: u8,
}

/// Source identity and optional epochs independent of the host's admission fence.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NgSampleOrigin {
    pub source_id: NgByteSlice,
    pub config_epoch: u64,
    pub session_epoch: u64,
    pub source_epoch: u64,
    pub flags: u32,
    pub reserved: u32,
}

/// A complete sample. Dynamic fields are borrowed only during synchronous transfer.
#[repr(C)]
pub struct NgPointSample {
    pub point_id: i32,
    pub freshness: u8,
    pub update_kind: u8,
    pub source_time_status: u8,
    pub protocol_time_kind: u8,
    pub point_key: NgByteSlice,
    pub value: NgScalarValue,
    pub source_quality: NgSampleSourceQuality,
    pub clock_quality: NgSampleClockQuality,
    pub origin: NgSampleOrigin,
    pub source_time: NgSampleUtc,
    pub protocol_time: NgSampleUtc,
    pub received_time: NgSampleUtc,
    pub state_changed_at: NgSampleUtc,
}

/// Partial observation. Presence flags distinguish unchanged evidence from
/// an explicitly unavailable timestamp or explicitly unknown source quality.
#[repr(C)]
pub struct NgPointPatch {
    pub device_id: i32,
    pub point_id: i32,
    pub point_key: NgByteSlice,
    pub value: NgScalarValue,
    pub source_quality: NgSampleSourceQuality,
    pub clock_quality: NgSampleClockQuality,
    pub origin: NgSampleOrigin,
    pub source_time: NgSampleUtc,
    pub protocol_time: NgSampleUtc,
    pub received_time: NgSampleUtc,
    pub flags: u32,
    pub source_time_kind: u8,
    pub source_time_status: u8,
    pub protocol_time_kind: u8,
    pub reserved: u8,
}

impl NgByteSlice {
    /// An absent optional field has no address and zero length.
    pub const fn absent() -> Self {
        Self {
            data: ptr::null(),
            len: 0,
        }
    }

    /// Check the complete representation of an absent optional field.
    pub const fn is_absent(&self) -> bool {
        self.data.is_null() && self.len == 0
    }

    /// The owner must keep the original backing alive for the ABI borrow.
    pub const fn from_static(bytes: &'static [u8]) -> Self {
        Self {
            data: bytes.as_ptr(),
            len: bytes.len() as u64,
        }
    }
}

/// Build identity available before schema generation or runtime initialization.
#[repr(C)]
pub struct NgPluginIdentityV5 {
    pub boot_contract: NgByteSlice,
    pub sdk_version: NgByteSlice,
    pub build_id: NgByteSlice,
}

/// Metadata queried only after the host accepts the artifact identity.
#[repr(C)]
pub struct NgPluginMetadataV5 {
    pub version: NgByteSlice,
    pub component_type: NgByteSlice,
    pub name: NgByteSlice,
    pub description: NgByteSlice,
    pub schemas_json: NgByteSlice,
}

/// Host callback consuming the identity before the synchronous call returns.
#[repr(C)]
pub struct NgIdentityReceiver {
    pub context: *mut c_void,
    pub receive: Option<unsafe extern "C" fn(*mut c_void, *const NgPluginIdentityV5) -> u32>,
}

/// Host callback consuming metadata before the library retires its borrow.
#[repr(C)]
pub struct NgMetadataReceiver {
    pub context: *mut c_void,
    pub receive: Option<unsafe extern "C" fn(*mut c_void, *const NgPluginMetadataV5) -> u32>,
}

/// One definition borrowed only while delivering its synchronous visitor call.
#[repr(C)]
pub struct NgCapabilityDefinition {
    pub id: NgByteSlice,
    pub permission_scope: NgByteSlice,
    pub resource: NgByteSlice,
    pub resource_operation: NgByteSlice,
    pub request_schema: NgByteSlice,
    pub response_schema: NgByteSlice,
    pub max_request_bytes: u64,
    pub max_response_bytes: u64,
    pub timeout_ms: u64,
    pub platforms: [u8; 3],
    pub platform_count: u8,
    pub flags: u32,
}

/// Enumerate the exact installed factory definitions. An empty factory makes no visits.
#[repr(C)]
pub struct NgCapabilityVisitor {
    pub context: *mut c_void,
    pub visit: Option<unsafe extern "C" fn(*mut c_void, *const NgCapabilityDefinition) -> u32>,
}

/// Current aggregate accounting from the original host byte domain.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct NgBudgetUsage {
    pub limit: u64,
    pub used: u64,
}

/// Retained accounting callbacks for the original host byte domain.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct NgHostBudget {
    pub context: *mut c_void,
    pub generation: u64,
    pub retain_context: Option<unsafe extern "C" fn(*mut c_void) -> u32>,
    pub release_context: Option<unsafe extern "C" fn(*mut c_void) -> u32>,
    pub reserve: Option<unsafe extern "C" fn(*mut c_void, u64) -> u32>,
    pub relinquish: Option<unsafe extern "C" fn(*mut c_void, u64) -> u32>,
    pub usage: Option<unsafe extern "C" fn(*mut c_void) -> NgBudgetUsage>,
}

/// Applied host topology and retained accounting for one factory creation.
#[repr(C)]
pub struct NgFactoryBootstrap {
    pub budget: NgHostBudget,
    pub worker_threads: u32,
    pub max_blocking_threads: u32,
    pub flags: u32,
    pub reserved: u32,
    /// Absolute installation directory, borrowed for factory creation. Unix uses native path bytes.
    pub installation_root: NgByteSlice,
    /// Converted model storage retained through the last host or plugin handle.
    pub model_budget: NgHostBudget,
}

/// One plugin-owned factory. The creating table releases the opaque address.
pub type NgFactoryHandle = *mut c_void;

/// Caller storage for an owned handle or the original native I/O error number.
#[repr(C)]
pub struct NgFactoryResult {
    pub handle: NgFactoryHandle,
    pub os_error: i32,
    pub reserved: u32,
}

/// One accepted operation and its originating logical generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct NgOperationKey {
    pub id: u64,
    pub generation: u64,
}

/// An owner-side reference that remains live until its paired release.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct NgRetainedContext {
    pub context: *mut c_void,
    pub retain: Option<unsafe extern "C" fn(*mut c_void) -> u32>,
    pub release: Option<unsafe extern "C" fn(*mut c_void) -> u32>,
}

/// Immutable input backed by the retained allocation through actual consumption.
#[repr(C)]
pub struct NgOperationInput {
    pub owner: NgRetainedContext,
    pub bytes: NgByteSlice,
    pub objects: [NgNativeObject; 2],
}

/// Typed native-owned configuration. The issuing image alone releases its address.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct NgNativeObject {
    pub handle: *mut c_void,
    pub kind: u32,
    pub reserved: u32,
}

impl NgNativeObject {
    /// No ownership is offered with this result.
    pub const fn absent() -> Self {
        Self {
            handle: ptr::null_mut(),
            kind: NG_OBJECT_NONE,
            reserved: 0,
        }
    }

    /// Check an empty operand without borrowing the original image.
    pub const fn is_absent(&self) -> bool {
        self.handle.is_null() && self.kind == NG_OBJECT_NONE && self.reserved == 0
    }
}

/// Terminal outcome. Bytes are borrowed; an object transfers only when accepted.
#[repr(C)]
pub struct NgOperationOutcome {
    pub status: u32,
    pub reserved: u32,
    pub bytes: NgByteSlice,
    pub object: NgNativeObject,
}

/// The configured identity verified during conversion and property projection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct NgDriverModelIdentity {
    pub id: i32,
    pub parent_id: i32,
}

/// Borrow the exact converted identity and its complete common properties for this call.
#[repr(C)]
pub struct NgDriverPropertiesView {
    pub identity: NgDriverModelIdentity,
    pub properties: NgByteSlice,
    pub kind: u32,
    pub reserved: u32,
    pub parameter_count: u64,
}

/// The original host owns every copied field and any resulting admission.
#[repr(C)]
pub struct NgDriverPropertiesReceiver {
    pub context: *mut c_void,
    pub visit: Option<unsafe extern "C" fn(*mut c_void, *const NgDriverPropertiesView) -> u32>,
}

/// Pure synchronous conversion of one closed southward model input.
#[repr(C)]
pub struct NgDriverConversionRequest {
    pub opcode: u32,
    pub reserved: u32,
    pub input: NgByteSlice,
    pub decoding_bytes: u64,
    pub retained_bytes: u64,
}

/// Accept the issuing image's model only when the receiver acknowledges this exact view.
#[repr(C)]
pub struct NgDriverConversionResult {
    pub status: u32,
    pub reserved: u32,
    pub identity: NgDriverModelIdentity,
    pub object: NgNativeObject,
    pub diagnostic: NgByteSlice,
}

#[repr(C)]
pub struct NgDriverConversionReceiver {
    pub context: *mut c_void,
    pub accept: Option<unsafe extern "C" fn(*mut c_void, *const NgDriverConversionResult) -> u32>,
}

/// Retained host receipt for exactly one terminal completion.
#[repr(C)]
pub struct NgOperationReceiver {
    pub owner: NgRetainedContext,
    pub finish:
        Option<unsafe extern "C" fn(*mut c_void, NgOperationKey, NgOperationOutcome) -> u32>,
}

/// One native operation with its owned asynchronous lifetimes.
#[repr(C)]
pub struct NgOperationRequest {
    pub key: NgOperationKey,
    pub input: NgOperationInput,
    pub receiver: NgOperationReceiver,
    pub operation: u32,
    pub reserved: u32,
}

/// Plugin-owned cancellation permission for a single accepted operation.
pub type NgOperationHandle = *mut c_void;

/// An app-scoped extension store given to a retained native instance by the host.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct NgHostExtensionStore {
    pub owner: NgRetainedContext,
    pub generation: u64,
    pub start: Option<
        unsafe extern "C" fn(*mut c_void, NgOperationRequest, *mut NgOperationHandle) -> u32,
    >,
    pub cancel: Option<unsafe extern "C" fn(NgOperationHandle, NgOperationKey) -> u32>,
    pub acknowledge: Option<unsafe extern "C" fn(NgOperationHandle, NgOperationKey) -> u32>,
    pub release: Option<unsafe extern "C" fn(NgOperationHandle) -> u32>,
}

/// Scoped observer that consumes a borrowed supervision event in the original host.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct NgHostObserver {
    pub owner: NgRetainedContext,
    pub report: Option<unsafe extern "C" fn(*mut c_void, u32, NgByteSlice) -> u32>,
}

/// The original channel's transport counters. Reports borrow the retained owner.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct NgHostTransportMeter {
    pub owner: NgRetainedContext,
    pub add: Option<unsafe extern "C" fn(*mut c_void, u32, u64) -> u32>,
}

/// One exact configuration and connection association issued by the original channel.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct NgSampleGeneration {
    pub config_epoch: u64,
    pub session_epoch: u64,
}

/// Lifetime authority of the original channel's sample producer.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NgHostSampleGeneration {
    pub owner: NgRetainedContext,
    pub current: Option<unsafe extern "C" fn(*mut c_void, *mut NgSampleGeneration) -> u32>,
    pub retire: Option<unsafe extern "C" fn(*mut c_void, NgSampleGeneration) -> u32>,
}

/// The original source's device and point groups. Only the actual sample
/// fields enter the latest-state owner; presentation labels belong to the host.
#[repr(C)]
pub struct NgSampleBatchEnvelope {
    pub device_id: i32,
    pub kind: u32,
    pub point_counts: [u64; 3],
}

/// A synchronous borrowed source. Each output record is exclusively owned by
/// the host until the callback returns, with dynamic fields valid through accept.
#[repr(C)]
pub struct NgSampleBatchSource {
    pub context: *const c_void,
    pub envelope_count: u64,
    pub envelope:
        Option<unsafe extern "C" fn(*const c_void, u64, *mut NgSampleBatchEnvelope) -> u32>,
    pub point:
        Option<unsafe extern "C" fn(*const c_void, u64, u32, u64, *mut NgPointSample) -> u32>,
}

/// One synchronous partial observation list borrowed through host admission.
#[repr(C)]
pub struct NgPointPatchSource {
    pub context: *const c_void,
    pub count: u64,
    pub point: Option<unsafe extern "C" fn(*const c_void, u64, *mut NgPointPatch) -> u32>,
}

/// Counts on successful atomic acceptance, typed detail on refusal.
#[repr(C)]
#[derive(Default)]
pub struct NgSampleBatchResult {
    pub accepted_samples: u64,
    pub changed_samples: u64,
    pub byte_limit: u64,
    pub remaining_before_deadline_ns: u64,
    pub work_reserved_bytes: u64,
    pub subject_id: i32,
    pub flags: u32,
}

/// Read remaining authority from the original submitter during a synchronous call.
/// Zero remaining time represents an already elapsed deadline.
#[repr(C)]
pub struct NgDeadline {
    pub context: *const c_void,
    pub remaining_ns: Option<unsafe extern "C" fn(*const c_void, *mut u64) -> u32>,
}

/// Original owner of a producer's reusable pending-ingress working credit.
pub type NgSampleWorkHandle = *mut c_void;

/// Allocate, adjust and retire a source-owned working reservation.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NgHostSampleWork {
    pub owner: NgRetainedContext,
    pub open: Option<
        unsafe extern "C" fn(*mut c_void, NgSampleGeneration, *mut NgSampleWorkHandle) -> u32,
    >,
    pub resize: Option<
        unsafe extern "C" fn(NgSampleWorkHandle, NgSampleGeneration, u32, u64, *mut u64) -> u32,
    >,
    pub release: Option<unsafe extern "C" fn(NgSampleWorkHandle) -> u32>,
}

/// A verified CRL generation supplied by a native connector. The number is
/// unsigned and big-endian, padded to its fixed twenty-octet representation.
#[repr(C)]
pub struct NgCrlGeneration {
    pub scope: [u8; 32],
    pub number: [u8; 20],
    pub reserved: u32,
    pub fingerprint: [u8; 32],
    pub this_update: i64,
    pub next_update: i64,
}

/// Synchronous borrow of the authenticated connector's complete CRL batch.
#[repr(C)]
pub struct NgCrlBatch {
    pub generations: *const NgCrlGeneration,
    pub count: u64,
}

/// Preparation can compare authenticated CRL evidence before installing a mutable authority.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NgHostRevocationRead {
    pub owner: NgRetainedContext,
    pub check: Option<unsafe extern "C" fn(*mut c_void, NgCrlBatch) -> u32>,
}

/// Compare a native connector's authenticated evidence to the original durable floor.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NgHostRevocationAuthority {
    pub owner: NgRetainedContext,
    pub generation: u64,
    pub check: Option<unsafe extern "C" fn(*mut c_void, NgCrlBatch) -> u32>,
    pub admit: Option<
        unsafe extern "C" fn(*mut c_void, NgRevocationAdmission, *mut NgOperationHandle) -> u32,
    >,
    pub cancel: Option<unsafe extern "C" fn(NgOperationHandle, NgOperationKey) -> u32>,
    pub release: Option<unsafe extern "C" fn(NgOperationHandle) -> u32>,
}

/// Admit a complete verified CRL batch. Input bytes contain consecutive
/// NG_CRL_GENERATION_SIZE records with little-endian signed timestamps.
#[repr(C)]
pub struct NgRevocationAdmission {
    pub operation: NgOperationRequest,
    pub deadline: NgDeadline,
}

/// Original exclusive interface or independent runtime byte admission.
#[repr(C)]
pub struct NgEthernetLeaseRequest {
    pub interface_index: u32,
    pub kind: u32,
    pub bytes: u64,
}

/// One original registry snapshot, expressed in fixed-width host accounting units.
#[repr(C)]
#[derive(Default)]
pub struct NgEthernetCaptureObservation {
    pub owner_id: [u8; 16],
    pub max_interfaces: u64,
    pub used_interfaces: u64,
    pub peak_interfaces: u64,
    pub max_bytes: u64,
    pub total_bytes: u64,
    pub capture_bytes: u64,
    pub runtime_bytes: u64,
    pub peak_bytes: u64,
    pub refused_occupied_interface: u64,
    pub refused_interface_count: u64,
    pub refused_capture_bytes: u64,
    pub refused_runtime_bytes: u64,
}

pub type NgEthernetLeaseHandle = *mut c_void;

/// The original host-wide capture and runtime admission registry.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NgHostEthernetCapture {
    pub owner: NgRetainedContext,
    pub acquire: Option<
        unsafe extern "C" fn(
            *mut c_void,
            NgEthernetLeaseRequest,
            *mut NgEthernetLeaseHandle,
        ) -> u32,
    >,
    pub observe:
        Option<unsafe extern "C" fn(*mut c_void, *mut NgEthernetCaptureObservation) -> u32>,
    pub release: Option<unsafe extern "C" fn(NgEthernetLeaseHandle) -> u32>,
}

/// Submit one complete observation batch to the original channel.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NgHostSampleBatch {
    pub owner: NgRetainedContext,
    pub accept: Option<
        unsafe extern "C" fn(
            *mut c_void,
            NgSampleGeneration,
            NgSampleBatchSource,
            *mut NgSampleBatchResult,
        ) -> u32,
    >,
    pub accept_patches: Option<
        unsafe extern "C" fn(
            *mut c_void,
            NgSampleGeneration,
            NgPointPatchSource,
            *mut NgSampleBatchResult,
        ) -> u32,
    >,
    pub accept_before: Option<
        unsafe extern "C" fn(
            *mut c_void,
            NgSampleGeneration,
            NgSampleBatchSource,
            NgDeadline,
            *mut NgSampleBatchResult,
        ) -> u32,
    >,
    pub accept_with_work: Option<
        unsafe extern "C" fn(
            *mut c_void,
            NgSampleGeneration,
            NgSampleBatchSource,
            NgDeadline,
            NgSampleWorkHandle,
            *mut NgSampleBatchResult,
        ) -> u32,
    >,
}

/// One synchronous app-scoped point lookup. Only path lookups borrow strings.
#[repr(C)]
pub struct NgPointLookup {
    pub kind: u32,
    pub point_id: i32,
    pub channel: NgByteSlice,
    pub device: NgByteSlice,
    pub point_key: NgByteSlice,
}

/// The issuing host lends a point metadata batch through the receiver call.
#[repr(C)]
pub struct NgPointMetadata {
    pub point_id: i32,
    pub channel_id: i32,
    pub device_id: i32,
    pub data_type: i16,
    pub point_type: i16,
    pub access_mode: i16,
    pub logical_type: i16,
    pub flags: u32,
    pub minimum: [u8; 16],
    pub maximum: [u8; 16],
    pub scale_bits: u64,
    pub offset_bits: u64,
    pub channel_name: NgByteSlice,
    pub device_name: NgByteSlice,
    pub point_name: NgByteSlice,
    pub point_key: NgByteSlice,
    pub unit: NgByteSlice,
    pub description: NgByteSlice,
}

/// The receiving subsystem may read this contiguous batch during one callback.
#[repr(C)]
pub struct NgPointReceiver {
    pub context: *mut c_void,
    pub receive: Option<unsafe extern "C" fn(*mut c_void, *const NgPointMetadata, u64) -> u32>,
}

/// Point metadata lookups are bound to the host-installed application's authority.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct NgHostPointMetadata {
    pub owner: NgRetainedContext,
    pub lookup: Option<unsafe extern "C" fn(*mut c_void, NgPointLookup, NgPointReceiver) -> u32>,
}

/// One borrowed contiguous array of point identities.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct NgPointIds {
    pub data: *const i32,
    pub len: u64,
}

impl NgPointIds {
    /// No point identities are present.
    pub const fn absent() -> Self {
        Self {
            data: ptr::null(),
            len: 0,
        }
    }

    /// Check that the sender supplied no array.
    pub const fn is_absent(&self) -> bool {
        self.data.is_null() && self.len == 0
    }
}

/// Live application scope or one borrowed batch of authorized point identities.
#[repr(C)]
pub struct NgRuntimeNotice {
    pub kind: u32,
    pub app_id: i32,
    pub device_id: i32,
    pub reserved: u32,
    pub added: NgPointIds,
    pub updated: NgPointIds,
    pub removed: NgPointIds,
}

impl NgRuntimeNotice {
    /// Construct a scope or rescan hint without borrowing any point arrays.
    pub const fn hint(kind: u32, app_id: i32) -> Self {
        Self {
            kind,
            app_id,
            device_id: 0,
            reserved: 0,
            added: NgPointIds::absent(),
            updated: NgPointIds::absent(),
            removed: NgPointIds::absent(),
        }
    }
}

/// Event context retained through the underlying host subscription.
#[repr(C)]
pub struct NgRuntimeSink {
    pub owner: NgRetainedContext,
    pub deliver: Option<unsafe extern "C" fn(*mut c_void, NgRuntimeNotice) -> u32>,
}

/// One long-lived application subscription and its terminal receipt.
#[repr(C)]
pub struct NgRuntimeSubscribe {
    pub key: NgOperationKey,
    pub changes: NgRuntimeSink,
    pub terminal: NgOperationReceiver,
    pub kind: u32,
    pub reserved: u32,
}

/// Runtime notices originate only from the host's installed application.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct NgHostRuntimeChanges {
    pub owner: NgRetainedContext,
    pub generation: u64,
    pub subscribe: Option<
        unsafe extern "C" fn(*mut c_void, NgRuntimeSubscribe, *mut NgOperationHandle) -> u32,
    >,
    pub cancel: Option<unsafe extern "C" fn(NgOperationHandle, NgOperationKey) -> u32>,
    pub release: Option<unsafe extern "C" fn(NgOperationHandle) -> u32>,
}

/// Tagged host reply. Only registered operations and durable refusals carry a nonzero UUID.
#[repr(C)]
pub struct NgIngressReceipt {
    pub kind: u8,
    pub identity: [u8; 16],
}

/// One business event with the earliest receipt tick from the host's monotonic epoch.
#[repr(C)]
pub struct NgNorthwardSubmission {
    pub request: NgOperationRequest,
    pub received_ns: u64,
    pub flags: u32,
    pub reserved: u32,
}

/// A synchronous publication consuming one previously issued host queue reservation.
#[repr(C)]
pub struct NgReservedNorthwardSubmission {
    pub reservation: NgNativeObject,
    pub received_ns: u64,
    pub bytes: NgByteSlice,
}

/// The originating app's event sink. The serialized payload supplies no app authority.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct NgHostNorthwardIngress {
    pub owner: NgRetainedContext,
    pub generation: u64,
    pub now_ns: Option<unsafe extern "C" fn(*mut c_void, *mut u64) -> u32>,
    pub submit: Option<
        unsafe extern "C" fn(*mut c_void, NgNorthwardSubmission, *mut NgOperationHandle) -> u32,
    >,
    pub reserve: Option<
        unsafe extern "C" fn(*mut c_void, NgOperationRequest, *mut NgOperationHandle) -> u32,
    >,
    pub publish_reserved:
        Option<unsafe extern "C" fn(*mut c_void, NgReservedNorthwardSubmission) -> u32>,
    pub release_reservation: Option<unsafe extern "C" fn(NgNativeObject) -> u32>,
    pub cancel: Option<unsafe extern "C" fn(NgOperationHandle, NgOperationKey) -> u32>,
    pub release: Option<unsafe extern "C" fn(NgOperationHandle) -> u32>,
}

/// Install the original app inputs before the native factory creates its instance.
#[repr(C)]
pub struct NgNorthwardInstanceRequest {
    pub request: NgOperationRequest,
    pub app_id: i32,
    pub reserved: u32,
    pub extension: NgHostExtensionStore,
    pub metadata: NgHostPointMetadata,
    pub changes: NgHostRuntimeChanges,
    pub observer: NgHostObserver,
    pub ingress: NgHostNorthwardIngress,
}

/// Original converted device and point objects, all from one verified image.
#[repr(C)]
pub struct NgSouthwardDevice {
    pub device: NgNativeObject,
    pub points: *const NgNativeObject,
    pub point_count: u64,
}

/// Borrow the original topology synchronously and install the complete
/// channel service bundle before creating the driver on its own runtime.
#[repr(C)]
pub struct NgSouthwardInstanceRequest {
    pub request: NgOperationRequest,
    pub devices: *const NgSouthwardDevice,
    pub device_count: u64,
    pub pending_ingress: NgHostBudget,
    pub revocations: NgHostRevocationAuthority,
    pub ethernet: NgHostEthernetCapture,
    pub generations: NgHostSampleGeneration,
    pub samples: NgHostSampleBatch,
    pub work: NgHostSampleWork,
    pub transport: NgHostTransportMeter,
    pub observer: NgHostObserver,
}

/// The original driver's concurrency hint and connected device-group key.
#[repr(C)]
#[derive(Default)]
pub struct NgSouthwardSchedule {
    pub max_concurrency: u64,
    pub group: [u8; 16],
    pub group_present: u32,
    pub reserved: u32,
}

/// Dense generational point handle across ABI v5 boundaries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct NgPointKey {
    pub slot: u32,
    pub generation: u32,
}

/// Protocol-negotiated session capabilities published by a connected driver session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct NgSessionCapabilities {
    pub version: u64,
    pub namespace_version: u64,
    pub pdu_bytes: u32,
    pub max_items_per_request: u32,
    pub max_in_flight_requests: u16,
    pub known: u8,
    pub reserved: [u8; 5],
}

/// Complete invalidation key binding a compiled native collection plan to one generation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct NgCollectionPlanCacheKey {
    pub activation_generation: u64,
    pub session_generation: u64,
    pub capabilities: NgSessionCapabilities,
    pub concurrency_profile: u16,
    pub reserved: [u8; 6],
}

/// The exact host-configured point in a reusable compiled group.
#[repr(C)]
pub struct NgCollectionPointSpec {
    pub device_id: i32,
    pub point_id: i32,
    pub point_key_id: NgPointKey,
    pub kind: u32,
    pub scope: u8,
    pub reserved: [u8; 3],
    pub key: NgByteSlice,
}

/// The host lends its original model objects, cache key, and expected coverage during compilation.
#[repr(C)]
pub struct NgSouthwardCollectionPlan {
    pub generation: u64,
    pub ingress_generation: NgSampleGeneration,
    pub cache_key: NgCollectionPlanCacheKey,
    pub devices: *const NgSouthwardDevice,
    pub device_count: u64,
    pub expected: *const NgCollectionPointSpec,
    pub expected_count: u64,
}

/// The host's configuration epoch, session epoch and nonzero polling attempt.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NgCollectionIdentity {
    pub generation: NgSampleGeneration,
    pub attempt: u64,
}

/// Dispatch one polling attempt with the prepared group and original deadline.
#[repr(C)]
pub struct NgSouthwardCollectionRequest {
    pub operation: NgOperationRequest,
    pub identity: NgCollectionIdentity,
    pub deadline: NgDeadline,
}

/// Disposition of one expected point, including an omitted observation.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct NgCollectionCoverage {
    pub point_id: i32,
    pub status: u32,
}

/// A synchronous borrow of the driver-owned outcome through the host visitor.
#[repr(C)]
pub struct NgCollectionResult {
    pub identity: NgCollectionIdentity,
    pub context: *const c_void,
    pub coverage_count: u64,
    pub coverage:
        Option<unsafe extern "C" fn(*const c_void, *mut NgCollectionCoverage, u64) -> u32>,
    pub samples: NgSampleBatchSource,
}

/// Visit one result while the original image holds every output permit.
#[repr(C)]
pub struct NgCollectionReceiver {
    pub context: *mut c_void,
    pub receive: Option<unsafe extern "C" fn(*mut c_void, NgCollectionResult) -> u32>,
}

/// One exact wire value and its configured argument key, if any.
#[repr(C)]
pub struct NgControlArgument {
    pub key: NgByteSlice,
    pub value: NgScalarValue,
    /// Ordered, typed method argument. Mutually exclusive with a scalar payload.
    pub typed_value: NgByteSlice,
}

/// Same-image runtime device and point or action model with their wire-form inputs.
#[repr(C)]
pub struct NgSouthwardControlTarget {
    pub device: NgNativeObject,
    pub model: NgNativeObject,
    pub arguments: *const NgControlArgument,
    pub argument_count: u64,
}

/// Pure resolution of a physical exclusion set under the original host control budget.
#[repr(C)]
pub struct NgControlBindingRequest {
    pub generation: u64,
    pub authority_id: [u8; 16],
    pub target: NgSouthwardControlTarget,
    pub max_footprints: u64,
    pub max_binding_bytes: u64,
    pub receiving: NgHostBudget,
}

/// Fixed-width projection of one object, half-open range or whole-authority claim.
#[repr(C)]
pub struct NgPhysicalControlClaim {
    pub kind: u32,
    pub reserved: u32,
    pub space: NgByteSlice,
    pub key: NgByteSlice,
    pub start: u64,
    pub end_exclusive: u64,
}

/// The bounded physical claims and minimum completion requirements from the actual driver.
#[repr(C)]
pub struct NgControlBindingView {
    pub authority_id: [u8; 16],
    pub flags: u32,
    pub reserved: u32,
    pub context: *const c_void,
    pub footprint_count: u64,
    pub footprint:
        Option<unsafe extern "C" fn(*const c_void, u64, *mut NgPhysicalControlClaim) -> u32>,
}

/// Synchronous receiver of a binding or its bounded configuration diagnostic.
#[repr(C)]
pub struct NgControlBindingReceiver {
    pub context: *mut c_void,
    pub receive: Option<unsafe extern "C" fn(*mut c_void, NgControlBindingView) -> u32>,
    pub diagnostic: Option<unsafe extern "C" fn(*mut c_void, NgByteSlice) -> u32>,
}

/// The original host's scoped durable control progress, bound to one operation.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NgHostControlProgress {
    pub owner: NgRetainedContext,
    pub generation: u64,
    pub max_evidence_bytes: u64,
    pub start: Option<
        unsafe extern "C" fn(*mut c_void, NgOperationRequest, *mut NgOperationHandle) -> u32,
    >,
    pub cancel: Option<unsafe extern "C" fn(NgOperationHandle, NgOperationKey) -> u32>,
    pub release: Option<unsafe extern "C" fn(NgOperationHandle) -> u32>,
}

/// Unique original-host ownership of an admitted response backing.
pub type NgCapabilityResponseLease = *mut c_void;

/// An invocation can claim only the response admission already installed by the host.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NgHostCapabilityResponse {
    pub owner: NgRetainedContext,
    pub max_response_bytes: u64,
    pub reserve:
        Option<unsafe extern "C" fn(*mut c_void, u64, *mut NgCapabilityResponseLease) -> u32>,
    pub release: Option<unsafe extern "C" fn(NgCapabilityResponseLease) -> u32>,
}

/// Invoke one installed observational capability with its original authority.
#[repr(C)]
pub struct NgCapabilityInvokeRequest {
    pub operation: NgOperationRequest,
    pub id: NgByteSlice,
    pub deadline: NgDeadline,
    pub allocation: NgHostBudget,
    pub response: NgHostCapabilityResponse,
}

/// One exact original content identity and the native caller's bound.
#[repr(C)]
pub struct NgEngineeringOriginalRequest {
    pub operation: NgOperationRequest,
    pub digest: [u8; 32],
    pub deadline: NgDeadline,
    pub max_bytes: u64,
}

/// Exact published NSD identity for the committed data, service or applicability role.
#[repr(C)]
pub struct NgNsdOriginalIdentity {
    pub namespace: NgByteSlice,
    pub namespace_type: NgByteSlice,
    pub publication_stage: NgByteSlice,
    pub date: NgByteSlice,
    pub version: u32,
    pub revision_unicode: u32,
    pub release: u32,
    pub role: u32,
}

/// Borrow the original bytes and committed source provenance until its handle retires.
#[repr(C)]
pub struct NgEngineeringOriginalView {
    pub digest: [u8; 32],
    pub bytes: NgByteSlice,
    pub profile_or_schema: NgByteSlice,
    pub nsd_identity: NgNsdOriginalIdentity,
    pub capture_id: [u8; 16],
    pub declaration_digest: [u8; 32],
    pub configuration_revision: u64,
    pub configuration_epoch: u64,
    pub association_epoch: u64,
    pub started_at: NgSampleUtc,
    pub completed_at: NgSampleUtc,
    pub channel_id: i32,
    pub role: u32,
    pub flags: u32,
    pub reserved: u32,
    pub draft_id: [u8; 16],
    pub draft_revision: u64,
    pub draft_endpoint: NgByteSlice,
    pub draft_driver_sha256: [u8; 32],
}

/// Original installed engineering service; ownership always returns to that host.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NgHostEngineeringOriginals {
    pub owner: NgRetainedContext,
    pub generation: u64,
    pub read: Option<
        unsafe extern "C" fn(
            *mut c_void,
            NgEngineeringOriginalRequest,
            *mut NgOperationHandle,
        ) -> u32,
    >,
    pub cancel: Option<unsafe extern "C" fn(NgOperationHandle, NgOperationKey) -> u32>,
    pub release: Option<unsafe extern "C" fn(NgOperationHandle) -> u32>,
    pub view: Option<unsafe extern "C" fn(NgNativeObject, *mut NgEngineeringOriginalView) -> u32>,
    pub release_original: Option<unsafe extern "C" fn(NgNativeObject) -> u32>,
}

/// The original bounded CPU admission, borrowed only during the synchronous job.
#[repr(C)]
pub struct NgEngineeringCompileContext {
    pub deadline: NgDeadline,
    pub cancellation_context: *const c_void,
    pub cancelled: Option<unsafe extern "C" fn(*const c_void) -> u32>,
    pub max_bytes: u64,
    pub max_work: u64,
}

/// The publishing image still owns this single compiled value.
#[repr(C)]
pub struct NgEngineeringCompilationValue {
    pub artifact: NgNativeObject,
    pub retained_bytes: u64,
}

/// Claim the exact issued artifact once while retaining its actual host reservation.
#[repr(C)]
pub struct NgEngineeringCompilationReceipt {
    pub artifact: NgNativeObject,
    pub reserved_bytes: u64,
}

/// Retain one original issuing-image job through the actual host worker.
#[repr(C)]
pub struct NgEngineeringCompileJob {
    pub owner: NgRetainedContext,
    pub max_bytes: u64,
    pub max_work: u64,
    pub execute: Option<
        unsafe extern "C" fn(
            *mut c_void,
            NgEngineeringCompileContext,
            *mut NgEngineeringCompilationValue,
        ) -> u32,
    >,
    pub release_artifact: Option<unsafe extern "C" fn(NgNativeObject) -> u32>,
}

/// Ask the installed engineering owner to admit and join an original native CPU job.
#[repr(C)]
pub struct NgEngineeringCompileRequest {
    pub operation: NgOperationRequest,
    pub deadline: NgDeadline,
    pub job: NgEngineeringCompileJob,
}

/// The original host's compiler and result reservation.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NgHostEngineeringCompiler {
    pub owner: NgRetainedContext,
    pub generation: u64,
    pub start: Option<
        unsafe extern "C" fn(
            *mut c_void,
            NgEngineeringCompileRequest,
            *mut NgOperationHandle,
        ) -> u32,
    >,
    pub cancel: Option<unsafe extern "C" fn(NgOperationHandle, NgOperationKey) -> u32>,
    pub release: Option<unsafe extern "C" fn(NgOperationHandle) -> u32>,
    pub claim:
        Option<unsafe extern "C" fn(NgNativeObject, *mut NgEngineeringCompilationReceipt) -> u32>,
    pub release_result: Option<unsafe extern "C" fn(NgNativeObject) -> u32>,
}

/// The installed SCL parser limits, independent of the declared profile.
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct NgSclParseLimits {
    pub max_input_bytes: u64,
    pub max_events: u64,
    pub max_xml_nodes: u64,
    pub max_xml_depth: u64,
    pub max_token_bytes: u64,
    pub max_attributes_per_node: u64,
    pub max_decoded_bytes: u64,
    pub max_namespace_work: u64,
    pub max_reference_work: u64,
    pub max_model_nodes: u64,
    pub max_model_bytes: u64,
    pub max_type_depth: u64,
    pub max_expanded_elements: u64,
}

/// The installed NSD parser bounds for one committed namespace role.
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct NgNsdParseLimits {
    pub max_input_bytes: u64,
    pub max_work: u64,
    pub max_nodes: u64,
    pub max_depth: u64,
    pub max_bytes: u64,
}

/// Request one exact digest-verified original and its installed parser limits.
#[repr(C)]
pub struct NgEngineeringModelInputRequest {
    pub operation: NgOperationRequest,
    pub digest: [u8; 32],
    pub deadline: NgDeadline,
    pub max_bytes: u64,
    pub max_model_bytes: u64,
}

/// The original source and the installed bounds for its exact parser role.
#[repr(C)]
pub struct NgEngineeringModelInputView {
    pub source: NgEngineeringOriginalView,
    pub normalization_limit: u64,
    pub scl_limits: NgSclParseLimits,
    pub nsd_limits: NgNsdParseLimits,
    pub mms_max_model_bytes: u64,
    /// Canonical IedContract JSON after verification of its full historical snapshot.
    pub captured_contract: NgByteSlice,
}

/// The original host verifier and source owner.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NgHostEngineeringModelInputs {
    pub owner: NgRetainedContext,
    pub generation: u64,
    pub read: Option<
        unsafe extern "C" fn(
            *mut c_void,
            NgEngineeringModelInputRequest,
            *mut NgOperationHandle,
        ) -> u32,
    >,
    pub cancel: Option<unsafe extern "C" fn(NgOperationHandle, NgOperationKey) -> u32>,
    pub release: Option<unsafe extern "C" fn(NgOperationHandle) -> u32>,
    pub view: Option<unsafe extern "C" fn(NgNativeObject, *mut NgEngineeringModelInputView) -> u32>,
    pub release_input: Option<unsafe extern "C" fn(NgNativeObject) -> u32>,
}

/// The exact source authority, retained under one material operation generation.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NgHostEngineeringSources {
    pub originals: NgHostEngineeringOriginals,
    pub models: NgHostEngineeringModelInputs,
    pub compiler: NgHostEngineeringCompiler,
}

/// One bounded material operation on an exact issued channel model.
#[repr(C)]
pub struct NgSouthwardMaterialRequest {
    pub operation: NgOperationRequest,
    pub deadline: NgDeadline,
    pub revocations: NgHostRevocationRead,
    pub admission: NgRetainedContext,
    pub admitted_bytes: u64,
    pub engineering: NgHostEngineeringSources,
}

/// The already registered host operation, including its immutable route and association.
#[repr(C)]
pub struct NgControlOrigin {
    pub operation_id: [u8; 16],
    pub principal: NgByteSlice,
    pub scope: NgByteSlice,
    pub idempotency_key: NgByteSlice,
    pub generation: NgSampleGeneration,
    pub channel_id: i32,
    pub device_id: i32,
    pub configuration_revision: u64,
    pub authority_binding_revision: u64,
}

/// Execute one authorized control with its original authority, storage and deadline.
#[repr(C)]
pub struct NgSouthwardControlRequest {
    pub operation: NgOperationRequest,
    pub target: NgSouthwardControlTarget,
    pub origin: NgControlOrigin,
    pub binding: NgControlBindingView,
    pub receiving: NgHostBudget,
    pub deadline: NgDeadline,
    pub progress: NgHostControlProgress,
    pub max_footprints: u64,
    pub max_binding_bytes: u64,
    pub max_terminal_bytes: u64,
}

/// Complete host fencing identity attached to one northward delivery attempt.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct NgDeliveryFencing {
    pub app_instance_id: u64,
    pub sink_session_generation: u64,
    pub route_generation: u64,
    pub repair_generation: u64,
}

/// A northward operation. Delivery admission carries fixed-length fencing, compact binary encoding
/// discriminant, limits, and the original owner's remaining monotonic deadline callback.
#[repr(C)]
pub struct NgNorthwardOperationRequest {
    pub request: NgOperationRequest,
    pub delivery_id: [u8; 16],
    pub fencing: NgDeliveryFencing,
    pub max_payload_bytes: u64,
    pub receiving_bytes: u64,
    pub retained_bytes: u64,
    pub payload_encoding: u32,
    pub reserved: u32,
    pub remaining_ns: Option<unsafe extern "C" fn(*mut c_void, *mut u64) -> u32>,
    /// Optional per-message encoding evidence under the original operation context.
    pub record_output: Option<unsafe extern "C" fn(*mut c_void, NgByteSlice) -> u32>,
}

/// Bounded factory or session operation. Only the verified host supplies the
/// receiving domain, deadline and same-image object in the retained input.
#[repr(C)]
pub struct NgCommissioningRequest {
    /// Retained input and terminal receiver.
    pub operation: NgOperationRequest,
    /// Original request or cleanup deadline.
    pub deadline: NgDeadline,
    /// Count the actual asynchronous request and decoder storage.
    pub receiving: NgHostBudget,
    /// Maximum encoded response, independent of native decoder memory.
    pub max_response_bytes: u64,
    /// Optional synchronous read-only CRL comparison table for isolated preparation.
    pub revocations: *const NgHostRevocationRead,
}

/// Synchronous activation on one original data stream. Models and callback
/// context are borrowed only for this call. Publication is allowed at most once.
#[repr(C)]
pub struct NgReadExtension {
    /// Factory-issued instance operation generation.
    pub generation: u64,
    /// Existing physical connection fence.
    pub expected: NgSampleGeneration,
    /// Fully validated same-channel model.
    pub channel: NgNativeObject,
    /// Immutable target projection, including retained devices.
    pub devices: *const NgSouthwardDevice,
    /// Exact number of borrowed device tables.
    pub device_count: u64,
    /// Original stack frame of the synchronous caller.
    pub context: *mut c_void,
    /// Commit the new directory and state at the receive boundary.
    pub publish: Option<unsafe extern "C" fn(*mut c_void) -> u32>,
}

/// Terminal result of NG_NORTHWARD_DELIVER in NgOperationOutcome.bytes. No object is transferred.
#[repr(C)]
pub struct NgDeliveryReceipt {
    pub delivery_id: [u8; 16],
    pub confirmation: u8,
}

impl From<NgDeliveryReceipt> for [u8; NG_DELIVERY_RECEIPT_SIZE] {
    fn from(receipt: NgDeliveryReceipt) -> Self {
        let mut bytes = [receipt.confirmation; NG_DELIVERY_RECEIPT_SIZE];
        bytes[..16].copy_from_slice(&receipt.delivery_id);
        bytes
    }
}

impl TryFrom<&[u8]> for NgDeliveryReceipt {
    type Error = TryFromSliceError;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        let [delivery_id @ .., confirmation] = <[u8; NG_DELIVERY_RECEIPT_SIZE]>::try_from(bytes)?;
        Ok(Self {
            delivery_id,
            confirmation,
        })
    }
}

/// Borrowed host log callbacks retained by the original image owner.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct NgLogSink {
    pub user_data: *mut c_void,
    pub emit_json: Option<unsafe extern "C" fn(*mut c_void, *const u8, u64)>,
    pub emit_batch_json: Option<unsafe extern "C" fn(*mut c_void, *const u8, u64)>,
}

/// Versioned table returned by the single native bootstrap symbol `ng_gateway_plugin_v5`.
#[repr(C)]
pub struct NgPluginApiV5 {
    pub descriptor: NgPluginDescriptor,
    pub table_size: u32,
    pub reserved: u32,
    pub identity: Option<unsafe extern "C" fn(NgIdentityReceiver) -> u32>,
    pub metadata: Option<unsafe extern "C" fn(NgMetadataReceiver) -> u32>,
    pub set_log_sink: Option<unsafe extern "C" fn(NgLogSink) -> u32>,
    pub set_max_log_level: Option<unsafe extern "C" fn(u8) -> u32>,
    pub create_factory:
        Option<unsafe extern "C" fn(NgFactoryBootstrap, *mut NgFactoryResult) -> u32>,
    pub release_factory: Option<unsafe extern "C" fn(NgFactoryHandle) -> u32>,
    pub start_factory_operation: Option<
        unsafe extern "C" fn(NgFactoryHandle, NgOperationRequest, *mut NgOperationHandle) -> u32,
    >,
    pub cancel_operation: Option<unsafe extern "C" fn(NgOperationHandle, NgOperationKey) -> u32>,
    pub release_operation: Option<unsafe extern "C" fn(NgOperationHandle) -> u32>,
    pub release_object: Option<unsafe extern "C" fn(NgNativeObject) -> u32>,
    pub create_northward_instance: Option<
        unsafe extern "C" fn(
            NgFactoryHandle,
            NgNorthwardInstanceRequest,
            *mut NgOperationHandle,
        ) -> u32,
    >,
    pub start_northward_operation: Option<
        unsafe extern "C" fn(
            NgNativeObject,
            NgNorthwardOperationRequest,
            *mut NgOperationHandle,
        ) -> u32,
    >,
    pub visit_factory_capabilities:
        Option<unsafe extern "C" fn(NgFactoryHandle, NgCapabilityVisitor) -> u32>,
    pub create_southward_instance: Option<
        unsafe extern "C" fn(
            NgFactoryHandle,
            NgSouthwardInstanceRequest,
            *mut NgOperationHandle,
        ) -> u32,
    >,
    pub start_southward_operation: Option<
        unsafe extern "C" fn(NgNativeObject, NgOperationRequest, *mut NgOperationHandle) -> u32,
    >,
    pub southward_schedule: Option<
        unsafe extern "C" fn(NgNativeObject, u64, NgNativeObject, *mut NgSouthwardSchedule) -> u32,
    >,
    pub southward_session_capabilities: Option<
        unsafe extern "C" fn(
            NgNativeObject,
            u64,
            NgSampleGeneration,
            *mut NgSessionCapabilities,
        ) -> u32,
    >,
    pub prepare_southward_collection: Option<
        unsafe extern "C" fn(NgNativeObject, NgSouthwardCollectionPlan, *mut NgNativeObject) -> u32,
    >,
    pub start_southward_collection: Option<
        unsafe extern "C" fn(
            NgNativeObject,
            NgSouthwardCollectionRequest,
            *mut NgOperationHandle,
        ) -> u32,
    >,
    pub visit_collection: Option<unsafe extern "C" fn(NgNativeObject, NgCollectionReceiver) -> u32>,
    pub resolve_southward_control: Option<
        unsafe extern "C" fn(
            NgNativeObject,
            NgControlBindingRequest,
            NgControlBindingReceiver,
        ) -> u32,
    >,
    pub start_southward_control: Option<
        unsafe extern "C" fn(
            NgNativeObject,
            NgSouthwardControlRequest,
            *mut NgOperationHandle,
        ) -> u32,
    >,
    pub invoke_capability: Option<
        unsafe extern "C" fn(
            NgNativeObject,
            NgCapabilityInvokeRequest,
            *mut NgOperationHandle,
        ) -> u32,
    >,
    pub borrow_capability_reply:
        Option<unsafe extern "C" fn(NgNativeObject, *mut NgByteSlice) -> u32>,
    pub southward_preparation_bytes: Option<
        unsafe extern "C" fn(NgFactoryHandle, NgNativeObject, NgNativeObject, *mut u64) -> u32,
    >,
    pub start_southward_material: Option<
        unsafe extern "C" fn(
            NgFactoryHandle,
            NgSouthwardMaterialRequest,
            *mut NgOperationHandle,
        ) -> u32,
    >,
    pub retained_material_bytes: Option<unsafe extern "C" fn(NgNativeObject, *mut u64) -> u32>,
    pub project_driver_properties: Option<
        unsafe extern "C" fn(
            NgFactoryHandle,
            NgNativeObject,
            u64,
            NgDriverPropertiesReceiver,
        ) -> u32,
    >,
    pub convert_driver_model: Option<
        unsafe extern "C" fn(
            NgFactoryHandle,
            NgDriverConversionRequest,
            NgDriverConversionReceiver,
        ) -> u32,
    >,
    /// Fence image-local logging and poll its original producer until the flush task joins.
    pub poll_log_retirement: Option<unsafe extern "C" fn() -> u32>,
    /// Pure feature query. Returns zero for drivers without a reviewed workflow.
    pub commissioning_features: Option<unsafe extern "C" fn(NgFactoryHandle, *mut u64) -> u32>,
    /// Create a dormant session or invoke it under a separate host admission.
    pub start_commissioning: Option<
        unsafe extern "C" fn(
            NgFactoryHandle,
            NgCommissioningRequest,
            *mut NgOperationHandle,
        ) -> u32,
    >,
    /// Apply an explicitly supported, locally projected read extension.
    pub extend_southward_reads:
        Option<unsafe extern "C" fn(NgNativeObject, NgReadExtension) -> u32>,
    /// Borrow all converted channel models synchronously before publication.
    pub validate_driver_models:
        Option<unsafe extern "C" fn(NgFactoryHandle, *const NgNativeObject, u64) -> u32>,
}

/// Signature of the exported native symbol ng_gateway_plugin_v5.
pub type NgPluginEntryV5 = unsafe extern "C" fn(u16, u32) -> *const NgPluginApiV5;

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<NgSdkContract>() == 8);
    assert!(size_of::<NgPluginDescriptor>() == 64);
    assert!(align_of::<NgPluginDescriptor>() == 8);
    assert!(offset_of!(NgPluginDescriptor, sdk) == 8);
    assert!(offset_of!(NgPluginDescriptor, platform) == 16);
    assert!(offset_of!(NgPluginDescriptor, capabilities) == 24);
    assert!(offset_of!(NgPluginDescriptor, abi_fingerprint) == 32);
    assert!(size_of::<NgByteSlice>() == 16);
    assert!(size_of::<NgScalarValue>() == 40);
    assert!(align_of::<NgScalarValue>() == 8);
    assert!(offset_of!(NgScalarValue, inline_bytes) == 8);
    assert!(offset_of!(NgScalarValue, dynamic) == 24);
    assert!(size_of::<NgSampleUtc>() == 16);
    assert!(size_of::<NgSampleRawQuality>() == 40);
    assert!(size_of::<NgSampleSourceQuality>() == 48);
    assert!(size_of::<NgSampleClockQuality>() == 48);
    assert!(size_of::<NgSampleOrigin>() == 48);
    assert!(size_of::<NgPointSample>() == 272);
    assert!(offset_of!(NgPointSample, value) == 24);
    assert!(offset_of!(NgPointSample, origin) == 160);
    assert!(offset_of!(NgPointSample, state_changed_at) == 256);
    assert!(size_of::<NgPointPatch>() == 264);
    assert!(offset_of!(NgPointPatch, value) == 24);
    assert!(offset_of!(NgPointPatch, source_time) == 208);
    assert!(offset_of!(NgPointPatch, flags) == 256);
    assert!(size_of::<NgPluginIdentityV5>() == 48);
    assert!(size_of::<NgPluginMetadataV5>() == 80);
    assert!(size_of::<NgIdentityReceiver>() == 16);
    assert!(size_of::<NgMetadataReceiver>() == 16);
    assert!(size_of::<NgCapabilityDefinition>() == 128);
    assert!(offset_of!(NgCapabilityDefinition, max_request_bytes) == 96);
    assert!(offset_of!(NgCapabilityDefinition, platforms) == 120);
    assert!(size_of::<NgCapabilityVisitor>() == 16);
    assert!(size_of::<NgBudgetUsage>() == 16);
    assert!(size_of::<NgHostBudget>() == 56);
    assert!(size_of::<NgFactoryBootstrap>() == 144);
    assert!(offset_of!(NgFactoryBootstrap, model_budget) == 88);
    assert!(offset_of!(NgFactoryBootstrap, worker_threads) == 56);
    assert!(offset_of!(NgFactoryBootstrap, max_blocking_threads) == 60);
    assert!(offset_of!(NgFactoryBootstrap, flags) == 64);
    assert!(offset_of!(NgFactoryBootstrap, reserved) == 68);
    assert!(offset_of!(NgFactoryBootstrap, installation_root) == 72);
    assert!(size_of::<NgFactoryResult>() == 16);
    assert!(offset_of!(NgFactoryResult, os_error) == 8);
    assert!(size_of::<NgOperationKey>() == 16);
    assert!(size_of::<NgRetainedContext>() == 24);
    assert!(size_of::<NgOperationInput>() == 72);
    assert!(offset_of!(NgOperationInput, objects) == 40);
    assert!(size_of::<NgNativeObject>() == 16);
    assert!(size_of::<NgOperationOutcome>() == 40);
    assert!(size_of::<NgDriverModelIdentity>() == 8);
    assert!(offset_of!(NgDriverModelIdentity, parent_id) == 4);
    assert!(offset_of!(NgOperationOutcome, object) == 24);
    assert!(size_of::<NgOperationReceiver>() == 32);
    assert!(size_of::<NgOperationRequest>() == 128);
    assert!(offset_of!(NgOperationRequest, operation) == 120);
    assert!(size_of::<NgHostExtensionStore>() == 64);
    assert!(offset_of!(NgHostExtensionStore, start) == 32);
    assert!(offset_of!(NgHostExtensionStore, acknowledge) == 48);
    assert!(size_of::<NgHostObserver>() == 32);
    assert!(offset_of!(NgHostObserver, report) == 24);
    assert!(size_of::<NgHostTransportMeter>() == 32);
    assert!(offset_of!(NgHostTransportMeter, add) == 24);
    assert!(size_of::<NgSampleGeneration>() == 16);
    assert!(offset_of!(NgSampleGeneration, session_epoch) == 8);
    assert!(size_of::<NgHostSampleGeneration>() == 40);
    assert!(offset_of!(NgHostSampleGeneration, current) == 24);
    assert!(offset_of!(NgHostSampleGeneration, retire) == 32);
    assert!(size_of::<NgSampleBatchEnvelope>() == 32);
    assert!(offset_of!(NgSampleBatchEnvelope, point_counts) == 8);
    assert!(size_of::<NgSampleBatchSource>() == 32);
    assert!(offset_of!(NgSampleBatchSource, point) == 24);
    assert!(size_of::<NgSampleBatchResult>() == 48);
    assert!(offset_of!(NgSampleBatchResult, remaining_before_deadline_ns) == 24);
    assert!(offset_of!(NgSampleBatchResult, work_reserved_bytes) == 32);
    assert!(size_of::<NgDeadline>() == 16);
    assert!(size_of::<NgHostSampleWork>() == 48);
    assert!(offset_of!(NgHostSampleWork, open) == 24);
    assert!(offset_of!(NgHostSampleWork, resize) == 32);
    assert!(offset_of!(NgHostSampleWork, release) == 40);
    assert!(size_of::<NgCrlGeneration>() == NG_CRL_GENERATION_SIZE);
    assert!(offset_of!(NgCrlGeneration, number) == 32);
    assert!(offset_of!(NgCrlGeneration, fingerprint) == 56);
    assert!(offset_of!(NgCrlGeneration, this_update) == 88);
    assert!(size_of::<NgCrlBatch>() == 16);
    assert!(size_of::<NgRevocationAdmission>() == 144);
    assert!(offset_of!(NgRevocationAdmission, deadline) == 128);
    assert!(size_of::<NgHostRevocationAuthority>() == 64);
    assert!(size_of::<NgHostRevocationRead>() == 32);
    assert!(offset_of!(NgHostRevocationAuthority, admit) == 40);
    assert!(size_of::<NgEthernetLeaseRequest>() == 16);
    assert!(size_of::<NgEthernetCaptureObservation>() == 112);
    assert!(offset_of!(NgEthernetCaptureObservation, max_interfaces) == 16);
    assert!(size_of::<NgHostEthernetCapture>() == 48);
    assert!(offset_of!(NgHostEthernetCapture, release) == 40);
    assert!(size_of::<NgPointPatchSource>() == 24);
    assert!(offset_of!(NgPointPatchSource, point) == 16);
    assert!(size_of::<NgHostSampleBatch>() == 56);
    assert!(offset_of!(NgHostSampleBatch, accept_patches) == 32);
    assert!(offset_of!(NgHostSampleBatch, accept_before) == 40);
    assert!(offset_of!(NgHostSampleBatch, accept_with_work) == 48);
    assert!(size_of::<NgPointLookup>() == 56);
    assert!(size_of::<NgPointMetadata>() == 168);
    assert!(offset_of!(NgPointMetadata, minimum) == 24);
    assert!(offset_of!(NgPointMetadata, maximum) == 40);
    assert!(offset_of!(NgPointMetadata, channel_name) == 72);
    assert!(size_of::<NgPointReceiver>() == 16);
    assert!(size_of::<NgHostPointMetadata>() == 32);
    assert!(size_of::<NgPointIds>() == 16);
    assert!(size_of::<NgRuntimeNotice>() == 64);
    assert!(offset_of!(NgRuntimeNotice, added) == 16);
    assert!(size_of::<NgRuntimeSink>() == 32);
    assert!(size_of::<NgRuntimeSubscribe>() == 88);
    assert!(offset_of!(NgRuntimeSubscribe, kind) == 80);
    assert!(size_of::<NgHostRuntimeChanges>() == 56);
    assert!(offset_of!(NgHostRuntimeChanges, subscribe) == 32);
    assert!(size_of::<NgNorthwardSubmission>() == 144);
    assert!(offset_of!(NgNorthwardSubmission, received_ns) == 128);
    assert!(size_of::<NgReservedNorthwardSubmission>() == 40);
    assert!(offset_of!(NgReservedNorthwardSubmission, bytes) == 24);
    assert!(size_of::<NgHostNorthwardIngress>() == 88);
    assert!(offset_of!(NgHostNorthwardIngress, submit) == 40);
    assert!(offset_of!(NgHostNorthwardIngress, reserve) == 48);
    assert!(offset_of!(NgHostNorthwardIngress, publish_reserved) == 56);
    assert!(size_of::<NgNorthwardInstanceRequest>() == 408);
    assert!(offset_of!(NgNorthwardInstanceRequest, extension) == 136);
    assert!(offset_of!(NgNorthwardInstanceRequest, ingress) == 320);
    assert!(size_of::<NgSouthwardDevice>() == 32);
    assert!(offset_of!(NgSouthwardDevice, points) == 16);
    assert!(size_of::<NgSouthwardInstanceRequest>() == 520);
    assert!(offset_of!(NgSouthwardInstanceRequest, pending_ingress) == 144);
    assert!(offset_of!(NgSouthwardInstanceRequest, samples) == 352);
    assert!(offset_of!(NgSouthwardInstanceRequest, observer) == 488);
    assert!(size_of::<NgSouthwardSchedule>() == 32);
    assert!(offset_of!(NgSouthwardSchedule, group) == 8);
    assert!(size_of::<NgPointKey>() == 8);
    assert!(offset_of!(NgPointKey, generation) == 4);
    assert!(size_of::<NgSessionCapabilities>() == 32);
    assert!(offset_of!(NgSessionCapabilities, namespace_version) == 8);
    assert!(offset_of!(NgSessionCapabilities, pdu_bytes) == 16);
    assert!(offset_of!(NgSessionCapabilities, max_items_per_request) == 20);
    assert!(offset_of!(NgSessionCapabilities, max_in_flight_requests) == 24);
    assert!(offset_of!(NgSessionCapabilities, known) == 26);
    assert!(size_of::<NgCollectionPlanCacheKey>() == 56);
    assert!(offset_of!(NgCollectionPlanCacheKey, capabilities) == 16);
    assert!(offset_of!(NgCollectionPlanCacheKey, concurrency_profile) == 48);
    assert!(size_of::<NgCollectionPointSpec>() == 40);
    assert!(offset_of!(NgCollectionPointSpec, point_key_id) == 8);
    assert!(offset_of!(NgCollectionPointSpec, scope) == 20);
    assert!(offset_of!(NgCollectionPointSpec, key) == 24);
    assert!(size_of::<NgSouthwardCollectionPlan>() == 112);
    assert!(offset_of!(NgSouthwardCollectionPlan, ingress_generation) == 8);
    assert!(offset_of!(NgSouthwardCollectionPlan, cache_key) == 24);
    assert!(offset_of!(NgSouthwardCollectionPlan, devices) == 80);
    assert!(offset_of!(NgSouthwardCollectionPlan, expected) == 96);
    assert!(size_of::<NgCollectionIdentity>() == 24);
    assert!(size_of::<NgSouthwardCollectionRequest>() == 168);
    assert!(offset_of!(NgSouthwardCollectionRequest, deadline) == 152);
    assert!(size_of::<NgCollectionCoverage>() == 8);
    assert!(size_of::<NgCollectionResult>() == 80);
    assert!(offset_of!(NgCollectionResult, samples) == 48);
    assert!(size_of::<NgCollectionReceiver>() == 16);
    assert!(size_of::<NgControlArgument>() == 72);
    assert!(offset_of!(NgControlArgument, typed_value) == 56);
    assert!(size_of::<NgSouthwardControlTarget>() == 48);
    assert!(size_of::<NgControlBindingRequest>() == 144);
    assert!(offset_of!(NgControlBindingRequest, receiving) == 88);
    assert!(size_of::<NgPhysicalControlClaim>() == 56);
    assert!(size_of::<NgControlBindingView>() == 48);
    assert!(offset_of!(NgControlBindingView, footprint) == 40);
    assert!(size_of::<NgControlBindingReceiver>() == 24);
    assert!(size_of::<NgHostControlProgress>() == 64);
    assert!(offset_of!(NgHostControlProgress, start) == 40);
    assert!(size_of::<NgHostCapabilityResponse>() == 48);
    assert!(offset_of!(NgHostCapabilityResponse, reserve) == 32);
    assert!(size_of::<NgCapabilityInvokeRequest>() == 264);
    assert!(offset_of!(NgCapabilityInvokeRequest, response) == 216);
    assert!(size_of::<NgEngineeringOriginalRequest>() == 184);
    assert!(offset_of!(NgEngineeringOriginalRequest, max_bytes) == 176);
    assert!(size_of::<NgNsdOriginalIdentity>() == 80);
    assert!(size_of::<NgEngineeringOriginalView>() == 336);
    assert!(offset_of!(NgEngineeringOriginalView, draft_id) == 264);
    assert!(offset_of!(NgEngineeringOriginalView, draft_revision) == 280);
    assert!(offset_of!(NgEngineeringOriginalView, draft_endpoint) == 288);
    assert!(offset_of!(NgEngineeringOriginalView, draft_driver_sha256) == 304);
    assert!(offset_of!(NgEngineeringOriginalView, started_at) == 216);
    assert!(offset_of!(NgEngineeringOriginalView, role) == 252);
    assert!(size_of::<NgHostEngineeringOriginals>() == 72);
    assert!(offset_of!(NgHostEngineeringOriginals, release_original) == 64);
    assert!(size_of::<NgEngineeringCompileContext>() == 48);
    assert!(offset_of!(NgEngineeringCompileContext, max_bytes) == 32);
    assert!(size_of::<NgEngineeringCompilationValue>() == 24);
    assert!(size_of::<NgEngineeringCompilationReceipt>() == 24);
    assert!(size_of::<NgEngineeringCompileJob>() == 56);
    assert!(offset_of!(NgEngineeringCompileJob, execute) == 40);
    assert!(size_of::<NgEngineeringCompileRequest>() == 200);
    assert!(size_of::<NgHostEngineeringCompiler>() == 72);
    assert!(offset_of!(NgHostEngineeringCompiler, claim) == 56);
    assert!(size_of::<NgSclParseLimits>() == 104);
    assert!(size_of::<NgEngineeringModelInputRequest>() == 192);
    assert!(size_of::<NgNsdParseLimits>() == 40);
    assert!(size_of::<NgEngineeringModelInputView>() == 512);
    assert!(offset_of!(NgEngineeringModelInputView, scl_limits) == 344);
    assert!(offset_of!(NgEngineeringModelInputView, nsd_limits) == 448);
    assert!(offset_of!(NgEngineeringModelInputView, mms_max_model_bytes) == 488);
    assert!(offset_of!(NgEngineeringModelInputView, captured_contract) == 496);
    assert!(size_of::<NgHostEngineeringModelInputs>() == 72);
    assert!(size_of::<NgHostEngineeringSources>() == 216);
    assert!(offset_of!(NgHostEngineeringSources, models) == 72);
    assert!(offset_of!(NgHostEngineeringSources, compiler) == 144);
    assert!(size_of::<NgSouthwardMaterialRequest>() == 424);
    assert!(offset_of!(NgSouthwardMaterialRequest, admission) == 176);
    assert!(offset_of!(NgSouthwardMaterialRequest, engineering) == 208);
    assert!(size_of::<NgControlOrigin>() == 104);
    assert!(offset_of!(NgControlOrigin, generation) == 64);
    assert!(size_of::<NgSouthwardControlRequest>() == 488);
    assert!(offset_of!(NgSouthwardControlRequest, binding) == 280);
    assert!(offset_of!(NgSouthwardControlRequest, progress) == 400);
    assert!(size_of::<NgDeliveryFencing>() == 32);
    assert!(offset_of!(NgDeliveryFencing, sink_session_generation) == 8);
    assert!(offset_of!(NgDeliveryFencing, route_generation) == 16);
    assert!(offset_of!(NgDeliveryFencing, repair_generation) == 24);
    assert!(size_of::<NgNorthwardOperationRequest>() == 224);
    assert!(offset_of!(NgNorthwardOperationRequest, record_output) == 216);
    assert!(size_of::<NgCommissioningRequest>() == 216);
    assert!(offset_of!(NgCommissioningRequest, revocations) == 208);
    assert!(offset_of!(NgCommissioningRequest, deadline) == 128);
    assert!(offset_of!(NgCommissioningRequest, receiving) == 144);
    assert!(offset_of!(NgCommissioningRequest, max_response_bytes) == 200);
    assert!(offset_of!(NgNorthwardOperationRequest, delivery_id) == 128);
    assert!(offset_of!(NgNorthwardOperationRequest, fencing) == 144);
    assert!(offset_of!(NgNorthwardOperationRequest, max_payload_bytes) == 176);
    assert!(offset_of!(NgNorthwardOperationRequest, retained_bytes) == 192);
    assert!(offset_of!(NgNorthwardOperationRequest, payload_encoding) == 200);
    assert!(offset_of!(NgNorthwardOperationRequest, remaining_ns) == 208);
    assert!(size_of::<NgIngressReceipt>() == NG_INGRESS_RECEIPT_SIZE);
    assert!(align_of::<NgIngressReceipt>() == 1);
    assert!(offset_of!(NgIngressReceipt, identity) == 1);
    assert!(size_of::<NgDeliveryReceipt>() == NG_DELIVERY_RECEIPT_SIZE);
    assert!(align_of::<NgDeliveryReceipt>() == 1);
    assert!(offset_of!(NgDeliveryReceipt, confirmation) == 16);
    assert!(size_of::<NgLogSink>() == 24);
    assert!(size_of::<NgDriverPropertiesView>() == 40);
    assert!(offset_of!(NgDriverPropertiesView, properties) == 8);
    assert!(offset_of!(NgDriverPropertiesView, parameter_count) == 32);
    assert!(size_of::<NgDriverPropertiesReceiver>() == 16);
    assert!(size_of::<NgDriverConversionRequest>() == 40);
    assert!(offset_of!(NgDriverConversionRequest, decoding_bytes) == 24);
    assert!(size_of::<NgDriverConversionResult>() == 48);
    assert!(offset_of!(NgDriverConversionResult, object) == 16);
    assert!(size_of::<NgDriverConversionReceiver>() == 16);
    assert!(size_of::<NgReadExtension>() == 72);
    assert!(offset_of!(NgReadExtension, expected) == 8);
    assert!(offset_of!(NgReadExtension, channel) == 24);
    assert!(offset_of!(NgReadExtension, devices) == 40);
    assert!(offset_of!(NgReadExtension, publish) == 64);
    assert!(size_of::<NgPluginApiV5>() == 344);
    assert!(offset_of!(NgPluginApiV5, validate_driver_models) == 336);
    assert!(offset_of!(NgPluginApiV5, extend_southward_reads) == 328);
    assert!(offset_of!(NgPluginApiV5, commissioning_features) == 312);
    assert!(offset_of!(NgPluginApiV5, start_commissioning) == 320);
    assert!(offset_of!(NgPluginApiV5, poll_log_retirement) == 304);
    assert!(offset_of!(NgPluginApiV5, project_driver_properties) == 288);
    assert!(offset_of!(NgPluginApiV5, convert_driver_model) == 296);
    assert!(offset_of!(NgPluginApiV5, set_log_sink) == 88);
    assert!(offset_of!(NgPluginApiV5, identity) == 72);
    assert!(offset_of!(NgPluginApiV5, metadata) == 80);
    assert!(offset_of!(NgPluginApiV5, create_factory) == 104);
    assert!(offset_of!(NgPluginApiV5, release_factory) == 112);
    assert!(offset_of!(NgPluginApiV5, start_factory_operation) == 120);
    assert!(offset_of!(NgPluginApiV5, cancel_operation) == 128);
    assert!(offset_of!(NgPluginApiV5, release_operation) == 136);
    assert!(offset_of!(NgPluginApiV5, release_object) == 144);
    assert!(offset_of!(NgPluginApiV5, create_northward_instance) == 152);
    assert!(offset_of!(NgPluginApiV5, start_northward_operation) == 160);
    assert!(offset_of!(NgPluginApiV5, visit_factory_capabilities) == 168);
    assert!(offset_of!(NgPluginApiV5, create_southward_instance) == 176);
    assert!(offset_of!(NgPluginApiV5, start_southward_operation) == 184);
    assert!(offset_of!(NgPluginApiV5, southward_schedule) == 192);
    assert!(offset_of!(NgPluginApiV5, southward_session_capabilities) == 200);
    assert!(offset_of!(NgPluginApiV5, prepare_southward_collection) == 208);
    assert!(offset_of!(NgPluginApiV5, start_southward_collection) == 216);
    assert!(offset_of!(NgPluginApiV5, visit_collection) == 224);
    assert!(offset_of!(NgPluginApiV5, resolve_southward_control) == 232);
    assert!(offset_of!(NgPluginApiV5, start_southward_control) == 240);
    assert!(offset_of!(NgPluginApiV5, invoke_capability) == 248);
    assert!(offset_of!(NgPluginApiV5, borrow_capability_reply) == 256);
    assert!(offset_of!(NgPluginApiV5, southward_preparation_bytes) == 264);
    assert!(offset_of!(NgPluginApiV5, start_southward_material) == 272);
    assert!(offset_of!(NgPluginApiV5, retained_material_bytes) == 280);
};

/// Sanitize a length-delimited artifact label using the original host-facing text rules.
pub fn artifact_label(value: &'static str) -> Cow<'static, str> {
    if value.as_bytes().contains(&0) {
        Cow::Owned(value.replace('\0', " "))
    } else {
        Cow::Borrowed(value)
    }
}

#[doc(hidden)]
#[macro_export]
macro_rules! ng_native_artifact_entry_v5 {
    ($kind:expr, $component:expr, $name:expr, $description:expr, $schemas:ident,
     $set_sink:path, $set_level:path, $poll_logs:path, $create_factory:path, $release_factory:path,
     $start_factory_operation:expr, $create_northward:expr, $run_northward:expr,
     $visit_factory_capabilities:path, $create_southward:expr, $run_southward:expr,
     $southward_schedule:expr, $southward_session_capabilities:expr, $prepare_collection:expr,
     $start_collection:expr, $visit_collection:expr, $resolve_southward_control:expr,
     $start_southward_control:expr, $validate_driver_models:expr) => {
        unsafe extern "C" fn ng_gateway_identity_v5(
            receiver: $crate::ffi::abi::NgIdentityReceiver,
        ) -> u32 {
            let ::core::option::Option::Some(receive) = receiver.receive else {
                return $crate::ffi::abi::NG_STATUS_INVALID_BUFFER;
            };
            let identity = $crate::ffi::abi::NgPluginIdentityV5 {
                boot_contract: $crate::ffi::abi::NgByteSlice::from_static(
                    $crate::sdk::SDK_BOOT_CONTRACT.as_bytes(),
                ),
                sdk_version: $crate::ffi::abi::NgByteSlice::from_static(
                    $crate::sdk::SDK_VERSION.as_bytes(),
                ),
                build_id: $crate::ffi::abi::NgByteSlice::from_static(
                    $crate::sdk::SDK_BUILD_ID.as_bytes(),
                ),
            };
            // SAFETY: The host keeps the callback context alive for this synchronous call.
            unsafe { receive(receiver.context, &identity) }
        }

        unsafe extern "C" fn ng_gateway_metadata_v5(
            receiver: $crate::ffi::abi::NgMetadataReceiver,
        ) -> u32 {
            let ::core::option::Option::Some(receive) = receiver.receive else {
                return $crate::ffi::abi::NG_STATUS_INVALID_BUFFER;
            };
            static VERSION: ::std::sync::LazyLock<::std::borrow::Cow<'static, str>> =
                ::std::sync::LazyLock::new(|| {
                    $crate::ffi::abi::artifact_label(env!("CARGO_PKG_VERSION"))
                });
            static COMPONENT: ::std::sync::LazyLock<::std::borrow::Cow<'static, str>> =
                ::std::sync::LazyLock::new(|| $crate::ffi::abi::artifact_label($component));
            static NAME: ::std::sync::LazyLock<::std::borrow::Cow<'static, str>> =
                ::std::sync::LazyLock::new(|| $crate::ffi::abi::artifact_label($name));
            static DESCRIPTION: ::std::sync::LazyLock<
                ::core::option::Option<::std::borrow::Cow<'static, str>>,
            > = ::std::sync::LazyLock::new(|| ($description).map($crate::ffi::abi::artifact_label));
            let data = ::std::panic::catch_unwind(|| $crate::ffi::abi::NgPluginMetadataV5 {
                version: $crate::ffi::abi::NgByteSlice::from_static(VERSION.as_bytes()),
                component_type: $crate::ffi::abi::NgByteSlice::from_static(COMPONENT.as_bytes()),
                name: $crate::ffi::abi::NgByteSlice::from_static(NAME.as_bytes()),
                description: DESCRIPTION
                    .as_ref()
                    .map(|value| $crate::ffi::abi::NgByteSlice::from_static(value.as_bytes()))
                    .unwrap_or_else($crate::ffi::abi::NgByteSlice::absent),
                schemas_json: $crate::ffi::abi::NgByteSlice::from_static(&$schemas),
            });
            let ::core::result::Result::Ok(metadata) = data else {
                return $crate::ffi::abi::NG_STATUS_PLUGIN_FAILURE;
            };
            // SAFETY: The host keeps the callback context alive for this synchronous call.
            unsafe { receive(receiver.context, &metadata) }
        }

        unsafe extern "C" fn ng_gateway_log_sink_v5(sink: $crate::ffi::abi::NgLogSink) -> u32 {
            let result = ::std::panic::catch_unwind(|| {
                // SAFETY: The host stores this context for as long as the image can emit logs.
                unsafe { ($set_sink)(sink) }
            });
            result.unwrap_or($crate::ffi::abi::NG_STATUS_PLUGIN_FAILURE)
        }

        unsafe extern "C" fn ng_gateway_log_level_v5(level: u8) -> u32 {
            let result = ::std::panic::catch_unwind(|| ($set_level)(level));
            result.unwrap_or($crate::ffi::abi::NG_STATUS_PLUGIN_FAILURE)
        }

        unsafe extern "C" fn ng_gateway_poll_logs_v5() -> u32 {
            ::std::panic::catch_unwind(|| ($poll_logs)())
                .unwrap_or($crate::ffi::abi::NG_STATUS_PLUGIN_FAILURE)
        }

        /// Discover the native table belonging to this plugin artifact.
        #[unsafe(no_mangle)]
        pub extern "C" fn ng_gateway_plugin_v5(
            requested_major: u16,
            minimum_size: u32,
        ) -> *const $crate::ffi::abi::NgPluginApiV5 {
            static API: $crate::ffi::abi::NgPluginApiV5 = $crate::ffi::abi::NgPluginApiV5 {
                poll_log_retirement: Some(ng_gateway_poll_logs_v5),
                validate_driver_models: $validate_driver_models,
                commissioning_features: if $kind == $crate::ffi::abi::NG_PLUGIN_SOUTHWARD {
                    ::core::option::Option::Some($crate::ffi::commissioning::features)
                } else {
                    ::core::option::Option::None
                },
                extend_southward_reads: if $kind == $crate::ffi::abi::NG_PLUGIN_SOUTHWARD {
                    ::core::option::Option::Some($crate::ffi::southward_instance::extend_reads)
                } else {
                    ::core::option::Option::None
                },
                start_commissioning: if $kind == $crate::ffi::abi::NG_PLUGIN_SOUTHWARD {
                    ::core::option::Option::Some($crate::ffi::commissioning::start)
                } else {
                    ::core::option::Option::None
                },
                descriptor: $crate::ffi::abi::NgPluginDescriptor {
                    capabilities: $crate::ffi::abi::NG_CAPABILITY_METADATA
                        | $crate::ffi::abi::NG_CAPABILITY_LOG
                        | $crate::ffi::abi::NG_CAPABILITY_FACTORY
                        | $crate::ffi::abi::NG_CAPABILITY_OPERATIONS
                        | $crate::ffi::abi::NG_CAPABILITY_FACTORY_MANIFEST
                        | $crate::ffi::abi::NG_CAPABILITY_OBSERVATION
                        | if $kind == $crate::ffi::abi::NG_PLUGIN_NORTHWARD {
                            $crate::ffi::abi::NG_CAPABILITY_NORTHWARD_INSTANCE
                        } else {
                            $crate::ffi::abi::NG_CAPABILITY_SOUTHWARD_INSTANCE
                        },
                    ..$crate::ffi::abi::NgPluginDescriptor::new(
                        $kind,
                        $crate::sdk::NATIVE_ABI_FINGERPRINT,
                    )
                },
                table_size: ::core::mem::size_of::<$crate::ffi::abi::NgPluginApiV5>() as u32,
                reserved: 0,
                identity: ::core::option::Option::Some(ng_gateway_identity_v5),
                metadata: ::core::option::Option::Some(ng_gateway_metadata_v5),
                set_log_sink: ::core::option::Option::Some(ng_gateway_log_sink_v5),
                set_max_log_level: ::core::option::Option::Some(ng_gateway_log_level_v5),
                create_factory: ::core::option::Option::Some($create_factory),
                release_factory: ::core::option::Option::Some($release_factory),
                start_factory_operation: $start_factory_operation,
                cancel_operation: ::core::option::Option::Some($crate::ffi::operation::cancel),
                release_operation: ::core::option::Option::Some($crate::ffi::operation::release),
                release_object: ::core::option::Option::Some($crate::ffi::object::release),
                create_northward_instance: $create_northward,
                start_northward_operation: $run_northward,
                visit_factory_capabilities: ::core::option::Option::Some(
                    $visit_factory_capabilities,
                ),
                create_southward_instance: $create_southward,
                start_southward_operation: $run_southward,
                southward_schedule: $southward_schedule,
                southward_session_capabilities: $southward_session_capabilities,
                prepare_southward_collection: $prepare_collection,
                start_southward_collection: $start_collection,
                visit_collection: $visit_collection,
                resolve_southward_control: $resolve_southward_control,
                start_southward_control: $start_southward_control,
                invoke_capability: ::core::option::Option::Some(
                    $crate::ffi::capability_invoke::start,
                ),
                borrow_capability_reply: ::core::option::Option::Some(
                    $crate::ffi::capability_invoke::body,
                ),
                southward_preparation_bytes: if $kind == $crate::ffi::abi::NG_PLUGIN_SOUTHWARD {
                    ::core::option::Option::Some($crate::ffi::factory::preparation_bytes)
                } else {
                    ::core::option::Option::None
                },
                start_southward_material: if $kind == $crate::ffi::abi::NG_PLUGIN_SOUTHWARD {
                    ::core::option::Option::Some($crate::ffi::southward_material::start)
                } else {
                    ::core::option::Option::None
                },
                retained_material_bytes: if $kind == $crate::ffi::abi::NG_PLUGIN_SOUTHWARD {
                    ::core::option::Option::Some($crate::ffi::southward_material::retained_bytes)
                } else {
                    ::core::option::Option::None
                },
                project_driver_properties: if $kind == $crate::ffi::abi::NG_PLUGIN_SOUTHWARD {
                    ::core::option::Option::Some($crate::ffi::driver_properties::project)
                } else {
                    ::core::option::Option::None
                },
                convert_driver_model: if $kind == $crate::ffi::abi::NG_PLUGIN_SOUTHWARD {
                    ::core::option::Option::Some($crate::ffi::driver_conversion::convert)
                } else {
                    ::core::option::Option::None
                },
            };
            if requested_major != $crate::ffi::abi::NG_ABI_MAJOR || minimum_size > API.table_size {
                return ::core::ptr::null();
            }
            &API
        }
    };
}
