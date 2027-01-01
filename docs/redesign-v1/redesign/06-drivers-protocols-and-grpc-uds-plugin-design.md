# 文档 06：南北向静态驱动重构、工业协议修复、IEC 61850 离线解耦与 gRPC-UDS+memfd 外部插件终极详细设计

> **文档定位**：`ng-gateway` 终极架构重构蓝图 · 全套核心旗舰工程设计规范（可直接用于生产编码落地）  
> **基准工作区**：`ng-gateway` 仓库根目录（工具链锁定 `rustc 1.99.1`，演进目标 `edition = "2024"` + `resolver = "3"`）  
> **前置依据**：[维度 6 南北向驱动与协议审计报告](../reports/06-southward-northward-drivers-and-protocols.md)、[深潜专题 1：NSD CLI 与 ThingsBoard Checkpoint](../deep-dives/01-nsd-cli-and-thingsboard-checkpoint.md)、[深潜专题 3：进程外 gRPC-UDS 插件架构](../deep-dives/03-grpc-uds-plugin-and-retirement-assessment.md)  
> **跨文档强对齐**：[文档 01 32-Crate Workspace](01-code-quality-rust2024-and-workspace-design.md) · [文档 04 强类型体系](04-strong-typing-and-magic-values-design.md) · [文档 05 SQLite WAL+FULL](05-seaorm2-and-sqlite-storage-design.md) · [文档 07 SoA+Seqlock](07-extreme-performance-and-soa-seqlock-design.md) · [文档 09 Fork 退场](09-third-party-fork-elimination-and-crate-adoption.md) · [文档 12 Wire Tap](12-support-bundle-and-wire-tap-design.md) · [文档 13 P2 演进路线](13-roadmap-mqtt5-sparkplug-and-store-forward.md)  
> **设计红线**：**只读设计 · 零向前兼容 · 零 `re-export` 过渡垫片 · 零 `ByteBudget`/`ByteLease` 残留 · 生产代码零 `unwrap()`/`expect()` · 全部 Rust/Proto 代码块配备标准英文 Rustdoc/注释**

---

## 执行摘要与锁定架构决策核对表

现网 `ng-gateway` 的南北向驱动与工业协议栈虽然在协议语义细节（如 `DecodeBudget`、`ControlBinding`、`ValueCodec` 精确逆变换、质量位三时钟保真）上达到了一流工业水准，但长期被 **五大结构性病灶** 锁死演进上限：
1. **35,000+ 行 C ABI v5 `cdylib` 胶水与 15 套单核 Tokio Runtime**：同仓 14 个内置驱动/插件被迫走动态库 FFI，导致热路径 `dladdr` 全局锁、重复静态链接 Excel 引擎、无法真正 `dlclose` 卸载，且孕育了 `CRIT-01` 只读 `/probe` 原地 `dlopen` RCE 漏洞；
2. **公共传输层严重缺位（657 LOC）与 9,873 LOC 手写 `metadata.rs`**：5 个驱动逐行复制粘贴 `Guarded<T>`，2 个仪表驱动各自重写 `MeterBus`，近万行手写 UI Schema 与强类型配置严重漂移；
3. **高发工业现场 P0/P1 互操作与可用性硬伤**：Modbus RTU 拒配 `8N1`、String `CDAB` 字序倒序、TCP 假并发与逐 tick 堆分配；OPC UA 单坏点拖垮整通道；RS-485 单电/水表超时销毁整条串口；EtherNet/IP 锁死 504B 吞吐降 7× 且单 Tag 错拆连接池；DNP3 单通道锁死单从站且吞断连事件；
4. **IEC 61850 离线标准编译器内嵌运行时与 `libpcap` C 绑定**：12.8k NSD 编译器 + 1 MiB 嵌入 XSD + 启动 18 次自 fork 探针绑架主网关，并导致无付费 `.nsd` 的普通变电站完全无法启用 GOOSE；
5. **边缘降噪与北向运行态隔离缺失**：全仓缺乏数值死区与最小/最大上报间隔；ThingsBoard 将超高频 MQTT Checkpoint 经 Base64 分块塞入 `DELETE+EXTRA` 主配置库阻塞全网关写入；`mapped_json` 绑死陈旧 `third-party/jmespath` Fork。

本旗舰设计文档严格锁定并落地以下 **10 项不可偏离的核心架构决议**：

| 序号 | 锁定架构维度 | 目标终态（零偏差基准） | 关键量化收益 / 架构影响 |
| :-: | :--- | :--- | :--- |
| **D1** | **Workspace 拓扑与发布边界** | 严格对齐新 **32-Crate 拓扑**（含独立 proc-macro 第 32 Crate **`ng-gateway-macros`**）：`ng-gateway-spi` 内聚可选 `northward-codec` / `transport` / `pki` 特性；`ng-gateway-core` **零具体驱动/插件依赖**，14 路内置驱动/插件仅在最终组合根 **`ng-gateway-bin`** 静态装配；**唯一发布 `crates.io` 的包为 `ng-gateway-plugin-sdk`** + BSR/GitHub Release `.proto`；其余内部 Crate 全部 `publish = false` | 100% 守住 Layer 2 14 路驱动与 Layer 3 `core` 全并行编译 DAG；彻底解耦内外部发布生命周期；Excel 引擎从 SDK 彻底剥离仅归 `ng-gateway-web` |
| **D2** | **14 内置驱动/插件静态化** | 彻底废弃 C ABI v5 `cdylib` 与 `ng-gateway-native`，全部改纯 `rlib` **静态编译 + Cargo Feature 裁剪矩阵**，共享主进程单一多线程 Tokio Runtime；经 `MonomorphizedDriverRunner<D>` 实现热循环 100% 静态单态化（零 `Box::pin`）与 `ChannelRuntimeHandle` 极薄控制面解耦 | 净删 ~35,000 LOC FFI 胶水；消除 15 套单核 Runtime 拥堵与跨边界 `dladdr` 锁；内置驱动 100% 补齐独占硬件热切换三件套 |
| **D3** | **外部插件 Phase 1 双轨数据面** | 独立 OS 子进程 **gRPC over UDS**；**Phase 1 同步落地**轨道 1（`point_slot: u32` 微批双向流 + `BatchCredit`，100k–500k pts/s）**与**轨道 2（`fork` 前预建匿名 `socketpair` FD 4 移交 `memfd_create` + `F_SEAL_*` + `fstat` 核验 + `eventfd` 双侧对称 `fence(SeqCst)` + 64B 对齐 `[AtomicU64; 8]` 原子读槽 + 宿主私有 `local_tail` 防篡改 SPSC RingBuffer，5M+ msg/s, `<1 µs`，非 Linux 自动平滑降级至轨道 1） | 零文件系统路径劫持、零 `SIGBUS`、零非原子 UB、零丢唤醒；兼顾跨语言通用接入（Go/C++/Python/Rust）与超高频亚微秒零拷贝；彻底根治 `CRIT-01` 并实现真热卸载与双策略热升级 |
| **D4** | **外部插件安全、粒度与抓包** | 默认 `strict` Ed25519 强制验签（`/probe` 与 `/install` 严格仅 `SYSTEM_ADMIN`）+ `gateway.toml` 可显式配置 `allow_unsigned`；进程粒度默认**按插件类型单进程多通道复用 + 关键/串口通道按需勾选独占进程**；插件继承宿主 `UID=ng-gateway` 时于 `pre_exec` 强制启用 **Linux Landlock LSM + `close_range`** 彻底封死 `secrets/`/`data/`/`/run/ng-netd`；systemd `Delegate=memory cpu pids`（严禁 `ProtectControlGroups=true`）+ 启动期 `<svc_cg>/host/` 叶节点自迁移遵守 cgroup v2 No Internal Processes Rule；内置 **`SetWireTap` 旁路抓包透传 RPC** | 硬件/串口/RawSocket/闭源 C SDK 原生支持；杜绝同 UID 横向窃密/接管宿主机网络；100% 兼容 Debian 12 / Ubuntu 22.04 cgroup v2；单插件崩溃/OOM 零波及宿主 |
| **D5** | **公共底座与声明式宏** | 重塑 `ng-gateway-spi::transport`（`TcpTransport`/`GuardedIo`/`HalfDuplexBus`/`PipelinedMux`/`WireTapSlot`）；在独立第 32 Crate **`ng-gateway-macros`** 推出 **`#[derive(DriverMetadata)]`** 过程宏单源派生 UI Schema 并自动联动 `#[metadata(secret)]` | 消灭 5 份 `write_guard.rs`、2 份 `MeterBus` 与 **9,873 LOC** 手写 `metadata.rs`；新建驱动样板压降 80% |
| **D6** | **10 南向 + 4 北向精准修复** | 定向根治 Modbus/OPC UA/DLT645/CJT188/EtherNet-IP/DNP3/MC/S7/IEC104/OPC UA Server/ThingsBoard/Kafka/Pulsar 全量 P0/P1 缺陷；`third-party/dnp3` 暂维持现状（仅剥离 `ByteBudget`） | 现场 8N1、RS-485 多表断电隔离、OPC UA 单坏点隔离、EtherNet/IP 7× 提速、Modbus TCP/MC 4E 真并发全面打通 |
| **D7** | **边缘降噪与范围护栏** | 在 `SoA + Seqlock` 写入层统一实现**数值死区（Absolute/Percent）+ 最小/最大上报间隔**，一次实现赋能全 10 驱动；**明确不额外纳入**上行坏值策略与状态字位提取 | 模拟量高频微抖降噪 75%–92%；严守架构简洁边界，防止过度设计回潮 |
| **D8** | **IEC 61850 离线解耦与纯 Rust GOOSE** | `ng-gateway-xsd`（764 KiB SCL XSD）+ 12.8k NSD 编译器整体迁入离线 CLI **`ng-iec61850-lint`**；主网关保留 `.icd/.scd/.cid` 解析建点与全量在线通信；GOOSE 纯 SCL 投运（`Shape::from_declared`、`publisher_mac` 可选、MMS 校准可选）+ Linux 切换**纯 Rust `AF_PACKET`**（`protocol=0` 先装含 `SKF_AD_PKTTYPE`+`SKF_AD_VLAN_TAG_PRESENT`+`802.1Q/802.1ad` 的 BPF 再 `bind`，Wire Tap 还原 4B VLAN 头）；大绑定表迁出至独立 **`iec61850_channel_binding`** 表（`report_source` / `goose_source`） | 主网关零 `xsd-schema`、零启动 18 次自 fork、零 `libpcap0.8-dev` C 依赖；彻底废除 `retained_driver_fields`；普通变电站 30 秒开箱投运 GOOSE |
| **D9** | **北向升级与 Checkpoint 解耦** | `mapped_json` 删 `third-party/jmespath` Fork 升级 **`jaq-core 3.1.2 + jaq-std 3.0.4 + jaq-json 2.0.3`**（真实 3.x API + 编译期禁用递归死循环防 CPU DoS）；保留完整 15 字段语义遥测载荷（不默认提供轻量标量 JSON）；OPC UA Server 补齐 Username/Password 与 X.509 认证（无安全端点不强制只读）；ThingsBoard Checkpoint 剥离主库至独立 `mqtt_checkpoint.bin`（`AutoResetCleanSession` 自愈）；在 `ng-gateway-spi` 显式补齐文档 13 全部 P2 预留挂点 | ThingsBoard 单次 checkpoint 延迟从 50–200ms 降至 `<0.2ms` 且 0 主库写锁；通用 MQTT v5/Sparkplug B、Store-and-Forward 与 `rskafka` 100% 零断链预留（详见文档 13） |
| **D10** | **凭证全链路密文防护** | 全部驱动/插件配置中的密码、Token、私钥口令统一使用 `ng-gateway-types::EncryptedSecret`，全仓唯一密文线缆格式锁定为 **`$enc:v1:aes256gcm:<key_id>:<b64url(nonce_12B||ct||tag_16B)>`**，AAD 绑定**逻辑稳定 `uid`** 与 RFC 6901 / 数组通配指针（如 `/users/*/password`）+ `"********"` 哨兵 | 消灭 SQLite 明文凭据，支持数组嵌套凭据、快照原地/重建回滚零解密失败，前后端编辑自动回填保原且绝不回传明文 |

---

## 第 1 章：统一驱动 / 插件抽象层（`ng-gateway-spi`）详细设计

现网 [`ng-gateway-sdk/Cargo.toml`](../../../ng-gateway-sdk/Cargo.toml#L93-L97) 体积高达 **45,683 LOC**，将 C ABI v5 FFI（19,160 LOC）、`ByteBudget` 准入层（2,500+ LOC）、Excel 导入导出引擎（`calamine` + `rust_xlsxwriter` + `zip`）与业务 Trait 全部绑在一起，造成全仓 27 个下游 Crate 被迫串行编译且每个 `cdylib` 携带冗余二进制。

新架构将其按单一职责彻底重构为 `crates/ng-gateway-spi`（`publish = false`，预计 `~7,500 LOC`），采用**极简核心 + 3 个严格按需可选的 Cargo Feature**：

```toml
# crates/ng-gateway-spi/Cargo.toml
[package]
name = "ng-gateway-spi"
edition.workspace = true
rust-version.workspace = true
publish = false

[dependencies]
ng-gateway-types  = { workspace = true }
ng-gateway-macros = { workspace = true } # Independent proc-macro Crate #32 (`#[derive(DriverMetadata)]`)
async-trait       = { workspace = true } # Used ONLY on low-frequency dyn control handles & cold-path OutboxBuffer

[features]
default = []
# Shared industrial transport primitives (TcpTransport, GuardedIo, HalfDuplexBus, PipelinedMux).
# Enabled only by southward drivers that operate on TCP/Serial/UDP/L2 sockets.
transport = ["dep:socket2", "dep:tokio-serial", "dep:tokio-util"]
# Shared PEM / X.509 / CRL helpers migrated from legacy ng-gateway-pki.
# Enabled only by opcua, opcua-server, iec61850, thingsboard, dnp3, and ng-gateway-web.
pki = ["dep:rustls-pki-types", "dep:pem-rfc7468", "dep:x509-parser", "dep:rcgen"]
# Streaming JSON semantic encoder + jaq-core 3.1.2 (+ jaq-std 3.0.4 + jaq-json 2.0.3) mapped_json engine.
# Enabled only by northward plugins (kafka, pulsar, and future P2 mqtt5).
northward-codec = ["dep:jaq-core", "dep:jaq-json", "dep:jaq-std", "dep:itoa", "dep:ryu"]
```

> **依赖净化红线**：`ng-gateway-spi` **彻底移除** `calamine`、`rust_xlsxwriter`、`zip`、`libloading`、`build.rs` AST 哈希及全部 `ByteBudget`/`ByteLease` 类型；热路径采集/投递 Trait 严禁使用 `#[async_trait]`（仅低频控制面句柄 `ChannelRuntimeHandle`/`NorthwardRuntimeHandle` 与断网写盘冷路径 `OutboxBuffer` 允许使用 `#[async_trait]` 以满足 `dyn`-compatibility）。Excel 模板生成与解析器独立迁入 `crates/ng-gateway-web/src/excel/`，由 `ng-gateway-web` 通过 `DriverDescriptor::ui_schema()` 纯声明式元数据动态驱动，驱动开发与 Excel 零耦合。

---

### 1.1 纯净原生异步 Trait（Rust 2024 RPITIT）、32-Crate DAG 隔离与单态化热循环

现网 [`ng-gateway-sdk/src/southward/mod.rs`](../../../ng-gateway-sdk/src/southward/mod.rs#L533-L685) 强制在每一个高频 `collect_data` / `write_point` 上挂载 `#[async_trait]`，导致每次采集轮询都产生 `Pin<Box<dyn Future>>` 堆分配与动态虚表间接跳转。

在 `edition = "2024"`（`rustc 1.99.1`，注意 RTN `T::method(..): Send` 尚未稳定，因此 Trait 必须显式返回 `-> impl Future<Output = ...> + Send`）下，新架构采用 **“唯一 RPITIT `+ Send` SPI + 单态化 Runner（热路径零 `Box::pin`）+ 极薄 `dyn` 控制面句柄 + `ng-gateway-bin` 组合根分派”**，同时兼得两大刚性目标：
1. **100% 守住 32-Crate 并行编译 DAG（`ng-gateway-core` 零驱动依赖！）**：严禁在 `ng-gateway-core` 中直接依赖 14 个具体内置驱动/插件或持有其组合枚举！`ng-gateway-core` 仅依赖 `ng-gateway-spi`，通过极薄的 `dyn`-compatible 控制面句柄 `Arc<dyn ChannelRuntimeHandle>` 与 `Arc<dyn NorthwardRuntimeHandle>` 编排生命周期、独占硬件热切换与物理控制；全部 14 个具体驱动/插件仅在最终组合根 **`crates/ng-gateway-bin`** 按 Cargo Feature 静态编译与装配；
2. **数据面热循环 100% 静态单态化（0 次 `Box::pin`、0 虚表跳转）**：`ng-gateway-spi` 提供唯一 blanket 适配器 **`MonomorphizedDriverRunner<D: SouthwardDriver>`** 与 **`MonomorphizedPluginRunner<P: NorthwardPlugin>`**。每个通道/应用启动时，仅需在冷路径跨一次 `dyn ChannelRuntimeHandle::start_monomorphized_runner` 边界，进入后整个 `100k+ pts/s` 采集/投递循环全程在单态化泛型函数内运行，编译器可跨 Crate 边界内联状态机直调 `D::collect_group` / `P::deliver_batch`，彻底消除高频 `Box::pin` 堆分配；
3. **内置静态驱动与外部插件 100% 同构支持双缓冲独占硬件热切换**：在 `SouthwardDriver` 与 `ChannelRuntimeHandle` 同步定义 `resource_exclusivity()`、`suspend_transport(deadline)` 与 `resume_transport(deadline)`，与外部 gRPC-UDS 插件的 `ReleaseHardware` / `ActivateChannel` 以及文档 02 `HotReloadCoordinator` 实现 1:1 零断层编译契约。

```rust
//! Core southward & northward Service Provider Interfaces (`crates/ng-gateway-spi`).
//!
//! # Architecture Invariants
//! - Hot-path driver/plugin traits use explicit Rust 2024 RPITIT `+ Send` (zero `Box::pin` per tick).
//! - `ng-gateway-core` holds ONLY `Arc<dyn ChannelRuntimeHandle>` / `Arc<dyn NorthwardRuntimeHandle>`,
//!   preserving ZERO driver/plugin dependencies in `ng-gateway-core` and full 32-Crate parallel DAG.
//! - Concrete 14-driver/plugin static assembly lives exclusively in the composition root `ng-gateway-bin`.
//! - All P2 roadmap hooks (Document 13 R-01..R-16) are reserved cleanly with zero runtime overhead.

use crate::wire_tap::WireTapSlot;
use async_trait::async_trait;
use bytes::Bytes;
use ng_gateway_types::{
    control::{ControlBinding, ControlExecutionContext, ControlOutcome, ControlRequest},
    error::{DriverError, DriverResult, NorthwardResult},
    id::{AppId, ChannelId, DeviceId, PointId},
    sample::{ConnectionState, HotPointSample, NorthwardBatchRef},
};
use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// Zero-copy batch sink writing decoded samples directly into `ChannelSoaStore`
/// (SoA + Per-Slot Seqlock) with inline deadband and report-interval evaluation.
pub trait SlotBatchSink: Send {
    /// Commit a single decoded sample into its pre-assigned compact `point_slot`.
    ///
    /// Implementations MUST NOT allocate on the scalar fast path.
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

/// Factory injected by `ng-gateway-core` into `MonomorphizedDriverRunner` so the runner
/// writes directly into the channel's `ChannelSoaStore` without coupling `spi` to `core`.
pub trait ChannelSinkFactory: Send + Sync + 'static {
    /// Create a channel-scoped single-writer sink bound to the active SoA generation.
    fn create_sink(&self) -> Box<dyn SlotBatchSink>;

    /// Return the channel's active collection group schedule (device batches + cadence).
    fn collection_schedule(&self) -> Arc<CollectionSchedule>;
}

/// Compiled collection group plan consumed inside the monomorphized runner loop.
#[derive(Clone, Debug)]
pub struct CollectionSchedule {
    /// Channel identifier.
    pub channel_id: ChannelId,
    /// Ordered device groups executed per collection cycle (`None` for pure subscription drivers).
    pub period_ms: Option<u32>,
    /// Grouped device identifiers polled together.
    pub device_groups: Arc<[Arc<[DeviceId]>]>,
}

/// Statistics returned after one scheduled collection execution.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CollectionStats {
    /// Number of point observations committed to the sink.
    pub sampled_points: u32,
    /// Number of points isolated as bad/failed during this batch.
    pub failed_points: u32,
    /// Number of underlying protocol PDUs exchanged.
    pub pdu_count: u32,
}

/// Startup handshake mode used by `HotReloadCoordinator` (Document 02) and cold boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartMode {
    /// Start background supervision immediately; tolerate offline peers via backoff reconnect.
    BackgroundSupervise,
    /// Preflight hot-reload mode: require initial transport/protocol handshake before `deadline`.
    StrictHandshake(Instant),
}

/// Canonical gateway-wide mutual-exclusion coordinate for exclusive physical/peer resources.
///
/// Used by `HotReloadCoordinator` and `ExclusiveResourceRegistry` (Document 02) to arbitrate
/// Make-Before-Break vs Break-Before-Make handovers and reject cross-channel hardware conflicts.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ExclusiveResourceKey {
    /// Canonicalized serial/USB device path resolved via `realpath` (e.g., `/dev/ttyUSB0`).
    SerialPort(PathBuf),
    /// Single-session peer endpoint (e.g., single-master IEC 104 RTU, legacy 1-conn PLC, IEC 61850 BRCB).
    PeerExclusiveEndpoint {
        protocol: &'static str,
        host: Arc<str>,
        port: u16,
    },
    /// Dedicated exclusive hardware interface identifier reported by an external `.ngpkg` plugin.
    ExternalExclusive(Arc<str>),
}

/// Exclusive resource classification reported by every southward driver (built-in & external).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResourceExclusivity {
    /// Concurrent multi-session network transport (TCP/UDP/TLS/AF_PACKET GOOSE):
    /// supports zero-downtime Make-Before-Break double-buffered pre-validation.
    SharedNetwork,
    /// Exclusive OS handle or single-session peer: requires Break-Before-Make hot-standby
    /// handover via `suspend_transport()` -> new `start()` -> `resume_transport()` on failure.
    ExclusiveHardware(ExclusiveResourceKey),
}

/// Opaque downlink control reply routing envelope reserved for P2 MQTT v5
/// `Response Topic` + `Correlation Data` (Document 13 R-04).
///
/// Propagated verbatim from northward downlink ingress -> `ControlRequest` -> `ControlOutcome`
/// with zero heap allocation when `None`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplyEnvelope {
    /// Upstream reply topic (e.g., MQTT v5 `Response Topic` property).
    pub response_topic: Option<String>,
    /// Opaque binary correlation token echoed verbatim to the requester (e.g., MQTT v5 `Correlation Data`).
    pub correlation_data: Option<Bytes>,
}

/// Pure native-async southward driver interface (Rust 2024 RPITIT `+ Send`).
///
/// Implemented by all 10 built-in static drivers and by `GrpcDriverAdapter` for external plugins.
pub trait SouthwardDriver: Send + Sync + 'static {
    /// Advertise whether this channel holds an exclusive hardware or single-session peer lock.
    fn resource_exclusivity(&self) -> ResourceExclusivity;

    /// Start background connection supervision or execute strict preflight handshake.
    fn start(&self, mode: StartMode) -> impl Future<Output = DriverResult<()>> + Send;

    /// Pause active I/O and release exclusive hardware/session handles (e.g., close `/dev/ttyUSB0`)
    /// while keeping compiled plans warm in memory for millisecond hot-reload rollback.
    ///
    /// Symmetric to external gRPC `SouthwardService::ReleaseHardware`.
    fn suspend_transport(&self, deadline: Instant) -> impl Future<Output = DriverResult<()>> + Send;

    /// Reacquire suspended hardware/session handles immediately if a staged hot-reload fails.
    ///
    /// Symmetric to external gRPC `SouthwardService::ActivateChannel` rollback.
    fn resume_transport(&self, deadline: Instant) -> impl Future<Output = DriverResult<()>> + Send;

    /// Gracefully drain in-flight control/IO operations within `deadline` and permanently stop.
    fn stop(&self, deadline: Instant) -> impl Future<Output = DriverResult<()>> + Send;

    /// Execute one scheduled collection cycle for a device group, publishing directly into `sink`.
    fn collect_group(
        &self,
        device_ids: &[DeviceId],
        deadline: Instant,
        sink: &mut dyn SlotBatchSink,
    ) -> impl Future<Output = DriverResult<CollectionStats>> + Send;

    /// Resolve physical mutual-exclusion coordinates without performing network/serial I/O.
    fn resolve_control_binding(&self, request: &ControlRequest) -> DriverResult<ControlBinding>;

    /// Execute a physical write or action with durable pre-send `ControlSendPhase` callbacks.
    /// `request.reply_envelope` (if present) is echoed verbatim into `ControlOutcome.reply_envelope`.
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

/// Thin `dyn`-compatible control-plane handle held by `ng-gateway-core`.
///
/// Decouples `ng-gateway-core` completely from all 14 driver/plugin crates while keeping
/// the high-frequency collection loop 100% monomorphized inside `start_monomorphized_runner`.
#[async_trait]
pub trait ChannelRuntimeHandle: Send + Sync + 'static {
    /// Advertise resource exclusivity to `HotReloadCoordinator` and `ExclusiveResourceRegistry`.
    fn resource_exclusivity(&self) -> ResourceExclusivity;

    /// Start transport/supervision (including strict preflight handshake for hot-reload).
    async fn start(&self, mode: StartMode) -> DriverResult<()>;

    /// Launch the channel's monomorphized collection runner (0 `Box::pin` per tick inside the loop).
    async fn start_monomorphized_runner(
        &self,
        sink_factory: Arc<dyn ChannelSinkFactory>,
        cancel: CancellationToken,
    ) -> DriverResult<()>;

    /// Suspend and close exclusive hardware/session handles while keeping compiled plans warm.
    async fn suspend_transport(&self, deadline: Instant) -> DriverResult<()>;

    /// Resume previously suspended hardware/session handles on hot-reload rollback.
    async fn resume_transport(&self, deadline: Instant) -> DriverResult<()>;

    /// Gracefully stop the channel within `deadline`.
    async fn stop(&self, deadline: Instant) -> DriverResult<()>;

    /// Resolve physical control mutex coordinates synchronously without I/O.
    fn resolve_control_binding(&self, request: &ControlRequest) -> DriverResult<ControlBinding>;

    /// Execute one physical control write/action (low-frequency control plane).
    async fn execute_control(
        &self,
        request: ControlRequest,
        ctx: ControlExecutionContext,
    ) -> DriverResult<ControlOutcome>;

    /// Subscribe to lock-free connection state transitions.
    fn subscribe_connection_state(&self) -> watch::Receiver<Arc<ConnectionState>>;

    /// Access the zero-overhead Wire Tap slot.
    fn wire_tap_slot(&self) -> Arc<WireTapSlot>;
}

/// Monomorphized zero-overhead runner wrapping any `D: SouthwardDriver`.
///
/// Instantiated ONLY in `crates/ng-gateway-bin` (or `ExternalGrpc` adapter) and type-erased
/// once into `Arc<dyn ChannelRuntimeHandle>` at channel registration time.
pub struct MonomorphizedDriverRunner<D: SouthwardDriver> {
    driver: Arc<D>,
}

impl<D: SouthwardDriver> MonomorphizedDriverRunner<D> {
    /// Wrap a concrete static driver `D` into a monomorphized runtime handle.
    pub fn new(driver: D) -> Arc<Self> {
        Arc::new(Self {
            driver: Arc::new(driver),
        })
    }

    /// Borrow the underlying concrete driver instance.
    #[inline]
    pub fn driver(&self) -> &D {
        &self.driver
    }
}

#[async_trait]
impl<D: SouthwardDriver> ChannelRuntimeHandle for MonomorphizedDriverRunner<D> {
    fn resource_exclusivity(&self) -> ResourceExclusivity {
        self.driver.resource_exclusivity()
    }

    async fn start(&self, mode: StartMode) -> DriverResult<()> {
        self.driver.start(mode).await
    }

    async fn start_monomorphized_runner(
        &self,
        sink_factory: Arc<dyn ChannelSinkFactory>,
        cancel: CancellationToken,
    ) -> DriverResult<()> {
        let schedule = sink_factory.collection_schedule();
        let Some(period_ms) = schedule.period_ms else {
            // Pure report/subscription-driven channel (e.g., OPC UA / IEC 104 / IEC 61850 GOOSE).
            cancel.cancelled().await;
            return Ok(());
        };

        let mut sink = sink_factory.create_sink();
        let period = std::time::Duration::from_millis(u64::from(period_ms.max(1)));
        let mut ticker = tokio::time::interval(period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        // Hot collection loop: 100% statically monomorphized call to `D::collect_group` (0 Box::pin!).
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                _ = ticker.tick() => {
                    let deadline = Instant::now() + period;
                    for group in schedule.device_groups.iter() {
                        if cancel.is_cancelled() {
                            break;
                        }
                        if let Err(err) = self.driver.collect_group(group, deadline, sink.as_mut()).await {
                            tracing::warn!(
                                channel_id = ?schedule.channel_id,
                                error = %err,
                                "monomorphized collect_group returned error"
                            );
                        }
                    }
                    sink.flush();
                }
            }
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

/// Host-supplied initialization context passed to every built-in northward plugin (Document 13 R-01).
#[derive(Clone, Debug)]
pub struct NorthwardInitContext {
    /// Owning northward app identifier.
    pub app_id: AppId,
    /// Human-readable app name.
    pub app_name: Arc<str>,
    /// Plugin-autonomous volatile runtime state directory (`data/state/northward/<plugin>/app_<id>/`).
    /// Host guarantees directory creation before plugin construction and cleanup on app deletion.
    pub state_dir: PathBuf,
    /// Current monotonic routing epoch.
    pub route_epoch: u64,
}

/// Lightweight delivery metadata attached to every uplink batch (Document 13 R-02).
///
/// Zero allocation on the default online fast path (`is_replay = false`, `trace_id = None`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeliveryMeta {
    /// `true` when this batch is replayed from a P2 `OutboxBuffer` (maps to MQTT v5 `ng-replay`,
    /// Sparkplug B `is_historical`, Kafka/Pulsar `x-ng-replay` header).
    pub is_replay: bool,
    /// Optional distributed trace identifier.
    pub trace_id: Option<Arc<str>>,
    /// UTC epoch milliseconds when the batch was originally produced/enqueued.
    pub enqueued_at_ms: i64,
    /// Optional UTC epoch milliseconds after which the message is expired (`Message Expiry Interval`).
    pub expire_at_ms: Option<i64>,
}

/// Classified delivery send error distinguishing P2 outbox-retryable transport failures
/// from non-retryable dead-letter/poison-pill rejections (Document 13 R-03).
#[derive(Debug, thiserror::Error)]
pub enum NorthwardSendError {
    /// Downstream broker/socket is temporarily backpressured (spill/retry allowed).
    #[error("northward plugin backpressure: {0}")]
    Backpressure(String),
    /// Upstream session is currently disconnected or reconnecting (spill/retry allowed).
    #[error("northward session not connected: {0}")]
    NotConnected(String),
    /// Broker confirmation timed out before deadline (spill/retry allowed).
    #[error("northward delivery timed out: {0}")]
    Timeout(String),
    /// Payload structurally rejected by encoder or broker (NEVER retry/spill; route to dead-letter metric).
    #[error("northward payload rejected: {0}")]
    PayloadRejected(String),
    /// Static configuration error preventing delivery (NEVER retry/spill).
    #[error("northward configuration error: {0}")]
    ConfigurationError(String),
    /// Fatal unrecoverable serialization or protocol violation.
    #[error("northward fatal protocol error: {0}")]
    Fatal(String),
}

impl NorthwardSendError {
    /// Return `true` iff this failure is transient and eligible for P2 `OutboxBuffer` spill & retry.
    #[inline]
    pub const fn is_retryable(&self) -> bool {
        matches!(self, Self::Backpressure(_) | Self::NotConnected(_) | Self::Timeout(_))
    }
}

/// Southward device/topology birth & death lifecycle notification reserved for P2
/// Sparkplug B 3.0 (`NBIRTH`/`DBIRTH`/`DDEATH`) and broker session state sync.
#[derive(Clone, Debug)]
pub enum TopologyBirthDeathEvent {
    /// A subscribed device came online or its point topology changed (triggers `DBIRTH`).
    DeviceBirth {
        channel_id: ChannelId,
        device_id: DeviceId,
        device_name: Arc<str>,
        point_count: u32,
        occurred_at_ns: i64,
    },
    /// A subscribed device went offline or was removed (triggers `DDEATH`).
    DeviceDeath {
        channel_id: ChannelId,
        device_id: DeviceId,
        device_name: Arc<str>,
        reason: Arc<str>,
        occurred_at_ns: i64,
    },
    /// Full gateway/app subscription graph changed (triggers Sparkplug Rebirth if configured).
    TopologyRebirthRequired {
        route_epoch: u64,
        occurred_at_ns: i64,
    },
}

/// Pure native-async northward plugin interface (Rust 2024 RPITIT `+ Send`).
///
/// Implemented by all 4 built-in static plugins (plus future P2 `ng-plugin-mqtt`) and
/// `GrpcNorthwardAdapter` for external plugins.
pub trait NorthwardPlugin: Send + Sync + 'static {
    /// Start background transport sessions and downlink subscription loops.
    fn start(&self) -> impl Future<Output = NorthwardResult<()>> + Send;

    /// Gracefully flush pending messages within `deadline` and close broker connections.
    fn stop(&self, deadline: Instant) -> impl Future<Output = NorthwardResult<()>> + Send;

    /// Deliver a columnar telemetry/attribute/lifecycle batch to the upstream target with `meta`.
    fn deliver_batch(
        &self,
        batch: NorthwardBatchRef<'_>,
        meta: &DeliveryMeta,
        deadline: Instant,
    ) -> impl Future<Output = Result<DeliveryOutcome, NorthwardSendError>> + Send;

    /// Optional topology birth/death lifecycle hook (default no-op; implemented by Sparkplug B 3.0
    /// and lifecycle-aware plugins in P2 with zero breaking changes to Phase 1 plugins).
    fn on_topology_birth_death(
        &self,
        _event: TopologyBirthDeathEvent,
    ) -> impl Future<Output = NorthwardResult<()>> + Send {
        async { Ok(()) }
    }

    /// Return the plugin's lock-free connection state watcher.
    fn subscribe_connection_state(&self) -> watch::Receiver<Arc<ConnectionState>>;

    /// Return the zero-overhead Wire Tap slot attached to this northward app.
    fn wire_tap_slot(&self) -> Arc<WireTapSlot>;
}

/// Thin `dyn`-compatible handle held by `ng-gateway-core`'s `AppActor` (zero plugin crate dependencies).
#[async_trait]
pub trait NorthwardRuntimeHandle: Send + Sync + 'static {
    /// Start plugin transport and downlink loops.
    async fn start(&self) -> NorthwardResult<()>;

    /// Gracefully stop plugin within `deadline`.
    async fn stop(&self, deadline: Instant) -> NorthwardResult<()>;

    /// Run a monomorphized batch pump consuming batches from `AppActor`'s lock-free delivery queue
    /// with 0 `Box::pin` per delivered batch on the hot path.
    async fn run_monomorphized_delivery_loop(
        &self,
        delivery_rx: tokio::sync::mpsc::Receiver<OwnedDeliveryBatch>,
        cancel: CancellationToken,
    ) -> NorthwardResult<()>;

    /// Forward topology birth/death lifecycle events to the plugin.
    async fn on_topology_birth_death(&self, event: TopologyBirthDeathEvent) -> NorthwardResult<()>;

    /// Subscribe to lock-free connection state transitions.
    fn subscribe_connection_state(&self) -> watch::Receiver<Arc<ConnectionState>>;

    /// Access the zero-overhead Wire Tap slot.
    fn wire_tap_slot(&self) -> Arc<WireTapSlot>;
}

/// Terminal acknowledgment level returned by `NorthwardPlugin::deliver_batch`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryOutcome {
    /// Broker or peer explicitly confirmed persistence (e.g. MQTT PUBACK, Kafka acks=all).
    BrokerAcknowledged,
    /// Payload flushed to transport socket (e.g. QoS 0 or fire-and-forget mode).
    TransportFlushed,
    /// Batch dropped because the plugin declared this event kind not applicable.
    NotApplicable,
}

// ============================================================================
// Composition Root ONLY (`crates/ng-gateway-bin/src/registry.rs`)
// NEVER placed inside `crates/ng-gateway-core`! Preserves 32-Crate parallel DAG.
// ============================================================================

/// Static composition-root enum compiled ONLY inside `crates/ng-gateway-bin`.
///
/// Each variant wraps the concrete built-in driver into `MonomorphizedDriverRunner<D>`
/// and exposes it to `ng-gateway-core` as `Arc<dyn ChannelRuntimeHandle>`.
pub enum BuiltinDriverEntry {
    #[cfg(feature = "driver-modbus")]
    Modbus(Arc<MonomorphizedDriverRunner<ng_driver_modbus::ModbusDriver>>),
    #[cfg(feature = "driver-s7")]
    S7(Arc<MonomorphizedDriverRunner<ng_driver_s7::S7Driver>>),
    #[cfg(feature = "driver-mc")]
    Mc(Arc<MonomorphizedDriverRunner<ng_driver_mc::McDriver>>),
    #[cfg(feature = "driver-dlt645")]
    Dlt645(Arc<MonomorphizedDriverRunner<ng_driver_dlt645::Dlt645Driver>>),
    #[cfg(feature = "driver-cjt188")]
    Cjt188(Arc<MonomorphizedDriverRunner<ng_driver_cjt188::Cjt188Driver>>),
    #[cfg(feature = "driver-iec104")]
    Iec104(Arc<MonomorphizedDriverRunner<ng_driver_iec104::Iec104Driver>>),
    #[cfg(feature = "driver-iec61850")]
    Iec61850(Arc<MonomorphizedDriverRunner<ng_driver_iec61850::Iec61850Driver>>),
    #[cfg(feature = "driver-dnp3")]
    Dnp3(Arc<MonomorphizedDriverRunner<ng_driver_dnp3::Dnp3Driver>>),
    #[cfg(feature = "driver-ethernet-ip")]
    EthernetIp(Arc<MonomorphizedDriverRunner<ng_driver_ethernet_ip::EthernetIpDriver>>),
    #[cfg(feature = "driver-opcua")]
    OpcUa(Arc<MonomorphizedDriverRunner<ng_driver_opcua::OpcUaDriver>>),
    /// Out-of-process third-party driver bridged over gRPC-UDS (+ Phase 1 memfd SHM).
    ExternalGrpc(Arc<MonomorphizedDriverRunner<ng_gateway_core::external::GrpcDriverAdapter>>),
}

/// Static composition-root enum for northward plugins compiled ONLY inside `crates/ng-gateway-bin`.
pub enum BuiltinPluginEntry {
    #[cfg(feature = "plugin-thingsboard")]
    ThingsBoard(Arc<MonomorphizedPluginRunner<ng_plugin_thingsboard::ThingsBoardPlugin>>),
    #[cfg(feature = "plugin-opcua-server")]
    OpcUaServer(Arc<MonomorphizedPluginRunner<ng_plugin_opcua_server::OpcUaServerPlugin>>),
    #[cfg(feature = "plugin-pulsar")]
    Pulsar(Arc<MonomorphizedPluginRunner<ng_plugin_pulsar::PulsarPlugin>>),
    #[cfg(feature = "plugin-kafka")]
    Kafka(Arc<MonomorphizedPluginRunner<ng_plugin_kafka::KafkaPlugin>>),
    /// Reserved P2 built-in extension point (Document 13: MQTT v5 + Sparkplug B 3.0).
    #[cfg(feature = "plugin-mqtt5")]
    Mqtt5(Arc<MonomorphizedPluginRunner<ng_plugin_mqtt5::Mqtt5Plugin>>),
    /// Out-of-process third-party northward plugin bridged over gRPC-UDS.
    ExternalGrpc(Arc<MonomorphizedPluginRunner<ng_gateway_core::external::GrpcNorthwardAdapter>>),
}
```

#### `ng-gateway-bin` Cargo Feature 静态裁剪矩阵

通过 `crates/ng-gateway-bin/Cargo.toml` 的静态 Feature 组合，运维与嵌入式构建流水线可按场景一键裁剪最小固件，无需维护 14 套独立 `.so/.dylib` 产物：

| 预设 Profile Feature | 包含的静态驱动 / 插件 | 典型应用场景 | 二进制与编译收益 |
| :--- | :--- | :--- | :--- |
| `profile-full`（默认） | 全部 10 南向 + 4 北向（含 `iec61850/goose`） | 通用工业全协议网关发行版 | 单一静态可执行文件，共享 1 套 Tokio Runtime，消除 14 份重复代码段（`-47 MB`） |
| `profile-factory` | `modbus`, `s7`, `mc`, `ethernet-ip`, `opcua`, `thingsboard`, `opcua-server` | 离散制造 / 产线 PLC | 零 IEC 61850 / DNP3 / `rdkafka` CMake 依赖，全量编译提速 **~55%** |
| `profile-power` | `iec61850` (含纯 Rust `AF_PACKET` GOOSE), `iec104`, `dnp3`, `modbus`, `thingsboard`, `kafka` | 电力变电站 / 新能源场站 | **100% 脱离 `libpcap0.8-dev`** 与 `async-opcua-core-namespace`（710k LOC） |
| `profile-metering-lite` | `modbus`, `dlt645`, `cjt188`, `thingsboard` | 512 MB ARM64 能源抄表盒 | 极小静态二进制（`< 14 MB` stripped），纯 Rust 零 C 工具链交叉编译 |

---

### 1.2 增强型 `ng-gateway-spi::transport` 工业传输底座

现网 [`ng-gateway-southward-transport`](../../../ng-gateway-southward-transport/src/lib.rs#L1-L6) 仅 657 LOC，导致 5 个驱动各自复制 [`write_guard.rs`](../../../ng-gateway-southward/s7/src/connection/write_guard.rs#L1-L89)（`s7`/`mc`/`modbus`/`dlt645`/`cjt188`）、2 个驱动各自重写 `MeterBus`（`dlt645`/`cjt188`），且 `modbus`/`dlt645`/`cjt188` 全部遗漏 `TCP_NODELAY`、全仓遗漏 `SO_KEEPALIVE`。

重构后的 `ng-gateway-spi::transport`（`feature = "transport"`）作为全部工业南向驱动的唯一传输底座，提供 **五大标准化工业组件**：

```mermaid
flowchart LR
    subgraph Drivers["10 个南向内置驱动"]
        D_TCP["Modbus TCP · S7 · MC · IEC 104 · IEC 61850 MMS"]
        D_SER["Modbus RTU / RTU-over-TCP · DL/T 645 · CJ/T 188"]
    end

    subgraph Transport["ng-gateway-spi::transport（唯一工业传输公共底座）"]
        TCP["1. TcpTransport\nDNS 解析 + 连接超时 +\n默认 TCP_NODELAY + SO_KEEPALIVE"]
        GUARD["2. GuardedIo(T)\n统一写边界 deadline/cancel 围栏\n(消灭 5 份 write_guard.rs)"]
        TAP["3. TappedStream(T) + WireTapSlot\n关态单条 AtomicBool Relaxed (~0.3 ns)\n开态旁路零侵入采帧"]
        MUX["4. PipelinedMux(TxId, Req, Resp)\n通用多路复用请求/响应流水线\n(Modbus TCP MBAP / MC 4E / S7)"]
        BUS["5. HalfDuplexBus(F) (新 MeterBus)\nRS-485 帧间静默 + 单从站退避隔离 +\nClearBuffer 恢复 + RTU-over-TCP"]
        BACKOFF["6. ExponentialBackoff\n带随机抖动退避重连统一策略"]
    end

    D_TCP --> MUX --> TAP --> GUARD --> TCP
    D_SER --> BUS --> TAP
    TCP --> BACKOFF
    BUS --> BACKOFF
```

#### 组件 1–3：`TcpTransport` + `GuardedIo<T>` + `TappedStream<T>` 完整 Rust 实现

```rust
//! Unified industrial transport layer: TCP tuning, write-boundary deadline guard,
//! and zero-cost Wire Tap hook (`ng-gateway-spi::transport`).

use crate::wire_tap::{ProtocolKind, TapDirection, TapEmitMeta, TransportKind, WireTapSlot};
use arc_swap::ArcSwapOption;
use ng_gateway_types::error::{DriverError, DriverResult};
use socket2::{SockRef, TcpKeepalive};
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
    time::{self, Instant},
};
use tokio_util::sync::CancellationToken;

/// Industrial TCP socket options applied uniformly across all southward TCP drivers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TcpTransportOptions {
    /// TCP handshake timeout (default: 5,000 ms).
    pub connect_timeout: Duration,
    /// Disable Nagle's algorithm to prevent 40 ms delayed-ACK stalls on small PDUs (default: true).
    pub nodelay: bool,
    /// Idle duration before sending first TCP keepalive probe (default: 30 s).
    pub keepalive_idle: Duration,
    /// Interval between consecutive keepalive probes (default: 10 s).
    pub keepalive_interval: Duration,
    /// Unacknowledged keepalive probes before dropping dead half-open peers (default: 3).
    pub keepalive_retries: u32,
}

impl Default for TcpTransportOptions {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(5),
            nodelay: true,
            keepalive_idle: Duration::from_secs(30),
            keepalive_interval: Duration::from_secs(10),
            keepalive_retries: 3,
        }
    }
}

/// Establish a tuned industrial TCP stream with `TCP_NODELAY` and OS `SO_KEEPALIVE`.
pub async fn connect_tcp_tuned(
    host: &str,
    port: u16,
    opts: TcpTransportOptions,
) -> DriverResult<(TcpStream, SocketAddr)> {
    let stream = time::timeout(opts.connect_timeout, TcpStream::connect((host, port)))
        .await
        .map_err(|_| {
            DriverError::Timeout(format!(
                "TCP connect to {host}:{port} timed out after {:?}",
                opts.connect_timeout
            ))
        })?
        .map_err(|err| DriverError::TransportError(format!("TCP connect to {host}:{port}: {err}")))?;

    stream
        .set_nodelay(opts.nodelay)
        .map_err(|err| DriverError::TransportError(format!("set TCP_NODELAY failed: {err}")))?;

    let keepalive = TcpKeepalive::new()
        .with_time(opts.keepalive_idle)
        .with_interval(opts.keepalive_interval);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let keepalive = keepalive.with_retries(opts.keepalive_retries);

    SockRef::from(&stream)
        .set_tcp_keepalive(&keepalive)
        .map_err(|err| DriverError::TransportError(format!("set SO_KEEPALIVE failed: {err}")))?;

    let peer_addr = stream
        .peer_addr()
        .map_err(|err| DriverError::TransportError(format!("read peer_addr failed: {err}")))?;
    Ok((stream, peer_addr))
}

/// Active write deadline and cancellation fence shared with `GuardedIo`.
///
/// Prevents stale or cancelled control/write frames from ever reaching the OS socket
/// once an operation deadline has expired (consolidates 5 legacy `write_guard.rs` copies).
#[derive(Clone, Debug)]
pub struct WriteFence {
    pub deadline: Instant,
    pub cancel: CancellationToken,
}

/// `AsyncRead` / `AsyncWrite` wrapper enforcing pre-write deadline/cancellation checks.
pub struct GuardedIo<T> {
    inner: T,
    fence: Arc<ArcSwapOption<WriteFence>>,
    session_cancel: CancellationToken,
}

impl<T> GuardedIo<T> {
    /// Wrap a transport stream with a session cancellation token and dynamic write fence.
    pub fn new(
        inner: T,
        fence: Arc<ArcSwapOption<WriteFence>>,
        session_cancel: CancellationToken,
    ) -> Self {
        Self {
            inner,
            fence,
            session_cancel,
        }
    }

    /// Borrow the underlying transport stream.
    #[inline]
    pub fn get_ref(&self) -> &T {
        &self.inner
    }

    /// Mutably borrow the underlying transport stream (e.g. for serial `ClearBuffer`).
    #[inline]
    pub fn get_mut(&mut self) -> &mut T {
        &mut self.inner
    }

    /// Arm a per-operation write deadline fence.
    #[inline]
    pub fn arm_fence(&self, deadline: Instant, cancel: CancellationToken) {
        self.fence.store(Some(Arc::new(WriteFence { deadline, cancel })));
    }

    /// Clear the active per-operation write fence after flush completes.
    #[inline]
    pub fn clear_fence(&self) {
        self.fence.store(None);
    }

    fn check_write_allowed(&self) -> StdResult<()> {
        if self.session_cancel.is_cancelled() {
            return Err(IoError::new(
                StdErrorKind::Interrupted,
                "transport session cancelled before write",
            ));
        }
        if let Some(active) = self.fence.load_full() {
            if active.cancel.is_cancelled() {
                return Err(IoError::new(
                    StdErrorKind::Interrupted,
                    "operation cancelled before write boundary",
                ));
            }
            if Instant::now() >= active.deadline {
                return Err(IoError::new(
                    StdErrorKind::TimedOut,
                    "operation deadline elapsed before write boundary",
                ));
            }
        }
        Ok(())
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for GuardedIo<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<StdResult<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for GuardedIo<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<StdResult<usize>> {
        if let Err(err) = self.check_write_allowed() {
            return Poll::Ready(Err(err));
        }
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<StdResult<()>> {
        if let Err(err) = self.check_write_allowed() {
            return Poll::Ready(Err(err));
        }
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<StdResult<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Zero-overhead Wire Tap stream decorator aligned with Document 12 `WireTapSlot`.
///
/// When Wire Tap is disabled (99.99% of runtime), every `poll_read` / `poll_write` executes
/// exactly one `AtomicBool::load(Ordering::Relaxed)` (~0.3 ns) with zero allocation.
pub struct TappedStream<T> {
    inner: T,
    slot: Arc<WireTapSlot>,
    connection_id: u64,
    protocol: ProtocolKind,
    transport: TransportKind,
    peer_addr: Arc<str>,
}

impl<T> TappedStream<T> {
    /// Wrap any `AsyncRead + AsyncWrite` stream (plain TCP, TLS plaintext, or Serial) with a tap hook.
    pub fn new(
        inner: T,
        slot: Arc<WireTapSlot>,
        connection_id: u64,
        protocol: ProtocolKind,
        transport: TransportKind,
        peer_addr: Arc<str>,
    ) -> Self {
        Self {
            inner,
            slot,
            connection_id,
            protocol,
            transport,
            peer_addr,
        }
    }

    /// Mutably borrow the wrapped stream.
    #[inline]
    pub fn get_mut(&mut self) -> &mut T {
        &mut self.inner
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for TappedStream<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<StdResult<()>> {
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &poll {
            let filled = buf.filled();
            if filled.len() > before && self.slot.is_enabled() {
                let meta = TapEmitMeta {
                    connection_id: self.connection_id,
                    device_id: None,
                    protocol: &self.protocol,
                    transport: &self.transport,
                    peer_addr: &self.peer_addr,
                    summary: None,
                };
                self.slot.tap(TapDirection::Rx, &meta, &filled[before..]);
            }
        }
        poll
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for TappedStream<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<StdResult<usize>> {
        let poll = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &poll {
            if *n > 0 && self.slot.is_enabled() {
                let meta = TapEmitMeta {
                    connection_id: self.connection_id,
                    device_id: None,
                    protocol: &self.protocol,
                    transport: &self.transport,
                    peer_addr: &self.peer_addr,
                    summary: None,
                };
                self.slot.tap(TapDirection::Tx, &meta, &buf[..*n]);
            }
        }
        poll
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<StdResult<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<StdResult<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}
```

#### 组件 4–5：`PipelinedMux<TxId>` 与 `HalfDuplexBus<F>`（RS-485 单从站隔离总线）

1. **`PipelinedMux<TxId, Req, Resp>`**：
   - 将底层 `TappedStream<GuardedIo<TcpStream>>` 经 `tokio::io::split` 拆分为独立 **Writer Task** 与 **Reader Task**；
   - 维护固定容量在途路由表 `in_flight: parking_lot::Mutex<HashMap<TxId, PendingReply>>` 与并发度信号量 `Semaphore(max_in_flight)`（如 Modbus TCP 默认 `8`、MC 4E 默认 `8`、S7 按协商 `AmQ` 窗口动态设定）；
   - **发送无队头阻塞**：多个采集/控制任务并发分配递增 `TxId`（Modbus MBAP Transaction ID / MC 4E Serial / S7 PDU Ref），写入 `mpsc` 队列由 Writer Task 流水线连续刷出，Reader Task 解码响应头提取 `TxId` 后 O(1) 唤醒对应 `oneshot::Sender`；
   - **超时自愈**：单请求超时后从 `in_flight` 摘除自身，若超时响应迟到，Reader Task 丢弃孤儿帧并记指标而不破坏活跃 TCP 连接；仅当底层 TCP 发生帧边界失步或 EOF/RST 时关闭通道并触发重连。
2. **`HalfDuplexBus<F>`（重构原 `dlt645`/`cjt188` `MeterBus` + 支撑 `Modbus RTU` / `Modbus RTU-over-TCP`）**：
   - **核心改进：物理链路错误 vs 从站级业务超时严格分层**！
   - 每次交易由单 `Mutex<Option<BusTransport>>` 保证 RS-485 半双工排他收发，但**绝不因单从站超时或线路尾噪（1 字节毛刺）销毁串口句柄**：
     - 收到单从站超时或 CRC/校验失败后，调用 `recover_line()`：① 清空用户态 `Framed` 读缓冲；② 串口模式调用 `serialport::SerialPort::clear(ClearBuffer::Input)` 刷新内核 UART FIFO；③ 异步等待一个可配置静默窗口 `inter_frame_silence`（默认 `max(T3.5, 20 ms)`）；④ **完好归还 `BusTransport` 给 `Mutex`**！
     - 仅当 OS 返回真实物理断开错误（`ENXIO` / `EIO` / `BrokenPipe` / `ConnectionReset` / `UnexpectedEof`）时才淘汰连接并请求 `SupervisorLoop` 重连。
   - **内置每从站轻量熔断器（`PerSlaveCircuitBreaker`）**：每个从站地址维护 `consecutive_timeouts` 与 `cooldown_until: Instant`（如连续 3 次超时后以 `5s → 15s → 30s` 指数退避探测）。当总线上 32 块电表中 1 块断电时，该表自动进入冷却并向 SoA 写入 `QualityValidity::Invalid`，其余 31 块电表**零阻塞、零断连、全速正常轮询**！

---

### 1.3 `#[derive(DriverMetadata)]` 过程宏完整设计（独立第 32 Crate `ng-gateway-macros`，消灭 9,873 LOC 手写 `metadata.rs`）

现网 14 个驱动/插件手写了 **9,873 LOC** 的 `metadata.rs`（仅 `kafka` 1,393 行、`pulsar` 1,516 行、`iec104` 967 行、`dnp3` 891 行），与 `types.rs`/`config.rs` 中的 `serde` 结构体双重维护，直接制造了 **256 处重复阈值** 与诸如 ThingsBoard 暴露虚假 `protobuf` 选项等严重漂移 Bug。

新架构在独立第 32 个 Workspace 成员 Crate **`crates/ng-gateway-macros`**（`[lib] proc-macro = true`，`publish = false`，仅依赖轻量 `syn` / `quote` / `proc-macro2`）中实现 **`#[derive(DriverMetadata)]`**，并由 `ng-gateway-spi` 统一导出（`pub use ng_gateway_macros::DriverMetadata;`），实现 **“Rust 强类型配置结构体 = 唯一 UI Schema 真源 = 唯一校验真源 = 唯一敏感字段脱敏真源”**！

> **32-Crate 拓扑精确锁定**：Rust 编译器强制要求 `proc-macro = true` 必须是独立 Crate，绝不可内联进普通 `rlib` `ng-gateway-spi`。因此全仓正式锁定为 **32 首方 Crate**（12 核心含独立过程宏 `ng-gateway-macros` + 6 纯协议栈 + 14 驱动/插件）。`ng-gateway-macros` 位于依赖图最底层（L0 旁支，仅编译一次），对 Layer 2 14 路驱动与 Layer 3 `ng-gateway-core` 并行编译零阻塞。

#### 属性语法完整规范

| 属性注解 | 作用对象 | 参数规范 | 展开行为 |
| :--- | :--- | :--- | :--- |
| `#[metadata(group(id = "...", label_en = "...", label_zh = "...", order = 1))]` | `struct` | 分组定义，可声明多个 | 生成 `UiNode::Group` 树形分组 |
| `#[metadata(label_en = "...", label_zh = "...", desc_en = "...", desc_zh = "...")]` | `field` / `variant` | 必填中英文标签，可选提示语 | 生成多语言 `LocalizedText { en, zh }`，消除手写 `HashMap` |
| `#[metadata(group = "connection", order = 10)]` | `field` | 所属分组与排序号 | 自动归入对应表单卡片并稳定排序 |
| `#[metadata(min = 1, max = 65535, step = 1, pattern = "...")]` | `field` | 数值边界 / 正则 | **同时生成** UI `Rules` 与运行时 `validate_config()` 校验（单源永不漂移！） |
| `#[metadata(secret)]` | `EncryptedSecret` 字段 | 标记敏感凭据 | ① 强制字段类型为 `EncryptedSecret` 或 `Option<EncryptedSecret>`（编译期类型断言！）；<br>② UI 控件自动渲染为 `UiDataType::Password`；<br>③ 自动注册进 `MetadataDescriptor::secret_json_pointers()`，联动存储层 AES-256-GCM 加密与 API 层 `"********"` 哨兵掩码保原！ |
| `#[metadata(visible_when(field = "mode", equals = "rtu"))]` | `field` | 条件显隐表达式 | 生成 `When { target, operator, value }`，且校验时自动跳过不可见字段 |
| `#[metadata(flatten_enum(tag = "kind"))]` | `enum` 字段 | 嵌套 Tagged Enum | 自动为枚举每个变体生成下拉选项 + 条件分组表单，彻底消灭手写 `When` 链 |
| `#[metadata(unit = "ms")]` | `field` | 物理单位提示 | 前端输入框后缀自动展示单位（如 `ms`、`bytes`、`%`） |

#### 驱动配置单源声明示例（替代旧版 728 LOC `modbus/src/metadata.rs` + 718 LOC `types.rs`）

```rust
//! Single-source-of-truth Modbus channel configuration with auto-derived UI Metadata.
//!
//! Replaces 728 lines of hand-written `modbus/src/metadata.rs` with zero config drift.

use ng_gateway_spi::metadata::{DriverMetadata, DriverSchemas, MetadataSchema};
use ng_gateway_types::secret::EncryptedSecret;
use serde::{Deserialize, Serialize};

/// Modbus connection transport variant (tagged enum eliminates invalid field combinations).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, DriverMetadata)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ModbusConnection {
    /// Standard Modbus TCP over IPv4/IPv6 with pipelined MBAP transaction multiplexing.
    #[metadata(label_en = "Modbus TCP", label_zh = "Modbus TCP")]
    Tcp {
        #[metadata(label_en = "Host", label_zh = "主机地址", order = 1)]
        host: String,
        #[metadata(label_en = "Port", label_zh = "端口", min = 1, max = 65535, order = 2)]
        port: u16,
    },
    /// Modbus RTU over RS-485/RS-232 serial port (supports 8N1, 8E1, 8O1, 8N2).
    #[metadata(label_en = "Modbus RTU (Serial)", label_zh = "Modbus RTU (串口)")]
    Rtu {
        #[metadata(label_en = "Serial Port", label_zh = "串口设备路径", order = 1)]
        port: String,
        #[metadata(label_en = "Baud Rate", label_zh = "波特率", min = 300, max = 921600, order = 2)]
        baud_rate: u32,
        #[metadata(label_en = "Parity", label_zh = "校验位", order = 3)]
        parity: SerialParity,
        #[metadata(label_en = "Stop Bits", label_zh = "停止位", order = 4)]
        stop_bits: SerialStopBits,
    },
    /// Modbus RTU frames encapsulated directly over TCP (for serial-to-Ethernet DTUs).
    #[metadata(label_en = "Modbus RTU over TCP", label_zh = "Modbus RTU over TCP 透传")]
    RtuOverTcp {
        #[metadata(label_en = "Host", label_zh = "主机地址", order = 1)]
        host: String,
        #[metadata(label_en = "Port", label_zh = "端口", min = 1, max = 65535, order = 2)]
        port: u16,
    },
}

/// Example plugin auth config demonstrating `#[metadata(secret)]` compile-time enforcement.
#[derive(Clone, Debug, Serialize, Deserialize, DriverMetadata)]
#[serde(rename_all = "camelCase")]
#[metadata(group(id = "auth", label_en = "Authentication", label_zh = "身份认证", order = 1))]
pub struct OpcUaAuthConfig {
    #[metadata(group = "auth", label_en = "Username", label_zh = "用户名", order = 1)]
    pub username: String,
    /// Compile-time enforced `EncryptedSecret`: auto-renders as Password input,
    /// encrypted via AES-256-GCM in SQLite, masked as `"********"` on readback.
    #[metadata(group = "auth", label_en = "Password", label_zh = "密码", secret, order = 2)]
    pub password: EncryptedSecret,
}
```

#### 编译期敏感字段铁律（`#[metadata(secret)]` 展开校验）

宏在为任意标注 `#[metadata(secret)]` 的字段展开代码时，**自动插入静态 Trait 约束断言**，阻止开发者误把明文 `String` 标成 `secret`：

```rust
/// Marker trait implemented ONLY for `EncryptedSecret` and `Option<EncryptedSecret>`.
/// Prevents accidentally declaring a plain `String` field with `#[metadata(secret)]`.
pub trait SealedSecretField {}
impl SealedSecretField for ng_gateway_types::secret::EncryptedSecret {}
impl SealedSecretField for Option<ng_gateway_types::secret::EncryptedSecret> {}

/// Compile-time assertion emitted by `#[derive(DriverMetadata)]` for every `#[metadata(secret)]` field.
#[inline(always)]
pub const fn assert_secret_field_type<T: SealedSecretField>() {}
```

同时，宏自动生成 `fn secret_json_pointers() -> &'static [&'static str]`（支持 RFC 6901 及数组通配符，如 `&["/connection/password", "/tls/privateKeyPassphrase", "/users/*/password"]`），`ng-gateway-storage::crypto::json_mask` 直接消费此静态切片完成入库 AES-256-GCM 加密、API 出库 `"********"` 脱敏以及 PATCH/PUT 更新收到 `"********"`（或 PATCH 省略键）时自动保留原密文——**彻底消除每个驱动/插件手写 `readback.rs` 做 `serde_json::Value` 字符串键查找与手工脱敏的脆弱代码！**

---

### 1.4 凭证统一加密 SSOT 与 P2 全部预留扩展点（对齐文档 13 R-01 ~ R-16）

1. **全驱动凭证统一至全仓唯一加密 SSOT（对齐文档 04 / 05 / 08 / 12）**：
   - **密文线缆格式唯一锁定**：纯 JSON 字符串 **`$enc:v1:aes256gcm:<key_id>:<b64url_nopad(nonce_12B || ciphertext || tag_16B)>`**（绝不改变 JSON 字段类型，天然匹配 SQLite `CHECK (LIKE '$enc:v1:%')` 与 Support Bundle 脱敏正则 `R07`，且永不与用户明文 Token 碰撞）；
   - **AAD 域分离绑定逻辑稳定 `uid`**：统一构造为 **`ng-gateway:enc:v1|{table}|{uid}|{rfc6901_or_wildcard_pointer}`**（例如 `ng-gateway:enc:v1|app|0195f2a0-...|/users/*/password`）。AAD 绑定实体的不可变逻辑 `uid` 而非易变自增 `row_id` 或易变数组下标，彻底根治快照回滚重建、克隆实体及增删数组第 0 项导致的密文解密失败！KEK 路径唯一锁定 `/var/lib/ng-gateway/secrets/master.key`；
   - **覆盖范围**：OPC UA 客户端用户密码 & 私钥口令、OPC UA Server `users/*/password` & 私钥口令、ThingsBoard Access Token / Basic Password / Provision Secret / TLS 私钥口令、Kafka SASL Password / TLS 私钥口令、Pulsar Token / OAuth2 Secret / TLS 私钥口令、IEC 61850 mTLS 私钥口令、DNP3 TLS 私钥口令、DL/T 645 写权限操作员密码；
   - 运行时由 `ng-gateway-storage` 在装配 `ChannelInitContext` / `NorthwardInitContext` 时通过 `unseal_json_for_runtime` 原地解密为 `ZeroizeOnDrop` 的 `SecretString` 传入驱动，外部插件 `stderr` 日志流同步过宿主 `StreamingLineRedactor`，**绝不在任何日志、Wire Tap 帧、Support Bundle 或 REST 响应中泄漏明文**。

2. **在 `ng-gateway-spi` 显式补齐文档 13 全部 P2 预留挂点（零断链清单）**：
   除第 1.1 节已落地的 **`NorthwardInitContext`（R-01）**、**`DeliveryMeta`（R-02）**、**`NorthwardSendError::is_retryable()`（R-03）**、**`ReplyEnvelope`（R-04）** 与 **`NorthwardPlugin::on_topology_birth_death`（Sparkplug B 3.0 生命周期回调）** 外，在 `crates/ng-gateway-spi` 显式固化以下两套核心 P2 SPI 契约（`OutboxBuffer` 使用 `#[async_trait]` 确保 `dyn`-compatible，可直接装入 `Option<Box<dyn OutboxBuffer>>`）：

```rust
//! Reserved P2 Northward Codec (`UplinkEncoder`) & Store-and-Forward (`OutboxBuffer`) SPI contracts.
//!
//! Aligned 1:1 with Document 13 (R-05, R-06, R-08) and Document 07 `DeliveryEngine`.
//! Phase 1 ships `SemanticJsonEncoder`, `MappedJsonEncoder`, and `DeliveryPolicyMode::LatestOnly`;
//! Phase 2 plugs in `ProtobufEncoder`, `SparkplugBEncoder`, and `RingWalBuffer` with zero SPI breaks.

use async_trait::async_trait;
use bytes::Bytes;
use ng_gateway_types::{
    error::NorthwardResult,
    sample::NorthwardBatchRef,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Wire payload format indicator aligned with MQTT v5 `Payload Format Indicator` property.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PayloadFormatKind {
    /// Valid UTF-8 text payload (JSON / mapped_json; MQTT v5 PFI = 1).
    Utf8Text,
    /// Opaque binary payload (Protobuf v1 / Sparkplug B; MQTT v5 PFI = 0).
    Binary,
}

/// Self-describing encoded uplink payload returned by `UplinkEncoder`.
#[derive(Clone, Debug)]
pub struct EncodedPayload {
    /// Final immutable wire bytes ready for transport framing.
    pub bytes: Bytes,
    /// Text vs binary wire format indicator.
    pub format_indicator: PayloadFormatKind,
    /// Standard MIME content type (e.g., `"application/json"` or `"application/x-protobuf"`).
    pub content_type: &'static str,
}

/// Unified encoder trait decoupling payload serialization from transport/topic routing (Document 13 R-06).
///
/// Phase 1 implements `SemanticJsonEncoder` and `MappedJsonEncoder` (`jaq-core 3.1.2`);
/// Phase 2 adds `ProtobufV1Encoder` and `SparkplugBEncoder` under the exact same contract.
pub trait UplinkEncoder: Send + Sync + 'static {
    /// Encode one columnar telemetry/attribute/lifecycle batch into `EncodedPayload`.
    fn encode_batch(
        &self,
        batch: NorthwardBatchRef<'_>,
        meta: &crate::DeliveryMeta,
    ) -> NorthwardResult<EncodedPayload>;
}

/// Open tagged uplink payload configuration schema (Document 13 R-08).
///
/// Adding P2 `ProtobufV1` / `SparkplugB` variants preserves 100% JSON schema forward stability.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum UplinkPayloadConfig {
    /// Full 15-field semantic JSON envelope (Phase 1 default).
    EnvelopeJson,
    /// Structured key-value JSON with optional metadata fields.
    Kv { include_meta: bool },
    /// Timeseries row array JSON.
    TimeseriesRows { include_meta: bool },
    /// Declarative `jaq-core 3.1.2` JSON remapping with explicit dialect version guard.
    MappedJson(MappedJsonConfig),
}

/// Explicit dialect tag preventing legacy JMESPath expressions from silently mis-evaluating under `jaq`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExprDialect {
    /// `jaq-core 3.1.2` (`jq` syntax, safe bounded subset).
    #[default]
    JqV1,
}

/// Configuration payload for `UplinkPayloadConfig::MappedJson`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MappedJsonConfig {
    /// Explicit expression dialect marker (`jq_v1`).
    #[serde(default)]
    pub expr_dialect: ExprDialect,
    /// Output dotted path -> `jq` expression mapping table.
    pub mappings: std::collections::BTreeMap<String, String>,
}

/// Per-app delivery durability policy persisted in `app.queue_policy` JSON (Document 13 R-05 / R-12).
///
/// Phase 1 runtime accepts `LatestOnly`; supplying `DiskStoreAndForward` returns an explicit
/// `501 FEATURE_NOT_IMPLEMENTED` validation error rather than failing JSON deserialization.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum DeliveryPolicyMode {
    /// Keep only the latest state per point in memory (zero disk I/O).
    #[default]
    LatestOnly,
    /// Reserved P2 mode: online zero-wear fast path + segmented WAL spill on disconnect/backpressure.
    DiskStoreAndForward(StoreAndForwardPolicy),
}

/// Replay scheduling order when draining buffered WAL records after reconnection.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReplayOrder {
    #[default]
    LiveFirst,
    StrictFifo,
}

/// Eviction strategy when the app or global disk quota ceiling is reached.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BufferEvictionPolicy {
    #[default]
    DropOldest,
    DropNewest,
}

/// Per-app configuration parameters for P2 disk-backed Store-and-Forward.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StoreAndForwardPolicy {
    pub max_disk_mb: u32,
    pub max_age_secs: u64,
    pub segment_size_mb: u16,
    pub flush_interval_ms: u32,
    #[serde(default)]
    pub eviction: BufferEvictionPolicy,
    #[serde(default)]
    pub replay_order: ReplayOrder,
    pub max_backfill_msg_per_sec: u32,
    pub max_backfill_kb_per_sec: u32,
}

/// Single self-contained compressed batch stored in or popped from an `OutboxBuffer`.
#[derive(Clone, Debug)]
pub struct BufferedBatch {
    pub sequence: u64,
    pub frame_kind: u8,
    pub record_count: u32,
    pub first_ts_ms: i64,
    pub expire_at_ms: i64,
    pub payload: Bytes,
}

/// Lock-free / low-overhead statistics exported to Prometheus `ng_gateway_northward_disk_buffer_*`.
#[derive(Clone, Copy, Debug, Default)]
pub struct OutboxStats {
    pub total_bytes_on_disk: u64,
    pub pending_batches: u64,
    pub pending_records: u64,
    pub active_segments: u32,
    pub oldest_batch_ts_ms: Option<i64>,
    pub dropped_batches_total: u64,
    pub expired_batches_total: u64,
}

/// Errors returned by durable `OutboxBuffer` implementations.
#[derive(Debug, thiserror::Error)]
pub enum OutboxError {
    #[error("disk quota exceeded and eviction policy rejected new batch")]
    QuotaExceeded,
    #[error("filesystem free-space guardrail triggered")]
    LowDiskSpace,
    #[error("underlying outbox I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("corrupted outbox metadata or frame: {reason}")]
    Corruption { reason: String },
}

/// Pluggable `dyn`-compatible durable outbox contract backing P2 Store-and-Forward (Document 13 R-05).
///
/// Explicitly annotated with `#[async_trait]` so `LatestDelivery` / `AppActor` can hold
/// `Option<Box<dyn OutboxBuffer>>` without `E0038` dyn-compatibility failures; cold-path disk I/O
/// latencies (ms) dwarf dynamic future boxing (~ns).
#[async_trait]
pub trait OutboxBuffer: Send + Sync + 'static {
    /// Append one canonical batch into the durable segmented WAL.
    async fn append(&self, batch: BufferedBatch) -> Result<u64, OutboxError>;

    /// Peek up to `max_batches` / `max_bytes` unread batches without advancing durable cursor.
    async fn peek_next(
        &self,
        max_batches: usize,
        max_bytes: usize,
        now_ms: i64,
    ) -> Result<Vec<BufferedBatch>, OutboxError>;

    /// Commit durable cursor up to `inclusive_seq` after upstream `BrokerAcknowledged`.
    async fn commit_up_to(&self, inclusive_seq: u64) -> Result<(), OutboxError>;

    /// Flush in-memory write coalescing buffers and cursor state on graceful shutdown.
    async fn flush(&self) -> Result<(), OutboxError>;

    /// Read current outbox statistics for Prometheus and health views.
    fn stats(&self) -> OutboxStats;

    /// Return the app-scoped physical directory backing this outbox.
    fn dir(&self) -> &PathBuf;
}
```

   - `ng-gateway-spi` 同步抽提共享 `DualLaneMqttEngine`（复用 ThingsBoard 久经验证的 `Data`/`Reply` 双泳道优先级防饿死机制与分包器，抽象传输层以在 P2 接入 `rumqttc-v5-next`）；
   - `plugins/ng-plugin-kafka` 内部将底层客户端统一抽象为 **`trait KafkaTransportBackend`**（Phase 1 由 `RdkafkaBackend` 实现；P2 在同一插件内以 Cargo feature `backend-pure-rust` 零侵入挂载纯 Rust `rskafka 0.6.0`，且 `config.rs` 零引用 `rdkafka::*` 类型，详见文档 13 第三章）。

---

## 第 2 章：全部 10 南向 + 4 北向 P0/P1 协议缺陷精准修复与架构升级设计

本章对照现网实锤源码行号，对全部 **10 个南向驱动** 与 **4 个北向插件** 逐一给出根因定位与工程级修复方案。所有修复均严格遵循工业现场 **“严格发送、宽容接收（Postel's Law）+ 故障单点隔离 + 告警可观测”** 原则。

### 2.1 全量 10 个南向驱动 P0/P1 缺陷修复与架构升级

#### 1. Modbus（`drivers/ng-driver-modbus`）—— 6 项根治（从 C+ 跃升至 A+）

| 缺陷等级 | 现网实锤位置与病灶 | 终极重构修复方案 |
| :---: | :--- | :--- |
| **P0** | **RTU 硬拒 `8N1`**：[modbus/src/types.rs#L104-L115](../../../ng-gateway-southward/modbus/src/types.rs#L104-L115) 强校 `Parity::None => StopBits::Two` | **放行 `8N1` / `8E1` / `8O1` / `8N2`**：允许任意合法 `(Parity, StopBits)` 组合；在 T3.5 帧间静默计算（[modbus/src/connector.rs#L105-L111](../../../ng-gateway-southward/modbus/src/connector.rs#L105-L111)）按实际字符位数计算：`bits_per_char = 1 (start) + 8 (data) + (parity != None) as u32 + stop_bits`（`8N1` 为 10 bit，`8N2`/`8E1` 为 11 bit），`t35_us = if baud > 19200 { 1750 } else { (35 * bits_per_char * 100_000) / baud }`。UI 仅对 `8N1` 显示非阻断提示。 |
| **P0** | **`String`/`Binary` 字序倒序**：[modbus/src/value_codec.rs#L118-L127](../../../ng-gateway-southward/modbus/src/value_codec.rs#L118-L127) 调用 `layout.bytes(words)` 套用通道 `word_order` | **彻底剥离 `word_order` 与字节流/字符串**：多字数值标量（`Int32`/`UInt32`/`Float32`/`Int64`/`UInt64`/`Float64`/`Timestamp`）继续使用 `(byte_order, word_order)`；**`String` 与 `Binary` 严格按寄存器地址升序遍历 `words`**，仅受独立字段 `string_byte_swap: bool`（默认 `false`，即每 16-bit 寄存器大端 `[hi, lo]`；兼容老旧 PLC 选 `true` 为 `[lo, hi]`）控制，彻底根治 `CDAB` 模式下 `"ABCD1234"` 被反转成 `"3412CDAB"` 的严重数据损坏！ |
| **P0** | **TCP 假并发 + 缺 `TCP_NODELAY` + 逐 tick 堆分配**：[modbus/src/connection.rs#L195-L250](../../../ng-gateway-southward/modbus/src/connection.rs#L195-L250) 用单 `Mutex<Slot>` 锁死 `tokio-modbus`，且 [modbus/src/handle/mod.rs#L482-L492](../../../ng-gateway-southward/modbus/src/handle/mod.rs#L482-L492) 每次 `execute_group` 对每个点位执行 `vec![0; qty]` 堆分配 | ① **替换为自研极简 MBAP 编解码 + `ng-gateway-spi::transport::PipelinedMux<u16>`**：利用 16-bit MBAP `Transaction ID` 实现真正并发流水线（`max_in_flight = 8..=16`），彻底卸载 `tokio-modbus` 单 `Mutex` 瓶颈；自动继承 `TcpTransport` 的 `TCP_NODELAY` + `SO_KEEPALIVE`；<br>② **零分配复用读缓冲**：在 `CompiledModbusPlan` 旁配池化 `ModbusScratch { words: Vec<u16>, bits: Vec<bool>, rx_buf: BytesMut }`，每批 PDU 直接原地解码进 `SlotBatchSink::push_sample`，**`execute_group` 热路径堆分配从 N 次/tick 降至 0 次/tick！** |
| **P1** | **缺失 `Modbus RTU-over-TCP`**：[modbus/src/types.rs#L100-L135](../../../ng-gateway-southward/modbus/src/types.rs#L100-L135) 仅支持 `Tcp` 和 `Rtu` | 接入 `HalfDuplexBus<ModbusRtuCodec>`，通过 `ModbusConnection::RtuOverTcp { host, port }` 直接在 `TcpTransport` 上收发带 CRC-16 的 RTU 帧（无 MBAP 头），零额外复杂度即覆盖 95% 工业串口服务器/4G DTU 透传场景。 |
| **P1** | **批读 `0x02` 无降级**：[modbus/src/handle/mod.rs#L494-L515](../../../ng-gateway-southward/modbus/src/handle/mod.rs#L494-L515) 任一批次返异常即 `?` 中断整设备采集 | **自适应二分降级（Adaptive Batch Splitting）**：见下方完整算法与代码骨架，遇 `0x02 Illegal Data Address` / `0x03 Illegal Data Value` 自动二分拆批定位空洞或坏寄存器，隔离单点写 `push_point_fault` 并缓存拆分后的有效子批计划，后续轮询不再重复踩坑！ |
| **P2** | **Coils 末字节未用填充位拒收**：[modbus/src/handle/mod.rs#L139-L143](../../../ng-gateway-southward/modbus/src/handle/mod.rs#L139-L143) | 遵循 Postel's Law：仅按请求 `quantity` 掩码提取有效低位 bit；若未用高位非零仅记单次 `tracing::debug!` 日志，绝不拒收合法从站数据。 |

**Modbus 批读 `0x02` 自适应二分降级与零分配核心实现**：

```rust
//! Adaptive binary-splitting fallback for Modbus batch reads upon Exception 0x02/0x03.
//!
//! Isolates unmapped register holes or invalid single points without breaking sibling points,
//! and caches the refined split batches inside the device's compiled plan.

use ng_gateway_spi::SlotBatchSink;
use ng_gateway_types::error::{DriverError, DriverResult};
use std::collections::VecDeque;

/// Modbus exception codes that indicate an address hole or invalid slice rather than transport failure.
const MODBUS_EXC_ILLEGAL_DATA_ADDRESS: u8 = 0x02;
const MODBUS_EXC_ILLEGAL_DATA_VALUE: u8 = 0x03;

/// One contiguous register/coil batch covering a slice of compiled points `[first_idx..end_idx)`.
#[derive(Clone, Debug)]
pub struct PlannedBatch {
    pub function: u8,
    pub start_addr: u16,
    pub quantity: u16,
    /// Indices into `CompiledModbusPlan::points` sorted by ascending register address.
    pub point_indices: Vec<usize>,
}

/// Outcome of executing one batch PDU against the transport.
pub enum BatchReadOutcome {
    /// Full batch succeeded; decoded bytes are available inside caller's reusable scratch buffer.
    Ok,
    /// Slave returned a Modbus protocol exception code (connection remains healthy).
    ProtocolException(u8),
}

/// Execute `batch` with automatic binary-split fallback on `0x02`/`0x03`.
///
/// Returns `Ok(refined_batches)` when splitting occurred so the caller can replace the
/// failing batch in its cached plan and avoid repeated exception round-trips on future ticks.
pub async fn read_batch_with_split_fallback<F, Fut>(
    initial: &PlannedBatch,
    points: &[CompiledPointMeta],
    now_ns: i64,
    sink: &mut dyn SlotBatchSink,
    mut execute_pdu: F,
) -> DriverResult<Option<Vec<PlannedBatch>>>
where
    F: FnMut(&PlannedBatch, &mut dyn SlotBatchSink) -> Fut,
    Fut: std::future::Future<Output = DriverResult<BatchReadOutcome>>,
{
    match execute_pdu(initial, sink).await? {
        BatchReadOutcome::Ok => return Ok(None),
        BatchReadOutcome::ProtocolException(code)
            if code != MODBUS_EXC_ILLEGAL_DATA_ADDRESS && code != MODBUS_EXC_ILLEGAL_DATA_VALUE =>
        {
            // Non-address exception (e.g. 0x04 Slave Failure / 0x06 Busy): fault points in this batch only.
            mark_batch_points_fault(initial, points, now_ns, u32::from(code), "Modbus exception", sink);
            return Ok(None);
        }
        BatchReadOutcome::ProtocolException(_) => {
            // Fall through to iterative binary split (no async recursion).
        }
    }

    let mut queue: VecDeque<PlannedBatch> = VecDeque::with_capacity(8);
    let mut healthy_splits: Vec<PlannedBatch> = Vec::new();
    split_batch_in_half(initial, points, &mut queue);

    while let Some(sub) = queue.pop_front() {
        match execute_pdu(&sub, sink).await? {
            BatchReadOutcome::Ok => {
                healthy_splits.push(sub);
            }
            BatchReadOutcome::ProtocolException(code)
                if (code == MODBUS_EXC_ILLEGAL_DATA_ADDRESS
                    || code == MODBUS_EXC_ILLEGAL_DATA_VALUE)
                    && sub.point_indices.len() > 1 =>
            {
                split_batch_in_half(&sub, points, &mut queue);
            }
            BatchReadOutcome::ProtocolException(code) => {
                // Narrowed down to a single bad point (or non-address exception): isolate only this point.
                mark_batch_points_fault(
                    &sub,
                    points,
                    now_ns,
                    u32::from(code),
                    "Modbus isolated point exception",
                    sink,
                );
            }
        }
    }

    Ok(Some(healthy_splits))
}

fn split_batch_in_half(
    batch: &PlannedBatch,
    points: &[CompiledPointMeta],
    out: &mut VecDeque<PlannedBatch>,
) {
    let mid = batch.point_indices.len() / 2;
    if mid == 0 {
        return;
    }
    for slice in [&batch.point_indices[..mid], &batch.point_indices[mid..]] {
        if let (Some(&first), Some(&last)) = (slice.first(), slice.last()) {
            let start_addr = points[first].address;
            let end_addr = points[last]
                .address
                .saturating_add(points[last].quantity);
            let quantity = end_addr.saturating_sub(start_addr).max(1);
            out.push_back(PlannedBatch {
                function: batch.function,
                start_addr,
                quantity,
                point_indices: slice.to_vec(),
            });
        }
    }
}

fn mark_batch_points_fault(
    batch: &PlannedBatch,
    points: &[CompiledPointMeta],
    now_ns: i64,
    raw_code: u32,
    detail: &str,
    sink: &mut dyn SlotBatchSink,
) {
    for &idx in &batch.point_indices {
        sink.push_point_fault(points[idx].point_slot, now_ns, raw_code, detail);
    }
}
```

---

#### 2. OPC UA 南向驱动（`drivers/ng-driver-opcua`）—— 坏点隔离、非标量扩展与回归 `async-opcua 0.20.x`

1. **[P0 根治] `CreateMonitoredItems` 部分成功容错与坏点后台重探**：
   - **现网病灶**：[opcua/src/subscribe/mod.rs#L455-L466](../../../ng-gateway-southward/opcua/src/subscribe/mod.rs#L455-L466) 中只要 `results` 里有任意 1 个点 `!status.is_good()`，直接 `return Err(DriverError::SessionError(...))` 令整个通道断开重连死循环。
   - **终极修复**：
     - 逐项遍历 `(node, created)`：
       - 若 `status.is_good()`：计入活跃订阅映射，正常接收数据变更推送；
       - 若 `!status.is_good()`（如 `BadNodeIdUnknown`、`BadUserAccessDenied`、`BadAttributeIdInvalid`）：**绝不中断订阅初始化！** 立即向 `SlotBatchSink::push_point_fault` 写入该点 `QualityValidity::Invalid` + 原始 OPC UA `StatusCode` 位值，记 `tracing::warn!`，并将该 `(subscription_id, node_id, point_slot)` 放入通道级 `QuarantinedItems` 队列；
     - 仅当整批调用全部失败（如 `BadSubscriptionIdInvalid` / Session 级传输错误，或 100% 全部节点均因通信类错误失败）时才触发会话重建；
     - **低频自愈重探器**：后台每 `60s`（可配置 `failed_item_reprobe_interval_s`，默认 `60s`，`0` 禁用）对 `QuarantinedItems` 中可恢复类错误（排除配置语法错误）批量重新发起 `CreateMonitoredItems`，一旦 PLC 恢复该节点即自动无缝恢复采集！
2. **[P1 补齐] 数组与非标量支持**：
   - 取消 [commissioning/browse.rs#L137-L143](../../../ng-gateway-southward/opcua/src/commissioning/browse.rs#L137-L143) 对 `ValueRank != -1` 的一刀切拒绝：
     - 支持在点位配置中声明 `index_range: Option<String>`（直接透传 OPC UA `ReadValueId.index_range`，例如 `"0"`、`"2:5"`，从服务器侧原生切片提取单元素或子数组！）；
     - 对于整数组或 `ExtensionObject` 复合变量，当点位 `logical_data_type == DataType::String`（JSON 序列化呈现）或 `DataType::Binary`（原始编码）时直接无损映射，覆盖振动频谱/配方/批次等常见场景。
3. **[P0 安全 + P1 去 Fork] 废弃 `Basic128Rsa15` & 回归上游 `async-opcua 0.20.x`**：
   - 严格对齐[文档 09](09-third-party-fork-elimination-and-crate-adoption.md)：彻底删除 `Basic128Rsa15` 兼容代码与 `third-party/aws-lc-rs` 的 `legacy-rsa` 补丁；
   - 随 `ByteBudget` 全面退役，直接卸载 `third-party/async-opcua-{xml,types,macros,core-namespace,nodes,crypto,codegen}` 7 个臃肿目录（释放 ~90 万 LOC！），升级 `async-opcua-{core,client,server}` 至上游 **`0.20.x`**（仅保留提交上游 PR 中的极薄 `SecurityMode=None` 空 nonce / 外部广告端点补丁，6 个月内完成上游合入退场）。

---

#### 3. DL/T 645 & CJ/T 188（`drivers/ng-driver-dlt645`、`drivers/ng-driver-cjt188`、`protocols/ng-proto-cjt188`）

1. **[P0 根治] RS-485 多表共享总线按表隔离，严禁毁串口句柄**：
   - **现网病灶**：[dlt645/src/bus/mod.rs#L194-L202](../../../ng-gateway-southward/dlt645/src/bus/mod.rs#L194-L202) 与 [cjt188/src/bus/mod.rs#L140-L170](../../../ng-gateway-southward/cjt188/src/bus/mod.rs#L140-L170) 在单表超时或 `read_buffer` 残留 1 字节毛刺时丢弃 `stream` 并拆毁重建整条 RS-485 总线。
   - **终极修复**：删除两驱动各自重复的 `bus/mod.rs` 与 `bus/write_guard.rs`，全部切换至 **`ng-gateway-spi::transport::HalfDuplexBus`**。单块表超时/CRC 校验错/尾噪时仅清缓冲 + 等静默窗口 + 标记**该表**点位 `Invalid` 并触发该表独立退避（`5s → 15s → 30s`），同总线其余 31 块电/水表毫秒级继续轮询；TCP 透传模式自动获得 `TCP_NODELAY` + `SO_KEEPALIVE`。
2. **[P2 现场兼容] DL/T 645 放宽唤醒前导字节数**：
   - [dlt645/src/bus/mod.rs#L59-L64](../../../ng-gateway-southward/dlt645/src/bus/mod.rs#L59-L64) 将 `wakeup_preamble_len` 从 `{0, 4}` 放宽至 `0..=4`（兼容现场 2/3 个 `0xFE` 电表）。
3. **[P1 补齐控制闭环] CJ/T 188 写 / 阀门控制完整实现**：
   - **现网病灶**：[cjt188/src/control.rs#L1-L18](../../../ng-gateway-southward/cjt188/src/control.rs#L1-L18) 直接返回未实现错误。
   - **终极补齐**（严格遵循 CJ/T 188-2004 / CJ/T 188-2018 规范）：
     - 在 `protocols/ng-proto-cjt188/src/request.rs` 新增写数据帧构造器与确认帧解析器：
       - **阀门控制**：控制码 `C = 0x04`（写数据），数据标识 `DI = 0xA017`（高字节 `0xA0`、低字节 `0x17`，线上按规范低字节先传 `[0x17, 0xA0]`），序号 `SER`，控制字节 `0x55`（开阀）/ `0x99`（关阀）；从站正常应答 `C = 0x84` 返回 2 字节状态字 `ST`（解析 `bit0..1` 阀门状态：`00`=开、`01`=关、`11`=异常），异常应答 `C = 0xC4` 解析错误码；
       - **写标准时间（校时）**：`C = 0x04`, `DI = 0xA015`, 7 字节 BCD `YYYYMMDDhhmmss`；
     - 在 `drivers/ng-driver-cjt188/src/control.rs` 接入标准 `ControlBinding::Physical { key: format!("cjt188:{meter_type:02x}:{address}:{di:04x}") }` 物理坐标排他锁与发前 `ControlSendPhase::Operate` 落盘授权闭环，确保同一块水/气/热表的阀门开关指令绝对防重入、防重放。

---

#### 4. EtherNet/IP（`drivers/ng-driver-ethernet-ip`）—— 4002B Large Forward Open（吞吐 ↑7×）与单 Tag 隔离

- **现网病灶**：[ethernet-ip/src/collect/mod.rs#L130-L169](../../../ng-gateway-southward/ethernet-ip/src/collect/mod.rs#L130-L169) 硬编码 `max_packet_size: 504`、`continue_on_error: false`、`optimize_packet_packing: false`，且任意批读错误直接调用 `pool.retire()` 拆毁整个 CIP 会话池！
- **终极修复**：
  1. **自适应 Large Forward Open（`0x5B`, 4002B）协商**：建连阶段优先发起 CIP Large Forward Open（4002 字节连接缓冲，Logix ControlLogix / CompactLogix 原生支持）；若老旧 PLC 返回 `0x08 Service Not Supported` 或 `0x01/0x0109 Connection Size Unsupported`，**自动静默降级**至标准 Forward Open（`0x54`, 504 字节）并在 `SessionCapabilities` 中记录实际协商 `negotiated_packet_size`；实测单次 Multiple Service Packet（`0x0A`）可打包 Tag 数从 ~20 个跃升至 **~150 个（吞吐 ↑6–7×）**；
  2. **单 Tag 故障隔离（绝不 `pool.retire()`）**：设置 `continue_on_error: true`、`optimize_packet_packing: true`；对 MSP 响应中返回非零 CIP 状态码（如 `0x04 Path Segment Error`、`0x05 Path Destination Unknown`、`0x0F Permission Denied`）的单个 Tag，仅向 `SlotBatchSink::push_point_fault` 写入该点 `Invalid` + 原始 CIP 状态码，**会话完好归还连接池**！仅当底层 TCP 断连或 CIP Session Handle 失效（`0x0064 Invalid Session Handle`）时才淘汰该单条连接；
  3. **多参数写合并为 MSP（`0x0A`）**：在 `execute_control` 处理多参数 Action 时，按 `negotiated_packet_size` 自动打包为单次 Multiple Service Packet 批量写入，大幅降低控制延迟。

---

#### 5. DNP3（`drivers/ng-driver-dnp3`）—— RS-485 多从站、TCP 超时修复与真实断连监听

- **第三方策略锁定**：严格按[文档 09](09-third-party-fork-elimination-and-crate-adoption.md) 锁定决策，**`third-party/dnp3` 暂维持现状，仅剥离其中对 `ng-gateway-runtime::ByteBudget` 的耦合，并通过 `deny.toml` 显式豁免登记**。
- **三项核心修复**：
  1. **支持 RS-485 单串口挂多台 Outstation**：将 `remote_addr: u16` 从 `Dnp3ChannelConfig`（[dnp3/src/connector.rs#L99-L104](../../../ng-gateway-southward/dnp3/src/connector.rs#L99-L104)）下沉至 `Dnp3DeviceConfig`；在 `MasterBuilder` 上遍历该通道下全部启用设备，为每个唯一 `remote_addr` 调用 `builder.add_association(remote_addr, ...)`，所有从站共享同一串口/TCP 通道并独立维护各自 `AssociationHandle` 与 SOE 回调！
  2. **补齐普通 TCP 分支 `connect_timeout_ms`**：在 [dnp3/src/connector.rs#L196-L202](../../../ng-gateway-southward/dnp3/src/connector.rs#L196-L202) 的 `else`（普通 TCP）分支中与 TLS 分支一致构造 `ConnectOptions::default()` 并调用 `options.set_connect_timeout(Duration::from_millis(policy.connect_timeout_ms))` 后使用 `into_connect_handler_with_options(strategy, options)`，消灭 TCP 建连无限挂起隐患。
  3. **替换 `NoopStateListener` / `NoopPortListener` 实时监听真实断连**：实现 `GatewayClientStateListener` 与 `GatewayPortStateListener`（替代 [dnp3/src/connector.rs#L61-L72](../../../ng-gateway-southward/dnp3/src/connector.rs#L61-L72) 的空桩）：
     - `ClientState::Connected` / `PortState::Enabled` → 立即刷新 `watch::Sender<Arc<ConnectionState>>` 为 `Connected`；
     - `ClientState::Disconnected` / `ClientState::WaitAfterFailedConnect` / `PortState::Shutdown` → 毫秒级刷新 `ConnectionState` 为 `Reconnecting` / `Disconnected` 并触发关联点位 `Freshness::Stale` 投影，同时统一重连退避节奏，彻底消除双层重连冲突与长达数分钟的断连感知盲区！

---

#### 6. Mitsubishi MC（`drivers/ng-driver-mc`）与 Siemens S7（`drivers/ng-driver-s7`、`protocols/ng-proto-s7`）与 IEC 104（`drivers/ng-driver-iec104`）

| 驱动 / 协议 | 保留的标杆资产 | 精准升级与修复方案 |
| :--- | :--- | :--- |
| **Mitsubishi MC** | 1E/3E/4E 二进制帧与 `ReadRandom`/`WriteRandom` 权重规划器 | **4E 帧真并发流水线**：将 [mc/src/connection/io.rs#L42-L160](../../../ng-gateway-southward/mc/src/connection/io.rs#L42-L160) 的单飞串行循环迁移至 `ng-gateway-spi::transport::PipelinedMux<u16>`：4E 帧自动启用并发流水线（利用帧头 16-bit `serial` 匹配响应，默认 `max_in_flight = 8`）；1E/3E 帧自动设置 `max_in_flight = 1` 严格保序。同步删除本地 `write_guard.rs`。 |
| **Siemens S7** | 优秀 `ReadPlan` 地址合并规划、PDU/AmQ 协商与 **`ReadStatus::Segmented` 跨批字符串防撕裂检测**（[protocols/s7/src/planner.rs#L80-L92](../../../ng-gateway-protocols/s7/src/planner.rs#L80-L92)） | ① **全面推广 `num_enum 0.7` + `bitfield-struct 0.13` 消灭 51 处裸十六进制魔法分支**：对齐[文档 04](04-strong-typing-and-magic-values-design.md)，重构 `protocols/ng-proto-s7/src/{pdu.rs,transport.rs,variable.rs,error.rs}` 中全部 51 处裸 `0x.. =>` 分支为强类型 `#[derive(TryFromPrimitive, IntoPrimitive)]` 枚举（`PduType`、`FunctionCode`、`AreaCode`、`TransportSize`、`ReturnCode`、`CotpPduType`）；<br>② 删除重复 `write_guard.rs`，切至 `ng-gateway-spi::transport::GuardedIo` + `PipelinedMux`（按协商 AmQ 窗口驱动）；<br>③ 通过 `#[derive(DriverMetadata)]` 在 S7-1200/1500 配置项补充 TIA Portal“关闭优化块访问 + 启用 PUT/GET”醒目引导提示。 |
| **IEC 60870-5-104** | 教科书级 `ng-proto-iec104`（`k/w/t1/t2/t3`、15-bit 序号、全 TypeId、物理 `(CA, IOA)` 排他控制锁） | ① 拆分 1,851 LOC 单文件 [iec104/src/handle/mod.rs](../../../ng-gateway-southward/iec104/src/handle/mod.rs#L1-L160) 为 `monitor.rs`、`control.rs`、`interrogation.rs`；<br>② 新增通道级 `strict_time_validation: bool`（默认 `true`），允许老旧现场 RTU 在关闭严格模式时宽容 `CP56Time2a` 保留位/周几偏差并输出限频 `WARN` 日志。 |
| **IEC 61850** | 在线 `DecodeBudget`、RFC 1006/OSI/MMS、BRCB `EntryID` 续传、SBOw 安全控制 | 见 **第 4 章完整专项设计**（离线 NSD/XSD 解耦、纯 SCL GOOSE、纯 Rust `AF_PACKET`、`iec61850_channel_binding` 独立表）；同步拆分 2,996 LOC [iec61850/src/session/mod.rs](../../../ng-gateway-southward/iec61850/src/session/mod.rs#L1-L200) 为 `lifecycle.rs`/`verify.rs`/`poll.rs`/`report.rs`/`control.rs`，并将 [co_owner.rs#L246-L248](../../../ng-gateway-southward/iec61850/src/co_owner.rs#L246-L248) 硬编码的 `0x3f` 时钟品质位升级为探测宿主机 `adjtimex` NTP/PTP 同步状态动态填充。 |

---

### 2.2 全量 4 个北向插件架构升级与缺陷修复

#### 1. OPC UA Server（`plugins/ng-plugin-opcua-server`）—— 补齐 Username/Password 与 X.509 认证

- **现网病灶**：[opcua-server/src/server.rs#L80-L111](../../../ng-gateway-northward/opcua-server/src/server.rs#L80-L111) 仅注册了 `ANONYMOUS_USER_TOKEN_ID`，缺少 SCADA 现场合规必备的用户级认证与读写权限隔离。
- **终极设计（严格遵循锁定边界：无安全端点不强制只读！）**：
  1. **支持三种可组合的 `UserIdentityToken` 策略**：
     - `Anonymous`（默认兼容旧部署，可按需关闭）；
     - `UsernamePassword`：在插件配置中维护 `users: Vec<OpcUaUserCredential>`，每条记录含 `username: String`、`password: EncryptedSecret`（通过数组通配指针 `/users/*/password` 纳管 `$enc:v1:aes256gcm:...` 密文与逻辑 `uid` AAD，彻底规避数组下标位移或明文落库；认证时使用常量时间比对 `subtle::ConstantTimeEq` 或服务端派生 Argon2id 哈希）、`role: OpcUaAccessRole { ReadOnly, ReadWrite }`；
     - `X509Certificate`：配置受信任用户证书指纹白名单 `trusted_user_certs: Vec<X509UserBinding { thumbprint_sha256: DigestSha256<CertTag>, role: OpcUaAccessRole }>`，验证客户端提交的 `X509IdentityToken` 证书签名、有效期与绑定角色。
  2. **无安全端点（`SecurityPolicy::None`）读写策略锁定**：
     - 当 `allow_no_security = true` 时，**不强制覆盖为只读模式**；是否允许写反控完全遵循用户配置的 `endpoint_write_enabled` 与所认证用户的 `OpcUaAccessRole`（若开启无安全端点且允许匿名写，仅在启动日志输出高可见 `WARN` 提示，绝不替现场运维强行锁死写能力，确保内网调试与老旧 SCADA 兼容）。
  3. **自定义 `Authenticator` 集成至 `async-opcua-server 0.20.x`**：在 `NgGatewayNodeManagerImpl::write` 中读取当前会话绑定的 `OpcUaAccessRole`，若为 `ReadOnly` 则立刻返回 `StatusCode::BadUserAccessDenied`。

---

#### 2. ThingsBoard（`plugins/ng-plugin-thingsboard`）—— 独立原子快照 Checkpoint 与编码零拷贝优化

- **核心升级 1：MQTT Checkpoint 彻底剥离主配置 SQLite**
  - **严格分层**（100% 对齐[文档 05](05-seaorm2-and-sqlite-storage-design.md)）：
    - 低频身份资产 `mqtt_client_id` 与 `provision_credentials`（使用 `EncryptedSecret` 加密）继续留在主配置库 `app_ext` 表，随配置备份迁移；
    - 高频易失的 `rumqttc::SessionStore` 从主库彻底拆出，落地至每 App 自治状态目录 `data/state/northward/thingsboard/app_<app_id>/`（由宿主经 `NorthwardInitContext::state_dir` 注入，目录级 `flock` 独占防双写）：
      ```text
      ┌────────┬─────────┬───────┬──────────────┬───────────┬─────────┬──────────────────┬───────────┬──────────────────────────┬──────────────┐
      │ Magic  │ Version │ Flags │ Scope SHA256 │ OwnerUUID │ LaneCnt │ Lanes[N]         │ NativeLen │ PersistedSession Raw     │ Tail SHA256  │
      │ 8B     │ 2B (v3) │ 2B    │ 32B          │ 16B       │ 2B      │ N × (u16 + u8)   │ 4B        │ (Zero Base64 / Zero JSON)│ 32B          │
      └────────┴─────────┴───────┴──────────────┴───────────┴─────────┴──────────────────┴───────────┴──────────────────────────┴──────────────┘
      ```
    - **原子写入路径**：内存校验 `(len, tail_sha256)` 与上次已写一致则 0 I/O 短路；否则在插件自身 `spawn_blocking` 写 `mqtt_checkpoint.tmp.<seq>` → `sync_data()`（`Normal` 模式下按间隔或断连/停机刷盘，`Strict` 模式每次刷盘）→ POSIX `rename` 原子覆盖 `mqtt_checkpoint.bin`。单次写延迟从 **50–200 ms（8–44 次 `DELETE+EXTRA` 事务）** 骤降至 **< 0.2 ms（WAF ≈ 1.0×）**，主库 `SqliteWriter` 压力清零！
    - **损坏自愈默认策略 `AutoResetCleanSession`**：启动加载遇截断、SHA-256 不符、Scope 变更（改 Broker/凭据）或过期 `OwnerUUID` 时，绝不锁死 App！记录 `ERROR`/`WARN` 并上报健康事件 → 坏文件重命名为 `mqtt_checkpoint.corrupt.<ts>.bin`（最多留 1 份）→ 下次建连临时以 `clean_session = true` 同步清空 Broker 旧态，随后无缝恢复持久会话。首次升级启动时幂等清理主库 `app_ext` 中遗留的 `mqtt.protocol.v1.*` 键（不动 `mqtt_client_id` / `provision_credentials`）。
- **核心升级 2：消灭 `TelemetryChunker` 二次拷贝与常量 Topic 重复格式化**
  - 现网 [thingsboard/src/handle.rs#L244-L280](../../../ng-gateway-northward/thingsboard/src/handle.rs#L244-L280) 每次封包均执行 `format_args!("{BASE_GATEWAY_API_TOPIC}{TELEMETRY}")` 动态分配 `String` Topic，且 `TelemetryChunker` 先序列化到临时缓冲再拷贝进最终 payload。
  - **重构方案**：
    - 全部固定网关 API Topic 声明为 `Bytes::from_static(b"v1/gateway/telemetry")` / `Bytes::from_static(b"v1/gateway/attributes")` / `Bytes::from_static(b"v1/gateway/rpc")`，零格式化、零堆分配（仅 `Bytes::clone` 原子增引用计数）；
    - `TelemetryChunker` 改为**直接流式写入单一 `BytesMut`（使用 `itoa`/`ryu`）**：在写入每个点位前记录 `checkpoint_len = buf.len()`，直接原地追加 `,"k":<semantic_15_field_obj>`；若超过 `max_payload_bytes` 且当前块已有其他点位，则将刚写出的片段 `split_off(checkpoint_len)` 无二次拷贝地挪作下一块起点（或回滚切片），把上一个完整 JSON 块补齐 `}]}` 后 `freeze()` 零拷贝移交 MQTT 发送队列！
- **核心升级 3：清理伪功能与拆分巨石**
  - 彻底删除 [thingsboard/src/metadata.rs#L584](../../../ng-gateway-northward/thingsboard/src/metadata.rs#L584) 中必然运行时报错的虚假 `"protobuf"` 格式选项；
  - 将 3,026 LOC 巨石 [thingsboard/src/session/mod.rs](../../../ng-gateway-northward/thingsboard/src/session/mod.rs#L1-L280) 拆分为 `connect.rs`、`uplink_pump.rs`、`downlink_inbox.rs`、`checkpoint.rs`。

---

#### 3. Kafka / Pulsar 与 `ng-gateway-spi::northward-codec`（`mapped_json` 升级 `jaq-core 3.1.2`）

1. **保留完整 15 字段语义遥测载荷（锁定决策）**：
   - 高频遥测默认编码模式（`EnvelopeJson` / `Kv` / `TimeseriesRows`）**100% 保留完整 15 字段语义结构**（`value`、`quality_validity`、`freshness`、`source_time`、`received_time`、`raw_quality`、`time_quality` 等），**不默认提供轻量标量 JSON 模式**；性能优化由文档 07 的 `FastSemanticJsonWriter`（复用 `BytesMut` + `itoa`/`ryu` + 秒级 RFC3339 缓存）实现 ~11× 编码提速。
2. **`mapped_json` 彻底卸载 `third-party/jmespath` Fork，升级纯 Rust `jaq-core 3.1.2 + jaq-std 3.0.4 + jaq-json 2.0.3`**：
   - **现网痛点**：[ng-gateway-northward-codec/src/payload/mod.rs#L130-L145](../../../ng-gateway-northward-codec/src/payload/mod.rs#L130-L145) 强依赖维护停滞且被 `ByteBudget` 魔改的 `third-party/jmespath`，且缺乏复杂数组过滤/条件分支/数值运算能力。
   - **精确 3.x 依赖配对锁定（不可混用 2.x 子包）**：
     ```toml
     [workspace.dependencies]
     jaq-core = { version = "3.1.2", default-features = false }
     jaq-std  = { version = "3.0.4", default-features = false }
     jaq-json = { version = "2.0.3", default-features = false, features = ["serde_json"] }
     ```
   - **新引擎核心架构**（位于 `crates/ng-gateway-spi/src/northward_codec/mapped_json.rs`，同时作为文档 13 R-07 的可复用 `CompiledJaqFilter` 公共组件）：
     - **真实 `jaq-core 3.1.2` 编译与求值 API**：3.x 已移除 2.x 的 `RcIter` 传参模式，`Loader` 必须串联 **`jaq_core::defs().chain(safe_jaq_std_defs()).chain(jaq_json::defs())`**，`Compiler` 串联 **`jaq_core::funs().chain(safe_jaq_std_funs()).chain(jaq_json::funs())`**；求值时构造 `Ctx::<data::JustLut<Val>>::new(&filter.lut, Vars::new([]))`，通过 `filter.id.run((ctx, input)).map(unwrap_valr)` 执行（编译错误在保存配置时即被拦截返回 `422`）；
     - **纯路径直投 Fast Path**：编译阶段自动识别常见简单路径（如 `.device_name`、`.ts_ms`、`.values.temp.value`），绕过 `jaq` 虚拟机直接以预解析字段切片 `SmallVec<[Arc<str>; 4]>` 零分配提取，复杂表达式才进入 `jaq-core` 字节码解释器；
     - **双层防 CPU / 内存 DoS 硬护栏（根治死循环卡死 Tokio Worker！）**：
       1. **编译期安全子集裁剪（零运行时开销）**：由于 `jaq-core` 无内置步数计费中断器，构建 `Loader` / `Compiler` 时必须显式剔除无界循环与递归原语（禁用 **`while`、`until`、`repeat`、`recurse`**），并在编译期 AST/词法静态扫描拒绝用户自定义 `def`（杜绝 `def f: f; f` 自递归）以及超大 `range` 生成；
       2. **输出规模 + 独立有界超时池兜底**：对每一条规则限制最大输出条目数（`max_output_items = 1` 或多输出上限）与最终 JSON 总字节上限（`max_output_bytes`）；对包含复杂管道/迭代的非常规表达式提供可选有界超时执行边界（独立有界阻塞求值池 + `eval_timeout_ms`，默认 `50ms`），彻底杜绝任意用户配置卡死主 Tokio Worker；
     - **方言版本防误算**：配合 `MappedJsonConfig.expr_dialect = ExprDialect::JqV1`，启动加载缺失该标记的历史配置时显式提示 `422` 迁移而非静默按错误语法求值。

```rust
//! Pre-compiled `jaq-core 3.1.2` (+ `jaq-std 3.0.4` + `jaq-json 2.0.3`) mapped_json engine.
//!
//! - Uses genuine `jaq-core 3.1.2` 3.x API (`data::JustLut<Val>`, `Vars::new([])`, `unwrap_valr`).
//! - Blocks unbounded loops/recursion (`while`, `until`, `repeat`, `recurse`, custom `def`) at
//!   compile time and enforces output-item / output-byte / timeout limits against CPU & memory DoS.
//! - Zero `unwrap()` / `expect()`.

use jaq_core::{
    data,
    load::{Arena, File, Loader},
    unwrap_valr, Compiler, Ctx, Filter, Native, Vars,
};
use jaq_json::Val;
use ng_gateway_types::error::{NorthwardError, NorthwardResult};
use smallvec::SmallVec;
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};

/// Disallowed recursive/unbounded `jaq` standard definitions stripped at compile time
/// to prevent infinite-loop CPU DoS (`while(true; . + 1)`, `until(false; .)`, `repeat(.)`).
const FORBIDDEN_JQ_IDENTIFIERS: &[&str] = &[
    "while", "until", "repeat", "recurse", "recurse_down", "def",
];

/// Execution limits preventing runaway jq expressions from exhausting worker CPU or memory.
#[derive(Clone, Copy, Debug)]
pub struct MappedJsonLimits {
    /// Maximum serialized output JSON size in bytes per encoded event.
    pub max_output_bytes: usize,
    /// Maximum number of declarative output mapping rules per event kind.
    pub max_rules: usize,
    /// Maximum items an expression iterator may yield before fan-out rejection.
    pub max_output_items: usize,
    /// Soft wall-clock budget across all rules of a single event evaluation (default 50 ms).
    pub eval_timeout: Duration,
}

impl Default for MappedJsonLimits {
    fn default() -> Self {
        Self {
            max_output_bytes: 512 * 1024,
            max_rules: 256,
            max_output_items: 64,
            eval_timeout: Duration::from_millis(50),
        }
    }
}

/// Reusable single-expression `jaq-core 3.1.2` compiled filter (Document 13 R-07 `CompiledJaqFilter`).
pub struct CompiledJaqFilter {
    filter: Filter<Native<Val>>,
    max_output_items: usize,
}

impl CompiledJaqFilter {
    /// Compile one `jq` expression against the bounded DoS-safe `jaq-core 3.1.2` standard library.
    pub fn compile(expr: &str, max_output_items: usize) -> NorthwardResult<Self> {
        validate_safe_jq_subset(expr)?;

        // Strip unbounded loop/recursion definitions (`while`, `until`, `repeat`, `recurse`)
        // from `jaq_std::defs()` while retaining core arithmetic, object, string, and array helpers.
        let safe_std_defs = jaq_std::defs()
            .into_iter()
            .filter(|def| !FORBIDDEN_JQ_IDENTIFIERS.contains(&def.name));
        let defs = jaq_core::defs()
            .chain(safe_std_defs)
            .chain(jaq_json::defs());

        let safe_std_funs = jaq_std::funs()
            .into_iter()
            .filter(|(name, _, _)| !FORBIDDEN_JQ_IDENTIFIERS.contains(name));
        let funs = jaq_core::funs()
            .chain(safe_std_funs)
            .chain(jaq_json::funs());

        let arena = Arena::default();
        let modules = Loader::new(defs)
            .load(&arena, File { code: expr, path: () })
            .map_err(|errs| NorthwardError::ConfigurationError {
                message: format!("invalid jq expression: {} syntax error(s)", errs.len()),
            })?;

        let filter = Compiler::default()
            .with_funs(funs)
            .compile(modules)
            .map_err(|errs| NorthwardError::ConfigurationError {
                message: format!("failed to compile jq expression: {} error(s)", errs.len()),
            })?;

        Ok(Self {
            filter,
            max_output_items: max_output_items.max(1),
        })
    }

    /// Evaluate the compiled filter and enforce single-value / bounded fan-out output.
    pub fn apply_single(&self, input: Val) -> NorthwardResult<serde_json::Value> {
        let ctx = Ctx::<data::JustLut<Val>>::new(&self.filter.lut, Vars::new([]));
        let mut out = self.filter.id.run((ctx, input)).map(unwrap_valr);

        let Some(first_res) = out.next() else {
            return Ok(serde_json::Value::Null);
        };
        let first = first_res.map_err(|err| {
            NorthwardError::SerializationError(format!("jq runtime evaluation error: {err}"))
        })?;

        // Guard against Cartesian fan-out generators such as `range(0; 1000000)`.
        if out.take(self.max_output_items).count() >= self.max_output_items {
            return Err(NorthwardError::SerializationError(format!(
                "jq expression fan-out exceeded max_output_items ({})",
                self.max_output_items
            )));
        }

        Ok(serde_json::Value::from(first))
    }
}

/// Pre-compiled projection strategy for a single output key path.
enum CompiledExpr {
    /// Zero-VM direct path lookup (e.g. `.device.name` or `.values.temp.value`).
    DirectPath(SmallVec<[Arc<str>; 4]>),
    /// Full compiled `jaq-core 3.1.2` safe-subset bytecode filter.
    JaqFilter(CompiledJaqFilter),
}

/// Immutable, thread-safe compiled mapping plan cached for the lifetime of an app revision.
pub struct CompiledMappedJsonPlan {
    rules: Vec<(SmallVec<[Arc<str>; 4]>, CompiledExpr)>,
    limits: MappedJsonLimits,
}

impl CompiledMappedJsonPlan {
    /// Compile and validate all declarative `out.path -> jq_expr` rules at configuration time.
    pub fn compile(
        config: &BTreeMap<String, String>,
        limits: MappedJsonLimits,
    ) -> NorthwardResult<Self> {
        if config.len() > limits.max_rules {
            return Err(NorthwardError::ConfigurationError {
                message: format!(
                    "mapped_json rule count {} exceeds limit {}",
                    config.len(),
                    limits.max_rules
                ),
            });
        }

        let mut rules = Vec::with_capacity(config.len());
        for (out_path, expr) in config {
            let target_segments = parse_output_path(out_path)?;
            let compiled = if let Some(direct) = try_parse_direct_path(expr) {
                CompiledExpr::DirectPath(direct)
            } else {
                CompiledExpr::JaqFilter(CompiledJaqFilter::compile(expr, limits.max_output_items)?)
            };
            rules.push((target_segments, compiled));
        }

        Ok(Self { rules, limits })
    }

    /// Evaluate all pre-compiled rules against the semantic event JSON root.
    ///
    /// For untrusted or deeply nested user expressions, callers may execute this method
    /// on a dedicated bounded blocking pool wrapped with `tokio::time::timeout(self.limits.eval_timeout, ...)`.
    pub fn evaluate(&self, root: &serde_json::Value) -> NorthwardResult<serde_json::Value> {
        let started = Instant::now();
        let has_vm_rules = self
            .rules
            .iter()
            .any(|(_, expr)| matches!(expr, CompiledExpr::JaqFilter(_)));
        let jaq_root = if has_vm_rules {
            Some(Val::from(root.clone()))
        } else {
            None
        };

        let mut out = serde_json::Map::with_capacity(self.rules.len());

        for (segments, expr) in &self.rules {
            if started.elapsed() > self.limits.eval_timeout {
                return Err(NorthwardError::SerializationError(format!(
                    "mapped_json evaluation exceeded timeout {:?}",
                    self.limits.eval_timeout
                )));
            }
            let projected = match expr {
                CompiledExpr::DirectPath(path) => lookup_direct_path(root, path),
                CompiledExpr::JaqFilter(compiled) => {
                    let input = jaq_root
                        .as_ref()
                        .cloned()
                        .unwrap_or_else(|| Val::from(root.clone()));
                    compiled.apply_single(input)?
                }
            };
            insert_nested_path(&mut out, segments, projected)?;
        }

        let result = serde_json::Value::Object(out);
        let serialized_len = serde_json::to_vec(&result)
            .map_err(|err| NorthwardError::SerializationError(err.to_string()))?
            .len();
        if serialized_len > self.limits.max_output_bytes {
            return Err(NorthwardError::SerializationError(format!(
                "mapped_json output ({serialized_len} bytes) exceeded max_output_bytes ({})",
                self.limits.max_output_bytes
            )));
        }
        Ok(result)
    }
}

/// Static token-level pre-check rejecting forbidden recursive/loop constructs (`def`, `while`,
/// `until`, `repeat`, `recurse`) outside string literals before compilation.
fn validate_safe_jq_subset(expr: &str) -> NorthwardResult<()> {
    let bytes = expr.as_bytes();
    let mut i = 0usize;
    let mut in_string = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &expr[start..i];
            if FORBIDDEN_JQ_IDENTIFIERS.contains(&ident) {
                return Err(NorthwardError::ConfigurationError {
                    message: format!(
                        "forbidden recursive/unbounded jq construct '{ident}' is disabled for CPU DoS protection"
                    ),
                });
            }
            continue;
        }
        i += 1;
    }
    Ok(())
}

fn parse_output_path(path: &str) -> NorthwardResult<SmallVec<[Arc<str>; 4]>> {
    let mut segs = SmallVec::new();
    for part in path.split('.') {
        if part.is_empty() {
            return Err(NorthwardError::ConfigurationError {
                message: format!("mapped_json output path '{path}' contains empty segment"),
            });
        }
        segs.push(Arc::from(part));
    }
    if segs.is_empty() {
        return Err(NorthwardError::ConfigurationError {
            message: "mapped_json output path must not be empty".to_owned(),
        });
    }
    Ok(segs)
}

fn try_parse_direct_path(expr: &str) -> Option<SmallVec<[Arc<str>; 4]>> {
    let trimmed = expr.trim();
    let rest = trimmed.strip_prefix('.')?;
    if rest.is_empty() {
        return None;
    }
    let mut segs = SmallVec::new();
    for part in rest.split('.') {
        if part.is_empty()
            || !part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return None;
        }
        segs.push(Arc::from(part));
    }
    Some(segs)
}

fn lookup_direct_path(root: &serde_json::Value, path: &[Arc<str>]) -> serde_json::Value {
    let mut cur = root;
    for seg in path {
        match cur.get(seg.as_ref()) {
            Some(next) => cur = next,
            None => return serde_json::Value::Null,
        }
    }
    cur.clone()
}

fn insert_nested_path(
    root: &mut serde_json::Map<String, serde_json::Value>,
    segments: &[Arc<str>],
    value: serde_json::Value,
) -> NorthwardResult<()> {
    let Some((last, parents)) = segments.split_last() else {
        return Ok(());
    };
    let mut cursor = root;
    for parent in parents {
        let entry = cursor
            .entry(parent.as_ref().to_owned())
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        cursor = entry
            .as_object_mut()
            .ok_or_else(|| NorthwardError::ConfigurationError {
                message: format!("mapped_json path conflict at segment '{parent}'"),
            })?;
    }
    cursor.insert(last.as_ref().to_owned(), value);
    Ok(())
}
```

#### JMESPath → `jaq`（jq）平滑迁移速查表（零兼容壳，随发布说明交付运维）

| 常见映射意图 | 旧 JMESPath 语法（废弃） | 新 `jaq-core 3.1.2`（jq）语法 | 是否命中 DirectPath Fast Path |
| :--- | :--- | :--- | :---: |
| 提取顶层/嵌套字段 | `device_name` / `values.temp.value` | `.device_name` / `.values.temp.value` | **是（0 VM 开销）** |
| 字段空值回退 | `values.temp.value \|\| \`0\`` | `.values.temp.value // 0` | 否（jq 编译字节码） |
| 条件分支重映射 | `values.status.value == \`1\` && 'ON' \|\| 'OFF'` | `if .values.status.value == 1 then "ON" else "OFF" end` | 否 |
| 过滤优质点位数组 | `rows[?quality == 'Good'].{k: key, v: value}` | `[.rows[] \| select(.quality == "Good") \| {k: .key, v: .value}]` | 否 |
| 单位缩放与四舍五入 | *(JMESPath 原生不支持四则运算！)* | `(.values.voltage.value * 0.1 \| round)` | 否（jq 显著增强） |
| 拼接动态字符串 | `join('-', [channel_name, device_name])` | `"\(.channel_name)-\(.device_name)"` | 否 |

3. **Kafka / Pulsar 公共 UI Schema 收敛与扩展点**：
   - 将 Kafka（1,393 LOC）与 Pulsar（1,516 LOC）中完全重复的路由/事件映射表单提取为 `ng-gateway-spi::northward_codec::EventRoutingConfig`（挂载 `#[derive(DriverMetadata)]`），单源复用直接削减 **~2,200 LOC** 重复代码；
   - Kafka 保留 `rdkafka` 作为默认 `backend-rdkafka`（支持 SASL/Kerberos/EOS），在同 Crate 内通过统一抽象 **`trait KafkaTransportBackend`**（配合 `config.rs` 零引用 `rdkafka::*`）预留 P2 纯 Rust `rskafka 0.6.0` 轻量后端接口（`backend-pure-rust`，详设见[文档 13](13-roadmap-mqtt5-sparkplug-and-store-forward.md)）。


---

## 第 3 章：数值死区（Absolute / Percent Deadband）与最小 / 最大上报间隔完整算法设计

### 3.1 范围护栏与集中式分层架构

> **锁定范围边界声明**：本章聚焦于全部 10 个南向驱动共性的**数值死区（Absolute / Percent Deadband）与最小 / 最大上报间隔抑制**。按照已锁定决策，**上行坏值策略（Bad-Value Substitution / Hold-Last-Good）与状态字位提取（Status-Word Bit Extraction）明确不纳入本轮重构范围**，保持采集数据面语义纯净与零隐性篡改。

现网 [`ng-gateway-core/src/southward/state/snapshot.rs#L63-L125`](../../../ng-gateway-core/src/southward/state/snapshot.rs#L63-L125) 仅支持 `ReportType::Always` 与按位精确相等的 `ReportType::Change`。工业现场模拟量（温度、压力、母线电压、电流）在稳态下几乎每次采样都伴随最低有效位（LSB）抖动，导致高频无意义北向扇出与 TSDB 写入膨胀。

**核心架构决策：在 `SoA + Per-Slot Seqlock` 通道单写者提交层集中实现（一次实现，100% 零成本赋能全部 10 个内置南向驱动）！**
- 内置 10 驱动无需编写任何一行死区逻辑，只需继续调用 `SlotBatchSink::push_sample(point_slot, sample)`；
- 外部 gRPC-UDS 插件可在 `PointBinding` 中收到同一套 `DeadbandConfig` 进行可选的前置预过滤（减少 UDS 流量），最终仍经由宿主同一 `SoA + Seqlock` 提交层做权威裁决，保证内外行为 100% 一致。

### 3.2 精确点位配置与写者私有状态数据模型

配置结构体定义于 L0 `crates/ng-gateway-types/src/point_policy.rs`（跨 `storage`/`core`/`web`/`plugin-sdk` 零重复直通），运行态锚点独立存放于文档 07 定义的通道单写者私有列 `WriterSlotState`（完全不污染 `AtomicHotSlot` 的 64B 共享热缓存行）：

```rust
//! Point-level numeric deadband and report-interval cadence configuration (`ng-gateway-types`).

use serde::{Deserialize, Serialize};

/// Numeric deadband filtering policy applied to finite numeric observations when `ReportType::Change`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DeadbandConfig {
    /// Disabled: any bitwise change is treated as a semantic change.
    #[default]
    None,
    /// Suppress numeric drift where `|new - anchor| <= threshold` (must be finite and > 0.0).
    Absolute {
        /// Engineering-unit deadband half-width.
        threshold: f64,
    },
    /// Suppress numeric drift within `percent`% of engineering range span (OPC UA PercentDeadband)
    /// or relative to `|anchor|` when `range_span` is omitted.
    Percent {
        /// Percentage in `(0.0, 100.0]`.
        percent: f64,
        /// Optional engineering span (`eu_high - eu_low`, must be finite and > 0.0 when present).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        range_span: Option<f64>,
    },
}

impl DeadbandConfig {
    /// Validate deadband parameters at configuration save time (zero silent NaN/Inf/negative values).
    pub fn validate(&self) -> Result<(), &'static str> {
        match *self {
            Self::None => Ok(()),
            Self::Absolute { threshold } => {
                if !threshold.is_finite() || threshold <= 0.0 {
                    return Err("absolute deadband threshold must be finite and > 0.0");
                }
                Ok(())
            }
            Self::Percent {
                percent,
                range_span,
            } => {
                if !percent.is_finite() || percent <= 0.0 || percent > 100.0 {
                    return Err("percent deadband must be finite and within (0.0, 100.0]");
                }
                if let Some(span) = range_span {
                    if !span.is_finite() || span <= 0.0 {
                        return Err("percent deadband range_span must be finite and > 0.0");
                    }
                }
                Ok(())
            }
        }
    }
}

/// Reporting cadence bounds preventing both telemetry storms and prolonged silence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportIntervalConfig {
    /// Minimum elapsed milliseconds between two northbound dirty publications (`0` = disabled).
    #[serde(default)]
    pub min_report_interval_ms: u32,
    /// Maximum elapsed milliseconds before forcing a heartbeat republish even inside deadband (`0` = disabled).
    #[serde(default)]
    pub max_report_interval_ms: u32,
}

impl ReportIntervalConfig {
    /// Ensure `min_report_interval_ms <= max_report_interval_ms` when both are non-zero.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.min_report_interval_ms > 0
            && self.max_report_interval_ms > 0
            && self.min_report_interval_ms > self.max_report_interval_ms
        {
            return Err("min_report_interval_ms must be <= max_report_interval_ms");
        }
        Ok(())
    }
}

/// Combined immutable reporting policy attached to each compiled `PointStaticMeta`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PointReportPolicy {
    /// Report mode (`Always` bypasses deadband but still honors `min_report_interval_ms`).
    pub always_report: bool,
    /// Value deadband rule.
    pub deadband: DeadbandConfig,
    /// Min/max reporting cadence bounds.
    pub interval: ReportIntervalConfig,
}
```

### 3.3 `SoA + Seqlock` 写入提交层完整决策流与 Rust 算法实现

#### 6 级严格优先级决策流程图

```mermaid
flowchart TD
    IN["通道单写者收到新采样\n(point_slot, HotPointSample, now_mono_ms)"] --> P1{"1. 首次观测?\n(!has_reported)"}
    P1 -- "是" --> EMIT_NOW["立即推进 semantic_rev\n更新锚点 + 写入 SoA 热列\n立即标记 DirtyQueue"]
    P1 -- "否" --> P2{"2. 质量位/有效性/新鲜度/\n测试位/UpdateKind/冷证据\n或数据类型跳变?"}
    P2 -- "是（故障/恢复绝不延迟!）" --> EMIT_NOW
    P2 -- "否" --> P3{"3. 非有限浮点跳变?\n(Finite <-> NaN/±Inf\n或 +Inf <-> -Inf)"}
    P3 -- "是" --> EMIT_NOW
    P3 -- "否" --> P4{"4. 最大上报间隔到期?\n(max_ms > 0 &&\nnow - last_ms >= max_ms)"}
    P4 -- "是（心跳强推保活）" --> EMIT_NOW
    P4 -- "否" --> P5{"5. always_report 或\n突破死区阈值?\n(|v - anchor| > delta)"}
    P5 -- "否（死区内抑制）" --> SUPPRESS["仅原地刷新 SoA obs_rev 与 recv_ts\n不推进 semantic_rev\n不标脏 DirtyQueue（零北向开销）"]
    P5 -- "是（显著变化）" --> P6{"6. 距上次上报 < min_ms?"}
    P6 -- "否" --> EMIT_NOW
    P6 -- "是（最小间隔节流）" --> DEFER["原地写入 SoA 最新值与 semantic_rev\n注册至通道 DeferredDirtyWheel\n(due = last_ms + min_ms)\n到期自动补标脏，绝不丢最新值!"]

    style EMIT_NOW fill:#dcfce7,stroke:#16a34a,stroke-width:2px
    style SUPPRESS fill:#f1f5f9,stroke:#64748b
    style DEFER fill:#fef3c7,stroke:#d97706
```

#### 完整生产 Rust 实现（含 `NaN`/`±Inf`/零跨度边界防护与 `DeferredDirtyWheel`，零 `unwrap`/`expect`）

```rust
//! Deadband & min/max report-interval gate executed inside the SoA single-writer commit path.
//!
//! Zero heap allocation on the steady-state hot path, zero `unwrap()`/`expect()`.

use ng_gateway_types::point_policy::{DeadbandConfig, PointReportPolicy};
use std::{
    cmp::Reverse,
    collections::BinaryHeap,
};

/// Classification of the numeric state of a scalar observation for deadband evaluation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NumericClass {
    /// Non-numeric type (Boolean, String, Binary, Timestamp, None) — uses exact equality.
    NonNumeric,
    /// Finite IEEE-754 value representable in `f64`.
    Finite(f64),
    /// Positive infinity (`+Inf`).
    PosInf,
    /// Negative infinity (`-Inf`).
    NegInf,
    /// IEEE-754 Not-a-Number (`NaN`); consecutive `NaN`s are deduplicated unless quality changes.
    Nan,
}

impl NumericClass {
    /// Classify an `f64` value unambiguously without relying on `f64::PartialEq` NaN quirks.
    #[inline]
    pub fn from_f64(v: f64) -> Self {
        if v.is_finite() {
            // Normalize -0.0 to +0.0 so sign-of-zero jitter never causes spurious triggers.
            Self::Finite(if v == 0.0 { 0.0 } else { v })
        } else if v.is_nan() {
            Self::Nan
        } else if v.is_sign_positive() {
            Self::PosInf
        } else {
            Self::NegInf
        }
    }
}

/// Decision returned by `evaluate_report_gate` telling the SoA writer how to commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateDecision {
    /// Write hot slot, advance `semantic_rev`, update anchor, and mark `DirtyQueue` immediately.
    PublishNow,
    /// Write hot slot with latest value & `semantic_rev`, defer `DirtyQueue` mark until `due_mono_ms`.
    PublishDeferred { due_mono_ms: u64 },
    /// Value suppressed inside deadband: update observation timestamps only, do NOT mark dirty.
    SuppressInsideDeadband,
}

/// Writer-exclusive per-slot deadband & cadence state (not shared across threads).
#[derive(Clone, Copy, Debug)]
pub struct WriterCadenceState {
    /// Whether this slot has ever emitted its mandatory initial observation.
    pub has_reported: bool,
    /// Last published numeric classification and anchor value.
    pub anchor_num: NumericClass,
    /// Monotonic millisecond timestamp when this slot was last marked dirty for northbound fanout.
    pub last_reported_mono_ms: u64,
    /// Last committed semantic tag+quality bitmask (excluding observation-only bits).
    pub last_semantic_flags: u64,
    /// Whether a deferred dirty timer is already armed in `DeferredDirtyWheel` for this slot.
    pub deferred_armed: bool,
}

impl Default for WriterCadenceState {
    fn default() -> Self {
        Self {
            has_reported: false,
            anchor_num: NumericClass::NonNumeric,
            last_reported_mono_ms: 0,
            last_semantic_flags: 0,
            deferred_armed: false,
        }
    }
}

/// Evaluate deadband and min/max report interval rules for one incoming point sample.
///
/// Guarantees:
/// 1. First observation ALWAYS passes (`PublishNow`).
/// 2. Any quality/validity/freshness/type/cold-evidence change ALWAYS bypasses deadband and min-interval.
/// 3. Non-finite transitions (`Finite <-> NaN/±Inf`, `+Inf <-> -Inf`) ALWAYS bypass deadband.
/// 4. Zero/negative/non-finite `range_span` or `anchor == 0.0` never divides by zero or produces `NaN`.
#[inline]
pub fn evaluate_report_gate(
    state: &WriterCadenceState,
    policy: &PointReportPolicy,
    new_semantic_flags: u64,
    cold_semantic_changed: bool,
    exact_value_changed: bool,
    new_num: NumericClass,
    now_mono_ms: u64,
) -> GateDecision {
    // Rule 1: Mandatory initial observation pass-through.
    if !state.has_reported {
        return GateDecision::PublishNow;
    }

    // Rule 2: Quality, freshness, test-bit, validity, or type transition ALWAYS bypasses throttling.
    if new_semantic_flags != state.last_semantic_flags || cold_semantic_changed {
        return GateDecision::PublishNow;
    }

    // Rule 3: Non-finite IEEE-754 transitions bypass deadband (consecutive identical NaN/Inf do not).
    let non_finite_transition = match (state.anchor_num, new_num) {
        (NumericClass::Finite(_), NumericClass::Nan | NumericClass::PosInf | NumericClass::NegInf)
        | (NumericClass::Nan | NumericClass::PosInf | NumericClass::NegInf, NumericClass::Finite(_))
        | (NumericClass::PosInf, NumericClass::NegInf | NumericClass::Nan)
        | (NumericClass::NegInf, NumericClass::PosInf | NumericClass::Nan)
        | (NumericClass::Nan, NumericClass::PosInf | NumericClass::NegInf) => true,
        _ => false,
    };
    if non_finite_transition {
        return GateDecision::PublishNow;
    }

    let elapsed_ms = now_mono_ms.saturating_sub(state.last_reported_mono_ms);

    // Rule 4: Max report interval heartbeat forces publication even when within deadband.
    let max_ms = u64::from(policy.interval.max_report_interval_ms);
    if max_ms > 0 && elapsed_ms >= max_ms {
        return GateDecision::PublishNow;
    }

    // Rule 5: Check whether the observation exceeds deadband (or `always_report` is enabled).
    let significant_change = if policy.always_report {
        true
    } else {
        exceeds_deadband(state.anchor_num, new_num, exact_value_changed, policy.deadband)
    };

    if !significant_change {
        return GateDecision::SuppressInsideDeadband;
    }

    // Rule 6: Min report interval throttling (updates hot slot, defers dirty notification).
    let min_ms = u64::from(policy.interval.min_report_interval_ms);
    if min_ms > 0 && elapsed_ms < min_ms {
        let due_mono_ms = state.last_reported_mono_ms.saturating_add(min_ms);
        return GateDecision::PublishDeferred { due_mono_ms };
    }

    GateDecision::PublishNow
}

/// Pure deadband math helper with defensive guards for zero-span and zero-anchor cases.
#[inline]
fn exceeds_deadband(
    anchor: NumericClass,
    candidate: NumericClass,
    exact_value_changed: bool,
    deadband: DeadbandConfig,
) -> bool {
    match (deadband, anchor, candidate) {
        (DeadbandConfig::None, _, _) => exact_value_changed,
        // Identical non-finite states (e.g. NaN -> NaN or +Inf -> +Inf) do not re-trigger.
        (_, NumericClass::Nan, NumericClass::Nan)
        | (_, NumericClass::PosInf, NumericClass::PosInf)
        | (_, NumericClass::NegInf, NumericClass::NegInf) => false,
        (DeadbandConfig::Absolute { threshold }, NumericClass::Finite(a), NumericClass::Finite(b)) => {
            if !threshold.is_finite() || threshold <= 0.0 {
                return exact_value_changed;
            }
            // Note: subtraction of two large opposite-sign finite f64s may saturate to +Inf,
            // and `(+Inf) > finite_threshold` evaluates to `true` (safe pass-through).
            (b - a).abs() > threshold
        }
        (
            DeadbandConfig::Percent {
                percent,
                range_span,
            },
            NumericClass::Finite(a),
            NumericClass::Finite(b),
        ) => {
            if !percent.is_finite() || percent <= 0.0 {
                return exact_value_changed;
            }
            let effective_span = match range_span {
                Some(span) if span.is_finite() && span > 0.0 => span,
                // Zero/invalid configured span falls back safely to relative magnitude of anchor.
                _ => a.abs(),
            };
            // When both range_span is absent and anchor == 0.0, any non-zero move breaks deadband.
            if effective_span == 0.0 {
                return b != a;
            }
            let delta_threshold = effective_span * (percent / 100.0);
            if !delta_threshold.is_finite() {
                return exact_value_changed;
            }
            (b - a).abs() > delta_threshold
        }
        // Non-numeric observations (Bool/String/Binary/Timestamp) fall back to exact equality.
        _ => exact_value_changed,
    }
}

/// Per-channel lightweight min-heap storing deferred dirty slot deadlines for `min_report_interval_ms`.
///
/// Ensures that fast bursts throttled by `min_report_interval_ms` ALWAYS emit their latest
/// settled value as soon as the cooldown expires.
#[derive(Default)]
pub struct DeferredDirtyWheel {
    heap: BinaryHeap<Reverse<(u64, u32)>>,
}

impl DeferredDirtyWheel {
    /// Schedule `point_slot` to be marked dirty at `due_mono_ms` if not already armed.
    #[inline]
    pub fn arm(&mut self, state: &mut WriterCadenceState, point_slot: u32, due_mono_ms: u64) {
        if !state.deferred_armed {
            state.deferred_armed = true;
            self.heap.push(Reverse((due_mono_ms, point_slot)));
        }
    }

    /// Return the earliest deadline in the wheel so the channel loop can sleep accurately.
    #[inline]
    pub fn next_deadline_mono_ms(&self) -> Option<u64> {
        self.heap.peek().map(|Reverse((due, _))| *due)
    }

    /// Drain all slots whose `min_report_interval_ms` cooldown has expired by `now_mono_ms`.
    pub fn drain_due<F>(&mut self, now_mono_ms: u64, states: &mut [WriterCadenceState], mut on_due: F)
    where
        F: FnMut(u32),
    {
        while let Some(&Reverse((due, slot))) = self.heap.peek() {
            if due > now_mono_ms {
                break;
            }
            self.heap.pop();
            if let Some(st) = states.get_mut(slot as usize) {
                if st.deferred_armed {
                    st.deferred_armed = false;
                    st.last_reported_mono_ms = now_mono_ms;
                    on_due(slot);
                }
            }
        }
    }
}
```

#### 关键边界用例真值核验矩阵

| 场景编号 | 点位策略 | 历史锚点状态 | 新输入样本 | 预期 `GateDecision` | 工程正确性证明 |
| :-: | :--- | :--- | :--- | :--- | :--- |
| **C1** | `Absolute(0.5)` | 未初始化 | `25.0 (Good)` | `PublishNow` | 首次上报必放行并立锚 `25.0` |
| **C2** | `Absolute(0.5)` | `25.0 (Good)` | `25.49 (Good)` | `SuppressInsideDeadband` | `|25.49 - 25.0| = 0.49 <= 0.5`，拦截噪声 |
| **C3** | `Absolute(0.5)` | `25.0 (Good)` | `25.10 (Invalid)` | `PublishNow` | 质量位 `Good -> Invalid` 强穿透死区与最小间隔 |
| **C4** | `Percent(1.0, span=None)` | `0.0 (Good)` | `0.001 (Good)` | `PublishNow` | 零锚点且无跨度时 `effective_span == 0.0`，走 `b != a` 防除零 |
| **C5** | `Percent(1.0, span=Some(100.0))` | `50.0 (Good)` | `50.8 (Good)`，已静默 `60s` (`max=60s`) | `PublishNow` | 最大心跳间隔到期强推并刷新 `last_reported_mono_ms` |
| **C6** | `Absolute(0.5)` | `25.0 (Good)` | `NaN (Good)` → `NaN (Good)` | 首次 `PublishNow`，第二次 `Suppress` | `Finite -> NaN` 立即报警；连续 `NaN` 不刷屏 |
| **C7** | `Absolute(0.5), min=1000ms` | `25.0` @ `t=0ms` | `30.0` @ `t=200ms`，`31.0` @ `t=500ms` | 均 `PublishDeferred(due=1000ms)` | `t=1000ms` 轮盘触发标脏，北向拿到最终值 `31.0` 绝不丢状态 |

---

## 第 4 章：IEC 61850 离线解耦与纯 Rust `AF_PACKET` GOOSE 完整工程设计

现网 IEC 61850 协议族体量高达 **105,566 LOC**，其中近 **16.8k LOC** 属于离线合标建模（`nsd/` 9,738 LOC + `engineering/` 7,068 LOC + `ng-engineering-iec61850` 3,077 LOC），更牵连 `ng-gateway-xsd`（764 KiB SCL XSD + 256 KiB NSD XSD）、网关启动期的 **18 次自派生子进程探针**（[validator.rs#L53-L115](../../../ng-gateway-core/src/engineering/validator.rs#L53-L115)）与 `libpcap0.8-dev` C 依赖。

本章完成三大彻底手术：**离线 CLI 剥离 → 纯 SCL GOOSE 投运 + 独立绑定表 → Linux 纯 Rust `AF_PACKET` 零 `libpcap` 抓包引擎**。

---

### 4.1 独立离线 CLI `ng-iec61850-lint` 完整架构设计

#### 主网关 vs `ng-iec61850-lint` 精准边界切割图

```mermaid
flowchart LR
    subgraph LINT["crates/ng-iec61850-lint (独立离线审厂 CLI，不进入主网关构建链)"]
        L_XSD["原 ng-gateway-xsd\n+ xsd-schema 0.4.1\n+ 764 KiB SCL XSD\n+ 256 KiB NSD XSD"]
        L_NSD["原 ng-proto-iec61850/src/nsd/* (9,738 LOC)\n+ 原 ng-engineering-iec61850 (3,077 LOC)\n(12.8k NSD 元模型编译器 + StandardOwners)"]
        L_CMD["CLI 子命令:\n• validate-xsd\n• audit-nsd\n• check-goose-compliance\n• replay-mms"]
        L_XSD --> L_CMD
        L_NSD --> L_CMD
    end

    subgraph GW["主网关运行时 (零 xsd-schema / 零启动 18 次 fork / 零 NSD 阻塞)"]
        G_PROTO["protocols/ng-proto-iec61850 (~20.5k LOC)\n• 在线 BER/TPKT/COTP/OSI/MMS/GOOSE\n• 纯 Rust scl/* (.icd/.scd/.cid 解析与语义校验)\n• 新增 Shape::from_declared()"]
        G_DRV["drivers/ng-driver-iec61850\n• 在线 MMS 轮询 / URCB / BRCB / SBOw\n• 纯 SCL GOOSE 投运 + 可选 MMS 校准\n• Linux 纯 Rust AF_PACKET GOOSE 引擎"]
        G_DB[("SQLite 独立表\niec61850_channel_binding\n(彻底废除 retained_driver_fields)")]
        G_PROTO --> G_DRV --> G_DB
    end

    LINT -. "离线审厂阶段独立运行\n输出 JSON/Markdown 合标报告" .- GW

    style LINT fill:#fff7ed,stroke:#ea580c,stroke-width:2px
    style GW fill:#ecfdf5,stroke:#059669,stroke-width:2px
```

#### `ng-iec61850-lint` CLI 子命令与审厂报告输出规范

`crates/ng-iec61850-lint` 编译为完全独立的单二进制工具，供设计院、电科院入网型式试验、IED 厂家模型自检及 CI 脚本离线调用：

| CLI 子命令 | 核心参数 | 底层引擎 | 输出内容与退出码 |
| :--- | :--- | :--- | :--- |
| `ng-iec61850-lint validate-xsd` | `--scl <file>` 或 `--nsd <file> --role data\|service\|applicability` `--edition 2003\|2007B\|2007B4\|2007C5` | `xsd-schema` + 内嵌 764 KiB SCL XSD / 256 KiB NSD XSD | 输出精确行/列号的 XSD 语法合规报告（JSON / Markdown）；`0`=通过、`2`=校验失败 |
| `ng-iec61850-lint audit-nsd` | `--scl <file> --nsd-dir <dir> [--mms-capture <json>] [--contract <json>] --ruleset tr9010\|iec71-2020 --format json\|md` | 12.8k NSD 编译器（`NamespaceSet`、`Presence`、`CDC`、`Structure`、`GrRef`、`PICS`、`StandardOwners`） | 生成完整 61850-7-1/7-2/7-3/7-4 四级命名空间（`ldNs/lnNs/dataNs/cdcNs`）与存在性条件审计证据链 |
| `ng-iec61850-lint check-goose-compliance` | `--scl <file> --ied <name> --control <gcb> --nsd-dir <dir> [--mms-capture <json>]` | NSD `qualify_logical_device` + `member_relationship` | 输出 GOOSE 数据集成员在 SCL 声明、MMS 实测与官方 NSD 之间的三方逐槽位差异审厂报告 |
| `ng-iec61850-lint replay-mms` | `--capture <file> --scl <file>` | 原 `mms_replay.rs`（1,313 LOC） | 离线回放实机 MMS 目录与读值抓包，验证模型一致性与控制模型枚举 |

> **主网关直接卸下的历史包袱**：
> - `ng-gateway-bin/src/main.rs` 彻底删除 `--xsd-worker` 自派生分支；
> - `ng-gateway-core/src/engineering/validator.rs` 及启动期 **18 次（4 组 SCL + 5 组 NSD × 正反例）子进程 `fork/exec` 探针** 100% 删除，主网关启动彻底零子进程、零 `xsd-schema` 依赖；
> - 主网关 100% 保留纯 Rust `ng_proto_iec61850::scl::{Document::parse, compile}`（2,894 LOC）：支持现场工程师直接上传 `.icd/.scd/.cid` 完成**模型浏览、语义结构校验、MMS/GOOSE 自动建点、在线 MMS 发现对比及全部在线 MMS/URCB/BRCB/GOOSE/SBO 通信**！

---

### 4.2 主网关纯 SCL GOOSE 投运与独立 `iec61850_channel_binding` 表设计

#### 1. `Shape::from_declared()` 按 IEC 61850-8-1 表 12 / 表 15 编译类型树

现网 [`goose/preparation.rs#L118-L214`](../../../ng-gateway-southward/iec61850/src/goose/preparation.rs#L118-L214) 强制要求官方付费 `.nsd` + 6-Part 合同 + 实机 MMS 抓包，而 [`member_types.rs#L104`](../../../ng-gateway-protocols/iec61850/src/engineering/member_types.rs#L104) 刻意拒绝 `ValueType::Declared(_)`。

重构后在 `protocols/ng-proto-iec61850/src/engineering/member_types.rs` 补齐 **`Shape::from_declared()`**，直接将 `.icd/.scd/.cid` 的 `<DataTypeTemplates>` 树 + `<DataSet><FCDA>` 声明编译为运行时 GOOSE 帧 BER 校验类型树 `Arc<[Shape]>`：

```rust
//! Pure-SCL GOOSE wire `Shape` compiler following IEC 61850-8-1 Table 12 & Table 15.
//!
//! Compiles `<DataTypeTemplates>` + FCDA declarations directly into runtime BER validation
//! shapes with zero NSD or live MMS capture prerequisites.

use crate::{
    mms::model::Shape,
    scl::model::{BasicType, DataNode, FunctionalConstraint, NodeKind},
};
use std::sync::Arc;

/// Hard recursion and node count limits guarding against malformed/cyclic SCL templates.
#[derive(Clone, Copy, Debug)]
pub struct ShapeCompileLimits {
    pub max_depth: usize,
    pub max_nodes: usize,
}

impl Default for ShapeCompileLimits {
    fn default() -> Self {
        Self {
            max_depth: 16,
            max_nodes: 4_096,
        }
    }
}

/// Errors produced when compiling an SCL `DataNode` into an IEC 61850-8-1 GOOSE wire `Shape`.
#[derive(Clone, Debug, thiserror::Error)]
pub enum DeclaredShapeError {
    #[error("SCL type tree exceeded maximum nesting depth ({0})")]
    DepthExceeded(usize),
    #[error("SCL type tree exceeded maximum compiled node count ({0})")]
    NodeLimitExceeded(usize),
    #[error("SCL composite node '{0}' contains no members matching FC '{1:?}'")]
    EmptyComposite(String, FunctionalConstraint),
    #[error("unsupported SCL basic type '{0:?}' for GOOSE wire mapping")]
    UnsupportedBasicType(BasicType),
}

/// Compile one FCDA target `DataNode` under `fc` into an IEC 61850-8-1 MMS/GOOSE wire `Shape`.
pub fn compile_declared_shape(
    node: &DataNode,
    fc: FunctionalConstraint,
    limits: ShapeCompileLimits,
) -> Result<Shape, DeclaredShapeError> {
    let mut budget = limits.max_nodes;
    compile_node(node, fc, 0, limits.max_depth, &mut budget)
}

fn compile_node(
    node: &DataNode,
    fc: FunctionalConstraint,
    depth: usize,
    max_depth: usize,
    remaining_nodes: &mut usize,
) -> Result<Shape, DeclaredShapeError> {
    if depth > max_depth {
        return Err(DeclaredShapeError::DepthExceeded(max_depth));
    }
    *remaining_nodes = remaining_nodes
        .checked_sub(1)
        .ok_or(DeclaredShapeError::NodeLimitExceeded(0))?;

    let base_shape = match &node.kind {
        NodeKind::Basic(basic) => map_basic_type(*basic)?,
        NodeKind::Enumeration { .. } => {
            // IEC 61850-8-1 Table 12: Enumerations map to MMS Integer (signed 8/16/32-bit;
            // using 32-bit width accepts minimal BER-encoded signed integers per 8-1 §8.1.3).
            Shape::Integer { bits: 32 }
        }
        NodeKind::DataObject { children } | NodeKind::Structure { children } => {
            let mut fields = Vec::new();
            for child in children {
                if !child.matches_constraint(fc) {
                    continue;
                }
                let child_shape =
                    compile_node(child, fc, depth + 1, max_depth, remaining_nodes)?;
                fields.push((Some(Arc::clone(&child.name)), child_shape));
            }
            if fields.is_empty() {
                return Err(DeclaredShapeError::EmptyComposite(
                    node.name.to_string(),
                    fc,
                ));
            }
            Shape::Structure(fields)
        }
    };

    // Wrap outer array dimensions if the SCL declaration specifies `count > 0`.
    let wrapped = match node.array_count {
        Some(count) if count > 0 => Shape::Array {
            count,
            element: Box::new(base_shape),
        },
        _ => base_shape,
    };
    Ok(wrapped)
}

/// Exact IEC 61850-8-1 Table 12 / Table 15 mapping from ACSI `BasicType` to MMS/GOOSE wire `Shape`.
fn map_basic_type(basic: BasicType) -> Result<Shape, DeclaredShapeError> {
    let shape = match basic {
        BasicType::Boolean => Shape::Boolean,
        BasicType::Int8 => Shape::Integer { bits: 8 },
        BasicType::Int16 => Shape::Integer { bits: 16 },
        BasicType::Int24 => Shape::Integer { bits: 24 },
        BasicType::Int32 => Shape::Integer { bits: 32 },
        BasicType::Int64 => Shape::Integer { bits: 64 },
        BasicType::Int128 => Shape::Integer { bits: 128 },
        BasicType::Int8U => Shape::Unsigned { bits: 8 },
        BasicType::Int16U => Shape::Unsigned { bits: 16 },
        BasicType::Int24U => Shape::Unsigned { bits: 24 },
        BasicType::Int32U => Shape::Unsigned { bits: 32 },
        BasicType::Float32 => Shape::FloatingPoint {
            format_width: 32,
            exponent_width: 8,
        },
        BasicType::Float64 => Shape::FloatingPoint {
            format_width: 64,
            exponent_width: 11,
        },
        BasicType::Dbpos | BasicType::Tcmd | BasicType::Check => Shape::BitString { max_bits: 2 },
        BasicType::TrgOps => Shape::BitString { max_bits: 6 },
        BasicType::OptFlds => Shape::BitString { max_bits: 10 },
        BasicType::SvOptFlds => Shape::BitString { max_bits: 8 },
        BasicType::Quality => Shape::BitString { max_bits: 13 },
        BasicType::Timestamp => Shape::UtcTime,
        BasicType::EntryTime => Shape::BinaryTime {
            time_of_day_with_date: true,
        },
        BasicType::VisString32 => Shape::VisibleString { max_len: 32 },
        BasicType::VisString64 => Shape::VisibleString { max_len: 64 },
        BasicType::VisString65 => Shape::VisibleString { max_len: 65 },
        BasicType::VisString129 | BasicType::ObjRef => Shape::VisibleString { max_len: 129 },
        BasicType::VisString255 => Shape::VisibleString { max_len: 255 },
        BasicType::Currency => Shape::VisibleString { max_len: 3 },
        BasicType::Unicode255 => Shape::MmsString { max_len: 255 },
        BasicType::Octet6 => Shape::OctetString { max_len: 6 },
        BasicType::Octet16 => Shape::OctetString { max_len: 16 },
        BasicType::Octet64 => Shape::OctetString { max_len: 64 },
        other => return Err(DeclaredShapeError::UnsupportedBasicType(other)),
    };
    Ok(shape)
}
```

#### 2. `publisher_mac` 可选白名单与 MMS 校准可选高级模式

- **`publisher_mac: Option<[u8; 6]>`**：SCL `<Communication><GSE>` 仅定义组播目的 MAC（`01:0C:CD:01:xx:xx`），并不含发布方单播源 MAC。新设计将 `publisher_mac` 改为可选字段：
  - `None`（默认，95% 现场开箱即用）：按 `(dst_mac, app_id, vlan_policy, gocbRef, datSet, goID, confRev)` 唯一路由与验证；
  - `Some(mac)`（高安全站点按需开启）：叠加源 MAC 白名单强校验，拦截同 VLAN 内的伪造源。
- **`mms_calibration: Option<ObservedShapeOverride>`（高级可选模式）**：针对极少数老旧 IED 存在“线缆实际字段顺序与 SCL `<DataTypeTemplates>` 略偏”的场景，工程师可在向导中勾选在线拉取一次 MMS `GetVariableAccessAttributes` 实测覆盖 `Shape` 并高亮差异，**全程仍零 NSD 依赖**。

#### 3. 大型绑定表迁出 `channel.driver_config` → 独立 `iec61850_channel_binding` 表（彻底废除 `retained_driver_fields`）

现网因将高达数 MiB 的 IEC 61850 Report（URCB/BRCB）与 GOOSE 成员映射硬塞进 `channel.driver_config` JSON 列，被迫在 `ng-gateway-core` 和 `ng-gateway-web` 中设计了极脆弱的 `retained_driver_fields` 隐藏字段保原机制。

严格对齐[文档 05（第 1.2.6 节）](05-seaorm2-and-sqlite-storage-design.md#L510-L528)，所有大型报告/GOOSE 绑定统一迁入独立子表 `iec61850_channel_binding`（`ON DELETE CASCADE` 关联 `channel(id)`）：
- `channel.driver_config` 彻底回归纯净轻量的连接参数（IP/Port/TLS/网卡名/超时，体积 `< 1 KiB`），**全仓 100% 删除 `retained_driver_fields` 概念与所有特殊裁剪分支**；
- `iec61850_channel_binding` 按 `(channel_id, binding_kind IN ('report_source', 'goose_source'), binding_key)` 建唯一索引，单行 `binding_json` 支持 `<= 4 MiB` 的完整编译后绑定声明（包含 GOOSE `Declaration` 与成员路径映射、或 MMS `RcbBinding` 与 DataSet 成员列表），支持独立增删改、按需延迟加载且随通道级联清理。

---

### 4.3 Linux GOOSE 纯 Rust `AF_PACKET` 零 `libpcap` 抓包引擎完整工程设计

现网 [iec61850/src/goose/capture.rs](../../../ng-gateway-southward/iec61850/src/goose/capture.rs#L1-L120) 通过 `pcap` crate 强绑系统 C 库 `libpcap0.8-dev`，迫使所有 Linux 交叉编译容器、ARM64 固件镜像与 CI 携带 C 头文件及动态库。

新架构在 Linux 平台（全部工业生产环境）切换为**100% 纯 Rust `AF_PACKET` 原生二层抓包引擎**（仅依赖 `libc` + `tokio::io::unix::AsyncFd`），彻底消除 `libpcap0.8-dev` C 依赖！（macOS 本地开发机可选通过 `#[cfg(all(target_os = "macos", feature = "goose-pcap-dev"))]` 保留开发调试支持，生产 Linux 二进制零 `libpcap` 链接。）

#### Linux 生产环境 5 大关键内核细节处理（避免现场踩坑！）

1. **`protocol = 0` 建套接字，先装 BPF 与组播，最后 `bind(ETH_P_ALL)`（消灭启动瞬时杂包竞态！）**：
   - **真实内核大坑**：若直接调用 `socket(AF_PACKET, SOCK_RAW, htons(ETH_P_ALL))`，Linux 内核会在 `socket()` 返回瞬间即把 `packet_rcv` 挂上全机所有网卡，在装完 BPF 过滤前的窗口期内会有海量 TCP/SSH/广播杂包灌入接收队列！
   - **内核标准解法（`libpcap` 惯例）**：必须先以 **`protocol = 0`** 创建 `socket(AF_PACKET, SOCK_RAW | SOCK_NONBLOCK | SOCK_CLOEXEC, 0)`（内核不挂接 `dev_add_pack`）→ 依次设置 `PACKET_IGNORE_OUTGOING`、安装经典 BPF（`SO_ATTACH_FILTER`）、开启 `PACKET_AUXDATA`、配置 `SO_RCVBUF` → 最后 `bind(ifindex, htons(ETH_P_ALL))` 并加入组播 MAC，确保首包起 100% 经过 BPF 过滤！
2. **完整经典 BPF：防本机自回环 + 硬件 VLAN 卸载校验 + 802.1Q / 802.1ad 双支持**：
   - **防自回环**：`sll_protocol = htons(ETH_P_ALL)` 默认会捕获本机发出的 `PACKET_OUTGOING` 帧！必须同时启用 `setsockopt(SOL_PACKET, PACKET_IGNORE_OUTGOING, 1)`（Linux >= 4.20 best-effort）并在 BPF 开头用 **`SKF_AD_OFF + SKF_AD_PKTTYPE (-0x1000 + 4)`** 硬丢弃 `PACKET_OUTGOING (4)`，杜绝本机发包自回环；
   - **硬件 VLAN 卸载 + `require_vlan` 严格约束 + 802.1ad**：现代网卡开启 `rx-vlan-offload`（`NETIF_F_HW_VLAN_CTAG_RX`）剥离 802.1Q 后，`ether[12:2]` 变为 `0x88B8`。BPF 必须按 `require_vlan` 精确分支：① 当 `require_vlan = false` 时放行直连/硬件剥离后的 `0x88B8`；② 当 `require_vlan = true` 时遇 `ether[12:2] == 0x88B8` 强制校验 **`SKF_AD_OFF + SKF_AD_VLAN_TAG_PRESENT (-0x1000 + 48) != 0`**（拒收无 VLAN 伪造帧）；③ 对未剥离的内联 VLAN 帧同时支持 **802.1Q (`0x8100`)** 与 **802.1ad (`0x88A8`)** 外层 TPID 且内层 `ether[16:2] == 0x88B8`！
3. **`PACKET_AUXDATA` 同步校验 `TP_STATUS_VLAN_TPID_VALID` 与 `tp_vlan_tpid`，并在送入 `WireTapSlot` 前还原 4 字节 VLAN 头**：
   - `extract_aux_vlan` 必须同时校验 `TP_STATUS_VLAN_VALID (1 << 4)` 与 `TP_STATUS_VLAN_TPID_VALID (1 << 6)`：当 `TP_STATUS_VLAN_TPID_VALID` 置位时读取真实 `aux.tp_vlan_tpid`（精准区分 `0x8100` 802.1Q 与 `0x88A8` 802.1ad，未置位则回退 `0x8100`）；
   - **Wire Tap 帧保真（绝不丢变电站 `VID`/`PCP`）**：网卡硬件剥离 802.1Q 后，`rx_buf` 原始载荷已丢失 4 字节标签！`read_batch` 在将帧推入 `WireTapSlot` 前，若存在 `aux_vlan`，必须在偏移 12 处使用预分配复用缓冲 `tap_vlan_buf` 无损重插 4 字节 `[tpid_be, tci_be]`，确保导出的 Wireshark `.pcapng` 原生完整展示变电站 VLAN ID 与 802.1p 优先级！
4. **对齐 `AlignedCmsgBuf` 零 UB 与 glibc/musl 交叉编译兼容**：
   - `cmsg_buf` 严禁使用 `Vec<u8>`（1 字节对齐强转 `*mut libc::cmsghdr` 属严格 UB！），改为 `#[repr(C)]` 按 `libc::cmsghdr` 对齐的定长结构体缓冲；
   - 通过 `try_into()` 适配 Linux glibc（`msg_controllen: usize`）与 Linux musl（`msg_controllen: socklen_t` / `u32`）类型差异。
5. **零混杂模式精准组播加入（`PACKET_ADD_MEMBERSHIP`）+ `AsyncFd` 边缘触发 + 最小 `CAP_NET_RAW`**：
   - 严禁开启 `IFF_PROMISC` 混杂模式，仅按 `iec61850_channel_binding` 声明的 GOOSE 组播 MAC（`01:0C:CD:01:xx:xx`）加入 `PACKET_MR_MULTICAST`；`AsyncFd` 零轮询批量读取（空闲 0% CPU，保护跳闸延迟 `< 50 µs`）；systemd 仅在启用 GOOSE 时授予 `AmbientCapabilities=CAP_NET_RAW`（仍保持 `User=ng-gateway` 非 root）。

#### Linux 纯 Rust `AF_PACKET` GOOSE 抓包引擎完整生产级代码骨架（零 `unwrap`/`expect`）

```rust
//! Pure-Rust Linux `AF_PACKET` Layer-2 GOOSE capture engine (`drivers/ng-driver-iec61850`).
//!
//! Eliminates `libpcap0.8-dev` C dependency completely:
//! - Opens `AF_PACKET` with `protocol = 0` -> attaches BPF -> binds `ETH_P_ALL` (zero startup leak)
//! - Classic kernel BPF filters `SKF_AD_PKTTYPE != PACKET_OUTGOING` (anti-loopback),
//!   `SKF_AD_VLAN_TAG_PRESENT` (strict `require_vlan` enforcement on NIC-offloaded frames),
//!   and inline 802.1Q (`0x8100`) / 802.1ad (`0x88A8`) + untagged `0x88B8`
//! - Recovers hardware-stripped VLAN `(tpid, tci)` via `PACKET_AUXDATA` checking both
//!   `TP_STATUS_VLAN_VALID` and `TP_STATUS_VLAN_TPID_VALID`, and re-inserts the 4-byte VLAN header
//!   before emitting frames into `WireTapSlot` so Wireshark preserves substation `VID`/`PCP`
//! - Uses `#[repr(C)]` aligned `AlignedCmsgBuf` and portable `msg_controllen` (glibc & musl safe)

#![cfg(target_os = "linux")]

use ng_gateway_spi::wire_tap::{ProtocolKind, TapDirection, TapEmitMeta, TransportKind, WireTapSlot};
use ng_gateway_types::error::{DriverError, DriverResult};
use std::{
    ffi::CString,
    io::{Error as IoError, ErrorKind as StdErrorKind},
    mem::{self, MaybeUninit},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    sync::Arc,
};
use tokio::io::unix::AsyncFd;

/// IEC 61850 GOOSE EtherType (network byte order 0x88B8).
const ETH_P_GOOSE: u16 = 0x88B8;
/// IEEE 802.1Q VLAN TPID.
const ETH_P_8021Q: u16 = 0x8100;
/// IEEE 802.1ad QinQ S-Tag TPID.
const ETH_P_8021AD: u16 = 0x88A8;
/// Linux `TP_STATUS_VLAN_VALID` bit inside `tpacket_auxdata::tp_status`.
const TP_STATUS_VLAN_VALID: u32 = 1 << 4;
/// Linux `TP_STATUS_VLAN_TPID_VALID` bit inside `tpacket_auxdata::tp_status`.
const TP_STATUS_VLAN_TPID_VALID: u32 = 1 << 6;
/// Linux `PACKET_IGNORE_OUTGOING` socket option (`SOL_PACKET`, Linux >= 4.20).
const PACKET_IGNORE_OUTGOING: libc::c_int = 23;
/// Linux classic BPF ancillary data base offset (`SKF_AD_OFF = -0x1000`).
const SKF_AD_OFF: u32 = (-0x1000_i32) as u32;
/// Ancillary offset for `skb->pkt_type`.
const SKF_AD_PKTTYPE: u32 = 4;
/// Ancillary offset for hardware-stripped VLAN tag presence (`skb_vlan_tag_present`).
const SKF_AD_VLAN_TAG_PRESENT: u32 = 48;
/// Linux `PACKET_OUTGOING` packet type value (frames originated by local host).
const PACKET_OUTGOING: u32 = 4;

/// Properly aligned control-message buffer preventing unaligned `*mut libc::cmsghdr` UB.
#[repr(C)]
struct AlignedCmsgBuf {
    _align: [libc::cmsghdr; 0],
    bytes: [u8; 256],
}

impl AlignedCmsgBuf {
    const fn new() -> Self {
        Self {
            _align: [],
            bytes: [0u8; 256],
        }
    }
}

/// Hardware-offloaded VLAN tag recovered from `SCM_PACKET_AUXDATA`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuxVlanTag {
    /// Tag Protocol Identifier (`0x8100` for 802.1Q or `0x88A8` for 802.1ad).
    pub tpid: u16,
    /// 16-bit Tag Control Information (3-bit PCP + 1-bit DEI + 12-bit VID).
    pub tci: u16,
}

/// Decoded Layer-2 frame view passed to `ng_proto_iec61850::goose::binding::Binding::match_frame`.
#[derive(Debug)]
pub struct CapturedGooseFrame<'a> {
    /// Raw Ethernet frame bytes starting at destination MAC.
    pub payload: &'a [u8],
    /// Hardware-offloaded VLAN `(tpid, tci)` recovered from `PACKET_AUXDATA` when NIC stripped the tag.
    pub aux_vlan: Option<AuxVlanTag>,
    /// True if frame exceeded `max_frame_bytes` and was truncated by kernel.
    pub truncated: bool,
}

/// Pure-Rust Linux `AF_PACKET` GOOSE capture handle backed by Tokio `AsyncFd`.
pub struct AfPacketGooseCapture {
    interface: String,
    async_fd: AsyncFd<OwnedFd>,
    rx_buf: Vec<u8>,
    /// Reusable scratch buffer for re-inserting 4-byte 802.1Q/802.1ad header before Wire Tap emit.
    tap_vlan_buf: Vec<u8>,
    cmsg_buf: AlignedCmsgBuf,
    max_batch_frames: usize,
    wire_tap: Arc<WireTapSlot>,
    tap_transport: TransportKind,
    tap_peer: Arc<str>,
}

impl AfPacketGooseCapture {
    /// Open an `AF_PACKET` raw socket with `protocol = 0`, attach GOOSE BPF and `PACKET_AUXDATA`,
    /// then `bind(ifindex, htons(ETH_P_ALL))` and join only configured GOOSE multicast MACs.
    pub fn open(
        interface: &str,
        multicast_macs: &[[u8; 6]],
        require_vlan: bool,
        kernel_rcvbuf_bytes: usize,
        max_frame_bytes: usize,
        max_batch_frames: usize,
        wire_tap: Arc<WireTapSlot>,
    ) -> DriverResult<Self> {
        let ifindex = resolve_interface_index(interface)?;

        // 1. Open with `protocol = 0` so kernel does NOT attach `packet_rcv` before BPF + bind!
        // SAFETY: Standard Linux socket syscall with validated constants.
        let raw_fd = unsafe {
            libc::socket(
                libc::AF_PACKET,
                libc::SOCK_RAW | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                0,
            )
        };
        if raw_fd < 0 {
            let err = IoError::last_os_error();
            return Err(DriverError::TransportError(format!(
                "AF_PACKET socket creation failed (ensure CAP_NET_RAW is granted): {err}"
            )));
        }
        // SAFETY: `raw_fd` is a newly created valid file descriptor owned exclusively here.
        let owned_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        // 2. Ignore outbound frames at kernel level (best-effort on Linux >= 4.20; BPF also enforces).
        let _ = set_sockopt_int(&owned_fd, libc::SOL_PACKET, PACKET_IGNORE_OUTGOING, 1);

        // 3. Attach classic BPF filter BEFORE bind() to drop non-GOOSE & outbound traffic at line rate.
        attach_goose_bpf_filter(&owned_fd, require_vlan)?;

        // 4. Enable PACKET_AUXDATA to recover hardware-stripped 802.1Q/802.1ad VLAN tags.
        set_sockopt_int(&owned_fd, libc::SOL_PACKET, libc::PACKET_AUXDATA, 1)
            .map_err(|err| DriverError::TransportError(format!("enable PACKET_AUXDATA failed: {err}")))?;

        // 5. Request bounded kernel receive buffer (non-fatal if capped by net.core.rmem_max).
        let rcvbuf = i32::try_from(kernel_rcvbuf_bytes.min(16 * 1024 * 1024)).unwrap_or(2 * 1024 * 1024);
        let _ = set_sockopt_int(&owned_fd, libc::SOL_SOCKET, libc::SO_RCVBUF, rcvbuf);

        // 6. Subscribe to exact GOOSE multicast MAC addresses BEFORE activating receive via bind().
        for mac in multicast_macs {
            add_multicast_membership(&owned_fd, ifindex, *mac)?;
        }

        // 7. Activate reception exclusively on target Ethernet interface with `htons(ETH_P_ALL)`.
        let mut sll: libc::sockaddr_ll = unsafe { mem::zeroed() };
        sll.sll_family = libc::AF_PACKET as u16;
        sll.sll_protocol = (libc::ETH_P_ALL as u16).to_be();
        sll.sll_ifindex = ifindex;
        // SAFETY: `sll` is fully initialized with exact `sockaddr_ll` length.
        let bind_rc = unsafe {
            libc::bind(
                owned_fd.as_raw_fd(),
                (&sll as *const libc::sockaddr_ll).cast::<libc::sockaddr>(),
                mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t,
            )
        };
        if bind_rc < 0 {
            return Err(DriverError::TransportError(format!(
                "bind AF_PACKET to interface '{interface}' (index {ifindex}) failed: {}",
                IoError::last_os_error()
            )));
        }

        let async_fd = AsyncFd::new(owned_fd).map_err(|err| {
            DriverError::TransportError(format!("register AF_PACKET with Tokio epoll failed: {err}"))
        })?;
        let capped_frame = max_frame_bytes.clamp(128, 65_536);

        Ok(Self {
            interface: interface.to_owned(),
            async_fd,
            rx_buf: vec![0u8; capped_frame],
            tap_vlan_buf: Vec::with_capacity(capped_frame + 4),
            cmsg_buf: AlignedCmsgBuf::new(),
            max_batch_frames: max_batch_frames.clamp(1, 256),
            wire_tap,
            tap_transport: TransportKind::EthernetL2 {
                interface: interface.to_owned(),
            },
            tap_peer: Arc::from(interface),
        })
    }

    /// Event-driven zero-polling batch receive loop invoking `on_frame` for each captured GOOSE frame.
    pub async fn read_batch<F>(&mut self, mut on_frame: F) -> DriverResult<usize>
    where
        F: FnMut(CapturedGooseFrame<'_>),
    {
        loop {
            let mut guard = self.async_fd.readable().await.map_err(|err| {
                DriverError::TransportError(format!("AF_PACKET readable wait failed: {err}"))
            })?;

            let mut received = 0usize;
            while received < self.max_batch_frames {
                match self.try_recv_one() {
                    Ok(Some(recv_len_and_meta)) => {
                        let (captured_len, aux_vlan, truncated) = recv_len_and_meta;
                        if self.wire_tap.is_enabled() {
                            let meta = TapEmitMeta {
                                connection_id: 0,
                                device_id: None,
                                protocol: &ProtocolKind::Iec61850Goose,
                                transport: &self.tap_transport,
                                peer_addr: &self.tap_peer,
                                summary: None,
                            };
                            // Re-insert hardware-stripped 4-byte 802.1Q/802.1ad VLAN tag at offset 12
                            // so Wireshark PcapNG preserves substation VID & PCP verbatim!
                            let wire_slice = reconstruct_vlan_for_tap(
                                &self.rx_buf[..captured_len],
                                aux_vlan,
                                &mut self.tap_vlan_buf,
                            );
                            self.wire_tap.tap(TapDirection::Rx, &meta, wire_slice);
                        }
                        on_frame(CapturedGooseFrame {
                            payload: &self.rx_buf[..captured_len],
                            aux_vlan,
                            truncated,
                        });
                        received += 1;
                    }
                    Ok(None) => {
                        guard.clear_ready();
                        break;
                    }
                    Err(err) => return Err(err),
                }
            }

            if received > 0 {
                return Ok(received);
            }
        }
    }

    fn try_recv_one(&mut self) -> DriverResult<Option<(usize, Option<AuxVlanTag>, bool)>> {
        let mut iov = libc::iovec {
            iov_base: self.rx_buf.as_mut_ptr().cast::<libc::c_void>(),
            iov_len: self.rx_buf.len(),
        };
        let mut msg: libc::msghdr = unsafe { mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = self.cmsg_buf.bytes.as_mut_ptr().cast::<libc::c_void>();
        // Portable across glibc (`usize`) and musl (`socklen_t` / `u32`).
        msg.msg_controllen = self
            .cmsg_buf
            .bytes
            .len()
            .try_into()
            .map_err(|_| DriverError::TransportError("cmsg buffer length overflow".to_owned()))?;

        // SAFETY: `rx_buf` and aligned `cmsg_buf` are exclusively borrowed and validly sized.
        let n = unsafe {
            libc::recvmsg(
                self.async_fd.as_raw_fd(),
                &mut msg,
                libc::MSG_DONTWAIT | libc::MSG_TRUNC,
            )
        };
        if n < 0 {
            let err = IoError::last_os_error();
            if err.kind() == StdErrorKind::WouldBlock || err.kind() == StdErrorKind::Interrupted {
                return Ok(None);
            }
            return Err(DriverError::TransportError(format!(
                "AF_PACKET recvmsg on '{}' failed: {err}",
                self.interface
            )));
        }

        let wire_len = n as usize;
        let truncated = wire_len > self.rx_buf.len() || (msg.msg_flags & libc::MSG_TRUNC) != 0;
        let captured_len = wire_len.min(self.rx_buf.len());
        let aux_vlan = extract_aux_vlan(&msg);

        Ok(Some((captured_len, aux_vlan, truncated)))
    }
}

/// Re-insert the 4-byte 802.1Q/802.1ad VLAN tag at Ethernet offset 12 when NIC hardware
/// stripped it (`rx-vlan-offload`), ensuring Wire Tap captures match real substation wire frames.
fn reconstruct_vlan_for_tap<'a>(
    raw_frame: &'a [u8],
    aux_vlan: Option<AuxVlanTag>,
    scratch: &'a mut Vec<u8>,
) -> &'a [u8] {
    let Some(vlan) = aux_vlan else {
        return raw_frame;
    };
    if raw_frame.len() < 14 {
        return raw_frame;
    }
    scratch.clear();
    scratch.extend_from_slice(&raw_frame[..12]);
    scratch.extend_from_slice(&vlan.tpid.to_be_bytes());
    scratch.extend_from_slice(&vlan.tci.to_be_bytes());
    scratch.extend_from_slice(&raw_frame[12..]);
    scratch.as_slice()
}

/// Attach a classic kernel BPF (`sock_filter`) enforcing:
/// 1. Unconditional drop of `PACKET_OUTGOING` via `SKF_AD_PKTTYPE` (anti-loopback).
/// 2. Untagged or NIC VLAN-offloaded `0x88B8` frames (requiring `SKF_AD_VLAN_TAG_PRESENT != 0`
///    when `require_vlan == true`).
/// 3. Inline 802.1Q (`0x8100`) or 802.1ad (`0x88A8`) frames with inner `ether[16:2] == 0x88B8`.
fn attach_goose_bpf_filter(fd: &OwnedFd, require_vlan: bool) -> DriverResult<()> {
    // Classic BPF opcodes:
    // BPF_LD  | BPF_W | BPF_ABS = 0x20 (32-bit word / SKF_AD_* ancillary load)
    // BPF_LD  | BPF_H | BPF_ABS = 0x28 (16-bit halfword load at packet offset k)
    // BPF_JMP | BPF_JEQ | BPF_K = 0x15 (jump pc + 1 + jt if A == k else pc + 1 + jf)
    // BPF_RET | BPF_K           = 0x06 (return k bytes; 0 = drop, 0x0004_0000 = accept)
    let mut insns: Vec<libc::sock_filter> = Vec::with_capacity(14);
    let mut accept_patch_jt = Vec::new();
    let mut accept_patch_jf = Vec::new();
    let mut drop_patch_jt = Vec::new();

    // [0..1] Drop local outbound frames: A = skb->pkt_type; if A == PACKET_OUTGOING -> DROP
    insns.push(libc::sock_filter {
        code: 0x20,
        jt: 0,
        jf: 0,
        k: SKF_AD_OFF.wrapping_add(SKF_AD_PKTTYPE),
    });
    drop_patch_jt.push(insns.len());
    insns.push(libc::sock_filter {
        code: 0x15,
        jt: 0,
        jf: 0,
        k: PACKET_OUTGOING,
    });

    // Load outer EtherType: A = ether[12:2]
    insns.push(libc::sock_filter {
        code: 0x28,
        jt: 0,
        jf: 0,
        k: 12,
    });

    if !require_vlan {
        // Direct 0x88B8 (untagged or NIC hardware-stripped VLAN) -> ACCEPT
        accept_patch_jt.push(insns.len());
        insns.push(libc::sock_filter {
            code: 0x15,
            jt: 0,
            jf: 0,
            k: u32::from(ETH_P_GOOSE),
        });
    } else {
        // If A != 0x88B8, skip 2 instructions to inline 802.1Q / 802.1ad check;
        // else verify NIC hardware actually stripped a VLAN tag (`SKF_AD_VLAN_TAG_PRESENT != 0`).
        insns.push(libc::sock_filter {
            code: 0x15,
            jt: 0,
            jf: 2,
            k: u32::from(ETH_P_GOOSE),
        });
        insns.push(libc::sock_filter {
            code: 0x20,
            jt: 0,
            jf: 0,
            k: SKF_AD_OFF.wrapping_add(SKF_AD_VLAN_TAG_PRESENT),
        });
        drop_patch_jt.push(insns.len());
        accept_patch_jf.push(insns.len());
        insns.push(libc::sock_filter {
            code: 0x15,
            jt: 0,
            jf: 0,
            k: 0, // 0 => DROP (untagged frame rejected), non-zero => ACCEPT
        });
    }

    // Inline VLAN check: accept outer 802.1Q (0x8100) OR 802.1ad (0x88A8) carrying 0x88B8
    insns.push(libc::sock_filter {
        code: 0x15,
        jt: 1, // matched 0x8100 -> jump over 0x88A8 check directly to inner EtherType load
        jf: 0,
        k: u32::from(ETH_P_8021Q),
    });
    let drop_if_not_8021ad = insns.len();
    insns.push(libc::sock_filter {
        code: 0x15,
        jt: 0,
        jf: 0, // patched -> DROP
        k: u32::from(ETH_P_8021AD),
    });
    // A = ether[16:2] (inner EtherType after 4-byte VLAN header)
    insns.push(libc::sock_filter {
        code: 0x28,
        jt: 0,
        jf: 0,
        k: 16,
    });
    let final_goose_cmp = insns.len();
    insns.push(libc::sock_filter {
        code: 0x15,
        jt: 0, // patched -> ACCEPT
        jf: 0, // patched -> DROP
        k: u32::from(ETH_P_GOOSE),
    });

    let accept_idx = insns.len();
    insns.push(libc::sock_filter {
        code: 0x06,
        jt: 0,
        jf: 0,
        k: 0x0004_0000,
    });
    let drop_idx = insns.len();
    insns.push(libc::sock_filter {
        code: 0x06,
        jt: 0,
        jf: 0,
        k: 0,
    });

    for idx in accept_patch_jt {
        insns[idx].jt = (accept_idx - idx - 1) as u8;
    }
    for idx in accept_patch_jf {
        insns[idx].jf = (accept_idx - idx - 1) as u8;
    }
    for idx in drop_patch_jt {
        insns[idx].jt = (drop_idx - idx - 1) as u8;
    }
    insns[drop_if_not_8021ad].jf = (drop_idx - drop_if_not_8021ad - 1) as u8;
    insns[final_goose_cmp].jt = (accept_idx - final_goose_cmp - 1) as u8;
    insns[final_goose_cmp].jf = (drop_idx - final_goose_cmp - 1) as u8;

    let fprog = libc::sock_fprog {
        len: u16::try_from(insns.len()).map_err(|_| {
            DriverError::ConfigurationError("GOOSE BPF program exceeds u16 length".to_owned())
        })?,
        filter: insns.as_mut_ptr(),
    };
    // SAFETY: `fprog` points to valid `insns` slice for the duration of setsockopt.
    let rc = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_ATTACH_FILTER,
            (&fprog as *const libc::sock_fprog).cast::<libc::c_void>(),
            mem::size_of::<libc::sock_fprog>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        return Err(DriverError::TransportError(format!(
            "SO_ATTACH_FILTER failed for GOOSE BPF: {}",
            IoError::last_os_error()
        )));
    }
    Ok(())
}

fn resolve_interface_index(interface: &str) -> DriverResult<i32> {
    let cname = CString::new(interface).map_err(|_| {
        DriverError::ConfigurationError(format!("invalid Ethernet interface name '{interface}'"))
    })?;
    // SAFETY: `cname` is a valid NUL-terminated C string.
    let idx = unsafe { libc::if_nametoindex(cname.as_ptr()) };
    if idx == 0 {
        return Err(DriverError::ConfigurationError(format!(
            "Ethernet interface '{interface}' not found: {}",
            IoError::last_os_error()
        )));
    }
    i32::try_from(idx).map_err(|_| {
        DriverError::ConfigurationError(format!("Ethernet interface index overflow for '{interface}'"))
    })
}

fn add_multicast_membership(fd: &OwnedFd, ifindex: i32, mac: [u8; 6]) -> DriverResult<()> {
    let mut mreq: libc::packet_mreq = unsafe { mem::zeroed() };
    mreq.mr_ifindex = ifindex;
    mreq.mr_type = libc::PACKET_MR_MULTICAST as u16;
    mreq.mr_alen = 6;
    mreq.mr_address[..6].copy_from_slice(&mac);
    // SAFETY: `mreq` is fully initialized with exact `packet_mreq` size.
    let rc = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_PACKET,
            libc::PACKET_ADD_MEMBERSHIP,
            (&mreq as *const libc::packet_mreq).cast::<libc::c_void>(),
            mem::size_of::<libc::packet_mreq>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        return Err(DriverError::TransportError(format!(
            "PACKET_ADD_MEMBERSHIP failed for MAC {:02X?}: {}",
            mac,
            IoError::last_os_error()
        )));
    }
    Ok(())
}

fn set_sockopt_int(fd: &OwnedFd, level: i32, name: i32, val: i32) -> Result<(), IoError> {
    // SAFETY: Passing a valid pointer to stack `i32` with exact size.
    let rc = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            level,
            name,
            (&val as *const i32).cast::<libc::c_void>(),
            mem::size_of::<i32>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        Err(IoError::last_os_error())
    } else {
        Ok(())
    }
}

/// Extract hardware-offloaded VLAN `(tpid, tci)` from `SCM_PACKET_AUXDATA` control messages.
///
/// Validates both `TP_STATUS_VLAN_VALID` and `TP_STATUS_VLAN_TPID_VALID` so 802.1ad (`0x88A8`)
/// tags are never misclassified as 802.1Q (`0x8100`).
fn extract_aux_vlan(msg: &libc::msghdr) -> Option<AuxVlanTag> {
    // SAFETY: Iterating kernel-populated control messages strictly via POSIX CMSG macros.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_PACKET && (*cmsg).cmsg_type == libc::PACKET_AUXDATA {
                let mut aux = MaybeUninit::<libc::tpacket_auxdata>::uninit();
                std::ptr::copy_nonoverlapping(
                    libc::CMSG_DATA(cmsg),
                    aux.as_mut_ptr().cast::<u8>(),
                    mem::size_of::<libc::tpacket_auxdata>(),
                );
                let aux = aux.assume_init();
                if (aux.tp_status & TP_STATUS_VLAN_VALID) != 0 {
                    let tpid = if (aux.tp_status & TP_STATUS_VLAN_TPID_VALID) != 0 {
                        // Reject unknown TPIDs outside standard 802.1Q / 802.1ad.
                        match aux.tp_vlan_tpid {
                            ETH_P_8021Q | ETH_P_8021AD => aux.tp_vlan_tpid,
                            _ => return None,
                        }
                    } else {
                        ETH_P_8021Q
                    };
                    return Some(AuxVlanTag {
                        tpid,
                        tci: aux.tp_vlan_tci,
                    });
                }
            }
            cmsg = libc::CMSG_NXTHDR(msg, cmsg);
        }
    }
    None
}
```

> **构建与跨平台收益总结**：Linux 发行版 `Dockerfile`、Debian/RPM 打包脚本与 ARM64 交叉编译环境**彻底移除 `libpcap0.8-dev` / `libpcap0.8` 依赖**，实现 IEC 61850 驱动 100% 纯 Rust 静态链接；macOS 本地开发机如确需调试 GOOSE 帧回放，可通过 `feature = "goose-pcap-dev"` 或离线 `pcap` 文件测试夹具验证，不影响生产二进制纯度。


---

## 第 5 章：进程外 gRPC over UDS + Phase 1 `memfd + SCM_RIGHTS` 外部插件终极生产蓝图

同仓 14 个内置驱动/插件静态编入主二进制后，外部第三方闭源驱动、客户私有协议（C/C++/Go/Python/Rust）与特种行业 SDK 全部通过**独立 OS 子进程 + gRPC over Unix Domain Socket（HTTP/2）+ Phase 1 同步落地的 Linux `memfd + SCM_RIGHTS` 无锁共享内存高速轨**接入主网关。

对外唯一发布至 `crates.io` 的 Crate 为 **`crates/ng-gateway-plugin-sdk`**（0 个私有 Workspace 依赖），同步在 Buf Schema Registry（BSR）与 GitHub Release 发布多语言唯一真源 `proto/ng/gateway/plugin/v1/*.proto`，使 Go / C++ / Python / C# 第三方插件作者 10 分钟内即可生成强类型 Stub 接入。

---

### 5.1 `.ngpkg`（`tar.zst`）包规范、Ed25519 验签与零执行静态 `/probe`（根治 CRIT-01）

现网 [`driver/mod.rs#L152-L158`](../../../ng-gateway-web/src/api/boot/driver/mod.rs#L152-L158) 与 [`plugin/mod.rs#L163-L169`](../../../ng-gateway-web/src/api/boot/plugin/mod.rs#L163-L169) 允许 `driver:read` 只读权限上传任意 `.so/.dylib` 并在宿主进程直接 `dlopen`（`CRIT-01` 原地 RCE）。新规范通过**声明式归档 + Ed25519 强验签 + 零代码执行静态探测**彻底终结该类攻击面。

#### 1. `.ngpkg`（标准 `tar.zst` 归档，硬上限默认 `64 MiB`）目录规范

```text
acme-vendor-plc-1.2.0-linux-arm64.ngpkg   (tar.zst archive, <= 64 MiB)
├── manifest.toml        # Declarative metadata, capabilities, SHA-256 digests (<= 256 KiB)
├── ui-schema.json       # Static DriverSchemas / PluginConfigSchemas JSON (<= 1 MiB)
├── bin/
│   └── ng-driver-acme   # Standalone executable (Rust/Go/C/C++/Python bundle)
└── manifest.sig         # Detached Ed25519 signature over raw `manifest.toml` bytes (64 bytes raw or PEM)
```

```toml
# manifest.toml example inside .ngpkg
schema_version = 1
kind = "southward"                        # "southward" | "northward"
plugin_type = "acme-vendor-plc"           # Globally unique lowercase identifier
name = "ACME Vendor PLC Driver"
version = "1.2.0"
api_version = "ng_gateway.plugin.v1"
os = "linux"                              # "linux" | "macos"
arch = "aarch64"                          # "x86_64" | "aarch64" | "riscv64"

[entrypoint]
binary = "bin/ng-driver-acme"
sha256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
ui_schema = "ui-schema.json"
ui_schema_sha256 = "a1b2c3d4e5f6..."

[hardware]
# Controls hot-upgrade switchover strategy:
# true  => Break-Before-Make hot-standby switchover (exclusive serial/USB/raw NIC)
# false => Make-Before-Break blue-green zero-downtime switchover (TCP/Northward)
exclusive_hardware = true
serial_devices = true                     # Request dialout / serial port access
net_raw = false                           # Request CAP_NET_RAW (requires admin approval + strict signature)

[data_plane]
# Advertise supported Phase 1 data-plane tracks:
# Track 1 "grpc_stream_v1" is mandatory; Track 2 "shm_spsc_v1" is Linux zero-copy optional.
supported_modes = ["grpc_stream_v1", "shm_spsc_v1"]

[resources]
recommended_memory_max_mb = 128           # Host enforces min(recommended, host_cap)
recommended_cpu_quota_percent = 50
```

#### 2. 默认 `strict` Ed25519 强制验签 + `gateway.toml` 显式 `allow_unsigned` 策略

在 `gateway.toml` 的 `[external_plugins]` 段提供清晰、不可静默降级的安全配置：

```toml
[external_plugins]
# Signature verification policy:
# - "strict" (PRODUCTION DEFAULT): require valid Ed25519 `manifest.sig` signed by a key in `trust_dir`.
# - "allow_unsigned": permit unsigned local/dev plugins ONLY for non-privileged plugins (`net_raw = false`),
#   emitting a high-visibility security WARN log on every probe and spawn.
signature_policy = "strict"
trust_dir = "/etc/ng-gateway/trusted-keys"      # Directory of trusted Ed25519 public keys (*.pub)
max_package_bytes = 67108864                    # 64 MiB archive ceiling
default_memory_max_mb = 256
default_cpu_quota_percent = 100
default_pids_max = 64
```

> **安全红线**：即便管理员在开发/现场调试环境显式设置 `signature_policy = "allow_unsigned"`，任何请求 `net_raw = true`（`CAP_NET_RAW`）的特权插件**依然强制要求有效 Ed25519 签名**，严禁未签名代码获取二层原始套接字能力！

#### 3. 零执行静态 `/probe` 流程（0 行第三方代码执行，严格仅 `SYSTEM_ADMIN`）

1. **权限收紧（对齐文档 08 `SEC-T01` 红线）**：`POST /api/v1/drivers/probe`、`POST /api/v1/drivers/install`、`POST /api/v1/plugins/probe` 与 `POST /api/v1/plugins/install` **严格仅限 `SYSTEM_ADMIN` 角色调用**，彻底移除 `driver:read` 与普通 `driver:create` / `plugin:create` 权限调用资格（可执行插件探测与植入等同宿主侧扩展面，不得下放非管理员角色）；
2. **受限解压与路径防穿越**：使用 `zstd::Decoder` + `Read::take(max_package_bytes + 1)` 流式读取 `tar` 条目，硬拒绝 `..`、绝对路径、符号链接、硬链接、设备文件与超限单文件（防 Zip/Zstd Bomb）；
3. **签名与完整性核验**：用 `aws-lc-rs` 验证 `manifest.sig` 对 `manifest.toml` 原字节的 Ed25519 签名（公钥源自 `/etc/ng-gateway/trusted-keys/*.pub`）；流式计算 `bin/<plugin>` 与 `ui-schema.json` 的 SHA-256 与 `manifest.toml` 声明逐字节比对；使用纯 Rust ELF/Mach-O 头部解析校验 `e_machine`/OS 与当前宿主机匹配；
4. **直接返回元数据**：静态解析 `manifest.toml` + `ui-schema.json` 返回前端——**整个 `/probe` 过程执行 0 行第三方代码，宿主进程永久消除 `dlopen`！**

---

### 5.2 安全拉起、FD 3/4 继承、Landlock LSM 沙箱与非 root cgroup v2 隔离

#### 1. 启动握手全链路时序（零环境变量泄漏 + Landlock LSM 封死同 UID 窃密 + 匿名 `socketpair` FD 4）

> **真实 Linux 权限边界声明（杜绝“非 root 切 `User=ng-plugin`”幻想）**：宿主 `ng-gateway-bin` 以非特权 `User=ng-gateway`、`NoNewPrivileges=true`、`CapabilityBoundingSet=` 运行，**不可能**通过 `fork/exec` 将子进程切换为另一个 OS 用户 `ng-plugin`！在默认沙箱模式下，外部插件子进程**必然继承宿主 `UID=ng-gateway`、`GID=ng-gateway`**。因此必须在插件 `pre_exec` 阶段强制叠加 **Linux Landlock LSM（Linux 5.13+，非特权进程可直接调用）+ `close_range` + `ng-netd` `SO_PEERCRED` PID/exe 双校验**，从内核 LSM 层彻底阻断同 UID 插件偷读 `secrets/master.key`、`ng-gateway.db` 或直连 `/run/ng-netd/api.sock`！（若高安全客户需要独立 OS UID 隔离，可额外选用 systemd 模板单元 `ng-gateway-plugin@.service` 以 `DynamicUser=yes` 独立拉起。）

```mermaid
sequenceDiagram
    autonumber
    participant Host as ng-gateway 宿主 (User=ng-gateway, 位于 host/ 叶 cgroup)
    participant Kern as Linux 内核 (cgroup v2 + Landlock LSM + Pipe/Socketpair)
    participant Plug as 外部插件子进程 (继承 UID=ng-gateway + Landlock + cgroup v2)

    Note over Host: 1. 复核 SHA-256 与 Ed25519 签名；创建 0700 独占 UDS 目录；生成 256-bit CSPRNG token
    Host->>Kern: 2. 创建兄弟叶目录 plugin-{id}/ 并写入 memory.high/memory.max/swap=0/cpu.max/pids.max
    Host->>Kern: 3. fork 前预建匿名 Pipe(子端 FD 3) 与匿名 SOCK_SEQPACKET socketpair(子端 FD 4，用于 SCM_RIGHTS)
    Host->>Plug: 4. fork + pre_exec(PR_SET_PDEATHSIG + PR_SET_NO_NEW_PRIVS + Landlock LSM + close_range + 加入 plugin-{id}/cgroup.procs) + execve
    Plug->>Plug: 5. 校验 NG_PLUGIN_MAGIC_COOKIE，从 FD 3 读取并 zeroize handshake_token 后立即 close(3)
    Plug->>Kern: 6. bind(专属 UDS) + chmod(0600)，启动 tonic HTTP/2 gRPC Server
    Plug-->>Host: 7. 向 stdout 输出唯一单行 JSON 就绪帧 (之后所有日志严格写往 stderr，经宿主 StreamingLineRedactor 脱敏)
    Host->>Kern: 8. connect(UDS) + getsockopt(SO_PEERCRED) 校验 peer.pid == child.pid
    Host->>Plug: 9. gRPC Unary: PluginControl.Handshake(token, protocol_version, supported_features)
    Plug-->>Host: 10. HandshakeResponse(kind, version, exclusive_hardware, enabled_features)
    Note over Host,Plug: 11. 握手通过进入 Ready；协商 shm_spsc_v1 时直接经已继承的匿名 socketpair FD 4 非阻塞移交 (memfd, eventfd)！
```

**关键内核纵深防御细节（`pre_exec` 强制执行）**：
1. **匿名 Pipe FD 3 + 匿名 `socketpair` FD 4（零文件系统路径劫持、零环境变量泄漏）**：
   - 握手 Token 走匿名 Pipe FD 3（不经环境变量避免 `/proc/<pid>/environ` 窥探），插件读完立即 `zeroize` 并 `close(3)`；
   - `memfd + eventfd` 移交彻底废除基于文件路径的 `aux_uds_path`，改为宿主在 `fork` 前预建匿名 `socketpair(AF_UNIX, SOCK_SEQPACKET | SOCK_NONBLOCK | SOCK_CLOEXEC, 0)` 并将子端 `dup2` 为 **FD 4**（清除该子端 `CLOEXEC` 标志以便 `execve` 继承）；若当前平台/配置未启用 SHM 轨则不分配 FD 4；
   - 在 `pre_exec` 中强制调用 **`close_range(first_close_fd, u32::MAX, 0)`**（启用 FD 4 `socketpair` 时为 `close_range(5, ~0, 0)`；仅保留 FD 3 握手 Pipe 时为 `close_range(4, ~0, 0)`；内核 <5.9 自动回退扫描 `/proc/self/fd` 关闭），确保宿主打开的 SQLite DB、`master.key`、`ng-netd` socket 句柄 **0 泄漏**给插件子进程！
2. **Linux Landlock LSM 最小路径白名单（根治同 UID 窃密与横向提权 D-06！）**：
   - 使用 Rust `landlock` crate（ABI v1–v4 自动降级协商，原生支持 Debian 12 / Ubuntu 22.04 / RK3588 Linux 5.13+，非特权进程可直接生效），在 `pre_exec` 设置 `PR_SET_NO_NEW_PRIVS` 后立即对插件施加严格文件系统白名单：
     - **仅只读放行**：系统运行时库与根证书（`/usr/lib`、`/lib`、`/etc/ld.so.*`、`/etc/ssl/certs`、`/etc/resolv.conf`）+ 该插件自身解压的 `.ngpkg` 目录 `/var/lib/ng-gateway/plugins/extracted/<plugin_id>/`；
     - **仅读写放行**：该插件专属 UDS 运行目录 `/run/ng-gateway/plugins/<instance_id>/` + 该插件专属状态子目录 `/var/lib/ng-gateway/data/state/plugins/<plugin_id>/` +（**仅当 `manifest.hardware.serial_devices == true` 时**）授权串口设备节点（`/dev/ttyS*`、`/dev/ttyUSB*`、`/dev/ttyACM*`）；
     - **内核级硬封死（任意 `open`/`connect` 返回 `EACCES`）**：`/var/lib/ng-gateway/secrets/`（`master.key` / `signing.key`）、`/var/lib/ng-gateway/data/ng-gateway.db`、`/var/lib/ng-gateway/config/`、以及 **`/run/ng-netd/`**！同时 `ng-netd` 接入层叠加 `SO_PEERCRED` 校验 `peer_pid` 对应 `/proc/<pid>/exe == /opt/ng-gateway/bin/ng-gateway-bin`，形成“内核 LSM + 服务端 PID/exe”双保险！
3. **孤儿进程清零与 `stdout` 污损硬防御**：
   - `pre_exec` 调用 `libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM)`，宿主遭 `SIGKILL` 时内核立刻通知所有子插件清理释放串口锁；
   - 宿主读取 `stdout` 首行硬限 `<= 4 KiB` 且超时 `5s`，越界直接 `SIGKILL` 并收集脱敏后的 `stderr` 尾部 64 行供诊断。

#### 2. Linux cgroup v2 "No Internal Processes Rule" 启动期自迁移与非 root 隔离

> **Linux 内核铁律（防 `-EBUSY` / `ENOENT` / `EROFS` 生产启动踩雷 D-05！）**：
> 1. **No Internal Processes Rule**：cgroup v2 严禁任何非根 cgroup **同时**在自身 `cgroup.procs` 中保有进程又向自身 `cgroup.subtree_control` 写入 `+memory +cpu +pids`（必报 **`-EBUSY`**；若不开启 `subtree_control` 而直接 `mkdir plugin-{id}/`，子目录内根本不会生成 `memory.max`/`cpu.max`/`pids.max`，写入必报 **`ENOENT`**）！
> 2. **兼容 Debian 12 (systemd 252) & Ubuntu 22.04 (systemd 249)**：systemd 直到 v254 才引入 `DelegateSubgroup=`，工业边缘主流发行版不可依赖该指令，必须由宿主 `main()` 启动期自主完成叶节点自迁移；
> 3. **严禁 `ProtectControlGroups=true`**：依据 `systemd.exec(5)`，`ProtectControlGroups=true` 会把 `/sys/fs/cgroup` 挂载为只读，与 `Delegate=` 直接冲突触发 **`EROFS`**！

##### `ng-gateway.service` 强制委派片段（对齐文档 02 / 08 / 10）

```ini
[Service]
User=ng-gateway
Group=ng-gateway
SupplementaryGroups=dialout
RuntimeDirectory=ng-gateway
RuntimeDirectoryMode=0700
# Explicitly delegate memory/cpu/pids controllers and enable slice accounting
Delegate=memory cpu pids
MemoryAccounting=true
CPUAccounting=true
TasksAccounting=true
KillMode=control-group
# FORBIDDEN: NEVER set `ProtectControlGroups=true` here (conflicts with Delegate= => EROFS!)
```

##### 宿主 `main()` 启动期叶节点自迁移协议（在初始化 Tokio 多线程 Runtime 之前单线程执行！）

```text
1. 读取 /proc/self/cgroup 解析 unified v2 相对路径 (0::<rel_path>)，拼出 <svc_cg> = /sys/fs/cgroup<rel_path>
2. 若 <svc_cg>/cgroup.controllers 非空且 <svc_cg>/cgroup.subtree_control 尚未包含目标控制器：
   a. 创建宿主专属叶目录 <svc_cg>/host/（若当前进程尚未处于 .../host 叶目录）
   b. 将宿主自身 PID (std::process::id()) 写入 <svc_cg>/host/cgroup.procs
      ==> 此时父级 <svc_cg>/cgroup.procs 彻底为空，100% 满足 No Internal Processes Rule！
   c. 读取 <svc_cg>/cgroup.controllers，与 ["memory", "cpu", "pids"] 取交集，
      向父级 <svc_cg>/cgroup.subtree_control 写入 "+memory +cpu +pids"（零 EBUSY！）
3. 后续拉起任意外部插件时：
   a. 创建兄弟叶目录 <svc_cg>/plugin-<id>/（内核立即自动生成 memory.max / memory.high / memory.swap.max / cpu.max / pids.max / cgroup.kill！）
   b. 写入该插件硬配额限制
   c. 在子进程 pre_exec 将子 PID 写入 <svc_cg>/plugin-<id>/cgroup.procs
4. 容器无写权限或非 Linux 平台时记录单条 INFO 降级日志，回落至 rlimit + RSS 看门狗，绝不阻断启动！
```

> **架构附加红利**：宿主位于 `<svc_cg>/host/` 而外部插件位于兄弟叶目录 `<svc_cg>/plugin-<id>/` 后，文档 10 的 `PhysicalMemoryGuard` 可精确读取 `<svc_cg>/host/memory.current` 监测主网关自身内存水位，**彻底避免外部插件内存波动误触发主网关全局软熔断**！

| 隔离与硬件能力维度 | 生产 Linux 实施机制（`User=ng-gateway` + `Landlock LSM` + `cgroup v2`） | 非 systemd 容器 / macOS 平滑降级 |
| :--- | :--- | :--- |
| **内存防 OOM 波及** | 写入 `plugin-{id}/memory.high`（75%）、`memory.max`（默认 128–256 MiB）、`memory.swap.max = 0`；单插件泄漏仅由内核 OOM Kill 该插件 Scope，宿主零影响 | 降级为 `setrlimit(RLIMIT_NOFILE)` + 看门狗采样 RSS 超限主动 `SIGTERM/SIGKILL` |
| **CPU 与 Fork 炸弹封顶** | 写入 `cpu.max`（如 `50000 100000` = 50% 单核）与 `pids.max`（默认 `64`）；卸载时向 `cgroup.kill` 写 `1` 连根清剿全部孙进程 | `setrlimit(RLIMIT_NPROC)` + 进程组 `killpg(-pid, SIGKILL)` |
| **文件系统与同 UID 横向防逃逸** | `pre_exec` 强制启用 **Landlock LSM**（仅放行自身 `.ngpkg`、自身 UDS/状态目录与授权串口，内核级硬封死 `secrets/`、`data/`、`config/`、`/run/ng-netd`）+ `close_range`；高安全隔离可选 `ng-gateway-plugin@.service` (`DynamicUser=yes`) | 内核无 Landlock（`< 5.13`）或 macOS 时记录安全降级 `WARN` 并保留 `close_range` + `ng-netd` PID/exe 校验 |
| **串口 / RS-485 / USB 硬件** | 运行账户加入 `dialout` 组（`SupplementaryGroups=dialout`），且仅当 `manifest.hardware.serial_devices == true` 时在 Landlock 中放行串口设备节点；插件调用原生 `tokio-serial` / 厂商库并加 `TIOCEXCL` 独占锁 | 同上，按宿主设备文件权限访问 |
| **二层 RawSocket (`CAP_NET_RAW`)** | 仅当 `manifest.toml` 声明 `net_raw = true` 且 **通过 `strict` Ed25519 签名 + 管理员显式批准** 时，经预授权限的模板单元 `ng-gateway-netraw-plugin@.service` 仅对该单插件授予 `AmbientCapabilities=CAP_NET_RAW` | 容器部署通过安装期 `setcap cap_net_raw=ep <binary>` 授予单文件能力 |
| **闭源 C / C++ / Go / Python SDK** | 插件独立编译链接任意厂商 `.so`/`.a` 或运行时，0 分配器冲突、0 ABI 耦合；`SIGSEGV`/泄漏完全被 OS 进程边界兜底 | 跨平台 100% 一致生效 |

---

### 5.3 进程粒度调度策略（默认单进程复用 + 按需独占进程）

工业现场既存在“1 个外部协议挂 50 条普通 TCP 通道（追求极低内存占用）”的场景，也存在“关键保护/独占 RS-485 串口通道（要求故障零波及、独立热升回滚）”的场景。新架构在通道实体新增 `plugin_isolation_mode: PluginIsolationMode`：

```rust
/// Process scheduling granularity for out-of-process external plugins.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginIsolationMode {
    /// DEFAULT: Multiplex all channels of the same `plugin_type` inside one shared plugin process.
    /// Lowest RAM footprint (~15-30 MiB per plugin type); ideal for multi-channel TCP/Northward workloads.
    #[default]
    SharedByType,
    /// OPT-IN: Spawn a dedicated OS process + dedicated cgroup v2 scope exclusively for this channel.
    /// Recommended for mission-critical devices, unstable vendor C SDKs, or exclusive RS-485 serial ports.
    DedicatedChannel,
}
```

| 维度 | `SharedByType`（默认：按插件类型单进程多通道复用） | `DedicatedChannel`（按需勾选：关键 / 串口通道独占进程） |
| :--- | :--- | :--- |
| **进程与 UDS 命名** | `plugin-{plugin_type}-{gen}.sock`（1 进程承载该类型下 N 条通道） | `plugin-{plugin_type}-ch{channel_id}-{gen}.sock`（1 通道 1 进程） |
| **内存与 cgroup 开销** | 极低（100 条通道共用 1 份 SDK 堆与 1 个 HTTP/2 连接，仅 ~25 MiB） | 每独占通道独立 1 个轻量 cgroup Scope（可精准配额如 `MemoryMax=64M`） |
| **故障爆炸半径** | 插件 C SDK 段错误影响同类型共享通道（看门狗毫秒级自动拉起并重放全拓扑） | **严格隔离至单通道**，同插件类型的其余通道 0 毫秒抖动 |
| **热升级体验** | 升级该插件类型时一次性批处理关联共享通道 | 可按通道灰度逐条升级验证（先升 1 条试验串口，确认稳妥再升其余产线！） |

---

### 5.4 完整 `ng_gateway.plugin.v1` `.proto` 契约定义

本契约统一存放于仓库根目录 `proto/ng/gateway/plugin/v1/`，采用 `proto3` 定义，完整覆盖 **控制面生命周期、`NegotiateDataPlane` 双轨协商、`SetWireTap` + `StreamTapFrames` 旁路抓包透传（严格对齐[文档 12](12-support-bundle-and-wire-tap-design.md#L735-L790)）、南向微批与持久发前控制流、以及北向双向投递流**。

```protobuf
syntax = "proto3";

package ng_gateway.plugin.v1;

option go_package = "github.com/ng-gateway/plugin-sdk-go/proto/v1;pluginv1";

// ============================================================================
// 1. PluginControl: Lifecycle, Health, Data-Plane Negotiation, and Wire Tap
//    Implemented by EVERY out-of-process southward driver and northward plugin.
// ============================================================================
service PluginControl {
  // First RPC invoked immediately after UDS connect and Linux SO_PEERCRED check.
  // Verifies the 256-bit one-time token delivered via anonymous pipe FD 3.
  rpc Handshake(HandshakeRequest) returns (HandshakeResponse);

  // Optional dynamic metadata endpoint (static manifest.toml + ui-schema.json take precedence).
  rpc Describe(DescribeRequest) returns (DescribeResponse);

  // Lightweight liveness probe invoked every 5s by host watchdog (3 consecutive timeouts => kill).
  rpc Ping(PingRequest) returns (PingResponse);

  // Dynamically synchronize plugin log verbosity with host ScopedLogging.
  rpc SetLogLevel(SetLogLevelRequest) returns (SetLogLevelResponse);

  // Negotiate Phase 1 Track 2 Linux shared-memory SPSC ring (`memfd` + `SCM_RIGHTS` + `eventfd`)
  // or fall back cleanly to Track 1 gRPC micro-batch stream (`grpc_stream_v1`).
  rpc NegotiateDataPlane(NegotiateDataPlaneRequest) returns (NegotiateDataPlaneResponse);

  // Enable or disable zero-overhead transport/protocol Wire Tap on a specific channel or app.
  // Aligned 1:1 with Document 12 Wire Tap specification.
  rpc SetWireTap(SetWireTapRequest) returns (SetWireTapResponse);

  // Server-streaming side channel emitting batched raw captured frames while Wire Tap is active.
  // Runs on an independent low-priority HTTP/2 stream so capture never stalls telemetry or control.
  rpc StreamTapFrames(StreamTapFramesRequest) returns (stream TapFrameBatch);

  // Gracefully terminate the plugin process after all channels/apps have drained.
  rpc Shutdown(ShutdownRequest) returns (ShutdownResponse);
}

message HandshakeRequest {
  // Fixed protocol major version (currently 1).
  uint32 host_protocol_version = 1;
  // Gateway host semver string (e.g., "0.5.0").
  string host_version = 2;
  // 32-byte CSPRNG one-time token injected through anonymous pipe FD 3.
  bytes handshake_token = 3;
  // Host-supported capabilities (e.g., ["grpc_stream_v1", "shm_spsc_v1", "wire_tap_v1"]).
  repeated string supported_features = 4;
}

message HandshakeResponse {
  uint32 plugin_protocol_version = 1;
  PluginKind kind = 2;
  string plugin_type = 3;
  string plugin_version = 4;
  // True for exclusive hardware/serial drivers (Break-Before-Make hot upgrade);
  // false for TCP/northward plugins (Make-Before-Break blue-green zero-downtime upgrade).
  bool exclusive_hardware = 5;
  repeated string enabled_features = 6;
  // Recommended micro-batch point count for Track 1 gRPC stream (default 1024).
  uint32 max_batch_points = 7;
}

enum PluginKind {
  PLUGIN_KIND_UNSPECIFIED = 0;
  PLUGIN_KIND_SOUTHWARD = 1;
  PLUGIN_KIND_NORTHWARD = 2;
}

message DescribeRequest {}

message DescribeResponse {
  string name = 1;
  string description = 2;
  // UTF-8 JSON encoding of DriverSchemas or PluginConfigSchemas.
  bytes ui_schema_json = 3;
}

message PingRequest {
  int64 host_monotonic_ms = 1;
}

message PingResponse {
  int64 plugin_monotonic_ms = 1;
  // Self-reported RSS in bytes (informational; cgroup v2 memory.current is authoritative).
  uint64 rss_bytes = 2;
  uint32 active_targets = 3;
}

message SetLogLevelRequest {
  // 0=OFF, 1=ERROR, 2=WARN, 3=INFO, 4=DEBUG, 5=TRACE
  uint32 level = 1;
}

message SetLogLevelResponse {}

message NegotiateDataPlaneRequest {
  // Target channel_id for which the high-speed data plane is being negotiated.
  int32 channel_id = 1;
  // Requested mode: "shm_spsc_v1" (Linux memfd + eventfd via inherited socketpair FD 4)
  // or "grpc_stream_v1".
  string desired_mode = 2;
  // Field 3 intentionally reserved (removed path-based aux_uds_path to eliminate path hijacking & deadlocks;
  // SCM_RIGHTS handoff now uses the pre-created anonymous SOCK_SEQPACKET socketpair inherited on FD 4).
  reserved 3;
  // Requested ring capacity in slots (must be power of two, e.g., 65536).
  uint32 ring_capacity_slots = 4;
  // Monotonic session epoch written into the shared RingHeader and FD 4 datagram for fencing.
  uint64 session_epoch = 5;
}

message NegotiateDataPlaneResponse {
  // Effective mode: "shm_spsc_v1" if memfd+eventfd handoff succeeded, else "grpc_stream_v1".
  string active_mode = 1;
  bool ready = 2;
  // Human-readable reason when downgraded from shm_spsc_v1 to grpc_stream_v1.
  string fallback_reason = 3;
}

message SetWireTapRequest {
  string session_id = 1;
  // Target channel_id (southward) or app_id (northward).
  int32 target_id = 2;
  bool enabled = 3;
  // Maximum payload bytes per frame copied inside the plugin (prevents UDS bloat).
  uint32 snaplen = 4;
  // Direction filter: 0 = ALL, 1 = TX, 2 = RX.
  uint32 direction_filter = 5;
  // Optional device_id filter (0 = all devices on this target).
  int32 device_id_filter = 6;
  // Max frames per second emitted by the plugin side-channel (0 = default 1000 fps).
  uint32 max_fps = 7;
  // Hard TTL seconds acting as a local failsafe inside the plugin if the host crashes.
  uint32 ttl_secs = 8;
}

message SetWireTapResponse {
  bool accepted = 1;
  string message = 2;
}

message StreamTapFramesRequest {
  string session_id = 1;
  int32 target_id = 2;
}

// Batched side-channel tap frames (up to 32 frames or 20 ms flush) to amortize UDS syscalls.
message TapFrameBatch {
  repeated TapFrameProto frames = 1;
  // Frames dropped inside the plugin's bounded 256-frame side queue under backpressure.
  uint64 plugin_dropped_frames = 2;
}

message TapFrameProto {
  uint64 plugin_seq = 1;
  int64 timestamp_ns = 2;
  int32 device_id = 3;
  string protocol = 4;
  uint32 transport_kind = 5;
  // 1 = TX (outbound), 2 = RX (inbound).
  uint32 direction = 6;
  string local_addr = 7;
  string peer_addr = 8;
  uint32 original_len = 9;
  // Already truncated to snaplen.
  bytes payload = 10;
  bool truncated = 11;
  string summary = 12;
}

message ShutdownRequest {
  // Grace period in milliseconds before host escalates to SIGTERM -> SIGKILL.
  uint32 grace_timeout_ms = 1;
}

message ShutdownResponse {}

// ============================================================================
// 2. SouthwardService: Collection, Micro-Batch Stream, and Pre-Send Control
// ============================================================================
service SouthwardService {
  // Pure configuration validation without opening any serial port or TCP socket.
  rpc ValidateConfig(ValidateChannelConfigRequest) returns (ValidateConfigResponse);

  // Compile collection plan and bind (point_id -> compact point_slot: u32).
  // MUST NOT open exclusive hardware yet (enables Break-Before-Make hot standby).
  rpc ConfigureChannel(ConfigureChannelRequest) returns (ConfigureChannelResponse);

  // Open transport/serial hardware and start active polling/subscription for `channel_id`.
  rpc ActivateChannel(ActivateChannelRequest) returns (ActivateChannelResponse);

  // Close exclusive hardware handles (e.g. /dev/ttyUSB0) while keeping compiled state warm
  // in memory for millisecond rollback if v2 fails during Break-Before-Make hot upgrade.
  rpc ReleaseHardware(ReleaseHardwareRequest) returns (ReleaseHardwareResponse);

  // Drain in-flight work and permanently unload `channel_id` from this plugin process.
  rpc StopChannel(StopChannelRequest) returns (StopChannelResponse);

  // Track 1 high-throughput bidirectional micro-batch stream (100k-500k pts/s) and
  // variable-length String/Binary side stream when Track 2 `shm_spsc_v1` is active.
  rpc StreamData(stream HostDataFrame) returns (stream PluginDataFrame);

  // Durable pre-send authorized physical control bidirectional stream.
  // Plugin MUST request phase grant (Select/Operate/Cancel) and await host SQLite persistence
  // BEFORE transmitting any write bytes onto the physical industrial bus.
  rpc ExecuteControl(stream ControlHostFrame) returns (stream ControlPluginFrame);

  // Low-frequency commissioning node browser (optional; return UNIMPLEMENTED if unsupported).
  rpc BrowseNodes(BrowseNodesRequest) returns (BrowseNodesResponse);
}

message ValidateChannelConfigRequest {
  int32 channel_id = 1;
  bytes channel_config_json = 2;
  repeated DeviceDefinition devices = 3;
}

message ValidateConfigResponse {
  bool valid = 1;
  repeated ValidationIssue issues = 2;
}

message ValidationIssue {
  string field_path = 1;
  string message = 2;
}

message DeviceDefinition {
  int32 device_id = 1;
  string device_name = 2;
  string device_type = 3;
  bytes driver_config_json = 4;
  repeated PointBinding points = 5;
  repeated ActionDefinition actions = 6;
}

message PointBinding {
  int32 point_id = 1;
  // Compact 0-based index aligned 1:1 with host `ChannelStateStore` SoA `local_slot`.
  uint32 point_slot = 2;
  string point_key = 3;
  DataType wire_data_type = 4;
  AccessMode access_mode = 5;
  bytes driver_config_json = 6;
  // Optional hint allowing the plugin to pre-filter numeric jitter before UDS transfer.
  DeadbandConfig deadband = 7;
}

message DeadbandConfig {
  enum Kind {
    DEADBAND_NONE = 0;
    DEADBAND_ABSOLUTE = 1;
    DEADBAND_PERCENT = 2;
  }
  Kind kind = 1;
  double threshold = 2;
  double range_span = 3;
  uint32 min_report_interval_ms = 4;
  uint32 max_report_interval_ms = 5;
}

message ActionDefinition {
  int32 action_id = 1;
  string command = 2;
  bytes driver_config_json = 3;
}

message ConfigureChannelRequest {
  int32 channel_id = 1;
  uint64 config_epoch = 2;
  // 0 indicates pure subscription/report-driven channel.
  uint32 collection_period_ms = 3;
  uint32 batch_max_points = 4;
  uint32 batch_max_wait_ms = 5;
  bytes channel_config_json = 6;
  repeated DeviceDefinition devices = 7;
}

message ConfigureChannelResponse {
  // Maximum concurrent collection triggers supported by this driver (e.g. 1 for serial, 16 for TCP).
  uint32 max_concurrent_collections = 1;
}

message ActivateChannelRequest {
  int32 channel_id = 1;
  uint64 session_epoch = 2;
}

message ActivateChannelResponse {}

message ReleaseHardwareRequest {
  int32 channel_id = 1;
  uint32 drain_timeout_ms = 2;
}

message ReleaseHardwareResponse {
  bool hardware_closed = 1;
}

message StopChannelRequest {
  int32 channel_id = 1;
  uint32 drain_timeout_ms = 2;
}

message StopChannelResponse {}

message HostDataFrame {
  int32 channel_id = 1;
  oneof payload {
    StreamInit init = 2;
    BatchCredit credit = 3;
    CollectTrigger trigger = 4;
  }
}

message StreamInit {
  uint64 config_epoch = 1;
  uint64 session_epoch = 2;
  // Initial credit window in batches (default 32).
  uint32 initial_credits = 3;
}

message BatchCredit {
  uint64 ack_batch_seq = 1;
  uint32 grant_credits = 2;
}

message CollectTrigger {
  uint64 trigger_id = 1;
  uint32 deadline_ms = 2;
  // Empty means collect all enabled devices on this channel.
  repeated int32 device_ids = 3;
}

message PluginDataFrame {
  int32 channel_id = 1;
  uint64 config_epoch = 2;
  uint64 session_epoch = 3;
  oneof payload {
    SampleBatch batch = 4;
    ConnectionStateUpdate conn_state = 5;
    CollectResult collect_result = 6;
  }
}

message SampleBatch {
  uint64 batch_seq = 1;
  // Base Unix epoch timestamp in microseconds; each sample stores only a compact delta.
  int64 base_received_time_us = 2;
  repeated SlotSample samples = 3;
  // Diagnostic counter of samples coalesced/dropped under backpressure since last batch.
  uint64 dropped_since_last_batch = 4;
}

message SlotSample {
  // Compact 4-byte slot index matching ChannelStateStore::hot[point_slot] (O(1) write).
  fixed32 point_slot = 1;
  sint64 received_delta_us = 2;
  // 0 indicates protocol did not supply a source timestamp.
  sint64 source_time_us = 3;
  // Bit-packed quality flags:
  //   bits 0..1: Validity (0=Unknown, 1=Good, 2=Questionable, 3=Invalid)
  //   bits 2..3: UpdateKind (0=Observation, 1=Freshness, 2=SourceGap)
  //   bit  4:    SourceTimeProvided
  //   bit  5:    TestBit
  uint32 quality_flags = 4;
  ScalarValue value = 5;
}

message ScalarValue {
  oneof kind {
    bool bool_val = 1;
    sint32 i32_val = 2;
    uint32 u32_val = 3;
    sint64 i64_val = 4;
    uint64 u64_val = 5;
    // 16-byte big-endian exact i128.
    bytes i128_be = 6;
    float f32_val = 7;
    double f64_val = 8;
    string string_val = 9;
    bytes binary_val = 10;
    int64 timestamp_ms = 11;
  }
}

enum DataType {
  DATA_TYPE_UNSPECIFIED = 0;
  DATA_TYPE_BOOLEAN = 1;
  DATA_TYPE_INT8 = 2;
  DATA_TYPE_UINT8 = 3;
  DATA_TYPE_INT16 = 4;
  DATA_TYPE_UINT16 = 5;
  DATA_TYPE_INT32 = 6;
  DATA_TYPE_UINT32 = 7;
  DATA_TYPE_INT64 = 8;
  DATA_TYPE_UINT64 = 9;
  DATA_TYPE_INT128 = 10;
  DATA_TYPE_FLOAT32 = 11;
  DATA_TYPE_FLOAT64 = 12;
  DATA_TYPE_STRING = 13;
  DATA_TYPE_BINARY = 14;
  DATA_TYPE_TIMESTAMP = 15;
}

enum AccessMode {
  ACCESS_MODE_UNSPECIFIED = 0;
  ACCESS_MODE_READ = 1;
  ACCESS_MODE_WRITE = 2;
  ACCESS_MODE_READ_WRITE = 3;
}

message ConnectionStateUpdate {
  enum Phase {
    PHASE_DISCONNECTED = 0;
    PHASE_CONNECTING = 1;
    PHASE_CONNECTED = 2;
    PHASE_RECONNECTING = 3;
    PHASE_FAILED = 4;
  }
  Phase phase = 1;
  string summary = 2;
  int64 changed_at_ms = 3;
}

message CollectResult {
  uint64 trigger_id = 1;
  uint32 sampled_points = 2;
  uint32 failed_points = 3;
  string error_summary = 4;
}

// --- Durable Pre-Send Authorized Physical Control Bidirectional Stream ---
message ControlHostFrame {
  oneof payload {
    ControlStartRequest start = 1;
    ControlPhaseGrant phase_grant = 2;
    ControlCancel cancel = 3;
  }
}

message ControlStartRequest {
  string operation_id = 1;
  int32 channel_id = 2;
  int32 device_id = 3;
  uint64 session_epoch = 4;
  uint32 deadline_ms = 5;
  oneof target {
    WritePointTarget write_point = 6;
    ExecuteActionTarget execute_action = 7;
  }
}

message WritePointTarget {
  int32 point_id = 1;
  uint32 point_slot = 2;
  ScalarValue value = 3;
}

message ExecuteActionTarget {
  int32 action_id = 1;
  string command = 2;
  bytes parameters_json = 3;
}

enum ControlSendPhase {
  CONTROL_SEND_PHASE_UNSPECIFIED = 0;
  CONTROL_SEND_PHASE_SELECT = 1;
  CONTROL_SEND_PHASE_OPERATE = 2;
  CONTROL_SEND_PHASE_CANCEL = 3;
}

message ControlPhaseGrant {
  ControlSendPhase phase = 1;
  // False means host denied or deadline expired; plugin MUST NOT transmit on the bus.
  bool granted = 2;
  string deny_reason = 3;
}

message ControlCancel {
  string reason = 1;
}

message ControlPluginFrame {
  oneof payload {
    ControlPhaseRequest request_phase = 1;
    ControlTerminalOutcome outcome = 2;
  }
}

message ControlPhaseRequest {
  ControlSendPhase phase = 1;
}

message ControlTerminalOutcome {
  enum Kind {
    OUTCOME_UNSPECIFIED = 0;
    OUTCOME_PROTOCOL_SUCCEEDED = 1;
    OUTCOME_SERVICE_ACCEPTED = 2;
    OUTCOME_PROTOCOL_REJECTED = 3;
    OUTCOME_NOT_SENT = 4;
    // Sent to bus without terminal confirmation: host MUST mark Indeterminate and NEVER replay.
    OUTCOME_INDETERMINATE = 5;
  }
  Kind kind = 1;
  string diagnostic = 2;
  bytes evidence_json = 3;
}

message BrowseNodesRequest {
  int32 channel_id = 1;
  string parent_node_id = 2;
  uint32 max_results = 3;
}

message BrowseNodesResponse {
  repeated BrowsedNode nodes = 1;
}

message BrowsedNode {
  string node_id = 1;
  string display_name = 2;
  bool is_folder = 3;
  DataType data_type = 4;
  bytes suggested_config_json = 5;
}

// ============================================================================
// 3. NorthwardService: Columnar Uplink Delivery & Platform Downlink Commands
// ============================================================================
service NorthwardService {
  rpc ValidateConfig(ValidateAppConfigRequest) returns (ValidateConfigResponse);
  rpc ConfigureApp(ConfigureAppRequest) returns (ConfigureAppResponse);
  rpc ActivateApp(ActivateAppRequest) returns (ActivateAppResponse);
  rpc StopApp(StopAppRequest) returns (StopAppResponse);

  // Full-duplex northward delivery stream carrying semantic telemetry batches,
  // broker delivery receipts, downlink commands, and low-frequency credential ExtensionStore KV.
  rpc StreamDelivery(stream HostNorthwardFrame) returns (stream PluginNorthwardFrame);
}

message ValidateAppConfigRequest {
  int32 app_id = 1;
  bytes plugin_config_json = 2;
}

message ConfigureAppRequest {
  int32 app_id = 1;
  string app_name = 2;
  uint64 route_epoch = 3;
  // Plugin-autonomous local runtime state directory allocated by host (e.g. for checkpoints/outbox).
  string state_dir = 4;
  bytes plugin_config_json = 5;
}

message ConfigureAppResponse {}

message ActivateAppRequest {
  int32 app_id = 1;
  uint64 instance_epoch = 2;
}

message ActivateAppResponse {}

message StopAppRequest {
  int32 app_id = 1;
  uint32 drain_timeout_ms = 2;
}

message StopAppResponse {}

message HostNorthwardFrame {
  int32 app_id = 1;
  oneof payload {
    DeliveryBatch delivery = 2;
    ExtensionStoreReply kv_reply = 3;
  }
}

message DeliveryBatch {
  uint64 delivery_seq = 1;
  uint64 instance_epoch = 2;
  uint32 deadline_ms = 3;
  repeated DeviceTelemetryPayload items = 4;
}

message DeviceTelemetryPayload {
  int32 device_id = 1;
  string device_name = 2;
  int64 timestamp_ms = 3;
  repeated NamedPointValue values = 4;
}

message NamedPointValue {
  string point_key = 1;
  uint32 quality_flags = 2;
  int64 source_time_us = 3;
  ScalarValue value = 4;
}

message PluginNorthwardFrame {
  int32 app_id = 1;
  oneof payload {
    DeliveryAck ack = 2;
    PlatformCommandEvent command = 3;
    ConnectionStateUpdate conn_state = 4;
    ExtensionStoreRequest kv_req = 5;
  }
}

message DeliveryAck {
  uint64 delivery_seq = 1;
  enum Status {
    ACK_OK_BROKER = 0;
    ACK_OK_FLUSHED = 1;
    ACK_RETRYABLE_ERR = 2;
    ACK_REJECTED_ERR = 3;
  }
  Status status = 2;
  string reason = 3;
}

message PlatformCommandEvent {
  string request_id = 1;
  int32 device_id = 2;
  string device_name = 3;
  string command_or_point_key = 4;
  bool is_write_point = 5;
  ScalarValue write_value = 6;
  bytes params_json = 7;
}

message ExtensionStoreRequest {
  uint64 req_id = 1;
  enum Op {
    OP_GET = 0;
    OP_SET = 1;
    OP_DELETE = 2;
  }
  Op op = 2;
  string key = 3;
  bytes value_json = 4;
}

message ExtensionStoreReply {
  uint64 req_id = 1;
  bool found = 2;
  bytes value_json = 3;
  string error = 4;
}
```


---

### 5.5 Phase 1 双轨高速数据面极致详细设计（同步落地微批 UDS 流 + Linux `memfd` 无锁 SPSC）

与保守方案将共享内存推迟到远期不同，本架构在 **Phase 1 同步落地双轨数据面**，以同一套 `PluginControl.NegotiateDataPlane` 协商接口同时覆盖：
- **轨道 1（全平台通用默认：`grpc_stream_v1`）**：跨 Linux / macOS、跨 Go / Python / C++ / Rust 零门槛接入，稳态 **100k–500k pts/s、单批 `< 150 µs`**；
- **轨道 2（Linux 超高频同步落地：`shm_spsc_v1`）**：基于 **`memfd_create` + `F_SEAL_*` 防 SIGBUS 封条 + `SCM_RIGHTS` + `eventfd` + 64 字节缓存行对齐无锁 SPSC RingBuffer**，稳态 **5M+ msg/s、延迟 `< 1 µs`、满载 0 系统调用**；在 macOS / Windows 或内核禁用 `memfd` 的受限容器中，**自动透明平滑降级至轨道 1**！

```mermaid
flowchart TB
    subgraph CP["控制面：gRPC over UDS（常驻低频强契约，跨平台通用）"]
        H["Handshake / ConfigureChannel / ActivateChannel /\nExecuteControl (独立流防 HOL) / SetWireTap / NegotiateDataPlane"]
    end

    subgraph T1["轨道 1：grpc_stream_v1（全平台默认 + 轨道 2 变长 String/Binary 旁路）"]
        S1["Bidirectional StreamData\npoint_slot: u32 紧凑样本 (16-24B/点)\n微批 (1024 点 或 5ms) + BatchCredit 显式流控\n100k–500k pts/s · <150 µs/批"]
    end

    subgraph T2["轨道 2：shm_spsc_v1（Linux Phase 1 同步落地，5M+ msg/s，<1 µs）"]
        AUX["匿名 socketpair FD 4 (SOCK_SEQPACKET | NONBLOCK | CLOEXEC)\nfork 前预建，零文件路径；AsyncFd 非阻塞 sendmsg/recvmsg(MSG_CMSG_CLOEXEC)\n携带 (channel_id, session_epoch) 一次性移交 sealed memfd + eventfd"]
        subgraph MMAP["mmap 匿名共享内存（F_SEAL_* + fstat 校验尺寸，宿主绝不构造 &RingHeader）"]
            CL0["CacheLine 0 (64B): Immutable Meta\nmagic · version · capacity_mask · session_epoch (初始化后只读)"]
            CL1["CacheLine 1 (64B): Producer Exclusive\nwrite_head (AtomicU64) · dropped_full · producer_closed"]
            CL2["CacheLine 2 (64B): Consumer Exclusive (宿主维护私有 local_tail!)\nread_tail (AtomicU64 单向发布) · consumer_sleeping (AtomicU32)"]
            RING["Slots[N] (每槽 64B = [AtomicU64; 8] 原子读槽，零非原子 UB)\n每次读前强制校验 pending <= local_capacity 与 point_slot < max_point_slot"]
        end
        EFD["eventfd (EFD_NONBLOCK | EFD_CLOEXEC)\n双侧对称 fence(SeqCst) 彻底杜绝 ARM64/C++20 丢唤醒\n宿主经 AsyncFd::try_io 零自旋唤醒"]
    end

    CP -- "非 Linux 或插件不支持 shm_spsc_v1" --> T1
    CP -- "Linux 且双方支持 shm_spsc_v1" --> AUX
    AUX --> MMAP
    CL1 -- "Release 批量写入" --> RING
    RING -- "Acquire 批量直写 SoA" --> CL2
    CL1 -. "仅当 consumer_sleeping==1" .-> EFD
    T2 -. "变长 String/Binary 样本回落" .-> T1

    style T1 fill:#eff6ff,stroke:#2563eb
    style T2 fill:#ecfdf5,stroke:#059669,stroke-width:2px
```

---

#### 1. 轨道 1（全平台通用默认）：微批双向流 + `point_slot: u32` + `BatchCredit` 流控

| 核心机制 | 工程规格与性能账单 |
| :--- | :--- |
| **`point_slot: u32` 零字符串热路径** | `ConfigureChannel` 一次性下发 `point_id -> point_slot: u32`（与宿主 `ChannelStateStore::hot[slot]` 1:1 对齐）；`SlotSample` 零字符串，单点线缆仅 **16–24 字节**；宿主收到后 O(1) 下标直写 `SoA + Seqlock`（0 `HashMap` 查找） |
| **自适应微批聚合器** | 插件复用 `Vec<SlotSample>` 与 `BytesMut`，满足以下任一条件即刷出：① `samples.len() >= batch_max_points`（默认 `1024`）；② 首点等待达 `batch_max_wait_ms`（默认 `5ms`，突发 SOE/事件支持 `immediate`）；③ 单轮轮询结束 |
| **双层背压与 Coalescing** | L1 HTTP/2 流窗口 `4 MiB` / 连接窗口 `16 MiB`；L2 宿主显式发放 `BatchCredit`（初始 `32` 批）。信用归零时周期遥测在插件本地按 `point_slot` 覆写最新值（**绝不 OOM**），事件型进入有界环并上报 `dropped_since_last_batch` |
| **吞吐与延迟基准** | 1,000 点/批 ≈ `20 KB`（1 次 UDS `writev`/`read` 系统调用），`100k pts/s` 仅 `100 batches/s`（`2 MB/s`，`< 1.5%` 单核 CPU，`< 150 µs/批`）；`500k pts/s` 仅 `10 MB/s` |

---

#### 2. 轨道 2（Linux Phase 1 同步落地）：匿名 `socketpair` FD 4 + sealed `memfd` + `fstat` + `[AtomicU64; 8]` 原子读槽 + 对称 `fence(SeqCst)` `eventfd`

##### 关键安全、并发与 Rust 内存模型铁律（彻底根除共享内存 5 大经典硬伤！）

1. **废弃路径化 `aux_uds_path`，改用 `fork` 前预建匿名 `socketpair` FD 4（零劫持、零死锁、零阻塞 Tokio）**：
   - **避免路径劫持与 RPC 死锁**：宿主在 `fork` 前通过 `socketpair(AF_UNIX, SOCK_SEQPACKET | SOCK_NONBLOCK | SOCK_CLOEXEC, 0)` 预建匿名双向序包管道，子端继承为 **FD 4**（零文件系统路径、零 `SO_PEERCRED` 竞态、零 `unlink` 残留）；
   - **明确非阻塞时序**：宿主调用 `NegotiateDataPlane(channel_id, "shm_spsc_v1", capacity, session_epoch)` → 插件返回 `ready = true` 并异步开始在 FD 4 等待 `(channel_id, session_epoch)` → 宿主收到 RPC 响应后通过 `AsyncFd<OwnedFd>::writable()` + `try_io` 非阻塞 `sendmsg(MSG_DONTWAIT | MSG_NOSIGNAL)` 移交 `(memfd, eventfd)`，插件侧通过 `AsyncFd<OwnedFd>::readable()` + `try_io` 非阻塞 `recvmsg(MSG_DONTWAIT | MSG_CMSG_CLOEXEC)` 接收并核对 `(channel_id, session_epoch)`！`MSG_CMSG_CLOEXEC` 防止收到的 FD 泄漏给插件派生孙进程；
   - **对齐 `AlignedCmsgBuf` 与 glibc/musl 兼容**：控制消息缓冲强制使用 `#[repr(C)] struct AlignedCmsgBuf { _align: [libc::cmsghdr; 0], bytes: [u8; 64] }`，杜绝 `Vec<u8>` 1B 对齐强转 `*mut libc::cmsghdr` UB，并用 `try_into()` 兼容 glibc (`usize`) 与 musl (`socklen_t`/`u32`)。
2. **宿主建 `memfd` + 永久三枚封条 + `fstat` 严格尺寸核验（100% 免疫 `SIGBUS`）**：
   - 宿主创建 `memfd_create(..., MFD_CLOEXEC | MFD_ALLOW_SEALING)` → `ftruncate(total_bytes)` → `F_ADD_SEALS(F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL)`；
   - 双方在 `MappedRing::map_sealed` 执行 `mmap` 前，**除校验三枚封条外，必须调用 `libc::fstat(memfd)` 严格校验 `st.st_size >= 0 && (st.st_size as usize) >= required_bytes`**，彻底杜绝因尺寸不足而在首次访问页时触发内核致命 `SIGBUS`！
3. **宿主私有 `local_tail` + `pending <= local_capacity` 越界熔断 + `[AtomicU64; 8]` 原子读槽（消除跨进程非原子 UB 与 TOCTOU！）**：
   - **永不信任插件可写的共享内存状态**：`MappedRing` 严禁对跨进程可写 `mmap` 页构造长期 `&RingHeader` 引用（避免违背 Rust 只读共享引用不变式）；改为通过固定偏移量以 `AtomicU64::from_ptr` / `AtomicU32::from_ptr` 访问共享原子字段；
   - 宿主 `ShmConsumer` 维护**进程私有内存中的 `local_tail: u64`、`local_capacity: usize`、`max_point_slot: u32`**（永不从共享内存回读 `read_tail`，仅单向 `Release` 写回供插件计算空闲容量）；
   - 每次读取前严格校验 **`pending = cached_head.wrapping_sub(self.local_tail) <= self.local_capacity as u64`**——一旦违约（恶意/故障插件篡改 `write_head`），立刻置 `consumer_closed = 1` 并返回 `ShmError::ProtocolViolation` 触发看门狗强杀踢出插件！
   - 槽位读取全部改用 **`[AtomicU64; 8]`（8 次 `Ordering::Relaxed` 原子加载重组 `ShmSampleSlot`）**，彻底消除不可信对端并发覆写引发的非原子 `ptr::read` Rust Data Race UB！并在提交至 `SoA` 前逐槽强制校验 **`slot.point_slot < self.max_point_slot`** 与合法标量 `tag ∈ 1..=13`！
4. **`eventfd` 睡眠唤醒协议改为双侧对称 `fence(Ordering::SeqCst)`（C++20/ARM64 形式化零丢唤醒）**：
   - 写端：`write_head.store(new_head, Release)` → **`fence(SeqCst)`** → `consumer_sleeping.load(Relaxed) != 0`；
   - 读端：`consumer_sleeping.store(1, Relaxed)` → **`fence(SeqCst)`** → `write_head.load(Acquire) != self.local_tail`；
   - 配合 `AsyncFd<eventfd>` 的 `guard.try_io(...)` 规范接口，精准维护 epoll 边缘触发状态，100% 满足 C++20 `[atomics.fences]` §31.11 Store-Buffering 互见公理，在弱内存序 ARM64 (RK3588) 与 `loom` 模型下零丢唤醒！
5. **Miri 验证边界与非 Linux 平滑降级**：
   - 无锁 SPSC 环核心逻辑抽象为通用 `RawRingRegion`（基于 `[AtomicU64; 8]` 槽位），在堆内存双线程夹具下通过 **`cargo miri test` + `loom`** 形式化验证零 UB、零丢唤醒；Linux `memfd` + `fstat` + `F_SEAL_*` + FD 4 `SCM_RIGHTS` + 恶意插件篡改 `write_head`/`ftruncate` 攻击由独立双进程集成测试验收；
   - 非 Linux（macOS/Windows）或内核禁用 `memfd` 的受限容器自动记录单条 `INFO` 日志并平滑降级至轨道 1 `grpc_stream_v1`。

##### 轨道 2 完整生产级 Rust 实现骨架（`crates/ng-gateway-plugin-sdk/src/shm/`，零 `unwrap`/`expect`）

```rust
//! Phase 1 Track 2 Linux shared-memory SPSC RingBuffer
//! (`socketpair` FD 4 + sealed `memfd` + `fstat` + `[AtomicU64; 8]` atomic slots + `eventfd`).
//!
//! # Security & Memory-Model Guarantees
//! - Passed over pre-created anonymous `SOCK_SEQPACKET` `socketpair` inherited on FD 4 (no path hijack).
//! - Non-blocking `AsyncFd::try_io` + `MSG_DONTWAIT | MSG_NOSIGNAL` / `MSG_CMSG_CLOEXEC` + aligned `AlignedCmsgBuf`.
//! - Host creates & seals `memfd` (`F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL`) and BOTH sides verify
//!   seals + `fstat().st_size >= required_bytes` before `mmap` (100% SIGBUS immune).
//! - Host `ShmConsumer` keeps private `local_tail`, enforces `pending <= local_capacity` (instant
//!   disconnect/kill on protocol violation) and `point_slot < max_point_slot`, and reads every 64B slot
//!   via `[AtomicU64; 8]` atomic loads (zero non-atomic data-race UB against untrusted peers).
//! - Symmetric `fence(Ordering::SeqCst)` on both producer & consumer prevents lost wakeups on ARM64.

use std::{
    mem::{align_of, offset_of, size_of},
    sync::atomic::{fence, AtomicU32, AtomicU64, Ordering},
};

/// Magic header `"NGSHM001"` validating shared-memory layout compatibility.
pub const SHM_MAGIC: u64 = u64::from_le_bytes(*b"NGSHM001");
/// Current ABI version for `shm_spsc_v1`.
pub const SHM_VERSION: u32 = 1;
/// Inherited anonymous `SOCK_SEQPACKET` file descriptor number in external plugin child processes.
pub const PLUGIN_AUX_SOCKETPAIR_FD: i32 = 4;

/// Cache-line 0 (64 bytes): Immutable header initialized by host before `SCM_RIGHTS` handoff.
#[repr(C, align(64))]
pub struct ShmMetaLine {
    pub magic: u64,
    pub version: u32,
    /// Power-of-two capacity minus 1 (e.g. `65535` for 65,536 slots = 4 MiB ring).
    pub capacity_mask: u32,
    /// Total slot count (`capacity_mask + 1`).
    pub capacity: u32,
    /// Owning gateway channel ID.
    pub channel_id: i32,
    /// Monotonic host session epoch fencing delayed writes from dead/replaced plugins.
    pub session_epoch: u64,
    pub _pad: [u8; 32],
}

/// Cache-line 1 (64 bytes): Written ONLY by the plugin producer, read by host consumer.
#[repr(C, align(64))]
pub struct ShmProducerLine {
    /// Monotonic slot index next to be written (never wraps within 2^64 writes).
    pub write_head: AtomicU64,
    /// Cumulative samples dropped/coalesced when the ring was full.
    pub dropped_full: AtomicU64,
    /// Set to `1` by producer during graceful channel drain/stop.
    pub producer_closed: AtomicU32,
    pub _pad: [u8; 44],
}

/// Cache-line 2 (64 bytes): Written ONLY by the host consumer, read by plugin producer.
#[repr(C, align(64))]
pub struct ShmConsumerLine {
    /// Monotonic slot index published one-way by host for producer free-space accounting.
    /// Host NEVER trusts or reads back this field; host tracks its own private `local_tail`.
    pub read_tail: AtomicU64,
    /// `1` when host consumer is parked on `eventfd` epoll and requires a `write(eventfd, 1)` wake.
    pub consumer_sleeping: AtomicU32,
    /// Set to `1` by host when channel is detached, fenced, or killed on protocol violation.
    pub consumer_closed: AtomicU32,
    pub _pad: [u8; 48],
}

/// Complete 192-byte (3 × 64B cache lines) header layout at offset 0 of the sealed `memfd`.
#[repr(C, align(64))]
pub struct RingHeader {
    pub meta: ShmMetaLine,
    pub producer: ShmProducerLine,
    pub consumer: ShmConsumerLine,
}

/// Fixed 64-byte scalar sample slot placed contiguously immediately after `RingHeader`.
///
/// Exact 8 × `u64` word layout allows lock-free atomic reads/writes via `[AtomicU64; 8]`
/// with zero non-atomic data-race UB even if a faulty/malicious peer overwrites concurrently.
#[repr(C, align(64))]
#[derive(Clone, Copy, Debug, Default)]
pub struct ShmSampleSlot {
    /// Compact 0-based index aligned 1:1 with host `ChannelSoaStore::hot[point_slot]`.
    pub point_slot: u32,
    /// Low 4 bits: `ValueTag` (`1..=13` scalar); bits 4..32: `quality_flags` & `DataType`.
    pub tag_and_flags: u32,
    /// Protocol-native raw quality code (e.g. OPC UA StatusCode / IEC quality bits / Modbus exc).
    pub raw_quality: u32,
    /// Auxiliary time quality & flags (`TimeQuality` + presence bits).
    pub time_quality_bits: u32,
    /// Gateway/plugin capture wall clock in Unix epoch nanoseconds.
    pub received_ts_ns: i64,
    /// Protocol source timestamp in Unix epoch nanoseconds (`i64::MIN` = absent).
    pub source_ts_ns: i64,
    /// Low 64 bits of scalar payload (`f64::to_bits`, `i64 as u64`, `i128` low half, etc.).
    pub payload_lo: u64,
    /// High 64 bits of scalar payload (used by `i128`; zero for <= 64-bit scalars).
    pub payload_hi: u64,
    /// Reserved padding to exact 64-byte cache-line boundary (zero-initialized).
    pub _reserved: [u64; 2],
}

impl ShmSampleSlot {
    /// Pack this slot into 8 host-endian `u64` words for atomic shared-memory store.
    #[inline]
    pub const fn to_u64_words(self) -> [u64; 8] {
        let w0 = (self.point_slot as u64) | ((self.tag_and_flags as u64) << 32);
        let w1 = (self.raw_quality as u64) | ((self.time_quality_bits as u64) << 32);
        [
            w0,
            w1,
            self.received_ts_ns as u64,
            self.source_ts_ns as u64,
            self.payload_lo,
            self.payload_hi,
            self._reserved[0],
            self._reserved[1],
        ]
    }

    /// Reconstruct a slot cleanly from 8 atomically loaded `u64` words.
    #[inline]
    pub const fn from_u64_words(w: [u64; 8]) -> Self {
        Self {
            point_slot: w[0] as u32,
            tag_and_flags: (w[0] >> 32) as u32,
            raw_quality: w[1] as u32,
            time_quality_bits: (w[1] >> 32) as u32,
            received_ts_ns: w[2] as i64,
            source_ts_ns: w[3] as i64,
            payload_lo: w[4],
            payload_hi: w[5],
            _reserved: [w[6], w[7]],
        }
    }

    /// Extract the 4-bit `ValueTag` (`1..=13` valid scalar tags in SHM track).
    #[inline]
    pub const fn scalar_tag(self) -> u8 {
        (self.tag_and_flags & 0x0F) as u8
    }
}

// Compile-time layout invariants preventing accidental ABI drift across builds.
const _: () = {
    assert!(size_of::<ShmMetaLine>() == 64);
    assert!(align_of::<ShmMetaLine>() == 64);
    assert!(size_of::<ShmProducerLine>() == 64);
    assert!(align_of::<ShmProducerLine>() == 64);
    assert!(size_of::<ShmConsumerLine>() == 64);
    assert!(align_of::<ShmConsumerLine>() == 64);
    assert!(size_of::<RingHeader>() == 192);
    assert!(size_of::<ShmSampleSlot>() == 64);
    assert!(align_of::<ShmSampleSlot>() == 64);
};

// Fixed byte offsets into `RingHeader` for zero-`&RingHeader` atomic pointer access.
const OFF_WRITE_HEAD: usize = offset_of!(RingHeader, producer) + offset_of!(ShmProducerLine, write_head);
const OFF_DROPPED_FULL: usize = offset_of!(RingHeader, producer) + offset_of!(ShmProducerLine, dropped_full);
const OFF_PRODUCER_CLOSED: usize =
    offset_of!(RingHeader, producer) + offset_of!(ShmProducerLine, producer_closed);
const OFF_READ_TAIL: usize = offset_of!(RingHeader, consumer) + offset_of!(ShmConsumerLine, read_tail);
const OFF_CONSUMER_SLEEPING: usize =
    offset_of!(RingHeader, consumer) + offset_of!(ShmConsumerLine, consumer_sleeping);
const OFF_CONSUMER_CLOSED: usize =
    offset_of!(RingHeader, consumer) + offset_of!(ShmConsumerLine, consumer_closed);

/// Compute exact total byte size for a ring with `capacity` (must be power of two) slots.
pub fn ring_byte_size(capacity: u32) -> Option<usize> {
    if capacity < 64 || !capacity.is_power_of_two() || capacity > (1 << 20) {
        return None;
    }
    let slots_bytes = (capacity as usize).checked_mul(size_of::<ShmSampleSlot>())?;
    size_of::<RingHeader>().checked_add(slots_bytes)
}

#[cfg(target_os = "linux")]
pub mod linux_transport {
    use super::*;
    use std::{
        ffi::CString,
        io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
        mem::MaybeUninit,
        os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        ptr::NonNull,
    };
    use tokio::io::unix::AsyncFd;

    /// Properly aligned control-message buffer eliminating unaligned `*mut libc::cmsghdr` UB.
    #[repr(C)]
    struct AlignedCmsgBuf {
        _align: [libc::cmsghdr; 0],
        bytes: [u8; 64],
    }

    impl AlignedCmsgBuf {
        const fn new() -> Self {
            Self {
                _align: [],
                bytes: [0u8; 64],
            }
        }
    }

    /// 16-byte datagram envelope accompanying `(memfd, eventfd)` on anonymous `socketpair` FD 4
    /// to bind transferred descriptors unambiguously to `(channel_id, session_epoch)`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct ShmHandoffEnvelope {
        pub channel_id: i32,
        pub session_epoch: u64,
    }

    impl ShmHandoffEnvelope {
        fn encode(self) -> [u8; 16] {
            let mut buf = [0u8; 16];
            buf[0..4].copy_from_slice(b"SHM1");
            buf[4..8].copy_from_slice(&self.channel_id.to_le_bytes());
            buf[8..16].copy_from_slice(&self.session_epoch.to_le_bytes());
            buf
        }

        fn decode(buf: &[u8; 16]) -> StdResult<Self> {
            if &buf[0..4] != b"SHM1" {
                return Err(IoError::new(
                    StdErrorKind::InvalidData,
                    "invalid SHM handoff magic on socketpair FD 4",
                ));
            }
            let channel_id = i32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
            let session_epoch = u64::from_le_bytes([
                buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
            ]);
            Ok(Self {
                channel_id,
                session_epoch,
            })
        }
    }

    /// Create an anonymous non-blocking `SOCK_SEQPACKET` socketpair before `fork()`.
    ///
    /// Returns `(host_fd, child_fd)`; host maps `child_fd` to FD 4 in `pre_exec`.
    pub fn create_aux_socketpair() -> StdResult<(OwnedFd, OwnedFd)> {
        let mut fds = [-1_i32; 2];
        // SAFETY: Valid 2-element array passed to POSIX/Linux `socketpair`.
        let rc = unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_SEQPACKET | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                0,
                fds.as_mut_ptr(),
            )
        };
        if rc < 0 {
            return Err(IoError::last_os_error());
        }
        // SAFETY: Both descriptors were freshly created by the kernel.
        Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
    }

    /// Create an anonymous Linux `memfd`, size it to `total_bytes`, and permanently apply
    /// `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL` so no peer can ever cause `SIGBUS`.
    pub fn create_sealed_memfd(name: &str, total_bytes: usize) -> StdResult<OwnedFd> {
        let cname = CString::new(name)
            .map_err(|_| IoError::new(StdErrorKind::InvalidInput, "memfd name contains NUL"))?;
        // SAFETY: Standard Linux `memfd_create` syscall with valid NUL-terminated name.
        let raw_fd = unsafe {
            libc::memfd_create(
                cname.as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        if raw_fd < 0 {
            return Err(IoError::last_os_error());
        }
        // SAFETY: Newly created valid file descriptor owned exclusively here.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        let len_off = libc::off_t::try_from(total_bytes)
            .map_err(|_| IoError::new(StdErrorKind::InvalidInput, "memfd size exceeds off_t"))?;
        // SAFETY: Sizing our newly created anonymous memfd before mmap or handoff.
        if unsafe { libc::ftruncate(fd.as_raw_fd(), len_off) } < 0 {
            return Err(IoError::last_os_error());
        }

        // Permanently freeze size and seal set before sending FD to any external plugin!
        let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
        // SAFETY: Valid `F_ADD_SEALS` fcntl on a `MFD_ALLOW_SEALING` memfd.
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, seals) } < 0 {
            return Err(IoError::last_os_error());
        }
        Ok(fd)
    }

    /// Create a non-blocking `eventfd` used by the producer to wake a sleeping host consumer.
    pub fn create_notify_eventfd() -> StdResult<OwnedFd> {
        // SAFETY: Standard Linux `eventfd` syscall with `EFD_NONBLOCK | EFD_CLOEXEC`.
        let raw_fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if raw_fd < 0 {
            return Err(IoError::last_os_error());
        }
        // SAFETY: Newly created valid eventfd descriptor.
        Ok(unsafe { OwnedFd::from_raw_fd(raw_fd) })
    }

    /// Non-blocking `AsyncFd` `sendmsg(SCM_RIGHTS)` transferring `(memfd, eventfd)` over
    /// the pre-created anonymous `SOCK_SEQPACKET` socketpair (never stalls Tokio workers).
    pub async fn send_shm_fds_async(
        aux_sock: &AsyncFd<OwnedFd>,
        envelope: ShmHandoffEnvelope,
        memfd: RawFd,
        eventfd: RawFd,
    ) -> StdResult<()> {
        let mut payload = envelope.encode();
        let fds: [RawFd; 2] = [memfd, eventfd];
        let cmsg_space = unsafe { libc::CMSG_SPACE(size_of::<[RawFd; 2]>() as u32) } as usize;
        let mut cmsg_buf = AlignedCmsgBuf::new();
        if cmsg_space > cmsg_buf.bytes.len() {
            return Err(IoError::new(
                StdErrorKind::InvalidInput,
                "AlignedCmsgBuf too small for SCM_RIGHTS",
            ));
        }

        loop {
            let mut guard = aux_sock.writable().await?;
            match guard.try_io(|inner| {
                let mut iov = libc::iovec {
                    iov_base: payload.as_mut_ptr().cast::<libc::c_void>(),
                    iov_len: payload.len(),
                };
                let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
                msg.msg_iov = &mut iov;
                msg.msg_iovlen = 1;
                msg.msg_control = cmsg_buf.bytes.as_mut_ptr().cast::<libc::c_void>();
                // Portable across glibc (`usize`) and musl (`socklen_t` / `u32`).
                msg.msg_controllen = cmsg_space
                    .try_into()
                    .map_err(|_| IoError::new(StdErrorKind::InvalidInput, "cmsg_space overflow"))?;

                // SAFETY: `cmsg_buf` is aligned to `libc::cmsghdr` and sized via `CMSG_SPACE`.
                unsafe {
                    let cmsg = libc::CMSG_FIRSTHDR(&msg);
                    if cmsg.is_null() {
                        return Err(IoError::new(StdErrorKind::Other, "CMSG_FIRSTHDR returned null"));
                    }
                    (*cmsg).cmsg_level = libc::SOL_SOCKET;
                    (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                    (*cmsg).cmsg_len = (libc::CMSG_LEN(size_of::<[RawFd; 2]>() as u32) as usize)
                        .try_into()
                        .map_err(|_| IoError::new(StdErrorKind::InvalidInput, "cmsg_len overflow"))?;
                    std::ptr::copy_nonoverlapping(
                        fds.as_ptr().cast::<u8>(),
                        libc::CMSG_DATA(cmsg),
                        size_of::<[RawFd; 2]>(),
                    );
                }

                // SAFETY: Non-blocking `sendmsg` on valid `SOCK_SEQPACKET` fd with `MSG_NOSIGNAL`.
                let rc = unsafe {
                    libc::sendmsg(
                        inner.get_ref().as_raw_fd(),
                        &msg,
                        libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                    )
                };
                if rc < 0 {
                    Err(IoError::last_os_error())
                } else {
                    Ok(())
                }
            }) {
                Ok(res) => return res,
                Err(_would_block) => continue,
            }
        }
    }

    /// Non-blocking `AsyncFd` `recvmsg(MSG_CMSG_CLOEXEC)` executed by the plugin on inherited FD 4.
    ///
    /// Guarantees received FDs have `FD_CLOEXEC` set atomically by the kernel.
    pub async fn recv_shm_fds_async(
        aux_sock: &AsyncFd<OwnedFd>,
    ) -> StdResult<(ShmHandoffEnvelope, OwnedFd, OwnedFd)> {
        let mut payload = [0u8; 16];
        let mut cmsg_buf = AlignedCmsgBuf::new();

        loop {
            let mut guard = aux_sock.readable().await?;
            match guard.try_io(|inner| {
                let mut iov = libc::iovec {
                    iov_base: payload.as_mut_ptr().cast::<libc::c_void>(),
                    iov_len: payload.len(),
                };
                let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
                msg.msg_iov = &mut iov;
                msg.msg_iovlen = 1;
                msg.msg_control = cmsg_buf.bytes.as_mut_ptr().cast::<libc::c_void>();
                msg.msg_controllen = cmsg_buf
                    .bytes
                    .len()
                    .try_into()
                    .map_err(|_| IoError::new(StdErrorKind::InvalidInput, "cmsg_buf len overflow"))?;

                // SAFETY: `MSG_CMSG_CLOEXEC` atomically sets CLOEXEC on all received FDs.
                let rc = unsafe {
                    libc::recvmsg(
                        inner.get_ref().as_raw_fd(),
                        &mut msg,
                        libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC,
                    )
                };
                if rc < 0 {
                    return Err(IoError::last_os_error());
                }
                if rc as usize != payload.len() {
                    return Err(IoError::new(
                        StdErrorKind::UnexpectedEof,
                        "truncated SHM handoff datagram on FD 4",
                    ));
                }
                if (msg.msg_flags & libc::MSG_CTRUNC) != 0 {
                    return Err(IoError::new(
                        StdErrorKind::InvalidData,
                        "SCM_RIGHTS control message truncated",
                    ));
                }

                let mut received_fds: Option<[RawFd; 2]> = None;
                // SAFETY: Standard POSIX CMSG traversal over aligned `cmsg_buf`.
                unsafe {
                    let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
                    while !cmsg.is_null() {
                        if (*cmsg).cmsg_level == libc::SOL_SOCKET
                            && (*cmsg).cmsg_type == libc::SCM_RIGHTS
                        {
                            let mut fds = [-1_i32; 2];
                            std::ptr::copy_nonoverlapping(
                                libc::CMSG_DATA(cmsg),
                                fds.as_mut_ptr().cast::<u8>(),
                                size_of::<[RawFd; 2]>(),
                            );
                            received_fds = Some(fds);
                            break;
                        }
                        cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
                    }
                }

                let Some([memfd_raw, eventfd_raw]) = received_fds else {
                    return Err(IoError::new(
                        StdErrorKind::InvalidData,
                        "missing SCM_RIGHTS file descriptors in SHM handoff",
                    ));
                };
                if memfd_raw < 0 || eventfd_raw < 0 {
                    return Err(IoError::new(
                        StdErrorKind::InvalidData,
                        "invalid negative fd received via SCM_RIGHTS",
                    ));
                }
                let envelope = ShmHandoffEnvelope::decode(&payload)?;
                // SAFETY: Ownership of freshly received FDs transfers exclusively here.
                let memfd = unsafe { OwnedFd::from_raw_fd(memfd_raw) };
                let eventfd = unsafe { OwnedFd::from_raw_fd(eventfd_raw) };
                Ok((envelope, memfd, eventfd))
            }) {
                Ok(res) => return res,
                Err(_would_block) => continue,
            }
        }
    }

    /// Owned `mmap` region cleanly unmapping on `Drop` (guaranteed physical page reclamation).
    ///
    /// Never constructs a long-lived `&RingHeader` reference over untrusted cross-process memory;
    /// all concurrent accesses occur strictly through `AtomicU64::from_ptr` / `AtomicU32::from_ptr`
    /// and `[AtomicU64; 8]` slot accesses.
    pub struct MappedRing {
        base: NonNull<u8>,
        byte_len: usize,
        capacity: usize,
        capacity_mask: usize,
        _memfd: OwnedFd,
    }

    // SAFETY: SPSC synchronization is enforced via atomic pointers and single-owner handles;
    // the underlying mapping remains valid and fixed-size until Drop.
    unsafe impl Send for MappedRing {}

    impl MappedRing {
        /// Verify seals AND `fstat` byte size (`st_size >= required_bytes`), then `mmap`.
        pub fn map_sealed(memfd: OwnedFd, capacity: u32) -> StdResult<Self> {
            let byte_len = ring_byte_size(capacity).ok_or_else(|| {
                IoError::new(StdErrorKind::InvalidInput, "invalid SPSC ring capacity")
            })?;

            // 1. Defensively verify all three permanent seals before checking size (no TOCTOU shrink).
            let required = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
            // SAFETY: Valid `F_GET_SEALS` query on `memfd`.
            let actual_seals = unsafe { libc::fcntl(memfd.as_raw_fd(), libc::F_GET_SEALS) };
            if actual_seals < 0 || (actual_seals & required) != required {
                return Err(IoError::new(
                    StdErrorKind::PermissionDenied,
                    "memfd missing mandatory F_SEAL_SHRINK|F_SEAL_GROW|F_SEAL_SEAL protection",
                ));
            }

            // 2. Strictly verify actual backing file size via `fstat` BEFORE `mmap` to eliminate SIGBUS!
            let mut st = MaybeUninit::<libc::stat>::uninit();
            // SAFETY: Valid `fstat` call on verified `memfd`.
            if unsafe { libc::fstat(memfd.as_raw_fd(), st.as_mut_ptr()) } < 0 {
                return Err(IoError::last_os_error());
            }
            // SAFETY: `fstat` succeeded and fully initialized `st`.
            let st = unsafe { st.assume_init() };
            let actual_bytes = usize::try_from(st.st_size).unwrap_or(0);
            if actual_bytes < byte_len {
                return Err(IoError::new(
                    StdErrorKind::InvalidData,
                    format!(
                        "sealed memfd size {actual_bytes} is smaller than required {byte_len} bytes"
                    ),
                ));
            }

            // SAFETY: `memfd` is permanently sealed AND verified >= `byte_len` bytes.
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    byte_len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    memfd.as_raw_fd(),
                    0,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(IoError::last_os_error());
            }
            let base = NonNull::new(ptr.cast::<u8>()).ok_or_else(|| {
                IoError::new(StdErrorKind::Other, "mmap returned null pointer")
            })?;

            Ok(Self {
                base,
                byte_len,
                capacity: capacity as usize,
                capacity_mask: (capacity - 1) as usize,
                _memfd: memfd,
            })
        }

        #[inline]
        fn atomic_u64(&self, byte_offset: usize) -> &AtomicU64 {
            debug_assert!(byte_offset + size_of::<AtomicU64>() <= self.byte_len);
            debug_assert!(byte_offset % align_of::<AtomicU64>() == 0);
            // SAFETY: `base` is page-aligned; offset is naturally 8-byte aligned and in-bounds.
            unsafe { AtomicU64::from_ptr(self.base.as_ptr().add(byte_offset).cast::<u64>()) }
        }

        #[inline]
        fn atomic_u32(&self, byte_offset: usize) -> &AtomicU32 {
            debug_assert!(byte_offset + size_of::<AtomicU32>() <= self.byte_len);
            debug_assert!(byte_offset % align_of::<AtomicU32>() == 0);
            // SAFETY: `base` is page-aligned; offset is naturally 4-byte aligned and in-bounds.
            unsafe { AtomicU32::from_ptr(self.base.as_ptr().add(byte_offset).cast::<u32>()) }
        }

        #[inline]
        fn slot_words(&self, idx: usize) -> &[AtomicU64; 8] {
            let offset =
                size_of::<RingHeader>() + (idx & self.capacity_mask) * size_of::<ShmSampleSlot>();
            debug_assert!(offset + size_of::<[AtomicU64; 8]>() <= self.byte_len);
            // SAFETY: `idx & capacity_mask < capacity`, offset is 64-byte aligned and strictly in-bounds.
            unsafe { &*self.base.as_ptr().add(offset).cast::<[AtomicU64; 8]>() }
        }

        #[inline]
        fn write_head(&self) -> &AtomicU64 {
            self.atomic_u64(OFF_WRITE_HEAD)
        }

        #[inline]
        fn dropped_full(&self) -> &AtomicU64 {
            self.atomic_u64(OFF_DROPPED_FULL)
        }

        #[inline]
        fn producer_closed(&self) -> &AtomicU32 {
            self.atomic_u32(OFF_PRODUCER_CLOSED)
        }

        #[inline]
        fn read_tail(&self) -> &AtomicU64 {
            self.atomic_u64(OFF_READ_TAIL)
        }

        #[inline]
        fn consumer_sleeping(&self) -> &AtomicU32 {
            self.atomic_u32(OFF_CONSUMER_SLEEPING)
        }

        #[inline]
        fn consumer_closed(&self) -> &AtomicU32 {
            self.atomic_u32(OFF_CONSUMER_CLOSED)
        }
    }

    impl Drop for MappedRing {
        fn drop(&mut self) {
            // SAFETY: `base` and `byte_len` match the original `mmap` call verbatim.
            unsafe {
                let _ = libc::munmap(self.base.as_ptr().cast::<libc::c_void>(), self.byte_len);
            }
        }
    }

    /// Lock-free SPSC producer handle running inside the external plugin process.
    pub struct ShmProducer {
        ring: MappedRing,
        eventfd: OwnedFd,
        local_head: u64,
        cached_tail: u64,
    }

    impl ShmProducer {
        /// Push a batch of scalar samples using atomic `[AtomicU64; 8]` slot writes
        /// and symmetric `fence(Ordering::SeqCst)` wakeup protocol.
        pub fn try_push_batch(&mut self, samples: &[ShmSampleSlot]) -> usize {
            if samples.is_empty() {
                return 0;
            }
            if self.ring.consumer_closed().load(Ordering::Acquire) != 0 {
                return 0;
            }

            let head = self.local_head;
            let mut free =
                (self.ring.capacity as u64).saturating_sub(head.wrapping_sub(self.cached_tail));
            if (free as usize) < samples.len() {
                self.cached_tail = self.ring.read_tail().load(Ordering::Acquire);
                free = (self.ring.capacity as u64)
                    .saturating_sub(head.wrapping_sub(self.cached_tail));
            }

            let to_write = samples.len().min(free as usize);
            if to_write == 0 {
                self.ring
                    .dropped_full()
                    .fetch_add(samples.len() as u64, Ordering::Relaxed);
                return 0;
            }

            for (i, sample) in samples.iter().take(to_write).enumerate() {
                let dst = self.ring.slot_words(head.wrapping_add(i as u64) as usize);
                let words = sample.to_u64_words();
                for (cell, word) in dst.iter().zip(words) {
                    cell.store(word, Ordering::Relaxed);
                }
            }

            let new_head = head.wrapping_add(to_write as u64);
            self.local_head = new_head;
            // Release publishes all `[AtomicU64; 8]` slot stores before advancing `write_head`.
            self.ring.write_head().store(new_head, Ordering::Release);

            if to_write < samples.len() {
                self.ring
                    .dropped_full()
                    .fetch_add((samples.len() - to_write) as u64, Ordering::Relaxed);
            }

            // Symmetric SeqCst fence pairing with host consumer's SeqCst fence (C++20 / ARM64 sound).
            fence(Ordering::SeqCst);
            if self.ring.consumer_sleeping().load(Ordering::Relaxed) != 0 {
                let one: u64 = 1;
                // SAFETY: Non-blocking 8-byte write to Linux eventfd; EAGAIN means wake already pending.
                unsafe {
                    let _ = libc::write(
                        self.eventfd.as_raw_fd(),
                        (&one as *const u64).cast::<libc::c_void>(),
                        size_of::<u64>(),
                    );
                }
            }
            to_write
        }
    }

    /// Errors indicating peer protocol tampering or OS I/O failure on the SHM consumer side.
    #[derive(Debug, thiserror::Error)]
    pub enum ShmConsumeError {
        #[error("external plugin violated SHM ring protocol: {0}")]
        ProtocolViolation(String),
        #[error("SHM eventfd I/O error: {0}")]
        Io(#[from] IoError),
    }

    /// Lock-free SPSC consumer handle running inside the gateway host `GrpcDriverAdapter`.
    ///
    /// Maintains host-private `local_tail`, `local_capacity`, and `max_point_slot` so a faulty
    /// or malicious plugin can NEVER corrupt consumer bounds or cause out-of-bounds reads/UB.
    pub struct ShmConsumer {
        ring: MappedRing,
        eventfd: AsyncFd<OwnedFd>,
        /// Host-private monotonic tail (NEVER read back from plugin-writable shared memory!).
        local_tail: u64,
        cached_head: u64,
        local_capacity: usize,
        /// Strict upper bound (`channel_point_count`) enforced on every incoming `point_slot`.
        max_point_slot: u32,
    }

    impl ShmConsumer {
        /// Create a host-side consumer bound to `max_point_slot` valid points on this channel.
        pub fn new(ring: MappedRing, eventfd: AsyncFd<OwnedFd>, max_point_slot: u32) -> Self {
            let local_capacity = ring.capacity;
            Self {
                ring,
                eventfd,
                local_tail: 0,
                cached_head: 0,
                local_capacity,
                max_point_slot,
            }
        }

        /// Drain all available samples into `on_sample`, parking cleanly on `eventfd` when empty.
        ///
        /// Immediately trips `consumer_closed = 1` and returns `Err(ProtocolViolation)` if the
        /// plugin tampers with `write_head` (`pending > local_capacity`), letting the watchdog
        /// kill & quarantine the misbehaving plugin process.
        pub async fn drain_loop<F>(
            &mut self,
            cancel: &tokio_util::sync::CancellationToken,
            mut on_sample: F,
        ) -> Result<(), ShmConsumeError>
        where
            F: FnMut(&ShmSampleSlot),
        {
            loop {
                let drained = self.drain_available(&mut on_sample)?;
                if drained > 0 {
                    tokio::task::yield_now().await;
                    continue;
                }

                if self.ring.producer_closed().load(Ordering::Acquire) != 0 {
                    return Ok(());
                }

                // Symmetric SeqCst sleep protocol (pairs with producer's Release + fence(SeqCst)):
                // Arm `consumer_sleeping = 1` -> `fence(SeqCst)` -> re-check `write_head`.
                self.ring.consumer_sleeping().store(1, Ordering::Relaxed);
                fence(Ordering::SeqCst);
                let head = self.ring.write_head().load(Ordering::Acquire);
                if head != self.local_tail {
                    self.ring.consumer_sleeping().store(0, Ordering::Relaxed);
                    self.cached_head = head;
                    continue;
                }

                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        self.ring.consumer_closed().store(1, Ordering::Release);
                        return Ok(());
                    }
                    guard = self.eventfd.readable() => {
                        let mut guard = guard?;
                        // Let Tokio `try_io` manage edge-triggered epoll readiness accurately.
                        let _ = guard.try_io(|inner| {
                            let mut counter: u64 = 0;
                            // SAFETY: Non-blocking 8-byte read draining accumulated eventfd counter.
                            let rc = unsafe {
                                libc::read(
                                    inner.get_ref().as_raw_fd(),
                                    (&mut counter as *mut u64).cast::<libc::c_void>(),
                                    size_of::<u64>(),
                                )
                            };
                            if rc < 0 {
                                Err(IoError::last_os_error())
                            } else {
                                Ok(counter)
                            }
                        });
                        self.ring.consumer_sleeping().store(0, Ordering::Relaxed);
                    }
                }
            }
        }

        fn drain_available<F>(&mut self, on_sample: &mut F) -> Result<usize, ShmConsumeError>
        where
            F: FnMut(&ShmSampleSlot),
        {
            if self.local_tail == self.cached_head {
                self.cached_head = self.ring.write_head().load(Ordering::Acquire);
                if self.local_tail == self.cached_head {
                    return Ok(0);
                }
            }

            // Strict tamper detection: producer MUST NEVER advance `write_head` beyond `local_tail + capacity`.
            let pending = self.cached_head.wrapping_sub(self.local_tail);
            if pending > self.local_capacity as u64 {
                self.ring.consumer_closed().store(1, Ordering::Release);
                return Err(ShmConsumeError::ProtocolViolation(format!(
                    "pending count {pending} exceeds ring capacity {} (write_head tampered)",
                    self.local_capacity
                )));
            }

            // Cap per-turn drain to 4,096 slots to guarantee responsive cancellation and fairness.
            let avail = pending.min(4_096) as usize;
            for i in 0..avail {
                let src = self
                    .ring
                    .slot_words(self.local_tail.wrapping_add(i as u64) as usize);
                // Atomic `[AtomicU64; 8]` loads: zero non-atomic data-race UB even against malicious peers.
                let words = [
                    src[0].load(Ordering::Relaxed),
                    src[1].load(Ordering::Relaxed),
                    src[2].load(Ordering::Relaxed),
                    src[3].load(Ordering::Relaxed),
                    src[4].load(Ordering::Relaxed),
                    src[5].load(Ordering::Relaxed),
                    src[6].load(Ordering::Relaxed),
                    src[7].load(Ordering::Relaxed),
                ];
                let slot = ShmSampleSlot::from_u64_words(words);

                // Validate point bounds and scalar tag before touching host `ChannelSoaStore`.
                let tag = slot.scalar_tag();
                if slot.point_slot >= self.max_point_slot || !(1..=13).contains(&tag) {
                    continue;
                }
                on_sample(&slot);
            }

            // Advance private `local_tail` first, then publish one-way with Release for producer.
            self.local_tail = self.local_tail.wrapping_add(avail as u64);
            self.ring.read_tail().store(self.local_tail, Ordering::Release);
            Ok(avail)
        }
    }
}

/// Cross-platform data-plane selector: prefers `shm_spsc_v1` on Linux when supported by kernel
/// and plugin, automatically degrading without error to `grpc_stream_v1` on macOS/Windows or
/// restricted sandboxes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActiveDataPlane {
    /// Track 1: Universal gRPC-over-UDS micro-batch bidirectional stream (100k-500k pts/s).
    GrpcMicroBatchStream,
    /// Track 2: Linux sealed `memfd` + `eventfd` lock-free SPSC ring (5M+ msg/s, <1 us).
    LinuxMemfdSpsc,
}
```

---

### 5.6 双策略热升级、真热卸载与崩溃自愈看门狗状态机

#### 1. 外部插件全生命周期与看门狗状态机（Mermaid）

```mermaid
stateDiagram-v2
    [*] --> Installed: 验签 + 零执行静态 /probe + 落盘
    Installed --> Starting: 首条关联通道/应用激活
    Starting --> Handshaking: stdout 单行就绪帧 + SO_PEERCRED PID 匹配
    Starting --> Crashed: 早退 / 5s 启动超时
    Handshaking --> DataPlaneInit: FD 3 Token 校验通过 (Handshake OK)
    Handshaking --> Stopping: Token/版本不匹配
    DataPlaneInit --> Active: NegotiateDataPlane (memfd 或平滑降级 UDS) + Configure + Activate

    Active --> Draining: 真热卸载 / 蓝绿切出 / 网关优雅停机
    Active --> HardwareReleased: 串口热升 ReleaseHardware (关串口, 进程热待命)
    HardwareReleased --> Active: v2 接管失败 -> 毫秒级回切 ActivateChannel!
    HardwareReleased --> Draining: v2 接管稳定 -> 下线 v1
    Active --> Crashed: waitpid 退出 / 连续3次 Ping 超时 / cgroup OOM

    Draining --> Stopping: 在途控制结束或达 Deadline (未决标 Indeterminate)
    Stopping --> Stopped: Shutdown RPC -> 3s宽限 -> SIGTERM(2s) -> SIGKILL + cgroup.kill + unlink(.sock)
    Stopped --> [*]

    Crashed --> BackoffWait: 5分钟滑窗内崩溃 < 5次 (指数退避 1s/2s/5s/10s/30s ±20%抖动)
    Crashed --> CircuitOpen: 5分钟内连崩 >= 5次 (熔断止暴 + 点位标 Stale + 指标告警)
    BackoffWait --> Starting: 退避到期自动拉起并重放拓扑 (严禁重放已发物理控制!)
    CircuitOpen --> Starting: 管理员手动恢复或热升新版本
```

#### 2. 策略 A：TCP / 北向插件 — Make-Before-Break 蓝绿无缝热升级（零业务中断）

当 `manifest.toml` 声明 `exclusive_hardware = false`（适用于所有网络协议驱动与北向插件）时，先完全启动并就绪 `v2`，再原子切换路由并优雅下线 `v1`：

```mermaid
sequenceDiagram
    autonumber
    participant Ops as 运维升级 (v1 -> v2)
    participant Sup as PluginSupervisor
    participant V1 as 插件进程 v1 (Active, epoch=10)
    participant V2 as 插件进程 v2 (新建独立 cgroup)
    participant Core as ChannelStateStore / Forwarder

    Ops->>Sup: 上传 v2.ngpkg（Ed25519 验签 + SHA-256 通过）
    Note over V1,Core: v1 持续正常采集/上报，工业现场零中断
    Sup->>V2: 1. 拉起 v2 + FD 3 Handshake + ValidateConfig(全量关联通道)
    alt v2 启动失败或配置预检不通过
        Sup->>V2: SIGKILL + cgroup.kill 清理 v2
        Sup-->>Ops: 返回 422/500（v1 原封不动继续运行）
    else v2 预检通过
        Sup->>V2: 2. NegotiateDataPlane(新 memfd/UDS) + ConfigureChannel(epoch=11) + ActivateChannel
        V2-->>Sup: 3. ConnectionState = Connected（在超时窗如 10s 内连通就绪）
        Sup->>Core: 4. 原子替换 Arc<dyn ChannelRuntimeHandle> (epoch 10 -> 11，立撤 v1 写权)
        Note over V2,Core: v2 无缝接管全量采集与控制，0ms 业务黑洞！
        Sup->>V1: 5. StopChannel(drain_deadline) -> Shutdown RPC -> 等待退出 -> munmap + unlink(v1.sock)
        Sup-->>Ops: 200 OK（零中断升级完成）
    end
```

#### 3. 策略 B：独占串口 / RS-485 硬件驱动 — Break-Before-Make 热待命切换 + 失败毫秒级回切

当 `manifest.toml` 声明 `exclusive_hardware = true`（如独占 `/dev/ttyUSB0`、独占工业串口卡）时，`v1` 与 `v2` 不能同时打开同一物理端口。通过**“v2 离线预热 → v1 仅释放硬件句柄保持进程热待命 → v2 瞬时接管 → 失败毫秒级回切 v1”**，将业务中断压至 **~50–150 ms** 且保证回滚零风险：

```mermaid
sequenceDiagram
    autonumber
    participant Ops as 运维升级 (v1 -> v2)
    participant Sup as PluginSupervisor
    participant V1 as 串口插件 v1 (持有 /dev/ttyUSB0)
    participant V2 as 串口插件 v2 (热预热)

    Ops->>Sup: 上传 v2.ngpkg (exclusive_hardware = true)
    Sup->>V2: 1. 预热期：拉起 v2 + Handshake + NegotiateDataPlane + ValidateConfig + ConfigureChannel (不打开串口!)
    Note over V1: 整个耗时数秒的进程启动与 C SDK 初始化期间，v1 持续轮询 RS-485，零中断！
    Sup->>V1: 2. 切换窗开启：ReleaseHardware(channel_id, drain_timeout_ms) 结束当前帧并 close(/dev/ttyUSB0)
    V1-->>Sup: 3. HardwareReleased (进程与编译态保持热待命，耗时 ~20-50ms)
    Sup->>V2: 4. 瞬时接管：ActivateChannel(channel_id, session_epoch=11)
    alt v2 成功打开串口并进入 Connected
        V2-->>Sup: Connected (总中断窗仅 ~50-150ms)
        Sup->>V1: 5a. StopChannel + Shutdown -> OS 100% 回收 v1 内存与 cgroup
        Sup-->>Ops: 200 OK（极短中断升级成功）
    else v2 打开串口失败 / 崩溃 / 超时
        Sup->>V2: 立即 SIGKILL + cgroup.kill 确保 OS 强制释放串口锁
        Sup->>V1: 5b. 毫秒级回切：ActivateChannel(channel_id, session_epoch=12)
        V1-->>Sup: Connected (热待命 v1 在 ~20ms 内重开串口恢复采集!)
        Sup-->>Ops: 返回 502 升级失败且已自动回滚至 v1
    end
```

#### 4. 真热卸载与崩溃自愈物理控制安全红线

- **真热卸载（彻底终结 `ManuallyDrop<Library>` 永久内存驻留）**：递增通道 `config_epoch` 同步封禁旧数据写入 → `StopChannel(drain_timeout_ms)` 等待在途控制结束或到达绝对 deadline → `Shutdown(grace_timeout_ms = 3000)` → 超时发 `SIGTERM`（等 `2s`）→ 仍未退出则 `SIGKILL` + 写入子 cgroup `cgroup.kill = 1` 连根清剿全部孙进程 → `munmap` 释放 `memfd` + `unlink(.sock)` + `rmdir(cgroup)` → **OS 100% 物理回收全部内存、线程与硬件 FD**。
- **看门狗双通道探测与物理控制绝对红线**：
  - OS `waitpid` 异步监听实现 `< 1 ms` 感知崩溃（并检查 cgroup `memory.events` 的 `oom_kill` 精确标注是否触发内存上限 OOM）；每 `5s` 发起 `Ping`（`2s` 超时，连败 3 次判假活强杀）；
  - **绝对安全红线**：若崩溃发生时存在已通过 `ControlHostFrame.phase_grant(OPERATE, granted=true)` 落盘授权但尚未返回终态的物理控制指令，宿主**严禁向重启后的插件自动重放该指令**，必须强制标记为 `Indeterminate` 交由现场运维人工核实！

---

## 第 6 章：零返工 7 阶段施工映射（`Stage 1`–`Stage 6`）与独立验收标准

为确保跨越 **32 个 Crate**（含独立 proc-macro 第 32 Crate `ng-gateway-macros`）、10 个南向驱动、4 个北向插件与外部 gRPC-UDS+`memfd` 插件系统的破坏式重构平稳推进、**写一次零返工（Write Once, Zero Rework）**且每个原子会话（Green PR）均可独立编译与独立验收，本文档全部交付严格对齐总纲（[文档 00](00-master-redesign-plan.md)）的 **v4.0 零返工 7 阶段路线图（`Stage 0` → `Stage 6`，原子会话 `S0.1`–`S6.1`）**。

> **独立验收纪律与现网应急边界（严守 `AGENTS.md` 与 `docs/architecture/versions-and-digests.md`）**：
> - 所有验收预期独立于待验实现构造（`tools/test-peers/` 7 大真实协议对端 / 独立抓取帧对比 / 故障注入探针 / Miri & Loom 内存模型校验），严禁用同一计算自证或放宽阈值通过测试；开发机 Cargo 并行度不超过 `-j 2`。
> - 若现网 `0.4.x` 站点需立即对 Modbus `8N1`/OPC UA 坏点/RS-485 断表或 `/probe` 权限应急止血，应从 `main` 独立拉出可选 **`hotfix/0.4.x`**，绝不在 `refactor/v1` 主干中为即将删除的旧驱动/FFI 做重复修复。

### 6.1 `Stage 1`–`Stage 6` 原子会话施工映射总表

| 阶段 / 会话 | 并行轨道与阶段目标 | 核心施工任务与精确 Crate 清单 | 退出门禁（独立验收硬门槛） |
| :---: | :--- | :--- | :--- |
| **`Stage 1`**<br/>*(`S1.3`)* | **Track B · 密码学 Fork 清退与弱加密淘汰**<br/>消除历史密码学债并解锁下游 OPC UA/DNP3 升级 | 1. 物理删除 `third-party/{aws-lc-rs,pkcs5,scrypt}` 3 个密码学本地 Fork，升级上游 `aws-lc-rs >= 1.20.0`；<br>2. 同步改造 `async-opcua-crypto/src/rsa_key.rs:304` + `tests/authentication.rs` + `opcua/trust.rs`（保留 `SecurityPolicy` 枚举变体用于配置反序列化兼容，但**运行期一律显式拒绝 `Basic128Rsa15`**）；<br>3. 同步清理 `sfio-rustls-config/Cargo.toml` 双硬路径与 `dnp3/Cargo.toml:141` *(前序 `S1.1` 已先将 7 大协议对端提取至 `tools/test-peers/`)* | • `aws-lc-rs >= 1.20.0` 下全工作区 `cargo check --all-targets -j 2` 通过；<br>• 单元测试断言连接或协商 `Basic128Rsa15` 端点 100% 明确拒绝；<br>• 达成 **M1 Gate**（7 对端可独立构建、PR CI ≤ 10m） |
| **`Stage 2`**<br/>*(`S2.1`, `S2.2–S2.3`, `S2.4`, `S2.6–S2.7`, `S2.9`)* | **双轨并行 · 外围协议 Fork 清退 + 直上 Rust 2024 新 SPI/宏/离线工具地基**<br/>在驱动迁移与存储重写前先定型终态 L0/L1 契约，杜绝返工 | 1. **`S2.1`（Track A）**：撤 `third-party/jmespath`，北向 `mapped_json` 升级至 **`jaq-core 3.1.2 + jaq-std 3.0.4 + jaq-json 2.0.3`**（真实 3.x `JustLut` API + 编译期禁用 `while`/`until`/`repeat`/`recurse`/`def` 杜绝递归 DoS 死循环）；<br>2. **`S2.2–S2.3`（Track A）**：`dnp3` 零破坏切官方 `sfio-rustls-config 0.4.0`；剥离 `third-party/pulsar` 与 `third-party/rust-ethernet-ip` 对 `ByteBudget` 反向依赖并落盘 `third-party/PATCH_MANIFEST.toml`；<br>3. **`S2.4`（Track A）**：OPC UA 回归上游 **`async-opcua 0.20.1`**，一次物理删除 7 个外围 OPC UA Fork，3 核心薄 Fork 剥离 `ByteBudget`；同步落地 **`CreateMonitoredItems` 单坏点局部失败降级** 与 **无安全端点不强制只读**；<br>4. **`S2.6`（Track B1 · Rust 2024）**：新建 `crates/ng-gateway-types`（强类型 ID/逻辑 `Uid`/`Patch<T>`/`DeadbandConfig`/唯一纯串 `EncryptedSecret`）+ 独立第 32 Crate **`crates/ng-gateway-macros`**（`#[derive(DriverMetadata)]` + `#[metadata(secret)]` 编译期 `EncryptedSecret` 断言，支持数组通配指针 `/users/*/password` 与逻辑 `uid` AAD + 位域宏）；<br>5. **`S2.7`（Track B1 · Rust 2024）**：新建 **`crates/ng-gateway-spi`**（RPITIT `+ Send` `SouthwardDriver`/`NorthwardPlugin` 含独占硬件热切换三件套 `resource_exclusivity()`/`suspend_transport()`/`resume_transport()` + `dyn` `ChannelRuntimeHandle`/`NorthwardRuntimeHandle` + **`MonomorphizedDriverRunner<D>`** 保持 `ng-gateway-core` 零驱动依赖 + **P2 全部 7 项挂点** `DeliveryMeta`/`NorthwardSendError::is_retryable()`/`ReplyEnvelope`/`on_topology_birth_death`/`UplinkEncoder`/`#[async_trait] OutboxBuffer`/`DeliveryPolicyMode` + `transport`/`pki`/`northward-codec` 三可选特性含 `TcpTransport`/`GuardedIo<T>`/`HalfDuplexBus<F>`/`PipelinedMux<TxId>`/`TappedStream<T>`(`WireTapSlot`)），彻底剥离 Excel 至 `ng-gateway-web`；<br>6. **`S2.9`（Track B3 · Rust 2024）**：独立新建离线 CLI **`crates/ng-iec61850-lint`**，完整迁入 `ng-gateway-xsd`（764 KiB SCL + 256 KiB NSD XSD）与 **11.5k NSD 编译器** | • `jaq-core 3.1.2` DirectPath、复杂 jq 表达式与恶意死循环反例（`while(true;.)`/`until(false;.)`/`def f: f; f` 编译期拒收）100% 通过，`deny.toml` 禁 `jmespath`；<br>• OPC UA 100 点含 5 个不存在 NodeId 时其余 95 点 100% 稳定订阅且 5 坏点标 `Invalid`，无安全端点可正常读写；7 个外围 OPC UA Fork 物理清零；<br>• `ng-gateway-types`、`ng-gateway-macros`（`trybuild`）、`ng-gateway-spi`（`cargo hack check` 全 feature 组合）零 `unwrap`/`expect` 全绿；<br>• `ng-iec61850-lint` 对真实 `.icd/.scd/.cid` 及标准 IEC NSD 套件产出完整正反例与审厂报告 |
| **`Stage 3`**<br/>*(`S3.3–S3.5`)* | **三路并行 · 14 内置驱动/插件全面静态化、协议深度修复与 IEC 61850 去 XSD/`libpcap`**<br/>全部切换纯 `rlib`、`#[derive(DriverMetadata)]` 与死区/心跳，完成协议级 P0/P1 根治 | 1. **`S3.3`（Track C · 南向驱动组 1：Modbus / S7 / MC / EtherNet/IP / DNP3）**：5 驱动全部静态化至 `ng-gateway-spi` + `#[derive(DriverMetadata)]`（删手写 `metadata.rs`）+ 独占硬件热切换三件套 + 死区/心跳；**Modbus** 放开 RTU `8N1` 与准确 T3.5、剥离 `String`/`Binary` 与 `word_order`（修 `CDAB`）、补 `TCP_NODELAY`、清理 Coils 过严填充检查、RS-485 共享总线隔离、`PipelinedMux` 真并发、`RTU-over-TCP`、`0x02` 二分降级、0 堆分配 `execute_group`；**MC** 4E 切 `PipelinedMux` 真并发；**S7** 推广 `num_enum` 消灭 51 处裸 hex；**EtherNet/IP** 开启 `continue_on_error: true` 禁单 Tag 拆池 + 4002B Large Forward Open 自适应降级；**DNP3** 修复 TCP 漏传 `connect_timeout_ms` + RS-485 多从站 + 真实 `StateListener`；<br>2. **`S3.4`（Track D · 南向驱动组 2：IEC 61850 / IEC 104 / OPC UA / DL/T 645 / CJ/T 188）**：5 驱动全部静态化 + `#[derive(DriverMetadata)]`；**IEC 61850** 彻底删除主网关运行时 XSD/NSD 依赖与启动 18 次自 fork 探针，`ng-proto-iec61850` 实现 `Shape::from_declared()`（IEC 8-1 表 12/15）与**纯 SCL GOOSE**（`publisher_mac` 可选、MMS 校准可选），对接 `S3.1` 独立 SQLite 表 `iec61850_channel_binding`（`report_source`/`goose_source`），Linux GOOSE 切换**纯 Rust `AF_PACKET`**（`protocol=0` 先装含 `SKF_AD_PKTTYPE`/`SKF_AD_VLAN_TAG_PRESENT`/`0x8100`/`0x88A8` 的 BPF 再 `bind` + `PACKET_AUXDATA` `tp_vlan_tpid` 校验 + Wire Tap 重插 4B VLAN 头 + `AlignedCmsgBuf` + `AsyncFd`），彻底移除 `libpcap0.8-dev`，拆分 2,996 LOC `session/mod.rs`；**OPC UA** 接入 `0.20.1` + 非标量支持；**DL/T 645 & CJ/T 188** 实现单表超时/尾噪不毁串口句柄（RS-485 共享总线隔离）并补齐 CJ/T 188 `0x04/0xA017` 阀门控制与校时；<br>3. **`S3.5`（Track B 接 `S3.2` · 4 内置北向插件）**：4 插件全部静态化 + `#[derive(DriverMetadata)]` + 保留完整 15 字段语义载荷；**ThingsBoard** Checkpoint 剥离主库至 `S3.2` 落地的 `mqtt_checkpoint.bin`（`AutoResetCleanSession` 自愈）+ 零拷贝 `TelemetryChunker` + 静态 Topic + 拆 `session/mod.rs` + 删虚假 `protobuf` 选项；**Kafka** 统一 `trait KafkaTransportBackend` 解耦 `config.rs`；**Pulsar** 静态化接入；**OPC UA Server** 补齐 Username/Password（`/users/*/password` 密文）& X.509 认证（保留无安全端点可读写配置） | • **M2 Gate**：14 内置驱动/插件 100% 纯 `rlib` 静态编译通过，手写 `metadata.rs`（9,873 LOC）与驱动内重复 `write_guard.rs` 归零；<br>• 模拟器实测 Modbus `9600-8N1` 与 `CDAB` 字符串 `"ABCD1234"` 100% 读写准确，Modbus TCP 并发吞吐提升 `>= 4×`，EtherNet/IP 4002B 单包 Tag 数提升 `>= 6×`；<br>• RS-485 仿真 16 块电表拔掉 2 块，其余 14 块连续 30 分钟 0 断连；<br>• 零 `.nsd` 仅导入 `.cid/.scd` 30 秒完成纯 SCL GOOSE 建点与 4 种 VLAN/硬件剥离帧收包（`PACKET_OUTGOING` 0 回环、Wire Tap 完整保留 `VID`/`PCP`），`ldd` 验证 **0 `libpcap`**、启动 `strace -f` 验证子进程 fork = **0**；<br>• ThingsBoard 50 msg/s 下主库 `SqliteWriter` 写入 = **0**，人为截断 `mqtt_checkpoint.bin` 自动隔离自愈 |
| **`Stage 4`**<br/>*(`S4.4`，衔接 `S4.1–S4.2` & `S4.5`)* | **组合根静态装配与彻底清零 35k FFI**<br/>锁死 `ng-gateway-core` 零具体驱动依赖并物理铲除 C ABI v5 动态库胶水 | 1. **`S4.4`（Track B）**：建成最终组合根 **`crates/ng-gateway-bin`**（合并 `app`+`bin`），按 **4 档 Cargo Feature 裁剪矩阵（`full`/`factory`/`power`/`metering-lite`）**静态装配全部 14 内置驱动/插件，共享单一多线程 Tokio Runtime；**物理删除** 35k `native` C ABI v5 FFI（`ng-gateway-sdk/src/ffi/` 19.2k、`ng-gateway-native/` 10.7k、`docs/architecture/native-abi.md`）；<br>2. *(并行衔接 `S4.1–S4.2`)*：在 `SoA + Seqlock` 写路径集成 `DeadbandConfig` + `ReportIntervalConfig` + `DeferredDirtyWheel`，落位 P2 `OutboxBuffer`/`is_replay` 挂点；`S4.3` 同步废除 `retained_driver_fields`，`S4.5` 同步收紧 `/api/v1/{drivers,plugins}/{probe,install}` 权限至严格仅 `SYSTEM_ADMIN` | • `cargo tree -p ng-gateway-core` 断言 **0 个具体驱动/插件依赖**；<br>• 全仓搜索 `libloading` / `retained_driver_fields` 命中数 = **0**（`S4.7` 达成 **M3 Gate** 后 `ByteBudget` 亦全仓归零）；<br>• 4 个裁剪 Profile（`full`/`factory`/`power`/`metering-lite`）均可独立编译，RSS 实降 `>= 40%`；<br>• `cargo +nightly miri test` 通过 `SoA + Seqlock` 与死区全边界测试（含 `NaN`/`±Inf`/零跨度/质量跳变穿透） |
| **`Stage 5`**<br/>*(`S5.1–S5.2`)* | **Track A · 唯一公开 SDK + `ExternalGrpcHost` Phase 1 双轨外部插件全套落地**<br/>发布 `.proto` 与 `ng-gateway-plugin-sdk`，完成双轨高速数据面、Landlock/cgroup v2 与热升级生产验收 | 1. **`S5.1`**：冻结并发布 `proto/ng/gateway/plugin/v1/*.proto`（含 Wire Tap `PluginControl` 统一 `.proto`，BSR + GitHub Release）与唯一公开 Crate **`crates/ng-gateway-plugin-sdk`**（`publish = true`, `version = "0.1.0"`, `tonic 0.14.11`+`tonic-prost`, `0` 私有依赖、`0` 个 `=` 锁死），落盘 `crates/ng-gateway-plugin-sdk/AGENTS.md` + `release-sdk.yml` + `buf breaking` + `cargo-semver-checks`；<br>2. **`S5.2`**：宿主 `ng-gateway-core::external` 完整实现 **`ExternalGrpcHost` Phase 1 双轨数据面** —— 轨道 1 微批双向流（`point_slot: u32` + `BatchCredit`）+ 轨道 2 Linux 匿名 `socketpair` FD 4 移交 `memfd_create` + `F_SEAL_*` + `fstat` 核验 + `SCM_RIGHTS(MSG_CMSG_CLOEXEC)` + 宿主私有 `local_tail` & `[AtomicU64; 8]` 原子读槽 + 双侧对称 `fence(SeqCst)` `eventfd`（非 Linux 自动降级至轨道 1）；<br>3. 实现 `.ngpkg`（`tar.zst` + Ed25519 `strict`/`allow_unsigned` 验签）零执行 `/probe` + `pre_exec` **Landlock LSM + `close_range`** + cgroup v2 `<svc_cg>/host/` 叶节点自迁移（`Delegate=memory cpu pids`）+ `SharedByType`/`DedicatedChannel` + `Make-Before-Break`/`Break-Before-Make` 双策略热升级、真热卸载、看门狗自愈与 `SetWireTap`/`StreamTapFrames` 抓包透传；<br>4. 提供 2 个官方参考外部插件（Rust 南向高频 `shm_spsc_v1` + Go 跨语言 `grpc_stream_v1`） | • `cargo package --list` 洁净，`buf breaking` & `cargo-semver-checks` 通过；<br>• **安全反例验收**：篡改 `.ngpkg` 或未签名包在 `strict` 模式下 100% 拒收；恶意插件尝试 `open("/var/lib/ng-gateway/secrets/master.key")` 或 `connect("/run/ng-netd/api.sock")` 均遭 Landlock 返 `EACCES`；`ftruncate(memfd, 0)` 返 `EPERM`、篡改 `write_head` 越界被 `pending <= local_capacity` 立即熔断踢出（0 `SIGBUS`/0 UB）；`RawRingRegion` 通过 `miri` + `loom`；Debian 12 systemd 252 下验证 cgroup v2 子目录零 `EBUSY`/`ENOENT`/`EROFS`；<br>• **性能与混沌验收**：轨道 1 `>= 250k pts/s`（p99 `< 200 µs`），Linux 轨道 2 `memfd` SPSC `>= 5M msg/s`（p99 `< 1 µs`），macOS 自动降级零报错；TCP 蓝绿升级 0 丢点，`socat` 独占串口升级中断 `< 150 ms` 且注入 v2 崩溃 `< 100 ms` 回切 v1；插件 OOM 零波及宿主；卸载后进程/FD/`memfd` 100% 归零；`SetWireTap` PcapNG 在 Wireshark 零畸形包 |
| **`Stage 6`**<br/>*(`S6.1`)* | **7 大协议对端 Nightly 互操作、薄 Fork 上游收口与 GA 发布** | 1. 激活 `tools/test-peers/` 7 大真实 C/协议对端（含 EtherNet/IP、`open62541` `subscription.c`、`VirtualMelsecR`、`libiec61850`+`mbedtls` 等）全量 Nightly 互操作门禁与 72h RK3588J-RT 硬件 Soak；<br>2. 追踪 6 个薄协议 Fork 上游 PR 收口（6 个月窗口；若上游 CIP 补丁到期未合入则按预案正式收编，终态仅留豁免 `third-party/dnp3`）；<br>3. 完成 `refactor/v1` → `main` 合入与 **`v1.0.0`** + **`plugin-sdk-v0.1.0`** GA 正式发布 | • **M4 Gate**：7 大真实协议对端 Nightly 全绿 + 72h Soak 零泄露 + `v1.0.0` & `plugin-sdk-v0.1.0` 签名/SBOM 全链路验收通过 |

---

### 6.2 全维度独立验收指标总览（Merge Gate）

| 验收维度 | 量化硬指标 | 独立验证手段 |
| :--- | :--- | :--- |
| **代码减负与依赖净化** | 驱动/插件 FFI 胶水 `0` 行；手写 `metadata.rs` `0` 行（宏派生替代 9,873 行）；`ng-gateway-spi` 零 Excel 依赖；Linux 产物零 `libpcap` 链接 | `cargo tree` 依赖禁入断言 + `ldd` 检查 + `cargo deny check` |
| **内存与并发安全性** | 生产代码 `unwrap()`/`expect()` = `0`；`SoA + Seqlock` 与死区 `0` 行 `unsafe`；外部 `memfd` 三枚封条（`SHRINK`/`GROW`/`SEAL`）100% 强制校验 | `clippy` Workspace lints + `cargo miri test` + `ftruncate` 攻击反例测试 |
| **工业现场互操作** | Modbus `8N1`/`CDAB` 字符串/`RTU-over-TCP`/`0x02` 二分降级、OPC UA 坏点隔离、RS-485 断表隔离、EtherNet/IP 4002B、DNP3 多从站、CJ/T 188 开关阀、纯 SCL GOOSE 全数通过 | 独立第三方协议模拟器（`pymodbus` / `open62541` / `libiec61850` / 虚拟串口总线 / Linux `veth` GOOSE 发包器）E2E 测试 |
| **数据面吞吐与延迟** | 静态内置端到端 `>= 250k pts/s`（4C ARM64）；外部插件轨道 1 `>= 200k pts/s`（`< 150 µs/批`）；Linux 外部插件轨道 2 `memfd` SPSC `>= 5M msg/s`（`< 1 µs`）；Wire Tap 关态性能损耗 `< 0.5%` | 独立压测夹具对比基准（`criterion` + 多核端到端吞吐压测） |
| **安全与凭据完整性** | 全配置敏感凭据 SQLite 落盘 100% 为 `EncryptedSecret` 密文；REST 读取 100% 返回 `"********"`；物理控制 `OperateSent` 后插件崩溃 100% 标 `Indeterminate` 且绝不重放 | 直接只读扫描 SQLite 文件明文 grep = `0`；控制注入 `SIGKILL` 混沌测试 |
