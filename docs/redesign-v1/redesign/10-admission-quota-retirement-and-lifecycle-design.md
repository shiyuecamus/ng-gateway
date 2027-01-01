# 文档 10：准入/配额/计费彻底退役与极简工业生命周期详细设计

> **文档定位**：`ng-gateway` 终极重构蓝图 · 第 10 卷（工程可落地详细设计规范）  
> **适用基线**：`ng-gateway` 仓库根目录（全量零历史包袱重构，零向前兼容、零 `re-export` 过渡壳）  
> **上游审计依据**：
> - [维度 10 深度架构审计报告](../reports/10-admission-quota-accounting-lifecycle.md)
> - [深潜专题 3：进程外 gRPC-UDS 插件与四大体系退役终极裁决](../deep-dives/03-grpc-uds-plugin-and-retirement-assessment.md)

---

## 0. 锁定架构裁决与核心量化目标

### 0.1 四项不可动摇的锁定决策

1. **独立模块 100% 彻底退役**：**准入（Admission）、配额（Quota / UC-35）、计费（Accounting / `ByteLease`）**作为独立产品特性与跨层基础模块 **100% 永久删除**，概念从代码、数据库、配置、`API` 与前端 `UI` 中彻底消失；不保留任何兼容性桥接层或 `re-export`。
2. **资源保护全量回归物理与框架原生边界**：卸载因逐字节微记账锁死的 **10+ 个本地第三方 Fork**，用 **五层正交物理防护**（`axum 0.8` + `tower-http` 入口硬限 → 固定槽位与有界队列背压 → SQLite `PRAGMA` 物理护栏 → `systemd` cgroups v2 + `tikv-jemallocator` + 两级物理 RSS 软熔断 → 3 档硬件预设画像）替代虚幻的“应用层逐对象字节记账”。
3. **生命周期剥壳瘦身至 ~2,000 行极简工业保命内核**：剥离寄生在生命周期骨架上的 `ByteBudget`、`Shared<T>`、`AdmittedFuture`、`TaskSet`、`bind_*_quota`、`WorkerAllocator` 等冗余外壳，**100% 保留工业安全与运维保命真精华**（独立 OS 线程看门狗 `ProcessDeadline`、单向无环逆序关闭链 `ShutdownProgress`、`sd_notify` 真业务活性探针、`InstalledRun` 异常退出感知、极简 `Arc<AtomicBool>` 就绪门控 `require_ready`、`tokio_util::CancellationToken` + `TaskTracker` 结构化并发，以及物理控制 `ControlSendPhase` 不可重放安全核）。
4. **终止闪存杀手与 15k 配额控制台，重构轻量可观测**：彻底终止每 1 秒读盘校验 `gateway.toml` 并全 `fsync` 写 SQLite 的 `QuotaAlarmMonitor`（3,153 万次/年写放大）与 8 张配额/告警表；资源告警交由**纯内存态水位跃迁日志 + `prometheus-client 0.26.0`** 暴露给外部 Prometheus/Alertmanager（`/metrics` 保持根路径、不移端口、不加鉴权）；前端 15,202 行 `resource-quotas/` 收敛为**单页只读「系统健康与资源水位」面板**；`gateway.toml` 154 个配额旋钮缩减至 **≤ 12 个直觉运维硬上限 + 3 档硬件预设（`constrained` / `standard` / `high`）**。

### 0.2 重构前后核心量化对比

| 架构维度 | 现网规模 | 重构目标态 | 削减 / 提升幅度 |
| :--- | ---: | ---: | :--- |
| **专职一阶后端 Rust 源码**（准入/计费/配额/告警/生命周期） | **42,590 LOC**（132 文件） | **~2,000 LOC**（极简保命内核 + 物理熔断器） | **↓ 95.3%**（净删 **~40,590 LOC**） |
| **专职前端配额与告警控制台**（`ng-gateway-ui`） | **15,202 LOC**（23 文件） | **~800 LOC**（单页只读「系统健康与资源水位」） | **↓ 94.7%**（净删 **~14,400 LOC**） |
| **专职脆弱字节退额单测** | **10,633 LOC**（42 文件） | **~800 LOC**（真实 cgroup/停机/控制安全测试） | **↓ 92.5%** |
| **整仓解散/删除的 Workspace Crate** | `ng-gateway-runtime`、`ng-gateway-plugin-runtime`、`ng-gateway-compression` | **0 个**（解散并删除） | **-3 个 Crate** |
| **受感染的本地第三方 Fork** | **10+ 个**（~573k LOC 底层库与 OPC UA 栈） | **0 个**因计费/准入产生的 Fork | **100% 回归上游** |
| **SQLite 配额/告警表 & 字节账本表 / 触发器** | **8 张配额告警表 + 6 张字节账本表 / 39 个触发器** | **0 张配额/账本表 / 0 个字节触发器** | **100% 拆除** |
| **`gateway.toml` 配额与限额旋钮** | **154 键**（占总键 79.0%） | **12 键 + 3 档硬件预设** | **↓ 92.2%** |
| **HTTP 配额与告警管理路由** | **166+ 条**（32 域 × 5 + 6 告警） | **1 条只读健康 API**（`GET /api/v1/system/health/resources`） | **↓ 99.4%** |
| **空闲期 SQLite 写盘次数（闪存磨损）** | **86,400 次/天**（3,153.6 万次/年 `EXTRA` fsync） | **0 次/天**（纯内存 5s 采样） | **↓ 100%** |

---

## 1. 第一档：100% 彻底退役清单（精确到文件/表/路由/配置键/前端目录）

### 1.1 后端精确解散 Crate 与删除文件表（合计 ~40,590+ 一阶后端 LOC）

#### A. 整仓解散并从 [Cargo.toml](../../../Cargo.toml#L1-L35) 移除的 3 个 Crate

| 退役 Crate | 精确路径 | 估算 LOC | 核心废除内容 | 替代去向 |
| :--- | :--- | ---: | :--- | :--- |
| **`ng-gateway-runtime`** | [`ng-gateway-runtime/`](../../../ng-gateway-runtime/src/lib.rs)（`admission/{mod,blocking,delegate,future,output,task,text,native/mod}.rs`、`allocation/{mod,mutable}.rs`、`cancellation.rs`、`cpu.rs`、`execution.rs`、`pulse.rs`、`supervision.rs`） | ~4,800 | `ByteBudget`、`ByteLease`、`DataLease`、`Shared<T>`、`Buffer<T>`、`AdmittedFuture`、`BlockingWork`、`TaskSet`、`Output::Buffer`、`ProcessMemory`、`RuntimeOwner`、`NativeJoinScope` | 全面回归官方 `tokio` + `std::sync::Arc` + `tokio_util::{sync::CancellationToken, task::TaskTracker}` + `tokio::sync::Semaphore` |
| **`ng-gateway-plugin-runtime`** | [`ng-gateway-plugin-runtime/`](../../../ng-gateway-plugin-runtime/src/lib.rs)（`budget.rs`、`lib.rs`） | ~620 | 插件侧 `cdylib` 字节预算运行时与单线程执行器壳 | 内置 14 模块静态编译共享主 Tokio Runtime；外部插件走独立进程 gRPC-UDS + 独立 cgroup Scope |
| **`ng-gateway-compression`** | [`ng-gateway-compression/`](../../../ng-gateway-compression/src/lib.rs)（`brotli/`、`deflate.rs`、`native_zstd/`） | ~1,450 | 基于 `ByteBudget` 计费的流式压缩/解压封装 | 上游官方 `flate2` / `zstd` + 标准库 `std::io::Read::take(limit + 1)` |

#### B. 跨 Crate 精确删除文件清单

| 所属 Crate | 精确删除目录 / 文件路径 | 估算 LOC | 废除职责与核心符号 |
| :--- | :--- | ---: | :--- |
| **`ng-gateway-sdk`** | • [`src/admission/`](../../../ng-gateway-sdk/src/admission)<br/>• [`src/allocation/`](../../../ng-gateway-sdk/src/allocation)<br/>• [`src/ffi/budget.rs`](../../../ng-gateway-sdk/src/ffi/budget.rs)（217 行）<br/>• [`src/ffi/transport_meter.rs`](../../../ng-gateway-sdk/src/ffi/transport_meter.rs)（61 行） | ~1,850 | SDK 副本 `ByteBudget`/`TaskSet`、**`NgHostBudget` 5 个跨 C ABI 回调**（`retain_context`, `release_context`, `reserve`, `relinquish`, `usage`）与传输字节计量表 |
| **`ng-gateway-native`** | • [`src/budget/mod.rs`](../../../ng-gateway-native/src/budget/mod.rs)（247 行）<br/>• `src/transport_meter.rs`<br/>• [`src/engineering_heap.rs`](../../../ng-gateway-native/src/engineering_heap.rs)（130 行，**`WorkerAllocator`**） | ~480 | 自旋锁宿主机 FFI 记账提供者 `HostBudgetProvider`；**彻底移除拦截全进程每次内存分配的全局 `WorkerAllocator<A>`**（XSD 一次性子进程完全依赖 OS `prlimit`/`setrlimit` 与子 cgroup `MemoryMax`） |
| **`ng-gateway-web`** | • [`src/ingress/`](../../../ng-gateway-web/src/ingress/owner.rs) 整目录（`mod.rs`, `owner.rs` 2,032 行, `representation.rs`, `decode/{mod,types,commissioning}.rs` 2,807 行）<br/>• [`src/api/boot/system/resource_quotas/`](../../../ng-gateway-web/src/api/boot/system/resource_quotas/mod.rs) 整目录（`mod.rs` 1,755 行, `alarms.rs`, `app_queue.rs`, `changes.rs`，合计 2,897 行）<br/>• [`src/static_ui/quota.rs`](../../../ng-gateway-web/src/static_ui/quota.rs)、[`src/static_ui/response_quota.rs`](../../../ng-gateway-web/src/static_ui/response_quota.rs)<br/>• [`src/tls/quota.rs`](../../../ng-gateway-web/src/tls/quota.rs)<br/>• [`src/api/boot/import/transport_quota.rs`](../../../ng-gateway-web/src/api/boot/import/transport_quota.rs) | **~9,266** | 2,032 行 HTTP 准入 `Owner`、`task_local! RENDER_OUTPUT`、废弃 `serde` 手写 120 个 DTO `Decode` 宏、160+ 条配额变更路由与 6 条告警路由、16 个静态 UI 配额键、TLS/模板导入配额快照器 |
| **`ng-gateway-domain`** | • [`src/domain/resource_quota/`](../../../ng-gateway-domain/src/domain/resource_quota/mod.rs) 全部 **32 个文件**（7,551 行）<br/>• [`src/domain/resource_alarm.rs`](../../../ng-gateway-domain/src/domain/resource_alarm.rs)<br/>• [`src/ports/quota_alarm.rs`](../../../ng-gateway-domain/src/ports/quota_alarm.rs)、[`src/ports/quota_journal.rs`](../../../ng-gateway-domain/src/ports/quota_journal.rs)、[`src/ports/runtime_quotas.rs`](../../../ng-gateway-domain/src/ports/runtime_quotas.rs)<br/>• `src/json_bound.rs`、`src/json_copy.rs`（服务手写 JSON 计费深拷贝）<br/>• 瘦身 [`src/settings.rs`](../../../ng-gateway-domain/src/settings.rs)（4,350 行 → ~900 行） | **~11,800** | 32 个 `QuotaKey` 枚举（112 键）、配额变更意图与告警领域模型、端口 trait、以及 142 个微配额配置结构体 |
| **`ng-gateway-common`** | • [`src/settings/resource_quotas/mod.rs`](../../../ng-gateway-common/src/settings/resource_quotas/mod.rs)（604 行）<br/>• [`src/metrics/resource_quotas.rs`](../../../ng-gateway-common/src/metrics/resource_quotas.rs)（1,003 行）<br/>• [`src/metrics/extension_store.rs`](../../../ng-gateway-common/src/metrics/extension_store.rs)、[`src/metrics/native_log.rs`](../../../ng-gateway-common/src/metrics/native_log.rs)<br/>• 瘦身 `src/settings/control.rs`（1,372 行 → ~250 行） | **~3,100** | `gateway.toml` 2PC 落盘/预览/哈希校验引擎、配额快照 Prometheus 导出、资源告警提交态指标 |
| **`ng-gateway-repository`** | • [`src/persistence/installation/resource_quota.rs`](../../../ng-gateway-repository/src/persistence/installation/resource_quota.rs)（143 行）<br/>• [`src/persistence/resource_quota.rs`](../../../ng-gateway-repository/src/persistence/resource_quota.rs)（922 行）<br/>• [`src/resource_alarm/`](../../../ng-gateway-repository/src/resource_alarm/mod.rs) 整目录（`mod.rs` 933 行, `read.rs` 254 行, `app_queue/mod.rs` 501 行，合计 1,688 行）<br/>• [`src/app/queue_quota.rs`](../../../ng-gateway-repository/src/app/queue_quota.rs)（518 行）<br/>• [`src/commissioning/storage/`](../../../ng-gateway-repository/src/commissioning/storage/mod.rs) 整目录、[`src/commissioning/retirement/`](../../../ng-gateway-repository/src/commissioning/retirement/mod.rs)（字节工作量计费清理）<br/>• 瘦身 [`src/writer/`](../../../ng-gateway-repository/src/writer/mod.rs)（删除 4 级队列 7 限额 `WriteAdmission{bytes,work}` 与 `AdmittedFuture`） | **~4,500** | 8 张配额/告警建表、2PC 变更持久化、1s 写盘告警评估仓储、App 队列配额变更状态机、`commissioning_storage` `min(max/8, 1 MiB)` 账本 |
| **`ng-gateway-core`** | • [`src/northward/alarm_monitor.rs`](../../../ng-gateway-core/src/northward/alarm_monitor.rs)（479 行，**1s 读盘刷盘闪存杀手**）<br/>• [`src/quota_recovery.rs`](../../../ng-gateway-core/src/quota_recovery.rs)（230 行）<br/>• [`src/auth/quota.rs`](../../../ng-gateway-core/src/auth/quota.rs)、[`src/auth/session_quota.rs`](../../../ng-gateway-core/src/auth/session_quota.rs)<br/>• [`src/capability/quota.rs`](../../../ng-gateway-core/src/capability/quota.rs)<br/>• [`src/control/admission.rs`](../../../ng-gateway-core/src/control/admission.rs)（剥离字节配额热更，留 1 个 `Semaphore`）<br/>• [`src/engineering/quota_meter.rs`](../../../ng-gateway-core/src/engineering/quota_meter.rs)、[`src/engineering/service/admission.rs`](../../../ng-gateway-core/src/engineering/service/admission.rs)<br/>• [`src/southward/ingress/capacity.rs`](../../../ng-gateway-core/src/southward/ingress/capacity.rs)、[`src/southward/material_quota.rs`](../../../ng-gateway-core/src/southward/material_quota.rs)<br/>• [`src/northward/bus/capacity.rs`](../../../ng-gateway-core/src/northward/bus/capacity.rs)、[`src/northward/configuration/capacity.rs`](../../../ng-gateway-core/src/northward/configuration/capacity.rs)、[`src/northward/extension/capacity.rs`](../../../ng-gateway-core/src/northward/extension/capacity.rs)<br/>• [`src/network/ap_manager/journal.rs`](../../../ng-gateway-core/src/network/ap_manager/journal.rs) | **~3,400** | 1s 刷盘告警循环、启动配额对账机、各子域字节容量账本、北向在线热换队列双代次排空状态机、AP 256B 二进制恢复日记 |
| **旧契约 / 模型 / 组合根清理**（现网待撤除并整合至 `ng-gateway-web::dto` / `ng-gateway-types`） | • 删除旧 `ng-gateway-contracts/src/management/app_queue/`（整 crate 拆解收敛至 `ng-gateway-web::dto` 与 `ng-gateway-types`）<br/>• 领域样本模型删除 `RetainedBacking` 与 `retained_heap_bytes()`<br/>• [`ng-gateway-app/src/build.rs#L172-L188`](../../../ng-gateway-app/src/build.rs#L172-L188) 删 5 处 `bind_*_quota` 与 `confirm_quota_startup`<br/>• [`ng-gateway-bin/src/main.rs#L60-L103`](../../../ng-gateway-bin/src/main.rs#L60-L103) 删 `WorkerAllocator` 与 `ProcessMemory`/`RuntimeOwner` 包装 | ~950 | 配额视图契约、样本字节账本字段、组合根反向配额绑定、全局分配器拦截壳 |
| **本地第三方 Fork 脱钩（`[patch.crates-io]` 清理）** | 从 [Cargo.toml#L106-L155](../../../Cargo.toml#L106-L155) 移除并删除目录：`third-party/{tokio,triomphe,http_02,actix-http,actix-server,h2,flate2,sqlx-sqlite,futures-intrusive,sea-orm}`；剥离 `third-party/async-opcua-{client,server,core,types,nodes,crypto,codegen}` 中全部 `ng-gateway-runtime` 依赖与 `AdmittedClone` | **~573,000+**（三方 Fork 代码） | 彻底解除因 `ByteBudget` / `PreparedBlockingTask` / `AdmittedChannel` 引发的上游断链与 2026 RustSec CVE 债务 |

> **专职测试清理**：同步删除全仓 42 个专职测试文件（约 **10,633 LOC**，路径匹配 `*quota*`、`*alarm*`、`*allocation*`、`*admission*`、`*commissioning/storage/accounting*`），不再维护“验证 `ByteBudget::used_bytes() == control_bytes()` 精确到字节”的自证式脆弱单测。

---

### 1.2 SQLite 精确删除 8 张配额/告警表 + 6 张字节账本表 + 39 个触发器

#### A. 100% 删除的 8 张核心配额与告警表（来源：[installation/resource_quota.rs](../../../ng-gateway-repository/src/persistence/installation/resource_quota.rs#L8-L138)）

| # | 删除表名 | 附带删除的索引 / 种子 / 触发器 | 退役原因 |
| :-: | :--- | :--- | :--- |
| 1 | `resource_quota_change` | 唯一索引 `resource_quota_single_unresolved` | 废除 `gateway.toml` + SQLite 跨源 2PC 配额变更事务机 |
| 2 | `app_queue_quota_change` | 唯一索引 `(app_id, desired_revision)` | 修改 App 队列容量直接更新 `app` 表并毫秒级重启单 `AppActor` |
| 3 | `quota_alarm_rule` | 索引 `quota_alarm_rule_scope`、10 条默认规则种子、触发器 **`quota_alarm_seed_app_rules`** | 废除内置 SQLite 告警规则引擎，交由外部 Prometheus/Alertmanager |
| 4 | `quota_alarm_rule_event` | 索引 `quota_alarm_rule_event_parent`、触发器 **`quota_alarm_charge_app_rule_history`** | 随告警规则表永久消失 |
| 5 | `quota_alarm` | 索引 `quota_alarm_single_active`、`quota_alarm_listing`、`quota_alarm_rule_history`、触发器 **`quota_alarm_charge_app_history`** | 废除 SQLite 持久化资源告警，改由内存态水位跃迁日志 + Prometheus |
| 6 | `quota_alarm_event` | 索引 `quota_alarm_event_parent` | 随 `quota_alarm` 永久消失 |
| 7 | `quota_alarm_app_sample` | 索引 `quota_alarm_fresh_apps` | **1 秒周期全 `fsync` 写盘主凶（3,153 万次/年毁闪存）**，必须彻底销毁 |
| 8 | `quota_alarm_app_history_budget` | 单例初始行 `(1, 0, 0)` | 告警历史条数账本，随告警引擎永久消失 |

#### B. 同步拆除的 6 张伴生逻辑字节账本表 + 36 个字节记账触发器（合计清除 **39 个**触发器）

| 来源文件 | 精确删除表 / 冗余列 | 精确删除触发器清单 | 保留的安全与业务底线 |
| :--- | :--- | :--- | :--- |
| [`commissioning.sql#L364-L555`](../../../ng-gateway-repository/src/persistence/installation/commissioning.sql#L364-L555) | • 删表 **`commissioning_storage`**（9 列字节账本）<br/>• 删表 **`verification_storage`**<br/>• 删列 `verification_evidence.charge`、`verification_run.retained_bytes` | **26 个触发器**：`retain_commissioning_storage`、`account_commissioning_draft_{insert,update,delete}`、`account_commissioning_source_{insert,update,delete}`、`account_commissioning_iec61850_{insert,update,delete}`、`account_commissioning_intent_{insert,update,delete}`、`account_commissioning_preview_{insert,update,delete}`、`account_commissioning_comparison_{insert,update,delete}`、`account_commissioning_edit_{insert,update,delete}`、`account_channel_revision_insert`、`account_configuration_member_insert`、`account_configuration_change_insert`、`account_configuration_change_channel_insert` | 保留业务草稿与发布主表；体积由 `PRAGMA max_page_count` 物理封顶，过期草稿由每小时定时 `DELETE ... WHERE expires_ms < ? LIMIT 500` 清理 |
| [`installation/control.rs#L52-L465`](../../../ng-gateway-repository/src/persistence/installation/control.rs#L52-L465) | • 删表 **`control_operation_capacity`**<br/>• 删表 **`broker_ingress_usage`**<br/>• 删 `control_operation` 表 9 个冗余行内配额列：`max_footprints`, `max_binding_bytes`, `max_events`, `max_event_bytes`, `max_json_depth`, `max_json_nodes`, `max_request_bytes`, `retained_bytes`, `remaining_bytes`<br/>• 删 `control_operation_event.encoded_bytes`、`control_authority_event.encoded_bytes`、`broker_ingress.retained_bytes` | **6 个触发器**：`control_capacity_no_delete`、`control_operation_account_insert`、`control_operation_account_update`、`control_authority_event_account`、`broker_ingress_account`、`broker_ingress_release`；并简化 `control_event_guard` / `control_cancellation_guard` / `control_completion_guard` / `control_event_apply` 中对 `remaining_bytes`/`retained_bytes`/`max_event_bytes` 的字节算术子句 | **100% 保留物理控制工业安全核**：`phase_mask` 不可逆发前授权位、`indeterminate` 禁止重放人工核销、`control_operation_occupancy` 点位并发互斥约束、`control_authority` 审计链 |
| [`installation/engineering.rs#L10-L47`](../../../ng-gateway-repository/src/persistence/installation/engineering.rs#L10-L47) | • 删表 **`engineering_publication_capacity`**<br/>• 删表 **`engineering_asset_usage`**<br/>• 删列 `engineering_publication.charged_bytes` | **4 个触发器**：`engineering_publication_delete`、`retain_engineering_usage`、`register_engineering_usage`、`release_engineering_usage` | 保留 `engineering_asset` / `engineering_publication` 不可变溯源证据与外键完整性 |

---

### 1.3 HTTP 路由与 RBAC 权限清理清单

- **彻底删除 166+ 条 HTTP 路由**（来源：[system/mod.rs#L211-L238](../../../ng-gateway-web/src/api/boot/system/mod.rs#L211-L238)、[resource_quotas/mod.rs#L169-L238](../../../ng-gateway-web/src/api/boot/system/resource_quotas/mod.rs#L169-L238)、[alarms.rs#L27-L38](../../../ng-gateway-web/src/api/boot/system/resource_quotas/alarms.rs#L27-L38)）：
  - `GET /api/system/resource-quotas`（全局 32 域快照）
  - 32 个 `POLICY_SCOPES` × 5 条变更流路由（`/{scope}/catalog`、`/{scope}/previews`、`/{scope}/changes`、`/{scope}/changes/{id}`、`/{scope}/changes/by-request/{id}`，共 **160 条**）
  - `GET /api/system/resource-quotas/channels/{id}/retained-state`
  - `/api/system/resource-quotas/apps/{id}/delivery-queue/{catalog,previews,changes,changes/{id},changes/by-request/{id}}`
  - 6 条资源告警路由：`/alarms`、`/alarms/archived-apps`、`/alarm-rules`（GET/PUT）、`/alarms/{id}/acknowledgements`、`/alarms/{id}/events`、`/alarm-rules/{id}/events`
  - 旧 `GET /api/system/lifecycle` 路由并入统一的 **`GET /api/v1/system/health/resources`**（零兼容重定向）。
- **清理 RBAC 权限规则**（[system/mod.rs#L305-L348](../../../ng-gateway-web/src/api/boot/system/mod.rs#L305-L348)）：删除 `resource_quotas::register_policy_permissions` 调用与 `resource-quota:read` / `resource-quota:manage` / `resource-quota:audit` 全部权限声明；仅保留 `GET /api/v1/system/health/resources` 挂载 `SYSTEM_ADMIN` 或 `system:read`。
- **保持 `/metrics`、`/health/live`、`/health/ready` 根路径不变且无鉴权**，仅移除 [`metrics.rs#L19-L21`](../../../ng-gateway-web/src/api/public/metrics.rs#L19-L21) 上寄生的 `ingress::bind_output` 与 `ingress::capture_arrival` 准入中间件。

---

### 1.4 `gateway.toml` 退役的 142 个微配额键 vs 保留的 12 个直觉硬上限

#### A. 精确退役的 142 个微配额键分组清单（参照现网 [gateway.toml](../../../gateway.toml#L1-L362)）

| 原配置节 | 退役键数量 | 精确退役的配置键列表 | 下沉归宿 |
| :--- | ---: | :--- | :--- |
| `[general.runtime]` | 9 | `max_blocking_threads`, `cpu_threads`, `plugin_worker_threads`, `plugin_max_blocking_threads`, `max_plugin_runtimes`, `max_executor_threads`, `managed_bytes`, `storage_bytes`, `supervised_task_limit` | 14 内置驱动共享主 Runtime；外部插件独立进程；内存归 cgroup v2 + `memory_soft_limit_mb` |
| `[general.capabilities]` | 2 | `max_pending`, `max_pending_bytes` | 代码常量（并发 8） |
| `[general.commissioning]` | 9 | `max_drafts`, `max_sources`, `max_candidates`, `max_source_bytes`, `draft_ttl_secs`, `preview_ttl_secs`, `max_tasks`, `max_task_secs`, `max_task_bytes` | 固定 TTL（7 天/15 分）+ 定时清理 + `max_db_size_mb` |
| `[general.engineering]` | 25 | `max_jobs`, `max_cached_models`, `model_pool_bytes`, `max_input_bytes`, `max_model_bytes`, `request_timeout_ms`, `validator_timeout_ms`, `max_diagnostic_bytes`, `validator_heap_bytes`, `validator_address_space_bytes`, `max_assets`, `max_asset_bytes`, `max_preview_page`, `max_browse_bytes`, `max_comparison_items`, `max_comparison_bytes`, `max_comparison_work`, `max_source_work`, `max_source_bytes`, `max_mapping_points`, `max_mapping_bytes`, `max_publications`, `max_publication_bytes`, `prlimit_path`（仅留必要默认探测）, `asset_dir` 保留为路径项 | 全部下沉为压测验证的工程代码安全常量；XSD 子进程上限由硬件预设推导 |
| `[general.native_libraries]` | 4 | `max_images`, `max_image_bytes`, `max_total_bytes`, `max_concurrent_loads` | `cdylib` 退役，外部插件改走独立进程 + cgroup Scope |
| `[general.control]` + `[general.control.broker]` | 23 | `max_preflight`, `max_preflight_bytes`, `max_pending_bytes`, `max_request_bytes`, `max_operations`, `max_retained_bytes`, `max_event_bytes`, `max_json_depth`, `max_json_nodes`, `max_footprints`, `max_binding_bytes`, `default_timeout_ms`, `max_timeout_ms`, `persistence_retry_ms`, `persistence_max_attempts`, `registrations`, `registration_bytes`, `refusals`, `refusal_bytes`, `redeliveries`, `retention_ms`, `maximum_age_ms`, `future_skew_ms` | 仅保留 `control_max_pending` 暴露给运维，其余协议/安全边界常数内化为代码安全默认值 |
| `[general.revocation]` | 4 | `max_scopes`, `max_pending`, `max_pending_bytes`, `max_generations` | 代码常量 |
| `[general.southward]` | 14 | `ingress_max_sample_bytes`, `ingress_max_channel_bytes`, `ingress_max_state_bytes`, `ingress_max_pending_bytes`, `ethernet_capture_max_interfaces`, `ethernet_capture_max_bytes`, `ingress_retry_interval_ms`, `material_max_compiling`, `material_max_bytes`, `material_prepare_timeout_ms`, `configuration_max_pending`, `configuration_max_pending_bytes`, `start_timeout_ms`, `snapshot_gc_interval_ms`/`snapshot_gc_workers`/`max_devices_per_snapshot_tick`（合并为内部调度常数） | 点位槽位静态有界 + 变长值硬截断 64 KiB + 协议单帧硬上限 |
| `[general.northward]`（含 `app_configuration` & `extension_store`） | 15 | `events_max_pending`, `events_max_bytes`, `event_max_bytes`, `events_max_in_flight`, `event_max_depth`, `start_timeout_ms`, `app_configuration.{max_pending,max_request_bytes}`, `extension_store.{max_pending,max_bytes,max_request_bytes,max_result_bytes,max_keys,max_json_depth,request_timeout_ms}` | 仅保留 `northward_queue_capacity` 默认值（单 App 可覆写）；其余内化 |
| `[general.collector.retry_policy]` | 6 | `max_attempts`, `initial_interval_ms`, `max_interval_ms`, `randomization_factor`, `multiplier`, `max_elapsed_time_ms` | 下沉为通道级或内置默认退避策略（3 次 / 1s–30s / ±20% 抖动） |
| `[web]` + `[web.authentication]` + 隐式 UI/TLS/模板配额 | 24 | `workers`, `worker_max_blocking_threads`, `max_pending`, `max_crypto_workers`, `request_timeout_ms`, `login_burst`, `login_refill_ms`, `login_account_burst`, `login_account_refill_ms`, `max_login_accounts`, `max_sessions`, `max_sessions_per_user`, `max_policy_entries`, `max_policy_bytes`, `max_ws_messages_per_second`, `max_ws_tickets`, `max_ws_tickets_per_session`, `ws_ticket_ttl_ms`, `max_ws_connections`, `max_ws_connections_per_session`, `max_ws_subscriptions`, `max_ws_snapshot_entries`, `max_ws_frame_bytes`, `max_ws_batch_bytes`, `ws_ack_timeout_ms`（保留 `allowed_ws_origins` 作为安全白名单项） | 由 `axum`/`tower-http`/`governor` 标准安全默认 + 硬件预设统一管理，仅暴露 `max_http_connections` 与 `max_http_body_mb` |
| `[db.sqlite.writer]` | 7 | `max_commands`, `max_bytes`, `max_work`, `completion_commands`, `completion_bytes`, `completion_work`, `recovery_batch` | 简化为高/低优双固定容量 `mpsc` 通道（代码常量 256 / 1024） |
| **退役合计** | **142 键** | — | 全部从 `gateway.toml` 与配置结构体永久移除 |

#### B. 保留的 12 个直觉运维硬上限 + 3 档硬件预设完整 `gateway.toml` 示例

> **配置铁律**：所有未显式填写的限额键均自动继承 `limits.profile`（`constrained` / `standard` / `high`）的推荐值；环境变量 `NG__LIMITS__*` 可按需覆写任意单键。以下 12 个旋钮构成了全网关唯一面向运维人员暴露的资源与生命周期硬上限清单：

```toml
# ============================================================================
# NG Gateway 精简生产配置（12 个直觉运维护栏 + 3 档硬件预设）
# ============================================================================
[general]
runtime_dir = "."
# [1/12] 启动硬死线（OS 独立线程看门狗，超时 exit 70）
startup_timeout_ms = 60000
# [2/12] 停机硬死线（OS 独立线程看门狗，不可续期，超时 exit 71）
shutdown_timeout_ms = 60000
# [3/12] Tokio 主工作线程数（0 = 自动匹配物理核数，受 profile 上限约束）
worker_threads = 0

[limits]
# [4/12] 硬件预设画像："constrained" (512MB-1GB/8GB eMMC) | "standard" (2-4GB/RK3588) | "high" (8GB+ 变电站)
# 下列 8 个硬上限若省略或设为 0，均自动取该预设档位的生产推荐值。
profile = "standard"

# [5/12] 物理内存软水位基线（MiB）；运行在 cgroup v2 下自动取 min(此值, cgroup MemoryHigh)
#        75% 触发 Warning 熔断（拒批量导入/诊断包），90% 触发 Critical 熔断（jemalloc purge + 暂停新连接）
memory_soft_limit_mb = 768

# [6/12] SQLite 物理体积硬顶（MiB），直接映射 PRAGMA max_page_count（按 4 KiB 页换算）
max_db_size_mb = 512

# [7/12] HTTP/HTTPS 同时活跃 TCP 连接硬上限
max_http_connections = 256

# [8/12] 普通管理 API 请求体大小硬上限（MiB）；导入/固件/插件上传端点固定为 profile 级上限（默认 64 MiB）
max_http_body_mb = 2

# [9/12] 单设备单轮采集超时（毫秒）
collection_timeout_ms = 30000

# [10/12] 单南向通道最大并发采集槽位数（Semaphore）
max_concurrent_collections = 64

# [11/12] 全网关物理控制最大并发在途操作数（Semaphore）
control_max_pending = 64

# [12/12] 北向 App 默认有界投递队列容量（条数；单 App 可在自身配置覆写，修改后毫秒级重启该 App 生效）
northward_queue_capacity = 4096

# --- 以下为普通业务/连接配置（非资源配额旋钮） ---
[web]
host = "0.0.0.0"
port = 8978                    # 全平台统一 HTTP 默认端口；开启 TLS 后默认关闭明文监听
router_prefix = "/api"

[web.ui]
enabled = true
mode = "embedded"              # embedded | filesystem

[web.tls]
mode = "provided"              # disabled | provided | managed
port = 8979                    # 全平台统一 HTTPS 默认端口
allow_plaintext_http = false   # 开启 TLS 后默认关闭 8978 明文 HTTP
certificate = "./certs/cert.pem"
private_key = "./certs/key.pem"

[web.jwt]
ttl_seconds = 3600
issuer = "ng-gateway"
audience = "ng-gateway-console"

[web.authentication]
allowed_ws_origins = []        # 同源默认允许；反向代理场景列出精确源

[db.sqlite]
path = "ng-gateway.db"
busy_timeout_ms = 5000
max_read_connections = 4

[logging.output]
format = "text"                # text | json
include_span_fields = true

[logging.output.file]
enabled = true
dir = "./logs"
max_days = 7
max_total_size_mb = 512        # 默认由 profile 推导，可显式覆盖
```

---

### 1.5 前端精确删除清单与菜单/路由种子清理（合计清除 15,202 LOC）

| 清理类别 | 精确路径 | 操作动作 |
| :--- | :--- | :--- |
| **配额控制台页面目录（18 文件）** | [`ng-gateway-ui/apps/web-antd/src/views/maintenance/resource-quotas/`](../../../ng-gateway-ui/apps/web-antd/src/views/maintenance/resource-quotas/index.vue)（含 `index.vue`、`recovery.vue` 及 `modules/` 下全部 16 文件：`presentation.ts`、`process-lifecycle.vue`、`quota-alarms.vue`、`quota-app-delivery.vue`、`quota-app-queue-editor.vue`、`quota-archived-app-history.vue`、`quota-channel-state.vue`、`quota-diagnostics.vue`、`quota-edit-drawer.vue`、`quota-overview.vue`、`quota-policy-table.vue`、`quota-resource-directory.vue`、`quota-scope-picker.vue`、`use-quota-console.ts`、`use-quota-scope-selection.ts`、`use-workbook-quota-fields.ts`） | **整目录永久删除** |
| **API 客户端与单测** | • [`ng-gateway-ui/apps/web-antd/src/api/core/resource-quota.ts`](../../../ng-gateway-ui/apps/web-antd/src/api/core/resource-quota.ts)（1,075 行）<br/>• [`ng-gateway-ui/apps/web-antd/src/api/core/resource-alarms.ts`](../../../ng-gateway-ui/apps/web-antd/src/api/core/resource-alarms.ts)<br/>• 对应全部 `*.test.ts`（含 2,858 行 `index.test.ts`） | **永久删除**；新增精简 `api/core/system-health.ts`（~90 行） |
| **核心静态路由与恢复模式守卫** | • [`ng-gateway-ui/apps/web-antd/src/router/routes/core.ts#L11-L79`](../../../ng-gateway-ui/apps/web-antd/src/router/routes/core.ts#L11-L79)：删除 `RESOURCE_QUOTAS_PATH`、`RESOURCE_QUOTA_RECOVERY_PATH` 及 `MaintenanceResourceQuotaRecovery` 路由<br/>• [`ng-gateway-ui/apps/web-antd/src/router/guard.ts#L57-L162`](../../../ng-gateway-ui/apps/web-antd/src/router/guard.ts#L57-L162)：删除对 `/maintenance/resource-quotas/recovery` 的放行分支与 `429` 自动重定向拦截 | **精准清理** |
| **北向 App 表单解耦** | [`ng-gateway-ui/apps/web-antd/src/views/northward/app/modules/widgets/form.vue#L504-L515`](../../../ng-gateway-ui/apps/web-antd/src/views/northward/app/modules/widgets/form.vue#L504-L515)：删除引导用户去配额页修改队列的 `Alert`（`$t('page.maintenance.resourceQuotas.apps.editor.appFormNote')`），**恢复在编辑态直接修改 `QueuePolicyForm` 的队列容量与满队列策略**（保存后后端毫秒级重启该单 App 生效） | **解耦并还原直觉交互** |
| **多语言字典** | `ng-gateway-ui/apps/web-antd/src/locales/langs/{zh-CN,en-US}/page.json`：删除整个 `page.maintenance.resourceQuotas` 命名空间，新增精简 `page.maintenance.systemHealth` 字典 | **全量替换** |
| **后端数据库菜单种子** | [`ng-gateway-repository/src/persistence/installation/tables/menu.rs#L418-L430`](../../../ng-gateway-repository/src/persistence/installation/tables/menu.rs#L418-L430)：将 `MenuSeed { id: 20 }` 从 `资源配额`（`/maintenance/resource-quotas` → `/maintenance/resource-quotas/index`）原地替换为 **`系统健康`**（`path: "/maintenance/system-health"`、`component: "/maintenance/system-health/index"`、`title: "page.maintenance.systemHealth.title"`、`icon: "mdi:heart-pulse"`） | **原地替换为只读健康面板入口** |
| **嵌入式静态产物清理** | 重新构建并清理 `ng-gateway-web/ui-dist/objects/` 中的旧 `quota-alarms.*` / `resource-quota.*` chunk 产物 | **随重新构建自动清空** |

---

## 2. 第二档：五层正交物理防护详细配置蓝图

彻底退役 7.4 万行应用层微字节记账后，网关的资源保护**不仅不会变弱，反而从“看不到真实 RSS 与磁盘的纸面账本”升级为“五层正交、逐层封顶的物理纵深防线”**：

```mermaid
flowchart TB
    Req["外部流量 / 协议报文 / 文件上传"] --> L1
    subgraph L1["第 1 层：入口边界硬限制 (axum 0.8 + tower-http + governor + 协议解码器)"]
        L1A["HTTP: RequestBodyLimitLayer (2M/64M) + ConcurrencyLimitLayer (64) + TimeoutLayer (30s)"]
        L1B["认证防爆破: (client_ip, username) 双键 governor 令牌桶 + LRU 上限 4096"]
        L1C["解压/导入: Read::take(max+1) 防 Zip Bomb + 重型导入 Semaphore(4)"]
        L1D["工业协议: 帧头长度硬截断 + OPC UA 官方 DecodingOptions"]
    end

    L1 --> L2
    subgraph L2["第 2 层：数据面自然背压 (零三重内存账本 / 零在线热换状态机)"]
        L2A["南向采集: 每通道 Semaphore(max_concurrent_collections) + 静态槽位 SoA + 变长值 64KiB 硬截断"]
        L2B["北向投递: 每 App 独立有界队列 (默认 4096) + LatestOverwrite/DropOldest + 改容量重启单 App"]
        L2C["物理控制: Semaphore(control_max_pending) + 独立控制流免受遥测 HOL 阻塞"]
    end

    L2 --> L3
    subgraph L3["第 3 层：持久化存储护栏 (官方 sqlx-sqlite + sea-orm + PRAGMA 硬顶)"]
        L3A["PRAGMA journal_mode=WAL + synchronous=FULL (控制断电零丢失)"]
        L3B["PRAGMA max_page_count (磁盘物理硬顶) + cache_size (-4000) + mmap_size=0"]
        L3C["零 1s 刷盘告警循环 + 低频每小时 LIMIT 500 TTL 清理 + incremental_vacuum(100)"]
    end

    subgraph L4["第 4 层：OS 与分配器硬兜底 + 两级物理 RSS 软熔断"]
        L4A["systemd cgroups v2: MemoryHigh / MemoryMax / MemorySwapMax=0 / TasksMax / Delegate=memory cpu pids"]
        L4B["tikv-jemallocator: background_thread:true, dirty_decay_ms:1000, muzzy_decay_ms:0"]
        L4C["PhysicalMemoryGuard (每 5s 读 cgroup + jemalloc):\n75% Warning 拒重型导入/诊断包 | 90% Critical purge + 暂停新连接保采集与控制"]
    end

    subgraph L5["第 5 层：3 档硬件预设画像 (constrained / standard / high)"]
        L5A["统一衍生 12 运维硬上限、systemd cgroup、SQLite 缓存与外部插件内存上限"]
    end

    L4C -. "75% 拒重型导入 / 90% 暂停新连接" .-> L1
    L4C -. "90% 激活北向遥测积极丢旧" .-> L2
    L5 -. "启动统一注入物理边界" .-> L1
    L5 -. "启动统一注入物理边界" .-> L2
    L5 -. "启动统一注入物理边界" .-> L3
    L5 -. "启动统一注入物理边界" .-> L4
```

---

### 2.1 第 1 层（入口边界）：`axum 0.8` + `tower-http` + `governor` + 解压与协议硬限

彻底移除 `third-party/{actix-http,h2,http_02,flate2}` 4 个本地 Fork 与 4,839 行 `web/ingress/`，全面采用上游 **`axum 0.8` + `hyper 1.x` + `tower 0.5` + `tower-http 0.6.11` + `governor 0.10.4` + `tower_governor 0.8.0`** 标准组件栈。

#### 1. HTTP 路由分层中间件装配（Rust 落地蓝图）

```rust
use axum::{
    extract::DefaultBodyLimit,
    http::{header, StatusCode},
    middleware,
    routing::{get, post},
    Router,
};
use std::{sync::Arc, time::Duration};
use tokio::sync::Semaphore;
use tower::{limit::ConcurrencyLimitLayer, ServiceBuilder};
use tower_http::{
    compression::CompressionLayer,
    limit::RequestBodyLimitLayer,
    timeout::TimeoutLayer,
};

/// Build the Axum router with orthogonal ingress hard caps replacing legacy `web/ingress/`.
pub fn build_http_router(state: Arc<AppState>, profile: &ResolvedLimits) -> Router {
    let normal_body_bytes = profile.max_http_body_mb * 1024 * 1024;
    let upload_body_bytes = profile.max_upload_mb * 1024 * 1024;
    let heavy_op_sem = Arc::new(Semaphore::new(profile.heavy_op_concurrency));

    // Public zero-auth operational probes & Prometheus endpoint:
    // MUST remain at root path, same port, unauthenticated, and exempt from soft-circuit-breaker denial.
    let public_ops = Router::new()
        .route("/health/live", get(health_live))
        .route("/health/ready", get(health_ready))
        .route("/metrics", get(prometheus_metrics))
        .layer(CompressionLayer::new())
        .layer(TimeoutLayer::new(Duration::from_secs(10)));

    // Heavy upload/import/diagnostic routes: isolated body cap (64 MiB), dedicated Semaphore(4),
    // and rejected immediately when physical memory pressure >= Level 1 (Warning, 75%).
    let heavy_routes = Router::new()
        .route("/api/v1/drivers/probe", post(probe_driver))
        .route("/api/v1/plugins/probe", post(probe_plugin))
        .route("/api/v1/system/support-bundle", post(export_support_bundle))
        .route("/api/v1/channels/{id}/import/device-points/commit", post(import_device_points))
        .route("/api/v1/system/settings/logging-files/download", post(download_logs))
        .layer(DefaultBodyLimit::disable())
        .layer(RequestBodyLimitLayer::new(upload_body_bytes))
        .layer(TimeoutLayer::new(Duration::from_secs(120)))
        .layer(middleware::from_fn_with_state(
            (Arc::clone(&state.memory_guard), heavy_op_sem),
            guard_heavy_operation,
        ));

    // Standard authenticated management API: 2 MiB body cap, 30s timeout, global concurrency cap.
    let standard_api = Router::new()
        .route("/api/v1/system/health/resources", get(system_health_resources))
        // ... standard CRUD / control / channel / app routes ...
        .layer(DefaultBodyLimit::disable())
        .layer(RequestBodyLimitLayer::new(normal_body_bytes))
        .layer(TimeoutLayer::new(Duration::from_secs(30)));

    // Critical control-cancel/query and health-resources stay reachable even at Level 2 (90%).
    Router::new()
        .merge(public_ops)
        .merge(heavy_routes)
        .merge(standard_api)
        .layer(
            ServiceBuilder::new()
                .layer(ConcurrencyLimitLayer::new(profile.http_concurrency_limit))
                .layer(middleware::from_fn_with_state(
                    Arc::clone(&state),
                    require_ready_and_pressure_gate,
                )),
        )
        .with_state(state)
}
```

#### 2. 连接级、认证防爆破、WebSocket 与解压/协议单帧硬限清单

- **TCP / HTTP/2 传输层硬限**（`hyper-util` + `tokio::net::TcpListener` 接入环）：
  - 活跃连接总数由 `Arc<Semaphore>`（`limits.max_http_connections`，默认 256）控制，在 `accept()` 后立即 `try_acquire_owned()`，满则直接关闭新连接；
  - `hyper` 配置 `http1_header_read_timeout(Duration::from_secs(10))`（彻底防御 Slowloris 慢速请求头攻击）、`http2_max_concurrent_streams(64)`、`http2_initial_stream_window_size(1 MiB)`、`http2_max_frame_size(16 KiB)`。
- **认证防爆破限流（`governor` 双键令牌桶）**：
  - 使用 `governor::RateLimiter::keyed` 搭配 **`(IpAddr, String)` 双键（客户端 IP + 归一化用户名）**，容量 `burst = 10`、补充速率 `1 token / 6s`，底层键值表限制最大 4,096 条并定期 `retain_recent()` + `shrink_to_fit()`，彻底根治现网仅按 `username` 限流导致外部攻击者单包/30s 永久锁死管理员账号的安全漏洞。
- **WebSocket 实时数据流硬限**：
  - 全局活跃连接 `Semaphore`（由硬件预设推导：`constrained=32` / `standard=128` / `high=256`）；
  - 单入站帧硬上限 `64 KiB`（`axum::extract::ws::WebSocketUpgrade::max_frame_size(64 * 1024)`）；
  - 每连接独立有界发送通道 `mpsc::channel(64)`，`try_send` 连续满溢即判定慢客户端并主动关闭该 WS 连接，严禁慢浏览器拖垮网关内存。
- **解压防 Zip Bomb 零 Fork 安全原语**：
  ```rust
  use std::io::{Error as IoError, ErrorKind as StdErrorKind, Read, Result as StdResult};

  /// Safely copy from any compressed stream (gzip/zstd/zip entry) while enforcing an exact
  /// decompressed byte ceiling to prevent Zip Bomb memory or disk exhaustion.
  pub fn read_bounded_decompressed(
      reader: impl Read,
      max_bytes: u64,
      sink: &mut impl std::io::Write,
  ) -> StdResult<u64> {
      let mut limited = reader.take(max_bytes.saturating_add(1));
      let written = std::io::copy(&mut limited, sink)?;
      if written > max_bytes {
          return Err(IoError::new(
              StdErrorKind::InvalidData,
              format!("decompressed payload exceeded hard ceiling of {max_bytes} bytes"),
          ));
      }
      Ok(written)
  }
  ```
- **南向/北向协议单帧解码硬上限表**（全部在读帧头长度字段后、堆分配前硬拦截）：

| 协议 | 硬上限机制 | 生产默认上限 |
| :--- | :--- | :--- |
| **Modbus TCP / RTU** | MBAP `length` 校验 | `260 B`（标准 PDU 253B + 7B MBAP） |
| **Siemens S7** | TPKT 长度字段校验 | `64 KiB`（规范 PDU 通常 ≤ 960B） |
| **IEC 60870-5-104** | APCI `length` 字段校验 | `255 B`（IEC 104 规范最大 APDU 253B + 2B） |
| **IEC 61850 MMS / GOOSE** | TPKT/ASN.1 BER 长度校验；以太网帧上限 | MMS `256 KiB`；GOOSE 单帧 `1,522 B`（含 VLAN） |
| **OPC UA（Client & Server）** | 官方 `DecodingOptions`（彻底剥离 `ByteBudget` 入侵） | `max_message_size = 16 MiB`, `max_chunk_count = 64`, `max_array_length = 65535`, `max_string_length = 65536`, `max_byte_string_length = 1 MiB` |
| **DL/T 645 / CJ/T 188** | 帧数据域 `L` 校验 | `256 B` |
| **外部 gRPC-UDS 插件** | `tonic` `max_decoding_message_size` | `8 MiB`（单微批 1,024 点仅 ~20 KiB，留足 400x 余量） |

---

### 2.2 第 2 层（数据面背压）：固定槽位 + 有界队列 + 毫秒级重启单 `AppActor`

彻底删除 `RetainedStateQuotaOwner`、`ChannelRetainedBudget`、`EventCapacity` 及复杂的北向在线热换队列双代次排空状态机，代之以**结构天然有界**的两条极简规则：

1. **南向采集并发与状态天然有界**：
   - **采集并发**：每通道维护 1 个 `Arc<tokio::sync::Semaphore>`（容量 = `min(driver_declared_concurrency, limits.max_concurrent_collections)`，串口通道天然为 `1`）；
   - **最新态内存有界**：[`ChannelStateStore`](../../../ng-gateway-core/src/southward/state/mod.rs) 按已配置点位构建静态 `local_slot: u32` 数组（10 万标量点常驻内存仅 **~5–6 MiB**）；对 `String` / `Binary` 变长点位在解码入口硬截断或拒收（上限 `64 KiB`），无需任何运行期动态 `ByteBudget` 扣减。
2. **北向固定容量有界队列与背压策略**：
   - 每个北向 `AppActor` 独占 1 条固定容量有界通道（遥测与事件分离；默认容量 `limits.northward_queue_capacity = 4096`，单 App 持久化配置可按需覆盖）：
     - **遥测最新态覆盖/丢旧保新（默认 `DropOldest` / `LatestOverwrite`）**：使用固定容量 `VecDeque<NorthwardBatch>`（外包轻量 `parking_lot::Mutex` + `tokio::sync::Notify`，零锁竞争微批交换），当 `len == capacity` 时弹出最旧批次并原子递增 `ng_gateway_northward_dropped_total{app_id, reason="queue_full"}`；在 Level 2 物理内存熔断期间自动将低优先级遥测有效容量收缩至 25%，优先保内存；
     - **平台下行控制指令**：独立小容量有界 `mpsc::channel(256)`，队满立即返回上游明确错误，绝不与高吞吐遥测互相阻塞；
   - **修改队列容量生效机制（彻底拆除在线热换状态机）**：
     - 运维在 `App` 编辑页修改 `queue_capacity` 或 `overflow_policy` 后，后端直接将新参数落入 SQLite `app` 表，随后调用 `NorthwardManager::restart_app(app_id)`——取消旧 `AppActor` 的 `child_token`、排空并销毁旧队列、以新容量新建有界队列并启动新 `AppActor`；
     - 单个 `AppActor` 重启耗时 **< 10–50 ms**，完全消除现网 [bus/capacity.rs](../../../ng-gateway-core/src/northward/bus/capacity.rs) 与 [app/queue_quota.rs](../../../ng-gateway-repository/src/app/queue_quota.rs) 超过 1,000 行的双代次队列热换、对账与跨代次计数状态机！

---

### 2.3 第 3 层（持久化护栏）：SQLite 物理 PRAGMA 硬顶与零高频写盘

回归上游官方 `sea-orm` + `sqlx-sqlite`（卸载 `third-party/{sqlx-sqlite,futures-intrusive,sea-orm}`），在 [`ng-gateway-storage/src/sql/sqlite.rs`](../../../ng-gateway-storage/src/sql/sqlite.rs#L112-L163) 的 `after_connect` 回调中对**每一条物理连接**强一致施加以下 PRAGMA 护栏：

```sql
-- 1. 工业断电零丢失 + 读写并发不互斥 + 顺序写大幅降低 eMMC 擦写放大
PRAGMA journal_mode = WAL;
PRAGMA synchronous = FULL;            -- 物理控制授权位提交必须保证断电不丢
PRAGMA wal_autocheckpoint = 1000;     -- 每积累 1000 页 (~4 MiB) 自动增量 checkpoint

-- 2. 物理体积与 C 堆内存硬封顶（彻底取代 39 个逻辑字节账本触发器！）
PRAGMA foreign_keys = ON;
PRAGMA page_size = 4096;
PRAGMA max_page_count = 131072;       -- = limits.max_db_size_mb * 256（512 MiB 硬顶，触顶返 SQLITE_FULL）
PRAGMA cache_size = -4000;            -- 严格限制每连接 SQLite 页缓存 <= 4 MiB（由 profile 决定）
PRAGMA mmap_size = 0;                 -- 禁止隐式 mmap 造成虚拟地址空间与 page cache 不可控
PRAGMA temp_store = FILE;             -- 临时排序不挤占进程受限物理内存（位于受限私有 tmp）
PRAGMA auto_vacuum = INCREMENTAL;     -- 支持按需低开销回收空闲页，避免全库 VACUUM 锁库伤闪存
PRAGMA busy_timeout = 5000;           -- 5 秒写锁等待容错
```

- **极简写通道架构**：保留单写连接池 `max_connections(1)` + 读连接池 `max_connections(max_read_connections)`；写串行化器从现网 4 级队列 + 7 限额 + `WriteAdmission` 简化为 **2 条标准有界 `tokio::sync::mpsc`**：
  - 高优队列（容量 `256`）：物理控制 `ControlSendPhase` 授权落盘、配置发布、认证吊销；
  - 普通队列（容量 `1024`）：草稿编辑、审计归档、低频维护清理；
  - `select! { biased; high => ..., low => ... }` 保证物理控制写操作绝不被普通维护写阻塞，全实现 **< 120 LOC**。
- **低频有界清理（零每秒刷盘）**：
  - 彻底删除 1 秒周期的 `QuotaAlarmMonitor`；
  - 后台维护任务仅每 **1 小时**执行一次有界批量过期清理：`DELETE FROM ... WHERE expires_ms < ?1 LIMIT 500`（永远排除 `control_operation` 中未终结与 `indeterminate` 记录）+ `PRAGMA incremental_vacuum(100)`；
  - 若 SQLite 返回 `SQLITE_FULL`（触达 `max_page_count`），记录结构化 `ERROR` 日志、更新 Prometheus 指标 `ng_gateway_sqlite_full_errors_total` 并拒绝新的非关键草稿写入，同时保留紧急维护清理入口。

---

### 2.4 第 4 层（OS 与分配器硬兜底 + 两级物理 RSS 软熔断器）

#### 1. 完整生产 `systemd` 单元配置（`deploy/linux/systemd/ng-gateway.service`）

对比现网裸奔单元（[`ng-gateway.service#L1-L48`](../../../deploy/linux/systemd/ng-gateway.service#L1-L48)），新单元强制启用 cgroups v2 物理硬围栏与子树委派（`standard` 预设示例，打包脚本按硬件档位生成对应 drop-in）：

```ini
[Unit]
Description=NG Gateway (Industrial IoT Edge Gateway)
After=network-online.target ng-gateway-installation.service
Requires=ng-gateway-installation.service
Wants=network-online.target
StartLimitIntervalSec=120s
StartLimitBurst=5

[Service]
Type=notify
NotifyAccess=main
WatchdogSec=30s
TimeoutStartSec=90s
TimeoutStopSec=90s

# 非特权运行（仅需 CAP_NET_RAW 的外部插件走独立授权模板单元）
User=ng-gateway
Group=ng-gateway
SupplementaryGroups=dialout
UMask=0077

EnvironmentFile=-/etc/ng-gateway/env
# jemalloc 生产强制衰减参数（与编译期 _rjem_malloc_conf 双保险）
Environment="MALLOC_CONF=background_thread:true,dirty_decay_ms:1000,muzzy_decay_ms:0,narenas:4"

WorkingDirectory=/var/lib/ng-gateway
RuntimeDirectory=ng-gateway
RuntimeDirectoryMode=0700

ExecStartPre=/usr/bin/test -f /var/lib/ng-gateway/config/gateway.toml
ExecStartPre=/usr/bin/test ! -L /var/lib/ng-gateway/config/gateway.toml
ExecStart=/opt/ng-gateway/bin/ng-gateway-bin --config /var/lib/ng-gateway/config/gateway.toml
Restart=on-failure
RestartSec=2s

# ============================================================================
# cgroups v2 物理资源硬围栏（standard 2-4GB 预设；与第 2.5 节三档预设表 100% 对齐）
# 可由 /etc/systemd/system/ng-gateway.service.d/profile.conf 按档位覆写：
#   constrained: MemoryHigh=320M / MemoryMax=448M  / TasksMax=128
#   standard   : MemoryHigh=768M / MemoryMax=1024M / TasksMax=256
#   high       : MemoryHigh=3072M / MemoryMax=4096M / TasksMax=512
# ============================================================================
MemoryAccounting=true
CPUAccounting=true
TasksAccounting=true
MemoryHigh=768M                # 软顶：触发内核积极页面回收，并与应用内 PhysicalMemoryGuard 联动
MemoryMax=1024M                # 硬顶：绝对红线，防止单进程拖垮工控机 OS 及相邻业务
MemorySwapMax=0                # 严禁静默 Swap 导致实时采集与看门狗抖动假死
OOMPolicy=kill                 # 触顶干脆终止交由 Restart=on-failure 2s 洁净拉起
TasksMax=256                   # 硬限制线程与子进程总数，防线程泄漏风暴
LimitNOFILE=65535              # 支撑高并发 TCP/串口/UDS FD
# 仅委派所需 3 类控制器，允许非 root 主进程将自身迁入 host/ 后为外部插件创建 plugin-<id>/ 子 cgroup
Delegate=memory cpu pids
# 严禁设置 ProtectControlGroups=true！（与 Delegate= 直接互斥，会将 /sys/fs/cgroup 只读挂载导致 EROFS）

# 进程组收敛与系统加固（精确最小可写路径，严格隔离 /var/lib/ng-gateway/ap 与只读 config/）
KillMode=control-group
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
ProtectKernelTunables=true
ProtectKernelModules=true
RestrictSUIDSGID=true
LockPersonality=true
ReadOnlyPaths=/var/lib/ng-gateway/config /etc/ng-gateway/trusted-keys
ReadWritePaths=/var/lib/ng-gateway/data /var/lib/ng-gateway/logs /var/lib/ng-gateway/certs /var/lib/ng-gateway/pki /var/lib/ng-gateway/secrets /var/lib/ng-gateway/plugins /var/lib/ng-gateway/drivers/custom /run/ng-gateway

[Install]
WantedBy=multi-user.target
```

> [!IMPORTANT]
> **Linux cgroup v2 “No Internal Processes Rule” 启动期叶节点自迁移协议（兼容 systemd 249–257+ / Debian 12 / Ubuntu 22.04）**：
> - 依据 Linux 内核 `cgroups(7)` 铁律，任何非根 cgroup **不能同时**在自身的 `cgroup.procs` 持有活跃进程、又向 `cgroup.subtree_control` 写入 `+memory +cpu +pids`（否则内核必返 `-EBUSY`，跳过写 `subtree_control` 则子目录无 `memory.max` 必返 `ENOENT`）；且 `DelegateSubgroup=` 需 systemd >= 254，在 Debian 12 (systemd 252) 与 Ubuntu 22.04 (systemd 249) 上无效。
> - 因此 **`ng-gateway-bin` 必须在 `main()` 启动极早期（构建 Tokio 多线程 Runtime 之前，单线程阶段）**执行确定性叶节点自迁移：
>   1. 读取 `/proc/self/cgroup` 解析 unified v2 相对路径（`0::<rel_path>`），拼接服务 cgroup 根 `<svc_cg> = /sys/fs/cgroup<rel_path>`；
>   2. 若当前不位于 `host` 叶节点，创建 `<svc_cg>/host/` 并将 `std::process::id()` 写入 **`<svc_cg>/host/cgroup.procs`**（此时 `<svc_cg>/cgroup.procs` 清空，严格满足 No Internal Processes Rule）；
>   3. 读取 `<svc_cg>/cgroup.controllers`，取与 `["memory", "cpu", "pids"]` 的交集写入 `<svc_cg>/cgroup.subtree_control`（`"+memory +cpu +pids"`）；
>   4. 后续拉起每个外部 gRPC-UDS 插件时，创建兄弟叶节点 `<svc_cg>/plugin-<id>/`、写入 `memory.max`/`memory.high`/`memory.swap.max`/`cpu.max`/`pids.max`，并在子进程入组后再 `exec`；非 systemd 或容器无写权限时记录一条 `INFO` 降级日志并回落至 `rlimit` + RSS 看门狗，绝不阻断启动！
> - **附带收益**：主进程位于 `<svc_cg>/host/`、外部插件位于兄弟叶节点 `<svc_cg>/plugin-<id>/` 后，`PhysicalMemoryGuard` 读取 `<svc_cg>/host/memory.current` 即可精确监控主网关自身内存，彻底避免外部插件内存抖动误触发主进程全局软熔断！

#### 2. 完整 Kubernetes Helm 资源硬边界（`deploy/helm/ng-gateway/values.yaml`）

替换现网被注释掉的空块（[`values.yaml#L78-L81`](../../../deploy/helm/ng-gateway/values.yaml#L78-L81)），按 `standard` 预设默认开启物理 limits 与非 root 加固：

```yaml
gateway:
  securityContext:
    allowPrivilegeEscalation: false
    runAsNonRoot: true
    runAsUser: 1000
    runAsGroup: 1000
    capabilities:
      drop: ["ALL"]
  # 默认启用 standard 档资源边界（不再注释为空！）
  resources:
    requests:
      cpu: 500m
      memory: 256Mi
    limits:
      cpu: 2000m
      memory: 1024Mi          # 对齐 cgroup v2 memory.max，网关自动检测并推导 soft_limit = 768 MiB
  env:
    - name: MALLOC_CONF
      value: "background_thread:true,dirty_decay_ms:1000,muzzy_decay_ms:0,narenas:4"
    - name: NG__LIMITS__PROFILE
      value: "standard"
  # 探针直连根路径公开接口，无鉴权且免受业务限流干扰
  startupProbe:
    httpGet: { path: /health/ready, port: http }
    periodSeconds: 5
    failureThreshold: 24
  livenessProbe:
    httpGet: { path: /health/live, port: http }
    periodSeconds: 10
    timeoutSeconds: 3
    failureThreshold: 3
  readinessProbe:
    httpGet: { path: /health/ready, port: http }
    periodSeconds: 5
    timeoutSeconds: 3
    failureThreshold: 3
```

#### 3. `tikv-jemallocator` 调优、移除 `WorkerAllocator` 与 `tikv-jemalloc-ctl` 真实堆监测

- **彻底删除 `WorkerAllocator`**：在 [`ng-gateway-bin/src/main.rs`](../../../ng-gateway-bin/src/main.rs#L52-L64) 中移除全局分配器拦截包装，恢复零额外原子指令开销的纯净全局分配器；同时编译期嵌入默认 `MALLOC_CONF`，确保裸二进制运行也享受 1 秒脏页主动归还（XSD 短命子进程直接由父进程施加 `prlimit`/`setrlimit(RLIMIT_AS)` + 子 cgroup `memory.max = 256M` 硬隔离）：

```rust
#[cfg(target_os = "linux")]
use tikv_jemallocator::Jemalloc;

#[cfg(target_os = "linux")]
#[global_allocator]
static GLOBAL: Jemalloc = Jemalloc;

#[cfg(not(target_os = "linux"))]
#[global_allocator]
static GLOBAL: std::alloc::System = std::alloc::System;

/// Compile-time jemalloc tuning on Linux:
/// - `background_thread:true`: asynchronous background dirty page purging without stalling worker threads.
/// - `dirty_decay_ms:1000,muzzy_decay_ms:0`: return freed pages to OS within 1s after burst allocations.
/// - `narenas:4`: cap arena fragmentation on multi-core industrial boxes.
#[cfg(target_os = "linux")]
#[allow(non_upper_case_globals)]
#[unsafe(export_name = "malloc_conf")]
pub static malloc_conf: &[u8] = b"background_thread:true,dirty_decay_ms:1000,muzzy_decay_ms:0,narenas:4\0";
```

*(注：`Cargo.toml` 启用 `tikv-jemallocator = { version = "0.6", features = ["background_threads", "stats", "unprefixed_malloc_on_supported_platforms"] }` 与 `tikv-jemalloc-ctl = { version = "0.6", features = ["stats"] }`；若 `ng-gateway-bin` 开启 `#![forbid(unsafe_code)]`，将上述 `malloc_conf` 符号放在独立薄模块或改用 `#[export_name]` 等价配置。)*

- **真实堆统计与主动页归还（`tikv-jemalloc-ctl`）**：
  - 每次 5 秒采样先调用 `tikv_jemalloc_ctl::epoch::advance()` 刷新统计快照，读取 `stats::allocated`（业务真实在用堆）、`stats::active`（活动页）、`stats::resident`（jemalloc 常驻物理内存）与 `stats::retained`（保留虚拟地址）；
  - 触达 Level 2 软熔断时调用 `tikv_jemalloc_ctl::raw::write(b"arena.4096.purge\0", ())`（`MALLCTL_ARENAS_ALL = 4096`），强制所有 arena 立即执行 `madvise(MADV_DONTNEED)` 归还物理页给内核。

#### 4. 两级物理 RSS 软熔断器（`PhysicalMemoryGuard`）详细设计

借鉴 Envoy Overload Manager 的状态机设计，构建一个仅 ~180 行的纯内存后台守卫（每 **5 秒**运行一次，**0 次磁盘写、0 次 `gateway.toml` 读、0 次 SQLite 查询**）：

```mermaid
stateDiagram-v2
    [*] --> Normal: 启动初始化 (level=0)

    Normal --> Warning: ratio >= 75% 连续2次(10s)\n或单次 >= 80%
    Warning --> Normal: ratio < 68% 连续3次(15s)\n(回差防抖)

    Warning --> Critical: ratio >= 90%\n(立即触发不等待)
    Normal --> Critical: ratio >= 90%\n(突发尖峰直切)

    Critical --> Warning: ratio < 80% 连续3次(15s)\n(解除暂停新连接, 保持拒重型导入)
    Critical --> Normal: ratio < 68% 连续3次(15s)

    note right of Warning
        Level 1 (Warning >= 75%):
        1. 拒绝非核心批量导入 / 诊断包下载 / 工程预览 (503 + Retry-After: 30)
        2. 发射 1 条 WARN 状态跃迁日志 + 写内存环形事件缓冲
        3. Prometheus: ng_gateway_memory_pressure_level = 1
        4. 核心采集 / 转发 / 物理控制 / 探针 100% 正常
    end note

    note right of Critical
        Level 2 (Critical >= 90%):
        1. 立即执行 jemalloc epoch::advance + arena.4096.purge 归还物理页
        2. 暂停接受新 HTTP/WS 业务连接与普通管理读请求 (503)
        3. 白名单保活: /health/*, /metrics, /api/v1/system/health/resources, 控制查询/取消
        4. 北向遥测队列激活积极最新态覆盖 (有效队列收缩至 25%)
        5. 发射 1 条 ERROR 状态跃迁日志 + Prometheus level = 2
    end note
```

- **有效内存上限与占比计算公式**：
  - `cgroup_cap`：Linux 下按顺序读取父服务 cgroup 的 `<svc_cg>/memory.high`（若非 `"max"`）、`<svc_cg>/memory.max`（若非 `"max"`，乘以 `0.85` 作为软顶），取可用最小值；容器/裸机无 cgroup 限制时退化为系统总物理内存 × `0.75`；
  - `effective_soft_limit_bytes = min(cgroup_cap, limits.memory_soft_limit_mb * 1_048_576)`；
  - `observed_rss_bytes`：Linux 下优先读取自迁移后的主进程叶节点 `<svc_cg>/host/memory.current`（未启用委派时回退 `/sys/fs/cgroup/memory.current`），结合对应 `memory.stat` 中的 `anon + kernel_stack + slab`（剔除可随时由 OS 回收的 `inactive_file` 页缓存），与 `proc_self_rss_bytes` 取最大值，**既消除 Linux 文件页缓存误熔断，又避免外部插件子 cgroup 波动误伤主进程**！
  - `pressure_ratio = observed_rss_bytes as f64 / effective_soft_limit_bytes as f64`。
- **关键防误伤约束**：
  - **两级熔断绝不中断正在进行的南向采集、物理控制执行、已建立的控制取消通道、`/health/*` 与 `/metrics`**；
  - 每次 `arena.purge` 带有最小冷却间隔（`15 秒`），防止临界点附近高频 purge 消耗 CPU；
  - 状态仅在发生跃迁（`Normal → Warning → Critical → Warning → Normal`）时写入 **1 条结构化日志** 与 **1 条内存环形事件（容量 100 条）**，绝不刷屏日志也不写 SQLite。

---

### 2.5 第 5 层（3 档硬件预设画像：`constrained` / `standard` / `high`）

所有硬上限均由 `limits.profile` 提供经过压测验证的联动默认值，保证 `systemd`、SQLite、HTTP、数据面、外部插件与软熔断水位之间严格数学匹配（不会出现“HTTP 并发允许吃掉 1 GB，而设备本身只有 512 MB RAM”的倒挂配置）：

| 配置 / 物理参数 | `constrained`（受限边缘） | `standard`（标准工控 · 默认） | `high`（变电站/汇聚节点） | 作用层与说明 |
| :--- | :---: | :---: | :---: | :--- |
| **目标典型硬件** | 512MB–1GB RAM / 1–2 核 ARM / 8GB eMMC | 2–4GB RAM / 4 核 ARM (RK3588) / 32GB eMMC | 8GB+ RAM / 8+ 核 x86-64 / SSD | 典型边缘工控场景 |
| **`systemd` `MemoryHigh` / `MemoryMax`** | `320M` / `448M` | `768M` / `1024M` | `3072M` / `4096M` | 第 4 层：OS cgroups v2 硬围栏 |
| **`systemd` `TasksMax`** | `128` | `256` | `512` | 第 4 层：线程/子进程硬上限 |
| **`limits.memory_soft_limit_mb`** *(12 键之一)* | `320` | `768` | `3072` | 第 4 层：75%/90% 软熔断基准 |
| **`general.worker_threads`** *(12 键之一)* | `2`（0 时封顶 2） | `4`（0 时封顶 4） | `8`（0 时按核数封顶 16） | Tokio 主工作线程数 |
| **`limits.max_db_size_mb`** *(12 键之一)* | `128` (`32,768` 页) | `512` (`131,072` 页) | `2048` (`524,288` 页) | 第 3 层：SQLite `max_page_count` |
| **SQLite `PRAGMA cache_size`（派生）** | `-2000` (2 MiB/连接) | `-4000` (4 MiB/连接) | `-16000` (16 MiB/连接) | 第 3 层：每连接 C 堆页缓存上限 |
| **`db.sqlite.max_read_connections`** | `2` | `4` | `8` | 第 3 层：只读连接池规模 |
| **`limits.max_http_connections`** *(12 键之一)* | `64` | `256` | `1024` | 第 1 层：活跃 TCP 连接上限 |
| **HTTP `ConcurrencyLimitLayer`（派生）** | `16` | `64` | `256` | 第 1 层：并发处理请求槽位 |
| **`limits.max_http_body_mb`** *(12 键之一)* | `1` | `2` | `8` | 第 1 层：普通管理 JSON 请求上限 |
| **上传/导入专用上限 & 重型并发（派生）** | `32 MiB` / 并发 `2` | `64 MiB` / 并发 `4` | `128 MiB` / 并发 `8` | 第 1 层：驱动/插件/SCD 导入边界 |
| **WebSocket 最大活跃连接数（派生）** | `32` | `128` | `256` | 第 1 层：实时监测推送上限 |
| **`limits.max_concurrent_collections`** *(12 键之一)* | `16` | `64` | `200` | 第 2 层：每南向通道采集并发 |
| **`limits.control_max_pending`** *(12 键之一)* | `16` | `64` | `256` | 第 2 层：全网关物理控制并发 |
| **`limits.northward_queue_capacity`** *(12 键之一)* | `1024` | `4096` | `16384` | 第 2 层：每北向 App 默认队列 |
| **外部插件默认 cgroup `MemoryMax`（派生）** | `96 MiB` | `256 MiB` | `512 MiB` | 第 4 层：单外部插件独立隔离上限 |
| **XSD 校验子进程 `RLIMIT_AS`（派生）** | `128 MiB` | `256 MiB` | `512 MiB` | 第 4 层：一次性子进程 OS 硬限 |
| **日志文件总保留上限（派生）** | `128 MiB` | `512 MiB` | `2048 MiB` | 第 3 层：防 8GB eMMC 日志打爆 |

- **配置合并优先级**：`硬件预设默认表 < gateway.toml 显式非零键值 < NG__* 环境变量`；启动期做**跨参数合理性硬校验**（例如 `memory_soft_limit_mb` 不得低于 `64 MiB`，`max_db_size_mb` 不得低于 `16 MiB`，违反立即报错阻断启动）。

### 2.6 退役后抗 OOM / 抗 DoS 攻防证明矩阵

| 攻击 / 极端现场故障场景 | 现网 7.4 万行微记账表现 | 新五层物理防护表现（证明更强） |
| :--- | :--- | :--- |
| **外部第三方 C SDK 插件死循环泄漏内存** | `cdylib` 与主进程共享地址空间，且 C 堆绕过 `ByteBudget` → **直接触发全局 OOM 拖垮整个网关与工控机** | 插件运行在独立进程 + 独立 cgroup Scope (`MemoryMax=256M`) → **内核仅 OOM Kill 该单插件**，宿主与其余 100 条通道 0 ms 中断 |
| **10 GiB 超大 JSON / 1 GiB Brotli Zip Bomb** | 冻结的本地 `actix-http` Fork 携带 2026 RustSec 远程 OOM CVE；`input.len()*10+4096` 虚扣引发正常 1 MiB 请求假阳性 429 | 上游 `axum 0.8 + tower-http` `RequestBodyLimitLayer` 流式拦截秒返 `413`；`Read::take(max+1)` 恒定 32 KiB 缓冲终止 Zip Bomb |
| **南向 10 万点持续采集 + 北向 Broker 断网 24 小时** | 三重账本 CAS 乒乓；若队列满触发 1s 周期 SQLite 告警刷盘，拖慢单写锁并狂烧 eMMC | 南向静态 SoA 仅占 ~6 MiB；北向固定有界队列自动 `LatestOverwrite` 恒定内存 + 仅递增原子 `dropped_total` 计数，RSS 24 小时零增长 |
| **现场工控机长期空闲运行 1 年** | `QuotaAlarmMonitor` 每 1 秒读 `gateway.toml` + `EXTRA` fsync 写 SQLite，**3,153 万次刷盘写死工业 SD/eMMC** | **0 次空闲写盘**；仅 5 秒纯内存采样 RSS/cgroup/jemalloc，闪存寿命提升百倍 |
| **恶意狂刷调试草稿 / 历史审计打爆磁盘** | SQLite 未设 `max_page_count`，磁盘写满后全库损坏、日志也无法落盘 | `PRAGMA max_page_count` 在物理页层硬拒绝（`SQLITE_FULL`），系统盘预留安全余量，运维与健康面板照常可用 |

---

## 3. 第三档：保留的 ~2,000 行极简工业生命周期内核详细设计

将现网 5,146 行生命周期代码（混杂 `Shared<AppProcess>`、`AdmittedFuture`、`TaskSet`、`ByteBudget` 错误预留、`bind_*_quota` 与 AP 二进制日记）进行外科去污后，**整个生命周期与物理熔断内核精确收敛至 ~1,980 LOC**：

| 核心模块 | 目标位置（重构后） | 职责边界 | 目标代码量 |
| :--- | :--- | :--- | ---: |
| **1. `ProcessDeadline`** | `ng-gateway-app/src/lifecycle/deadline.rs` | 独立 OS 线程启动/停机硬死线看门狗（exit 70 / 71） | ~180 LOC |
| **2. `ShutdownProgress`** | `ng-gateway-app/src/lifecycle/shutdown.rs` | 单向无环逆序关闭链（Web → 南向&外部插件 → 北向&控制 → SQLite WAL → 日志 → `sd_notify`） | ~240 LOC |
| **3. `ServiceNotifier` & 活性探针** | `ng-gateway-app/src/lifecycle/notify.rs` + `watchdog.rs` | `sd_notify` (`READY`/`STOPPING`/`WATCHDOG`) + 三链路真响应检查 | ~220 LOC |
| **4. `InstalledRun` & 文件锁** | `ng-gateway-app/src/lifecycle/run.rs` | `.last-exit.json` + 2 槽 `gateway_run` 表，异常退出感知 + 目录防双开锁 | ~180 LOC |
| **5. `AppSupervisor`** | `ng-gateway-app/src/lifecycle/supervisor.rs` | 组合根启停编排、信号处理、`CancellationToken` + `TaskTracker` 结构化并发 | ~340 LOC |
| **6. `require_ready` 中间件** | `ng-gateway-web/src/middleware/readiness.rs` | 基于 `Arc<AtomicBool>` 的就绪门控与熔断分流 | ~60 LOC |
| **7. `PhysicalMemoryGuard`** | `ng-gateway-core/src/health/memory_guard.rs` | 5 秒纯内存采样（cgroup + jemalloc + statvfs）+ 两级 RSS 软熔断 + 内存跃迁事件环 | ~260 LOC |
| **8. 通道代次隔离 & 物理控制安全核** | `ng-gateway-core/src/southward/lifecycle.rs` + `control/phase.rs` | `config_epoch` 先撤权后停驱；`ControlSendPhase` 不可重放 + `Indeterminate` 栅栏 + `Semaphore` | ~500 LOC |
| **极简工业内核总计** | — | **零 `ByteBudget`、零 `Shared<T>`、零 `TaskSet`、零 Fork** | **~1,980 LOC** |

---

### 3.1 `ProcessDeadline`（独立 OS 线程看门狗，exit 70 / 71）

完全保留现网 [`ng-gateway-app/src/application/deadline/mod.rs`](../../../ng-gateway-app/src/application/deadline/mod.rs#L1-L188) 的精华设计（去除任何 `ByteBudget` 痕迹）：

- **独立 OS 线程运行**：在 `main()` 构建 Tokio Runtime 之前即拉起名为 `gateway-exit-deadline` 的标准 `std::thread` 线程，基于 `Mutex<Phase>` + `Condvar::wait_timeout` 运行——**即使 Tokio 全工作线程饥饿死锁、或某个同步 C 库调用卡死在内核态，该 OS 线程仍会准时唤醒并执行 `std::process::exit(code)`**。
- **单调不可续期语义**：
  - `Phase::Starting`：自 `main()` 起始即锚定 `startup = Instant::now() + startup_timeout_ms`；超时或启动中止回滚跨过此死线时直接 **`process::exit(70)`**；
  - `Phase::Running`：仅当全部组件就绪且首轮真活性探针通过后，由主监督器转为 `Running` 并唤醒 `Condvar` 进入零开销休眠；
  - `Phase::Stopping { at, reason }`：首次收到 `SIGTERM`/`SIGINT` 或内部致命错误时立即锚定 `at = min(startup_if_starting, now + shutdown_timeout_ms)`，**后续重复信号绝不延后死线**；到期仍未完成全部逆序排空与运行时析构，直接 **`process::exit(71)`**；
  - `Phase::Retired`：仅在 `drop(tokio_runtime)` 返回且 `.last-exit.json` 原子刷盘后才解除看门狗并 `join()` 该 OS 线程正常返回 `exit 0`。

---

### 3.2 `ShutdownProgress`（单向无环逆序关闭链）

彻底剥离现网 [`shutdown/mod.rs#L48-L65`](../../../ng-gateway-app/src/application/shutdown/mod.rs#L48-L65) 中从 `ByteBudget` 预留 `ApplicationShutdownFailure` 的荒诞包装，简化为标准的阶段门控枚举 `ShutdownStageError`，严格遵守**单向无环逆序关闭链**：

```mermaid
flowchart LR
    S0["触发停机\nSIGTERM / SIGINT / 致命错\n1. ProcessDeadline 锚定 60s (exit 71)\n2. ready.store(false) -> 业务 API 立即 503\n3. sd_notify(STOPPING=1)"]
    S1["阶段 1: 停 HTTP / WS 接入\n关闭 TcpListener Accept\n关闭活跃 WS 发送端\n等待 Axum 在途请求 TaskTracker 归零\n(子预算: 10s)"]
    S2["阶段 2: 停南向采集与外部插件\n同步递增全通道 config_epoch 撤回入站权\n内置驱动 stop(deadline)\n外部插件 DrainChannel -> Shutdown RPC\n超时 SIGTERM -> SIGKILL + cgroup.kill\n(子预算: 20s)"]
    S3["阶段 3: 排空北向与封存控制终态\n排空各 AppActor 在途批次并记录 DeliveryDrain\n在途控制若超期未回执 -> 强制落盘 Indeterminate\n封存 gateway_run 转发水位\n(子预算: 15s)"]
    S4["阶段 4: 刷盘关闭 SQLite WAL\n门禁前置检查: S1 & S2 & S3 确认无活跃 DB 用户\n执行 PRAGMA wal_checkpoint(TRUNCATE)\n关闭读写连接池并释放写锁\n(子预算: 8s)"]
    S5["阶段 5: 刷盘日志与落盘退出回执\n关闭日志通道并 join 后台文件写入线程\n原子写入 .last-exit.json (tmp+fsync+rename+dir fsync)\n释放 InstallationLock\n(子预算: 5s)"]
    S6["阶段 6: 停 sd_notify 并退出\n停止看门狗心跳任务\nProcessDeadline.retired()\n正常 exit(0)"]

    S0 --> S1 --> S2 --> S3 --> S4 --> S5 --> S6
```

**关键阶段不变式（工程防损坏底线）**：
1. **DB 关闭前置门禁**：仅当 `web_retired && gateway_retired`（即所有可能访问 SQLite 的 HTTP Handler、南向配置任务、物理控制执行器、北向状态机均已退出或归零）才执行 `PRAGMA wal_checkpoint(TRUNCATE)` 并 `pool.close()`；若前置阶段超时未归零，跳过强制关库并把阶段超时记录进 `ShutdownReport`，交由 `ProcessDeadline`（exit 71）终止——WAL + `synchronous=FULL` 保证重启后数据库仍 100% 一致。
2. **外部 gRPC-UDS 插件防僵尸清理**：阶段 2 中对未在宽限期内退出的外部插件，先发 `SIGTERM`（等 2s），仍存活则直接向其委派子 cgroup 的 `cgroup.kill` 写入 `1`（或 `SIGKILL` 进程组），并 `unlink` 对应 `.sock` 文件，确保串口 FD 100% 释放。
3. **日志永远最后一个退**：确保阶段 1–4 的全部停机诊断与异常错误均完整写入磁盘日志文件。

---

### 3.3 `sd_notify` + 三链路真业务活性探针

保留 [`notify.rs`](../../../ng-gateway-app/src/application/notify.rs#L1-L118) 纯标准库 `UnixDatagram` 实现（零额外 crate 依赖，支持抽象命名空间 `@` 与路径 socket）与 [`build.rs#L194-L208`](../../../ng-gateway-app/src/build.rs#L194-L208) 的**三链路真业务活性探针**：

- **喂狗周期**：自动读取 `WATCHDOG_USEC`（如 30s），计算 `interval = clamp(watchdog_usec / 2, 1s, 5s)`；
- **并发三链路真探测**（超时 = `min(interval / 2, 2s)`）：
  1. **Web 主循环响应性**：向 HTTP 运行时提交轻量异步 ping，确认 Tokio 调度器未死锁；
  2. **数据面转发推进性**：确认北向转发主环未永久卡死（非空队列时消费位点推进或调度心跳存活）；
  3. **SQLite 活性**：在只读连接执行超轻 `SELECT 1`，确认底层存储未陷入不可恢复 I/O 僵死；
- 仅当三项检查同时通过时，才更新 `last_healthy_at: AtomicU64`（供 `GET /health/live` 读取）并发送 `sd_notify("WATCHDOG=1")`；任一链路连续假死超过 `WatchdogSec`，systemd 将强制重启并恢复业务。

---

### 3.4 `InstalledRun` 上次异常退出感知与 `require_ready` 极简化

1. **`InstalledRun`（保留并保持极简）**：沿用 [`run.rs`](../../../ng-gateway-app/src/run.rs#L1-L156) + 2 槽表 [`gateway_run`](../../../ng-gateway-repository/src/persistence/installation/lifecycle.rs#L8-L24) 设计：
   - 启动时先获取排他文件锁 `InstallationLock`（防双实例误启动写坏配置/争抢串口）；
   - 读取上一轮 `run_id` 与同目录 `<db>.last-exit.json`（`O_NOFOLLOW | O_NONBLOCK`，上限 512 字节）；
   - 自动判定上一轮退出状态：`clean`（正常停机）、`failed`（捕获到退出错误）或 `unconfirmed_crash`（上次遭遇断电、内核 OOM Kill 或 `exit 71` 强制退出），直接暴露在启动 `WARN` 日志与 `GET /api/v1/system/health/resources` 中，辅助现场运维秒级定界。
2. **`require_ready` 极简化为 `Arc<AtomicBool>`**：彻底删除现网 [`middleware/lifecycle.rs`](../../../ng-gateway-web/src/middleware/lifecycle.rs#L1-L30) 中 `Shared<dyn ApplicationReadiness>` 与 `ByteBudget` 依赖，在 Axum 中收敛为 25 行清晰的门控中间件：

```rust
use axum::{
    extract::{Request, State},
    http::{header, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::sync::{atomic::Ordering, Arc};

/// Gate management APIs with an atomic readiness flag and Level-2 physical memory protection.
pub async fn require_ready_and_pressure_gate(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    // Root health probes and Prometheus `/metrics` are always exempt.
    if path == "/health/live" || path == "/health/ready" || path == "/metrics" {
        return next.run(request).await;
    }

    if !state.is_ready.load(Ordering::Acquire) {
        return (StatusCode::SERVICE_UNAVAILABLE, "gateway is starting or shutting down")
            .into_response();
    }

    // Level 2 (Critical >= 90%): protect core collection & control; allow diagnostic & control-cancel routes.
    if state.memory_guard.level() == MemoryPressureLevel::Critical
        && !is_critical_allowlisted_path(path)
    {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::RETRY_AFTER, "30")],
            "gateway under critical physical memory pressure",
        )
            .into_response();
    }

    next.run(request).await
}

fn is_critical_allowlisted_path(path: &str) -> bool {
    path == "/api/v1/system/health/resources"
        || path.starts_with("/api/v1/control/")
        || path.starts_with("/api/v1/auth/")
}
```

---

### 3.5 `tokio_util::CancellationToken` + `TaskTracker` 结构化并发树

彻底删除 `ng-gateway-runtime` 中自研的固定数组线性扫描 `TaskSet<T>`、`AdmittedFuture`、`BlockingWork` 与魔改 Tokio 的 `PreparedBlockingTask`，全仓统一使用官方 **`tokio_util::sync::CancellationToken` + `tokio_util::task::TaskTracker`**：

```mermaid
flowchart TD
    Root["root_token (AppSupervisor)\n+ root_tracker"]
    Root --> Web["web_token = root.child_token()\n+ web_tracker (HTTP/WS 任务)"]
    Root --> South["southward_token = root.child_token()\n+ south_tracker"]
    Root --> North["northward_token = root.child_token()\n+ north_tracker"]
    Root --> Maint["maintenance_token = root.child_token()\n(MemoryGuard 5s / Watchdog / 1h DB Cleanup)"]

    South --> Ch1["channel_1_token = south.child_token()\n(通道热重载/单通道停启零波及其他通道)"]
    South --> ChN["channel_N_token + ExternalPluginSupervisor"]
    North --> App1["app_1_token = north.child_token()\n(改队列容量时 cancel + wait + respawn 单 App)"]
    North --> AppN["app_N_token"]
```

- **单向有序关闭协同**：停机时并非一股脑 `root_token.cancel()` 把所有组件同时掐死，而是按第 3.2 节的逆序链依次触发：
  1. `web_token.cancel(); web_tracker.close(); timeout_at(s1, web_tracker.wait()).await`；
  2. `southward_token.cancel(); south_tracker.close(); timeout_at(s2, south_tracker.wait()).await`；
  3. `northward_token.cancel(); north_tracker.close(); timeout_at(s3, north_tracker.wait()).await`；
  4. `maintenance_token.cancel();` → `db.close()` → `logger.retire()`。
- **阻塞任务收敛**：全仓需要跑同步 I/O（文件读写、bcrypt、模板解析）的地方，统一经 1 个共享的 `Arc<Semaphore>`（默认 `max_blocking_concurrency = 16`）配合官方 `tokio::task::spawn_blocking`，仅 25 行辅助函数，彻底与 `third-party/tokio` Fork 永别！

---

## 4. 单页只读「系统健康与资源水位」API 与 `prometheus-client 0.26.0` 指标规范

### 4.1 `GET /api/v1/system/health/resources` 完整规范

- **端点定位**：全网关唯一面向运维人员与单页「系统健康与资源水位」UI 的只读聚合诊断端点；替代原 `GET /api/system/lifecycle` 与 166+ 条配额/告警查询路由。
- **性能与安全特征**：
  - 鉴权：JWT + `SYSTEM_ADMIN` 或 `system:read`（且在 Level 2 物理内存熔断时列入白名单，确保极端压力下仍可打开诊断页排查根因）；
  - **零磁盘写、零 `System::new_all()` 遍历、零长事务锁**：全部数据来自 `PhysicalMemoryGuard` 每 5 秒刷新一次的 `ArcSwap<ResourceHealthSnapshot>`（读取为纯无锁原子指针加载，P99 耗时 **< 0.5 ms**）与实时内存态原子计数器聚合。

#### A. 强类型 Rust Schema 定义（`ng-gateway-web/src/dto/system_health.rs`，核心领域枚举来自 `ng-gateway-types`）

```rust
use chrono::{DateTime, Utc};
use ng_gateway_types::plugin::SourceKind;
use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

/// Read-only consolidated system health and physical resource watermark snapshot
/// served by `GET /api/v1/system/health/resources`.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SystemResourceHealthView {
    /// Snapshot sampling timestamp in UTC.
    pub sampled_at: DateTime<Utc>,
    /// Active hardware preset profile (`constrained` | `standard` | `high`).
    pub hardware_profile: String,
    /// Process lifecycle identity and previous run exit forensics.
    pub process: ProcessHealthView,
    /// Physical RSS, cgroup v2 ceiling, and jemalloc allocator breakdown.
    pub memory: MemoryHealthView,
    /// Two-level physical RSS soft circuit breaker state and recent transitions.
    pub circuit_breaker: MemoryCircuitBreakerView,
    /// SQLite database + WAL physical file usage against `max_db_size_mb` and filesystem free space.
    pub storage: StorageHealthView,
    /// Southward channel connectivity and collection latency summary.
    pub southward: SouthwardHealthSummaryView,
    /// Northward app delivery queue depth and backpressure drop summary.
    pub northward: NorthwardHealthSummaryView,
    /// Out-of-process gRPC-UDS external plugin health and isolated cgroup memory usage.
    pub external_plugins: Vec<ExternalPluginHealthView>,
}

/// Process runtime status and previous exit outcome from `InstalledRun`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessHealthView {
    pub pid: u32,
    pub run_id: Uuid,
    pub version: String,
    pub phase: ProcessPhaseView,
    pub live: bool,
    pub ready: bool,
    pub uptime_seconds: u64,
    pub process_cpu_ratio: f64,
    pub open_fds: Option<u64>,
    pub fd_limit: Option<u64>,
    /// Previous run exit classification: `clean` | `failed` | `unconfirmed_crash` | `first_run`.
    pub previous_exit_outcome: String,
    pub previous_run_id: Option<Uuid>,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessPhaseView {
    Starting,
    Ready,
    Stopping,
}

/// Ground-truth process and cgroup memory metrics (zero logical `ByteBudget` illusion).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryHealthView {
    /// Process resident set size read from `/proc/self/statm` (or OS equivalent).
    pub process_rss_bytes: u64,
    /// Active cgroup v2 memory usage excluding reclaimable inactive page cache, if available.
    pub cgroup_current_bytes: Option<u64>,
    /// Effective cgroup soft limit (`memory.high`), if configured.
    pub cgroup_high_bytes: Option<u64>,
    /// Effective cgroup hard limit (`memory.max`), if configured.
    pub cgroup_max_bytes: Option<u64>,
    /// Effective soft ceiling used by `PhysicalMemoryGuard`: `min(cgroup_cap, limits.memory_soft_limit_mb)`.
    pub effective_soft_limit_bytes: u64,
    /// Ratio in `[0.0, +inf)`: `observed_rss / effective_soft_limit_bytes`.
    pub usage_ratio: f64,
    /// Jemalloc allocator statistics (Linux production only; `None` on macOS).
    pub jemalloc: Option<JemallocStatsView>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JemallocStatsView {
    pub allocated_bytes: u64,
    pub active_bytes: u64,
    pub resident_bytes: u64,
    pub retained_bytes: u64,
    pub last_purge_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryPressureLevelView {
    Normal,
    Warning,
    Critical,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryCircuitBreakerView {
    pub level: MemoryPressureLevelView,
    pub warning_threshold_ratio: f64,
    pub critical_threshold_ratio: f64,
    pub rejecting_heavy_ops: bool,
    pub pausing_new_connections: bool,
    pub total_rejected_requests: u64,
    pub total_jemalloc_purges: u64,
    /// In-memory ring buffer (capped at 100 entries, zero SQLite writes) of state transitions.
    pub recent_transitions: Vec<HealthTransitionEventView>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthTransitionEventView {
    pub occurred_at: DateTime<Utc>,
    pub subsystem: String,
    pub from_state: String,
    pub to_state: String,
    pub usage_ratio: f64,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageHealthView {
    pub sqlite_db_bytes: u64,
    pub sqlite_wal_bytes: u64,
    pub sqlite_shm_bytes: u64,
    pub sqlite_limit_bytes: u64,
    pub sqlite_usage_ratio: f64,
    pub sqlite_full_errors_total: u64,
    pub data_dir_total_bytes: u64,
    pub data_dir_available_bytes: u64,
    pub data_dir_usage_ratio: f64,
    pub log_dir_bytes: u64,
    pub log_limit_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SouthwardHealthSummaryView {
    pub total_channels: u32,
    pub connected_channels: u32,
    pub degraded_channels: u32,
    pub active_points: u64,
    pub channels: Vec<ChannelHealthItemView>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ChannelHealthItemView {
    pub channel_id: i32,
    pub channel_name: String,
    pub driver_type: String,
    /// Unified driver source classification: `'builtin' | 'external_grpc'`.
    pub source_kind: SourceKind,
    pub connection_state: String,
    pub configured_points: u32,
    pub last_collection_latency_ms: Option<u64>,
    pub collection_errors_total: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NorthwardHealthSummaryView {
    pub total_apps: u32,
    pub connected_apps: u32,
    pub apps: Vec<NorthwardAppHealthItemView>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NorthwardAppHealthItemView {
    pub app_id: i32,
    pub app_name: String,
    pub plugin_type: String,
    pub connection_state: String,
    pub queue_depth: u64,
    pub queue_capacity: u64,
    pub queue_usage_ratio: f64,
    pub dropped_total: u64,
    pub delivered_total: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalPluginHealthView {
    pub plugin_type: String,
    pub kind: String, // "southward" | "northward"
    pub state: String, // "active" | "starting" | "backoff_wait" | "circuit_open" | "stopped"
    pub pid: Option<u32>,
    pub cgroup_rss_bytes: Option<u64>,
    pub cgroup_memory_max_bytes: Option<u64>,
    pub restart_count: u32,
    pub oom_kill_count: u64,
    pub attached_channels_or_apps: u32,
}
```

#### B. 完整响应 JSON 示例

```json
{
  "code": 0,
  "message": "ok",
  "data": {
    "sampledAt": "2026-12-31T08:15:00Z",
    "hardwareProfile": "standard",
    "process": {
      "pid": 1482,
      "runId": "01945f2c-8b14-7c91-a211-4f88e3d901aa",
      "version": "0.5.0",
      "phase": "ready",
      "live": true,
      "ready": true,
      "uptimeSeconds": 184320,
      "processCpuRatio": 0.084,
      "openFds": 142,
      "fdLimit": 65535,
      "previousExitOutcome": "clean",
      "previousRunId": "01945a01-1204-7b12-90ef-991a0321fe08"
    },
    "memory": {
      "processRssBytes": 168820736,
      "cgroupCurrentBytes": 165675008,
      "cgroupHighBytes": 805306368,
      "cgroupMaxBytes": 1073741824,
      "effectiveSoftLimitBytes": 805306368,
      "usageRatio": 0.2096,
      "jemalloc": {
        "allocatedBytes": 112407347,
        "activeBytes": 124780544,
        "residentBytes": 149946368,
        "retainedBytes": 201326592,
        "lastPurgeAt": null
      }
    },
    "circuitBreaker": {
      "level": "normal",
      "warningThresholdRatio": 0.75,
      "criticalThresholdRatio": 0.90,
      "rejectingHeavyOps": false,
      "pausingNewConnections": false,
      "totalRejectedRequests": 0,
      "totalJemallocPurges": 0,
      "recentTransitions": []
    },
    "storage": {
      "sqliteDbBytes": 18874368,
      "sqliteWalBytes": 1048576,
      "sqliteShmBytes": 32768,
      "sqliteLimitBytes": 536870912,
      "sqliteUsageRatio": 0.0389,
      "sqliteFullErrorsTotal": 0,
      "dataDirTotalBytes": 31247564800,
      "dataDirAvailableBytes": 24117248000,
      "dataDirUsageRatio": 0.2282,
      "logDirBytes": 44040192,
      "logLimitBytes": 536870912
    },
    "southward": {
      "totalChannels": 12,
      "connectedChannels": 12,
      "degradedChannels": 0,
      "activePoints": 18420,
      "channels": [
        {
          "channelId": 1,
          "channelName": "Substation-Line1-IEC104",
          "driverType": "iec104",
          "sourceKind": "builtin",
          "connectionState": "connected",
          "configuredPoints": 2400,
          "lastCollectionLatencyMs": 14,
          "collectionErrorsTotal": 0
        }
      ]
    },
    "northward": {
      "totalApps": 2,
      "connectedApps": 2,
      "apps": [
        {
          "appId": 1,
          "appName": "Cloud-MQTT-Primary",
          "pluginType": "thingsboard",
          "connectionState": "connected",
          "queueDepth": 18,
          "queueCapacity": 4096,
          "queueUsageRatio": 0.0044,
          "droppedTotal": 0,
          "deliveredTotal": 14928104
        }
      ]
    },
    "externalPlugins": [
      {
        "pluginType": "acme-vendor-plc",
        "kind": "southward",
        "state": "active",
        "pid": 1594,
        "cgroupRssBytes": 34603008,
        "cgroupMemoryMaxBytes": 268435456,
        "restartCount": 0,
        "oomKillCount": 0,
        "attachedChannelsOrApps": 2
      }
    ]
  }
}
```

#### C. 前端单页只读「系统健康与资源水位」面板收敛规格

位于 `ng-gateway-ui/apps/web-antd/src/views/maintenance/system-health/index.vue`（目标 **~700–850 LOC**，替代 15,202 LOC 配额控制台）：
1. **顶部状态横幅**：显示当前软熔断状态（`Normal` 绿 / `Warning` 黄 / `Critical` 红）、当前硬件预设档位（`constrained` / `standard` / `high`）、运行时长与上次退出诊断徽章（若 `previousExitOutcome == "unconfirmed_crash"` 则醒目提示检查系统日志）；
2. **四联核心物理水位卡片**：进程 RSS & cgroup 占比（附 `jemalloc` allocated/resident 折叠明细）、SQLite 物理体积（主库 + WAL vs `max_db_size_mb`）、数据分区剩余空间、以及近 100 条内存态水位跃迁事件时间线；
3. **数据面与外部插件状态表（纯只读）**：南向通道连接/采集延迟表、北向 App 队列水位进度条与丢弃计数（点击“编辑队列”直接跳转至北向 App 编辑弹窗，不再另建配额编辑抽屉）、外部 gRPC-UDS 插件进程 PID / cgroup RSS / OOM Kill 次数表；
4. **刷新机制**：默认每 5 秒轮询 `GET /api/v1/system/health/resources`（页面失焦暂停轮询），零编辑表单、零 2PC 预览流程、零恢复模式跳转。

---

### 4.2 消除 `System::new_all()`：极简零扫盘 OS 指标采样器

现网 [`ng-gateway-common/src/metrics/system.rs#L51-L108`](../../../ng-gateway-common/src/metrics/system.rs#L51-L108) 每次 `/metrics` 抓取或 WS 刷新都调用 **`System::new_all()` + `refresh_all()`**，在 Linux 上遍历整个 `/proc` 目录下成百上千个无关进程与全部挂载点，既浪费 CPU 又产生可观临时分配！

重构后**彻底移除 `sysinfo::System::new_all()` 与 `refresh_all()`**，改为面向当前进程的极简定点读取（单次采样总耗时 **< 0.3 ms**，零无关进程扫描）：

| 观测维度 | Linux 生产实现（纯文件/syscall 定点读取） | macOS 开发兜底 |
| :--- | :--- | :--- |
| **当前进程 RSS / CPU** | 仅读 `/proc/self/statm`（第 2 列 `resident × page_size`）与 `/proc/self/stat`（`utime + stime` 差分除以墙钟时间） | `libc::proc_pidinfo` (`PROC_PIDTASKINFO`) 或 `mach_task_basic_info` |
| **cgroup v2 内存与 OOM** | 仅读自迁移叶节点 `<svc_cg>/host/memory.current`、`memory.stat`（`anon + slab + kernel_stack`）、父级 `<svc_cg>/memory.high`、`<svc_cg>/memory.max`、`memory.events`（`oom_kill`）；容器 cgroup v1 回退 `/sys/fs/cgroup/memory/memory.{usage_in_bytes,limit_in_bytes}` | 返回 `None`（使用 `limits.memory_soft_limit_mb`） |
| **外部插件子 cgroup 内存** | 仅读兄弟叶节点 `<svc_cg>/plugin-<id>/memory.{current,max,events}` | 仅查询对应 `child.id()` 单个 PID |
| **分配器真实堆** | `tikv-jemalloc-ctl`：`epoch::advance()` + `stats::{allocated,active,resident,retained}` | 返回 `None` |
| **打开 FD 数量与上限** | 读取 `/proc/self/fd` 目录项计数 + `libc::getrlimit(RLIMIT_NOFILE)` | `getrlimit(RLIMIT_NOFILE)` |
| **SQLite 文件与磁盘余量** | `std::fs::metadata` 读取 `.db` / `.db-wal` / `.db-shm` 字节数 + `libc::statvfs(runtime_dir)`（仅查数据目录所在挂载点！） | `std::fs::metadata` + `libc::statfs(runtime_dir)` |

---

### 4.3 `prometheus-client 0.26.0` 黄金指标清单与 `/metrics` 暴露规范

- **迁移决策**：将现网老旧 `prometheus 0.14` 升级为 Prometheus 官方新一代零全局锁客户端 **`prometheus-client 0.26.0`**（显式 `Registry::with_prefix("ng_gateway")`、纯 `Atomic` 热路径、编译期强类型 `#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]`、原生 OpenMetrics 1.0 零拷贝文本编码，无 `protobuf` 依赖）。
- **端点红线**：`/metrics` 保持根路径、保持在主 HTTP 端口、**不移口不加鉴权**，直接返回 `Content-Type: application/openmetrics-text; version=1.0.0; charset=utf-8`，兼容所有现网 `ServiceMonitor` / `PodMonitor` 抓取配置。
- **反高基数铁律**：**绝对禁止**将 `device_id`、`point_id`、`point_key`、`operation_id`、`request_id`、`username`、`client_ip` 放入任何 Prometheus label；允许标签严格限定为低基数有限集合（`channel_id`、`app_id`、`driver_type`、`plugin_type`、`reason`、`level`、`stage`）。

#### A. 黄金指标全量清单（24 项核心生产指标）

| 指标类别 | 完整指标名（OpenMetrics） | 类型 | 允许标签（严格低基数） | 观测意义 |
| :--- | :--- | :---: | :--- | :--- |
| **内存与分配器** | `ng_gateway_process_memory_rss_bytes` | Gauge | 无 | 当前进程真实 RSS（`/proc/self/statm`） |
| | `ng_gateway_cgroup_memory_current_bytes` | Gauge | 无 | cgroup v2 活跃非文件缓存内存 |
| | `ng_gateway_cgroup_memory_limit_bytes` | Gauge | 无 | 生效的软水位上限（`effective_soft_limit_bytes`） |
| | `ng_gateway_jemalloc_allocated_bytes` | Gauge | 无 | `jemalloc` 业务已分配堆字节 |
| | `ng_gateway_jemalloc_resident_bytes` | Gauge | 无 | `jemalloc` 常驻物理页字节 |
| **软熔断与健康** | `ng_gateway_memory_pressure_level` | Gauge | 无 | 物理软熔断级别：`0=Normal`, `1=Warning(>=75%)`, `2=Critical(>=90%)` |
| | `ng_gateway_memory_pressure_rejected_total` | Counter | `level` (`warning`/`critical`) | 物理软熔断拦截的非核心请求/导入总数 |
| | `ng_gateway_jemalloc_purges_total` | Counter | 无 | Level 2 主动触发 `arena.purge` 次数 |
| | `ng_gateway_process_ready` | Gauge | 无 | `1=ready`, `0=starting/stopping` |
| | `ng_gateway_process_previous_crash` | Gauge | 无 | `1` 表示上次进程为 `unconfirmed_crash`（便于告警发现 OOM 重启循环） |
| | `ng_gateway_process_cpu_ratio` | Gauge | 无 | 当前网关进程 CPU 占比 `[0, 1]` |
| | `ng_gateway_process_open_fds` | Gauge | 无 | 当前打开文件描述符数量 |
| **SQLite 与磁盘** | `ng_gateway_sqlite_file_bytes` | Gauge | `kind` (`db`/`wal`) | SQLite 主库与 WAL 物理文件字节 |
| | `ng_gateway_sqlite_limit_bytes` | Gauge | 无 | `PRAGMA max_page_count` 物理上限字节 |
| | `ng_gateway_sqlite_full_errors_total` | Counter | 无 | 触达 `SQLITE_FULL` 拦截次数 |
| | `ng_gateway_disk_available_bytes` | Gauge | 无 | `runtime_dir` 所在文件系统可用字节 |
| **入口边界** | `ng_gateway_http_requests_rejected_total` | Counter | `reason` (`body_limit`/`concurrency`/`rate_limit`/`timeout`/`not_ready`) | 第 1 层入口硬限拦截统计 |
| **南向采集** | `ng_gateway_southward_channel_connected` | Gauge | `channel_id`, `driver_type` | 通道连接态 `1=connected`, `0=down` |
| | `ng_gateway_southward_collection_errors_total` | Counter | `channel_id`, `driver_type` | 采集失败/超时计数 |
| | `ng_gateway_southward_collection_duration_seconds` | Histogram | `driver_type` | 采集耗时分布（按驱动类型聚合，防高基数） |
| **北向背压** | `ng_gateway_northward_queue_depth` | Gauge | `app_id`, `plugin_type` | 北向 App 当前队列深度 |
| | `ng_gateway_northward_queue_capacity` | Gauge | `app_id`, `plugin_type` | 北向 App 队列容量 |
| | `ng_gateway_northward_dropped_total` | Counter | `app_id`, `reason` (`queue_full`/`memory_pressure`) | 背压丢弃/覆盖批次计数 |
| **控制与外部插件** | `ng_gateway_control_indeterminate_total` | Counter | 无 | 未决物理控制异常计数（需现场人工核销） |
| | `ng_gateway_external_plugin_up` | Gauge | `plugin_type`, `kind` | 外部 gRPC-UDS 插件进程存活态 `1=active`, `0=down` |
| | `ng_gateway_external_plugin_memory_bytes` | Gauge | `plugin_type`, `kind` | 外部插件独立 cgroup RSS |
| | `ng_gateway_external_plugin_restarts_total` | Counter | `plugin_type`, `reason` (`crash`/`oom`/`deadlock`) | 外部插件崩溃/OOM/假活重启次数 |

#### B. `prometheus-client 0.26.0` 强类型注册范例（零全局锁）

```rust
use prometheus_client::{
    encoding::{text::encode, EncodeLabelSet, EncodeLabelValue},
    metrics::{counter::Counter, family::Family, gauge::Gauge},
    registry::Registry,
};
use std::sync::atomic::AtomicU64;

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelValue)]
pub enum DropReason {
    QueueFull,
    MemoryPressure,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct NorthwardDropLabels {
    pub app_id: i32,
    pub reason: DropReason,
}

/// Process-wide zero-global-lock metrics hub backed by `prometheus-client 0.26.0`.
pub struct GatewayMetricsHub {
    pub registry: Registry,
    pub process_rss_bytes: Gauge<i64, std::sync::atomic::AtomicI64>,
    pub cgroup_memory_current_bytes: Gauge<i64, std::sync::atomic::AtomicI64>,
    pub memory_pressure_level: Gauge<i64, std::sync::atomic::AtomicI64>,
    pub northward_dropped_total: Family<NorthwardDropLabels, Counter<u64, AtomicU64>>,
    pub sqlite_full_errors_total: Counter<u64, AtomicU64>,
}

impl GatewayMetricsHub {
    /// Construct and register all golden metrics under the `ng_gateway` prefix.
    pub fn new() -> Self {
        let mut registry = Registry::with_prefix("ng_gateway");
        let process_rss_bytes = Gauge::default();
        let cgroup_memory_current_bytes = Gauge::default();
        let memory_pressure_level = Gauge::default();
        let northward_dropped_total = Family::default();
        let sqlite_full_errors_total = Counter::default();

        registry.register(
            "process_memory_rss_bytes",
            "Gateway process resident set size in bytes",
            process_rss_bytes.clone(),
        );
        registry.register(
            "cgroup_memory_current_bytes",
            "Active cgroup v2 memory usage excluding reclaimable file cache",
            cgroup_memory_current_bytes.clone(),
        );
        registry.register(
            "memory_pressure_level",
            "Physical RSS soft circuit breaker level (0=Normal, 1=Warning, 2=Critical)",
            memory_pressure_level.clone(),
        );
        registry.register(
            "northward_dropped",
            "Total northward telemetry batches dropped due to backpressure",
            northward_dropped_total.clone(),
        );
        registry.register(
            "sqlite_full_errors",
            "Total SQLite writes rejected due to PRAGMA max_page_count ceiling",
            sqlite_full_errors_total.clone(),
        );

        Self {
            registry,
            process_rss_bytes,
            cgroup_memory_current_bytes,
            memory_pressure_level,
            northward_dropped_total,
            sqlite_full_errors_total,
        }
    }

    /// Encode OpenMetrics 1.0 payload for `GET /metrics`.
    pub fn encode_openmetrics(&self) -> Result<String, std::fmt::Error> {
        let mut out = String::with_capacity(16 * 1024);
        encode(&mut out, &self.registry)?;
        Ok(out)
    }
}
```

#### C. 推荐外部 Alertmanager `PrometheusRule`（彻底替代被退役的 6 张内置告警表）

```yaml
groups:
  - name: ng-gateway.physical-guardrails
    interval: 15s
    rules:
      - alert: NGGatewayMemoryPressureWarning
        expr: ng_gateway_memory_pressure_level == 1
        for: 1m
        labels: { severity: warning }
        annotations:
          summary: "NG Gateway physical RSS exceeded 75% soft limit (heavy imports paused)"
      - alert: NGGatewayMemoryPressureCritical
        expr: ng_gateway_memory_pressure_level >= 2
        for: 15s
        labels: { severity: critical }
        annotations:
          summary: "NG Gateway physical RSS exceeded 90% (jemalloc purge & connection pause active)"
      - alert: NGGatewayUnexpectedCrashRestart
        expr: ng_gateway_process_previous_crash == 1
        for: 0m
        labels: { severity: warning }
        annotations:
          summary: "NG Gateway started after an unconfirmed crash or OOM kill"
      - alert: NGGatewaySqliteNearLimit
        expr: (ng_gateway_sqlite_file_bytes{kind="db"} + ng_gateway_sqlite_file_bytes{kind="wal"}) / ng_gateway_sqlite_limit_bytes > 0.85
        for: 5m
        labels: { severity: warning }
        annotations:
          summary: "NG Gateway SQLite database size exceeded 85% of max_page_count"
      - alert: NGGatewayNorthwardBackpressureDrops
        expr: rate(ng_gateway_northward_dropped_total[5m]) > 0.1
        for: 3m
        labels: { severity: warning }
        annotations:
          summary: "Northward app {{ $labels.app_id }} is dropping telemetry batches ({{ $labels.reason }})"
      - alert: NGGatewayExternalPluginOomOrCrashLoop
        expr: increase(ng_gateway_external_plugin_restarts_total[5m]) >= 3
        for: 0m
        labels: { severity: critical }
        annotations:
          summary: "External plugin {{ $labels.plugin_type }} restarted repeatedly ({{ $labels.reason }})"
```

---

## 5. 零返工分阶段退役执行顺序（`Stage 0`–`Stage 6`）与零回归验证方案

### 5.1 对齐 v4.0 7 阶段路线图的无环退役依赖拓扑与执行顺序

为确保每一步均可独立编译、独立通过自动化门禁且严格遵守 **Leaf-First 拔除 `ByteBudget` 反向依赖** 铁律（绝不产生编译死锁或二次返工），本文档退役任务 100% 对齐总纲（[文档 00](00-master-redesign-plan.md)）的 **v4.0 零返工 7 阶段路线图（`Stage 0` → `Stage 6`，`S0.1`–`S6.1`）**：

> **现网 `0.4.x` 应急止血隔离（可选支线 `hotfix/0.4.x`）**：若现网 `0.4.x` 生产站点需立即终止 `QuotaAlarmMonitor` 每秒 `fsync` 写盘导致的闪存磨损，可从 `main` 独立拉出可选 **`hotfix/0.4.x`** 支线停用 1s 写盘循环，绝不在 `refactor/v1` 主干中为即将整体拆除的旧配额模块投入重复返工。

```mermaid
flowchart LR
    H["可选支线 hotfix/0.4.x\n(仅现网应急)\n停用 QuotaAlarmMonitor\n1s 刷盘止血"]
    S01["Stage 0-1 (S0.1, S1.1-S1.2)\n建 refactor/v1 + 新 AGENTS.md\n清旧 xtask 配额校验与\n53 文件 ng_measurement"]
    S2["Stage 2 (S2.3-S2.5)\nLeaf-First 剥离三方 Fork\nByteBudget 反向依赖:\npulsar / eip / async-opcua / tokio"]
    S3["Stage 3 (S3.1-S3.2)\nS3.1: 删 8+6 表/39 触发器+菜单 id:20\nS3.2: ~2k 生命周期内核 + RSS 75%/90% 熔断\n+ prometheus-client 0.26 + 3 预设 + 8978/8979"]
    S4["Stage 4 (S4.5-S4.7)\nS4.5: /system/health/resources + 删 5 Web Fork\nS4.6: 删 15.2k UI 配额页换只读健康面板\nS4.7: 解散 runtime/plugin-runtime/triomphe/maitake"]
    S5["Stage 5 (S5.2, S5.4)\ncgroup v2 host/ 叶节点自迁移\nDelegate=memory cpu pids (禁 ProtectControlGroups)\n插件 cgroup 限额 + systemd MemoryMax"]
    S6["Stage 6 (S6.1)\n512MB 低配 RSS <= 90MB\n+ RK3588J-RT 72h Soak\n独立验证与 GA 签收"]

    H -.-|独立于主干| S01
    S01 --> S2 --> S3 --> S4 --> S5 --> S6
```

| 阶段 / 会话 | 精准退役交付与编译门禁 | 零死锁与风险隔离策略 |
| :--- | :--- | :--- |
| **可选 `hotfix/0.4.x`** | *(仅现网需立刻止血时触发)* 停用现网 `QuotaAlarmMonitor` 1s 刷盘循环，立即将空闲闪存写放大降至 0 次/天 | 与 `refactor/v1` 完全隔离，避免给即将删除的旧配额/Actix 代码做无用修补 |
| **`Stage 0 (S0.1)` + `Stage 1 (S1.1–S1.2)`** | `S0.1` 建立双仓 `refactor/v1`、落盘新版 `AGENTS.md`/`docs/adr/` 与过渡 CI/`deny.toml`、`resolver="3"`、`panic="unwind"`；`S1.1–S1.2` 拆除旧 `xtask` 中的配额/计费校验夹具（169k→~4.6k）并清除 53 个源文件的 `#[cfg(ng_measurement)]` 生产插桩 | 先卸掉自证式旧校验束缚与测长插桩，将 PR CI 压降至 ≤ 10 分钟 |
| **`Stage 2 (S2.3–S2.5)`** | **Leaf-First 拔除第三方 Fork 的 `ByteBudget` 反向依赖**：`S2.3` 剥离 `third-party/{pulsar,rust-ethernet-ip}` 中 `ByteBudget` 依赖；`S2.4` OPC UA 升 `async-opcua 0.20.1` 删 7 个外围 Fork 并剥离 3 个核心薄 Fork 的 `ByteBudget` 依赖；`S2.5` 撤 `third-party/tokio` 切 crates.io `tokio 1.55.1`（精确子特性，禁 `full`/`tracing`） | 严格遵循“先拔光外围 Fork 对 `ng-gateway-runtime` 的反向依赖，最后再解散 `runtime`”铁律，全程保持工作区可编译 |
| **`Stage 3 (S3.1–S3.2)`** | • **`S3.1`（`ng-gateway-storage`）**：一次性写对 21 张核心 `STRICT` 表与 2 个保护触发器，**物理拆除 8 张配额/告警表 + 6 张字节账本表 + 39 个字节触发器**，迁移菜单种子 `id: 20` 至 `/maintenance/system-health`，落位 `WAL+FULL` + `mmap_size=0` + `PRAGMA max_page_count`，并删 `third-party/{sea-orm,sqlx-sqlite,futures-intrusive}`；<br>• **`S3.2`（`ng-gateway-common`）**：建成 **~2,000 LOC 极简工业生命周期内核**（`ProcessDeadline`、`ShutdownProgress`、`sd_notify`、`InstalledRun`、`CancellationToken` + `TaskTracker`、极简 `Arc<AtomicBool>` `require_ready`、单 `AppActor` 重启替代北向在线热换队列状态机），切换 `prometheus-client 0.26.0` 并消除 `System::new_all()`，落地 **75%/90% 真实 RSS 软熔断（`PhysicalMemoryGuard` + `jemalloc`）**、**3 档硬件预设（`constrained`/`standard`/`high`）+ 12 个直觉运维硬上限** 以及统一端口 **`8978/8979`** & `allow_plaintext_http = false` | 基于 `Stage 2 (S2.6)` 已定型的 `ng-gateway-types` 一次性写对存储与配置底座，彻底消除二次迁移返工 |
| **`Stage 4 (S4.5–S4.7)`**<br/>*(衔接 `S4.3–S4.4`)* | • *(`S4.3–S4.4` 前置收口)*：清理 `ng-gateway-core` 内 `alarm_monitor.rs`/`quota_recovery.rs`/各子域 `capacity.rs` 及 `ng-gateway-bin`（合并 `app`+`bin`）中 `WorkerAllocator`/`NgHostBudget` 5 回调与 35k FFI；<br>• **`S4.5`（`ng-gateway-web`）**：一次性迁至 `axum 0.8.9` + `tower-http` + `tower_governor`，删除 166+ 条配额/告警路由、32 个 Scope、`web/ingress/`（`owner` + 2,807 行手写 `Decode`）、`ng-gateway-compression` 及 5 个 HTTP/压缩 Fork（`flate2`/`actix-*`/`h2`/`http_02`），交付 **`GET /api/v1/system/health/resources`**（保留 `/metrics` 根路径无鉴权）；<br>• **`S4.6`（`ng-gateway-ui`）**：**UI-First** 删除 **15,202 LOC** UC-35 `views/maintenance/resource-quotas/` 前端控制台，替换为单页只读「系统健康与资源水位」面板；<br>• **`S4.7`（串行终态收口）**：正式**解散并物理删除 `ng-gateway-runtime`、`ng-gateway-plugin-runtime`、`third-party/triomphe`、`maitake-sync` 与全仓剩余 `ByteBudget`/`ByteLease`/`DataLease` 残留**，将剩余 Crate 统一翻转为 `edition = "2024"` + 严格 `[workspace.lints]` + 激活全量 `deny.toml` 禁令 | 达成 **M3 Gate**：精确 32 首方 Crate、单一 Tokio Runtime、0 `ByteBudget`、0 反向依赖、全仓 `clippy -D warnings` 全绿 |
| **`Stage 5 (S5.2, S5.4)`** | • **`S5.2`**：落地启动期 `<svc_cg>/host/` cgroup v2 叶节点自迁移（配合 `Delegate=memory cpu pids`，**严禁 `ProtectControlGroups=true`**）及外部 gRPC-UDS 插件独立子 cgroup 内存/CPU/PID 硬限额；<br>• **`S5.4`**：落地 `systemd` `MemoryHigh`/`MemoryMax`/`MemorySwapMax=0`、Helm `resources.limits` 与非 root `nfpm` deb/rpm 打包契约 | 在物理内核与 systemd 252+ 实机环境完整验证 cgroup v2 隔离，零 `EBUSY`/`ENOENT`/`EROFS` |
| **`Stage 6 (S6.1)`** | 执行 512MB 低配机型 **RSS ≤ 90 MB** 压测与 **RK3588J-RT 72h $0.70 \times L_{\max}$ 物理硬件 Soak**，完成 5.2 节 7 条独立防回归门禁与 GA 签收 | 达成 **M4 Gate**：全量独立实证封板发布 `v1.0.0` |

---

### 5.2 零回归与物理防护独立验收方案（杜绝自证式单测）

验收预期全部独立于待验实现，基于真实 Linux cgroup v2、真实 SQLite 引擎、真实 HTTP/WS 压力与真实故障注入验证 7 条红线：

1. **静态零残留门禁（CI 阻断检查）**：
   - 断言 Workspace 与 `Cargo.lock` 中 0 命中 `ng-gateway-runtime`、`ng-gateway-plugin-runtime`、`ng-gateway-compression`、`third-party/{tokio,triomphe,actix-http,h2,http_02,flate2,sqlx-sqlite,futures-intrusive,sea-orm}`；
   - 断言全仓 `rg` 0 命中 `ByteBudget`、`ByteLease`、`NgHostBudget`、`WorkerAllocator`、`QuotaAlarmMonitor`、`System::new_all`、`resource_quota_change`、`commissioning_storage`、`views/maintenance/resource-quotas`；
   - 校验 SQLite 初始建库后 `sqlite_master` 中**不存在任何 8 张配额告警表与 6 张字节账本表，且 39 个字节触发器数量为 0**。
2. **零闪存空闲磨损验证**：
   - 在配置 10 条通道与 3 个北向 App 的网关空载运行 10 分钟，采集 `/proc/<pid>/io` `write_bytes` 与 SQLite 文件 `mtime` / `PRAGMA data_version`：断言 **10 分钟内 SQLite 写入事务数 = 0**。
3. **两级物理 RSS 软熔断与 cgroup v2 真实压测**：
   - 在 `systemd-run --scope -p MemoryHigh=320M -p MemoryMax=448M -p MemorySwapMax=0 -p Delegate="memory cpu pids"` 隔离环境下启动网关（与第 2.5 节 `profile=constrained` 三档预设表 100% 对齐），并先断言主进程已成功自迁移至 `<svc_cg>/host/cgroup.procs` 且 `<svc_cg>/cgroup.subtree_control` 已开启 `memory cpu pids`：
     - 注入内存压力至 **78%**（维持 15s）：断言 `GET /api/v1/system/health/resources` 返回 `level == "warning"`、`ng_gateway_memory_pressure_level == 1`，重型接口（如 `POST /api/v1/system/support-bundle`、`POST /api/v1/channels/{id}/import/device-points/commit`）返回 `503` + `Retry-After: 30`，同时南向采集与北向转发 0 中断；
     - 继续注入压力至 **92%**：断言 `level == "critical"`、`ng_gateway_jemalloc_purges_total >= 1`、普通管理 API 返回 `503`，而 `/health/live`、`/health/ready`、`/metrics`、`GET /api/v1/system/health/resources` 与控制查询接口全部返回 `200`；
     - 释放压力至 **60%** 维持 20s：断言自动恢复 `Normal` 且重型导入与诊断包导出恢复 `200`。
4. **入口 DoS / Zip Bomb / 暴力破解防护实测**：
   - 发送 10 MiB JSON 至普通接口 → 流式拦截秒返 `413 Payload Too Large`，进程 RSS 增量 `< 4 MiB`；
   - 发送压缩比 1,000:1（解压后 200 MiB）的伪造 `.ngpkg` / 模板包 → 在读取到 `max + 1` 字节瞬间中止报错，临时磁盘与 RSS 零膨胀；
   - 外部随机 IP 对 `admin` 发起 100 次/秒登录爆破 → 仅限流攻击者 IP，**正常运维 IP 登录 `admin` 100% 畅通**（验证双键令牌桶无自锁）。
5. **SQLite `PRAGMA max_page_count` 物理封顶测试**：
   - 以 `max_db_size_mb = 16` 启动网关并持续写入大草稿 → 断言数据库文件体积严格封顶在 `≤ 16 MiB`、触发 `SQLITE_FULL` 且 `ng_gateway_sqlite_full_errors_total` 递增，此时健康检查与已配置采集转发保持 100% 正常。
6. **慢北向断网背压与单 App 队列热改验证**：
   - 断开北向 MQTT Broker，南向以 20,000 pts/s 持续采集 30 分钟 → 断言进程 RSS 恒定无爬升、`ng_gateway_northward_dropped_total` 按预期递增；
   - 在线修改该 App `queue_capacity` 从 `4096` 改为 `8192` → 断言单 App 重启耗时 `< 100 ms`，其余北向 App 与南向采集 0 抖动，新队列容量立即在 `GET /api/v1/system/health/resources` 与 `/metrics` 生效。
7. **停机死线（exit 71）、断电崩溃感知与物理控制防重放验收**：
   - **正常停机**：发送 `SIGTERM`，验证日志严格按 `Web停 → 南向&外部插件停 → 北向排空 → SQLite WAL checkpoint 关闭 → 日志刷盘 → .last-exit.json 写入` 顺序完成，退出码 `0`，下次启动 `previousExitOutcome == "clean"`；
   - **死锁兜底**：在测试探针中注入永久阻塞的驱动 `stop()`，设 `shutdown_timeout_ms = 3000` 并发送 `SIGTERM` → 断言 `ProcessDeadline` OS 线程在 `3.0s ± 0.2s` 精确触发 **`exit(71)`**，绝不僵死；
   - **异常崩溃恢复与控制红线**：在物理控制落盘 `OperateSent` 后对进程发 `SIGKILL`，重启后断言 `previousExitOutcome == "unconfirmed_crash"`、`ng_gateway_process_previous_crash == 1`，且该笔控制记录自动进入 `indeterminate` 态、**严禁自动重放**直至操作员显式核销。
