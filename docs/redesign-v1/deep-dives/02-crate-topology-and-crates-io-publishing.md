# 深潜专题 2：52 → 11 核心 / 31 全量首方 Crate 精确拓扑收敛蓝图 + `crates.io` 独立发布战略深度评估

> **架构师结论先行（TL;DR）**
> 1. **现状真相**：根清单 [Cargo.toml](../../../Cargo.toml#L1-L65) 共挂载 **62 个 Workspace Members** = **52 个首方 Crate（648,295 `src/` LOC / 917,072 全量 `.rs` LOC）** + **10 个因 `ByteBudget` 补丁被迫并入工作区的 `third-party/async-opcua-*` Fork（949,331 `src/` LOC）**，外加 `exclude` 中 19 个 vendored 上游分叉。首方纵向依赖链深达 **10 跳**，单条串行编译关键路径高达 **238,689 `src/` LOC**。
> 2. **拓扑收敛最优解（口径 100% 透明）**：
>    - **纵向核心平台 + 可执行程序 + 工具**从 **32 个收敛至 11 个 Crate（降幅 65.6%）**，纯网关运行库仅 **7 个**；主干关键路径由 **10 跳 / 238.7k LOC** 骤降至 **4–5 跳 / ~65k LOC（-73%）**。
>    - **横向可插拔生态层**保持 **6 个纯 Sans-IO 协议库 + 10 个南向驱动 + 4 个北向插件 = 20 个独立叶子 Crate**（零互依、100% 并行编译、100% 纯净 Cargo Feature 裁剪，彻底隔离 `rdkafka`/`libpcap`/`async-opcua-core-namespace` 710k LOC）。
>    - **全工作区总计**：**31 个首方 Crate**（配合废止 `ByteBudget` 移除 10 个 vendored `async-opcua-*` 成员，Workspace Members 从 **62 → 31 腰斩 50%**）。文中同时提供严格 **18 Crate**（合并驱动/插件桶）与 **27 Crate**（轻驱动分桶）的量化对比，论证为何强行把 14 个异构驱动/插件揉成 2 个巨石 Crate 属于“伪收敛反模式”。
> 3. **`crates.io` 独立发布战略**：
>    - **彻底终止旧 0.7.0 四件套**（`ng-gateway-error`、`ng-gateway-models`、`ng-gateway-plugin-wire`、`ng-gateway-sdk`）的演进与继续发布——C ABI `cdylib` 退役后，它们只会把内部架构锁死在 SemVer 与 100% 源码复制泥潭。
>    - **第一梯队（强推荐 `publish = true`）**：全新极简、零私有依赖的 **`ng-gateway-plugin-sdk`**（~2–3k LOC，封装版本化 gRPC-over-UDS `.proto` + 高层 ergonomic trait + 微批/握手/心跳/优雅退出），并同步通过 GitHub Release & Buf Schema Registry 分发多语言 **`.proto`** 契约，赋能 Go / Python / C++ / C# 外部插件生态。
>    - **第二梯队（战略推荐分批 `publish = true`）**：**6 个纯 Rust Sans-IO 工业协议栈**（零 `unsafe`、零 `tokio`、零网关耦合），优先发布 `crates.io` 蓝海空白的 `ng-proto-dlt645`、`ng-proto-cjt188`、`ng-proto-mc`、`ng-proto-s7`、`ng-proto-iec104`，次批打磨发布重磅 `ng-proto-iec61850`，以极低维护成本换取极高工业 Rust 社区声量与 PR 反哺。
>    - **第三梯队（永久 `publish = false`）**：其余全部内部平台、Web、存储、驱动、插件与独立进程 Crate，享受 100% 破坏式重构自由。

---

## 一、现状 52 个首方 Crate 全量资产与依赖边精确盘点

### 1.1 全局体量与资产分类总览

基于对 [Cargo.toml](../../../Cargo.toml#L1-L86) 与全部 62 个成员目录的静态扫描，当前仓库代码与 Crate 资产分布如下：

| 资产分类 | Crate 数量 | `src/` LOC | 全量 `.rs` LOC（含测试/基准） | `publish = true` 数量 | 核心特征 |
| --- | ---: | ---: | ---: | ---: | --- |
| **A. 核心平台 / SDK / 领域 / Web / App** | 25 | 341,918 | 481,367 | **4**（0.7.0 四件套） | 碎片化最严重，含 10+ 微壳 Crate 与 4–5 层模型漂移 |
| **B. 工程辅助（IEC61850 / OPC UA Codegen）** | 2 | 3,788 | 5,185 | 0 | 离线工程与上游代码生成封装 |
| **C. 纯 Sans-IO 工业协议栈（`ng-proto-*`）** | 6 | 50,416 | 83,468 | 0 | **全员 `#![forbid(unsafe_code)]`、零内部依赖、极度纯净** |
| **D. 内置南向驱动（`ng-driver-*`）** | 10 | 71,618 | 113,618 | 0 | 均编译为 `cdylib + rlib`，强依赖旧 `sdk = "=0.7.0"` |
| **E. 内置北向插件（`ng-plugin-*`）** | 4 | 32,116 | 43,415 | 0 | 各带重量级异构 C/Rust 依赖（`rdkafka`、`async-opcua`、`pulsar`） |
| **F. 工具 / 自建验证 / 压测 / 产线工具** | 5 | 148,439 | 190,019 | 0 | `xtask` + `peers` 独吞 **142,402 `src/` LOC（占首方 22.0%）** |
| **首方小计** | **52** | **648,295** | **917,072** | **4** | — |
| **G. 纳入 Workspace 的 `third-party/async-opcua-*`** | 10 | 949,331 | 950,654 | 1（上游默认残留） | 其中 7 个被注入 `ng-gateway-runtime`（`ByteBudget`）；单 `core-namespace` 占 **710,084 LOC** |
| **Workspace 总计** | **62** | **1,597,626** | **1,867,726** | **5** | 另有 `exclude` 中 19 个 vendored 补丁（~47 万 LOC） |

> **关键发现**：在 648k 行首方 `src/` 代码中，真正构成网关核心业务与协议/驱动的代码约 470k 行，而 **`xtask` + `peers`（142.4k）+ `native`/`sdk::ffi` C-ABI 胶水（30.2k）+ `ByteBudget`/`resource_quota` 体系（~20k+）** 吞噬了近 **30% 的工程体量与绝大部分编译/心智复杂度**。

### 1.2 历史 `crates.io` 公开发布记录与 `0.7.0` 契约剖析

通过核查 [ng-gateway-xtask/src/sdk/contract.rs](../../../ng-gateway-xtask/src/sdk/contract.rs#L22-L27)、[ng-gateway-xtask/src/sdk/publication/mod.rs](../../../ng-gateway-xtask/src/sdk/publication/mod.rs#L1-L150)、[ng-gateway-xtask/src/architecture/dependency_graph.rs](../../../ng-gateway-xtask/src/architecture/dependency_graph.rs#L24-L29) 与 [deploy/sdk-release-and-platform-validation.md](../../../deploy/sdk-release-and-platform-validation.md#L1-L115)，当前已在 `crates.io` 公开发布的首方包共有 **4 个**，全部锁定在 `version = "0.7.0"`、`publish = true`：

| 包名 | 清单路径 | 版本 | `src/` LOC | 外部依赖数 | 内部依赖 | Fan-in（仓内消费者） | 定位与现状 |
| --- | --- | --- | ---: | ---: | --- | ---: | --- |
| `ng-gateway-error` | [Cargo.toml](../../../ng-gateway-error/Cargo.toml#L1-L17) | `0.7.0` | **75** | 3 | 无 | 5 | 仅含 3 个微型 enum（`CapabilityError` / `WritePointErrorKind` / `DeclarationError`） |
| `ng-gateway-plugin-wire` | [Cargo.toml](../../../ng-gateway-plugin-wire/Cargo.toml#L1-L16) | `0.7.0` | **283** | 2 | 无 | 4 | 仅服务于 C ABI 跨边界 JSON envelope 与扩展存储信封 |
| `ng-gateway-models` | [Cargo.toml](../../../ng-gateway-models/Cargo.toml#L1-L28) | `0.7.0` | **8,054** | 10 | `error` | **29** | 混杂通用 `NGValue`/采样时钟与内部 SQLite revision、`artifact_platform`、`commissioning` |
| `ng-gateway-sdk` | [Cargo.toml](../../../ng-gateway-sdk/Cargo.toml#L1-L131) | `0.7.0` | **45,683** | **32 + 6 build** | `error`, `models`, `plugin-wire` | **27** | 巨型 God-Crate：内嵌 19.2k `ffi/`、Excel 引擎、`tokio-serial`、AST 哈希 `build.rs`、`ByteBudget` 副本 |

为了发布这 4 个紧耦合包，仓库甚至在 [ng-gateway-xtask/src/sdk/](../../../ng-gateway-xtask/src/sdk/contract.rs#L127-L280) 搭建了 **8,973 LOC** 的复杂 SDK 发行/排练/OCI 双架构参考镜像配对验证器，且强制要求：
1. 所有消费者必须使用精确锁死版本 `ng-gateway-sdk = "=0.7.0"`（见 [ng-gateway-sdk/README.md](../../../ng-gateway-sdk/README.md#L277-L281)），因为 C ABI v5 握手只承载三段 `u16` 版本号且无法容忍微小结构偏移；
2. 本地开发必须在根 [Cargo.toml](../../../Cargo.toml#L140-L141) 用 `[patch.crates-io]` 强行劫持 `ng-gateway-sdk` 到本地路径；
3. 每次发布 SDK 必须同时推送绑定 SHA-256 的 `docker.io/shiyuecamus/ng-gateway:sdk-0.7.0` 参考宿主镜像（见 [publication/mod.rs](../../../ng-gateway-xtask/src/sdk/publication/mod.rs#L354-L370)）。

---

### 1.3 当前 52 个首方 Crate 的六大结构性病灶诊断

#### 病灶 1：空壳微 Crate 泛滥与 31 个幽灵空目录

为迎合旧版 `xtask` 的静态分层检查（[dependency_graph.rs](../../../ng-gateway-xtask/src/architecture/dependency_graph.rs#L14-L90)），核心底座被切得支离破碎，涌现出大量仅有几十到几百行代码、却各自承担 Cargo 元数据编译与跨边界封装开销的微 Crate：

| 微 Crate | `src/` LOC | 消费者数 | 病灶本质 |
| --- | ---: | ---: | --- |
| `ng-gateway-plugin-runtime` | **57** | 6 | [budget.rs](../../../ng-gateway-plugin-runtime/src/budget.rs#L1-L53) 仅 53 行，纯粹为了把 `SdkBudget` 桥接成 `RuntimeBudget` |
| `ng-gateway-error` | **75** | 5 | 只有 3 个 13–27 行的枚举，强行独立成 `crates.io` 公共包 |
| `ng-gateway-macros` | **275** | 1（仅 `repository`） | [lib.rs](../../../ng-gateway-macros/src/lib.rs#L1-L40) 仅含旧自研建表 seed 宏与 `AutoUuid`，切 `sea-orm-migration` 后即刻归零 |
| `ng-gateway-plugin-wire` | **283** | 4 | 仅服务旧 C ABI JSON 信封 |
| `ng-gateway-bin` | **303** | 0 | 与 `ng-gateway-app`（2,399 LOC）无故拆成 2 个 Crate，且 [main.rs](../../../ng-gateway-bin/src/main.rs#L97-L103) 为自派生 XSD worker 绑死了 `ng-gateway-xsd` 和 `ng-gateway-native` |
| `ng-gateway-ui-manifest` + `ng-gateway-ui-artifact` | **469 + 934** | 4 / 1 | `ui-artifact` 仅给 `xtask` 和 `web/build.rs` 打包校验用，用标准 `rust-embed` 即可彻底消除 |
| `ng-gateway-xsd` | **570** | 4 | 仅用于 IEC 61850 离线 XSD 验证，却被挂进主网关启动链 |
| `ng-gateway-southward-transport` | **657** | 4 | 仅封装了 `socket2` TCP 绑定，完全适合作为 SPI 可选特性 |
| `ng-gateway-storage` | **989** | 2 | 只管 SQLite 连接打开与锁文件，与 53.7k LOC 的 `ng-gateway-repository` 强绑定却硬拆为两层 |
| `ng-gateway-pki` | **991** | 4 | `#![no_std]` PEM/X.509 工具，4 处轻量复用，适合作为 SPI 可选模块 |
| `ng-gateway-utils` | **1,100** | 4 | 仅 4 个小工具文件（`hash.rs` 28L、`url_encoder.rs` 5L、`log_files.rs` 303L、`zip_stream/` 759L），却插在 `runtime -> domain` 关键路径中间增加 1 层串行跳数！ |
| `ng-gateway-compression` | **1,147** | 2（共 4 处引用） | [Cargo.toml](../../../ng-gateway-compression/Cargo.toml#L1-L24) 专为 `ByteBudget` 受控压缩手搓 `zstd-sys`/`brotli`/`miniz_oxide` 封装与 `build.rs`，Axum + `tower-http` 与标准 `zstd` 即可完全取代 |

此外，全仓还遗留 **31 个空的 `src/` 幽灵目录**（如 `ng-gateway-common/src/{casbin,event,process,shutdown}`、`ng-gateway-domain/src/{ai,cache}`、`ng-gateway-storage/src/cache`、`ng-gateway-sdk/src/northward/{codec,mapping,payload,template}` 等），印证了多次局部重构未做彻底清理。

#### 病灶 2：`publish = true` 与私有运行时冲突导致的“100% 逐行复制”双份重复

这是本次代码法医审计中最具杀伤力的发现：因为 Cargo **严禁 `publish = true` 的 Crate 依赖 `publish = false` 的本地 Path Crate**，`ng-gateway-sdk` 无法依赖 `ng-gateway-runtime`。为了在 `cdylib` 两侧同时拥有 `ByteBudget` 和 `Cancellation`，工程中被迫将数千行核心运行时原语**逐字节复制**到两个 Crate 中：

| 相对模块路径 | `ng-gateway-sdk/src/` 行数 | `ng-gateway-runtime/src/` 行数 | 文本相似度 | 危害 |
| --- | ---: | ---: | ---: | --- |
| `cancellation.rs` | 570 | 570 | **100.00%** | 双份编译、双份维护、行为漂移风险 |
| `admission/future.rs` | 253 | 253 | **100.00%** | 完全冗余的重复实现 |
| `admission/text.rs` | 250 | 250 | **100.00%** | 完全冗余的重复实现 |
| `allocation/mutable.rs` | 208 | 208 | **100.00%** | 完全冗余的重复实现 |
| `admission/task.rs` | 410 | 446 | **92.88%** | 已产生细微分叉，Bug 修复需同步改两处 |
| `allocation/mod.rs` | 477 | 615 | **57.32%** | 同源演化分裂 |
| `admission/mod.rs` | 357 | 435 | **41.48%** | 由此催生了 57 行 `ng-gateway-plugin-runtime` 桥接壳！ |

#### 病灶 3：4–5 层模型漂移与 58 处同名结构体影子类

通过扫描 `pub struct/enum/trait/type`，系统内同一组核心业务概念（`Channel`、`Device`、`Point`、`Action`、`App`、`Driver`、`Plugin`）在 5 个 Crate 中反复重定义和拷贝转换：

- `ng-gateway-models`（106 个公开类型）
- `ng-gateway-sdk`（503 个公开类型，与 `domain` 碰撞 **24** 个同名类型，与 `repository` 碰撞 **6** 个）
- `ng-gateway-domain`（**1,044** 个公开类型，35,260 `src/` LOC）—— 且在 [ng-gateway-domain/Cargo.toml](../../../ng-gateway-domain/Cargo.toml#L10-L25) 中，领域层竟然直接依赖了 `http = "=0.2.12"`（Actix HTTP 0.2）、`ng-gateway-xsd`、`ng-gateway-ui-manifest` 与 `ng-gateway-sdk`！其内部还塞入了 **7,519 LOC** 的 `resource_quota/` 与 **1,011 LOC** 的 `resource_alarm.rs`。
- `ng-gateway-contracts`（357 个公开类型，13,413 `src/` LOC）—— **仅被 `ng-gateway-web` 独家消费**，却与 `ng-gateway-domain` 发生 **58 个同名类型碰撞**，其 [management/](../../../ng-gateway-contracts/src/management) 目录下 30 个模块（`action.rs`, `channel.rs`, `device.rs`, `point.rs`, `commissioning/`, `engineering/`, `network/` 等）几乎是 `ng-gateway-domain/src/domain/` 的 1:1 影子镜像！
- `ng-gateway-repository`（53,666 `src/` LOC，含 14.9k `commissioning/` + 9.3k `persistence/` + 6.6k `control_operation/`）—— 再加一层 SeaORM Entity 模型与手动 `From` 胶水。

#### 病灶 4：God-Crate `ng-gateway-sdk` 反向劫持全仓编译图

[ng-gateway-sdk/Cargo.toml](../../../ng-gateway-sdk/Cargo.toml#L1-L131)（45,683 `src/` LOC / 56,156 总 LOC）以 **27 个 Fan-in 消费者**位于几乎所有首方 Crate 的最底层，却塞进了完全不相干的重型职责：
- **19,156 LOC `ffi/`**：C ABI v5 导出表、句柄管理、跨镜像回调（静态编译 + gRPC 化后 **100% 归零**）；
- **Excel 读写引擎（`calamine` + `rust_xlsxwriter` + `zip` + `quick-xml` + `regex`）**：强迫不碰 Excel 的 Kafka/Pulsar 插件、所有南向驱动与 `ng-gateway-core` 全部编译 Excel 生态；
- **6 个重型 `build-dependencies`**（`syn`、`proc-macro2`、`toml_edit`、`sha2`、`serde_json`、`hex`）：`build.rs` 每次编译都要解析 Rust 源码 AST 计算 `native-product-v3` 哈希！
- **`tokio-serial` + `libc`**：强迫纯网络北向插件与 `web`/`core` 依赖串口栈；
- **1,481 LOC `engineering/`**：把 IEC 61850 专用工程声明塞进通用 SDK；
- **4,798 LOC `ui_schema/`**：把 UI 表单元数据与 Excel 模板解析耦合在一起。

#### 病灶 5：纵深 10 层串行编译瓶颈（单链 238,689 LOC）

通过 DAG 最长路径算法分析当前 52 个首方 Crate，得出编译关键路径：

- **最深依赖跳数（10 跳全串行）**：
  `ng-gateway-error (75)` → `ng-gateway-models (8,054)` → `ng-gateway-runtime (5,197)` → `ng-gateway-utils (1,100)` → `ng-gateway-domain (35,260)` → `ng-gateway-storage (989)` → `ng-gateway-repository (53,666)` → `ng-gateway-core (92,260)` → `ng-gateway-app (2,399)` → `ng-gateway-bin (303)`
- **最大累计 LOC 关键路径（9 跳、238,689 `src/` LOC 全串行）**：
  `error (75)` → `models (8,054)` → **`sdk (45,683)`** → **`domain (35,260)`** → `storage (989)` → **`repository (53,666)`** → **`core (92,260)`** → `app (2,399)` → `bin (303)`
- **Web 侧次关键路径（6 跳、150,562 `src/` LOC 全串行）**：
  `error (75)` → `models (8,054)` → `sdk (45,683)` → `domain (35,260)` → `common (12,734)` → `web (48,756)`

这意味着：在开发机限制 `-j 2` 的条件下，只要修改 `models` 或 `sdk` 一行代码，Cargo 必须**严格串行**重新类型检查、单态化并生成 23.8 万行 Rust 代码，多核并行度接近于零。

#### 病灶 6：单体膨胀与非核心职责污染主二进制

- [ng-gateway-core/Cargo.toml](../../../ng-gateway-core/Cargo.toml#L1-L179)（92,260 `src/` LOC）同时塞入了：
  - `network/`（**19,164 LOC**，拖入 Linux `zbus` 与 macOS `objc2` / `objc2-core-wlan` / `objc2-foundation` / `system-configuration`，实际只在 `gateway/mod.rs` 有一处对接点！）→ **必须拆出为独立守护进程 `ng-netd`**；
  - `engineering/`（**13,420 LOC**，拖入 `ng-engineering-iec61850`、`ng-proto-iec61850`、`ng-gateway-xsd`、`quick-xml`）→ **离线工程校验拆出为独立 CLI `ng-iec61850-lint`**；
  - `ng-gateway-native`（10,744 LOC）+ `libloading`（动态加载 `.so`/`.dylib`）→ **静态编译 + UDS gRPC 后彻底删除**。
- `ng-gateway-xtask`（130,526 `src/` LOC）+ `ng-gateway-verification-peer`（11,876 `src/` LOC）= **142,402 `src/` LOC**，其 `architecture/`（24.7k）、`verify/`（90.9k）、`sdk/`（9.0k）体量已超过网关核心引擎本身。

---

## 二、顶级 Rust 大仓标杆调研与 Workspace 架构公理

基于对 **Vector、Ruff、Zed、RisingWave、Databend、SurrealDB、Meilisearch** 以及 Aleksey Kladov（**matklad**）经典方法论 *Large Rust Workspaces* 的调研，顶级生产级 Rust 单仓在 Crate 组织、编译速度优化与 `crates.io` 发布上呈现出高度一致的工程共识：

| 标杆项目 | Workspace 组织形态与规模 | 编译速度优化核心手段 | `crates.io` 发布策略 | 对 `ng-gateway` 的直接启示 |
| --- | --- | --- | --- | --- |
| **Vector** (`vectordotdev/vector`) | 根二进制 + `lib/*`（~30+ 成员），数据源/Sink 通过 Cargo Feature 精准开关（`sources-*`/`sinks-*`） | 极致的 Feature 裁剪 + Rust 2024 + `[workspace.dependencies]` 集中锁版本 | 根应用与内部 `lib/*` 全面 `publish = false`，以二进制/Docker/DEB/RPM 为最终交付物 | **`ng-gateway-bin` 的 Cargo Feature 裁剪矩阵直接对标 Vector！** |
| **Ruff** (`astral-sh/ruff`) | 扁平 `crates/*`（~35–40 Crate），按编译边界清晰切分 AST / Parser / Linter / Formatter | 底层 AST Crate 极小且极稳定，上层 Linter/Formatter 高并发编译 | 内部引擎与测试全部 `publish = false`，专注产品发行 | **核心底层 `ng-gateway-types` 必须极小极纯净，禁止混入 I/O 或重依赖** |
| **Zed** (`zed-industries/zed`) | 扁平 `crates/*`（100+ Crate），按功能横向隔离 | 全面使用 `[workspace.package]` / `[workspace.lints]` 继承；小粒度独立叶子 Crate 最大化并发与增量缓存 | 内部组件全面 `publish = false` | **横向并行叶子 Crate（驱动/插件/协议）多不是问题，纵向串行深链才是杀手** |
| **RisingWave & Databend** | 50–60+ Crate，显式列出核心子系统 + 连接器；使用 `workspace-hack`（`cargo-hakari`） | 防止单个巨石 Crate 令 LLVM 内存和单线程前端 `typeck`/`borrowck` 爆炸；用 `cargo-hakari` 消除多特性重复编译 | 内部执行/存储引擎全部 `publish = false` | **切忌把 10 个驱动揉成 72k LOC 单一巨石 Crate！** |
| **SurrealDB & Meilisearch** | 内部引擎多 Crate 解耦（`surrealdb-core` 等）+ 极简对外 SDK / Client 边界 | 按平台 `cfg` 隔离原生与轻量构建；严格控制对外导出面 | **仅发布极少数对外 SDK / 公共 Facade**，内部存储/解析/引擎全部 `publish = false`，保持每日无痛破坏式重构能力 | **严控 `crates.io` 公共表面：只发稳定极简的 `ng-gateway-plugin-sdk`（及可选纯协议栈），所有内部实现 `publish = false`** |
| **matklad (*Large Rust Workspaces*)** | 扁平目录 + 严格浅层 DAG + 减少各 Crate 独立 `tests/` 集成测试二进制 | `cargo build --timings` 定位关键路径；采用 `lld`/`mold` 链接器；合并分散的集成测试二进制 | 明确区分公共库与私有应用边界 | **删除每个 Crate 下零散的 `tests/*.rs` 独立链接目标（汇总为单测试目标或模块内单测）可令 CI 链接时间减半** |

由此提炼出指导本次重构的 **5 条铁律**：
1. **压扁纵向关键路径，保持横向叶子并行**：纵向核心主干必须压到 **≤ 5 跳**，且底层 Crate 必须极致轻薄；横向互不依赖的协议与连接器必须独立成叶子 Crate，让 Cargo 吃满多核并保持单驱动增量编译在数秒内。
2. **重型外部/C 依赖必须“按 Crate 物理隔离”**：`rdkafka`（C/OpenSSL/Cyrus SASL）、`async-opcua-core-namespace`（710,084 LOC）、`libpcap`（`pcap`）、`dnp3`、`pulsar`、`rust_xlsxwriter`/`calamine` 绝不可跨边界污染无关 Crate。
3. **单一真源、零 `re-export` 兼容壳、零影子类**：删除所有无独立编译价值的微壳 Crate 与 1:1 镜像 `contracts` 层，类型在唯一归属层定义。
4. **公私分明（Cargo Publish Boundary）**：`publish = true` 的包必须 **100% 零私有 Workspace 依赖**，宁可独立成 1 个极简自包含 SDK，绝不把内部模型/错误/运行时暴露到 `crates.io`。
5. **现代 Rust 2024 + `resolver = "3"`**：原生 `async fn` in trait（大幅淘汰 `async-trait` 宏开销）、MSRV 感知解析、Workspace 统一 lints 与依赖继承。

---

## 三、全新 Workspace 拓扑收敛设计（透明双口径 + 粒度量化对比）

### 3.1 诚实透明的计数口径与三种聚合粒度硬核对比

在谈论“从 52 个首方 Crate 收敛到多少个”时，**必须拒绝数字魔术**，把**纵向核心平台（原 32 个）**与**横向协议/驱动/插件（原 20 个）**的计数口径拆开算清楚：

- **纵向核心平台 + 可执行程序 + 工具**：从 **32 个 → 11 个**（若将 `ng-gateway-northward-codec` 保持独立避免向南向驱动暴露 `jmespath`，则为 **12 个**）。其中**纯网关核心运行库仅 7 个**！
- **横向可插拔生态层**：6 个纯 Sans-IO 协议库 + 10 个南向驱动 + 4 个北向插件 = **20 个叶子 Crate**。

针对这 20 个横向 Crate，以下客观量化对比 **3 种拓扑聚合方案**的真实编译与工程表现：

| 评估维度 | **方案 A：双口径解耦（强推荐最优解）**<br>**11 核心 + 6 协议 + 10 驱动 + 4 插件 = 31 首方 Crate**（总 members 从 62→31，降 50%） | **方案 B：轻驱动分桶折中**<br>**11 核心 + 6 协议 + 6 驱动桶 + 4 插件 = 27 首方 Crate**（不独立协议则 21） | **方案 C：极致数量收敛**<br>**严格 18 首方 Crate**（10 核心 + 6 协议 + 1 `ng-drivers` + 1 `ng-plugins`；或收协议达 14） |
| --- | --- | --- | --- |
| **核心底座 Crate 数量** | **11 个**（32 → 11，-65.6%） | 11 个（32 → 11） | 10–11 个（合并 `common`→`core` 则 10） |
| **主干串行关键路径** | **4–5 跳，~65k LOC**（较旧 10 跳/238.7k **-73%**） | 4–5 跳，~65k LOC | 若合并 `common`→`core` 导致 `web` 串行等 `core`，关键路径反恶化至 **~95k LOC** |
| **全量构建并行度（CI / Release）** | **极高**：6 协议首波起跑 + 14 驱动/插件与 `storage`/`core`/`web` **全面并行** | **中高**：轻 PLC 桶（17k LOC）与表计桶（6.7k）合并后并行度小幅下降 | **差**：`ng-drivers` 聚合成 **72k LOC 单一巨石**，`ng-plugins` 聚合成 **32k LOC 巨石**；`rustc` 前端 typeck/borrowck 单线程阻塞！ |
| **改一行 Modbus 代码的增量编译** | **极快（~1–2s check）**：只重编 4.9k LOC 的 `ng-driver-modbus` + 2k `bin` 链接 | **中等（~4–6s）**：需连带重检 `s7`+`mc`+`ethernet-ip`（共 17k LOC） | **慢（~10–20s+）**：改 Modbus 触发 72k LOC 巨石内 `iec61850`(22k)+`opcua`(10k)+`iec104`(9.5k) dep-graph 扫描与 metadata 重写 |
| **开发机 `-j 2` 峰值内存** | **低且平稳**：单编译单元最大仅 `core` (~35k) / `web` (~28k) | 低至中 | **显著升高**：单 Crate 72k LOC + 全部重依赖宏展开在 LTO/LLVM 阶段内存飙升 |
| **Cargo Feature 裁剪纯净度** | **100% 物理纯净**：不选 `plugin-kafka` 连其 `Cargo.toml` 依赖图都不加载；不选 `plugin-opcua-server` 跳过 710k LOC `async-opcua-core-namespace` | **95%**：PLC 桶内 `optional = true` 依赖仍在同一 `Cargo.toml` 中混杂 | **差（`dev-dependencies` 灾难！）**：Cargo 的 `dev-dependencies` **不可设 `optional`**！跑 Modbus 单测被迫下载编译 `async-opcua-server`（710k LOC）、`pcap`、`dnp3`、`rdkafka`！ |
| **跨驱动架构防腐蚀** | **编译器强制零耦合**：驱动间物理不可见 | 桶内驱动可能互相 `use crate::...` 渗透 | 极易腐化为大泥球 |
| **协议库独立发布 `crates.io`** | **100% 结构就绪**（6 个独立零内部依赖 Crate） | 100% 就绪（若保留 6 协议） | 若为凑 14 个而吞并协议库，**彻底断送协议生态发布** |
| **心智模型与新驱动接入体验** | **1:1 极度直观**：新增一个驱动 = 新建 1 个目录 + 1 行 Feature | **不对称**：新人困惑为何 `iec104` 独立而 `modbus` 藏在 `plc` 桶内 | 新增驱动要在巨石 `Cargo.toml` 改几十行特性与条件编译 |

> **关键工程洞察（为什么 `dev-dependencies` 一票否决方案 C）**：
> 在 Cargo 规范中，`[dev-dependencies]` **不支持 `optional = true`**。一旦把 10 个南向驱动揉进同一个 `ng-drivers` Crate，哪怕你只执行 `cargo test -p ng-drivers --no-default-features --features modbus`，Cargo 依然必须编译该 Crate 的全部 `[dev-dependencies]`——包括 `ng-driver-opcua` 所需的 `async-opcua-server`（携带 **710,084 LOC** 的 `async-opcua-core-namespace`！）以及 `ng-driver-iec61850` 所需的 `rcgen`/`rust_xlsxwriter`。这在开发机 `-j 2` 下是不可接受的编译灾难。
>
> **结论**：**方案 A（11 核心 + 6 纯协议 + 10 驱动 + 4 插件 = 31 首方 Crate）是兼顾架构极简、编译速度极致与生态可扩展性的唯一最优解**。同时借助 `[workspace].default-members` 配合目录分组，日常开发心智聚焦于 `crates/` 下的 **11 个核心 Crate**。

---

### 3.2 方案 A 新 Workspace 目录布局与核心 Crate 职责定义

采用清晰、扁平的四象限目录布局（升级 **Rust 2024 Edition + `resolver = "3"`**）：

```text
ng-gateway/
├── Cargo.toml                         # 虚拟 Workspace 清单（resolver = "3", edition = "2024"）
├── proto/                             # 多语言外部插件 Protobuf 契约唯一真源（含 buf.yaml）
│   └── ng/gateway/plugin/v1/
│       ├── common.proto               # 值模型、时间戳、错误码、元数据
│       ├── driver.proto               # 南向外部驱动 gRPC over UDS 契约
│       └── plugin.proto               # 北向外部插件 gRPC over UDS 契约
├── crates/                            # 【纵向核心平台 + 可执行程序 + 工具：11 个 Crate】
│   ├── ng-gateway-types/              # L0  纯数据模型、值/时钟语义、统一错误（publish = false）
│   ├── ng-gateway-spi/                # L1  内置驱动/插件异步 Trait SPI、纯 UI Schema、可选 transport/pki/codec
│   ├── ng-gateway-plugin-sdk/         # L1B 【publish = true】外部 gRPC-over-UDS 插件独立 Rust SDK（零私有依赖）
│   ├── ng-gateway-common/             # L2A 配置 Settings、Tracing/Metrics、RBAC/Service Port Trait、轻量工具
│   ├── ng-gateway-storage/            # L2B SQLite WAL+FULL、sea-orm-migration、SeaORM 实体与全量 Repository
│   ├── ng-gateway-core/               # L3A 网关运行时引擎（采集/控制/南北向调度/外部 UDS gRPC 插件宿主/认证）
│   ├── ng-gateway-web/                # L3B Axum 0.8 + Hyper 1.x API、内收 DTO、rust-embed UI、Excel 导入导出、TLS
│   ├── ng-gateway-bin/                # L4  主网关可执行程序（组合根 + Cargo Feature 静态注册表，吞并原 app）
│   ├── ng-netd/                       # BIN 独立 Linux 网络/Wi-Fi/AP 守护进程（经 UDS 与网关通信）
│   ├── ng-iec61850-lint/              # BIN 独立离线 IEC 61850 SCL/NSD/XSD 校验与工程编译 CLI
│   └── ng-gateway-xtask/              # DEV 精简 96%（~3–5k LOC）：UI 打包、DEB/RPM/Homebrew 发版与 proto 生成
├── protocols/                         # 【纯 Sans-IO 工业协议栈：6 个独立 Crate，零内部依赖，可选 publish = true】
│   ├── ng-proto-iec61850/
│   ├── ng-proto-iec104/
│   ├── ng-proto-s7/
│   ├── ng-proto-mc/
│   ├── ng-proto-dlt645/
│   └── ng-proto-cjt188/
├── drivers/                           # 【内置南向驱动：10 个独立 rlib Crate，Cargo Feature 按需静态链接】
│   ├── ng-driver-modbus/
│   ├── ng-driver-s7/
│   ├── ng-driver-mc/
│   ├── ng-driver-dlt645/
│   ├── ng-driver-cjt188/
│   ├── ng-driver-iec104/
│   ├── ng-driver-iec61850/
│   ├── ng-driver-dnp3/
│   ├── ng-driver-ethernet-ip/
│   └── ng-driver-opcua/
├── plugins/                           # 【内置北向插件：4 个独立 rlib Crate，Cargo Feature 按需静态链接】
│   ├── ng-plugin-thingsboard/
│   ├── ng-plugin-opcua-server/
│   ├── ng-plugin-pulsar/
│   └── ng-plugin-kafka/
└── deploy/
    └── linux/scripts/factory/device-label/  # 独立产线工具，移出主 Workspace members
```

> **精妙细节说明（关于 `ng-gateway-northward-codec` 与 `ng-gateway-bench`）**：
> - **`ng-gateway-northward-codec`（5,902 LOC，依赖 `jmespath`）**：在 11 核心拓扑中作为 `ng-gateway-spi` 的可选特性 `northward-codec = ["dep:jmespath"]` 吸收（仅 `kafka`/`pulsar` 开启）；如果追求全量构建时让 10 个南向驱动**连 `jmespath` 的 1.5s 都不等待**，也可将其作为第 12 个轻量核心 Crate `crates/ng-northward-codec` 独立存在（下文待拍板清单将提供清晰选项）。
> - **`ng-gateway-bench`**：可选择作为独立子工作区（加入根 `[workspace].exclude`）或保留为非默认成员（不在 `default-members` 中），确保日常 `cargo check`/`cargo test` 零编译开销；测试夹具则效仿 Tokio/RisingWave 模式，通过 `ng-gateway-storage` 和 `ng-gateway-core` 的 `feature = "test-util"` 暴露，消除单独的 `tests/support` 跨层耦合 Crate。

#### 核心 11 个 Crate 内部精炼职责与体量预估

| 层级 | 新 Crate | 预估 `src/` LOC | 核心职责 | 严禁出现的依赖（防腐红线） |
| --- | --- | ---: | --- | --- |
| **L0** | `ng-gateway-types` | ~6,000 | 唯一数据真源：`NGValue`、采样与三时钟溯源（`sourceTime`/`receivedTime`/`dataTime`）、通道/设备/点位/动作核心领域值对象、统一 `GatewayError`/`DriverError`/`PluginError` | 禁 `tokio`、`sea-orm`、`axum`/`http`、`tonic`、`calamine`、`ByteBudget` |
| **L1** | `ng-gateway-spi` | ~7,500 | 静态内置驱动/插件原生 Rust 异步 Trait（`Driver`/`DriverFactory`/`NorthwardPlugin`/`PluginFactory`）、监督循环、重试退避、纯声明式 `UiSchema`（无 Excel！）；可选特性 `transport`（原 `southward-transport`）、`pki`（原 `ng-gateway-pki`）、`northward-codec`（原 `northward-codec`） | 禁 `ffi`/`libloading`、`sea-orm`、`axum`、`calamine`/`rust_xlsxwriter`、`build.rs` AST 哈希 |
| **L1B** | `ng-gateway-plugin-sdk` | ~2,500 | **`publish = true`**：外部第三方 gRPC-over-UDS 插件 SDK。内含 `proto/` 生成代码 + `ExternalDriver`/`ExternalPlugin` Trait + 自动微批缓冲/握手/心跳/优雅退出；供外部开发者及宿主 `feature = "host"` 共用 | **零私有 Workspace 依赖**，禁 `sea-orm`、`axum`、Excel、C-FFI |
| **L2A** | `ng-gateway-common` | ~8,000 | `Settings` 配置加载、Tracing 日志中心、Prometheus Metrics、RBAC 策略、Core/Web 解耦的 Service Port Trait（让 `core` 与 `web` 并行编译！）、基础小工具（原 `utils` 有效部分 + 精简 `cancellation`） | 禁 `sea-orm`、`axum`（只可用 `http 1.x` 通用原语如 `Method`）、驱动/协议实现 |
| **L2B** | `ng-gateway-storage` | ~20,000 | SQLite `WAL + synchronous=FULL` 连接池、标准 `sea-orm-migration` 数据库迁移、SeaORM Entity 与全量 CRUD/业务 Repository（吞并原 `storage` + 瘦身后 `repository`） | 禁 `axum`、`core`、`web`、自研 `ng-gateway-macros`、`ByteBudget` |
| **L3A** | `ng-gateway-core` | ~38,000 | 采集调度器、南向/北向生命周期与内存拓扑缓存、控制下发、静态内置工厂注册表接口、**外部 gRPC-over-UDS 插件宿主进程管理器**、JWT/认证服务 | 禁 `axum`、`zbus`/`objc2`（已迁 `ng-netd`）、`xsd-schema`/`ng-proto-iec61850`（已迁 `ng-iec61850-lint`）、`libloading` |
| **L3B** | `ng-gateway-web` | ~28,000 | **Axum 0.8 + Hyper 1.x** REST/WebSocket/SSE 服务、内收并瘦身原 `contracts` 请求/响应 DTO（消除 58 处影子类）、`tower-http` 压缩/CORS、可选 `ui-embedded`（直用 `rust-embed`）、**Excel 模板导入导出（唯一持有 `calamine`+`rust_xlsxwriter` 的 Crate！）**、TLS 管理、经 UDS 客户端转发网络管理请求至 `ng-netd` | 禁 `actix-*`、`sea-orm`、`ng-gateway-core` 具体实现类型（仅依赖 `common` Port Trait） |
| **L4** | `ng-gateway-bin` | ~2,000 | 唯一主二进制入口（吞并 `ng-gateway-app`）：CLI、全局分配器（Linux `jemalloc`）、组装 `storage` + `core` + `web` + **Cargo Feature 条件静态注册的内置驱动/插件** | 禁自派生 XSD worker、禁 `libloading` |
| **BIN** | `ng-netd` | ~10,000 | 独立 Linux 网络/Wi-Fi/AP/以太网守护进程（提取原 `core/src/network/`），独占 `zbus`/`NetworkManager`/`hostapd` 与 `CAP_NET_ADMIN`，通过 UDS 向上层提供受控接口 | 禁依赖 `core`/`storage`/`web`/任何工业驱动 |
| **BIN** | `ng-iec61850-lint` | ~8,000 | 独立离线 IEC 61850 工程工具 CLI：SCL/ICD/SCD 语法与 XSD 校验、NSD 规则检查、点表/预检报告导出（合并原 `xsd` + `engineering/iec61850` + `core/src/engineering/`） | 禁依赖 `core`/`storage`/`web` 运行时 |
| **DEV** | `ng-gateway-xtask` | ~4,000 | 瘦身 96%：仅保留 UI 构建同步、版本号核对、Linux DEB/RPM/Homebrew 打包编排、`.proto` 代码生成校验 | 禁 `architecture/` 24.7k AST 警察、`verify/` 91k、`sdk/` 9k 排练机 |

---

### 3.3 新 Workspace 单向无环依赖 DAG 图（Mermaid）

```mermaid
flowchart TD
    subgraph L0["Layer 0: 零依赖叶子底座（首波全并行起跑）"]
        TYPES["ng-gateway-types\n~6k LOC · 纯模型/时钟/错误"]
        PSDK["ng-gateway-plugin-sdk\n~2.5k LOC · publish=true\ngRPC over UDS + .proto"]
        PROTOS["protocols/ (6 个纯 Sans-IO 协议库)\niec61850 · iec104 · s7 · mc · dlt645 · cjt188\n零内部依赖 · 可选 publish=true"]
    end

    subgraph L1["Layer 1: 内置扩展 SPI"]
        SPI["ng-gateway-spi\n~7.5k LOC · 静态 Trait + UI Schema\n可选 features: transport / pki / northward-codec"]
    end

    subgraph L2["Layer 2: 基础设施 + 14 路并行连接器（全并行编译）"]
        COMMON["ng-gateway-common\n~8k LOC · Settings/Metrics/Ports"]
        STORAGE["ng-gateway-storage\n~20k LOC · SQLite WAL+FULL + sea-orm-migration"]
        DRIVERS["drivers/ (10 个南向驱动 rlib)\nmodbus · s7 · mc · dlt645 · cjt188\niec104 · iec61850 · dnp3 · ethernet-ip · opcua"]
        PLUGINS["plugins/ (4 个北向插件 rlib)\nthingsboard · opcua-server · pulsar · kafka"]
    end

    subgraph L3["Layer 3: 核心引擎与 Web 接口（全并行编译）"]
        CORE["ng-gateway-core\n~38k LOC · 采集/控制/调度/UDS 插件宿主"]
        WEB["ng-gateway-web\n~28k LOC · Axum 0.8 + Hyper 1.x\nDTO · rust-embed UI · Excel · TLS"]
    end

    subgraph L4["Layer 4: 最终可执行程序与开发工具"]
        BIN["ng-gateway-bin\n~2k LOC · 组合根 + Feature 静态注册"]
        NETD["ng-netd\n~10k LOC · 独立 Linux 网络守护进程"]
        LINT["ng-iec61850-lint\n~8k LOC · 独立离线 SCL/XSD CLI"]
        XTASK["ng-gateway-xtask\n~4k LOC · 精简打包/发布脚本"]
    end

    TYPES --> SPI
    TYPES --> COMMON
    TYPES --> STORAGE
    SPI --> COMMON
    SPI --> DRIVERS
    SPI --> PLUGINS
    PROTOS --> DRIVERS

    COMMON --> CORE
    STORAGE --> CORE
    SPI --> CORE
    PSDK --> CORE

    COMMON --> WEB
    SPI --> WEB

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

**编译关键路径对比（旧 vs 新）**：
- **旧架构**：`error → models → sdk(45.7k) → domain(35.3k) → storage → repository(53.7k) → core(92.3k) → app → bin` = **9–10 跳全串行，238,689 `src/` LOC**。
- **新架构**：`types(6k) → spi(7.5k) → common(8k) → core(38k) → bin(2k)` = **5 跳，~61.5k LOC**（另一并行分支 `types → storage(20k) → core → bin` 仅 **4 跳，~66k LOC**；`web(28k)` 与 `core(38k)` 及全部 14 个驱动/插件**完全并行**！）。
- **收益**：纵向串行关键路径 LOC 缩减 **73%**，且修改 `web` 零触发 `core`/`storage`/驱动重编，修改 `core` 零触发 `web`/驱动重编，修改任一驱动只重编该 3–22k LOC 单 Crate 与 2k `bin` 链接！

---

### 3.4 旧 52 个首方 Crate → 新架构 100% 全覆盖映射表

> 下表严格覆盖根 [Cargo.toml](../../../Cargo.toml#L2-L53) 中全部 **52 个首方 Crate**（编号 1–52），并附注 10 个 `third-party/async-opcua-*` 成员的处置方案，确保零遗漏、零 `re-export` 兼容壳。

| # | 旧 Crate 名 | 现路径链接 | 现 `src/` LOC (总 LOC) | 处置决策 | 目标归宿 | 精确重构理由 |
| ---: | --- | --- | ---: | --- | --- | --- |
| 1 | `ng-gateway-error` | [ng-gateway-error](../../../ng-gateway-error/Cargo.toml#L1-L17) | 75 (75) | **合并（停发）** | `crates/ng-gateway-types` | 仅 3 个微型错误枚举，强绑旧 C-ABI 与 `ByteBudget`，并入统一类型错误层，停止单独发 `crates.io` |
| 2 | `ng-gateway-models` | [ng-gateway-models](../../../ng-gateway-models/Cargo.toml#L1-L28) | 8,054 (8,054) | **重塑升级（停发）** | `crates/ng-gateway-types` | 剔除 `artifact_platform`/旧 `commissioning` 膨胀，吸收领域核心值模型，成为内部唯一 L0 真源，`publish = false` |
| 3 | `ng-gateway-plugin-wire` | [ng-gateway-plugin-wire](../../../ng-gateway-plugin-wire/Cargo.toml#L1-L16) | 283 (327) | **删除（停发）** | 由 `proto/` + `ng-gateway-plugin-sdk` 替代 | 旧 C-ABI JSON 信封已彻底退役，外部插件改强类型 gRPC Protobuf |
| 4 | `ng-gateway-sdk` | [ng-gateway-sdk](../../../ng-gateway-sdk/Cargo.toml#L1-L131) | 45,683 (56,156) | **拆解瘦身（停发旧包）** | 内置 Trait → `ng-gateway-spi`；Excel → `ng-gateway-web`；外部接口 → 新 `ng-gateway-plugin-sdk`；19.2k `ffi/` + 2.5k `ByteBudget` + `build.rs` AST 哈希 → **删除** | 解除 45.7k God-Crate 对 27 个下游的编译绑架；剥离 Excel/串口/FFI 污染；彻底终结与 `runtime` 的 100% 源码双份复制 |
| 5 | `ng-gateway-plugin-runtime` | [ng-gateway-plugin-runtime](../../../ng-gateway-plugin-runtime/Cargo.toml) | 57 (106) | **删除** | 无（彻底归零） | 仅 53 行 `SdkBudget`→`RuntimeBudget` 桥接壳，废止 `ByteBudget` 与 `cdylib` 后零存在价值 |
| 6 | `ng-gateway-runtime` | [ng-gateway-runtime](../../../ng-gateway-runtime/Cargo.toml#L1-L26) | 5,197 (7,505) | **拆解合并** | 取消/监督工具（~600L）→ `ng-gateway-common` / `ng-gateway-spi`；`admission/`+`allocation/`+`ProcessMemory`（~4kL）→ **删除** | 85% 代码为 `ByteBudget` 体系；废止后不再需要独立运行时微 Crate，并同步解绑 7 个 `third-party/async-opcua-*` 补丁 |
| 7 | `ng-gateway-native` | [ng-gateway-native](../../../ng-gateway-native/Cargo.toml#L1-L39) | 10,744 (13,731) | **删除** | 静态注册在 `ng-gateway-bin`；外部进程管理在 `ng-gateway-core` | 全量负责 `dlopen`/`goblin` ELF/Mach-O 校验、`WorkerAllocator`、C-ABI 句柄生命周期，全部随 `cdylib` 退役 |
| 8 | `ng-gateway-domain` | [ng-gateway-domain](../../../ng-gateway-domain/Cargo.toml#L1-L100) | 35,260 (36,642) | **拆解吸收** | 纯值对象 → `ng-gateway-types`；`settings`/`ports`/`rbac` → `ng-gateway-common`；`resource_quota`(7.5k)+`resource_alarm`(1k)+`native_artifact` → **删除**；`engineering` → `ng-iec61850-lint`；`network` → `ng-netd` | 消除 1,044 个膨胀类型、消除领域层依赖 `http 0.2` 与 `ng-gateway-xsd` 的架构倒置 |
| 9 | `ng-gateway-contracts` | [ng-gateway-contracts](../../../ng-gateway-contracts/Cargo.toml#L1-L25) | 13,413 (13,542) | **合并瘦身** | `crates/ng-gateway-web`（内部 `dto/` 模块，共享 `ng-gateway-types`） | 仅被 `web` 独家消费，与 `domain` 碰撞 58 个同名类；合并进 `web` 直接复用 `types` 消除数千行无意义 `From` 转换 |
| 10 | `ng-gateway-common` | [ng-gateway-common](../../../ng-gateway-common/Cargo.toml#L1-L84) | 12,734 (14,108) | **保留重塑** | `crates/ng-gateway-common` | 保留 `log`、`metrics`、`settings`、`permission`，吸收 `domain` Port Trait 与 `utils`，删除 4 个空目录与 `http 0.2` |
| 11 | `ng-gateway-utils` | [ng-gateway-utils](../../../ng-gateway-utils/Cargo.toml#L1-L58) | 1,100 (1,100) | **合并** | `log_files`/`hash`/`url_encoder` → `ng-gateway-common`；`zip_stream` → `ng-gateway-web` | 消除 1,100 行微 Crate 在 `runtime → domain` 关键路径中白占的 1 层串行深度 |
| 12 | `ng-gateway-pki` | [ng-gateway-pki](../../../ng-gateway-pki/Cargo.toml#L1-L27) | 991 (1,332) | **合并（可选特性）** | `crates/ng-gateway-spi`（`feature = "pki"`） | 仅 991 行 `#![no_std]` PEM/X.509 解析工具，由 `web` 和 3 个驱动/插件按需开启，减少独立微 Crate |
| 13 | `ng-gateway-compression` | [ng-gateway-compression](../../../ng-gateway-compression/Cargo.toml#L1-L24) | 1,147 (2,473) | **删除** | `tower-http::compression`（Web）+ 标准 `zstd`（Storage） | 仅为 `ByteBudget` 受控压缩手搓 `zstd-sys`/`brotli`/`miniz_oxide` 封装与 `build.rs`，全仓仅 4 处调用 |
| 14 | `ng-gateway-macros` | [ng-gateway-macros](../../../ng-gateway-macros/Cargo.toml) | 275 (275) | **删除** | 标准 `sea-orm-migration` + 原生 Entity 默认值 | 仅被 `repository` 的 16 个旧建表文件使用；迁标准 `sea-orm-migration` 后可彻底免除额外 proc-macro 编译开销 |
| 15 | `ng-gateway-storage` | [ng-gateway-storage](../../../ng-gateway-storage/Cargo.toml#L1-L34) | 989 (1,669) | **合并升级** | `crates/ng-gateway-storage`（吞并 `repository`） | 原 `storage` 仅 989 行连接器包装，与 `repository` 合并为统一 SQLite `WAL+FULL` + `sea-orm-migration` 持久化层 |
| 16 | `ng-gateway-repository` | [ng-gateway-repository](../../../ng-gateway-repository/Cargo.toml#L1-L94) | 53,666 (77,027) | **合并瘦身** | `crates/ng-gateway-storage` | 剔除 `ByteBudget` 写入器、`artifact_journal`（C-ABI）、`resource_alarm` 表及手写建表 DSL，迁至 `sea-orm-migration`，体量缩减 60%+ |
| 17 | `ng-gateway-core` | [ng-gateway-core](../../../ng-gateway-core/Cargo.toml#L1-L179) | 92,260 (150,540) | **保留并大幅拆分瘦身** | 主体 → `crates/ng-gateway-core`；`network/`(19.2k) → `ng-netd`；`engineering/`(13.4k) → `ng-iec61850-lint` | 剥离网络运维与离线工程，删除 `ByteBudget`/`native_operation`/`quota_recovery`，新增外部 UDS gRPC 插件宿主，体量从 92k 降至 ~38k |
| 18 | `ng-gateway-web` | [ng-gateway-web](../../../ng-gateway-web/Cargo.toml#L1-L227) | 48,756 (75,857) | **保留重塑** | `crates/ng-gateway-web` | 迁 **Axum 0.8 + Hyper 1.x**（清除全部 `actix-*` + `http 0.2`），吸收 `contracts` DTO、接收 Excel 导入导出、直用 `rust-embed` |
| 19 | `ng-gateway-app` | [ng-gateway-app](../../../ng-gateway-app/Cargo.toml#L1-L36) | 2,399 (3,906) | **合并** | `crates/ng-gateway-bin` | 仅被 `ng-gateway-bin` 独家消费的 2.4k 行组装层，无故增加 1 层串联与编译元数据开销，合并后主二进制一步成型 |
| 20 | `ng-gateway-bin` | [ng-gateway-bin](../../../ng-gateway-bin/Cargo.toml#L1-L72) | 303 (5,634) | **保留升级** | `crates/ng-gateway-bin` | 吸收 `app`，移除自派生 XSD 模式与 `WorkerAllocator`，成为支持 14 个驱动/插件按需裁剪的单一可执行组合根 |
| 21 | `ng-gateway-ui-manifest` | [ng-gateway-ui-manifest](../../../ng-gateway-ui-manifest/Cargo.toml#L1-L15) | 469 (812) | **删除/吸收** | `crates/ng-gateway-web`（`rust-embed` 内置哈希） | `rust-embed` 已原生提供编译期内容哈希与 MIME 嵌入，不再需要自定义 469 行 JSON 清单解析器 |
| 22 | `ng-gateway-ui-artifact` | [ng-gateway-ui-artifact](../../../ng-gateway-ui-artifact/Cargo.toml#L1-L21) | 934 (1,499) | **删除/吸收** | 精简 `crates/ng-gateway-xtask`（~100 行文件拷贝校验） | 仅给 `xtask` 和 `web/build.rs` 用的 `cap-std` 重度封装，彻底简化 |
| 23 | `ng-gateway-xsd` | [ng-gateway-xsd](../../../ng-gateway-xsd/Cargo.toml#L1-L21) | 570 (899) | **合并** | `crates/ng-iec61850-lint` | 彻底移出主网关二进制和 `core`/`domain`，归位至独立离线 IEC 61850 校验 CLI |
| 24 | `ng-gateway-southward-transport` | [ng-gateway-southward-transport](../../../ng-gateway-southward-transport/Cargo.toml#L1-L20) | 657 (1,106) | **合并（可选特性）** | `crates/ng-gateway-spi`（`feature = "transport"`） | 仅 657 行 `socket2` TCP 连接辅助，4 个南向驱动按需启用，消除碎微 Crate |
| 25 | `ng-gateway-northward-codec` | [ng-gateway-northward-codec](../../../ng-gateway-northward-codec/Cargo.toml#L1-L26) | 5,902 (6,992) | **合并（可选特性，或单留）** | `crates/ng-gateway-spi`（`feature = "northward-codec"`）*（备选：独立 `crates/ng-northward-codec`）* | 仅 Kafka 与 Pulsar 复用（`jmespath` 映射/模板编解码），按需开启不污染其他驱动/插件 |
| 26 | `ng-engineering-iec61850` | [ng-gateway-engineering/iec61850](../../../ng-gateway-engineering/iec61850/src/lib.rs#L1-L28) | 3,077 (3,077) | **合并** | `crates/ng-iec61850-lint`（运行时点表映射轻结构归 `ng-driver-iec61850`） | 将重型 MMS 回放/NSD/SCL 工程编译与在线运行期解耦 |
| 27 | `ng-gateway-opcua-codegen` | [ng-gateway-engineering/opcua-codegen](../../../ng-gateway-engineering/opcua-codegen/src/lib.rs#L1-L28) | 711 (2,108) | **删除** | 无（退回上游 `async-opcua` 工具链） | 零仓内消费者，仅为封装 vendored `third-party/async-opcua-codegen` 存在 |
| 28 | `ng-proto-iec61850` | [ng-gateway-protocols/iec61850](../../../ng-gateway-protocols/iec61850/Cargo.toml#L1-L20) | 37,359 (64,481) | **保留（移至 `protocols/`）** | `protocols/ng-proto-iec61850` | 纯 Sans-IO、`#![forbid(unsafe_code)]`、仅 3 个轻依赖；清理 `dev-dependencies` 对私有 `ng-gateway-xsd` 的引用后可二批独立发 `crates.io` |
| 29 | `ng-proto-iec104` | [ng-gateway-protocols/iec104](../../../ng-gateway-protocols/iec104/Cargo.toml) | 4,558 (7,691) | **保留（移至 `protocols/`）** | `protocols/ng-proto-iec104` | 纯 Sans-IO、零 `unsafe`、零内部依赖，具备首批发布 `crates.io` 资格 |
| 30 | `ng-proto-s7` | [ng-gateway-protocols/s7](../../../ng-gateway-protocols/s7/Cargo.toml) | 3,266 (3,920) | **保留（移至 `protocols/`）** | `protocols/ng-proto-s7` | 纯 Sans-IO、零 `unsafe`、仅 `bytes`/`thiserror`/`chrono`，具备首批发布 `crates.io` 资格 |
| 31 | `ng-proto-mc` | [ng-gateway-protocols/mc](../../../ng-gateway-protocols/mc/Cargo.toml) | 2,789 (4,005) | **保留（移至 `protocols/`）** | `protocols/ng-proto-mc` | 纯 Sans-IO、零 `unsafe`、仅 `bytes`/`thiserror`，具备首批发布 `crates.io` 资格 |
| 32 | `ng-proto-dlt645` | [ng-gateway-protocols/dlt645](../../../ng-gateway-protocols/dlt645/Cargo.toml) | 1,056 (1,474) | **保留（移至 `protocols/`）** | `protocols/ng-proto-dlt645` | 纯 Sans-IO、零 `unsafe`、仅 `bytes`/`thiserror`，`crates.io` 生态空白，强烈推荐首批发布 |
| 33 | `ng-proto-cjt188` | [ng-gateway-protocols/cjt188](../../../ng-gateway-protocols/cjt188/Cargo.toml) | 1,388 (1,897) | **保留（移至 `protocols/`）** | `protocols/ng-proto-cjt188` | 纯 Sans-IO、零 `unsafe`、仅 `bytes`/`thiserror`，`crates.io` 生态空白，强烈推荐首批发布 |
| 34 | `ng-driver-modbus` | [ng-gateway-southward/modbus](../../../ng-gateway-southward/modbus/Cargo.toml#L1-L37) | 4,880 (7,420) | **保留转纯 `rlib`** | `drivers/ng-driver-modbus` | 移除 `cdylib` 与 `sdk = "=0.7.0"`，改静态注册 + Feature `driver-modbus`，独立隔离 `tokio-modbus`/`tokio-serial` |
| 35 | `ng-driver-s7` | [ng-gateway-southward/s7](../../../ng-gateway-southward/s7/Cargo.toml) | 4,329 (6,225) | **保留转纯 `rlib`** | `drivers/ng-driver-s7` | 移除 `cdylib`，静态链接 + Feature `driver-s7`，依赖 `ng-proto-s7` |
| 36 | `ng-driver-mc` | [ng-gateway-southward/mc](../../../ng-gateway-southward/mc/Cargo.toml) | 3,169 (4,559) | **保留转纯 `rlib`** | `drivers/ng-driver-mc` | 移除 `cdylib`，静态链接 + Feature `driver-mc`，依赖 `ng-proto-mc` |
| 37 | `ng-driver-dlt645` | [ng-gateway-southward/dlt645](../../../ng-gateway-southward/dlt645/Cargo.toml) | 3,741 (6,476) | **保留转纯 `rlib`** | `drivers/ng-driver-dlt645` | 移除 `cdylib`，静态链接 + Feature `driver-dlt645`，依赖 `ng-proto-dlt645` + `tokio-serial` |
| 38 | `ng-driver-cjt188` | [ng-gateway-southward/cjt188](../../../ng-gateway-southward/cjt188/Cargo.toml) | 2,955 (4,507) | **保留转纯 `rlib`** | `drivers/ng-driver-cjt188` | 移除 `cdylib`，静态链接 + Feature `driver-cjt188`，依赖 `ng-proto-cjt188` + `tokio-serial` |
| 39 | `ng-driver-iec104` | [ng-gateway-southward/iec104](../../../ng-gateway-southward/iec104/Cargo.toml) | 9,452 (13,876) | **保留转纯 `rlib`** | `drivers/ng-driver-iec104` | 移除 `cdylib`，静态链接 + Feature `driver-iec104`，依赖 `ng-proto-iec104` |
| 40 | `ng-driver-iec61850` | [ng-gateway-southward/iec61850](../../../ng-gateway-southward/iec61850/Cargo.toml#L1-L59) | 22,211 (38,013) | **保留转纯 `rlib`** | `drivers/ng-driver-iec61850` | 物理隔离 22.2k LOC 与原生 `libpcap`（GOOSE 抓包，可进一步设内部 `goose` sub-feature！），Feature `driver-iec61850` |
| 41 | `ng-driver-dnp3` | [ng-gateway-southward/dnp3](../../../ng-gateway-southward/dnp3/Cargo.toml#L1-L47) | 5,557 (8,158) | **保留转纯 `rlib`** | `drivers/ng-driver-dnp3` | 物理隔离重型 `dnp3` 协议栈与 `tokio-serial`，Feature `driver-dnp3` |
| 42 | `ng-driver-ethernet-ip` | [ng-gateway-southward/ethernet-ip](../../../ng-gateway-southward/ethernet-ip/Cargo.toml#L1-L45) | 4,875 (10,519) | **保留转纯 `rlib`** | `drivers/ng-driver-ethernet-ip` | 物理隔离 `rust-ethernet-ip` 5 Crate 族，Feature `driver-ethernet-ip` |
| 43 | `ng-driver-opcua` | [ng-gateway-southward/opcua](../../../ng-gateway-southward/opcua/Cargo.toml#L1-L54) | 10,449 (13,865) | **保留转纯 `rlib`** | `drivers/ng-driver-opcua` | 物理隔离庞大的 `async-opcua-client/types/crypto`（~18万 LOC），移除 `runtime`/`plugin-runtime`，Feature `driver-opcua` |
| 44 | `ng-plugin-thingsboard` | [ng-gateway-northward/thingsboard](../../../ng-gateway-northward/thingsboard/Cargo.toml#L1-L55) | 12,668 (14,985) | **保留转纯 `rlib`** | `plugins/ng-plugin-thingsboard` | 移除 `cdylib` 与 `plugin-runtime`/`runtime`，物理隔离 `rumqttc-v4-next` + `reqwest`，Feature `plugin-thingsboard` |
| 45 | `ng-plugin-opcua-server` | [ng-gateway-northward/opcua-server](../../../ng-gateway-northward/opcua-server/Cargo.toml#L1-L53) | 8,966 (10,484) | **保留转纯 `rlib`** | `plugins/ng-plugin-opcua-server` | **最关键隔离点**：不开启 `plugin-opcua-server` 即可彻底跳过 **710,084 LOC 的 `async-opcua-core-namespace`** 与 `async-opcua-server`！ |
| 46 | `ng-plugin-pulsar` | [ng-gateway-northward/pulsar](../../../ng-gateway-northward/pulsar/Cargo.toml#L1-L44) | 5,739 (11,645) | **保留转纯 `rlib`** | `plugins/ng-plugin-pulsar` | 移除 `cdylib` 与 `plugin-runtime`/`runtime`，物理隔离 `pulsar` + `prost`，Feature `plugin-pulsar` |
| 47 | `ng-plugin-kafka` | [ng-gateway-northward/kafka](../../../ng-gateway-northward/kafka/Cargo.toml#L1-L39) | 4,743 (6,301) | **保留转纯 `rlib`** | `plugins/ng-plugin-kafka` | **最关键 C 工具链隔离点**：不开启 `plugin-kafka` 即可彻底跳过 `rdkafka` + vendored OpenSSL + Cyrus SASL + CMake 交叉编译！ |
| 48 | `ng-gateway-xtask` | [ng-gateway-xtask](../../../ng-gateway-xtask/Cargo.toml) | 130,526 (170,031) | **裁撤 96%** | `crates/ng-gateway-xtask`（~4k LOC） | 删除 `architecture/`(24.7k)、`verify/`(90.9k)、`sdk/`(9.0k)，只留轻量打包/UI/版本/proto 工具 |
| 49 | `ng-gateway-verification-peer` | [ng-gateway-xtask/peers](../../../ng-gateway-xtask/peers/Cargo.toml) | 11,876 (13,214) | **删除** | 无（回归标准集成测试与 Docker Compose 模拟器） | 仅为重型 `xtask verify` 自建的伪造 MQTT/AP/hostapd/RTU 伴生进程，随 `xtask` 裁撤一并清理 |
| 50 | `ng-gateway-bench` | [ng-gateway-bench](../../../ng-gateway-bench/Cargo.toml) | 4,045 (4,411) | **移出主默认成员** | 移至独立 `benches/` 子工作区（放进根 `exclude`）或保留为非默认成员 | 避免拉动 `ng-driver-modbus` + `ng-driver-opcua` + `rust_xlsxwriter` 污染常规 `cargo check --workspace` |
| 51 | `ng-gateway-test-support` | [tests/support](../../../tests/support/Cargo.toml) | 1,485 (1,485) | **拆解融入** | `ng-gateway-storage`（`feature = "test-util"`）+ `ng-gateway-core`（`feature = "test-util"`） | 移除 `native_budget`/`native_logging` 废弃测试桩；采用 Tokio/RisingWave 标准的 `test-util` 特性消除额外跨层 Crate |
| 52 | `ng-gateway-device-label` | [device-label](../../../deploy/linux/scripts/factory/device-label/src/main.rs#L1-L30) | 507 (878) | **移出主 Workspace** | 保留原路径但移入根 `[workspace].exclude` 独立编译 | 零内部依赖的纯 Linux 工厂贴标机 CLI，不应出现在主网关 Workspace 成员表中 |
| *新增 A* | *(原 `core/src/network/`)* | [ng-gateway-core/src/network](../../../ng-gateway-core/Cargo.toml#L85-L120) | *19,164* | **拆分独立** | `crates/ng-netd`（新独立 Linux 守护进程） | 彻底解除主网关对 `zbus`/NetworkManager/hostapd/`objc2` 与特权权限的绑定 |
| *新增 B* | *(原 `xsd`+`eng`+`core/eng`)* | [ng-gateway-core/src/engineering](../../../ng-gateway-core/src/lib.rs#L12) | *17,067* | **合并独立** | `crates/ng-iec61850-lint`（新独立离线 CLI） | 彻底解除主网关对 `xsd-schema`/`iri-string`/自派生子进程模式的绑定 |
| *新增 C* | *(原外部 `sdk` + `plugin-wire`)* | — | *~2,500* | **全新构建** | `crates/ng-gateway-plugin-sdk`（`publish = true`） | 全新极简 gRPC-over-UDS 外部插件 SDK，取代 56k 旧 `ng-gateway-sdk` 四件套 |
| *附注* | `third-party/async-opcua-*`（10 个） | [Cargo.toml](../../../Cargo.toml#L54-L63) | 949,331 (950,654) | **移出 Workspace Members** | 废止 `ByteBudget` 后尽可能回归上游 `crates.io`；极少数必需补丁（如 `SecurityMode=None` null nonce / 外部 Endpoint 广告）作为最小化 `[patch.crates-io]` 且放入 `exclude` | 彻底清出 95 万行第三方法外代码，Workspace Members 从 **62 → 31（腰斩 50%）** |

---

### 3.5 `ng-gateway-bin` Cargo Feature 裁剪矩阵设计

静态编译 14 个内置驱动/插件后，**Cargo Feature 裁剪矩阵**是边缘硬件（ARM64 工控机、64MB–256MB 内存低配网关、无 C++ 工具链离线产线）的核心竞争力。对标 Vector 的 `sources-*`/`sinks-*` 模式，[crates/ng-gateway-bin/Cargo.toml] 精确设计如下：

```toml
[package]
name = "ng-gateway-bin"
version.workspace = true
edition.workspace = true
publish = false

[features]
# 默认构建：包含全部 14 个内置驱动/插件 + 外部 UDS gRPC 插件支持（开箱即用）
default = ["preset-full", "external-plugins", "metrics-prometheus"]

# ── 1. 场景化产线组合 Preset ──────────────────────────────────────────────
# 极简边缘底座（零内置协议驱动，仅靠外部 gRPC-over-UDS 插件或按需叠选）
preset-minimal = []

# 离散制造 / 工厂 PLC 产线（纯 Rust，零 C/C++/libpcap/OpenSSL 依赖，交叉编译极速！）
preset-factory-plc = [
  "driver-modbus",
  "driver-s7",
  "driver-mc",
  "driver-ethernet-ip",
  "plugin-thingsboard",
]

# 电力变电站 / 能源调度网关（IEC 61850 + IEC 104 + DNP3 + Modbus + OPC UA Server）
preset-power-substation = [
  "driver-iec61850",
  "driver-iec104",
  "driver-dnp3",
  "driver-modbus",
  "plugin-opcua-server",
]

# 智慧水电气热表计网关（超轻量级，适合低配 ARM32/ARM64 嵌入式盒子）
preset-smart-meter = [
  "driver-dlt645",
  "driver-cjt188",
  "driver-modbus",
  "plugin-thingsboard",
]

# 全量商业发行版（Docker / DEB / RPM / Homebrew 官方默认）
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
  "driver-iec61850",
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

# ── 2. 10 个原子南向驱动 Feature ──────────────────────────────────────────
driver-modbus      = ["dep:ng-driver-modbus"]
driver-s7          = ["dep:ng-driver-s7"]
driver-mc          = ["dep:ng-driver-mc"]
driver-dlt645      = ["dep:ng-driver-dlt645"]
driver-cjt188      = ["dep:ng-driver-cjt188"]
driver-iec104      = ["dep:ng-driver-iec104"]
driver-iec61850    = ["dep:ng-driver-iec61850"]
# 细粒度子特性：允许无 libpcap 环境下仅启用 IEC 61850 MMS，跳过 GOOSE 抓包！
driver-iec61850-goose = ["driver-iec61850", "ng-driver-iec61850/goose"]
driver-dnp3        = ["dep:ng-driver-dnp3"]
driver-ethernet-ip = ["dep:ng-driver-ethernet-ip"]
driver-opcua       = ["dep:ng-driver-opcua"]

# ── 3. 4 个原子北向插件 Feature ───────────────────────────────────────────
plugin-thingsboard  = ["dep:ng-plugin-thingsboard"]
plugin-opcua-server = ["dep:ng-plugin-opcua-server"]
plugin-pulsar       = ["dep:ng-plugin-pulsar"]
plugin-kafka        = ["dep:ng-plugin-kafka"]

# ── 4. 平台横切能力 Feature ───────────────────────────────────────────────
ui-embedded        = ["ng-gateway-web/ui-embedded"]
external-plugins   = ["ng-gateway-core/external-plugins"]
metrics-prometheus = ["ng-gateway-common/metrics-prometheus"]
```

#### 裁剪矩阵对构建速度、工具链依赖与产物体积的量化收益

| 客户构建配置命令 | 编入驱动/插件 | 被彻底跳过的高昂代价依赖 | 交叉编译所需系统 C 库 | 预估编译耗时与体积改善（相对全量） |
| --- | --- | --- | --- | --- |
| `--no-default-features --features "preset-smart-meter"` | `dlt645`, `cjt188`, `modbus`, `thingsboard` | 跳过 **`async-opcua-core-namespace`(710k)**、`rdkafka`(C/OpenSSL/SASL)、`libpcap`、`dnp3`、`pulsar`、`ng-proto-iec61850`(37k)、`tonic` | **零外部 C 依赖**（纯 Rust + 静态 musl/gnu） | 编译快 **~65–75%**，Release 体积缩减 **~55–65%** |
| `--no-default-features --features "preset-factory-plc,external-plugins"` | `modbus`, `s7`, `mc`, `ethernet-ip`, `thingsboard` + UDS 插件 | 跳过 `async-opcua`(950k)、`rdkafka`、`libpcap`、`dnp3`、`pulsar`、`iec61850` | **零外部 C 依赖**（仅需 `protoc` 或预生成 `.rs`） | 编译快 **~60%**，Release 体积缩减 **~50%** |
| `--no-default-features --features "driver-modbus,driver-iec61850,plugin-thingsboard"` | `modbus`, `iec61850(仅MMS)`, `thingsboard` | 跳过 `libpcap`（不开 `goose`）、`async-opcua`(950k)、`rdkafka`、`pulsar`、`dnp3` | **零 `libpcap` / 零 `librdkafka`！** | 解决无 `libpcap-dev` 产线容器的编译痛点 |
| `--features "preset-full"`（默认全量） | 全部 14 个内置 + 外部 UDS 插件 + 内嵌 UI | 无（完整官方发行版） | `cmake` + `cyrus-sasl`（仅 `kafka`）、`libpcap`（仅 `iec61850-goose`） | 保持官方单文件全能力交付；相比旧 `14×cdylib` 消除 14 份重复静态链接的 `tokio`/`serde`/`tracing` 体积（总安装包体积预计再降 **40–60%**！） |

#### 静态注册表零成本编译期装配示例

在 `crates/ng-gateway-bin/src/registry.rs` 中，以不足 50 行标准安全 Rust 替代原 `ng-gateway-native` 10,744 LOC 的 `dlopen` 装载器：

```rust
pub fn build_builtin_registries() -> BuiltinRegistries {
    let mut drivers = StaticDriverRegistry::new();
    #[cfg(feature = "driver-modbus")]
    drivers.register(ng_driver_modbus::factory());
    #[cfg(feature = "driver-s7")]
    drivers.register(ng_driver_s7::factory());
    // ... 其余 8 个驱动同理，零 unsafe、零 ABI 版本校验、零双份 allocator 冲突！

    let mut plugins = StaticPluginRegistry::new();
    #[cfg(feature = "plugin-thingsboard")]
    plugins.register(ng_plugin_thingsboard::factory());
    // ... 其余 3 个插件同理

    BuiltinRegistries { drivers, plugins }
}
```

> **开发与 CI 构建加速配套建议**：
> 1. 升级 **`resolver = "3"`**（Rust 2024 默认），配合 `[workspace].default-members = ["crates/ng-gateway-bin"]`；
> 2. Linux CI 引入 **`mold` 或 `lld`** 链接器，配合已有的 macOS `split-debuginfo = "unpacked"`；
> 3. **暂不需要引入 `cargo-hakari`**：`cargo-hakari` 主要面向 80+ Crate、多二进制频繁交错特性编译的巨型仓库（如 RisingWave/Diem）。本重构中 14 个连接器统一经由 `[workspace.dependencies]` 继承完全一致的 `tokio`/`serde`/`bytes` 特性集，Cargo 特性统一化已接近最优；若未来驱动数扩展到 30+ 且 `cargo build --timings` 暴露 `tokio`/`serde` 重复编译，再一键引入 `cargo-hakari` 即可。

---

## 四、`crates.io` 独立发布战略深度评估（逐包解剖 + 三种战略对比）

### 4.1 根本架构范式转移：外部消费者彻底变了！

过去发布 `ng-gateway-error`、`ng-gateway-models`、`ng-gateway-plugin-wire`、`ng-gateway-sdk` 四件套到 `crates.io`，有且仅有一个历史前提：**第三方开发者必须用与宿主精确对齐的 Rust SDK 编译 `cdylib` 动态库并通过 C ABI v5 装入主进程**。

在拍板**“14 个内置驱动/插件静态编译 + 外部第三方插件改进程外 gRPC over UDS”**后，这一历史前提已 **100% 瓦解**：
- **内置 14 个驱动/插件**就在本仓库内，直接用 Workspace Path 依赖内部 `ng-gateway-spi`，**根本不需要经过 `crates.io`**；
- **外部第三方插件**运行在独立进程中，通过 Unix Domain Socket 上的版本化 **gRPC / Protobuf** 与网关通信——它们**不共享内存、不共享分配器、不共享 C ABI、甚至不要求用 Rust 编写**！

### 4.2 逐包法医级解剖：为什么旧 0.7.0 四件套必须全部退场

| 旧包名（现 `0.7.0`） | 为什么**绝不应再继续发布**到 `crates.io`？ | 若强行继续发布的架构恶果 |
| --- | --- | --- |
| **`ng-gateway-sdk`**<br>（45.7k LOC，32 外部依赖） | 1) 其 42% 代码（19.2k `ffi/`）是已废弃的 C ABI v5 胶水；<br>2) 混杂 `calamine`/`rust_xlsxwriter`/`tokio-serial`/`ByteBudget`/`engineering/`，对一个只想写 gRPC 插件的外部开发者堪称灾难级依赖污染；<br>3) 强绑 `=0.7.0` 精确版本锁与 9k LOC `xtask sdk` OCI 排练验证。 | 每次内部改一个 Trait 签名或删除 Excel 字段，都要被迫升主/次版本、维护迁移文档，拖死整个网关迭代速度。 |
| **`ng-gateway-models`**<br>（8.1k LOC，29 消费者） | 表面叫“共享值模型”，实际深度混杂内部 SQLite 持久化修订号（`identity.rs`）、原生制品平台标签（`artifact_platform.rs`）、内部调试会话状态（`commissioning/` 1,403L）。外部 gRPC 插件的数据载体是 **Protobuf Message**，绝不该直接耦合网关内部 Rust 领域结构体！ | **SemVer 泥潭**：给 `Channel`/`Point` 内部结构增删字段或重构值表示，立即触发下游 Breaking Change；并且强迫内部 `types` 永远背负公共向后兼容包袱。 |
| **`ng-gateway-error`**<br>（75 LOC） | 仅 3 个微型 enum（`CapabilityError`、`WritePointErrorKind`、`DeclarationError`），且 `CapabilityError::ResourceExhausted` 与 `WritePointErrorKind::ResourceExhausted` 直接硬编码了已废止的 `ByteBudget` 语义。在 gRPC 架构下，错误语义由标准 `tonic::Status` + Protobuf `ErrorCode` 枚举承载。 | 维持一个 75 行的公共包纯属命名空间噪音和发版仪式感浪费。 |
| **`ng-gateway-plugin-wire`**<br>（283 LOC） | 仅包含旧 C ABI 跨边界 JSON 信封（`envelope.rs` 211L）与扩展存储 JSON 请求（`extension.rs` 64L）。gRPC over UDS 下，Protobuf 本身就是强类型二进制 Wire 协议，JSON Wire Crate 彻底过时。 | 与新 gRPC 协议直接冲突，误导外部开发者。 |

#### 旧 `crates.io` `0.7.0` 四件套的体面退役操作（Deprecation Playbook）

`crates.io` 是不可变索引（无法删除已发布 crate，且不应随意 `cargo yank` 破坏已有锁定用户）：
1. **保留 `0.7.0` 不 yank**，但永久停止发布 `0.8.0+`；
2. 可选方案：发一个轻量提示补丁（或在仓库 `README.md` 与 `docs.rs` 首页清晰声明，以及在旧四件套最后一次维护声明中加注 `deprecated` badge），明确指引：
   - 编写外部插件 → 迁移至全新 **`ng-gateway-plugin-sdk`**（或直接使用官方 `.proto` 契约）；
   - 使用纯 Rust 工业协议栈 → 直接选用 **`ng-proto-*`** 系列。

---

### 4.3 真正应该发布的包：三梯队精准分级战略

#### 第一梯队（强烈推荐 `publish = true`）：外部插件生态最小稳定面

1. **`ng-gateway-plugin-sdk`（全新独立 Crate，~2,000–3,000 LOC）**
   - **定位**：外部 Rust 开发者编写南向自定义驱动或北向自定义插件的**唯一官方 Crate**（一个包搞定，彻底终结四件套依赖锁死！）。
   - **核心能力（开箱即用的“电池全包”体验）**：
     - 内置版本化 `ng.gateway.plugin.v1` Protobuf 生成类型（支持直接发布预生成的 Rust 代码，避免强迫外部 Rust 开发者安装 `protoc`！）；
     - 极其优雅的高层异步 Trait：`ExternalDriver`、`ExternalPlugin`（基于 Rust 2024 原生 `async fn` / `tonic`）；
     - **内置工业级运行脚手架**：自动监听 `NG_PLUGIN_SOCKET` 环境变量的 UDS、启动握手与能力声明（Schema/Capabilities）、**内置零丢包微批缓冲（Micro-Batcher）** 将高频点位采样聚合为批量 gRPC Stream 帧以打平 IPC 延迟、自动心跳保活、结构化日志桥接（通过 gRPC Log Stream 回传宿主）、`SIGTERM`/`SIGINT` 优雅排空退出！
     - 通过 `feature = "host"`（默认关闭），宿主 `ng-gateway-core` 可直接复用同一份生成的 gRPC Client/Server Stub，保证零双份代码！
   - **依赖纯净度**：**0 私有 Workspace 依赖**（严格遵守 Cargo 发布铁律），仅依赖 `tonic`、`prost`、`prost-types`、`tokio`、`tokio-stream`、`bytes`、`serde`、`serde_json`、`thiserror`、`tracing`、`hyper-util`。零 Core、零 DB、零 Axum、零 Excel、零 C-FFI！
   - **SemVer 极易稳定**：Protobuf 天然支持“只增字段、不改编号、未知字段透传”的向后演进；宿主 `v0.5`、`v0.6`、`v1.0` 可长期兼容同一大版本 `ng-gateway-plugin-sdk = "0.1"` / `"1.0"` 插件进程，**彻底告别过去“升级宿主必须重编所有第三方 `.so`”的噩梦**！

2. **多语言 `.proto` 契约分发（GitHub Release + Buf Schema Registry `buf.build/ng-gateway/plugin`）**
   - **战略价值**：工业现场大量定制驱动/MES 对接由 **Go、Python、C#、C++** 团队完成。将 `proto/ng/gateway/plugin/v1/*.proto` 推送到 **Buf Schema Registry (BSR)** 并在 GitHub Release 附带契约归档，第三方团队无需懂 Rust，只需一行 `buf generate` 即可在 10 分钟内用 Go/Python 写出隔离运行、崩了自动拉起的生产级插件——这是对标 **HashiCorp `go-plugin`** 与 **Envoy External Processing** 的顶级开放生态打法！

---

#### 第二梯队（战略推荐分阶段 `publish = true`）：6 个纯 Rust Sans-IO 工业协议栈

本次静态代码审计揭示了一个惊人的宝藏资产：**仓库中现有的 6 个 `ng-proto-*` 协议 Crate 已经处于极罕见的工业级纯净状态！**

| 协议 Crate | `src/` LOC | 现有内部依赖 | 现有外部依赖 | `unsafe` 数量 | `crates.io` 当前竞品格局（线上实证） | 发布价值与推荐批次 |
| --- | ---: | :---: | --- | ---: | --- | --- |
| **`ng-proto-dlt645`** | 1,056 | **0** | `bytes`, `thiserror` | **0** (`#![forbid]`) | **几乎完全空白（蓝海）**！国内智能电表/国网抄表刚需，无主流纯 Rust crate | **第一批（极高 ROI）**：发布即占据中文/工业 Rust 生态事实标准位！ |
| **`ng-proto-cjt188`** | 1,388 | **0** | `bytes`, `thiserror` | **0** (`#![forbid]`) | **几乎完全空白（蓝海）**！国内水/气/热表标准，无主流纯 Rust crate | **第一批（极高 ROI）**：与 `dlt645` 形成国内公用事业表计双壁！ |
| **`ng-proto-mc`** | 2,789 | **0** | `bytes`, `thiserror` | **0** (`#![forbid]`) | 竞品极少（仅 `tokio-mc` 绑定 Tokio I/O）；缺少纯 Sans-IO + 读写请求合包规划器（`planner.rs` 943L） | **第一批（高 ROI）**：三菱/基恩士 PLC 离散制造大盘刚需，纯 Sans-IO 降维打击 |
| **`ng-proto-s7`** | 3,266 | **0** | `bytes`, `thiserror`, `chrono` | **0** (`#![forbid]`) | 有 `rust7`、`s7comm`、`s7connector-rs` 等，但多与 Tokio/I/O 耦合；本库具备纯 Sans-IO + PDU 分片重组 + 地址优化规划器（`planner.rs` 621L） | **第一批（高 ROI）**：西门子 S7 流量最大，适合引流全球工业 Rust 开发者 |
| **`ng-proto-iec104`** | 4,558 | **0** | `bytes`, `thiserror`, `bitfield-struct`, `num_enum` | **0** (`#![forbid]`) | 竞品有 `iec104`、`voltage_iec104`、`iec60870_5`（商业许可受限）；本库 Apache-2.0 纯 Sans-IO，覆盖 ASDU/命令/文件传输/安全/窗口 | **第一批（高 ROI）**：电力 SCADA 国际通用标准，Apache-2.0 极具社区吸引力 |
| **`ng-proto-iec61850`** | 37,359 | **0**（*注：dev-dep 含私有 `ng-gateway-xsd`*） | `bytes`, `thiserror`, `quick-xml` | **0** (`#![forbid]`) | 竞品仅有较新的 `iec61850-rust` 族；本库包含完整 BER/ASN.1/ACSE/Presentation/Session/MMS/GOOSE/SCL/NSD/Engineering 3.7 万行纯安全 Rust，堪称**行业级皇冠明珠**！ | **第二批（核弹级品牌影响力）**：体量大、API 仍在演进且 `lib.rs` 标注尚未宣称完整 8-1 合规，且需先剥离 `dev-dependencies` 的 `ng-gateway-xsd`；待 API 稳定或拆分 `wire` 与 `scl/nsd` 后以 `0.1` 发布！ |

**发布 6 个纯工业协议库对 `ng-gateway` 的战略红利**：
1. **极低耦合与极低维护税**：它们全员是 **Sans-IO 状态机/编解码器**（不绑 Tokio 版本、不绑异步运行时、不绑网关模型），协议标准本身（DL/T 645-2007、CJ/T 188-2018、IEC 60870-5-104、RFC 1006/S7、MC 3E/4E、IEC 61850）**几十年不变**！一旦公开 API 设计得当，几乎没有破坏性变更压力。
2. **顶级开源社区漏斗与外部 Bug 反哺**：工业协议最大的痛点是“各种厂商 PLC/电表的奇葩非标固件行为”。单靠 `ng-gateway` 自身用户发现边界用例成本极高；将纯协议栈发布到 `crates.io` 后，全球写工业 Rust 工具、采集器、测试仪的开发者都会直接引入这些 Crate，**帮你白嫖真实产线设备兼容性测试与 PR 修复**，直接反哺 `ng-gateway` 自身驱动稳定性！
3. **商业信任与招聘/品牌背书**：在工业 IoT 领域，“能写出零 `unsafe`、Apache-2.0、纯 Sans-IO 的 IEC 61850 / IEC 104 / S7 / MC / DLT645 / CJT188 全家桶的团队”本身就是最硬核的技术护城河与商业名片。

**第二梯队发布前必须完成的 4 项轻量打磨清单**：
1. **清理 `dev-dependencies` 私有引用**：[ng-gateway-protocols/iec61850/Cargo.toml](../../../ng-gateway-protocols/iec61850/Cargo.toml#L15-L16) 中的 `ng-gateway-xsd` 移至 `ng-iec61850-lint` 集成测试，确保 `cargo publish --dry-run` 100% 脱离私有包通过；
2. **独立 SemVer 版本号**：6 个协议库脱离 `[workspace.package].version`（`0.4.0-rc.1`），改为各自独立语义版本（如 `0.1.0`），避免主网关发一个 UI 修复版时连带空转协议库版本号；
3. **去网关化语义检查与文档补齐**：当前 6 个协议 Crate 均缺少 `README.md`（检测均为 `README=False`），发布前补齐每个协议的协议标准范围说明、Sans-IO 极简示例、`keywords`、`categories = ["network-programming", "parser-implementations"]`，并检查是否有残留的 `ng-gateway` 内部术语；
4. **轻量自动化发版**：采用社区成熟工具 **`release-plz`**（或 `cargo-workspaces`）+ **crates.io Trusted Publishing (GitHub OIDC)** 自动检测变更、发 PR 升版与发布，**零自研发布脚本**，彻底埋葬原 `ng-gateway-xtask/src/sdk/` 的 8,973 LOC！

---

#### 第三梯队（永久 `publish = false`，绝不发布）

包括但不限于：`ng-gateway-types`、`ng-gateway-spi`、`ng-gateway-common`、`ng-gateway-storage`、`ng-gateway-core`、`ng-gateway-web`、`ng-gateway-bin`、`ng-netd`、`ng-iec61850-lint`、`ng-gateway-xtask`、全部 **10 个内置南向驱动**（`ng-driver-*`）与 **4 个内置北向插件**（`ng-plugin-*`）。
- **核心收益**：内部架构从此彻底摆脱 SemVer 枷锁，任意重构内部类型、Trait、数据库结构与模块边界均只需在单仓内原子提交，无需维护任何废弃别名或迁移适配层。

---

### 4.4 三种 `crates.io` 发布战略 ROI 与维护税量化对比

| 维度 | **战略 1：全内部 `publish = false`**<br>（仅发 GitHub `.proto`，零 Rust 包上 crates.io） | **战略 2：极简 SDK 发布**<br>（仅发 `ng-gateway-plugin-sdk` + `.proto`） | **战略 3：SDK + 工业协议生态双轮驱动（强推荐）**<br>（发 `ng-gateway-plugin-sdk` + `.proto` + 分批发布 6 个 `ng-proto-*`） |
| --- | --- | --- | --- |
| **对外 `crates.io` 包数量** | 0 个 | **1 个**（对比旧版 4 个 **-75%**） | **1 + 5（首批）+ 1（二批）= 7 个**（各自完全独立，零相互依赖链！） |
| **内部核心重构自由度** | 100% | **100%**（SDK 零私有依赖） | **100%**（协议库与 SDK 均零私有依赖） |
| **Rust 外部插件开发者体验** | 差（需手动下载 `.proto`、手写 `tonic`+UDS+微批+心跳脚手架） | **极佳**（一行 `cargo add ng-gateway-plugin-sdk` 10 分钟跑通） | **极佳** |
| **非 Rust 外部插件（Go/Py/C++）** | 良好（靠 BSR / `.proto`） | **极佳**（BSR + 参考 Rust SDK 规范） | **极佳** |
| **工业 Rust 开源影响力与 PR 反哺** | 较低（仅靠主网关仓库传播） | 中（吸引已有网关用户的插件作者） | **极高**（占据 `dlt645`/`cjt188`/`mc`/`s7`/`iec104`/`iec61850` 全部工业搜索入口，全球开发者带来免费设备兼容测试与 PR） |
| **持续维护税（年度评估）** | 极低 | **极低**（Protobuf 协议天然向后兼容；`release-plz` 全自动发版） | **低**（纯 Sans-IO 工业标准几十年不变；前期仅需投入约 2–3 天补齐 README/示例/清 `dev-dep`；IEC 61850 可延后到 API 稳定后二批发布） |
| **核心风险与规避** | 外部插件上手门槛高，生态难起量 | 错失纯协议栈的蓝海生态红利 | 风险仅在于过早给 `ng-proto-iec61850` 承诺 `1.0`；通过先发 5 个轻量协议（`0.1.x`）+ `iec61850` 二批发布即可 100% 规避！ |

---

## 五、分阶段落地执行路线（与整体重构无缝协同）

1. **阶段 1（破除旧契约与清障）**：
   - 废止 `ByteBudget`、清空 `ng-gateway-plugin-runtime`、`ng-gateway-compression`、`ng-gateway-native`、`ng-gateway-sdk/src/ffi` 与 `third-party/` 冗余补丁；
   - 停用旧 `0.7.0` 四件套的 `publish = true` 标志与 `[patch.crates-io]` 劫持；裁撤 96% `xtask` 及 `ng-gateway-verification-peer`。
2. **阶段 2（核心 32 → 11 拓扑收敛与双独立进程拆分）**：
   - 升级 Rust 2024 + `resolver = "3"`，建立 `crates/`、`protocols/`、`drivers/`、`plugins/`、`proto/` 新目录；
   - 合并落地 `ng-gateway-types`、`ng-gateway-spi`、`ng-gateway-common`、`ng-gateway-storage`（SQLite WAL+FULL + `sea-orm-migration`）、`ng-gateway-web`（Axum 0.8 + Hyper 1.x + 内收 DTO + Excel）；
   - 拆出 `ng-netd` 与 `ng-iec61850-lint`，瘦身 `ng-gateway-core` 并合并 `app` + `bin` 为支持 Cargo Feature 裁剪矩阵的 `ng-gateway-bin`。
3. **阶段 3（内置 14 连接器纯 `rlib` 化 + 外部 UDS gRPC SDK 落地）**：
   - 将 10 南向驱动 + 4 北向插件切为纯 `rlib` 并接入 `ng-gateway-bin` 静态注册矩阵；
   - 落地 `proto/ng/gateway/plugin/v1/*.proto` 与极简 `crates/ng-gateway-plugin-sdk`（`publish = true`），在 `ng-gateway-core` 接入外部 UDS gRPC 进程宿主。
4. **阶段 4（`crates.io` 与 BSR 生态发布）**：
   - 通过 `release-plz` + crates.io Trusted Publishing 首发 `ng-gateway-plugin-sdk 0.1.0` 与 Buf Schema Registry `.proto`；
   - 补齐 5 个轻量纯协议库（`dlt645`、`cjt188`、`mc`、`s7`、`iec104`）文档与示例并发布 `0.1.0`；待 `ng-proto-iec61850` 剥离 XSD 测试依赖并稳定公开接口后二批发布。

---

## 六、待用户拍板的关键决策清单

请就以下 **5 项架构拍板点** 给出明确指示，后续专项设计与实施将严格按拍板结果执行：

| 决策项 | 推荐选项 | 备选选项 | 决策影响说明 |
| --- | --- | --- | --- |
| **D1. Workspace 拓扑收敛粒度** | **方案 A（推荐）：11 核心 + 6 纯协议 + 10 驱动 + 4 插件 = 31 首方 Crate**（总 Workspace Members 62 → 31） | 方案 B（轻驱动分桶 → 27 Crate） / 方案 C（强合并驱动/插件桶 → 18 Crate） | 决定增量编译速度、Feature 裁剪纯净度与 `dev-dependencies` 隔离；方案 A 避免 72k 巨石单测灾难 |
| **D2. `ng-gateway-northward-codec` 归属** | **选项 2A（推荐）：作为 `ng-gateway-spi` 的可选特性 `northward-codec`**（核心稳守 11 个） | 选项 2B：保留为第 12 个独立小 Crate `crates/ng-northward-codec`（仅 Kafka/Pulsar 依赖） | 2A 少 1 个 Crate；2B 在 `--all-features` 全量构建时可让 10 个南向驱动完全不等待 `jmespath`（约节省 ~1.5s） |
| **D3. `crates.io` 独立发布战略** | **战略 3（推荐）：首发 `ng-gateway-plugin-sdk` + BSR `.proto` + 首批 5 个轻协议栈（`dlt645`/`cjt188`/`mc`/`s7`/`iec104`），二批评估发 `iec61850`** | 战略 2（仅发 `ng-gateway-plugin-sdk` + `.proto`，协议库全私有） / 战略 1（全私有，零包上 crates.io） | 决定开源社区影响力、外部 PR 反哺与前期约 2–3 天协议文档打磨投入 |
| **D4. 旧 `0.7.0` 公开四件套在 `crates.io` 的退役方式** | **选项 4A（推荐）：保留 `0.7.0` 不 yank，仅冻结不再发版**，在 GitHub README 与新 SDK 文档清晰标注废弃迁移路径 | 选项 4B：为旧四件套各发最后一个 `0.7.1`（仅更新 README 弃用公告与 `Cargo.toml` 废弃提示） | 4A 零操作成本；4B 可让访问 `crates.io/crates/ng-gateway-sdk` 的外部访客第一时间看到醒目的迁移公告 |
| **D5. `ng-gateway-device-label` 与 `ng-gateway-bench` 的工作区位置** | **选项 5A（推荐）：移出主 `[workspace].members`（移入 `exclude` 独立构建）** | 选项 5B：保留在主 `members` 中但排除在 `default-members` 之外 | 5A 让主工作区 100% 纯净聚焦核心网关产品，`cargo test --workspace` 不再拖入产线工具与压测依赖 |
