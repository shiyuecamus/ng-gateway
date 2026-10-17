# OPC UA stable node identity and control outcomes

Nonzero numeric namespace addresses such as `ns=2;s=Pump.Speed` are no longer
accepted in point or action-parameter configuration. Namespace indexes belong
to one server session and can change after a server restart or engineering edit.
The gateway cannot safely infer the historical namespace URI from a new session.
Existing configurations therefore fail validation/activation until corrected;
the desired configuration and activation diagnostic remain available.

For every point and action parameter, obtain the intended node's NamespaceURI
from the engineering export or a verified online NamespaceArray, verify it against
the intended physical device, then save `nsu=urn:vendor:device;s=Pump.Speed` (using
the real URI). Preserve the typed identifier (`i=`, `s=`, `g=`, or `b=`). Escape
literal `%` as `%25` and `;` as `%3B` inside the URI. Namespace zero has the fixed
standard OPC UA URI and may use `i=2255` or `ns=0;i=2255`.

Reads, subscriptions, and writes all use this persisted identity and resolve it
to the current session's namespace index. A missing point namespace or a duplicate/malformed namespace table fails session
initialization instead of rebinding the point. Action parameters use the same
URI parser and must resolve before the host can grant their control operation.
Changing only an index at the server does not change a physical control lock.
Changing the engineering URI does change the physical target and needs deliberate
configuration activation. The adapter revalidates the exact session and resolved
wire node after the host grants permission to send.

Write responses retain every operation's index, stable NodeId, wire NodeId, and
status. All Good results mean service acceptance, not verified field actuation.
All Bad results are protocol rejection. A confirmed mixture is partial service
acceptance and is not automatically retried. Uncertain results, missing/mismatched
result counts, transport loss, and an uncorrelated response remain indeterminate.
The same absolute host deadline covers token renewal, queueing, and every native
write chunk. A cancelled or expired partially written message destroys that
association so its remaining bytes cannot be flushed later.

Subscription initialization now completes before the channel becomes Connected.
Every unique readable node must fit the reported total and per-subscription
limits and receive a successful CreateMonitoredItems result; capacity shortages
and per-item rejection fail the attempt instead of silently truncating the point
table. OperationLimits.MaxMonitoredItemsPerCall also bounds each creation batch.
The existing connectTimeoutMs is one budget for discovery, session activation,
NamespaceArray/capability reads and complete subscription registration. Choose it
for the full declared topology. The sole retained native event loop owns
subscriptions and callbacks; the command actor and mirrored item state are gone.
Each attempt retains its immutable namespace snapshot, including during an old
callback's retirement. Queue size one implements the product's latest-state
delivery boundary rather than retaining intermediate telemetry history.

Direct Rust consumers import OpcUaConnector from connector and configuration
types from types. Root compatibility re-exports are removed. Native client
subscription methods consume CreateSubscription/CreateMonitoredItems builders,
with their original deadline, instead of the old positional arguments.

An omitted DataValue StatusCode now projects the protocol-defined Good code,
including raw code zero. Missing source/server timestamps remain unavailable.

The driver-specific readMode field and OpcUaReadMode enum are removed.
collectionType is the only collection authority: Report creates subscriptions;
Collection performs scheduled Reads. Remove readMode from saved driverConfig
before activation; unknown configuration fields are rejected, including on
startup. Reactivate and reverify affected control routes with the corrected
configuration. The driver does not silently reinterpret a conflicting old mode.

Native Variant types must match each point's declared dataType before its
explicit logical transform. Int64/UInt64 keep every bit, and Int128 retains its
explicit decimal-UA-String gateway profile. Implicit text/float/Boolean wire-type
guessing is removed. Null String/ByteString values are not empty values. A local
representation failure publishes a freshness-only loss, preserving prior source
facts and values instead of inventing a device quality or a current observation.
The canonical adapter module is value_codec; codec and coerce_variant_value are
removed with all callers migrated.

Polling aliases are grouped by resolved physical NodeId before Read chunking;
report aliases share the same admitted native text/binary owner. Subscription
status failure or host-admission loss fences the captured source and requests a
full latest-value rebuild through the SDK supervisor. Retired callbacks never
acquire a replacement generation, and controls are never replayed by recovery.

The focused browser suite uses NG_A4_OPCUA_PYTHON, an absolute Python executable
with pinned asyncua 1.1.5, and NG_TEST_NATIVE_ARTIFACT_DIR for the verified host
and driver cohort. Its independent peer uses None security with explicit service
tracing and fault injection; the native client's Sign/SignAndEncrypt tests use a
same-stack reference server. These are software evidence, not certification.

maxConcurrentReads bounds the collection-owned native Read window, defaults to
4 and accepts 1 through 64. The limit is validated before configuration commit,
including raw API input; it is independent of the optional MaxNodesPerRead.
Replies are projected as they arrive rather than retained until every request
finishes. Physical aliases are still planned before chunking and share one
native observation.

BadTooManyOperations rejects an unprocessed service request. Collection splits
only that rejected interval and learns a smaller association limit. Successful
intervals are never replayed, every split retains the original collection
deadline, and a one-node rejection remains a failure. This mechanism applies to
Read only; it introduces no control retry. Native queue/decode/work accounting
remains a separate qualification from this collection window bound.

Sources: [OPC UA Part 6 5.1.12](https://reference.opcfoundation.org/specs/OPC-10000-6/5.1.12)
and [Part 4 5.11.4](https://reference.opcfoundation.org/specs/OPC-10000-4/5.11.4).

### Native receive-frame ownership

The maintained native codec now takes a finite typed wire-frame ceiling from
the actual receive-buffer configuration before reading HEL/ACK or service data.
The metered connector consumes the native limit directly; it does not parse or
reimplement UACP headers. The complete unencrypted response-body limit remains
independent of that per-frame ceiling. There is no old-constructor fallback.

### Publish request concurrency

`maxPendingPublishRequests` defaults to the native window of 16 and accepts
1..64. Zero is rejected during configuration decoding; values above 64 fail
validation before persistence. It bounds the current session's Publish futures
independently of Read concurrency. Subscriptions and notification coverage are
not truncated when the window is smaller than the number of subscriptions.
The metered connector passes this exact setting to the maintained native client.

### Native service ownership and governed Write preparation

`maxPendingServiceRequests` defaults to 64 and accepts 2..256. It must be
greater than `maxConcurrentReads`, retaining one Session KeepAlive slot alongside
the declared collection window. Other ordinary services still share this lane.
A Read window of 64 therefore requires an explicit
service limit of at least 65; conflicting configurations fail validation before
persistence. The native limit covers ordinary services retained by the association, including queued payloads, sends, in-flight
responses and replies not yet accepted by their caller. Cancelling the caller
does not release work that native owners still retain. Publish uses its own
configured lane; token renewal and channel close retain independent capacity.
This count bound does not establish an aggregate byte, decoded-heap or RSS bound.

Native Rust callers import `Write` and `PreparedWrite` from
`opcua_client::services::write`. The old `services::Write` export is removed.
`Write::prepare(channel)` reserves native admission and keeps the exact original
association/deadline without submitting the Write; consuming `PreparedWrite::send`
is the only submission path for that owner. The driver prepares before requesting
the SDK dispatch grant. Local capacity exhaustion therefore fails before the
grant. If permission fails or its namespace/session binding changes, the still
unsent native owner supplies `NotSent` evidence. Submitted requests with ambiguous
transport outcomes remain indeterminate and are never automatically retried.

Custom native transport integrations use `transport::admission::RequestSend`
and the admitted `ReplySender` callback contract. The raw Tokio sender alias and
legacy `RequestSend` re-export are removed. Reply publication transfers admission
with the response until the observer accepts or drops it.

Request identifiers now belong to the native association's pending-response
owner. Encoding buffers neither allocate nor reset them. An exhausted UInt32
identifier space retires the association, preserving correlation with late
replies instead of reusing identifiers. Custom transports consume
`Result<Option<transport::admission::AdmittedRequest>, StatusCode>` from
`TransportState::wait_for_outgoing_message()` and close on its error. The previous
SendBuffer counter, allocator method and borrowed-buffer parameter are removed.

### Native typed array ownership

Rust integrations import `Array` and `ArrayError` from `opcua_types::array`,
and the actual typed storage from `opcua_types::array::values::Values`.
The old root exports, mutable element/dimension fields, tagged tuple
conversions and `new_single`/`new_multi` constructors are removed. Construct
a one-dimensional value with `Variant::from(Vec<T>)`; construct a checked
matrix with `Variant::try_from((Vec<T>, Vec<u32>))`. Inspect borrowed typed
elements through `Array::values()` or move values and dimensions together
with `Array::into_parts()`. Homogeneous elements keep their actual native
vector; only arrays whose built-in element type is Variant use `Vec<Variant>`.

`Variant::Variant` and `Variant::is_valid` are removed. A scalar Variant
already carries its actual value; use a real `Vec<Variant>` for heterogeneous
arrays. Invalid matrix shapes fail construction. Empty inline matrices keep
their semantic shape; binary Variant encoding omits dimensions for an empty
array. Inline structure fields calculate their own schema-dependent wire size.

`NamespaceMap::try_from(&Array)` owns native NamespaceArray validation.
`new_from_variant_array` is removed; the driver then applies its configured
absolute-URI profile. These storage changes do not replace the pending
aggregate native-byte and host-staging admission work. Optional JSON tests cover the checked Variant and inline-matrix
subset. ExtensionObject uses UaTypeId/UaEncoding/UaBody; these results do
not establish a complete 1.04 or 1.05 JSON mapping profile.


### Checked native NumericRange

Native callers import `Axis` and `NumericRange` from
`opcua_types::numeric_range`. Root range exports and the old public
`None`/`Index`/`Range`/`MultipleRanges` states are removed. Use
`NumericRange::default()` for an unrestricted value, `NumericRange::from(u32)`
for one coordinate, `NumericRange::try_from(first..=last)` for a checked
logical interval, or parse standard comma-separated range syntax. Multiple
axes contain validated `Axis` values and cannot contain nested ranges.
`has_range` and `is_valid` are removed; the domain value owns validity.

Service wire DTOs retain their actual String field as `UAString`. Native
Read/Write/monitor/filter/history/query validation parses the range at the
operation boundary. Invalid syntax must yield the appropriate operation result
without rejecting an otherwise decodable request. Parsed read/write values now
use `TryFrom` and `Default` rather than parallel parse/null factories.

Reads clip upper bounds and retain matrix rank. Indexed writes require the
complete requested bounds, cardinality and shape before mutation, returning
`BadIndexRangeDataMismatch` for incompatible input. Native String indexing
uses complete Unicode scalar values; ByteString indexing uses octets. This
profile is explicit: platform-specific byte or UTF-16 storage offsets must not
be silently substituted for logical String positions. Interoperability
qualification must state its applicable text profile.

Native JSON numeric values use decimal strings for Int64/UInt64, including array elements. Numeric tokens for these types and finite numeric strings for Float/Double are rejected. Floating-point special values use only the exact NaN, Infinity and -Infinity strings. Native internal JSON readers admit the full finite Float/Double exponent range; unrepresentable numeric overflow and nonzero underflow fail decoding. This corrects numeric primitives within the documented mixed JSON profile; it does not declare complete OPC UA 1.04 or 1.05 JSON conformance.
