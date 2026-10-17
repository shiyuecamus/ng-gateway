# Managed EtherNet/IP request and scalar patch

- Upstream: https://github.com/sergiogallegos/rust-ethernet-ip
- Registry package: `rust-ethernet-ip 0.7.0`, exactly pinned by the gateway driver.
- Published revision: `c9777ebe00d15b43bbb289341e4d39039de31b92`.
- License: MIT. Upstream license and copyright files are retained unchanged.
- Original `src/lib.rs` SHA-256: `b38324529823d9b983ec002f3ad6d50b56b52c8efe6f31886ebf6f9669967d65`.


## Managed transport and controller admission

The gateway uses one exclusive native transport owner per request. RequestOptions
carries the original absolute deadline, request/session cancellation, explicit
messaging mode, response body limit, text policy and MetadataLimits. Every actual
write/flush poll checks that same capability. Encapsulation command, session,
sender context, options, CPF, exact service and additional-status framing are
validated. Uncertain exchanges consume the native owner; managed operations never
switch modes or replay commands.

Managed symbolic operations require an explicit ControllerContract and an exact
standard Identity Object match. Stable vendor, device type, product code, revision
and serial attributes are compared by value. Live status is not an identity pin.
This is endpoint attribute matching, not cryptographic attestation, a hardware
family claim or a product-name heuristic. Changing route revokes qualification;
a different mode or registered session cannot inherit the proof.

Logix5000 admits the documented Symbol/Template, controller-generation, MSP and
RMW services. CountedScalar admits bare scalar requests without Logix metadata
or RMW. A returned A0 marker never grants access to a vendor object model.
CountedScalar is an engineered service subset, not a claim that Micro800 supports
unconnected data transport. Connected messaging remains outside this managed
profile. The raw legacy constructor grants no managed symbolic capability.

connect_with_stream now requires the contract and completes registration plus
qualification on the original deadline. Every pool slot must match before Ready.
Identity/capability mismatch is fatal and does not silently select another DNS
endpoint. The first qualified endpoint pins the remaining pool connections.

## Typed reads and physical planning

ScalarAddress compiles ANSI symbolic and correctly sized element segments once.
ReadTarget carries the original admitted native storage kinds. ReadPlan consumes
those typed, distinct physical targets; the address-only/name-slice interfaces
and owned result tag echo are removed. The driver unions all logical aliases
before pool partitioning. Native projection keeps bit selectors out of EPATH and
preserves native DWORD versus UDINT identity for packed BOOL. Indexed Boolean
configuration must explicitly choose scalar or packedBooleanElement.

ReadBatch owns a bounded logical work scope. After variable-layout qualification,
it plans actual messages against request and response capacity. CPF framing,
optional UCMM reply header, MSP count/offset table, service headers, descriptors,
complete storage and padding are included. CountedScalar uses bare Read Tag;
Logix uses response-bounded MSPs or a bare request when required. The504-byte CIP
request capacity is a declared local profile, not a claimed negotiated device
capacity. A scalar valid as a bare request does not require an unnecessary MSP
table. A larger local counted-string maximum does not reject an actual shorter
value that fits the original receiver limit.

Fixed numeric storage does not probe. Unknown variable storage uses a bounded
read-only datatype probe; that data is never an application observation. Replies
outside the declared storage set are refused before owned text allocation. Local
text capacity/encoding refusal remains per leaf; malformed framing retires the
transport. Actual value reception time is captured per physical response, not
invented from the end of metadata discovery or from a PLC clock.

## Strings and bounded Logix models

ScalarProfile selects explicit Latin1, UTF8 or ASCII and an encoded-octet limit.
Latin1/255 is the local default. CIP STRING/SHORT_STRING consume the actual
UINT/USINT character count, not a simulator's fixed storage slot. No automatic
charset detection is used.

A Logix structure is qualified through its actual controller/program Symbol and
Template association. LEN must be DINT at0, DATA must be SINT[N] at4, and padding
never increases N. A handle and byte length do not establish STRING identity.
Nested members, explicit scalar array elements, case-insensitive scope lookup,
parent bounds, duplicate names, cycles and UDT member rank are checked. Raw arenas
and indexes are shared per connection, charged before retention, and invalidated
together by controller generation changes. Discovery values are discarded and
actual data is read only after qualification.

MetadataLimits independently bound cumulative complete native request/response
body octets, examined records/exchanges, and retained catalog ownership. The body
accounting includes CPF, the actual selected UCMM envelope/route, partial replies,
datatype probes and complete service refusals. Identity and generation use one
physical Logix guard MSP. No request renews the original deadline or cancellation.

## Governed controls and exact completion

PreparedWrite performs only qualified read-only preparation. The host commits its
grant before send enters the irreversible writer. Native integer-bit writes use
0x4E RMW masks derived from actual storage width; no stale whole-word rewrite is
used. CountedScalar refuses unadmitted RMW before a profile read or writer.

Target identity is checked during preparation and before/after the actual write.
Logix guards also check generation. Both future complete guard request bodies and
the original response upper bounds are reserved before granting a writer. A
pre-writer identity/generation change is known unsent. A post-write change is
indeterminate and consumes the connection; reconnect never repins another target.
Matching negative write replies also undergo the post guard. An observed write
reply survives a later guard failure separately from the final uncertain outcome.
The completion envelope admits both observed statuses before dispatch. No native
service acceptance is labelled field actuation.

An accepted prefix, definitive remote rejection, known-unsent tail and uncertain
current request remain separate outcomes. Physical exclusion stays whole-PLC
until independently verified alias metadata supports a narrower footprint.

## Configuration migration and evidence boundaries

Runtime points/actions/parameters are admitted through TryFrom models; target
JSON is not deserialized directly into mutable runtime layouts. Channel input
requires controllerProfile and controllerIdentity, without a guessed profile or
identity default. Identity input includes vendorId, deviceType, productCode,
revisionMajor, revisionMinor and serialNumber. Logix5000 requires an explicitly
expected Rockwell PLC identity. The schema exposes the same required fields.

messageMode and optional backplaneSlot remain explicit: null is no route and0 is
a real slot-zero route. Legacy slot/controlMessageMode/maxTimeouts fields are
rejected. stringEncoding, maxStringBytes and metadata limits are engineering
inputs. No retired signature, deprecated alias or compatibility re-export is
retained for the managed APIs.

The read-only controller_identity example takes IP:PORT, directCip or
unconnectedSend, and an optional backplane slot. It prints standard numeric
attributes without any symbolic access or control. Manual hardware tests require
NG_EIP_TEST_CHANNEL_CONFIG containing the complete explicit driver JSON; no fixed
LAN endpoint or synthetic identity is substituted.

Software evidence separately covers exact reference bytes, native TCP lifecycle,
SDK supervisor, response-size/ownership failures, Core/API/UI and current-source
release cohorts. Frozen C# assemblies expose their explicitly synthetic identity.
The original C format fixture refused standard Identity with status8. A separate
pinned source qualification adds a synthetic read-only Identity and explicit
direct entry to unchanged tag handlers; counted string, unsigned and DWORD
qualifications and both upstream licenses are retained. Such fixtures qualify
software behavior and wire formats, not real family transport or field devices.

Shared indexed models and response-aware planning are implemented; the former
16-STRING/1000-tag exchange-budget failure and1590-byte reply under a512-byte
limit have explicit RED/GREEN evidence. Full retained-cache/control ownership,
local refusal quiescence, target-device qualification and all remaining original
A3/program responsibilities remain open. User field deferrals remain in the main
implementation ledger. This patch note is not whole-program completion evidence.


## Local receiver admission and transport quiescence

A minimum valid reply that cannot fit the original local receiver produces a
per-leaf ResponseCapacity result before its data request. Original positions and
other valid observations remain complete, and the idle client can be reused.
Fixed/cached shapes are admitted before unnecessary model guards; no cached fact
is published as a successful value. Only actual structured observations retain
the generation boundary. A cached type refusal clears its wire shape so no
subsequent response can overwrite the refusal.

For a declared set of fixed storage kinds, MSP uses the maximum admitted width;
a receiver-bounded bare request uses the minimum feasible width and validates the
actual returned type/length. This admits an actual narrower valid kind without
claiming that a larger reply fits. An actually oversized, uncorrelated or partial
transport frame still consumes and retires the client. Local policy refusal and
uncertain transport failure are separate outcomes; neither renews the deadline.
