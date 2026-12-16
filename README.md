<div align="center">
  <a href="https://github.com/shiyuecamus/ng-gateway">
    <img alt="NG Gateway Logo" width="215" src="https://i.postimg.cc/MTkKmT2b/image.png">
  </a>
  <br /><br />
</div>

<p align="center">
  <b>NG Gateway · A high-performance industrial IoT edge gateway in Rust</b>
</p>

<p align="center">
  High concurrency · High throughput · Low latency · Reliability · Observability · Extensible
</p>

<p align="center">
  <a href="https://www.rust-lang.org">Rust 1.99.1</a> · Tokio runtime · Runtime-pluggable Southward drivers & Northward plugins
</p>

<p align="center">
  <b>English</b> · <a href="./README.zh-CN.md">简体中文</a>
</p>

---

<p align="center">
  <img alt="NG Gateway Web UI - Dashboard" width="900" src="https://i.postimg.cc/QMSmdkgX/ng-home.png" />
  <br />
  <br />
  <img alt="NG Gateway Web UI - Channel Observability" width="900" src="https://i.postimg.cc/2yMJFFbn/ng_channel.png" />
</p>

---

## 🌐 Documentation

- **Docs**: [ng-gateway.com](https://ng-gateway.com)
- **Quick Start (Docker)**: [Install / Quick Start](https://ng-gateway.com/install/)

## ✨ Features

- **Runtime-pluggable Southward drivers (cdylib)**: install / probe / enable on demand
- **Runtime-pluggable Northward plugins (cdylib)**: install / probe / enable on demand, app-isolated runtime
- **Backpressure-first pipeline**: bounded queues end-to-end with explicit failure semantics
- **Protocol-aware batching (Planner)**: reduce RTT and device pressure via batched reads/writes (e.g. Modbus / S7 / MC)
- **Observability for operations**: Prometheus metrics (`/metrics`) + Web UI + live snapshots (Monitor)
- **Runtime tuning & log governance**: runtime settings + per-channel/app log level override with TTL

## 🎯 What it is for

NG Gateway targets industrial edge deployments where you need **high-throughput acquisition**, **reliable uplink delivery**, and **operational-grade observability** across diverse protocols and downstream platforms.

Typical scenarios:

- Multi-protocol device acquisition (PLC / meters / OPC UA servers) → normalize → deliver to platforms or message systems
- Weak networks and downstream jitter → controlled retry/backoff + backpressure boundaries + clear failure semantics
- Extensibility without forking the core → add new protocols/platforms via drivers/plugins

---

## 🚀 Quick Start

> Full guide: [Install / Quick Start](https://ng-gateway.com/install/)

```bash
: "${GATEWAY_IMAGE_REF:?Select a published shiyuecamus/ng-gateway image by its verified sha256 digest}"
docker run -d --name ng-gateway \
  --privileged=true \
  --restart unless-stopped \
  --stop-timeout 301 \
  -p 8978:5678 \
  -p 8979:5679 \
  -v gateway-data:/app/data \
  -v gateway-drivers:/app/drivers/custom \
  -v gateway-plugins:/app/plugins/custom \
  "$GATEWAY_IMAGE_REF"
```

- **Web UI**: `http://localhost:8978/`
- **API**: `http://localhost:8978/api`
- **Initial administrator credentials**: first boot generates one-time credentials in the protected identity directory; use the `bootstrap-admin.json` location reported by startup

## 🛠️ Run from source

[Verification commands](ng-gateway-xtask/verification/README.md) · [Engineering rules](docs/architecture/engineering.md) · [Release qualification](docs/release/qualification.md)

> See [Local Development](https://ng-gateway.com/dev/local-dev) for `cargo xtask`, UI dev server, and proxy setup.

From repo root:

IEC 61850 source ingestion and its tests require an XSD backend that passes the original-schema capability probes. Use the pinned Rust toolchain, CMake and a target C compiler. This example builds for Apple Silicon. On Linux, select the matching GNU target.

```bash
cargo xtask package xsd --target aarch64-apple-darwin --output target/xsd-validator/aarch64-apple-darwin
export NG__GENERAL__ENGINEERING__VALIDATOR_PATH="$PWD/target/xsd-validator/aarch64-apple-darwin/xmllint"
```

This is the existing environment override for `[general.engineering].validator_path` and must be absolute. The host and tests execute real positive/negative schema probes; an old system backend cannot substitute for a qualified one. See [Linux packaging](deploy/linux/README.md) for verified offline source archives and explicit cross toolchains.

```bash
# Build backend + drivers/plugins (skip UI build for faster iteration)
cargo xtask build --profile debug --without-ui

# Initialize an empty installation once using the selected runtime directory.
cohort="$(cargo xtask cohort-dir --profile debug)"
"$cohort/ng-gateway-bin" --init-empty --config ./gateway.toml

# Start or restart the installed Gateway.
"$cohort/ng-gateway-bin" --config ./gateway.toml
```

Start Web UI (recommended: dev server with HMR):

```bash
cd ng-gateway-ui
pnpm install
pnpm dev:antd
```

## API JSON ingress

API JSON contracts are fixed when the server is created. `[web].management_json_bytes` defaults to `32768` (valid `1024..=1048576`), and `json_body_timeout_ms` defaults to `15000` (valid `1..=300000`). Their environment overrides are `NG__WEB__MANAGEMENT_JSON_BYTES` and `NG__WEB__JSON_BODY_TIMEOUT_MS`. Authentication and body decoding share the original API arrival time. A late parse cannot invoke its handler.

Physical control resources use `general.control.max_request_bytes`; only northward app configuration create/update uses `general.northward.app_configuration.max_request_bytes`. Identity and IEC engineering retain their own resource limits and count owners. Size rejection is `413`, unsupported JSON content type is `415`, malformed JSON is `400`, and the original JSON read deadline is `408`. Native input text is omitted from error diagnostics. These limits do not by themselves certify decoder allocation peaks or aggregate retained-memory admission.

## Process activation and retirement

The process retains one supervisor before activating background work. `[general].startup_timeout_ms` defaults to `120000` (valid `1..=900000`); `shutdown_timeout_ms` defaults to `60000` (valid `1..=300000`). The environment overrides are `NG__GENERAL__STARTUP_TIMEOUT_MS` and `NG__GENERAL__SHUTDOWN_TIMEOUT_MS`. Initialization and rollback keep the original monotonic deadlines; cancellation never starts a replacement attempt. HTTP ingress becomes available only after the complete process is ready.

Shutdown preserves original failures independently of database-user retirement. The database closes only after its actual HTTP/stream and Gateway users have retired and before the first stop deadline expires. Unconfirmed retirement remains a failed process exit.

## 🧩 Driver / Plugin Customization

- **Southward driver development**: [Southward Driver Dev](https://ng-gateway.com/dev/driver-dev)
- **Northward plugin development**: [Northward Plugin Dev](https://ng-gateway.com/dev/plugin-dev)

## 🧪 Benchmarks

This repo provides `ng-gateway-bench` for benchmarking and regression checks (compare under fixed hardware/config).

## 🗺️ Roadmap & Contributing

- Roadmap: [ng-gateway.com Roadmap](https://ng-gateway.com/guide/introduction/roadmap)
- Issues / discussions: please include logs, metrics, and repro steps

## 🤝 Contributing

- **Bug reports**: include (1) version (2) minimal repro (3) logs/metrics (4) expected vs actual
- **New protocol / platform support**: prefer adding a driver/plugin to keep the core stable

## TLS material admission

TLS certificate, CRL and private-key files use complete role/count admission. Private-key files must contain exactly one unencrypted PKCS#1, PKCS#8 or SEC1 key. Mixed roles, unknown blocks and surrounding non-whitespace content are rejected. Configure Web material bounds independently of HTTP body limits:

```toml
[web.tls]
mode = "managed"
port = 5679
store = "./pki/web"
dns_names = ["localhost", "ng.local"]
ip_addresses = ["127.0.0.1"]

[web.tls.pem_limits]
max_encoded_bytes = 262144
max_der_block_bytes = 65536
max_der_total_bytes = 262144
max_certificates = 16
```

The encoded-file limit is 1 KiB–1 MiB; the DER block limit is at least 64 bytes and no larger than the encoded limit. The aggregate DER limit must be between the block and encoded limits; certificate count is 1–64. Environment overrides use `NG__WEB__TLS__PEM_LIMITS__MAX_ENCODED_BYTES`, `NG__WEB__TLS__PEM_LIMITS__MAX_DER_BLOCK_BYTES`, `NG__WEB__TLS__PEM_LIMITS__MAX_DER_TOTAL_BYTES` and `NG__WEB__TLS__PEM_LIMITS__MAX_CERTIFICATES`. The private-key count remains one.

A busy identity lock, partial identity pair or unreadable/empty original fails TLS preparation and preserves existing material. Restore the original complete identity before retrying; startup does not replace its CA as a recovery shortcut.

TLS configuration uses `web.tls.mode = "disabled" | "provided" | "managed"`. `provided` requires `certificate` and `private_key` original paths and never writes them. `managed` uses a new private store; it never imports old CA/leaf pairs. To preserve an existing legacy identity, explicitly choose `provided` with the original pair before enabling a managed store through a separately governed trust change. Old `web.ssl` and `general.ca_cert_path` / `general.ca_key_path` fields are rejected. HTTP `web.port` remains an independent listener; TLS identity selection does not disable it.
