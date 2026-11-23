# ng-gateway-sdk

`ng-gateway-sdk` is the official Rust SDK for building **southward drivers** and **northward plugins**
for NG Gateway.

## What you can build

- **Southward driver** (`cdylib`): connect to field devices/buses (e.g. Modbus, S7, IEC104), implement
  collection / write-point / actions, and export the `boot` native contract so the matching NG Gateway build can load the driver at runtime.
- **Northward plugin** (`cdylib`): consume unified `NorthwardData` from the gateway and deliver to
  external platforms (e.g. Kafka, Pulsar, ThingsBoard, HTTP), with backpressure-aware, supervised
  connection lifecycle.

## Key design principles

- **Unified supervision loop**: consistent connection state, retry/backoff, and failure semantics.
- **Hot-path efficiency**: lock-free handle publish, bounded queues, and strongly-typed values
  (`NGValue`) to avoid JSON on critical paths.
- **Product-grade observability**: `tracing` bridge to host, runtime log level governance, and
  structured state snapshots for UI/ops.
- **Exact build cohort**: host, drivers, and plugins use `0.0.0-boot`, the `boot` contract, and the same build fingerprint. Rust trait objects are not a stable ABI across builds.

## Template reader migration

Import `TemplateReadLimits` from `ng_gateway_sdk::ui_schema::workbook`. `DriverSchemas::parse_template` requires that policy and a caller work-check callback. The parser checks the original archive before calamine opens shared strings and styles, then bounds sparse cells and the dense worksheet rectangle before constructing a Range.

`ParsedDriverTemplate.rows` contains `TemplateRow` values with original physical Excel row numbers, including gaps and offset headers. `DriverEntityTemplate::validate_and_normalize_rows` now returns `Result<RowValidation, DriverError>` and accepts the same limits/check callback. `summary` and `error_count` describe the complete input; `errors` is a count/byte-bounded diagnostic projection. A caller must reject an invalid whole batch before publication rather than commit its valid prefix. HTTP callers retain their original arrival, data credit, deadline/cancellation and actual blocking join through the final result/response; a new numeric quota is not a replacement origin.

Nonempty invalid scalar text now remains visible to field validation, including optional fields. Integer cells must be integral and within `i64`; fractional or overflowing numeric cells are rejected instead of truncated or saturated. Use text cells for large exact integers. `Any` preserves exact `u64` text values, keeps larger integer and nonfinite text as strings, and retains explicit `null`. Empty/whitespace cells and documented Boolean aliases/nonzero numeric coercion retain their existing behavior. Native Excel error/nonfinite cells and date/duration cells in numeric/Boolean columns report the original physical row and field before mapping. String/`Any` date cells retain their existing serial-text representation.

`build_template` qualifies colliding localized headers with a unique column marker and machine key; noncolliding headers stay unchanged. This includes combined device/point schemas sharing the same field labels. Download a fresh template for an affected schema: unqualified ambiguous headers are rejected. The returned `DriverEntityTemplate` now carries `ambiguous_headers` for this admission check; construct it through `DriverSchemas::build_template`.

Union selectors reuse their existing typed field and normalize before branch fields are read, independently of worksheet order. Only active branches own data properties; inactive aliases cannot overwrite or remove an active value. Nested selectors retain their complete parent scope, and missing/unknown active tags reject the row. `FlattenColumn::union_condition` replaces the former single `union_discriminator`/`union_case_value` pair; `DriverEntityTemplate::discriminators` replaces `discriminator_keys`. Migrate consumers and rebuild the matching cohort. The HTTP producer reserves additional schema-copy capacity for this shared selector/ancestry metadata in its existing original domain.

## Native runtime resource ownership

The host passes its original process `Arc<ByteBudget>` through Gateway preparation
and the process-native registry. Native initialization uses
`ng_driver_initialize_factory` / `ng_plugin_initialize_factory`; remove the former
zero-argument factory and tracing initialization calls. Both sides must verify the
complete image and SDK build identity before calling this Rust cohort adapter.

The initialization call borrows `ffi::runtime::Bootstrap` and writes one typed
`io::Result<ng_gateway_runtime::allocation::Shared<dyn DriverFactory/PluginFactory>>` into the
host's initialized empty output slot. A managed library runtime and both concrete
factory controls are admitted before the factory implementation is constructed.
There is no unavailable-runtime factory or host-runtime tracing fallback. Copied
factory views and construction tasks keep the original domain through their real
allocation lifetime. Native image policy, domain identity and failed initialization
remain frozen until process restart; cached callbacks and mapped code stay resident.

`NativeImageRegistry::process` also takes the admitted host runtime's applied
`Handle::metrics().num_workers()`. It freezes that count with the original byte
owner. `Bootstrap::new` carries the original `Arc<ByteBudget>` and this nonzero
worker count; the former budget-only `From<Arc<ByteBudget>>` is removed. Native
`LibraryRuntime::initialize` consumes this policy and calls the public Builder
worker setting, so it does not reread or allocate `TOKIO_WORKER_THREADS` inside
the factory boundary. A different worker policy cannot rebind an existing image.
The process runtime still resolves its usual environment/CPU default once;
embedding hosts propagate their explicitly applied count. This is a cohort API
change: migrate all callers and rebuild host and every native plugin together.

This remains a matching-source/toolchain build cohort, not a stable multiversion
C ABI. Arbitrary factory captures, actor/mailbox/metadata/residency controls and
native stacks/TLS still require their own original ownership and final acceptance.

## Runtime-bound actor execution

Runtime-aware actors retain their factory's exact original process domain.
Startup replies, actor/stop task cells, operation replies and the fixed real
collection/control task registries are admitted before native callbacks. Startup
quota refusal leaves the mailbox receiver in place for a later retry. Stop
refusal reports incomplete cleanup and keeps the retained join/result policy;
losing a startup or shutdown waiter does not discard the actual task owner.

Collection work may be cancelled during shutdown. Accepted controls retain their
original deadline, cancellation and observed evidence until their actual handles
are joined. Fixed cancellation metadata uses canonical physical storage in the
same domain; no replacement executor, queue or quota is created. Reply data uses
admitted oneshot storage and is retired before its original allocation credit.
Both construction contexts require `allocation_budget`, the exact original process
owner already retained by the real factory. Runtime-aware factories reject a
foreign owner even when its numeric limit is equal. `DriverFactory::create_driver`
and `PluginFactory::create_plugin` return canonical `Shared` views; callers retain
those views directly. The former Box output and Box-to-Arc receiving conversion
are removed. Concrete macro outputs and runtime-aware outer outputs prepare their
actual final storage before invoking the asynchronous constructor or publishing.

`Shared`, `PreparedShared`, and fixed `Buffer` are defined by the existing
`ng-gateway-runtime` owner. Tokio's native storage stays private; SDK and FFI
signatures use the project types directly. The runtime keeps its unsafe-code
prohibition and uses pinned official safe components with source-bound layouts.
Factory macro consumers declare `ng-gateway-runtime = { workspace = true }`
directly in the same host build workspace; no SDK re-export provides a legacy
Tokio container path.

Custom factories prepare concrete output with `PreparedShared::try_new` before
construction and handle its fallible `initialize` result only after success; error/cancellation
releases the unpublished physical storage before its original receipt. This is a
clean source-cohort migration: recreate every context and rebuild the host and all
drivers/plugins together. Actual mpsc backing, variable payload, metadata/opaque/
native OS/global ownership and full lifecycle acceptance remain required.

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

The host workspace must declare `workspace.metadata.ng-plugin-build.inputs` in its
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

A local dependency or external plugin can declare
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

Every local package directory is watched so creating or deleting an optional
`build.rs`, `build_identity.rs`, `boot-contract`, `src`, `assets` or a package's
declared build inputs invalidates the
identity. Existing production files in those roots are hashed. Cargo output must
be outside every watched package or declared input directory; the workspace's
usual `target/` satisfies this when packages are subdirectories. External plugins
set `NG_GATEWAY_BUILD_ROOT` to this host workspace and keep their output outside
their own package directory. No missing path is emitted as a Cargo watch input.

This input contract does not certify Rust trait-object ABI compatibility across
builds or discover undeclared inputs used by arbitrary external tools. Native
tool binaries and externally installed libraries need separately pinned source
roots or artifact evidence; declaring a tool path alone does not hash its bytes.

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

Add dependency:

```toml
[dependencies]
ng-gateway-sdk = "=0.0.0-boot"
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

Add dependency:

```toml
[dependencies]
ng-gateway-sdk = "=0.0.0-boot"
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
