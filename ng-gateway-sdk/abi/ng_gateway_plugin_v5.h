#ifndef NG_GATEWAY_PLUGIN_V5_H
#define NG_GATEWAY_PLUGIN_V5_H

#include <stdint.h>

#define NG_ABI_MAJOR 5

#define NG_ABI_MINOR 0

#define NG_SDK_CONTRACT_MAJOR 0

#define NG_SDK_CONTRACT_MINOR 7

#define NG_SDK_CONTRACT_PATCH 0

#define NG_NORTHWARD_ENCODING_CANONICAL_BINARY 1

#define NG_PLUGIN_SOUTHWARD 1

#define NG_PLUGIN_NORTHWARD 2

#define NG_PLATFORM_LINUX_X86_64 1

#define NG_PLATFORM_LINUX_AARCH64 2

#define NG_PLATFORM_MACOS_X86_64 3

#define NG_PLATFORM_MACOS_AARCH64 4

#define NG_CAPABILITY_METADATA 1

#define NG_CAPABILITY_LOG 2

#define NG_CAPABILITY_FACTORY 4

#define NG_CAPABILITY_OPERATIONS 8

#define NG_CAPABILITY_NORTHWARD_INSTANCE 16

#define NG_CAPABILITY_FACTORY_MANIFEST 32

#define NG_CAPABILITY_SOUTHWARD_INSTANCE 64

#define NG_CAPABILITY_OBSERVATION 128

#define NG_CAPABILITY_MAX_DEFINITIONS 16

#define NG_CAPABILITY_OS_WINDOWS 1

#define NG_CAPABILITY_OS_LINUX 2

#define NG_CAPABILITY_OS_MACOS 3

#define NG_CAPABILITY_REQUIRES_READY 1

#define NG_STATUS_OK 0

#define NG_STATUS_INVALID_BUFFER 1

#define NG_STATUS_PLUGIN_FAILURE 2

#define NG_STATUS_RESOURCE_LIMIT 3

#define NG_STATUS_RESOURCE_RETIRED 4

#define NG_STATUS_BUSY 5

#define NG_STATUS_NATIVE_IO 6

#define NG_STATUS_CANCELLED 7

#define NG_STATUS_CONFIGURATION 8

#define NG_STATUS_EXPIRED 9

#define NG_STATUS_SHUTDOWN_INCOMPLETE 11

#define NG_STATUS_DELIVERY_DISCONNECTED 12

#define NG_STATUS_DELIVERY_PAYLOAD 13

#define NG_STATUS_DELIVERY_TRANSIENT 14

#define NG_STATUS_DELIVERY_CAPACITY_INPUT 15

#define NG_STATUS_DELIVERY_CAPACITY_OTHER 16

#define NG_STATUS_SAMPLE_INACTIVE 17

#define NG_STATUS_SAMPLE_UNAVAILABLE 18

#define NG_STATUS_SAMPLE_RETIREMENT_UNCONFIRMED 19

#define NG_STATUS_SAMPLE_REVISION_EXHAUSTED 20

#define NG_STATUS_SAMPLE_UNREGISTERED_DEVICE 21

#define NG_STATUS_SAMPLE_UNREGISTERED_POINT 22

#define NG_STATUS_SAMPLE_INVALID 23

#define NG_STATUS_SAMPLE_TYPE_MISMATCH 24

#define NG_STATUS_SAMPLE_UNSUPPORTED 25

#define NG_STATUS_SAMPLE_CAPACITY 26

#define NG_STATUS_SAMPLE_ADMISSION_EXPIRED 27

#define NG_STATUS_SAMPLE_MISSING_BASELINE 28

#define NG_STATUS_REVOCATION_VALIDATION 29

#define NG_STATUS_REVOCATION_CAPACITY 30

#define NG_STATUS_ETHERNET_STATE 31

#define NG_STATUS_CONTROL_AUTHORITY_REVOKED 32

#define NG_STATUS_CONTROL_STATE 33

#define NG_STATUS_CAPABILITY_UNSUPPORTED 34
/* No message or side effect was submitted. The host may split a point batch. */
#define NG_STATUS_DELIVERY_UNSENT_TOO_LARGE 35

/**
 * The effect may have occurred. The host must not schedule a blind retry.
 */
#define NG_STATUS_DELIVERY_UNKNOWN 36

#define NG_ETHERNET_CAPTURE_LEASE 1

#define NG_ETHERNET_RUNTIME_LEASE 2

#define NG_REVOCATION_ADMIT 1

#define NG_CRL_GENERATION_SIZE 104

#define NG_SAMPLE_TELEMETRY_BATCH 1

#define NG_SAMPLE_ATTRIBUTE_BATCH 2

#define NG_SAMPLE_WORK_RESERVE 1

#define NG_SAMPLE_WORK_ROLLBACK 2

#define NG_SAMPLE_WORK_ATTACHED 1

#define NG_FACTORY_DEBUG 1

#define NG_FACTORY_CONVERT_CONFIG 1

#define NG_FACTORY_VALIDATE_TRANSITION 2

#define NG_FACTORY_CREATE_NORTHWARD 3

#define NG_FACTORY_CONVERT_DEVICE 4

#define NG_FACTORY_CONVERT_POINT 5

#define NG_FACTORY_CONVERT_ACTION 6

#define NG_FACTORY_CREATE_SOUTHWARD 7

#define NG_FACTORY_PREPARE_MATERIAL 8

#define NG_FACTORY_VERIFY_MATERIAL 9

#define NG_FACTORY_COMMISSIONING_SESSION 10

#define NG_FACTORY_COMMISSIONING_COMMAND 11

#define NG_NORTHWARD_START 1

#define NG_NORTHWARD_STOP 2

/**
 * Starts one operation owning both admission and its independent transport completion.
 */
#define NG_NORTHWARD_DELIVER 3

#define NG_SOUTHWARD_START 1

#define NG_SOUTHWARD_STOP 2

#define NG_SOUTHWARD_COLLECT 3

#define NG_SOUTHWARD_EXECUTE_CONTROL 4

#define NG_COLLECTION_OBSERVED 1

#define NG_COLLECTION_UNAVAILABLE 2

#define NG_COLLECTION_MISSING 3

#define NG_CONTROL_CLAIM_OBJECT 1

#define NG_CONTROL_CLAIM_RANGE 2

#define NG_CONTROL_CLAIM_WHOLE 3

#define NG_CONTROL_REQUIRES_TERMINATION 1

#define NG_CONTROL_REQUIRES_RELEASE 2
#define NG_CONTROL_BINDING_DIAGNOSTIC_BYTES 256

#define NG_CONTROL_PROGRESS_PREFLIGHT 1

#define NG_CONTROL_DISPATCH_PARAMETER_WRITE 2

#define NG_CONTROL_DISPATCH_ACTION 3

#define NG_CONTROL_DISPATCH_SELECT 4

#define NG_CONTROL_DISPATCH_SELECT_WITH_VALUE 5

#define NG_CONTROL_DISPATCH_OPERATE 6

#define NG_CONTROL_DISPATCH_CANCEL 7

#define NG_CONTROL_PROGRESS_SELECTED 8

#define NG_CONTROL_PROGRESS_AWAITING_TERMINATION 9

#define NG_CONTROL_TERMINATION_SUCCEEDED 10

#define NG_CONTROL_TERMINATION_REJECTED 11

#define NG_CONTROL_TERMINATION_PARTIAL 12

#define NG_CONTROL_PROGRESS_RELEASE_PENDING 13

#define NG_CONTROL_PROGRESS_SELECTION_RELEASED 14

#define NG_CONTROL_PROGRESS_SELECTION_CANCELLED 15

#define NG_TRANSPORT_BYTES_IN 1

#define NG_TRANSPORT_BYTES_OUT 2

#define NG_SCALAR_BOOLEAN 0

#define NG_SCALAR_I8 1

#define NG_SCALAR_U8 2

#define NG_SCALAR_I16 3

#define NG_SCALAR_U16 4

#define NG_SCALAR_I32 5

#define NG_SCALAR_U32 6

#define NG_SCALAR_I64 7

#define NG_SCALAR_U64 8

#define NG_SCALAR_F32 9

#define NG_SCALAR_F64 10

#define NG_SCALAR_TEXT 11

#define NG_SCALAR_BINARY 12

#define NG_SCALAR_TIMESTAMP 13

#define NG_SCALAR_I128 14

#define NG_SAMPLE_NO_VALUE -1

#define NG_SAMPLE_QUALITY_UNKNOWN 0

#define NG_SAMPLE_QUALITY_GOOD 1

#define NG_SAMPLE_QUALITY_QUESTIONABLE 2

#define NG_SAMPLE_QUALITY_INVALID 3

#define NG_SAMPLE_FRESHNESS_UNKNOWN 0

#define NG_SAMPLE_FRESHNESS_CURRENT 1

#define NG_SAMPLE_FRESHNESS_RECOVERING 2

#define NG_SAMPLE_FRESHNESS_STALE 3

#define NG_SAMPLE_OBSERVATION 1

#define NG_SAMPLE_FRESHNESS_UPDATE 2

#define NG_SAMPLE_SOURCE_GAP 3

#define NG_SAMPLE_TIME_NOT_OBSERVED 0

#define NG_SAMPLE_TIME_NOT_PROVIDED 1

#define NG_SAMPLE_TIME_NOT_BOUND 2

#define NG_SAMPLE_TIME_PARTIAL 3

#define NG_SAMPLE_TIME_UNINTERPRETED 4

#define NG_SAMPLE_TIME_INVALID 5

#define NG_SAMPLE_TIME_PROVIDED 6

#define NG_SAMPLE_PROTOCOL_TIME_ABSENT 0

#define NG_SAMPLE_PROTOCOL_TIME_UPSTREAM 1

#define NG_SAMPLE_PROTOCOL_TIME_REPORT 2

#define NG_SAMPLE_PROTOCOL_TIME_DATASET 3

#define NG_SAMPLE_OPTION_UNKNOWN 0

#define NG_SAMPLE_OPTION_FALSE 1

#define NG_SAMPLE_OPTION_TRUE 2

#define NG_SAMPLE_CLOCK_PRESENT 1

#define NG_SAMPLE_CLOCK_ACCURACY 2

#define NG_SAMPLE_ORIGIN_CONFIG 1

#define NG_SAMPLE_ORIGIN_SESSION 2

#define NG_SAMPLE_ORIGIN_SOURCE 4

#define NG_PATCH_SOURCE_QUALITY 1

#define NG_PATCH_TIME_UNCHANGED 0

#define NG_PATCH_TIME_PROVIDED 1

#define NG_PATCH_TIME_UNAVAILABLE 2

#define NG_DELIVERY_TRANSPORT_FLUSHED 1

#define NG_DELIVERY_BROKER_ACKNOWLEDGED 2

#define NG_DELIVERY_APPLIED_LOCALLY 3

#define NG_DELIVERY_NOT_APPLICABLE 4

#define NG_DELIVERY_RECEIPT_SIZE 17

#define NG_HOST_EXTENSION_EXECUTE 1

#define NG_OBSERVER_STATE 1

#define NG_OBSERVER_FAILURE 2

#define NG_OBSERVER_BACKOFF 3

#define NG_POINT_BY_ID 1

#define NG_POINT_BY_PATH 2

#define NG_POINT_LIST 3

#define NG_POINT_MIN 1

#define NG_POINT_MAX 2

#define NG_POINT_SCALE 4

#define NG_POINT_OFFSET 8

#define NG_POINT_NEGATE 16

#define NG_SCOPE_APP 1

#define NG_SCOPE_ALL 2

#define NG_POINT_CHANGE_BATCH 3

#define NG_POINT_CHANGE_RESCAN 4

#define NG_SUBSCRIBE_SCOPE 1

#define NG_SUBSCRIBE_POINTS 2

#define NG_HOST_NORTHWARD_SUBMIT 1

#define NG_HOST_NORTHWARD_RESERVE 2

#define NG_INGRESS_RECEIPT_SIZE 17

#define NG_INGRESS_QUEUED 1

#define NG_INGRESS_REGISTERED 2

#define NG_INGRESS_REJECTED 3

#define NG_INGRESS_INVALID_PAYLOAD 4

#define NG_INGRESS_UNKNOWN 5

#define NG_INGRESS_UNAVAILABLE 6

#define NG_OBJECT_NONE 0

#define NG_OBJECT_DRIVER_CHANNEL 1

#define NG_OBJECT_PLUGIN_CONFIG 2

#define NG_OBJECT_INGRESS_RESERVATION 3

#define NG_OBJECT_NORTHWARD_INSTANCE 4

#define NG_OBJECT_DRIVER_DEVICE 6

#define NG_OBJECT_DRIVER_POINT 7

#define NG_OBJECT_DRIVER_ACTION 8

#define NG_OBJECT_SOUTHWARD_INSTANCE 9

#define NG_OBJECT_COLLECTION_PLAN 10

#define NG_OBJECT_COLLECTION_OUTCOME 11

#define NG_OBJECT_CAPABILITY_REPLY 12

#define NG_OBJECT_ENGINEERING_ORIGINAL 13

#define NG_OBJECT_PREPARED_MATERIAL 14

#define NG_OBJECT_ENGINEERING_ARTIFACT 15

#define NG_OBJECT_ENGINEERING_COMPILATION 16

#define NG_OBJECT_ENGINEERING_MODEL_INPUT 17

#define NG_OBJECT_COMMISSIONING_SESSION 18

#define NG_CAPABILITY_INVOKE 1

#define NG_ENGINEERING_READ_ORIGINAL 1

#define NG_ENGINEERING_COMPILE 2

#define NG_ENGINEERING_READ_MODEL_INPUT 3

#define NG_ORIGINAL_DOCUMENT 1

#define NG_ORIGINAL_SCL 2

#define NG_ORIGINAL_NSD 3

#define NG_ORIGINAL_MMS 4

#define NG_ORIGINAL_DRAFT_MMS 5

#define NG_ORIGINAL_MMS_DECLARATION_PRESENT 1

#define NG_ORIGINAL_NSD_DATA 1

#define NG_ORIGINAL_NSD_SERVICE 2

#define NG_ORIGINAL_NSD_APPLICABILITY 3

/**
 * SDK contract checked independently of the native ABI version.
 */
typedef struct {
  uint16_t major;
  uint16_t minor;
  uint16_t patch;
  uint16_t reserved;
} NgSdkContract;
#define NgSdkContract_CURRENT (NgSdkContract){ .major = NG_SDK_CONTRACT_MAJOR, .minor = NG_SDK_CONTRACT_MINOR, .patch = NG_SDK_CONTRACT_PATCH, .reserved = 0 }

/**
 * Fixed prefix returned before any plugin callbacks are invoked.
 */
typedef struct {
  uint32_t struct_size;
  uint16_t abi_major;
  uint16_t abi_minor;
  NgSdkContract sdk;
  uint32_t platform;
  uint32_t kind;
  uint64_t capabilities;
  uint8_t abi_fingerprint[32];
} NgPluginDescriptor;

/**
 * Bytes borrowed from the same mapped plugin during a synchronous query.
 */
typedef struct {
  const uint8_t *data;
  uint64_t len;
} NgByteSlice;

/**
 * Build identity available before schema generation or runtime initialization.
 */
typedef struct {
  NgByteSlice boot_contract;
  NgByteSlice sdk_version;
  NgByteSlice build_id;
} NgPluginIdentityV5;

/**
 * Host callback consuming the identity before the synchronous call returns.
 */
typedef struct {
  void *context;
  uint32_t (*receive)(void*, const NgPluginIdentityV5*);
} NgIdentityReceiver;

/**
 * Metadata queried only after the host accepts the artifact identity.
 */
typedef struct {
  NgByteSlice version;
  NgByteSlice component_type;
  NgByteSlice name;
  NgByteSlice description;
  NgByteSlice schemas_json;
} NgPluginMetadataV5;

/**
 * Host callback consuming metadata before the library retires its borrow.
 */
typedef struct {
  void *context;
  uint32_t (*receive)(void*, const NgPluginMetadataV5*);
} NgMetadataReceiver;

/**
 * Borrowed host log callbacks retained by the original image owner.
 */
typedef struct {
  void *user_data;
  void (*emit_json)(void*, const uint8_t*, uint64_t);
  void (*emit_batch_json)(void*, const uint8_t*, uint64_t);
} NgLogSink;

/**
 * Current aggregate accounting from the original host byte domain.
 */
typedef struct {
  uint64_t limit;
  uint64_t used;
} NgBudgetUsage;

/**
 * Retained accounting callbacks for the original host byte domain.
 */
typedef struct {
  void *context;
  uint64_t generation;
  uint32_t (*retain_context)(void*);
  uint32_t (*release_context)(void*);
  uint32_t (*reserve)(void*, uint64_t);
  uint32_t (*relinquish)(void*, uint64_t);
  NgBudgetUsage (*usage)(void*);
} NgHostBudget;

/**
 * Applied host topology and retained accounting for one factory creation.
 */
typedef struct {
  NgHostBudget budget;
  uint32_t worker_threads;
  uint32_t max_blocking_threads;
  uint32_t flags;
  uint32_t reserved;
  /** Absolute installation path, borrowed only through create_factory; native bytes on Unix. */
  NgByteSlice installation_root;
  /** Converted driver model storage. Retain for the full handle lifetime. */
  NgHostBudget model_budget;
} NgFactoryBootstrap;

/**
 * One plugin-owned factory. The creating table releases the opaque address.
 */
typedef void *NgFactoryHandle;

/**
 * Caller storage for an owned handle or the original native I/O error number.
 */
typedef struct {
  NgFactoryHandle handle;
  int32_t os_error;
  uint32_t reserved;
} NgFactoryResult;

/**
 * One accepted operation and its originating logical generation.
 */
typedef struct {
  uint64_t id;
  uint64_t generation;
} NgOperationKey;

/**
 * An owner-side reference that remains live until its paired release.
 */
typedef struct {
  void *context;
  uint32_t (*retain)(void*);
  uint32_t (*release)(void*);
} NgRetainedContext;

/**
 * Typed native-owned configuration. The issuing image alone releases its address.
 */
typedef struct {
  void *handle;
  uint32_t kind;
  uint32_t reserved;
} NgNativeObject;

/**
 * Immutable input backed by the retained allocation through actual consumption.
 */
typedef struct {
  NgRetainedContext owner;
  NgByteSlice bytes;
  NgNativeObject objects[2];
} NgOperationInput;

/**
 * Terminal outcome. Bytes are borrowed; an object transfers only when accepted.
 */
typedef struct {
  uint32_t status;
  uint32_t reserved;
  NgByteSlice bytes;
  NgNativeObject object;
} NgOperationOutcome;

/**
 * Retained host receipt for exactly one terminal completion.
 */
typedef struct {
  NgRetainedContext owner;
  uint32_t (*finish)(void*, NgOperationKey, NgOperationOutcome);
} NgOperationReceiver;

/**
 * One native operation with its owned asynchronous lifetimes.
 */
typedef struct {
  NgOperationKey key;
  NgOperationInput input;
  NgOperationReceiver receiver;
  uint32_t operation;
  uint32_t reserved;
} NgOperationRequest;

/**
 * Plugin-owned cancellation permission for a single accepted operation.
 */
typedef void *NgOperationHandle;

/**
 * An app-scoped extension store given to a retained native instance by the host.
 */
typedef struct {
  NgRetainedContext owner;
  uint64_t generation;
  uint32_t (*start)(void*, NgOperationRequest, NgOperationHandle*);
  uint32_t (*cancel)(NgOperationHandle, NgOperationKey);
  uint32_t (*acknowledge)(NgOperationHandle, NgOperationKey);
  uint32_t (*release)(NgOperationHandle);
} NgHostExtensionStore;

/**
 * One synchronous app-scoped point lookup. Only path lookups borrow strings.
 */
typedef struct {
  uint32_t kind;
  int32_t point_id;
  NgByteSlice channel;
  NgByteSlice device;
  NgByteSlice point_key;
} NgPointLookup;

/**
 * The issuing host lends a point metadata batch through the receiver call.
 */
typedef struct {
  int32_t point_id;
  int32_t channel_id;
  int32_t device_id;
  int16_t data_type;
  int16_t point_type;
  int16_t access_mode;
  int16_t logical_type;
  uint32_t flags;
  uint8_t minimum[16];
  uint8_t maximum[16];
  uint64_t scale_bits;
  uint64_t offset_bits;
  NgByteSlice channel_name;
  NgByteSlice device_name;
  NgByteSlice point_name;
  NgByteSlice point_key;
  NgByteSlice unit;
  NgByteSlice description;
} NgPointMetadata;

/**
 * The receiving subsystem may read this contiguous batch during one callback.
 */
typedef struct {
  void *context;
  uint32_t (*receive)(void*, const NgPointMetadata*, uint64_t);
} NgPointReceiver;

/**
 * Point metadata lookups are bound to the host-installed application's authority.
 */
typedef struct {
  NgRetainedContext owner;
  uint32_t (*lookup)(void*, NgPointLookup, NgPointReceiver);
} NgHostPointMetadata;

/**
 * One borrowed contiguous array of point identities.
 */
typedef struct {
  const int32_t *data;
  uint64_t len;
} NgPointIds;

/**
 * Live application scope or one borrowed batch of authorized point identities.
 */
typedef struct {
  uint32_t kind;
  int32_t app_id;
  int32_t device_id;
  uint32_t reserved;
  NgPointIds added;
  NgPointIds updated;
  NgPointIds removed;
} NgRuntimeNotice;

/**
 * Event context retained through the underlying host subscription.
 */
typedef struct {
  NgRetainedContext owner;
  uint32_t (*deliver)(void*, NgRuntimeNotice);
} NgRuntimeSink;

/**
 * One long-lived application subscription and its terminal receipt.
 */
typedef struct {
  NgOperationKey key;
  NgRuntimeSink changes;
  NgOperationReceiver terminal;
  uint32_t kind;
  uint32_t reserved;
} NgRuntimeSubscribe;

/**
 * Runtime notices originate only from the host's installed application.
 */
typedef struct {
  NgRetainedContext owner;
  uint64_t generation;
  uint32_t (*subscribe)(void*, NgRuntimeSubscribe, NgOperationHandle*);
  uint32_t (*cancel)(NgOperationHandle, NgOperationKey);
  uint32_t (*release)(NgOperationHandle);
} NgHostRuntimeChanges;

/**
 * Scoped observer that consumes a borrowed supervision event in the original host.
 */
typedef struct {
  NgRetainedContext owner;
  uint32_t (*report)(void*, uint32_t, NgByteSlice);
} NgHostObserver;

/**
 * Tagged host reply. Only registered operations and durable refusals carry a nonzero UUID.
 */
typedef struct {
  uint8_t kind;
  uint8_t identity[16];
} NgIngressReceipt;

/**
 * One business event with the earliest receipt tick from the host's monotonic epoch.
 */
typedef struct {
  NgOperationRequest request;
  uint64_t received_ns;
  uint32_t flags;
  uint32_t reserved;
} NgNorthwardSubmission;

/**
 * A synchronous publication consuming one previously issued host queue reservation.
 */
typedef struct {
  NgNativeObject reservation;
  uint64_t received_ns;
  NgByteSlice bytes;
} NgReservedNorthwardSubmission;

/**
 * The originating app's event sink. The serialized payload supplies no app authority.
 */
typedef struct {
  NgRetainedContext owner;
  uint64_t generation;
  uint32_t (*now_ns)(void*, uint64_t*);
  uint32_t (*submit)(void*, NgNorthwardSubmission, NgOperationHandle*);
  uint32_t (*reserve)(void*, NgOperationRequest, NgOperationHandle*);
  uint32_t (*publish_reserved)(void*, NgReservedNorthwardSubmission);
  uint32_t (*release_reservation)(NgNativeObject);
  uint32_t (*cancel)(NgOperationHandle, NgOperationKey);
  uint32_t (*release)(NgOperationHandle);
} NgHostNorthwardIngress;

/**
 * Install the original app inputs before the native factory creates its instance.
 */
typedef struct {
  NgOperationRequest request;
  int32_t app_id;
  uint32_t reserved;
  NgHostExtensionStore extension;
  NgHostPointMetadata metadata;
  NgHostRuntimeChanges changes;
  NgHostObserver observer;
  NgHostNorthwardIngress ingress;
} NgNorthwardInstanceRequest;

/**
 * Complete host fencing identity attached to one northward delivery attempt.
 */
typedef struct {
  uint64_t app_instance_id;
  uint64_t sink_session_generation;
  uint64_t route_generation;
  uint64_t repair_generation;
} NgDeliveryFencing;

/**
 * A northward operation. Delivery admission carries fixed-length fencing, compact binary encoding
 * discriminant, limits, and the original owner's remaining monotonic deadline callback.
 */
typedef struct {
  NgOperationRequest request;
  uint8_t delivery_id[16];
  NgDeliveryFencing fencing;
  uint64_t max_payload_bytes;
  uint64_t receiving_bytes;
  uint64_t retained_bytes;
  uint32_t payload_encoding;
  uint32_t reserved;
  uint32_t (*remaining_ns)(void*, uint64_t*);
  uint32_t (*record_output)(void*, NgByteSlice);
} NgNorthwardOperationRequest;

/**
 * One definition borrowed only while delivering its synchronous visitor call.
 */
typedef struct {
  NgByteSlice id;
  NgByteSlice permission_scope;
  NgByteSlice resource;
  NgByteSlice resource_operation;
  NgByteSlice request_schema;
  NgByteSlice response_schema;
  uint64_t max_request_bytes;
  uint64_t max_response_bytes;
  uint64_t timeout_ms;
  uint8_t platforms[3];
  uint8_t platform_count;
  uint32_t flags;
} NgCapabilityDefinition;

/**
 * Enumerate the exact installed factory definitions. An empty factory makes no visits.
 */
typedef struct {
  void *context;
  uint32_t (*visit)(void*, const NgCapabilityDefinition*);
} NgCapabilityVisitor;

/**
 * Original converted device and point objects, all from one verified image.
 */
typedef struct {
  NgNativeObject device;
  const NgNativeObject *points;
  uint64_t point_count;
} NgSouthwardDevice;

/**
 * A verified CRL generation supplied by a native connector. The number is
 * unsigned and big-endian, padded to its fixed twenty-octet representation.
 */
typedef struct {
  uint8_t scope[32];
  uint8_t number[20];
  uint32_t reserved;
  uint8_t fingerprint[32];
  int64_t this_update;
  int64_t next_update;
} NgCrlGeneration;

/**
 * Synchronous borrow of the authenticated connector's complete CRL batch.
 */
typedef struct {
  const NgCrlGeneration *generations;
  uint64_t count;
} NgCrlBatch;

/**
 * Read remaining authority from the original submitter during a synchronous call.
 * Zero remaining time represents an already elapsed deadline.
 */
typedef struct {
  const void *context;
  uint32_t (*remaining_ns)(const void*, uint64_t*);
} NgDeadline;

/**
 * Admit a complete verified CRL batch. Input bytes contain consecutive
 * NG_CRL_GENERATION_SIZE records with little-endian signed timestamps.
 */
typedef struct {
  NgOperationRequest operation;
  NgDeadline deadline;
} NgRevocationAdmission;

/**
 * Compare a native connector's authenticated evidence to the original durable floor.
 */
typedef struct {
  NgRetainedContext owner;
  uint64_t generation;
  uint32_t (*check)(void*, NgCrlBatch);
  uint32_t (*admit)(void*, NgRevocationAdmission, NgOperationHandle*);
  uint32_t (*cancel)(NgOperationHandle, NgOperationKey);
  uint32_t (*release)(NgOperationHandle);
} NgHostRevocationAuthority;

/**
 * Original exclusive interface or independent runtime byte admission.
 */
typedef struct {
  uint32_t interface_index;
  uint32_t kind;
  uint64_t bytes;
} NgEthernetLeaseRequest;

typedef void *NgEthernetLeaseHandle;

/**
 * One original registry snapshot, expressed in fixed-width host accounting units.
 */
typedef struct {
  uint8_t owner_id[16];
  uint64_t max_interfaces;
  uint64_t used_interfaces;
  uint64_t peak_interfaces;
  uint64_t max_bytes;
  uint64_t total_bytes;
  uint64_t capture_bytes;
  uint64_t runtime_bytes;
  uint64_t peak_bytes;
  uint64_t refused_occupied_interface;
  uint64_t refused_interface_count;
  uint64_t refused_capture_bytes;
  uint64_t refused_runtime_bytes;
} NgEthernetCaptureObservation;

/**
 * The original host-wide capture and runtime admission registry.
 */
typedef struct {
  NgRetainedContext owner;
  uint32_t (*acquire)(void*, NgEthernetLeaseRequest, NgEthernetLeaseHandle*);
  uint32_t (*observe)(void*, NgEthernetCaptureObservation*);
  uint32_t (*release)(NgEthernetLeaseHandle);
} NgHostEthernetCapture;

/**
 * One exact configuration and connection association issued by the original channel.
 */
typedef struct {
  uint64_t config_epoch;
  uint64_t session_epoch;
} NgSampleGeneration;

/**
 * Lifetime authority of the original channel's sample producer.
 */
typedef struct {
  NgRetainedContext owner;
  uint32_t (*current)(void*, NgSampleGeneration*);
  uint32_t (*retire)(void*, NgSampleGeneration);
} NgHostSampleGeneration;

/**
 * The original source's device and point groups. Only the actual sample
 * fields enter the latest-state owner; presentation labels belong to the host.
 */
typedef struct {
  int32_t device_id;
  uint32_t kind;
  uint64_t point_counts[3];
} NgSampleBatchEnvelope;

/**
 * One typed value borrowed for a synchronous call. Numbers use little-endian
 * bytes with zero padding. Text and binary use the borrowed slice and zero inline bytes.
 */
typedef struct {
  int16_t data_type;
  uint8_t reserved[6];
  uint8_t inline_bytes[16];
  NgByteSlice dynamic;
} NgScalarValue;

/**
 * Optional original protocol evidence. The complete absence has zero fields.
 */
typedef struct {
  NgByteSlice protocol;
  NgByteSlice bytes;
  uint16_t bit_len;
  uint8_t reserved[6];
} NgSampleRawQuality;

/**
 * Normalized quality and its original source representation.
 */
typedef struct {
  NgSampleRawQuality raw;
  uint8_t validity;
  uint8_t test;
  uint8_t reserved[6];
} NgSampleSourceQuality;

/**
 * Optional clock quality and its known, unknown, or false indications.
 */
typedef struct {
  NgSampleRawQuality raw;
  uint8_t flags;
  uint8_t validity;
  uint8_t clock_failure;
  uint8_t clock_not_synchronized;
  uint8_t leap_seconds_known;
  uint8_t summer_time;
  uint8_t substituted;
  uint8_t accuracy;
} NgSampleClockQuality;

/**
 * Source identity and optional epochs independent of the host's admission fence.
 */
typedef struct {
  NgByteSlice source_id;
  uint64_t config_epoch;
  uint64_t session_epoch;
  uint64_t source_epoch;
  uint32_t flags;
  uint32_t reserved;
} NgSampleOrigin;

/**
 * One optional absolute UTC observation, preserving the nanosecond field.
 */
typedef struct {
  int64_t unix_seconds;
  uint32_t nanoseconds;
  uint32_t present;
} NgSampleUtc;

/**
 * A complete sample. Dynamic fields are borrowed only during synchronous transfer.
 */
typedef struct {
  int32_t point_id;
  uint8_t freshness;
  uint8_t update_kind;
  uint8_t source_time_status;
  uint8_t protocol_time_kind;
  NgByteSlice point_key;
  NgScalarValue value;
  NgSampleSourceQuality source_quality;
  NgSampleClockQuality clock_quality;
  NgSampleOrigin origin;
  NgSampleUtc source_time;
  NgSampleUtc protocol_time;
  NgSampleUtc received_time;
  NgSampleUtc state_changed_at;
} NgPointSample;

/**
 * A synchronous borrowed source. Each output record is exclusively owned by
 * the host until the callback returns, with dynamic fields valid through accept.
 */
typedef struct {
  const void *context;
  uint64_t envelope_count;
  uint32_t (*envelope)(const void*, uint64_t, NgSampleBatchEnvelope*);
  uint32_t (*point)(const void*, uint64_t, uint32_t, uint64_t, NgPointSample*);
} NgSampleBatchSource;

/**
 * Counts on successful atomic acceptance, typed detail on refusal.
 */
typedef struct {
  uint64_t accepted_samples;
  uint64_t changed_samples;
  uint64_t byte_limit;
  uint64_t remaining_before_deadline_ns;
  uint64_t work_reserved_bytes;
  int32_t subject_id;
  uint32_t flags;
} NgSampleBatchResult;

/**
 * Partial observation. Presence flags distinguish unchanged evidence from
 * an explicitly unavailable timestamp or explicitly unknown source quality.
 */
typedef struct {
  int32_t device_id;
  int32_t point_id;
  NgByteSlice point_key;
  NgScalarValue value;
  NgSampleSourceQuality source_quality;
  NgSampleClockQuality clock_quality;
  NgSampleOrigin origin;
  NgSampleUtc source_time;
  NgSampleUtc protocol_time;
  NgSampleUtc received_time;
  uint32_t flags;
  uint8_t source_time_kind;
  uint8_t source_time_status;
  uint8_t protocol_time_kind;
  uint8_t reserved;
} NgPointPatch;

/**
 * One synchronous partial observation list borrowed through host admission.
 */
typedef struct {
  const void *context;
  uint64_t count;
  uint32_t (*point)(const void*, uint64_t, NgPointPatch*);
} NgPointPatchSource;

/**
 * Original owner of a producer's reusable pending-ingress working credit.
 */
typedef void *NgSampleWorkHandle;

/**
 * Submit one complete observation batch to the original channel.
 */
typedef struct {
  NgRetainedContext owner;
  uint32_t (*accept)(void*, NgSampleGeneration, NgSampleBatchSource, NgSampleBatchResult*);
  uint32_t (*accept_patches)(void*, NgSampleGeneration, NgPointPatchSource, NgSampleBatchResult*);
  uint32_t (*accept_before)(void*,
                            NgSampleGeneration,
                            NgSampleBatchSource,
                            NgDeadline,
                            NgSampleBatchResult*);
  uint32_t (*accept_with_work)(void*,
                               NgSampleGeneration,
                               NgSampleBatchSource,
                               NgDeadline,
                               NgSampleWorkHandle,
                               NgSampleBatchResult*);
} NgHostSampleBatch;

/**
 * Allocate, adjust and retire a source-owned working reservation.
 */
typedef struct {
  NgRetainedContext owner;
  uint32_t (*open)(void*, NgSampleGeneration, NgSampleWorkHandle*);
  uint32_t (*resize)(NgSampleWorkHandle, NgSampleGeneration, uint32_t, uint64_t, uint64_t*);
  uint32_t (*release)(NgSampleWorkHandle);
} NgHostSampleWork;

/**
 * The original channel's transport counters. Reports borrow the retained owner.
 */
typedef struct {
  NgRetainedContext owner;
  uint32_t (*add)(void*, uint32_t, uint64_t);
} NgHostTransportMeter;

/**
 * Borrow the original topology synchronously and install the complete
 * channel service bundle before creating the driver on its own runtime.
 */
typedef struct {
  NgOperationRequest request;
  const NgSouthwardDevice *devices;
  uint64_t device_count;
  NgHostBudget pending_ingress;
  NgHostRevocationAuthority revocations;
  NgHostEthernetCapture ethernet;
  NgHostSampleGeneration generations;
  NgHostSampleBatch samples;
  NgHostSampleWork work;
  NgHostTransportMeter transport;
  NgHostObserver observer;
} NgSouthwardInstanceRequest;

/**
 * The original driver's concurrency hint and connected device-group key.
 */
typedef struct {
  uint64_t max_concurrency;
  uint8_t group[16];
  uint32_t group_present;
  uint32_t reserved;
} NgSouthwardSchedule;

/**
 * Dense generational point handle across ABI v5 boundaries.
 */
typedef struct {
  uint32_t slot;
  uint32_t generation;
} NgPointKey;

/**
 * Protocol-negotiated session capabilities published by a connected driver session.
 */
typedef struct {
  uint64_t version;
  uint64_t namespace_version;
  uint32_t pdu_bytes;
  uint32_t max_items_per_request;
  uint16_t max_in_flight_requests;
  uint8_t known;
  uint8_t reserved[5];
} NgSessionCapabilities;

/**
 * Complete invalidation key binding a compiled native collection plan to one generation.
 */
typedef struct {
  uint64_t activation_generation;
  uint64_t session_generation;
  NgSessionCapabilities capabilities;
  uint16_t concurrency_profile;
  uint8_t reserved[6];
} NgCollectionPlanCacheKey;

/**
 * The exact host-configured point in a reusable compiled group.
 */
typedef struct {
  int32_t device_id;
  int32_t point_id;
  NgPointKey point_key_id;
  uint32_t kind;
  uint8_t scope;
  uint8_t reserved[3];
  NgByteSlice key;
} NgCollectionPointSpec;

/**
 * The host lends its original model objects, cache key, and expected coverage during compilation.
 */
typedef struct {
  uint64_t generation;
  NgSampleGeneration ingress_generation;
  NgCollectionPlanCacheKey cache_key;
  const NgSouthwardDevice *devices;
  uint64_t device_count;
  const NgCollectionPointSpec *expected;
  uint64_t expected_count;
} NgSouthwardCollectionPlan;

/**
 * The host's configuration epoch, session epoch and nonzero polling attempt.
 */
typedef struct {
  NgSampleGeneration generation;
  uint64_t attempt;
} NgCollectionIdentity;

/**
 * Dispatch one polling attempt with the prepared group and original deadline.
 */
typedef struct {
  NgOperationRequest operation;
  NgCollectionIdentity identity;
  NgDeadline deadline;
} NgSouthwardCollectionRequest;

/**
 * Disposition of one expected point, including an omitted observation.
 */
typedef struct {
  int32_t point_id;
  uint32_t status;
} NgCollectionCoverage;

/**
 * A synchronous borrow of the driver-owned outcome through the host visitor.
 */
typedef struct {
  NgCollectionIdentity identity;
  const void *context;
  uint64_t coverage_count;
  uint32_t (*coverage)(const void*, NgCollectionCoverage*, uint64_t);
  NgSampleBatchSource samples;
} NgCollectionResult;

/**
 * Visit one result while the original image holds every output permit.
 */
typedef struct {
  void *context;
  uint32_t (*receive)(void*, NgCollectionResult);
} NgCollectionReceiver;

/**
 * One exact wire value and its configured argument key, if any.
 */
typedef struct {
  NgByteSlice key;
  NgScalarValue value;
  NgByteSlice typed_value;
} NgControlArgument;

/**
 * Same-image runtime device and point or action model with their wire-form inputs.
 */
typedef struct {
  NgNativeObject device;
  NgNativeObject model;
  const NgControlArgument *arguments;
  uint64_t argument_count;
} NgSouthwardControlTarget;

/**
 * Pure resolution of a physical exclusion set under the original host control budget.
 */
typedef struct {
  uint64_t generation;
  uint8_t authority_id[16];
  NgSouthwardControlTarget target;
  uint64_t max_footprints;
  uint64_t max_binding_bytes;
  NgHostBudget receiving;
} NgControlBindingRequest;

/**
 * Fixed-width projection of one object, half-open range or whole-authority claim.
 */
typedef struct {
  uint32_t kind;
  uint32_t reserved;
  NgByteSlice space;
  NgByteSlice key;
  uint64_t start;
  uint64_t end_exclusive;
} NgPhysicalControlClaim;

/**
 * The bounded physical claims and minimum completion requirements from the actual driver.
 */
typedef struct {
  uint8_t authority_id[16];
  uint32_t flags;
  uint32_t reserved;
  const void *context;
  uint64_t footprint_count;
  uint32_t (*footprint)(const void*, uint64_t, NgPhysicalControlClaim*);
} NgControlBindingView;

/**
 * Synchronous receiver of a binding or a bounded UTF-8 configuration diagnostic.
 * Call at most one receiver before returning its corresponding operation status.
 */
typedef struct {
  void *context;
  uint32_t (*receive)(void*, NgControlBindingView);
  uint32_t (*diagnostic)(void*, NgByteSlice);
} NgControlBindingReceiver;

/**
 * The already registered host operation, including its immutable route and association.
 */
typedef struct {
  uint8_t operation_id[16];
  NgByteSlice principal;
  NgByteSlice scope;
  NgByteSlice idempotency_key;
  NgSampleGeneration generation;
  int32_t channel_id;
  int32_t device_id;
  uint64_t configuration_revision;
  uint64_t authority_binding_revision;
} NgControlOrigin;

/**
 * The original host's scoped durable control progress, bound to one operation.
 */
typedef struct {
  NgRetainedContext owner;
  uint64_t generation;
  uint64_t max_evidence_bytes;
  uint32_t (*start)(void*, NgOperationRequest, NgOperationHandle*);
  uint32_t (*cancel)(NgOperationHandle, NgOperationKey);
  uint32_t (*release)(NgOperationHandle);
} NgHostControlProgress;

/**
 * Execute one authorized control with its original authority, storage and deadline.
 */
typedef struct {
  NgOperationRequest operation;
  NgSouthwardControlTarget target;
  NgControlOrigin origin;
  NgControlBindingView binding;
  NgHostBudget receiving;
  NgDeadline deadline;
  NgHostControlProgress progress;
  uint64_t max_footprints;
  uint64_t max_binding_bytes;
  uint64_t max_terminal_bytes;
} NgSouthwardControlRequest;

/**
 * Unique original-host ownership of an admitted response backing.
 */
typedef void *NgCapabilityResponseLease;

/**
 * An invocation can claim only the response admission already installed by the host.
 */
typedef struct {
  NgRetainedContext owner;
  uint64_t max_response_bytes;
  uint32_t (*reserve)(void*, uint64_t, NgCapabilityResponseLease*);
  uint32_t (*release)(NgCapabilityResponseLease);
} NgHostCapabilityResponse;

/**
 * Invoke one installed observational capability with its original authority.
 */
typedef struct {
  NgOperationRequest operation;
  NgByteSlice id;
  NgDeadline deadline;
  NgHostBudget allocation;
  NgHostCapabilityResponse response;
} NgCapabilityInvokeRequest;

/**
 * Preparation can compare authenticated CRL evidence before installing a mutable authority.
 */
typedef struct {
  NgRetainedContext owner;
  uint32_t (*check)(void*, NgCrlBatch);
} NgHostRevocationRead;

/**
 * One exact original content identity and the native caller's bound.
 */
typedef struct {
  NgOperationRequest operation;
  uint8_t digest[32];
  NgDeadline deadline;
  uint64_t max_bytes;
} NgEngineeringOriginalRequest;

/**
 * Exact published NSD identity for the committed data, service or applicability role.
 */
typedef struct {
  NgByteSlice namespace_;
  NgByteSlice namespace_type;
  NgByteSlice publication_stage;
  NgByteSlice date;
  uint32_t version;
  uint32_t revision_unicode;
  uint32_t release;
  uint32_t role;
} NgNsdOriginalIdentity;

/**
 * Borrow the original bytes and committed source provenance until its handle retires.
 */
typedef struct {
  uint8_t digest[32];
  NgByteSlice bytes;
  NgByteSlice profile_or_schema;
  NgNsdOriginalIdentity nsd_identity;
  uint8_t capture_id[16];
  uint8_t declaration_digest[32];
  uint64_t configuration_revision;
  uint64_t configuration_epoch;
  uint64_t association_epoch;
  NgSampleUtc started_at;
  NgSampleUtc completed_at;
  int32_t channel_id;
  uint32_t role;
  uint32_t flags;
  uint32_t reserved;
  uint8_t draft_id[16];
  uint64_t draft_revision;
  NgByteSlice draft_endpoint;
  uint8_t draft_driver_sha256[32];
} NgEngineeringOriginalView;

/**
 * Original installed engineering service; ownership always returns to that host.
 */
typedef struct {
  NgRetainedContext owner;
  uint64_t generation;
  uint32_t (*read)(void*, NgEngineeringOriginalRequest, NgOperationHandle*);
  uint32_t (*cancel)(NgOperationHandle, NgOperationKey);
  uint32_t (*release)(NgOperationHandle);
  uint32_t (*view)(NgNativeObject, NgEngineeringOriginalView*);
  uint32_t (*release_original)(NgNativeObject);
} NgHostEngineeringOriginals;

/**
 * Request one exact digest-verified original and its installed parser limits.
 */
typedef struct {
  NgOperationRequest operation;
  uint8_t digest[32];
  NgDeadline deadline;
  uint64_t max_bytes;
  uint64_t max_model_bytes;
} NgEngineeringModelInputRequest;

/**
 * The installed SCL parser limits, independent of the declared profile.
 */
typedef struct {
  uint64_t max_input_bytes;
  uint64_t max_events;
  uint64_t max_xml_nodes;
  uint64_t max_xml_depth;
  uint64_t max_token_bytes;
  uint64_t max_attributes_per_node;
  uint64_t max_decoded_bytes;
  uint64_t max_namespace_work;
  uint64_t max_reference_work;
  uint64_t max_model_nodes;
  uint64_t max_model_bytes;
  uint64_t max_type_depth;
  uint64_t max_expanded_elements;
} NgSclParseLimits;

/**
 * The installed NSD parser bounds for one committed namespace role.
 */
typedef struct {
  uint64_t max_input_bytes;
  uint64_t max_work;
  uint64_t max_nodes;
  uint64_t max_depth;
  uint64_t max_bytes;
} NgNsdParseLimits;

/**
 * The original source and the installed bounds for its exact parser role.
 */
typedef struct {
  NgEngineeringOriginalView source;
  uint64_t normalization_limit;
  NgSclParseLimits scl_limits;
  NgNsdParseLimits nsd_limits;
  uint64_t mms_max_model_bytes;
  /**
   * Canonical IedContract JSON after verification of its full historical snapshot.
   */
  NgByteSlice captured_contract;
} NgEngineeringModelInputView;

/**
 * The original host verifier and source owner.
 */
typedef struct {
  NgRetainedContext owner;
  uint64_t generation;
  uint32_t (*read)(void*, NgEngineeringModelInputRequest, NgOperationHandle*);
  uint32_t (*cancel)(NgOperationHandle, NgOperationKey);
  uint32_t (*release)(NgOperationHandle);
  uint32_t (*view)(NgNativeObject, NgEngineeringModelInputView*);
  uint32_t (*release_input)(NgNativeObject);
} NgHostEngineeringModelInputs;

/**
 * The original bounded CPU admission, borrowed only during the synchronous job.
 */
typedef struct {
  NgDeadline deadline;
  const void *cancellation_context;
  uint32_t (*cancelled)(const void*);
  uint64_t max_bytes;
  uint64_t max_work;
} NgEngineeringCompileContext;

/**
 * The publishing image still owns this single compiled value.
 */
typedef struct {
  NgNativeObject artifact;
  uint64_t retained_bytes;
} NgEngineeringCompilationValue;

/**
 * Retain one original issuing-image job through the actual host worker.
 */
typedef struct {
  NgRetainedContext owner;
  uint64_t max_bytes;
  uint64_t max_work;
  uint32_t (*execute)(void*, NgEngineeringCompileContext, NgEngineeringCompilationValue*);
  uint32_t (*release_artifact)(NgNativeObject);
} NgEngineeringCompileJob;

/**
 * Ask the installed engineering owner to admit and join an original native CPU job.
 */
typedef struct {
  NgOperationRequest operation;
  NgDeadline deadline;
  NgEngineeringCompileJob job;
} NgEngineeringCompileRequest;

/**
 * Claim the exact issued artifact once while retaining its actual host reservation.
 */
typedef struct {
  NgNativeObject artifact;
  uint64_t reserved_bytes;
} NgEngineeringCompilationReceipt;

/**
 * The original host's compiler and result reservation.
 */
typedef struct {
  NgRetainedContext owner;
  uint64_t generation;
  uint32_t (*start)(void*, NgEngineeringCompileRequest, NgOperationHandle*);
  uint32_t (*cancel)(NgOperationHandle, NgOperationKey);
  uint32_t (*release)(NgOperationHandle);
  uint32_t (*claim)(NgNativeObject, NgEngineeringCompilationReceipt*);
  uint32_t (*release_result)(NgNativeObject);
} NgHostEngineeringCompiler;

/**
 * The exact source authority, retained under one material operation generation.
 */
typedef struct {
  NgHostEngineeringOriginals originals;
  NgHostEngineeringModelInputs models;
  NgHostEngineeringCompiler compiler;
} NgHostEngineeringSources;

/**
 * One bounded material operation on an exact issued channel model.
 */
typedef struct {
  NgOperationRequest operation;
  NgDeadline deadline;
  NgHostRevocationRead revocations;
  NgRetainedContext admission;
  uint64_t admitted_bytes;
  NgHostEngineeringSources engineering;
} NgSouthwardMaterialRequest;

/**
 * The configured identity verified during conversion and property projection.
 */
typedef struct {
  int32_t id;
  int32_t parent_id;
} NgDriverModelIdentity;

/**
 * Borrow the exact converted identity and its complete common properties for this call.
 */
typedef struct {
  NgDriverModelIdentity identity;
  NgByteSlice properties;
  uint32_t kind;
  uint32_t reserved;
  uint64_t parameter_count;
} NgDriverPropertiesView;

/**
 * The original host owns every copied field and any resulting admission.
 */
typedef struct {
  void *context;
  uint32_t (*visit)(void*, const NgDriverPropertiesView*);
} NgDriverPropertiesReceiver;

/**
 * Pure synchronous conversion of one closed southward model input.
 */
typedef struct {
  uint32_t opcode;
  uint32_t reserved;
  NgByteSlice input;
  uint64_t decoding_bytes;
  uint64_t retained_bytes;
} NgDriverConversionRequest;

/**
 * Accept the issuing image's model only when the receiver acknowledges this exact view.
 */
typedef struct {
  uint32_t status;
  uint32_t reserved;
  NgDriverModelIdentity identity;
  NgNativeObject object;
  NgByteSlice diagnostic;
} NgDriverConversionResult;

typedef struct {
  void *context;
  uint32_t (*accept)(void*, const NgDriverConversionResult*);
} NgDriverConversionReceiver;

/** One admitted engineering session creation or command; all borrows remain host-owned. */
typedef struct {
  NgOperationRequest operation;
  NgDeadline deadline;
  NgHostBudget receiving;
  uint64_t max_response_bytes;
  const NgHostRevocationRead *revocations;
} NgCommissioningRequest;

/** Synchronous formal activation. Borrow all models and publish the host root
 * once on the calling thread, at the original receive boundary. */
typedef struct {
  uint64_t generation;
  NgSampleGeneration expected;
  NgNativeObject channel;
  const NgSouthwardDevice *devices;
  uint64_t device_count;
  void *context;
  uint32_t (*publish)(void*);
} NgReadExtension;

/** Versioned table returned by the single native bootstrap symbol. */
typedef struct {
  NgPluginDescriptor descriptor;
  uint32_t table_size;
  uint32_t reserved;
  uint32_t (*identity)(NgIdentityReceiver);
  uint32_t (*metadata)(NgMetadataReceiver);
  uint32_t (*set_log_sink)(NgLogSink);
  uint32_t (*set_max_log_level)(uint8_t);
  uint32_t (*create_factory)(NgFactoryBootstrap, NgFactoryResult*);
  uint32_t (*release_factory)(NgFactoryHandle);
  uint32_t (*start_factory_operation)(NgFactoryHandle, NgOperationRequest, NgOperationHandle*);
  uint32_t (*cancel_operation)(NgOperationHandle, NgOperationKey);
  uint32_t (*release_operation)(NgOperationHandle);
  uint32_t (*release_object)(NgNativeObject);
  uint32_t (*create_northward_instance)(NgFactoryHandle,
                                        NgNorthwardInstanceRequest,
                                        NgOperationHandle*);
  uint32_t (*start_northward_operation)(NgNativeObject,
                                        NgNorthwardOperationRequest,
                                        NgOperationHandle*);
  uint32_t (*visit_factory_capabilities)(NgFactoryHandle, NgCapabilityVisitor);
  uint32_t (*create_southward_instance)(NgFactoryHandle,
                                        NgSouthwardInstanceRequest,
                                        NgOperationHandle*);
  uint32_t (*start_southward_operation)(NgNativeObject, NgOperationRequest, NgOperationHandle*);
  uint32_t (*southward_schedule)(NgNativeObject, uint64_t, NgNativeObject, NgSouthwardSchedule*);
  uint32_t (*southward_session_capabilities)(NgNativeObject,
                                             uint64_t,
                                             NgSampleGeneration,
                                             NgSessionCapabilities*);
  uint32_t (*prepare_southward_collection)(NgNativeObject,
                                           NgSouthwardCollectionPlan,
                                           NgNativeObject*);
  uint32_t (*start_southward_collection)(NgNativeObject,
                                         NgSouthwardCollectionRequest,
                                         NgOperationHandle*);
  uint32_t (*visit_collection)(NgNativeObject, NgCollectionReceiver);
  uint32_t (*resolve_southward_control)(NgNativeObject,
                                        NgControlBindingRequest,
                                        NgControlBindingReceiver);
  uint32_t (*start_southward_control)(NgNativeObject, NgSouthwardControlRequest, NgOperationHandle*);
  uint32_t (*invoke_capability)(NgNativeObject, NgCapabilityInvokeRequest, NgOperationHandle*);
  uint32_t (*borrow_capability_reply)(NgNativeObject, NgByteSlice*);
  uint32_t (*southward_preparation_bytes)(NgFactoryHandle, NgNativeObject, NgNativeObject, uint64_t*);
  uint32_t (*start_southward_material)(NgFactoryHandle,
                                       NgSouthwardMaterialRequest,
                                       NgOperationHandle*);
  uint32_t (*retained_material_bytes)(NgNativeObject, uint64_t*);
  uint32_t (*project_driver_properties)(NgFactoryHandle,
                                        NgNativeObject,
                                        uint64_t,
                                        NgDriverPropertiesReceiver);
  uint32_t (*convert_driver_model)(NgFactoryHandle,
                                   NgDriverConversionRequest,
                                   NgDriverConversionReceiver);
  uint32_t (*poll_log_retirement)(void);
  uint32_t (*commissioning_features)(NgFactoryHandle, uint64_t*);
  uint32_t (*start_commissioning)(NgFactoryHandle, NgCommissioningRequest, NgOperationHandle*);
  uint32_t (*extend_southward_reads)(NgNativeObject, NgReadExtension);
  /**
   * Borrow all converted channel models synchronously before publication.
   */
  uint32_t (*validate_driver_models)(NgFactoryHandle, const NgNativeObject*, uint64_t);
} NgPluginApiV5;

/**
 * Signature of the exported native symbol ng_gateway_plugin_v5.
 */
typedef const NgPluginApiV5 *(*NgPluginEntryV5)(uint16_t, uint32_t);

/**
 * Terminal result of NG_NORTHWARD_DELIVER in NgOperationOutcome.bytes. No object is transferred.
 */
typedef struct {
  uint8_t delivery_id[16];
  uint8_t confirmation;
} NgDeliveryReceipt;

#ifdef __cplusplus
extern "C" {
#endif
const NgPluginApiV5 *ng_gateway_plugin_v5(uint16_t requested_major, uint32_t minimum_table_size);
#ifdef __cplusplus
}
#endif

#endif  /* NG_GATEWAY_PLUGIN_V5_H */
