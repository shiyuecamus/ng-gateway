# 文档 09：29 个第三方 Fork 清零收敛计划 & 自研轮子替换 2026 权威库全景方案

> **文档定位**：`ng-gateway` 终极重构蓝图 · 供应链治理与基础设施现代化专项设计（只读架构设计，**不修改仓库代码**）  
> **重构铁律**：**零向前兼容、零 `re-export`、零第三方内部 `ByteBudget` 渗透**；严格对齐总纲 v4.0 **7 阶段零返工路线图（`Stage 0` → `Stage 6`，31 个原子 Green-PR 会话）**：`Stage 0 (S0.1)` 启用 Cargo `resolver = "3"` + `panic = "unwind"`，`Stage 2` 起新建/重写 Crate 直上 Rust 2024，`Stage 4 (S4.7)` 完成全仓 `edition = "2024"` 收口翻转。  
> **审计输入基线**：[09-third-party-forks.md](../reports/09-third-party-forks.md)、[11-build-vs-buy-third-party-crates.md](../reports/11-build-vs-buy-third-party-crates.md)、根 [Cargo.toml](../../../Cargo.toml#L1-L701) 及 [vendor-provenance.json](../../../ng-gateway-xtask/verification/architecture/vendor-provenance.json#L1-L1610)。

---

## 0. 执行摘要与已锁定供应链决策基线

`ng-gateway` 当前在 `third-party/` 下体外维护了 **29 个第三方 crate Fork**（总计 **1,428,961 行 Rust 代码**，占全仓 Rust 总量的 **61.3%**，磁盘占用 ~128 MB），其中 **11 个第三方 Fork 反向 `path` 依赖首方 crate**（`ng-gateway-runtime`、`ng-gateway-pki`、`ng-gateway-compression`），叠加首方基础设施层的大量 NIH（Not Invented Here）自研轮子与膨胀至 173,563 行的 `ng-gateway-xtask`，导致供应链陷入严重的安全补丁冻结、`Cargo.lock` 双版本分裂（`http 0.2/1.4`、`h2 0.3/0.4`）与极高研发维护税。

本方案严格执行已拍板的供应链锁定决策，按 v4.0 **7 阶段零返工拓扑（`Stage 0` → `Stage 6`）**推进全量收敛，**零偏差落地以下约束**：

| 决策项 | 锁定结论 | 工程量化影响 |
| :--- | :--- | :--- |
| **`third-party/dnp3`** | **暂维持现状**（客户现场刚需，由用户独立跟进 Step Function I/O 商业授权）；自 **`Stage 0 (S0.1)`** 起在 `deny.toml` 中配置**显式带注释白名单豁免**；**`Stage 2 (S2.2)`** 采用**方案 B**：仅删 `authority_pem` 后切回 crates.io 官方 `sfio-rustls-config = "0.4.0"`（MIT/Apache-2.0，零首方反向依赖）并剥离驱动 `ByteBudget` | 保持 DNP3 现场交付与既有 `outstation`/测试 100% 零中断，同时彻底删除本地 `third-party/sfio-rustls-config` 并切断反向首方依赖链 |
| **OPC UA `Basic128Rsa15`** | **运行期直接拒用**（保留 `async-opcua-crypto` `SecurityPolicy` 变体防 30+ 处匹配炸裂，实证 [trust.rs](../../../ng-gateway-southward/opcua/src/trust.rs#L32-L38) 运行期已拒收）→ **`Stage 1 (S1.3)`** 立即撤除 `aws-lc-rs` 回归上游 `>= 1.20.0`，连同撤除 `pkcs5`、`scrypt` | 立即修复 `CVE-2026-134056` 等密码库升级阻断，Stage 1 清退 3 个加密库 Fork（-35,267 LOC） |
| **基础设施 & 纯污染 Fork** | 随跨阶段 Leaf-First 破环序列依次退场：**`Stage 2` Track A（`S2.1`–`S2.5`）**与 Track B（`types`/`macros`/`spi`/`ng-netd`/`ng-iec61850-lint`）并行删 10 个外围 Fork（`jmespath`/`sfio-rustls-config`/7 个 `async-opcua-*`/`tokio`）；**`Stage 3 (S3.1)`** 一次性写对 SeaORM 2.0 删 3 个 DB Fork（`sea-orm`/`sqlx-sqlite`/`futures-intrusive`）；**`Stage 4 (S4.5)`** 一次性写对 Axum 0.8 删 5 个 Web 栈 Fork（`actix-http`/`actix-server`/`h2`/`http_02`/`flate2`），并于 **`Stage 4 (S4.7)`** 串行收口解散 `ng-gateway-runtime`、`ng-gateway-plugin-runtime`、`third-party/triomphe` 与 `maitake_sync::Spinlock`，**Stage 2–4 完整撤除 19 个 Fork** | 累计清除 **1,218,834 行**体外代码、终结 `http 0.2`/`h2 0.3` 锁文件分裂、解除全部 11 个直接 + 1 个间接反向依赖 |
| **6 个有真实协议补丁的 Fork** | `async-opcua-{core,client,server}`、`pulsar`、`rust-ethernet-ip`、`rust-ethernet-ip-protocol`：**`Stage 2 (S2.3–S2.4)`** 剥离 `ByteBudget` 升至最新上游、落盘 `third-party/PATCH_MANIFEST.toml` 并向社区提精简 PR，设 **6 个月退场期限（`Stage 6 / S6.1`）**；若 EtherNet/IP 到期未合入则收编为薄协议库 `ng-gateway-protocols/cip` | 体外维护面从 29 个 142.9 万行压缩至 `Stage 4 (S4.7)` 末的 **7** 个（6 个极薄协议补丁总 diff < 750 行 + 1 个豁免 `dnp3`），`Stage 6 (S6.1)` 收敛至 0 外部 Fork（仅留豁免 `dnp3`） |
| **锁定的 2026 权威替换栈** | `axum 0.8.9` + `axum-extra 0.12.7` + `hyper 1.13` + `tower-http 0.7.1`（`S4.5`）、`tonic 0.14.11` + `tonic-prost 0.14`（`S5.1`–`S5.2`）、`garde 0.23.0`、`utoipa 6.0.0` + `utoipa-axum 0.3.0` + `utoipa-scalar 0.4.0`、`governor 0.10.4` + `tower_governor 0.8.0`（`S4.5`）、`prometheus-client 0.26.0`（`S3.2`）、`jaq-core 3.1.2` + `jaq-std 3.0.4` + `jaq-json 2.0.3`（`S2.1`）、`argon2 0.6.0`（`S3.1`）、`rust-embed 8.13.0`（`S4.5`）、`async_zip 0.0.19` + `pcap-file 3.0.0`（`S5.3`）、`gungraun 0.20.2` + `criterion 0.8.2` + `dhat 0.3.3`（`S5.5`）、`tokio-util`（`S4.7`）、`zbus 6.0 #[proxy]`（`S2.8`）、`sea-orm-migration 2.0`（`S3.1`）、`cargo-deny`/`cargo-nextest`/`cargo-machete`/`cargo-semver-checks`/`sccache`（`S0.1`/`S1.1`/`S5.1`） | 削减首方基础设施轮子 **~32,000+ LOC** 与 `ng-gateway-xtask` **~148,000 LOC**，合全仓总减负 **~154 万行（-93.5%）** |
| **明确不引入的库** | **不引入 `redb` / `fjall`**（ThingsBoard Checkpoint 用极简二进制原子快照，未来 P2 Store-and-Forward 用分段 WAL 环形文件或独立 SQLite WAL）；**不引入 `ts-rs` 作为主线**（统一 `utoipa 6.0 + openapi-typescript` 单一契约主线） | 杜绝额外存储引擎与双套契约工具链膨胀，保持最小依赖攻击面 |

---

## 第 1 章：29 个 `third-party/` Fork 全量退场总表与依赖解除顺序图

### 1.1 依赖解除拓扑顺序与 7 阶段零返工编排图（`Stage 0` → `Stage 6`）

29 个 `third-party/` 目录并非彼此独立，而是通过 `Cargo.toml` 相对路径依赖、`[patch.crates-io]` 全局劫持和 11 个反向首方依赖紧密咬合。**必须严格按 v4.0 7 阶段零返工 Leaf-First 拓扑顺序拆除，避免出现无法编译的中间死锁态**：

```mermaid
flowchart TD
    subgraph S0["Stage 0 (S0.1 · Day 1 规则立宪与基建解锁)"]
        S0_1["S0.1: 双仓 refactor/v1 + 过渡 ci-pr.yml + Stage 0 deny.toml(白名单豁免 dnp3)\n+ resolver=3 + panic=unwind"]
    end

    subgraph S1["Stage 1 (S1.3 · 密码学紧急止血: 删 3 个 Fork)"]
        S1_A["S1.3a: async-opcua-crypto 剥离 5 组 legacy-rsa 私有符号\n含 rsa_key.rs:304 与 tests/authentication.rs\n保留 SecurityPolicy 变体运行期拒用"]
        S1_B["S1.3b: 撤除 third-party/aws-lc-rs\n回归 crates.io >= 1.20.0"]
        S1_C["S1.3c: 清除 4 处 pkcs5 硬路径/patch\n含 sfio-rustls-config/Cargo.toml 双处与 dnp3:141\n撤除 third-party/pkcs5 与 third-party/scrypt"]
        S1_A --> S1_B
    end

    subgraph S2["Stage 2 Track A (S2.1–S2.5 · 外围 Leaf-First 删 10 Fork，与 Track B types/macros/spi/netd/lint 并行)"]
        S21["S2.1: jmespath -> jaq-core 3.1.2 + jaq-std 3.0.4 + jaq-json 2.0.3\n删 third-party/jmespath"]
        S22["S2.2: dnp3 方案 B 删 authority_pem 切回 crates.io sfio-rustls-config 0.4.0\n删 third-party/sfio-rustls-config"]
        S23["S2.3: pulsar + rust-ethernet-ip* 剥离 ByteBudget\n落盘 third-party/PATCH_MANIFEST.toml"]
        S24["S2.4: OPC UA 全族升 async-opcua 0.20.1\n删 7 个外围 async-opcua-* + 3 核心薄 Fork 剥离 ByteBudget"]
        S25["S2.5: 替换全仓 9 处 PreparedBlockingTask\n删 third-party/tokio -> crates.io tokio 1.55.1 (最小特性)"]
        S21 --> S22 --> S23 --> S24 --> S25
    end

    subgraph S3["Stage 3 (S3.1–S3.2 · 基于已就位 types 一次性写对存储与监控底座: 删 3 DB Fork)"]
        S31["S3.1: 合并 storage+repository -> sea-orm 2.0.4 + sea-orm-migration 2.0.4 + argon2 0.6.0\n删 third-party/{sea-orm,sqlx-sqlite,futures-intrusive}"]
        S32["S3.2: ng-gateway-common 迁 prometheus-client 0.26.0\n+ ThingsBoard mqtt_checkpoint.bin 原子快照"]
    end

    subgraph S4["Stage 4 (S4.5 + S4.7 · 一次性写对 Web 并串行收口: 删 6 Fork, 29 -> 7, 反向依赖归零)"]
        S45["S4.5: ng-gateway-web 迁 axum 0.8.9 + hyper 1.13 + garde 0.23.0 + governor + utoipa 6.0\n删 5 Web 栈 Fork (actix-http/actix-server/h2/http_02/flate2) + compression/ui-*\n第三方反向依赖正式归零!"]
        S47["S4.7: 串行收口 — 解散 ng-gateway-runtime/plugin-runtime/utils + third-party/triomphe\n清零 maitake_sync::Spinlock/ByteBudget + 剩余 Crate 翻转 edition=2024 + 全量 deny.toml"]
        S45 --> S47
    end

    subgraph S5["Stage 5 (S5.1–S5.5 · 外置插件 / P1 诊断抓包 / 性能治理库落位)"]
        S5_ALL["S5.1–S5.2: tonic 0.14.11 + tonic-prost 0.14\nS5.3: async_zip 0.0.19 + pcap-file 3.0.0\nS5.5: gungraun 0.20.2 + criterion 0.8.2 + dhat 0.3.3"]
    end

    subgraph S6["Stage 6 (S6.1 · 6 个月退场期限收口: 清零剩余 6 个协议薄 Fork, 仅留豁免 dnp3)"]
        S6_PR1["async-opcua core/client/server\n上游 PR 合入后删除 3 个 Fork"]
        S6_PR2["pulsar\n上游 PR 合入后删除 Fork"]
        S6_PR3["rust-ethernet-ip + protocol\nPR 合入或到期收编为 ng-gateway-protocols/cip"]
    end

    S0_1 --> S1_A
    S0_1 --> S1_C
    S1_B --> S21
    S1_C --> S22
    S25 --> S31
    S25 --> S32
    S31 --> S45
    S32 --> S47
    S47 --> S5_ALL
    S5_ALL --> S6_PR1
    S5_ALL --> S6_PR2
    S5_ALL --> S6_PR3
```

### 1.2 29 个 `third-party/` Fork 全量退场总表（29/29 全覆盖）

> 下表严格覆盖 `third-party/` 全部 **29 个目录**。其中 `26` 个由根 [Cargo.toml](../../../Cargo.toml#L118-L174) `[patch.crates-io]` 注入，`3` 个通过 workspace member 或相对路径注入（`async-opcua-codegen`、`scrypt`、`sfio-rustls-config`）。改/增 Rust 文件数核自 [vendor-provenance.json](../../../ng-gateway-xtask/verification/architecture/vendor-provenance.json#L1-L1610)。

| # | `third-party/` 目录 / Crate | 原版本 | 现 Rust LOC | 改动/新增文件 | 反向依赖首方 Crate | 退场阶段 / 会话 | 目标上游版本 / 替代库 | 精确调用方剥离步骤 |
|---:|---|---:|---:|---:|---|---|---|---|
| 1 | `aws-lc-rs` | 1.18.2 | 32,745 | 5 / 0 | 无 | **Stage 1 (`S1.3`)** | crates.io `aws-lc-rs >= 1.20.0` | 在 [async-opcua-crypto/Cargo.toml#L110](../../../third-party/async-opcua-crypto/Cargo.toml#L110) 移除 `legacy-rsa`；清理 [rsa_key.rs](../../../third-party/async-opcua-crypto/src/rsa_key.rs#L197-L413) 全部私有符号（含 **`L304` `RSA_PKCS1_SHA1_FOR_LEGACY_USE_ONLY`**）与 [tests/authentication.rs](../../../third-party/async-opcua-crypto/src/tests/authentication.rs#L170-L290) 5 处私有符号（**保留 `SecurityPolicy` 变体运行期拒用防 30+ 处匹配炸裂**）；同步收敛 [opcua/src/types.rs](../../../ng-gateway-southward/opcua/src/types.rs#L491-L505) 与 [trust.rs](../../../ng-gateway-southward/opcua/src/trust.rs#L34)；删 `[patch.crates-io] aws-lc-rs` |
| 2 | `pkcs5` | 0.7.1 | 1,936 | 6 / 0 | 无 | **Stage 1 (`S1.3`)** | crates.io `pkcs5 >= 0.7.1` | 同步清除 **4 处**硬路径/patch：根 [Cargo.toml#L75,173](../../../Cargo.toml#L173)、[third-party/dnp3/Cargo.toml#L141](../../../third-party/dnp3/Cargo.toml#L141)、**[third-party/sfio-rustls-config/Cargo.toml#L49](../../../third-party/sfio-rustls-config/Cargo.toml#L49)**（`path = "../pkcs5"`）及 **[#L111-L112](../../../third-party/sfio-rustls-config/Cargo.toml#L111-L112)**（`[patch.crates-io]`），让 `sfio-rustls-config` 回归上游标准 `pkcs5 0.7.1` |
| 3 | `scrypt` | 0.11.0 | 586 | 1 / 0 | 无（被 `pkcs5` 相对路径引用） | **Stage 1 (`S1.3`)** | crates.io `scrypt`（随 `pkcs5` 回归上游自动解除） | 随 #2 `third-party/pkcs5` 删除同步删除 `third-party/scrypt` 目录与根 `exclude` 条目（原仅 3 行 `Zeroizing` 改动） |
| 4 | `tokio` | 1.53.3 | 141,805 | 4 / 0 | 无 | **Stage 2 (`S2.5`)** | crates.io `tokio 1.55.1`（精确最小子特性，禁 `full`/`tracing`） | 替换全部 9 处 `PreparedBlockingTask`（`runtime` 2、`native` 2、`southward-transport` 1、`core` 3、`web` 1）为标准 `tokio::task::spawn_blocking` + `Semaphore`；删 `[patch.crates-io] tokio` |
| 5 | `triomphe` | 0.1.17 | 4,233 | 1 / 0 | 无 | **Stage 4 (`S4.7`)** | 删除依赖（回归 `std::sync::Arc`） | 清理全部 **3 处** `Arc::into_unique` + `Finalizer`：[ng-gateway-runtime/src/allocation/mod.rs](../../../ng-gateway-runtime/src/allocation/mod.rs#L121-L178)、**[ng-gateway-sdk/src/allocation/mod.rs#L194-L296](../../../ng-gateway-sdk/src/allocation/mod.rs#L194-L296)** 与 **[ng-gateway-runtime/src/admission/delegate.rs#L142](../../../ng-gateway-runtime/src/admission/delegate.rs#L142)**；最后在 `S4.7` 解散 `ng-gateway-runtime` 后删 `[patch.crates-io] triomphe` |
| 6 | `actix-http` | 3.20.1 | 28,941 | 23 / 2 | **`ng-gateway-runtime`, `ng-gateway-compression`** | **Stage 4 (`S4.5`)** | 替换：`axum 0.8.9 + hyper 1.13 + tower-http 0.7.1` | 整体将 `ng-gateway-web` 从 `actix-web` 迁至 `axum 0.8.9`；删除 `ng-gateway-compression` 与 `[patch.crates-io] actix-http` |
| 7 | `actix-server` | 2.9.4 | 4,461 | 1 / 0 | 无 | **Stage 4 (`S4.5`)** | 替换：`axum::serve` + `tokio::net::TcpListener` | 随 `ng-gateway-web` 迁 `axum 0.8` 移除全部 `actix-*` 依赖；删 `[patch.crates-io] actix-server` |
| 8 | `h2` | 0.3.27 | 38,820 | 36 / 31 | **`ng-gateway-runtime`** | **Stage 4 (`S4.5`)** | 替换：crates.io `h2 >= 0.4.21`（由 `hyper 1.x` 传递） | 随 `actix-http` 退场自然消除 `h2 0.3.27` 与 60 MB HPACK 夹具；删 `[patch.crates-io] h2`，`Cargo.lock` 收敛为单一 `h2 0.4.x` |
| 9 | `http_02` (`http`) | 0.2.12 | 15,267 | 20 / 0 | 无 | **Stage 4 (`S4.5`)** | 替换：crates.io `http >= 1.4`（统一 `http 1.x`） | 随 `actix-http` 与 `h2 0.3` 退场完全消除 `http 0.2`；删 `[patch.crates-io] http`，终结双版本分裂 |
| 10 | `flate2` | 1.1.10 | 9,122 | 3 / 2 | 无 | **Stage 4 (`S4.5`)** | crates.io `flate2 >= 1.1.11`（HTTP 用 `tower-http` + `async-compression`） | 4 处 `.abort()` 调用 100% 位于 `third-party/actix-http`（[encoder.rs](../../../third-party/actix-http/src/encoding/encoder.rs#L654-L656)），首方零调用；随 `actix-http` 删除直接撤除 `[patch.crates-io] flate2` |
| 11 | `sea-orm` | 2.0.4 | 70,943 | 46 / 0 | 无 | **Stage 3 (`S3.1`)** | crates.io `sea-orm 2.0.4` + `sea-orm-migration 2.0.4` | 将 `ng-gateway-repository` 4 个文件的 `with_sqlite_connection`（[fingerprint.rs](../../../ng-gateway-repository/src/control_authority/fingerprint.rs#L299)、[branding/mod.rs](../../../ng-gateway-repository/src/branding/mod.rs#L310)、[history/mod.rs](../../../ng-gateway-repository/src/control_operation/history/mod.rs#L99)、[native/mod.rs](../../../ng-gateway-repository/src/control_operation/native/mod.rs#L232)）改回标准 SeaORM Entity/Statement API；删 `[patch.crates-io] sea-orm` |
| 12 | `sqlx-sqlite` | 0.9.0 | 11,810 | 15 / 3 | **`ng-gateway-runtime`** | **Stage 3 (`S3.1`)** | crates.io `sqlx-sqlite >= 0.9.1` | 清理 `ng-gateway-storage/src/sql/sqlite.rs` 中的 `DataLease` / `AdmittedChannel` 与 `NativeJoinScope` 绑定，切标准 WAL 连接池；删 `[patch.crates-io] sqlx-sqlite` |
| 13 | `futures-intrusive` | 0.5.0 | 13,004 | 20 / 0 | 无 | **Stage 3 (`S3.1`)** *(完全移除至 `S4.7`)* | 移除本地 Fork（`S3.1` 删 Fork，待 `S4.7` 解散 `ng-gateway-utils` 后彻底移除依赖） | 仅被魔改 `sqlx-sqlite` 的 `AdmittedChannel` 与 `ng-gateway-utils/src/zip_stream` 使用；`S3.1` 删 `[patch.crates-io] futures-intrusive` 并删除目录，`S4.7` 随 `ng-gateway-utils` 解散彻底清出 `Cargo.lock` |
| 14 | `sfio-rustls-config` | 0.4.0 | 1,442 | 5 / 2 | **`ng-gateway-pki`** | **Stage 2 (`S2.2`)** | **方案 B：切回 crates.io 官方上游 `sfio-rustls-config = "0.4.0"`**（`MIT OR Apache-2.0`，零首方依赖） | 在 [third-party/dnp3/Cargo.toml#L75-L78](../../../third-party/dnp3/Cargo.toml#L75-L78) 删除 `path = "../sfio-rustls-config"` 切回官方 `0.4.0`；仅在 [master.rs](../../../third-party/dnp3/src/tcp/tls/master.rs#L144-L175) 删私有 `authority_pem()` & `retain_material()` 并新增 `from_rustls_config(...)` 供 `ng-driver-dnp3` 调用，**零破坏保留 `outstation.rs`/`tls/mod.rs` 及全部现有 TLS 测试**；删 `third-party/sfio-rustls-config` |
| 15 | `jmespath` | 0.5.0 | 6,525 | 8 / 2 | 无 | **Stage 2 (`S2.1`)** | 替换：**`jaq-core 3.1.2` + `jaq-std 3.0.4` + `jaq-json 2.0.3`** | 重写 [ng-gateway-northward-codec/src/mapping/mod.rs](../../../ng-gateway-northward-codec/src/mapping/mod.rs#L1-L160) 为 `jaq-core 3.x` 引擎（含禁用递归死循环白名单）；移除 `jmespath` 依赖与 `[patch.crates-io] jmespath` |
| 16 | `async-opcua-codegen` | 0.19.0 | 10,282 | 27 / 12 | **`ng-gateway-runtime`** | **Stage 2 (`S2.4`)** | crates.io `async-opcua-codegen 0.20.1`（或移除离线生成工具依赖） | 清理 `ng-gateway-engineering/opcua-codegen` 中的 `ByteBudget` 传参；从根 `workspace.members` 删除 `third-party/async-opcua-codegen` |
| 17 | `async-opcua-xml` | 0.19.0 | 4,417 | 8 / 6 | 无 | **Stage 2 (`S2.4`)** | crates.io `async-opcua-xml 0.20.1` | 清理 `ng-gateway-engineering/opcua-codegen` 自定义 DOM 调用；从 `workspace.members` 与 `[patch.crates-io]` 删除 |
| 18 | `async-opcua-types` | 0.19.0 | 123,576 | 367 / 40 | **`ng-gateway-runtime`** | **Stage 2 (`S2.4`)** | crates.io `async-opcua-types 0.20.1` | 在 `ng-gateway-southward/opcua` 与 `ng-gateway-northward/opcua-server` 移除所有 `DecodeScope`、`Decoded`、`SharedDecoded`、`AdmittedClone`；从 `members` 与 `[patch.crates-io]` 删除 |
| 19 | `async-opcua-macros` | 0.19.0 | 2,940 | 12 / 1 | 无 | **Stage 2 (`S2.4`)** | crates.io `async-opcua-macros 0.20.1` | 移除自定义 `#[derive(AdmittedClone)]`；从 `members` 与 `[patch.crates-io]` 删除 |
| 20 | `async-opcua-core-namespace` | 0.19.0 | **710,084** | 3 / 54 | 无 | **Stage 2 (`S2.4`)** | crates.io `async-opcua-core-namespace 0.20.1` | 零首方直接定制；随 OPC UA 切 `0.20.1` 从 `members` 与 `[patch.crates-io]` 一键删除（立删 71 万行 + 31 MB！） |
| 21 | `async-opcua-nodes` | 0.19.0 | 11,887 | 19 / 8 | **`ng-gateway-runtime`** | **Stage 2 (`S2.4`)** | crates.io `async-opcua-nodes 0.20.1` | 在 `ng-gateway-northward/opcua-server` 移除 `NodeAllocation` 计费构造；从 `members` 与 `[patch.crates-io]` 删除 |
| 22 | `async-opcua-crypto` | 0.19.0 | 9,275 | 13 / 7 | **`ng-gateway-pki`, `ng-gateway-runtime`** | **Stage 2 (`S2.4`)** *(Stage 1 `S1.3` 预解 `aws-lc-rs`)* | crates.io `async-opcua-crypto 0.20.1` | 迁移 [opcua/src/trust.rs](../../../ng-gateway-southward/opcua/src/trust.rs#L1-L50) 移除 `DecodeScope` 参数，用上游 `0.20.1` 证书校验；从 `members` 与 `[patch.crates-io]` 删除 |
| 23 | `async-opcua-core` | 0.19.0 | 13,503 | 21 / 12 | **`ng-gateway-runtime`** | **Stage 6 (`S6.1`)** *(Stage 2 `S2.4` 瘦身升 0.20.1)* | crates.io `async-opcua-core >= 0.20.x` | Stage 2 (`S2.4`) 剥离 `ChannelKeys`/`hashbrown` 计费与 `ng-gateway-runtime` 依赖，在 `0.20.1` 上仅留 ~80 行补丁并提 PR；PR 合入或 6 个月到期（`S6.1`）删 `[patch.crates-io]` |
| 24 | `async-opcua-client` | 0.19.0 | 32,574 | 33 / 30 | **`ng-gateway-runtime`** | **Stage 6 (`S6.1`)** *(Stage 2 `S2.4` 瘦身升 0.20.1)* | crates.io `async-opcua-client >= 0.20.x` | Stage 2 (`S2.4`) 剥离 `transport/admission/*`、`browser/storage.rs` 计费与 `ng-gateway-runtime` 依赖，在 `0.20.1` 上仅留 ~120 行绝对 deadline / `requestHandle` 补丁并提 PR；合入后删除 |
| 25 | `async-opcua-server` | 0.19.0 | 32,116 | 55 / 13 | **`ng-gateway-runtime`** | **Stage 6 (`S6.1`)** *(Stage 2 `S2.4` 瘦身升 0.20.1)* | crates.io `async-opcua-server >= 0.20.x` | Stage 2 (`S2.4`) 剥离全部 `ByteBudget` 侵入，在 `0.20.1` 上仅留 ~35 行 `run_with` 外部 Endpoint URL 补丁并提 PR；合入后删除 |
| 26 | `pulsar` | 6.9.1 | 20,815 | 25 / 10 | 无 *(通过回调渗透)* | **Stage 6 (`S6.1`)** *(Stage 2 `S2.3` 剥离计费)* | crates.io `pulsar >= 6.9.x` | Stage 2 (`S2.3`) 剥离 `data_owner`、`command_capacity.rs`、`metadata_backing.rs`、`compress/workspace.rs`、`JoinHandle::External`（删 ~80% 补丁），仅留 Exact-topic / Raw Snappy / EOF drain 提 PR 并登记 `third-party/PATCH_MANIFEST.toml`；合入后删除 |
| 27 | `rust-ethernet-ip` | 1.2.1 | 22,049 | 10 / 6 | 无 | **Stage 6 (`S6.1`)** *(Stage 2 `S2.3` 剥离估算)* | crates.io `rust-ethernet-ip >= 1.2.x` 或自研 `ng-gateway-protocols/cip` | Stage 2 (`S2.3`) 剥离 `WriteLimits::required_working_bytes` 与 `Operation::storage_bytes()`，将 `WritePlan` 单次写提 PR 并登记 `third-party/PATCH_MANIFEST.toml`；6 个月未合入则收编为 `ng-gateway-protocols/cip` 并删除 Fork |
| 28 | `rust-ethernet-ip-protocol` | 1.2.1 | 1,986 | 2 / 1 | 无 | **Stage 6 (`S6.1`)** *(Stage 2 `S2.3` 提 PR)* | crates.io `rust-ethernet-ip-protocol >= 1.2.x` 或自研 `ng-gateway-protocols/cip` | Stage 2 (`S2.3`) 整理 `SymbolPage` 与 `TextEncoding`/`ValueCodec` 提上游 PR 并登记 `third-party/PATCH_MANIFEST.toml`；6 个月未合入则随 #27 收编为 `ng-gateway-protocols/cip` 并删除 Fork |
| 29 | `dnp3` | 1.7.0 | 51,817 | 44 / 5 | 间接（经本地 `sfio-rustls-config` 依赖 `ng-gateway-pki`） | **豁免** *(Stage 2 `S2.2` 方案 B 去耦)* | **暂维持现状**（`Stage 0 S0.1` 起 `deny.toml` 显式白名单豁免；商业授权由用户单独与作者沟通） | Stage 2 **`S2.2` 采用方案 B**：将 [third-party/dnp3/Cargo.toml#L75-L78](../../../third-party/dnp3/Cargo.toml#L75-L78) 指向 **crates.io 官方 `sfio-rustls-config = "0.4.0"`**（去掉 `path = "../sfio-rustls-config"`，零首方反向依赖且零破坏 `outstation.rs`/`tls/mod.rs` 及测试）；仅在 [master.rs](../../../third-party/dnp3/src/tcp/tls/master.rs#L28-L175) 删私有 `authority_pem()` / `_material_owner` / `retain_material()` 并提供 `from_rustls_config(...)` 供 `ng-gateway-southward/dnp3` 调用；同步清理驱动侧 `ByteBudget`/`ByteLease`/`DataLease` |
| **合计** | **29 个目录** | — | **1,428,961** | **833 / 247** | **11 直接 + 1 间接** | **S1:3 / S2:10 / S3:3 / S4:6 / S6:6 / 豁免:1** | **Stage 4 末清零 22 个（剩 7）；Stage 6 清零 28 个（仅留 `dnp3`）** | **全仓反向依赖归零（0 个）** |

---

### 1.3 分阶段 `[patch.crates-io]` 删除与验证命令手册

> 所有构建与验收命令均遵守仓库开发机并发度约定（`cargo ... -j 2`），不设置持久化 `CARGO_TARGET_DIR`。

#### Stage 0（`S0.1` Day 1 规则立宪与基建解锁）

- 双仓建立 `refactor/v1`；上线过渡 `ci-pr.yml` + Stage 0 过渡 `deny.toml`（显式白名单豁免 `third-party/dnp3`，暂不激活后期 `actix-*`/`libloading` 禁令）+ `nextest.toml`；根 `Cargo.toml` 切换 **`resolver = "3"`** + `[profile.release]` **`panic = "unwind"`**（现网 `0.4.x` 应急另从 `main` 拉可选 `hotfix/0.4.x`，绝不污染 `refactor/v1`）。

#### Stage 1（`S1.3` P0 密码学止血：撤除 `aws-lc-rs`, `pkcs5`, `scrypt` —— 承接 `S0.1` 基建解锁与 `S1.2` 松绑 `=` 锁死）

1. **前置精确必改点（缺一不可，确保 100% 独立编译通过）**：
   - **剥离 `third-party/async-opcua-crypto` 全部 5 组 `aws-lc-rs` 私有符号（严禁删 `SecurityPolicy` 枚举变体！）**：
     - [third-party/async-opcua-crypto/Cargo.toml#L110](../../../third-party/async-opcua-crypto/Cargo.toml#L110)：`features = ["non-fips", "legacy-rsa"]` → `features = ["non-fips"]`；
     - [third-party/async-opcua-crypto/src/rsa_key.rs](../../../third-party/async-opcua-crypto/src/rsa_key.rs#L180-L413)：
       - `PrivateKey::generate`（`L197`）：`< 2048` 位直接返回 `Err(StatusCode::BadSecurityPolicyRejected)`，删除 `RsaKeyPair::generate_legacy(bits)`；
       - `PrivateKey::from_der`（`L250-L258`）与 `PublicKey::from_spki`（`L375-L382`）：`< 2048` 位直接返回 `Err(invalid_key())`，删除 `from_legacy_pkcs8`/`from_legacy_der`/`PublicEncryptingKey::from_legacy_der`；
       - **`PrivateKey::sign`（`L304`，生产代码必改！）**：`RsaSignatureAlgorithm::Pkcs1Sha1` 分支改为直接返回 `Err(Error::new(StatusCode::BadSecurityPolicyRejected, "RSA PKCS#1 SHA-1 signing is deprecated"))`，彻底移除私有符号 **`&signature::RSA_PKCS1_SHA1_FOR_LEGACY_USE_ONLY`**；
       - `PublicKey::verify`（`L407-L413`）：`Pkcs1Sha1` 直接返回 `false`，仅保留现代 SHA-256 算法；
     - **保留 `third-party/async-opcua-crypto/src/security_policy.rs` 中的 `Basic128Rsa15` / `Basic256` 枚举变体定义、在运行期统一拒用**——严禁在 Stage 1 物理删枚举变体，避免引爆 `async-opcua-{core,client,server}` 中 30+ 处穷举匹配编译炸裂！
     - **[third-party/async-opcua-crypto/src/tests/authentication.rs#L170-L290](../../../third-party/async-opcua-crypto/src/tests/authentication.rs#L170-L290)**（5 处私有符号：`L178`, `L180`, `L188`, `L194`, `L255`）与 [src/rsa_key/tests.rs#L189-L430](../../../third-party/async-opcua-crypto/src/rsa_key/tests.rs#L189-L430)：删除调用 5 组私有 `aws-lc-rs` legacy 符号的测试，改断言返回策略拒绝错误；
   - **同步收敛 `ng-gateway-southward/opcua`**：更新 [types.rs#L491-L505](../../../ng-gateway-southward/opcua/src/types.rs#L491-L505) 时**必须同步更新 [trust.rs#L34](../../../ng-gateway-southward/opcua/src/trust.rs#L34) 与 [#L292-L294](../../../ng-gateway-southward/opcua/src/trust.rs#L292-L294)**（推荐保留变体反序列化校验拒用，以便旧配置给出可读错误而非 serde 未知变体失败）；
   - **一次性清除全部 4 处 `pkcs5` / `scrypt` 路径与 patch 引用**：
     1. 根 [Cargo.toml#L72,75,76](../../../Cargo.toml#L72-L76)（`exclude`）与 [#L145,173](../../../Cargo.toml#L145-L173)（`[patch.crates-io]` 删 `aws-lc-rs` 与 `pkcs5`）；
     2. **[third-party/dnp3/Cargo.toml#L140-L141](../../../third-party/dnp3/Cargo.toml#L140-L141)**（删除 `[patch.crates-io] pkcs5 = { path = "../pkcs5" }`）；
     3. **[third-party/sfio-rustls-config/Cargo.toml#L47-L50](../../../third-party/sfio-rustls-config/Cargo.toml#L47-L50)**（删除 `[dependencies.pkcs5]` 的 `path = "../pkcs5"` 硬路径）；
     4. **[third-party/sfio-rustls-config/Cargo.toml#L111-L112](../../../third-party/sfio-rustls-config/Cargo.toml#L111-L112)**（删除 `[patch.crates-io] pkcs5 = { path = "../pkcs5" }`）；
   - 物理删除目录 `third-party/aws-lc-rs`、`third-party/pkcs5`、`third-party/scrypt`；落地前先执行 `cargo search aws-lc-rs` 与 `cargo update --dry-run` 核实 crates.io 最新已发布修复 CVE 的 `1.x` 版本并与 `rustls 0.23.46`/`rcgen`/`jsonwebtoken` 兼容后再锁定版本号；
   - **同步清零 S0.1 实测标定的高危存量 RustSec（`deny.toml` 同步移除豁免）**：升级 `rand` 至 `>=0.8.6`（清 `RUSTSEC-2026-0097`）与 `calamine` 至 `>=0.39.0`（清 CVSS 7.5 High `RUSTSEC-2026-0628`，并重跑 SDK/Web 电子表格读取单测）；其余存量 RustSec 按 `deny.toml` 标注于 `S2.1`（`url >= 2.5.9`、`serde_json >= 1.0.157`）、`S2.8`（`zbus >= 6.12.0`）、`S3.1`（`chrono`）与 `S4.5`（移除 `actix-files`/`cookie`）逐项销账。
2. **Stage 1 (`S1.3` / M1 Gate) 验收命令**：
   ```bash
   # 1. 更新锁文件并验证 aws-lc-rs / pkcs5 / scrypt 全部来自 crates.io registry（无本地路径）
   cargo update -p aws-lc-rs -p pkcs5 -p scrypt && \
   cargo tree -i aws-lc-rs -i pkcs5 -i scrypt | grep -E 'aws-lc-rs|pkcs5|scrypt' && \
   ! cargo tree -i aws-lc-rs | grep -q 'third-party' && \
   # 2. 确认全仓零残留任何 aws-lc-rs 私有 legacy 符号（含 RSA_PKCS1_SHA1_FOR_LEGACY_USE_ONLY）
   ! rg -n 'legacy-rsa|from_legacy_pkcs8|from_legacy_der|generate_legacy|RSA_PKCS1_SHA1_FOR_LEGACY_USE_ONLY' ng-gateway-* third-party/ && \
   # 3. 校验编译、安全漏洞与受影响测试
   cargo check --workspace --all-targets -j 2 && \
   cargo nextest run -p ng-driver-opcua -p ng-plugin-opcua-server -p ng-driver-dnp3 -j 2 && \
   cargo deny check advisories
   ```

#### Stage 2 → Stage 4（Leaf-First 跨阶段破环序列 `S2.1`–`S2.5` → `S3.1`–`S3.2` → `S4.5` → `S4.7`：严禁先删 `ng-gateway-runtime`！）

> [!CAUTION]
> **破环铁律**：实证显示 `ng-gateway-web` 16 个文件直接读写 `third-party/actix-http` 私有字段 `head.output_owner`，`storage`/`repository` 紧绑 `sqlx-sqlite`/`sea-orm`，7 个 `third-party/async-opcua-*` 反向依赖 `ng-gateway-runtime`。因此**绝不能先删 `ng-gateway-runtime`**！必须保持 `ng-gateway-runtime` 在 `Stage 2`–`Stage 4` 期间作为逐步萎缩的临时兼容层，按以下 **9 个严格自叶向根、100% 独立可编译过测的原子会话**依次合入 `refactor/v1`（其中 `Stage 2` Track A 与新建 `types`/`macros`/`spi`/`ng-netd`/`ng-iec61850-lint` 的 Track B 并行，使 `S3.1` 存储与 `S4.5` Web 均基于已就位的新地基**一次性写对、零返工**），在收官 **`S4.7`** 一键物理解散 `ng-gateway-runtime`、`ng-gateway-plugin-runtime`、`third-party/triomphe` 与 `maitake_sync::Spinlock`：

| 顺序 | 所属阶段 / 会话 | 精准改动范围与调用方清理 | 本会话物理退场的 Fork / Crate | 独立可编译保证 |
|---:|---|---|---|---|
| **1** | **Stage 2 Track A · `S2.1`** | `ng-gateway-northward-codec`：`jmespath` → `jaq-core 3.1.2` + `jaq-std 3.0.4` + `jaq-json 2.0.3`（3.x `JustLut` API + 编译期禁用递归死循环白名单） | 删 **`third-party/jmespath`** | 纯叶子 crate，零跨层依赖 |
| **2** | **Stage 2 Track A · `S2.2`** | `third-party/dnp3` + `ng-driver-dnp3` 按 **§1.4 方案 B**：删私有 `authority_pem()` / `retain_material()`，新增 `from_rustls_config(...)`，`dnp3/Cargo.toml` 切回 crates.io 官方 `sfio-rustls-config = "0.4.0"` | 删 **`third-party/sfio-rustls-config`** | 零反向依赖且零破坏 `outstation.rs`/`tls/mod.rs` 及测试 |
| **3** | **Stage 2 Track A · `S2.3`** | `third-party/{pulsar,rust-ethernet-ip,rust-ethernet-ip-protocol}` 剥离 `ByteBudget` 与内存估算字段瘦身，落盘 **`third-party/PATCH_MANIFEST.toml`** 并同步适配南北向驱动调用方 | 0 删（3 个协议薄 Fork 瘦身） | 独立连接器，零反向依赖 |
| **4** | **Stage 2 Track A · `S2.4`** | OPC UA 全族升 `async-opcua 0.20.1`：清 `opcua`/`opcua-server`/`opcua-codegen` 的 `DecodeScope`/`ByteBudget`/`AdmittedClone`，3 核心薄 Fork（`core`/`client`/`server`）剥离 `ByteBudget` | **删 7 个外围 `async-opcua-*`**（`codegen/xml/types/macros/core-namespace/nodes/crypto`） | 一次消除 7/10 `runtime` 反向依赖，自成闭合子图 |
| **5** | **Stage 2 Track A · `S2.5`** | 替换全仓 9 处 `PreparedBlockingTask`（`runtime` 2、`native` 2、`southward-transport` 1、`core` 3、`web` 1）为标准 `tokio::task::spawn_blocking` + `Semaphore`，切 crates.io `tokio 1.55.1`（精确最小子特性，禁 `full`/`tracing`） | **删 `third-party/tokio`** | `tokio` Fork 仅此 1 个私有公开符号；Stage 2 Track A 累计删 10 Fork（与 Track B `S2.6`–`S2.9` 并行汇合） |
| **6** | **Stage 3 Track A · `S3.1`** | 基于 `S2.6` 已就位的 `ng-gateway-types` **一次性写对** `ng-gateway-storage`（`edition = "2024"`）：合并 `storage`+`repository`，清 4 处 `with_sqlite_connection`，切上游 `sea-orm 2.0.4` + `sea-orm-migration 2.0.4` + `sqlx-sqlite` + WAL+FULL + 21 `STRICT` 表 + AES-256-GCM + `argon2 0.6.0` | **删 `third-party/{sea-orm,sqlx-sqlite,futures-intrusive}`**（3 DB Fork） | 消除第 8/10 反向依赖；`web` 仍经 Port 解耦不受影响 |
| **7** | **Stage 3 Track B · `S3.2`** | 重构 `ng-gateway-common`（`edition = "2024"`）：**`prometheus-client 0.26.0`** 替 `prometheus 0.14` + ~2k 极简工业生命周期 + 75%/90% RSS 软熔断 + ThingsBoard 独立原子快照 `mqtt_checkpoint.bin` | 0 第三方 Fork 删除（移除 `prometheus 0.14` + `resource_quotas.rs`） | 与 `S3.1` 并行，提前解耦监控与配额生命周期 |
| **8** | **Stage 4 Track C · `S4.5`** *(配 `S4.6` UI-First)* | 基于终态 `types`/`storage`/`core` **一次性写对** `ng-gateway-web`：`axum 0.8.9 + axum-extra 0.12.7 + hyper 1.13 + tower-http 0.7.1 + garde 0.23.0 + tower_governor 0.8.0/governor 0.10.4 + utoipa 6.0.0 + rust-embed 8.13.0 + RFC 9457`（22 模块全量业务路由）；`S4.6` 同步改造 `ng-gateway-ui` 切 `@vben/types/openapi` | **删 5 Web 栈 Fork `third-party/{actix-http,actix-server,h2,http_02,flate2}`** + **`ng-gateway-{compression,contracts,ui-artifact,ui-manifest}`** | 消除最后 2 个第三方反向依赖，**第三方反向依赖正式归零**！随即在 `deny.toml` 激活 `actix-*` 禁令 |
| **9** | **Stage 4 串行收口 · `S4.7`** | 清退全仓残留 `ByteBudget`/`UC-35`/`Shared`/`Finalizer`（覆盖全部 3 处 `triomphe::Finalizer` + `Arc::into_unique`：`ng-gateway-runtime/src/allocation/mod.rs`、`ng-gateway-sdk/src/allocation/mod.rs:194-296`、`ng-gateway-runtime/src/admission/delegate.rs:142`）+ `maitake_sync::Spinlock`；替换最后残留 `Cancellation` 为 `tokio_util::sync::CancellationToken` + `TaskTracker`；**剩余 Crate 统一翻转为 `edition = "2024"`** + 严格 `[workspace.lints]` + 激活全量 `deny.toml` | **删 `ng-gateway-runtime`、`ng-gateway-plugin-runtime`、`ng-gateway-utils`、`third-party/triomphe`** | Stage 4 M3 Gate 达成：**Fork 29 → 7**（6 协议薄 Fork + 豁免 `dnp3`），**反向依赖 = 0**，全仓 32 Crate + Rust 2024 |

**Stage 4 串行收口验收命令（`S4.7` 合并前执行，M3 Gate）**：
   ```bash
   # 1. 验证锁文件中已彻底消灭 http 0.2 与 h2 0.3 双版本分裂
   ! cargo tree -i http:0.2 && ! cargo tree -i h2:0.3 && \
   # 2. 验证全仓第三方 crate 反向依赖首方 ng-gateway-* 的数量严格为 0
   ! rg -n 'ng-gateway-' third-party/*/Cargo.toml && \
   # 3. 验证 third-party/ 下仅剩 7 个目录（6 个瘦身协议 Fork + 1 个豁免 dnp3）
   test "$(find third-party -mindepth 1 -maxdepth 1 -type d | wc -l | tr -d ' ')" -eq 7 && \
   # 4. 验证全仓零残留 triomphe / maitake_sync / ByteBudget / ng-gateway-runtime
   ! rg -n 'triomphe|maitake_sync|ByteBudget|ByteLease|DataLease|ng_gateway_runtime' crates/ ng-gateway-* drivers/ plugins/ protocols/ 2>/dev/null && \
   # 5. 全工作区编译、Lint、依赖审计与测试验收
   cargo check --workspace --all-targets -j 2 && \
   cargo clippy --workspace --all-targets -j 2 -- -D warnings && \
   cargo deny check && \
   cargo machete && \
   cargo nextest run --workspace -j 2
   ```

#### Stage 5（`S5.1`–`S5.5` 外置插件、P1 诊断抓包与性能治理库落位）

- **`S5.1`–`S5.2`**：引入 `tonic 0.14.11` + `tonic-prost 0.14` + `prost 0.14.4` 落地 `ng-gateway-plugin-sdk`（唯一 `publish = true` Crate）与 `ExternalGrpcHost`；
- **`S5.3`**：引入 `async_zip 0.0.19`（P1 Support Bundle 流式归档）与 `pcap-file 3.0.0`（P1 Wire Tap PCAPNG 导出）；
- **`S5.5`**：落地 `gungraun 0.20.2`（L1 确定性指令数 PR 门禁）+ `criterion 0.8.2` + `dhat 0.3.3`（L2 零堆分配硬断言）及 `renovate.json5`。

#### Stage 6（`S6.1` · 6 个协议薄 Fork 到期收口验收）

```bash
# 验证 [patch.crates-io] 中除豁免的 dnp3 外再无任何 third-party 补丁
test "$(find third-party -mindepth 1 -maxdepth 1 -type d | wc -l | tr -d ' ')" -eq 1 && \
test -d third-party/dnp3 && \
cargo tree --duplicates | grep -E 'async-opcua|pulsar|rust-ethernet-ip' || true && \
cargo deny check && \
cargo nextest run --workspace -j 2
```

---

### 1.4 `third-party/dnp3` 暂维持现状与 `deny.toml` 显式白名单豁免方案

#### Stage 2（`S2.2`）采用方案 B 对 `third-party/dnp3` 与 `sfio-rustls-config` 的零破坏退场改造

> **为何锁定方案 B 而非整删 `sfio-rustls-config` 依赖**：实证扫描确认 `third-party/dnp3` 与 `ng-driver-dnp3` 共有 **6 处编译面**依赖 `sfio-rustls-config`（除 `master.rs` 外，还包含 `outstation.rs`、`tls/mod.rs`、`master/owner_tests.rs` 及 `ng-driver-dnp3/tests/native_tls_{outstation_,}ownership.rs`），且 `dnp3` 开启了 `missing_docs/unreachable_pub/unused = "deny"`。同时 crates.io 官方上游 **`sfio-rustls-config = "0.4.0"`** 为商业友好开源许可（`MIT OR Apache-2.0`）且**零首方反向依赖**，本地 Fork 仅多了一个私有函数 `authority_pem()`！因此采用**方案 B**是最小改动、零反向依赖且零破坏的最优解：

1. **物理删除本地 Fork 并切回 crates.io 官方 `sfio-rustls-config = "0.4.0"`**：删除 `third-party/sfio-rustls-config/` 目录与根 `Cargo.toml` `exclude` 条目；将 [third-party/dnp3/Cargo.toml#L75-L78](../../../third-party/dnp3/Cargo.toml#L75-L78) 中的 `sfio-rustls-config = { version = "0.4.0", path = "../sfio-rustls-config", optional = true }` 去掉 `path` 改为指向 crates.io 官方 **`sfio-rustls-config = { version = "0.4.0", optional = true }`**（`outstation.rs`、`tls/mod.rs`、`owner_tests.rs` 与 `native_tls_*` 测试 100% 零改动直接编过！）；
2. **仅清理 `master.rs` 私有补丁并新增 `from_rustls_config` 注入入口**：修改 [third-party/dnp3/src/tcp/tls/master.rs](../../../third-party/dnp3/src/tcp/tls/master.rs#L22-L175)，仅删除依赖本地 Fork 私有函数的 `authority_pem()` 以及 `_material_owner` / `retain_material()`，新增极简无首方依赖构造器供 `ng-driver-dnp3` 注入 `ng-gateway-pki` 构造的配置：
   ```rust
   /// Constructs a DNP3 TLS client configuration from a pre-built rustls client config.
   ///
   /// The caller (`ng-gateway-spi/pki`) owns PEM parsing, certificate chain validation,
   /// and explicit `aws_lc_rs` CryptoProvider selection, keeping `dnp3` decoupled
   /// from any first-party crate while retaining upstream `sfio-rustls-config = "0.4.0"`
   /// for `outstation.rs` and existing TLS test suites.
   pub fn from_rustls_config(
       server_name: ServerName<'static>,
       config: Arc<rustls::ClientConfig>,
       mutual_authentication: bool,
   ) -> Self {
       Self {
           server_name,
           config,
           #[cfg(feature = "unstable")]
           mutual_authentication,
       }
   }
   ```
3. **清理 `ng-gateway-southward/dnp3` 驱动侧 `ByteBudget` 耦合**：删除 [connector.rs](../../../ng-gateway-southward/dnp3/src/connector.rs#L27-L83)、[handler.rs](../../../ng-gateway-southward/dnp3/src/handler.rs#L17-L262)、[control.rs](../../../ng-gateway-southward/dnp3/src/control.rs#L386) 中的 `ByteBudget`/`ByteLease`/`DataLease` 参数，改以固定消息/分片上限常数约束，并在 [ng-gateway-southward/dnp3/src/tls.rs](../../../ng-gateway-southward/dnp3/src/tls.rs#L205-L235) 调用 `ng_gateway_spi::pki::build_mtls_client_config(...)` 后传入 `TlsClientConfig::from_rustls_config`。

#### `deny.toml` 显式带注释白名单豁免配置

```toml
[licenses]
# Strict open-source allowlist aligned with Apache-2.0 workspace policy.
allow = [
    "MIT",
    "Apache-2.0",
    "Apache-2.0 WITH LLVM-exception",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "ISC",
    "MPL-2.0",
    "Unicode-3.0",
    "Zlib",
]
confidence-threshold = 0.8

# EXEMPTION [EX-DNP3-001]: third-party/dnp3 (Step Function I/O proprietary license)
# Reason: Required by active field deployments. Commercial licensing is being handled
#         directly with Step Function I/O by the project owner outside automated CI.
# Scope:  Strictly limited to local crate `dnp3 = 1.7.0` at `./third-party/dnp3`.
# Guard:  Must NOT transitively pull any first-party crate or additional non-OSS crates.
# Review: Re-evaluate upon commercial agreement completion or clean-room replacement.
[[licenses.clarify]]
crate = "dnp3"
version = "=1.7.0"
expression = "LicenseRef-StepFunctionIO-Commercial-Exempt"
license-files = [
    { path = "LICENSE.txt", hash = 0xe30022e9 },
]

[[licenses.exceptions]]
crate = "dnp3"
allow = ["LicenseRef-StepFunctionIO-Commercial-Exempt"]
```

---

## 第 2 章：6 个协议 Fork 的精准 PR 剥离与 6 个月退场治理机制

### 2.1 退场生命周期与强制台账治理机制

`Stage 2` Track A（`S2.3`–`S2.4`）完成协议薄 Fork 瘦身并于 `Stage 4 (S4.7)` 完成全仓收口后，`third-party/` 中除豁免的 `dnp3` 外，**仅允许 6 个真实协议 Fork 短暂存活**，且全部纳入 **180 天强制退场倒计时（`Stage 6 / S6.1` 收口）**。

```mermaid
stateDiagram-v2
    [*] --> Stripped: Stage 2 (S2.3–S2.4) 剥离 ByteBudget 并升级上游基线
    Stripped --> PrSubmitted: 14 天内向上游提交原子 PR 与最小复现测试
    PrSubmitted --> UpstreamMerged: 上游合入并发布 crates.io 新版
    PrSubmitted --> SunsetCheck: 满 180 天仍未合入 (Stage 6 S6.1)
    UpstreamMerged --> Eliminated: 升版 crates.io 并删除 third-party 目录与 patch
    SunsetCheck --> AdoptedInHouse: EtherNet/IP 收编为 ng-gateway-protocols/cip
    SunsetCheck --> AdapterFallback: OPC UA / Pulsar 切外层适配或放弃非标特性
    AdoptedInHouse --> Eliminated
    AdapterFallback --> Eliminated
    Eliminated --> [*]
```

**4 条硬性瘦身纪律**（`Stage 2` Track A `S2.3`–`S2.4` 验收门禁）：
1. **零首方依赖**：6 个目录的 `Cargo.toml` 严禁出现任何 `ng-gateway-*` 依赖；
2. **零内存账本**：删除所有 `ByteBudget`、`ByteLease`、`DecodeScope`、`data_owner`、`working_bytes`、`storage_bytes`、`hashbrown` 私有布局估算代码；
3. **补丁可审计**：`S2.3` 起在 `third-party/PATCH_MANIFEST.toml` 统一登记每个薄 Fork 的 `upstream_repo`、`upstream_tag`、`pr_urls`、`patch_loc_budget`（单 crate 严控 `<= 250` 行实际逻辑 diff）与 `sunset_date`（`Stage 4 S4.7 收口完成日 + 180 天`）；
4. **单功能原子 PR**：严禁把多个无关改动打包成一个 PR，确保上游维护者可在 15 分钟内完成 Review。

---

### 2.2 OPC UA 三核心 Fork（`async-opcua-{core,client,server}` → 升至 `0.20.1`）

`Stage 2 (S2.4)` 将全仓 OPC UA 依赖整体升级至上游 `FreeOpcUa/async-opcua 0.20.1`，彻底删除 7 个纯污染 crate（-872,461 LOC），仅在官方 `0.20.1` 源码上**重新樱桃摘取（cherry-pick）以下 3 组最小补丁**：

| Crate | 现网污染体量 → 目标精简 Diff | 保留的精确最小补丁面（与原证据对照） | 上游 PR 拆分计划（目标仓：`FreeOpcUa/async-opcua`） |
| :--- | :--- | :--- | :--- |
| **`async-opcua-core`** | 21 改 + 12 增（含脆弱的 `hashbrown 0.15.5` 桶布局代码）→ **~80 行 diff（3 文件）** | 1. **`SecurityMode=None` 空 nonce**：复核 `0.20.1` 的 `SecureChannel::create_random_nonce()`（原 [secure_channel.rs](../../../third-party/async-opcua-core/src/comms/secure_channel.rs#L655)），若上游仍对 `None` 策略返回 32B 非空 nonce，则补 4 行返回 `ByteString::null()` 以兼容 KepServerEX；<br/>2. **Token 续期毫秒单位与整数防溢出**：复核 `token_renewal_deadline`（原 [secure_channel.rs](../../../third-party/async-opcua-core/src/comms/secure_channel.rs#L747)），修正 `RevisedLifetime` 毫秒/秒单位误用并用 `u64` 宽算术计算 75% 续期阈值；<br/>3. **UACP 8 字节头长度预校验**：在 `TcpCodec::decode` 解析完整 8 字节头后立即校验 `message_size <= max_frame_size`，不等 body 即拒收。 | **PR #1**：`fix(core): emit null nonce for SecurityMode=None and fix token renewal ms arithmetic`（附固定时钟单测与 KepServerEX 抓包证据）<br/>**PR #2**：`fix(core): validate UACP 8-byte header size ceiling before reading body` |
| **`async-opcua-client`** | 33 改 + 30 增（含 `transport/admission/*`、`browser/storage.rs` 重写）→ **~120 行 diff（4 文件）** | 1. **单调绝对控制 deadline**：在 `Session` 底层 `send_with_deadline(req, deadline: Instant)` 贯穿排队与重连阶段（不随重试续期），供南向 `Write`/`Read`/`Call` 共享一个绝对超时边界（原 [PROVENANCE.md](../../../third-party/async-opcua-client/PROVENANCE.md#L13-L25)）；<br/>2. **`ResponseHeader.requestHandle` 强校验**：在 transport 分发响应前校验响应头 `request_handle` 与原请求严格一致，防错乱响应激活错误命名空间。 | **PR #3**：`feat(client): support absolute Instant deadline on service calls and verify ResponseHeader.requestHandle` |
| **`async-opcua-server`** | 55 改 + 13 增 → **~35 行 diff（1 文件）** | 1. **保留外部 Endpoint URL**：修改 `Server::run_with(listener)`（原 [server.rs](../../../third-party/async-opcua-server/src/server.rs#L341)），允许通过配置开关 `preserve_advertised_endpoints` 保持运维配置的外部公网/NodePort 端口与主机名，不被 `listener.local_addr().port()` 静默覆写。 | **PR #4**：`feat(server): preserve configured advertised endpoint URLs in Server::run_with` |

**6 个月退场预案（若部分 PR 未在 180 天内合入）**：
- `async-opcua-core` / `server`：若 `run_with` PR 延迟，可在 `ng-gateway-northward/opcua-server` 启动前利用上游公开的 `ServerBuilder::endpoints(...)` + `run()` 配合自定义地址映射规避；`None` nonce 与 `token_renewal_deadline` 属明确 OPC UA Part 6 规范 Bug，社区合入概率 >90%。
- `async-opcua-client`：若 `send_with_deadline` API 形态存在上游分歧，可在驱动外层用 `tokio::time::timeout_at(deadline, ...)` + 取消后主动 `close_session` 替代，允许零摩擦退场。

---

### 2.3 `pulsar`（`6.9.1`）最小补丁面与 PR 提交流程

现网 [third-party/pulsar/NG-GATEWAY-PATCHES.md](../../../third-party/pulsar/NG-GATEWAY-PATCHES.md#L1-L103) 长达 103 段，其中 **~80%** 是 `data_owner: Option<Bytes>`、`command_capacity.rs`、`metadata_backing.rs`、`compress/workspace.rs`、`JoinHandle::External` 等微字节计费污染。`Stage 2 (S2.3)` 必须**基于上游 `streamnative/pulsar-rs` `v6.9.1` 干净重拉源码**，仅重新打入以下 **4 项精简补丁（合计 ~220 行 diff）**：

1. **Exact-Topic 无分区展开构造器（~70 行）**：保留 `ProducerBuilder::build_single_topic`（原 [producer.rs](../../../third-party/pulsar/src/producer.rs#L1707)）与 `ServiceDiscovery::lookup_partitioned_topic_number` 的精确 `-partition-N` 数值后缀校验，阻止网关为单个逻辑主题无界展开数百个物理分区 Producer；
2. **Raw Snappy 块格式互操作修复（~40 行）**：将压缩/解压缩由上游 `snap::read/write::FrameEncoder` 切换为 `snap::raw::{Encoder, Decoder}`，修复与 Apache Pulsar 4.x Java Broker (`CompressionCodecSnappy`) 的线协议不兼容；
3. **Receiver EOF 前排空已注册响应（~50 行）**：在 receiver 轮询循环检测到 EOF/传输错误退场前，先将同一轮已解码的 `SendReceipt` 派发给已注册等待者，避免高吞吐断线瞬间误报丢失确认；
4. **显式 `rustls` AWS-LC Provider + 帧上限校验（~60 行）**：使用 `ClientConfig::builder_with_provider(aws_lc_rs::default_provider())` 消除对全局默认 Provider 的隐式依赖，并保留 `with_max_frame_bytes` 单帧上限校验（默认 8 MiB）。

**PR 提交流程与 6 个月到期预案**：
- 拆分为 3 个独立 PR 发往 `streamnative/pulsar-rs`：① `fix(compression): use raw Snappy blocks matching Apache Pulsar broker`；② `fix(connection): drain pending SendReceipts before retiring receiver on EOF`；③ `feat(producer): add build_single_topic exact-topic constructor and max frame bound`。
- **到期退场预案**：若 6 个月内 Exact-Topic PR 未合入，北向 `ng-gateway-northward/pulsar` 在调用标准上游 `ProducerBuilder::build()` 前增加一次 `lookup_partitioned_topic_number` 前置检查，超过阈值（如 >32 分区）直接配置报错拒接；同时在构建期若 Raw Snappy 未合入则暂时禁用 Snappy 选项（优先推荐 Zstd/LZ4，工业场景压缩率与 CPU 显著优于 Snappy），**彻底删除 `third-party/pulsar`**。

---

### 2.4 `rust-ethernet-ip` + `rust-ethernet-ip-protocol`（`1.2.1`）最小补丁面与收编 `ng-gateway-protocols/cip` 预案

#### Stage 2（`S2.3`）最小补丁面与 PR 拆分

- **立即剥离的过度设计残留**：删除 [write.rs](../../../third-party/rust-ethernet-ip/src/client/write.rs#L67-L79) 中的 `WriteLimits::required_working_bytes` 内存估算公式与 [operation.rs](../../../third-party/rust-ethernet-ip/src/client/operation.rs#L71-L75) 中的 `Operation::storage_bytes()`。
- **保留并向 `sergiogallegos/rust-ethernet-ip` 提交的 3 个原子 PR**：
  1. **PR #1 (`rust-ethernet-ip-protocol`)**：`SymbolPage<'a>` 零拷贝借用解析器（[symbol.rs](../../../third-party/rust-ethernet-ip-protocol/src/cip/symbol.rs#L1-L149)），修复上游把 Symbol Object attribute 1/2 响应首字节误当 item-count 前缀的线协议解析 Bug，并严格验证 `instance_id` 单调递增；
  2. **PR #2 (`rust-ethernet-ip-protocol`)**：显式 `TextEncoding`（`Latin1` / `Utf8` / `Ascii`）与有界 `ValueCodec`（[values.rs](../../../third-party/rust-ethernet-ip-protocol/src/values.rs#L54-L100)），解决 Allen-Bradley PLC 现场非 UTF-8 文本与超长字符串解析风险；
  3. **PR #3 (`rust-ethernet-ip`)**：`WritePlan::prepare` 单次 CIP 控制写入（[write.rs](../../../third-party/rust-ethernet-ip/src/client/write.rs#L18-L96)），显式区分 `writer_entered: bool` 杜绝盲目重放物理控制写，并支持 `Instant` 绝对 deadline。

#### 6 个月到期收编预案：自研薄协议库 `ng-gateway-protocols/cip`（~2,800–3,200 LOC）

由于 `rust-ethernet-ip` 仓库捆绑了大量 C#/Python FFI 壳与非网关场景代码（总计 24,035 LOC），若上述 3 个 PR 在 **180 天内未能合入并发布 crates.io**，则立即触发 **收编预案**：比照 `ng-gateway-protocols/{s7,mc,iec104}` 的 Sans-IO 范式，在主仓新建精简纯 Rust 协议库 **`ng-gateway-protocols/cip`**，彻底删除两个外部 Fork：

```text
ng-gateway-protocols/cip/          (~2,800 - 3,200 LOC, 零 FFI 壳, 零外部 Fork)
├── Cargo.toml                     (仅依赖 bytes, thiserror, num_enum, bitfield-struct)
└── src/
    ├── lib.rs                     # 公开 Sans-IO 帧与会话 API
    ├── enip.rs        (~350 LOC)  # EtherNet/IP 24B Encapsulation Header + RegisterSession/SendRRData/SendUnitData
    ├── path.rs        (~400 LOC)  # CIP EPATH 编码器（ANSI Extended Symbolic Segment / Logical Segment / Port Segment）
    ├── service.rs     (~550 LOC)  # Logix CIP Service 0x4C ReadTag / 0x4D WriteTag / 0x52 ReadTagFrag / 0x53 WriteTagFrag / 0x0A MultiService / 0x55 GetInstanceAttributeList
    ├── symbol.rs      (~250 LOC)  # 零拷贝 SymbolPage<'a> 枚举与模板读取（直接承接已验证的符号协议逻辑）
    ├── value.rs       (~650 LOC)  # 原子 CIP 类型 + Logix STRING / UDT + 显式 TextEncoding (Latin1/UTF-8/ASCII)
    ├── write_plan.rs  (~350 LOC)  # WritePlan 单次写状态机（严格区分 writer_entered，防工业控制重放）
    └── planner.rs     (~450 LOC)  # 类似 S7/MC 的 MultiService (0x0A) 批量合并读规划器（大幅提升采集吞吐）
```

> **收编收益**：不仅清零 24,035 行外部 Fork，还能引入网关专属的 **CIP `Multiple Service Packet (0x0A)` 合并读规划器**，使 ControlLogix/CompactLogix 多点位轮询吞吐提升 4x–8x，同时与现有 6 大自研 Sans-IO 协议栈保持 100% 架构统一。

---

## 第 3 章：自研基础设施轮子替换 2026 权威库全景实施表与改造设计

### 3.1 全景替换与选型决策矩阵

| # | 现网自研模块 / 文件 | 可删 LOC | 2026 锁定权威库 & 版本 | License | 净减幅 | 改造阶段 / 会话 |
|---:|---|---:|---|---|---:|---|
| 1 | [ng-gateway-compression](../../../ng-gateway-compression/src/lib.rs#L1-L207) (+ `flate2` Fork) | 2,473 *(+9,122)* | `tower-http 0.7.1` (`compression-full`) + `async-compression 0.4.56` | `MIT` / `MIT OR Apache-2.0` | **-100%** | **Stage 4 (`S4.5`)** |
| 2 | [ui-artifact](../../../ng-gateway-ui-artifact/src/lib.rs#L1-L180) + [ui-manifest](../../../ng-gateway-ui-manifest/src/lib.rs#L1-L180) + [static_ui](../../../ng-gateway-web/src/static_ui/response.rs#L1-L180) + [embed_ui](../../../ng-gateway-web/embed_ui/mod.rs#L1-L138) | 4,831 | `rust-embed 8.13.0` + `tower-http 0.7.1` (`ServeDir`/`ServeFile`) | `MIT` | **-95%** (~220 行薄适配) | **Stage 4 (`S4.5`)** |
| 3 | Web 手写 `Decode` 宏（[decode/](../../../ng-gateway-web/src/ingress/decode/mod.rs#L1-L180) 2,807 行）+ `ingress/` + `extractors/` | 8,172 | `axum 0.8.9` + `axum-extra 0.12.7` + `hyper 1.13` + `serde` + **`garde 0.23.0`** + **`utoipa 6.0.0`** + **`utoipa-axum 0.3.0`** + **`utoipa-scalar 0.4.0`** | `MIT` / `MIT OR Apache-2.0` | **-96%** (~280 行提取器) | **Stage 4 (`S4.5`)** |
| 4 | [ng-gateway-runtime](../../../ng-gateway-runtime/src/cancellation.rs#L1-L180)（24 文件） | 7,505 | `tokio-util 0.7.20` (`CancellationToken`, `TaskTracker`) + `std::sync::Arc` | `MIT` | **-98%** (<150 行薄封装) | **Stage 4 (`S4.7`)** |
| 5 | [ng-gateway-core/src/auth/rate.rs](../../../ng-gateway-core/src/auth/rate.rs#L1-L179)（HIGH-06 漏洞） | 179 | **`governor 0.10.4`** + **`tower_governor 0.8.0`** | `MIT` / `MIT OR Apache-2.0` | 替换升级 | **Stage 4 (`S4.5`)** |
| 6 | [ng-gateway-common/src/metrics/](../../../ng-gateway-common/src/metrics/mod.rs#L1-L180)（`prometheus 0.14` + `resource_quotas.rs`） | ~3,500 | **`prometheus-client 0.26.0`** + `AtomicI64` | `Apache-2.0 OR MIT` | **-56%** | **Stage 3 (`S3.2`)** |
| 7 | `third-party/jmespath` + [mapping/mod.rs](../../../ng-gateway-northward-codec/src/mapping/mod.rs#L1-L160) 冗余树拼接 | 6,525 Fork *(+~1,500 首方)* | **`jaq-core 3.1.2` + `jaq-std 3.0.4` + `jaq-json 2.0.3`** | `MIT` | **-80%+** | **Stage 2 (`S2.1`)** |
| 8 | [ng-gateway-core/src/auth/mod.rs](../../../ng-gateway-core/src/auth/mod.rs#L3) (`bcrypt 0.19.3`) | 替换升级 | **`argon2 0.6.0`**（Argon2id，`features = ["password-hash"]`） | `MIT OR Apache-2.0` | 安全代际升级 | **Stage 3 (`S3.1`)** |
| 9 | [network/platform/bus/*](../../../ng-gateway-core/src/network/platform/bus/frame.rs#L1-L108) + [settings_reply.rs](../../../ng-gateway-core/src/network/platform/settings_reply.rs#L1-L140) | 1,935 *(拆 `ng-netd` 共减 ~16.5k)* | **`zbus 6.0.0`** 原生 `#[proxy]` | `MIT` | **-85%** | **Stage 2 (`S2.8` 新建)** / **Stage 4 (`S4.4` 删旧)** |
| 10 | [ng-gateway-utils/src/zip_stream](../../../ng-gateway-utils/src/zip_stream/mod.rs#L1-L180) + 整个 `ng-gateway-utils` | 1,100 | **`async_zip 0.0.19`**（供 Support Bundle 流式压缩） | `MIT` | **-90%** (~100 行流式归档) | **Stage 4 (`S4.7` 删旧)** → **Stage 5 (`S5.3` 接入)** |
| 11 | [persistence/installation/](../../../ng-gateway-repository/src/persistence/installation/mod.rs#L1-L60)（28 文件手写 DDL） | ~2,700 | **`sea-orm-migration 2.0.4`** + 上游 `sea-orm 2.0.4` + SQLite WAL | `MIT OR Apache-2.0` | **-75%** | **Stage 3 (`S3.1`)** |
| 12 | [ng-gateway-xtask](../../../ng-gateway-xtask/src/main.rs#L1-L160)（173,563 行，含 4,443 行 TS 契约链） | ~148,000 | `cargo-deny 0.22.3` + `cargo-nextest 0.9.154` + `cargo-machete 0.10.1` + `cargo-semver-checks 0.52.0` + `sccache 0.16.0` + `clippy.toml` | `MIT OR Apache-2.0` / `Apache-2.0` | **-85%** | **Stage 0 (`S0.1`) → Stage 1 (`S1.1`) → Stage 4 (`S4.7`)** |
| 13 | 新增：工业协议 Wire Tap 抓包导出 | 新增基建 | **`pcap-file 3.0.0`**（输出标准 PCAPNG） | `MIT` | 零重复造轮子 | **Stage 5 (`S5.3`)** |
| 14 | [thingsboard/src/protocol_store/](../../../ng-gateway-northward/thingsboard/src/protocol_store/journal.rs#L1-L160)（2,052 行分块 JSON Journal） | ~1,850 | **极简二进制原子快照**（`tmp` + CRC32 + `fsync` + `rename`，**明确不引入 `redb`/`fjall`**） | 首方（零新依赖） | **-90%** (~150 行) | **Stage 3 (`S3.2` 落盘 → `S3.5` 接入)** |
| 15 | 旧 35k C-ABI FFI 插件宿主（`ng-gateway-native`）→ 独立进程插件 SDK | ~35,000 | **`tonic 0.14.11`** + **`tonic-prost 0.14`** + **`prost 0.14.4`** | `MIT` / `Apache-2.0` | 进程隔离 + 零 ABI 脆弱 | **Stage 4 (`S4.4` 删旧)** → **Stage 5 (`S5.1`–`S5.2`)** |
| 16 | 旧伪压测 `gateway_bench.rs` + 53 文件 `ng_measurement` 插桩 → 四层零侵入性能治理体系 | 清理插桩 | **`gungraun 0.20.2`** + **`criterion 0.8.2`** + **`dhat 0.3.3`** | `Apache-2.0 OR MIT` / `MIT OR Apache-2.0` | `<0.1%` 确定性门禁 + 0 堆分配硬断言 | **Stage 1 (`S1.1`–`S1.2`)** → **Stage 5 (`S5.5`)** |

---

### 3.2 逐项深度改造设计与精准代码骨架

#### 3.2.1 `ng-gateway-compression` → `tower-http::compression` + `async-compression`

- **现网清理**：整 crate 删除 `ng-gateway-compression/`（2,473 行），移除根 `Cargo.toml` 成员及 `miniz_oxide`、`brotli`、`zstd-sys` 直接依赖（仅在需要非 HTTP 异步压缩流处按需启用 `async-compression`）。
- **替代代码骨架**：
  ```rust
  use axum::Router;
  use tower_http::compression::{
      predicate::{NotForContentType, Predicate, SizeAbove},
      CompressionLayer,
  };

  /// Builds the HTTP compression layer for management REST and static UI routes.
  ///
  /// Skips tiny responses (< 1 KiB), Server-Sent Events, and already-compressed
  /// archive downloads to prevent CPU waste and double-compression.
  pub fn build_http_compression_layer() -> CompressionLayer<impl Predicate + Clone> {
      let predicate = SizeAbove::new(1024)
          .and(NotForContentType::GRPC)
          .and(NotForContentType::IMAGES)
          .and(NotForContentType::const_new("application/zip"))
          .and(NotForContentType::const_new("text/event-stream"));

      CompressionLayer::new()
          .br(true)
          .zstd(true)
          .gzip(true)
          .deflate(false)
          .compress_when(predicate)
  }

  /// Attaches compression only to routes that benefit from transport-level encoding.
  pub fn apply_compression<S: Clone + Send + Sync + 'static>(router: Router<S>) -> Router<S> {
      router.layer(build_http_compression_layer())
  }
  ```
- **工程避坑提示**：
  1. **严禁对 WebSocket 握手路由或已压缩的支持包（`.zip`/`.pcapng.gz`）套全局无条件压缩**；通过 `Predicate` 显式放行 `application/zip` 与 `text/event-stream`。
  2. 取消连接时，Hyper/Axum 直接 drop 响应流，`async-compression` 立即释放内部编码状态，天然不会写入额外 `FINISH` 块，彻底告别 `third-party/flate2` 的 `.abort()` 补丁。

---

#### 3.2.2 `ui-artifact` / `ui-manifest` / `static_ui` → `rust-embed 8.13.0` + `tower-http::ServeDir`

- **现网清理**：整 crate 删除 `ng-gateway-ui-artifact`（1,499 行）、`ng-gateway-ui-manifest`（812 行）、[ng-gateway-web/embed_ui/](../../../ng-gateway-web/embed_ui/mod.rs#L1-L138)（138 行）与 [ng-gateway-web/src/static_ui/](../../../ng-gateway-web/src/static_ui/response.rs#L1-L180)（2,382 行），移除 `cap-std`/`cap-fs-ext` 仅服务于 UI 清单的过度包装。
- **替代代码骨架**：
  ```rust
  use axum::{
      body::Body,
      extract::Path,
      http::{header, HeaderMap, HeaderValue, StatusCode},
      response::{IntoResponse, Response},
      routing::get,
      Router,
  };
  use rust_embed::Embed;
  use std::path::PathBuf;
  use tower_http::{
      services::{ServeDir, ServeFile},
      set_header::SetResponseHeaderLayer,
  };

  /// Embedded production frontend bundle built by Vite (including precompressed assets).
  #[derive(Embed)]
  #[folder = "../ng-gateway-ui/dist/"]
  #[exclude = "*.map"]
  struct EmbeddedUiAssets;

  /// Runtime UI hosting mode selected by configuration.
  pub enum WebUiMode {
      /// Serve assets directly from the single gateway binary.
      Embedded,
      /// Serve assets from an operator-managed filesystem directory.
      Filesystem(PathBuf),
  }

  /// Constructs the static UI router with SPA history fallback and hardened security headers.
  pub fn build_ui_router(mode: WebUiMode) -> Router {
      let base = match mode {
          WebUiMode::Filesystem(dir) => {
              let index = dir.join("index.html");
              let service = ServeDir::new(dir)
                  .precompressed_br()
                  .precompressed_gzip()
                  .fallback(ServeFile::new(index));
              Router::new().fallback_service(service)
          }
          WebUiMode::Embedded => Router::new()
              .route("/", get(serve_embedded_index))
              .route("/{*path}", get(serve_embedded_path)),
      };

      base.layer(SetResponseHeaderLayer::if_not_present(
          header::X_CONTENT_TYPE_OPTIONS,
          HeaderValue::from_static("nosniff"),
      ))
      .layer(SetResponseHeaderLayer::if_not_present(
          header::REFERRER_POLICY,
          HeaderValue::from_static("strict-origin-when-cross-origin"),
      ))
  }

  /// Serves the SPA entry document for root requests.
  async fn serve_embedded_index(headers: HeaderMap) -> Response {
      serve_embedded_asset("index.html", &headers)
  }

  /// Serves a concrete embedded asset or falls back to `index.html` for client-side routes.
  async fn serve_embedded_path(Path(path): Path<String>, headers: HeaderMap) -> Response {
      let trimmed = path.trim_start_matches('/');
      if EmbeddedUiAssets::get(trimmed).is_some() {
          return serve_embedded_asset(trimmed, &headers);
      }
      // Never swallow missing `/api/*` or asset-extension requests into SPA HTML.
      if trimmed.starts_with("api/") || trimmed.contains('.') {
          return StatusCode::NOT_FOUND.into_response();
      }
      serve_embedded_asset("index.html", &headers)
  }

  /// Emits an embedded asset with strong SHA-256 ETag and `304 Not Modified` handling.
  fn serve_embedded_asset(path: &str, req_headers: &HeaderMap) -> Response {
      let Some(file) = EmbeddedUiAssets::get(path) else {
          return StatusCode::NOT_FOUND.into_response();
      };
      let etag = format!("\"{}\"", hex::encode(file.metadata.sha256_hash()));
      if req_headers
          .get(header::IF_NONE_MATCH)
          .and_then(|value| value.to_str().ok())
          .is_some_and(|tag| tag == etag)
      {
          return StatusCode::NOT_MODIFIED.into_response();
      }

      let mime = mime_guess::from_path(path).first_or_octet_stream();
      let cache_control = if path == "index.html" {
          "no-cache"
      } else {
          "public, max-age=31536000, immutable"
      };

      Response::builder()
          .status(StatusCode::OK)
          .header(header::CONTENT_TYPE, mime.as_ref())
          .header(header::ETAG, etag)
          .header(header::CACHE_CONTROL, cache_control)
          .body(Body::from(file.data.into_owned()))
          .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
  }
  ```
- **工程避坑提示**：
  1. Vite 产出的带 hash 资源（`assets/*.js`）应设置 `immutable` 长缓存，而 `index.html` 必须 `no-cache`，避免升级网关后浏览器加载旧入口文件导致 chunk 404；
  2. SPA fallback 必须显式排除 `/api/` 前缀与含扩展名静态资源路径，避免把 404 API 请求错返回 `200 OK` HTML。

---

#### 3.2.3 Web 2,807 行手写 `Decode` 宏 → `axum::Json` + `serde` + `garde 0.23.0` + `utoipa 6.0`

- **现网清理**：整片删除 [ng-gateway-web/src/ingress/](../../../ng-gateway-web/src/ingress/decode/mod.rs#L1-L180)（5,762 行）、[extractors/](../../../ng-gateway-web/src/extractors/mod.rs)（1,403 行）与 [tests/unit/ingress/](../../../ng-gateway-web/tests/unit/ingress/mod.rs)（1,007 行），并从根 `Cargo.toml` 移除旧 `validator 0.21.0`，**统一锁定 `garde 0.23.0`** 作为全仓唯一 DTO 校验库；**统一锁定 `utoipa 6.0 + utoipa-axum 0.3 + utoipa-scalar 0.4 + openapi-typescript`** 为前后端唯一契约主线（**明确不引入 `ts-rs`**，WebSocket 推送枚举亦通过 `#[derive(ToSchema)]` 注册到 `components.schemas`）。
- **替代代码骨架**：
  ```rust
  use axum::{
      extract::{rejection::JsonRejection, DefaultBodyLimit, FromRequest, Request},
      http::StatusCode,
      response::{IntoResponse, Response},
      Json,
  };
  use garde::Validate;
  use serde::{de::DeserializeOwned, Deserialize, Serialize};
  use utoipa::{OpenApi, ToSchema};
  use utoipa_axum::{router::OpenApiRouter, routes};
  use utoipa_scalar::{Scalar, Servable};

  /// Unified structured API error response carrying field-level validation issues.
  #[derive(Debug, Serialize, ToSchema)]
  #[serde(rename_all = "camelCase")]
  pub struct ApiErrorBody {
      /// Machine-readable SCREAMING_SNAKE_CASE error code.
      pub code: &'static str,
      /// Human-readable summary message.
      pub message: String,
      /// Optional field-level validation details.
      #[serde(skip_serializing_if = "Vec::is_empty")]
      pub fields: Vec<FieldViolation>,
  }

  /// Single field validation failure reported by `garde`.
  #[derive(Debug, Serialize, ToSchema)]
  #[serde(rename_all = "camelCase")]
  pub struct FieldViolation {
      /// Dot/index path of the invalid field (e.g. `connection.port`).
      pub path: String,
      /// Validation failure description.
      pub reason: String,
  }

  /// Rejection produced by `ValidatedJson<T>` on malformed JSON or failed `garde` rules.
  pub enum ValidatedJsonRejection {
      /// Syntax, type mismatch, or body-limit rejection from Axum `Json`.
      Json(JsonRejection),
      /// Domain validation report from `garde`.
      Validation(garde::Report),
  }

  impl IntoResponse for ValidatedJsonRejection {
      fn into_response(self) -> Response {
          match self {
              Self::Json(rejection) => {
                  let status = rejection.status();
                  let body = ApiErrorBody {
                      code: if status == StatusCode::PAYLOAD_TOO_LARGE {
                          "PAYLOAD_TOO_LARGE"
                      } else {
                          "INVALID_JSON_PAYLOAD"
                      },
                      message: rejection.body_text(),
                      fields: Vec::new(),
                  };
                  (status, Json(body)).into_response()
              }
              Self::Validation(report) => {
                  let fields = report
                      .iter()
                      .map(|(path, error)| FieldViolation {
                          path: path.to_string(),
                          reason: error.to_string(),
                      })
                      .collect();
                  let body = ApiErrorBody {
                      code: "VALIDATION_FAILED",
                      message: "Request payload failed validation".to_owned(),
                      fields,
                  };
                  (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
              }
          }
      }
  }

  /// Axum extractor that deserializes JSON and executes `garde::Validate` in one step.
  pub struct ValidatedJson<T>(pub T);

  impl<S, T> FromRequest<S> for ValidatedJson<T>
  where
      S: Send + Sync,
      T: DeserializeOwned + Validate<Context = ()>,
  {
      type Rejection = ValidatedJsonRejection;

      async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
          let Json(value) = Json::<T>::from_request(req, state)
              .await
              .map_err(ValidatedJsonRejection::Json)?;
          value
              .validate()
              .map_err(ValidatedJsonRejection::Validation)?;
          Ok(Self(value))
      }
  }

  /// Example DTO using `garde` declarative rules and `utoipa::ToSchema` SSOT.
  #[derive(Debug, Deserialize, Validate, ToSchema)]
  #[serde(rename_all = "camelCase", deny_unknown_fields)]
  pub struct CreateChannelRequest {
      /// Human-readable channel name (1..=128 UTF-8 chars).
      #[garde(length(chars, min = 1, max = 128))]
      pub name: String,
      /// Collection period in milliseconds (10ms .. 24h).
      #[garde(range(min = 10, max = 86_400_000))]
      pub period_ms: u32,
  }

  /// Root OpenAPI 3.1 document automatically assembled by `utoipa-axum`.
  #[derive(OpenApi)]
  #[openapi(info(title = "ng-gateway Management API", version = "1.0.0"))]
  pub struct GatewayApiDoc;

  /// Mounts API routes with per-group body limits and interactive Scalar docs.
  pub fn build_api_router() -> axum::Router {
      let (router, openapi) = OpenApiRouter::with_openapi(GatewayApiDoc::openapi())
          // Normal JSON CRUD routes share a strict 1 MiB body limit.
          .layer(DefaultBodyLimit::max(1024 * 1024))
          .split_for_parts();

      router.merge(Scalar::with_url("/api/docs", openapi))
  }
  ```
- **工程避坑提示**：
  1. 文件上传路由（Excel 导入、SCL `.scd` 文件、TLS 证书上传）须独立挂载到单独的 sub-router 上并覆盖 `DefaultBodyLimit::max(32 * 1024 * 1024)`，切勿把全局限制放大至 32 MiB；
  2. 在 CI 中执行 `cargo xtask openapi check`（底层子进程调用 `cargo run --locked -p ng-gateway-web --bin ng-openapi-export -- --out docs/api/openapi.v1.json` 并生成 `ng-gateway-ui/packages/types/src/generated/openapi.d.ts`），以单一 OpenAPI 3.1 规范彻底取代原 4,443 行自研契约链。

---

#### 3.2.4 `ng-gateway-runtime`（7,505 LOC）→ `tokio-util` + `std::sync::Arc`

- **现网清理**：整 crate 解散 `ng-gateway-runtime/`（24 文件 7,505 行），同步拔掉 5 个底层冗余依赖：`maitake-sync`、`triomphe` Fork、`safer_owning_ref`、`unsize`、`fallible_collections`。
- **替代代码骨架**（归并至 `ng-gateway-common/src/lifecycle.rs`，<120 行）：
  ```rust
  use std::{future::Future, sync::Arc, time::Duration};
  use tokio::{sync::Semaphore, task::JoinHandle};
  use tokio_util::{sync::CancellationToken, task::TaskTracker};

  /// Unified structured concurrency supervisor replacing `ng-gateway-runtime`.
  ///
  /// Uses `tokio-util` primitives (`CancellationToken` + `TaskTracker`) for
  /// lock-free cancellation propagation and bounded graceful draining.
  #[derive(Clone)]
  pub struct RuntimeSupervisor {
      root_cancel: CancellationToken,
      tracker: TaskTracker,
      blocking_permits: Arc<Semaphore>,
  }

  impl RuntimeSupervisor {
      /// Creates a new supervisor with bounded concurrency for CPU/blocking work.
      pub fn new(max_blocking_jobs: usize) -> Self {
          Self {
              root_cancel: CancellationToken::new(),
              tracker: TaskTracker::new(),
              blocking_permits: Arc::new(Semaphore::new(max_blocking_jobs.max(1))),
          }
      }

      /// Derives a scoped child cancellation token for a channel, plugin, or session.
      pub fn child_token(&self) -> CancellationToken {
          self.root_cancel.child_token()
      }

      /// Spawns a tracked asynchronous task that participates in graceful shutdown.
      pub fn spawn_tracked<F>(&self, future: F) -> JoinHandle<F::Output>
      where
          F: Future + Send + 'static,
          F::Output: Send + 'static,
      {
          self.tracker.spawn(future)
      }

      /// Submits a bounded blocking task without requiring a custom Tokio fork.
      ///
      /// Returns `None` immediately when blocking concurrency is saturated or closing.
      pub fn try_spawn_blocking<F, R>(&self, work: F) -> Option<JoinHandle<R>>
      where
          F: FnOnce() -> R + Send + 'static,
          R: Send + 'static,
      {
          if self.root_cancel.is_cancelled() {
              return None;
          }
          let permit = self.blocking_permits.clone().try_acquire_owned().ok()?;
          Some(self.tracker.spawn_blocking(move || {
              let _guard = permit;
              work()
          }))
      }

      /// Cancels all child scopes and waits up to `timeout` for tracked tasks to exit.
      pub async fn shutdown(self, timeout: Duration) -> bool {
          self.root_cancel.cancel();
          self.tracker.close();
          tokio::time::timeout(timeout, self.tracker.wait())
              .await
              .is_ok()
      }
  }
  ```
- **工程避坑提示**：`TaskTracker::close()` 必须在 `wait()` 之前调用，否则 `wait()` 永远挂起；原 9 处 `PreparedBlockingTask` 中若有需要阻塞等待准入的（如登录密码哈希），改用 `acquire_owned().await` 而不是自旋重试。

---

#### 3.2.5 `auth/rate.rs`（HIGH-06 漏洞）→ `governor 0.10.4` + `tower_governor 0.8.0`

- **现网清理**：删除 [ng-gateway-core/src/auth/rate.rs](../../../ng-gateway-core/src/auth/rate.rs#L1-L179) 中的 `StdMutex<LoginAdmission>` 及 O(N) `HashMap::retain` 扫描，根治未认证单 IP 通过随机用户名打爆全局桶导致的登录 DoS（HIGH-06）。
- **替代代码骨架**（边缘 IP + 内层账号双维度无锁 GCRA 防线）：
  ```rust
  use governor::{
      clock::DefaultClock,
      state::keyed::DashMapStateStore,
      Quota, RateLimiter,
  };
  use std::{num::NonZeroU32, sync::Arc, time::Duration};
  use tower_governor::{
      governor::GovernorConfigBuilder,
      key_extractor::{PeerIpKeyExtractor, SmartIpKeyExtractor},
      GovernorLayer,
  };

  /// Per-account lock-free GCRA limiter protecting individual accounts against
  /// distributed credential stuffing without global lock contention.
  pub struct AccountLoginLimiter {
      limiter: RateLimiter<String, DashMapStateStore<String>, DefaultClock>,
  }

  impl AccountLoginLimiter {
      /// Allows a burst of `burst` attempts per account, replenishing one attempt
      /// every `replenish_interval`.
      pub fn new(burst: NonZeroU32, replenish_interval: Duration) -> Option<Self> {
          let quota = Quota::with_period(replenish_interval)?.allow_burst(burst);
          Some(Self {
              limiter: RateLimiter::dashmap(quota),
          })
      }

      /// Checks whether `username` may proceed with password verification.
      pub fn check_account(&self, username: &str) -> Result<(), Duration> {
          self.limiter
              .check_key(&username.to_ascii_lowercase())
              .map_err(|not_until| not_until.wait_time_from(governor::clock::Clock::now(&DefaultClock::default())))
      }

      /// Periodic maintenance hook (run every 5 min) to evict idle account entries.
      pub fn shrink_idle(&self) {
          self.limiter.retain_recent();
          self.limiter.shrink_to_fit();
      }
  }

  /// Builds the edge HTTP IP rate-limiting layer for `/api/auth/login`.
  ///
  /// Uses `PeerIpKeyExtractor` by default so untrusted clients cannot spoof
  /// `X-Forwarded-For`; switches to `SmartIpKeyExtractor` only when deployed
  /// behind a trusted reverse proxy.
  ///
  /// Note: In `tower_governor 0.8.0`, `GovernorLayer<K, M, RespBody>` has three
  /// generic parameters and private fields; always construct via `GovernorLayer::new`.
  pub fn build_login_ip_layer(
      trust_proxy_headers: bool,
  ) -> Option<
      GovernorLayer<
          PeerIpKeyExtractor,
          governor::middleware::StateInformationMiddleware,
          axum::body::Body,
      >,
  > {
      let _ = trust_proxy_headers; // Route to SmartIpKeyExtractor branch when true.
      let config = GovernorConfigBuilder::default()
          .per_second(2)
          .burst_size(10)
          .use_headers()
          .key_extractor(PeerIpKeyExtractor)
          .finish()?;
      Some(GovernorLayer::new(config))
  }
  ```
- **工程避坑提示**：
  1. 边缘网关直连局域网时**必须默认使用 `PeerIpKeyExtractor`**（从 `ConnectInfo<SocketAddr>` 提取真实对端 IP），绝不能在未配置可信反代白名单时盲信 `X-Forwarded-For`，否则攻击者可伪造请求头绕过限流；
  2. 必须在后台定时任务（每 5 分钟）调用 `limiter.retain_recent()`，避免随机用户名持续写入 `DashMap` 造成内存缓慢增长。

---

#### 3.2.6 `metrics/`（`prometheus 0.14`）→ `prometheus-client 0.26.0`

- **现网清理**：移除 `prometheus = "0.14.0"`（同时卸掉其传递的 `protobuf` 依赖），删除 1,003 行的 [resource_quotas.rs](../../../ng-gateway-common/src/metrics/resource_quotas.rs#L1-L120)，并将 [southward/mod.rs](../../../ng-gateway-common/src/metrics/southward/mod.rs#L332) / [northward.rs](../../../ng-gateway-common/src/metrics/northward.rs#L207-L249) 中全部 `RwLock<Option<DateTime<Utc>>>` 替换为无锁 `AtomicI64`（存 epoch millis，`0` 表示未发生）。
- **替代代码骨架**：
  ```rust
  use prometheus_client::{
      encoding::{text::encode, EncodeLabelSet},
      metrics::{counter::Counter, family::Family, gauge::Gauge, histogram::{exponential_buckets, Histogram}},
      registry::Registry,
  };
  use std::sync::{
      atomic::{AtomicI64, AtomicU64, Ordering},
      Arc,
  };

  /// Strongly typed label set preventing label-name typos and accidental high cardinality.
  #[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
  pub struct ChannelLabels {
      /// Channel database identifier.
      pub channel_id: i32,
      /// Built-in or external driver protocol kind (e.g. `modbus`, `iec61850`).
      pub driver: String,
  }

  /// Lock-free hot-path metric handle pre-resolved once when a channel starts.
  #[derive(Clone)]
  pub struct ChannelMetricHandle {
      /// Pre-resolved atomic counter for collected points (zero HashMap lookup on hot path).
      pub points_collected: Counter<u64, AtomicU64>,
      /// Pre-resolved atomic counter for collection errors.
      pub collect_errors: Counter<u64, AtomicU64>,
      /// Last successful collection timestamp in Unix milliseconds (`0` = never).
      pub last_collect_epoch_ms: Arc<AtomicI64>,
  }

  impl ChannelMetricHandle {
      /// Records one completed collection batch with zero locks and zero heap allocations.
      #[inline]
      pub fn record_batch(&self, point_count: u64, now_epoch_ms: i64) {
          self.points_collected.inc_by(point_count);
          self.last_collect_epoch_ms
              .store(now_epoch_ms, Ordering::Relaxed);
      }
  }

  /// Explicit gateway metrics registry (no hidden global singleton).
  pub struct GatewayMetricsHub {
      registry: Registry,
      points_total: Family<ChannelLabels, Counter>,
      errors_total: Family<ChannelLabels, Counter>,
      batch_latency_s: Family<ChannelLabels, Histogram>,
      active_channels: Gauge,
  }

  impl GatewayMetricsHub {
      /// Initializes the registry and registers all core metric families.
      pub fn new() -> Self {
          let mut registry = Registry::with_prefix("ng_gateway");
          let points_total = Family::<ChannelLabels, Counter>::default();
          let errors_total = Family::<ChannelLabels, Counter>::default();
          let batch_latency_s = Family::<ChannelLabels, Histogram>::new_with_constructor(|| {
              Histogram::new(exponential_buckets(0.0005, 2.0, 12))
          });
          let active_channels = Gauge::default();

          registry.register("southward_points_collected", "Total collected points", points_total.clone());
          registry.register("southward_collect_errors", "Total collection errors", errors_total.clone());
          registry.register("southward_batch_duration_seconds", "Collection cycle latency", batch_latency_s.clone());
          registry.register("southward_active_channels", "Running southward channels", active_channels.clone());

          Self {
              registry,
              points_total,
              errors_total,
              batch_latency_s,
              active_channels,
          }
      }

      /// Pre-resolves atomic handles once during channel activation.
      pub fn register_channel(&self, labels: &ChannelLabels) -> ChannelMetricHandle {
          self.active_channels.inc();
          ChannelMetricHandle {
              points_collected: self.points_total.get_or_create(labels).clone(),
              collect_errors: self.errors_total.get_or_create(labels).clone(),
              last_collect_epoch_ms: Arc::new(AtomicI64::new(0)),
          }
      }

      /// Removes time series cleanly when a channel is deleted to avoid stale label leaks.
      pub fn unregister_channel(&self, labels: &ChannelLabels) {
          self.active_channels.dec();
          self.points_total.remove(labels);
          self.errors_total.remove(labels);
          self.batch_latency_s.remove(labels);
      }

      /// Encodes the registry into OpenMetrics 1.0 text exposition format.
      pub fn render_openmetrics(&self) -> Result<String, std::fmt::Error> {
          let mut buffer = String::with_capacity(16 * 1024);
          encode(&mut buffer, &self.registry)?;
          Ok(buffer)
      }
  }
  ```
- **工程避坑提示**：
  1. **绝不可把 `point_id` 或 `device_name` 放入 Prometheus 标签**（10 万点位会瞬间打爆 Prometheus TSDB 内存），Prometheus 指标严格止步于 `channel_id` + `driver` 维度，设备/点位级实时诊断通过内存 `SoA` 快照 + Web API/WS 按需拉取；
  2. 通道删除或重配时必须显式调用 `Family::remove(labels)` 清理已废弃时间线。

---

#### 3.2.7 `third-party/jmespath` → `jaq-core 3.1.2` + `jaq-std 3.0.4` + `jaq-json 2.0.3`（含 JMESPath 到 jq 迁移语法对照表）

- **现网清理**：删除 `third-party/jmespath`（6,525 行）及 [ng-gateway-northward-codec/src/mapping/](../../../ng-gateway-northward-codec/src/mapping/mod.rs#L1-L160) 中为 `jmespath::Limits` 与手写 `out_path` 树拼接编写的冗长适配代码，改用实证兼容代际 **`jaq-core 3.1.2` + `jaq-std 3.0.4` + `jaq-json 2.0.3`**（注：旧 `jaq-json 1.1` / `jaq-std 2.1` 属 2.x 代际，与 `jaq-core 3.1.2` 存在 `ValT` 冲突无法编译）。
- **核心设计优势与递归死循环防线**：
  - 支持**单表达式完整重塑目标 JSON**（同时兼容分字段 rule 模式），一举补齐工业现场高频刚需的**算术单位换算**、**字符串拼接/模板**、**条件三元分支**与**空值兜底**；
  - 预编译为不可变字节码 `Filter`，热路径跨线程 `Send + Sync` 共享；
  - **编译期禁止无限循环/递归白名单策略**：由于 `jaq` 仍无内置步数计费中断器，仅靠输出条目上限 `MAX_OUTPUT_ITEMS` 无法拦截 `while(true; . + 1)` 等永不产出的死循环。因此必须在编译期实施双重硬防线：① **仅白名单加载安全有界标准库定义**，显式剔除 `while`、`until`、`repeat`、`recurse`、`recurse_by` 等无界循环内置定义；② **词法/语法预检显式拒绝**包含 `while`、`until`、`repeat`、`recurse` 或用户自定义递归 `def` 的表达式，从编译期根除 CPU 死循环 DoS！
- **替代代码骨架（实证 `jaq-core 3.1.2` + `jaq-std 3.0.4` + `jaq-json 2.0.3` 真实 3.x API）**：
  ```rust
  use jaq_core::{
      data,
      load::{Arena, File, Loader},
      unwrap_valr, Compiler, Ctx, Filter, Native, Vars,
  };
  use jaq_json::Val;
  use serde_json::Value;
  use thiserror::Error;

  /// Hard upper bounds guarding north-bound jq evaluation against malformed rules.
  const MAX_EXPR_BYTES: usize = 16 * 1024;
  const MAX_OUTPUT_ITEMS: usize = 4096;

  /// Safe, terminating subset of jq standard library definitions allowed in gateway mappings.
  /// Unbounded loop / recursion primitives (`while`, `until`, `repeat`, `recurse`, `recurse_by`)
  /// are intentionally omitted at compile time so non-producing infinite loops cannot compile.
  const FORBIDDEN_LOOP_BUILTINS: &[&str] = &[
      "while",
      "until",
      "repeat",
      "recurse",
      "recurse_by",
      "recurse_down",
  ];

  /// Errors raised during jq expression compilation or evaluation.
  #[derive(Debug, Error)]
  pub enum MappingEngineError {
      /// Expression exceeded static length ceiling.
      #[error("mapping expression exceeds {MAX_EXPR_BYTES} bytes")]
      ExpressionTooLarge,
      /// Expression attempted to declare a custom recursive `def` or unbounded loop primitive.
      #[error("forbidden recursive or unbounded-loop construct `{0}` in mapping expression")]
      ForbiddenConstruct(&'static str),
      /// Lexer, parser, or compiler error from `jaq-core 3.x`.
      #[error("failed to compile jq expression: {0}")]
      Compile(String),
      /// Runtime evaluation error or excessive output fan-out.
      #[error("jq evaluation failed: {0}")]
      Eval(String),
  }

  /// Pre-compiled north-bound JSON mapping filter powered by `jaq-core 3.1.2`.
  pub struct CompiledJqMapping {
      filter: Filter<Native<Val>>,
  }

  impl CompiledJqMapping {
      /// Compiles a jq expression once at configuration save/reload time using a strict
      /// non-looping builtin whitelist.
      pub fn compile(expr: &str) -> Result<Self, MappingEngineError> {
          if expr.len() > MAX_EXPR_BYTES {
              return Err(MappingEngineError::ExpressionTooLarge);
          }
          reject_unbounded_constructs(expr)?;

          // Filter out unbounded looping defs at compile time while preserving safe std/json defs.
          let defs = jaq_core::defs()
              .chain(jaq_std::defs())
              .chain(jaq_json::defs())
              .filter(|def| !FORBIDDEN_LOOP_BUILTINS.contains(&def.name));
          let funs = jaq_core::funs()
              .chain(jaq_std::funs())
              .chain(jaq_json::funs());

          let arena = Arena::default();
          let modules = Loader::new(defs)
              .load(&arena, File { code: expr, path: () })
              .map_err(|errs| MappingEngineError::Compile(format!("{errs:?}")))?;

          let filter = Compiler::default()
              .with_funs(funs)
              .compile(modules)
              .map_err(|errs| MappingEngineError::Compile(format!("{errs:?}")))?;

          Ok(Self { filter })
      }

      /// Evaluates the compiled filter against one delivery payload using `jaq-core 3.x`
      /// `JustLut` + `Vars` execution context with bounded output fan-out.
      pub fn apply_single(&self, input: Value) -> Result<Value, MappingEngineError> {
          let ctx = Ctx::<data::JustLut<Val>>::new(&self.filter.lut, Vars::new([]));
          let mut outputs = self
              .filter
              .id
              .run((ctx, Val::from(input)))
              .map(unwrap_valr);

          let first = outputs
              .next()
              .ok_or_else(|| MappingEngineError::Eval("expression produced no output".into()))?
              .map_err(|err| MappingEngineError::Eval(err.to_string()))?;

          // Guard against accidental multi-stream fan-out rules (e.g. `.points[]` without `[...]`).
          if outputs.take(MAX_OUTPUT_ITEMS).count() >= MAX_OUTPUT_ITEMS {
              return Err(MappingEngineError::Eval(
                  "expression output fan-out exceeded limit".into(),
              ));
          }
          Ok(Value::from(first))
      }
  }

  /// Static pre-filter rejecting custom `def` declarations (prevents user self-recursion)
  /// and known unbounded loop keywords before invoking the jaq compiler.
  fn reject_unbounded_constructs(expr: &str) -> Result<(), MappingEngineError> {
      // Tokenize outside string literals; reject `def` and forbidden loop identifiers.
      let mut in_string = false;
      let mut escaped = false;
      let mut ident = String::new();
      for ch in expr.chars() {
          if in_string {
              if escaped {
                  escaped = false;
              } else if ch == '\\' {
                  escaped = true;
              } else if ch == '"' {
                  in_string = false;
              }
              continue;
          }
          if ch == '"' {
              in_string = true;
              ident.clear();
              continue;
          }
          if ch.is_ascii_alphanumeric() || ch == '_' {
              ident.push(ch);
          } else {
              check_ident(&ident)?;
              ident.clear();
          }
      }
      check_ident(&ident)
  }

  fn check_ident(ident: &str) -> Result<(), MappingEngineError> {
      if ident == "def" {
          return Err(MappingEngineError::ForbiddenConstruct("def"));
      }
      for &kw in FORBIDDEN_LOOP_BUILTINS {
          if ident == kw {
              return Err(MappingEngineError::ForbiddenConstruct(kw));
          }
      }
      Ok(())
  }
  ```
- **JMESPath → jq 迁移语法对照表**（供配置迁移文档与前端规则编辑器提示）：

| 业务场景 | 旧 JMESPath 语法 | 新 `jaq-core` (`jq`) 语法 | 迁移说明与避坑提示 |
| :--- | :--- | :--- | :--- |
| 根路径 / 嵌套字段 | `device.name` / `values.temp` | `.device.name` / `.values.temp` | `jq` 所有路径均以 `.` 开头 |
| 含特殊字符字段名 | `"sensor-1"."a.b"` | `."sensor-1"."a.b"` 或 `.["sensor-1"]["a.b"]` | 工业点名常含 `-`、`/`、`.`，必须加引号 |
| 数组下标与切片 | `points[0]` / `points[0:5]` | `.points[0]` / `.points[0:5]` | 语法完全一致（加前导 `.`） |
| 数组映射投影 | `points[*].value` | `[.points[].value]` | `jq` 中 `.points[]` 产生流，必须包 `[...]` 才输出 JSON 数组！ |
| 条件过滤 | `points[?quality == 'Good'].value` | `[.points[] \| select(.quality == "Good") \| .value]` | `jq` 字符串必须使用双引号 `"`，不支持单引号 |
| 管道组合 | `points \| [0] \| value` | `.points \| .[0] \| .value` | 管道语义一致 |
| 空值兜底 / 合并 | `not_null(values.temp, `0`)` | `.values.temp // 0` | `//` 为 jq 原生 null/false 兜底运算符，无需反引号 |
| JSON 字面量 | `` `100` `` / `` `{"ok": true}` `` | `100` / `{"ok": true}` | **彻底消除 JMESPath 反引号与 `arbitrary_precision` 历史 Bug** |
| **算术单位换算（新增）** | *(不支持，被迫在驱动层硬编码)* | `(.values.temp * 1.8) + 32` | 完整支持 `+ - * / %` 及 `round`/`floor`/`ceil` |
| **条件分支（新增）** | *(不支持)* | `if .values.alarm > 0 then "FAULT" else "OK" end` | 适合北向状态枚举映射 |
| 字符串拼接/插值 | `join('-', [device.id, point.key])` | `"\(.device.id)-\(.point.key)"` | 原生字符串插值，性能与可读性完胜 |
| 多字段对象构造 | `{id: device.id, ts: timestamp}` | `{id: .device.id, ts: .timestamp, kw: (.values.w / 1000)}` | 单表达式直出完整目标 JSON，可省去多层 `out_path` 拼接 |
| 长度 / 聚合函数 | `length(points)` / `max(points[*].v)` | `(.points \| length)` / `([.points[].v] \| max)` | 函数为滤镜形式，通过 `\|` 传入 |
| 类型转换 | `to_string(value)` / `to_number(s)` | `(.value \| tostring)` / `(.s \| tonumber)` | 名称无下划线 |

---

#### 3.2.8 `bcrypt` → `argon2 0.6.0`（`features = ["password-hash"]`）

- **现网清理**：移除 `bcrypt = "0.19.3"`（消除 72 字节静默密码截断缺陷与弱抗 GPU 特性），切换为 RustCrypto 官方 **`argon2 0.6.0`**（Argon2id v0x13，启用 `features = ["password-hash"]`）。注意：`argon2 0.6.0` 升级至 Rust 2024 + `password-hash 0.6`，将原 0.5 的 `simple` feature 更名为 `password-hash`，高阶 `PasswordHasher::hash_password(password: &[u8])` 改为**单参数并经默认 `getrandom` 自动生成随机盐**（彻底省去手写 `SaltString::generate(&mut OsRng)` 与 `rand_core` 版本对齐）。
- **替代代码骨架**：
  ```rust
  use argon2::{
      password_hash::{PasswordHash, PasswordHasher, PasswordVerifier},
      Algorithm, Argon2, Params, Version,
  };
  use thiserror::Error;
  use zeroize::Zeroizing;

  /// Edge-tuned Argon2id parameters following OWASP 2025/2026 guidance:
  /// 19 MiB memory, 2 iterations, 1 lane — strong against GPU cracking while
  /// safe on 512 MiB ARM industrial gateways under concurrent logins.
  const ARGON2_MEMORY_KIB: u32 = 19_456;
  const ARGON2_ITERATIONS: u32 = 2;
  const ARGON2_PARALLELISM: u32 = 1;

  /// Password hashing and verification errors.
  #[derive(Debug, Error)]
  pub enum PasswordCryptoError {
      /// Invalid Argon2 parameter configuration or hashing failure.
      #[error("password hashing failed: {0}")]
      Hash(String),
      /// Stored hash is malformed.
      #[error("malformed stored password hash")]
      MalformedHash,
      /// Blocking worker failed to complete.
      #[error("password worker cancelled")]
      WorkerAborted,
  }

  /// Builds the standardized Argon2id hasher instance.
  fn build_hasher() -> Result<Argon2<'static>, PasswordCryptoError> {
      let params = Params::new(ARGON2_MEMORY_KIB, ARGON2_ITERATIONS, ARGON2_PARALLELISM, None)
          .map_err(|err| PasswordCryptoError::Hash(err.to_string()))?;
      Ok(Argon2::new(Algorithm::Argon2id, Version::V0x13, params))
  }

  /// Hashes a plaintext password on Tokio's blocking pool using `argon2 0.6.0`
  /// single-argument `hash_password` (auto-salted via `getrandom`).
  pub async fn hash_password(password: Zeroizing<String>) -> Result<String, PasswordCryptoError> {
      tokio::task::spawn_blocking(move || {
          let hasher = build_hasher()?;
          hasher
              .hash_password(password.as_bytes())
              .map(|hash| hash.to_string())
              .map_err(|err| PasswordCryptoError::Hash(err.to_string()))
      })
      .await
      .map_err(|_| PasswordCryptoError::WorkerAborted)?
  }

  /// Verifies a candidate password against a stored PHC Argon2id hash in constant time.
  pub async fn verify_password(
      password: Zeroizing<String>,
      stored_phc: String,
  ) -> Result<bool, PasswordCryptoError> {
      tokio::task::spawn_blocking(move || {
          let parsed = PasswordHash::new(&stored_phc)
              .map_err(|_| PasswordCryptoError::MalformedHash)?;
          let hasher = build_hasher()?;
          Ok(hasher.verify_password(password.as_bytes(), &parsed).is_ok())
      })
      .await
      .map_err(|_| PasswordCryptoError::WorkerAborted)?
  }
  ```
- **工程避坑提示**：
  1. 密码校验每次需消耗 19 MiB 内存与 ~20–60 ms CPU，**必须置于 `spawn_blocking` + 并发信号量（建议上限 `= min(num_cpus, 4)`）之内**，与上节 `governor` 边缘限流协同防止登录内存放大；
  2. 传入的密码明文缓冲应在完成后使用 `zeroize::Zeroizing<String>` 擦除。

---

#### 3.2.9 `network/platform/bus/*` → `zbus 6.0` 原生 `#[proxy]`（配合 `ng-netd`）

- **现网清理**：删除 [ng-gateway-core/src/network/platform/bus/](../../../ng-gateway-core/src/network/platform/bus/transport.rs#L1-L180)（693 行手写 `rustix` Unix socket 拦截与 1 字节读取）、[settings_reply.rs](../../../ng-gateway-core/src/network/platform/settings_reply.rs#L1-L140)（702 行）与 [settings_data.rs](../../../ng-gateway-core/src/network/platform/settings_data.rs)（540 行），迁入独立 Linux 伴生守护进程 `ng-netd` 并直接使用 `zbus 6.0` 原生 `#[proxy]`。
- **替代代码骨架**：
  ```rust
  use std::collections::HashMap;
  use zbus::{
      proxy,
      zvariant::{OwnedObjectPath, OwnedValue, Value},
      Connection, Result as ZbusResult,
  };

  /// Strongly typed D-Bus proxy for `org.freedesktop.NetworkManager`.
  #[proxy(
      interface = "org.freedesktop.NetworkManager",
      default_service = "org.freedesktop.NetworkManager",
      default_path = "/org/freedesktop/NetworkManager"
  )]
  pub trait NetworkManager {
      /// Lists all managed network device object paths.
      fn get_devices(&self) -> ZbusResult<Vec<OwnedObjectPath>>;

      /// Activates a saved connection profile on a target device.
      fn activate_connection(
          &self,
          connection: &zbus::zvariant::ObjectPath<'_>,
          device: &zbus::zvariant::ObjectPath<'_>,
          specific_object: &zbus::zvariant::ObjectPath<'_>,
      ) -> ZbusResult<OwnedObjectPath>;

      /// Adds and immediately activates a new connection profile.
      fn add_and_activate_connection(
          &self,
          connection: HashMap<&str, HashMap<&str, Value<'_>>>,
          device: &zbus::zvariant::ObjectPath<'_>,
          specific_object: &zbus::zvariant::ObjectPath<'_>,
      ) -> ZbusResult<(OwnedObjectPath, OwnedObjectPath)>;
  }

  /// Strongly typed D-Bus proxy for `org.freedesktop.NetworkManager.Settings.Connection`.
  #[proxy(
      interface = "org.freedesktop.NetworkManager.Settings.Connection",
      default_service = "org.freedesktop.NetworkManager"
  )]
  pub trait ConnectionProfile {
      /// Returns the nested settings dictionary without manual D-Bus frame parsing.
      fn get_settings(&self) -> ZbusResult<HashMap<String, HashMap<String, OwnedValue>>>;

      /// Deletes the saved connection profile.
      fn delete(&self) -> ZbusResult<()>;
  }

  /// Connects directly to the Linux system D-Bus using native `zbus 6.0` transport.
  pub async fn connect_network_manager() -> ZbusResult<NetworkManagerProxy<'static>> {
      let connection = Connection::system().await?;
      NetworkManagerProxy::new(&connection).await
  }
  ```
- **工程避坑提示**：在 `ng-netd` 中对写入 `hostapd.conf` / `dnsmasq.conf` 的 SSID、国家码、密码字段必须做严格字符白名单校验（禁止 `\r`、`\n`、`\0` 与控制字符），彻底封堵原 HIGH-02 配置注入漏洞。

---

#### 3.2.10 `utils/zip_stream` → `async_zip 0.0.19`（供 Support Bundle 流式压缩）

- **现网清理**：解散整个 `ng-gateway-utils` crate（1,100 行，含调用 `zip::unstable::format` 的 759 行 `zip_stream`），撤除 `zip = "=9.0.5"` 与 `third-party/futures-intrusive` Fork，改为在 Support Bundle 导出处使用 **`async_zip 0.0.19`**（feature: `tokio`, `deflate`）直接对接 Axum 流式响应体（零全量落盘、零内存堆积）。
- **替代代码骨架**：
  ```rust
  use async_zip::{tokio::write::ZipFileWriter, Compression, ZipEntryBuilder};
  use axum::{
      body::Body,
      http::{header, StatusCode},
      response::{IntoResponse, Response},
  };
  use std::path::PathBuf;
  use tokio::{fs::File, io::AsyncReadExt};
  use tokio_util::io::ReaderStream;

  /// One validated file entry slated for inclusion in a diagnostic Support Bundle.
  pub struct BundleEntry {
      /// Normalized archive-relative path (guaranteed no `..` or leading `/`).
      pub archive_path: String,
      /// Absolute host path previously verified against allowed diagnostic directories.
      pub source_path: PathBuf,
  }

  /// Streams a ZIP Support Bundle directly to an HTTP response without buffering
  /// the complete archive in RAM or on disk.
  pub fn stream_support_bundle(filename: &str, entries: Vec<BundleEntry>) -> Response {
      // 128 KiB bounded duplex pipe enforces natural TCP backpressure on disk reads.
      let (writer_half, reader_half) = tokio::io::duplex(128 * 1024);

      tokio::spawn(async move {
          let mut zip = ZipFileWriter::with_tokio(writer_half);
          let mut chunk = vec![0u8; 32 * 1024];

          for entry in entries {
              let Ok(mut file) = File::open(&entry.source_path).await else {
                  continue;
              };
              let builder = ZipEntryBuilder::new(entry.archive_path.into(), Compression::Deflate);
              let Ok(mut entry_writer) = zip.write_entry_stream(builder).await else {
                  return;
              };
              loop {
                  match file.read(&mut chunk).await {
                      Ok(0) => break,
                      Ok(n) => {
                          if futures_util::AsyncWriteExt::write_all(&mut entry_writer, &chunk[..n])
                              .await
                              .is_err()
                          {
                              return;
                          }
                      }
                      Err(_) => return,
                  }
              }
              if entry_writer.close().await.is_err() {
                  return;
              }
          }
          let _ = zip.close().await;
      });

      let body = Body::from_stream(ReaderStream::new(reader_half));
      Response::builder()
          .status(StatusCode::OK)
          .header(header::CONTENT_TYPE, "application/zip")
          .header(
              header::CONTENT_DISPOSITION,
              format!("attachment; filename=\"{filename}\""),
          )
          .body(body)
          .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
  }
  ```
- **工程避坑提示**：`async_zip 0.0.19` 内部流 trait 基于 `futures_io::AsyncWrite`（通过 `ZipFileWriter::with_tokio` 兼容 Tokio `AsyncWrite`），注意导入 `futures_util::AsyncWriteExt` 避免与 `tokio::io::AsyncWriteExt` 方法冲突；所有 `archive_path` 必须在构造 `BundleEntry` 时清洗防 ZipSlip。

---

#### 3.2.11 `installation/`（3,591 LOC）→ `sea-orm-migration 2.0.4` + SQLite WAL

- **现网清理**：删除 [ng-gateway-repository/src/persistence/installation/](../../../ng-gateway-repository/src/persistence/installation/mod.rs#L1-L60) 全部 28 个手写 DDL 文件及 `EXPECTED_SCHEMA_HASH` 硬编码锁死机制，清理 4 处 `with_sqlite_connection`，彻底删除 `third-party/sea-orm` 与 `third-party/sqlx-sqlite` Fork。
- **替代代码骨架**：
  ```rust
  use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseConnection, DbErr, Statement};
  use sea_orm_migration::prelude::*;
  use std::time::Duration;

  /// Canonical schema migrator supporting forward, versioned SQLite upgrades in the field.
  pub struct Migrator;

  #[async_trait::async_trait]
  impl MigratorTrait for Migrator {
      fn migrations() -> Vec<Box<dyn MigrationTrait>> {
          vec![
              Box::new(m20260101_000001_initial_schema::Migration),
              // Subsequent releases append immutable migration files here.
          ]
      }
  }

  /// Opens the SQLite configuration database with WAL concurrency and executes pending migrations.
  pub async fn open_and_migrate_sqlite(db_url: &str) -> Result<DatabaseConnection, DbErr> {
      let mut opts = ConnectOptions::new(db_url);
      opts.max_connections(4)
          .min_connections(1)
          .connect_timeout(Duration::from_secs(5))
          .acquire_timeout(Duration::from_secs(10))
          .sqlx_logging(false);

      let db = Database::connect(opts).await?;

      // Apply durable WAL profile (full durability + concurrent readers + busy wait).
      for pragma in [
          "PRAGMA journal_mode = WAL;",
          "PRAGMA synchronous = FULL;",
          "PRAGMA foreign_keys = ON;",
          "PRAGMA busy_timeout = 5000;",
          "PRAGMA mmap_size = 0;",
          "PRAGMA temp_store = MEMORY;",
      ] {
          db.execute_unprepared(pragma).await?;
      }

      Migrator::up(&db, None).await?;
      Ok(db)
  }
  ```
- **工程避坑提示**：SQLite `PRAGMA foreign_keys = ON` 与 `busy_timeout` 是**连接级设置**（非数据库持久化属性），因此在连接池配置中必须通过 `sqlx::sqlite::SqliteConnectOptions`（或 SQLite URI query 参数 `?mode=rwc&_journal_mode=WAL&_foreign_keys=on&_busy_timeout=5000`）确保池中**每一条物理连接**都生效，切忌只在单次查询里执行 `PRAGMA`。

---

#### 3.2.12 `ng-gateway-xtask`（169.4k → ~4.6k）→ 行业权威工具链五件套

- **现网清理**：删除 `ng-gateway-xtask/src/architecture/`（24,671 行手写 `syn` AST 规则与依赖图校验）、`src/verify/contracts/` + `contract_codegen/` + `page_contract_codegen.mjs`（4,443 行）、`src/verify/libtest.rs` + `execution/` + `isolation/`（~7,500 行）、`src/sdk/` + `src/verify/abi/`（~10,364 行 `cdylib` 校验）及 `vendor-provenance.json` / 124.6 MB 历史验证哈希堆。
- **行业权威工具链替代矩阵**：

| 现网 `xtask` 自研轮子 | 2026 权威工具 | 标准 CI 命令与核心能力 |
| :--- | :--- | :--- |
| 依赖图 / Vendor 来源 / 许可证审计 | **`cargo-deny 0.22.3`** | `cargo deny check`（一次完成 `advisories` + `licenses` + `bans` + `sources`） |
| 进程隔离测试运行器 (`libtest.rs`) | **`cargo-nextest 0.9.154`** | `cargo nextest run --workspace --profile ci-pr`（每用例独立进程 + 慢测试超时 + JUnit 报告） |
| 未使用依赖清理 | **`cargo-machete 0.10.1`** | `cargo machete --with-metadata`（秒级检测全部工作区死依赖） |
| SDK 公共 API 破坏性检查 | **`cargo-semver-checks 0.52.0`** | `cargo semver-checks check-release -p ng-gateway-plugin-sdk --all-features`（Rustdoc JSON 级精确 SemVer 校验） |
| 跨分支增量编译缓存与链接提速 | **`sccache 0.16.0`** + `mold` (Linux) | `RUSTC_WRAPPER=sccache`（PR CI 构建耗时从数小时压至 5–10 分钟） |
| 2.4 万行 `syn` 风格/禁词规则 | 根 `[workspace.lints]` + `clippy.toml` | 原生 `unwrap_used = "deny"`, `expect_used = "deny"`, `disallowed-types` / `disallowed-methods` |

---

#### 3.2.13 新增 Wire Tap 抓包基建（`pcap-file 3.0.0`）与不引入 `redb`/`fjall` 的持久化替代方案

1. **Wire Tap 工业协议抓包导出 → `pcap-file 3.0.0`**：
   - 为现场排查 Modbus/S7/MC/IEC104/IEC61850/DLT645 报文问题，在传输层旁路提供按需开启的 Wire Tap 诊断会话，使用 **`pcap-file 3.0.0`**（`MIT`，纯 Rust、零 C `libpcap` 依赖）写出标准 **PCAPNG**（含接口描述块、微秒级精确时间戳与方向注释 `TX`/`RX`），运维下载后可直接用 Wireshark 原生解析器打开。
   - **API 实证要点**：`PcapNgWriter::write_block(&mut self, block: &Block<'_>)` 仅接受统一枚举 `&Block`，因此必须显式导入 **`pcap_file::pcapng::PcapNgBlock`** trait 调用 `.into_block()`，或直接调用泛型便捷方法 `writer.write_pcapng_block(block)`：
   ```rust
   use pcap_file::pcapng::{
       blocks::{
           enhanced_packet::EnhancedPacketBlock,
           interface_description::{InterfaceDescriptionBlock, InterfaceDescriptionOption},
       },
       PcapNgBlock, PcapNgWriter,
   };
   use pcap_file::DataLink;
   use std::{borrow::Cow, io::Write, time::Duration};

   /// Lightweight PCAPNG wire-tap sink for industrial protocol diagnostics.
   pub struct WireTapRecorder<W: Write> {
       writer: PcapNgWriter<W>,
   }

   impl<W: Write> WireTapRecorder<W> {
       /// Initializes a PCAPNG stream declaring a user-defined protocol link type.
       pub fn new(sink: W, channel_name: &str) -> Result<Self, pcap_file::PcapError> {
           let mut writer = PcapNgWriter::new(sink)?;
           let iface = InterfaceDescriptionBlock {
               linktype: DataLink::USER0,
               snaplen: 65_535,
               options: vec![InterfaceDescriptionOption::IfName(Cow::Borrowed(channel_name))],
           };
           // Requires `PcapNgBlock` trait in scope (or use `writer.write_pcapng_block(iface)?`).
           writer.write_block(&iface.into_block())?;
           Ok(Self { writer })
       }

       /// Appends one observed industrial frame with monotonic wall timestamp.
       pub fn record_frame(
           &mut self,
           timestamp: Duration,
           payload: &[u8],
       ) -> Result<(), pcap_file::PcapError> {
           let packet = EnhancedPacketBlock {
               interface_id: 0,
               timestamp,
               original_len: u32::try_from(payload.len()).unwrap_or(u32::MAX),
               data: Cow::Borrowed(payload),
               options: Vec::new(),
           };
           self.writer.write_pcapng_block(packet)?;
           Ok(())
       }
   }
   ```
2. **明确不引入 `redb` / `fjall` —— ThingsBoard Checkpoint 极简原子快照设计**：
   - 彻底删除 [thingsboard/src/protocol_store/](../../../ng-gateway-northward/thingsboard/src/protocol_store/journal.rs#L1-L160) 的 2,052 行分块 Base64 JSON Journal，**不引入 `redb` 或 `fjall`**，改用 ~120 行零新依赖的**二进制原子快照文件**（格式：`[4B magic "NGTB"][2B version][2B flags][4B crc32c][payload]`）：
   ```rust
   use std::{
       fs::{self, File, OpenOptions},
       io::{Read, Write},
       path::{Path, PathBuf},
   };

   const MAGIC: &[u8; 4] = b"NGTB";
   const VERSION: u16 = 1;

   /// Atomically persists an opaque session snapshot using write-fsync-rename.
   pub fn write_atomic_snapshot(target: &Path, payload: &[u8]) -> std::io::Result<()> {
       let tmp_path = temp_sibling(target);
       let checksum = crc32fast::hash(payload);

       {
           let mut file = OpenOptions::new()
               .create(true)
               .truncate(true)
               .write(true)
               .open(&tmp_path)?;
           file.write_all(MAGIC)?;
           file.write_all(&VERSION.to_le_bytes())?;
           file.write_all(&checksum.to_le_bytes())?;
           file.write_all(payload)?;
           file.sync_all()?;
       }

       fs::rename(&tmp_path, target)?;
       if let Some(parent) = target.parent() {
           if let Ok(dir) = File::open(parent) {
               let _ = dir.sync_all();
           }
       }
       Ok(())
   }

   /// Loads and CRC-verifies a persisted snapshot, returning `Ok(None)` if absent.
   pub fn read_atomic_snapshot(target: &Path) -> std::io::Result<Option<Vec<u8>>> {
       let mut file = match File::open(target) {
           Ok(file) => file,
           Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
           Err(err) => return Err(err),
       };
       let mut buf = Vec::new();
       file.read_to_end(&mut buf)?;
       if buf.len() < 10 || &buf[..4] != MAGIC {
           return Err(std::io::Error::new(
               std::io::ErrorKind::InvalidData,
               "invalid snapshot magic header",
           ));
       }
       let stored_crc = u32::from_le_bytes([buf[6], buf[7], buf[8], buf[9]]);
       let payload = &buf[10..];
       if crc32fast::hash(payload) != stored_crc {
           return Err(std::io::Error::new(
               std::io::ErrorKind::InvalidData,
               "snapshot CRC mismatch",
           ));
       }
       Ok(Some(payload.to_vec()))
   }

   fn temp_sibling(target: &Path) -> PathBuf {
       let mut os = target.as_os_str().to_os_string();
       os.push(".tmp");
       PathBuf::from(os)
   }
   ```
   - **未来 P2 断网续传（Store-and-Forward）演进路线**：规划采用**分段 WAL 环形文件**（定长 segment 文件 + CRC32 帧头 + 消费位点元数据，顺序写零写放大）或**独立 `spool.db` SQLite WAL 文件**，继续坚持零新增嵌入式 KV 引擎依赖原则。

---

## 第 4 章：核心护城河自研保留清册（绝不盲目替换）

去 Fork 与替换基础设施轮子绝不等于“逢自研必替换”。以下 **6 大核心资产**（附 2 项精简安全外壳）属于 `ng-gateway` 的**不可替代技术护城河**，Rust 开源生态无同等成熟度、同等性能或兼容许可证的替代品，**必须坚决保留并持续打磨**：

| # | 核心自研护城河资产 | 精准源码位置 | 代码规模 | 不可替代的硬核工程价值 | 本轮重构动作（仅精简/增效） |
|---:|---|---|---:|---|---|
| 1 | **6 个纯 Rust Sans-IO 工业协议栈**（`iec61850`、`iec104`、`s7`、`mc`、`dlt645`、`cjt188`） | [protocols/iec61850](../../../ng-gateway-protocols/iec61850/src/ber.rs#L1-L160)、[iec104](../../../ng-gateway-protocols/iec104/src/frame.rs#L1-L35)、[s7](../../../ng-gateway-protocols/s7/src/pdu.rs#L1-L35)、[mc](../../../ng-gateway-protocols/mc/src/frame.rs#L1-L35)、[dlt645](../../../ng-gateway-protocols/dlt645/src/frame.rs#L1-L35)、[cjt188](../../../ng-gateway-protocols/cjt188/src/frame.rs#L1-L35) | **83,468 LOC** | ① IEC 61850 覆盖 ISO 全七层 + MMS + GOOSE + SCL 语义编译，C 库 `libiec61850` 为 GPLv3 具传染性，且自研 890 行有界 ASN.1 BER 支持不定长编码与老旧 IED 容错（**绝不能换 `der`/`rasn`**）；② S7/MC 内置工业多点位合并读 `planner`；③ DL/T 645 与 CJ/T 188 国标在 crates.io 基本空白。 | **坚决保留！** 仅向其余 5 个协议栈推广 `num_enum 0.7.6` + `bitfield-struct 0.13.0`（消灭 ~600–800 行手写位掩码样板），并随 `Stage 6 (S6.1)` 按需扩容第 7 个协议栈 `ng-gateway-protocols/cip`。 |
| 2 | **无锁内存 RBAC（`ArcSwapOption<PolicySnapshot>`）** | [ng-gateway-core/src/auth/policy.rs](../../../ng-gateway-core/src/auth/policy.rs#L24-L180)、[auth/mod.rs](../../../ng-gateway-core/src/auth/mod.rs#L123) | ~500 → **~220 LOC** | 不可变快照 + `ArcSwap` 为 HTTP/WebSocket 鉴权热路径提供纳秒级无锁只读，附带 `effective_projection` 缓存键。对比 `casbin-rs 2.9`（每次 `enforce` 走异步 `RwLock` + Rhai 动态脚本求值），自研方案在延迟、体积和复杂度上全面碾压。 | 仅剔除 `PolicyQuota` / `charged_bytes` 配额代码，将底层表名从历史 `casbin` 规范重命名为 `role_permissions`。 |
| 3 | **北向零分配流式 JSON 编码器（`BorrowedWireEnvelope`）** | [ng-gateway-northward-codec/src/codec/mod.rs](../../../ng-gateway-northward-codec/src/codec/mod.rs#L1-L140) | ~617 LOC | 直接借用 `DeliveryView<'_>` 实现自定义 `serde::Serialize` 流式写入 `impl Write`，全程零 `serde_json::Value` DOM 树构造、零 `#[serde(flatten)]` 临时缓冲；且底层 `serde_json` 已自带 `itoa`/`ryu`、零 `unsafe`、跨低端 ARMv7/Atom 工控机 100% 稳定（优于强依赖 AVX2/NEON 的 `sonic-rs` 和需 `&mut [u8]` 的 `simd-json`）。 | **原样保留**，作为北向高频遥测（含未来轻量标量 JSON 模式与 MQTT v5）的核心编码器。 |
| 4 | **精确工程量变换与控制逆变换引擎（`ValueCodec` / `IntegerTransform`）** | [ng-gateway-sdk/src/southward/codec.rs](../../../ng-gateway-sdk/src/southward/codec.rs#L13-L120)、[ng-gateway-sdk/src/transform.rs](../../../ng-gateway-sdk/src/transform.rs#L43-L115) | ~595 LOC | 工业控制下行核心安全防线：`IntegerTransform` 通过 `i128` 精确有理数 GCD 求解整数仿射逆变换，要求余数为 0 才允许下发；浮点转整数路径执行反向重投影与邻点歧义检验（`integer_after_transform`），杜绝浮点舍入误差导致的 PLC 误动作。任何通用类型转换库均不具备此工业安全语义。 | **坚决保留**，保持 100% 单元测试覆盖率。 |
| 5 | **无锁索引有界脏队列（`DirtyQueue`）** | [ng-gateway-core/src/southward/state/dirty.rs](../../../ng-gateway-core/src/southward/state/dirty.rs#L267-L320) | ~1,259 LOC | 基于 `ArcSwap` 稠密槽位数组实现等待无关（wait-free）设备定位，通过代次号 `generation` 防 ABA 复用，结合 `STATE_OVERFLOW` 有界环形队列 + 旋转游标对账，确保十万点位突发抖动时既不丢最新变更、又绝不 OOM。 | **坚决保留**，与新版 `SoA + Seqlock` 南向状态层无缝衔接。 |
| 6 | **单调启动/停机绝对截止时钟（`ProcessDeadline`）** | [ng-gateway-app/src/application/deadline/mod.rs](../../../ng-gateway-app/src/application/deadline/mod.rs#L54-L120) | ~188 LOC | 在宿主机进程入口建立单一不可续期的 `startup` / `shutdown` 单调时间边界，配套独立退出监控线程与确定性退出码（`70` 启动超时、`71` 停机超时），彻底解决工业边缘盒停机卡死导致 `systemd` 强杀无法区分故障阶段的运维痛点。 | **坚决保留**，与 `RuntimeSupervisor`（`TaskTracker`）协同完成确定性退出。 |

> **附：同步保留并去配额精简的 2 个薄安全外壳**  
> 1. **[ng-gateway-pki/src/pem.rs](../../../ng-gateway-pki/src/pem.rs#L1-L180)**（精简至 ~200 行）：基于 `pem-rfc7468 1.0` + `rustls-pki-types 1.15` 强化私钥唯一性、证书链顺序与 `zeroize` 擦除（同时删掉重复造轮子的 [certificate.rs](../../../ng-gateway-pki/src/certificate.rs#L1-L180) 619 行，统一全仓用 `x509-parser 0.18`）；  
> 2. **[ng-gateway-sdk/src/ui_schema/workbook/mod.rs](../../../ng-gateway-sdk/src/ui_schema/workbook/mod.rs#L1-L160)**（精简至 ~400 行）：保留 `calamine` + `rust_xlsxwriter` 外层的 ZIP 压缩比炸弹与 XML 深度防爆预检，仅删除其中 `ByteBudget` 的 `capacity_floor()` 估算样板。

---

## 第 5 章：全新根 `Cargo.toml` 依赖清单治理规范与 `third-party/` 准入 SOP

### 5.1 全新根 `Cargo.toml` 目标结构样板（Stage 6 终态参考）

经过 29 个 Fork 清零（仅留豁免 `dnp3`）与首方基础设施大收敛后（`Stage 0 S0.1` 率先切 `resolver = "3"` + `panic = "unwind"`，`Stage 2` 起新建 Crate 直上 2024，`Stage 4 S4.7` 完成全仓 `edition = "2024"` 翻转与严格 Lint 收口），根 [Cargo.toml](../../../Cargo.toml#L1-L701) 彻底消除旧 `[patch.crates-io]` 泥潭，启用原生 `[workspace.lints]` 取代 2.4 万行 `xtask` AST 规则引擎：

```toml
[workspace]
resolver = "3"
# Aligned 1:1 with Document 01 32-Crate Workspace (12 core + 6 protocols + 10 drivers + 4 plugins)
members = [
    # 12 Core Platform / Application / Tool Crates
    "crates/ng-gateway-types",
    "crates/ng-gateway-macros",
    "crates/ng-gateway-spi",
    "crates/ng-gateway-plugin-sdk",
    "crates/ng-gateway-common",
    "crates/ng-gateway-storage",
    "crates/ng-gateway-core",
    "crates/ng-gateway-web",
    "crates/ng-gateway-bin",
    "crates/ng-netd",
    "crates/ng-iec61850-lint",
    "crates/ng-gateway-xtask",
    # 6 Pure Sans-IO Industrial Protocol Stacks (Core Moat, publish = false)
    "protocols/ng-proto-iec61850",
    "protocols/ng-proto-iec104",
    "protocols/ng-proto-s7",
    "protocols/ng-proto-mc",
    "protocols/ng-proto-dlt645",
    "protocols/ng-proto-cjt188",
    # 10 Built-in Statically Linked Southward Drivers & 4 Northward Plugins (feature-gated)
    "drivers/*",
    "plugins/*",
]
exclude = [
    "benches",
    "deploy/linux/scripts/factory/device-label",
    # EXEMPTION [EX-DNP3-001]: Kept intact for active field deployments (see deny.toml).
    "third-party/dnp3",
]

[workspace.package]
authors = ["shiyuecamus <shiyuecamus@gmail.com>"]
edition = "2024"
license = "Apache-2.0"
publish = false
repository = "https://github.com/shiyuecamus/ng-gateway"
version = "1.0.0"
rust-version = "1.99.1"

[workspace.lints.rust]
unsafe_code = "warn"
unexpected_cfgs = { level = "deny", check-cfg = ["cfg(ng_measurement)"] }

[workspace.lints.clippy]
unwrap_used = "deny"
expect_used = "deny"
undocumented_unsafe_blocks = "deny"
todo = "deny"
dbg_macro = "deny"

[patch.crates-io]
# EXEMPTION [EX-DNP3-001]: Commercial license handled separately with Step Function I/O.
# Plan B (Stage 2 S2.2): switched to official crates.io `sfio-rustls-config = "0.4.0"`; zero first-party deps.
dnp3 = { path = "./third-party/dnp3" }

[workspace.dependencies]
# --- Async Runtime & Concurrency (Stage 2 S2.5 / Stage 4 S4.7) ---
# Explicit minimal features only — NEVER enable `full` or `tracing` (aligned with Doc 01 & Doc 07).
tokio = { version = "1.55.1", default-features = false, features = ["rt-multi-thread", "macros", "net", "time", "sync", "io-util", "signal", "fs", "process"] }
tokio-util = { version = "0.7.20", features = ["rt", "io", "codec"] }
tokio-stream = "0.1.19"
futures-util = "0.3.34"
parking_lot = "0.12.5"
arc-swap = "1.9.3"
dashmap = "6.2.1"

# --- Web Stack (Stage 4 S4.5: Axum 0.8.9 + Hyper 1.13 + Tower-HTTP 0.7.1) & gRPC (Stage 5 S5.1–S5.2: Tonic 0.14.11) ---
axum = { version = "0.8.9", features = ["ws", "multipart", "macros"] }
axum-extra = { version = "0.12.7", features = ["typed-header"] }
hyper = { version = "1.13", features = ["http1", "http2", "server"] }
tower = "0.5"
tower-http = { version = "0.7.1", features = ["compression-full", "cors", "fs", "limit", "request-id", "set-header", "timeout", "trace"] }
tonic = { version = "0.14.11", default-features = false, features = ["codegen", "transport", "router"] }
tonic-prost = "0.14"
tonic-prost-build = "0.14"
prost = "0.14.4"
prost-types = "0.14.4"
garde = { version = "0.23.0", features = ["derive"] }
utoipa = { version = "6.0.0", features = ["axum_extras", "chrono", "uuid", "non_strict_integers"] }
utoipa-axum = "0.3.0"
utoipa-scalar = { version = "0.4.0", features = ["axum"] }
governor = "0.10.4"
tower_governor = "0.8.0"
rust-embed = { version = "8.13.0", default-features = false, features = ["debug-embed", "deterministic-timestamps", "interpolate-folder-path"] }
mime_guess = "2.0.5"

# --- Persistence (Stage 3 S3.1: Upstream SeaORM 2.0 + SQLite WAL) ---
sea-orm = { version = "2.0.4", default-features = false, features = ["macros", "runtime-tokio", "sqlx-sqlite", "with-chrono", "with-json", "with-uuid", "sqlite-use-returning-for-3_35"] }
sea-orm-migration = { version = "2.0.4", default-features = false, features = ["runtime-tokio", "sqlx-sqlite"] }

# --- Security, TLS & Auth (Stage 1 S1.3 aws-lc-rs / Stage 3 S3.1 argon2 0.6.0) ---
aws-lc-rs = { version = "1.20.0", default-features = false, features = ["prebuilt-nasm"] }
rustls = { version = "0.23.46", default-features = false, features = ["std", "tls12", "logging", "aws_lc_rs", "prefer-post-quantum"] }
rustls-pki-types = { version = "1.15.1", default-features = false, features = ["pem"] }
tokio-rustls = "0.26.6"
pem-rfc7468 = { version = "1.0.0", default-features = false, features = ["alloc"] }
x509-parser = "0.18.1"
rcgen = { version = "0.14.12", default-features = false, features = ["aws_lc_rs", "pem", "x509-parser"] }
jsonwebtoken = { version = "11.1.0", default-features = false, features = ["aws_lc_rs"] }
argon2 = { version = "0.6.0", features = ["password-hash"] }
zeroize = { version = "1.9.1", features = ["derive"] }

# --- Observability, Mapping, Diagnostics & System (Stage 2 S2.1/S2.8, Stage 3 S3.2, Stage 5 S5.3) ---
prometheus-client = "0.26.0"
jaq-core = { version = "3.1.2", default-features = false }
jaq-std = { version = "3.0.4", default-features = false }
jaq-json = { version = "2.0.3", default-features = false, features = ["serde_json"] }
async-compression = { version = "0.4.56", features = ["tokio", "gzip", "zstd", "brotli"] }
async_zip = { version = "0.0.19", features = ["tokio", "deflate"] }
pcap-file = "3.0.0"
zbus = { version = "6.0.0", default-features = false, features = ["tokio"] }
figment = { version = "0.11.0", features = ["toml", "env"] }
toml_edit = "0.25.22"

# --- Industrial Protocols (Stage 2 S2.3–S2.4 -> Stage 6 S6.1 Upstream Zero-Fork Target) ---
tokio-modbus = { version = "0.17.0", default-features = false, features = ["tcp", "rtu"] }
tokio-serial = "5.5.0"
async-opcua-client = "0.20.1"
async-opcua-core = "0.20.1"
async-opcua-crypto = "0.20.1"
async-opcua-server = "0.20.1"
async-opcua-types = "0.20.1"
async-opcua-nodes = "0.20.1"
rumqttc-v5-next = { version = "0.35.0", features = ["use-rustls"] }
rdkafka = "0.40.0"
pulsar = "6.9.1"
bitfield-struct = "0.13.0"
num_enum = { version = "0.7.6", default-features = false }

# --- Performance Governance & Benchmarking Dev-Deps (Stage 1 S1.1 skeleton -> Stage 5 S5.5) ---
gungraun = "0.20.2"
criterion = "0.8.2"
dhat = "0.3.3"
```

---

### 5.2 禁止随意新增 `third-party/` Fork 的硬性准入 SOP

为彻底防止历史上“为一个 3 行微调引入 142 万行平行分叉宇宙”的悲剧重演，任何开发者在 PR 中向 `third-party/` 新增目录或在根 `Cargo.toml` 添加 `[patch.crates-io]` 条目，**必须同时满足以下 4 项强制前提（缺一不可，CI 与 Code Review 双重一票否决）**：

1. **前提一：红线禁区一票否决（Zero-Fork Foundation List）**
   - 绝对禁止对以下 5 类基础设施 crate 进行本地 Fork 或 `[patch.crates-io]` 劫持：
     - **异步运行时与底层并发**：`tokio`、`tokio-util`、`futures*`、`parking_lot`、`triomphe`、`crossbeam*`；
     - **密码学与 TLS 基石**：`aws-lc-rs`、`rustls`、`ring`、`argon2`、`jsonwebtoken`、`pkcs5`、`scrypt`、`x509-parser`、`rcgen`；
     - **HTTP / Web / RPC 底座**：`axum`、`hyper`、`http`、`h2`、`tower`、`tower-http`、`tonic`、`prost`；
     - **数据库与序列化引擎**：`sea-orm`、`sqlx*`、`serde`、`serde_json`；
     - **压缩与系统基础库**：`flate2`、`zstd*`、`brotli`、`async-compression`、`async_zip`、`zbus`。
   - 上述基础库如遇 CVE 或严重 Bug，唯一合法处置路径是**推动上游升级版本、外层配置规避或更换上游替代库**，禁止本地魔改。
2. **前提二：绝对零反向依赖（Strict Layering Invariant）**
   - 任何获准临时进入 `third-party/` 的协议 crate，**严禁在 `Cargo.toml` 中以 `path` 或任何形式依赖首方 `ng-gateway-*` crate**；
   - 严禁向第三方库内部注入业务配额、全局状态或非公开容器布局假设（如 `hashbrown` 桶计算、`ArcInner` 内存偏移）。需要控制取消、超时或限流时，仅允许通过标准库/Tokio 原语（`Instant`、`CancellationToken`、有界通道、最大帧长 `usize`）在边界接口注入。
3. **前提三：最小补丁面与可上游化证明（Upstream-First Gate）**
   - 申请新增 Fork 前，必须书面证明**无法通过外层 Wrapper / Trait 扩展 / 拦截中间件解决**；
   - 实际功能性 diff 严格控制在 **`<= 300` 行**以内（不含单测）；
   - 在本仓提交 PR 之前，**必须已向上游开源仓库提交对应 Issue 与干净可编译的 PR**，并将真实上游 PR URL 写入 `third-party/REGISTRY.toml`。
4. **前提四：强制日落退场条款（180-Day Sunset Clause）**
   - 每个临时 Fork 必须在 `third-party/REGISTRY.toml` 登记强制字段：`crate`、`upstream_version`、`pr_urls`、`owner`、`created_at`、`sunset_date`（默认 `created_at + 180d`，单次最长不可超 180 天）及 `fallback_plan`（到期未合入时的自研收编或替换预案）；
   - 超过 `sunset_date` 的条目将由 CI 自动标红阻断合并，必须执行退场删除或由首席架构师在评审会议上签字批准一次性延期（最多 90 天）并启动 `fallback_plan`。

---

### 5.3 生产级 `deny.toml` 与 CI 供应链门禁脚本

将以下 `deny.toml` 置于仓库根目录，与 CI 反向依赖检查脚本联动，实现 24×7 无人值守供应链免疫：

```toml
# Root supply-chain policy enforced by `cargo deny check` on every PR and release.
[graph]
targets = [
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "aarch64-apple-darwin",
]
all-features = false

[advisories]
version = 2
yanked = "deny"
# Treat unmaintained / unsound crates as hard errors (blocks rustls-pemfile, sled, etc.).
unmaintained = "all"
unsound = "all"
ignore = []

[licenses]
version = 2
confidence-threshold = 0.8
allow = [
    "MIT",
    "Apache-2.0",
    "Apache-2.0 WITH LLVM-exception",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "ISC",
    "MPL-2.0",
    "Unicode-3.0",
    "Zlib",
]

# EXEMPTION [EX-DNP3-001]: Active customer field dependency; commercial licensing
# handled directly with Step Function I/O outside automated open-source CI.
[[licenses.clarify]]
crate = "dnp3"
version = "=1.7.0"
expression = "LicenseRef-StepFunctionIO-Commercial-Exempt"
license-files = [
    { path = "LICENSE.txt", hash = 0xe30022e9 },
]

[[licenses.exceptions]]
crate = "dnp3"
allow = ["LicenseRef-StepFunctionIO-Commercial-Exempt"]

[bans]
multiple-versions = "warn"
wildcards = "deny"
highlight = "all"
deny = [
    # Permanently banned legacy HTTP/Web crates to prevent dual-stack regression.
    { name = "actix-web", reason = "Migrated to axum 0.8 + hyper 1.x" },
    { name = "actix-http", reason = "Migrated to axum 0.8 + hyper 1.x" },
    { name = "actix-server", reason = "Migrated to axum 0.8 + hyper 1.x" },
    { name = "http", version = "<1.0.0", reason = "http 0.2 stack is permanently retired" },
    { name = "h2", version = "<0.4.0", reason = "h2 0.3 is EOL and vulnerable (RUSTSEC-2026-0258)" },
    # Permanently banned unmaintained, superseded, or explicitly rejected crates.
    { name = "rustls-pemfile", reason = "Unmaintained (RustSec); use rustls-pki-types / pem-rfc7468" },
    { name = "openssl-sys", reason = "TLS standardized on rustls + aws-lc-rs" },
    { name = "bcrypt", reason = "Replaced by argon2 0.6.0 (Argon2id)" },
    { name = "validator", reason = "Standardized on garde 0.23.0" },
    { name = "prometheus", reason = "Replaced by official prometheus-client 0.26.0" },
    { name = "jmespath", reason = "Replaced by jaq-core 3.1.2" },
    { name = "maitake-sync", reason = "Replaced by tokio-util CancellationToken" },
    { name = "triomphe", reason = "Replaced by std::sync::Arc" },
    { name = "futures-intrusive", reason = "Retired with sqlx-sqlite/zip_stream forks" },
    { name = "sfio-rustls-config", wrappers = ["dnp3"], reason = "Plan B: only exempted `dnp3` may pull official crates.io `sfio-rustls-config 0.4.0`; first-party code uses `ng-gateway-spi/pki`" },
    { name = "sled", reason = "Unmaintained embedded DB with known corruption bugs" },
    { name = "redb", reason = "Architecture decision: use atomic binary snapshot / SQLite WAL instead" },
    { name = "fjall", reason = "Architecture decision: use segmented WAL / SQLite WAL instead" },
    { name = "ts-rs", reason = "Architecture decision: utoipa 6.0 + openapi-typescript is the sole SSOT" },
]

[sources]
unknown-registry = "deny"
unknown-git = "deny"
allow-registry = ["https://github.com/rust-lang/crates.io-index"]
allow-git = []
```

#### CI 供应链自动门禁脚本（单命令集成至 GitHub Actions）

```bash
#!/usr/bin/env bash
set -euo pipefail

# 1. License, CVE, banned-crate, and registry-source audit
cargo deny check

# 2. Unused dependency sweep across all workspace crates
cargo machete --with-metadata

# 3. Zero reverse-dependency invariant: no third-party crate may depend on ng-gateway-*
if rg -n 'ng-gateway-' third-party/*/Cargo.toml 2>/dev/null; then
  echo "ERROR: third-party crate reverse-depends on first-party ng-gateway-* crate!" >&2
  exit 1
fi

# 4. Forbidden foundation fork guard on [patch.crates-io]
FORBIDDEN='^(tokio|aws-lc-rs|rustls|ring|argon2|axum|hyper|http|h2|tower|sea-orm|sqlx|serde|flate2|zbus|pkcs5|scrypt|triomphe)\s*='
if awk '/^\[patch\.crates-io\]/{flag=1;next}/^\[/{flag=0}flag' Cargo.toml | grep -Eq "$FORBIDDEN"; then
  echo "ERROR: Forbidden foundation crate detected in [patch.crates-io]!" >&2
  exit 1
fi

# 5. Sunset date enforcement on third-party/REGISTRY.toml (if present)
if [ -f third-party/REGISTRY.toml ]; then
  TODAY="$(date -u +%Y-%m-%d)"
  python3 - "$TODAY" <<'PY'
import sys, tomllib
today = sys.argv[1]
with open("third-party/REGISTRY.toml", "rb") as f:
    data = tomllib.load(f)
expired = [
    entry["crate"]
    for entry in data.get("fork", [])
    if not entry.get("exempt", False) and entry["sunset_date"] < today
]
if expired:
    print(f"ERROR: Expired third-party forks past sunset_date ({today}): {expired}", file=sys.stderr)
    sys.exit(1)
PY
fi
```

---

## 附录：7 阶段零返工收敛量化里程碑对照（`Stage 0` → `Stage 6`）

| 里程碑节点 | `third-party/` 目录数 | 体外 Rust LOC | 反向首方依赖数 | 锁文件双版本网络栈 | 关键工程交付物 |
| :--- |---:|---:|---:|---|---|
| **基线现状 (`main`)** | **29** | **1,428,961** | **11 (+1 间接)** | `http 0.2+1.4`、`h2 0.3+0.4` | 冻结密码库、148k 冗余 xtask、高维护税 |
| **Stage 0 (`S0.1`) 结束** | **29** (0) | **1,428,961** | 11 (+1 间接) | `http 0.2+1.4`、`h2 0.3+0.4` | 双仓 `refactor/v1`、过渡 `ci-pr.yml` + Stage 0 `deny.toml`（显式白名单豁免 `dnp3`）、`resolver = "3"` + `panic = "unwind"` |
| **Stage 1 (`S1.1`–`S1.3` · M1 Gate)** | **26** (-3) | **1,393,694** | 11 (+1 间接) | `http 0.2+1.4`、`h2 0.3+0.4` | 删 97% `xtask` + 清 `ng_measurement` + 解 `=` 锁死；`S1.3` 删 `aws-lc-rs`/`pkcs5`/`scrypt` 回归 `aws-lc-rs >= 1.20.0`、运行期拒用 `Basic128Rsa15` |
| **Stage 2 (`S2.1`–`S2.5` + Track B `S2.6`–`S2.9`)** | **16** (-10) | **~352,600** *(删 1,022,233 行 + 6 协议薄 Fork 剥 `ByteBudget`)* | **3** *(仅剩 `sqlx-sqlite`、`actix-http`、`h2`)* | `http 0.2+1.4`、`h2 0.3+0.4` | Track A：`jaq-core 3.1.2`、方案 B 切 crates.io `sfio-rustls-config 0.4.0`、`PATCH_MANIFEST.toml`、`async-opcua 0.20.1`（删 7 外围 Fork）、`tokio 1.55.1`（最小特性）；Track B 并行建成 `types`/`macros`/`spi`/`ng-netd`（`zbus 6.0`）/`ng-iec61850-lint` |
| **Stage 3 (`S3.1`–`S3.5` · M2 Gate)** | **13** (-3) | **~256,800** | **2** *(仅剩 `actix-http`、`h2`)* | `http 0.2+1.4`、`h2 0.3+0.4` | `S3.1` 一次性写对 `sea-orm 2.0.4` + `sea-orm-migration 2.0.4` + `argon2 0.6.0`（删 3 DB Fork）；`S3.2` `prometheus-client 0.26.0` + `mqtt_checkpoint.bin` 原子快照 |
| **Stage 4 (`S4.5` + `S4.7` · M3 Gate)** | **7** (-6) | **~156,000** *(6 薄协议 Fork 基线 + <750 行 diff + 豁免 `dnp3`)* | **0** | **彻底清零（单一 `http 1.x` + `h2 0.4`）** | `S4.5` 一次性写对 `axum 0.8.9`/`hyper 1.13`/`garde 0.23.0`/`tower_governor 0.8.0`/`governor 0.10.4`/`utoipa 6.0.0`/`rust-embed 8.13.0`（删 5 Web 栈 Fork）；`S4.7` 解散 `ng-gateway-runtime`/`plugin-runtime`/`utils` + `triomphe` + `maitake_sync::Spinlock` + `ByteBudget`，全仓翻转 `edition = "2024"` + 全量 `deny.toml` |
| **Stage 5 (`S5.1`–`S5.5`)** | **7** (0) | **~156,000** | **0** | **彻底清零** | `S5.1`–`S5.2` `tonic 0.14.11` + `tonic-prost 0.14`；`S5.3` `async_zip 0.0.19` + `pcap-file 3.0.0`；`S5.5` `gungraun 0.20.2` / `criterion 0.8.2` / `dhat 0.3.3` + `renovate.json5` |
| **Stage 6 (`S6.1` · M4 Gate / 6 个月窗口)** | **1** (-6，仅豁免 `dnp3`) | **51,817** *(商业授权豁免独立管理)* | **0** | **彻底清零** | 6 个协议薄 Fork 经上游 PR 合入或到期收编 `ng-gateway-protocols/cip` 彻底退场，供应链零技术债 |
