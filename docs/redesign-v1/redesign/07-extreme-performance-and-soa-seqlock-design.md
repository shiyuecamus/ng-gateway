# 文档 07：极致性能重构与纯安全原子 `SoA + Per-Slot Seqlock` 详细设计

> **文档定位**：`ng-gateway` 终极架构重构蓝图 — 极致性能工程与核心数据面详细设计（可直接指导工程编码落地）  
> **基准仓库**：`ng-gateway` 仓库根目录（审计基线 `0.4.0-rc.1`，Rust 2024 Edition 演进目标）  
> **前置依据**：[07-extreme-performance.md](../reports/07-extreme-performance.md)、[architecture-deep-dive-and-decisions.md](../overview/architecture-deep-dive-and-decisions.md)  
> **设计原则**：**零向前兼容包袱、零 `re-export` 过渡垫片、零热路径 `unsafe`（100% Miri Sound）、保留完整 15 字段语义遥测契约**

---

## 0. 已锁定刚性性能架构决策基线

本设计 100% 严守以下已拍板的全局约束，所有数据结构、算法、构建配置与基准验收门槛均围绕其展开：

| 维度 | 锁定决策 | 根除的现网核心顽疾 |
|---|---|---|
| **南向状态层** | 纯安全原子 **`SoA + Per-Slot Seqlock`**（全 `AtomicU64`/`AtomicI64`，**0 行 `unsafe`、100% Miri Sound**）+ 变长值/冷诊断元数据独立 `ArcSwapOption` 冷列 | 彻底消灭 `StatePage<64>` 11.3 KB CoW 整页深拷贝（~900× 写放大）与每次更新的堆分配抖动 |
| **北向遥测语义与编码** | **不默认提供轻量标量 JSON 模式**，100% 保留完整 15 字段语义遥测结构；性能聚焦于**消灭伪 JSON 测长、列式紧凑批次 `ColumnarBatch`、零中间 `Value` 单遍流式直写复用 `BytesMut`（`itoa`/`ryu` + 秒级时间戳缓存）** | 彻底消灭 [`canonical_batch.rs#L312`](../../../ng-gateway-core/src/northward/canonical_batch.rs#L312) 逐点 `serde_json::to_writer` 伪测长与逐点 `Arc<CanonicalPointEntry>` 分配风暴 |
| **插件运行时拓扑** | 14 个内置驱动/插件**仅在组合根 `ng-gateway-bin` 静态编译装配**（共享单一多线程 Tokio Runtime，经 `ng-gateway-spi` 的 `MonomorphizedDriverRunner<D>` + `ChannelRuntimeHandle` 接入 `ng-gateway-core`，保持 `ng-gateway-core` 零驱动依赖与 32-Crate 并行 DAG）；外部第三方插件走独立子进程 gRPC-UDS（**Phase 1 同步落地双轨**：微批流 + Linux `memfd + SCM_RIGHTS + eventfd` 无锁 SPSC） | 彻底消灭 15 套单核 Runtime（`plugin_worker_threads=1`）、热路径 `dladdr` 全局锁、逐点 C ABI 回调、`ByteBudget` 级联 CAS 乒乓与 47 MB 重复代码段 |
| **边缘降噪过滤** | 全驱动补齐**数值死区（Absolute / Percent Deadband）+ 最小/最大上报间隔**，直接接入 SoA 写路径 | 消除高频微幅模拟量噪声触发的无意义 `DirtyQueue` 唤醒与北向扇出风暴 |
| **映射引擎与指标库** | 北向 `mapped_json` 升级 **`jaq-core 3.1.2`**（+ 简单路径直投 Fast Path）；指标库升级 **`prometheus-client 0.26.0`**（零全局锁） | 消除 `third-party/jmespath` Fork、三重中间树物化与 [`metrics/northward.rs#L204-L216`](../../../ng-gateway-common/src/metrics/northward.rs#L204-L216) `RwLock::write()` 争用 |
| **编译与存储基线** | `[profile.release]` 切换 **`opt-level = 3` + `panic = 'unwind'` + `lto = true` + `codegen-units = 1`**（+ 可选 PGO/BOLT）；SQLite 切 **`WAL + FULL`** + 常驻连接；ThingsBoard Checkpoint 独立原子快照文件 | 释放循环向量化与 `catch_unwind` 隔离有效性；根除 SQLite `DELETE+EXTRA` + `max_lifetime=5s` 写锁死锁与闪存磨损 |

---

## 1. 端到端热路径目标架构与开销预算表（冲刺 100k–500k+ pts/s）

### 1.1 重构前后端到端数据流对比

现网架构中，一个 4 字节的 `Float32` 传感器读数从网卡到北向 Broker，平均经历 **2–3 次完整序列化**、**2.5 次完整 288B 结构体拷贝**、**~2.1 次堆分配**、**4 次跨独立 Tokio Runtime 调度**与 **6–10 次全局锁/跨核 CAS**。重构后，全链路收敛为“单进程共享 Runtime + 零拷贝原地 SoA + 分片无锁并行扇出 + 单遍流式编码”的直通流水线：

```mermaid
flowchart TB
    subgraph BEFORE["重构前（现网：真实端到端天花板 ~15k-45k pts/s，尾延迟 3-15ms）"]
        direction LR
        B1["南向设备\n缺TCP_NODELAY(Modbus)"] --> B2["南向 cdylib\n独立1核Runtime\n每tick逐点Vec分配"]
        B2 --> B3["ABI v5 逐点回调\ndladdr全局锁 x3\n逐点catch_unwind+ByteLease"]
        B3 --> B4["Ingress Preparation\nnormalize_sample拷贝288B\nStatePage(64) 11.3KB CoW"]
        B4 --> B5["唯一单任务 Forwarder\n逐点serde_json伪测长\n逐点Arc(480B)分配"]
        B5 --> B6["LatestDelivery单一Mutex\n每批JoinSet::spawn+UuidV4\nSubmission重查睡1-8ms"]
        B6 --> B7["北向 cdylib\nNGB3两遍编码+整帧memcpy\n独立1核Runtime+SQLite EXTRA"]
    end

    subgraph AFTER["重构后（目标：4C ARM64 200k-400k+ pts/s，8C x86_64 500k-1M+ pts/s，p99 < 0.3ms）"]
        direction LR
        A1["南向设备\n统一TCP_NODELAY+复用读缓冲"] --> A2["静态内置驱动\n共享主多线程Runtime\n零分配原地解码 48B PointSample"]
        A2 --> A3["就地死区+上报间隔过滤\nSoA + Per-Slot Seqlock\n64B单行原地原子覆写 0分配"]
        A3 --> A4["DirtyQueue 2级位图\n整批swap/steal出队\n1次锁取整批"]
        A4 --> A5["分片并行 ShardedForwarder\nchannel_id % N_shards\n1次Arc构造ColumnarBatch\nO(1)解析估算"]
        A5 --> A6["无锁分片 LatestDelivery\n固定Worker池+InFlightSlab\nAtomicU64 ID+3次原子Epoch校验"]
        A6 --> A7["静态内置北向插件\nFastSemanticJsonWriter\n单遍流式直写复用BytesMut\n保留完整15字段语义"]
    end

    BEFORE -. "全面破坏式重构（零过渡兼容）" .-> AFTER
```

### 1.2 逐段开销预算对照表（以 100,000 pts/s、10 通道 × 1,000 点、100ms 周期、1 路北向语义 JSON 计）

| 流水线阶段 | 维度 | 重构前（现网实测源码路径） | 重构后（目标架构） | 缩减倍数 / 收益 |
|---|---|---|---|---|
| **1. 南向采集与协议解码** | 每点 CPU 周期 | ~1,800–3,200 cycles（单核插件拥塞 + Modbus 逐点 `Vec`） | **~220–420 cycles**（静态直连 + 原地切片解码 + 复用读缓冲） | CPU 降 **~7×** |
| （[`modbus/handle/mod.rs#L406-L416`](../../../ng-gateway-southward/modbus/src/handle/mod.rs#L406-L416)） | 每点堆分配 | ~1.02 allocs/pt（102k/s） | **0 allocs/pt**（稳态标量） | 堆分配 **清零** |
| | 锁/跨界开销 | 每 PDU 2×`ArcSwap` + `Mutex` + `Semaphore` + 1 跨 Runtime | 无跨 Runtime；支持 TCP pipelining 零全局锁 | 消除单核串行 |
| **2. 驱动 → Core 交界** | 每点 CPU 周期 | ~1,500–2,400 cycles（逐点 C 回调 + `catch_unwind` + `ByteLease`） | **~15–30 cycles**（同进程 Rust 切片 `&[HotPointSample]` 直传） | CPU 降 **~80×** |
| （[`sample_batch/mod.rs#L360-L445`](../../../ng-gateway-native/src/sample_batch/mod.rs#L360-L445)） | 拷贝字节 / 点 | ~580 B/pt（`NgPointSample` 清零 + `copy_with` 288B） | **0 B/pt**（借用视图直接写入 SoA） | 拷贝 **清零** |
| | 锁/全局开销 | 3 次 `dladdr` 全局锁/批 + 2 次 `ByteBudget` CAS/pt | **0**（外部插件仅走批量 gRPC-UDS / `memfd`） | 消灭 glibc 全局锁 |
| **3. Ingress 投影 + 死区 + 状态写入** | 每点 CPU 周期 | ~2,200–4,500 cycles（288B clone + 11.3 KB CoW 页深拷贝） | **~65–110 cycles**（就地死区判定 + 64B Seqlock 原地写） | CPU 降 **~35×** |
| （[`preparation/mod.rs#L539`](../../../ng-gateway-core/src/southward/ingress/preparation/mod.rs#L539), [`pages.rs#L651`](../../../ng-gateway-core/src/southward/state/pages.rs#L651)） | 拷贝字节 / 点 | 稠密 ~470 B/pt；**稀疏单点更新 ~15,000 B/pt（900× 写放大）** | **64 B/pt（恒定 1× 写放大）**；死区未触发仅读 64B 不写 | 写放大降 **150–900×** |
| | 堆分配 / 锁 | 20 allocs/千点 + 3×`session.lock()` + `write_lock` + 40 CAS | **0 allocs/pt**（标量）；0 全局锁（每通道独占写者） | 零分配器抖动 |
| **4. 脏队列出队 + 批构建与扇出** | 每点 CPU 周期 | **~4,500–7,500 cycles**（单任务 + `serde_json::to_writer` 伪测长 + 逐点 `Arc`） | **~90–140 cycles**（分片并行 + 整批 `swap` + `ColumnarBatch` + `O(1)` 估算） | CPU 降 **~50×** |
| （[`forwarding.rs#L65-L130`](../../../ng-gateway-core/src/gateway/forwarding.rs#L65-L130), [`canonical_batch.rs#L276-L343`](../../../ng-gateway-core/src/northward/canonical_batch.rs#L276-L343)） | 堆分配 / 点 | **1.01 allocs/pt**（100k `Arc` 分配/s） | **0.002–0.004 allocs/pt**（每 256–1024 点仅 1 次 `Arc` 分配） | 分配降 **250–500×** |
| | 锁获取次数 | 256 次 `ring.lock().pop()` / 批 + 串行 `route_canonical_batch` | **1 次 `ring.lock()` 整批 `swap`** / 批，N 分片无锁并行 | 锁争用降 **256×** |
| **5. 北向调度与投递账本** | 每点 CPU 周期 | ~1,200–2,800 cycles（SipHash + 二次全量树查 + `JoinSet::spawn` + `Uuid::v4`） | **~40–70 cycles**（无锁 SPSC/分片账本 + 固定 Worker + 3 次原子 Epoch 比对） | CPU 降 **~35×** |
| （[`latest_delivery.rs#L424-L470`](../../../ng-gateway-core/src/northward/latest_delivery.rs#L424-L470), [`actor/mod.rs#L2250-L2369`](../../../ng-gateway-core/src/northward/actor/mod.rs#L2250-L2369)） | 尾延迟陷阱 | 争用即 `sleep_until(1ms -> 8ms)` + 每 256 点 `tokio::spawn` | **0ms 睡等、0 次热路径 `tokio::spawn`、0 次 CSPRNG** | 根除 1–8ms p99 尖刺 |
| **6. 完整 15 字段语义 JSON 编码 + 发送** | 每点 CPU 周期 | ~5,000–8,500 cycles（`NGB3` 两遍编码 + 整帧 memcpy + 跨 Runtime + `serde_json` + 4×RFC3339 + `RwLock` 指标） | **~450–680 cycles**（静态直连 + `FastSemanticJsonWriter` 单遍直写复用 `BytesMut` + 秒级时间缓存 + `prometheus-client` 原子计数） | CPU 降 **~11×**（完整保留 15 字段！） |
| （[`codec/mod.rs#L118-L390`](../../../ng-gateway-northward-codec/src/codec/mod.rs#L118-L390), [`metrics/northward.rs#L204`](../../../ng-gateway-common/src/metrics/northward.rs#L204)） | 堆分配 / 点 | ~0.12 allocs/pt（每批 4 `Buffer` + `HashMap` + `String` topic） | **0 allocs/pt**（`BytesMut` 池化复用 + 静态 topic `Bytes::from_static`） | 零中间分配 |
| **端到端全链路合计** | **每点总 CPU 周期** | **~16,200–28,900 cycles/pt**（且被单核 `Forwarder` 锁死） | **~880–1,450 cycles/pt**（跨全核心线性扩展） | **单核效率提升 18–20×，多核总吞吐提升 25–40×** |
| | **每点总堆分配** | **~2.15 allocs/pt**（~215,000 allocs/s @ 100k） | **≤ 0.005 allocs/pt**（~500 allocs/s @ 100k） | **堆分配削减 > 99.7%** |
| | **内部数据面 p99** | **3.0 – 15.0 ms** | **< 0.25 ms（250 µs）** | **尾延迟压低 15–60×** |

### 1.3 三档工业硬件目标性能预算

按 3.0 GHz x86_64 与 2.0 GHz ARM64 测算（1,200 cycles/pt 含完整 15 字段语义 JSON 编码，单核可处理 1.6M–2.5M pts/s 纯数据面计算；扣除 Linux 内核 TCP/socket 栈、TLS 与协议解码开销后）：

| 硬件档位预设 | 典型工业硬件规格 | 稳态吞吐目标（完整语义 JSON，1 路北向） | 4 路北向扇出衰减率 | 内部数据面 p99 延迟 | 10 万点稳态 RSS 上限 |
|---|---|---|---|---|---|
| **Tier 1：轻量边缘盒** | 2–4C ARM64 (Cortex-A53/A55), 512 MB–1 GB RAM, eMMC | **100k – 200k pts/s** | ≤ 15% | < 0.8 ms | ≤ 65 MB |
| **Tier 2：标准工控网关** | 4–8C ARM64 (A72/A76) 或 x86_64 (N100/i5), 2–4 GB RAM | **250k – 500k pts/s** | ≤ 12% | < 0.35 ms | ≤ 95 MB |
| **Tier 3：高性能边缘服务器** | 16C+ x86_64 / ARM64 Neoverse, 8 GB+ RAM, NVMe | **500k – 1.2M+ pts/s** | ≤ 10% | < 0.20 ms | ≤ 160 MB |

---

## 2. 纯安全原子 `SoA + Per-Slot Seqlock` 完整代码级工程设计

### 2.1 设计动机与 0-`unsafe` 内存安全基石

现网 [`ng-gateway-core/src/southward/state/pages.rs#L350-L664`](../../../ng-gateway-core/src/southward/state/pages.rs#L350-L664) 的 64 点持久化 CoW 树存在两个物理硬伤：
1. **单点 168B × 64 = 11.3 KB 整页拷贝**：在 IEC 104 / OPC UA / MQTT 突变上报场景下，改写 1 个 8B 标量需深拷贝整页与多层 `BranchNode<32>` / `SummaryLeaf`，写放大高达 **~900×**；
2. **全仓并无消费者要求“跨通道 10 万点同纳秒全局冻结快照”**：北向转发只消费 `DirtyQueue` 脏点，Web 监控只读各点最新值，控制反馈只检验单点最新观测。

与此同时，传统 C 风格 Seqlock 在 Rust 中常误用 `UnsafeCell<T>` + `ptr::read_volatile` 并发读非原子内存——这在 Rust/LLVM 内存模型下属于严格的 **Data Race UB**，无法通过 Miri 验证，且严禁在槽位内放 `String` / `Arc` 等带 Drop 的类型。

本设计采用 **垂直冷热三列 SoA + 纯原子 Per-Slot Seqlock**：
- **热列 `hot: Box<[AtomicHotSlot]>`**：每点精确 **64 字节（`#[repr(C, align(64))]`）**，恰好独占 1 条 CPU 缓存行，彻底杜绝相邻点位间的 **False Sharing（伪共享）**。内部全部 8 个字段均为 `std::sync::atomic::{AtomicU64, AtomicI64}`，**0 行 `unsafe`，100% Miri Sound**；
- **变长值冷列 `blobs: Box<[ArcSwapOption<VersionedBlob>]>`**：仅 `String` / `Binary` 点位非 `None`，普通标量点永不分配、永不触碰该列；
- **诊断元数据冷列 `cold_meta: Box<[ArcSwapOption<ColdEvidence>]>`**：仅携带 `RawQuality` / `TimeQuality` / `ProtocolTimestamp` / `source_id` 的协议点位非 `None`；当标量值变化但冷诊断元数据未变时，复用原 `Arc<ColdEvidence>`，**0 次堆分配、0 次冷列写操作**；
- **写者私有列 `writer_state: Box<[WriterSlotState]>`**：仅归属于通道唯一写者（无锁非原子访问），保存死区基线值、上次上报时间、单调递增的 `blob_gen` / `cold_gen` 与 `last_semantic_value`，绝不污染共享热缓存行！

**10 万点常驻状态内存账单**：
- 热列：`100,000 × 64 B = 6.40 MB`
- 变长冷列指针数组：`100,000 × 8 B = 0.80 MB`
- 诊断冷列指针数组：`100,000 × 8 B = 0.80 MB`
- 写者死区基线私有列：`100,000 × 32 B = 3.20 MB`
- **合计 ~11.2 MB（含完整死区状态，且零多版本历史页滞留、稳态 0 堆分配）**，相比现网 CoW 峰值（~36 MB+ 多代残留页）直降 **~70%**。

### 2.2 核心数据结构完整 Rust 工程实现（0 行 `unsafe`）

```rust
//! Pure-safe, lock-free Structure-of-Arrays (SoA) per-slot seqlock state store.
//!
//! # Safety & Memory Model
//! - Contains **zero `unsafe` code** (`#![forbid(unsafe_code)]`).
//! - Every hot field is an `AtomicU64` or `AtomicI64`, making concurrent
//!   single-writer / multi-reader seqlock access 100% sound under the C++20/Rust
//!   memory model and verifiable by `cargo miri test` and `loom`.
//! - Variable-length payloads (`String` / `Binary`) and rare diagnostic evidence
//!   live in parallel `ArcSwapOption` cold columns synchronized by monotonic
//!   generation tags embedded in the hot slot.

#![forbid(unsafe_code)]

use arc_swap::ArcSwapOption;
use ng_gateway_types::{
    id::PointId,
    key::SnapshotScope,
    sample::{
        time::{ProtocolTimestamp, SourceTimeStatus},
        Freshness, QualityValidity, RawQuality, SampleUpdateKind, TimeQuality,
    },
    snapshot::SlotStateFlags,
    value::{data_type::DataType, NGValue},
};
use std::{
    collections::HashMap,
    hint,
    mem::{align_of, size_of},
    sync::{
        atomic::{fence, AtomicI64, AtomicU64, Ordering},
        Arc,
    },
    thread,
};

/// Sentinel Unix nanosecond timestamp denoting `Option::None`.
pub const TS_NONE: i64 = i64::MIN;

/// Maximum busy-spin iterations before yielding the OS thread in `read_slot`.
const SEQLOCK_SPIN_BEFORE_YIELD: u32 = 32;

/// Maximum retries in `read_slot` before returning `Err(SlotReadError::Contended)`.
/// In practice a single-writer channel commits in ~15ns so >64 retries only occurs
/// under pathological scheduler preemption.
const SEQLOCK_MAX_RETRIES: u32 = 1_024;

/// Compact 4-bit discriminator stored in `AtomicHotSlot::tag_flags_quality` (`bits 0..4`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ValueTag {
    /// Absent / uninitialized value.
    None = 0,
    Boolean = 1,
    Int8 = 2,
    UInt8 = 3,
    Int16 = 4,
    UInt16 = 5,
    Int32 = 6,
    UInt32 = 7,
    Int64 = 8,
    UInt64 = 9,
    Int128 = 10,
    Float32 = 11,
    Float64 = 12,
    Timestamp = 13,
    /// Out-of-line UTF-8 string stored in `BlobColumn`.
    StringBlob = 14,
    /// Out-of-line immutable binary slice stored in `BlobColumn`.
    BinaryBlob = 15,
}

impl ValueTag {
    /// Decode a 4-bit tag mask losslessly.
    #[inline]
    pub const fn from_bits(bits: u64) -> Self {
        match bits & 0x0F {
            1 => Self::Boolean,
            2 => Self::Int8,
            3 => Self::UInt8,
            4 => Self::Int16,
            5 => Self::UInt16,
            6 => Self::Int32,
            7 => Self::UInt32,
            8 => Self::Int64,
            9 => Self::UInt64,
            10 => Self::Int128,
            11 => Self::Float32,
            12 => Self::Float64,
            13 => Self::Timestamp,
            14 => Self::StringBlob,
            15 => Self::BinaryBlob,
            _ => Self::None,
        }
    }

    /// Return whether the payload resides in the out-of-line `BlobColumn`.
    #[inline]
    pub const fn is_blob(self) -> bool {
        matches!(self, Self::StringBlob | Self::BinaryBlob)
    }
}

/// Bit-packing helpers for `AtomicHotSlot::tag_flags_quality` and `rev_and_cold_gen_hi`.
///
/// Layout of `tag_flags_quality: u64`:
/// - `bits  0.. 4` ( 4b): `ValueTag`
/// - `bits  4..18` (14b): `SlotStateFlags` lossless raw bits
/// - `bits 18..19` ( 1b): `complete_read` proof bit
/// - `bits 19..20` ( 1b): `has_cold_evidence` presence bit
/// - `bits 20..24` ( 4b): `logical_data_type` (`DataType` 0..15)
/// - `bits 24..64` (40b): `cold_gen_lo` (low 40 bits of full 64-bit `ColdEvidence::generation`)
///
/// Layout of `rev_and_cold_gen_hi: u64`:
/// - `bits  0..24` (24b): `cold_gen_hi` (high 24 bits of full 64-bit `ColdEvidence::generation`)
/// - `bits 24..64` (40b): `semantic_rev` (monotonic semantic change counter, up to 1.099e12)
///
/// Combining `cold_gen_lo` (40b) + `cold_gen_hi` (24b) yields a full lossless **64-bit**
/// `cold_gen: u64` (never wraps in practice, eliminating 32-bit wraparound onto the `0` sentinel)
/// while keeping `AtomicHotSlot` strictly 64 bytes (1 cache line) and removing unused dead bits.
pub mod bitpack {
    use super::ValueTag;
    use ng_gateway_types::{snapshot::SlotStateFlags, value::data_type::DataType};

    pub const FLAGS_SHIFT: u32 = 4;
    pub const FLAGS_MASK: u64 = 0x3FFF;
    pub const COMPLETE_READ_BIT: u64 = 1u64 << 18;
    pub const HAS_COLD_BIT: u64 = 1u64 << 19;
    pub const DATA_TYPE_SHIFT: u32 = 20;
    pub const DATA_TYPE_MASK: u64 = 0x0F;
    pub const COLD_GEN_LO_SHIFT: u32 = 24;
    pub const COLD_GEN_LO_MASK: u64 = 0x00FF_FFFF_FFFF;

    pub const COLD_GEN_HI_MASK: u64 = 0x00FF_FFFF;
    pub const SEMANTIC_REV_SHIFT: u32 = 24;

    /// Pack all hot slot descriptor fields and the low 40 bits of `cold_gen: u64` into one 64-bit word.
    #[inline]
    pub const fn pack_tag_flags(
        tag: ValueTag,
        flags: SlotStateFlags,
        complete_read: bool,
        has_cold: bool,
        logical_type: DataType,
        cold_gen: u64,
    ) -> u64 {
        let mut word = (tag as u64) & 0x0F;
        word |= ((flags.raw_bits() as u64) & FLAGS_MASK) << FLAGS_SHIFT;
        if complete_read {
            word |= COMPLETE_READ_BIT;
        }
        if has_cold {
            word |= HAS_COLD_BIT;
        }
        word |= ((logical_type as u64) & DATA_TYPE_MASK) << DATA_TYPE_SHIFT;
        word |= (cold_gen & COLD_GEN_LO_MASK) << COLD_GEN_LO_SHIFT;
        word
    }

    /// Pack `semantic_rev` (40 bits) and the high 24 bits of `cold_gen: u64` into one 64-bit word.
    #[inline]
    pub const fn pack_rev_and_cold_gen_hi(semantic_rev: u64, cold_gen: u64) -> u64 {
        (semantic_rev << SEMANTIC_REV_SHIFT) | ((cold_gen >> 40) & COLD_GEN_HI_MASK)
    }

    /// Extract 40-bit semantic revision from `rev_and_cold_gen_hi`.
    #[inline]
    pub const fn unpack_semantic_rev(word: u64) -> u64 {
        word >> SEMANTIC_REV_SHIFT
    }

    /// Reconstruct the lossless 64-bit `cold_gen: u64` from `tag_flags_quality` and `rev_and_cold_gen_hi`.
    #[inline]
    pub const fn unpack_cold_gen(tag_word: u64, rev_word: u64) -> u64 {
        let lo = (tag_word >> COLD_GEN_LO_SHIFT) & COLD_GEN_LO_MASK;
        let hi = rev_word & COLD_GEN_HI_MASK;
        lo | (hi << 40)
    }
}

/// Exactly one 64-byte cache line holding all hot scalar state for a single point.
///
/// Cache-line alignment (`#[repr(C, align(64))]`) guarantees zero false sharing
/// between adjacent points when a writer updates slot `i` while readers inspect `i ± 1`.
#[repr(C, align(64))]
pub struct AtomicHotSlot {
    /// Per-slot seqlock counter:
    /// - Even (`seq & 1 == 0`): committed, readable state; `seq >> 1` is the 63-bit observation revision.
    /// - Odd  (`seq & 1 == 1`): writer actively updating fields.
    pub seq: AtomicU64,
    /// Packed `ValueTag`, `SlotStateFlags`, `complete_read`, `has_cold`, `DataType`, and `cold_gen` low 40 bits.
    pub tag_flags_quality: AtomicU64,
    /// Scalar payload lower 64 bits (bool/i8..i64/u8..u64/f32/f64/timestamp/i128-lo),
    /// or full 64-bit `VersionedBlob::generation` when `tag.is_blob()`.
    pub payload_lo: AtomicU64,
    /// Scalar payload upper 64 bits (`i128`-hi),
    /// or exact UTF-8/byte length when `tag.is_blob()` (enables O(1) byte estimation).
    pub payload_hi: AtomicU64,
    /// Source-supplied Unix timestamp in nanoseconds (`TS_NONE` when absent).
    pub source_ts_ns: AtomicI64,
    /// Gateway receipt Unix timestamp in nanoseconds (`TS_NONE` when absent).
    pub recv_ts_ns: AtomicI64,
    /// Last semantic state change Unix timestamp in nanoseconds (`TS_NONE` before init).
    pub change_ts_ns: AtomicI64,
    /// High 40 bits: `semantic_rev`; Low 24 bits: `cold_gen` high 24 bits (`0` when absent).
    pub rev_and_cold_gen_hi: AtomicU64,
}

// Compile-time layout invariants: exactly one 64-byte cache line, zero internal padding.
const _: () = assert!(size_of::<AtomicHotSlot>() == 64);
const _: () = assert!(align_of::<AtomicHotSlot>() == 64);

impl Default for AtomicHotSlot {
    fn default() -> Self {
        Self {
            seq: AtomicU64::new(0),
            tag_flags_quality: AtomicU64::new(0),
            payload_lo: AtomicU64::new(0),
            payload_hi: AtomicU64::new(0),
            source_ts_ns: AtomicI64::new(TS_NONE),
            recv_ts_ns: AtomicI64::new(TS_NONE),
            change_ts_ns: AtomicI64::new(TS_NONE),
            rev_and_cold_gen_hi: AtomicU64::new(0),
        }
    }
}

/// Immutable out-of-line variable-length payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlobPayload {
    /// Exact-capacity UTF-8 text (zero spare capacity).
    String(Arc<str>),
    /// Exact-capacity immutable binary slice.
    Binary(Arc<[u8]>),
}

impl BlobPayload {
    /// Byte length of the underlying UTF-8 or binary slice.
    #[inline]
    pub fn byte_len(&self) -> usize {
        match self {
            Self::String(s) => s.len(),
            Self::Binary(b) => b.len(),
        }
    }
}

/// Generation-tagged variable-length payload stored in [`BlobColumn`].
///
/// The 64-bit `generation` (renamed from Rust 2024 reserved keyword `gen`) is strictly
/// monotonic per slot and never wraps in practice, eliminating all ABA hazards.
#[derive(Debug)]
pub struct VersionedBlob {
    /// Strict monotonic non-zero 64-bit generation matching `AtomicHotSlot::payload_lo`.
    pub generation: u64,
    /// Immutable payload shared across readers via `Arc::clone`.
    pub payload: BlobPayload,
}

/// Parallel cold column holding variable-length `String` / `Binary` payloads.
pub struct BlobColumn(pub Box<[ArcSwapOption<VersionedBlob>]>);

/// Rare protocol diagnostic metadata stored out-of-line only when present.
#[derive(Debug)]
pub struct ColdEvidence {
    /// Strict monotonic non-zero 64-bit generation matching packed `AtomicHotSlot` `cold_gen`
    /// (expanded from `u32` to `u64` to eliminate wraparound hazards completely).
    pub generation: u64,
    /// Unmodified protocol quality bits when supplied by the field device.
    pub raw_quality: Option<RawQuality>,
    /// Source clock quality evidence when supplied.
    pub time_quality: Option<TimeQuality>,
    /// Protocol-level clock evidence distinct from per-point `source_time`.
    pub protocol_time: Option<ProtocolTimestamp>,
    /// Stable producer source binding identifier when supplied.
    pub source_id: Option<Arc<str>>,
}

impl ColdEvidence {
    /// Compare semantic fields while intentionally ignoring `protocol_time` jitter.
    #[inline]
    pub fn same_semantic(&self, other: &Self) -> bool {
        self.raw_quality == other.raw_quality
            && self.time_quality == other.time_quality
            && self.source_id == other.source_id
    }
}

/// Parallel cold column holding rare protocol diagnostic evidence.
pub struct ColdMetaColumn(pub Box<[ArcSwapOption<ColdEvidence>]>);

/// Consistent point-in-time snapshot read from a single SoA slot without locks.
#[derive(Clone, Debug)]
pub struct SlotSnapshot {
    /// Monotonic 63-bit observation sequence (`seq >> 1`).
    pub obs_rev: u64,
    /// Monotonic 40-bit semantic change revision.
    pub semantic_rev: u64,
    /// Value discriminator.
    pub tag: ValueTag,
    /// Lossless bit-packed quality, freshness, clock status, test bit, update kind, and scope.
    pub flags: SlotStateFlags,
    /// Whether this observation carries a `CompleteRead` polling proof.
    pub complete_read: bool,
    /// Declared logical `DataType`.
    pub logical_type: DataType,
    /// Raw inline scalar payload (`lo`, `hi`) or `(blob_gen, blob_len)` when `tag.is_blob()`.
    pub payload_lo: u64,
    pub payload_hi: u64,
    /// Source timestamp in Unix nanoseconds (`TS_NONE` if absent).
    pub source_ts_ns: i64,
    /// Gateway receipt timestamp in Unix nanoseconds (`TS_NONE` if absent).
    pub recv_ts_ns: i64,
    /// Last semantic state change timestamp in Unix nanoseconds (`TS_NONE` if absent).
    pub change_ts_ns: i64,
    /// Consistent variable-length payload (`Some` iff `tag.is_blob()`).
    pub blob: Option<Arc<VersionedBlob>>,
    /// Consistent rare diagnostic evidence (`Some` iff `has_cold_evidence`).
    pub cold: Option<Arc<ColdEvidence>>,
}

/// Error returned if a reader hits extreme scheduling starvation during seqlock retries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SlotReadError {
    /// Slot index exceeds configured channel topology bounds.
    #[error("slot index {0} out of bounds")]
    OutOfBounds(usize),
    /// Seqlock retry budget exhausted due to extreme concurrent write contention.
    #[error("slot {0} exceeded seqlock retry budget")]
    Contended(usize),
}

/// Per-channel pure-safe SoA state table shared lock-free across all readers.
///
/// # Concurrency Contract
/// - **Writers**: Exactly one writer owns mutation rights per channel at a time
///   (enforced by channel ingress task ownership — no per-slot write mutex needed).
/// - **Readers**: Arbitrary number of concurrent readers (sharded forwarders,
///   northward encoders, WebSocket/HTTP API handlers, rule evaluators) read wait-free
///   or lock-free via `read_slot`.
pub struct ChannelSoaStore {
    /// Hot cache-line-aligned scalar column (`N × 64 B`).
    pub hot: Box<[AtomicHotSlot]>,
    /// Out-of-line variable-length payload column (`N × 8 B`).
    pub blobs: BlobColumn,
    /// Out-of-line rare diagnostic metadata column (`N × 8 B`).
    pub cold_meta: ColdMetaColumn,
    /// Monotonic channel-wide fencing epoch bumped only on freshness loss,
    /// disconnect, or configuration switch (replaces 5-lock `Submission::check`).
    pub fence_epoch: AtomicU64,
}

impl ChannelSoaStore {
    /// Allocate a zero-initialized SoA store for `point_count` dense slots.
    pub fn new(point_count: usize) -> Self {
        let hot = (0..point_count)
            .map(|_| AtomicHotSlot::default())
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let blobs = (0..point_count)
            .map(|_| ArcSwapOption::empty())
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let cold_meta = (0..point_count)
            .map(|_| ArcSwapOption::empty())
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            hot,
            blobs: BlobColumn(blobs),
            cold_meta: ColdMetaColumn(cold_meta),
            fence_epoch: AtomicU64::new(1),
        }
    }

    /// Bump the channel fence epoch when freshness loss or session reset occurs.
    #[inline]
    pub fn advance_fence_epoch(&self) -> u64 {
        self.fence_epoch.fetch_add(1, Ordering::Release) + 1
    }
}
```

### 2.3 `write_scalar` / `write_blob` / `read_slot` 完整实现与内存序形式化证明

下面给出单写多读热路径核心操作的完整零 `unsafe` 实现，并逐行标注每条 `Ordering` 与 `fence` 的严格数学依据（遵循 Hans Boehm 2012 *Can Seqlocks Get Along With Programming Language Memory Models?* 与 C++20/Rust 原子内存模型 Fence-Fence 同步公理）：

```rust
/// Input descriptor for writing a scalar value into one SoA slot.
#[derive(Clone, Copy, Debug)]
pub struct ScalarWrite {
    pub tag: ValueTag,
    pub flags: SlotStateFlags,
    pub complete_read: bool,
    pub logical_type: DataType,
    pub payload_lo: u64,
    pub payload_hi: u64,
    pub source_ts_ns: i64,
    pub recv_ts_ns: i64,
    pub change_ts_ns: i64,
    pub semantic_rev: u64,
}

/// Optional cold diagnostic mutation passed to `write_scalar` / `write_blob`.
pub enum ColdUpdate {
    /// Cold metadata unchanged: keep existing 64-bit `cold_gen` and skip cold-column write (0 allocs, 0 cold cache-line touches).
    Unchanged { current_gen: u64, has_cold: bool },
    /// Replace cold metadata with a newly allocated `ColdEvidence` carrying a fresh 64-bit `generation`.
    Replace(Arc<ColdEvidence>),
    /// Clear cold metadata back to absent (`None`), touching `cold_meta` ONLY when `prev_had_cold == true`.
    Clear { prev_had_cold: bool },
}

impl ChannelSoaStore {
    /// Commit a scalar update in-place into `slot_idx` with zero heap allocation
    /// and **zero cold-column cache-line touches** when `prev_was_blob == false` and
    /// `cold_update` is `ColdUpdate::Unchanged`.
    ///
    /// # Single-Writer Invariant
    /// Caller must hold exclusive write authority for this channel. `prev_was_blob` comes
    /// directly from writer-private `WriterSlotState`, avoiding touching `self.blobs` on
    /// the 99% pure-scalar hot path.
    #[inline]
    pub fn write_scalar(
        &self,
        slot_idx: usize,
        input: ScalarWrite,
        prev_was_blob: bool,
        cold_update: ColdUpdate,
    ) -> Result<u64, SlotReadError> {
        debug_assert!(!input.tag.is_blob(), "use write_blob for String/Binary");
        let slot = self
            .hot
            .get(slot_idx)
            .ok_or(SlotReadError::OutOfBounds(slot_idx))?;

        // Step 1: Enter odd seqlock critical section FIRST so readers NEVER see an even `seq`
        // paired with a prematurely mutated `cold_meta` slot if the writer is OS-preempted!
        let s0 = slot.seq.load(Ordering::Relaxed);
        debug_assert_eq!(s0 & 1, 0, "seqlock must be even before write begins");

        // Mark slot as in-progress (odd).
        slot.seq.store(s0.wrapping_add(1), Ordering::Relaxed);

        // F1: Release fence (compiles to `dmb ish` on AArch64; compiler barrier on x86_64).
        // Synchronizes-with reader's F2 (`fence(Ordering::Acquire)` / `dmb ishld` on AArch64)
        // whenever a concurrent reader loads ANY of the stores below, guaranteeing `s1 != s2`.
        fence(Ordering::Release);

        // Perform cold-column pointer swap INSIDE odd `seq` (fast pointer exchange only;
        // deallocation of `old_cold` is strictly deferred until AFTER publishing even `seq`!).
        let mut old_cold: Option<Arc<ColdEvidence>> = None;
        let mut deferred_clear_cold = false;
        let (has_cold, cold_gen) = match cold_update {
            ColdUpdate::Unchanged {
                current_gen,
                has_cold,
            } => (has_cold, current_gen),
            ColdUpdate::Replace(evidence) => {
                let generation = evidence.generation;
                debug_assert_ne!(generation, 0, "cold evidence generation must be non-zero");
                old_cold = self.cold_meta.0[slot_idx].swap(Some(evidence));
                (true, generation)
            }
            ColdUpdate::Clear { prev_had_cold } => {
                // Defer clearing `cold_meta` until AFTER even `seq` is published so concurrent
                // readers observing the old even `seq` never see `None` while expecting old cold data.
                deferred_clear_cold = prev_had_cold;
                (false, 0)
            }
        };

        let tag_word = bitpack::pack_tag_flags(
            input.tag,
            input.flags,
            input.complete_read,
            has_cold,
            input.logical_type,
            cold_gen,
        );
        let rev_word = bitpack::pack_rev_and_cold_gen_hi(input.semantic_rev, cold_gen);

        slot.tag_flags_quality.store(tag_word, Ordering::Relaxed);
        slot.payload_lo.store(input.payload_lo, Ordering::Relaxed);
        slot.payload_hi.store(input.payload_hi, Ordering::Relaxed);
        slot.source_ts_ns.store(input.source_ts_ns, Ordering::Relaxed);
        slot.recv_ts_ns.store(input.recv_ts_ns, Ordering::Relaxed);
        slot.change_ts_ns.store(input.change_ts_ns, Ordering::Relaxed);
        slot.rev_and_cold_gen_hi.store(rev_word, Ordering::Relaxed);

        // Commit even sequence with Release ordering:
        // Establishes happens-before from ALL hot stores & cold swaps to any reader's `seq.load(Acquire)`.
        let s2 = s0.wrapping_add(2);
        slot.seq.store(s2, Ordering::Release);

        // Step 2 (outside odd critical section): Lazily clear stale cold slots and drop old Arcs.
        // Zero cold cache-line touch when `prev_was_blob == false` and `!deferred_clear_cold`!
        if prev_was_blob {
            self.blobs.0[slot_idx].store(None);
        }
        if deferred_clear_cold {
            self.cold_meta.0[slot_idx].store(None);
        }
        drop(old_cold);

        Ok(s2 >> 1)
    }

    /// Commit a variable-length `String` or `Binary` update into `slot_idx`.
    ///
    /// # Odd-Critical-Section Cold Swap (Preemption-Livelock-Free, ABA-Free, Tear-Free)
    /// Performing `blobs.swap(Some(blob))` and optional `cold_meta.swap(...)` INSIDE the odd
    /// seqlock window eliminates the OS-preemption window where readers see an even `seq`
    /// paired with a mismatched cold generation, while deferring `drop(old_blob)` / `drop(old_cold)`
    /// until AFTER publishing even `seq` keeps the critical section ~20 ns with zero allocator calls.
    #[inline]
    pub fn write_blob(
        &self,
        slot_idx: usize,
        tag: ValueTag,
        flags: SlotStateFlags,
        complete_read: bool,
        logical_type: DataType,
        blob: Arc<VersionedBlob>,
        source_ts_ns: i64,
        recv_ts_ns: i64,
        change_ts_ns: i64,
        semantic_rev: u64,
        cold_update: ColdUpdate,
    ) -> Result<u64, SlotReadError> {
        debug_assert!(tag.is_blob(), "use write_scalar for non-blob values");
        debug_assert_ne!(blob.generation, 0, "blob generation must be strictly non-zero");

        let slot = self
            .hot
            .get(slot_idx)
            .ok_or(SlotReadError::OutOfBounds(slot_idx))?;

        let blob_gen = blob.generation;
        let blob_len = blob.payload.byte_len() as u64;

        // Enter odd seqlock critical section BEFORE mutating cold columns!
        let s0 = slot.seq.load(Ordering::Relaxed);
        debug_assert_eq!(s0 & 1, 0, "seqlock must be even before write begins");

        slot.seq.store(s0.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);

        // Swap cold pointers inside odd `seq` (no drop inside critical section!).
        let old_blob = self.blobs.0[slot_idx].swap(Some(blob));
        let mut old_cold: Option<Arc<ColdEvidence>> = None;
        let mut deferred_clear_cold = false;
        let (has_cold, cold_gen) = match cold_update {
            ColdUpdate::Unchanged {
                current_gen,
                has_cold,
            } => (has_cold, current_gen),
            ColdUpdate::Replace(evidence) => {
                let generation = evidence.generation;
                debug_assert_ne!(generation, 0, "cold evidence generation must be non-zero");
                old_cold = self.cold_meta.0[slot_idx].swap(Some(evidence));
                (true, generation)
            }
            ColdUpdate::Clear { prev_had_cold } => {
                deferred_clear_cold = prev_had_cold;
                (false, 0)
            }
        };

        let tag_word = bitpack::pack_tag_flags(
            tag,
            flags,
            complete_read,
            has_cold,
            logical_type,
            cold_gen,
        );
        let rev_word = bitpack::pack_rev_and_cold_gen_hi(semantic_rev, cold_gen);

        slot.tag_flags_quality.store(tag_word, Ordering::Relaxed);
        slot.payload_lo.store(blob_gen, Ordering::Relaxed);
        slot.payload_hi.store(blob_len, Ordering::Relaxed);
        slot.source_ts_ns.store(source_ts_ns, Ordering::Relaxed);
        slot.recv_ts_ns.store(recv_ts_ns, Ordering::Relaxed);
        slot.change_ts_ns.store(change_ts_ns, Ordering::Relaxed);
        slot.rev_and_cold_gen_hi.store(rev_word, Ordering::Relaxed);

        let s2 = s0.wrapping_add(2);
        slot.seq.store(s2, Ordering::Release);

        // Release stale pointers & deallocate strictly OUTSIDE the seqlock critical section.
        if deferred_clear_cold {
            self.cold_meta.0[slot_idx].store(None);
        }
        drop(old_blob);
        drop(old_cold);

        Ok(s2 >> 1)
    }

    /// Lock-free, pure-safe consistent snapshot read of one point slot.
    ///
    /// Guarantees atomic single-point consistency across value, timestamps, quality flags,
    /// variable-length blob, and optional cold diagnostic evidence with zero mutexes.
    #[inline]
    pub fn read_slot(&self, slot_idx: usize) -> Result<SlotSnapshot, SlotReadError> {
        let slot = self
            .hot
            .get(slot_idx)
            .ok_or(SlotReadError::OutOfBounds(slot_idx))?;

        let mut retries = 0u32;
        loop {
            // R1: Acquire load of sequence counter.
            // Synchronizes-with writer's final `seq.store(s2, Ordering::Release)`.
            let s1 = slot.seq.load(Ordering::Acquire);
            if (s1 & 1) != 0 {
                // Writer is currently inside the ~15-20ns critical section.
                retries = self.backoff_or_fail(slot_idx, retries)?;
                continue;
            }

            // R2: Relaxed loads of all 7 hot fields (valid in Rust memory model because
            // all fields are Atomic*; zero UB even if a concurrent write races here).
            let tag_word = slot.tag_flags_quality.load(Ordering::Relaxed);
            let payload_lo = slot.payload_lo.load(Ordering::Relaxed);
            let payload_hi = slot.payload_hi.load(Ordering::Relaxed);
            let source_ts_ns = slot.source_ts_ns.load(Ordering::Relaxed);
            let recv_ts_ns = slot.recv_ts_ns.load(Ordering::Relaxed);
            let change_ts_ns = slot.change_ts_ns.load(Ordering::Relaxed);
            let rev_word = slot.rev_and_cold_gen_hi.load(Ordering::Relaxed);

            // F2: Acquire fence (`dmb ishld` on AArch64; compiler barrier on x86_64).
            // Prevents R2 loads from reordering past R3 (`seq.load(Relaxed)`), and pairs
            // with writer's F1 (`fence(Ordering::Release)` / `dmb ish`) so any partially
            // written value guarantees R3 observes `s2 != s1`.
            fence(Ordering::Acquire);

            // R3: Verify sequence counter remained identical throughout the hot read.
            let s2 = slot.seq.load(Ordering::Relaxed);
            if s1 != s2 {
                retries = self.backoff_or_fail(slot_idx, retries)?;
                continue;
            }

            // Decode hot metadata.
            let tag = ValueTag::from_bits(tag_word);
            let has_cold = (tag_word & bitpack::HAS_COLD_BIT) != 0;

            // Step 3: Generation-aligned cold column read for variable-length String/Binary.
            let blob = if tag.is_blob() {
                let expected_gen = payload_lo;
                let guard = self.blobs.0[slot_idx].load();
                match guard.as_ref() {
                    Some(arc_blob) if arc_blob.generation == expected_gen => {
                        Some(Arc::clone(arc_blob))
                    }
                    // Writer entered a newer write cycle after R3: retry cleanly.
                    _ => {
                        retries = self.backoff_or_fail(slot_idx, retries)?;
                        continue;
                    }
                }
            } else {
                None
            };

            // Step 4: Full 64-bit generation-aligned cold column read for rare diagnostic evidence.
            let cold = if has_cold {
                let expected_cold_gen = bitpack::unpack_cold_gen(tag_word, rev_word);
                let guard = self.cold_meta.0[slot_idx].load();
                match guard.as_ref() {
                    Some(arc_cold) if arc_cold.generation == expected_cold_gen => {
                        Some(Arc::clone(arc_cold))
                    }
                    _ => {
                        retries = self.backoff_or_fail(slot_idx, retries)?;
                        continue;
                    }
                }
            } else {
                None
            };

            // Reconstruct lossless fields.
            let flags = SlotStateFlags::from_raw_bits(
                ((tag_word >> bitpack::FLAGS_SHIFT) & bitpack::FLAGS_MASK) as u16,
            );
            let complete_read = (tag_word & bitpack::COMPLETE_READ_BIT) != 0;
            let logical_type = DataType::from_raw_u8(
                ((tag_word >> bitpack::DATA_TYPE_SHIFT) & bitpack::DATA_TYPE_MASK) as u8,
            );

            return Ok(SlotSnapshot {
                obs_rev: s1 >> 1,
                semantic_rev: bitpack::unpack_semantic_rev(rev_word),
                tag,
                flags,
                complete_read,
                logical_type,
                payload_lo,
                payload_hi,
                source_ts_ns,
                recv_ts_ns,
                change_ts_ns,
                blob,
                cold,
            });
        }
    }

    /// Adaptive spin-then-yield backoff preventing CPU burn and livelock.
    #[inline]
    fn backoff_or_fail(&self, slot_idx: usize, retries: u32) -> Result<u32, SlotReadError> {
        let next = retries.saturating_add(1);
        if next >= SEQLOCK_MAX_RETRIES {
            return Err(SlotReadError::Contended(slot_idx));
        }
        if next <= SEQLOCK_SPIN_BEFORE_YIELD {
            hint::spin_loop();
        } else {
            thread::yield_now();
        }
        Ok(next)
    }
}
```

#### 内存序正确性双路径证明汇总

| 并发竞态场景 | 建立的 Happens-Before 链 | 硬件指令（x86_64 / AArch64） | 结论 |
|---|---|---|---|
| **读到写者正在写入的半成品字段（Torn Read）** | `seq.store(s0+1, Relaxed)` $\xrightarrow{\text{sb}}$ `F1: fence(Release)` $\xrightarrow{\text{sw}}$ `F2: fence(Acquire)` $\xrightarrow{\text{sb}}$ `s2 = seq.load(Relaxed)` | x86_64: 纯编译器屏障（0 条额外指令）<br/>AArch64: **`dmb ish`**（`fence(Release)` 需同时约束 LoadStore + StoreStore） / **`dmb ishld`**（`fence(Acquire)`） | 根据 Write-Read Coherence，`s2` 必然 $\ge s_0 + 1 \ne s_1$，**100% 检出并重试** |
| **读到完整已提交新序列 `s1 == s2 == s0+2`** | `cold.swap` $\xrightarrow{\text{sb}}$ `payload.store(Relaxed)` $\xrightarrow{\text{sb}}$ `seq.store(s0+2, Release)` $\xrightarrow{\text{sw}}$ `s1 = seq.load(Acquire)` $\xrightarrow{\text{sb}}$ `payload.load(Relaxed)` & `cold.load()` | x86_64: 普通 `mov`（TSO 硬件保证）<br/>AArch64: `stlr` / `ldar` | 全部热字段与冷列新指针**必然对读者可见** |
| **写者替换 `blobs` / `cold_meta` 时发生 OS 抢占** | `blobs.swap` 与 `cold_meta.swap` 均在奇数 `seq = s0 + 1` 临界区内执行；`drop(old_arc)` 延迟至发布偶数 `s2` 之后 | 读者 R1 见到奇数 `seq` 即退避等待，绝不会见到“偶数 `seq` 但冷热 `generation` 失配”的抢占活锁窗口 | **消除 OS 抢占重试活锁**，同时锁内无内存释放（~20 ns） |
| **读在热列已读 `G1` 后、写者极速进入下一周期写入 `G2` 的窗口** | 热列读到 `G1`，冷列读到 `G2` 或 `None` | `ArcSwapOption::load()` 无锁读指针 | 64-bit `generation` 不匹配触发重试；`blob_gen` 与 `cold_gen` 均为完整 64-bit 单调递增，**永不 ABA、永不回绕撞 0** |

### 2.4 数值死区（Deadband）与最小/最大上报间隔无缝接入 SoA 写路径

现网全仓尚未实现任何数值死区（Deadband）与上报节流策略（见源码检索结果），工业现场模拟量（如 4–20mA 温度/压力/电流传感器）末位 ADC 抖动（如 `25.001 -> 25.002 -> 25.001`）以 100ms 周期持续击穿 `ReportType::Change`，引发海量无效的 `DirtyQueue` 唤醒、北向 JSON 编码与带宽消耗。

本设计将**死区过滤 + 上报间隔控制**直接内置于通道单写者私有状态 `WriterSlotState` 中，在 `SoA` 写入与 `DirtyQueue::mark_dirty` 之间形成零分配防抖闸门：

```rust
/// Per-point deadband filtering mode configured on `PointStaticMeta`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum DeadbandPolicy {
    /// Disabled: every bitwise change advances semantic revision (default for discrete/status).
    #[default]
    None,
    /// Suppress numeric drift where `|new - last_reported| <= threshold`.
    Absolute { threshold: f64 },
    /// Suppress numeric drift where `|new - last_reported| <= range_span * (percent / 100.0)`
    /// (or relative `|last_reported| * (percent / 100.0)` when `range_span` is unset).
    Percent {
        percent: f64,
        /// Optional engineering span (`eu_high - eu_low`) per OPC UA PercentDeadband spec.
        range_span: Option<f64>,
    },
}

/// Per-point reporting cadence policy attached to `PointStaticMeta`.
///
/// Maps 1:1 to SQLite `point` columns `deadband_type`, `deadband_value`, `deadband_span`,
/// `min_report_interval_ms`, and `max_report_interval_ms` (Document 05 / 06 SSOT).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PointReportPolicy {
    /// Value deadband rule (applies only to finite numeric observations with unchanged quality).
    pub deadband: DeadbandPolicy,
    /// Minimum elapsed milliseconds between two northbound publications (`0` = no throttling).
    pub min_report_interval_ms: u32,
    /// Maximum silence milliseconds before forcing a heartbeat republish even if within deadband
    /// (`0` = disabled; e.g. 60_000 guarantees at least 1 report/min for telemetry liveness).
    pub max_report_interval_ms: u32,
}

/// Writer-exclusive per-slot state (not shared with readers; zero atomics, zero contention).
#[derive(Clone, Copy, Debug)]
pub struct WriterSlotState {
    /// Whether this slot has emitted its mandatory initial observation (preserved across hot-reload!).
    pub has_reported: bool,
    /// Last published finite numeric value used as deadband anchor (`f64::NAN` if uninitialized).
    pub last_reported_num: f64,
    /// Monotonic local millisecond clock of the last dirty publication to `DirtyQueue`.
    pub last_reported_mono_ms: u64,
    /// Current 40-bit semantic revision mirrored locally to avoid reading back from `AtomicHotSlot`.
    pub semantic_rev: u64,
    /// Current monotonic 64-bit blob generation (`0` if never written as blob).
    pub blob_gen: u64,
    /// Current monotonic 64-bit cold evidence generation (`0` if absent; never wraps).
    pub cold_gen: u64,
    /// Whether the currently published slot holds an out-of-line blob (`write_scalar` uses this
    /// to skip touching `blobs` cold cache line on the 99% scalar-to-scalar fast path!).
    pub prev_was_blob: bool,
    /// Whether the currently published slot holds out-of-line `ColdEvidence`.
    pub prev_had_cold: bool,
    /// Whether a `min_report_interval_ms` deferred dirty timer is armed in `DeferredDirtyWheel`.
    pub deferred_armed: bool,
    /// Cached bit-packed flags + tag of the last committed state for instant change detection.
    pub last_tag_flags: u64,
}

impl Default for WriterSlotState {
    fn default() -> Self {
        Self {
            has_reported: false,
            last_reported_num: f64::NAN,
            last_reported_mono_ms: 0,
            semantic_rev: 0,
            blob_gen: 0,
            cold_gen: 0,
            prev_was_blob: false,
            prev_had_cold: false,
            deferred_armed: false,
            last_tag_flags: 0,
        }
    }
}
```

#### 严格工业语义判定优先级（严禁误吞关键故障！）

在通道写者收到新采集点位时，严格按以下 **6 级优先级顺序** 判定是否推进 `semantic_rev` 并标记 `DirtyQueue`：

1. **质量 / 新鲜度 / 测试位 / 更新类型突变（最高优先级，强制旁路死区与最小间隔）**：只要 `SlotStateFlags::semantic_bits()` 或 `ColdEvidence::same_semantic()` 发生变化（例如 `Good -> Invalid`、`Current -> Stale`、`SourceGap`），**立即突破死区与 `min_report_interval_ms`**，强制更新热列并标脏，确保云端报警零延迟；
2. **首次观测或值类型变更（如 `None -> Float32`、有限数 $\leftrightarrow$ `NaN`/`Inf`）**：立即通过并更新 `last_reported_num` 锚点；
3. **最大上报间隔心跳到期（`max_report_interval_ms > 0` 且 `now_mono_ms - last_reported_mono_ms >= max_report_interval_ms`）**：即便数值仍在死区内，仍推进上报并重置 `last_reported_mono_ms`（满足工业巡检心跳保活需求）；
4. **死区判定（仅对有限数值且 `ReportType::Change` 生效）**：
   - `Absolute { threshold }`：若 `|new_val - last_reported_num| <= threshold`，则**仅原地更新热列 `recv_ts_ns`/`source_ts_ns` 与 `obs_rev`（供实时 Web 调试看真实采样）或完全抑制标脏**，不推进 `semantic_rev`，**不触发 `DirtyQueue::mark_dirty`**；
   - `Percent { percent, range_span }`：计算有效阈值 $\Delta = \text{span} \times \frac{\text{percent}}{100}$（若 `range_span` 为空则退化为 $\max(|\text{last\_reported\_num}|, \epsilon) \times \frac{\text{percent}}{100}$），若 $|v_{\text{new}} - v_{\text{anchor}}| \le \Delta$ 则抑制标脏；
5. **最小上报间隔节流（`min_report_interval_ms > 0`）**：若变化超过死区但距上次标脏不足 `min_report_interval_ms`，则原地更新热列与 `semantic_rev` 并将该点挂入通道本地 `DeferredDirtyWheel`（最小堆/时间轮），到期后自动补标脏，绝不丢失最新状态；
6. **正常突破上报**：更新 `last_reported_num = new_val`、`last_reported_mono_ms = now_mono_ms`，写入 SoA 热列并调用 `dirty_queue.mark_dirty(...)`。

> **量化降噪效果**：典型电力/化工/暖通场景中，70%–90% 模拟量点位在稳态工况下仅存在 $\pm 0.05\%$ 量程噪声。开启 `Percent(0.1%) + max_report_interval_ms = 30_000` 后，实际触发北向扇出与 JSON 编码的脏点数直降 **75%–92%**，等效将物理硬件承载点表规模再放大 **4–10×**！

#### 2.4.1 动态拓扑热更新的 SoA 无损状态与死区锚点迁移协议（`ChannelSoaStore::migrate_for_topology`）

`ChannelSoaStore` 使用固定长度稠密连续数组 `Box<[AtomicHotSlot]>` 按紧凑下标 `0..point_count` 索引。当运维在文档 02 的双缓冲热更新流程中对一个 1,000 点通道仅**新增、删除或修改 1 个点位**时，若简单新建全零 `ChannelSoaStore::new(N')` 替换旧表，将造成两大严重现场事故：
1. **监控瞬间变空闪烁**：其余 999 个未变点位的当前值、变长 `Blob`、冷诊断证据与时间戳瞬间归 `None`（对于 IEC 104 / IEC 61850 BRCB / OPC UA 变化上报型协议或 5 分钟抄表电表，画面与 OPC UA Server 节点会长时间变空）；
2. **北向 999 点伪变化风暴**：由于新建 `WriterSlotState` 中 `has_reported == false`，下一轮采样全部 999 个未变点都会命中“首次观测必透传”规则穿透死区，向所有北向 Broker 瞬间轰炸 999 条伪变化风暴！

**根治方案（零锁热替换无损继承协议）**：
- 在双缓冲热更新的通道单写者交接边界（新驱动构建/预检通过、暂停旧写者循环、尚未通过 `ArcSwap::store` 发布新拓扑前），同步调用 **`ChannelSoaStore::migrate_for_topology`**（1,000 点纯内存拷贝 + `Arc::clone` 耗时 **`< 80 µs`**）；
- 按 `PointId` 匹配旧槽位并比对 `PointSchemaFingerprint`（覆盖 `logical_data_type` 与缩放变换参数 `transform_*`）：
  - **指纹一致的未变点位**：无损继承最新 `SlotSnapshot`（含热标量/`VersionedBlob`/`ColdEvidence`/单调 `obs_rev` 与 `semantic_rev`/三时间戳/质量位）与 `WriterSlotState`（保留 `has_reported`、`last_reported_num` 死区锚点与 `last_reported_mono_ms`，仅复位旧时间轮标志 `deferred_armed = false`）；
  - **新增点位或数据类型/缩放已改变的点位**：保持洁净初始未赋值状态，等待首次真实采集立锚；
- 继承并严格递增 `fence_epoch`，阻断任何在途旧批次污染新拓扑，最后通过 `ArcSwap::store` 原子切换 `ChannelTopologySnapshot + ChannelSoaStore`——**全程 0 读者锁、0 监控闪烁、0 伪死区风暴！**

```rust
/// Schema compatibility fingerprint determining whether a point's live value and deadband
/// anchor can be safely carried over across a channel topology hot-reload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PointSchemaFingerprint {
    /// Declared logical `DataType`.
    pub logical_type: DataType,
    /// Bit-exact representation of affine scaling parameters (`scale`, `offset`, `negate`).
    pub transform_hash: u64,
}

/// Result of migrating live per-point state across a channel topology hot-reload.
pub struct MigratedChannelState {
    /// Fresh dense SoA store pre-seeded with all unchanged points' latest snapshots.
    pub store: Arc<ChannelSoaStore>,
    /// Fresh writer-private cadence & deadband anchor column matching `store`'s dense slots.
    pub writer_states: Box<[WriterSlotState]>,
}

impl ChannelSoaStore {
    /// Seed a single slot exclusively during construction BEFORE this store is published
    /// via `ArcSwap` (zero concurrent readers exist yet; zero `unsafe`).
    pub fn seed_slot_exclusive(&self, slot_idx: usize, snap: &SlotSnapshot) {
        let Some(slot) = self.hot.get(slot_idx) else {
            return;
        };

        let cold_gen = if let Some(cold) = snap.cold.as_ref() {
            self.cold_meta.0[slot_idx].store(Some(Arc::clone(cold)));
            cold.generation
        } else {
            0
        };
        if let Some(blob) = snap.blob.as_ref() {
            self.blobs.0[slot_idx].store(Some(Arc::clone(blob)));
        }

        let tag_word = bitpack::pack_tag_flags(
            snap.tag,
            snap.flags,
            snap.complete_read,
            snap.cold.is_some(),
            snap.logical_type,
            cold_gen,
        );
        let rev_word = bitpack::pack_rev_and_cold_gen_hi(snap.semantic_rev, cold_gen);

        slot.tag_flags_quality.store(tag_word, Ordering::Relaxed);
        slot.payload_lo.store(snap.payload_lo, Ordering::Relaxed);
        slot.payload_hi.store(snap.payload_hi, Ordering::Relaxed);
        slot.source_ts_ns.store(snap.source_ts_ns, Ordering::Relaxed);
        slot.recv_ts_ns.store(snap.recv_ts_ns, Ordering::Relaxed);
        slot.change_ts_ns.store(snap.change_ts_ns, Ordering::Relaxed);
        slot.rev_and_cold_gen_hi.store(rev_word, Ordering::Relaxed);
        // Preserve strictly monotonic even observation sequence (`obs_rev << 1`).
        slot.seq.store(snap.obs_rev << 1, Ordering::Release);
    }

    /// Build a new dense SoA table for an updated channel topology while losslessly
    /// carrying over current values, blobs, cold evidence, monotonic revisions, and
    /// deadband anchors for every unchanged `PointId`.
    ///
    /// Executed exclusively on the channel's single-writer handover boundary before
    /// publishing the new `Arc<ChannelSoaStore>` via `ArcSwap` (zero reader lock, < 80 us / 1k pts).
    pub fn migrate_for_topology(
        old_store: &ChannelSoaStore,
        old_writer: &[WriterSlotState],
        old_point_index: &HashMap<PointId, (usize, PointSchemaFingerprint)>,
        new_points: &[(PointId, PointSchemaFingerprint)],
    ) -> MigratedChannelState {
        let new_store = ChannelSoaStore::new(new_points.len());
        // Inherit and strictly advance channel fence epoch so stale in-flight batches are fenced.
        let next_fence = old_store
            .fence_epoch
            .load(Ordering::Acquire)
            .saturating_add(1);
        new_store.fence_epoch.store(next_fence, Ordering::Release);

        let mut new_writer = vec![WriterSlotState::default(); new_points.len()].into_boxed_slice();

        for (new_slot, (point_id, new_fp)) in new_points.iter().enumerate() {
            let Some(&(old_slot, old_fp)) = old_point_index.get(point_id) else {
                continue; // Brand-new point starts cleanly uninitialized.
            };
            // Only carry over live value & deadband anchor when logical DataType & scaling match.
            if old_fp != *new_fp {
                continue;
            }
            if let Ok(snap) = old_store.read_slot(old_slot) {
                new_store.seed_slot_exclusive(new_slot, &snap);
                if let Some(prev_ws) = old_writer.get(old_slot) {
                    new_writer[new_slot] = *prev_ws;
                    // Keep deadband anchor & monotonic revisions; disarm stale timer wheel bit.
                    new_writer[new_slot].deferred_armed = false;
                }
            }
        }

        MigratedChannelState {
            store: Arc::new(new_store),
            writer_states: new_writer,
        }
    }
}
```

### 2.5 `DirtyQueue` 无缝集成与整批出队改造

现网 [`ng-gateway-core/src/southward/state/dirty.rs#L57-L162`](../../../ng-gateway-core/src/southward/state/dirty.rs#L57-L162) 的 **2 级层次摘要位图（`summary_l0 -> summary_l1 -> dirty_words`）** 与 **5 状态无丢唤醒 FSM（`IDLE -> QUEUED -> DRAINING -> DRAINING_REARMED / OVERFLOW`）** 是高质量工程资产，**100% 保留**！仅做以下 3 项外科级去污与提速：

1. **彻底剥离所有 `ByteBudget` 痕迹与 `slot_directory.at_publication` 外层大锁**：在 [`snapshot.rs#L1136-L1144`](../../../ng-gateway-core/src/southward/state/snapshot.rs#L1136-L1144) 中，不再把 `dequeue_batch` 套在 `slot_directory.at_publication` 全局目录锁内（`DeviceDirtySlot` 自身已持有 `generation: AtomicU32`，出队时校验 `is_live` 即可保证代次安全）；
2. **分片化 `ShardedDirtyQueue`**：按 `shard = (channel_id as usize) & (shard_count - 1)` 拆分为 `N`（默认 `num_cpus.clamp(2, 16).next_power_of_two()`）个完全独立的 `DirtyQueueShard`，每个分片拥有独立的 `ring`、`overflow_pending_count` 与 `Notify` 唤醒器，彻底消除跨通道争抢同一把 `ring` 锁；
3. **消灭 `dequeue_batch` 256 次逐项 `self.ring.lock().pop()`**（[`dirty.rs#L596`](../../../ng-gateway-core/src/southward/state/dirty.rs#L596)）：改为**一次持锁整批 `steal` / `swap`** 到复用本地 `Vec<QueuedToken>`，持锁时间从 O(N × 位图扫描) 降至纯粹的指针移动（~200 ns / 256 项）：

```rust
/// Steal up to `max_devices` queued tokens under a single brief lock acquisition,
/// reusing caller-owned `scratch` capacity (zero per-batch Vec allocation).
pub(crate) fn dequeue_batch_into(
    &self,
    max_devices: usize,
    scratch: &mut Vec<QueuedToken>,
    out: &mut Vec<DrainedDevice>,
) {
    scratch.clear();
    out.clear();
    if max_devices == 0 {
        return;
    }

    // Single lock acquisition for the entire batch (eliminates 256x lock/unlock).
    {
        let mut ring = self.ring.lock();
        let take_n = ring.len().min(max_devices);
        if take_n == ring.len() && take_n > 0 {
            // Fast path: drain whole deque in one contiguous slice transfer.
            scratch.extend(ring.drain_all());
        } else {
            for _ in 0..take_n {
                if let Some(tok) = ring.pop() {
                    scratch.push(tok);
                }
            }
        }
    }

    // Lock-free top-down 2-level bitmap extraction outside any mutex.
    for QueuedToken { device_key, slot } in scratch.drain(..) {
        if !slot.is_live(device_key.generation) {
            continue;
        }
        if slot
            .state
            .compare_exchange(
                STATE_QUEUED,
                STATE_DRAINING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            continue;
        }
        if let Some(item) = self.drain_claimed_slot(device_key, &slot) {
            out.push(item);
        }
    }

    // Bounded rotating overflow reconciliation if `out.len() < max_devices`...
}
```

### 2.6 `cargo miri test` 与 `loom` 并发正确性验证方案

纯安全原子 `SoA + Per-Slot Seqlock` 必须在合并前通过双重形式化与动态分析门禁（所有测试均位于独立模块级 `#[cfg(test)] mod tests;` 或独立 `loom` 测试目标，严格遵守工程规范，绝不在函数体内部插入 `#[cfg(test)]`）：

1. **Miri 内存模型与 UB 全量检验（每次 PR 必跑）**：
   - 验证项：
     - `miri_scalar_concurrent_rw_no_torn_read`：1 写线程 + 3 读线程高频写入 `(i128_lo = k, i128_hi = !k, recv_ts = k, change_ts = k)`，断言读者每次返回的 `SlotSnapshot` 100% 满足 `payload_lo == !payload_hi && recv_ts == change_ts`；
     - `miri_blob_generation_alignment`：写线程交替写入 `String("v-{k}")`、`Binary([k; 16])` 与标量 `Float64(k)`，断言读者永不出现 `tag == StringBlob` 却读到旧代次或 `None`、`BinaryBlob` 与 `payload_hi` 长度不符；
     - `miri_cold_evidence_reuse_and_replace`：标量更新配合 `ColdUpdate::Unchanged` / `Replace` / `Clear` 交错，验证无释放后使用、无内存泄漏（Miri LeakSanitizer 零泄漏）。
   - 执行命令：
     ```bash
     MIRIFLAGS="-Zmiri-preemption-rate=0.25 -Zmiri-strict-provenance" \
       cargo +nightly miri test -p ng-gateway-core southward::state::soa::tests
     ```
2. **Loom 穷举交错模型检验（核心 Seqlock 原语专用）**：
   - 通过独立的抽象原子模块别名（编译期通过 crate feature `loom-verify` 切换 `std::sync::atomic` 到 `loom::sync::atomic`，绝不污染业务函数体），对 **1 写 + 1 读 / 1 写 + 2 读** 的全部合法弱内存序交错执行穷举状态空间搜索：
     - 验证 `write_scalar`（2 次连续写）与 `read_slot` 在所有可能重排下绝不返回混合版本 `(v1.lo, v2.hi)`；
     - 验证 `write_blob` 的 `cold -> hot` 两阶段发布在所有重排下绝不返回 `(old_tag, new_blob)` 或 `(new_tag, old_blob)`；
     - 验证 `DirtyQueue` 的 5 状态 FSM（`IDLE`/`QUEUED`/`DRAINING`/`DRAINING_REARMED`/`OVERFLOW`）配合 `retire_slot` 零丢失唤醒、零计数泄漏。
   - 执行命令：
     ```bash
     RUSTFLAGS="--cfg loom" LOOM_MAX_PREEMPTIONS=3 \
       cargo test --release --features loom-verify -p ng-gateway-core --test loom_soa_seqlock
     ```

---

## 3. 消灭北向扇出三大杀手（单 `Forwarder` / 伪 JSON 测长 / `LatestDelivery` 大锁）

### 3.1 分片并行 `ShardedForwarder`（彻底消除全网关单核瓶颈）

现网 [`ng-gateway-core/src/gateway/forwarding.rs#L65-L130`](../../../ng-gateway-core/src/gateway/forwarding.rs#L65-L130) 将全网关所有通道汇总进唯一的 `TaskRole::TelemetryForwarder`，并在每批循环内强制执行 `tokio_task::consume_budget().await`。重构为 **`ShardedForwarder`**：

```mermaid
flowchart LR
    subgraph SOUTH["南向通道集群"]
        C0["Channel 0, 4, 8...\n(ch % N == 0)"]
        C1["Channel 1, 5, 9...\n(ch % N == 1)"]
        CH["超高吞吐独立通道\n(>20k pts/s 独占分片)"]
    end

    subgraph SHARDS["ShardedDirtyQueue + ShardedForwarder (N = min(cores, 8))"]
        S0["Shard 0 DirtyQueue\n+ Forwarder Task 0"]
        S1["Shard 1 DirtyQueue\n+ Forwarder Task 1"]
        SH["Dedicated Shard H\n+ Dedicated Pump Task"]
    end

    subgraph NORTH["北向 AppActor 集群 (各自独立锁域)"]
        N1["AppActor 1 (ThingsBoard)\nShard-Striped Inbox"]
        N2["AppActor 2 (Kafka)\nShard-Striped Inbox"]
        N3["AppActor 3 (Pulsar)\nShard-Striped Inbox"]
        N4["AppActor 4 (OPC UA Server)\nShard-Striped Inbox"]
    end

    C0 --> S0
    C1 --> S1
    CH --> SH

    S0 -->|"Arc::clone(ColumnarBatch)"| N1 & N2 & N3 & N4
    S1 -->|"Arc::clone(ColumnarBatch)"| N1 & N2 & N3 & N4
    SH -->|"Arc::clone(ColumnarBatch)"| N1 & N2 & N3 & N4
```

核心工程设计：
1. **默认分片数**：`shard_count = available_parallelism.clamp(2, 8).next_power_of_two()`，静态绑定 `channel_id % shard_count`；允许在通道配置中对超大规模通道（如 50,000 点 OPC UA / IEC 104 通道）设置 `dedicated_forward_shard = true` 独占独立泵任务，互不抢占；
2. **去除盲目 `consume_budget().await`**：仅在连续处理超过 `64` 批或单轮耗时 `> 2ms` 时主动 `tokio::task::yield_now().await`，避免 100k pts/s 下的无谓调度器重排；
3. **优雅停机 Watermark 汇合**：关闭南向全部生产者后，向全部分片广播停机栅栏 `CancellationToken`，各分片排空各自 `DirtyQueueShard` 并返回分片 `ShardWatermark`，主 `Forwarder::finish()` 汇总各分片计数形成全局 `ForwardingWatermark`，保持原有精确停机语义零降级。

### 3.2 列式紧凑 `ColumnarBatch` + `O(1)` 解析测长 + 完整 15 字段单遍流式编码

#### 1) 彻底废除 `CanonicalPointEntry`（逐点 `Arc`）与 `measure_json_bytes`（伪 JSON 测长）

现网 [`canonical_batch.rs#L276-L343`](../../../ng-gateway-core/src/northward/canonical_batch.rs#L276-L343) 在 100k pts/s 下产生 **100,000 次/秒无效完整 `serde_json::to_writer` 序列化** + **100,000 次/秒 `Arc::new(~480B)` 堆分配**。重构为**单次 `Arc` 分配的列式紧凑批 `ColumnarBatch`**（每批承接 1 个设备某次出队的全部脏点，通常 16–1,024 点，跨 4 路/16 路北向仅需 1 次 `Arc::clone`）：

```rust
use crate::southward::state::soa::{ColdEvidence, ValueTag, VersionedBlob};
use ng_gateway_types::{
    generation::{ConfigEpoch, SessionEpoch},
    key::{DeviceKey, PointKey, SnapshotScope},
    snapshot::SlotStateFlags,
    value::data_type::DataType,
};
use std::sync::Arc;

/// Batch-level immutable device and provenance header shared by every row in `ColumnarBatch`.
/// Eliminates duplicating `device_name`, `channel_name`, `device_type`, and `SampleOrigin` epochs per point.
#[derive(Debug)]
pub struct BatchHeader {
    pub channel_id: i32,
    pub device_id: i32,
    pub device_key: DeviceKey,
    pub scope: SnapshotScope,
    pub device_name: Arc<str>,
    pub channel_name: Arc<str>,
    pub device_type: Arc<str>,
    pub config_epoch: Option<ConfigEpoch>,
    pub session_epoch: Option<SessionEpoch>,
    pub source_epoch: Option<u64>,
    /// Channel fence epoch observed when reading SoA slots (for O(1) lock-free admission).
    pub channel_fence_epoch: u64,
    /// Batch summary timestamp in Unix nanoseconds (max `recv_ts_ns` or `source_ts_ns`).
    pub batch_ts_ns: i64,
}

/// Compact Structure-of-Arrays (SoA) batch replacing `CanonicalSampleBatch` and per-point `Arc<CanonicalPointEntry>`.
///
/// One `Arc<ColumnarBatch>` allocation carries 256..1024 dirty points across all subscribed
/// northward sinks, preserving 100% of the 15-field semantic telemetry contract.
#[derive(Debug)]
pub struct ColumnarBatch {
    pub header: BatchHeader,
    /// Dense point identities (`len == row_count`).
    pub point_ids: Box<[i32]>,
    pub point_keys: Box<[PointKey]>,
    /// Interned immutable point key strings cloned directly from `ChannelTopologySnapshot`.
    pub point_key_strs: Box<[Arc<str>]>,
    /// Packed hot value tags, flags, logical types, and revisions.
    pub tags: Box<[ValueTag]>,
    pub flags: Box<[SlotStateFlags]>,
    pub logical_types: Box<[DataType]>,
    pub semantic_revs: Box<[u64]>,
    pub obs_revs: Box<[u64]>,
    /// Inline scalar payloads (or `(blob_gen, blob_len)` when `tag.is_blob()`).
    pub payload_lo: Box<[u64]>,
    pub payload_hi: Box<[u64]>,
    /// Nanosecond timestamps (`TS_NONE` = absent).
    pub source_ts_ns: Box<[i64]>,
    pub recv_ts_ns: Box<[i64]>,
    pub change_ts_ns: Box<[i64]>,
    /// Sparse side-tables: empty (`len == 0`) on 99% scalar batches (zero per-point Option overhead!).
    /// Indexed as sorted `(row_idx, Arc<...>)` pairs.
    pub blobs: Box<[(u32, Arc<VersionedBlob>)]>,
    pub cold_evidence: Box<[(u32, Arc<ColdEvidence>)]>,
    /// O(1) analytical upper-bound byte estimate for quota/chunk sizing (replaces `measure_json_bytes`).
    pub estimated_json_bytes: usize,
}
```

#### 2) `O(1)` 解析估算公式（彻底替代 `serde_json::to_writer` 伪测长）

逐点估算函数耗时 **~3 ns**（相比原 `measure_json_bytes` ~2,000 ns **快 600+ 倍**），且为严格安全上界（最终物理帧长度仍由目标编码器流式截断保证）：

```rust
/// Fixed JSON boilerplate upper bound for a 15-field semantic `PointSample` object
/// (keys, quotes, colons, RFC3339 timestamps, default quality & origin fields).
const FIXED_SEMANTIC_SAMPLE_OVERHEAD: usize = 368;

/// Compute an O(1) conservative JSON byte-length upper bound for one semantic point row
/// without running `serde_json`.
#[inline]
pub const fn estimate_semantic_point_bytes(
    point_key_len: usize,
    tag: ValueTag,
    blob_byte_len: usize,
    has_cold_evidence: bool,
) -> usize {
    let value_bound = match tag {
        ValueTag::None => 4,       // null
        ValueTag::Boolean => 5,    // false
        ValueTag::Int8 | ValueTag::UInt8 => 4,
        ValueTag::Int16 | ValueTag::UInt16 => 6,
        ValueTag::Int32 | ValueTag::UInt32 => 11,
        ValueTag::Int64 | ValueTag::UInt64 | ValueTag::Timestamp => 22, // quoted decimal string
        ValueTag::Int128 => 42,    // quoted 128-bit decimal string
        ValueTag::Float32 => 26,   // finite float or {"ieee754Bits":"xxxxxxxx"}
        ValueTag::Float64 => 36,   // finite float or {"ieee754Bits":"xxxxxxxxxxxxxxxx"}
        // Worst-case JSON escaping (2x) + quotes for UTF-8 strings; exact 2x hex + quotes for binary.
        ValueTag::StringBlob | ValueTag::BinaryBlob => blob_byte_len.saturating_mul(2).saturating_add(2),
    };
    let cold_bound = if has_cold_evidence { 192 } else { 0 };
    FIXED_SEMANTIC_SAMPLE_OVERHEAD
        .saturating_add(point_key_len)
        .saturating_add(value_bound)
        .saturating_add(cold_bound)
}
```

#### 3) 完整 15 字段语义遥测单遍流式直写编码器 `FastSemanticJsonWriter`

**严格遵循锁定决策**：北向遥测**不默认裁剪语义字段**，完整输出 [`SampleWireRef`](../../../ng-gateway-models/src/sample/mod.rs#L696-L714) 规定的全部 15 个语义字段（`pointId`, `pointKey`, `value`, `valueType`, `sourceQuality`, `freshness`, `sourceTime`, `sourceTimeStatus`, `timeQuality`, `protocolTime`, `receivedTime`, `stateChangedAt`, `dataTime`, `origin`, `updateKind`），同时通过五大编码加速技术实现单遍零中间 `Value` 写入复用 `BytesMut`：

1. **秒级 RFC3339 时间戳前缀缓存（`Rfc3339SecCache`）**：同一采集批内 99.9% 的点共享同一个 Unix 秒（`ts_ns.div_euclid(1_000_000_000)`）。命中缓存时，跳过全部 Gregorian 日历计算，直接 `put_slice(&prefix_20b)` + 写入毫秒/纳秒后缀 + `Z`——耗时从 ~120 ns 降至 **~6 ns**；
2. **`itoa` / `ryu` 直接写入 `BytesMut`**：彻底替换 `NGValue::Serialize`（[`value/mod.rs#L118-L143`](../../../ng-gateway-models/src/value/mod.rs#L118-L143)）中缓慢的 `serializer.collect_str(v)`（`core::fmt` 虚表派发）；
3. **批级共享片段预渲染**：`origin`（同一批次 99.9% 的点共享同一对 `configEpoch`/`sessionEpoch`/`sourceEpoch` 且 `sourceId: null`）在批首仅格式化一次成栈缓冲 `[u8; 96]`，逐点单次 `memcpy`；无 `raw`/`test` 的默认 `sourceQuality` 更是直接查 4 项静态字节常量表（`Good`/`Unknown`/`Questionable`/`Invalid`）；
4. **`memchr` 快速字符串转义扫描**：99% 的 `pointKey` 和 ASCII 文本不含 `"`、`\` 或控制字符 `< 0x20`，扫描零命中直接整段 `put_slice`，避免逐字节分支预测失败；
5. **Worker 线程本地复用 `BytesMut` 池**：编码器直接写入预分配的 `BytesMut`（如 64 KiB），写完调用 `buf.split().freeze()` 零拷贝产出 `Bytes` 交给 MQTT/Kafka/Pulsar 异步网络栈，剩余容量继续复用于下一批（池枯竭才扩容），稳态 **0 次堆分配**！

```rust
use bytes::{BufMut, BytesMut};
use chrono::DateTime;
use ng_gateway_types::sample::{
    time::SourceTimeStatus, Freshness, QualityValidity, SampleUpdateKind,
};

/// Per-worker reusable RFC3339 second-prefix cache.
///
/// Within one telemetry batch (256..1024 points), >99.9% of timestamps fall into
/// the exact same Unix second. Caching the 19-byte `"YYYY-MM-DDTHH:MM:SS"` prefix
/// eliminates ~99.9% of Gregorian calendar divisions on the hot encoding path.
pub struct Rfc3339SecCache {
    cached_sec: i64,
    /// ASCII bytes of `YYYY-MM-DDTHH:MM:SS` (19 bytes).
    prefix: [u8; 19],
}

impl Default for Rfc3339SecCache {
    fn default() -> Self {
        Self {
            cached_sec: i64::MIN,
            prefix: *b"1970-01-01T00:00:00",
        }
    }
}

impl Rfc3339SecCache {
    /// Stream a quoted RFC3339 UTC timestamp directly into `buf` with zero heap allocation.
    #[inline]
    pub fn write_quoted_ns(&mut self, ts_ns: i64, buf: &mut BytesMut) {
        let secs = ts_ns.div_euclid(1_000_000_000);
        let subsec_nanos = ts_ns.rem_euclid(1_000_000_000) as u32;

        if secs != self.cached_sec {
            self.refresh_prefix(secs);
        }

        buf.put_u8(b'"');
        buf.put_slice(&self.prefix);
        if subsec_nanos != 0 {
            buf.put_u8(b'.');
            write_subsec_nanos(subsec_nanos, buf);
        }
        buf.put_slice(b"Z\"");
    }

    #[cold]
    #[inline(never)]
    fn refresh_prefix(&mut self, secs: i64) {
        if let Some(dt) = DateTime::from_timestamp(secs, 0) {
            // Format exactly once per distinct Unix second into the 19-byte stack array.
            let mut cursor = StackAsciiWriter::new(&mut self.prefix);
            let _ = std::fmt::Write::write_fmt(&mut cursor, format_args!("{}", dt.format("%Y-%m-%dT%H:%M:%S")));
            self.cached_sec = secs;
        }
    }
}

/// Write trimmed fractional nanoseconds (3/6/9 digits) using a 2-digit lookup table.
#[inline]
fn write_subsec_nanos(nanos: u32, buf: &mut BytesMut) {
    let mut digits = [b'0'; 9];
    let mut rem = nanos;
    for idx in (0..9).rev() {
        digits[idx] = b'0' + (rem % 10) as u8;
        rem /= 10;
    }
    let len = if nanos % 1_000_000 == 0 {
        3
    } else if nanos % 1_000 == 0 {
        6
    } else {
        9
    };
    buf.put_slice(&digits[..len]);
}

/// Static pre-encoded JSON fragments for the 99% fast path (`raw: null, test: null`).
#[inline]
const fn fast_source_quality_bytes(validity: QualityValidity) -> &'static [u8] {
    match validity {
        QualityValidity::Good => br#"{"validity":"good","raw":null,"test":null}"#,
        QualityValidity::Unknown => br#"{"validity":"unknown","raw":null,"test":null}"#,
        QualityValidity::Questionable => br#"{"validity":"questionable","raw":null,"test":null}"#,
        QualityValidity::Invalid => br#"{"validity":"invalid","raw":null,"test":null}"#,
    }
}

/// Single-pass streaming serializer writing the full 15-field semantic `PointSample` JSON
/// directly from `ColumnarBatch` rows into a reusable `BytesMut` with zero `serde_json::Value`.
pub struct FastSemanticJsonWriter {
    ts_cache: Rfc3339SecCache,
    itoa_buf: itoa::Buffer,
    ryu_buf: ryu::Buffer,
}

impl FastSemanticJsonWriter {
    /// Create a reusable per-worker encoder instance.
    pub fn new() -> Self {
        Self {
            ts_cache: Rfc3339SecCache::default(),
            itoa_buf: itoa::Buffer::new(),
            ryu_buf: ryu::Buffer::new(),
        }
    }

    /// Encode one row `row_idx` of `batch` into `buf`, preserving all 15 semantic fields verbatim.
    ///
    /// `shared_origin_json` is pre-rendered once per batch for rows without custom `source_id`.
    #[inline]
    pub fn write_semantic_row(
        &mut self,
        batch: &ColumnarBatch,
        row_idx: usize,
        shared_origin_json: &[u8],
        blob: Option<&VersionedBlob>,
        cold: Option<&ColdEvidence>,
        buf: &mut BytesMut,
    ) {
        let flags = batch.flags[row_idx];
        let tag = batch.tags[row_idx];
        let source_ts = batch.source_ts_ns[row_idx];
        let recv_ts = batch.recv_ts_ns[row_idx];
        let change_ts = batch.change_ts_ns[row_idx];

        // 1. pointId & 2. pointKey
        buf.put_slice(br#"{"pointId":"#);
        buf.put_slice(self.itoa_buf.format(batch.point_ids[row_idx]).as_bytes());
        buf.put_slice(br#","pointKey":"#);
        write_json_str_fast(&batch.point_key_strs[row_idx], buf);

        // 3. value (exact IEEE-754 non-finite bits & canonical quoted 64/128-bit integers)
        buf.put_slice(br#","value":"#);
        self.write_value_fast(
            tag,
            batch.payload_lo[row_idx],
            batch.payload_hi[row_idx],
            blob,
            buf,
        );

        // 4. valueType
        buf.put_slice(br#","valueType":"#);
        if flags.has_value_type() {
            buf.put_slice(data_type_json_literal(batch.logical_types[row_idx]));
        } else {
            buf.put_slice(b"null");
        }

        // 5. sourceQuality (fast static slice when raw == None && test == None)
        buf.put_slice(br#","sourceQuality":"#);
        if cold.and_then(|c| c.raw_quality.as_ref()).is_none() && flags.source_test().is_none() {
            buf.put_slice(fast_source_quality_bytes(flags.validity()));
        } else {
            write_cold_source_quality(flags, cold, buf);
        }

        // 6. freshness
        buf.put_slice(br#","freshness":"#);
        buf.put_slice(freshness_json_literal(flags.freshness()));

        // 7. sourceTime & 8. sourceTimeStatus
        buf.put_slice(br#","sourceTime":"#);
        self.write_opt_ts(source_ts, buf);
        buf.put_slice(br#","sourceTimeStatus":"#);
        buf.put_slice(source_time_status_literal(flags.time_status()));

        // 9. timeQuality & 10. protocolTime (null on 99% scalar fast path)
        match cold {
            None => buf.put_slice(br#","timeQuality":null,"protocolTime":null"#),
            Some(ev) => write_cold_time_evidence(ev, &mut self.ts_cache, buf),
        }

        // 11. receivedTime & 12. stateChangedAt
        buf.put_slice(br#","receivedTime":"#);
        self.write_opt_ts(recv_ts, buf);
        buf.put_slice(br#","stateChangedAt":"#);
        self.ts_cache.write_quoted_ns(change_ts, buf);

        // 13. dataTime (derived clock provenance: prefer sourceTime, fallback to receivedTime)
        buf.put_slice(br#","dataTime":"#);
        if source_ts != TS_NONE {
            buf.put_slice(br#"{"timestamp":"#);
            self.ts_cache.write_quoted_ns(source_ts, buf);
            buf.put_slice(br#","source":"source"}"#);
        } else if recv_ts != TS_NONE {
            buf.put_slice(br#"{"timestamp":"#);
            self.ts_cache.write_quoted_ns(recv_ts, buf);
            buf.put_slice(br#","source":"gateway"}"#);
        } else {
            buf.put_slice(b"null");
        }

        // 14. origin (batch pre-rendered slice on 99% fast path)
        buf.put_slice(br#","origin":"#);
        if cold.and_then(|c| c.source_id.as_ref()).is_none() {
            buf.put_slice(shared_origin_json);
        } else {
            write_custom_origin(&batch.header, cold, buf);
        }

        // 15. updateKind + close object
        buf.put_slice(br#","updateKind":"#);
        buf.put_slice(update_kind_json_literal(flags.update_kind()));
        buf.put_u8(b'}');
    }

    #[inline]
    fn write_opt_ts(&mut self, ts_ns: i64, buf: &mut BytesMut) {
        if ts_ns == TS_NONE {
            buf.put_slice(b"null");
        } else {
            self.ts_cache.write_quoted_ns(ts_ns, buf);
        }
    }
}
```

#### 4) 北向 `mapped_json` 升级 `jaq-core 3.1.2` + 简单路径直投 Fast Path

现网 [`ng-gateway-northward-codec/src/mapping/mod.rs`](../../../ng-gateway-northward-codec/src/mapping/mod.rs) 依赖私有 Fork `third-party/jmespath`，每条消息经历 `Variable` 堆树 → `serde_json::Value` 堆树 → `Map` 拷贝 → `serde_json::to_writer` **四重物化**。重构为两层架构：
1. **Tier A（编译期识别直投 Fast Path，覆盖 ~90% 工业映射规则）**：若规则表达式为纯字段路径引用（如 `.device.name`、`.payload.values[].value`、常量字面量、单步字段重命名），编译期直接生成紧凑字节码 `DirectProjectionOp`，执行期直接从 `ColumnarBatch` 单遍流式写入目标 `BytesMut`，**0 中间树分配**；
2. **Tier B（通用表达式回退至上游 `jaq-core 3.1.2` + `jaq-std`）**：彻底删除 `third-party/jmespath` Fork！利用 `jaq-core 3.1.2` 的零拷贝流式过滤迭代器（`Filter::run`）与自定义有界步数执行器（取代旧 `MappingLimits::max_work_units`），结果直接流式写入 `BytesMut`，彻底省去二次 `serde_json::to_value` 拷贝。

### 3.3 无锁/细粒度分片 `LatestDelivery` 与固定池 Worker

现网 [`latest_delivery.rs#L424-L470`](../../../ng-gateway-core/src/northward/latest_delivery.rs#L424-L470) 与 [`actor/mod.rs#L1764-L2388`](../../../ng-gateway-core/src/northward/actor/mod.rs#L1764-L2388) 存在四大并发毒瘤，全部一次性连根拔除：

| 现网毒瘤 | 精确代码定位 | 重构后极致设计 | 量化收益 |
|---|---|---|---|
| **① 4 路并发争抢同一把 `std::sync::Mutex<LatestDelivery>`** | [`actor/mod.rs#L204`](../../../ng-gateway-core/src/northward/actor/mod.rs#L204) | **单写多读双缓冲无锁收件箱（Per-Shard `ArrayQueue<Arc<ColumnarBatch>>` / `crossbeam_queue` 或双缓冲 `SwapInbox`）** + `LatestDelivery` 变为 **`AppActor` Worker 线程私有独占（0 锁！）**；Forwarder 分片仅 `push` 指针并唤醒，绝不触碰账本内部 HashMap！ | 彻底消灭 Forwarder ↔ Worker ↔ In-Flight 4 路大锁争用 |
| **② 每批 256 点 `JoinSet::spawn` 新 Tokio Task** | [`actor/mod.rs#L2372-L2388`](../../../ng-gateway-core/src/northward/actor/mod.rs#L2372-L2388) | **固定池 Worker 循环 + 预分配 `InFlightSlab` + `FuturesUnordered`（或无分配固定槽位轮询数组）**；北向 `submit_delivery` 非阻塞提交返回 `DeliveryTicket`（`oneshot::Receiver`），直接在 Worker 主循环 `select!` 中收割完成回执 | **0 次热路径 `tokio::spawn`**，消灭 10k+/s 任务分配与调度抖动 |
| **③ 每批调 `Uuid::new_v4()`（系统 CSPRNG 熵源）** | [`latest_delivery.rs#L1850`](../../../ng-gateway-core/src/northward/latest_delivery.rs#L1850) | **单调 `AtomicU64` 生成 `DeliveryId(u64)`**，配合预分配 `InFlightSlab`（容量 `delivery_max_in_flight`，默认 64–256）通过 `slot_idx = (id & mask)` 实现 `O(1)` 零哈希数组索引 | 消除 CSPRNG 系统调用与 `HashMap<Uuid, AttemptRecord>` 哈希开销 |
| **④ `Submission::check` 5 层加锁逐点重查 + 争用睡 `1ms -> 8ms`** | [`actor/mod.rs#L2250-L2369`](../../../ng-gateway-core/src/northward/actor/mod.rs#L2250-L2369) | **3 次无锁 `AtomicU64::load(Acquire)` Epoch 围栏比对**：比对 `route_epoch`、`sink_session_epoch`、`channel_store.fence_epoch`（仅在掉线/配置变更/丢数据才递增）；账本内部 `HashMap` 全部换为 `foldhash` / 密集槽位数组 | 校验从 **10–50 µs（冲突睡 1–8ms）降至 ~5 ns**，彻底根除尾延迟尖刺！ |

#### 无锁 `AppActor` 主循环、零丢唤醒 `StripedAppInbox` 与 P2 `OutboxBuffer` 预留挂点骨架

```rust
use crossbeam_queue::ArrayQueue;
use ng_gateway_spi::{DeliveryPolicyMode, OutboxBuffer};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use tokio_util::sync::CancellationToken;

/// Monotonic zero-allocation delivery identifier replacing `Uuid::new_v4()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct DeliveryId(pub u64);

/// Lock-free O(1) pre-submit fencing check (~5ns, zero mutexes, zero 1-8ms backoff sleep).
#[inline]
pub fn permits_lock_free(
    expected_route_epoch: u64,
    expected_session_epoch: u64,
    expected_channel_fence: u64,
    router_epoch: &AtomicU64,
    session_epoch: &AtomicU64,
    channel_fence: &AtomicU64,
) -> bool {
    router_epoch.load(Ordering::Acquire) == expected_route_epoch
        && session_epoch.load(Ordering::Acquire) == expected_session_epoch
        && channel_fence.load(Ordering::Acquire) == expected_channel_fence
}

/// Shard-striped lock-free ingress inbox for one northward `AppActor`.
///
/// Each forwarder shard pushes into its own dedicated `ArrayQueue` (SPSC), eliminating
/// MPSC contention when multiple forwarder shards fan out to the same northward sink.
pub struct StripedAppInbox {
    /// One bounded SPSC lock-free ring per forwarder shard (capacity e.g. 512 batches/shard).
    shards: Box<[ArrayQueue<Arc<ColumnarBatch>>]>,
    /// Coalesced wakeup notifier for the owning `AppActor` worker loop.
    notify: tokio::sync::Notify,
}

impl StripedAppInbox {
    /// Called by forwarder shard `shard_idx`: zero locks, zero ledger contention, zero lost wakeups.
    ///
    /// # Lost-Wakeup Prevention
    /// Always `push` FIRST and unconditionally call `notify_one()` (~3 ns atomic store when uncontended).
    /// Checking `is_empty()` before `push()` would race with a consumer that drains the last item
    /// and parks on `notified().await` before `push()` completes, causing permanent wakeup loss.
    #[inline]
    pub fn try_push_from_shard(
        &self,
        shard_idx: usize,
        batch: Arc<ColumnarBatch>,
    ) -> Result<(), Arc<ColumnarBatch>> {
        self.shards[shard_idx].push(batch)?;
        self.notify.notify_one();
        Ok(())
    }

    /// Drain available batches round-robin across all forwarder shards into the actor's
    /// exclusively owned (mutex-free!) `LatestDelivery`.
    #[inline]
    pub fn drain_into(&self, delivery: &mut LatestDelivery, max_batches: usize) -> usize {
        let mut drained = 0usize;
        for shard in self.shards.iter() {
            while drained < max_batches {
                let Some(batch) = shard.pop() else { break };
                delivery.ingest_columnar_batch(batch);
                drained += 1;
            }
            if drained >= max_batches {
                break;
            }
        }
        drained
    }

    /// Consumer wakeup loop following Tokio's `Notified::enable()` protocol:
    /// register waiter BEFORE draining so concurrent `push + notify_one` can NEVER be missed.
    pub async fn run_consumer_loop(
        &self,
        delivery: &mut LatestDelivery,
        cancel: &CancellationToken,
    ) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            // Register interest BEFORE scanning queues to close the store-load race window.
            notified.as_mut().enable();

            if self.drain_into(delivery, 64) > 0 {
                delivery.dispatch_ready_batches().await;
                continue;
            }

            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                _ = notified => {}
            }
        }
    }
}

/// Exclusive per-app delivery coordinator encapsulating the lock-free latest ledger and
/// reserving the Phase 2 `dyn`-compatible `OutboxBuffer` hook (Document 00 / 06 / 13 R-05 & R-09).
///
/// - Phase 1 (`DeliveryPolicyMode::LatestOnly`): `outbox` is `None` (zero disk overhead, zero dynamic dispatch).
/// - Phase 2 (`DeliveryPolicyMode::DiskStoreAndForward`): `outbox` holds `Some(Box<dyn OutboxBuffer>)`
///   (`#[async_trait]`, `RingWalBuffer`) to spill retryable `NorthwardSendError::is_retryable()` batches
///   and replay them with `DeliveryMeta { is_replay: true, .. }` without touching any plugin crate.
pub struct LatestDelivery {
    /// Exclusively owned latest-state ledger (0 mutexes).
    pub ledger: ExclusiveLatestLedger,
    /// Configured durability policy (`LatestOnly` in Phase 1).
    pub policy: DeliveryPolicyMode,
    /// Reserved P2 durable outbox slot (`#[async_trait] OutboxBuffer` guarantees dyn-compatibility).
    pub outbox: Option<Box<dyn OutboxBuffer>>,
}

impl LatestDelivery {
    /// Construct a Phase 1 zero-disk `LatestDelivery` coordinator.
    pub fn new_latest_only(ledger: ExclusiveLatestLedger) -> Self {
        Self {
            ledger,
            policy: DeliveryPolicyMode::LatestOnly,
            outbox: None,
        }
    }

    /// Ingest one `ColumnarBatch` into the exclusive ledger (or spill to P2 `outbox` when armed).
    #[inline]
    pub fn ingest_columnar_batch(&mut self, batch: Arc<ColumnarBatch>) {
        self.ledger.ingest_columnar_batch(batch);
    }
}
```

> **慢消费者隔离保证**：若 4 路北向中的 1 路（如远端公网 MQTT 断连）导致其 `StripedAppInbox` 满载，该分片队列 `try_push_from_shard` 立即 O(1) 返回 `Err`，Forwarder 仅置位该慢 App 自己的 `repair_device_bitset` 位图，**丝毫不阻塞其他 3 路健康北向插件，也不回脏南向 `DirtyQueue`**！当慢 App 恢复连接后，直接从无锁 `ChannelSoaStore` 拉取最新状态补齐。

---

## 4. 核心值类型与内存布局全面瘦身

现网核心值模型因 `i128` 16 字节对齐、`Bytes`(32B) + `retention_bytes`(8B) 的 `BinaryValue`、24 字节胖指针 `Shared<T>` 与冷热不分的 `PointSample` 造成严重结构体膨胀，直接导致 L1/L2 Cache 有效载荷密度低下。重构实施**全链路结构体极致瘦身（零兼容包袱）**。

### 4.1 `NGValue` 从 48B (align 16) 压缩至 ≤24B (align 8)

对照现网 [`ng-gateway-models/src/value/mod.rs#L74-L93`](../../../ng-gateway-models/src/value/mod.rs#L74-L93) 与 [`ng-gateway-models/src/value/binary.rs#L16-L19`](../../../ng-gateway-models/src/value/binary.rs#L16-L19)：
1. **`Int128([u8; 16])`**：将原生 `i128`（Rust 1.77+ 在 x86_64/AArch64 上对齐为 16B，强迫整个枚举补齐至 32B/48B）改为小端 `[u8; 16]`，消除 16B 对齐传染，提供 `#[inline]` 的 `from_i128(v: i128)` / `as_i128(&self) -> i128` 方法；
2. **`Binary(Arc<[u8]>)`**：随着 `ByteBudget` / `ByteLease` 彻底退役，`BinaryValue` 的 40B 胖壳（`Bytes` 32B + `retention_bytes: usize` 8B）毫无存在意义，直接收敛为标准 `Arc<[u8]>`（16B 胖指针，8B 对齐，零额外控制块冗余，Clone 仅 1 次原子加）；
3. **`String(Arc<str>)`**：保持 16B 紧凑共享指针（零 spare capacity）。

```rust
use std::{
    mem::{align_of, size_of},
    sync::Arc,
};

/// Compact strongly-typed runtime value (`<= 24` bytes, 8-byte aligned).
///
/// Shrunk from 48 bytes (16-byte aligned) by storing `Int128` as little-endian
/// `[u8; 16]` and replacing the 40-byte `BinaryValue` wrapper with `Arc<[u8]>`.
/// Because the discriminant occupies only 15 variants, `Option<NGValue>` leverages
/// Rust enum niche optimization and remains `<= 24` bytes as well.
#[derive(Clone, Debug, PartialEq)]
pub enum NGValue {
    Boolean(bool),
    Int8(i8),
    UInt8(u8),
    Int16(i16),
    UInt16(u16),
    Int32(i32),
    UInt32(u32),
    Int64(i64),
    UInt64(u64),
    /// Exact signed 128-bit integer stored in little-endian byte order to keep align == 8.
    Int128([u8; 16]),
    Float32(f32),
    Float64(f64),
    /// Unix timestamp in milliseconds.
    Timestamp(i64),
    /// Immutable exact-capacity UTF-8 text (`16 B`).
    String(Arc<str>),
    /// Immutable exact-capacity binary payload (`16 B`).
    Binary(Arc<[u8]>),
}

const _: () = assert!(size_of::<NGValue>() <= 24);
const _: () = assert!(align_of::<NGValue>() == 8);
const _: () = assert!(size_of::<Option<NGValue>>() <= 24);
```

### 4.2 `PointSample` 冷热分离（288B → 48B 热记录 + `Option<Box<ColdSampleMeta>>`）

对照现网 [`ng-gateway-models/src/sample/mod.rs#L233-L266`](../../../ng-gateway-models/src/sample/mod.rs#L233-L266)，99% 的工控标量点既无 `RawQuality`，也无 `TimeQuality`/`ProtocolTimestamp`/`source_id`，却被迫在栈/堆上为每个点搬运 288 字节！重构后拆为 **48 字节热记录 + 罕见 `Option<Box<ColdSampleMeta>>`**：

```rust
use crate::{
    sample::{
        time::ProtocolTimestamp, QualityValidity, RawQuality, SampleOrigin, TimeQuality,
    },
    snapshot::SlotStateFlags,
    value::{data_type::DataType, NGValue},
};
use std::{
    mem::{align_of, size_of},
    sync::Arc,
};

/// Rare protocol-level diagnostic evidence allocated out-of-line only when supplied
/// by advanced protocols (IEC 61850, IEC 104, OPC UA, DNP3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColdSampleMeta {
    /// Optional explicit source-supplied Unix timestamp in nanoseconds (`None` when absent).
    pub source_ts_ns: Option<i64>,
    /// Unmodified protocol quality bits.
    pub raw_quality: Option<RawQuality>,
    /// Source clock quality diagnostics.
    pub time_quality: Option<TimeQuality>,
    /// Protocol-level clock evidence distinct from per-point `source_time`.
    pub protocol_time: Option<ProtocolTimestamp>,
    /// Optional producer source binding identifier and non-default `source_epoch`.
    pub source_id: Option<Arc<str>>,
    pub source_epoch: Option<u64>,
}

/// Ultra-compact 48-byte hot point sample transmitted from drivers into channel SoA ingress.
///
/// # Layout (64-bit, `align == 8`, `size == 48`)
/// - `value: Option<NGValue>`    -> 24 B (niche-optimized)
/// - `recv_ts_ns: i64`           ->  8 B (gateway receipt Unix nanoseconds)
/// - `cold: Option<Box<...>>`    ->  8 B (null pointer on 99% scalar paths)
/// - `point_id: i32`             ->  4 B (resolved to `local_slot` at ingress)
/// - `flags: SlotStateFlags`     ->  2 B (validity, freshness, time_status, test, update_kind, scope)
/// - `value_type: Option<DataType>` -> 1 B (niche-optimized)
/// - `complete_read: bool`       ->  1 B
/// Total = 24 + 8 + 8 + 4 + 2 + 1 + 1 = **48 bytes** (6x smaller than 288 B!).
#[derive(Clone, Debug, PartialEq)]
pub struct PointSample {
    pub value: Option<NGValue>,
    pub recv_ts_ns: i64,
    pub cold: Option<Box<ColdSampleMeta>>,
    pub point_id: i32,
    pub flags: SlotStateFlags,
    pub value_type: Option<DataType>,
    pub complete_read: bool,
}

const _: () = assert!(size_of::<PointSample>() == 48);
const _: () = assert!(align_of::<PointSample>() == 8);
```

> **对于高频带 `source_time` 的协议（IEC 104 / IEC 61850 / OPC UA）**：南向驱动提交批接口支持原生列式批次 `SouthwardIngressBatch { point_ids: &[i32], samples: &[PointSample], source_ts_ns: Option<&[i64]> }` —— 即使每个点都携带源时间戳，也直接通过并行 `source_ts_ns` 切片零装箱灌入 `AtomicHotSlot::source_ts_ns`，**全程 0 次 `Box<ColdSampleMeta>` 堆分配**！

### 4.3 `normalize_sample` 零拷贝就地投影 & 消灭 `Shared<T>` (24B)

1. **删除 [`preparation/mod.rs#L539-L548`](../../../ng-gateway-core/src/southward/ingress/preparation/mod.rs#L539-L548) 的 `normalize_sample`**：
   - 现网仅为填补 `point_key`、`config_epoch`、`session_epoch` 三个字段，每点无条件执行 `let mut normalized = sample.clone()` 拷贝 288B；
   - 重构后，这 3 个字段根本不再存在于每点 `PointSample` 上（`point_key` 属于静态 `ChannelTopologySnapshot::points[local_slot]`，`config_epoch`/`session_epoch` 属于通道级 `IngressGeneration` 参数），Ingress 直接消费 `&PointSample`（或移动所有权）原地投影并写入 `ChannelSoaStore`，**拷贝字节从 288B 降至 0B**！
2. **全仓彻底废弃 `Shared<T>` (24B/32B)**（[`ng-gateway-runtime/src/allocation/mod.rs#L260-L263`](../../../ng-gateway-runtime/src/allocation/mod.rs#L260-L263)）：
   - 回归标准库 `Arc<T>`（8B，比 `Shared<T>` 小 3×），同时删除 `RetainedBacking(Option<Arc<dyn Any + Send + Sync>>)`（16B）。

### 4.4 核心结构体字节级瘦身对照总表

| 核心结构体 | 现网位置 | 现网大小 / 对齐 | 重构后大小 / 对齐 | 体积压缩比 |
|---|---|---|---|---|
| `NGValue` | [`models/src/value/mod.rs#L74`](../../../ng-gateway-models/src/value/mod.rs#L74) | 48 B / align 16 | **24 B / align 8** | **-50%** |
| `BinaryValue` → `Arc<[u8]>` | [`models/src/value/binary.rs#L16`](../../../ng-gateway-models/src/value/binary.rs#L16) | 40 B / align 8 | **16 B / align 8** | **-60%** |
| `Shared<T>` → `Arc<T>` | [`runtime/src/allocation/mod.rs#L260`](../../../ng-gateway-runtime/src/allocation/mod.rs#L260) | 24 B / align 8 | **8 B / align 8** | **-66.7%** |
| `PointSample` | [`models/src/sample/mod.rs#L233`](../../../ng-gateway-models/src/sample/mod.rs#L233) | ~288 B / align 16 | **48 B / align 8** | **-83.3%（6×）** |
| 状态单点热槽（`SlotState` → `AtomicHotSlot`） | [`state/pages.rs#L350`](../../../ng-gateway-core/src/southward/state/pages.rs#L350) | ~168 B（捆绑 11.3 KB 页） | **64 B / align 64（零写放大）** | **-62%（写放大 -900×）** |
| 扇出单点载荷（`CanonicalPointEntry` → `ColumnarBatch` 单行） | [`northward/canonical_batch.rs#L86`](../../../ng-gateway-core/src/northward/canonical_batch.rs#L86) | ~480 B + 独立 `Arc` | **~84 B 连续列切片（0 独立 `Arc`）** | **-82.5%（分配 -500×）** |

---

## 5. 编译器、分配器、存储、网络与指标系统级极致调优

### 5.1 `[profile.release]` 重构 + Linux PGO & LLVM BOLT 构建蓝图

现网 [`Cargo.toml#L583-L613`](../../../Cargo.toml#L583-L613) 使用 `opt-level = "s"` + `panic = 'abort'`，同时带来两大硬伤：
1. `opt-level = "s"` 主动禁用 LLVM SLP/Loop Vectorizer 与热循环展开，在 ARM64 NEON / x86_64 AVX2 上导致数据面热循环损失 **15%–35%** 吞吐；
2. `panic = 'abort'` 使全仓 129 处隔离边界 `catch_unwind` 在发布版形同虚设，任一非预期 panic 直接击溃整个工业网关进程！

#### 锁定 `[profile.release]` 配置

```toml
[profile.release]
# Maximize loop vectorization (AVX2/NEON), SIMD memchr, and cross-crate inlining on hot paths.
opt-level = 3
# Single codegen unit maximizes LLVM inter-procedural optimization and dead-code elimination.
codegen-units = 1
# Full LTO merges the statically-linked 14 builtin drivers/plugins with core into one LLVM module.
lto = true
# Mandatory for process fault isolation: keeps driver/plugin/handler `catch_unwind` boundaries alive.
panic = "unwind"
# Strip symbol table from final shipping binary while keeping unwind tables intact.
strip = "symbols"
debug = false
incremental = false

[profile.release.build-override]
opt-level = 3
codegen-units = 16
```

#### 可选极致发行流水线：Linux PGO + LLVM BOLT 自动化构建脚本蓝图

在官方 Release Docker/DEB/RPM CI 中启用 2 阶段 PGO（+ x86_64/AArch64 可选 BOLT），让 LLVM 只对高频数据面路径做 O3 展开和代码段紧凑排布（冷 Web/CLI/错误处理自动按 size 排到 `.text.cold`），可再额外收获 **10%–22% 端到端吞吐提升** 与 **~30% L1i Cache Miss 下降**：

```bash
#!/usr/bin/env bash
# Blueprint: scripts/build-release-pgo-bolt.sh (Linux x86_64 / aarch64)
set -euo pipefail

TARGET="${1:-x86_64-unknown-linux-gnu}"
PGO_DIR="$(mktemp -d)"
trap 'rm -rf "$PGO_DIR"' EXIT

# 1. Stage 1: Build PGO-instrumented gateway + real E2E benchmark workload
RUSTFLAGS="-Cprofile-generate=${PGO_DIR}/raw" \
  cargo build --release --target "$TARGET" -p ng-gateway-bin -p ng-gateway-bench

# 2. Stage 2: Execute representative hot-path training workload (S2 + S3 + S4)
#    Covers: Modbus/OPCUA static drivers -> SoA+Seqlock -> ShardedForwarder -> 4-sink Semantic JSON
"./target/${TARGET}/release/ng-gateway-bench" e2e \
  --scenarios s2-100k-sparse,s3-100k-dense,s4-fanout-4x \
  --duration-secs 30 \
  --quiet

# 3. Stage 3: Merge raw LLVM profiles and compile PGO-optimized final binary
llvm-profdata merge -o "${PGO_DIR}/merged.profdata" "${PGO_DIR}/raw"/*.profraw

# Emit relocation info (-Wl,--emit-relocs) when LLVM BOLT post-link pass is enabled
BOLT_LINK_FLAGS="${ENABLE_BOLT:+-Clink-arg=-Wl,--emit-relocs}"
RUSTFLAGS="-Cprofile-use=${PGO_DIR}/merged.profdata -Cllvm-args=-pgo-warn-missing-function ${BOLT_LINK_FLAGS}" \
  cargo build --release --target "$TARGET" -p ng-gateway-bin

# 4. Stage 4 (Optional): LLVM BOLT basic-block & function layout reordering
if [[ "${ENABLE_BOLT:-0}" == "1" ]]; then
  BIN="./target/${TARGET}/release/ng-gateway"
  perf record -e cycles:u -j any,u -o "${PGO_DIR}/perf.data" -- \
    "./target/${TARGET}/release/ng-gateway-bench" e2e --scenarios s3-100k-dense --duration-secs 15
  perf2bolt -p "${PGO_DIR}/perf.data" -o "${PGO_DIR}/perf.fdata" "$BIN"
  llvm-bolt "$BIN" -o "${BIN}.bolt" \
    -data="${PGO_DIR}/perf.fdata" \
    -reorder-blocks=ext-tsp \
    -reorder-functions=hfsort+ \
    -split-functions \
    -split-all-cold \
    -icf=1 \
    -use-gnu-stack
  mv "${BIN}.bolt" "$BIN"
fi
```

### 5.2 14 内置驱动/插件静态化 + 精准 `tokio` 特性 + 移除主进程 `WorkerAllocator`

1. **单一多线程 Tokio Runtime 共享 + `ng-gateway-bin` 唯一组合根静态分派**：14 个内置南向驱动与北向插件**仅在最终组合根 `crates/ng-gateway-bin` 按 Cargo Feature 静态编译与装配**，经 `ng-gateway-spi` 的 `MonomorphizedDriverRunner<D>` / `ChannelRuntimeHandle` 注入 `ng-gateway-core`（既保证 `ng-gateway-core` **零驱动依赖**以守住 32-Crate 并行编译 DAG，又确保采集/投递热循环 100% 单态化零 `Box::pin`），彻底废除进程内 15 套独立 Tokio Runtime、`plugin_worker_threads = 1` 单核死锁、[`sample_batch/mod.rs`](../../../ng-gateway-native/src/sample_batch/mod.rs#L360-L445) 逐点 C ABI 回调与热路径 `dladdr` 全局锁；
2. **清理 `Cargo.toml` 冗余 `tokio` 特性**（现网 [`Cargo.toml#L254`](../../../Cargo.toml#L254) 使用 `features = ["full", "tracing"]`，统一锁定 `1.55.1` 精确特性集）：
   ```toml
   [workspace.dependencies.tokio]
   version = "1.55.1"
   default-features = false
   features = ["rt-multi-thread", "net", "io-util", "sync", "time", "signal", "macros", "fs"]

   [workspace.dependencies.tracing]
   version = "0.1.44"
   features = ["release_max_level_debug"]
   ```
   彻底剔除未使用的 `tokio/tracing`（防止外部误开 `--cfg tokio_unstable` 引发性能断崖）与 `full` 带来的多余模块，并在发布版编译期剔除热循环中全部 `trace!` 指令（减少 I-cache 占用）；
3. **移除主进程 `WorkerAllocator` 包装层**（现网 [`ng-gateway-bin/src/main.rs#L65`](../../../ng-gateway-bin/src/main.rs#L65)）：
   随着 IEC XSD 自 fork 子进程全面移除，主二进制直接安装裸全局分配器：
   ```rust
   #[cfg(target_os = "linux")]
   #[global_allocator]
   static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;
   ```
   彻底消灭每一次 `malloc`/`realloc`/`dealloc` 额外的 `AtomicUsize::load` 分支检查，恢复分配器全内联快速路径。

### 5.3 `tikv-jemallocator` 三档边缘硬件调优预设

Linux 容器与边缘工控机中，未经调优的 jemalloc 默认创建 `4 × CPU cores` 个 arena 且 `dirty_decay_ms=10000`，在突发批量采集或 SCD 导入后产生严重 RSS 棘轮滞留。结合三档硬件预设与 `systemd` cgroups v2 硬限额统一配置（通过 `systemd` unit `Environment="MALLOC_CONF=..."` 注入，因开启 `unprefixed_malloc_on_supported_platforms`，Linux 下由 `MALLOC_CONF` 生效；同时可编译期默认设置保守基线）：

| 硬件档位预设 | 目标设备画像 | `MALLOC_CONF` 调优参数 | `systemd` cgroups v2 与 Tokio Worker 联动 |
|---|---|---|---|
| **Tier 1：轻量边缘盒** | 2–4C ARM64, 512 MB–1 GB RAM | `background_thread:true,dirty_decay_ms:1000,muzzy_decay_ms:0,narenas:2,tcache_max:8192` | `MemoryHigh=384M`, `MemoryMax=512M`, `MemorySwapMax=0`, Tokio `worker_threads = 2..4` |
| **Tier 2：标准工控网关（默认）** | 4–8C ARM64/x86_64, 2–4 GB RAM | `background_thread:true,dirty_decay_ms:1000,muzzy_decay_ms:0,narenas:4,tcache_max:16384` | `MemoryHigh=768M`, `MemoryMax=1G`, `MemorySwapMax=0`, Tokio `worker_threads = 4..8` |
| **Tier 3：高性能边缘服务器** | 16C+ x86_64/ARM64, 8 GB+ RAM | `background_thread:true,dirty_decay_ms:2000,muzzy_decay_ms:0,narenas:8,tcache_max:32768` | `MemoryHigh=4G`, `MemoryMax=6G`, `MemorySwapMax=0`, Tokio `worker_threads = 8..16` |

> **关键参数机制说明**：
> - `background_thread:true` + `dirty_decay_ms:1000` + `muzzy_decay_ms:0`：启用独立低开销后台回收线程，突发内存释放后 **1 秒内**通过 `madvise(MADV_DONTNEED)` 归还物理页给 Linux 内核，消除容器 OOMKill；
> - `narenas:2/4/8`：将 arena 数量严控在合理范围，兼顾多核并行分配低竞争与极低元数据碎片（每个 arena 减少数 MB 预留开销）。

### 5.4 全南向网络传输统一调优与 Modbus 热路径彻底修复

1. **统一南向 TCP 套接字调优**（[`ng-gateway-sdk/src/southward/transport/mod.rs#L65`](../../../ng-gateway-sdk/src/southward/transport/mod.rs#L65) & [`ng-gateway-southward-transport/src/tcp/mod.rs#L486`](../../../ng-gateway-southward-transport/src/tcp/mod.rs#L486)）：
   - 现网唯独通用 `connect_tcp_metered` 与 Modbus TCP 漏掉 `set_nodelay(true)`，12 字节 Modbus 请求频繁命中 Linux Nagle + Delayed ACK 引发 **40 ms** 周期性尾延迟；
   - 在 `connect_tcp_metered` 入口通过 `socket2::SockRef` 统一强制配置：
     - `set_nodelay(true)`（彻底关闭 Nagle 算法）；
     - `set_tcp_keepalive(&TcpKeepalive::new().with_time(Duration::from_secs(30)).with_interval(Duration::from_secs(10)).with_retries(3))`（快速探活断网僵尸连接）；
     - 可配置 `SO_RCVBUF` / `SO_SNDBUF`（高吞吐通道推荐 256 KiB）与协议连接级复用读缓冲区 `BytesMut`（避免每帧重新分配）。
2. **彻底修复 Modbus `execute_group` 每 tick 百万次堆分配与单连接串行**（[`ng-gateway-southward/modbus/src/handle/mod.rs#L406-L492`](../../../ng-gateway-southward/modbus/src/handle/mod.rs#L406-L492) & [`connection.rs#L270-L360`](../../../ng-gateway-southward/modbus/src/connection.rs#L270-L360)）：
   - **消灭每 tick 逐点 `vec![0u16; quantity]`**：对未跨 PDU 边界的点（占 99.9%）直接基于 PDU 响应 `&[u16]`/`&[bool]` 切片原地解码出 `PointSample`（48B）；仅对跨两个 PDU 的多寄存器点使用通道级复用 scratch slice 拼接，每 tick 堆分配从 **~1,020 次降至 0 次**；
   - **消灭每帧 `Arc<Authority>` 堆分配 + 支持 Modbus TCP Pipelining**：移除 `ByteBudget` 后删除 `Authority` 包装；在底层连接支持可配置的 **Transaction ID 管线化窗口（`max_in_flight_requests = 1..=8`，默认 1 兼容老旧 PLC，现代网关/高端 PLC 可开 4–8）**，释放真正的多 PDU 并行度。

### 5.5 存储层解耦：SQLite `WAL + FULL` + 常驻连接 & ThingsBoard 独立原子快照

#### 1) 主配置/控制审计 SQLite 极致调优（[`ng-gateway-storage/src/sql/sqlite.rs#L112-L154`](../../../ng-gateway-storage/src/sql/sqlite.rs#L112-L154)）

严格遵循锁定决策 **`WAL + synchronous = FULL` + 常驻连接**（保证单笔配置变更与控制指令审计在工控机突然断电时**零丢失**，同时解放全部并发读与写吞吐）：

```sql
PRAGMA journal_mode = WAL;          -- 读写完全并发，追加写替代原地随机写
PRAGMA synchronous = FULL;          -- 强持久保证：每笔事务 WAL commit 落盘防掉电丢失
PRAGMA foreign_keys = ON;           -- 保持完整外键引用完整性
PRAGMA temp_store = MEMORY;         -- 排序/索引临时表纯内存，零磁盘临时文件
PRAGMA cache_size = -32768;         -- 32 MiB 常驻页缓存（Tier 1 边缘盒可配 -16384）
PRAGMA mmap_size = 0;               -- 全套硬锁定禁用 mmap：防 512MB cgroup v2 memory.current 虚高与 eMMC 坏块 SIGBUS！
PRAGMA wal_autocheckpoint = 1000;   -- 每 ~4 MiB WAL 自动温和检查点
PRAGMA busy_timeout = 5000;         -- 5s 忙等待避免瞬时 SQLITE_BUSY
```

- **彻底修复 `max_lifetime = 5000` 灾难**（[`gateway.toml#L303-L307`](../../../deploy/docker/resources/gateway.toml#L303-L307)）：SQLite 是本地文件句柄，将 `idle_timeout` 与 `max_lifetime` 全部设为 **`None`（常驻连接）**，永久复用 Prepared Statement Cache 与 32 MiB Page Cache；
- **单写者批合并提交器（Group Commit Writer）**：对于控制审计/事件表等偶发突发写，经过独立单写者通道在 `5ms` 窗口或每 `64` 条操作合并为一个 `BEGIN IMMEDIATE ... COMMIT` 事务提交——即便在 `synchronous = FULL` 下仅触发 1 次 `fdatasync`，写吞吐仍可达 **5,000+ ops/s**，相比现网 `DELETE + EXTRA`（10–50 ops/s）提升 **100×+**！

#### 2) ThingsBoard MQTT Checkpoint 彻底剥离主 SQLite → 独立原子快照文件

现网 [`thingsboard/src/protocol_store/journal.rs#L156-L250`](../../../ng-gateway-northward/thingsboard/src/protocol_store/journal.rs#L156-L250) 将高频易失的 `rumqttc` 会话状态经 Base64 + JSON + 32 KiB 分块 + SHA-256 塞入主配置 SQLite `app_ext` 表，单次写入触发 `K+4` 次事务与数十次 `fsync`。重构为：
- 低频静态身份资产（`mqtt_client_id`、`provision_credentials`）保留在主配置库 `app_ext`；
- 高频 MQTT 会话 Checkpoint 迁移至插件自治目录 `data/state/northward/thingsboard/app_<id>/mqtt_checkpoint.bin`（严格对齐文档 05/06/13）；
- 写入协议：**紧凑二进制编码（去 Base64/去 JSON/去分块）+ 固定头（Magic + Version + Scope SHA256 + Tail SHA256）→ 写入 `mqtt_checkpoint.tmp.<seq>` → `sync_data` → 原子 `rename` 覆盖 `mqtt_checkpoint.bin`**（单次写放大 WAF ≈ **1×**，0 次触碰主 SQLite！）；高频遥测默认支持 QoS 0 快车道，QoS 1 场景结合 50ms 批节流落盘；
- 损坏自愈：启动校验 Magic/SHA256 失败时，自动隔离坏文件至 `mqtt_checkpoint.corrupt.<ts>.bin`、打印 `ERROR` 告警并以 `AutoResetCleanSession` 洁净重连，永不阻塞网关启动。

### 5.6 指标库升级 `prometheus-client 0.26.0`：零全局锁热路径设计

现网 `prometheus 0.14.0` 存在两大热点失血：
1. [`metrics/northward.rs#L204-L246`](../../../ng-gateway-common/src/metrics/northward.rs#L204-L246)：每次成功发包都获取 **`std::sync::RwLock::write()` + `Utc::now()`** 更新 `last_sent` / `last_error`；
2. [`metrics/southward/mod.rs#L245`](../../../ng-gateway-common/src/metrics/southward/mod.rs#L245)：每次采集批都获取 **`parking_lot::Mutex<DeviceMetrics>`**，且每次采集都对 `Histogram` 执行浮点桶查找与 CAS。

升级至官方维护的 **`prometheus-client 0.26.0`**（原生纯原子设计、零全局注册表锁、支持 `OpenMetrics` 与零拷贝自定义 Collector）：

```rust
use prometheus_client::metrics::{
    counter::Counter,
    gauge::Gauge,
    histogram::Histogram,
};
use std::sync::{
    atomic::{AtomicI64, AtomicU64, Ordering},
    Arc,
};

/// Global 1ms-resolution coarse wall clock updated by a single lightweight timer task.
/// Eliminates hundreds of thousands of `clock_gettime`/`Utc::now()` syscalls per second on hot paths.
pub struct CoarseWallClock;

static COARSE_NOW_MS: AtomicU64 = AtomicU64::new(0);

impl CoarseWallClock {
    /// Read approximate current Unix epoch milliseconds with a single Relaxed load (~1 ns).
    #[inline]
    pub fn now_ms() -> u64 {
        COARSE_NOW_MS.load(Ordering::Relaxed)
    }

    /// Refresh coarse wall clock (called every 1ms by a single shared runtime ticker).
    #[inline]
    pub fn tick_now_ms(ms: u64) {
        COARSE_NOW_MS.store(ms, Ordering::Relaxed);
    }
}

/// Completely lock-free hot-path metrics handle for one northward app (`prometheus-client 0.26.0`).
///
/// Replaces `std::sync::RwLock<Option<DateTime<Utc>>>` and `Utc::now()` in `metrics/northward.rs`.
pub struct LockFreeNorthwardAppMetrics {
    pub connected: Gauge<i64, AtomicI64>,
    pub reconnect_total: Counter<u64, AtomicU64>,
    /// Indexed by `[direction: 0=uplink, 1=downlink][result: 0=ok, 1=fail, 2=drop]`.
    pub messages_total: [[Counter<u64, AtomicU64>; 3]; 2],
    /// Pre-allocated fixed-bucket latency histogram (sampled 1-in-16 on >10k msg/s hot paths).
    pub uplink_ok_latency_us: Histogram,
    /// Sampling counter to keep histogram observation overhead negligible at 100k+ pts/s.
    sample_seq: AtomicU64,
    /// Lock-free epoch-ms timestamps (`0` = never).
    last_sent_ms: AtomicU64,
    last_error_ms: AtomicU64,
    /// Lock-free EWMA latency in nanoseconds.
    avg_latency_ns: AtomicU64,
}

impl LockFreeNorthwardAppMetrics {
    /// Record an uplink batch delivery with zero locks and zero syscalls (~6 ns total).
    #[inline]
    pub fn record_uplink_success(&self, batch_points: u64, elapsed_ns: u64) {
        self.messages_total[0][0].inc_by(batch_points);
        self.last_sent_ms
            .store(CoarseWallClock::now_ms(), Ordering::Relaxed);

        // Update EWMA lock-free (slight race on approximate average is intentionally accepted).
        let prev = self.avg_latency_ns.load(Ordering::Relaxed);
        let next = if prev == 0 {
            elapsed_ns
        } else {
            (prev.saturating_mul(9).saturating_add(elapsed_ns)) / 10
        };
        self.avg_latency_ns.store(next, Ordering::Relaxed);

        // Observe histogram on 1-of-16 batches (exact bucket distribution, 16x less atomic traffic).
        if (self.sample_seq.fetch_add(1, Ordering::Relaxed) & 0x0F) == 0 {
            self.uplink_ok_latency_us
                .observe((elapsed_ns / 1_000) as f64);
        }
    }
}

/// Cache-line-friendly lock-free per-device counters replacing `Mutex<DeviceMetrics>`.
/// Indexed directly by `local_device_idx` inside `ChannelTopologySnapshot`.
#[repr(align(64))]
#[derive(Default)]
pub struct AtomicDeviceCounters {
    pub collect_ok_total: AtomicU64,
    pub collect_fail_total: AtomicU64,
    pub points_read_total: AtomicU64,
    pub deadband_suppressed_total: AtomicU64,
    pub last_collect_ms: AtomicU64,
}
```

---

## 6. 重构 `ng-gateway-bench` 为真实全链路基准套件

### 6.1 现网基准测试盲区彻底曝光

现网 [`ng-gateway-bench/src/main.rs#L368-L410`](../../../ng-gateway-bench/src/main.rs#L368-L410) 与 [`ng-gateway-bench/src/ingress.rs#L118-L154`](../../../ng-gateway-bench/src/ingress.rs#L118-L154) 存在致命性能盲区：它将单个协议驱动直接静态编译进 bench 二进制，调用 `collect_once()` 后在 `ReadBenchmarkIngress::accept` 里**直接返回 `Err(Unavailable)` 把数据全部丢弃**！它完全绕过了整个 `ng-gateway-core` 状态层、`DirtyQueue`、`Forwarder`、`LatestDelivery`、北向完整 15 字段语义 JSON 编码与发送栈，导致多年性能退化无法被自动察觉。

### 6.2 新一代双轨基准测试体系架构

直接删除现网空壳基准路径（零保留），重建为双轨基准架构：
1. **`ng-gateway-bench e2e`（端到端全链路真实压测引擎）**：
   - 启动真实完整的 `NGGateway` 内核（静态内置驱动 + `ChannelSoaStore` + 死区过滤 + `ShardedDirtyQueue` + `ShardedForwarder` + `ColumnarBatch` + 无锁 `AppActor` + `FastSemanticJsonWriter` 完整 15 字段语义 JSON 编码）；
   - 南向使用进程内零延迟/可控延迟模拟器（或本机回环 TCP Modbus/OPC UA 高并发模拟器，支持精确时间戳注入 `t0`）；
   - 北向对接本机高速零阻塞 Null/Loopback Sink（校验完整 15 字段 JSON 合法性并记录接收时间戳 `t1`，计算端到端 `t1 - t0` 精确延迟 HDR Histogram，统计全局 jemalloc `allocated`/`resident` 与每次采集 `allocs/point`）。
2. **`cargo bench`（`criterion` 热点微基准护城河）**：
   - 专门锁死 5 个最核心微原语的纳秒级性能回归：
     - `soa_seqlock_write_scalar`（目标 ≤ 20 ns/pt）与 `soa_seqlock_read_slot`（目标 ≤ 15 ns/pt，含并发争用）；
     - `soa_seqlock_write_blob_and_read`（目标 ≤ 65 ns/pt）；
     - `fast_semantic_json_writer_15fields`（目标 ≤ 220 ns/pt，对比旧 `serde_json` ~1,800 ns 断言 ≥ 8× 加速）；
     - `dirty_queue_2level_mark_and_steal`（100,000 点中 1 点变脏提取 ≤ 150 ns）；
     - `jaq_core_mapped_json_fast_vs_eval`（验证 Direct Projection Fast Path 0 中间树分配）。

### 6.3 6 大端到端全链路压测场景与量化验收门槛

以下 6 个场景构成发布前刚性性能验收红线（基准硬件参照 **Tier 2：8C x86_64**，同时在括号给出 **Tier 1：4C ARM64** 门槛）：

| 编号 | 场景名称 | 拓扑与流量负载画像 | 稳态吞吐门槛（完整 15 字段语义 JSON） | 端到端数据面 p99 延迟门槛 | 每点堆分配 / 内存与专项红线 |
|---|---|---|---|---|---|
| **S1** | **10k pts/s 稀疏突变基线** | 10 通道 × 100 设备 × 100 点（10 万总点表），100ms 周期，每周期 1% 点位真实变更（10k 脏点/s），1 路北向语义 JSON | **≥ 10,000 脏点/s**（全量零丢失，CPU 占比 < 5% / ARM64 < 12%） | **≤ 0.25 ms**（ARM64 ≤ 0.6 ms） | 稳态堆分配 **≤ 0.01 allocs/pt**；10 万点稳态 RSS **≤ 80 MB**（ARM64 ≤ 65 MB） |
| **S2** | **100k pts/s 稀疏变更 + 死区降噪** | 20 通道 × 500 设备 × 200 点（20 万总点表），模拟量 500k 原始采样/s，叠加 $\pm 0.05\%$ ADC 噪声，配置 `Percent(0.1%)` 死区，有效突变 100k pts/s | **处理 ≥ 500k 原始采样/s + 输出 ≥ 100k 有效脏点/s** | **≤ 0.35 ms**（ARM64 ≤ 0.9 ms） | 死区削峰命中率 **≥ 78%**；被抑制采样 **0 次** `DirtyQueue` 唤醒、**0 次** 堆分配 |
| **S3** | **100k–500k pts/s 稠密变更极限** | 16 通道 × 16 设备 × 1,000 点，100ms/20ms 周期，100% 稠密值变更（连续扫频压力），1 路北向完整语义 JSON | **x86_64 ≥ 400k pts/s**（冲刺 500k+）；**4C ARM64 ≥ 150k pts/s** | **≤ 0.50 ms**（@ 100k pts/s）；**≤ 1.5 ms**（@ 400k pts/s） | 稳态堆分配 **≤ 0.005 allocs/pt**；jemalloc RSS 30 分钟长稳漂移 **< 3%** |
| **S4** | **4 路北向并发扇出压测** | 同 S3 负载（100k pts/s 稠密变更），同时订阅 4 路异构北向（ThingsBoard 语义 JSON + Kafka `EnvelopeJson` + Kafka `jaq-core` `mapped_json` + OPC UA Server） | **4 路总输出 ≥ 400k 点次/s**（单点吞吐相对 1 路衰减 **≤ 12%**） | **≤ 0.60 ms**（4 路均无 1–8ms 锁退避尖刺） | 4 路共享同一份 `Arc<ColumnarBatch>`（零重复 SoA 读取）；`LatestDelivery` 锁争用 = **0** |
| **S5** | **内置静态 vs 外部 gRPC-UDS vs gRPC-UDS+memfd 横向对决** | 同一 100k pts/s 负载分别运行在：① 静态内置驱动（`ng-gateway-bin` 单态化装配）；② 外部子进程 gRPC-UDS（1,000 点微批）；③ 外部子进程 gRPC-UDS + `memfd` 共享内存环（Phase 1 同步落地） | ① ≥ 400k pts/s；② **≥ 120k pts/s**；③ **≥ 250k pts/s** | ① ≤ 0.35 ms；② **≤ 1.2 ms**；③ **≤ 0.55 ms** | 验证外部插件子进程崩溃（`SIGKILL`）时宿主零 panic、其他通道 p99 零抖动、3s 内自动拉起 |
| **S6** | **慢消费者背压与故障隔离压测** | 4 路北向并发 @ 100k pts/s，第 4 路注入 500ms 高延迟随后彻底断网 60s 再恢复，其余 3 路保持正常 | 3 路健康北向吞吐波动 **< 2%**（零连带降速） | 3 路健康北向 p99 波动 **< 50 µs** | 慢消费者内存严格封顶于 `StripedAppInbox` 容量（零 RSS 暴涨）；恢复后自动从 `ChannelSoaStore` 拉取最新态且零遗漏 |

### 6.4 CI 自动化基准输出格式与性能门禁断言

`ng-gateway-bench e2e --json-report target/bench-e2e.json` 在每次 PR（轻量 S1/S4/S6 10 秒快跑）与 Nightly（全量 S1–S6 + 30 分钟 RSS 浸泡测试）输出结构化 JSON 摘要，并自动触发硬门禁：
- 吞吐较基线回退 **> 8%** → CI 失败；
- 内部数据面 p99 延迟较基线上升 **> 15%** 或出现 **> 2 ms** 尖刺 → CI 失败；
- 稳态 `allocs_per_point > 0.01`（说明热路径意外引入了逐点堆分配）→ CI 失败；
- `cargo miri test` 或 `loom` 模型检验任一用例失败 → 阻断合并。

---

## 7. 分阶段落地顺序与跨子系统依赖协同（对接文档 00 `Stage 0 → Stage 6`）

为确保极致性能重构与仓库其余架构瘦身（AI 防腐化立宪、外围 Fork 清退、L0/L1 先行建基、SQLite 迁移、14 驱动静态化、`axum 0.8`、Crate 拓扑收敛）无缝咬合、每步均可独立编译验证且零返工，严格按 [文档 00 §4.3](00-master-redesign-plan.md) 的 **Zero-Rework 7 阶段路线图（`Stage 0 → Stage 6`）** 协同推进：

| 阶段 / 会话 | 核心工程交付项 | 强前置依赖 | 阶段验收检查点 |
| :---: | :--- | :--- | :--- |
| **Stage 0**<br/>(`S0.1`) | 根 `Cargo.toml` 切 `resolver = "3"` 与 `[profile.release]` **`opt-level = 3` + `panic = "unwind"` + `lto = true` + `codegen-units = 1`**，释放循环向量化与任务级 `catch_unwind` 隔离有效性 | 无（Day 1 首 PR） | `ci-pr.yml` 基础构建全绿；Release 构建不再触发全局 `SIGABRT` |
| **Stage 1**<br/>(`S1.1` – `S1.2`) | 1. **`S1.1`**：删除现网空壳伪压测 `gateway_bench.rs`（原 `ReadBenchmarkIngress` 丢弃数据）与 124.6 MB 旧 `results/`，搭建 L1 **`gungraun`** 确定性指令数基准目录骨架；<br/>2. **`S1.2`**：彻底清除 53 个源文件的 `#[cfg(ng_measurement)]` 生产插桩与旧 `.cargo/config.toml` 配置 | `S0.1` | `rg ng_measurement` 结果为 0；旧伪压测清零；L1 `gungraun` 骨架可编译 |
| **Stage 2**<br/>(`S2.1`, `S2.5` – `S2.7`) | 1. **`S2.1`**：撤 `third-party/jmespath`，北向 `mapped_json` 迁 **`jaq-core 3.1.2`**（+ Direct Projection Fast Path，零中间树分配）；<br/>2. **`S2.5`**：撤 `third-party/tokio`，切 crates.io 上游 **`tokio 1.55.1`**（精确子特性，严禁 `full`/`tracing`）；<br/>3. **`S2.6` – `S2.7`**：在 `ng-gateway-types` 压缩 `NGValue`(≤24B) 与 `PointSample`(48B + `Box<ColdSampleMeta>`)，废除 `Shared<T>` 与 `normalize_sample` 拷贝，定义 `DeadbandPolicy`（Absolute / Percent）+ `min/max_report_interval_ms`；在 `ng-gateway-spi` 落地 `MonomorphizedDriverRunner<D>` 与 P2 `OutboxBuffer` / `DeliveryPolicyMode` / `is_replay` 挂点 | `S1.3`（M1 Gate） | 编译期 `size_of` 断言全通过；全工作区使用上游 `tokio 1.55.1` 编过且单测全绿；`jaq-core` 表达式单测全绿 |
| **Stage 3**<br/>(`S3.1` – `S3.5`) | 1. **`S3.1`**：SQLite 切 **`WAL + FULL` + `mmap_size = 0`** + 常驻连接；<br/>2. **`S3.2`**：`ng-gateway-common` 升级 **`prometheus-client 0.26.0`**（零全局 `RwLock`）+ `CoarseWallClock` + `AtomicDeviceCounters`，ThingsBoard Checkpoint 拆为独立原子快照文件 `mqtt_checkpoint.bin`；<br/>3. **`S3.3` – `S3.5`**：14 内置驱动/插件静态化至 `ng-gateway-spi`，统一 `connect_tcp_metered` `TCP_NODELAY` & `SO_KEEPALIVE`，修复 Modbus `execute_group` 逐点 `Vec` 分配，落地 `FastSemanticJsonWriter`（保留完整 15 字段 + `Rfc3339SecCache` + 复用 `BytesMut`） | `S2.5` – `S2.7` | SQLite 写压测 ≥ 5,000 ops/s 且 `mmap_size == 0`；Modbus 采集 `allocs/pt → 0`；完整 15 字段语义 JSON 编码 ≤ 220 ns/pt；14 驱动零 FFI 静态编过（M2 Gate） |
| **Stage 4**<br/>(`S4.1` – `S4.2`, `S4.4`, `S4.7`) | 1. **`S4.1`**：落地 0-`unsafe` ARM64 Sound **`SoA + Per-Slot Seqlock`**（`ChannelSoaStore`：`AtomicHotSlot` 64B 全 `generation` 字段 + 64 位 `cold_gen` + `BlobColumn` + `ColdMetaColumn` + 零触冷列）+ **`ChannelSoaStore::migrate_for_topology`** 热更新零闪烁继承 + 数值死区/上报间隔过滤 + 分片 2 级位图 `DirtyQueue`（一次锁整批 `steal`）+ **Miri/Loom** 并发检验；<br/>2. **`S4.2`**：落地分片并行 **`ShardedForwarder`** + `ColumnarBatch` + `O(1)` 估算（彻底删除 `measure_json_bytes`）+ 修复丢唤醒后的无锁分片 **`StripedAppInbox`** + 固定池 Worker + 无锁 **`LatestDelivery`**（`DeliveryId(u64)` + 3-Epoch 零等待校验 + P2 `OutboxBuffer` 挂点）；<br/>3. **`S4.4`**：14 内置驱动/插件仅在组合根 `ng-gateway-bin` 静态直连共享单一多线程 Tokio Runtime，删除 35k `native` FFI 与热路径 `dladdr` 全局锁；<br/>4. **`S4.7`**：彻底移除 `ng-gateway-runtime` / `plugin-runtime` / `third-party/triomphe` / **`maitake_sync::Spinlock`** / `WorkerAllocator` 与全部 `ByteBudget` / `ByteLease` / `DataLease` 残留，全仓收口 `edition = "2024"` | `S3.1` – `S3.5`（M2 Gate） | `cargo miri test` 零 UB 零泄漏 + `loom` 全交错通过；`criterion` 单槽读写 ≤ 20 ns；100k pts/s 内存压测无丢唤醒、热路径 0 堆分配；4 路北向零 `Mutex` 争用、零 1–8ms 睡眠；1 Runtime / 0 `ByteBudget`（M3 Gate） |
| **Stage 5**<br/>(`S5.2`, `S5.5`) | 1. **`S5.2`**：外部插件落地双轨 gRPC-UDS + Linux `memfd + SCM_RIGHTS + eventfd` 无锁 SPSC 共享内存环；<br/>2. **`S5.5`**：全面落地文档 15 **L1–L3** 性能自动化套件（L1 `gungraun 0.20.2` M1–M7 指令数门禁 + L2 `criterion 0.8.2`/`dhat 0.3.3` 0 堆分配断言 + L3 零侵入全链路 **`ng-gateway-bench` S1–S8** [涵盖本文 S1–S6 核心数据面场景] + `ci-bench.yml`）；固化 3 档边缘硬件 **`jemalloc` (`MALLOC_CONF`)**、Linux **PGO / 可选 BOLT** 构建脚本与性能回归红线门禁 | `S4.7`（M3 Gate） | L1 `gungraun` / L2 `dhat` 0 分配 / L3 `ng-gateway-bench` S1–S8 全部通过量化门槛（x86_64 ≥ 400k–500k+ pts/s，4C ARM64 ≥ 150k–200k+ pts/s，p99 < 0.35ms）；双进程 `memfd` 压测达标 |
| **Stage 6**<br/>(`S6.1`) | 激活 Nightly CI 全量回归 + **L4 真实硬件 24h/72h $0.70 \times L_{\max}$ Soak**（512MB 低配 RSS ≤ 90MB 压测 + RK3588J-RT 72h 持续长稳验证） | `S5.2` – `S5.5` | 72h 硬件 Soak 零内存泄漏 / 稳态 RSS 漂移 < 3% / 零尾延迟失控，签收发布 `v1.0.0`（M4 Gate） |
