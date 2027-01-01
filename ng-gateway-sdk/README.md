# ng-gateway-sdk

`ng-gateway-sdk` is the official Rust SDK for building **southward drivers** and **northward plugins**
for NG Gateway.

## Migrating to SDK 0.7.0

`DriverSchemas` now accepts an optional `control_restriction`. Rust struct literals should set it to `None` for an unrestricted schema, or use `..DriverSchemas::default()`. Existing registrations that omit the JSON field retain their behavior, including actions with no driver-specific fields. Use `Some(ControlRestriction::ReadOnly)` for observation-only profiles or `Some(ControlRestriction::PointsOnly)` for drivers with point-based commands only. These restrictions narrow configuration choices. The converter must still check physical bindings before publication, and each control still requires its own authorization.

Before exporting a workbook, call `DriverSchemas::check_template` for the selected entity. `parse_template` checks the same capability on import. The native v5 entry point and C layout are unchanged. Rebuild the host and built-in images together.

Rebuild the host, all drivers and all plugins together. The sole entry point is
`ng_gateway_plugin_v5`. ABI 5 uses two 16-byte, little-endian logical endpoints in point metadata.
Wide integer and millisecond limits use signed 128-bit storage. Narrow numbers use binary64
in the low half, with zero padding. An absent endpoint has zero bytes and a clear presence bit.
Use `NumericBound` and validate `TypedRange` against the logical type. Configuration and session
epochs are independent nonzero types. Binary control values use unprefixed lowercase hex.
Rebuild every native consumer and use the new entry and header. Prior entry symbols are rejected.
Commissioning still has its own session, typed Method inputs and optional message evidence. A dormant session must never open a socket. Only an admitted
isolated operation may contact its configured peer. Production observation stays local. The SDK version and header fingerprint change together.
Remove dependencies on the former allocation and preparation observation helpers.
Passive producers use `Tap::offer` for one fact or `Tap::offer_batch` for a bounded input.
The selector borrows native data, checks the active scope and quotes the heap cost.
Return `Ok(None)` for an unrelated sample. Only the admitted builder may clone payloads.
A rejected in-scope observation contributes a gap even if there is no later sample.
Production binaries use their platform allocator. Instrumentation belongs to the
isolated measurement build and is unavailable to consumer code.

## What you can build

- **Southward driver** (`cdylib`): connect to field devices/buses (e.g. Modbus, S7, IEC104), implement
  collection, point writes and actions. The factory macro exports the versioned native entry that
  NG Gateway loads at runtime.
- **Northward plugin** (`cdylib`): consume unified `NorthwardData` from the gateway and deliver to
  external platforms (e.g. Kafka, Pulsar, ThingsBoard, HTTP), with backpressure-aware, supervised
  connection lifecycle.

## Key design principles

- **Unified supervision loop**: consistent connection state, retry/backoff, and failure semantics.
- **Hot-path efficiency**: lock-free handle publish, bounded queues, and strongly-typed values
  (`NGValue`) to avoid JSON on critical paths.
- **Product-grade observability**: `tracing` bridge to host, runtime log level governance, and
  structured state snapshots for UI/ops.
- **Native ABI** uses the `boot` contract, SDK `0.7.0` and one versioned C entry. Built-in components
  share the host build fingerprint. Independently built components retain their own artifact identity.

## UI enum label lookup

Use `ng_gateway_sdk::ui_schema::UiDataType::enum_key_by_label` in place of
`find_enum_key_by_label`. The lookup takes the same label and returns the same enum key.

## Rust API migration from 0.1

- Read connection predicates on `state.phase`, for example `state.phase.is_connected()`. The phase owns the connected, reconnecting, failed, and disconnected predicates.
- Read a northward envelope discriminator with `envelope.payload.envelope_kind()` for owned and borrowed envelopes. The wire discriminator remains `event.kind`.
- Use `duration.num_milliseconds()` in place of `ValueCodec::duration_to_ms(duration)`. S7 uses this signed value for text, timestamps, and numeric transforms.

## Template reader migration

Import `TemplateReadLimits` from `ng_gateway_sdk::ui_schema::workbook`. `DriverSchemas::parse_template` requires that policy and a caller work-check callback. The parser checks the original archive before calamine opens shared strings and styles, then bounds sparse cells and the dense worksheet rectangle before constructing a Range.

`ParsedDriverTemplate.rows` contains `TemplateRow` values with original physical Excel row numbers, including gaps and offset headers. `DriverEntityTemplate::validate_and_normalize_rows` now returns `Result<RowValidation, DriverError>` and accepts the same limits/check callback. `summary` and `error_count` describe the complete input; `errors` is a count/byte-bounded diagnostic projection. A caller must reject an invalid whole batch before publication rather than commit its valid prefix. HTTP callers retain their original arrival, data credit, deadline/cancellation and actual blocking join through the final result/response; a new numeric quota is not a replacement origin.

Nonempty invalid scalar text now remains visible to field validation, including optional fields. Integer cells must be integral and within `i64`; fractional or overflowing numeric cells are rejected instead of truncated or saturated. Use text cells for large exact integers. `Any` preserves exact `u64` text values, keeps larger integer and nonfinite text as strings, and retains explicit `null`. Empty/whitespace cells and documented Boolean aliases/nonzero numeric coercion retain their existing behavior. Native Excel error/nonfinite cells and date/duration cells in numeric/Boolean columns report the original physical row and field before mapping. String/`Any` date cells retain their existing serial-text representation.

`build_template` qualifies colliding localized headers with a unique column marker and machine key; noncolliding headers stay unchanged. This includes combined device/point schemas sharing the same field labels. Download a fresh template for an affected schema: unqualified ambiguous headers are rejected. The returned `DriverEntityTemplate` now carries `ambiguous_headers` for this admission check; construct it through `DriverSchemas::build_template`.

Union selectors reuse their existing typed field and normalize before branch fields are read, independently of worksheet order. Only active branches own data properties; inactive aliases cannot overwrite or remove an active value. Nested selectors retain their complete parent scope, and missing/unknown active tags reject the row. `FlattenColumn::union_condition` replaces the former single `union_discriminator`/`union_case_value` pair; `DriverEntityTemplate::discriminators` replaces `discriminator_keys`. Migrate consumers and rebuild the matching cohort. The HTTP producer reserves additional schema-copy capacity for this shared selector/ancestry metadata in its existing original domain.

## SDK 0.4 collection and delivery

Declare each attribute's fixed namespace through `RuntimePoint::snapshot_scope()`. Read incoming northward samples through `DeliveryRequest.data.view()`. Snapshots and delta batches can share immutable sample storage across destinations until an encoder writes the transport representation.

Signal `UnsentPayloadTooLarge` only when encoding exceeded the delivery limit and every transport or local action is still unsubmitted. The ABI v5 status is `NG_STATUS_DELIVERY_UNSENT_TOO_LARGE`. The host can then issue smaller point batches under the original destination and source fences. A single irreducible point waits for a repaired revision. Confirmations and failures after external submission retain their original delivery outcome.

## Native runtime resource ownership

Both factory macros export `ng_gateway_plugin_v5`. The host reads the descriptor and verifies the
component kind, target platform, SDK version, ABI fingerprint and artifact checksum before
construction. Built-in components must belong to the exact host build cohort. Independently built
components are installed through the authorized Custom driver or plugin path using their own
validated artifact identity. The published header defines the entry point, handles and callback
tables. [Native ABI header](abi/ng_gateway_plugin_v5.h)

The host lends the allocation domain and its configured worker count through the native bootstrap
table. The issuing image constructs and owns its runtime and Rust objects. Callbacks borrow data
for the duration of the call. Operations that outlive a call retain their original handles and
publish one terminal result. The issuing owner releases each handle. A retired generation refuses
new work while outstanding owners return their leases. Loaded images remain resident while code
and callbacks can still be referenced.

The factory bootstrap supplies the absolute installation directory as a borrowed byte slice of at most 4096 bytes. Unix uses native pathname bytes. The SDK retains an admitted copy in the factory binding and exposes it through `SouthwardInitContext.installation_root` and `NorthwardInitContext.installation_root`. Resolve installation-relative certificate, device and plugin files with `installation_root.resolve(path)`. Explicit absolute paths continue to name the external file. The process working directory belongs to the launcher.

## Runtime-bound actor execution

Startup replies, actor and stop tasks, operation replies and the bounded collection and control
registries are admitted before the corresponding native work starts. Startup quota refusal
leaves the mailbox receiver in place for retry. Stop failure retains the outstanding join and
surfaces incomplete cleanup. Losing a startup or shutdown waiter leaves the actual task owned.

Collection work may be cancelled during shutdown. Accepted controls carry their original
deadline, cancellation and protocol evidence through the terminal result. Construction contexts
supply `allocation_budget`, and factories admit their concrete outputs in that exact domain.
`DriverFactory::create_driver` and `PluginFactory::create_plugin` return
`ng_gateway_sdk::allocation::Shared` views inside the issuing Rust image.

Use `ng_gateway_sdk::admission::ByteBudget` for admission and
`ng_gateway_sdk::allocation::{Shared, PreparedShared, Buffer}` for owned storage. Custom factories
prepare their concrete output with `PreparedShared::try_new` before asynchronous construction,
then consume the preparation with `initialize` after success. Error and cancellation retire the
unpublished storage before returning the original credit.

## Registered observation contract

Registered observations use `ng_gateway_sdk::capability::{Context, Definition, Reply}`.
The former `southward::capability` module is removed; update every import and factory
registration to the common path. Observation errors convert explicitly into the existing
driver, northward and host error types while preserving resource, deadline and cancellation classes.

The host `ResponseReservation` supplies one original `ByteBudget` and transfers prepaid
response credit with `reserve_response`. Native temporary allocations use
`context.allocation_budget()`. Response encoding counts output before allocating it.
`Context::respond` creates an opaque `Reply`; `AsRef<[u8]>` borrows its JSON and
`Bytes::from(reply)` transfers the encoded body with its actual admission owner.
Every body alias retains the original count/byte responsibility until its final release.
`Context::retain` verifies exact invocation identity and refuses a foreign reply origin.

Absolute deadlines are retained across observation, including a final successful poll.
An observed native failure keeps its original cause. The observation context grants no
protocol Write or control stage. Northward dispatch and final HTTP/export ownership must
use the same registered contract when their caller migration is complete.

## Point observation clocks

The `boot` sample contract keeps source evidence and gateway clocks independent:

- `sourceTime` is supplied by the data source. `sourceTimeStatus` explains whether it is
  provided, not observed, not provided, not bound, partial, uninterpreted, or invalid.
  Gateway collection time must never be assigned to this field.
- `receivedTime` is required for every observation, including unchanged values and observations
  with invalid source quality. It is captured at response reception or the native callback boundary.
- `stateChangedAt` is stamped by Core when publishing semantic state changes, including freshness transitions. Repeated
  identical observations retain this clock while refreshing `receivedTime`.
- `protocolTime: { kind, time }` replaces `reportTime`. The kinds are `upstreamServer`,
  `reportCreated`, and `datasetStateChanged`; none implicitly becomes per-point source time.
- `dataTime: { time, origin, fallback }` is derived, never stored or re-stamped during delivery.
  Observations prefer source time unless it is absent or explicitly invalid, failed, or
  unsynchronized; otherwise they use reception time with an explicit reason. Freshness events
  use their state-transition time. Uninitialized points have no data time.

Partial observations use `Option<SourceTimeUpdate>`: absence leaves the timestamp unchanged,
`Provided` replaces it, and `Unavailable` explicitly clears it. A changed value without new
source-time evidence clears the previous value's timestamp. Protocol deadline and lifetime
decisions use monotonic clocks; wall clocks provide UTC evidence only.

All native drivers, plugins, host artifacts, and wire consumers must migrate together. The old
`reportTime` shape and contradictory or forged clock evidence are rejected. Kafka/Pulsar batch
timestamps are labeled `ts_origin=batch`; per-point `dataTime` remains in every canonical state
encoding. OPC UA keeps source and local server clocks distinct, and ThingsBoard groups telemetry
by each sample's derived data time.

## Build inputs

The workspace SDK build ID identifies the selected native product. The
`native-product-v3` calculation starts at the host and selected libraries,
follows normal and active build dependencies for the target, and records the
resolved features, package origins and checksums. The publisher compares the
selection with Cargo's actual compiler events. A missing or extra package or a
different feature set prevents publication. The profile, compiler, target,
build flags, UI selection, SDK sources, ABI header, embedded IEC rules and
declared generator inputs still participate. Development-only dependencies
and separate test suites do not enter the production graph. Rust syntax
determines which modules and inline declarations belong only to tests or
measurement. The ordinary identity hashes the original bytes of active
declarations in order. A shared module stays bound when any ordinary caller
uses it. Unknown feature predicates retain their inputs. A measurement build
also binds its active measurement sources. Verification records the separate
method inputs and the complete release records both identities. The SDK
archive carries the same build logic for independent consumers.

Build the host and its built-in libraries together when changing identity
versions. A previous built-in library cannot be mixed with the new host.
Rollback selects the previous complete installation. Independent plugins
retain their separate SDK and ABI v5 checks and exact image digests.
Qualification records the full lockfiles and the identity of the tools and
checks separately. An unchanged SDK build ID alone cannot authorize reuse
of an earlier qualification result.

Cargo target runners (`CARGO_TARGET_<TRIPLE>_RUNNER`) launch an already built
program. Record the selected runner and its digest with the execution evidence.
Moving that runner leaves the SDK identity unchanged. Target linkers, compiler
flags, profiles, features and compiler wrappers remain build inputs.

A product build uses the host workspace inputs. That workspace declares
`workspace.metadata.ng-plugin-build.inputs` in its
`Cargo.toml`. These are distinct relative paths to existing, mandatory files or
directories and must include `Cargo.toml` and `Cargo.lock`. Add every workspace
configuration root that contributes to the cohort; changing this list invalidates
the watched manifest. The SDK rejects missing declared roots, nonregular files,
lexical escapes, and symlinks at any level below the original root.

`workspace.metadata.ng-plugin-build.env` is a required explicit array of global
environment names that affect native tools or custom compilation. Values are
fingerprinted without being printed; absent and empty values are different
inputs. Cargo-provided `CARGO_*`, `DEP_*`, `TARGET`, `HOST`, `OUT_DIR`, and profile
fields cannot be declared as global watch inputs. The repository explicitly
tracks its global C/C++ compiler, flags, archiver and pkg-config settings.

A local package contributing to that cohort can declare
`package.metadata.ng-plugin-build` with both `inputs` and `env` arrays. Its input
paths are relative to that package and must exist; unknown keys are rejected.
Declare every native header, generated-input template, linker script, extra Rust
source or custom tool configuration outside `src` and `assets`. Target-specific
compiler variables must be listed by their exact global names. The host gathers
these declarations from the locked local dependency graph, so they share one
cohort identity and Cargo watches their changes.

`xtask build` validates declared global values before packing UI or invoking
Cargo, including when the SDK build script is already cached. A non-Unicode
declared value is rejected without logging its content. Ordinary Cargo's
environment watcher can treat that value as absent, so build.rs validation
alone cannot establish this preflight guarantee.

Each selected local package directory is watched so creating or deleting an optional
`build.rs`, `boot-contract`, `src`, `assets` or a package's declared build inputs
triggers a fresh calculation. The SDK also includes its build-identity modules.
Existing production files in those roots are hashed. Cargo output must
be outside every watched package or declared input directory. The workspace's
usual `target/` satisfies this when packages are subdirectories. Native tool
binaries and installed libraries need separately pinned source or artifact evidence.

For an independent extension, use a separate Cargo project, pin the crates published
at `0.7.0`, keep its own `Cargo.lock` and leave `NG_GATEWAY_BUILD_ROOT` unset.
The packaged SDK derives its build identity from its own sources, ABI header,
available package metadata and compiler settings. Build the `cdylib` for the
host target and install it with the SHA-256 of that exact image.

## Quick start (driver)

Sample quality uses explicit nullable facts. `SourceQuality.test` and the clock
failure/synchronization/leap-second fields in `TimeQuality` are `Option<bool>`;
`None` serializes as `null` and must stay unknown in every consumer. Time validity,
seasonal and substituted-time facts are separate. Rebuild all callers and metadata
consumers for this contract; omitted or old boolean assumptions are not repaired by
compatibility aliases.

IEC 61850 engineering requests require independent `namespaces.rules` and
`namespaces.presenceRules`. Use `iec71Edition2` for the inspected 2011 namespace
clauses and explicitly select `tr9010Edition1` or `iec71Amendment2020` for presence.
The latter covers only the six inspected conditions in the amendment's replacement
table after Figure 64. Unsupported conditions remain unknown. The former combined
`iec71Edition2Tr9010Edition1` value and omitted presence fields are rejected; callers
must rebuild their requests and regenerate preflight plans. Rule selection does not
establish captured device editions or grant runtime authority.

Declare the library output and pin the SDK.

```toml
[lib]
crate-type = ["cdylib"]

[dependencies]
ng-gateway-sdk = "=0.7.0"
```

Export a driver factory via macro:

```rust
use ng_gateway_sdk::ng_driver_factory;

ng_driver_factory!(
    name = "My Driver",
    description = "Demo driver",
    driver_type = "my_driver",
    component = MyConnector,
    metadata_fn = build_metadata,
    model_convert = MyConverter
);
```

## Quick start (plugin)

Declare the library output and pin the SDK.

```toml
[lib]
crate-type = ["cdylib"]

[dependencies]
ng-gateway-sdk = "=0.7.0"
```

Export a plugin factory via macro:

```rust
use ng_gateway_sdk::ng_plugin_factory;

ng_plugin_factory!(
    name = "My Plugin",
    description = "Demo plugin",
    plugin_type = "my_plugin",
    component = MyConnector,
    metadata_fn = build_metadata,
    model_convert = MyConverter
);
```

## License

Apache-2.0
