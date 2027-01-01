# ng-gateway Engineering Guide for Agents & Contributors

> **Architecture Baseline**: Rust 2024 (`resolver = "3"`) · 32 First-Party Crates · Single Tokio Runtime · Static Built-in Connectors + Out-of-Process gRPC-UDS External Plugins · SQLite `WAL + FULL` · Axum 0.8 + OpenAPI 3.1 + RFC 9457.
> **Rule Hierarchy**: Anything enforced by `rustc`, `clippy`, `rustfmt`, `cargo-deny`, `nextest`, `buf`, or CI is NOT repeated here—let tools fail fast and fix the root cause.

## 1. Repository Layout (32 First-Party Crates)

- `crates/` (**12 core**):
  - `ng-gateway-types` (L0 pure values, clocks, layered `thiserror` domain errors)
  - `ng-gateway-macros` (`proc-macro = true` for `#[derive(DriverMetadata)]`, re-exported by `spi`)
  - `ng-gateway-spi` (L1 built-in RPITIT SPI, `ChannelRuntimeHandle`, optional `transport`/`pki`/`northward-codec`)
  - `ng-gateway-plugin-sdk` (**sole `publish = true` crate**, zero private workspace deps, gRPC-UDS + optional `memfd`)
  - `ng-gateway-common` (modular settings, tracing, `prometheus-client` metrics, RBAC, 13 aggregated port traits)
  - `ng-gateway-storage` (SeaORM 2.0 + SQLite `WAL + FULL` + `sea-orm-migration`, 21 core tables)
  - `ng-gateway-core` (acquisition/delivery/control engine + UDS plugin host; **zero concrete driver deps**)
  - `ng-gateway-web` (Axum 0.8 + Hyper 1.x + `utoipa` + `garde` + RFC 9457 + Excel + `rust-embed` UI)
  - `ng-gateway-bin` (single composition root `lib.rs` + `main.rs` + Cargo feature presets + `jemalloc`)
  - `ng-netd` (independent Linux privileged network/Wi-Fi/AP daemon via UDS + `SO_PEERCRED`)
  - `ng-iec61850-lint` (offline IEC 61850 SCL/NSD/XSD validation & compilation CLI)
  - `ng-gateway-xtask` (lightweight CLI: `build`, `stage-ui`, `openapi`, `package`, `peers`)
- `protocols/` (**6 pure Sans-IO**): `iec61850`, `iec104`, `s7`, `mc`, `dlt645`, `cjt188` (`publish = false`, zero internal deps).
- `drivers/` (**10 built-in southward `rlib`**): `modbus`, `s7`, `mc`, `dlt645`, `cjt188`, `iec104`, `iec61850` (`goose` feature = pure Rust `AF_PACKET`), `dnp3`, `ethernet-ip`, `opcua`.
- `plugins/` (**4 built-in northward `rlib`**): `thingsboard`, `opcua-server`, `pulsar`, `kafka`.
- `proto/`: Multi-language external plugin Protobuf contract (`ng.gateway.plugin.v1`, BSR `buf.build/ng-gateway/plugin`).
- `ng-gateway-ui/`: Git submodule (Vue Vben Admin). **Only edit `apps/web-antd` and generated `packages/types/src/generated/openapi.d.ts`.**

## 2. Non-Negotiable Platform Invariants

- **Ports & API**: HTTP `8978` / HTTPS `8979` (`allow_plaintext_http = false` when TLS enabled); business API prefix `/api/v1` (public exceptions: `/metrics`, `/healthz`, `/health/{live,ready}`, `/branding.json`, `/favicon.ico`); errors follow RFC 9457.
- **Security**: Main process runs non-root as `User=ng-gateway`; secrets encrypted with `$enc:v1:aes256gcm:...` using `/var/lib/ng-gateway/secrets/master.key` and stable logical `uid` AAD; Argon2id minimum password length `15`; `/probe` & Wire Tap strictly `SYSTEM_ADMIN`.
- **Concurrency & Profile**: Single Tokio runtime; unified locks (`parking_lot`, `tokio::sync`, `arc-swap` without `rwlock-strategy`, `dashmap`); Release profile uses `opt-level = 3` and `panic = "unwind"`.
- **Versioning**: Track A (31 private crates + packages + Docker + Helm `appVersion`) follows root `[workspace.package].version` (`vX.Y.Z`); Track B (`ng-gateway-plugin-sdk` + `.proto`) evolves independently (`plugin-sdk-vX.Y.Z`).

## 3. Hard Architectural Boundaries & Anti-Regression Ban List

1. **NEVER reintroduce retired over-engineering** (read `docs/adr/` before questioning any of these):
   - **NO** application-layer micro-byte accounting (`ByteBudget` / `ByteLease` / `DataLease` / quota consoles). Use bounded queues, per-frame caps, RSS soft-breaker, and OS cgroup v2 (`ADR-001`).
   - **NO** in-process `cdylib` / `dlopen` / `libloading` / C ABI plugins. Built-ins are static `rlib`; external plugins are out-of-process gRPC-over-UDS + optional `memfd` (`ADR-002`).
   - **NO** custom HIR/AST lint engines in `xtask`, hardcoded test-path registries, or custom type aliases (`StdResult`/`AnyhowResult`/`SyncMutex`) (`ADR-003`).
   - **NO** `EXPECTED_SCHEMA_HASH`, raw-SQL table macros, `redb`/`fjall`, or 1s DB polling loops (`ADR-004`).
   - **NO** pulling privileged `zbus`/NetworkManager ops or XSD validation back into `ng-gateway-core`; NEVER set `ProtectControlGroups=true` on `ng-gateway.service` (`ADR-005`).
   - **NO** two-phase approval/draft workflows on routine CRUD; use single-step CRUD + double-buffered hot reload (`ADR-006`).
2. **NO new third-party forks in `third-party/`**: Always use upstream `crates.io` crates with standard SemVer ranges (never pin `=x.y.z` in `ng-gateway-plugin-sdk`). `third-party/dnp3` is the sole explicitly exempted local crate (`deny.toml`).
3. **Zero concrete driver deps in `ng-gateway-core`**: Drivers/plugins attach strictly at the `ng-gateway-bin` composition root via `MonomorphizedDriverRunner<D>`.
4. **Zero `unsafe` by default**: `SoA + Per-Slot Seqlock` is 0-`unsafe`. Only `memfd` ringbuf and Linux `AF_PACKET` may use narrow `#[expect(unsafe_code, reason = "...")]` with Miri / fault-injection coverage.
5. **NEVER touch the 6 idle Vben shells** in `ng-gateway-ui` (`web-ele`, `web-naive`, `web-tdesign`, `backend-mock`, `playground`, `docs`).
6. **NEVER auto-rewrite baselines or silence failures** by loosening lints, weakening assertions, or skipping tests.

## 4. Golden Verification Commands

Run only the checks relevant to your change (on local dev machines, keep Cargo parallelism `<= -j 2` via `~/.cargo/config.toml` or CLI):

```bash
# 1. Format, Clippy (strict workspace lints), supply-chain & unused deps
cargo fmt --all -- --check && cargo clippy --workspace --all-targets -j 2 -- -D warnings && cargo deny check && cargo machete

# 2. Unit & integration tests (auto-discovered, isolated)
cargo nextest run --workspace -j 2

# 3. Fast local build (static built-in connectors, no UI rebuild)
cargo xtask build --preset standard --without-ui

# 4. Sync OpenAPI 3.1 JSON + frontend TypeScript types after ANY Web API change
cargo xtask openapi export   # CI verifies zero drift via `cargo xtask openapi check`

# 5. Frontend checks (web-antd only; unit tests run from UI root)
pnpm --dir ng-gateway-ui --filter @vben/web-antd run typecheck && pnpm --dir ng-gateway-ui test:unit
```

On-demand deep checks:
- Protocol interop (7 real peers): `cargo xtask peers up --profile all && cargo nextest run --profile interop --run-ignored only -p <crate>`
- Proto / SDK compatibility: `buf lint proto && buf breaking proto --against '.git#branch=main,subdir=proto'` and `cargo semver-checks check-release -p ng-gateway-plugin-sdk --all-features`
- Concurrency UB check: `cargo +nightly miri nextest run -p ng-gateway-core --lib realtime::seqlock -p ng-gateway-plugin-sdk --lib ringbuf::heap_sim`

## 5. Local Build Hygiene, Submodule & Browser Rules

- **Single Cargo Cache**: Keep the repository root `target/` as the only persistent Cargo cache. Do NOT set a persistent `CARGO_TARGET_DIR`. Delete temporary build directories immediately on exit. If disk space runs low, run `cargo clean` and retry.
- **UI Submodule PR Order**: Merge and push `ng-gateway-ui` PRs (including updated `openapi.d.ts`) BEFORE updating the `ng-gateway-ui` gitlink in the main repo PR.
- **Browser Automation**: Use Playwright's bundled Chromium Headless Shell with an isolated temp directory and per-test context. NEVER probe, auto-detect, or reuse personal Chrome profiles; kill spawned browser processes before removing the temp dir.

## 6. Progressive Disclosure Index (Read Only When Relevant)

- **Scoped Rules**: `crates/ng-gateway-storage/AGENTS.md` · `crates/ng-gateway-web/AGENTS.md` · `crates/ng-gateway-plugin-sdk/AGENTS.md` · `ng-gateway-ui/AGENTS.md`
- **Live Architecture Docs**: `docs/architecture/system-overview.md` · `runtime-and-pipeline.md` · `storage-and-state.md` · `plugins-and-protocols.md` · `security-and-ops.md`
- **Architecture Decision Records**: `docs/adr/ADR-001`..`ADR-006`
- **Testing, Commits & Releasing**: `docs/development/testing.md` · `docs/development/releasing.md` · `.github/commit-convention.md`
