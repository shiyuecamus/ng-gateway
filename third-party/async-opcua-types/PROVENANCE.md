# Maintained native OPC UA values

Upstream freeopcua/async-opcua async-opcua-types0.19.0, from commit
9ad28fc011002398f2e8a95696a50408a14531d9. Original registry sources
and MPL-2.0 copyright notices are retained. This native dependency has no
gateway SDK or driver dependency.

Maintained changes validate binary Variant and array contracts before
encoding or retaining malformed states. Variant wire dimensions require
positive extents and at least two dimensions; empty Variant arrays omit
the dimension field. Schema-owned inline matrices retain their declared
dimensions and encode no elements when an extent is nonpositive. Checked
products match the actual typed element count. Illegal scalar Variant
nesting has no runtime enum state and is rejected during decoding.
DataValue and DiagnosticInfo own their actual recursive depth guards,
including recovery after rejected input; diagnostic encoding borrows the
recursive tail. Null and empty arrays may normalize as Part6 5.1.11 permits.

Homogeneous arrays own their actual Vec<T>; only Variant arrays own
Vec<Variant>. The public owner is array::Array, with array::values::Values
and allocation-free borrowed element views. The root Array/ArrayError
exports, public mutable shape/storage fields, old tagged tuple conversions,
new_single/new_multi constructors and redundant Variant::is_valid are removed.
Vector constructors infer their native kind from T; matrix construction
uses TryFrom<(Vec<T>, Vec<u32>)> for Variant or TryFrom<(Values, Vec<u32>)>
for Array. Every caller migrates without compatibility aliases.

NamespaceArray rank, native String type, namespace zero, nonempty unique
identities and UInt16 cardinality are validated by NamespaceMap::try_from.
The old new_from_variant_array constructor is removed. Product URI policy
remains in the driver. Relative-path initial staging is
bounded by its token policy before allocation. No compatibility aliases
or forwarding exports are added.

The checked optional JSON Variant and inline-matrix subset uses the legacy
1.04 field/layout rules. ExtensionObject uses UaTypeId/UaEncoding/UaBody.
These tests do not establish a complete 1.04 or 1.05 JSON mapping profile.

Native owned-data admission and host staging remain separate boundaries.
Original-domain payload, String/Vec backing and logical typed index slots retain
their leases through actual owners. Private Arc/hash metadata and native internal
rehash peaks are unmeasured under resource profile B; no process-RSS cap or
universal library-internal OOM recovery is claimed. Full production acceptance
remains open.


The maintained NumericRange definition is numeric_range::{Axis, NumericRange},
with private flat validated axes, allocation-free empty/single-axis storage,
canonical decimal syntax and one exact binary String prefix. Old root range
exports, public invalid range states and redundant validity factories are
removed. Service wire fields remain UAString; semantic native service owners
parse them into checked values and retain operation-level failure semantics.
The exact upstream macros/core-namespace0.19.0 packages are also maintained at
commit9ad28fc011002398f2e8a95696a50408a14531d9 to migrate generated consumers;
MPL-2.0 source headers, VCS records and licenses are preserved.

Native String range positions are Unicode scalar values and ByteString range
positions are octets. Indexed writes validate the complete replacement and
stage variable-width text before changing any destination element. These
changes require real service, subscription and independent-peer qualification;
previous byte-layout evidence alone does not establish that complete scope.

The earlier JSON description applies specifically to the legacy Variant and
inline-matrix layout. Other types, including ExtensionObject, use UaTypeId,
UaEncoding and UaBody fields. This subset work does not establish a complete
1.04 or 1.05 JSON mapping profile. When XML parsing is disabled, JSON XML bodies
retain their original encoding identity and opaque UTF-8 bytes.

The JSON test oracle enables `serde_json/float_roundtrip` for exact finite IEEE parsing. OPC UA built-in numeric domains end at signed/unsigned 64-bit integers and Float/Double, so the test dependency does not enable `arbitrary_precision`. That unrelated representation feature propagates across workspace tests and changes generic Serde/JMESPath number handling; the full built-in integer and finite floating-point boundaries are covered by explicit regressions. Production JSON encoding/decoding remains owned by the existing native struson implementation.

Native JSON numeric correction: Int64/UInt64 use decimal JSON strings as required by Part 6 section 5.4.2.3, with digits streamed to the JSON writer without an intermediate String. Finite Float/Double values remain JSON numbers; the only accepted floating-point strings are NaN, Infinity and -Infinity. Numeric overflow and nonzero underflow are rejected. Internal raw-value, ExtensionObject and raw-body forwarding readers permit the complete native IEEE exponent domain while retaining their existing lexical nesting settings. Caller-created readers must use the documented numeric reader setting; aggregate retention budgets remain a separate open item.

E4 migration preserves exact positive-rank Argument dimensions rather than padding
short shapes. Generated standard service and event NumericRange wire fields use
UAString; semantic parsing remains at the original consumer boundary. The intrinsic
SessionAuthenticationToken owner is session::SessionAuthenticationToken. Generated
bitflags own their canonical AdmittedClone implementation. Existing custom metadata
is exported by its actual custom owner rather than a public implementation module.

SharedDecoded transfers the original decoded lease and shares its actual value;
private Arc layout factories and parallel fallible conversions are removed. Concrete
ExtensionObject body Box data is still admitted before decoding or its factory.
Generated numeric Rust variants follow the checked name projection while preserving
original SymbolName metadata and numeric/wire IDs. All callers migrate without aliases.

The native generator renders models from bound inputs. Artifact limits and atomic
publication belong to ng-gateway-engineering/opcua-codegen, whose CLI is
`ng-gateway-opcua-codegen CONFIG_YAML ARTIFACT_JSON`. It replaces the old vendor
artifact CLI. Generated Rust passes through the pinned repository Rustfmt step;
raw and formatted artifacts remain separately bound. No generated file is hand edited.
Tests and receipts are source-specific; this provenance does not assert held
Session/security or final Gateway/performance/platform/recovery acceptance.
