# 维度 10 深度架构审计报告：准入、配额、计费、生命周期是否存在过度设计

> **审计对象**：`ng-gateway` 仓库根目录  
> **审计定位**：零妥协第一性原理架构审计（不考虑最小变更、向后兼容或历史包袱，直面工业物联网边缘网关的本质需求）  
> **审计方法**：全仓只读静态剖析 + 量化统计 + 源码级逐行取证 + 业界标杆（Vector、Envoy、Linkerd2-proxy、EMQX、NeuronEX、SQLite 嵌入式实践、Linux cgroups v2 / jemalloc / Tokio 结构化并发）对标  

---

## 1. 执行摘要

### 一句话诊断

**`ng-gateway` 在“资源保护”方向上陷入了典型的“微内核式应用层精确字节记账幻觉（Profile A 综合征）”**：项目耗费了 **42,590 行专职一阶后端 Rust 源码 + 10,633 行专职 Rust 测试 + 15,202 行前端 Vue/TS 控制台 + 131 个 SQLite 触发器 + 29 个本地 Fork 第三方库（其中 10 个核心底层库反向强依赖 `ng-gateway-runtime`）**，去追求“连 `Arc` 控制块、Tokio Future 帧、JSON 词元、`PathBuf`、错误结构体都要逐字节预扣、物理 `free` 后再退额、且永不 OOM abort”的理论乌托邦；**然而具有极大讽刺意味的是，真正决定工业边缘网关生死的生产级防线却存在大面积裸奔**——`systemd` 单元未设 `MemoryHigh`/`MemoryMax`，Helm 内存限制被注释，SQLite 未设 `PRAGMA max_page_count`/`PRAGMA cache_size`，`jemalloc` 未调优 `dirty_decay_ms`/`background_thread` 且未接入真实堆指标，甚至配额告警守护进程每 **1 秒** 读盘校验 `gateway.toml` 并向 `journal_mode=DELETE, synchronous=EXTRA` 的 SQLite 提交全 `fsync` 事务（每年 **3,150 万次** 刷盘），对工业现场 eMMC/SD 闪存构成实质性寿命杀伤。

与此同时，审计也明确识别出一批**绝不能“把孩子和洗澡水一起倒掉”的工业级真精华**：独立 OS 线程死线守护（`ProcessDeadline`）、启动中断逆序排空与 `sd_notify` 真活性探针、物理控制持久化不可重放授权位（`ControlSendPhase`）与 `Indeterminate` 栅栏、动态库进程级常驻防 `dlclose` UAF（`ResidentImage`）、独立子进程 + `prlimit` + `WorkerAllocator` 的 XSD 校验隔离、以及基于 `desired/applied` 事务的配置发布闭环。

### 核心量化指标速览

| 审计维度 | 现网量化实测 | 工业级合理目标 | 冗余/过度倍比 |
| :--- | :--- | :--- | :--- |
| **专职一阶后端 Rust 源码**（准入/计费/配额/告警/生命周期） | **42,590 LOC**（132 文件，占一阶业务源码 508k LOC 的 **8.4%**） | ~6,000–8,000 LOC（仅保留边界限流、背压与精简生命周期） | **~5.5–7x** |
| **专职前端资源配额与告警控制台**（`ng-gateway-ui`） | **15,202 LOC**（23 文件，单 `quota-overview.vue` 2,138 LOC） | ~800–1,200 LOC（只读运行水位页 + 少量基础限制表单） | **~13–19x** |
| **本地维护第三方 Fork 数量与耦合度** | **29 个 crate**（~149 万 LOC；**10 个直接依赖 `ng-gateway-runtime`**） | **0 个**因计费/准入产生的 Fork（协议补丁独立评估收敛） | **彻底消除 10+ 核心基础库 Fork** |
| **可配置配额域 / QuotaKey / HTTP 端点** | **32 个 Scope、112 个 `QuotaKey`、160+ 条 HTTP 路由** | **1 个系统限制端点、≤ 10 个核心运维维度** | **11–16x** |
| **`gateway.toml` 配额/限额旋钮占比** | 195 个总配置键中 **154 个（79.0%）**为配额/限额/超时旋钮 | ≤ 15 个直觉化运维上限 | **~10x** |
| **手写 JSON 字节计费 `Decode` 层** | **2,807 LOC、120 个手写 `Decode`/宏实现**（替代标准 `serde_json`） | **0 LOC**（标准 `serde_json` + HTTP Body 字节硬上限） | **100% 可删除** |
| **SQLite 表与触发器** | **58 张表、131 个触发器**（其中 **~35+ 触发器**纯做逻辑字节账本） | 精简至核心业务/控制/配置表；磁盘上限交给 `PRAGMA max_page_count` | **彻底拆除字节账本触发器** |
| **真实 OS / 存储硬护栏** | systemd 无 `MemoryMax`、SQLite 无 `max_page_count`/`cache_size`、jemalloc 未调优 | 完整 5 层防护（入口硬限 + 背压 + SQLite PRAGMA + cgroups/jemalloc + 简洁生命周期） | **从“纸面精确”转向“物理闭环”** |

---

## 2. 现网体系全景与代码 / Fork 代价量化

### 2.1 历史成因考古：从“Profile A 乌托邦”到“Profile B 半成品废墟”

审阅 [resource-contract.json](../../../docs/archive/governance/contracts/resource-contract.json#L1-L97) 与 [ng-gateway-fork-convergence-design.md](../../../docs/archive/design-inputs/ng-gateway-fork-convergence-design.md#L1-L165) 可还原这套庞大帝国的真实演进史：

1. **第一阶段（Profile A 极端扩张）**：设计者试图在 Rust 用户态实现微内核级别的“全过程确定性内存会计”——要求所有分配（包括 `Arc` 控制块、Tokio task cell、`Bytes` 控制头、SQLite 行槽、HTTP/1 写缓冲、HTTP/2 HPACK 表、`serde_json` 词元、OPC UA `Variant` Box）都在分配前向统一的 `ByteBudget` 树预扣字节，在物理 `free` 之后再由最后持有者精准退额，并且承诺所有物理 `malloc == NULL` 都能返回带类型的 `OutOfMemory` 而进程永不 abort。
2. **第二阶段（2026-10 宣布退回 Profile B）**：团队在 [resource-contract.json](../../../docs/archive/governance/contracts/resource-contract.json#L43-L61) 中正式承认 Profile A 不可持续，宣布“退休 A-only 私有 metadata 逐分配精确计费与永不 abort 承诺”。
3. **第三阶段（现网真实状态：不仅未拆，反而叠加了庞大的 UC-35 配额控制台）**：虽然文档口头上宣布退回 Profile B，但**全套 Profile A 设施（`ByteBudget`/`Shared<T>`/`Buffer<T>`/`AdmittedFuture`/`BlockingWork`、手写 120 个 JSON `Decode`、10 个反向依赖 `ng-gateway-runtime` 的第三方 Fork）原封不动留在代码库中**；更糟的是，随后又依据 [ng-gateway-resource-quota-console-design.md](../../../docs/archive/design-inputs/ng-gateway-resource-quota-console-design.md#L1-L306) 完整落地了 32 个资源域、160+ HTTP 接口、SQLite 配额变更两阶段日志、1 秒级刷盘资源告警引擎和 15,202 行前端配额控制台——等于在“已经宣布退休的微字节记账地基”之上又盖起了一座 3.3 万行的运维控制台大楼。

### 2.2 一阶代码分布量化表（按子域统计）

| 专职子域 | 核心目录 / 文件 | 文件数 | 代码行数（LOC） | 核心职责与过载特征 |
| :--- | :--- | ---: | ---: | :--- |
| **1. 运行时分配与字节租赁内核** | `ng-gateway-runtime/src`、`ng-gateway-sdk/src/{admission,allocation,ffi/{budget,lease}.rs}`、`ng-gateway-native/src/budget`、`ng-gateway-compression/src` | 31 | **8,971** | `ByteBudget`、`ByteLease`、`DataLease`、`Shared<T>`、`Buffer<T>`、`AdmittedFuture`、`BlockingWork`、`TaskSet`、`Output::Buffer`、FFI 5 回调 `NgHostBudget` |
| **2. Web 入口准入与手写 JSON 计费解码** | `ng-gateway-web/src/ingress/`、`static_ui/{quota,response_quota}.rs`、`tls/quota.rs`、`import/transport_quota.rs` | 10 | **6,369** | `owner.rs`（2,032 LOC）、手写 `Decode` 层（2,807 LOC，120 个 DTO）、静态 UI 准备/响应配额（16 个配额字段） |
| **3. 资源配额控制台与资源告警系统（UC-35 后端）** | `ng-gateway-domain/src/domain/resource_quota/`（32 文件 7,551 LOC）、`resource_alarm.rs`、`settings/resource_quotas/`、`metrics/resource_quotas.rs`（1,003 LOC）、`persistence/resource_quota.rs`（922 LOC）、`resource_alarm/`（1,688 LOC）、`web/.../resource_quotas/`（2,897 LOC）、`quota_recovery.rs`、`alarm_monitor.rs` | 50 | **17,814** | 32 个 `QuotaKey` 枚举（112 键）、160+ HTTP 路由、TOML 2PC 日志、1s 周期读盘 + SQLite 刷盘告警循环 |
| **4. 领域级配额与 SQLite 逻辑字节账本** | `core/src/{auth,capability,control,engineering,northward/bus,southward}/...`、`repository/src/commissioning/storage/`、`repository/src/writer/`、`domain/src/json_{bound,copy}.rs` | 18 | **4,290** | `commissioning_storage` 9 列账本 + `min(max/8, 1 MiB)` 公式、`SqliteWriter` 4 级队列 7 限额、`ControlAdmissionOwner`、`EventCapacity`、`RetainedStateQuotaOwner` |
| **5. 生命周期、进程监督与退役清理** | `ng-gateway-app/src`、`core/src/{lifecycle,southward/lifecycle}.rs`、`native/src/plugin_identity/`、`commissioning/retirement/`、`network/.../journal.rs` | 23 | **5,146** | 包含真精华（`ProcessDeadline`、`ShutdownProgress`、`ResidentImage`）与过载（`ap_manager/journal.rs` 256B 二进制日志、预分配错误结构） |
| **专职 Rust 集成/单元测试** | 全仓 `*quota*/*alarm*/*allocation*/*admission*/*retire*/*process*/*shutdown*` 测试文件 | 42 | **10,633** | 含大量测试“精确字节退额顺序”“`ByteBudget::control_bytes()` 精确到字节”的脆弱测试 |
| **前端资源配额与告警控制台** | `ng-gateway-ui/apps/web-antd/src/views/maintenance/resource-quotas/` + `api/core/resource-*.ts` + 单测 | 23 | **15,202** | `quota-overview.vue`（2,138 LOC）、`index.vue`（1,370 LOC）、`index.test.ts`（2,858 LOC）、`resource-quota.ts`（1,075 LOC） |
| **配置定义膨胀** | `ng-gateway-domain/src/settings.rs`（4,350 LOC）+ `common/src/settings/control.rs`（1,372 LOC） | 2 | **5,722** | `gateway.toml` 195 键中 154 键为配额/限额旋钮 |
| **合计（不含业务散落侵入点与第三方 Fork）** | — | **199** | **74,147** | 另有 **2,150 个 Rust 文件（170 万 LOC）**命中准入/计费/配额/生命周期符号 |

### 2.3 第三方库传染与 Fork 代价全景表

从根 [Cargo.toml](../../../Cargo.toml#L96-L152) 的 `[patch.crates-io]` 与 `third-party/` 目录统计，全仓共维护 **29 个本地 Fork Crate**。其中与本维度（准入/计费/分配/生命周期）直接强相关的核心基础库传染清单如下：

| 第三方 Fork Crate | Fork 总规模（LOC） | 是否反向依赖 `ng-gateway-*` | 魔改原因与具体注入点 | 必要性裁决 |
| :--- | ---: | :--- | :--- | :--- |
| `third-party/actix-http` | 29,038 | **是**（`ng-gateway-runtime`、`ng-gateway-compression`） | 注入 `ResponseHead::output_owner`、`h1/output.rs` [OutputBuffer](../../../third-party/actix-http/src/h1/output.rs#L11-L64) 用 `ByteLease` 给 HTTP/1 写缓冲记账、编码器/流改写 | **彻底过载，可 100% 回归官方** |
| `third-party/h2` | 38,906 | **是**（`ng-gateway-runtime`） | 用 [ReceiveBuffer](../../../third-party/h2/src/codec/receive.rs#L10-L120) 包裹 `Mutable` 替换 `BytesMut`，将 `ByteBudget` 穿透至 HPACK 表与帧流缓冲 | **彻底过载，可 100% 回归官方**（官方 `h2` 已有 `max_frame_size`/`max_header_list_size`/`initial_window_size`/`max_concurrent_streams`） |
| `third-party/http_02` | 15,291 | 否 | 仅为了给 `ByteStr` 增加 `TryFrom<Bytes>`（[byte_str.rs](../../../third-party/http_02/src/byte_str.rs#L87-L95)）以保留 `ByteLease` 承载的 `Bytes` backing | **荒谬级微改动导致整库 Fork，100% 回归官方** |
| `third-party/triomphe` | 4,244 | 否 | 增加 `Arc::try_new` 与 unsized `Arc::into_unique`（[arc.rs](../../../third-party/triomphe/src/arc.rs#L97-L200)），只为让 `Shared<T>` 在 `ArcInner` 释放前抽出 `ByteLease` 退回 32 字节控制块账 | **彻底过载，100% 回归标准 `std::sync::Arc`** |
| `third-party/tokio` | 142,361 | 否 | 仅增加 [PreparedBlockingTask](../../../third-party/tokio/src/runtime/blocking/pool.rs#L126-L203) 以便阻塞池关闭时把闭包所有权退回给调用方释放 `ByteLease` | **严重得不偿失！用独立有界 `Semaphore` + 标准 `tokio::task::spawn_blocking` 即可替代，100% 回归官方 Tokio** |
| `third-party/sqlx-sqlite` | 11,864 | **是**（`ng-gateway-runtime`） | 给 [SqliteRow](../../../third-party/sqlx-sqlite/src/row.rs#L18-L152) 注入 `_data_lease: Option<ByteLease>`、在 [transport.rs](../../../third-party/sqlx-sqlite/src/connection/transport.rs#L85-L150) 用 `futures-intrusive` + `atomic_wait` 重造 `AdmittedChannel` 替换 `flume`、在 `worker.rs` 注入 `AdmittedFuture`/`NativeJoinScope` | **彻底过载！查询上限靠 SQL `LIMIT` + `PRAGMA max_page_count` + 连接池容量控制，100% 回归官方** |
| `third-party/futures-intrusive` | 13,037 | 否 | 仅为配合 `sqlx-sqlite` 魔改的 `AdmittedChannel`（`FixedHeapBuf`）而 Fork | **随 `sqlx-sqlite` 退出而 100% 移除** |
| `third-party/sea-orm` | 71,240 | 否 | 配合本地 `sqlx-sqlite` patch 链与事务回调行为维护整库副本 | **随 `sqlx-sqlite` 退出而 100% 回归官方** |
| `third-party/actix-server` | 4,480 | 否 | 传播 worker 线程初始化错误，避免静默 panic | **极窄改动，可向上游提 PR 或用健康检查兜底退出 Fork** |
| `third-party/flate2` | 9,173 | 否 | 增加取消时 `abort()` 不写 zlib FINISH 尾（[zio.rs](../../../third-party/flate2/src/zio.rs#L227)） | **无须 Fork：直接用低层 `flate2::Compress`（官方公开 API）drop 即可不写 FINISH** |
| `third-party/async-opcua-{client,server,core,types,nodes,crypto,codegen}` | **227,540**（不含 710k 生成代码） | **是**（7 包全部直接依赖 `ng-gateway-runtime`） | 将 `DecodeScope` / `ByteBudget` / `AdmittedClone` 渗透进每个 OPC UA `Variant`/`DataValue`/`NodeId` 的构造与克隆（[admitted.rs](../../../third-party/async-opcua-types/src/variant/admitted.rs#L1-L150)） | **协议修复（如 SecurityMode=None 空 nonce、NodePort URL 改写）可留最小补丁，但 7 包中的全套 `ng-gateway-runtime` 字节计费入侵必须彻底剥离！** |

> **关键洞察**：为了服务“用户态精确字节记账 + 永不 abort”这一条执念，项目直接把 **Tokio、Actix-HTTP、h2、http、sqlx-sqlite、sea-orm、triomphe、futures-intrusive、async-opcua 栈** 全部锁死在了本地魔改版本上，形成极其恐怖的**上游安全补丁断链与升级雪崩债务**。

---

## 3. 四大子域深度剖析

---

### 子域一：计费与内存/字节租赁（Accounting / ByteLease / Budget）

#### 1.1 现网实现与源码取证

现网构造了一套横跨主机进程、动态库 ABI、HTTP/JSON 解析、数据库读写和工程草稿的“全宇宙字节账本”：

1. **核心记账内核（`ng-gateway-runtime`）**：
   - [admission/mod.rs](../../../ng-gateway-runtime/src/admission/mod.rs#L102-L133)：`ByteBudget::control_bytes()` 计算 `triomphe::ArcInner<ByteBudgetState>` 的 `Layout` 大小（约 24–32 字节），把**预算对象自身的控制块字节数**也计入初始 `used`。支持树形 `category()` / `total_category()` / `reserved_category()` 和 `ByteLease` 的 `grow()` / `merge()` / `split()` / `shrink_to()`，外加自旋锁包装的 `DataLease`。
   - [allocation/mod.rs](../../../ng-gateway-runtime/src/allocation/mod.rs#L118-L212)：`Shared<T>` 通过 `OwningRef<'static, triomphe::Arc<dyn AllocationOwner>, T>` 替代标准 `Arc<T>`，并在 `Finalizer::drop` 中调用魔改 `triomphe::Arc::into_unique` 抽出 `ByteLease`，保证**先 `drop(unique)` 释放控制块内存，再 `drop(receipt)` 退还那几十字节配额**。同时封装了 `Buffer<T>`（要求 `try_reserve_exact` 且 `values.capacity() == len`，扩容时强制同时承担 `old + new` 双份账）及 `BufferIntoIter<T>`。
   - [admission/future.rs](../../../ng-gateway-runtime/src/admission/future.rs#L16-L42)：`AdmittedFuture` 计算 `Layout::new::<F>().size()`，用 `FallibleBox::try_new(MaybeUninit::uninit())` 分配每个异步 Future 帧，先扣字节再执行 `make()` 闭包。
   - [admission/blocking.rs](../../../ng-gateway-runtime/src/admission/blocking.rs#L84-L135)：`BlockingWork::new` 为避开 `Box::new` 的潜在 OOM abort，用 `Vec::try_reserve_exact(1)` + `into_boxed_slice().try_into()` 分配单元素数组 `[ConcreteJob<F, T>; 1]`，再为返回值预分配 1 槽 `Buffer<Option<StdResult<T>>>`，搭配两条 `oneshot` 通道与 `WorkOwner`。
   - [admission/output.rs](../../../ng-gateway-runtime/src/admission/output.rs#L16-L157)：通过 `tokio::task_local! { static RENDER_OUTPUT: Output; }` 穿透 Actix 中间件，并用 `Output::Buffer` 重新实现 `Vec<u8>` 的 `Write` 扩容逻辑。
   - [execution.rs](../../../ng-gateway-runtime/src/execution.rs#L16-L70)：`ProcessMemory` 建立 `managed`（默认 512 MiB）→ `runtime`（64 MiB）+ `models`（512 MiB）+ 各子系统 `category` / `reserved_category` 树。

2. **跨动态库 FFI 字节计费回调**：
   - [ng-gateway-sdk/src/ffi/budget.rs](../../../ng-gateway-sdk/src/ffi/budget.rs#L35-L216) 与 [ng-gateway-native/src/budget/mod.rs](../../../ng-gateway-native/src/budget/mod.rs#L40-L243)：定义 5 个 `extern "C"` 函数指针（`retain_context`, `release_context`, `reserve`, `relinquish`, `usage`）与自旋锁账户 `Mutex<Balance, Spinlock>`，让 `cdylib` 驱动和北向插件的每次内存分配都要跨越 C ABI 回调宿主记账、释放时再跨 C ABI 退账。

3. **手写 120 个 HTTP 管理 DTO 的 JSON 字节计费反序列化器**：
   - [ng-gateway-web/src/ingress/decode/mod.rs](../../../ng-gateway-web/src/ingress/decode/mod.rs#L130-L435) 与 [types.rs](../../../ng-gateway-web/src/ingress/decode/types.rs#L1-L80)：总计 **2,807 LOC**，废弃了 `serde::Deserialize` 派生宏，手写 `decode_json_object!` 宏与 120 个 DTO 的 `Decode` + `copy_value` 实现，只为拦截每一个 `String`（`try_reserve_exact`）和 `Vec` 扩容（先扣 `next` 再 `release(old)`）。可笑的是，[from_slice](../../../ng-gateway-web/src/ingress/decode/mod.rs#L422-L426) 入口仍不得不拍脑袋乘以一个魔数：`input.len() * 10 + 4096` 作为解析工作区预扣！

4. **SQLite 内置 9 列字节账本与 26 个计费触发器**：
   - [commissioning.sql](../../../ng-gateway-repository/src/persistence/installation/commissioning.sql#L364-L547) 创建 `commissioning_storage` 单例表（`drafts`, `sources`, `worksheets`, `selections`, `previews`, `edits`, `history`, `published`, `used`），挂载 **26 个 SQLite 触发器**，在每次 `INSERT`/`UPDATE`/`DELETE` 时用硬编码魔数（`+256`, `+192`, `+160`, `+128`, `+96`）累加各列 `length(CAST(... AS BLOB))`。
   - [commissioning/storage/mod.rs](../../../ng-gateway-repository/src/commissioning/storage/mod.rs#L211-L265) 叠加了一套精巧却极其晦涩的受保护份额公式：`unused = min(maximum / 8, 1 MiB).saturating_sub(assigned)`，同时区分 `Onboarding` 与 `Editing` 两条线并计算 `PublicationSpace`（`permanent_growth`, `permanent_after`, `projected`, `ceiling`, `onboarding_reserve`, `editing_reserve`），配以 [accounting.rs](../../../ng-gateway-repository/src/commissioning/storage/accounting.rs#L1-L355) 355 行专职账本对账单测。

#### 1.2 第一性原理灵魂拷问（问题 A & B）

**拷问 A：精确到每对象每字节的“应用层微内存计费”在 Rust 网关中真的有效吗？**

**结论：在物理学和系统工程上，这是一个无法闭合的伪命题。** 现网计算的 `ByteBudget::used_bytes()` 与进程真实物理内存（RSS / cgroup `memory.current`）之间存在结构性的、数量级级别的失真鸿沟：

1. **分配器开销与碎片完全不可见**：Linux 生产环境启用了 `tikv-jemallocator`（[main.rs](../../../ng-gateway-bin/src/main.rs#L29-L63)），但未配置 `dirty_decay_ms`/`muzzy_decay_ms`。jemalloc 按 size-class 对齐（如申请 2049B 实际占 2560B 或 4096B）、为每个线程维护 `tcache`、并将释放的脏页默认保留 10 秒。`ByteBudget` 显示已归零时，进程真实 RSS 可能仍高悬数百 MB。
2. **SQLite 内存大户完全脱离 `ByteBudget`**：[sqlite.rs](../../../ng-gateway-storage/src/sql/sqlite.rs#L112-L163) 魔改 `sqlx-sqlite` 去计算每行 `size_of::<SqliteValue>() + 2` 字节，却**没有设置 `PRAGMA cache_size`**（默认每连接 2,000 页 ≈ 8 MiB，5 条物理连接即 40 MiB SQLite C 堆页缓存，外加预编译语句缓存、排序临时 B-Tree），全都不在 `ByteBudget` 视野内！
3. **第三方 C/TLS/协议库内部缓冲占大头**：`aws-lc-rs` TLS 会话缓存与握手缓冲、`rumqttc` TCP 读写缓冲、`rdkafka`/Pulsar/OPC UA 内部队列、内核 socket 缓冲、以及 Linux mmap 进来的数十个 `.so` 驱动动态库（`ResidentImage` 统计的是**磁盘文件大小**而非运行时堆！）都与 `ByteBudget` 无关。
4. **重复计账与口径割裂**：例如南向最新值同时受 `ProcessMemory.managed`（物理 CoW 页）、`ChannelRetainedBudget`（逻辑 `max_channel_bytes` / `max_state_bytes`）和 `staging`（`ingress_max_pending_bytes`）三重计账（[capacity.rs](../../../ng-gateway-core/src/southward/ingress/capacity.rs#L156-L162)）；连设计文档自己都不得不承认“不能将这些数字简单相加成进程内存硬上限”（[resource-quota-console-design.md](../../../docs/archive/design-inputs/ng-gateway-resource-quota-console-design.md#L20)）。

既然 `ByteBudget` **既不能代表真实 RSS、也无法防止第三方/C 堆/页缓存触发 Linux OOM Killer**，那么花几万行代码 + 魔改 10 个底层基础库去抠 `Arc` 的 32 字节控制块和 `SqliteValue` 的 2 字节 NUL 终止符，就是彻头彻尾的**南辕北辙**！

**拷问 B：复杂微字节计费带来了哪些致命的隐藏脆弱性与工程毒害？**

1. **假阳性拒绝服务（False-Positive DoS）**：
   - 正常业务在系统内存极度充裕（如物理机剩 3 GiB RAM）时，仍可能被逻辑配额粗暴拒杀：例如 [from_slice](../../../ng-gateway-web/src/ingress/decode/mod.rs#L422-L426) 对一个 1 MiB JSON 入口直接预扣 **10 MiB + 4 KiB**；[QuotaAlarmMonitor](../../../ng-gateway-core/src/northward/alarm_monitor.rs#L131-L135) 读一个 8 KiB 的 `gateway.toml` 竟然要硬预扣 **16 MiB**（`SOURCE_OBSERVATION_RESERVATION_BYTES = 4 * 4 MiB`，[resource_quotas/mod.rs](../../../ng-gateway-common/src/settings/resource_quotas/mod.rs#L27-L29)）；`Buffer::try_grow_capacity` 强制同时占用 `old + new`，在配额边界极易因碎片与高估触发 429/OOM。
   - [commissioning/storage/mod.rs](../../../ng-gateway-repository/src/commissioning/storage/mod.rs#L211-L234) 中双向扣减 `onboarding_reserve` 与 `editing_reserve`，导致即使总空间还有余量，发布操作也可能因为对方保留槽位被锁死而报错。
2. **极高的异步取消与所有权转移心智税**：
   - 为了保证“先销毁真实数据，后归还 `ByteLease`”，开发者被迫在全仓维护数百个依赖 Rust 结构体字段声明顺序的 `BackingOwner<T, R>`、`RetainedControlInvocation<F>`、`PreparedShared<T>`、`WorkOwner<R>`、`AdmittedFuture`，甚至为了防 `Box::new` abort 把结构体包装成单元素 `[ConcreteJob<F, T>; 1]` 数组。任何普通 Rust 工程师接手时，只要不小心重排一个字段或调了一次 `.clone()`，就会打破“原域归属不变量”。
3. **开发效率毁灭性税负（不可持续的维护成本）**：
   - 在管理面增加一个普通的 REST API 请求 DTO 字段，不仅要改 `ng-gateway-contracts`，还必须在 [decode/types.rs](../../../ng-gateway-web/src/ingress/decode/types.rs#L1-L80) 手写一套对应的 `decode_json_object!` 与 `copy_value` 宏定义；在调试表增加一列，必须同步改 `commissioning.sql` 里 3 个触发器的硬编码字节公式和 `accounting.rs` 对账 SQL。这直接拖垮了所有功能迭代速度。
4. **热路径性能劣化**：
   - 高频数据面与 FFI 边界频繁执行跨 crate `AtomicUsize::try_update` CAS（`ByteBudgetState::charge`）、`Spinlock` 加锁（`DataLease`、`HostBudgetProvider`）、以及 `try_reserve_exact` 禁止几何倍增导致的频繁重分配。

#### 1.3 业界标杆对照

| 标杆系统 | 内存与资源保护核心做法 | 是否做逐对象/逐字段微字节 `ByteLease`？ |
| :--- | :--- | :--- |
| **Vector (Rust)** | 组件间使用固定容量有界 Buffer（按条数或粗粒度事件字节数），支持 `block` / `drop_newest`；入口限制单条最大字节；不修改 Tokio/Arc/Serde | **否** |
| **Linkerd2-proxy (Rust)** | 依托 Tower `poll_ready` 背压 + HTTP/2 窗口流控 + 并发连接/流上限 + Streaming Body 不整包缓冲 | **否** |
| **Envoy (C++)** | **Overload Manager** 定期读取 `cgroup` (`memory.current`/`memory.max`) 或 `fixed_heap` 水位，按梯度触发 `shrink_heap` → 停 Keep-Alive → 拒新请求 → 驱逐连接 | **否** |
| **EMQX / NeuronEX** | Listener 级 `max_conn_rate`/`bytes_rate` + 进程邮箱 `max_mailbox_size` + 桥接队列 `ReplayQ` 配合节点级 `memory_overload_protection`（高内存丢旧保新） | **否** |

#### 1.4 精简重构目标设计

- **彻底废除**：`ByteBudget` 树、`ByteLease`、`DataLease`、`Shared<T>`、`Buffer<T>`、`AdmittedFuture`、`BlockingWork`、`Output::Buffer`、FFI `NgHostBudget` 5 回调、Web 2,807 行手写 `Decode` 层、SQLite `commissioning_storage` 26 个字节触发器。
- **替换为三项极简正交原语**：
  1. **入口硬截断**：HTTP 用 Actix 原生 `PayloadConfig::new(max_bytes)` + `JsonConfig::limit(max_bytes)` + 标准 `serde_json`；协议驱动在解码帧头处直接校验 `frame_len <= max_frame_bytes`。
  2. **队列粗粒度容量**：数据面通道固定条数（或仅在批量发送队列按 `payload.len()` 做一个无锁 `AtomicUsize` 粗略字节上限，无需 `ByteLease` 传递链）。
  3. **真实内存闭环**：`jemalloc` 调优 + `tikv-jemalloc-ctl` / Linux cgroup v2 `memory.current` 实时水位监测 + 软硬熔断（详见第 5 节）。

---

### 子域二：准入控制与第三方库传染（Admission & Fork Contagion）

#### 2.1 现网实现与源码取证

1. **HTTP 准入过度膨胀**：[ng-gateway-web/src/ingress/owner.rs](../../../ng-gateway-web/src/ingress/owner.rs#L1-L500) 高达 **2,032 LOC**，为了把“请求准入、配额管理独立保留域（`new_quota_management` 预留 `16 MiB + 4 MiB`）、阻塞任务排空、输出权威校验”全塞进同一个 `ByteBudget` 体系，甚至发明了：
   - `capture_arrival` + `bind_output` 两层中间件配合 `task_local! RENDER_OUTPUT`（[ingress/mod.rs](../../../ng-gateway-web/src/ingress/mod.rs#L161-L216)）；
   - 直接魔改 `third-party/actix-http` 给 `ResponseHead` 加 `output_owner` 字段并改写 HTTP/1 写出缓冲 [OutputBuffer](../../../third-party/actix-http/src/h1/output.rs#L11-L90)；
   - 魔改 `third-party/h2` 用 [ReceiveBuffer](../../../third-party/h2/src/codec/receive.rs#L10-L120) 劫持帧接收和 HPACK 分配；
   - 魔改 `third-party/http_02` 只为了给 `ByteStr` 加一个 6 行 `TryFrom<Bytes>`。
2. **阻塞任务准入魔改 Tokio**：只因标准 `tokio::task::spawn_blocking` 在运行时关闭时会把闭包所有权吞掉在池内部 drop，而项目坚持“若未入队，必须在池锁外由调用方按精确顺序 drop 闭包以归还 `ByteLease`”，于是 Fork 整个 14 万行 Tokio 源码注入 [PreparedBlockingTask](../../../third-party/tokio/src/runtime/blocking/pool.rs#L126-L203)。
3. **SQLite 准入多层叠床架屋**：
   - 在驱动层魔改 `third-party/sqlx-sqlite`：用 `futures-intrusive` + `atomic_wait` 重造 [AdmittedChannel](../../../third-party/sqlx-sqlite/src/connection/transport.rs#L85-L150) 替代 `flume`，在 [SqliteRow](../../../third-party/sqlx-sqlite/src/row.rs#L18-L152) 上挂 `_data_lease: Option<ByteLease>`；
   - 在仓储层又造了一套 [SqliteWriter](../../../ng-gateway-repository/src/writer/mod.rs#L1-L250) + [queue.rs](../../../ng-gateway-repository/src/writer/queue.rs#L1-L160)：4 个优先级队列（`Completion`, `Control`, `Application`, `Maintenance`）、7 个限额参数（`max_commands`, `max_bytes`, `max_work`, `completion_commands`, `completion_bytes`, `completion_work`, `recovery_batch`），每次写命令提交前既算 `bytes` 又估 `work` 还要扣 `size_of::<Result<C::Output, C::Error>>()` 并包进 `AdmittedFuture`。
4. **生产级真实防线的讽刺性缺失**：
   - [deploy/linux/systemd/ng-gateway.service](../../../deploy/linux/systemd/ng-gateway.service#L1-L48)：有 `Type=notify`、`WatchdogSec=30s`、`ProtectSystem=strict` 等优秀加固，但**完全缺失 `MemoryAccounting=true`、`MemoryHigh=`、`MemoryMax=`、`MemorySwapMax=0`、`TasksMax=`、`LimitNOFILE=`**！
   - [deploy/helm/ng-gateway/values.yaml](../../../deploy/helm/ng-gateway/values.yaml#L78-L81)：内存 limits/requests 全部处于注释状态。
   - [ng-gateway-storage/src/sql/sqlite.rs](../../../ng-gateway-storage/src/sql/sqlite.rs#L112-L163)：只校验 `journal_mode=DELETE`、`synchronous=EXTRA`、`foreign_keys=1`，**完全没有设置 `PRAGMA max_page_count`、`PRAGMA cache_size`、`PRAGMA temp_store`、`PRAGMA mmap_size=0`**！

#### 2.2 第一性原理剖析：真实问题 vs 过度设计

| 准入场景 | 真实存在的工业问题 | 现网的过度设计 | 正确且简洁的解法 |
| :--- | :--- | :--- | :--- |
| **HTTP 并发与大包** | 防止恶意/异常客户端打满连接、发超大 JSON/上传文件、慢速读 Slowloris | 2,032 行 `Owner` + 魔改 `actix-http`/`h2`/`http_02` + 2,807 行手写 JSON `Decode` | Actix 原生 `max_connections` + `client_request_timeout` + `PayloadConfig` + 全局 `Semaphore`（~50 行中间件） |
| **阻塞/CPU 密集任务** | 防止 bcrypt/TLS 解析/Excel 导入/XSD 校验耗尽 Tokio 工作线程 | Fork `tokio` 加 `PreparedBlockingTask` + `BlockingWork` 双 `oneshot` + `TaskSet` | 独立 `Semaphore`（限并发度）+ 标准 `tokio::task::spawn_blocking` 或专用 `rayon`/固定线程池；超时由上层控制 |
| **SQLite 读写保护** | SQLite 单写者特性易出现 `SQLITE_BUSY`；超大查询可能拉爆内存；控制完成记录不能被普通日志/维护任务饿死 | Fork `sqlx-sqlite` + `futures-intrusive` + `sea-orm` + `SqliteWriter` 7 参数工作量估算 + `SqliteRow` 逐行字节租约 | 官方 `sqlx-sqlite` + `sea-orm`；写连接池 `max_connections(1)` + 两条有界通道（高优：控制/配置，低优：维护）+ 所有列表查询强制 `LIMIT` + `PRAGMA max_page_count` & `PRAGMA cache_size` |
| **南向数据面 & 北向总线** | 采集点位暴增或北向 Broker 断网导致队列 OOM | `RetainedStateQuotaOwner` + `ChannelRetainedBudget` + `EventCapacity` + `ByteBudget` 三重重叠账本 + 运行时热换队列状态机 | 南向最新态按已配置点位固定槽位分配（点位数即天然内存上限！）；北向每 App 一条固定容量有界 `mpsc` + 清晰 `DropOldest`/`LatestOverwrite` 策略 + 断网慢端告警 |
| **物理控制准入** | 控制并发不可失控；禁止重放与并发操作同一继电器/开关 | 在合理的 `max_pending` 外叠加 `preflight_bytes`/`pending_bytes`/`max_request_bytes` 字节配额热更与 CAS 版本号 | **保留** `max_pending` 并发槽位 + 数据库持久化不可重放授权位与冲突锁；删除控制字节热更账本 |

#### 2.3 精简重构目标设计

- **一次性退出 8 个纯粹由准入/记账引发的基础库 Fork**：`tokio`、`triomphe`、`http_02`、`actix-http`、`h2`、`sqlx-sqlite`、`futures-intrusive`、`sea-orm`（以及用官方低层 API 退出 `flate2`），并剥离 7 个 `async-opcua-*` 包中对 `ng-gateway-runtime` 的全部依赖。
- **补齐真正缺失的硬件/OS/存储硬护栏**：
  - `ng-gateway.service` 默认配置 `MemoryAccounting=true`、`MemoryHigh=`、`MemoryMax=`、`MemorySwapMax=0`、`TasksMax=`、`LimitNOFILE=65535`。
  - `sqlite.rs` 启动强制配置 `PRAGMA cache_size = -4000`（4 MiB 上限）、`PRAGMA max_page_count = <config_max_db_mb * 256>`、`PRAGMA temp_store = MEMORY`（配合小内存上限）或受控目录、`PRAGMA mmap_size = 0`（防止虚拟内存与隐式 page cache 失控）。

---

### 子域三：配额控制台与资源告警（Quota Console & Resource Alarm）

#### 3.1 现网实现与源码取证

1. **令人窒息的配额配置矩阵**：
   - [gateway.toml](../../../gateway.toml#L1-L362)：共 195 个配置项，其中 **154 个（79.0%）**是细粒度配额、限额、字节上限、深度上限、节点上限、重试与超时参数（如 `max_comparison_items`, `max_comparison_work`, `max_source_work`, `max_ws_tickets_per_session`, `max_ws_snapshot_entries`, `completion_work`, `max_footprints`, `max_binding_bytes`...）。
   - [ng-gateway-domain/src/domain/resource_quota/mod.rs](../../../ng-gateway-domain/src/domain/resource_quota/mod.rs#L1-L250) 及同目录 **32 个模块文件（7,551 LOC）**定义了 **32 个 `QuotaKey` 枚举、总计 112 个前端可调配额字段**。
   - [ng-gateway-web/src/api/boot/system/resource_quotas/mod.rs](../../../ng-gateway-web/src/api/boot/system/resource_quotas/mod.rs#L169-L238)：为这 32 个 `POLICY_SCOPES` 每个注册 5 条路由（`/catalog`, `/previews`, `/changes`, `/changes/{id}`, `/changes/by-request/{id}`），合计 **160+ 条 HTTP 路由**！连静态前端 UI 文件服务都被拆成了 `WebUiPreparationQuotaKey`（10 个字段，如 `max_path_bytes`, `max_depth`, `max_manifest_bytes`, `max_work_bytes`, `native_worker_bytes`）和 `WebUiResponseQuotaKey`（6 个字段，如 `max_conditional_header_bytes`, `max_range_header_bytes`, `max_ranges`, `max_response_metadata_bytes`，见 [response_quota.rs](../../../ng-gateway-web/src/static_ui/response_quota.rs#L1-L84)）。
2. **为了修改一个 TOML 整数而建起的“分布式数据库级 2PC 事务引擎”**：
   - [ng-gateway-common/src/settings/resource_quotas/mod.rs](../../../ng-gateway-common/src/settings/resource_quotas/mod.rs#L1-L350)、[ng-gateway-repository/src/persistence/resource_quota.rs](../../../ng-gateway-repository/src/persistence/resource_quota.rs#L1-L250)、[ng-gateway-core/src/quota_recovery.rs](../../../ng-gateway-core/src/quota_recovery.rs#L1-L230)：修改任意一个配额都要经历“查询 catalog → preview → 校验 `expected_source_hash`/`expected_owner_id`/`expected_policy_revision` → 写入 SQLite `resource_quota_change` 表 `Prepared` → `flock` 锁 `gateway.toml` → 写临时文件 + `fsync` + 原子 `rename` + 目录 `fsync` → 推进 `DesiredCommitted` → 内存热生效或重启后 `quota_recovery::reconcile` 对账推进 `Applied` / `SourceConflict`”。
3. **重磅工程缺陷：每 1 秒读盘 + 全 `fsync` 刷盘的“闪存杀手”告警引擎**：
   - [ng-gateway-core/src/northward/alarm_monitor.rs](../../../ng-gateway-core/src/northward/alarm_monitor.rs#L36-L37) 设定 `SAMPLE_INTERVAL = Duration::from_secs(1)`：
     - **每秒执行 1 次** `ExtensionStoreSourceProbe::observe()`（[L130-L150](../../../ng-gateway-core/src/northward/alarm_monitor.rs#L130-L150)）：从 `ByteBudget` 扣 **16 MiB**，派发 `spawn_blocking` 读取 `gateway.toml` 全文并算 SHA-256；
     - **每秒执行 1 次** `alarms.observe(...)`（[resource_alarm/mod.rs#L831-L933](../../../ng-gateway-repository/src/resource_alarm/mod.rs#L831-L933)）：通过 `SqliteWriter` 开启事务读规则/活动告警/未决变更日志；
     - **每秒执行 1 次** `alarms.observe_app_page(...)`（[app_queue/mod.rs#L246-L295](../../../ng-gateway-repository/src/resource_alarm/app_queue/mod.rs#L246-L295)）：对每个北向 App 执行 `INSERT INTO quota_alarm_app_sample ... ON CONFLICT(app_id) DO UPDATE` 并 `COMMIT`！
     - 而 [sqlite.rs#L118-L154](../../../ng-gateway-storage/src/sql/sqlite.rs#L118-L154) 强制 SQLite 运行在 **`journal_mode=DELETE` + `synchronous=EXTRA`**（每次写事务须创建回滚日志、刷日志盘、改主库页、刷主库盘、删日志文件、刷目录 `fsync`）！
     - **定量灾难估算**：哪怕现场只有 1 个北向 App 且网关完全空闲，每天产生 **86,400 次**全 `EXTRA` 同步刷盘事务，每年 **3,153.6 万次**写放大擦写循环！同时每 1 秒占用唯一的单写者线程，直接拉高业务配置/控制写入的尾延迟。
4. **前端控制台膨胀**：`ng-gateway-ui` 为这套体系写了 **23 个文件、15,202 LOC**（`quota-overview.vue` 2,138 行、`index.vue` 1,370 行、`quota-alarms.vue` 997 行、`quota-app-queue-editor.vue` 839 行、`resource-quota.ts` 1,075 行）。

#### 3.2 第一性原理灵魂拷问（问题 C）

**问：对真实工业现场的 OT 运维工程师 / 集成商而言，在 Web 页面上配置 32 个内部子系统的 112 项微观字节配额有产品价值吗？**

**答：不仅没有价值，而且是严重的产品可用性灾难（Anti-UX）。**
1. **心智错配**：现场工程师关心的是“我的网关连了 20 台 PLC、5,000 个点位，现在内存占了多少？CPU 多高？网断了北向积压了多少条数据？磁盘还剩多少？为什么点位发不出去了？”。他们绝对不知道也不应该关心什么是 `WebUiResponseQuotaKey::max_conditional_header_bytes`、`ExtensionStoreQuotaKey::max_json_depth`、`EngineeringComparisonQuotaKey::max_comparison_work` 或 `WebTemplateTransportQuotaKey`！
2. **危险的误配风险**：把 112 个内部实现常数暴露成“可热调配置”，运维人员随便调小 `max_work_bytes` 或 `max_request_bytes` 反而会导致前端静态页面加载失败、驱动导入崩溃或管理页面自锁——为此项目不得不又造了“独立保留管理域”、“2PC 崩溃恢复”、“只读恢复页（`recovery.vue`）”去兜自己制造出来的风险，陷入典型的**复杂度自我繁殖死循环**。
3. **重复造 Prometheus + Alertmanager 轮子**：现网已经完整暴露了 Prometheus 指标（[metrics/resource_quotas.rs](../../../ng-gateway-common/src/metrics/resource_quotas.rs#L1-L200)），却又在 SQLite 里自建了一套 6 张表 + 3 个触发器 + 1,688 行后端 + 997 行前端的“内置资源告警规则引擎与历史审计平台”。网关边缘侧需要的是**轻量级本机健康状态与异常事件提示（内存态评估 + 仅状态变更时记录日志/事件）**，而非把 Prometheus/Alertmanager 塞进每秒刷盘的 SQLite！

#### 3.3 精简重构目标设计

- **运维配置面收拢至 ≤ 10 个直觉维度**（其余 100+ 内部协议/解析/静态文件常量下沉为经过压测验证的**代码安全默认值**，只允许极少数高级排障用环境变量或 TOML 隐藏覆写，不再暴露到 Web 控制台）：
  1. **系统级资源护栏**：进程内存软/硬上限（联动 cgroups `MemoryHigh`/`MemoryMax`）、SQLite 数据库最大体积（MB，映射 `PRAGMA max_page_count`）、日志文件总上限（MB）与保留天数。
  2. **接入规模护栏**：单请求/上传文件最大字节数、HTTP 最大并发数、单次采集超时与并发度。
  3. **北向队列策略**（按 App 配置，已在 App 配置内，无需另开独立配额页）：队列容量（条数）、满队列策略（`DropOldest` / `Block`）、断网缓存上限。
- **监控与告警面重构**：
  - 将 15,202 行前端“资源配额控制台”砍掉 90%+，收敛为一张清晰的 **「系统资源与健康概览」** 页（约 800–1,200 LOC）：展示真实 OS/cgroup 内存（`RSS` / `jemalloc allocated` / `cgroup memory.current` / 限额）、CPU、磁盘剩余空间、SQLite 文件大小 vs 上限、各通道采集延迟/错误率、各北向 App 队列水位与丢弃数。
  - **彻底删除每秒写盘的 `QuotaAlarmMonitor` 与 6 张 `quota_alarm_*` 表**：健康告警完全在内存中评估（每 5–10 秒采样一次真实 RSS/磁盘/队列水位，无需读 `gateway.toml`，零 SQLite 周期写入），仅在**状态跃迁**（Healthy → Warning → Critical → Recovered）时发一条结构化日志 + Prometheus Gauge + 内存环形缓冲（最近 100 条异常事件），外接标准 Prometheus/Alertmanager 通知。

---

### 子域四：生命周期管理（Lifecycle & Retirement）

#### 4.1 现网实现剖析：精华与过载的精确外科切割

这是全仓最容易“误伤好人”的子域。逐行审读代码后，我们把生命周期体系清晰切割为**「工业级精华」**与**「微内核过载」**两半：

##### A. 必须高度肯定与保留的“工业级真精华”

1. **独立 OS 线程死线守护（`ProcessDeadline`）**：[deadline/mod.rs](../../../ng-gateway-app/src/application/deadline/mod.rs#L1-L188) + [main.rs](../../../ng-gateway-bin/src/main.rs#L131-L152)。使用纯 `std::thread` + `Condvar` 监控启动超时（exit 70）与不可续期的停机死线（exit 71），即使整个 Tokio 异步运行时死锁或驱动 FFI 卡死，进程仍能确定性退出交由 systemd 拉起。
2. **有序启停状态机、逆序排空与真活性心跳**：[process/mod.rs](../../../ng-gateway-app/src/application/process/mod.rs#L71-L650) + [shutdown/mod.rs](../../../ng-gateway-app/src/application/shutdown/mod.rs#L75-L215) + [build.rs](../../../ng-gateway-app/src/build.rs#L189-L250)。严格遵守 `Web停入站 → Gateway停采停发并封存水位 → CpuPool退出 → Database关闭 → 日志入口关闭 → 日志后台刷盘退出` 的单向逆序关闭链；并结合 `sd_notify`（`READY`/`STOPPING`/`WATCHDOG`）与真实业务活性探针（`web.check_responsive` + `gateway.check_forwarding` + `run.check_responsive`），杜绝“进程活着但转发/数据库已僵死”的假活状态。
3. **进程运行身份与异常退出感知（`InstalledRun`）**：[run.rs](../../../ng-gateway-app/src/run.rs#L1-L156)。通过 `.last-exit.json` + 启动运行记录，明确区分上次是干净退出还是崩溃/断电重启，代码简洁干净（仅 156 行）。
4. **物理控制的单次不可重放授权位与并发冲突栅栏**：[control/phase.rs](../../../ng-gateway-models/src/control/phase.rs#L1-L58) + [installation/control.rs](../../../ng-gateway-repository/src/persistence/installation/control.rs#L52-L160)。在工业现场（尤其是电力 IEC 61850 / DNP3 的 Select-Before-Operate 断路器分合闸），持久化幂等键、发送前落盘不可逆 `phase_mask` 位、将崩溃/超时未知结果显式标记为 `indeterminate`（严禁自动重放，须操作员 `resolvedByOperator`）、以及 `control_operation_occupancy` 防并发写同一设备点位——这是**真正关乎人身与设备安全的工业级设计**。
5. **动态库进程级常驻与安全校验（`ResidentImage`）**：[plugin_identity/resident.rs](../../../ng-gateway-native/src/plugin_identity/resident.rs#L155-L240)。用 `ManuallyDrop<Library>` 防止加载 Rust `cdylib` 后热卸载 `dlclose` 导致的全局 TLS/vtable/后台线程悬垂指针 UB，并在加载前校验只读快照文件 SHA-256 与导出符号地址归属（`dladdr` 防符号劫持）。
6. **XSD 校验子进程隔离 + `WorkerAllocator` + `prlimit`**：[engineering_heap.rs](../../../ng-gateway-native/src/engineering_heap.rs#L1-L130) + [main.rs#L96-L102](../../../ng-gateway-bin/src/main.rs#L96-L102)。把高危、易 OOM/栈溢出的第三方 XML Schema 校验放进一次性短命子进程，利用操作系统级隔离（进程退出即 100% 释放内存）+ `WorkerAllocator`（宿主模式下仅 1 条 `Relaxed` 原子加载即零开销绕过），堪称教科书级设计！
7. **南向通道两阶段启动与连接代次隔离**：[lifecycle.rs](../../../ng-gateway-core/src/lifecycle.rs#L1-L32) + [southward/lifecycle.rs](../../../ng-gateway-core/src/southward/lifecycle.rs#L107-L150)。先同步撤回旧代次入站权限再逐个带总死线排空停止，避免旧驱动连接回调污染新配置代次。

##### B. 必须手术切除的“生命周期过载”

1. **用 `Shared<T>`/`AdmittedFuture`/`TaskSet` 污染整个进程与组件生命周期**：
   - [process/mod.rs](../../../ng-gateway-app/src/application/process/mod.rs#L254-L390) 连单个进程监督器都要包进 `Shared<AppProcess>`、`AdmittedFuture::new(...)`、`ProcessFailure::new(budget)`；[shutdown/mod.rs#L48-L65](../../../ng-gateway-app/src/application/shutdown/mod.rs#L48-L65) 提前从 `ByteBudget` 预留停机失败错误结构体的字节；[task.rs](../../../ng-gateway-runtime/src/admission/task.rs#L35-L260) 自造固定数组线性扫描的 `TaskSet<T>` 替代 `tokio_util::task::TaskTracker`！
   - 工业界标准（Tokio 官方最佳实践）：**`CancellationToken`（层级 `child_token()`）+ `tokio_util::task::TaskTracker`（`close()` + `wait()`）+ `tokio::time::timeout_at(deadline, ...)`**，代码量减少 70%，零线性扫描、零魔改 Tokio、零 `ByteBudget` 纠缠。
2. **AP 网络管理器的“航天级二进制恢复日记”**：
   - [network/ap_manager/journal.rs](../../../ng-gateway-core/src/network/ap_manager/journal.rs#L1-L200) 仅仅为了启停本机 `hostapd`/`dnsmasq` 热点服务，竟然设计了带魔数 `NGAPSJ01`、256 字节定长二进制编码、Unix `dev/ino` 防符号链接替换、以及给 `PathBuf` 记 `ByteLease` 账的崩溃恢复日志！对于本机 Wi-Fi AP 管理，systemd 单元本身就是声明式状态权威，启动时查询 `systemctl is-active` 即可收敛幂等，完全无需手写二进制事务日志。
3. **调试草稿与配置退役的触发器迷宫**：
   - [commissioning.sql](../../../ng-gateway-repository/src/persistence/installation/commissioning.sql#L1-L631) 包含 **23 张表和 66 个触发器**，配合 [commissioning/retirement/mod.rs](../../../ng-gateway-repository/src/commissioning/retirement/mod.rs#L80-L185) 逐页按 `BASE + rows * PER_ROW` 计算字节工作量来清理过期草稿。这完全可以简化为“草稿表设 TTL + 定时 `DELETE ... WHERE expires_ms < ? LIMIT 500` + `ON DELETE CASCADE`”。
4. **控制持久化表上的 34 个触发器与行内配额快照**：
   - [installation/control.rs](../../../ng-gateway-repository/src/persistence/installation/control.rs#L52-L200) 在保留控制安全核心的前提下，往每条 `control_operation` 行塞了 9 个配额/字节字段（`max_footprints`, `max_binding_bytes`, `max_events`, `max_event_bytes`, `max_json_depth`, `max_json_nodes`, `max_request_bytes`, `retained_bytes`, `remaining_bytes`）以及维护 `control_operation_capacity` 的计费触发器。这些行内配额元数据和容量触发器与“防物理重放安全”毫无关系，应彻底剥离；控制历史留存直接通过“最大保留条数/天数定期归档清理（仅清理终态记录，永不删 `indeterminate` 与活跃记录）”实现即可。
5. **组合根启动流程的配额强耦合**：
   - [build.rs](../../../ng-gateway-app/src/build.rs#L172-L188) 中为了把 Web 层的 5 套配额快照源反注进 `NGGateway`，硬生生拉出 5 次 `bind_*_quota` 反向绑定和 `confirm_quota_startup`，破坏了清晰的 `App → Web / Gateway` 单向依赖。

---

## 4. 必须保留的精华机制清单（绝不倒掉的“孩子”）

重构时必须 **100% 保留并去污（剥离 `ByteBudget`/`Shared<T>` 寄生依赖）** 的 9 项核心工业设计：

| # | 精华机制 | 源码位置 | 工业现场不可替代的价值 | 去污改造要点 |
| :---: | :--- | :--- | :--- | :--- |
| **1** | **独立 OS 线程启停死线兜底 (`ProcessDeadline`)** | [deadline/mod.rs](../../../ng-gateway-app/src/application/deadline/mod.rs#L54-L185) | Tokio 运行时死锁或 C/FFI 卡死时仍能按时退出（exit 70/71），交由 systemd 重启恢复 | 原样保留，几乎无污染 |
| **2** | **单向逆序排空关闭链 (`ShutdownProgress`)** | [shutdown/mod.rs](../../../ng-gateway-app/src/application/shutdown/mod.rs#L75-L215) | 确保 Web/Gateway/CPU 全部停止后再关 DB，DB 关闭后再刷盘关日志，防数据损坏与日志丢失 | 移除 `ByteBudget` 预留的 `ApplicationShutdownFailure`，改用标准错误枚举 |
| **3** | **systemd `sd_notify` + 真业务活性探针** | [process/mod.rs#L569-L598](../../../ng-gateway-app/src/application/process/mod.rs#L569-L598) | 探测 Web/转发/DB 三条主链路真实响应性再喂狗，杜绝假活 | 原样保留 |
| **4** | **上次运行崩溃感知 (`InstalledRun`)** | [run.rs](../../../ng-gateway-app/src/run.rs#L1-L156) | 启动即知上次是否干净退出、是否发生断电/OOM，辅助现场排障与恢复 | 原样保留 |
| **5** | **物理控制不可重放授权位与不确定态栅栏** | [control/phase.rs](../../../ng-gateway-models/src/control/phase.rs#L12-L58)、[control/mod.rs](../../../ng-gateway-core/src/control/mod.rs#L1-L200) | 工业控制核心安全底线：发前落盘授权、防重放、`indeterminate` 强制人工确认、点位并发占用互斥 | 保留安全状态机与核心表约束；删去 `control_operation_capacity` 字节账本、`ByteBudget` 注入和 9 个行内配额字段 |
| **6** | **动态库常驻防 `dlclose` UB + 哈希/导出源校验** | [resident.rs](../../../ng-gateway-native/src/plugin_identity/resident.rs#L155-L240) | 防止 Rust `cdylib` 卸载崩溃和插件文件篡改/符号劫持 | 保留常驻映射与 SHA-256/导出校验；删除 `ByteBudget`、`BlockingWork`、`PreparedBlockingTask` 包装 |
| **7** | **XSD 校验一次性子进程隔离 + `prlimit` + `WorkerAllocator`** | [engineering_heap.rs](../../../ng-gateway-native/src/engineering_heap.rs#L1-L130) | 用 OS 进程边界彻底隔离第三方不可信 XML/XSD 解析 OOM 风险，宿主路径零额外复杂性 | 原样保留 |
| **8** | **配置 `desired/applied` 分离与南向通道代次隔离** | [southward/lifecycle.rs](../../../ng-gateway-core/src/southward/lifecycle.rs#L107-L150)、[configuration/publication.rs](../../../ng-gateway-core/src/configuration/publication.rs#L65-L180) | 先撤旧代次入站权限再停驱，保证热更拓扑无撕裂、旧数据不串台 | 移除 `EngineeringPublicationQuotaSnapshot` 等微配额壳 |
| **9** | **Linux `jemalloc` 全局分配器配置** | [main.rs#L29-L63](../../../ng-gateway-bin/src/main.rs#L29-L63) | 解决 glibc 多 arena 导致的容器/边缘机 RSS 膨胀，且明确避开 macOS 两级命名空间陷阱 | 保留并**补齐** `dirty_decay_ms:1000,muzzy_decay_ms:1000,background_thread:true` 与 `tikv-jemalloc-ctl` 指标采集 |

---

## 5. 简洁、工业级、闭环的目标架构设计

从第一性原理出发，一个高性能工业物联网边缘网关的资源保护不需要“给每一粒沙子称重”，只需要 **5 层正交、可验证、零第三方 Fork 的工业级防线**：

```mermaid
flowchart TD
    L1["Layer 1: 入口边界硬限制 (Ingress Hard Caps)\nActix PayloadConfig + 并发 Semaphore + 协议单帧/文件大小硬截断"]
    L2["Layer 2: 数据面自然背压 (Data-Plane Backpressure)\n固定点位槽位 + 有界 mpsc 队列 + DropOldest/Latest 策略 + 慢端隔离告警"]
    L3["Layer 3: 持久化磁盘护栏 (Storage Guardrails)\nSQLite WAL/NORMAL 或按需 FULL + PRAGMA max_page_count + cache_size + TTL 定时清理"]
    L4["Layer 4: OS 与分配器硬兜底 (OS & Allocator Envelope)\ncgroups v2 MemoryHigh/MemoryMax + jemalloc decay 调优 + 真实水位软熔断"]
    L5["Layer 5: 简洁可靠生命周期 (Structured Lifecycle)\nCancellationToken + TaskTracker + 单向逆序关闭 + ProcessDeadline OS 死线"]

    L1 --> L2
    L2 --> L3
    L4 -. "真实内存/磁盘水位监测与降级" .-> L1
    L4 -. "软水位触发降级 / 硬水位 OS 兜底" .-> L2
    L5 -. "统一启停信号与有序排空" .-> L1
    L5 -. "统一启停信号与有序排空" .-> L2
    L5 -. "确保读写者退出后再关库" .-> L3
```

### 5.1 五层防护具体落地规范

#### Layer 1：入口边界硬限制（替代 2,032 行 `Owner` + 2,807 行手写 JSON `Decode` + 3 个 HTTP Fork）
- **HTTP 管理面**：
  - 使用官方 `actix-web` / `actix-http` / `h2` / `http`。
  - 全局配置 `HttpServer::max_connections(256)`、`client_request_timeout(10s)`、`web::PayloadConfig::new(max_body_bytes)`、`web::JsonConfig::default().limit(max_json_bytes)`。
  - 一个 ~50 行的 Actix 中间件：用 1 个 `Arc<tokio::sync::Semaphore>` 限制总并发请求数（如默认 64），上传/导入等重型接口单独挂 1 个小并发 `Semaphore`（如默认 4），超限立即返回 `429 Too Many Requests`（无 `ByteBudget`、无 `task_local! RENDER_OUTPUT`、无手写 `Decode`）。
  - WebSocket 保留简单连接数 `Semaphore` + 单帧大小上限 + 有界发送通道（满则断慢连接）。
- **协议与文件入口**：
  - 南向各协议解码器在读取帧头长度字段后立即校验 `len <= PROTOCOL_MAX_FRAME_BYTES`（如 Modbus 260B、S7/IEC104/OPC UA 协议规范上限），超限即拒。
  - 压缩解压（导入导出）使用官方 `flate2` / `zstd` 配合 `std::io::Read::take(max_decompressed_bytes + 1)` 防 Zip Bomb。

#### Layer 2：数据面自然背压（替代三重内存账本与复杂热换队列）
- **南向最新值缓存**：点位数量由通道配置决定，天然有界。单点字符串/字节数组值在解码入口截断或拒收（如默认 `max_value_bytes = 64 KiB`），总内存天花板 = `点数 × 固定槽位 + 变长值上限`，完全无需运行期 `ChannelRetainedBudget` + `ByteBudget` 双重记账。
- **采集并发**：每通道一个 `tokio::sync::Semaphore`（`max_concurrent_collections`），天然限流。
- **北向投递队列**：每个 App 独立一条固定容量的 `tokio::sync::mpsc::channel(queue_capacity)`（修改容量直接重启该 App 生效，彻底砍掉复杂的在线热换队列双代次排空状态机！）：
  - 遥测数据：默认 `DropOldest` / 最新值合并（参考 EMQX ReplayQ & Vector），慢 Broker 绝不反向拖垮采集和其他正常 App。
  - 北向控制指令：独立小容量有界队列（如 256 条），满则快速拒绝返回上游明确错误。
  - 可观测性：直接暴露每个 App 的 `queue_depth`、`queue_capacity`、`dropped_total` 与 `last_ack_age_ms` Prometheus 指标。

#### Layer 3：持久化磁盘与内存护栏（替代 35+ 计费触发器、`SqliteWriter` 7 参数队列、1s 刷盘告警）
- **使用官方 `sqlx-sqlite` + `sea-orm`**，彻底拆除 `AdmittedChannel` 与 `SqliteRow::_data_lease`。
- **关键 SQLite PRAGMA 标配**：
  ```sql
  PRAGMA foreign_keys = ON;
  PRAGMA cache_size = -4000;            -- 严格限制每连接 SQLite 页缓存 ≤ 4 MiB
  PRAGMA mmap_size = 0;                 -- 禁止隐式 mmap 造成虚拟内存/RSS 不可控
  PRAGMA max_page_count = 131072;       -- 物理硬顶：512 MiB（按 4 KiB 页），超限返回 SQLITE_FULL 绝不撑爆磁盘！
  PRAGMA auto_vacuum = INCREMENTAL;     -- 配合低频 incremental_vacuum 回收空间，避免全库 VACUUM 伤闪存
  PRAGMA busy_timeout = 5000;
  ```
  *(注：关于 `journal_mode=WAL` + `synchronous=NORMAL` vs `DELETE` + `EXTRA`，参见第 7 节决策清单：控制授权落盘必须强同步，但绝不能允许任何后台任务每秒刷盘！)*
- **极简写串行化**：保留单写连接池 `max_connections(1)`，最多用**两条标准 `mpsc` 通道**（高优通道：控制/配置提交；普通通道：清理/日志），彻底删掉 `WriteAdmission { bytes, work }` 与 `AdmittedFuture`。
- **数据留存清理**：改为低频（如每 10 分钟或每小时）执行有界批量删除（`DELETE ... WHERE expires_ms < ? LIMIT 500`）+ `PRAGMA incremental_vacuum(100)`，严禁任何高频定时写库！

#### Layer 4：OS / Allocator 级真实兜底与软水位降级（补齐现网最大空白）
- **systemd / 容器硬边界**（写入 `deploy/linux/systemd/ng-gateway.service` 与 Helm `values.yaml` 模板）：
  ```ini
  MemoryAccounting=true
  MemoryHigh=768M        # 软顶：触发内核积极回收与节流，同时网关自身水位监测提前降级
  MemoryMax=1G           # 硬顶：绝对防线，保护工业主机 OS 与相邻服务不被拖死
  MemorySwapMax=0        # 禁止静默 swap 导致实时采集假死
  OOMPolicy=kill
  TasksMax=256           # 硬限制线程/子进程总数
  LimitNOFILE=65535
  ```
- **jemalloc 生产调优与真实堆观测**：
  - 启用 `tikv-jemallocator` 的 `background_threads` feature，启动配置 `dirty_decay_ms:1000,muzzy_decay_ms:1000,background_thread:true`，防止突发流量后的内存长时间滞留触发 `MemoryHigh`。
  - 引入 `tikv-jemalloc-ctl`（或 Linux `/proc/self/statm` + `/sys/fs/cgroup/memory.current`），每 **5 秒**采样一次**真实物理内存**（`stats.allocated`、`stats.resident`、`cgroup_current`、`cgroup_max`）和**真实磁盘剩余空间**（`statvfs`）。
- **两级真实水位自保护（借鉴 Envoy Overload Manager）**：
  - **Warning 水位（如真实内存 ≥ 75% `MemoryHigh` 或磁盘剩余 < 10%）**：发内存态告警（Prometheus + 一次状态跃迁日志），拒绝非关键重型运维操作（如导入大 SCL/Excel 文件、发起新调试预览）。
  - **Critical 水位（如真实内存 ≥ 90% `MemoryHigh`）**：主动触发 jemalloc `arena.purge`、对非关键北向遥测队列启动积极丢旧（`drop_if_highmem`）、拒绝新的普通管理读请求（仅放行 `/health` 与物理控制取消/查询），避免触碰 `MemoryMax` OOM Kill。

#### Layer 5：简洁可靠的生命周期模型（保留精华、零 Fork、结构化并发）
- **并发任务治理**：全面采用官方 `tokio_util::sync::CancellationToken`（`root.child_token()` 形成 `Process → Gateway/Web → Channel/App` 树）+ `tokio_util::task::TaskTracker`（`spawn()` / `close()` / `wait()`），彻底删除自研 `TaskSet` 与 `AdmittedFuture`。
- **单向关闭序列（保留并简化现有精华）**：
  1. `ProcessDeadline` OS 守护线程锚定不可续期的 `shutdown_timeout_ms`。
  2. `root_token.cancel()` + `sd_notify(STOPPING=1)`。
  3. 停止 Web 监听与排空活跃请求（`timeout_at(deadline)`）。
  4. 停止南向采集与驱动连接 → 排空/封存北向投递 → 等待 `Gateway` 的 `TaskTracker`。
  5. 关闭 SQLite 连接池。
  6. 关闭日志通道并等待文件写入线程 `flush` 退出 → 写 `.last-exit.json` → 解除 `ProcessDeadline`。

### 5.2 配置收敛前后对比

| 配置维度 | 现网 `gateway.toml`（154 个限额项） | 目标精简 `gateway.toml`（≤ 15 个核心项） |
| :--- | :--- | :--- |
| **运行时与内存** | `worker_threads`, `max_blocking_threads`, `cpu_threads`, `plugin_worker_threads`, `plugin_max_blocking_threads`, `max_plugin_runtimes`, `max_executor_threads`, `managed_bytes`, `storage_bytes`, `supervised_task_limit`（10 项） | `worker_threads`（可选，默认核数）、`memory_soft_limit_mb`（与 cgroup 联动水位）、`startup_timeout_ms`、`shutdown_timeout_ms`（4 项） |
| **Web 与认证** | `web.authentication` 21 项 + `web.ui` 16 项 + `web.tls` 8 项 + `web.template` 5 项 + `http_ingress` 3 项（53 项） | `max_connections`、`max_body_mb`、`request_timeout_ms`、`ws_max_connections`（4 项；其余如 JWT/login 防爆破使用安全默认值） |
| **数据库** | `max_read_connections` + `writer` 7 项 + `result_storage_bytes` 等（11+ 项） | `max_db_size_mb`（映射 `PRAGMA max_page_count`）、`cache_size_mb`（映射 `PRAGMA cache_size`）、`busy_timeout_ms`（3 项） |
| **南北向与采集** | `southward` 14 项 + `northward` 16 项 + `collector` 7 项（37 项） | `max_concurrent_collections`、`collection_timeout_ms`、`northward_queue_capacity`（3 项；单点值/帧上限为代码内置安全常量） |
| **控制与工程** | `control` 16 项 + `control.broker` 8 项 + `engineering` 25 项 + `commissioning` 9 项 + `native_libraries` 4 项 + `revocation` 4 项（66 项） | `control_max_pending`、`control_default_timeout_ms`、`control_history_retention_days`、`engineering_max_upload_mb`（4 项；XSD 子进程限制固定安全值） |

---

## 6. 彻底删改与重构路线图（P0 / P1 / P2）

### P0：立即止血与补齐生产硬防线（高风险缺陷清零，收益立竿见影）

1. **止血闪存杀手**：立即停用 `QuotaAlarmMonitor` 的 1 秒读盘 + SQLite 刷盘循环（[alarm_monitor.rs](../../../ng-gateway-core/src/northward/alarm_monitor.rs#L36-L479)），改为纯内存 5–10 秒采样真实指标 + 状态跃迁写日志；删除 `quota_alarm_*` 6 张表及相关 1,688 行后端与触发器。
2. **补齐真实 OS & 存储护栏**：
   - 为 [ng-gateway.service](../../../deploy/linux/systemd/ng-gateway.service#L1-L48) 与 Helm `values.yaml` 加上 `MemoryHigh`/`MemoryMax`/`MemorySwapMax=0`/`TasksMax`/`LimitNOFILE`。
   - 为 [sqlite.rs](../../../ng-gateway-storage/src/sql/sqlite.rs#L112-L163) 加上 `PRAGMA max_page_count`、`PRAGMA cache_size`、`PRAGMA mmap_size=0`、`PRAGMA auto_vacuum=INCREMENTAL`。
   - 为 Linux `jemalloc` 启用 `background_thread:true,dirty_decay_ms:1000,muzzy_decay_ms:1000`，并用 `tikv-jemalloc-ctl` + cgroup 读取替换虚假的 `ByteBudget` 内存展示。
3. **砍掉 UC-35 过度膨胀的配额控制台**：
   - 下线 32 个 `POLICY_SCOPES` / 160+ HTTP 路由、`resource_quota_change` 2PC TOML 事务引擎（[persistence/resource_quota.rs](../../../ng-gateway-repository/src/persistence/resource_quota.rs) + [quota_recovery.rs](../../../ng-gateway-core/src/quota_recovery.rs)）、7,551 行 `domain/resource_quota/` 与 15,202 行前端配额控制台，替换为 1 张简洁的「系统资源与运行水位」监控页 + 少量基础限制配置。
   - **预期立减代码量**：~33,000+ LOC（后端 ~18,000 LOC + 前端 ~15,000 LOC）。

### P1：拔除 `ByteBudget` / `ByteLease` 内核并退出 8+ 核心基础库 Fork（架构解毒核心战役）

1. **Web 入口与 JSON 解码重置**：
   - 删除 2,807 行手写 `ng-gateway-web/src/ingress/decode/`（120 个 `Decode` 宏），全面恢复标准 `serde::Deserialize` + Actix `PayloadConfig`/`JsonConfig` 字节硬限；
   - 重写 2,032 行 `ng-gateway-web/src/ingress/owner.rs` 为 ~150 行基于 `Semaphore` + `TaskTracker` + `CancellationToken` 的标准请求准入与排空中间件；
   - 删除 `third-party/actix-http`、`third-party/h2`、`third-party/http_02`、`third-party/flate2` 四个 Fork，切回 crates.io 官方版本。
2. **数据库栈退出 Fork 与简化写入器**：
   - 删除 `third-party/sqlx-sqlite`、`third-party/futures-intrusive`、`third-party/sea-orm` 三个 Fork，切回官方版本；
   - 将 `SqliteWriter` 从 4 级队列 + 7 限额 + `AdmittedFuture` 简化为“高优（控制/配置）+ 低优（清理）两级有界队列 + 单写连接”；
   - 拆除 `commissioning_storage` 26 个计费触发器与 `min(max/8, 1 MiB)` 公式，改用简洁的表行数/TTL 上限 + 定时批量清理。
3. **运行时内核减重与 Tokio / triomphe 回归官方**：
   - 全面使用 `std::sync::Arc` + `tokio_util::task::TaskTracker` + `CancellationToken` + 标准 `tokio::task::spawn_blocking`（配合 `Semaphore`）；
   - 删除 `ng-gateway-runtime` 中的 `ByteBudget`、`ByteLease`、`DataLease`、`Shared<T>`、`Buffer<T>`、`AdmittedFuture`、`BlockingWork`、`TaskSet`、`Output`；
   - 删除 FFI 边界 `NgHostBudget` 5 个 C 回调（大幅简化驱动/插件 ABI！）；
   - 删除 `third-party/tokio` 和 `third-party/triomphe` 两个 Fork，回归官方最新稳定版！
   - **预期再减代码量**：~20,000+ 一阶 Rust LOC + 卸载 **~32.5 万 LOC** 第三方基础库 Fork！

### P2：清理协议栈传染、配置收口与生命周期最后去污

1. **剥离 7 个 `async-opcua-*` Fork 中对 `ng-gateway-runtime` 的依赖**：恢复官方 `Variant`/`DataValue` 构造与克隆，只保留极窄、有真实工业互操作反例支撑的协议补丁（如 `SecurityMode=None` 空 nonce、NodePort 外部地址公告），用官方解码器 `DecodingOptions`（`max_message_size`, `max_array_length`, `max_string_length`, `max_byte_string_length`, `max_chunk_count`）做协议边界硬限。
2. **清理控制与网络局部过载**：
   - 剥离 `control_operation` 表中的 `control_operation_capacity` 字节触发器与 9 个冗余行内配额列，保留 `phase_mask`、`indeterminate`、`occupancy` 等工业安全核心；
   - 删除 `ng-gateway-core/src/network/ap_manager/journal.rs` 自定义 256B 二进制日志，改用基于 `systemd` D-Bus/Unit 状态的幂等收敛。
3. **收口 `gateway.toml` 与 `settings.rs`**：将 `gateway.toml` 的 154 个限额项精简为 ≤ 15 个核心项，`ng-gateway-domain/src/settings.rs` 从 4,350 LOC 瘦身至 ~800–1,200 LOC；同步在 `build.rs` 删除 5 处 `bind_*_quota` 反向耦合。
4. **落地真实压力闭环验收**：用真实的 cgroup 内存限额压测（如 `MemoryHigh=256M, MemoryMax=320M`）、慢北向断网堆积压测、超大畸形报文/Zip Bomb 注入、以及 SQLite 触达 `max_page_count` 后的优雅降级恢复，取代原本只测“逻辑 `ByteBudget` 归零”的自证式单测。

---

## 7. 需要用户拍板的业务与产品决策清单

以下 6 项决策直接影响产品形态、运维合同与后续 P0–P2 执行边界，请拍板确认：

1. **【产品决策】UC-35「资源配额控制台」是否彻底下线并降维为「系统资源水位监控 + 少量核心上限设置」？**
   - *现状*：前端 15,202 LOC、后端 17,814 LOC、32 个 Scope、112 个 `QuotaKey`、160+ HTTP 路由。
   - *建议*：彻底砍掉 112 个内部微配额编辑页面与 TOML 2PC 日志，改为只读的真实资源水位面板（RSS / jemalloc / cgroup / 磁盘 / SQLite 大小 / 北向队列深度）+ 最多 5–8 个直觉运维参数。
2. **【架构决策】是否正式废止 `ByteBudget`/`ByteLease`/`Shared<T>` 与“进程内永不 OOM abort”目标，全线退回官方 `tokio`/`actix-http`/`h2`/`http`/`sqlx-sqlite`/`sea-orm`/`triomphe`？**
   - *现状*：文档虽已降级为 Profile B，但代码与 10 个反向耦合 Fork 仍完整保留 Profile A 架构。
   - *建议*：零妥协彻底废止应用层逐字节租赁；以“入口硬截断 + 有界队列 + SQLite `max_page_count` + cgroups `MemoryHigh/MemoryMax` + jemalloc 调优 + 软水位熔断 + systemd 自动拉起 + 控制 `Indeterminate` 栅栏”作为唯一权威资源保护契约。
3. **【存储决策】SQLite `journal_mode` 与 `synchronous` 策略如何权衡工业断电安全与闪存寿命？**
   - *现状*：全库统一 `journal_mode=DELETE` + `synchronous=EXTRA`，叠加 `QuotaAlarmMonitor` 每 1 秒刷盘。
   - *建议*：第一步必须彻底砍掉 1 秒定时写库（消除 99.9% 无效闪存写放大）；第二步建议评估切换为 **`journal_mode=WAL` + `synchronous=FULL`**（保持工业控制授权提交的断电零丢失强持久性，同时获得顺序写减缓闪存磨损与读写不互斥的并发收益），或继续保留 `DELETE` + `FULL/EXTRA`（前提是仅低频业务配置与控制操作才写库）。
4. **【运维决策】资源告警是否收口为“内存态评估 + Prometheus 导出 + 外部 Alertmanager”，彻底移除 SQLite 内置告警规则表与历史表？**
   - *建议*：边缘网关不是监控平台。内置仅保留“内存态阈值评估 + 状态跃迁写日志 + 最近 N 条告警内存环形缓冲 + Prometheus 指标”，复杂规则编排、静默、历史审计与通知投递交给 Prometheus/Alertmanager 或北向云平台。
5. **【北向队列决策】修改北向 App `queue_capacity` 是否接受“组件级短暂重启该 App 生效”，从而彻底删除在线热换队列双代次排空状态机？**
   - *建议*：修改单个北向 App 队列容量属于极低频运维变更，重启单个 `AppActor` 耗时毫秒级且逻辑极简可靠，无需为它维护复杂的在线队列热切换与跨代次计数机制。
6. **【ABI 决策】动态库驱动/插件（`cdylib`）是否允许同步做 Clean Break，移除 `NgHostBudget` 5 个跨 FFI 记账回调？**
   - *现状*：所有驱动/插件每次动态分配都需通过 C 回调扣/退宿主 `ByteBudget`。
   - *建议*：趁当前 `0.4.0-rc.1`（稳定 ABI 尚未冻结）彻底移除 `NgHostBudget` 回调，改为在宿主入口限制点位/帧/响应上限 + 进程级 jemalloc/cgroup 兜底，大幅降低二开驱动门槛并提升采集热路径性能。
