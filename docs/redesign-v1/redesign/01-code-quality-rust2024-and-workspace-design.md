# 文档 01：代码质量、Rust 2024 工程范式与 32-Crate Workspace 详细设计

> **文档定位**：`ng-gateway` 终极破坏式重构蓝图核心底座设计规范（工程可直接落盘级）  
> **基准仓库**：`ng-gateway` 仓库根目录（工具链锁定 `rustc 1.99.1`，见 [rust-toolchain.toml](../../../rust-toolchain.toml#L1-L20)）  
> **设计纪律**：**零向前兼容、零 `re-export` 兼容壳、零 `ByteBudget`/`ByteLease`/`DataLease` 残留、单向无环编译边界、100% 证据可溯源**

---

## 执行摘要与锁定架构红线

当前 `ng-gateway` 仓库挂载了 **62 个 Workspace Members**（52 个首方 Crate + 10 个因 `ByteBudget` 补丁被迫并入的 `third-party/async-opcua-*` 分叉），形成“**57–989 行微碎片壳 + 10 跳 / 238.7k LOC 串行编译链 + 30k 行自研准编译器 vs 2 条 Workspace Lints + 7 套并发原语混战 + 88 个 `#[async_trait]` / 86 个端口爆炸 + 46 变体 `NGError` 上帝垃圾桶**”的复合结构性债。

本设计文档严格执行以下 **8 条已锁定架构决策（零偏差）**，给出可直接用于编码落地的配置文件、Rust 2024 接口定义、拆分蓝图与 7 阶段零返工落地路线图（`Stage 0–6`）及量化验收标准：

| 锁定维度 | 现状基线 | 目标终态（严格锁定） | 核心量化收益 |
| :--- | :--- | :--- | :--- |
| **Workspace 拓扑** | 62 Members（52 首方 + 10 第三方） | **32 首方 Crate** = **12 核心平台/应用/工具**（含独立 `proc-macro` crate `ng-gateway-macros`）+ **6 纯协议** + **10 南向驱动** + **4 北向插件** | Members 削减 **48%**；纵向关键路径从 **10 跳 / 238.7k LOC** 骤降至 **4–5 跳 / ~62–66k LOC（-73%）** |
| **内存预算/原生 FFI** | `ByteBudget`/`ByteLease`/`DataLease` + `ng-gateway-plugin-runtime` + `ng-gateway-native` + `sdk/ffi` | **彻底废止**（**绝不**抽取 `ng-gateway-admission`）；内置 14 连接器纯 `rlib` 静态编译；外部插件走 gRPC over UDS | 净清代码 **~70k+ LOC**；解除 10 个 `async-opcua-*` 成员绑架与 `sdk`/`runtime` 100% 双份源码复制 |
| **`crates.io` 发布边界** | 4 个强耦合 `0.7.0` 公共包 + 9k 行 `xtask/sdk` 排练器 | **仅发布全新 `ng-gateway-plugin-sdk`** + **GitHub Release / BSR `.proto`**；6 个纯协议与其余 25 个内部 Crate **全部 `publish = false`**；旧 `0.7.0` 四件套保留不 yank 并公告弃用 | 外部发布面 **-75%**；内部 31 个 Crate 获得 **100% 破坏式重构自由**；0 私有依赖泄漏 |
| **语言与解析器版本** | `edition = "2021"`（16 Crate 硬编码）、`resolver = "2"` | 全仓继承 **`edition = "2024"` + `resolver = "3"`**（真正激活 MSRV-aware 解析）+ `lints.workspace = true` | 激活 RPIT `+ use<..>`、显式 `unsafe`、`let-chains` 与 `if let` 防死锁 Drop 语义 |
| **工程规范与 Lints** | 2 条 `[workspace.lints]` + 30k 行自研 HIR 检查器（`RS001/004/006/008`） | **全面现代 `[workspace.lints]` + `clippy.toml` + `.rustfmt.toml`**；彻底废除 `RS001`/`RS004`/`RS006`/`RS008` 与 `FD002–FD006` | 消灭 5,742 次自创方言、218 行导入墙与 6 处 `SyncMutex` 语义反转；`xtask` 瘦身 **96%+** |
| **并发与异步抽象** | 7 套并发原语（17 处 `maitake_sync::Spinlock` + 1 处 `futures-intrusive` fork）；88 `#[async_trait]` / 86 `ports/` | 统一 **`parking_lot` + `tokio::sync` + `arc-swap` + `dashmap`**；清退 `maitake-sync`/`futures-intrusive`/`once_cell`；热路径改**原生 RPITIT `+ Send` + `MonomorphizedDriverRunner<D>` 单态化热循环**（兼得 `core` 零驱动依赖）；`ports/` 收敛至 **13 个聚合端口** | 消除用户态自旋锁优先级反转与热路径每次 `Box::pin` 堆分配；删除 1 个 vendor fork |
| **错误体系与安全** | 75 行 `ng-gateway-error` + 46 变体 `NGError` + CORS 唯一真 `unwrap()` DoS | `ng-gateway-types::error` 建立 **6 大分层领域错误** + Axum **RFC 9457 Problem Details** 映射；消灭 7 个裸 `String` 与 `From<()>` 黑洞 | 100% 保留 `source()` 链；彻底堵死远程触发 `unwrap()` 漏洞 |
| **Release Profile** | `opt-level = "s"` + `panic = 'abort'` + Full LTO | **`opt-level = 3` + `panic = "unwind"` + LTO**（配合静态链接消除 14 份 `cdylib` 体积冗余） | 解锁热路径协议编解码自动向量化与内联；单任务 panic 可被 Tokio 隔离而非拖垮整机进程 |

---

## 第 1 章：旧 52 → 新 32 首方 Crate 完整拓扑设计

### 1.1 四象限扁平目录架构与 12 核心 Crate 职责红线

遵循 `matklad` *Large Rust Workspaces* 扁平化与编译边界公理，彻底告别旧仓库根目录下 30+ 杂乱平铺的 `ng-gateway-*` 目录，重构为清晰的**四象限目录结构**（其中因 Rust 语言严格禁止在普通 `rlib` Crate 如 `ng-gateway-spi` 内混放 `proc-macro = true` 过程宏，专设独立 `proc-macro` Crate **`ng-gateway-macros`** 承载 `#[derive(DriverMetadata)]` 并由 `ng-gateway-spi` 统一重导出，故核心 Crate 精确校准为 **12 个**、首方总计 **32 个**）：

```text
ng-gateway/
├── Cargo.toml                          # 虚拟 Workspace 清单（32 members, resolver = "3", edition = "2024"）
├── .rustfmt.toml                       # Rust 2024 自动导入分组与格式化规范
├── clippy.toml                         # 测试豁免、复杂度阈值与 disallowed-types 并发封杀表
├── rust-toolchain.toml                 # 唯一工具链真源（1.99.1）
├── proto/                              # 外部插件多语言 Protobuf 契约唯一真源（同步发 BSR & GitHub Release）
│   ├── buf.yaml
│   ├── buf.gen.yaml
│   └── ng/gateway/plugin/v1/
│       ├── common.proto
│       ├── driver.proto
│       └── plugin.proto
├── crates/                             # 【12 个核心平台 / 应用 / 工具 Crate】
│   ├── ng-gateway-types/               # L0  纯数据模型、NGValue、三时钟溯源、统一分层领域错误
│   ├── ng-gateway-macros/              # L0M 独立 proc-macro crate（专职 #[derive(DriverMetadata)]，Rust 禁混入 rlib）
│   ├── ng-gateway-spi/                 # L1  内置驱动/插件统一 RPITIT SPI、ChannelRuntimeHandle、纯 UI Schema；可选 feature: transport / pki / northward-codec
│   ├── ng-gateway-plugin-sdk/          # L1B 【唯一 publish = true】外部 gRPC-over-UDS 插件 Rust SDK（零私有依赖）
│   ├── ng-gateway-common/              # L2A 分模块 Settings、Tracing、Prometheus Metrics、RBAC、13 个聚合 Port Trait
│   ├── ng-gateway-storage/             # L2B SQLite WAL+FULL 连接池、sea-orm-migration、SeaORM 实体与全量 Repository
│   ├── ng-gateway-core/                # L3A 采集调度、南北向运行时、控制协调、零驱动依赖 ChannelRuntimeHandle 引擎、外部 UDS 插件宿主、认证
│   ├── ng-gateway-web/                 # L3B Axum 0.8 + Hyper 1.x、RFC 9457 错误、内收 DTO、rust-embed UI、Excel 引擎、TLS
│   ├── ng-gateway-bin/                 # L4  合并原 app+bin：唯一组合根（lib.rs + main.rs）+ Cargo Feature 静态注册裁剪矩阵
│   ├── ng-netd/                        # BIN 独立 Linux 网络/Wi-Fi/AP 守护进程（经 UDS 服务网关，独占 zbus/CAP_NET_ADMIN）
│   ├── ng-iec61850-lint/               # BIN 独立离线 IEC 61850 SCL/NSD/XSD 校验与工程编译 CLI
│   └── ng-gateway-xtask/               # DEV 极简开发工具（~4.6k LOC）：构建预设、UI 同步、OpenAPI 导出、DEB/RPM/Homebrew 打包、对端镜像管理
├── protocols/                          # 【6 个纯 Sans-IO 工业协议栈：零 unsafe、零内部依赖、publish = false】
│   ├── ng-proto-iec61850/
│   ├── ng-proto-iec104/
│   ├── ng-proto-s7/
│   ├── ng-proto-mc/
│   ├── ng-proto-dlt645/
│   └── ng-proto-cjt188/
├── drivers/                            # 【10 个内置南向驱动：纯 rlib、按 Feature 静态编译、publish = false】
│   ├── ng-driver-modbus/
│   ├── ng-driver-s7/
│   ├── ng-driver-mc/
│   ├── ng-driver-dlt645/
│   ├── ng-driver-cjt188/
│   ├── ng-driver-iec104/
│   ├── ng-driver-iec61850/             # 内部 feature `goose` 物理隔离 Linux 纯 Rust AF_PACKET L2 抓包（零 libpcap C 依赖！）
│   ├── ng-driver-dnp3/
│   ├── ng-driver-ethernet-ip/
│   └── ng-driver-opcua/
├── plugins/                            # 【4 个内置北向插件：纯 rlib、按 Feature 静态编译、publish = false】
│   ├── ng-plugin-thingsboard/
│   ├── ng-plugin-opcua-server/         # 物理隔离 710k LOC async-opcua-core-namespace！
│   ├── ng-plugin-pulsar/
│   └── ng-plugin-kafka/                # 物理隔离 rdkafka + CMake + OpenSSL/SASL！
├── benches/                            # 移出主 Workspace（放入 root exclude，按需独立跑压测）
└── deploy/linux/scripts/factory/device-label/  # 移出主 Workspace（放入 root exclude，产线独立编译）
```

**12 核心 Crate 职责与禁入依赖红线表**：

| # | 新 Crate | 层级 | `publish` | 预估 `src/` LOC | 核心职责 | 严禁出现的依赖（编译器 + 架构护栏强制拦截） |
| :-: | :--- | :---: | :---: | ---: | :--- | :--- |
| 1 | `ng-gateway-types` | L0 | `false` | ~6,000 | 唯一值与错误真源：`NGValue`、采样三时钟、拓扑核心值对象、`error/` 六大分层领域错误枚举 | 禁 `tokio`, `sea-orm`, `axum`, `http`, `tonic`, `anyhow`, `calamine`, `ByteBudget` |
| 2 | `ng-gateway-macros` | L0M | `false` | ~1,200 | 独立 `proc-macro = true` Crate：专职承载 **`#[derive(DriverMetadata)]`** 与 `#[metadata(...)]` 过程宏（由 `ng-gateway-spi` 统一重导出；Rust 严禁将 `proc-macro` 混入普通 `rlib` `ng-gateway-spi`） | 禁任何首方运行时/存储/Web 依赖；禁回流旧版 `repository` 自研建表宏 DSL |
| 3 | `ng-gateway-spi` | L1 | `false` | ~7,500 | 统一内置驱动/插件原生 RPITIT `+ Send` Trait（`SouthwardDriver`/`NorthwardPlugin`/`Connector`）、`dyn`-compatible `ChannelRuntimeHandle` + `MonomorphizedDriverRunner<D>`、监督循环、纯声明式 `UiSchema`（重导出 `ng_gateway_macros::DriverMetadata`）；可选特性：`transport`（原 `southward-transport`）、`pki`（原 `pki`）、`northward-codec`（原 `northward-codec`，采用 `jaq-core 3.1.2`） | 禁 `ffi`/`libloading`, `sea-orm`, `axum`, `calamine`, `rust_xlsxwriter`, `build.rs` AST 哈希 |
| 4 | `ng-gateway-plugin-sdk` | L1B | **`true`** | ~2,500 | **唯一公开发布 Crate**：封装 `proto/ng/gateway/plugin/v1/*.proto` 预生成代码、`ExternalDriver`/`ExternalPlugin` Trait、UDS 连接、微批缓冲、心跳、可选 `memfd` SPSC 环与优雅退出；宿主通过 `feature = "host"` 零重复复用 | **0 个私有 Workspace 依赖**；禁 `ng-gateway-types`, `ng-gateway-spi`, `sea-orm`, `axum`, `calamine` |
| 5 | `ng-gateway-common` | L2A | `false` | ~8,000 | 模块化 `settings/`、Tracing 日志中心、`prometheus-client` Metrics、RBAC 策略、**13 个聚合级 Service Port Trait**、`tokio_util::sync::CancellationToken` 生命周期辅助、有效文件日志工具 | 禁 `sea-orm`, `axum`, `actix-*`, `http 0.2`, 任何具体驱动/插件 |
| 6 | `ng-gateway-storage` | L2B | `false` | ~20,000 | SQLite `WAL + synchronous=FULL` 连接池、标准 `sea-orm-migration`、SeaORM Entity 与全量 CRUD/业务 Repository（合并原 `storage` + 瘦身后 `repository`） | 禁 `axum`, `ng-gateway-core`, `ng-gateway-web`, 旧版自研建表 DSL 宏 |
| 7 | `ng-gateway-core` | L3A | `false` | ~38,000 | 采集调度、南北向状态管理与**零驱动依赖 `Arc<dyn ChannelRuntimeHandle>`** 执行引擎、控制协调器、外部 UDS gRPC 插件进程管理器、JWT/Argon2id 认证服务 | 禁 `axum`, `zbus`, `objc2`, `xsd-schema`, `ng-proto-iec61850`, `libloading`, **任何 `ng-driver-*`/`ng-plugin-*` 具体 Crate** |
| 8 | `ng-gateway-web` | L3B | `false` | ~28,000 | Axum 0.8 + Hyper 1.x API、`utoipa 6.0` OpenAPI 3.1、`garde 0.23` 校验、RFC 9457 `ProblemDetail`、内收精简 DTO（零影子类）、`tower-http 0.7` 压缩与 CORS、`rust-embed` UI、**Excel 模板引擎**（`calamine`+`rust_xlsxwriter` 唯一持有者）、`async_zip` Support Bundle、TLS 管理、`ng-netd` UDS 客户端 | 禁 `actix-*`, `http 0.2`, `sea-orm`, `sqlx`, `ng-gateway-core` 具体实现（仅依赖 `common::ports`） |
| 9 | `ng-gateway-bin` | L4 | `false` | ~2,000 | 吞并原 `ng-gateway-app`：`lib.rs` 暴露组合根供集成测试，`main.rs` 启动入口 + Linux `jemalloc` + **Cargo Feature 静态注册表（构造 `MonomorphizedDriverRunner<D>` 注入 `core`）** | 禁 `libloading`, 禁自派生 XSD worker |
| 10 | `ng-netd` | BIN | `false` | ~10,000 | 独立 Linux 网络/Wi-Fi/AP 守护进程（提取自原 `core/src/network/`），独占 `zbus`/NetworkManager/`hostapd` 与 `CAP_NET_ADMIN` | 禁依赖 `core`, `storage`, `web`, 任何 `ng-driver-*` / `ng-plugin-*` |
| 11 | `ng-iec61850-lint` | BIN | `false` | ~8,000 | 独立离线 IEC 61850 SCL/ICD/SCD/NSD/XSD 校验与工程编译 CLI（合并原 `xsd` + `engineering/iec61850` + `core/src/engineering/`） | 禁依赖 `core`, `storage`, `web`, 任何驱动/插件 |
| 12 | `ng-gateway-xtask` | DEV | `false` | ~4,600 | 仅保留 Preset 构建、UI 同步、OpenAPI 导出与漂移校验、DEB/RPM/Homebrew 打包、测试对端镜像编排 | 禁 `ra_ap_hir`（删除整个 `semantic/`）, 禁 `verify/` 91k, 禁 `sdk/` 9k 排练机 |

---

### 1.2 旧 52 首方 Crate (+ 10 第三方成员) → 新 32 首方 Crate 100% 全覆盖映射表

> 下表 100% 覆盖根 [Cargo.toml](../../../Cargo.toml#L1-L64) 中全部 **52 个首方 Crate（1–52）** 及 **10 个 `third-party/async-opcua-*` 成员（53–62）**，绝不遗漏任何一个历史 Crate，绝不保留任何 `pub use` 兼容壳。

| # | 旧 Crate 名 | 现清单位置 | 现 `src/` LOC | 精确处置 | 目标归宿（新 32 Crate） | 架构决策理由（零兼容壳） |
| :-: | :--- | :--- | ---: | :--- | :--- | :--- |
| 1 | `ng-gateway-error` | [ng-gateway-error/Cargo.toml](../../../ng-gateway-error/Cargo.toml#L1-L17) | 75 | **删除合并（停发旧包）** | `crates/ng-gateway-types` (`src/error/`) | 仅 3 个小枚举，消灭空壳微 Crate，旧 `0.7.0` 保留不 yank 并声明弃用 |
| 2 | `ng-gateway-models` | [ng-gateway-models/Cargo.toml](../../../ng-gateway-models/Cargo.toml#L1-L28) | 8,054 | **重构更名（停发旧包）** | `crates/ng-gateway-types` (`publish = false`) | 剔除原生制品/旧调试膨胀，吸收纯值对象与分层错误，成为唯一内部 L0 真源 |
| 3 | `ng-gateway-plugin-wire` | [ng-gateway-plugin-wire/Cargo.toml](../../../ng-gateway-plugin-wire/Cargo.toml#L1-L16) | 283 | **彻底删除（停发旧包）** | 由 `proto/` + `crates/ng-gateway-plugin-sdk` 替代 | 旧 C-ABI JSON 信封随 `cdylib` 退役，外部插件改强类型 gRPC Protobuf |
| 4 | `ng-gateway-sdk` | [ng-gateway-sdk/Cargo.toml](../../../ng-gateway-sdk/Cargo.toml#L1-L131) | 45,683 | **彻底解体（停发旧包）** | 内置 SPI → `crates/ng-gateway-spi`；Excel → `crates/ng-gateway-web`；外部接口 → `crates/ng-gateway-plugin-sdk`；19.2k `ffi/` + 2.5k `admission/` + AST `build.rs` → **删除** | 解除 45.7k God-Crate 对全仓 27 个下游的编译绑架与 `runtime` 100% 源码双份复制 |
| 5 | `ng-gateway-plugin-runtime` | [ng-gateway-plugin-runtime/Cargo.toml](../../../ng-gateway-plugin-runtime/Cargo.toml) | 57 | **彻底删除** | 无（彻底归零） | 仅 53 行 `SdkBudget`→`RuntimeBudget` 翻译壳，废止 `ByteBudget` 后零价值 |
| 6 | `ng-gateway-runtime` | [ng-gateway-runtime/Cargo.toml](../../../ng-gateway-runtime/Cargo.toml#L1-L26) | 5,197 | **废止解体** | 取消/监督工具（~300L）→ `crates/ng-gateway-common`；`admission/`+`allocation/`+`ByteBudget`/`ByteLease`/`DataLease` → **彻底删除** | 绝不抽取 `ng-gateway-admission`；废止整套 `ByteBudget` 体系并解绑 7 个 `async-opcua` 补丁 |
| 7 | `ng-gateway-native` | [ng-gateway-native/Cargo.toml](../../../ng-gateway-native/Cargo.toml#L1-L39) | 10,744 | **彻底删除** | 静态注册 → `crates/ng-gateway-bin`；外部进程宿主 → `crates/ng-gateway-core` | 随 `cdylib`/`dlopen`/C-ABI 退役 100% 清除，同步清零全仓唯一 `once_cell` 残留（[resident.rs](../../../ng-gateway-native/src/plugin_identity/resident.rs#L34)） |
| 8 | `ng-gateway-domain` | [ng-gateway-domain/Cargo.toml](../../../ng-gateway-domain/Cargo.toml#L1-L100) | 35,260 | **彻底解体** | 纯值对象与错误 → `crates/ng-gateway-types`；`settings/`+`ports/`(86→13)+`rbac` → `crates/ng-gateway-common`；`resource_quota/`(7.5k)+`resource_alarm`(1k) → **删除**；`engineering/` → `crates/ng-iec61850-lint`；`network/` → `crates/ng-netd` | 消灭 1,044 个膨胀类型、595 个 HTTP serde 污染与领域层倒置依赖 `http 0.2`/`ng-gateway-xsd` |
| 9 | `ng-gateway-contracts` | [ng-gateway-contracts/Cargo.toml](../../../ng-gateway-contracts/Cargo.toml#L1-L25) | 13,413 | **内收合并瘦身** | `crates/ng-gateway-web` (`src/dto/`) | 原仅 `web` 1 个消费者，却与 `domain` 碰撞 58 个影子类；并入 `web` 并直接复用 `ng-gateway-types` |
| 10 | `ng-gateway-common` | [ng-gateway-common/Cargo.toml](../../../ng-gateway-common/Cargo.toml#L1-L84) | 12,734 | **保留重塑** | `crates/ng-gateway-common` | 保留 `log`/`metrics`/`permission`，吸收模块化 `settings/`、13 聚合 `ports/` 与有效 `utils`；删除 4 个 0 行空目录（`casbin`/`event`/`process`/`shutdown`） |
| 11 | `ng-gateway-utils` | [ng-gateway-utils/Cargo.toml](../../../ng-gateway-utils/Cargo.toml#L1-L58) | 1,100 | **解散删除** | `log_files.rs`+`hash.rs` → `crates/ng-gateway-common`；`zip_stream/` → `crates/ng-gateway-web`（清退 `futures-intrusive`）；死代码 [url_encoder.rs](../../../ng-gateway-utils/src/url_encoder.rs#L1-L5) → **删除** | 消灭杂物间反模式，缩短主干串行依赖深度 1 跳 |
| 12 | `ng-gateway-pki` | [ng-gateway-pki/Cargo.toml](../../../ng-gateway-pki/Cargo.toml#L1-L27) | 991 | **合并为可选特性** | `crates/ng-gateway-spi` (`feature = "pki"`) | 991 行 `#![no_std]` PEM/X.509 工具，仅 `web` 与 3 个驱动/插件按需开启 |
| 13 | `ng-gateway-compression` | [ng-gateway-compression/Cargo.toml](../../../ng-gateway-compression/Cargo.toml#L1-L24) | 1,147 | **彻底删除** | Web 用 `tower-http::compression`；Storage 用标准 `zstd` | 仅为 `ByteBudget` 受控压缩手搓的 C FFI 封装，全仓仅 4 处引用 |
| 14 | `ng-gateway-macros` | [ng-gateway-macros/Cargo.toml](../../../ng-gateway-macros/Cargo.toml) | 275 | **彻底重写并重定位（`proc-macro = true`）** | `crates/ng-gateway-macros`（第 2 核心 Crate） | 彻底删除原 275 行仅服务 `repository` 自研建表 DSL 的旧宏（改用标准 `sea-orm-migration`）；重塑为专职承载 **`#[derive(DriverMetadata)]`** 的独立 `proc-macro` Crate（Rust 禁止将过程宏混入 `rlib` `ng-gateway-spi`），并由 `ng-gateway-spi` 重导出 |
| 15 | `ng-gateway-storage` | [ng-gateway-storage/Cargo.toml](../../../ng-gateway-storage/Cargo.toml#L1-L34) | 989 | **保留并吞并 `repository`** | `crates/ng-gateway-storage` | 统一 SQLite `WAL + FULL` 连接管理、`sea-orm-migration` 与全部仓储实现 |
| 16 | `ng-gateway-repository` | [ng-gateway-repository/Cargo.toml](../../../ng-gateway-repository/Cargo.toml#L1-L94) | 53,666 | **合并瘦身** | `crates/ng-gateway-storage` | 剔除 `ByteBudget` 写入器、`artifact_journal`、`resource_alarm` 表与手写建表宏，体量瘦身 60%+ |
| 17 | `ng-gateway-core` | [ng-gateway-core/Cargo.toml](../../../ng-gateway-core/Cargo.toml#L1-L179) | 92,260 | **保留并拆解瘦身** | 主引擎 → `crates/ng-gateway-core`；`network/`(19.2k) → `crates/ng-netd`；`engineering/`(13.4k) → `crates/ng-iec61850-lint` | 从 92.3k 巨石瘦身至 ~38k，剥离 OS 特权网络与离线工程，删除配额/原生加载 |
| 18 | `ng-gateway-web` | [ng-gateway-web/Cargo.toml](../../../ng-gateway-web/Cargo.toml#L1-L227) | 48,756 | **保留重塑** | `crates/ng-gateway-web` | 切至 Axum 0.8 + Hyper 1.x，清零 `actix-*`/`http 0.2`，内收 DTO、Excel、压缩与 `rust-embed` UI |
| 19 | `ng-gateway-app` | [ng-gateway-app/Cargo.toml](../../../ng-gateway-app/Cargo.toml#L1-L36) | 2,399 | **合并** | `crates/ng-gateway-bin` (`src/lib.rs`) | 原仅 `bin` 1 个消费者，按标准 Rust 惯用法合并为 `bin` 包内 `lib.rs` + `main.rs` |
| 20 | `ng-gateway-bin` | [ng-gateway-bin/Cargo.toml](../../../ng-gateway-bin/Cargo.toml#L1-L72) | 303 | **保留升级** | `crates/ng-gateway-bin` | 合并 `app`，挂载完整 Cargo Feature 静态裁剪矩阵，移除 XSD 自派生模式 |
| 21 | `ng-gateway-ui-manifest` | [ng-gateway-ui-manifest/Cargo.toml](../../../ng-gateway-ui-manifest/Cargo.toml#L1-L15) | 469 | **删除吸收** | `crates/ng-gateway-web`（直用 `rust-embed`） | `rust-embed` 原生提供确定性哈希与 MIME，无需 469 行自定义 JSON 清单解析 |
| 22 | `ng-gateway-ui-artifact` | [ng-gateway-ui-artifact/Cargo.toml](../../../ng-gateway-ui-artifact/Cargo.toml#L1-L21) | 934 | **删除吸收** | `crates/ng-gateway-xtask`（~100 行文件同步） | 原仅 `xtask` 1 个消费者，取消重型 `cap-std` 封装 |
| 23 | `ng-gateway-xsd` | [ng-gateway-xsd/Cargo.toml](../../../ng-gateway-xsd/Cargo.toml#L1-L21) | 570 | **合并独立** | `crates/ng-iec61850-lint` | 彻底移出主网关运行时与 `domain`/`core` 依赖链 |
| 24 | `ng-gateway-southward-transport` | [ng-gateway-southward-transport/Cargo.toml](../../../ng-gateway-southward-transport/Cargo.toml#L1-L20) | 657 | **合并为可选特性** | `crates/ng-gateway-spi` (`feature = "transport"`) | 657 行 `socket2` TCP 绑定辅助，由需要的南向驱动按需开启 |
| 25 | `ng-gateway-northward-codec` | [ng-gateway-northward-codec/Cargo.toml](../../../ng-gateway-northward-codec/Cargo.toml#L1-L26) | 5,902 | **合并为可选特性** | `crates/ng-gateway-spi` (`feature = "northward-codec"`) | 仅 `kafka` 与 `pulsar` 开启（`dep:jaq-core`/`jaq-std`/`jaq-json`），避免污染南向驱动与其他插件 |
| 26 | `ng-engineering-iec61850` | [ng-gateway-engineering/iec61850/Cargo.toml](../../../ng-gateway-engineering/iec61850/Cargo.toml) | 3,077 | **合并独立** | `crates/ng-iec61850-lint`（轻运行时点表结构归 `ng-driver-iec61850`） | 离线回放与工程编译彻底脱离在线运行态 |
| 27 | `ng-gateway-opcua-codegen` | [ng-gateway-engineering/opcua-codegen/Cargo.toml](../../../ng-gateway-engineering/opcua-codegen/Cargo.toml) | 711 | **彻底删除** | 无（退回上游 `async-opcua` 工具链） | 仓内 0 消费者，仅服务旧 vendored `async-opcua-codegen` |
| 28 | `ng-proto-iec61850` | [ng-gateway-protocols/iec61850/Cargo.toml](../../../ng-gateway-protocols/iec61850/Cargo.toml#L1-L20) | 37,359 | **保留迁位（`publish = false`）** | `protocols/ng-proto-iec61850` | 纯 Sans-IO 协议库；清掉 `dev-dependencies` 中 `ng-gateway-xsd` |
| 29 | `ng-proto-iec104` | [ng-gateway-protocols/iec104/Cargo.toml](../../../ng-gateway-protocols/iec104/Cargo.toml) | 4,558 | **保留迁位（`publish = false`）** | `protocols/ng-proto-iec104` | 纯 Sans-IO 叶子协议库，零内部依赖，全并行首波编译 |
| 30 | `ng-proto-s7` | [ng-gateway-protocols/s7/Cargo.toml](../../../ng-gateway-protocols/s7/Cargo.toml) | 3,266 | **保留迁位（`publish = false`）** | `protocols/ng-proto-s7` | 纯 Sans-IO 叶子协议库，零内部依赖 |
| 31 | `ng-proto-mc` | [ng-gateway-protocols/mc/Cargo.toml](../../../ng-gateway-protocols/mc/Cargo.toml) | 2,789 | **保留迁位（`publish = false`）** | `protocols/ng-proto-mc` | 纯 Sans-IO 叶子协议库，零内部依赖 |
| 32 | `ng-proto-dlt645` | [ng-gateway-protocols/dlt645/Cargo.toml](../../../ng-gateway-protocols/dlt645/Cargo.toml) | 1,056 | **保留迁位（`publish = false`）** | `protocols/ng-proto-dlt645` | 纯 Sans-IO 叶子协议库，零内部依赖 |
| 33 | `ng-proto-cjt188` | [ng-gateway-protocols/cjt188/Cargo.toml](../../../ng-gateway-protocols/cjt188/Cargo.toml) | 1,388 | **保留迁位（`publish = false`）** | `protocols/ng-proto-cjt188` | 纯 Sans-IO 叶子协议库，零内部依赖 |
| 34 | `ng-driver-modbus` | [ng-gateway-southward/modbus/Cargo.toml](../../../ng-gateway-southward/modbus/Cargo.toml#L1-L37) | 4,880 | **转纯 `rlib` 迁位** | `drivers/ng-driver-modbus` | 删 `cdylib` 与 `sdk = "=0.7.0"`，接入 `driver-modbus` 特性，隔离 `tokio-modbus`/`tokio-serial` |
| 35 | `ng-driver-s7` | [ng-gateway-southward/s7/Cargo.toml](../../../ng-gateway-southward/s7/Cargo.toml) | 4,329 | **转纯 `rlib` 迁位** | `drivers/ng-driver-s7` | 删 `cdylib`，接入 `driver-s7`，依赖 `ng-proto-s7` + `ng-gateway-spi/transport` |
| 36 | `ng-driver-mc` | [ng-gateway-southward/mc/Cargo.toml](../../../ng-gateway-southward/mc/Cargo.toml) | 3,169 | **转纯 `rlib` 迁位** | `drivers/ng-driver-mc` | 删 `cdylib`，接入 `driver-mc`，依赖 `ng-proto-mc` + `ng-gateway-spi/transport` |
| 37 | `ng-driver-dlt645` | [ng-gateway-southward/dlt645/Cargo.toml](../../../ng-gateway-southward/dlt645/Cargo.toml) | 3,741 | **转纯 `rlib` 迁位** | `drivers/ng-driver-dlt645` | 删 `cdylib`，接入 `driver-dlt645`，隔离 `tokio-serial` |
| 38 | `ng-driver-cjt188` | [ng-gateway-southward/cjt188/Cargo.toml](../../../ng-gateway-southward/cjt188/Cargo.toml) | 2,955 | **转纯 `rlib` 迁位** | `drivers/ng-driver-cjt188` | 删 `cdylib`，接入 `driver-cjt188`，隔离 `tokio-serial` |
| 39 | `ng-driver-iec104` | [ng-gateway-southward/iec104/Cargo.toml](../../../ng-gateway-southward/iec104/Cargo.toml) | 9,452 | **转纯 `rlib` 迁位** | `drivers/ng-driver-iec104` | 删 `cdylib`，接入 `driver-iec104`，依赖 `ng-proto-iec104` |
| 40 | `ng-driver-iec61850` | [ng-gateway-southward/iec61850/Cargo.toml](../../../ng-gateway-southward/iec61850/Cargo.toml#L1-L59) | 22,211 | **转纯 `rlib` 迁位 + 拆 `goose` 特性** | `drivers/ng-driver-iec61850` | 物理隔离 22.2k LOC；`goose` 特性采用 Linux 纯 Rust `AF_PACKET`（零 `libpcap` C 依赖），支持按需关闭 L2 RawSocket 仅编 MMS |
| 41 | `ng-driver-dnp3` | [ng-gateway-southward/dnp3/Cargo.toml](../../../ng-gateway-southward/dnp3/Cargo.toml#L1-L47) | 5,557 | **转纯 `rlib` 迁位** | `drivers/ng-driver-dnp3` | 物理隔离重型 `dnp3` 协议栈与 `tokio-serial`，接入 `driver-dnp3` |
| 42 | `ng-driver-ethernet-ip` | [ng-gateway-southward/ethernet-ip/Cargo.toml](../../../ng-gateway-southward/ethernet-ip/Cargo.toml#L1-L45) | 4,875 | **转纯 `rlib` 迁位** | `drivers/ng-driver-ethernet-ip` | 物理隔离 `rust-ethernet-ip` 依赖族，接入 `driver-ethernet-ip` |
| 43 | `ng-driver-opcua` | [ng-gateway-southward/opcua/Cargo.toml](../../../ng-gateway-southward/opcua/Cargo.toml#L1-L54) | 10,449 | **转纯 `rlib` 迁位** | `drivers/ng-driver-opcua` | 删 `plugin-runtime`/`runtime` 依赖，物理隔离 `async-opcua-client` 族，接入 `driver-opcua` |
| 44 | `ng-plugin-thingsboard` | [ng-gateway-northward/thingsboard/Cargo.toml](../../../ng-gateway-northward/thingsboard/Cargo.toml#L1-L55) | 12,668 | **转纯 `rlib` 迁位** | `plugins/ng-plugin-thingsboard` | 删 `cdylib`/`plugin-runtime`/`runtime`，物理隔离 `rumqttc-v4-next` + `reqwest` |
| 45 | `ng-plugin-opcua-server` | [ng-gateway-northward/opcua-server/Cargo.toml](../../../ng-gateway-northward/opcua-server/Cargo.toml#L1-L53) | 8,966 | **转纯 `rlib` 迁位** | `plugins/ng-plugin-opcua-server` | 物理隔离 **710,084 LOC `async-opcua-core-namespace`**，不选 `plugin-opcua-server` 即零编译代价 |
| 46 | `ng-plugin-pulsar` | [ng-gateway-northward/pulsar/Cargo.toml](../../../ng-gateway-northward/pulsar/Cargo.toml#L1-L44) | 5,739 | **转纯 `rlib` 迁位** | `plugins/ng-plugin-pulsar` | 删 `cdylib`/`plugin-runtime`/`runtime`，启用 `ng-gateway-spi/northward-codec`，隔离 `pulsar` |
| 47 | `ng-plugin-kafka` | [ng-gateway-northward/kafka/Cargo.toml](../../../ng-gateway-northward/kafka/Cargo.toml#L1-L39) | 4,743 | **转纯 `rlib` 迁位** | `plugins/ng-plugin-kafka` | 启用 `ng-gateway-spi/northward-codec`；物理隔离 `rdkafka` + CMake + OpenSSL/Cyrus SASL |
| 48 | `ng-gateway-xtask` | [ng-gateway-xtask/Cargo.toml](../../../ng-gateway-xtask/Cargo.toml) | 130,526 | **裁撤 96%+ 重写** | `crates/ng-gateway-xtask`（~3.5k LOC） | 删除 `architecture/`(24.7k)、`semantic/`(HIR)、`verify/`(90.9k)、`sdk/`(9.0k)，回归轻量开发脚本 |
| 49 | `ng-gateway-verification-peer` | [ng-gateway-xtask/peers/Cargo.toml](../../../ng-gateway-xtask/peers/Cargo.toml) | 11,876 | **彻底删除** | 无（改标准集成测试与 Docker Compose 模拟器） | 仅为重型 `xtask verify` 自建的伪造伴生进程，随 `verify/` 一并清除 |
| 50 | `ng-gateway-bench` | [ng-gateway-bench/Cargo.toml](../../../ng-gateway-bench/Cargo.toml) | 4,045 | **移出主 Workspace** | `benches/`（放入根 `[workspace].exclude`） | 防止拉入 `modbus`+`opcua`+`rust_xlsxwriter` 拖慢日常 `cargo check --workspace` |
| 51 | `ng-gateway-test-support` | [tests/support/Cargo.toml](../../../tests/support/Cargo.toml) | 1,485 | **拆解为 `test-util` 特性** | `ng-gateway-storage` (`test-util`) + `ng-gateway-core` (`test-util`) | 对标 Tokio/RisingWave 范式，删 `native_budget`/`native_logging` 废弃测试桩 |
| 52 | `ng-gateway-device-label` | [device-label/Cargo.toml](../../../deploy/linux/scripts/factory/device-label/Cargo.toml) | 507 | **移出主 Workspace** | 保留原路径，放入根 `[workspace].exclude` | 零内部依赖的纯产线贴标机 CLI，不应挂入主网关 Workspace |
| *53–62* | `third-party/async-opcua-*`（10 个） | [Cargo.toml](../../../Cargo.toml#L54-L63) | 949,331 | **彻底移出 Workspace Members** | 回归上游 `crates.io`；仅极少数业务必需修复（如 `SecurityMode=None` null nonce / 外部 Endpoint 广告）作为精简 `[patch.crates-io]` 且放入 `exclude` | 废止 `ByteBudget` 后不再需要把 95 万行第三方代码并入主工作区成员表 |
| *新 1* | *(原 `core/src/network/`)* | [ng-gateway-core/src/network](../../../ng-gateway-core/src/network/platform/linux.rs#L1-L4561) | *19,164* | **拆分独立进程** | `crates/ng-netd`（第 10 核心 Crate） | 解除主网关对 `zbus`/`objc2`/NetworkManager/`CAP_NET_ADMIN` 绑定 |
| *新 2* | *(原 `xsd`+`eng`+`core/eng`)* | [ng-gateway-core/src/engineering](../../../ng-gateway-core/src/lib.rs#L12) | *17,067* | **合并独立 CLI** | `crates/ng-iec61850-lint`（第 11 核心 Crate） | 解除主网关对 `xsd-schema`/自派生子进程模式与 37k `ng-proto-iec61850` 绑定 |
| *新 3* | *(取代旧外部 `sdk`+`plugin-wire`)* | — | *~2,500* | **全新构建** | `crates/ng-gateway-plugin-sdk`（第 4 核心 Crate，**唯一 `publish = true`**） | 全新零私有依赖 gRPC-over-UDS 外部插件 SDK |

**最终精确计数校验**：12 核心（`types`, `macros`, `spi`, `plugin-sdk`, `common`, `storage`, `core`, `web`, `bin`, `ng-netd`, `ng-iec61850-lint`, `xtask`）+ 6 协议 + 10 南向驱动 + 4 北向插件 = **32 个首方 Crate（精确匹配锁定指标）**。

---

### 1.3 新 Workspace 单向无环依赖 DAG 与关键路径对比

```mermaid
flowchart TD
    subgraph L0["Layer 0：零内部依赖叶子底座（首波 100% 并行起跑）"]
        TYPES["ng-gateway-types<br/>~6k LOC · NGValue/时钟/分层错误"]
        MACROS["ng-gateway-macros<br/>~1.2k LOC · proc-macro=true<br/>#[derive(DriverMetadata)]"]
        PSDK["ng-gateway-plugin-sdk<br/>~2.5k LOC · 唯一 publish=true<br/>gRPC-over-UDS + .proto"]
        PROTOS["protocols/ (6 个纯 Sans-IO 协议库)<br/>iec61850 · iec104 · s7 · mc · dlt645 · cjt188<br/>publish=false · 零 unsafe · 零内部依赖"]
    end

    subgraph L1["Layer 1：内置静态扩展 SPI"]
        SPI["ng-gateway-spi<br/>~7.5k LOC · 统一 RPITIT SPI + ChannelRuntimeHandle<br/>重导出 DriverMetadata · features: transport/pki/northward-codec"]
    end

    subgraph L2["Layer 2：基础设施 + 14 路并行连接器（全并行编译）"]
        COMMON["ng-gateway-common<br/>~8k LOC · Settings/Metrics/RBAC/13 Ports"]
        STORAGE["ng-gateway-storage<br/>~20k LOC · SQLite WAL+FULL + sea-orm-migration"]
        DRIVERS["drivers/ (10 个南向驱动 rlib)<br/>modbus · s7 · mc · dlt645 · cjt188<br/>iec104 · iec61850(goose可选) · dnp3 · ethernet-ip · opcua"]
        PLUGINS["plugins/ (4 个北向插件 rlib)<br/>thingsboard · opcua-server · pulsar · kafka"]
    end

    subgraph L3["Layer 3：核心引擎与 Axum Web（全并行编译，零驱动依赖）"]
        CORE["ng-gateway-core<br/>~38k LOC · 采集/控制/调度/UDS 插件宿主<br/>仅依赖 dyn ChannelRuntimeHandle"]
        WEB["ng-gateway-web<br/>~28k LOC · Axum 0.8 + Hyper 1.x<br/>RFC 9457 · utoipa · garde · Excel · rust-embed UI"]
    end

    subgraph L4["Layer 4：最终可执行程序与开发工具"]
        BIN["ng-gateway-bin<br/>~2k LOC · 合并 app+bin + Feature 静态裁剪矩阵<br/>构造 MonomorphizedDriverRunner 注入 core"]
        NETD["ng-netd<br/>~10k LOC · 独立 Linux 网络守护进程"]
        LINT["ng-iec61850-lint<br/>~8k LOC · 独立离线 SCL/XSD 校验 CLI"]
        XTASK["ng-gateway-xtask<br/>~4.6k LOC · 构建/UI/OpenAPI/打包/对端编排"]
    end

    TYPES --> SPI
    MACROS --> SPI
    TYPES --> COMMON
    TYPES --> STORAGE
    SPI --> COMMON
    SPI --> DRIVERS
    SPI --> PLUGINS
    PROTOS --> DRIVERS

    COMMON --> CORE
    STORAGE --> CORE
    SPI --> CORE
    PSDK -->|"feature = host"| CORE

    COMMON --> WEB
    SPI -->|"feature = pki"| WEB

    CORE --> BIN
    WEB --> BIN
    STORAGE --> BIN
    COMMON --> BIN
    DRIVERS -. "Cargo Feature 按需静态链接" .-> BIN
    PLUGINS -. "Cargo Feature 按需静态链接" .-> BIN

    TYPES --> NETD
    PROTOS --> LINT
    TYPES --> LINT
```

**编译关键路径对比**：
- **旧拓扑**：`error → models → sdk(45.7k) → domain(35.3k) → storage → repository(53.7k) → core(92.3k) → app → bin` = **9–10 跳全串行，累计 238,689 `src/` LOC**。
- **新拓扑**：
  - 关键路径 A：`types(6k) → spi(7.5k) → common(8k) → core(38k) → bin(2k)` = **5 跳，~61.5k LOC（-74.2%）**；
  - 关键路径 B：`types(6k) → storage(20k) → core(38k) → bin(2k)` = **4 跳，~66.0k LOC（-72.3%）**；
  - 并行红利：`web(28k)` 与 `core(38k)` 及全部 14 个驱动/插件零互依、全并行；修改任意驱动仅重编 3–22k LOC 单 Crate + 2k `bin` 链接。

---

### 1.4 完整新根 `Cargo.toml`（生产可落盘模板）

> 严格执行：`resolver = "3"`、`edition = "2024"`、`publish = false`（仅 `ng-gateway-plugin-sdk` 覆写 `publish = true`）、完整现代 `[workspace.lints]`、统一并发栈、Release Profile 切至 **`opt-level = 3` + `panic = "unwind"` + LTO**。

```toml
[workspace]
resolver = "3"
members = [
  # ── 12 Core Platform / Application / Tool Crates ──────────────────────────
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

  # ── 6 Pure Sans-IO Industrial Protocol Crates (publish = false) ───────────
  "protocols/ng-proto-iec61850",
  "protocols/ng-proto-iec104",
  "protocols/ng-proto-s7",
  "protocols/ng-proto-mc",
  "protocols/ng-proto-dlt645",
  "protocols/ng-proto-cjt188",

  # ── 10 Built-in Southward Driver Crates (rlib, publish = false) ───────────
  "drivers/ng-driver-modbus",
  "drivers/ng-driver-s7",
  "drivers/ng-driver-mc",
  "drivers/ng-driver-dlt645",
  "drivers/ng-driver-cjt188",
  "drivers/ng-driver-iec104",
  "drivers/ng-driver-iec61850",
  "drivers/ng-driver-dnp3",
  "drivers/ng-driver-ethernet-ip",
  "drivers/ng-driver-opcua",

  # ── 4 Built-in Northward Plugin Crates (rlib, publish = false) ────────────
  "plugins/ng-plugin-thingsboard",
  "plugins/ng-plugin-opcua-server",
  "plugins/ng-plugin-pulsar",
  "plugins/ng-plugin-kafka",
]

# Daily `cargo check` / `cargo build` targets the primary gateway binary by default.
default-members = ["crates/ng-gateway-bin"]

exclude = [
  "benches",
  "deploy/linux/scripts/factory/device-label",
  "third-party",
]

[workspace.package]
authors = ["shiyuecamus <shiyuecamus@gmail.com>"]
edition = "2024"
license = "Apache-2.0"
publish = false
repository = "https://github.com/shiyuecamus/ng-gateway"
version = "1.0.0-alpha.1"
# Keep in sync with `rust-toolchain.toml`, `clippy.toml`, and Dockerfiles.
# Combined with `resolver = "3"`, Cargo enables MSRV-aware dependency resolution.
rust-version = "1.99.1"

# ═══════════════════════════════════════════════════════════════════════════
# Workspace Lints — Modern Compiler & Clippy Guardrails (replaces RS001–RS008)
# Every member crate MUST declare `[lints] workspace = true`.
# ═══════════════════════════════════════════════════════════════════════════
[workspace.lints.rust]
unexpected_cfgs = { level = "deny", check-cfg = ["cfg(ng_measurement)"] }
unsafe_op_in_unsafe_fn = "deny"
unfulfilled_lint_expectations = "deny"
unreachable_pub = "warn"
unused_macro_rules = "deny"
rust_2024_compatibility = { level = "deny", priority = -1 }

[workspace.lints.clippy]
# 1. Correctness & soundness baseline
correctness = { level = "deny", priority = -1 }
suspicious = { level = "deny", priority = -1 }
perf = { level = "warn", priority = -1 }
undocumented_unsafe_blocks = "deny"
multiple_unsafe_ops_per_block = "deny"

# 2. Production zero-panic discipline
# Test code is exempted via `allow-unwrap-in-tests = true` in `clippy.toml`.
unwrap_used = "deny"
expect_used = "deny"
panic = "deny"
todo = "deny"
unimplemented = "deny"
dbg_macro = "deny"
indexing_slicing = "warn"

# 3. Async & concurrency deadlock/footprint guards
await_holding_lock = "deny"
await_holding_refcell_ref = "deny"
large_futures = "warn"
mutex_atomic = "warn"

# 4. RFC 2383 explicit lint expectations (replaces blanket ban RS006)
allow_attributes = "deny"
allow_attributes_without_reason = "deny"

# 5. Clean API & complexity guardrails (thresholds tuned in `clippy.toml`)
disallowed_types = "deny"
disallowed_methods = "deny"
clone_on_ref_ptr = "warn"
needless_pass_by_value = "warn"
too_many_lines = "warn"
cognitive_complexity = "warn"
wildcard_imports = "deny"

# ═══════════════════════════════════════════════════════════════════════════
# Workspace Dependencies — Single Source of Truth (2026 Verified Versions)
# Removed: actix-*, http 0.2, libloading, maitake-sync, futures-intrusive,
#          once_cell, downcast-rs, cap-std, brotli, miniz_oxide, zstd-sys,
#          validator, prometheus, bcrypt, jmespath, zip.
# ═══════════════════════════════════════════════════════════════════════════
[workspace.dependencies]
# ── Internal Core Crates ───────────────────────────────────────────────────
ng-gateway-types      = { path = "crates/ng-gateway-types" }
ng-gateway-macros     = { path = "crates/ng-gateway-macros" }
ng-gateway-spi        = { path = "crates/ng-gateway-spi" }
ng-gateway-plugin-sdk = { path = "crates/ng-gateway-plugin-sdk" }
ng-gateway-common     = { path = "crates/ng-gateway-common" }
ng-gateway-storage    = { path = "crates/ng-gateway-storage" }
ng-gateway-core       = { path = "crates/ng-gateway-core" }
ng-gateway-web        = { path = "crates/ng-gateway-web" }

# ── Internal Protocol Crates ───────────────────────────────────────────────
ng-proto-iec61850 = { path = "protocols/ng-proto-iec61850" }
ng-proto-iec104   = { path = "protocols/ng-proto-iec104" }
ng-proto-s7       = { path = "protocols/ng-proto-s7" }
ng-proto-mc       = { path = "protocols/ng-proto-mc" }
ng-proto-dlt645   = { path = "protocols/ng-proto-dlt645" }
ng-proto-cjt188   = { path = "protocols/ng-proto-cjt188" }

# ── Internal Drivers & Plugins (linked only by ng-gateway-bin features) ────
ng-driver-modbus        = { path = "drivers/ng-driver-modbus" }
ng-driver-s7            = { path = "drivers/ng-driver-s7" }
ng-driver-mc            = { path = "drivers/ng-driver-mc" }
ng-driver-dlt645        = { path = "drivers/ng-driver-dlt645" }
ng-driver-cjt188        = { path = "drivers/ng-driver-cjt188" }
ng-driver-iec104        = { path = "drivers/ng-driver-iec104" }
ng-driver-iec61850      = { path = "drivers/ng-driver-iec61850" }
ng-driver-dnp3          = { path = "drivers/ng-driver-dnp3" }
ng-driver-ethernet-ip   = { path = "drivers/ng-driver-ethernet-ip" }
ng-driver-opcua         = { path = "drivers/ng-driver-opcua" }
ng-plugin-thingsboard   = { path = "plugins/ng-plugin-thingsboard" }
ng-plugin-opcua-server  = { path = "plugins/ng-plugin-opcua-server" }
ng-plugin-pulsar        = { path = "plugins/ng-plugin-pulsar" }
ng-plugin-kafka         = { path = "plugins/ng-plugin-kafka" }

# ── Async Runtime & Unified Concurrency Primitives ─────────────────────────
# Explicit minimal features only — NEVER enable `full` or `tracing` (aligned with Doc 07).
tokio        = { version = "1.55.1", default-features = false, features = ["rt-multi-thread", "macros", "net", "time", "sync", "io-util", "signal", "fs", "process"] }
tokio-util   = { version = "0.7.20", features = ["rt", "io", "codec"] }
tokio-stream = "0.1.19"
futures-util = "0.3.34"
parking_lot  = "0.12.5"
# NEVER enable `rwlock-strategy` (pulls unstable `internal-test-strategies` unsuitable for production).
arc-swap     = "1.9.3"
dashmap      = "6.2.1"
pin-project-lite = "0.2.19"

# ── Web (Axum 0.8 + Hyper 1.x + Tower + OpenAPI) & gRPC (Tonic 0.14) ───────
axum              = { version = "0.8.9", features = ["ws", "multipart", "macros"] }
axum-extra        = { version = "0.12.7", features = ["typed-header"] }
hyper             = { version = "1.13", features = ["server", "http1", "http2"] }
hyper-util        = { version = "0.1", features = ["tokio", "server-auto", "service"] }
http              = "1"
tower             = { version = "0.5", features = ["limit", "timeout", "util"] }
tower-http        = { version = "0.7.1", features = ["compression-gzip", "compression-zstd", "compression-br", "cors", "fs", "trace", "limit", "request-id", "set-header", "timeout"] }
utoipa            = { version = "6.0.0", features = ["axum_extras", "chrono", "uuid", "non_strict_integers"] }
utoipa-axum       = "0.3.0"
utoipa-scalar     = { version = "0.4.0", features = ["axum"] }
garde             = { version = "0.23.0", features = ["derive"] }
governor          = "0.10.4"
tower_governor    = "0.8.0"
# Tonic 0.14 decoupled prost encoding into standalone `tonic-prost` / `tonic-prost-build`.
tonic             = { version = "0.14.11", default-features = false, features = ["codegen", "transport", "router"] }
tonic-prost       = "0.14"
tonic-prost-build = "0.14"
prost             = "0.14.4"
prost-types       = "0.14.4"
rust-embed        = { version = "8.13.0", default-features = false, features = ["debug-embed", "deterministic-timestamps", "interpolate-folder-path"] }
mime_guess        = { version = "2.0.5", default-features = false }

# ── Storage (SQLite WAL+FULL + SeaORM + Standard Migrations) ───────────────
sea-orm           = { version = "2.0.4", default-features = false, features = ["macros", "runtime-tokio", "sqlx-sqlite", "with-chrono", "with-json", "with-uuid", "sqlite-use-returning-for-3_35"] }
# Pure SQLite does not need `runtime-tokio-rustls`; use lean `runtime-tokio`.
sea-orm-migration = { version = "2.0.4", default-features = false, features = ["runtime-tokio", "sqlx-sqlite"] }
sea-query         = { version = "1.0.2", default-features = false, features = ["derive", "backend-sqlite", "itoa"] }

# ── Serialization, Error, Observability, Security, Diagnostics ─────────────
bytes              = { version = "1.12.1", features = ["serde"] }
byteorder          = "1.5.0"
serde              = { version = "1.0.229", features = ["derive"] }
serde_json         = "1.0.154"
serde_repr         = "0.1.21"
serde_with         = "3.24.0"
thiserror          = "2.0.21"
anyhow             = "1.0.104"
tracing            = "0.1.44"
tracing-subscriber = "0.3.23"
tracing-appender   = "0.2.5"
prometheus-client  = "0.26.0"
clap               = { version = "4.6.7", features = ["derive", "env"] }
config             = { version = "0.15.27", default-features = false, features = ["toml"] }
chrono             = "0.4.45"
uuid               = { version = "1.28.0", features = ["v4", "serde"] }
url                = { version = "2.5.8", features = ["serde"] }
jsonwebtoken       = { version = "11.1.0", default-features = false, features = ["aws_lc_rs"] }
rustls             = { version = "0.23.46", default-features = false, features = ["std", "tls12", "logging", "aws_lc_rs", "prefer-post-quantum"] }
rustls-pki-types   = { version = "1.15.1", default-features = false }
tokio-rustls       = "0.26.6"
rcgen              = { version = "0.14.10", default-features = false, features = ["aws_lc_rs", "pem", "x509-parser"] }
x509-parser        = "0.18.1"
pem-rfc7468        = { version = "1.0.0", default-features = false }
zeroize            = "1.9.1"
argon2             = { version = "0.6.0", features = ["password-hash"] }
sha2               = "0.11.1"
hex                = "0.4.3"
base64             = "0.23.1"
rand               = "0.10.3"
sysinfo            = "0.39.6"
socket2            = "0.6.5"
zbus               = { version = "6.0.0", default-features = false, features = ["tokio"] }
xsd-schema         = { version = "0.4.1", default-features = false, features = ["xsd11"] }
quick-xml          = { version = "0.42.0", default-features = false }
bitfield-struct    = "0.13.0"
num_enum           = { version = "0.7.6", default-features = false }
jaq-core           = { version = "3.1.2", default-features = false }
jaq-std            = { version = "3.0.4", default-features = false }
jaq-json           = { version = "2.0.3", default-features = false, features = ["serde_json"] }
calamine           = "0.26"
rust_xlsxwriter    = "0.100.0"
async_zip          = { version = "0.0.19", features = ["tokio", "deflate"] }
pcap-file          = "3.0.0"
zstd               = "0.13"
reqwest            = { version = "0.13.5", default-features = false, features = ["json", "rustls", "stream", "http2", "charset", "system-proxy"] }
tokio-modbus       = { version = "0.17.0", default-features = false, features = ["tcp", "rtu"] }
tokio-serial       = "5.5.0"
rumqttc-v4-next    = { version = "0.34.0", features = ["use-rustls"] }
async-opcua-client = "0.20.1"
async-opcua-core   = "0.20.1"
async-opcua-crypto = "0.20.1"
async-opcua-nodes  = "0.20.1"
async-opcua-server = "0.20.1"
async-opcua-types  = "0.20.1"
tikv-jemallocator  = { version = "0.7.0", features = ["unprefixed_malloc_on_supported_platforms"] }
tempfile           = "3.27.0"
# Retained strictly for cold dyn-compatible control-plane edges (e.g. `ChannelRuntimeHandle`); zero uses on hot loops.
async-trait        = "0.1.92"

# ═══════════════════════════════════════════════════════════════════════════
# Cargo Build Profiles — Dev Fast Iteration + Release Peak Throughput & Isolation
# ═══════════════════════════════════════════════════════════════════════════
[profile.dev]
opt-level = 0
debug = "line-tables-only"
incremental = true
split-debuginfo = "unpacked"

[profile.dev.package."*"]
opt-level = 2
debug = false

[profile.dev.build-override]
opt-level = 3

[profile.release]
# Peak throughput: enables aggressive auto-vectorization & cross-crate inlining
# for hot protocol codecs (BER/ASN.1, S7, IEC104, Modbus) and telemetry pipelines.
# Static linking already removes 14x duplicate cdylib std/tokio footprints (-40–60% pkg size).
opt-level = 3
# Fault containment: allows Tokio task boundaries & supervision loops to isolate an
# unexpected panic in one channel/request without aborting the entire gateway process.
panic = "unwind"
# Full LTO + single codegen unit for maximum cross-crate optimization in official releases.
lto = true
codegen-units = 1
strip = "symbols"
debug = false
incremental = false

[profile.release.build-override]
opt-level = 3
codegen-units = 16

# Fast CI / staging release profile (inherits O3 + unwind, uses Thin LTO for ~3x faster links).
[profile.release-ci]
inherits = "release"
lto = "thin"
codegen-units = 16
```

> **关于 `panic = "unwind"` 与 `opt-level = 3` 的关键工程论证**：
> 1. **为何切换 `opt-level = 3`**：旧版为压缩 14 个重复打包 `tokio`/`serde` 的 `cdylib` 体积，被迫在 [Cargo.toml](../../../Cargo.toml#L604) 选用 `opt-level = "s"`，牺牲了循环展开与 SIMD 自动向量化。改为单二进制静态编译后，总安装包体积已天然下降 **40–60%**，此时切回 `opt-level = 3` 可使 BER/ASN.1、IEC 104、S7、Modbus 帧解码及点位微批热路径获得最优吞吐。
> 2. **为何切换 `panic = "unwind"`**：工业边缘网关常同时接入数十个异构 PLC 通道。旧版 `panic = 'abort'` 使任意孤立路径的一处意外 panic（如 [cors.rs](../../../ng-gateway-web/src/middleware/cors.rs#L21) 漏洞）都会瞬间击杀整机进程，导致全厂采集失联。切换 `panic = "unwind"` 后，Tokio 调度器可将单个任务 panic 严格隔离在对应 `JoinHandle` 内，由监督循环捕获 `JoinError::is_panic()`、打印结构化诊断并重启单通道，**绝不波及其他健康设备**。

---

### 1.5 `ng-gateway-bin` 完整 Cargo Feature 裁剪矩阵与静态注册表

#### 1.5.1 `crates/ng-gateway-bin/Cargo.toml` 完整定义

```toml
[package]
name = "ng-gateway-bin"
version.workspace = true
edition.workspace = true
rust-version.workspace = true
license.workspace = true
publish = false

[lib]
name = "ng_gateway_bin"
path = "src/lib.rs"

[[bin]]
name = "ng-gateway"
path = "src/main.rs"

[features]
# Default official release: all 14 built-in connectors + embedded UI + external UDS plugins + Prometheus.
default = ["preset-full", "external-plugins", "metrics-prometheus"]

# ── 1. Scenario-based Presets ──────────────────────────────────────────────
# Bare-metal minimal core (zero built-in drivers/plugins; compose with external UDS plugins or cherry-pick).
preset-minimal = []

# Discrete manufacturing / factory PLC line (100% pure Rust, ZERO C/C++/libpcap/OpenSSL toolchain!).
preset-factory-plc = [
  "driver-modbus",
  "driver-s7",
  "driver-mc",
  "driver-ethernet-ip",
  "plugin-thingsboard",
]

# Power substation / energy SCADA (IEC 61850 MMS+GOOSE, IEC 104, DNP3, Modbus, OPC UA Server).
preset-power-substation = [
  "driver-iec61850-goose",
  "driver-iec104",
  "driver-dnp3",
  "driver-modbus",
  "plugin-opcua-server",
]

# Power substation without L2 GOOSE raw-socket feature (MMS-only IEC 61850 + IEC 104 + DNP3).
# Note: Even with `driver-iec61850-goose` enabled, Linux GOOSE uses pure Rust `AF_PACKET` (ZERO `libpcap`).
preset-power-mms-only = [
  "driver-iec61850",
  "driver-iec104",
  "driver-dnp3",
  "driver-modbus",
  "plugin-opcua-server",
]

# Smart utility metering box (ultra-lightweight ARM32/ARM64 edge gateway, 100% pure Rust).
preset-smart-meter = [
  "driver-dlt645",
  "driver-cjt188",
  "driver-modbus",
  "plugin-thingsboard",
]

# Full commercial distribution (Docker / DEB / RPM / Homebrew default).
preset-full = [
  "all-drivers",
  "all-plugins",
  "ui-embedded",
]

all-drivers = [
  "driver-modbus",
  "driver-s7",
  "driver-mc",
  "driver-dlt645",
  "driver-cjt188",
  "driver-iec104",
  "driver-iec61850-goose",
  "driver-dnp3",
  "driver-ethernet-ip",
  "driver-opcua",
]

all-plugins = [
  "plugin-thingsboard",
  "plugin-opcua-server",
  "plugin-pulsar",
  "plugin-kafka",
]

# ── 2. 10 Atomic Southward Driver Features (+ GOOSE sub-feature) ───────────
driver-modbus         = ["dep:ng-driver-modbus"]
driver-s7             = ["dep:ng-driver-s7"]
driver-mc             = ["dep:ng-driver-mc"]
driver-dlt645         = ["dep:ng-driver-dlt645"]
driver-cjt188         = ["dep:ng-driver-cjt188"]
driver-iec104         = ["dep:ng-driver-iec104"]
driver-iec61850       = ["dep:ng-driver-iec61850"]
driver-iec61850-goose = ["driver-iec61850", "ng-driver-iec61850/goose"]
driver-dnp3           = ["dep:ng-driver-dnp3"]
driver-ethernet-ip    = ["dep:ng-driver-ethernet-ip"]
driver-opcua          = ["dep:ng-driver-opcua"]

# ── 3. 4 Atomic Northward Plugin Features ──────────────────────────────────
plugin-thingsboard  = ["dep:ng-plugin-thingsboard"]
plugin-opcua-server = ["dep:ng-plugin-opcua-server"]
plugin-pulsar       = ["dep:ng-plugin-pulsar"]
plugin-kafka        = ["dep:ng-plugin-kafka"]

# ── 4. Cross-cutting Platform Capabilities ─────────────────────────────────
ui-embedded        = ["ng-gateway-web/ui-embedded"]
external-plugins   = ["ng-gateway-core/external-plugins"]
metrics-prometheus = ["ng-gateway-common/metrics-prometheus"]

[dependencies]
ng-gateway-types.workspace   = true
ng-gateway-spi.workspace     = true
ng-gateway-common.workspace  = true
ng-gateway-storage.workspace = true
ng-gateway-core.workspace    = true
ng-gateway-web.workspace     = true
anyhow.workspace             = true
clap.workspace               = true
tokio.workspace              = true
tracing.workspace            = true

# Optional built-in southward drivers (zero compile cost when disabled)
ng-driver-modbus      = { workspace = true, optional = true }
ng-driver-s7          = { workspace = true, optional = true }
ng-driver-mc          = { workspace = true, optional = true }
ng-driver-dlt645      = { workspace = true, optional = true }
ng-driver-cjt188      = { workspace = true, optional = true }
ng-driver-iec104      = { workspace = true, optional = true }
ng-driver-iec61850    = { workspace = true, optional = true }
ng-driver-dnp3        = { workspace = true, optional = true }
ng-driver-ethernet-ip = { workspace = true, optional = true }
ng-driver-opcua       = { workspace = true, optional = true }

# Optional built-in northward plugins (zero compile cost when disabled)
ng-plugin-thingsboard  = { workspace = true, optional = true }
ng-plugin-opcua-server = { workspace = true, optional = true }
ng-plugin-pulsar       = { workspace = true, optional = true }
ng-plugin-kafka        = { workspace = true, optional = true }

[target.'cfg(target_os = "linux")'.dependencies]
tikv-jemallocator.workspace = true

[lints]
workspace = true
```

#### 1.5.2 裁剪矩阵收益与 `crates/ng-gateway-bin/src/registry.rs` 静态装配

| 构建预设命令 | 编入连接器 | 彻底跳过的重型依赖 | 系统 C 依赖需求 | 相对全量收益 |
| :--- | :--- | :--- | :--- | :--- |
| `--no-default-features --features "preset-minimal,external-plugins"` | 0 内置 + UDS 外部插件 | 全部 14 驱动/插件、6 协议、OPC UA(950k)、`rdkafka` | **无（纯 Rust）** | 编译快 **~80%**，体积 **-70%+** |
| `--no-default-features --features "preset-smart-meter"` | `dlt645`, `cjt188`, `modbus`, `thingsboard` | `async-opcua`(950k)、`rdkafka`、`dnp3`、`pulsar`、`iec61850`(37k) | **无（纯 Rust）** | 编译快 **~65–75%**，体积 **-55–65%** |
| `--no-default-features --features "preset-factory-plc,ui-embedded"` | `modbus`, `s7`, `mc`, `ethernet-ip`, `thingsboard` + UI | `async-opcua`(950k)、`rdkafka`、`dnp3`、`pulsar`、`iec61850` | **无（纯 Rust）** | 编译快 **~60%**，体积 **-50%** |
| `--no-default-features --features "preset-power-mms-only"` | `iec61850`(仅 MMS), `iec104`, `dnp3`, `modbus`, `opcua-server` | `goose` L2 RawSocket、`rdkafka`、`pulsar`、`ethernet-ip` | **零 `libpcap` / 零 `librdkafka`** | 零 `CAP_NET_RAW` 需求，极简 MMS 电力部署 |
| `--features "preset-full"`（默认） | 全部 14 内置 + UDS + UI | 无 | 仅 `kafka` 需 CMake/SASL（`goose` 已切换 Linux 纯 Rust `AF_PACKET`，**零 `libpcap`**） | 相对旧 14×`cdylib` 安装包总体积仍降 **40–60%** |

```rust
// crates/ng-gateway-bin/src/registry.rs
use ng_gateway_core::registry::{BuiltinRegistries, StaticDriverRegistry, StaticPluginRegistry};

/// Assemble all compile-time enabled built-in southward drivers and northward plugins.
/// Replaces the 10,744-LOC `ng-gateway-native` dlopen/C-ABI loader with zero `unsafe`.
pub fn build_builtin_registries() -> BuiltinRegistries {
    let mut drivers = StaticDriverRegistry::new();

    #[cfg(feature = "driver-modbus")]
    drivers.register(ng_driver_modbus::factory());
    #[cfg(feature = "driver-s7")]
    drivers.register(ng_driver_s7::factory());
    #[cfg(feature = "driver-mc")]
    drivers.register(ng_driver_mc::factory());
    #[cfg(feature = "driver-dlt645")]
    drivers.register(ng_driver_dlt645::factory());
    #[cfg(feature = "driver-cjt188")]
    drivers.register(ng_driver_cjt188::factory());
    #[cfg(feature = "driver-iec104")]
    drivers.register(ng_driver_iec104::factory());
    #[cfg(feature = "driver-iec61850")]
    drivers.register(ng_driver_iec61850::factory());
    #[cfg(feature = "driver-dnp3")]
    drivers.register(ng_driver_dnp3::factory());
    #[cfg(feature = "driver-ethernet-ip")]
    drivers.register(ng_driver_ethernet_ip::factory());
    #[cfg(feature = "driver-opcua")]
    drivers.register(ng_driver_opcua::factory());

    let mut plugins = StaticPluginRegistry::new();

    #[cfg(feature = "plugin-thingsboard")]
    plugins.register(ng_plugin_thingsboard::factory());
    #[cfg(feature = "plugin-opcua-server")]
    plugins.register(ng_plugin_opcua_server::factory());
    #[cfg(feature = "plugin-pulsar")]
    plugins.register(ng_plugin_pulsar::factory());
    #[cfg(feature = "plugin-kafka")]
    plugins.register(ng_plugin_kafka::factory());

    BuiltinRegistries::new(drivers, plugins)
}
```

---

## 第 2 章：Rust 2024 Edition + `resolver = "3"` 升级迁移指南

### 2.1 全仓统一继承 `edition.workspace = true` 与 `lints.workspace = true`

静态扫描发现，尽管根清单已提供 `[workspace.package]`，当前仍有 **16 个首方 Crate 硬编码 `edition = "2021"`**：
- **9 个南向驱动**：`modbus`, `s7`, `mc`, `dlt645`, `cjt188`, `iec104`, `dnp3`, `ethernet-ip`, `opcua`（仅 `iec61850` 继承了 workspace）；
- **4 个北向插件**：`thingsboard`, `opcua-server`, `pulsar`, `kafka`；
- **3 个平台/工具包**：`ng-gateway-sdk`（解体）, `ng-gateway-xtask`（重写）, `ng-gateway-bench`（移出主工作区）。

**刚性收口规则**：
1. 全部 **32 个首方 Crate** 的 `Cargo.toml` 必须统一声明：
   ```toml
   [package]
   edition.workspace = true
   rust-version.workspace = true
   license.workspace = true

   [lints]
   workspace = true
   ```
2. `crates/ng-gateway-plugin-sdk/Cargo.toml` 仅额外显式声明独立 `version = "0.1.0"` 与 `publish = true`（确保 `cargo publish` 元数据自包含），其余 31 个 Crate 全部继承 `publish.workspace = true`（即 `false`）。
3. 根目录 [.rustfmt.toml](../../../.rustfmt.toml#L1-L3) 同步切至 `edition = "2024"`。

### 2.2 激活 `resolver = "3"`（修复 MSRV-Aware 解析失效）

当前根 [Cargo.toml](../../../Cargo.toml#L88) 仍为 `resolver = "2"`，却在 [L112-L115](../../../Cargo.toml#L112-L115) 注释声称声明 `rust-version` 启用了 Cargo MSRV-aware 解析器——这是一个静默配置漂移（Cargo 仅在 `resolver = "3"` 下自动开启 MSRV-aware 解析）。

升级 `resolver = "3"` 后：
- `cargo update` 将自动过滤掉 `rust-version > 1.99.1` 的传递依赖，防止 CI 意外升级破坏工具链锁定；
- 在 `.cargo/config.toml` 中无需再维护额外 `incompatible-rust-versions` 覆盖项；
- 配合 `rust-toolchain.toml`（`1.99.1`）、`Cargo.toml`（`rust-version = "1.99.1"`）与 `clippy.toml`（`msrv = "1.99.1"`）构成三点锁定的工具链唯一真源。

### 2.3 Rust 2024 破坏性变更逐项本仓实测影响与改造方案

基于对全仓首方 `.rs` 源码的静态扫描，下表逐项列出 Rust 2024 全部破坏性变更在本仓的实际命中点与精确改造策略：

| # | Rust 2024 变更项 | 本仓实测命中点（精确证据） | 改造方案与代码规范 |
| :-: | :--- | :--- | :--- |
| **1** | **`gen` 成为保留关键字**（为生成器语法保留） | 全仓生产/压测精确命中 **4 处标识符**：<br>1. [collector/mod.rs:531](../../../ng-gateway-core/src/collector/mod.rs#L531) (`Ok(gen) => gen`)<br>2. [northward/router.rs:218](../../../ng-gateway-core/src/northward/router.rs#L218) (`.map(\|gen\| gen.max(...))`)<br>3. [southward/state/dirty.rs:659](../../../ng-gateway-core/src/southward/state/dirty.rs#L659) (`let gen = slot.generation.load(...)`)<br>4. [bench/src/protocol/mod.rs:140](../../../ng-gateway-bench/src/protocol/mod.rs#L140) (`Ok(gen) => gen`) | **严禁使用 `r#gen` 敷衍绕过！** 全部语义化重命名为 `generation`（与上下文 `clear_generation`、`slot.generation` 保持一致）。 |
| **2** | **`unsafe extern` 块与 `#[unsafe(no_mangle)]` / `#[unsafe(export_name)]`** | 现有 C-ABI `extern "C"` 与 `#[no_mangle]` 95%+ 集中于 `ng-gateway-native`、`ng-gateway-sdk/src/ffi` 与 `ng-gateway-compression`，**已随 `cdylib` 与 `ByteBudget` 整体删除**。残留仅少量系统调用（如 `ng-gateway-common/src/metrics/system.rs`、`ng-netd` 平台调用）。 | 所有残留 `extern "C" { ... }` 必须写为 `unsafe extern "C" { ... }`，安全函数显式标 `safe fn`；属性统一改写为 `#[unsafe(no_mangle)]` / `#[unsafe(export_name = "...")]`，且每处必须附 `// SAFETY:` 注释。 |
| **3** | **`unsafe_op_in_unsafe_fn` 升级为 `deny`** | 原 `ng-gateway-native`（32 个 `unsafe fn`）与 `ng-gateway-sdk/src/ffi`（60+ 个 `unsafe fn`）整体退役；残余少量底层 helper（如 `ng-gateway-common/src/metrics/system.rs`、`ng-netd`）需逐一收口。 | 在 `[workspace.lints.rust]` 将 `unsafe_op_in_unsafe_fn = "deny"` 与 `clippy::multiple_unsafe_ops_per_block = "deny"` 同时拉满：即使在 `unsafe fn` 内部，每次不安全操作都必须用独立的最小 `unsafe { ... }` 块包裹并写明前置不变式。 |
| **4** | **RPIT（`-> impl Trait`）默认捕获所有作用域泛型与生命周期参数**（引入 `+ use<..>` 精准捕获） | 实仓 `src/` 共扫描到 **84 处 `-> impl ...`**（剔除随 `ByteBudget` 删除的 30+ 处 `resource_quota/` 和随 `xtask` 裁撤的 20+ 处后，余下 ~25 处，典型如 [core/src/control/mod.rs:833](../../../ng-gateway-core/src/control/mod.rs#L833)、[common/src/metrics/extension_store.rs:167](../../../ng-gateway-common/src/metrics/extension_store.rs#L167)、[gateway/mod.rs:2680](../../../ng-gateway-core/src/gateway/mod.rs#L2680)）；此外第 4 章新增大量原生 RPITIT 异步方法。 | 1. 返回迭代器/Future 但**不借用某个输入生命周期或 `&self`** 时，使用 `+ use<...>` 显式收窄捕获集合，避免调用方无法提前释放借用；<br>2. 示例：`fn metrics(&self) -> impl Iterator<Item = MetricFamily> + use<>`（拥有独立所有权，脱离 `&self` 借用！）。 |
| **5** | **`if let` 临时变量与尾部表达式（Tail Expression）Drop 顺序收紧** | 实仓扫描到 **25+ 处 `if let` 持锁语句**，如 [gateway/mod.rs:1691](../../../ng-gateway-core/src/gateway/mod.rs#L1691)（`if let Some(task) = self.northward_events_task.lock().await.as_ref()`）、[auth/mod.rs:584](../../../ng-gateway-core/src/auth/mod.rs#L584)、[metrics/extension_store.rs:97](../../../ng-gateway-common/src/metrics/extension_store.rs#L97)。 | **正向安全红利**：Rust 2024 中 `if let` 条件的临时 `MutexGuard` 在进入 `else` 分支前即释放（不再拖延至整个 `if/else` 结束），天然消除 `else` 分支重入同一把锁导致的死锁！<br>**需注意尾部表达式**：函数末尾若直接写 `self.inner.lock().get()`（无分号），临时 `MutexGuard` 现在**先于局部绑定释放**。若编译报错借用生命周期不足，显式改为 `let value = { let guard = self.inner.lock(); ... }; value`。 |
| **6** | **`std::env::set_var` / `remove_var` 标记为 `unsafe`** | 实仓扫描全仓生产与测试源码 **0 处直接调用**（极佳基线！）。 | 设为团队永久红线：测试代码严禁通过 `unsafe { std::env::set_var(...) }` 污染多线程测试进程环境；环境变量解析测试统一传入 `&HashMap<String, String>` 或通过 `std::process::Command::env` 隔离测试。 |
| **7** | **`macro_rules!` `$e:expr` 片段匹配器变更（新增 `const {}` 与 `_`）** | 全仓 `ui_schema/mod.rs:87-103` 等声明式宏使用 `$x:expr`（旧 `ng-gateway-sdk/src/{southward,northward}/mod.rs` 的 C-ABI 导出宏将被删除）。 | `$x:expr` 在 Rust 2024 仅影响紧跟 `const`/`_` 的歧义语法；经 `cargo fix --edition` 自动核验，无需退回 `$x:expr_2021`。 |
| **8** | **禁止创建 `static mut` 的共享/可变引用 & Prelude 新增 `Future`/`IntoFuture`** | 实仓生产代码 **0 处 `static mut`**；`Future`/`IntoFuture` 进入 Prelude 后可能触发极少数冗余 `use std::future::Future;` 告警。 | 顺手清理多余 `use std::future::Future;` 导入；同时全仓开放 **Let-Chains**（`if let Some(a) = x && let Ok(b) = y && b.is_valid()`），用于第 6 章拍平 `iec61850`/`core` 的 4–5 层嵌套金字塔。 |

#### Rust 2024 RPIT `+ use<..>` 与 Let-Chains 改造范例

```rust
// ── 示例 1：RPIT `+ use<..>` 消除对 `&self` 的过度借用捕获 ──────────────────
// Rust 2024: `-> impl Iterator<Item = MetricFamily>` would capture `&self` implicitly!
// Adding `+ use<>` tells callers the returned iterator owns its snapshot and borrows nothing.
pub fn notification_metrics(&self) -> impl Iterator<Item = MetricFamily> + use<> {
    let snapshot: Vec<MetricFamily> = {
        let guard = self.notifications.lock();
        guard.collect_families()
    };
    snapshot.into_iter()
}

// ── 示例 2：Let-Chains 拍平嵌套金字塔（替代 4 层缩进）───────────────────────
// Before (Rust 2021):
// if let Some(slot) = slots.get(idx) {
//     let gen = slot.generation.load(Ordering::Acquire);
//     if let Some(device_key) = DeviceKey::from_raw(idx as u32, gen) {
//         if device_key.is_active() { ... }
//     }
// }
// After (Rust 2024):
if let Some(slot) = slots.get(idx)
    && let generation = slot.generation.load(Ordering::Acquire)
    && let Some(device_key) = DeviceKey::from_raw(idx as u32, generation)
    && device_key.is_active()
{
    self.emit_dirty(device_key);
}
```

### 2.4 一键迁移验证流水线（遵守开发机 `-j 2` 约束）

```bash
# Step 1: 在保持 edition = "2021" 时，先由编译器自动定位全部 Rust 2024 迁移点
cargo fix --edition --workspace --all-targets --all-features -j 2 --allow-dirty

# Step 2: 切换根 Cargo.toml `resolver = "3"`, `edition = "2024"` 与 32 成员 `edition.workspace = true`
# Step 3: 全量严格检查（零 warning 门禁）
RUSTFLAGS="-D warnings" cargo clippy --workspace --all-targets --all-features -j 2
cargo test --workspace -j 2
```

---

## 第 3 章：全新现代工程规范与 Lints 体系

### 3.1 自研 31 条规则全面清算矩阵（终结 30k 行准编译器）

旧架构在 [ng-gateway-xtask/src/architecture/](../../../ng-gateway-xtask/src/architecture/mod.rs#L1-L90) 与 [ng-gateway-xtask/semantic/](../../../ng-gateway-xtask/semantic/src/rust_use_sites.rs#L1-L831) 维护了超 **22,000+ 行**（含 fixture 与验证器超 30k 行）内嵌 `ra_ap_hir` 的准编译器，却在根 `Cargo.toml` 只开了 2 条标准 lint。本次重构**将静态检查重心 100% 归还 `rustc` + `clippy` + `rustfmt` + `cargo-deny`**，仅在 `ng-gateway-xtask` 保留 **5 条纯 `cargo metadata` / 轻量词法架构护栏（总计 ≤ 800 行）**：

| 旧规则编号 | 规则内容 | 处置决策 | 替代机制与工程收益 |
| :--- | :--- | :---: | :--- |
| **`RS001`** | 强制模块头树形展开所有类型，禁使用点模块限定路径（如 `io::Result`、`tokio::sync::Mutex`） | **彻底废除** | 改为标准 Rust 导入规范 + `.rustfmt.toml`（`imports_granularity = "Crate"`）。立即消灭 [gateway/mod.rs](../../../ng-gateway-core/src/gateway/mod.rs#L1-L230) 的 **218 行导入墙**与畸形二级导入。 |
| **`RS004`** | 强迫将 `io::Result` / `io::ErrorKind` / `anyhow::Result` 别名为 `StdResult` / `StdErrorKind` / `AnyhowResult` | **彻底废除** | 全仓清零 **5,742 次自创方言**（`AnyhowResult` 3,266 + `StdErrorKind` 1,370 + `StdResult` 1,106）与 **6 处 `SyncMutex` 同步/异步语义反转地雷**。 |
| **`RS006`** | 一刀切封杀 `#[allow(...)]` 与 RFC 2383 `#[expect(...)]` | **彻底废除** | 改用 `[workspace.lints]`：`clippy::allow_attributes = "deny"` + `allow_attributes_without_reason = "deny"` + `unfulfilled_lint_expectations = "deny"`，解锁高严格度 Clippy 规则。 |
| **`RS008`** | 任何 `#[inline]` 直接判 `Hard` 违规，要求提交可复现 benchmark | **彻底废除** | 遵循 Rust 编译模型：放开跨 Crate 小函数 `#[inline]`，仅在 Code Review 与 `xtask` 词法守卫中对 `#[inline(always)]` 要求标注性能理由。 |
| **`FD002`–`FD006`** | 用 HIR 分析自由函数是否是工厂/单参读字段/多参变更/尾调用转发 | **彻底废除** | 砍掉整个 `ra_ap_hir` `semantic/` 子包及数千行低 ROI `Review` 规则，大幅削减 CI 维护成本。 |
| **`AR001`–`AR004`, `AR009`** | 核心 Crate 分层依赖方向红线（`types` 零运行时依赖、`web` 零 `core`/`sea-orm`、`plugin-sdk` 零私有依赖） | **保留精简（~300L）** | 用 `cargo_metadata` JSON 图校验（运行耗时 < 0.3s），无需编译 HIR。 |
| **`AR005`** | 禁止 `pub use` 历史兼容转发壳 | **保留精简（~120L）** | 继续铁腕防兼容壳；仅显式豁免 `ng-gateway-plugin-sdk` 根模块对其内部私有子模块的公共 API 门面组织（仍零兼容壳）。 |
| **`body_test_cfg`** | 禁止生产函数/方法/闭包体内出现 `#[cfg(test)]` 分叉 | **保留精简（~180L）** | 仅用 `syn` 轻量语法树扫描，继续守住测试不污染生产分支的黄金防线。 |
| **`CT005`（错误 `source` 链）** | 防止 `impl From<E>` 用 `.to_string()` 吞掉原始错误 cause | **保留精简（~150L）** | 保留轻量 `syn` 检查 + 第 5 章 `#[source]` 强类型枚举规范双重兜底。 |

### 3.2 完整生产级 `clippy.toml`（落地根目录）

```toml
# clippy.toml
# Keep MSRV strictly aligned with `rust-toolchain.toml` and `Cargo.toml`.
msrv = "1.99.1"

# Production code enforces `unwrap_used = "deny"`, `expect_used = "deny"`, `panic = "deny"`.
# Unit & integration tests may use `.unwrap()` / `.expect()` concisely.
allow-unwrap-in-tests = true
allow-expect-in-tests = true
allow-panic-in-tests = true
allow-dbg-in-tests = false

# Guardrails against giant functions & runaway cyclomatic complexity (Chapter 6).
too-many-lines-threshold = 150
cognitive-complexity-threshold = 30
too-many-arguments-threshold = 8
type-complexity-threshold = 250
# Warn when a Future exceeds 4 KiB on the stack (box rare cold paths explicitly).
future-size-threshold = 4096

# ── Compiler-enforced Concurrency & Deprecated Type Ban ────────────────────
disallowed-types = [
  { path = "std::sync::Mutex", reason = "Use `parking_lot::Mutex` for short sync critical sections or `tokio::sync::Mutex` across `.await`." },
  { path = "std::sync::RwLock", reason = "Use `parking_lot::RwLock` for short sync critical sections or `tokio::sync::RwLock` across `.await`." },
  { path = "std::sync::Condvar", reason = "Use `parking_lot::Condvar` alongside `parking_lot::Mutex`." },
  { path = "maitake_sync::spin::Spinlock", reason = "User-space spinlocks cause priority inversion under preemptive OS / cgroup throttling; use `parking_lot::Mutex`." },
  { path = "maitake_sync::blocking::Mutex", reason = "Removed from workspace; use `parking_lot::Mutex`." },
  { path = "once_cell::sync::OnceCell", reason = "Use `std::sync::OnceLock` from the standard library." },
  { path = "once_cell::sync::Lazy", reason = "Use `std::sync::LazyLock` from the standard library." },
  { path = "futures_intrusive::channel::GenericChannel", reason = "Removed along with vendor fork; use `tokio::sync::mpsc`." },
]

disallowed-methods = [
  { path = "std::env::set_var", reason = "Mutating process-wide environment variables is UB in multi-threaded runtimes; inject config structs or use `Command::env`." },
  { path = "std::env::remove_var", reason = "Mutating process-wide environment variables is UB in multi-threaded runtimes; inject config structs or use `Command::env`." },
]
```

> **核心威力**：通过 `clippy.toml` 的 `disallowed-types` + `clippy::disallowed_types = "deny"`，**全仓锁选型规范从“靠人工 Code Review 口头提醒”升级为“编译器硬阻断”**——任何人重新引入 `std::sync::Mutex`、`maitake_sync`、`once_cell` 或 `futures_intrusive` 均会在本地 `cargo clippy` 直接编译失败！

### 3.3 完整生产级 `.rustfmt.toml`（落地根目录）

```toml
# .rustfmt.toml
edition = "2024"
max_width = 100
newline_style = "Unix"
use_field_init_shorthand = true
use_try_shorthand = true
reorder_imports = true
reorder_modules = true
# Note: When running `cargo +nightly fmt` in CI formatting jobs (or once stabilized on stable),
# enable crate-level import merging and Std/External/Crate grouping:
# imports_granularity = "Crate"
# group_imports = "StdExternalCrate"
```

### 3.4 新一代首方 Rust 导入规范（彻底消灭 5,742 次方言与 `SyncMutex` 地雷）

废除 `RS001` 与 `RS004` 后，全仓全面回归 **Rust 官方 API Guidelines 惯用法**，并同步更新 `.agent/rules/ng-gateway.md` 与 `docs/architecture/engineering.md`：

1. **三组高频冲突类型必须保留单级模块限定前缀，严禁造私有别名**：
   - I/O：`use std::io;` → 写作 `io::Result<T>`、`io::Error`、`io::ErrorKind`（彻底消灭 1,106 次 `StdResult` 与 1,370 次 `StdErrorKind`）；
   - 格式化：`use std::fmt;` → 写作 `fmt::Result`、`fmt::Display`、`fmt::Formatter<'_>`；
   - 应用层错误（仅限 `ng-gateway-bin`/`ng-gateway-xtask`/测试）：直接使用 `anyhow::Result<T>`（彻底消灭 3,266 次 `AnyhowResult`，且内部业务库一律使用强类型 `Result<T, DomainError>`，不依赖 `anyhow`）。
2. **所有并发锁必须一眼辨明同步 vs 异步，严禁 `as SyncMutex` 别名**：
   - 同步锁：`parking_lot::Mutex` / `parking_lot::RwLock`（仅单种锁出现且绝不与异步锁同文件时，可导入 `parking_lot::Mutex`；同文件并存同步与异步锁时，**强制模块限定** `parking_lot::Mutex` vs `tokio::sync::Mutex`！）；
   - 立刻清零以下全部 **6 处 `SyncMutex` 语义反转地雷**：
     - 原指代**异步锁** `tokio::sync::Mutex`（5 处）：[common/src/log/files.rs:25](../../../ng-gateway-common/src/log/files.rs#L25)、[core/src/network/platform/linux.rs:79](../../../ng-gateway-core/src/network/platform/linux.rs#L79)、[core/src/northward/manager.rs:27](../../../ng-gateway-core/src/northward/manager.rs#L27)、[native/src/plugin_identity/resident.rs:59](../../../ng-gateway-native/src/plugin_identity/resident.rs#L59)（随 `native` 删除）、[sdk/src/ffi/runtime_aware/mod.rs:83](../../../ng-gateway-sdk/src/ffi/runtime_aware/mod.rs#L83)（随 `ffi` 删除）；
     - 原指代**同步锁** `std::sync::Mutex`（2 处）：[core/src/gateway/mod.rs:222](../../../ng-gateway-core/src/gateway/mod.rs#L222)、[southward/modbus/src/connection.rs:474](../../../ng-gateway-southward/modbus/src/connection.rs#L474)。
3. **允许按功能子模块分组导入，终结 218 行导入墙与畸形二级导入**：
   - 当某文件消费同一子模块 5 个以上类型时，优先 `use crate::southward::state;` 后写 `state::Snapshot`、`state::DirtyTracker`，彻底消除 [gateway/mod.rs](../../../ng-gateway-core/src/gateway/mod.rs#L1-L230) 的 218 行 `use` 墙与 `use tokio::sync::oneshot; use oneshot::{Receiver, Sender};` 畸形写法；
   - 继续严禁通配符导入（`clippy::wildcard_imports = "deny"`）与任何 `pub use` 兼容转发壳。

### 3.5 RFC 2383 `#[expect(..., reason = "...")]` 与 `#[inline]` 使用规范

1. **`#[expect]` 替代 `#[allow]`（废除 `RS006` 一刀切）**：
   - 所有局部豁免**必须**使用 `#[expect(clippy::..., reason = "...")]`，且仅允许标注在最小语句/函数粒度（禁止 Crate 级 `#![allow(...)]`）；
   - 当未来重构消除了触发条件时，`unfulfilled_lint_expectations = "deny"` 会自动报错提示删除过期豁免，彻底防止“豁免腐烂”。
   ```rust
   #[expect(
       clippy::cast_possible_truncation,
       reason = "IEC 104 APDU payload length is validated <= 253 bytes before casting to u8"
   )]
   let apdu_len = payload.len() as u8;
   ```
2. **`#[inline]` 分级规范（废除 `RS008` 教条）**：
   - **鼓励使用普通 `#[inline]`**：跨 Crate 边界（尤其是 `ng-gateway-types`、`ng-proto-*`、`ng-gateway-spi`）上的小型访问器（≤ 15 行）、字节序编解码原语、热路径值转换方法，应标注 `#[inline]`，使调用方 Crate 即使在 `dev` 或 Thin-LTO 构建下也能将 MIR 纳入内联候选；
   - **严控 `#[inline(always)]`**：仅在确有 `flamegraph`/`criterion` 基准证实且存在跨函数热循环瓶颈时使用，必须附注释说明测量数据；
   - **鼓励冷路径 `#[cold]` + `#[inline(never)]`**：错误构造与诊断格式化路径显式标 `#[cold]`，保护热路径指令缓存（I-Cache）局部性。

### 3.6 P0 安全漏洞清零：彻底消除全仓唯一生产 `unwrap()`

旧代码 [ng-gateway-web/src/middleware/cors.rs:20-22](../../../ng-gateway-web/src/middleware/cors.rs#L20-L22) 存在单请求远程 DoS 漏洞（非 ASCII `Origin` 触发 `origin.to_str().unwrap()`）。在新 `ng-gateway-web`（Axum 0.8 + `tower-http::cors::CorsLayer`）中同时消灭 `unwrap()`、每次请求 `.to_string()` 堆分配与 `Vec` 线性扫描：

```rust
// crates/ng-gateway-web/src/middleware/cors.rs
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use http::{HeaderName, HeaderValue, Method};
use ng_gateway_common::settings::web::{CorsConfig, CorsMode};
use tower_http::cors::{AllowOrigin, Any, CorsLayer};

/// Build a panic-free Axum/Tower CORS layer.
/// Whitelist lookups use pre-parsed `HashSet<HeaderValue>` for O(1), zero-allocation matching.
pub fn build_cors_layer(config: &CorsConfig) -> CorsLayer {
    match config.mode {
        CorsMode::AllowAll => CorsLayer::new()
            .allow_origin(AllowOrigin::mirror_request())
            .allow_methods(Any)
            .allow_headers(Any)
            .allow_credentials(true)
            .max_age(Duration::from_secs(3600)),
        CorsMode::Whitelist => {
            let allowed: Arc<HashSet<HeaderValue>> = Arc::new(
                config
                    .whitelist
                    .origins
                    .iter()
                    .filter_map(|origin| HeaderValue::from_str(origin).ok())
                    .collect(),
            );
            let methods: Vec<Method> = config
                .whitelist
                .methods
                .iter()
                .filter_map(|method| Method::from_bytes(method.as_bytes()).ok())
                .collect();
            let headers: Vec<HeaderName> = config
                .whitelist
                .headers
                .iter()
                .filter_map(|header| HeaderName::from_bytes(header.as_bytes()).ok())
                .collect();
            let expose_headers: Vec<HeaderName> = config
                .whitelist
                .expose_headers
                .iter()
                .filter_map(|header| HeaderName::from_bytes(header.as_bytes()).ok())
                .collect();

            CorsLayer::new()
                .allow_origin(AllowOrigin::predicate(move |origin, _| {
                    // Direct byte-level O(1) lookup; malformed/non-ASCII origins simply return false.
                    allowed.contains(origin)
                }))
                .allow_methods(methods)
                .allow_headers(headers)
                .expose_headers(expose_headers)
                .allow_credentials(config.whitelist.credentials)
                .max_age(Duration::from_secs(3600))
        }
    }
}
```

---

## 第 4 章：并发原语统一与 `#[async_trait]` 根治设计

### 4.1 四套标准并发原语选型决策矩阵

全仓从 7 套混战原语收敛为 **4 套正交标准原语**（配合 `clippy.toml` `disallowed-types` 编译器级锁死）：

| 并发访问模式 | 唯一指定原语 | 严禁误用 / 死锁红线 | 典型应用场景 |
| :--- | :--- | :--- | :--- |
| **1. 短临界区同步互斥（不跨越 `.await`，持锁时间 < 50µs）** | **`parking_lot::{Mutex, RwLock, Condvar}`** | 严禁跨越 `.await`（由 `clippy::await_holding_lock = "deny"` 硬拦截）；严禁在锁内执行同步磁盘/网络 I/O；禁用 `std::sync::Mutex` 与 `maitake_sync::Spinlock` | 状态机元数据表、指标计数器结构、连接池句柄表、日志轮转状态、单连接写缓冲 |
| **2. 必须跨越 `.await` 的串行化/互斥** | **`tokio::sync::{Mutex, RwLock, Semaphore, Notify}`** + `mpsc`/`watch`/`broadcast`/`oneshot` | **优先选用 Actor + 有界 `mpsc` 通道替代异步 `Mutex`**！仅在生命周期启停（`start`/`stop` 串行化）或共享异步 I/O 流处使用 `tokio::sync::Mutex`，且**必须显式模块限定写 `tokio::sync::Mutex`** | `SupervisedDriver`/`SupervisedPlugin` 启停生命周期、并发度限流信号量、TCP/串口独占请求-响应锁 |
| **3. 极高频读多写少快照/连接句柄切换** | **`arc_swap::ArcSwap` / `ArcSwapOption`** | 仅用于不可变快照或原子句柄替换；写入端若需 CAS 串行更新，外层辅以 `parking_lot::Mutex` | 南向活跃 `HandleCell`、热更新配置快照（`RetryPolicy`、`LoggingOutput`）、路由拓扑视图 |
| **4. 高并发多线程键值并发字典** | **`dashmap::{DashMap, DashSet}`** | **死锁红线（严禁违反）**：严禁跨 `.await` 持有 `Ref`/`RefMut` 守卫；严禁在持有一个分片 `Ref` 时对同一 `DashMap` 发起第二次 `.get()`/`.insert()`（单线程同分片重入即永久死锁！）；一律在最小 `{ ... }` 块内克隆 `Arc` 后立刻 drop 守卫 | 通道注册表、设备运行态缓存、北向订阅路由表、活跃控制操作表 |

> **标量与取消原语补充**：
> - 单个布尔/整数计数优先用 `std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize}`（由 `clippy::mutex_atomic = "warn"` 督促）；
> - 单次全局/懒初始化统一使用标准库 **`std::sync::{OnceLock, LazyLock}`**（彻底清零 `once_cell`）；
> - 结构化取消树统一使用 **`tokio_util::sync::CancellationToken`**（彻底替代两份手写 `maitake_sync::WaitQueue` 取消实现）。

---

### 4.2 全仓清退 `maitake_sync::Spinlock`（17 文件）、`futures-intrusive`（1 文件）与 `once_cell`（1 文件）

#### 4.2.1 全部 17 处 `maitake_sync` 逐文件精确清退对照表

对实仓全部 17 个引用 `maitake_sync` 的生产文件做逐一审计，发现其中 **14 个随 `cdylib`/`ByteBudget`/Actix 架构退役直接归零，仅 3 个功能点需要平移重写**：

| 分类 | 文件路径（精确溯源） | 原用法 | 精确处置方案 |
| :--- | :--- | :--- | :--- |
| **随 C-ABI `cdylib` 彻底删除（11 文件）** | [ng-gateway-plugin-runtime/src/budget.rs:3](../../../ng-gateway-plugin-runtime/src/budget.rs#L3)<br>[ng-gateway-native/src/budget/mod.rs:3](../../../ng-gateway-native/src/budget/mod.rs#L3)<br>[ng-gateway-native/src/endpoint.rs:3](../../../ng-gateway-native/src/endpoint.rs#L3)<br>[ng-gateway-native/src/operation/mod.rs:28](../../../ng-gateway-native/src/operation/mod.rs#L28)<br>[ng-gateway-sdk/src/ffi/client.rs:14](../../../ng-gateway-sdk/src/ffi/client.rs#L14)<br>[ng-gateway-sdk/src/ffi/runtime.rs:4](../../../ng-gateway-sdk/src/ffi/runtime.rs#L4)<br>[ng-gateway-sdk/src/ffi/runtime_changes.rs:21](../../../ng-gateway-sdk/src/ffi/runtime_changes.rs#L21)<br>[ng-gateway-sdk/src/ffi/lease.rs:8](../../../ng-gateway-sdk/src/ffi/lease.rs#L8)<br>[ng-gateway-sdk/src/ffi/operation/mod.rs:20](../../../ng-gateway-sdk/src/ffi/operation/mod.rs#L20)<br>[ng-gateway-sdk/src/ffi/sample_work.rs:18](../../../ng-gateway-sdk/src/ffi/sample_work.rs#L18)<br>[ng-gateway-sdk/src/ffi/engineering_compilation/job.rs:23](../../../ng-gateway-sdk/src/ffi/engineering_compilation/job.rs#L23) | `blocking::Mutex<_, Spinlock>` + `WaitQueue` | **整包/整目录删除**，零迁移工作量 |
| **随 `ByteBudget` 彻底删除（3 文件）** | [ng-gateway-runtime/src/admission/mod.rs:22](../../../ng-gateway-runtime/src/admission/mod.rs#L22)<br>[ng-gateway-sdk/src/admission/mod.rs:9](../../../ng-gateway-sdk/src/admission/mod.rs#L9)<br>[ng-gateway-web/src/ingress/owner.rs:6](../../../ng-gateway-web/src/ingress/owner.rs#L6) | `ByteBudget` 记账自旋锁 & Actix HTTP 入口自旋锁 | **彻底删除**；HTTP 并发与请求体限制改由 Axum/Tower 原生 `ConcurrencyLimitLayer` + `RequestBodyLimitLayer` 处理 |
| **双份取消树统一替代（2 文件）** | [ng-gateway-runtime/src/cancellation.rs:6](../../../ng-gateway-runtime/src/cancellation.rs#L6)<br>[ng-gateway-sdk/src/cancellation.rs:6](../../../ng-gateway-sdk/src/cancellation.rs#L6) | 双份 100% 重复的 `WaitQueue` + `Spinlock` 取消原语 | **合并删除双份手写实现**，统一在 `ng-gateway-common` / `ng-gateway-spi` 直接使用标准 **`tokio_util::sync::CancellationToken`** |
| **核心业务直接替换为标准原语（1 文件）** | [ng-gateway-core/src/capability/mod.rs:22](../../../ng-gateway-core/src/capability/mod.rs#L22) | `CreditMutex` = `maitake_sync::blocking::Mutex<_, Spinlock>` | 替换为 **`parking_lot::Mutex`**（若仅为并发槽位计数，则直接替换为 **`Arc<tokio::sync::Semaphore>`**，零阻塞且天然支持异步超时排队） |

#### 4.2.2 清退 `futures-intrusive`（1 文件 + 整份 Vendor Fork）与流式 ZIP 现代重构

当前 [ng-gateway-utils/src/zip_stream/mod.rs:9-26](../../../ng-gateway-utils/src/zip_stream/mod.rs#L9-L26) 是全仓**唯一**消费 `futures-intrusive` 的位置，却迫使仓库长期维护 `third-party/futures-intrusive` 分叉与根 `Cargo.toml` `[patch.crates-io]`。迁入 `crates/ng-gateway-web/src/export/zip_stream.rs` 后，直接用 **`tokio::sync::mpsc::channel::<io::Result<Bytes>>(32)` + `tokio_stream::wrappers::ReceiverStream`** 重写（删除 `OutputBuffer`/`ByteBudget`/`Shared` 与全部 vendor patch）：

```rust
// crates/ng-gateway-web/src/export/zip_stream.rs
use std::io::{self, Write};

use axum::body::Body;
use bytes::{Bytes, BytesMut};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

/// Bounded streaming ZIP chunk writer bridging `spawn_blocking` zip archival
/// directly into an Axum `Body` with 32-chunk backpressure and zero vendor forks.
pub struct StreamingZipWriter {
    tx: mpsc::Sender<io::Result<Bytes>>,
    buf: BytesMut,
}

impl StreamingZipWriter {
    const CHUNK_SIZE: usize = 64 * 1024;
    const CHANNEL_BOUND: usize = 32;

    /// Create a matched producer writer and Axum streaming HTTP body.
    pub fn pair() -> (Self, Body) {
        let (tx, rx) = mpsc::channel(Self::CHANNEL_BOUND);
        let body = Body::from_stream(ReceiverStream::new(rx));
        let writer = Self {
            tx,
            buf: BytesMut::with_capacity(Self::CHUNK_SIZE),
        };
        (writer, body)
    }

    fn flush_chunk(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = self.buf.split().freeze();
        self.tx
            .blocking_send(Ok(chunk))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "ZIP response client disconnected"))
    }
}

impl Write for StreamingZipWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= Self::CHUNK_SIZE {
            self.flush_chunk()?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_chunk()
    }
}
```

#### 4.2.3 全仓清零 `once_cell`（1 文件残留）

全仓唯一 `once_cell::sync::OnceCell` 位于 [ng-gateway-native/src/plugin_identity/resident.rs:34](../../../ng-gateway-native/src/plugin_identity/resident.rs#L34)（以及未使用的 `ng-gateway-sdk/Cargo.toml` 声明）。随着 `ng-gateway-native` 与旧 `ng-gateway-sdk` 退役，`once_cell` 直接从根 `Cargo.toml` 清零；全仓所有懒初始化统一使用 `std::sync::{OnceLock, LazyLock}`，并由 `clippy.toml` 永久封禁回流。

---

### 4.3 `#[async_trait]` 根治设计与统一 SPI（RPITIT `+ Send` + `MonomorphizedDriverRunner<D>`）

> **跨文档完全对齐说明（与文档 06 及文档 02 双缓冲热更新 100% 统一）**：
> 1. 截至稳定版 `rustc 1.99.1`，Return Type Notation（`T: Trait<method(..): Send>`）仍未稳定，因此 `ng-gateway-spi` 所有异步数据面 Trait 方法均采用**显式 RPITIT `+ Send`**（`-> impl Future<Output = ...> + Send`），绝不裸写无法 `tokio::spawn` 的无 `+ Send` `async fn`；
> 2. **解开“并行 DAG vs 热路径零 `Box::pin`”的架构死结**：严禁在 `ng-gateway-core` 中直接持有包含全部 10 驱动 / 4 插件具体类型的静态枚举（否则 `core` 将反向拉入 71 万行 `async-opcua-core-namespace`、`rdkafka`、`dnp3` 与 `ng-proto-iec61850`，彻底击穿第 1.3 节 32-Crate 并行编译 DAG！）。正确解法是：**在 `ng-gateway-spi` 统一定义 RPITIT `+ Send` 的 `SouthwardDriver` / `NorthwardPlugin`、极薄 `dyn`-compatible 控制面边界 `ChannelRuntimeHandle` / `NorthwardRuntimeHandle`，以及唯一 blanket 适配器 `MonomorphizedDriverRunner<D>` / `MonomorphizedPluginRunner<P>`**——高频采集/推送热循环在单态化泛型 Runner 内部 **100% 静态直调（0 次 `Box::pin`）**，仅 `crates/ng-gateway-bin` 按 Cargo Feature 实例化具体 Runner 并以 `Arc<dyn ChannelRuntimeHandle>` 注册进 `ng-gateway-core`，实现 **`ng-gateway-core` 零驱动依赖** 与 **热路径零堆分配** 双赢！

#### 4.3.1 全仓 88 个生产 `#[async_trait]` 分类清零策略

| 类别 | 数量 | 现状病灶 | 重构方案 |
| :--- | ---: | :--- | :--- |
| **纯同步伪异步 Trait** | 2 | [SouthwardManager](../../../ng-gateway-domain/src/lib.rs#L116-L143)（0 `async fn`）、[NorthwardManager](../../../ng-gateway-domain/src/lib.rs#L153-L178)（0 `async fn`） | 直接删除 `#[async_trait]` |
| **热路径与连接器 SPI Trait** | 10 | 旧 `SouthwardHandle`、`NorthwardHandle`、`Connector` 等每调用支付 `Box::pin` 堆分配 | 统一收敛为 `ng-gateway-spi` 的 **Rust 2024 原生 RPITIT `+ Send`** 接口 `SouthwardDriver`、`NorthwardPlugin` 与 `Connector`，热循环 0 堆分配、全量单态化内联 |
| **内置 14 连接器 ↔ `core` 边界** | 2 | 旧 `Arc<dyn Driver>` / `Arc<dyn Plugin>` 热路径走虚表 `Box::pin`；而把全量枚举放进 `core` 又会击穿 32-Crate DAG | `ng-gateway-spi` 提供极薄 `dyn`-compatible **`ChannelRuntimeHandle`**（冷路径启停/单次写点）+ **`MonomorphizedDriverRunner<D: SouthwardDriver>`**（热循环内 100% 静态直调 `D::collect_group`），仅由 `ng-gateway-bin` 按 Feature 装配，同时透明承载外部 gRPC-UDS 插件适配器 |
| **`ports/` 细碎单实现接口** | 66 | 86 个端口 Trait 中 66 个仅 1 个实现（`AppReader`×6、`GatewayRuntimeCmd`×5 等） | 收敛为 **13 个高内聚聚合端口**（见 4.4 节），仅在 `core` ↔ `web` 必须保持编译解耦的少数控制面聚合端口上保留极少量 `#[async_trait]`，数据面热路径 **0 处 `#[async_trait]`**！ |

#### 4.3.2 统一 SPI（与文档 06 完全对齐）+ `ChannelRuntimeHandle` + `MonomorphizedDriverRunner<D>`

```rust
// crates/ng-gateway-spi/src/southward/driver.rs
use std::{future::Future, sync::Arc, time::Instant};

use ng_gateway_types::{
    control::{ControlBinding, ControlExecutionContext, ControlOutcome, ControlRequest},
    error::{DriverError, DriverResult},
    id::DeviceId,
    resource::ExclusiveResourceKey,
    sample::{ConnectionState, HotPointSample},
};
use tokio::sync::watch;

use crate::wire_tap::WireTapSlot;

/// Startup mode distinguishing normal background supervision from hot-reload preflight probing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartMode {
    /// Start background supervisor loop immediately without blocking on initial handshake.
    BackgroundSupervise,
    /// Require an initial protocol handshake to succeed before `deadline` (used by hot-reload).
    StrictHandshake(Instant),
}

/// Zero-copy batch sink writing decoded samples directly into `ChannelSoaStore`
/// (SoA + Per-Slot Seqlock) with inline deadband and report-interval evaluation.
pub trait SlotBatchSink: Send {
    /// Commit a single decoded sample into its pre-assigned compact `point_slot`.
    fn push_sample(&mut self, point_slot: u32, sample: HotPointSample<'_>);

    /// Record a point-level bad quality observation without failing the entire group.
    fn push_point_fault(
        &mut self,
        point_slot: u32,
        received_ns: i64,
        raw_code: u32,
        detail: &str,
    );

    /// Flush accumulated dirty bits to the channel's `DirtyQueueShard`.
    fn flush(&mut self);
}

/// Statistics returned after one scheduled collection execution.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CollectionStats {
    pub sampled_points: u32,
    pub failed_points: u32,
    pub pdu_count: u32,
}

/// Unified native Rust 2024 RPITIT `+ Send` southward driver SPI (100% aligned with Document 06).
///
/// Implemented by all 10 built-in static drivers and by `GrpcDriverAdapter` for external plugins.
/// Hot collection loops execute inside `MonomorphizedDriverRunner<D>` with ZERO `Box::pin`.
pub trait SouthwardDriver: Send + Sync + 'static {
    /// Declare exclusive hardware or single-session peer identity, if any (e.g. canonical serial
    /// port path or single-session TCP endpoint), used by `ExclusiveResourceRegistry` during hot-reload.
    #[inline]
    fn resource_exclusivity(&self) -> Option<ExclusiveResourceKey> {
        None
    }

    /// Start background connection supervision or perform a strict preflight handshake.
    fn start(&self, mode: StartMode) -> impl Future<Output = DriverResult<()>> + Send;

    /// Gracefully drain in-flight control/IO operations within `deadline` and release resources.
    fn stop(&self, deadline: Instant) -> impl Future<Output = DriverResult<()>> + Send;

    /// Release exclusive transport/hardware handles (e.g. close serial FD) while retaining
    /// compiled channel state in memory for rapid Break-Before-Make hot-reload handover.
    fn suspend_transport(&self, deadline: Instant) -> impl Future<Output = DriverResult<()>> + Send {
        async move { self.stop(deadline).await }
    }

    /// Reacquire suspended transport/hardware handles if a candidate hot-reload fails and rolls back.
    fn resume_transport(&self, deadline: Instant) -> impl Future<Output = DriverResult<()>> + Send {
        async move { self.start(StartMode::StrictHandshake(deadline)).await }
    }

    /// Execute one scheduled collection cycle for a device group on the hot data plane (zero `Box::pin`).
    fn collect_group(
        &self,
        device_ids: &[DeviceId],
        deadline: Instant,
        sink: &mut dyn SlotBatchSink,
    ) -> impl Future<Output = DriverResult<CollectionStats>> + Send;

    /// Resolve physical mutual-exclusion coordinates without performing network/serial I/O.
    fn resolve_control_binding(&self, request: &ControlRequest) -> DriverResult<ControlBinding>;

    /// Execute a physical write or action with durable pre-send `ControlSendPhase` callbacks.
    fn execute_control(
        &self,
        request: ControlRequest,
        ctx: ControlExecutionContext,
    ) -> impl Future<Output = DriverResult<ControlOutcome>> + Send;

    /// Return the channel's lock-free connection state watcher.
    fn subscribe_connection_state(&self) -> watch::Receiver<Arc<ConnectionState>>;

    /// Return the zero-overhead transport/protocol Wire Tap slot attached to this channel.
    fn wire_tap_slot(&self) -> Arc<WireTapSlot>;
}
```

```rust
// crates/ng-gateway-spi/src/southward/runner.rs
use std::{sync::Arc, time::Instant};

use ng_gateway_types::{
    control::{ControlBinding, ControlExecutionContext, ControlOutcome, ControlRequest},
    error::DriverResult,
    id::DeviceId,
    resource::ExclusiveResourceKey,
    sample::ConnectionState,
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::{
    southward::driver::{CollectionStats, SlotBatchSink, SouthwardDriver, StartMode},
    wire_tap::WireTapSlot,
};

/// Schedule trigger passed from `ng-gateway-core` into a monomorphized channel runner.
pub trait CollectionScheduleDriver: Send + Sync + 'static {
    /// Wait for the next due collection group, or return `None` when cancelled/paused.
    fn next_due_group<'a>(
        &'a self,
        cancel: &'a CancellationToken,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<DueCollectionGroup>> + Send + 'a>>;

    /// Obtain a reusable `SlotBatchSink` targeting the channel's current `ChannelSoaStore`.
    fn open_sink(&self) -> Box<dyn SlotBatchSink>;

    /// Record cycle outcome metrics back into the core scheduler.
    fn record_cycle_result(&self, group_id: u32, result: &DriverResult<CollectionStats>);
}

/// One scheduled device group dispatched inside the monomorphized hot loop.
pub struct DueCollectionGroup {
    pub group_id: u32,
    pub device_ids: Arc<[DeviceId]>,
    pub deadline: Instant,
}

/// Thin `dyn`-compatible control-plane boundary held by `ng-gateway-core` (ZERO driver crate deps!).
///
/// Only low-frequency lifecycle/control transitions cross this `dyn` boundary.
/// The 100k+ pts/s collection hot loop executes entirely inside `MonomorphizedDriverRunner<D>`
/// via statically dispatched `D::collect_group` (ZERO `Box::pin` per poll!).
#[async_trait::async_trait]
pub trait ChannelRuntimeHandle: Send + Sync + 'static {
    /// Report exclusive resource identity for cross-channel hot-reload arbitration.
    fn resource_exclusivity(&self) -> Option<ExclusiveResourceKey>;

    /// Start the driver with the requested handshake semantics.
    async fn start(&self, mode: StartMode) -> DriverResult<()>;

    /// Spawn and run the monomorphized collection loop for this channel (0 `Box::pin` on `collect_group`).
    async fn run_monomorphized_collector(
        &self,
        scheduler: Arc<dyn CollectionScheduleDriver>,
        cancel: CancellationToken,
    ) -> DriverResult<()>;

    /// Release exclusive transport/hardware handles during Break-Before-Make handover.
    async fn suspend_transport(&self, deadline: Instant) -> DriverResult<()>;

    /// Reacquire suspended transport/hardware handles if hot-reload rolls back.
    async fn resume_transport(&self, deadline: Instant) -> DriverResult<()>;

    /// Gracefully drain and stop the driver within `deadline`.
    async fn stop(&self, deadline: Instant) -> DriverResult<()>;

    /// Resolve physical control lock coordinates without I/O.
    fn resolve_control_binding(&self, request: &ControlRequest) -> DriverResult<ControlBinding>;

    /// Execute one physical control write or action.
    async fn execute_control(
        &self,
        request: ControlRequest,
        ctx: ControlExecutionContext,
    ) -> DriverResult<ControlOutcome>;

    /// Subscribe to connection state updates.
    fn subscribe_connection_state(&self) -> watch::Receiver<Arc<ConnectionState>>;

    /// Access the zero-cost Wire Tap slot.
    fn wire_tap_slot(&self) -> Arc<WireTapSlot>;
}

/// Sole blanket adapter bridging any static `SouthwardDriver` into `ChannelRuntimeHandle`.
///
/// Instantiated exclusively inside `crates/ng-gateway-bin` per enabled Cargo feature
/// (e.g. `Arc::new(MonomorphizedDriverRunner::new(ModbusDriver::new(...)?))`), keeping
/// `ng-gateway-core` 100% free of concrete driver dependencies while preserving full
/// compile-time monomorphization on the hot collection loop.
pub struct MonomorphizedDriverRunner<D: SouthwardDriver> {
    driver: D,
}

impl<D: SouthwardDriver> MonomorphizedDriverRunner<D> {
    /// Wrap a concrete built-in driver or `GrpcDriverAdapter` in a monomorphized runner.
    #[inline]
    pub fn new(driver: D) -> Self {
        Self { driver }
    }
}

#[async_trait::async_trait]
impl<D: SouthwardDriver> ChannelRuntimeHandle for MonomorphizedDriverRunner<D> {
    #[inline]
    fn resource_exclusivity(&self) -> Option<ExclusiveResourceKey> {
        self.driver.resource_exclusivity()
    }

    async fn start(&self, mode: StartMode) -> DriverResult<()> {
        self.driver.start(mode).await
    }

    async fn run_monomorphized_collector(
        &self,
        scheduler: Arc<dyn CollectionScheduleDriver>,
        cancel: CancellationToken,
    ) -> DriverResult<()> {
        let mut sink = scheduler.open_sink();
        while let Some(group) = scheduler.next_due_group(&cancel).await {
            // 100% statically monomorphized call into `D::collect_group` — ZERO `Box::pin`!
            let res = self
                .driver
                .collect_group(&group.device_ids, group.deadline, sink.as_mut())
                .await;
            sink.flush();
            scheduler.record_cycle_result(group.group_id, &res);
        }
        Ok(())
    }

    async fn suspend_transport(&self, deadline: Instant) -> DriverResult<()> {
        self.driver.suspend_transport(deadline).await
    }

    async fn resume_transport(&self, deadline: Instant) -> DriverResult<()> {
        self.driver.resume_transport(deadline).await
    }

    async fn stop(&self, deadline: Instant) -> DriverResult<()> {
        self.driver.stop(deadline).await
    }

    fn resolve_control_binding(&self, request: &ControlRequest) -> DriverResult<ControlBinding> {
        self.driver.resolve_control_binding(request)
    }

    async fn execute_control(
        &self,
        request: ControlRequest,
        ctx: ControlExecutionContext,
    ) -> DriverResult<ControlOutcome> {
        self.driver.execute_control(request, ctx).await
    }

    fn subscribe_connection_state(&self) -> watch::Receiver<Arc<ConnectionState>> {
        self.driver.subscribe_connection_state()
    }

    fn wire_tap_slot(&self) -> Arc<WireTapSlot> {
        self.driver.wire_tap_slot()
    }
}
```

```rust
// crates/ng-gateway-spi/src/northward/plugin.rs & supervision/connector.rs
use std::{future::Future, sync::Arc, time::Instant};

use ng_gateway_types::{
    error::NorthwardResult,
    sample::{ConnectionState, NorthwardBatchRef},
};
use tokio::sync::watch;

use crate::wire_tap::WireTapSlot;

/// Terminal acknowledgment level returned by `NorthwardPlugin::deliver_batch`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryOutcome {
    BrokerAcknowledged,
    TransportFlushed,
    NotApplicable,
}

/// Unified native Rust 2024 RPITIT `+ Send` northward plugin SPI (aligned with Document 06).
///
/// Bridged into `ng-gateway-core` via symmetric `NorthwardRuntimeHandle` +
/// `MonomorphizedPluginRunner<P: NorthwardPlugin>` so `core` has ZERO concrete plugin deps
/// while the high-throughput `deliver_batch` forwarding pump stays 100% monomorphized.
pub trait NorthwardPlugin: Send + Sync + 'static {
    fn start(&self) -> impl Future<Output = NorthwardResult<()>> + Send;
    fn stop(&self, deadline: Instant) -> impl Future<Output = NorthwardResult<()>> + Send;
    fn deliver_batch(
        &self,
        batch: NorthwardBatchRef<'_>,
        deadline: Instant,
    ) -> impl Future<Output = NorthwardResult<DeliveryOutcome>> + Send;
    fn subscribe_connection_state(&self) -> watch::Receiver<Arc<ConnectionState>>;
    fn wire_tap_slot(&self) -> Arc<WireTapSlot>;
}

/// Internal protocol connector supervision trait used inside driver/plugin crates (zero `Box::pin`).
pub trait Connector: Send + Sync + 'static {
    type InitContext: Send + 'static;
    type Handle: Send + Sync + 'static;
    type Session: Session<Handle = Self::Handle>;

    fn new(
        ctx: Self::InitContext,
    ) -> impl Future<Output = Result<Self, <Self::Session as Session>::Error>> + Send
    where
        Self: Sized;

    fn connect(
        &self,
        ctx: SessionContext,
    ) -> impl Future<Output = Result<Self::Session, <Self::Session as Session>::Error>> + Send;

    fn shutdown(
        &self,
    ) -> impl Future<Output = Result<(), <Self::Session as Session>::Error>> + Send {
        async { Ok(()) }
    }

    fn classify_error(
        &self,
        phase: FailurePhase,
        err: &<Self::Session as Session>::Error,
    ) -> FailureKind;
}
```

> **架构收益复核**：
> - `ng-gateway-core` 仅依赖 `ng-gateway-spi`，**0 个具体驱动/插件依赖**，100% 守住第 1.3 节 32-Crate 并行编译 DAG；
> - `crates/ng-gateway-bin/src/registry.rs` 按启用的 Cargo Feature 构造 `DriverFactory` 产出 `Arc<MonomorphizedDriverRunner<D>> as Arc<dyn ChannelRuntimeHandle>`（外部插件同样通过 `Arc<MonomorphizedDriverRunner<GrpcDriverAdapter>>` 统一接入）；
> - 100k+ pts/s 采集热循环在 `MonomorphizedDriverRunner<D>::run_monomorphized_collector` 内 **100% 静态单态化内联、`D::collect_group` 零 `Box::pin`**，同时 `resource_exclusivity()` / `suspend_transport()` / `resume_transport()` 与文档 02 双缓冲独占硬件热更新完全无缝闭环！

---

### 4.4 `ports/` 86 个 Trait 收敛为 13 个聚合级端口（迁至 `ng-gateway-common::ports`）

彻底整治 [ng-gateway-domain/src/ports/](../../../ng-gateway-domain/src/ports/)（39 文件 / 5,076 行 / **86 个 Trait**）与 [ng-gateway-domain/src/lib.rs](../../../ng-gateway-domain/src/lib.rs#L47-L241)（9 个 Trait），先直接删除随 `ByteBudget`/`cdylib`/`engineering` 退役的 **28 个废弃端口**，再将剩余 67 个细碎单实现接口按**领域聚合根**收敛为 **13 个高内聚端口（-85%）**：

| 序号 | 新聚合端口名（`ng-gateway-common::ports`） | 吸收的旧碎片 Trait 清单 | 所属子域 |
| :-: | :--- | :--- | :--- |
| **1** | **`TopologyRepository`** | `ChannelRows`, `ChannelRowView`, `ChannelReadReceiver`, `TopologyReader`, `DeviceRows`, `PointRows`, `ActionRows`, `ActionReader`, `ConfigurationConflicts`, `ConfigurationWriter`, `ConfigurationRuntime`, `ChannelActivationStore`, `ChannelRestoration`, `ReactivationRuntime`（**14 → 1**） | 南向拓扑持久化（Channel / Device / Point / Action） |
| **2** | **`NorthwardRepository`** | `AppRows`, `AppRowView`, `AppReader`, `AppConfigurationStore`, `AppDeletionStore`, `AppReferenceReader`, `AppQueueReader`, `AppQueueStore`, `AppSubRows`, `AppSubReader`, `AppSubStore`（**11 → 1**） | 北向应用与订阅持久化（App / AppSub） |
| **3** | **`ConnectorCatalogPort`** | `DriverRows`, `DriverRowView`, `DriverReader`, `DriverTemplateReader`, `PluginRows`, `PluginRowView`, `PluginReader`（**7 → 1**；合并内置与外部 UDS 驱动/插件元数据目录） | 驱动与插件元数据目录 |
| **4** | **`AuthRepository`** | `AuthenticationStore`, `UserProfileRows`, `UserProfileReader`, `RoleRows`, `RoleReader`, `RoleCodeConflicts`, `MenuRows`, `MenuReader`（**8 → 1**） | 用户、角色、菜单、会话持久化 |
| **5** | **`AuthServicePort`** | `AuthenticationAuthority`, `PermChecker`（**2 → 1**） | 认证签发与 RBAC 鉴权 |
| **6** | **`BrandingRepository`** | `BrandingReader`, `BrandingWriter`（**2 → 1**） | 站点品牌配置 |
| **7** | **`ControlRepository`** | `ControlBindingReader`, `ControlAuthorityStore`, `ControlHistoryReader`, `ControlRecoveryStore`（**4 → 1**） | 控制操作历史与权威持久化 |
| **8** | **`ControlServicePort`** | `ControlOperations`（**1 → 1**） | 控制写点/动作下发与取消服务 |
| **9** | **`SouthwardRuntimePort`** | `SouthwardManager`（删伪 `#[async_trait]`）, `ChannelRuntimeCmd`, `DriverRuntimeCmd`, `RuntimeObservationPort`, `ObservedDeviceState`（**5 → 1**） | 南向运行时管理与实时快照观测 |
| **10** | **`NorthwardRuntimePort`** | `NorthwardManager`（删伪 `#[async_trait]`）, `PluginRuntimeCmd`, `AppRuntimeCmd`, `AppSubRuntimeCmd`（**4 → 1**） | 北向运行时管理与转发状态 |
| **11** | **`CommissioningPort`** | `Commissioning`, `CommissioningStore`, `PreparedWrite`（**3 → 1**） | 现场点位探测与临时调试 |
| **12** | **`CapabilityPort`** | `Capabilities`, `CapabilityInvocation`, `CapabilityBinding`, `ObservationPublication`, `CapabilityPublication`（**5 → 1**） | 驱动/插件扩展能力调用 |
| **13** | **`ObservabilityPort`** | `HostLogging`, `ScopedLogging`, `ScopedLogTargets`, `MetricsSource`（**4 → 1**） | 运行时动态日志级别与指标观测 |
| *直删* | **随架构重构直接归零（28 个旧 Trait）** | `QuotaAlarmReader/Writer`, `QuotaJournal`, `QuotaIntentOperation`, `Registered`, `QuotaIntentFamily`, `RuntimeQuotas`, `AlarmCommitStore`, `ArtifactPublication`, `PendingPublication`, `BuiltinArtifactStore`, `DriverArtifactReader`, `DriverRegistrationStore`, `PluginArtifactReader`, `PluginRegistrationStore`, `Engineering`, `EngineeringBodyReservation`, `CaptureBinding`, `CaptureWriteRuntime`, `EngineeringCaptureStore`, `EngineeringAssetReader`, `EngineeringPublicationReader`, `PublicationSnapshot`, `NetworkStarter`, `NetworkManagement`（迁至 `ng-netd` UDS 客户端）, `WebServer`（合并入 `ng-gateway-bin` 直接编排） | 归零（原配额、C-ABI 制品、离线工程、网络管理均已退役或剥离） |

**效果**：组合根 `ng-gateway-bin` 装配 Web 路由时，从过去注入 35+ 个碎片 `Arc<dyn XxxReader/Writer>` 骤降至仅注入一个紧凑的 `AppState`（持有 ≤ 10 个聚合 Port 句柄），代码量与心智负荷同步下降 80%+。

---

## 第 5 章：错误体系彻底重构（消灭 75 行空壳与 46 变体上帝垃圾桶）

### 5.1 现状病灶精确解剖

全仓当前错误体系存在五大反模式，已严重破坏类型匹配与错误溯源能力：

1. **75 行空壳 Crate `ng-gateway-error`**：[ng-gateway-error/src/lib.rs](../../../ng-gateway-error/src/lib.rs#L1-L9) 仅装了 3 个小枚举（`CapabilityError`、`WritePointErrorKind`、`DeclarationError`），却挂成独立 `crates.io` 公共包，而全仓其余 135 个 `#[derive(Error)]` 散落他处。
2. **46 变体“上帝垃圾桶” `NGError`**：[ng-gateway-domain/src/error/mod.rs:56-185](../../../ng-gateway-domain/src/error/mod.rs#L56-L185) 将底层 AP 热点文件故障（`ApFile`/`ApChange`/`ApService`/`ApServiceFault`）、网络探测、离线工程、配额、存储、控制与认证全部塞进一个巨型枚举，并混入：
   - **7 个裸 `String` 变体**：`Error(String)`、`Msg(String)`（与 `Error` 语义完全重复）、`DriverError(String)`、`ConfigurationError(String)`、`ConfigurationConflict(String)`、`InitializationError(String)`、`InvalidStateError(String)`（另含 `ShutdownError`/`SerializationError`/`DeserializationError`/`ResourceExhausted`/`NativeRuntimeCapacity` 等更多裸 `String`）；
   - **5 个类型逃生黑洞**：`impl From<()> for NGError`（[L243](../../../ng-gateway-domain/src/error/mod.rs#L243)）、`impl From<String>`（[L249](../../../ng-gateway-domain/src/error/mod.rs#L249)）、`impl From<&str>`（[L255](../../../ng-gateway-domain/src/error/mod.rs#L255)）、`Anyhow(#[from] AnyhowError)`、`StdError(#[from] Box<dyn StdError + Send + Sync>)` 以及无语义 `NGError::None` ("Unknown error")。
3. **畸形 `NGResult` 别名强迫领域层依赖 `anyhow`**：[error/mod.rs:39](../../../ng-gateway-domain/src/error/mod.rs#L39) 写作 `pub type NGResult<T, E = NGError> = AnyhowResult<T, E>;`——用 `anyhow::Result<T, E>` 别名标准库 `Result<T, E>`，纯属历史遗留失误。
4. **SDK 错误错位与 `source()` 丢失**：[ng-gateway-sdk/src/error.rs:96-98](../../../ng-gateway-sdk/src/error.rs#L96-L98) 的 `DriverError` 内存在错位的 `NorthwardError(String)` 及拼写重复 `#[error("LoadError error: {0}")] LoadError(String)`；[L288-L299](../../../ng-gateway-sdk/src/error.rs#L288-L299) 的 `From<JsonError>` 和 `From<SendError<T>>` 用 `.to_string()` 丢弃原始 `source()` 链。
5. **Web 错误响应非标且强耦合 Actix**：[ng-gateway-web/src/response/error.rs](../../../ng-gateway-web/src/response/error.rs#L1-L250) 依赖旧 `actix_web::ResponseError` 与 `OutputBuffer`，错误体使用非标准自定义 JSON，缺乏统一机器可读错误 URI 与请求追踪号。

---

### 5.2 新分层领域错误体系（唯一真源 `crates/ng-gateway-types/src/error/`）

彻底删除 `ng-gateway-error` Crate，在 `crates/ng-gateway-types/src/error/` 下建立 **6 大正交分层领域错误枚举**（独立进程 `ng-netd::NetworkError` 与 `ng-iec61850-lint::EngineeringError` 各自闭环，绝不回流网关核心错误）：

```text
crates/ng-gateway-types/src/error/
├── mod.rs          # DomainError (顶层聚合) + DomainResult<T> = std::result::Result<T, DomainError>
├── auth.rs         # AuthError (认证/RBAC/凭据脱敏)
├── storage.rs      # StorageError (SQLite/SeaORM 事务与仓储错误，保留 #[source])
├── protocol.rs     # ProtocolError (帧解析/校验/会话/编解码，保留 #[source])
├── plugin.rs       # PluginError (细化为 DriverError / NorthwardError / ExternalPluginError + CapabilityError)
└── control.rs      # ControlError + WritePointErrorKind + WriteValueError
```

**刚性错误设计铁律（全仓强制遵守）**：
- **零黑洞转换**：严禁 `From<()>`、`From<String>`、`From<&str>`、`Error::Msg(String)`、`Error::Anyhow`、`Error::None`、`#[default]` 占位变体；
- **严禁库层 `anyhow`**：`ng-gateway-types`、`ng-gateway-spi`、`ng-gateway-common`、`ng-gateway-storage`、`ng-gateway-core`、`ng-gateway-web` 全部移除 `anyhow` 依赖（仅可执行顶层 `ng-gateway-bin`、`ng-netd`、`ng-iec61850-lint`、`ng-gateway-xtask` 在 `main()` 启动汇总处允许使用 `anyhow::Result`）；
- **完整保留 `source()` 链**：包装外部错误（`io::Error`、`serde_json::Error`、`tonic::Status`、`sea_orm::DbErr`）必须使用 `#[source]` 或 `#[from]`，禁止 `.to_string()` 抹平堆栈原因；
- **敏感信息零外泄**：`AuthError`、`StorageError` 的外部展示文本严格脱敏，绝不拼入密码、JWT、私钥、SQL 语句或内部文件路径。

#### 核心分层错误 Rust 2024 目标代码

```rust
// crates/ng-gateway-types/src/error/mod.rs
//! Layered, strongly typed domain error hierarchy for `ng-gateway`.
//!
//! Design invariants:
//! - Standard `std::result::Result<T, E>` only (no `anyhow` in library crates).
//! - Zero catch-all `From<()>`, `From<String>`, `From<&str>`, or `Msg(String)` variants.
//! - Underlying causes are always preserved via `#[source]` / `#[from]`.

pub mod auth;
pub mod control;
pub mod plugin;
pub mod protocol;
pub mod storage;

use std::io;
use std::time::Duration;

use thiserror::Error;

pub use auth::AuthError;
pub use control::{ControlError, WritePointErrorKind, WriteValueError};
pub use plugin::{CapabilityError, DriverError, ExternalPluginError, NorthwardError, PluginError};
pub use protocol::ProtocolError;
pub use storage::StorageError;

/// Standard library result alias for gateway domain services.
pub type DomainResult<T> = Result<T, DomainError>;

/// Top-level domain error aggregating bounded-context failures without type erasure.
#[derive(Debug, Error)]
pub enum DomainError {
    /// Authentication, session, or RBAC authorization failure.
    #[error(transparent)]
    Auth(#[from] AuthError),

    /// SQLite persistence, migration, or entity lookup failure.
    #[error(transparent)]
    Storage(#[from] StorageError),

    /// Field or wire protocol framing, decoding, or session state failure.
    #[error(transparent)]
    Protocol(#[from] ProtocolError),

    /// Built-in driver, built-in northward plugin, or out-of-process UDS plugin failure.
    #[error(transparent)]
    Plugin(#[from] PluginError),

    /// Control write-point / execute-action validation, authority, or execution failure.
    #[error(transparent)]
    Control(#[from] ControlError),

    /// Static or dynamic configuration failed structural or semantic validation.
    #[error("invalid configuration for `{field}`: {reason}")]
    InvalidConfig {
        field: &'static str,
        reason: String,
    },

    /// Requested mutation conflicts with current resource state or uniqueness invariant.
    #[error("resource conflict on `{resource}`: {reason}")]
    Conflict {
        resource: &'static str,
        reason: String,
    },

    /// Requested entity does not exist.
    #[error("{entity} `{id}` not found")]
    NotFound {
        entity: &'static str,
        id: String,
    },

    /// Operation is rejected because the target lifecycle state does not permit it.
    #[error("invalid lifecycle state `{current}` for operation `{operation}`")]
    InvalidState {
        operation: &'static str,
        current: &'static str,
    },

    /// Operation exceeded its configured deadline.
    #[error("operation `{operation}` timed out after {}ms", elapsed.as_millis())]
    Timeout {
        operation: &'static str,
        elapsed: Duration,
    },

    /// Subsystem is temporarily unavailable (e.g., shutting down or disconnected).
    #[error("service `{service}` is unavailable: {reason}")]
    Unavailable {
        service: &'static str,
        reason: &'static str,
    },

    /// Unclassified I/O failure with preserved OS error source.
    #[error("I/O error during `{operation}`: {source}")]
    Io {
        operation: &'static str,
        #[source]
        source: io::Error,
    },

    /// JSON serialization or deserialization failure with preserved `serde_json::Error`.
    #[error("JSON codec error during `{operation}`: {source}")]
    Json {
        operation: &'static str,
        #[source]
        source: serde_json::Error,
    },
}
```

```rust
// crates/ng-gateway-types/src/error/auth.rs
use std::error::Error as StdError;
use thiserror::Error;

/// Authentication and RBAC errors — guaranteed never to carry credentials or bearer tokens.
#[derive(Debug, Error)]
pub enum AuthError {
    #[error("invalid credentials")]
    InvalidCredentials,
    #[error("authentication session is invalid or expired")]
    InvalidSession,
    #[error("password change is required before accessing this resource")]
    PasswordChangeRequired,
    #[error("permission denied for `{action}` on `{resource}`")]
    Forbidden {
        action: &'static str,
        resource: &'static str,
    },
    #[error("cannot remove or disable the last active administrator")]
    LastAdministrator,
    #[error("signing key or authentication policy is misconfigured: {reason}")]
    Misconfigured { reason: &'static str },
    #[error("authentication backend failure")]
    Backend(#[source] Box<dyn StdError + Send + Sync>),
}

// crates/ng-gateway-types/src/error/storage.rs
use std::error::Error as StdError;
use thiserror::Error;
use uuid::Uuid;

/// Persistence and SQLite WAL+FULL transaction failures.
#[derive(Debug, Error)]
pub enum StorageError {
    #[error("{entity} `{id}` not found")]
    NotFound { entity: &'static str, id: String },
    #[error("unique constraint violated on `{entity}.{field}`")]
    UniqueViolation {
        entity: &'static str,
        field: &'static str,
    },
    #[error("foreign key reference prevents deleting `{entity}`")]
    ReferenceConflict { entity: &'static str },
    #[error("mutation on `{entity}` expected {expected} row(s), affected {affected}")]
    UnexpectedRowCount {
        entity: &'static str,
        expected: u64,
        affected: u64,
    },
    #[error("database transaction {operation_id} outcome is unconfirmed")]
    CommitUnconfirmed {
        operation_id: Uuid,
        #[source]
        source: Box<dyn StdError + Send + Sync>,
    },
    #[error("database unavailable")]
    Unavailable(#[source] Box<dyn StdError + Send + Sync>),
    #[error("database query failure")]
    Query(#[source] Box<dyn StdError + Send + Sync>),
}

// crates/ng-gateway-types/src/error/protocol.rs
use std::io;
use thiserror::Error;

/// Industrial wire-protocol framing, decoding, and transport failures.
#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("{protocol} frame malformed: {reason}")]
    MalformedFrame {
        protocol: &'static str,
        reason: String,
    },
    #[error("{protocol} checksum/CRC mismatch")]
    ChecksumMismatch { protocol: &'static str },
    #[error("{protocol} peer returned exception code {code}: {detail}")]
    PeerException {
        protocol: &'static str,
        code: u32,
        detail: String,
    },
    #[error("{protocol} session disconnected")]
    Disconnected {
        protocol: &'static str,
        #[source]
        source: Option<io::Error>,
    },
    #[error("{protocol} codec failure")]
    Codec {
        protocol: &'static str,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
}

// crates/ng-gateway-types/src/error/plugin.rs
use std::time::Duration;
use thiserror::Error;
use crate::error::protocol::ProtocolError;

/// Unified extension error covering built-in drivers, built-in plugins, and UDS external plugins.
#[derive(Debug, Error)]
pub enum PluginError {
    #[error(transparent)]
    Driver(#[from] DriverError),
    #[error(transparent)]
    Northward(#[from] NorthwardError),
    #[error(transparent)]
    External(#[from] ExternalPluginError),
    #[error(transparent)]
    Capability(#[from] CapabilityError),
}

/// Built-in southward driver error (removed misnamed `NorthwardError` & `LoadError error` typo).
#[derive(Debug, Error)]
pub enum DriverError {
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
    #[error("driver `{driver}` is not connected")]
    NotConnected { driver: &'static str },
    #[error("invalid driver configuration for `{field}`: {reason}")]
    Configuration { field: &'static str, reason: String },
    #[error("collection plan compilation failed: {reason}")]
    Planner { reason: String },
    #[error("driver operation timed out after {}ms", elapsed.as_millis())]
    Timeout { elapsed: Duration },
    #[error("driver capability `{capability_id}` is not supported")]
    CapabilityNotSupported { capability_id: &'static str },
    #[error("driver runtime actor is stopped or unreachable")]
    Unreachable,
}

/// Built-in northward plugin error (preserves `serde_json::Error` & transport causes via `#[source]`).
#[derive(Debug, Error)]
pub enum NorthwardError {
    #[error("not connected to northward target `{platform}`")]
    NotConnected { platform: &'static str },
    #[error("northward queue for `{platform}` is full")]
    QueueFull { platform: &'static str },
    #[error("authentication failed for `{platform}`: {reason}")]
    AuthenticationFailed { platform: &'static str, reason: String },
    #[error("failed to publish payload to `{platform}`")]
    PublishFailed {
        platform: &'static str,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("payload serialization failed")]
    Serialization(#[from] serde_json::Error),
    #[error("northward configuration error for `{field}`: {reason}")]
    Configuration { field: &'static str, reason: String },
    #[error("operation `{operation}` timed out after {}ms", elapsed.as_millis())]
    Timeout { operation: &'static str, elapsed: Duration },
}

/// Out-of-process gRPC-over-UDS external plugin error.
#[derive(Debug, Error)]
pub enum ExternalPluginError {
    #[error("external plugin `{plugin_id}` process exited unexpectedly (code {exit_code:?})")]
    ProcessCrashed { plugin_id: String, exit_code: Option<i32> },
    #[error("external plugin `{plugin_id}` handshake failed: {reason}")]
    HandshakeFailed { plugin_id: String, reason: String },
    #[error("external plugin `{plugin_id}` RPC failed with gRPC code {grpc_code}: {message}")]
    RpcStatus { plugin_id: String, grpc_code: i32, message: String },
}

/// Absorbed from deleted 75-LOC `ng-gateway-error::capability`.
#[derive(Debug, Error)]
pub enum CapabilityError {
    #[error("capability `{capability_id}` is not supported")]
    Unsupported { capability_id: String },
    #[error("capability configuration error: {reason}")]
    Configuration { reason: String },
    #[error("capability timed out after {}ms", elapsed.as_millis())]
    Timeout { elapsed: Duration },
    #[error("capability execution failed")]
    Execution(#[source] Box<dyn std::error::Error + Send + Sync>),
}

// crates/ng-gateway-types/src/error/control.rs
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Absorbed from deleted `ng-gateway-error::control` (removed `ByteBudget` `ResourceExhausted`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WritePointErrorKind {
    NotFound,
    NotWritable,
    AccessDenied,
    TypeMismatch,
    OutOfRange,
    InvalidState,
    NotConnected,
    QueueTimeout,
    InvalidRequest,
    DriverError,
}

#[derive(Debug, Error)]
pub enum WriteValueError {
    #[error("value type mismatch: expected {expected}, got {actual}")]
    TypeMismatch { expected: &'static str, actual: &'static str },
    #[error("value out of permitted range [{min}, {max}]")]
    OutOfRange { min: String, max: String },
}

#[derive(Debug, Error)]
pub enum ControlError {
    #[error("point write rejected ({kind:?}): {reason}")]
    PointWriteRejected {
        kind: WritePointErrorKind,
        reason: &'static str,
    },
    #[error(transparent)]
    WriteValue(#[from] WriteValueError),
    #[error("control route is unavailable for device `{device_id}`")]
    RouteUnavailable { device_id: i32 },
    #[error("control authority has been revoked for device `{device_id}`")]
    AuthorityRevoked { device_id: i32 },
    #[error("control operation `{operation_id}` cannot be cancelled in stage `{stage}`")]
    CancellationRejected { operation_id: String, stage: &'static str },
}
```

---

### 5.3 RFC 9457 Problem Details（`application/problem+json`）统一 HTTP 映射接口

在 `crates/ng-gateway-web/src/error.rs` 中，全面采用 **IETF RFC 9457**（取代旧 RFC 7807 与非标 `WebError` 序列化）作为 Axum 0.8 唯一错误出口。服务端完整记录 `source()` 链用于排障，客户端永远只收到安全、脱敏、结构化、机器可读的 `ProblemDetail`：

```rust
// crates/ng-gateway-web/src/error.rs
use std::error::Error as StdError;

use axum::{
    Json,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use ng_gateway_types::error::{
    AuthError, ControlError, DomainError, PluginError, ProtocolError, StorageError,
    WritePointErrorKind,
};
use serde::Serialize;

const PROBLEM_JSON_CONTENT_TYPE: HeaderValue =
    HeaderValue::from_static("application/problem+json");
const PROBLEM_BASE_URI: &str = "https://ng-gateway.dev/problems/";

/// RFC 9457 Problem Details wire representation (`application/problem+json`).
#[derive(Debug, Serialize)]
pub struct ProblemDetail {
    /// Stable URI identifying the problem type (e.g. `https://ng-gateway.dev/problems/conflict`).
    #[serde(rename = "type")]
    pub problem_type: String,
    /// Short, human-readable summary of the problem type.
    pub title: &'static str,
    /// HTTP status code generated by the origin server.
    pub status: u16,
    /// Safe, actionable explanation specific to this occurrence (never leaks secrets/SQL).
    pub detail: String,
    /// Optional request URI path where the problem occurred.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    /// Stable machine-readable error code for frontend i18n mapping (e.g. `AUTH_INVALID_SESSION`).
    pub code: &'static str,
    /// Correlated request trace identifier from `tower-http::request_id`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    /// Optional field-level validation errors for `422 Unprocessable Entity`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<FieldViolation>,
}

/// Structured field violation extension member under RFC 9457.
#[derive(Debug, Serialize)]
pub struct FieldViolation {
    pub field: String,
    pub code: &'static str,
    pub message: String,
}

/// Trait implemented by domain/web error types to project deterministically onto RFC 9457.
pub trait IntoProblemDetail {
    fn status_code(&self) -> StatusCode;
    fn problem_slug(&self) -> &'static str;
    fn error_code(&self) -> &'static str;
    fn title(&self) -> &'static str;
    fn public_detail(&self) -> String;
    fn is_server_fault(&self) -> bool {
        self.status_code().is_server_error()
    }
}

/// Unified Axum handler error wrapper carrying request context (`instance`, `trace_id`).
#[derive(Debug)]
pub struct ApiError {
    inner: DomainError,
    instance: Option<String>,
    trace_id: Option<String>,
    violations: Vec<FieldViolation>,
}

impl From<DomainError> for ApiError {
    fn from(inner: DomainError) -> Self {
        Self {
            inner,
            instance: None,
            trace_id: None,
            violations: Vec::new(),
        }
    }
}

impl ApiError {
    #[inline]
    pub fn with_context(mut self, instance: String, trace_id: Option<String>) -> Self {
        self.instance = Some(instance);
        self.trace_id = trace_id;
        self
    }

    pub fn validation(detail: impl Into<String>, violations: Vec<FieldViolation>) -> Self {
        Self {
            inner: DomainError::InvalidConfig {
                field: "request",
                reason: detail.into(),
            },
            instance: None,
            trace_id: None,
            violations,
        }
    }
}

impl IntoProblemDetail for DomainError {
    fn status_code(&self) -> StatusCode {
        match self {
            Self::Auth(AuthError::InvalidCredentials | AuthError::InvalidSession) => {
                StatusCode::UNAUTHORIZED
            }
            Self::Auth(AuthError::Forbidden { .. } | AuthError::PasswordChangeRequired) => {
                StatusCode::FORBIDDEN
            }
            Self::Auth(AuthError::LastAdministrator) | Self::Conflict { .. } => {
                StatusCode::CONFLICT
            }
            Self::Storage(StorageError::NotFound { .. }) | Self::NotFound { .. } => {
                StatusCode::NOT_FOUND
            }
            Self::Storage(StorageError::UniqueViolation { .. } | StorageError::ReferenceConflict { .. }) => {
                StatusCode::CONFLICT
            }
            Self::InvalidConfig { .. } | Self::Control(ControlError::WriteValue(_)) => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
            Self::Control(ControlError::PointWriteRejected { kind, .. }) => match kind {
                WritePointErrorKind::NotFound => StatusCode::NOT_FOUND,
                WritePointErrorKind::AccessDenied => StatusCode::FORBIDDEN,
                WritePointErrorKind::NotConnected => StatusCode::SERVICE_UNAVAILABLE,
                WritePointErrorKind::QueueTimeout => StatusCode::GATEWAY_TIMEOUT,
                WritePointErrorKind::DriverError => StatusCode::BAD_GATEWAY,
                _ => StatusCode::UNPROCESSABLE_ENTITY,
            },
            Self::InvalidState { .. } | Self::Control(_) => StatusCode::CONFLICT,
            Self::Timeout { .. } => StatusCode::GATEWAY_TIMEOUT,
            Self::Unavailable { .. }
            | Self::Storage(StorageError::Unavailable(_))
            | Self::Auth(AuthError::Misconfigured { .. } | AuthError::Backend(_)) => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            Self::Protocol(ProtocolError::Disconnected { .. } | ProtocolError::PeerException { .. })
            | Self::Plugin(_) => StatusCode::BAD_GATEWAY,
            Self::Protocol(_) | Self::Json { .. } => StatusCode::BAD_REQUEST,
            Self::Storage(_) | Self::Io { .. } => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn problem_slug(&self) -> &'static str {
        match self {
            Self::Auth(_) => "authentication-error",
            Self::Storage(StorageError::NotFound { .. }) | Self::NotFound { .. } => "not-found",
            Self::Conflict { .. }
            | Self::Storage(StorageError::UniqueViolation { .. } | StorageError::ReferenceConflict { .. }) => {
                "resource-conflict"
            }
            Self::InvalidConfig { .. } => "validation-failed",
            Self::Control(_) => "control-rejected",
            Self::Protocol(_) | Self::Plugin(_) => "upstream-connector-error",
            Self::Timeout { .. } => "operation-timeout",
            Self::Unavailable { .. } => "service-unavailable",
            _ => "internal-error",
        }
    }

    fn error_code(&self) -> &'static str {
        match self {
            Self::Auth(AuthError::InvalidCredentials) => "AUTH_INVALID_CREDENTIALS",
            Self::Auth(AuthError::InvalidSession) => "AUTH_INVALID_SESSION",
            Self::Auth(AuthError::PasswordChangeRequired) => "AUTH_PASSWORD_CHANGE_REQUIRED",
            Self::Auth(AuthError::Forbidden { .. }) => "AUTH_FORBIDDEN",
            Self::Auth(AuthError::LastAdministrator) => "AUTH_LAST_ADMINISTRATOR",
            Self::NotFound { .. } | Self::Storage(StorageError::NotFound { .. }) => "RESOURCE_NOT_FOUND",
            Self::Conflict { .. } | Self::Storage(StorageError::UniqueViolation { .. }) => "RESOURCE_CONFLICT",
            Self::Storage(StorageError::ReferenceConflict { .. }) => "RESOURCE_IN_USE",
            Self::InvalidConfig { .. } => "VALIDATION_FAILED",
            Self::Control(_) => "CONTROL_FAILED",
            Self::Timeout { .. } => "OPERATION_TIMEOUT",
            Self::Unavailable { .. } => "SERVICE_UNAVAILABLE",
            Self::Plugin(PluginError::External(_)) => "EXTERNAL_PLUGIN_ERROR",
            Self::Plugin(_) | Self::Protocol(_) => "CONNECTOR_ERROR",
            _ => "INTERNAL_SERVER_ERROR",
        }
    }

    fn title(&self) -> &'static str {
        self.status_code().canonical_reason().unwrap_or("Error")
    }

    fn public_detail(&self) -> String {
        // Never leak raw SQLite, OS path, or internal I/O internals to HTTP callers.
        if self.is_server_fault() {
            return "An internal gateway error occurred; inspect server logs with trace_id.".into();
        }
        self.to_string()
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = self.inner.status_code();
        if self.inner.is_server_fault() {
            tracing::error!(
                error = %self.inner,
                source = ?self.inner.source(),
                trace_id = ?self.trace_id,
                code = self.inner.error_code(),
                "HTTP request failed with server fault"
            );
        } else {
            tracing::debug!(
                error = %self.inner,
                trace_id = ?self.trace_id,
                code = self.inner.error_code(),
                "HTTP request rejected"
            );
        }

        let payload = ProblemDetail {
            problem_type: format!("{PROBLEM_BASE_URI}{}", self.inner.problem_slug()),
            title: self.inner.title(),
            status: status.as_u16(),
            detail: self.inner.public_detail(),
            instance: self.instance,
            code: self.inner.error_code(),
            trace_id: self.trace_id,
            errors: self.violations,
        };

        let mut response = (status, Json(payload)).into_response();
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, PROBLEM_JSON_CONTENT_TYPE);
        response
    }
}
```

---

## 第 6 章：大文件与巨型函数拆解清单

配合 `clippy.toml` 的 `too-many-lines-threshold = 150` 与 `cognitive-complexity-threshold = 30`，对全仓 Top 10 超大生产文件（>2,000 行）与 Top 10 高圈复杂度函数（≥300 行）执行系统性解体。

### 6.1 Top 10 超大生产源文件精准拆解方案

| 排名 | 旧文件（纯生产行 + 内联测试行） | 32-Crate 拓扑处置 + 精准模块拆分方案 | 拆分后单文件上限 |
| :-: | :--- | :--- | :---: |
| **1** | [ng-gateway-core/src/network/platform/linux.rs](../../../ng-gateway-core/src/network/platform/linux.rs#L1-L4561)（4,466 + 95） | **整域迁出至独立进程 `crates/ng-netd`**，按职责拆为 7 模块：<br>`src/linux/{mod.rs, dbus.rs, ethernet.rs, wifi.rs, ap.rs, routing.rs, rollback.rs}` | ≤ 700 行 |
| **2** | [ng-gateway-domain/src/settings.rs](../../../ng-gateway-domain/src/settings.rs#L1-L4350)（4,244 + 106） | **先删 1,800+ 行配额/ByteBudget 结构体**（15 个 `*QuotaLimits`、`NativeLibrarySettings`、`Engineering*QuotaLimits`），再迁至 `crates/ng-gateway-common/src/settings/` 拆为 8 子模块：<br>`{mod.rs, general.rs, logging.rs, collector.rs, web.rs, auth.rs, storage.rs, connector.rs}`（原子快照包装器放入 `atomic.rs`） | ≤ 400 行 |
| **3** | [ng-gateway-sdk/src/ui_schema/mod.rs](../../../ng-gateway-sdk/src/ui_schema/mod.rs#L1-L3890)（3,549 + 341） | **彻底解耦 UI 声明与 Excel 引擎**：<br>① 纯声明式 Schema 迁入 `crates/ng-gateway-spi/src/ui_schema/{mod.rs, ast.rs, rules.rs, text.rs, flatten.rs}`（~1,200 行）；<br>② Excel 模板读写/解析/校验（[L2221-L3550](../../../ng-gateway-sdk/src/ui_schema/mod.rs#L2221-L3550)）迁入 `crates/ng-gateway-web/src/excel/{mod.rs, reader.rs, writer.rs, validator.rs}` | ≤ 500 行 |
| **4** | [ng-gateway-core/src/gateway/mod.rs](../../../ng-gateway-core/src/gateway/mod.rs#L1-L3341)（3,338 + 3） | **直接删除 605 行 `confirm_quota_startup` 与 16 个 `*quota()` 快照方法 + 218 行导入墙**（净减 ~1,500 行！），剩余核心拆入 `crates/ng-gateway-core/src/gateway/`：<br>`{mod.rs, bootstrap.rs, lifecycle.rs, control_facade.rs, runtime_cmd.rs}` | ≤ 450 行 |
| **5** | [ng-gateway-southward/iec61850/src/session/mod.rs](../../../ng-gateway-southward/iec61850/src/session/mod.rs#L1-L2996)（2,937 + 59） | 迁入 `drivers/ng-driver-iec61850/src/session/`，彻底拆解 844 行 `run_owner` 为显式状态机 6 模块（详见 6.2 节）：<br>`{mod.rs, verify.rs, discovery.rs, poll_scheduler.rs, control_txn.rs, reporting.rs, owner_loop.rs}` | ≤ 500 行 |
| **6** | [ng-gateway-protocols/iec61850/src/nsd/set.rs](../../../ng-gateway-protocols/iec61850/src/nsd/set.rs#L1-L2863)（2,863 + 0） | 迁入 `protocols/ng-proto-iec61850/src/nsd/set/`，按编译阶段拆分：<br>`{mod.rs, index.rs, lineage.rs, resolve.rs, graph.rs, budget.rs}` | ≤ 550 行 |
| **7** | [ng-gateway-core/src/northward/actor/mod.rs](../../../ng-gateway-core/src/northward/actor/mod.rs#L1-L2484)（2,468 + 16） | 删 `ByteLease`/`DataLease` 记账代码（净减 ~600 行），按 Actor 生命周期与通道职责拆分：<br>`crates/ng-gateway-core/src/northward/actor/{mod.rs, lifecycle.rs, pump.rs, buffer.rs, control_reply.rs}` | ≤ 450 行 |
| **8** | [ng-gateway-core/src/control/mod.rs](../../../ng-gateway-core/src/control/mod.rs#L1-L2392)（2,377 + 15） | 删 `DataLease`/`ControlAdmissionQuota`（净减 ~500 行），拆为协调器与状态机两层：<br>`crates/ng-gateway-core/src/control/{mod.rs, coordinator.rs, progress.rs, sbo_fsm.rs, cancellation.rs}` | ≤ 450 行 |
| **9** | [ng-gateway-core/src/northward/latest_delivery.rs](../../../ng-gateway-core/src/northward/latest_delivery.rs#L1-L4442)（2,348 + **2,094 测试**） | **第一步**：将 2,094 行内联单元测试外置为 `crates/ng-gateway-core/tests/northward_latest_delivery.rs`；<br>**第二步**：生产逻辑按调度结构拆为 `latest_delivery/{mod.rs, group.rs, retry_index.rs, repair.rs, barrier.rs}` | ≤ 500 行 |
| **10** | [ng-gateway-sdk/src/ffi/abi.rs](../../../ng-gateway-sdk/src/ffi/abi.rs#L1-L2331)（2,331 + 0） | **100% 彻底删除**（随 `cdylib` C-ABI v5 退役归零，零迁移工作量） | **0 行（删除）** |

---

### 6.2 ≥300 行超高圈复杂度热点函数拆解蓝图

#### 6.2.1 头号热点：`iec61850/src/session/mod.rs::run_owner`（844 行 / 圈复杂度 ~263）显式状态机拆解

当前 [run_owner](../../../ng-gateway-southward/iec61850/src/session/mod.rs#L2093-L2933) 把连接保活、轮询排程（`PollWork`）、异步 PDU 请求/响应匹配（`Flight`/`EarlyResponse`）、SBO/CO 控制作业（`ControlJob`）、报告流驱动（`ReportOwnerEpoch`）以及取消/超时分支全部揉进一个巨型 `loop { tokio::select! { ... } }` 中。重构后抽离为**无 I/O 状态机 `MmsOwnerState` + 薄 `tokio::select!` 事件泵（主函数 ≤ 100 行）**：

```mermaid
flowchart LR
    LOOP["owner_loop.rs<br/>run_owner() ≤ 100 行<br/>仅做 tokio::select! 事件分发"]
    STATE["MmsOwnerState (纯内存状态机)"]
    POLL["poll_scheduler.rs<br/>dispatch_ready_polls() / handle_poll_response()"]
    CTRL["control_txn.rs<br/>start_control_job() / advance_sbo_state()"]
    RPT["reporting.rs<br/>handle_unconfirmed_report() / sync_rcb()"]
    RX["pdu_router.rs<br/>demux_incoming_pdu() / handle_early_response()"]

    LOOP -->|"Timer Tick"| POLL
    LOOP -->|"ControlJob rx"| CTRL
    LOOP -->|"TCP Read PDU"| RX
    RX -->|"Confirmed Response"| POLL
    RX -->|"Control Ack"| CTRL
    RX -->|"Unconfirmed Report"| RPT
    POLL --> STATE
    CTRL --> STATE
    RPT --> STATE
```

```rust
// drivers/ng-driver-iec61850/src/session/owner_loop.rs (目标结构 ≤ 100 行)
pub(crate) async fn run_owner(
    mut transport: MmsTransport,
    mut requests: OwnerRequests,
    mut state: MmsOwnerState,
    cancel: CancellationToken,
) -> OwnerExit {
    loop {
        let next_deadline = state.next_deadline();
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return state.finish_cancelled(&mut requests);
            }
            frame = transport.next_pdu() => {
                match pdu_router::handle_frame(&mut state, &mut transport, frame).await {
                    ControlFlow::Continue(()) => {}
                    ControlFlow::Break(exit) => return exit,
                }
            }
            job = requests.controls.recv(), if state.can_accept_control() => {
                if let Some(job) = job {
                    control_txn::enqueue_and_dispatch(&mut state, &mut transport, job).await;
                }
            }
            () = sleep_until_opt(next_deadline) => {
                poll_scheduler::on_timer_tick(&mut state, &mut transport).await;
            }
        }
    }
}
```

#### 6.2.2 其余 9 个 ≥300 行超高圈复杂度函数拆解清单

| 排名 | 函数名与精确位置 | 现行数 / 估算分支 | 目标 Crate 与精准拆解方案 |
| :-: | :--- | :---: | :--- |
| **2** | `replay` — [ng-gateway-engineering/iec61850/src/mms_replay.rs:654-1291](../../../ng-gateway-engineering/iec61850/src/mms_replay.rs#L654-L1291) | 638 / ~206 | 迁入 `crates/ng-iec61850-lint/src/mms_replay/`，拆为 `decoder.rs`（报文解码）、`matcher.rs`（事务匹配）、`collector.rs`（观测聚合）三阶段管道，单函数 ≤ 100 行 |
| **3** | `run` — [ng-gateway-southward/iec61850/src/report_stream.rs:482-833](../../../ng-gateway-southward/iec61850/src/report_stream.rs#L482-L833) | 352 / ~162 | 拆出独立 `ReportStreamState`（RCB 启用、GI 触发、序号漂移重同步），事件循环压缩至 ≤ 90 行 |
| **4** | `from_observations` — [ng-gateway-protocols/iec61850/src/engineering/observation.rs:391-932](../../../ng-gateway-protocols/iec61850/src/engineering/observation.rs#L391-L932) | 542 / ~144 | 按 IEC 61850 层次拆为 `build_ied_tree()`、`resolve_logical_devices()`、`bind_data_attributes()` 与 `validate_consistency()` 4 个纯函数 |
| **5** | `compile` — [ng-gateway-core/src/engineering/namespace.rs:134-644](../../../ng-gateway-core/src/engineering/namespace.rs#L134-L644) | 511 / ~141 | 整体迁出主网关进入 `crates/ng-iec61850-lint/src/compiler/namespace.rs`，按 Pass 拆分为 `load_sources` → `merge_nsd` → `emit_artifact` |
| **6** | `compile` — [ng-gateway-core/src/engineering/mapping.rs:249-644](../../../ng-gateway-core/src/engineering/mapping.rs#L249-L644) | 396 / ~134 | 迁入 `crates/ng-iec61850-lint/src/compiler/mapping.rs`，拆分点位映射表解析、类型相容性校验与诊断汇总 |
| **7** | `run_connection_with_stream` — [ng-gateway-southward/iec104/src/connection/io.rs:33-446](../../../ng-gateway-southward/iec104/src/connection/io.rs#L33-L446) | 414 / ~129 | 利用 `ng-proto-iec104` Sans-IO 思想，抽出无 I/O `Iec104LinkFsm` 管理 `k/w/t1/t2/t3` 滑动窗口与 S/U 帧应答，`io.rs` 仅剩 ≤ 100 行读写泵 |
| **8** | `parse` — [ng-gateway-protocols/iec61850/src/xml/mod.rs:267-849](../../../ng-gateway-protocols/iec61850/src/xml/mod.rs#L267-L849) | 583 / ~128 | 拆分为分节点解析子函数（`parse_header`、`parse_substation`、`parse_communication`、`parse_ied`、`parse_data_type_templates`） |
| **9** | `capture` — [ng-gateway-core/src/engineering/capture.rs:248-660](../../../ng-gateway-core/src/engineering/capture.rs#L248-L660) | 413 / ~116 | 迁入 `crates/ng-iec61850-lint/src/capture.rs`（离线抓包分析），拆离抓包过滤、时间窗切片与输出归档 |
| **10** | `confirm_quota_startup` — [ng-gateway-core/src/gateway/mod.rs:1033-1635](../../../ng-gateway-core/src/gateway/mod.rs#L1033-L1635) | 605 / ~82 | **100% 彻底删除**（随 `ByteBudget` 与全局配额子系统退役归零）；另拆解 `control/mod.rs::finish`（325 行）为 `sbo_fsm.rs` 按终态分派的子函数 |

### 6.3 14 个驱动/插件声明式 `metadata.rs`（350–760 行重复样板）瘦身方案

针对 ThingsBoard（`build_metadata` 763 行）、DNP3/IEC104/Modbus（`build_channel_nodes` 462–487 行）、Kafka/Pulsar（`build_*_event_group` 323–484 行）等纯声明式 UI Schema 构建噪音，由独立 `proc-macro` Crate **`crates/ng-gateway-macros`** 提供 **`#[derive(DriverMetadata)]`**（并由 `ng-gateway-spi` 统一重导出，详见文档 06 §1.3），从强类型配置结构体单一真源直接派生 `DriverSchemas`、运行时范围校验与 `#[metadata(secret)]` 敏感路径清单，将每个驱动 500–1,500 行手写 `metadata.rs` 压缩至 **0 行独立元数据文件**，彻底消除 `too_many_lines` 噪声与配置漂移。

---

## 第 7 章：`ng-gateway-plugin-sdk` 唯一 `crates.io` 发布规范

### 7.1 锁定发布红线（零例外）

- **唯一公开发布 Crate**：`crates/ng-gateway-plugin-sdk`（`publish = true`），独立 SemVer 版本号（从 `0.1.0` 起步，不绑定主网关 `workspace.package.version`）。
- **全部私有 Crate（31 个 `publish = false`）**：其余 11 个核心 Crate（含 `ng-gateway-macros`）+ **全部 6 个纯协议 Crate（`ng-proto-*`）** + 10 个内置驱动 + 4 个内置插件，**全部强制 `publish = false`**。
- **零私有依赖硬约束**：`ng-gateway-plugin-sdk/Cargo.toml` 严禁引用任何 `path = "..."` 的私有 Workspace Crate；仅允许声明来自 `crates.io` 的稳定公共依赖。

### 7.2 `crates/ng-gateway-plugin-sdk` 完整包结构与清单设计

```text
crates/ng-gateway-plugin-sdk/
├── Cargo.toml                 # publish = true, 独立 version = "0.1.0", 零私有依赖
├── README.md                  # 10 分钟上手外部驱动/插件示例（同步展示于 crates.io / docs.rs）
├── src/
│   ├── lib.rs                 # 精炼公共 API 门面（唯一允许为外部调用者组织内部模块的 Crate）
│   ├── proto/                 # 预生成的 prost/tonic 代码（由 `cargo xtask proto` 生成并提交，外部开发者无需安装 protoc！）
│   │   ├── mod.rs
│   │   └── ng.gateway.plugin.v1.rs
│   ├── value.rs               # 外部插件侧 ergonomic Value/Sample/Error 转换包装
│   ├── driver.rs              # `ExternalDriver` 原生 Rust 2024 异步 Trait
│   ├── plugin.rs              # `ExternalPlugin` 原生 Rust 2024 异步 Trait
│   ├── batcher.rs             # 内置微批缓冲（Micro-Batcher）：按时间窗/条数自动合批降低 UDS IPC 开销
│   ├── runtime.rs             # 电池全包启动器：监听 NG_PLUGIN_SOCKET UDS、握手、心跳、日志流桥接、SIGTERM 排空
│   └── host.rs                # `#[cfg(feature = "host")]` 宿主端复用 Client/Server Stub（零双份代码）
└── examples/
    ├── echo_driver.rs
    └── webhook_plugin.rs
```

```toml
# crates/ng-gateway-plugin-sdk/Cargo.toml
[package]
name = "ng-gateway-plugin-sdk"
version = "0.1.0"
edition.workspace = true
rust-version.workspace = true
license.workspace = true
repository.workspace = true
publish = true
description = "Official Rust SDK for out-of-process gRPC-over-UDS southward drivers and northward plugins for ng-gateway."
readme = "README.md"
keywords = ["iot", "iiot", "gateway", "grpc", "plugin"]
categories = ["network-programming", "asynchronous", "api-bindings"]

[features]
default = ["plugin-runtime"]
# External plugin process runtime (UDS server/client, micro-batching, signal drain, log bridge).
plugin-runtime = ["tokio/rt-multi-thread", "tokio/signal", "tokio/net"]
# Host-side gRPC adapter consumed by `ng-gateway-core` so host & SDK share one wire definition.
host = ["tokio/net"]

[dependencies]
bytes        = "1.12.1"
futures-util = "0.3.34"
hyper-util   = { version = "0.1", features = ["tokio"] }
prost        = "0.14.4"
prost-types  = "0.14.4"
serde        = { version = "1.0.229", features = ["derive"] }
serde_json   = "1.0.154"
thiserror    = "2.0.21"
tokio        = { version = "1.55.1", default-features = false, features = ["sync", "time", "macros"] }
tokio-stream = { version = "0.1.19", features = ["net"] }
tonic        = { version = "0.14.11", default-features = false, features = ["codegen", "transport", "router"] }
tonic-prost  = "0.14"
tower        = { version = "0.5", default-features = false, features = ["util"] }
tracing      = "0.1.44"

[lints]
workspace = true
```

#### 外部插件核心 Ergonomic Trait 概览（Rust 2024 原生 AFIT）

```rust
// crates/ng-gateway-plugin-sdk/src/driver.rs
use std::future::Future;
use crate::proto::v1::{
    ActionRequest, ActionResponse, CapabilitiesReply, CollectionBatch, PointWriteRequest,
    PointWriteResponse,
};

/// Implement this trait to ship an out-of-process southward driver in Rust.
/// The SDK runtime owns UDS listener/client transport, handshake, heartbeat,
/// micro-batching, structured log forwarding, and SIGTERM graceful drain.
pub trait ExternalDriver: Send + Sync + 'static {
    /// Static driver identity & declarative UI configuration schema.
    fn capabilities(&self) -> CapabilitiesReply;

    /// Drive telemetry collection into the SDK micro-batcher sink until `shutdown` triggers.
    fn run_collection(
        &self,
        sink: BatchSink,
        shutdown: ShutdownSignal,
    ) -> impl Future<Output = Result<(), SdkError>> + Send;

    /// Handle a single point-write command from the gateway.
    fn write_point(
        &self,
        request: PointWriteRequest,
    ) -> impl Future<Output = Result<PointWriteResponse, SdkError>> + Send;

    /// Handle a parameterized action execution from the gateway.
    fn execute_action(
        &self,
        request: ActionRequest,
    ) -> impl Future<Output = Result<ActionResponse, SdkError>> + Send;
}
```

### 7.3 `cargo-semver-checks` + `release-plz` + Trusted Publishing CI 门禁

彻底删除原 `ng-gateway-xtask/src/sdk/` 的 8,973 行手写发布验证器，全部换用 Rust 社区标准 CI 工具链：

```yaml
# .github/workflows/plugin-sdk-release.yml
name: Plugin SDK SemVer & Release Gate
on:
  pull_request:
    paths:
      - "crates/ng-gateway-plugin-sdk/**"
      - "proto/**"
  push:
    branches: ["main"]
    paths:
      - "crates/ng-gateway-plugin-sdk/**"
      - "proto/**"

permissions:
  contents: write
  pull-requests: write
  id-token: write # Required for crates.io Trusted Publishing (OIDC, zero long-lived API tokens)

jobs:
  verify-sdk-boundary:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - name: Verify zero private workspace dependencies & package integrity
        run: |
          cargo metadata --no-deps --format-version 1 \
            | jq -e '.packages[] | select(.name == "ng-gateway-plugin-sdk") | .dependencies | all(.path == null)'
          cargo publish -p ng-gateway-plugin-sdk --dry-run --locked
      - name: Verify Rustdoc builds cleanly without broken intra-doc links
        env:
          RUSTDOCFLAGS: "-D warnings"
        run: cargo doc -p ng-gateway-plugin-sdk --no-deps --all-features
      - name: Run cargo-semver-checks against latest published version
        uses: obi1kenobi/cargo-semver-checks-action@v2
        with:
          package: ng-gateway-plugin-sdk
          features: "plugin-runtime,host"
      - name: Verify Protobuf wire compatibility & lints via Buf
        run: |
          buf lint proto
          buf breaking proto --against 'https://github.com/shiyuecamus/ng-gateway.git#branch=main,subdir=proto'

  release-plz:
    if: github.event_name == 'push' && github.ref == 'refs/heads/main'
    needs: [verify-sdk-boundary]
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0
      - uses: release-plz/action@v0.5
        env:
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
        with:
          command: release-pr
```

### 7.4 Protobuf 契约 BSR 与 GitHub Release 多语言发布流程

在 `proto/buf.yaml` 中锁定契约仓库标识 `buf.build/ng-gateway/plugin`，使 Go、Python、C#、C++ 外部插件团队无需接触 Rust 源码即可一键生成强类型桩代码：

```yaml
# proto/buf.yaml
version: v2
modules:
  - path: .
    name: buf.build/ng-gateway/plugin
lint:
  use:
    - STANDARD
breaking:
  use:
    - WIRE_JSON
```

**发布双通道流程**：
1. **Buf Schema Registry (BSR)**：每次打 `plugin-sdk-vX.Y.Z` Tag 时，CI 执行 `buf push proto --tag vX.Y.Z`，直接向 `buf.build/ng-gateway/plugin` 推送版本化多语言模块（自动生成 Go/Python/TS/C++ 远程插件包）；
2. **GitHub Release 离线归档**：同期将 `proto/ng/gateway/plugin/v1/*.proto` + `descriptor.binpb` + `SHA256SUMS` 附带至 GitHub Release 资产，满足工业现场内网隔离环境的离线代码生成需求；
3. **契约同步守卫**：`cargo xtask proto --check` 在 CI 中校验 `crates/ng-gateway-plugin-sdk/src/proto/` 预生成代码与 `proto/` 字节一致，零漂移。

### 7.5 旧 `0.7.0` 四件套弃用策略与标准公告模板

严格遵守 `crates.io` 不可变生态礼仪：**对旧 `0.7.0` 四件套（`ng-gateway-error`、`ng-gateway-models`、`ng-gateway-plugin-wire`、`ng-gateway-sdk`）永久保留不 `yank`**（避免破坏已锁定 `=0.7.0` 的历史构建），永久冻结不再发布 `0.8.0+`，在主仓库 `README.md`、`CHANGELOG.md`、GitHub Release 及（可选）最后一次仅更新 README 的弃用声明中使用如下统一公告模板：

```markdown
> [!WARNING]
> **DEPRECATION NOTICE (ng-gateway 0.7.0 C-ABI SDK Suite)**
>
> The `0.7.0` crate suite (`ng-gateway-sdk`, `ng-gateway-models`, `ng-gateway-error`,
> and `ng-gateway-plugin-wire`) was designed for the legacy in-process C-ABI v5 `cdylib`
> extension model and is now **deprecated and frozen**. Existing `0.7.0` versions remain
> available (not yanked) on crates.io so legacy builds continue to work.
>
> **Migration path for external drivers & plugins:**
> - **Rust developers**: Migrate to [`ng-gateway-plugin-sdk`](https://crates.io/crates/ng-gateway-plugin-sdk),
>   a single zero-private-dependency crate providing out-of-process gRPC-over-UDS transport,
>   micro-batching, health heartbeats, and crash isolation without ABI version lock-in.
> - **Go / Python / C++ / C# developers**: Generate typed stubs directly from the official
>   Protobuf contract on Buf Schema Registry (`buf.build/ng-gateway/plugin`) or download the
>   `.proto` bundle from GitHub Releases.
```

---

## 第 8 章：7 阶段零返工落地路线图（`Stage 0` → `Stage 6`）与量化验收标准

> **构建与验证纪律（严格遵循 [AGENTS.md](../../../AGENTS.md)）**：
> 开发机上所有 Cargo 验证命令并行度严格不超过 **`-j 2`**；长期缓存仅使用仓库根 `target/`（禁止设置持久 `CARGO_TARGET_DIR`）；不保留额外临时编译目录。  
> **v4.0 零返工混编策略（对齐 [00-master-redesign-plan.md](00-master-redesign-plan.md) §4.3）**：`Stage 0 (S0.1)` 率先切换 `resolver = "3"` 与 `panic = "unwind"`；自 `Stage 2 (S2.6)` 起，**所有新建或重写 Crate 直接采用 `edition = "2024"`**（利用 `rustc 1.99.1` 原生支持 2021+2024 混编 Workspace），老代码保持 `edition = "2021"` 直至 15 万+行废弃模块物理删光后，在 **`Stage 4.7 (S4.7)`** 一次性收口翻转全仓剩余 Crate 为 `edition = "2024"` 与全量严格 `[workspace.lints]`，节省约 70% 无效迁移返工。

### Stage 0（`S0.1`）：规则立宪、分支建制与工具链/解析器底座

| 会话 ID | 任务描述与精确触及路径 | 前置依赖 | 硬性验收命令与量化通过标准 |
| :--- | :--- | :---: | :--- |
| **`S0.1`** | **Day 1 规则立宪与根配置解锁**：双仓建 `refactor/v1`；根 `Cargo.toml` 切换 **`resolver = "3"`** 与 `[profile.release]` **`panic = "unwind"`**（目标发布档 `opt-level = 3` + `lto = true`）；落盘新版 `AGENTS.md`（86L）、`.agent/rules/ng-gateway.md`（27L）、`docs/adr/ADR-001..006`、`scripts/check-docs-hygiene.sh` 与过渡 `ci-pr.yml` / Stage-0 `deny.toml` / `nextest.toml` *(现网 `0.4.x` 应急另从 `main` 拉可选 `hotfix/0.4.x`，不污染重构主线)* | 无 | `ci-pr.yml` 基础门禁 + `scripts/check-docs-hygiene.sh` **≤ 10 分钟**全绿；根 `Cargo.toml` 已激活 `resolver = "3"` 与 `panic = "unwind"` |

### Stage 1（`S1.1`–`S1.3`）：`xtask` 极简瘦身、清 53 文件测量宏与解 141 处 `=` 死锁

| 会话 ID | 任务描述与精确触及路径 | 前置依赖 | 硬性验收命令与量化通过标准 |
| :--- | :--- | :---: | :--- |
| **`S1.1`** | **先提对端后裁 97% `xtask` 与 30k 自研准编译器**：先提取 7 大协议对端至 `tools/test-peers/`；再删除 `ng-gateway-xtask/semantic/`、`architecture/` 教条规则（`RS001/004/006/008`、`FD002–006`）、`verify/`、`sdk/`（8,973L 手写发布校验器）与 124.6 MB `results/` | `S0.1` | 7 大协议对端镜像独立构建通过；`ng-gateway-xtask` `src/` LOC **≤ 5,000**（目标 ~4.6k） |
| **`S1.2`** | **清 53 文件 `ng_measurement` & 解 141 处 `=` 锁死**：彻底清除 53 个生产源文件的 `#[cfg(ng_measurement)]` 与旧 `.cargo/config.toml` 配置；将根 `Cargo.toml` 141 处非必要 `=` 精确锁松绑为 SemVer 兼容范围（保留 `Cargo.lock` 锁定构建快照） | `S0.1` | `rg 'ng_measurement'` 生产源码命中 **= 0**；`cargo check --workspace --all-targets -j 2` 通过 |
| **`S1.3`** | **密码学 3 Fork 清退（M1 Gate）**：删除 `third-party/{aws-lc-rs,pkcs5,scrypt}`，全仓切上游 `aws-lc-rs >= 1.20.0`（同步修复 `async-opcua-crypto` / `sfio-rustls-config` / `dnp3` 必改点） | `S1.2` | **M1 Gate**：`aws-lc-rs >= 1.20.0` 全工作区 `cargo check --workspace --all-targets -j 2` 绿灯；PR CI **≤ 10 分钟** |

### Stage 2（`S2.5`–`S2.9`）：上游 Tokio 切回与 L0/L1/双独立进程直上 `edition = "2024"`（2021+2024 混编）

> 注：Track A（`S2.1`–`S2.4`）同步按 Leaf-First 依次拔除外围 Fork（`jaq 3.1`、`sfio-rustls-config 0.4`、`pulsar`/`rust-ethernet-ip` 去 `ByteBudget`、`async-opcua 0.20.1` 删 7 外围 Fork 并将 10 个 `async-opcua-*` 移出 Workspace Members），不阻塞 Track B 新建 Crate 并行推进。

| 会话 ID | 任务描述与精确触及路径 | 前置依赖 | 硬性验收命令与量化通过标准 |
| :--- | :--- | :---: | :--- |
| **`S2.5`** | **切回上游 `tokio 1.55.1`**：撤除 `third-party/tokio`，切至 crates.io 官方 `tokio 1.55.1`（精确子特性，严禁 `full`/`tracing`） | `S2.4` | 全工作区使用 crates.io `tokio 1.55.1` 编译及单测全绿 |
| **`S2.6`** | **L0 `ng-gateway-types` + 独立 `ng-gateway-macros`（直上 `edition = "2024"`）**：新建 `crates/ng-gateway-types`（合并 `error`+`models`，落地第 5 章 6 大分层领域错误 `src/error/{mod,auth,storage,protocol,plugin,control}.rs`，零 `anyhow`）；剥离旧 ORM 宏并将 `crates/ng-gateway-macros` 重写为专职 `#[derive(DriverMetadata)]` proc-macro Crate | `S1.3` | 混编 Workspace 下两 Crate 均启用 `edition = "2024"` 且零 `unwrap()`；`cargo tree -p ng-gateway-types` 不含 `anyhow`；`trybuild` 与强类型单测全绿 |
| **`S2.7`** | **L1 `ng-gateway-spi`（直上 `edition = "2024"`）**：落地原生 RPITIT `+ Send` `SouthwardDriver`（含 `resource_exclusivity`/`suspend_transport`/`resume_transport`）与 `NorthwardPlugin` + `ChannelRuntimeHandle` + `MonomorphizedDriverRunner<D>`（热循环 0 `Box::pin`，删 `downcast-rs`）；收拢 `northward-codec`/`transport`/`pki` 为可选 features 并预留 P2 SPI 挂点 | `S2.6` | `ng-gateway-spi` 全 feature 组合 `cargo hack check` 全绿；数据面热路径 Trait `#[async_trait]` **= 0** |
| **`S2.8`–`S2.9`** | **双独立二进制剥离（直上 `edition = "2024"`）**：并行提取独立 Linux 伴生守护进程 `crates/ng-netd`（含 `src/linux/` 7 模块拆分）与离线校验 CLI `crates/ng-iec61850-lint`（迁出 `ng-gateway-xsd` 与 11.5k NSD 编译器） | `S1.3` | `ng-netd` 鉴权/协议单测全绿；`ng-iec61850-lint` 离线校验真实 `.icd/.scd/.cid` 正反例通过 |

### Stage 3（`S3.1`–`S3.5`）：存储、底座与 14 静态驱动/插件直上 `edition = "2024"`

| 会话 ID | 任务描述与精确触及路径 | 前置依赖 | 硬性验收命令与量化通过标准 |
| :--- | :--- | :---: | :--- |
| **`S3.1`** | **`ng-gateway-storage` 一次性写对（直上 `edition = "2024"`）**：合并 `storage`+`repository` 为单一 `crates/ng-gateway-storage`，升 `sea-orm 2.0.4`，彻底删除 `third-party/{sea-orm,sqlx-sqlite,futures-intrusive}` | `S2.5`, `S2.6` | `cargo tree -d` 不再出现 `futures-intrusive`；存储层迁移、查询计划与加密单测全绿 |
| **`S3.2`** | **`ng-gateway-common` 重构与 86 → 13 端口收敛（直上 `edition = "2024"`）**：切 `prometheus-client 0.26.0`；将 `ports/` 收敛至 `crates/ng-gateway-common/src/ports/` **13 个聚合端口**；承接原 `runtime` 取消工具并按第 6 章拆解 `settings/`；清除 `anyhow` 依赖 | `S2.5`, `S2.6` | `rg 'pub trait ' crates/ng-gateway-common/src/ports/ \| wc -l` **≤ 15**；`cargo tree -p ng-gateway-common` 不含 `anyhow` |
| **`S3.3`–`S3.5`** | **10 南向驱动 + 4 北向插件纯 `rlib` 静态化（直上 `edition = "2024"`，M2 Gate）**：全部 14 连接器改纯 `rlib` 接入 `ng-gateway-spi` 与 `#[derive(DriverMetadata)]`（消灭 14 份手写 `metadata.rs`）；`ng-driver-iec61850` 拆出纯 Rust `AF_PACKET` `goose` sub-feature（零 `libpcap`）；同步完成 `iec61850/session/`（拆解 844 行 `run_owner`）、`nsd/set/`、`iec104/connection/io.rs`、`northward/actor/` 大文件拆解 | `S2.5`, `S2.7`, `S2.9`, `S3.2` | **M2 Gate**：14 驱动/插件 100% 静态 `rlib` 编过且零 C-ABI FFI、零手写 `metadata.rs`、零 `libpcap` 依赖 |

### Stage 4（`S4.1`–`S4.7`）：Core、组合根 `bin`、Axum `web` 直上 `edition = "2024"` 与 `S4.7` 全仓翻转收口

| 会话 ID | 任务描述与精确触及路径 | 前置依赖 | 硬性验收命令与量化通过标准 |
| :--- | :--- | :---: | :--- |
| **`S4.1`–`S4.3`** | **`ng-gateway-core` 重构（直上 `edition = "2024"`，零驱动依赖）**：删除 `SouthwardManager`/`NorthwardManager` 伪 `#[async_trait]` 与 `anyhow`；将 4 处 `gen` 标识符重命名为 `generation`；并发原语统一至 `parking_lot`/`tokio::sync`/`arc-swap`/`dashmap`；按第 6 章拆解 `gateway/`、`control/`、`latest_delivery/`（外置 2,094 行测试） | `S2.8`, `S3.1`, `S3.2` | `cargo tree -p ng-gateway-core` 中 `ng-driver-*`/`ng-plugin-*` **= 0** 且不含 `anyhow`；数据面热路径 `#[async_trait]` **= 0** |
| **`S4.4`** | **组合根 `ng-gateway-bin` 与 4 档 Feature 裁剪矩阵（直上 `edition = "2024"`）**：合并 `app`+`bin` 为 `crates/ng-gateway-bin`，落地静态注册表与 **4 档主流 Feature 裁剪预设**（`preset-smart-meter` / `preset-factory-plc` / `preset-power-mms-only` / `preset-full`，另含 `preset-minimal` 与 `preset-power-substation`）及 `[profile.release]`（`opt-level = 3`, `panic = "unwind"`, `lto = true`）；**物理删除** 35k `ng-gateway-native`、`ng-gateway-sdk/src/ffi`、旧 `core/network`、`ng-gateway-opcua-codegen`、`ng-gateway-verification-peer` | `S3.3`–`S3.5`, `S4.3` | `cargo check -p ng-gateway-bin --no-default-features --features preset-smart-meter -j 2`、`preset-factory-plc`、`preset-power-mms-only`、`preset-full` 全部通过；`preset-factory-plc` 依赖树含 **0 个 `async-opcua`/`rdkafka`/`pcap`/`zbus`**；单一 Tokio Runtime |
| **`S4.5`–`S4.6`** | **Axum 0.8 `ng-gateway-web` 落地 + 修复 `cors.rs` `unwrap()`（直上 `edition = "2024"`）**：合并 `contracts`/`ui-manifest`/`ui-artifact` 至 `crates/ng-gateway-web` 并删除 `ng-gateway-compression`；落地 `crates/ng-gateway-web/src/error.rs`（RFC 9457 `application/problem+json`）；**修复原 [cors.rs:21](../../../ng-gateway-web/src/middleware/cors.rs#L21) 生产 `unwrap()` DoS**（迁至 `tower_http::cors::CorsLayer` + `HashSet<HeaderValue>`）；重写流式 ZIP 至 `crates/ng-gateway-web/src/export/zip_stream.rs`（`async_zip 0.0.19`）；拆解 `ui_schema/` 与 `web/excel/`；同步完成 `ng-gateway-ui`（`S4.6`） | `S3.1`, `S4.3` | 新增畸形非 ASCII `Origin` 单测通过；4xx/5xx RFC 9457 单测验证 5xx 零内部堆栈泄露；22 模块集成测试与前端契约全绿 |
| **`S4.7`** | **全仓串行收口翻转（M3 Gate · 全仓 Rust 2024 + 严格 Lints + 精确 32 Crate）**：**物理解散** `ng-gateway-runtime`、`ng-gateway-plugin-runtime`、`third-party/triomphe`、全部 17 处 `maitake_sync::Spinlock`（含 [capability/mod.rs](../../../ng-gateway-core/src/capability/mod.rs#L22) 迁 `parking_lot`/`Semaphore`）、`once_cell` 与全部 `ByteBudget`/`ByteLease`/`DataLease` 残留；移出 `benches/` 与 `device-label` 至 `exclude`，将 `ng-gateway-test-support` 拆解为 `test-util` 特性；**将全仓剩余旧 Crate 统一翻转为 `edition = "2024"`（`edition.workspace = true`）+ `lints.workspace = true`**（收口 `unsafe extern`/`unsafe_op_in_unsafe_fn`/RPIT `+ use<..>` + `.rustfmt.toml`）；启用全量严格 `[workspace.lints]` 与 `clippy.toml`（`disallowed_types`/`await_holding_lock`）；全仓清除 5,742 次 `StdResult`/`StdErrorKind`/`AnyhowResult` 与 6 处 `SyncMutex`；完成剩余 Top-10 大文件/≥300 行函数拆解 | `S4.1`–`S4.6` | **M3 Gate**：`cargo metadata --no-deps --format-version 1 \| jq '.workspace_members \| length'` 精确输出 **`32`**；`rg 'edition\s*=\s*"2021"' --glob '**/Cargo.toml' --glob '!third-party/**'` **= 0**；`grep -rn 'ByteBudget\|ByteLease\|DataLease\|maitake_sync\|futures_intrusive\|once_cell' crates/ drivers/ plugins/ protocols/` **= 0**；`rg '\b(StdResult\|StdErrorKind\|AnyhowResult\|SyncMutex)\b' crates/ drivers/ plugins/ protocols/` **= 0**；`rg '\.unwrap\(\)' crates/ drivers/ plugins/ protocols/ --glob '*/src/**'` **= 0**；`cargo tree -d` 无 `maitake-sync`/`futures-intrusive`/`once_cell`；生产单文件 >1,000 行降 **≥ 80%**、单函数 ≥300 行 **= 0**；`RUSTFLAGS="-D warnings" cargo clippy --workspace --all-targets -j 2`（对 `disallowed_types`/`await_holding_lock` **0 告警**）+ `cargo nextest run` 全绿 |

### Stage 5（`S5.1`–`S5.2`）与 Stage 6（`S6.1`）：唯一公开 SDK 发布、外部宿主与 GA 签收

| 会话 ID | 任务描述与精确触及路径 | 前置依赖 | 硬性验收命令与量化通过标准 |
| :--- | :--- | :---: | :--- |
| **`S5.1`** | **唯一公开 Crate `ng-gateway-plugin-sdk`（`publish = true`）、`proto/` 与发布门禁**：落地 `proto/ng/gateway/plugin/v1/*.proto`、`buf.yaml`、预生成桩、`crates/ng-gateway-plugin-sdk`（`version = "0.1.0"`, `tonic 0.14.11`+`tonic-prost`, 0 `=` 锁死, 0 私有依赖）与 `.github/workflows/release-sdk.yml`（`cargo-semver-checks` + `release-plz` + `cliff.toml` + OIDC Trusted Publishing + `buf breaking`）；确认其余 31 Crate 全部 `publish = false`；在仓库文档与 Release 发布旧 `0.7.0` 四件套弃用公告（保留不 yank） | `S4.7` | `cargo metadata --no-deps --format-version 1 \| jq '[.packages[] \| select(.publish == null or .publish != []) \| .name]'` **唯一输出 `["ng-gateway-plugin-sdk"]`**；`cargo publish -p ng-gateway-plugin-sdk --dry-run --locked`、`cargo doc -p ng-gateway-plugin-sdk --no-deps --all-features`、`buf breaking` 与 `cargo-semver-checks` 全零告警通过 |
| **`S5.2`** | **外部进程宿主 `ExternalGrpcHost` 接入与跨进程验收**：在 `ng-gateway-core` 通过 `feature = "host"` 落地双轨 gRPC-UDS + FD4 `socketpair` `memfd` + Landlock LSM + cgroup v2 外部插件宿主，完成 `echo_driver` 跨进程端到端集成测试 | `S5.1` | `echo_driver` 跨进程 UDS 端到端集成测试、Miri/Loom 并发检查与 Landlock 越权拦截测试全绿 |
| **`S6.1`** | **全量 Release 构建、联验与 GA 签收（M4 Gate）**：完成 7 大对端 Nightly 互操作、28 条 E2E 与 72h 硬件 Soak；合入 `refactor/v1` → `main`（UI-First）；执行 `v1.0.0` 与 `plugin-sdk-v0.1.0` 发布演练与签收 | `S5.2`–`S5.5` | **M4 Gate**：`cargo test --workspace -j 2` 100% 绿灯；`cargo build -p ng-gateway-bin --profile release-ci -j 2` 成功产出可运行二进制；签名/SBOM/SDK 发布流水线全绿 |
