# ng-gateway 深度架构审计报告 — 维度 7：极致性能（Extreme Performance）

> **审计基准**：仓库 `ng-gateway` 仓库根目录（Workspace `0.4.0-rc.1`，Rust `1.99.1`，SDK `0.7.0` / ABI v5）  
> **审计目标**：在边缘工业硬件（低配 4 核 ARM64 至多核 x86_64）上实现 **10 万~100 万点/秒** 端到端稳定吞吐、亚毫秒级内部数据面 p99 尾延迟、低且平稳的 RSS 内存占用与零抖动运行。  
> **审计立场**：只读深挖源码，零妥协性能工程视角（不考虑最小变更或向后兼容包袱），实事求是肯定既有优化并直击真正拖后腿的系统性瓶颈。

---

## 1. 执行摘要（Executive Summary）

### 1.1 总体结论
`ng-gateway` 在过去的性能工程中已经打下了一批高质量基础（如 `SlotValue` 紧凑枚举、`StatePage<64>` 位图页、2 级摘要 `DirtyQueue`、能力围栏缓存的 `CompiledChannelPlan`、ABI v5 北向零物化 `NGB3` 帧、`ng-gateway-northward-codec` 流式序列化、以及用 `#[cfg(ng_measurement)]` 将重型观测探针编译期清零）。

然而，从 **100k–1M points/sec 端到端真实生产数据面** 审视，当前架构在**序列化冗余、并发拓扑、跨界 FFI 与多运行时隔离、细粒度内存账本原子竞争、对象膨胀与 CoW 写放大、以及同步刷盘 I/O** 六个维度存在严重的“结构性自损”。**即便南向物理网络和北向 Broker 全部零延迟，当前网关单进程端到端真实吞吐天花板预计被死锁在 ~15k–45k points/sec（且在多通道/多北向插件并发下伴随毫秒级尾延迟尖刺）**，距离 10 万~百万点/秒的工业级极致性能目标仍有 **1–2 个数量级** 的差距。

### 1.2 Top 8 决定性性能瓶颈速览

| 排名 | 瓶颈域 | 核心代码位置 | 量化代价（以 100k pts/s 计） | 优化后预期收益 |
|---|---|---|---|---|
| **#1** | **热路径逐点 `serde_json::to_writer` 伪测长 + 逐点 `Arc` 分配** | [`canonical_batch.rs#L276-L315`](../../../ng-gateway-core/src/northward/canonical_batch.rs#L276-L315) | 单任务每秒执行 **10 万次完整 15 字段 `PointSample` JSON 序列化仅为了数长度后丢弃** + 10 万次 `Arc::new(~480B)` 堆分配 | 消除 ~40–60% 宿主热路径 CPU；吞吐提升 **2–3×** |
| **#2** | **全网关单一 `Forwarder` 任务串行泵送** | [`forwarding.rs#L65-L130`](../../../ng-gateway-core/src/gateway/forwarding.rs#L65-L130) | 全通道数据汇入唯一 Tokio task，串行物化 `CanonicalSampleBatch`、串行路由、每批 `consume_budget().await` | 分片并行转发（按 device/channel 哈希分片）吞吐随核心数线性扩展 **4–8×** |
| **#3** | **内置驱动/插件全走 `cdylib` + 单线程独立 Tokio Runtime + 逐点 FFI 回调** | [`ffi/runtime.rs#L103-L119`](../../../ng-gateway-sdk/src/ffi/runtime.rs#L103-L119), [`sample_batch/mod.rs#L360-L445`](../../../ng-gateway-native/src/sample_batch/mod.rs#L360-L445), [`gateway.toml#L22-L26`](../../../deploy/docker/resources/gateway.toml#L22-L26) | 每点 1 次跨 C ABI 间接回调 + `catch_unwind` + `ByteLease` 创建销毁；每个 `.so` 自带独立 Tokio runtime 且默认 `plugin_worker_threads = 1`（同协议百通道挤单核）；13 个内置 `.so` 重复链接 ~47 MB 代码段 | 内置驱动/插件静态零界直连可省 **30–50% 延迟与 CPU**，消除跨 Runtime 唤醒，RSS 降 **40–80 MB** |
| **#4** | **北向 `LatestDelivery` 大锁 + 每批 `JoinSet::spawn` + `Submission::check` 二次全量逐点校验 & 1–8ms 退避** | [`actor/mod.rs#L1764-L1780`](../../../ng-gateway-core/src/northward/actor/mod.rs#L1764-L1780), [`actor/mod.rs#L2250-L2370`](../../../ng-gateway-core/src/northward/actor/mod.rs#L2250-L2370), [`latest_delivery.rs#L1740-L1890`](../../../ng-gateway-core/src/northward/latest_delivery.rs#L1740-L1890) | 每批 256 点 spawn 1 个 Tokio task、再抢 `ledger` 锁 + 全局 `slot_directory` 锁重查每点状态，争用即睡 **1–8ms** | 消除 p99 **1–8ms 尖刺**，降低北向调度开销 **50%+** |
| **#5** | **核心结构严重膨胀 + CoW 11KB 整页拷贝 + `normalize_sample` 逐点冗余 Clone** | [`value/mod.rs#L74-L93`](../../../ng-gateway-models/src/value/mod.rs#L74-L93), [`sample/mod.rs#L233-L266`](../../../ng-gateway-models/src/sample/mod.rs#L233-L266), [`pages.rs#L350-L378`](../../../ng-gateway-core/src/southward/state/pages.rs#L350-L378), [`preparation/mod.rs#L539-L548`](../../../ng-gateway-core/src/southward/ingress/preparation/mod.rs#L539-L548) | `NGValue` 48B、`PointSample` ~288B、`Shared<T>` 24B、`SlotState` ~168B、`StatePage<64>` **~11.3 KB**；每次稀疏单点更新深拷贝 11KB+ 内存；`normalize_sample` 每点多做 1 次 288B clone | 改 SoA/分离冷热页 + 消除 `normalize_sample` 拷贝，状态内存降 **60–75%**，写入带宽降 **5–10×** |
| **#6** | **全局级联 `ByteBudget` 原子 CAS 缓存行乒乓** | [`admission/mod.rs#L42-L55`](../../../ng-gateway-runtime/src/admission/mod.rs#L42-L55), [`admission/mod.rs#L244-L270`](../../../ng-gateway-runtime/src/admission/mod.rs#L244-L270) | 每次 `Category` 申请/释放递归对父级与全局根 `AtomicUsize` 执行 `AcqRel` CAS + `fetch_sub`，多核高频分配触发全核缓存行乒乓 | Per-core / 线程局部批量预支（slab batching），原子指令次数降 **100×+** |
| **#7** | **SQLite 硬锁 `DELETE` + `synchronous=EXTRA` + `max_lifetime=5s` & ThingsBoard 同步落盘** | [`sqlite.rs#L112-L154`](../../../ng-gateway-storage/src/sql/sqlite.rs#L112-L154), [`journal.rs#L156-L250`](../../../ng-gateway-northward/thingsboard/src/protocol_store/journal.rs#L156-L250), [`gateway.toml#L304-L306`](../../../deploy/docker/resources/gateway.toml#L304-L306) | 边缘闪存单事务 20–100ms（10–50 TPS 上限），且 ThingsBoard MQTT checkpoint 通过 `ExtensionStore` 落入此 SQLite；每 5 秒强制重建全部连接 | 切换 `WAL + synchronous=NORMAL + mmap + batching` 写吞吐提升 **20–100×** |
| **#8** | **驱动/编码/编译/基准测试多处隐性失血** | [`modbus/handle/mod.rs#L406-L416`](../../../ng-gateway-southward/modbus/src/handle/mod.rs#L406-L416), [`tcp/mod.rs`](../../../ng-gateway-southward-transport/src/tcp/mod.rs#L465-L505), [`metrics/northward.rs#L204-L220`](../../../ng-gateway-common/src/metrics/northward.rs#L204-L220), [`Cargo.toml#L583-L613`](../../../Cargo.toml#L583-L613), [`ng-gateway-bench/src/main.rs`](../../../ng-gateway-bench/src/main.rs#L368-L410) | Modbus 每 tick 逐点 `vec![]` 分配 + 缺 `TCP_NODELAY`（40ms 延迟风险）；北向指标每次成功拿 `RwLock::write()`；`opt-level="s"` + jemalloc 零调优；`ng-gateway-bench` 完全绕过 Core 造成性能盲区 | 端到端尾延迟与 CPU 进一步下降 **25–40%**，基准测试回归真实 |

---

## 2. 客观评估：现有做得非常出色的性能优化点

在提出激进重构之前，必须实事求是肯定仓库中已经落地、且具有很高工程水准的性能设计：

1. **紧凑状态值 `SlotValue` 与冷数据分离 `SlotEvidence`**（[`pages.rs#L172-L216`](../../../ng-gateway-core/src/southward/state/pages.rs#L172-L216)）：
   - 专门用 `[u8; 16]` 小端数组存储 `Int128`，规避了 Rust 1.77+ `i128` 16 字节对齐导致的枚举膨胀，并用编译期断言 `size_of::<SlotValue>() <= 24`、`align_of::<SlotValue>() <= 8` 锁死布局。
   - 14 比特位图 `SlotStateFlags(u16)` 无损压缩了 7 个离散状态字段（[`snapshot.rs#L65-L116`](../../../ng-gateway-models/src/snapshot.rs#L65-L116)）。
   - 罕见的 `RawQuality` / `TimeQuality` / `ProtocolTimestamp` / `source_id` 外置为 `Option<Shared<SlotEvidence>>`，普通标量不产生额外堆对象。
2. **2 级层次摘要位图 `DirtyQueue` 与 5 状态无重复 Token FSM**（[`dirty.rs#L57-L162`](../../../ng-gateway-core/src/southward/state/dirty.rs#L57-L162)）：
   - `summary_l0 -> summary_l1 -> dirty_words` 使 10 万点设备单点变更仅触碰 3 个原子字（`O(dirty)` 而非 `O(points)`），并通过 `IDLE -> QUEUED -> DRAINING -> DRAINING_REARMED / OVERFLOW` 状态机实现设备级合并唤醒，避免队列爆炸。
3. **能力围栏缓存的 `CompiledChannelPlan`**（[`collection/plan.rs#L78-L195`](../../../ng-gateway-core/src/collection/plan.rs#L78-L195)）：
   - 稳态轮询复用预编译的设备分组、协议地址合并计划与预期点表，避免了每 tick 重构 `CollectionPlan` 与跨 FFI 调用 `prepare_collection`。
4. **北向 ABI v5 `NGB3` 固定步长借用帧**（[`northward_binary.rs#L1-L290`](../../../ng-gateway-sdk/src/ffi/northward_binary.rs#L1-L290)）与 **零 `BTreeMap` / 零 `#[serde(flatten)]` 流式编解码**（[`codec/mod.rs#L118-L390`](../../../ng-gateway-northward-codec/src/codec/mod.rs#L118-L390)）：
   - `CompiledUplinkPlan` 在插件激活时一次性常量折叠路由模板、预编译 JMESPath 并做 AST 静态依赖裁剪（[`payload/compiled.rs`](../../../ng-gateway-northward-codec/src/payload/compiled.rs#L1-L200)）。
   - `EnvelopeJson` / `Kv` / `TimeseriesRows` 直接从 `DeliveryView` 流式写入 `impl Write`，避免了中间 `serde_json::Value` 与 `BTreeMap` 树。
5. **观测与基准探针零生产残留**（`#[cfg(ng_measurement)]`）：
   - 经全仓核查，`dirty_observation`、`commissioning_observation`、`mapped_delivery_observation`、`fanout_trace`、`collection_observation`、`performance_observer` 与 `ObservedAllocator` 均严格门控在 `#[cfg(ng_measurement)]` 下，普通 `release` 构建零代码生成。
6. **`tokio` `features = ["tracing"]` 实测核实**：
   - 经核查 [`third-party/tokio/src`](../../../third-party/tokio/src) 与 [`.cargo/config.toml`](../../../.cargo/config.toml)、[`gateway.Dockerfile`](../../../deploy/docker/gateway.Dockerfile)，Tokio 内部全部 runtime tracing instrumentation 均由 `#[cfg(all(tokio_unstable, feature = "tracing"))]` 守卫，而仓库**未**开启 `--cfg tokio_unstable`。因此该 feature 当前**不会**在生产运行时为每个 task/resource 产生 span 开销（仅产生不必要的编译依赖耦合与误开风险，建议清理，但并非当前运行期主凶）。
7. **Linux 平台启用 `tikv-jemallocator` + `unprefixed_malloc_on_supported_platforms`**（[`ng-gateway-bin/src/main.rs#L30-L65`](../../../ng-gateway-bin/src/main.rs#L30-L65)）：
   - 正确规避了 glibc arena 膨胀并考虑了 macOS two-level namespace 跨分配器风险（仅缺运行期参数调优）。

---

## 3. 端到端热路径开销全景剖析（100k+ points/sec 视角）

### 3.1 完整数据流热路径图

```mermaid
flowchart TD
    A["南向设备 / PLC (TCP/RTU)"] -->|"① 缺 TCP_NODELAY (Modbus)<br/>② 每帧 Arc&lt;Authority&gt; + Mutex 串行"| B["南向驱动 cdylib<br/>(独立 Tokio Runtime: 默认 1 worker 线程!)"]
    B -->|"③ 每 tick 逐点 Vec 堆分配 (Modbus)<br/>④ 构造 288B PointSample × N"| C["ABI v5 FFI Collection 回调<br/>ng-gateway-native/sample_batch"]
    C -->|"⑤ 跨 Runtime 唤醒 + verify_address×3<br/>⑥ 逐点 C 函数指针回调 + catch_unwind<br/>⑦ 逐点 ByteLease 构造/销毁 (全局 CAS)"| D["Southward Ingress & Preparation<br/>ingress/collection.rs & preparation"]
    D -->|"⑧ 3 次 session.lock() + 跨 FFI validate_reply<br/>⑨ normalize_sample 逐点 clone 288B PointSample<br/>⑩ CoW 深拷贝 ~11.3KB StatePage + Branch/Summary"| E["ChannelStateStore (ArcSwap)<br/>+ DirtyQueue (分层位图)"]
    E -->|"⑪ 单任务 Forwarder 唤醒<br/>(全网关唯一泵任务!)"| F["CanonicalSampleBatch 构造<br/>canonical_batch.rs"]
    F -->|"⑫ 每点重新物化 288B PointSample<br/>⑬ 每点跑一遍 serde_json::to_writer 测长!<br/>⑭ 每点单独 Arc::new(~480B) 堆分配"| G["NorthwardManager 串行路由<br/>+ AppActor::offer_snapshot"]
    G -->|"⑮ 抢 ledger Mutex + slot_directory 锁<br/>⑯ 逐点 try_admit_points 校验 + HashMap/BTreeSet"| H["AppActor Worker & LatestDelivery"]
    H -->|"⑰ 每批 JoinSet::spawn 新 Tokio task<br/>⑱ Submission::check 再抢锁重校验每点 (冲突睡 1-8ms!)"| I["ABI v5 FFI Northward Deliver<br/>operation/mod.rs -> northward_delivery.rs"]
    I -->|"⑲ 宿主两遍遍历编码 NGB3 二进制帧<br/>⑳ 跨 Runtime 唤醒 + 插件 validate_slice + 整帧 memcpy<br/>㉑ ByteBudget reserve/shrink + DataLease Spinlock"| J["北向插件 cdylib<br/>(独立 Tokio Runtime: 默认 1 worker 线程!)"]
    J -->|"㉒ 再次 JSON 序列化 (ThingsBoard/Kafka)<br/>㉓ ThingsBoard: 二次 scratch 拷贝 + SQLite DELETE/EXTRA checkpoint<br/>㉔ 回跨 FFI 唤醒宿主 + RwLock 写北向指标"| K["外部 Broker / 平台 (MQTT/Kafka/Pulsar/OPC UA)"]
```

### 3.2 单次采集批（1,000 点）与 100k pts/s 场景端到端开销账单

假设 10 个通道 × 1000 点、100ms 周期（**100,000 points/sec**，即 **100 batches/sec**，1 个北向订阅者，纯 `Float32`/`Int32` 标量，无冷证据）：

| 阶段 | 代码路径 | 每 1,000 点堆分配次数 | 每 1,000 点内存拷贝/读写量 | 原子操作 / 锁 / FFI / 任务切换 | 100k pts/s 等效每秒总量 |
|---|---|---|---|---|---|
| **1. 南向驱动采集 (Modbus)** | [`modbus/handle/mod.rs#L406-L492`](../../../ng-gateway-southward/modbus/src/handle/mod.rs#L406-L492) | ~1,020 次（每点 1 个 `Vec<u16>` + `CollectionOutput` + 每 PDU 1 个 `Arc<Authority>`） | ~350 KB（`PointSample` 288B × 1000 + 中间缓冲） | 每 PDU 2 次 `ArcSwap` + `Mutex` + `Semaphore` | **~102,000 allocs/s**，全挤在 **1 个插件 worker 线程** |
| **2. ABI v5 南向 FFI 接收** | [`sample_batch/mod.rs#L337-L450`](../../../ng-gateway-native/src/sample_batch/mod.rs#L337-L450), [`collection/mod.rs#L170-L230`](../../../ng-gateway-native/src/collection/mod.rs#L170-L230) | ~4 次（`offered`、`coverage`、`PreparedBatches`）+ 每点 `ByteLease` clone/drop | ~580 KB（`NgPointSample` 栈清零+填表+`copy_with` 288B × 1000） | **1,000 次跨 FFI 间接调用 + 1,000 次 `catch_unwind`** + 2,000+ 次 `ByteBudget` `StorageArc` 原子增减 | **100,000 次 FFI 回调/s + 100,000 次 `catch_unwind`/s** |
| **3. Ingress 校验与 CoW 状态页发布** | [`preparation/mod.rs#L473-L548`](../../../ng-gateway-core/src/southward/ingress/preparation/mod.rs#L473-L548), [`state/mod.rs#L472-L600`](../../../ng-gateway-core/src/southward/state/mod.rs#L472-L600), [`directory.rs#L350-L435`](../../../ng-gateway-core/src/southward/state/directory.rs#L350-L435) | ~20 次（16 个 `StatePage<64>` + 2 个 `BranchNode` + `SummaryLeaf`/`Branch` + `ChannelStateVersion`） | **~470 KB**（`normalize_sample` 288B×1000 + CoW 深拷贝 16 × 11.3KB = 181KB） | **3 次 `session.lock()` + 1 次跨 FFI `validate_reply`** + 1 次 `write_lock` + ~40 次全局 `ByteBudget` 级联 CAS + 3,000 次 `DirtyQueue` `fetch_or` | **~47 MB/s 拷贝 + ~300k/s 位图原子 RMW + 4k/s 全局 CAS** |
| **4. 单任务 `Forwarder` 与 `CanonicalSampleBatch`** | [`forwarding.rs#L120-L130`](../../../ng-gateway-core/src/gateway/forwarding.rs#L120-L130), [`canonical_batch.rs#L276-L360`](../../../ng-gateway-core/src/northward/canonical_batch.rs#L276-L360) | **~1,010 次**（每点 1 次 `Arc::new(CanonicalPointEntry)` + `entries` Vec + `BatchContext`） | **~780 KB**（重新物化 `PointSample` + `CanonicalPointEntry` ~480B×1000 + **1,000 次完整 `serde_json` 序列化弃置**） | **1,000 次 `serde_json::to_writer`**（含 3,000 次 RFC3339 时间戳格式化！）+ 单核串行 | **100,000 次 JSON 序列化/s（纯浪费）+ 100,000 次 `Arc` 分配/s** |
| **5. `LatestDelivery` 入账、分批与二次校验** | [`manager.rs#L254-L280`](../../../ng-gateway-core/src/northward/manager.rs#L254-L280), [`latest_delivery.rs#L1268-L1480`](../../../ng-gateway-core/src/northward/latest_delivery.rs#L1268-L1480), [`actor/mod.rs#L2250-L2370`](../../../ng-gateway-core/src/northward/actor/mod.rs#L2250-L2370) | ~20 次（每 256 点 4 批 × `SelectedPoints` + `JoinSet` Task + `Uuid`） | ~40 KB | **2 轮全量 `try_admit_points`（2,000 次树查询）** + **4,000 次 SipHash `HashMap` 查找** + **4 次 `tokio::spawn`** + 多次争抢 `ledger` 锁（争用触发 **1–8ms sleep**） | **400k/s SipHash 查找 + 400/s Task spawn + 200k/s 状态树重查** |
| **6. 北向 ABI v5 `NGB3` 跨界** | [`operation/mod.rs#L1079-L1190`](../../../ng-gateway-native/src/operation/mod.rs#L1079-L1190), [`northward_delivery.rs#L130-L200`](../../../ng-gateway-sdk/src/ffi/northward_delivery.rs#L130-L200) | ~24 次（每批 `NGB3` 宿主 `Vec` + 插件 `Box<[u8]>` + `DataLease` + `PreparedShared` + 插件 Task） | **~240 KB**（1,000 × 80B+blob 编码 + 插件全帧 `validate_slice` 扫描 + 整帧 memcpy） | 4 次跨 Runtime 唤醒 + 4 次插件 `spawn` + 16 次全局 `ByteBudget` CAS/Spinlock | **400 次/s 跨双 Runtime 握手 + 全帧双次扫描拷贝** |
| **7. 北向插件编码与发送 (TB/Kafka)** | [`thingsboard/handle.rs`](../../../ng-gateway-northward/thingsboard/src/handle.rs#L225-L265), [`kafka/handle/mod.rs`](../../../ng-gateway-northward/kafka/src/handle/mod.rs#L180-L280), [`metrics/northward.rs#L204-L216`](../../../ng-gateway-common/src/metrics/northward.rs#L204-L216) | ThingsBoard ~20 次/批（4 个 `Buffer` + `Shared<DataLease>` + `String` topic）；Kafka 每批 `HashMap` headers + `PayloadBuffer`（`MappedJson` 更达数万次 `Variable`/`Value` 节点分配） | **~300–600 KB**（二次 JSON 序列化 + scratch 拷贝） | 全挤在 **1 个北向插件 worker 线程**；TB checkpoint 触发 **SQLite `DELETE+EXTRA` fsync**；完成时宿主 `RwLock::write()` 更新指标 | **真实瓶颈总和：单点全链路经过 ~2–3 次 JSON/二进制序列化、~2.5 次完整结构体拷贝、~2.1 次堆分配、~6–10 次锁/跨核原子争用** |

> **关键洞察**：一个 4 字节的 `Float32` 传感器读数，在 `ng-gateway` 里走完一趟端到端链路，平均被包裹成 **288B → 168B → 288B → 480B → 80B(NGB3) → ~350B(JSON)**，经历 **至少 2 次完整 JSON 序列化 + 1 次二进制编码**、**2 次以上跨独立 Tokio Runtime 调度**，以及**十余次跨核全局原子 CAS 与互斥锁**。

---

## 4. 逐项性能瓶颈深度分析与零妥协重构方案

---

### 瓶颈 1：热路径逐点 `serde_json::to_writer` 伪测长与逐点 `Arc` 分配风暴（P0）

#### 精确代码证据
- [`ng-gateway-core/src/northward/canonical_batch.rs#L276-L343`](../../../ng-gateway-core/src/northward/canonical_batch.rs#L276-L343)：
  `CanonicalSampleBatch::from_state_version` 对每个脏点执行：
  1. `let sample = view.to_point_sample();`（从紧凑 `SlotState` 重建 288B `PointSample`）
  2. 首次遇 scope 时构造空 `envelope_for_scope`（`device_name.to_owned()`）并跑 `measure_json_bytes(&env, ...)`
  3. **第 312 行**：对**每一个点**调用 `measure_json_bytes(&sample, MAX_CANONICAL_MEASURE_BYTES)`，即执行完整的 `serde_json::to_writer(&mut BoundedByteCounter, &sample)`（[`canonical_batch.rs#L543-L572`](../../../ng-gateway-core/src/northward/canonical_batch.rs#L543-L572)）
  4. **第 317 行**：对**每一个点**调用 `entries.push(Arc::new(CanonicalPointEntry { ... }))` 单独在堆上分配一个 ~480 字节的 `Arc` 对象。

#### 瓶颈机制
1. **荒谬的双重序列化（Double Serialization）**：`PointSample` 的 `Serialize` 实现（[`ng-gateway-models/src/sample/mod.rs#L711-L746`](../../../ng-gateway-models/src/sample/mod.rs#L711-L746)）会依次序列化 15 个字段、调用 `validate_time()`、执行 3 次 `chrono::DateTime<Utc>` RFC3339 格式化（`source_time`、`received_time`、`state_changed_at`，外加派生 `data_time` 共最多 4 次日历/ASCII 格式化！）、以及 `NGValue` 格式化。在 **100k pts/s** 下，仅 `Forwarder` 单线程就得每秒空跑 **10 万次完整 JSON 序列化**然后把输出全部扔进黑洞，且测出来的大小与最终目标格式（ThingsBoard / Kafka `Kv` / `MappedJson` / OPC UA Server 二进制）根本不等价！
2. **微对象 `Arc` 分配风暴**：每点单独 `Arc::new(CanonicalPointEntry)` 意味着 100k pts/s = 每秒 10 万次 `malloc` + 10 万次 `free`，并把 `CanonicalPointEntry` 打散到堆的随机地址上，下游 `LatestDelivery` 遍历和 `NGB3` 编码时触发大量 **L1/L2 Cache Miss**。
3. **重复存储 `SampleOrigin`**：`CanonicalPointEntry` 内既有 `sample: PointSample`（内含 `origin: SampleOrigin` 48B），又有 `token: RevisionToken`（通过 `sample.origin.clone()` 又存了一份 48B `SampleOrigin`！）。

#### 量化影响与预期收益
- 单次 15 字段 `PointSample` 的 `serde_json::to_writer`（含 RFC3339 格式化）约耗 **1.2–2.5 µs**。在 100k pts/s 下仅此一项就吃满 **120–250 ms/s**（即 **0.12–0.25 个满载核心**，在 ARM64 Cortex-A53/A55 上直接吃满 **1.0+ 个整核**，单任务 `Forwarder` 当场饱和！）。
- **彻底移除后**：宿主热路径 CPU 下降 **40–60%**，单核转发上限直接提升 **2.5–3×**。

#### 零妥协极致重构方案
1. **用 `O(1)` 解析公式替代 `serde_json::to_writer` 测长**：
   - 配额/内存留存记账与分片装箱不需要精确到“JSON 转义后的每一个字节”（真正的线协议上限由目标编码器流式截断保证，就像 `TelemetryChunker` 与 `PayloadBuffer` 已经做的那样！）。
   - 对 `SlotValue` 只需 `O(1)` 常量上界估算：标量固定上界（如 `Float64` ≤ 24B、`Int64` ≤ 22B、`Boolean` ≤ 5B），`String(s)` 取 `s.len() * 2 + 2`（或 `s.len()` 物理字节），`Binary(b)` 取 `b.len() * 2 + 2`，加上固定元数据常量 `FIXED_SAMPLE_ESTIMATE` —— 耗时从 **~2,000 ns 降至 ~3 ns（快 600 倍）**。
2. **整批扁平 Arena / `Arc<CompactBatch>` 共享，消灭逐点 `Arc<CanonicalPointEntry>`**：
   - 下游扇出共享的是**整批连续数组**或直接持有**不可变状态页快照句柄 `(Arc<DefaultStateVersion>, DeviceKey, SmallVec<[u32; 32]>)`**！
   - 目标结构体示例：
   ```rust
   /// Zero-copy, cache-contiguous fan-out batch sharing immutable state pages directly.
   /// Eliminates per-point PointSample reconstruction, JSON byte-counting, and per-point Arc allocs.
   pub struct CompactFanoutBatch {
       pub device_id: i32,
       pub device_key: DeviceKey,
       pub local_device_idx: u32,
       /// Pinned immutable channel snapshot version (1 Arc::clone per batch, 0 per point).
       pub version: Arc<DefaultStateVersion>,
       /// Dirty local slot offsets (contiguous u32 slice; inline for <=16 points).
       pub dirty_slots: SmallVec<[u32; 16]>,
       /// O(1) analytical upper-bound byte estimate for quota accounting.
       pub estimated_bytes: u32,
   }
   ```
   - 这样 `Forwarder` 连 `PointSample` 都不需要物化，直接将轻量索引句柄（~64 字节）扇出到各北向目标；直到最终北向编码器写出目标协议字节流时，才直接从 `StatePage` 原地读取 `SlotValue` 并流式写入输出缓冲！

---

### 瓶颈 2：单一 `Forwarder` 任务成为全网关单核吞吐瓶颈（P0）

#### 精确代码证据
- [`ng-gateway-core/src/gateway/forwarding.rs#L65-L130`](../../../ng-gateway-core/src/gateway/forwarding.rs#L65-L130)：
  全网关仅启动一个 `TaskRole::TelemetryForwarder` 常驻任务。循环内：
  1. `let pending = south.take_pending_canonical_batches();`（一次最多拉 256 个设备，在单 task 内把所有设备的 `CanonicalSampleBatch` 全量同步构造完，[`snapshot.rs#L1185-L1270`](../../../ng-gateway-core/src/southward/state/snapshot.rs#L1185-L1270)）
  2. `for batch in pending { let _ = north.route_canonical_batch(&batch); tokio_task::consume_budget().await; }`
  3. 而在 `route_canonical_batch` 中（[`northward/manager.rs#L232-L243`](../../../ng-gateway-core/src/northward/manager.rs#L232-L243)），串行遍历每个订阅的 `app_id`，调用 `actor.offer_snapshot` -> `admit_snapshot` -> 获取 `ledger` 锁 + `slot_directory` 锁 + 逐点校验。

#### 瓶颈机制
1. **阿姆达尔定律（Amdahl's Law）死刑**：无论边缘服务器有 8 核、16 核还是 64 核，所有南向通道的数据汇入一条单车道隧道！并且因为 `take_pending_canonical_batches` 和 `route_canonical_batch` 全在同一个 task 上同步跑完，当有 4 个或 16 个北向订阅者（16-way fan-out）时，单核吞吐直接除以订阅者数。
2. **每批一次 `tokio_task::consume_budget().await`**：在 256 设备/批高频场景下，频繁主动 yield 触发不必要的 Tokio 调度器上下文切换与任务队列重排。
3. **跨通道全局锁串行化**：`take_pending_canonical_batches` 第 1188 行还套了一层 `self.runtime.slot_directory.at_publication(...)`，把整个 `dequeue_batch` 放进全局目录锁内，且 `DirtyQueue::dequeue_batch` 内部每次 pop 一个设备都要 `self.ring.lock().pop()`（[`dirty.rs#L486`](../../../ng-gateway-core/src/southward/state/dirty.rs#L486)）——256 个设备加锁解锁 `ring` 256 次！

#### 量化影响与预期收益
- 改为 **Sharded Forwarding（分片转发器，按 `channel_id % N_shards` 或 `device_key.slot % N_shards` 分成 `num_cpus` 个无锁分片，或直接让每个北向 `AppActor` 独立消费各自订阅设备的 `DirtyQueue` 视图）**，彻底消除中心 `Forwarder` 单点瓶颈。
- `DirtyQueue::dequeue_batch` 改为一次持锁批量 `drain(..limit)`，减少 256× 互斥锁开销。
- 多核场景吞吐提升 **4–8×**。

#### 零妥协极致重构方案
- **彻底取消中心“构造-转发”单点泵（Pull-based Per-Sink Dirty Cursor / Sharded Forwarder）**：
  - **方案 A（推荐，类 LMAX Disruptor / 多消费者游标模型）**：`ChannelStateStore` 发布新版本后，直接将 `(channel_id, device_idx, dirty_bitmap)` 推入 **按分片隔离的 `N` 个无锁 SPSC/MPSC 环（或每个订阅者自己的轻量 `DeviceDirtyBitset`）**。
  - 每个北向 `AppActor` 直接在自己的多核 worker 上异步拉取已变脏的 `(device_key, dirty_slot_mask)`，**直接从 `ChannelStateStore::load()`（wait-free `ArcSwap`）读取最新 `SlotValue` 原地编码发送**！
  - 这样直接砍掉整个 `Forwarder` 任务、砍掉 `CanonicalSampleBatch` 中间层、砍掉 `LatestDelivery::points` 对所有最新值的**二次全量冗余副本存储**！状态存储（`ChannelStateStore`）本身就是唯一的权威最新值真相源，北向每个 `AppActor` 只需维护一个极轻量的 **每设备确认游标/脏位图（每点 2 bits + 1 个 `u64` ack_version）**！

---

### 瓶颈 3：内置驱动/插件全量强走 `cdylib` + 独立单线程 Tokio Runtime + 逐点 ABI v5 FFI 税（P0）

#### 精确代码证据
1. **生产环境所有内置驱动与北向插件强制走动态库 `cdylib`**：
   - [`ng-gateway-core/src/southward/loader.rs#L120-L240`](../../../ng-gateway-core/src/southward/loader.rs#L120-L240)、[`drivers/builtin/`](../../../drivers/builtin)（9 个 Linux `.so` 共 **16.6 MB**，macOS `.dylib` 共 **66 MB**）、[`plugins/builtin/`](../../../plugins/builtin)（4 个 Linux `.so` 共 **30.1 MB**，macOS `.dylib` 共 **61 MB**）。
   - `ComponentBackend::Fixture` 在 `loader.rs` 仅在 `#[cfg(test)]` 存在，生产二进制无法直接静态链接调用内置驱动/插件。
2. **每个 `.so` 内部自建独立多线程 Tokio Runtime，且默认仅给 1 个 worker 线程！**
   - [`ng-gateway-sdk/src/ffi/runtime.rs#L103-L119`](../../../ng-gateway-sdk/src/ffi/runtime.rs#L103-L119)：每个加载的动态库调用 `tokio::runtime::Builder::new_multi_thread().worker_threads(workers)...build()`。
   - [`deploy/docker/resources/gateway.toml#L22-L26`](../../../deploy/docker/resources/gateway.toml#L22-L26) 与 [`ng-gateway-domain/src/domain/native_artifact.rs#L65`](../../../ng-gateway-domain/src/domain/native_artifact.rs#L65)：默认 `plugin_worker_threads = 1`，`plugin_max_blocking_threads = 2`，`max_plugin_runtimes = 16`，`max_executor_threads = 68`！
3. **南向采集结果回传：逐点 C ABI 间接调用 + 逐点 `catch_unwind` + 逐点 `ByteLease`**：
   - [`ng-gateway-native/src/collection/mod.rs#L170-L220`](../../../ng-gateway-native/src/collection/mod.rs#L170-L220)：每次采集先执行 3 次 `image.verify_address(address)`（Unix 下调用 `dladdr` 系统/动态链接器查询！），分配 `offered` 数组、再分配 `coverage` 数组逐个拷入并丢弃 `offered`。
   - [`ng-gateway-native/src/sample_batch/mod.rs#L360-L445`](../../../ng-gateway-native/src/sample_batch/mod.rs#L360-L445)：对**每一个点**循环执行：
     - `MaybeUninit::<NgPointSample>::zeroed()`（清零 ~200B 栈结构）
     - 跨 C FFI 间接调用 `point(source.context, entry, index, offset, raw.as_mut_ptr())`
     - 在插件侧 [`ng-gateway-sdk/src/ffi/sample_batch.rs#L308-L335`](../../../ng-gateway-sdk/src/ffi/sample_batch.rs#L308-L335)：**每个点都执行一次 `catch_unwind(AssertUnwindSafe(...))`** + `source.group(envelope_index)` + `NgPointSample::borrow(value)`！
     - 回到宿主侧：为**每个点**创建一个 `ByteLease::new(pending.clone())`（`StorageArc` 原子 refcount +1/-1）+ `raw.copy_with(...)` 重新验证 UTF-8/时间/枚举并堆构造 `PointSample`，调 `stage(ordinal, &sample)` 后立刻 drop！
4. **北向投递跨越 FFI：两遍编码 `NGB3` + 跨 Runtime 唤醒 + 全帧验证 + 整帧 memcpy**：
   - 宿主侧 [`ng-gateway-native/src/wire.rs#L30-L44`](../../../ng-gateway-native/src/wire.rs#L30-L44)：先调用 `northward_binary::encoded_len(view, limit)` 遍历全批算长度，分配 `Vec<u8>`，再调用 `encode_into` 第二遍遍历写出 `NGB3` 二进制帧，再包成 `Bytes::from_owner`。
   - 插件侧 [`ng-gateway-sdk/src/ffi/northward_delivery.rs#L120-L180`](../../../ng-gateway-sdk/src/ffi/northward_delivery.rs#L120-L180)：跨 Runtime spawn task -> 跨 FFI 回调宿主 `remaining_ns` -> `validate_slice(input.bytes())` 全量扫描每个字段与 UTF-8 -> 申请 `ByteBudget` + `PreparedShared` -> **`frame_bytes.extend_from_slice(input.bytes())` 整帧 memcpy** -> `shrink_to` -> `Shared<DataLease>` -> `submit_delivery`！

#### 瓶颈机制
1. **单线程瓶颈（`plugin_worker_threads = 1`）**：在典型工控场景（例如 50 个 Modbus TCP 通道或 10 个 OPC UA 通道同时采集，向 1 个 Kafka 或 ThingsBoard 插件高速推送），所有同协议通道共享同一个 `.so` 内部的**唯一 1 个 Tokio worker 线程**！哪怕宿主机有 16 核，协议解码、TLS 加解密（Rustls/AWS-LC）与 JSON 编码全部死锁在单核上！
2. **多运行时线程爆炸 + 跨 Runtime 延迟**：加载 10+ 个 `.so` 时，进程内同时存在 10+ 套独立的 `epoll`/`kqueue` reactor、timer wheel 与线程池（高达 68 线程），每笔数据都要经历 `Host Runtime -> FFI -> Plugin Runtime -> FFI -> Host Runtime -> FFI -> Northward Plugin Runtime -> FFI -> Host Runtime` 共 **4 次跨 Runtime 调度唤醒**。
3. **代码段重复链接与 I-cache 灾难**：13 个内置 `.so` 合计 **47 MB**，每个 `.so` 各自携带一份 `tokio`、`serde`、`serde_json`、`rustls`、`aws-lc-rs`、`std`。CPU L1i cache 通常仅 32–64 KB，频繁在宿主与多个 `.so` 之间跳转会导致极高的 **L1i Cache Miss 与 iTLB Miss**。
4. **`dladdr` 隐藏黑洞**：`ResidentImage::verify_address` 在 Linux 上调用 `dladdr()`，而 glibc 的 `dladdr()` 内部持有动态链接器全局锁 `_rtld_global._dl_load_lock`！每次采集调 3 次 `verify_address` 在多通道并发采集时会直接触发 glibc 全局锁争用！

#### 量化影响与预期收益
- 仅 `dladdr` + 逐点 FFI 回调 + 逐点 `catch_unwind` + 北向 `NGB3` 编解码与整帧 memcpy + 4 次跨 Runtime 线程切换，保守估计吞噬了端到端热路径 **35–55% 的 CPU 与 300–800 µs 的额外尾延迟**，并造成 **40–80 MB 冗余内存（重复代码页 + 16 套运行时线程栈与缓冲）**。

#### 零妥协极致重构方案
1. **双轨插件架构：内置驱动/插件默认静态编译直连（In-Process Zero-FFI），仅第三方外部插件走 ABI v5 `cdylib`！**
   - 所有一等内置南向驱动（Modbus/S7/IEC104/IEC61850/OPC UA/MC/DLT645/DNP3/CJT188/EtherNet/IP）和内置北向插件（ThingsBoard/Kafka/Pulsar/OPC UA Server）通过 Cargo feature 直接静态链接入 `ng-gateway-bin`，**共享同一个主 Tokio Runtime、同一个分配器、同一份 Rust 类型与 LTO 优化单元**！
   - 外部第三方未知插件继续走 ABI v5 `cdylib`（安全隔离边界完全保留）。
2. **即便对于必须走 ABI v5 的第三方 `cdylib`，彻底消灭逐点 FFI 回调与热路径 `dladdr`**：
   - 将南向采集回传同样改为**批量连续平面数组（`NGB3` 或 SoA `#[repr(C)]` 批量缓冲区）**：1 个 batch 仅做 **1 次** FFI 调用、**1 次** `catch_unwind`，彻底删除逐点 `point(...)` 函数指针回调。
   - `image.verify_address(address)` 只在**加载注册符号表时验证一次**并缓存在不可变结构中，严禁在采集热路径重复调用 `dladdr`！
   - 开放 `plugin_worker_threads` 按 CPU 核数弹性配置（或仅保留给第三方插件）。

---

### 瓶颈 4：北向 `LatestDelivery` 大锁 + 每批 `JoinSet::spawn` + `Submission::check` 二次全量校验与 1–8ms 退避（P0）

#### 精确代码证据
1. **巨型单锁账本 `Arc<std::sync::Mutex<LatestDelivery>>`**（[`actor/mod.rs#L204`](../../../ng-gateway-core/src/northward/actor/mod.rs#L204), [`latest_delivery.rs#L424-L470`](../../../ng-gateway-core/src/northward/latest_delivery.rs#L424-L470)）：
   - 内部聚合了 10+ 个标准库 `HashMap`/`BTreeSet`/`HashSet`/`BTreeMap`（全部使用默认抗 DoS 加密级 **SipHash-1-3**，[`latest_delivery.rs#L439-L470`](../../../ng-gateway-core/src/northward/latest_delivery.rs#L439-L470)）。
   - Forwarder `offer_snapshot`、Worker `next_attempt`、Worker `complete`、以及每个已 spawn 任务的 `Submission::check` **四路并发争抢同一把 `std::sync::Mutex<LatestDelivery>`**！
2. **每批投递（最多 256 点）`JoinSet::spawn` 一个全新的 Tokio Task**：
   - [`actor/mod.rs#L1764-L1780`](../../../ng-gateway-core/src/northward/actor/mod.rs#L1764-L1780) & [`actor/mod.rs#L2372-L2388`](../../../ng-gateway-core/src/northward/actor/mod.rs#L2372-L2388)：每选出一个 `DeliveryRequest`，就在 `JoinSet` 里 `spawn` 一个独立异步任务 `await_delivery`，再把 `task.id()` 插进 `owners: HashMap<Id, AttemptOwner>`，完成后再 `join_next_with_id` + `owners.remove`。
   - 100k pts/s ÷ 256 pts/batch ≈ 400+ task spawns/sec（如果是多设备稀疏变更如 10 点/批，则高达 **10,000+ task spawns/sec × 订阅者数**！）。
3. **发前 `Submission::check` 重复全量逐点校验 + 毫秒级睡眠退避（尾延迟炸弹！）**：
   - 刚在 `admit_snapshot`（[`manager.rs#L254-L280`](../../../ng-gateway-core/src/northward/manager.rs#L254-L280)）里锁过 `slot_directory` 并逐点跑过 `store.try_admit_points(root, &batch.entries)`；
   - 几微秒后在 `await_delivery` 里，`Submission::check`（[`actor/mod.rs#L2250-L2340`](../../../ng-gateway-core/src/northward/actor/mod.rs#L2250-L2340)）**再次**查 `DashMap` -> `try_lock` `ledger` -> `router.try_admit` -> `slot_directory.try_at_publication` -> **`store.try_admit_points(root, &selected.entries)`（逐点查 `StateTree` 验证每个点）**！
   - 更致命的是 [`actor/mod.rs#L2354-L2369`](../../../ng-gateway-core/src/northward/actor/mod.rs#L2354-L2369)：只要上述任一 `try_lock`（`app_actors`、`ledger`、`router`、`slot_directory`、`store.write_lock`）碰到瞬时争用返回 `None`，`Submission::permits` 立即调用 **`sleep_until(now + 1ms)`**（指数退避 `1ms -> 2ms -> 4ms -> 8ms`）！
4. **每次 `DeliveryRequest` 调 `Uuid::new_v4()`（CSPRNG 系统熵源）**：
   - [`latest_delivery.rs#L1850`](../../../ng-gateway-core/src/northward/latest_delivery.rs#L1850)：每个批次都生成一个 128 位随机 UUID v4 作为内部 `delivery_id` 并用作 `HashMap<Uuid, AttemptRecord>` 的 key，而单调自增的 `u64` / slab slot index 不仅零随机开销还能做到 `O(1)` 数组索引！

#### 瓶颈机制
- **锁争用引发雪崩退避**：高并发下 Forwarder 与多个在途 `await_delivery` 同时争抢 `ledger.try_lock()`，一旦 `try_lock` 失败：
  - Forwarder 侧走 `defer()` 把整批降级为 `RepairSpan` 走慢路径重读；
  - `await_delivery` 侧直接睡 **1ms–8ms**，在排队论上造成在途槽位（`delivery_max_in_flight`）被空占，迅速击穿背压并把 p99 延迟推向 **10–50ms**！
- **无谓的 `JoinSet::spawn` 与 `FuturesUnordered` 对比**：北向插件的 `submit_delivery` 本身就是非阻塞异步提交（立刻返回 `DeliveryTicket`，本质是一个 `oneshot::Receiver`），完全不需要为每个请求 spawn 一个独立堆分配的 Tokio task 来等待这个 oneshot！

#### 零妥协极致重构方案
1. **用 `FuturesUnordered` / 定长 Slot Ring 替代 `JoinSet::spawn`**：
   - Worker 内部直接驱动 `submit_delivery`（非阻塞），将返回的 `DeliveryTicket`（`oneshot::Receiver`）放入预分配的 `FuturesUnordered` 或定长 `InFlightSlab<64>` 轮询，**0 次 `tokio::spawn`、0 次 `Uuid::new_v4()`、0 次 `HashMap<Id, AttemptOwner>` 操作**！
2. **用 Epoch 原子版本号 `O(1)` 替代 `Submission::check` 逐点重查与 `1–8ms` 退避**：
   - `ChannelStateStore` 仅在发生 `freshness loss`、配置切换或连接断开时递增一个 `AtomicU64` 的 `fence_epoch`（99.999% 稳态下不变）。
   - `Submission` 校验从“5 层加锁 + 逐点遍历 `StateTree`”退化为 **3 次无锁 `AtomicU64::load(Acquire)` 比较**（`route_generation`、`session_epoch`、`channel_fence_epoch`），耗时从 **~10–50 µs（碰撞时 1–8 ms）降至 ~5 ns**！
3. **`LatestDelivery` 去锁化与密集数组索引**：
   - 改为 `AppActor` 单线程独占状态（无 `Mutex`！上游只通过无锁 MPSC/位图通知它），彻底消灭 4 路锁争用；
   - 内部索引由 `HashMap<PointKey, PointSlot>`（SipHash）改为按 `PointKey::slot` 索引的紧凑向量/分片 `Vec<Option<PointSlot>>`（或至少用 `foldhash`/`rustc_hash::FxHashMap`），查找从 ~25ns 降至 **~2ns**！

---

### 瓶颈 5：核心数据布局膨胀、CoW 11 KB 整页写放大与 `normalize_sample` 冗余拷贝（P0/P1）

#### 精确代码证据与 64-bit 内存布局核算

| 核心类型 | 定义位置 | 64-bit 估算大小 & 对齐 | 浪费 / 膨胀根因 |
|---|---|---|---|
| `BinaryValue` | [`value/binary.rs#L16-L19`](../../../ng-gateway-models/src/value/binary.rs#L16-L19) | **40 B** (align 8) | `Bytes`(32B) + `retention_bytes: usize`(8B) |
| `NGValue` | [`value/mod.rs#L74-L92`](../../../ng-gateway-models/src/value/mod.rs#L74-L92) | **48 B** (align 16!) | `Int128(i128)` 强拉对齐至 16B + `Binary(BinaryValue)` 40B -> 对 `Float32`/`Int32`/`Bool` **83%–92% 为空洞浪费** |
| `Shared<T>` | [`allocation/mod.rs#L260-L263`](../../../ng-gateway-runtime/src/allocation/mod.rs#L260-L263) | **24 B** (Sized) / **32 B** (?Sized) | `OwningRef<StorageArc<dyn AllocationOwner>, T>` = 16B 胖指针 + 8B 投影指针，比标准 `Arc<T>`(8B) 大 **3 倍**！ |
| `PointSample` | [`sample/mod.rs#L233-L266`](../../../ng-gateway-models/src/sample/mod.rs#L233-L266) | **~288 B** (align 16) | 99% 标量不用的 `SourceQuality`(48B) + `Option<TimeQuality>`(48B) + `Option<ProtocolTimestamp>`(16B) + `SampleOrigin`(48B) + `RetainedBacking`(16B) 全内联！ |
| `SlotState` | [`pages.rs#L350-L378`](../../../ng-gateway-core/src/southward/state/pages.rs#L350-L378) | **~160–168 B** | `SlotValue`(24B) + 3 个 `DateTime<Utc>`(44B) + `OriginEpochs`(32B) + `RevisionPair`(16B) + `last_observed_ms`(8B) + `last_channel_version`(8B) + `Option<Shared<SlotEvidence>>`(**24B**!) |
| `StatePage<64>` | [`pages.rs#L651-L664`](../../../ng-gateway-core/src/southward/state/pages.rs#L651-L664) | **~11.3 KB** / 页 | 64 × ~168B + `last_loss: [u64; 64]`(512B) + header(40B)。**10 万点需 1,563 页 = ~17.6 MB**（仅当前一版，多版本并存翻倍） |
| `BranchNode<32>` | [`directory.rs#L118-L129`](../../../ng-gateway-core/src/southward/state/directory.rs#L118-L129) | **~1.1 KB** / 节点 | `[Option<StateNode>; 32]`，每个 `StateNode` 含 24B `Shared` -> 32 × 32B = 1,024B |
| `CanonicalPointEntry` | [`canonical_batch.rs#L86-L114`](../../../ng-gateway-core/src/northward/canonical_batch.rs#L86-L114) | **~464–480 B** / 点 | 内嵌完整 `PointSample`(288B) + 重复 `SampleOrigin`(48B) + `Arc<str>` + `Arc<BatchContext>` + `Option<Stamp>`，**每点独立 `Arc::new`** |

#### 额外致命拷贝证据
- **`normalize_sample` 无条件逐点克隆 288B `PointSample`**（[`ng-gateway-core/src/southward/ingress/preparation/mod.rs#L483-L548`](../../../ng-gateway-core/src/southward/ingress/preparation/mod.rs#L483-L548)）：
  `stage_point` 每次收到 `&PointSample` 仅仅为了覆写 `point_key`、`config_epoch`、`session_epoch` 三个字段，就执行 `let mut normalized = sample.clone();` 拷贝整整 ~288 字节外加多次 `Arc::clone`，传给 `project_against_version(&normalized)` 后立即 `drop(normalized)`！
- **CoW 树稀疏更新严重写放大**（[`directory.rs#L368-L410`](../../../ng-gateway-core/src/southward/state/directory.rs#L368-L410)）：
  在 IEC104 / OPC UA 突变上报或单设备小批量更新场景，哪怕只改 1 个点，CoW 都要：
  1. `PreparedShared::try_new`（堆分配 + 全局 `ByteBudget` CAS）
  2. `(**existing).clone()` 深拷贝整页 **~11.3 KB**（且对页内其他 63 个点的 `SlotValue::String`/`Binary` 与 `Option<Shared<SlotEvidence>>` 触发额外克隆检查与原子递增）
  3. 逐层深拷贝路径上的 `BranchNode<32>`（~1.1 KB × height）+ `SummaryLeaf`（~2 KB）+ `SummaryBranch`（~1.5 KB）+ `ChannelStateVersion`！
  4. **写放大倍数高达 15,000B ÷ 16B ≈ 900×**！

#### 零妥协极致重构方案
1. **压缩 `NGValue` 至 16B、压缩 `PointSample` 至 ≤ 64B**：
   - `NGValue` 中将 `Int128` 装箱或存为 `[u8; 16]`，`String` 改为 `Arc<str>`/Thin pointer 或 `Box<str>`，`Binary` 改为 `Arc<[u8]>`（8B 句柄，去掉 `Bytes` 32B 胖壳）——整个 `NGValue` 可压至 **16–24 字节（align 8）**！
   - `PointSample` 将 `source_quality.raw`、`time_quality`、`protocol_time`、`origin.source_id`、`retained_backing` 全部折叠进单个 `Option<Box<ColdSampleMeta>>`（8 字节！），热结构仅留 `point_id(4B) + flags(2B) + value(16–24B) + source_ts_ns(8B) + received_ts_ns(8B) + cold(8B)` = **48–56 字节**（刚好 1 条 64B Cache Line！比现在小 **5 倍**！）。
2. **状态存储彻底转向 SoA（Structure-of-Arrays）+ Seqlock / 双缓冲原地更新（或紧凑 16 点热页）**：
   - 工业网关的读者几乎全是按设备遍历最新值（北向转发 / WS 快照 / 控制反馈），根本不需要为每一次 10ms 采集保留不可变持久化 HAMT 历史树！
   - **极致方案（SoA + Per-Slot Seqlock / Compact Atomic Slot）**：
     ```rust
     /// Ultra-compact 32-byte hot slot (2 slots per 64B cache line) for scalar points.
     /// Cold timestamps/revisions/evidence live in parallel SoA arrays touched only when needed.
     #[repr(C, align(8))]
     pub struct HotScalarSlot {
         /// Packed odd/even sequence lock (odd = writer active, even = committed revision).
         pub seq: AtomicU64,
         /// Raw 64-bit value bits (f64/f32/i64/u64/bool/packed-ptr to cold heap slot).
         pub raw_bits: AtomicU64,
         /// Packed flags (DataType, Validity, Freshness, Scope, UpdateKind) + logical_bytes.
         pub flags_and_meta: AtomicU64,
         /// Compact monotonic/epoch-relative timestamp in microseconds or nanos.
         pub ts_ns: AtomicU64,
     }
     ```
     - **0 次堆分配、0 次 CoW 整页拷贝、0 次 `ByteBudget` CAS**！10 万个标量点常驻内存仅需 **3.2 MB**（对比现在 ~18–36 MB），写入单点仅需 4 条 L1 缓存写指令（~15 ns），完全无锁支持百万点/秒并发读写！
   - **若业务强约束必须保留跨点原子快照语义**：至少将 `StatePage` 缩小为 `P = 16`（减少 4× CoW 拷贝）、用原始 `triomphe::Arc` (8B) 替换 `Shared<T>` (24B)、把 `DateTime<Utc>` 换成 `i64` Unix 纳秒、把 `OriginEpochs` 从每点 32B 提升为页/通道级元数据（同一通道 99.9% 的点共享同一个 `config_epoch`/`session_epoch`！），可将单页 CoW 体积从 **11.3 KB 压降至 ~1.2 KB（缩减 9×）**。
3. **直接删除 `normalize_sample` 的 `sample.clone()`**（[`preparation/mod.rs#L539`](../../../ng-gateway-core/src/southward/ingress/preparation/mod.rs#L539)）：将 `generation: IngressGeneration` 作为参数传入 `project_against_version`，实现零拷贝投影。

---

### 瓶颈 6：全局级联 `ByteBudget` 原子 CAS 缓存行乒乓与 `WorkerAllocator` 包装层（P1）

#### 精确代码证据
1. **全局单一 `AtomicUsize` 级联 CAS 风暴**：
   - [`ng-gateway-runtime/src/admission/mod.rs#L42-L55`](../../../ng-gateway-runtime/src/admission/mod.rs#L42-L55) & [`L244-L270`](../../../ng-gateway-runtime/src/admission/mod.rs#L244-L270)：
     每个 `ByteBudget::Category` 的 `charge(bytes)` 先对自己执行 `try_update(Ordering::AcqRel)`，再递归调用 `parent.charge(bytes)` 对根 `ProcessMemory` 的**全局唯一 `ByteBudgetState::used`** 执行 `try_update(Ordering::AcqRel)`！释放时同样逐级 `fetch_sub(Ordering::AcqRel)`。
   - 在热路径上，每一次 `PreparedShared::try_new`（每个 CoW 页/分支）、每一次 `Buffer::try_with_capacity`、每一次南向 `BatchTarget::decode` 逐点 `ByteLease`、每一次北向 `NGB3` 帧 `reserve`/`shrink_to`、每一次 ThingsBoard `Buffer::new` 与 `MqttPublish::new`、每一次 Kafka `OutboundMessage::admit` 都在高频冲击这同一个 64 字节缓存行！
   - 更糟的是 `DataLease`（[`admission/mod.rs#L368-L410`](../../../ng-gateway-runtime/src/admission/mod.rs#L368-L410)）还套了一层 `maitake_sync::spin::Spinlock` + `Shared<DataLease>`（堆分配 + vtable 动态派发 `Finalizer::drop`）！
2. **`WorkerAllocator` 包裹全局每一次 `malloc`/`dealloc`**（[`ng-gateway-bin/src/main.rs#L65`](../../../ng-gateway-bin/src/main.rs#L65), [`engineering_heap.rs#L60-L128`](../../../ng-gateway-native/src/engineering_heap.rs#L60-L128)）：
   - 仅为了支持一次性子进程 IEC XSD worker 的堆上限检测，把主网关进程的所有 `alloc` / `alloc_zeroed` / `realloc` / `dealloc` 全部包进了 `WorkerAllocator`：每次分配都要多做 1 次 `self.limit.load(Ordering::Relaxed) != HOST`、再调 `complete()` 做 `ptr.is_null() && limit != HOST` 检查，且在 `opt-level = "s"` 下极易破坏 jemalloc 分配路径的内联。

#### 瓶颈机制
- 在 8–32 核处理器上，多核同时对同一个全局 `AtomicUsize` 做 `lock cmpxchg` / `ldaxr+stlxr` 会导致 MESI 缓存行在核心间剧烈失效迁移（Cache-Line Bouncing），单次 CAS 延迟从无争用的 **5 ns 退化至 80–300 ns**，且拖慢所有并发采集和转发线程！

#### 零妥协极致重构方案
1. **Per-Thread / Per-Core 分片配额池（Thread-Local Slab Batching，类似 Linux `percpu_counter` / jemalloc `tcache`）**：
   - 每个线程本地缓存一小块已从全局 `ByteBudget` 批量预支的信用额度（如 `256 KiB` 局部桶，64B 缓存行对齐防伪共享）。
   - 小额 `reserve`/`release` 100% 在线程本地 `Cell<usize>` 完成（**0 条原子指令！**），仅当本地桶不足或超额（如 `> 512 KiB`）时才向全局根做一次批量结算，全局原子操作频率骤降 **100–1,000 倍**！
2. **IEC XSD Worker 拆分为独立轻量子二进制（或仅在 `worker` 二进制安装 `WorkerAllocator`）**：
   - 主进程 `ng-gateway-bin` 直接使用裸 `#[global_allocator] static GLOBAL: Jemalloc = Jemalloc;`，消除全局每一次分配的包装检查。

---

### 瓶颈 7：协议驱动与北向插件具体热路径失血点（P1）

#### 7.1 Modbus 南向驱动（[`ng-gateway-southward/modbus`](../../../ng-gateway-southward/modbus)）
- **代码证据 1（每 tick 逐点 `Vec` 堆分配）**：[`modbus/src/handle/mod.rs#L406-L416`](../../../ng-gateway-southward/modbus/src/handle/mod.rs#L406-L416)
  每个轮询 tick 都为 `compiled.inputs` 里的**每一个点**分配一个独立的 `vec![0u16; quantity]` 或 `vec![false; quantity]`，再建一个 `vec![None; inputs.len()]`！10 万点 100ms 轮询 = 每秒 **100 万次微小 `Vec` 分配/释放**！
- **代码证据 2（缺失 `TCP_NODELAY`）**：[`modbus/src/connector.rs#L57-L61`](../../../ng-gateway-southward/modbus/src/connector.rs#L57-L61) -> [`ng-gateway-southward-transport/src/tcp/mod.rs#L486`](../../../ng-gateway-southward-transport/src/tcp/mod.rs#L486) -> [`sdk/src/southward/transport/mod.rs#L65`](../../../ng-gateway-sdk/src/southward/transport/mod.rs#L65)。S7/MC/IEC104/EtherNet/IP/IEC61850 都显式调用了 `set_nodelay(true)`，唯独通用 `connect_tcp_metered` 与 Modbus TCP **没有设置 `TCP_NODELAY`**！Modbus TCP 请求仅 12 字节，极易触发 Linux Nagle + Delayed ACK 引发 **40ms 周期性尾延迟尖刺**！
- **代码证据 3（单连接强串行 + 每帧 `Arc<Authority>` 堆分配）**：[`modbus/src/connection.rs#L270-L360`](../../../ng-gateway-southward/modbus/src/connection.rs#L270-L360)。尽管 `collector_concurrency_profile()` 宣称 TCP 并发 8，实际底层只有一个 `Mutex<Slot>` 包裹单条 `tokio-modbus` 连接，8 个并发组全在互斥锁前排队；且每一次 `authorize()` 都 `Arc::new(Authority { ... })` 堆分配一次并做两次 `ArcSwapOption::store`！
- **极致重构**：
  1. 在 `connect_tcp_metered` 默认启用 `stream.set_nodelay(true)` 并支持可配 `SO_SNDBUF`/`SO_RCVBUF`；
  2. 消除逐点 `Vec` 分配：对未跨 batch 的点（占 99.9%）直接从 Modbus PDU 响应切片零拷贝原地解码，仅对极少数跨 batch 点在复用扁平 scratch buffer 中拼接；
  3. 用无堆分配原子槽替代每帧 `Arc<Authority>`，并实现真正的 Modbus TCP Transaction ID 管线化（Pipelining）或连接池。

#### 7.2 ThingsBoard 北向插件（[`ng-gateway-northward/thingsboard`](../../../ng-gateway-northward/thingsboard)）
- **代码证据 1（每次发布通过 `ExtensionStore` 写 SQLite `DELETE+EXTRA`！）**：[`thingsboard/src/mqtt.rs#L65-L70`](../../../ng-gateway-northward/thingsboard/src/mqtt.rs#L65-L70), [`protocol_store/live.rs#L290-L390`](../../../ng-gateway-northward/thingsboard/src/protocol_store/live.rs#L290-L390), [`protocol_store/journal.rs#L156-L250`](../../../ng-gateway-northward/thingsboard/src/protocol_store/journal.rs#L156-L250)。
  每次 `rumqttc` 保存 QoS 1/会话 checkpoint，`Journal::publish` 都要算 SHA-256、跨 FFI 调 `ExtensionStore::set_raw` 写 SQLite（超 32KB 还拆块写 `PENDING` + N chunks + `ROOT` + delete old + delete `PENDING`，连续多次 `synchronous=EXTRA` fsync！）。且 `MAX_READY_PUBLISHES` 硬限为 8（[`mqtt.rs#L18`](../../../ng-gateway-northward/thingsboard/src/mqtt.rs#L18)）。
- **代码证据 2（二次拷贝 + 常量 topic 重复验证/分配）**：[`payload/mod.rs#L179-L250`](../../../ng-gateway-northward/thingsboard/src/payload/mod.rs#L179-L250) 与 [`handle.rs#L65-L106`](../../../ng-gateway-northward/thingsboard/src/handle.rs#L65-L106), [`L448-L458`](../../../ng-gateway-northward/thingsboard/src/handle.rs#L448-L458)。
  - `TelemetryChunker::new` 每批新建 4 个预算 `Buffer`；每个点先序列化到 `scratch_key`/`scratch_val`，再 memcpy 进 `payload`；
  - `MqttPublish::new` 对编译期常量 `v1/gateway/telemetry` 每次都跑 `TopicLength`、`Shared<DataLease>`、`original.format` 堆分配 `String`、`rumqttc::valid_topic`，回到 `submit_delivery` 第 450 行**再遍历验一遍 `valid_topic`**！
- **代码证据 3（未显式配置 MQTT socket `TCP_NODELAY`）**：`mqtt.rs` 中 `MqttOptions` 未配置 socket nodelay/sendbuf。
- **极致重构**：
  - 高频遥测默认走 QoS 0 / 内存态会话（或仅对控制/关键事件启用本地轻量 WAL 批刷盘，绝不走全表 `ExtensionStore` JSON+SHA256+SQLite EXTRA！）；
  - 静态 topic 使用 `Bytes::from_static(b"v1/gateway/telemetry")` 零分配零校验；
  - `TelemetryChunker` 直接向可复用 `Vec<u8>` 原地写入（超限时回退游标截断 `payload.truncate(checkpoint)`），消除 `scratch_key`/`scratch_val` 二次拷贝与每批 4 次 `Buffer` 分配！

#### 7.3 Kafka 北向插件与 `MappedJson`（[`ng-gateway-northward/kafka`](../../../ng-gateway-northward/kafka), [`ng-gateway-northward-codec/src/mapping/mod.rs`](../../../ng-gateway-northward-codec/src/mapping/mod.rs)）
- **代码证据 1（`MappedJson` 三重中间树物化）**：[`mapping/mod.rs#L350-L505`](../../../ng-gateway-northward-codec/src/mapping/mod.rs#L350-L505)。
  虽然做了静态依赖裁剪（`direct_var`），但每条消息依然：
  1. 构造 `Arc<jmespath::Variable>` 堆树（每个字符串/对象/数组节点各自堆分配 `Arc` + `BTreeMap`）；
  2. 每条规则执行后调用 `serde_json::to_value(result.as_ref())`（[`mapping/mod.rs#L494`](../../../ng-gateway-northward-codec/src/mapping/mod.rs#L494)）再转成 `serde_json::Value` 树；
  3. 再用 `input::check_value` 遍历整棵 `Value` 树，再插进 `Value::Object(Map)`，最后再 `serde_json::to_writer` 序列化！
- **代码证据 2（Kafka 热路径每消息堆分配 + `BaseProducer` 1ms 轮询）**：[`kafka/handle/mod.rs#L198-L275`](../../../ng-gateway-northward/kafka/src/handle/mod.rs#L198-L275) 每次构造 `HashMap<String, String>` headers、`PayloadBuffer` -> `into_exact_vec()`（触发 `shrink_to_fit` 潜在重新分配+拷贝！）、`OutboundMessage::admit` 双次预算操作；[`kafka/producer/mod.rs#L35-L45`](../../../ng-gateway-northward/kafka/src/producer/mod.rs#L35-L45) `MAX_PENDING_DELIVERIES = 1024` 过小且空闲/半满时 `DELIVERY_POLL = 1ms` 轮询导致低吞吐场景尾延迟额外增加 ~0.5–1ms。
- **极致重构**：
  - 对 90% 常见简单路径映射（如 `device.name`、`data.values[*].value`、字段重命名）在编译期识别为 **Direct Projection Bytecode / Fast Path**，直接从 `DeliveryView` 流式写出目标 JSON，完全绕过 `jmespath::Variable` 和 `serde_json::Value`！仅对含复杂过滤/聚合函数的表达式回退至 JMESPath，且直接序列化 `Variable` 而不再转 `serde_json::Value`。
  - Kafka headers 改用定长栈数组 `[(&str, &str); 6]`，移除 `into_exact_vec()` 缩容拷贝，放宽 `MAX_PENDING_DELIVERIES` 至 16,384+ 并启用线程复用编码缓冲。

---

### 瓶颈 8：SQLite 硬锁 `DELETE` + `synchronous=EXTRA` + `max_lifetime=5s` 扼杀写性能（P0/P1）

#### 精确代码证据
- [`ng-gateway-storage/src/sql/sqlite.rs#L112-L154`](../../../ng-gateway-storage/src/sql/sqlite.rs#L112-L154)：
  - 写连接池 `physical_limit = 1`；
  - 强行配置 `.synchronous(SqliteSynchronous::Extra)`；
  - `after_connect` 钩子**硬编码断言** `!journal.eq_ignore_ascii_case("delete") || synchronous != 3` 直接拒绝启动！
  - 完全未配置 `PRAGMA mmap_size`、`PRAGMA cache_size`、`PRAGMA temp_store = MEMORY`！
- [`deploy/docker/resources/gateway.toml#L303-L307`](../../../deploy/docker/resources/gateway.toml#L303-L307)：
  - `idle_timeout = 5000`、`max_lifetime = 5000` — **每 5 秒就销毁并重建所有 SQLite 物理连接**！每个新连接重新执行 `after_connect` 的 3 条 `PRAGMA` 查询 + `writer_identity::install` + 丢失全部 prepared statement 缓存和页面缓存！

#### 瓶颈机制
- **SQLite `DELETE` + `EXTRA` 的 IO 灾难**：在 `DELETE` 模式下，写事务阻塞所有并发读（包括 Web UI / 控制查询 / 鉴权），并且 `synchronous = EXTRA (3)` 会在每次事务提交时对主数据库文件、回滚日志文件、**以及父目录元数据**执行多轮 `fsync`（防止断电后 rollback journal 幽灵恢复）。在工业边缘常见 eMMC / SD 卡 / Docker overlayfs 上，单次 `fsync` 耗时 5–30ms，一次写事务高达 **20–100ms（10–50 writes/sec 上限）**！
- **被波及的运行期高频写入**：控制操作持久审计（[`persistence.rs#L35`](../../../ng-gateway-core/src/gateway/persistence.rs#L35)）、资源配额告警（`quota_alarms`）、以及最致命的 **ThingsBoard `ExtensionStore` MQTT checkpoint 写入**全被堵在唯一 1 个 `DELETE+EXTRA` 写连接上，并且每 5 秒还被 `max_lifetime=5000` 强杀重连！

#### 零妥协极致重构方案
1. **将 SQLite 切换至工业级高性能配置**：
   - `PRAGMA journal_mode = WAL;`（读写完全并发，追加写替代原地随机写）
   - `PRAGMA synchronous = NORMAL;`（WAL 模式下仍保证崩溃一致性，仅在 checkpoint 时 fsync，写吞吐立增 **20–100×**；若极少数审计表需掉电零丢失可采用**单线程批合并事务写入器**每 5–10ms `BEGIN IMMEDIATE ... COMMIT` 批量提交，在 `synchronous=FULL` 下也能跑出 5,000+ ops/s！）
   - `PRAGMA temp_store = MEMORY;`、`PRAGMA cache_size = -32768;`（32MB 页缓存）、`PRAGMA mmap_size = 268435456;`（256MB 内存映射读）、`PRAGMA wal_autocheckpoint = 1000;`
2. **修复 `max_lifetime`**：SQLite 是本地文件句柄，**严禁设置 5 秒 `max_lifetime`**！改为 `None`（常驻连接），永久复用 SQLite statement cache 与 page cache！
3. **分离热/冷存储**：高频率的协议会话 checkpoint（如 MQTT inflight 状态）绝对不要以 JSON 键值形式塞进主配置 SQLite；应独立使用轻量 append-only WAL 文件或彻底内存化（按 QoS 级别可选）。

---

### 瓶颈 9：非业务开销反噬热路径 & 失真的 `ng-gateway-bench`（P1）

#### 精确代码证据
1. **北向热路径指标拿 `std::sync::RwLock::write()`**：
   - [`ng-gateway-common/src/metrics/northward.rs#L118-L216`](../../../ng-gateway-common/src/metrics/northward.rs#L118-L216)：每次投递确认调用 `record_uplink_success` -> `AppSnapshotState::record_sent` -> **`self.last_sent.write()`（`std::sync::RwLock` 写锁）+ `Utc::now()`**！而同模块南向已经优化为无锁 `AtomicU64`（[`metrics/southward/mod.rs#L79-L83`](../../../ng-gateway-common/src/metrics/southward/mod.rs#L79-L83)）。
   - 同时 `SouthwardChannelMetricHandles::record_collect_batch`（[`metrics/southward/mod.rs#L226-L246`](../../../ng-gateway-common/src/metrics/southward/mod.rs#L226-L246)）每次采集都要获取 `self.device_metrics.lock()`（`parking_lot::Mutex`）并执行 2 次 `Histogram::observe`（Prometheus Rust 的 `Histogram` 每次 `observe` 对所有桶做查找+原子加，还带浮点和累加原子 CAS）。
2. **南向采集结束 3 次加锁 `session.lock()` + 跨 FFI `validate_reply()`**：
   - [`ng-gateway-core/src/southward/ingress/collection.rs#L173-L215`](../../../ng-gateway-core/src/southward/ingress/collection.rs#L173-L215) & [`L540-L658`](../../../ng-gateway-core/src/southward/ingress/collection.rs#L540-L658)：一次 `finish_native` 竟锁 3 次 `self.session.lock()`，且在提交前专门解锁再跨 FFI 调一次 `driver.session_capabilities(generation)`（`binding.validate_reply()`），而稳态非 OPC UA 驱动的能力根本不会动态变化！
3. **`ng-gateway-bench` 严重失真，完全测不到真实瓶颈！**
   - [`ng-gateway-bench/src/main.rs#L368-L410`](../../../ng-gateway-bench/src/main.rs#L368-L410) & [`ng-gateway-bench/src/ingress.rs#L118-L154`](../../../ng-gateway-bench/src/ingress.rs#L118-L154)：
     场景 1–6 把单个驱动静态编译进 bench 二进制，直接 `ch.collect_once().await` 然后把结果丢弃（`ReadBenchmarkIngress::accept` 直接返回 `Err(Unavailable)`）。**这相当于把法拉利的发动机拆下来在台架空转，却完全没接上沉重的变速箱和生锈的车轮**——它完全绕过了：
     - ABI v5 cdylib 边界与单线程插件 Runtime；
     - `ChannelSampleIngress`、`StateTree` CoW、`DirtyQueue`；
     - 单任务 `Forwarder`、`CanonicalSampleBatch` 的逐点 `serde_json` 测长；
     - `LatestDelivery`、`Submission::check` 退避、北向 `NGB3` 与编码发送！

#### 零妥协极致重构方案
1. **北向指标彻底无锁化**：将 `AppSnapshotState::last_sent` / `last_error` 与 `ManagerSnapshotState::last_update` 全部替换为 `AtomicU64`（存 epoch ms，与南向一致），且用粗粒度单调时钟（每 1ms 更新的全局时钟或 `coarsetime`）替代热路径高频 `Utc::now()` syscall！
2. **南向 `device_metrics` 无锁化**：按 `local_device_idx` 存储固定数组 `[AtomicDeviceCounters]`，彻底移除热路径 `Mutex<DeviceMetrics>`；高频 `Histogram::observe` 改为采样（如每 N 次采集或用无锁 HDR/线程本地直方图聚合）。
3. **非自适应驱动跳过 `validate_reply()` FFI 往返**，并将 `finish_native` 的 3 次 `session.lock()` 合并为 1 次。
4. **重建端到端全链路基准套件（`ng-gateway-bench e2e`）**：新增覆盖真实 `Southward(mock/local TCP) -> Ingress -> State -> Forwarder -> Northward(1/4/16 sinks) -> Null/Local Broker` 的端到端压测与微基准（`criterion`），输出精确的 `points/sec`、`allocs/point`、`bytes/point`、`p50/p99/p99.9` 延迟与稳态 RSS。

---

### 瓶颈 10：编译 Profile、运行时配置、序列化器与内存分配器未榨干硬件极限（P1/P2）

#### 精确代码证据与调研对比
1. **`[profile.release]` 使用 `opt-level = "s"`（[`Cargo.toml#L583-L613`](../../../Cargo.toml#L583-L613)）**：
   - 注释称 "`opt-level = "s"` 通常只比 O3 慢 2–5%"。该经验仅对纯低频 I/O 代理成立；在 **100k–1M pts/s** 的数据面热路径（位图扫描、循环字节解码、CRC/字节序转换、JSON 序列化、SIMD 内存拷贝）中，`opt-level = "s"` 会**主动抑制 LLVM 向量化（SLP/Loop Vectorizer）、循环展开和激进内联**，在 ARM64 NEON 与 x86_64 AVX2 上常造成 **15%–35% 的热循环吞吐损失**！
   - 结合业界 Rust 极致性能最佳实践（`rustc` 自身、Vector、Cloudflare Pingora）：最佳组合不是用 `opt-level = "s"` 赌 I-cache，而是 **`opt-level = 3` + `lto = true` + `codegen-units = 1` + PGO（Profile-Guided Optimization）+ Linux BOLT**——PGO 让编译器**只对热点路径做 O3 展开和向量化，对冷路径（Web API/配置/错误处理/XSD）自动按 size 优化**，兼得最高吞吐与最优 I-cache 局部性！
2. **`jemalloc` 零运行期调优（全仓 0 处 `MALLOC_CONF` / `_RJEM_MALLOC_CONF` 配置）**：
   - 见 [`Cargo.toml#L533`](../../../Cargo.toml#L533) 与 [`gateway.Dockerfile#L240-L290`](../../../deploy/docker/gateway.Dockerfile#L240-L290)。
   - 在容器/边缘多核节点上，默认 `jemalloc` 会按 `4 × CPU cores` 创建 arena（例如 16 核建 64 个 arena），且 `background_thread:false`、`dirty_decay_ms:10000`——突发流量后长期不归还脏页给 OS，造成严重 **RSS 内存棘轮（Memory Ratcheting）与容器 OOM**。
   - **重要细节**：`tikv-jemallocator` 开启了 `unprefixed_malloc_on_supported_platforms`，因此在 Linux 上配置参数时应验证并使用 `MALLOC_CONF`（及兼容导出 `_RJEM_MALLOC_CONF`，或直接通过编译期 `#[export_name = "malloc_conf"]` 静态固化默认策略）：
     `background_thread:true,dirty_decay_ms:1000,muzzy_decay_ms:0,narenas:4,tcache_max:16384`。
3. **JSON 序列化器与哈希算法未用极速替代**：
   - 全仓热路径序列化全用 `serde_json` 标量循环，且在 `NGValue::Serialize`（[`value/mod.rs#L118-L143`](../../../ng-gateway-models/src/value/mod.rs#L118-L143)）中对 `Int64`/`UInt64`/`Int128`/`Timestamp` 走 `serializer.collect_str(v)`（触发 `core::fmt` 通用格式化分发，比直接 `itoa::Buffer` 慢 3–5×！）；对 `Float32`/`Float64` 可直接用 `ryu::Buffer` + 线程局部复用 `Vec<u8>`。
   - 对结构化 JSON 编解码，在 x86_64/aarch64 可评估 **`sonic-rs`**（SIMD 加速，1.5–2× 于 `serde_json`，直接兼容 serde 无需 tape），或在 ThingsBoard/KV/TimeseriesRows 专用编码器中手写零拷贝 `itoa` + `ryu` + SIMD 字符串转义扫描（`memchr` 已在 `Cargo.toml` 依赖中！），吞吐可达 **`serde_json` 的 3–5×**！
   - 全仓热路径 `HashMap` / `DashMap`（`LatestDelivery::points`、`groups`、`app_actors`、`devices`、`point_entries_by_id`）全用标准库默认加密哈希 `RandomState`（SipHash-1-3），对 `i32`/`PointKey(u64)` 整数键哈希开销比 `foldhash` / `rustc-hash`（`FxHasher`）慢 **3–6×**！
4. **移除 `Cargo.toml` 中无用的 `tokio/tracing` feature**：
   - [`Cargo.toml#L254`](../../../Cargo.toml#L254)：改为按需 feature（`rt-multi-thread`, `net`, `io-util`, `sync`, `time`, `signal`, `macros`, `fs`），去掉 `full` 和 `tracing`（仅在单独的 `tokio-console` 诊断 feature 中启用），防止外部误设 `RUSTFLAGS="--cfg tokio_unstable"` 引发生产性能断崖，同时缩减编译产物与二进制体积。
5. **`tracing` 编译期日志级别裁剪**：
   - [`Cargo.toml#L244`](../../../Cargo.toml#L244) 当前未配置 `release_max_level_debug` / `release_max_level_info`。虽然 `tracing` 未命中过滤时开销极低（1–2 条指令），但在百万点/秒热循环里大量 `debug!` 仍污染 I-cache 与增加栈帧大小；建议在生产构建评估 `release_max_level_debug`（剔除所有 `trace!` 分支）。

---

## 5. 业界标杆架构对照（Vector / NeuronEX / EMQX / NanoMQ）

| 架构维度 | 业界标杆实践（Vector / NeuronEX / EMQX / Rust 高吞吐网关） | `ng-gateway` 现状 | 关键差距与借鉴 |
|---|---|---|---|
| **插件与核心边界** | **NeuronEX / Vector**：内置核心协议（Modbus/OPC UA/S7/Kafka/MQTT）与主引擎**静态编译在同一运行时**，共享线程池与内存池；仅用户自定义扩展走外部进程/WASM/C ABI | 全部 14 个内置驱动/插件强走 `cdylib` + 14 套独立 Tokio Runtime（默认单线程） | **最大结构性红利**：内置静态链接可一步消除 FFI、双 Runtime 与重复代码段 |
| **数据流拓扑** | **Vector / EMQX**：无中心单点泵，采用 **Sharded Pipeline / 线程亲和无锁环 + 批量处理（Batching）**，单条消息绝不单独 `tokio::spawn` | 全局唯一 `Forwarder` task 串行泵送；北向每批 `JoinSet::spawn` + 大锁账本 | 必须消灭单点 `Forwarder` 和每批 `spawn`，转向分片无锁批流 |
| **核心数据布局** | **ClickHouse / Vector / Arrow**：热冷分离、**SoA 紧凑列式/扁平缓冲**、字符串驻留（Interning）与池化复用 | `PointSample` ~288B、`CanonicalPointEntry` ~480B 逐点 `Arc`、`StatePage<64>` 11.3KB CoW | 重构为 32B 热槽 / 扁平批切片，消灭逐点 `Arc` 与 CoW 写放大 |
| **序列化热路径** | **`sonic-rs` / `itoa` + `ryu` + 线程局部缓冲复用**，严禁为估算长度做二次序列化 | 热路径对每个 `PointSample` 先跑一遍完整 `serde_json::to_writer` 测长丢弃，下游再编一次 | 立即用 `O(1)` 估算替代伪测长，并复用线程局部编码缓冲 |
| **边缘持久化** | **SQLite WAL + `synchronous=NORMAL` + `mmap` + 单写者批事务**；高频遥测不触盘 | 硬锁 `DELETE` + `synchronous=EXTRA` + `max_lifetime=5s`，且 TB MQTT checkpoint 走 SQLite | 切 WAL+NORMAL+常驻连接，并将 MQTT 高频流与 SQLite 彻底解耦 |
| **编译与内存调优** | `opt-level = 3` + LTO + **PGO/BOLT**；jemalloc 配置 `background_thread:true,dirty_decay_ms:1000,narenas` | `opt-level = "s"`；jemalloc 零参数调优；`WorkerAllocator` 包装所有全局分配 | 转向 O3+PGO、固化 jemalloc 边缘参数、移除主进程分配包装器 |

---

## 6. 分优先级极致优化路线图（P0 / P1 / P2）

### Phase 0（P0：立竿见影、收益 5–15×，彻底打通 100k–300k pts/s）
1. **斩断 `CanonicalSampleBatch` 逐点 `serde_json::to_writer` 伪测长与逐点 `Arc` 分配**（`canonical_batch.rs`）→ 改 `O(1)` 估算 + 批级扁平共享结构。
2. **消除单点 `Forwarder` 瓶颈 & `DirtyQueue` 批量 pop**（`forwarding.rs`、`dirty.rs`、`snapshot.rs`）→ 分片并行转发或每订阅者直连状态游标。
3. **内置驱动/插件静态直连（默认编译特性），共享主 Tokio Runtime**（`southward/loader.rs`、`northward/loader.rs`、`ng-gateway-bin`）；同步将 `plugin_worker_threads` 对外部 cdylib 改为可伸缩配置，并彻底移除热路径 `dladdr`（`verify_address`）和逐点 FFI 回调。
4. **重写北向 `AppActor` 投递环**：用 `FuturesUnordered` / 固定槽替换每批 `JoinSet::spawn`，用 `u64` 单调 ID 替代 `Uuid::new_v4()`，用 3 次无锁 `AtomicU64` epoch 校验替代 `Submission::check` 二次全量重查与 **1–8ms 退避睡眠**。
5. **修复 SQLite 性能陷阱**：启用 `WAL + synchronous=NORMAL + mmap_size + cache_size + temp_store=MEMORY`，移除 `max_lifetime=5000`，并将 ThingsBoard 高频遥测与 SQLite `ExtensionStore` 解耦。

### Phase 1（P1：冲击 500k–1M pts/s 与亚毫秒 p99、极致低 RSS）
6. **核心数据结构全面瘦身 & SoA 化**：
   - `NGValue` 压至 16–24B、`PointSample` 冷字段装箱压至 ≤ 56B、删除 `normalize_sample` 逐点 `clone()`；
   - `ChannelStateStore` 转向 SoA + Seqlock（或 16 点紧凑页 + 8B `triomphe::Arc` + 页级 epoch 提升），将写放大从 ~900× 降至 < 5×。
7. **`ByteBudget` 线程局部批量预支（Per-Thread Slab）**：彻底消除多核全局 `AtomicUsize` CAS 缓存行乒乓；主进程脱离 `WorkerAllocator` 包装。
8. **协议驱动与编码器深度榨干**：
   - `connect_tcp_metered` 默认启用 `TCP_NODELAY`；
   - Modbus 消除每 tick 逐点 `vec![]` 与每帧 `Arc<Authority>`，支持 TCP pipelining；
   - ThingsBoard 原地直写 + 静态 topic 零分配；
   - `MappedJson` 简单路径编译为无中间树直写指令；
   - 热路径 `HashMap` 换 `foldhash` / `rustc-hash`，数值序列化换 `itoa` / `ryu`，引入线程局部复用编码 `Vec<u8>`。
9. **无锁化北向指标 & 合并南向 `session.lock()`**：消灭 `AppSnapshotState` 的 `RwLock::write()` 和 `device_metrics` 的 `Mutex`。

### Phase 2（P2：编译期/硬件极限压榨 & 真实回归门禁）
10. **构建链升级**：主二进制与热路径 crate 启用 `opt-level = 3` + LTO + **PGO（配合真实端到端压测 profile）+ BOLT**（Linux x86_64/arm64）；固化 jemalloc `background_thread:true,dirty_decay_ms:1000,muzzy_decay_ms:0,narenas`；清理 `tokio` `tracing`/`full` feature。
11. **重写 `ng-gateway-bench` 端到端压测体系**：覆盖真实 `Southward -> Core -> State -> Northward` 全链路，并在 CI 建立 `points/s`、`p99 latency`、`allocs/point`、`peak RSS` 回归红线。

### 预期端到端性能跃升估算（以 8 核 x86_64 / 4 核 ARM64 为例）

| 指标 | 当前架构估算（真实端到端） | 完成 P0 后 | 完成 P0 + P1 + P2 后 |
|---|---|---|---|
| **端到端吞吐（8C x86_64，1 北向）** | ~20k–45k pts/s | 180k–350k pts/s | **600k–1.2M+ pts/s** |
| **端到端吞吐（4C ARM64 边缘盒）** | ~5k–15k pts/s | 60k–120k pts/s | **200k–400k+ pts/s** |
| **4 路北向扇出吞吐衰减** | 衰减 > 65%（单 Forwarder + 锁争用） | 衰减 < 25% | **衰减 < 10%（零拷贝共享状态页）** |
| **内部数据面 p99 延迟** | 3–15 ms（争用退避 + 跨 Runtime + Nagle） | 0.5–2 ms | **< 0.15–0.3 ms** |
| **10 万点稳态 RSS（含 10 驱动 + 2 插件）** | ~180–300 MB（重复 `.so` + 多 Runtime + 膨胀结构） | ~90–140 MB | **~45–75 MB** |

---

## 7. 需要用户拍板的关键性能 / 体积 / 架构权衡问题

以下 6 项核心取舍涉及产品定位、安全模型与交付形态，需由您做最终架构裁决：

1. **内置驱动/插件：静态编译直连 vs 强制全部走 `cdylib` ABI v5 隔离？**
   - **选项 A（极致性能推荐）**：内置驱动与内置北向插件默认静态链接入 `ng-gateway-bin`（零 FFI、共享主 Tokio Runtime、单份代码段、全程序 LTO），仅第三方自定义插件走 ABI v5 `cdylib`。
   - **选项 B（完全统一交付）**：维持所有驱动/插件均为独立 `.so`，但必须重写 ABI v5 为批量连续缓冲区（彻底删除逐点回调、`dladdr`）并调优插件线程池（仍会损失跨 Runtime 唤醒与 ~40MB 重复代码段）。
2. **二进制体积 vs 极致吞吐：`opt-level = "s"` vs `opt-level = 3` + PGO/BOLT？**
   - 切至 `opt-level = 3` + PGO 会使最终二进制增大约 **15–30%**（例如从 ~20MB 增至 ~25MB），但结合内置静态链接消除 47MB 重复 `.so` 后，**总安装包体积反而更小**，且热循环性能提升 **15–35%**。是否接受单二进制体积小幅上升换取极致吞吐？
3. **状态存储一致性模型：极速 SoA + Seqlock vs 保留跨点原子快照 CoW 树？**
   - 若工业控制/WS 监控可以接受“单点原子 + 批次版本号一致”（SoA + Seqlock），可将写入内存拷贝降为 **0**、状态内存缩减 **5×**；若业务强要求“跨多设备单次提交的不可变历史快照”，则采用精简 CoW（16 点页 + 8B `Arc` + 页级 epoch，降写放大 ~9×）。您倾向哪一种？
4. **精细内存预算模型：全局实时逐对象 `ByteBudget` 精确记账 vs Per-Thread 分片批量预算（允许 ~1–2MB 误差窗口）？**
   - 当前架构追求精确到每个 `ByteLease` 字节级别的全局硬上限，这直接导致多核原子 CAS 乒乓。如果允许每个 worker 线程有 `128–256 KiB` 局部信用缓冲（总偏差不超过 `threads × 256 KiB`），即可消除 **99%+ 的跨核原子争用**。是否批准放宽到线程分片批量记账？
5. **SQLite 耐久性策略：`DELETE + synchronous=EXTRA` vs `WAL + synchronous=NORMAL`（或单写者 5ms 批事务 `WAL + FULL`）？**
   - 当前 `DELETE + EXTRA` 虽能防极端断电下的目录元数据损坏，但在边缘闪存上几乎锁死了写吞吐（< 50 TPS）。是否允许默认切换到 `WAL + NORMAL`（并保留配置项供极端高可靠场景开启 `FULL` + 批提交），同时将 ThingsBoard MQTT 会话 checkpoint 迁出主配置库？
6. **高吞吐遥测的 ThingsBoard / Kafka 语义：是否默认分离“高频遥测快车道（轻量标量 JSON / 可选 QoS 0）”与“完整溯源审计模式（15 字段完整 `PointSample`）”？**
   - 目前 ThingsBoard 即使推普通遥测，也会把每个点序列化成包含 15 个元数据字段的完整 `PointSample` JSON 对象（载荷体积膨胀 **5–8×**，序列化 CPU 暴增）。是否允许在配置中默认提供紧凑纯值模式，仅在明确启用溯源/投运核验时输出全量元数据？
