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
`build.rs`, `build_support.rs`, `boot-contract`, `src` or `assets` invalidates the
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
