# ng-gateway 深度架构审计报告 — 维度 2：过度设计（Over-Engineering）

> **审计范围**：`ng-gateway` 仓库根目录 全仓（52 个首方 workspace crate、903,005 行首方 Rust 代码 + 29 个 `third-party/` 自维护 fork、1,428,962 行第三方 Rust 代码）  
> **审计原则**：只读审计；零妥协设计观（不考虑最小变更、兼容包袱或 re-export，一切以高质量、高性能、业务闭环、语义精准和业界最佳实践为准）；实事求是区分“工业物联网网关刚需的严谨性”与“脱离场景的过度工程”。

---

## 一、执行摘要（Executive Summary）

`ng-gateway` 的核心业务目标非常清晰：它是一款面向边缘侧的高性能工业物联网网关，负责南向工业协议采集（Modbus / S7 / OPC UA / IEC 104 / IEC 61850 / DNP3 / EtherNet/IP / MC / DL/T645 / CJ/T188）、边端状态缓存与控制下发、以及北向数据转发（Kafka / Pulsar / ThingsBoard MQTT / OPC UA Server）和本地 Web 管理。

然而，代码库当前已膨胀为一个总计 **233 万行 Rust 代码**（其中首方 **903,005 行 / 52 个 crate / 2,433 个 `.rs` 文件**，自维护第三方 fork **1,428,962 行 / 29 个目录**）、本地 SQLite 包含 **72 张生产表与 131 个数据库触发器** 的超级巨兽。

本次深度源码审计发现，体量失衡并非源于工业协议本身的复杂度（全部 6 个协议栈 + 10 个南向驱动 + 4 个北向插件加起来仅占首方代码的 **26.6%**，约 24 万行），而是由 **四大系统级过度设计母体** 驱动：

1. **把“离线工程组态软件 + 企业级变更审批流”硬塞进边缘网关运行时**  
   不仅在运行时内嵌了 IEC 61850 XSD 1.0/1.1 完整校验引擎（网关每次启动竟自 fork 18 次探针子进程做语法自检）、OOXML 严格字面量拒绝公式的电子表格解析器，还为设备接入建了 **23 张表 + 66 个触发器** 的草稿/原件封存/候选分页/字节级存储会计子系统，甚至把最基础的 `POST/PUT/DELETE /api/channel` 管理 CRUD 全强制绑上两阶段“提案→预览→确认”审批与 `retained_driver_fields` 字段级差分协议。
2. **“全进程每字节事前预订 + 32 套细粒度配额”的航空航天级内存计费偏执**  
   以 `ng-gateway-runtime` 的 `ByteBudget` / `ByteLease` 为中心，全仓构建了 **32+ 个独立在线可调配额家族**（细致到“Web TLS PEM 配额”、“Web UI 准备配额”、“工程对比配额”），要求 HTTP 接入、静态 UI、压缩算法、SQLite、插件回调在每次 `Vec::reserve` 扩容前都必须完成字节级预租与精确归还。正是这套偏执直接催生了自建 `ng-gateway-compression`（2.5k 行）、自建 CAS 静态 UI 交付系统（4.7k 行）、5.8k 行 Web Ingress 准入层，并迫使团队 fork 维护 `tokio`、`sea-orm`、`sqlx-sqlite`、`actix-http`、`h2`、`flate2`、`http_02`、`triomphe` 等近 20 个底层基础库。
3. **为 14 个同仓内置驱动/插件强行维护 35,000+ 行手写 C ABI v5 动态加载底座**  
   所有 10 个南向驱动与 4 个北向插件均为本仓一等成员且文档明文要求“每次 SDK 更新必须重编宿主及全部内置驱动/插件”，却仍强行跨越 1,853 行手写 C 头文件、19k 行 `sdk/ffi` 和 13.6k 行 `ng-gateway-native` 做 `dlopen` 加载、跨 ABI 内存租赁、代次围栏和 ABI JSON 基准核对，付出了极高的复杂度与 `unsafe` 维护税，却几乎未换来真正的二进制解耦价值。
4. **教条式 6–8 层模型复制 + 穿孔 52 个生产文件的“自证观测肿瘤”**  
   一个普通的 `Channel` / `Point` 对象在系统内衍生出 56–68 个公共类型，枚举值在不同 crate 间连续多次 `.into()` 机械搬运；同时，高达 175k 行的 `ng-gateway-xtask` 治理与自证验证体系反向污染生产代码，通过 `#[cfg(ng_measurement)]` 穿透 **52 个首方源码文件**，植入 3,602 行专用测量代码，甚至在核心北向路由中硬编码 `"RTU_0_0"`、`"p1-0-"` 等特定测试用例名称与 26 MB 预分配二进制追踪缓冲区。

### 瘦身重构目标预期（零妥协方案）

| 维度 | 当前现状 | 重构目标架构 | 削减幅度 |
| :--- | ---: | ---: | ---: |
| 首方 Rust 总代码量 | **903,005 行**（生产 `src/` 647,655 行） | **~220,000 – 280,000 行** | **↓ 69% – 76%** |
| 首方 Workspace Crate 数 | **52 个** | **12 – 16 个** | **↓ 70%+** |
| 本地 SQLite 生产表 / 触发器 | **72 张表 / 131 个触发器** | **12 – 15 张表 / 0 个业务会计触发器** | **↓ 80% / ↓ 100%** |
| 自维护基础库 Fork（非协议栈） | **~16 个**（`tokio`/`sea-orm`/`h2`/`flate2` 等） | **0 个**（全回归上游 crates.io） | **↓ 100%** |
| 手写 C ABI FFI 胶水层 | **~35,000 行**（含 1,853 行 `.h`） | **0 行**（内置静态编入；外置走 gRPC/Wasm） | **↓ 100%** |
| 生产代码内 `ng_measurement` 注入 | **52 个文件 / 3,602 行专用观测模块** | **0 行**（回归标准 `tracing` + Prometheus） | **↓ 100%** |

---

## 二、全局复杂度热力图与量化盘点

### 2.1 首方 52 个 Crate 体量归因账单

通过扫描 [Cargo.toml](../../../Cargo.toml#L1-L70) 中全部 52 个首方成员 crate（排除 `third-party/` 的 10 个 workspace 成员和 19 个 excluded patch crate），代码分布呈现极端的**“底座治理重于核心业务、外围包装大过协议本体”**倒挂结构：

| 架构分层 / 类别 | Crate 数 | 总 Rust 行数 | `src/` 行数 | 占首方总行数 | 复杂度诊断 |
| :--- | ---: | ---: | ---: | ---: | :--- |
| **验证与工程治理**（`xtask` + `xtask/peers` + `tests/support` + `bench`） | 4 | **175,410** | 147,513 | **19.4%** | 超过整个 `ng-gateway-core`，反向驱动生产代码膨胀 |
| **网关核心与运行时**（`core` + `app` + `bin` + `runtime` + `storage` + `common` + `utils` + `macros`） | 8 | **184,715** | 115,220 | **20.5%** | `core` 达 150.5k，内含 19k 网络管理、19k 工程/投运 |
| **数据访问层**（`ng-gateway-repository`） | 1 | **77,007** | 53,621 | **8.5%** | 仅 `commissioning`+`control`+`quota` 就占去绝大部分 |
| **Web / UI / 压缩 / PKI**（`web` + `ui-artifact` + `ui-manifest` + `compression` + `pki`） | 5 | **81,945** | 52,283 | **9.1%** | 含 5.8k Ingress、4.7k UI 交付、2.5k 自建压缩、2.2k 配额 API |
| **模型与契约分层**（`domain` + `contracts` + `models` + `error`） | 4 | **58,292** | 56,785 | **6.5%** | 高度同构的 DTO/Domain/Port/Model 重复定义 |
| **插件 ABI / SDK / 编解码 / 传输**（`sdk` + `native` + `plugin-wire` + `plugin-runtime` + `northward-codec` + `southward-transport`） | 6 | **78,311** | 63,316 | **8.7%** | `sdk/ffi` (19k) + `native` (13.6k) 构成 35k+ FFI 重负 |
| **工程与 XSD 引擎**（`xsd` + `engineering/iec61850` + `engineering/opcua-codegen`） | 3 | **6,083** | 4,357 | **0.7%** | 驱动了 `core/engineering` 13.4k 的重型运行时校验 |
| **纯协议栈**（`ng-gateway-protocols/*` 6 个） | 6 | **83,465** | 50,416 | **9.2%** | 其中 `iec61850` 单协议占 64.5k（含大量工程/观测建模） |
| **南向驱动**（`ng-gateway-southward/*` 10 个） | 10 | **113,521** | 71,545 | **12.6%** | 核心价值资产，但 `iec61850` 占 38k，受 ABI/配额胶水拖累 |
| **北向插件**（`ng-gateway-northward/*` 4 个） | 4 | **43,378** | 32,092 | **4.8%** | 核心价值资产（ThingsBoard/Pulsar/OPC UA Server/Kafka） |
| **产线工具**（`device-label`） | 1 | **878** | 507 | **0.1%** | 独立边缘产线工具 |
| **首方合计** | **52** | **903,005** | **647,655** | **100.0%** | **纯协议+驱动+北向仅占 26.6%，其余 73.4% 为底座与治理** |

> **补充：第三方 Fork 生态债务**  
> 仓库 `third-party/` 目录额外背负了 **29 个自维护上游 fork，共计 1,428,962 行代码**，其中包括 `tokio` (141.8k)、`sea-orm` (70.9k)、`h2` (38.8k)、`aws-lc-rs` (32.7k)、`actix-http` (28.9k)、`http_02` (15.3k)、`futures-intrusive` (13.0k)、`sqlx-sqlite` (11.8k)、`flate2` (9.1k)、`jmespath` (6.5k)、`actix-server` (4.5k)、`triomphe` (4.2k)。查看 [Cargo.toml](../../../Cargo.toml#L96-L157) 的 `[patch.crates-io]` 注释可见，绝大多数基础库 fork 并非上游有通用功能 Bug，而是为了强行实现本项目私有的“字节级准入拒收、精确析构顺序和取消时不 FINISH”约束。

### 2.2 核心业务 Crate 内部热点分布

```text
ng-gateway-core/src (92,224 行，精确生产代码 ~75k 行)
├── network/            19,164 行 (20.8%)  <-- 宿主机 Linux NM / macOS Wi-Fi AP 事务管理！比采集还大
├── southward/          18,361 行 (19.9%)  <-- CoW 状态库、接入、原生驱动桥接
├── northward/          16,286 行 (17.7%)  <-- 仅 latest_delivery.rs 单文件 4,442 行！
├── engineering/        13,424 行 (14.6%)  <-- IEC 61850 命名空间、SCL/NSD/MMS 离线工程编译与 XSD 沙箱
├── commissioning/       5,605 行 ( 6.1%)  <-- 草稿、工作簿、发布、被动窗口核验
├── control + runtime/   5,676 行 ( 6.2%)  <-- control/mod.rs 单文件 2,392 行，control_runtime 1,930 行
├── gateway/             3,608 行 ( 3.9%)  <-- 网关编排入口
├── configuration/       2,567 行 ( 2.8%)  <-- 两阶段配置发布与恢复协调
├── auth/                2,423 行 ( 2.6%)  <-- 认证/会话/吊销
└── collector+plan/      1,541 行 ( 1.7%)  <-- 真正的核心轮询采集引擎竟只占 1.7%！

ng-gateway-repository/src (53,621 行)
├── commissioning/      14,836 行 (27.7%)  <-- 42 个文件，草稿/选点/对比/字节会计/退休清理
├── persistence/         9,281 行 (17.3%)  <-- 57 个文件，含 72 张表与 131 个触发器
├── control_operation/   6,589 行 (12.3%)  <-- 控制状态机、占用、声明、反馈持久化
├── control_authority/   2,775 行 ( 5.2%)  <-- 控制路由授权账本
├── channel_config/      2,537 行 ( 4.7%)  <-- 通道修订与 retained_driver_fields 投影
├── engineering_pub/     1,507 行 ( 2.8%)  <-- 工程发布文档/依赖/容量
└── 核心 9 实体 CRUD     ~7,100 行 (13.2%) <-- channel/device/point/action/app/app_sub/driver/plugin/user
```

**触目惊心的对比**：作为一台工业物联网数据采集网关，核心轮询调度引擎 `collector + collection` 仅 **1,541 行**，而塞在同一个 `core` 里的宿主机 Wi-Fi/AP/NetworkManager 管理代码（**19,164 行**）和离线工程/投运/配置审批代码（**21,596 行**）分别是它的 **12.4 倍** 和 **14.0 倍**！

### 2.3 SQLite 72 张生产表的严重失衡

扫描 `ng-gateway-repository/src/` 全部生产建表语句，边缘网关本地 SQLite 竟包含 **72 张生产表** 与 **131 个 `CREATE TRIGGER`**：

- **真正属于物联网网关核心拓扑与配置（9 张，占 12.5%）**：`channel`、`device`、`point`、`action`、`driver`、`plugin`、`app`、`app_sub`、`app_ext`。
- **设备接入 / 离线工程 / 配置审批 / 核验（28 张，占 38.9%）**：仅 [commissioning.sql](../../../ng-gateway-repository/src/persistence/installation/commissioning.sql#L1-L120) 单个文件就有 **23 张表、66 个触发器、25 个索引**，包含 `commissioning_draft`、`commissioning_source`、`commissioning_candidate`、`commissioning_iec61850`、`commissioning_intent`、`commissioning_preview`、`commissioning_comparison`、`commissioning_edit`、`commissioning_prune`、`commissioning_storage`、`channel_revision`、`configuration_change`、`configuration_change_channel`、`configuration_member`、`activation_attempt`、`verification_run`、`verification_evidence`、`verification_storage`、`verification_compaction`、`feedback_definition`、`operation_feedback`，外加 `engineering_asset*` / `engineering_publication*` 等 6 张表与 `channel_configuration`。
- **控制操作 / 物理授权 / 暴露控制 / Broker 接入（13 张，占 18.1%）**：`control_operation`、`control_operation_event`、`control_operation_claim`、`control_operation_capacity`、`control_operation_occupancy`、`control_operation_discovery`、`control_authority`、`control_authority_event`、`control_authority_route_binding`、`control_exposure`、`control_exposure_event`、`broker_ingress`、`broker_ingress_usage`。
- **资源配额变更与告警采样（8 张，占 11.1%）**：`resource_quota_change`、`app_queue_quota_change`、`quota_alarm`、`quota_alarm_event`、`quota_alarm_rule`、`quota_alarm_rule_event`、`quota_alarm_app_sample`、`quota_alarm_app_history_budget`。
- **企业级 RBAC / Casbin / 会话 / CRL / 引导见证（14 张，占 19.4%）**：`user`、`role`、`menu`、`relation`、`casbin`、`branding`、`auth_identity`、`auth_policy_state`、`auth_session`、`auth_user_state`、`security_crl_generation`、`gateway_boot`、`gateway_run`、`gateway_writer_witness`。

### 2.4 业界主流高性能工业物联网网关 / 边端数据管道横向标杆对照

| 对比维度 | **EMQX Neuron / NeuronEX**（工业 IIoT 网关标杆） | **Datadog Vector**（Rust 高性能数据管道标杆） | **Redpanda Connect / Bento**（高吞吐流管道标杆） | **EdgeX Foundry**（微服务边缘网关） | **ng-gateway**（当前现状） |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **实现语言与资源占用** | C 核心 + Go/Web 面板；核心内存 **<10 MB**，函数约束 <80 行 | 纯 Rust + Tokio；单二进制静态编入，零拷贝高吞吐 | Go 单二进制；全量连接器编译产物 ~120 MB | Go 多微服务（Device/Core/App Service） | Rust；首方 90 万行 + 143 万行 fork，Release Full LTO 中间产物高达 50–100 GB（见 [Cargo.toml](../../../Cargo.toml#L469-L470)） |
| **插件与扩展机制** | C 语言原生 `.so` 动态库（因 C 天生具备稳定 ABI，且用于闭源商业驱动隔离）；便携扩展用 Python/IPC | **全部内置组件静态编译进单二进制**（Rust trait 零成本抽象），不做 `.so` FFI；逻辑扩展用 VRL 沙箱脚本 / `exec` 子进程 | Go 原生静态编译 + **动态插件走 gRPC over Unix Socket**（跨语言、进程隔离）+ Wasm | 独立协议微服务（Device Service），通过 HTTP/消息总线解耦 | **所有 14 个自研内置驱动/插件全走手写 C ABI v5 `cdylib`**（35k+ 行 FFI 胶水），且每次 SDK 改动仍须全量重编 |
| **配置模型与生效模式** | Node → Group → Tag 三层扁平模型；REST/Web UI 修改后**直接持久化 JSON/SQLite 并热更新**，支持整包导入导出 | 声明式 YAML/TOML 拓扑图，启动或 reload 时整体校验无环后原子切换 | 声明式配置 + 原子重载 | TOML 配置 + YAML Device Profile，Metadata 服务直接更新下发 | **强制全员两阶段审批**（连改个通道名都要提议→预览→确认+`retained_driver_fields`），72 张表维护草稿/原件/修订/存储份额 |
| **工程文件与 XSD 校验** | 网关仅做实用/容错点表导入（Excel/JSON/CSV）；IEC 61850 严格 XSD 校验交由离线 IED Configurator（如 Siemens Configurator / Omicron IEDScout） | 静态 schema 校验配置，无重型外部 XML Schema 沙箱子进程 | 轻量结构校验 | Device Profile YAML 校验 | **在网关运行时内置完整 XSD 1.0/1.1 引擎**，启动自 fork 18 次探针子进程，拒绝含公式的 XLSX，把离线组态工具塞进边端 |
| **内存与背压控制** | 固定池/有界通道 + OS/容器级内存限额 | 有界内存队列 + **磁盘溢出缓冲** + 上游背压 | 事务型 in-process 背压 + ack 确认 | 消息总线（Redis/MQTT）有界队列 | **全进程每字节 `ByteBudget`/`ByteLease` 事前预订** + 32 套在线配额热调 + fork 16 个基础库改写分配/释放语义 |

---

## 三、逐项过度设计深度解剖

---

### 专题 1：设备接入、工程编译与配置发布（把离线组态软件与审批流塞进边缘网关）

#### 1.1 现状与代码证据
当前围绕“如何把一个设备及其点位配进网关”，横跨了 **5 个 crate、超过 35,000 行生产代码、28 张 SQLite 表与 66+ 个数据库触发器**：

1. **所有日常 CRUD 被强行劫持为两阶段变更审批流**：  
   在 [ng-gateway-web/src/api/boot/channel/mod.rs](../../../ng-gateway-web/src/api/boot/channel/mod.rs#L421-L585) 中，即使是普通的 `POST /channel`、`PUT /channel`、`DELETE /channel/{id}`、`PUT /channel/change-status`，也全部返回 `EditReviewView`——调用 `editor.propose(&state, ...)` 先将变更序列化写入 `commissioning_draft` + `commissioning_preview` + `commissioning_edit` 表，要求客户端再走一遍确认提交流程才能落库激活。
2. **反直觉的 `retained_driver_fields` 字段级差分协议**：  
   如 [docs/architecture/engineering.md](../../../docs/architecture/engineering.md#L48) 与 [ng-gateway-domain/src/domain/channel.rs](../../../ng-gateway-domain/src/domain/channel.rs#L78-L129) 所示，`PUT /api/channel` 强制客户端同时提交 `driver_config` 与 `retained_driver_fields`（未编辑的顶层字段白名单），两边未列即删除，原因仅仅是为了不把大型 IEC 61850 报告映射表回传给普通表单。一个本该通过把大映射表拆分独立子资源（或标准 JSON Merge Patch）解决的 API 设计问题，被扭曲成了所有协议通道都要承担的特殊状态机。
3. **网关运行时自 fork 进程跑完整 XSD 1.0/1.1 校验引擎（启动 18 次探针）**：  
   - [ng-gateway-core/src/engineering/validator.rs](../../../ng-gateway-core/src/engineering/validator.rs#L53-L108) 定义了 **9 组（正反共 18 个）** IEC 61850 SCL（Edition 1/2/2.1/2.2）与 NSD（2016/2017B5/2017B6）的 XSD 探针；每次网关启动都用 `prlimit --as=... --cpu=... --nproc=1:1 -- /proc/{pid}/exe`（[validator.rs](../../../ng-gateway-core/src/engineering/validator.rs#L121-L165)）或 macOS 上专门持句柄防 inode 复用并在每次执行前比对 `dev/ino/len/ctime/ctime_nsec`（[worker_image.rs](../../../ng-gateway-core/src/engineering/worker_image.rs#L35-L73)）启动自身二进制的 [ng-gateway-xsd](../../../ng-gateway-xsd/src/lib.rs#L16-L30) 沙箱模式。
   - [ng-gateway-core/src/commissioning/workbook.rs](../../../ng-gateway-core/src/commissioning/workbook.rs#L22-L164) 对工程 Excel 实施严格字面量检查（有公式即拒绝）、行级内存峰值估算（`value_bound_from_slice`），并把“每个单元格转化两遍（先全量校验、再分页搬运）”写进生产注释。
4. **数据库层的字节级存储会计与 66 个触发器**：  
   - [commissioning.sql](../../../ng-gateway-repository/src/persistence/installation/commissioning.sql#L1-L120) 为草稿、原件、候选、选点块（按 512 位块切分 `commissioning_intent`）、工作表、预览、对比、修订、受保护存储配额建立了 23 张表和 66 个 `BEFORE INSERT/UPDATE/DELETE` 触发器。
   - [accounting.rs](../../../ng-gateway-repository/src/commissioning/storage/accounting.rs#L14-L53) 甚至使用长达 40 行的嵌套子查询，按每行加 `256`、`192`、`128`、`96` 字节固定表头开销精确校验 SQLite 表的“逻辑存储份额”，并区分 `Activity::Onboarding` 与 `Activity::Editing` 各保护 `min(max_source_bytes / 8, 1 MiB)`。
   - 为在 SQLite 里翻看 10 万条候选点位，文档专门要求强制 `INDEXED BY` 约束和短事务流式分页释放锁（[engineering.md](../../../docs/architecture/engineering.md#L38-L45)）。

#### 1.2 真实业务需求 vs 过度设计边界
- **边缘网关真实需要的能力**：
  1. 直观可靠的通道/设备/点位/动作 CRUD，带输入校验、事务落盘与热加载生效；
  2. 支持批量导入导出（CSV/XLSX 点表、IEC 61850 SCD/ICD/CID 实用解析、OPC UA 节点浏览），解析器具备基础容错与文件大小上限即可；
  3. 配置变更留存轻量版本历史（如最近 N 份完整通道 JSON 快照），支持一键回滚到上一可用版本。
- **严重越界的过度设计**：
  1. 把变电站离线系统配置器（如 Siemens IEC 61850 System Configurator / Omicron IEDScout）的严格 XSD 1.0/1.1 规范审计职责搬进边缘网关进程，甚至靠启动 18 次沙箱子进程做自检；
  2. 在单机 SQLite 上复刻企业级 Git/工单审批系统（草稿多版本、原件永久不可删封存、候选 10 万行游标、预览摘要防篡改、字节级存储会计与双份额预留）；
  3. 用两阶段“提案→确认”污染所有普通 CRUD，让前后端每次改一个轮询周期都要走草稿表和预览表。

#### 1.3 业界标杆对照
工业电力自动化界的标准分工非常明确：**离线工程工具（IED Configurator）负责严格的 SCL XSD 合规校验、GOOSE/SV 拓扑交叉验证并导出合格的 SCD/CID；边缘网关/规约转换器（如 NeuronEX、主流变电站数据集中器）采用轻量、容错的 SCL 解析器提取 MMS 路径、Dataset 和 RCB 映射即可**——因为现场厂商的 ICD/CID 文件经常带有私有扩展，过度严格的 XSD 校验反而会导致现场合法设备“拒不接入”。至于点位导入与通道配置，NeuronEX 与 ThingsBoard Gateway 均采用**直接校验→原子落盘→驱动热重载**模式，配置历史通过简单快照文件或单张版本表解决。

#### 1.4 大刀阔斧的目标重构架构
- **彻底剥离离线工程与 XSD 引擎**：删除 `ng-gateway-xsd`、`ng-gateway-core/src/engineering/validator.rs`、`worker_image.rs` 及 `xsd-schema` 依赖；若产品确需 IEC 61850 XSD 合规校验工具，拆出为独立的**离线 CLI/桌面工程工具**，不再进入网关二进制和启动链路。
- **废除两阶段 CRUD 审批流与 `retained_driver_fields`**：
  - `POST/PUT/DELETE /api/channel|device|point|action` 恢复为直接同步事务写入 + 热激活；
  - 将 IEC 61850 大型报告/GOOSE 映射表从 `channel.driver_config` JSON 中抽离为独立子表或子端点（如 `PUT /api/channel/{id}/iec61850-mappings`），彻底消灭 `retained_driver_fields`。
- **将 28 张表 + 66 个触发器的 Commissioning/Engineering 子系统压缩为 2 个轻量能力**：
  1. **无状态导入/浏览预览接口**：上传 XLSX / SCL 或在线浏览 OPC UA/IEC 104 后，解析器直接在内存中返回结构化点位列表（支持合理大小上限，如 20 MB 文件），前端勾选后一次性 `POST /api/channel/{id}/topology/batch` 事务写入，**不建草稿表、不建候选表、不建原件封存库、不做数据库字节会计**。
  2. **轻量配置快照表（1 张 `config_snapshot` 表）**：每次拓扑变更自动存一份紧凑 JSON 快照（保留最近 20 版），支持 diff 查看与一键回滚。
- **代码收益**：预计直接消除 **~32,000+ 行**首方生产代码、**27 张 SQLite 表**和 **66 个触发器**。

---

### 专题 2：控制下发、物理授权与被动核验体系（把单次遥控做成分布式金融清结算）

#### 2.1 现状与代码证据
工业控制（写点 / 执行动作 / 遥控分合闸）在当前架构中被扩写为庞杂的多层状态机和事后核验体系：
- **核心代码膨胀**：[ng-gateway-core/src/control/mod.rs](../../../ng-gateway-core/src/control/mod.rs#L1-L250) 单文件 **2,392 行**，[control_runtime/mod.rs](../../../ng-gateway-core/src/control_runtime/mod.rs) **1,683 行**，加上 `feedback/`（912 行）、`admission.rs`（254 行）、`evidence.rs`（188 行），以及仓储层 `control_operation/`（6,589 行）+ `control_authority/`（2,775 行）+ 核验模块 `commissioning/verification/`（1,578 行 + 仓储 `verification/` 1,095 行），**控制与核验链路总计超过 17,400 行生产代码**，占据 **17 张 SQLite 表**（13 张控制/授权表 + 4 张核验表）。
- **极端细化的“证据字节预算探测器”**：[ng-gateway-core/src/control/evidence.rs](../../../ng-gateway-core/src/control/evidence.rs#L71-L163) 在初始化时虚拟构造一条最大长度 `ControlOperationEvent` 序列化算头字节，再通过自定义 `Probe: io::Write` 逐字节流式检查驱动返回的 JSON 证据的字节数、嵌套深度和节点数，以防止审计记录超限。
- **把“析构顺序”写进控制调用结构体**：[control/mod.rs](../../../ng-gateway-core/src/control/mod.rs#L106-L120) 为了保证业务数据先于 `DataLease` 释放，专门包装了 `RetainedControlInvocation<F>` 和 `BackingOwner<NGResult<()>, Shared<DataLease>>`；同时 [control/feedback/mod.rs](../../../ng-gateway-core/src/control/feedback/mod.rs#L94-L185) 不仅为每次遥控创建被动状态观察任务，还专门建立了一套独立的后台 `recover_lost` 守护协程、预分配 `VecDeque` 和 `Settlement(OwnedPermit<FeedbackCompletion>)` 利用 `Drop` 抢救被取消观察者的数据库待决行。
- **投运被动核验子系统**：[ng-gateway-core/src/commissioning/verification/mod.rs](../../../ng-gateway-core/src/commissioning/verification/mod.rs#L48-L215) 在每次配置激活后还要开启独立的异步监督窗口，分别向南向状态存储和北向目的端注入观测回调，收集点位真实采样与下游字段回执并落库 `verification_run` / `verification_evidence` / `verification_storage` / `verification_compaction`。

#### 2.2 真实业务需求 vs 过度设计边界
- **工业网关真正必需的控制严谨性（必须保留！）**：
  1. **防误动与鉴权**：明确的 RBAC 控制权限校验、按设备/点位配置是否允许写入（`AccessMode::Write/ReadWrite`）；
  2. **幂等与防重放**：通过客户端传入的 `request_id`（短期内存/DB 去重）防止网络重试导致重复合闸；
  3. **并发互斥**：同一控制目标（如同一开关点位或 IEC 61850/104 SBO 通道）禁止并发下发冲突指令；
  4. **协议原生两步控（SBO）与超时**：严格遵循 IEC 104 / IEC 61850 / DNP3 的 Select-Before-Operate 状态机，带明确绝对超时，返回清晰的终态（成功 / 明确失败 / 超时结果未知）；
  5. **操作审计日志**：记录“谁在何时、通过何来源（Web/北向 App）、对哪个设备点位下发了什么值、驱动返回了什么结果”。
- **过度设计的冗余层**：
  1. 把控制生命周期拆进 13 张表（单独的 `claim`、`occupancy`、`capacity`、`discovery`、`authority`、`authority_event`、`authority_route_binding`、`exposure`、`exposure_event`、`broker_ingress`、`broker_ingress_usage`）；
  2. 为一条几百字节的审计结果写流式 JSON AST 节点预算器（直接截断超长诊断字符串至 4 KB 即可）；
  3. 把“遥控后是否看到遥信变位”的业务逻辑做成网关内置重型持久化反馈恢复引擎（工业现场通常由 SCADA/EMS 或边缘规则引擎比对遥信闭环，网关最多提供可选的简单同步等待/异步事件通知，无需建持久反馈状态机与恢复队列）；
  4. 投运后的独立 `verification` 证据落库子系统（现场调试通过实时监控 WS 页面看点位质量与值变化即可完成验证，无需维护一套常驻窗口监督器和压缩表）。

#### 2.3 目标重构架构
- **控制表从 17 张砍至 1 张 `control_audit_log`**（记录 `request_id` 唯一索引、`actor`、`source`、`target`、`payload`、`phase`、`status`、`error`、`created_at`、`finished_at`）。
- **运行时控制协调器瘦身为 ~500 行清晰逻辑**：
  - 内存 `DashMap<ControlLockKey, InFlightOp>` 实现目标级并发互斥与短周期 `request_id` 幂等；
  - 统一的超时 `tokio::time::timeout` + 驱动 `execute_control` 调用（协议内部封装 SBO 语义）；
  - 控制执行独立于 HTTP 连接生命周期（`tokio::spawn` 确保客户端断连不会半路撕裂 SBO 操作），结束后异步写一条审计日志；
  - 彻底删除 `commissioning/verification/`（4 张表）、`control/evidence.rs`、`control/feedback/` 持久化恢复队列及 `control_authority*` 路由绑定表。

---

### 专题 3：教条式多层模型冗余（Model Proliferation & Translation Tax）

#### 3.1 现状与代码证据
受“严格六边形/整洁架构 + 依赖倒置”的教条式约束，系统在业务模型上叠了 **6 到 8 层近乎同构的结构体**。全仓 8 个核心分层 crate 统计结果令人震惊：

| Crate | `pub struct` | `pub enum` | `pub trait` | `From` / `TryFrom` 实现数 | 生产代码行数 |
| :--- | ---: | ---: | ---: | ---: | ---: |
| `ng-gateway-models` | 64 | 46 | 0 | 42 | 6,169 |
| `ng-gateway-domain` | **650** | **250** | **108** | **94** | **33,494** |
| `ng-gateway-contracts` | **218** | 59 | 0 | 9 | 8,595 |
| `ng-gateway-sdk` | **361** | 79 | 41 | 47 | 35,939 |
| `ng-gateway-native` | 63 | 12 | 3 | 3 | 10,598 |
| `ng-gateway-repository` | 169 | 59 | 7 | 66 | 45,870 |
| `ng-gateway-web` | 123 | 17 | 7 | 23 | 41,348 |
| `ng-gateway-core` | 244 | 37 | 2 | 8 | 61,525 |
| **8 层合计** | **1,892** | **559** | **168** | **292** | **243,538** |

仅核心的 7 个物联网概念，在 8 个 crate 中就衍生出 **416 个公共类型**：
- **`Channel`：56 个类型** | **`Device`：58 个类型** | **`Point`：68 个类型** | **`Action`：38 个类型** | **`App`：123 个类型** | **`Driver`：51 个类型** | **`Plugin`：32 个类型**

追踪一个最普通的 `Channel` 对象穿过系统的完整“翻译之旅”：
1. **ORM 实体层**：[ng-gateway-repository/src/persistence/channel.rs](../../../ng-gateway-repository/src/persistence/channel.rs#L27-L47) 定义 `persistence::channel::Model`，使用专属 `StoredCollectionType` / `StoredReportType` / `StoredStatus`。
2. **仓储快照层**：[ng-gateway-repository/src/channel/read.rs](../../../ng-gateway-repository/src/channel/read.rs#L356) 定义 `ChannelSnapshot`。
3. **领域与端口层**：[ng-gateway-domain/src/domain/channel.rs](../../../ng-gateway-domain/src/domain/channel.rs#L32-L90) 定义 `ChannelInfo`、`NewChannel`、`UpdateChannel`，同时 [ng-gateway-domain/src/ports/channel_read.rs](../../../ng-gateway-domain/src/ports/channel_read.rs#L25) 又定义 `ChannelFields`；且 `domain` 拥有自己一套 `enums::common::{CollectionType, ReportType, Status}`。
4. **Web 契约 DTO 层**：[ng-gateway-contracts/src/management/channel.rs](../../../ng-gateway-contracts/src/management/channel.rs#L23-L320) 再次几乎一字不差地定义了 `ChannelDetailView`、`ChannelCreateRequest`、`ChannelUpdateRequest`、`ChannelConnectionPolicyView`、`ChannelConnectionPolicyRequest` 等 14 个类型，字段退化回裸 `i16` 和 `DecimalU64`，还要在 Web handler 里手写大段字段搬运（见 [channel/mod.rs](../../../ng-gateway-web/src/api/boot/channel/mod.rs#L439-L535)）。
5. **SDK 模型层**：[ng-gateway-sdk/src/southward/model.rs](../../../ng-gateway-sdk/src/southward/model.rs#L25-L42) 再次定义一模一样的 `ChannelModel`，并自带第三套 `sdk::southward::types::{CollectionType, ReportType, Status}`！结果在 [persistence/channel.rs](../../../ng-gateway-repository/src/persistence/channel.rs#L77-L80) 出现了令人哭笑不得的**二次枚举级联转换**：
   ```rust
   collection_type: CollectionType::from(value.collection_type).into(),
   report_type: ReportType::from(value.report_type).into(),
   status: Status::from(value.status).into(),
   ```
6. **FFI 跨边界传输层**：[ng-gateway-sdk/src/ffi/driver_properties.rs](../../../ng-gateway-sdk/src/ffi/driver_properties.rs#L98-L125) 为了过 C ABI 又定义了一遍 `ffi::driver_properties::Channel<Name, Policy>`！
7. **Core 运行时层**：[ng-gateway-core/src/southward/mod.rs](../../../ng-gateway-core/src/southward/mod.rs#L127) 与 `topology/mod.rs` 再包成 `ChannelInstance`、`ValidatedChannelConfiguration`、`ChannelTopologySnapshot`。

此外，`ng-gateway-domain/src/ports/` 单独写了 **39 个文件、5,076 行 Trait 端口定义**（`ChannelRead`、`DeviceRead`、`ActionReader`、`DriverReader`、`CommissioningStore` 等），绝大多数端口在全仓**只有一个 SQLite 实现**，纯粹为了满足“Core 不依赖 Repository”的架构教条而付出数千行 `async_trait` 动态分发和中间转换成本。

#### 3.2 真实业务需求 vs 过度设计边界
- **真实需要**：清晰的“外部 API 边界（输入校验 + 序列化稳定）”与“内部运行时表示（面向高频采集优化的扁平索引/槽位结构）”的分离。
- **过度设计**：把同一套业务数据结构在 `models` / `domain` / `contracts` / `sdk` / `ffi` / `repository` 之间复制 6 份，且为单一 SQLite 后端维护上百个抽象 `Port` Trait。

#### 3.3 目标重构架构
- **合并 4 个碎片模型 crate（`models` + `domain` + `contracts` + `error`）为单一精干的 `ng-gateway-model`（或 `ng-gateway-types`）**：
  - 所有基础枚举（`Status`、`CollectionType`、`ReportType`、`DataType`、`AccessMode`）全仓**唯一定义**，直接支持 `serde`、`schemars`（按需 feature）与 `sea-orm::DeriveActiveEnum`，零枚举转换！
  - `Channel`、`Device`、`Point`、`Action`、`App` 等配置实体在 API、Core、SDK 之间直接复用核心结构体（仅在确有差异处用 `Create*` / `Update*` 或 `#[serde(skip_deserializing)]` 区分运行时只读视图字段），彻底消灭 `ng-gateway-contracts`（13.5k 行）和 `ng-gateway-domain` 中 70% 的机械包装。
- **废除“单实现”端口 Trait 抽象**：`ng-gateway-repository` 直接提供强类型 `Store`（基于 SQLite/sqlx），由 `core` 直接调用（测试直接用内存 SQLite `:memory:`，比手写 Mock Port 更真实且零样板），预计直接砍掉 **5,000+ 行** `ports/` 胶水。

---

### 专题 4：CDYLIB C ABI v5 动态插件架构（35,000+ 行手写 FFI 巨兽）

#### 4.1 现状与代码证据
这是全仓技术选型上**投入产出比最低**的架构决策之一：
- **所有 14 个自研内置驱动和北向插件都被强行做成 `cdylib`**：扫描全部 `ng-gateway-southward/*/Cargo.toml`（10 个）和 `ng-gateway-northward/*/Cargo.toml`（4 个），全部强制声明 `crate-type = ["cdylib", ...]`。
- **令人窒息的 FFI 基础设施体量**：
  - [ng-gateway-sdk/abi/ng_gateway_plugin_v5.h](../../../ng-gateway-sdk/abi/ng_gateway_plugin_v5.h#L1-L250)：单个手写 C ABI 头文件长达 **1,853 行**，定义 36+ 个细碎 `NG_STATUS_*` 状态码、15 个控制推进阶段码、内存租约/回收回调表、跨语言异步操作句柄。
  - `ng-gateway-sdk/src/ffi/`：**51 个文件，19,160 行**（生产 16,498 行），涵盖 `budget.rs`、`lease.rs`、`object.rs`、`operation.rs`、`sample_batch.rs`、`control_progress.rs`、`engineering_model.rs` 等。
  - `ng-gateway-native/src/`：**57 个文件，13,636 行**，负责 `dlopen` 镜像检验、指纹核对、跨 ABI 回调桥接、`NativeObject` 生命周期围栏。
  - `ng-gateway-plugin-wire`（327 行）+ `ng-gateway-plugin-runtime`（106 行）+ `ng-gateway-core/src/southward/native_*.rs` & `northward/native.rs`（~1,500 行）+ `ng-gateway-xtask` 中的 ABI 探针与 [native-abi-v5-lp64.json](../../../docs/architecture/native-abi.md#L11) 独立基准对比系统。
  - 甚至连每个驱动都要在 `lib.rs` 里挂 `#[global_allocator]` 钩子（如 [modbus/src/lib.rs](../../../ng-gateway-southward/modbus/src/lib.rs#L17-L24)），且因为每个 `cdylib` 都会静态链接一份自己的 Rust std / tokio / serde / 协议依赖，导致产物总体积和运行时内存成倍膨胀！
- **自相矛盾的设计悖论**：查看 [docs/architecture/native-abi.md](../../../docs/architecture/native-abi.md#L3-L11)：
  > “宿主和动态库核对版本、目标、角色、指纹与制品摘要……**每次 SDK 更新须重新构建宿主、所有内置驱动和插件**。唯一导出入口是 `ng_gateway_plugin_v5`。插件须按同版契约重新构建。”
  
  这意味着：**你承担了 C ABI 动态库的所有痛苦（3.5 万行 `unsafe` 胶水、跨边界序列化、独立 Tokio 运行时冲突、无法跨边界内联优化、难以调试的生命周期/取消边界、单独维护 ABI JSON 基准）**，却依然要同步重编全部 14 个内置驱动——**既没有获得稳定的二进制生态，又失去了 Rust 静态编译的全部零成本优势！**

#### 4.2 真实业务需求 vs 过度设计边界
- **真实需求**：
  1. 内置常用工业协议（Modbus/S7/OPC UA/IEC 104/61850/DNP3/EtherNet/IP 等）开箱即用、高性能、可按需裁剪二进制体积；
  2. 面向未来/企业客户保留**可扩展第三方自定义私有协议**的能力，且第三方驱动崩溃不能拖垮主网关。
- **过度设计**：
  1. 在没有稳定 ABI 的 Rust 生态中，把自家同仓维护的内置驱动强行塞过手写 C ABI v5 进程内 `dlopen`；
  2. 进程内 `cdylib` 本身**无法提供故障隔离**（一个第三方 `.so` 里内存越界或 panic abort 会直接让整个网关进程崩溃，见 [Cargo.toml](../../../Cargo.toml#L517) `panic = 'abort'`）。

#### 4.3 业界标杆对照
- **Datadog Vector（Rust）**：明确拒绝进程内 `.so` 动态加载，所有内置 Source/Transform/Sink 通过 Cargo feature **静态编译进单二进制**，享受 Trait 静态分发、单一 Tokio 运行时、全程序 LTO 与极低内存占用。
- **Redpanda Connect / Bento & HashiCorp go-plugin**：内置连接器全部静态编译；外部第三方插件采用 **独立子进程 + gRPC over Unix Domain Socket（UDS）**，既天然跨语言（C/C++/Go/Python/Rust 均可写驱动），又具备操作系统级崩溃隔离与独立内存 cgroup 限制，且完全免除手写 C ABI 和内存所有权纠缠。
- **EMQX Neuron**：之所以用 `.so`，是因为它**本身就是纯 C 编写**（C 的 ABI 就是原生语言接口，无需 3.5 万行 Rust↔C 翻译层），且核心诉求是将商业闭源驱动与 LGPL 核心物理分离。

#### 4.4 大刀阔斧的目标重构架构
1. **14 个内置南向驱动与北向插件全部改为静态编译（rlib + Cargo feature 开关）**：
   - `ng-gateway-core` 直接通过干净的 Rust `async trait SouthwardDriver` / `NorthwardPlugin` 调用内置驱动，共享唯一的 Tokio 运行时、内存分配器与 `PointSample` 类型；
   - 整块删除 `ng-gateway-native`（13.6k 行）、`ng-gateway-sdk/src/ffi/`（19.2k 行）、`ng_gateway_plugin_v5.h`（1.85k 行）、`ng-gateway-plugin-runtime`（106 行）以及 `xtask` 中数千行 ABI 探针与 JSON 基准，总计削减 **~35,000+ 行**最难维护的 `unsafe` 胶水代码。
2. **第三方外部驱动扩展方案（按需二选一）**：
   - **首选（工业场景最稳健）**：**Out-of-process gRPC over Unix Domain Socket**（一套 ~150 行的 `.proto` 契约，支持任意语言开发驱动、进程崩溃自动拉起隔离、UDS 本地吞吐可达数十万条/秒）；
   - **备选（极轻量沙箱场景）**：**WebAssembly Component Model（WIT + `wasmtime`）**，适用于纯编解码或轻协议扩展。

---

### 专题 5：北向投递观测账本与“自证测试肿瘤”

#### 5.1 现状与代码证据
为了配合 `ng-gateway-xtask` 中的超细粒度自证验收测试，大量只服务于特定基准用例的观测代码直接“寄生”在了生产 crate 的核心数据面热路径里：
- **12 个专用测量环境变量集中挂载在应用启动主链**：[ng-gateway-app/src/observations/mod.rs](../../../ng-gateway-app/src/observations/mod.rs#L27-L44) 直接检查 `NG_MEASURE_INGRESS_SAMPLES`、`NG_MEASURE_COMMISSIONING_HANDOFF`、`NG_MEASURE_FANOUT_ACTOR_TRACE`、`NG_MEASURE_DIRTY_TRACE`、`NG_GATEWAY_MAPPING_DELIVERY_TRACE`、`NG_MEASURE_SNAPSHOT_PUBLICATIONS` 等 **12 个环境变量**，并在网关关闭时起独立线程写盘回执。
- **`#[cfg(ng_measurement)]` 穿孔 52 个源码文件**：
  仅 `ng-gateway-core/src/southward/ingress/collection.rs`（23 处）、`southward/state/mod.rs`（19 处）、`northward/latest_delivery.rs`（18 处）、`collection/plan.rs`（11 处）、`web/api/boot/ws/monitor.rs`（11 处）等核心热路径布满条件编译分支，专用观测模块累计 **3,602 行**（17 个独立文件）。
- **核心生产代码里惊现硬编码测试数据名**：
  1. [ng-gateway-core/src/northward/mapped_delivery_observation.rs](../../../ng-gateway-core/src/northward/mapped_delivery_observation.rs#L105-L125)：在北向投递主干里硬编码校验 `sample.point_key.strip_prefix("p1-0-")?.parse::<u16>().ok()? != *value`，并锁定 `NGValue::UInt16` 和 `MAX_ROWS = 65_536`！
  2. [ng-gateway-core/src/northward/commissioning_observation.rs](../../../ng-gateway-core/src/northward/commissioning_observation.rs#L16-L185)：硬编码校验 `point.device_name.as_ref() != "RTU_0_0"`、`config_epoch == Some(1)`、`session_epoch == Some(1)`、`NGValue::Int16`，并预分配 **26 MB (`2 * 1000 * 250 * 2 * 26`)** 静态缓冲区写自定义魔数 `b"NGOUT003"`！
  3. [ng-gateway-core/src/dirty_observation.rs](../../../ng-gateway-core/src/dirty_observation.rs#L18-L200)：硬编码 `NGValue::UInt16`、`MAX_ROWS = 200_000`、`MAX_CHANGED_POINTS = 100`。
  4. [ng-gateway-core/src/northward/actor/fanout_trace.rs](../../../ng-gateway-core/src/northward/actor/fanout_trace.rs#L19-L118)：专用 TSV 写盘记录器。
  5. [ng-gateway-core/src/northward/latest_delivery.rs](../../../ng-gateway-core/src/northward/latest_delivery.rs#L1-L250)：整文件膨胀到 **4,442 行**（生产 2,348 行 + 内联测试 2,094 行），不仅混杂了 3 套 `ng_measurement` 观测钩子，还背负着 4 种代次令牌（`RouteGeneration` / `SessionGeneration` / `RepairGeneration` / `IngressGeneration`）、`ComponentBackend<Shared<DataLease>, SdkShared<SdkDataLease>>` 混合内存租约包装、以及按字节估算的 `CanonicalSampleBatch` 拆分重试状态机。

#### 5.2 真实业务需求 vs 过度设计边界
- **真实需要**：生产可观测性（Prometheus 指标：采集耗时/吞吐、北向队列深度/丢弃数/投递延迟 + 结构化 `tracing` 日志），以及黑盒可复现的性能压测。
- **过度设计**：把白盒性能/正确性验收探针焊死在生产代码的每一个关键数据结构（如 `StagedSlotUpdate`、`StateCommitReceipt`、`CanonicalSampleBatch`、`CompiledMappedJson`）里，甚至硬编码测试用例的设备名和点位前缀。这严重污染可读性，还违背“测试不应为了自证而制造特殊编译版本（`profile.measurement`）”的基本工程纪律——你在测的已不是真实生产二进制！

#### 5.3 目标重构架构
- **全面清零 `ng_measurement`**：删除全部 17 个测量专用观测文件（3,602 行）、[Cargo.toml](../../../Cargo.toml#L81) 中的 `cfg(ng_measurement)` 与 `[profile.measurement]`，移除 52 个生产文件中的所有测量条件分支与 `ObservedAllocator` 全局分配器钩子。
- **精简 `latest_delivery.rs`**：剥离观测、双轨 FFI 租约和冗余代次，保留其核心精华（每目标独立最新态覆盖 + 批量组帧 + 慢 sink 不阻塞 + 指数退避重试），代码可从 4,442 行压缩至 **~600 行**干净清晰的模块。
- **回归黑盒观测验证**：吞吐、延迟与端到端数据一致性验证由外部测试夹具通过真实协议端（Modbus 模拟器 ↔ 网关生产 Release 二进制 ↔ Kafka/MQTT 消费端）+ Prometheus `/metrics` 独立检验，生产代码零侵入。

---

### 专题 6：离线 UI 交付体系（用 4,693 行火箭发射架托管一个静态 `dist/` 目录）

#### 6.1 现状与代码证据
为了给网关 Web 界面托管一份打包好的前端静态文件（HTML/JS/CSS），项目竟建造了一套堪比容器镜像仓库的交付基础设施，总计 **4,693 行代码**：
- **`ng-gateway-ui-artifact`（1,499 行）**：[src/lib.rs](../../../ng-gateway-ui-artifact/src/lib.rs#L1-L250) 实现了带 `.publish.lock` 文件锁的内容寻址存储（CAS：`objects/<64-hex-sha256>` + 原子替换 `CURRENT` 指针）、`cap-std` / `cap-fs-ext` 能力句柄防符号链接穿越、6 个 `NG_UI_BUILD_MAX_*` 环境变量限制、二阶段落盘 `CommitUncertain` 语义。
- **`ng-gateway-ui-manifest`（812 行）**：[src/lib.rs](../../../ng-gateway-ui-manifest/src/lib.rs#L1-L120) 自定义了魔数为 `NG_GATEWAY_PUBLIC_UI_STORE_V2\n` 的流式 JSONL 清单协议、专用有序路径校验、独立 `UiTreeId` / `UiContentHash` 类型与攻击者可控错误信息剥离器。
- **`ng-gateway-web/src/static_ui/`（2,382 行，7 个文件）**：[mod.rs](../../../ng-gateway-web/src/static_ui/mod.rs#L1-L33) 包含 `preparation/`（510 行）、`snapshot.rs`（816 行）、`response.rs`（701 行）、`quota.rs`（140 行）、`response_quota.rs`（84 行）——连响应静态 JS/CSS 都要维护独立的准备配额、响应配额、全量内容索引和 `ByteLease`。

#### 6.2 真实业务需求 vs 过度设计边界
- **真实需求**：
  1. 单二进制部署时内置静态前端资源（支持 SPA fallback 到 `index.html`、ETag/Cache-Control、gzip/br 预压缩）；
  2. 开发或外置皮肤定制时支持指向本地静态目录（禁止路径穿越）。
- **过度设计**：边缘网关前端是一个只读构建产物，并非多租户不受信任的包管理器。发明带文件锁的 CAS 对象树、`CURRENT` 指针、自定义 JSONL 清单、全套 `cap-std` 能力封装和双套 UI 内存配额，属于典型的“用火箭发射架送外卖”。

#### 6.3 目标重构架构
- **整块删除** `ng-gateway-ui-artifact`、`ng-gateway-ui-manifest` 及 `cap-std` / `cap-fs-ext` 依赖。
- **Web 静态资源托管压缩为单一 ~120 行文件**：
  - 内置模式：直接用 `rust-embed` 嵌入 `ui/dist`（前端构建时直接产出 `.br`/`.gz` 预压缩副本，零运行时压缩 CPU 开销）；
  - 外置模式：直接使用 `actix-files::Files`（或 `tower-http::services::ServeDir`，其本身已成熟处理路径穿越、Range、ETag、条件请求与 SPA fallback）。
- **代码收益**：**4,693 行 → ~120 行（削减 97.4%）**。

---

### 专题 7：自建压缩层、细碎基础 Crate、宿主机网络管理与 HTTP 字节内核

#### 7.1 现状与代码证据
1. **自建压缩层 `ng-gateway-compression`（2,473 行）+ fork `third-party/flate2`（9,122 行）**：  
   查看 [ng-gateway-compression/src/lib.rs](../../../ng-gateway-compression/src/lib.rs#L56-L195)，自研这套封装 `brotli` / `zstd-sys` / `miniz_oxide` / `crc32fast` 的压缩库，唯一动机是：把每个压缩器的工作区估算值注册进 `ByteBudget`，并在每次 `Encoded::reserve` 扩容前先向 `ByteBudget` 申请“旧容量 + 新容量”双倍峰值 `ByteLease`，同时每次 `append` 前回调 `checkpoint`。甚至为了“取消时不发 FINISH 块”而把整个 `flate2` fork 进 `third-party/`。
2. **过度拆分的细碎基础 Crate**：
   - [ng-gateway-plugin-runtime](../../../ng-gateway-plugin-runtime/src/budget.rs#L1-L53)：全 crate 生产代码仅 **57 行**（1 个适配函数 `native_budget`）。
   - [ng-gateway-error](../../../ng-gateway-error/src/lib.rs#L1-L9)：全 crate 生产代码仅 **75 行**（3 个零碎小错误枚举，而真正的 `NGError` 仍在 `ng-gateway-domain/src/error/` 下长达 1,613 行！）。
   - [ng-gateway-plugin-wire](../../../ng-gateway-plugin-wire/src/envelope.rs#L1-L200)：全 crate 生产代码仅 **283 行**（北向 JSON 信封结构，完全应归属 `northward-codec`）。
   - `ng-gateway-southward-transport`（657 行）、`ng-gateway-pki`（991 行）、`ng-gateway-utils`（645 行）：各自体量很小，却显著拉长了 Cargo 依赖图和编译链路。
3. **塞进 Core 的宿主机 OS 网络/Wi-Fi/AP 事务引擎（`ng-gateway-core/src/network/`，19,164 行！）**：  
   这可能是最容易被忽视的巨型膨胀区——**19,164 行**（占 `ng-gateway-core/src` 超过五分之一！），单 `platform/linux.rs` 就长达 **4,561 行**，`platform/macos/mod.rs` **1,760 行**。看 [ng-gateway-core/src/network/ap_config/transaction.rs](../../../ng-gateway-core/src/network/ap_config/transaction.rs#L21-L150)：连修改宿主机 Wi-Fi 热点配置文件都要自己用 `libc::O_DIRECTORY` + `libc::O_NOFOLLOW` + 追踪 `FileId(dev, ino)` 写三文件原子回滚事务与意图文件锁！这本是边缘盒子操作系统/固件管理（如 NetworkManager / systemd-networkd / 独立设备管理 Agent）的职责，却被深埋进核心数据采集网关进程中。
4. **Web 层重型 Ingress 准入与 32 套在线配额管理 API**：
   - [ng-gateway-web/src/ingress/owner.rs](../../../ng-gateway-web/src/ingress/owner.rs#L1-L120) 等 6 个文件合计 **5,762 行**，用自旋锁 `maitake_sync` + `PreparedBlockingTask`（迫使 fork `tokio`！）+ `ByteBudget` + 1,750 行自定义 JSON 边界解码器，在 Actix-Web 上面又套了一层微型调度内核。
   - [ng-gateway-web/src/api/boot/system/resource_quotas/mod.rs](../../../ng-gateway-web/src/api/boot/system/resource_quotas/mod.rs#L24-L115)（1,755 行 + `changes.rs` 458 行）暴露了 **32+ 套独立在线可调配额家族**（含 `WebUiPreparationQuota`、`WebUiResponseQuota`、`WebTlsPemQuota`、`WebTlsWorkQuota`、`WebTemplateWorkbookQuota`、`LoginAdmissionQuota`、`EngineeringComparisonQuota` 等），再配合 SQLite 中 8 张配额变更与告警采样表，构成一套极其复杂的自管理元系统。

#### 7.2 目标重构架构
- **压缩**：彻底删除 `ng-gateway-compression` 与 `third-party/flate2` fork。静态 UI 资产采用构建期预压缩；动态 API 响应直接使用 `actix-web::middleware::Compress`（带合理 Body 大小上限即可）。
- **合并细碎基础 Crate**：
  - 删除 `ng-gateway-plugin-runtime`（随 C ABI 消失）；
  - `ng-gateway-error` 合并入统一的 `ng-gateway-model`；
  - `ng-gateway-plugin-wire` 合并入 `ng-gateway-northward-codec`；
  - `ng-gateway-pki`、`ng-gateway-southward-transport`、`ng-gateway-utils`、`ng-gateway-common`、`ng-gateway-runtime` 收敛为单一轻量的 `ng-gateway-infra`（或直接下沉到对应使用模块）。
- **剥离宿主机网络/AP 管理**：将 `ng-gateway-core/src/network/`（19k 行）从核心采集网关中解耦拆出；若硬件网关盒子确需 Web 改 IP/Wi-Fi，以**可选的独立轻量伴生守护进程**或精简的 `nmcli` / D-Bus 封装（~800 行，仅 Linux，无需 macOS 1.7k 行实现与自研文件 inode 事务引擎）存在。
- **Web Ingress 与配额回归标准实践**：移除 `web/src/ingress/`（5.8k 行）的逐字节租赁框架和 32 套配额家族，改用 Actix-Web 标准请求体限制（`JsonConfig::limit` / `PayloadConfig::limit`）、标准并发/速率限制中间件，以及 **3–5 个真正有运维意义的配置项**（如最大并发采集数、北向每应用队列容量、最大 HTTP 请求体大小、最大 WebSocket 连接数）。

---

### 专题 8：深层架构根因剖析——“全进程逐字节会计 + 175k 行自证治理”如何绑架全局架构

审视上述 7 大专题，它们并非孤立发生的局部问题，而是源于同一种**系统级哲学错配**：

1. **把“OS 级内存安全问题”强行做成“应用层逐字节精确会计问题”**：  
   在通用 Linux 边缘网关上，防 OOM 的业界标准手段是 **“有界队列条数 + 单消息/单文件字节上限 + 协议帧限长 + OS/Docker cgroup 内存硬限”**。但当前架构试图在 Rust 用户态实现“每一块 `Vec`、每一份 JSON、每一次压缩扩容、每一行 SQLite 缓存、每一个驱动对象在分配前都从统一的 `ByteBudget` 申请 `ByteLease` 且按精确顺序析构归还”。这一目标在现代异步 Rust 生态中是逆水行舟的——为了堵住所有“未记账分配漏洞”，最终导致：
   - 被迫 fork 维护 `tokio`、`sea-orm`、`sqlx-sqlite`、`actix-http`、`h2`、`flate2`、`http_02`、`triomphe`、`futures-intrusive` 等底层库；
   - 被迫重写压缩库（`ng-gateway-compression`）、重写静态文件服务（`static_ui`）、重写 HTTP 请求解码器（`web/ingress`）；
   - 在业务代码中塞满 `BackingOwner`、`DataLease`、`RetainedControlInvocation`、`value_bound_from_slice` 等吞噬业务逻辑的噪声代码。
2. **治理工具反客为主（`ng-gateway-xtask` 156k 行 + `peers` 13k 行 = 169k 行）**：  
   为了用静态规则和白盒证据锁死上述所有不变量，仓库长出了比整个 `ng-gateway-core`（150k 行）还要庞大的 `xtask` 审查机器（含 31 条自研 HIR/AST 架构规则、90k 行 `verify/`），反过来又迫使生产代码为通过“精确行为注册与无缺口证据证明”而开出 52 个文件的 `#[cfg(ng_measurement)]` 后门、72 张状态留痕表和 131 个数据库触发器。

**架构定性**：这是一种典型的 **“面向形式化验收自证的设计（Design-for-Self-Audit）”，而非“面向工业现场可靠运行与长期可演进的设计（Design-for-Production-Operations）”**。

---

## 四、实事求是：设计优秀、应当坚定保留的核心架构资产

零妥协审计绝不等于全盘否定。拨开过度治理、C ABI 与离线审批的厚重外壳，可以看到 `ng-gateway` 在真正属于**高性能工业物联网数据面**的核心机制上，沉淀了多处非常扎实、达到业界一流水准的工程设计，重构时**务必保留其内核精华**（仅剥离寄生的 `ByteBudget`、`ng_measurement` 和 FFI 包装）：

1. **基于结构共享 CoW + `ArcSwap` 的无锁状态快照与 O(dirty) 脏通知队列**  
   - **代码位置**：[ng-gateway-core/src/southward/state/mod.rs](../../../ng-gateway-core/src/southward/state/mod.rs#L1-L250) 及 `snapshot.rs`、`pages.rs`、`dirty.rs`、`slots.rs`。
   - **肯定理由**：将通道内海量点位拍平为连续的 slot 索引（缓存友好），写路径单写者序列化并以 CoW 方式原子 `ArcSwap::store` 发布不可变快照，使北向转发与 WebSocket 监控读路径**完全无锁、零竞争**；同时只把实际变更的 slot 推入 `DirtyQueue` 实现 O(dirty) 增量扇出。这是高吞吐工业网关的教科书级数据面设计。
2. **按会话与能力缓存的预编译采集计划（`ChannelCollectionPlanner`）**  
   - **代码位置**：[ng-gateway-core/src/collection/plan.rs](../../../ng-gateway-core/src/collection/plan.rs#L1-L160)。
   - **肯定理由**：稳态轮询周期内直接复用已编译好的设备分组与协议批读计划（如 Modbus 寄存器合并、S7 PDU 打包），做到热路径零设备列表重分配、零重复算包；当配置修订或协议协商能力变更时精准失效重编。
3. **激活期预编译的北向载荷编码与路由模板引擎（`CompiledUplinkPayload`）**  
   - **代码位置**：[ng-gateway-northward-codec/src/payload/compiled.rs](../../../ng-gateway-northward-codec/src/payload/compiled.rs#L1-L150) 及 `template/compiled.rs`。
   - **肯定理由**：在北向应用激活时一次性编译 JMESPath 映射表达式与常量折叠路由模板，热路径直接对借用视图 `DeliveryView<'_>` 零拷贝流式编码输出，彻底消除运行时模板/表达式解析开销。
4. **北向多目的端隔离与“最新态合并 + 慢消费不阻塞”投递核心模型**  
   - **代码位置**：[ng-gateway-core/src/northward/latest_delivery.rs](../../../ng-gateway-core/src/northward/latest_delivery.rs#L1-L190) 及 [canonical_batch.rs](../../../ng-gateway-core/src/northward/canonical_batch.rs#L1-L160)。
   - **肯定理由**：一次构建不可变共享批次 `Arc` 扇出给多个北向应用（避免 1→N 重复克隆与 JSON 尺寸重算）；单个慢速/断网北向目的端独立积压并按点位“最新态覆盖（coalescing）”，绝不阻塞其他正常目的端；通过 `RetryTimerIndex` 实现 `O(due * log D)` 可替换定时重试和每批 `MAX_POINTS_PER_QUANTUM` 公平时间片，非常适合真实工业弱网现场。（只需砍掉其中的观测钩子、复杂 FFI 租约和冗余代次，保留其干净算法内核即可。）
5. **结构化并发、有界并发信号量与优雅退出（`NGCollector`）**  
   - **代码位置**：[ng-gateway-core/src/collector/mod.rs](../../../ng-gateway-core/src/collector/mod.rs#L95-L250)。
   - **肯定理由**：每通道独立异步采集任务 + 全局并发信号量（支持动态调整上限）+ 树形 `CancellationToken` + 明确的任务句柄回收与结构化日志 span（`channel_id`/`driver_id`），非常契合 Rust Tokio 最佳实践。
6. **纯 Rust 工业协议栈资产与工业控制协议级严谨性**  
   - **代码位置**：`ng-gateway-protocols/{iec104,s7,mc,dlt645,cjt188,iec61850}`、`ng-gateway-southward/*`（10 驱动）、`ng-gateway-northward/*`（4 插件）、以及 `ControlSendPhase`（SBO 阶段语义）与 `ConnectionPolicy`（指数退避重连策略）。
   - **肯定理由**：覆盖 10 种主流工业南向协议与 4 种北向接入，是整个项目的真正核心护城河。重构的目标正是**甩掉包裹在这些核心资产外围的 60+ 万行过度设计包袱**，让协议与数据面重获极致的性能、极低的资源占用和极速的迭代能力。

---

## 五、目标重构架构蓝图与分阶段瘦身路线图

### 5.1 目标 Crate 架构图（52 个首方 Crate → 14 个逻辑模块）

```mermaid
flowchart TD
    BIN["ng-gateway-bin (CLI & 组合根)"] --> WEB["ng-gateway-web (REST/WS + 120行静态UI)"]
    BIN --> CORE["ng-gateway-core (采集/CoW状态/北向扇出/轻量控制)"]
    BIN --> STORE["ng-gateway-storage (SQLite 12~15张表, 零业务触发器)"]

    WEB --> CORE
    WEB --> STORE
    WEB --> MODEL["ng-gateway-model (全仓唯一模型/枚举/错误)"]

    CORE --> STORE
    CORE --> MODEL
    CORE --> CODEC["ng-gateway-codec (预编译路由/JMESPath/Wire信封)"]
    CORE --> DRV["ng-gateway-drivers (10内置南向驱动, Cargo feature 静态编入)"]
    CORE --> NORTH["ng-gateway-northward (4内置北向插件, Cargo feature 静态编入)"]
    CORE -. "可选外置扩展" .-> EXT["gRPC over UDS / Wasm 插件桥 (独立进程隔离)"]

    DRV --> PROTO["ng-gateway-protocols/* (6个纯Rust协议栈)"]
    DRV --> MODEL
    NORTH --> CODEC
    NORTH --> MODEL
    STORE --> MODEL
```

> 注：如果仍希望每个协议栈或驱动保持独立编译单元以优化增量编译，可以将 `ng-gateway-protocols/*`（6 个）和 `ng-gateway-drivers/*` 保持为工作区成员 crate，但**所有核心底座（原 28 个基础设施/分层/ABI/UI/XSD/治理 crate）收敛为仅 6 个清晰 crate**：`ng-gateway-model`、`ng-gateway-storage`、`ng-gateway-codec`、`ng-gateway-core`、`ng-gateway-web`、`ng-gateway-bin`。

### 5.2 分优先级瘦身重构路线图（零妥协，无过渡兼容包袱）

#### P0：断腕止血 — 清除自证肿瘤、离线重型引擎与自建轮子（可立减 ~10 万行生产代码 + 全部基础库 Fork 解除前提）
1. **彻底清零 `ng_measurement` 与白盒观测寄生代码**：删除 17 个测量观测文件（3.6k 行）、52 个源码文件中的 `#[cfg(ng_measurement)]` 条件分支、`profile.measurement` 以及 `ng-gateway-app/src/observations/`。
2. **整块拆除静态 UI CAS 交付体系与自建压缩层**：删除 `ng-gateway-ui-artifact`、`ng-gateway-ui-manifest`、`ng-gateway-compression` 与 `third-party/flate2`；静态 UI 用 `rust-embed` / `actix-files`（~120 行）重写；动态压缩回归 Actix 标准中间件。
3. **剥离运行时 XSD 1.0/1.1 沙箱子进程与离线工程校验**：删除 `ng-gateway-xsd`、`core/src/engineering/validator.rs`、`worker_image.rs` 及启动期 18 次自 fork 探针；SCL 解析改为轻量容错提取器。
4. **解除全进程 `ByteBudget` / `ByteLease` 逐字节计费侵入**：删除 `ng-gateway-web/src/ingress/`（5.8k 行）、32 套在线配额 API 及 8 张配额告警表；回归“有界队列条数 + 请求/帧大小上限 + OS cgroup 内存硬限”，并由此**一次性删掉 `third-party/` 中 `tokio`/`sea-orm`/`sqlx-sqlite`/`actix-http`/`actix-server`/`h2`/`http_02`/`triomphe`/`futures-intrusive` 等非协议基础库 fork**。

#### P1：核心业务与插件底座重塑 — 静态化内置驱动、精简配置与控制链路（再减 ~18–25 万行生产代码 + 55+ 张 SQLite 表）
5. **废弃手写 C ABI v5，内置 14 个驱动/插件全部静态编入**：
   - 将 `ng-gateway-southward/*`（10 个）和 `ng-gateway-northward/*`（4 个）由 `cdylib` 改为纯 Rust `rlib`（通过 Cargo feature 按需裁剪编译），直接实现简洁的 `SouthwardDriver` / `NorthwardPlugin` Trait；
   - 整块删除 `ng-gateway-native`（13.6k 行）、`ng-gateway-sdk/src/ffi/`（19.2k 行）、`ng_gateway_plugin_v5.h`（1.85k 行）、`ng-gateway-plugin-runtime`（106 行），将 `ng-gateway-sdk` 瘦身为 <3,000 行的纯净 Trait 与辅助工具库。
6. **推翻 Commissioning/Engineering 两阶段审批流与数据库会计**：
   - 删除 [commissioning.sql](../../../ng-gateway-repository/src/persistence/installation/commissioning.sql) 中 23 张表和 66 个触发器，以及 `core/src/commissioning/`、`core/src/engineering/`、`repository/src/commissioning/` 绝大多数代码；
   - 通道/设备/点位/动作恢复直接事务 CRUD + 热重载，大映射表拆独立子资源接口，彻底消灭 `retained_driver_fields`；
   - 保留内存级点表导入/在线浏览预览接口 + 单张 `config_snapshot` 回滚快照表。
7. **重写精简控制与模型分层**：
   - 控制子系统收敛为内存并发互斥/幂等 + 协议原生 SBO + 单张 `control_audit_log` 表（删除 `commissioning/verification/`、`control/evidence.rs`、`control/feedback/` 恢复守护及 16 张衍生控制/核验表）；
   - 合并 `ng-gateway-models` + `ng-gateway-domain` + `ng-gateway-contracts` + `ng-gateway-error` 为单一 `ng-gateway-model`，删除 39 个单实现 `ports/` Trait 文件。
8. **精简 `latest_delivery.rs` 与核心北向**：剥离冗余代次与租赁包装，从 4,442 行压缩至 ~600 行高内聚实现。

#### P2：边界清晰化与生态现代化（再减 ~18 万行治理与跨界代码）
9. **剥离宿主机 OS 网络/Wi-Fi AP 管理（19.2k 行）**：将 `ng-gateway-core/src/network/` 移出核心数据采集网关（按需作为独立 Linux 宿主机管理伴生工具）。
10. **重构 `ng-gateway-xtask`（169k 行）**：随着 C ABI、逐字节配额和 31 条教条式架构门禁的废除，用标准 `cargo clippy` + `cargo test` + 轻量黑盒集成测试套件取代 17 万行自研编译器 AST/HIR 审计框架。
11. **引入现代化的外部插件协议（按实际业务需要）**：如果存在第三方闭源/异构语言驱动诉求，设计一套简洁的 **gRPC over Unix Domain Socket** 外部驱动桥（~150 行 `.proto` + ~600 行宿主桥接），获得真正跨语言与进程级崩溃隔离。

---

## 六、需要用户拍板的业务定位与架构取舍问题

在启动大刀阔斧的重构前，以下 **6 个核心产品与架构边界问题** 需要您明确拍板：

1. **产品核心定位与 IEC 61850 离线工程边界**  
   `ng-gateway` 是定位为**轻量化、高吞吐的工业边缘数据采集网关**（对标 EMQX NeuronEX / Vector），还是必须由边缘网关本身兼任**变电站离线 SCL XSD 1.0/1.1 规范合规校验工具**？是否同意将严格的 XSD 校验移出网关运行时（改为离线工具或由上游 IED Configurator 保证，网关仅做容错 SCL 解析提取点位与 RCB/GOOSE 映射）？
2. **配置生效模式与变更审批流取舍**  
   日常通道/设备/点位/动作的增删改，是否同意彻底废除强制“两阶段提案→预览→确认”审批流及 `retained_driver_fields`，改为工业网关通用的**直接校验→原子落库→热生效 + 轻量配置快照一键回滚**？
3. **内置驱动与第三方插件扩展模式**  
   对于仓库内自研的 10 个南向驱动和 4 个北向插件，是否同意**放弃手写 C ABI v5 `cdylib`，改为 Cargo feature 静态编入主二进制**？如果未来确有第三方闭源/异构语言插件需求，您更倾向 **进程外 gRPC over Unix Socket**（推荐：跨语言 + 崩溃隔离）还是 **Wasm Component**？
4. **宿主机 OS 网络 / Wi-Fi AP 管理（19k 行）是否留在网关核心内**  
   `ng-gateway-core/src/network/`（Linux NetworkManager + macOS 网卡/AP 事务管理）是否属于核心网关必需功能？若硬件网关盒子需要 Web 配网，是否同意将其拆分为**独立的 Linux 伴生管理服务**（并砍掉 macOS 适配与手写 inode 文件事务）？
5. **工业控制下发的核验深度**  
   控制下发是否同意收敛为**“RBAC 鉴权 + RequestId 幂等 + 目标级并发互斥 + 协议原生 SBO + 超时 + 单张审计日志表”**，彻底砍掉事后被动采样窗口核验子系统（`commissioning/verification`）和内置持久化反馈恢复守护（`control/feedback`）？
6. **内存保护哲学拍板（是否放弃全进程逐字节 `ByteBudget` 计费）**  
   是否同意放弃“应用层每字节 `ByteBudget`/`ByteLease` 事前预订”以及 32 套在线配额热调机制，回归业界标准的 **“有界队列条数 + 单包/单文件硬上限 + 背压/最新态覆盖 + OS/容器 cgroup 内存限额”**？（注：这是彻底扔掉近 20 个底层基础库 fork、自建压缩层、自建静态 UI 交付体系与 5.8k 行 Web Ingress 层的根本前提。）
