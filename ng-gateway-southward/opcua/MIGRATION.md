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

### Native request failures

`UARequest::send`, all service builders, Session service/discovery/connection and
disconnection methods, `Connector::connect`, prepared Writes, and native reply slots
now return `opcua_types::Error`. Match `error.status()` for protocol decisions and
retain the error for diagnostics. Native reply failures retain their actual cause
and original RequestId/RequestHandle; builders retain their original request handle.
The governed Write caller still rejects native capacity before dispatch and reports
ambiguous submitted effects as indeterminate without replay. Decoded projections
retain their Copy-only error constraint so an error cannot detach input backing
from its original admission. No legacy StatusCode request API is retained.

### Explicit native client authorities

`ClientBuilder::new(pki_dir, allocation_budget)` requires the actual PKI directory
and original `Arc<ByteBudget>`. `ClientConfig::new` receives its explicit directory,
and `ClientBuilder::from_config` receives the original allocation domain. Default
constructors, implicit current-directory discovery and the optional budget setter
are removed. Existing paths and security/trust policies remain explicit at each
caller. Native Server discovery registration inherits `ServerInfo`'s domain.

### Admitted subscription request batches

`Publish::acks`, `ModifyMonitoredItems::items_to_modify`,
`DeleteMonitoredItems::items_to_delete` and `DeleteSubscriptions::subscription_ids`
consume `Decoded<Vec<T>>` in the actual channel allocation domain. Raw per-item
push methods and implicit deep Clone paths are removed. Construct backing through
the original `DecodeScope` before copying values; a caller-supplied absolute
deadline covers preparation, renewal, queueing and native I/O. The managed Session
methods perform this admission for their borrowed inputs.

Pending ACKs remain in their original admitted ledger until a corresponding
definite response commits them. Cancelling a Publish observer cannot forget ACKs.
Mixed per-item operation results retain rejected cache owners. Accepted deletion
owners and callback captures retire after the cache mutex is released.

The client `CreateMonitoredItems::items_to_create` input is now
`Decoded<Vec<MonitoredItemCreateRequest>>` from the session's original allocation
budget. Reserve the vector and every copied node/filter backing before constructing
it. The raw `.item()` and `.value()` growth methods and deep `Clone` on the creation
builder/results have been removed. The original guarded input and decoded response
are merged before returning `CreatedMonitoredItem` values.

`MonitoredItem` is a resident model created by the managed service, with intrinsic
shared metadata. The invalid ID-zero constructor and unchecked insertion API have
been removed. `requested_filter()` preserves the accepted request for recreation;
`filter_result()` exposes separate returned diagnostics. Accepted modifications
replace the client-handle index, discard policy, revised interval/queue and metadata
together. The original immutable owner is captured before sending, so a delayed
response cannot update an item that reuses its server ID. Preparation or quota
failure leaves the entire previous cache unchanged; replaced metadata retires after
releasing the cache mutex.

`Session::install_subscription(subscription)` replaces unchecked
`add_subscription`. It verifies the original server session, owns the mutex boundary, and admits the actual resident table
and its growth peak in the original pool before moving the incoming owner. It
refuses a duplicate server ID instead of replacing a live callback. On refusal,
application captures retire after releasing that mutex. Call it without already
holding the session subscription-state mutex. `subscription_ids()` now returns
`EncodingResult<Decoded<Vec<u32>>>`; an empty cache returns an admitted empty list,
and callers must propagate admission failures and retain the snapshot guard.

`TransferSubscriptions::subscription_ids` now takes the original
`Decoded<Vec<u32>>` guard. The raw single-ID growth method is removed. The managed
service reserves IDs before copying, retains one absolute deadline through the
native queue and validates the complete returned array before exposing results.

Subscription creation now accepts `client::callback::SubscriptionCallback`.
Construct it with `SubscriptionCallback::build` in the actual session's original
`DecodeScope`; the concrete callback and shared block are admitted before the
factory runs. `SubscriptionCallbacks`, `DataChangeCallback` and `EventCallback`
constructors take that factory's scope and return `EncodingResult`, reserving each
concrete closure Box before allocating it. Clones retain the same original callback
and capture credit, which permits recovery to retain desired callbacks across a
failed replacement. Bare Box callbacks and the old constructors have no alternate
entry. Full recovery publication and callback dispatch lifecycle remain separate
required implementation/verification obligations.

`SetTriggering` accepts original `Decoded<Vec<u32>>` add/remove arrays and an absolute
deadline; raw push methods and deep Clone are removed. The managed slice API admits
both arrays before copying, validates the service header and complete result shapes,
and applies only corresponding accepted operations. Trigger membership uses the
actual original-domain admitted table with exact unique-growth reservation before
any accepted removal/addition; duplicate links never create duplicate set entries.

Session retirement now removes old wire ACK eligibility while retaining bounded,
original-domain delivered/unconfirmed records. A successful corresponding transfer
reactivates only previously delivered sequence numbers still advertised by that
subscription; available unread messages are never acknowledged automatically.
Repeated unconfirmed retransmissions retain one pending ACK and do not repeat the
application callback. Definitive subscription deletion/recreation clears the reused
wire ID; old-generation ACK responses cannot commit current records. Complete unread
Republish and atomic desired-state recovery remain required follow-up work.

Native reconnect recovery now snapshots complete desired models/callbacks under the
original pool and blocks managed mutation while staging. It validates every
Transfer/Create/item/trigger result, maps old item IDs to actual returned IDs on
both ends of triggering links, and explicitly Republishes unread transferred
sequences. One original deadline and captured server-session authority cover all
stages. Old resident models remain intact until one complete publication; retired
owners are destroyed after unlocking. Failure/cancellation retires only that
attempt's server identity and propagates before the connector reports Connected.

Native notification delivery now prepares an immutable complete metadata index under
the original pool, releases the mutable subscription cache, and only then dispatches
application code. The complete callback lookup contract is preserved. Configuration
changes invalidate that view; steady-state deliveries retain the same shared guard
without cloning all entries. Old observations keep their exact metadata and backing
credit until the last in-flight dispatch retires. Snapshot admission precedes ACK
insertion, so a failed observation allocation cannot acknowledge undelivered data.

Resident monitored-item rows and client-handle bindings now use actual original-domain
admitted tables. Final and temporary batches stage their own admitted row vectors,
validate complete uniqueness/identity, and prepare both table transactions before
publishing either. Accepted handle changes publish the entire new mapping before
removing only unclaimed old keys, preserving swaps and unchanged bindings. Failure
retains both previous indexes; payload retirement and immutable observations keep
their actual original guards. The old HashMap storage paths are removed from the
native subscription cache and every state/recovery/observer caller is migrated.

Authenticated UASC Abort now reports the actual peer status and original request
context while preserving the healthy SecureChannel. Bounded diagnostics retain
original-domain payload and Box credit through the final Error observer. Reasons
over4096 bytes are ignored without attacker-sized diagnostic allocation; a diagnostic
allocation refusal still preserves the actual peer status. `Error::admitted` reserves
concrete context storage before invoking its factory. Existing external Rust source
contexts remain a distinct broader opaque-error audit obligation; this does not
claim that every unrelated error source is budgeted.

### Native family 0.19 and canonical crate ownership

The maintained native family is version 0.19.0. Import the actual crates
`opcua_client`, `opcua_server`, `opcua_core`, `opcua_crypto`, `opcua_nodes`,
`opcua_types`, and `opcua_macros` directly. The `async-opcua` umbrella dependency
and its `opcua::{client,server,core,crypto,nodes,types,sync}` re-export paths are
removed from the Gateway, Driver, northward Server, and test consumers. Encoding
derive attributes use `opcua_macros` directly. No compatibility facade remains.

RSA private/public material belongs to `opcua_crypto::rsa_key::{PrivateKey,
PublicKey}`. Generation/import consumes the caller's original `DecodeScope`;
clones retain the same admitted AWS-LC material instead of copying private integers.
Certificate issuance and self-signing use that same provider. The previously
supported signature/encryption policies and explicit legacy key profile retain
their original behavior; an unknown policy is still rejected. There is no
RustCrypto RSA runtime path or alternative backend.

`opcua_crypto::create_signature_data` now consumes its `DecodeScope` and returns
`Decoded<SignatureData>`. A parent request adopts that owner into its own original
scope before finishing the whole message. Keep the returned owner through final
encoding; do not pass a temporary scope and retain naked signature bytes. Anonymous,
username, X.509, and issued-token login construction use the canonical owners.

`EndpointInfo` retains `SharedDecoded<EndpointDescription>`. Connector builders
and default-endpoint factories receive the original aggregate budget. Transport
callbacks accept `opcua_core::comms::url::EndpointUrl`, retaining either the
original shared endpoint or admitted URI backing. ReverseHello transfers its
decoded URI without detaching that backing. Default verification borrows the
captured endpoint; it does not clone the complete certificate/description.

Native Session values use `SharedDecoded<Session>`. A drop guard requests the
existing irreversible close operation with its first absolute deadline.
`SessionCloseError` distinguishes RPC failure from observed transport retirement;
close intent, socket stopped, and final owner completion are separate states.
The pure event-loop spawn method is removed: schedule `event_loop.run()` explicitly
and retain the actual task handle for cancellation and joined shutdown.

The Server retains session description, activation locale, nonce, and variable
authentication-token backing in the original aggregate domain. A quota refusal
precedes namespace/activation publication and preserves the live nonce. Server
`Limits::max_connections` and `Limits::max_pending_service_calls` are independent
positive concurrency controls; omitted values default to 64. Sessions and Publish
retain their distinct existing limits. Zero is rejected while decoding these two
new controls. Their count limits do not replace payload byte admission.


### Retained native continuation owners

Provider `ContinuationPoint` construction consumes `Decoded<T>` through `TryFrom`.
Construct each concrete value and its variable backing in the supplied original
`DecodeScope`; a bare `Box<T>` constructor and mutable type-erased escape are removed.
The actual provider box is admitted before allocation. Typed extraction returns
`Decoded<T>`, preserving backing credit; a mismatched probe retains the existing point.
Browse providers pass the original owner to `set_next_continuation_point` and handle
its admission result. History and Query setters also reject a different domain.

The Server owns continuation token and hash-table backing in the original Session
domain. A duplicate token cannot overwrite a different live cursor. Positive count
limits retain their existing meaning; zero removes only the separate count ceiling,
while aggregate admission still bounds actual retained storage. Refused provider
owners are retired after releasing the framework's Session lock. Close and expiry
detach all continuation state without a new cleanup allocation and retire it after
releasing both Session and manager locks.

Browse/BrowseNext prepare actual DTO and cursor owners outside the Session lock.
New cursor registration is rolled back if cancellation or encoding prevents response
publication. An internal external-reference page has its own route and cannot be
misinterpreted by a provider. Memory and diagnostics retain every remaining page;
diagnostics resumption reports Good and does not stop processing unrelated inputs.
The translate-via-browse path keeps each original input identity when multiple paths
start at the same NodeId, and retains its original deadline and finite work ceiling.


### External metadata and namespace owners

NodeMetadata and ExternalReferenceRequest now live in opcua_server::node_manager::metadata. NamespaceMetadata lives in opcua_server::diagnostics::namespace; the previous root/view re-exports and unconstrained opaque NodeId helpers are removed. Namespace providers return original-domain StagedVec rows containing Decoded metadata, and all actual native/host providers accept the caller budget before cloning fields.

External metadata dispatch preadmits actual request/result backing and passes only owned-node inputs through a borrowed iterator. The provider hook constructs the canonical lifetime-parameterized AdmittedFuture before its factory runs; returned metadata retains its actual original owner through lookup, Browse/Translate and response preparation. Existing owned service/connection/session future fields explicitly retain the static lifetime. Foreign input/output owners are rejected before replacement.

Diagnostics preserves the original postcard identity encoding, decodes borrowed complete input, and admits exact encoded backing before serialization. Namespace snapshots retain one indexed original-domain row per URI and preserve last-provider precedence and lexical Browse order. Browse source rows move admitted fields without deep-copy intermediates. The unused Added/Rejected distinction and AddReferenceResult lint suppression are removed; BrowseNode::add returns an optional admitted full-page remainder. All callers use the current APIs directly.
