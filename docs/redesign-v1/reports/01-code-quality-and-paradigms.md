# ng-gateway 深度架构审计报告 — 维度 1：代码质量与工程范式

> **审计范围**：全仓 52 个首方 Cargo Workspace Crate（排除 `third-party/` 与 `target/`）、`docs/architecture/engineering.md` 及 `ng-gateway-xtask` 全部 31 条工程治理规则
> **基线环境**：`rustc 1.99.1`（`rust-toolchain.toml` 锁定）、`edition = "2021"`、`resolver = "2"`、总首方源码 **1,811 文件 / 668,226 行**（外加独立测试/基准 **247,867 行**）
> **设计原则**：只读审计、零妥协架构观（零向前兼容、零 re-export 壳）、全量证据溯源、实事求是

---

## 1. 执行摘要

`ng-gateway` 是一座工程纪律罕见严苛的大型 Rust 物联网网关代码库，在**分层依赖隔离、零 `unwrap` 生产纪律（50 万行代码仅 1 处真实漏洞）、90.3% Rustdoc 覆盖率、Cargo 构建 Profile 调优、无 `pub use` 转发污染**方面已达到极高水准。

但与此同时，项目在长期演进中形成了**七大结构性范式病灶**，其根源高度一致：**用重型自建流程和过度细碎的抽象边界去弥补规范/类型设计的内在失衡，导致“治理基础设施膨胀超过主产品、抽象层数与并发原语泛滥、现代 Rust 语言能力（2024 Edition / 原生 AFIT / Workspace Lints）严重滞后”**：

| 审计子维 | 当前评级 | 核心量化指标 | 核心结论 |
| :--- | :---: | :--- | :--- |
| **1. Workspace 拓扑与分层** | **C+** | 52 首方 crate：最小 57 行，最大 149k 行；10 个 crate < 1k 行；`xtask` 占全仓源码 **22.3%** | “微碎片 crate + 杂物间 + 92k 巨石 `core` + 149k 膨胀 `xtask`”四重失衡 |
| **2. 工程规范与静态治理** | **C** | 自建 31 条规则（~2.2 万行 HIR/AST 审查器）vs `[workspace.lints]` 仅 **2 条** lint | RS001/RS004/RS006/RS008 教条化，催生 218 行导入墙、5,742 次自创方言与 `SyncMutex` 语义反转 |
| **3. `async_trait` 与抽象密度** | **C-** | 88 个生产 `#[async_trait]`：**66 个（75%）仅 1 个实现**；`ports/` 86 个 trait；热路径 3 个 trait 0 处 `dyn` | 数据面热路径白交 `Box::pin` 堆分配税；管理面陷入 Java/Spring 式单实现接口爆炸 |
| **4. 并发原语一致性** | **C-** | **7 套并发/同步机制并存**；17 处用户态 `maitake_sync::Spinlock`；1 处 `futures-intrusive` 养 1 个 vendor fork | 同步/异步锁无统一选型规范，同一仓库 `SyncMutex` 别名出现完全相反的语义 |
| **5. 错误处理与安全性** | **B-** | `ng-gateway-error` 仅 **75 行**；全仓 137 个 `#[derive(Error)]`；`NGError` 46 变体垃圾桶；CORS 1 处真 `unwrap()` | 整体无 panic 纪律极强，但 CORS 存在远程可触发 `abort` DoS；错误体系名实分裂 |
| **6. 现代 Rust 范式演进** | **C+** | `rustc 1.99.1` 停留在 `edition = "2021"` / `resolver = "2"`；16 个 crate 硬编码 edition；`once_cell` 1 文件残留 | 错过 Rust 2024 的 `resolver = "3"`、`unsafe_op_in_unsafe_fn`、let-chains 与 RPITIT 红利 |
| **7. 代码体量与复杂度** | **C** | 125 个生产文件 > 800 行（10 个 > 2,000 行）；173 个函数 ≥ 150 行；最高单函数 **844 行 / 圈复杂度 ~263** | `core/network/linux`、`domain/settings`、`core/gateway`、`iec61850/session` 等超级热点亟待解体 |

---

## 2. 全仓量化盘点表

### 2.1 首方 Workspace 52 Crates 全景分层盘点

> 统计口径：仅含首方 `workspace.members`（不含 `third-party/async-opcua-*` 10 个成员与 19 个 `exclude` vendor patch）。`FP 入度` 指直接依赖该 crate 的首方 crate 数量。

| 架构层次 | Crate 名 | 源码文件 | 源码行数 | 独立测试行数 | FP 入度 | Edition 写法 | 诊断标签 |
| :--- | :--- | ---: | ---: | ---: | ---: | :--- | :--- |
| **微碎片/胶水** | `ng-gateway-plugin-runtime` | 2 | **57** | 49 | 6 | `ws` | **极度碎片**：仅 1 个 53 行文件桥接两套 `ByteBudget` |
| **微碎片/空壳** | `ng-gateway-error` | 4 | **75** | 0 | 5 | `ws` | **名实分裂**：仅 3 个小枚举，其余 135 个错误散落他处 |
| **微碎片/单用** | `ng-gateway-macros` | 3 | **275** | 0 | **1** | `ws` | 仅 `ng-gateway-repository` 1 个消费者（SeaORM 宏） |
| **微碎片/线协议** | `ng-gateway-plugin-wire` | 3 | **283** | 44 | 4 | `ws` | 公共线格式，与 `ng-gateway-models` 高度同层 |
| **微碎片/单用** | `ng-gateway-ui-manifest` | 1 | **469** | 343 | 4 | `ws` | 仅 1 文件，可与 `ui-artifact` 合并为统一 UI 清单层 |
| **微碎片/单用** | `ng-gateway-ui-artifact` | 1 | **934** | 565 | **1** | `ws` | 仅 `ng-gateway-xtask` 1 个消费者 |
| **微碎片/单用** | `ng-gateway-storage` | 5 | **989** | 680 | 2 | `ws` | 生产仅 `ng-gateway-repository` 1 个消费者（另加 `test-support`） |
| **杂物间** | `ng-gateway-utils` | 6 | **1,100** | 0 | 4 | `ws` | **反模式杂物间**：含死代码 `url_encoder` + 单用 `zip_stream`/`log_files` |
| **杂物间** | `ng-gateway-common` | 28 | **12,734** | 1,374 | 3 | `ws` | 含 **4 个 0 行空残留目录**，混装 log/metrics/permission/settings |
| **专用基础库** | `ng-gateway-xsd` | 5 | 569 | 329 | 4 | `ws` | 边界清晰（IEC 61850 SCL/XSD 校验） |
| **专用基础库** | `ng-gateway-southward-transport` | 3 | 657 | 449 | 4 | `ws` | 边界清晰（隔离 TCP 传输） |
| **专用基础库** | `ng-gateway-pki` | 3 | 991 | 341 | 4 | `ws` | 边界清晰（零内部依赖叶子 crate） |
| **专用基础库** | `ng-gateway-compression` | 7 | 1,165 | 1,308 | 2 | `ws` | 边界清晰（Brotli/Deflate/Zstd 受控流式压缩） |
| **运行时底座** | `ng-gateway-runtime` | 16 | 5,197 | 2,308 | 19 | `ws` | 与 `ng-gateway-sdk` 存在**双份 `admission`/`allocation`/`cancellation` 重复** |
| **公开模型/SDK** | `ng-gateway-models` | 29 | 8,050 | 0 | **29** | `ws` | 扇入最高，纯模型层边界优良 |
| **公开模型/SDK** | `ng-gateway-sdk` | 133 | 47,196 | 8,948 | **27** | **硬编码 `2021`** | 含 FFI ABI + 监督循环 + UI Schema + 双份 admission |
| **编解码/原生** | `ng-gateway-northward-codec` | 15 | 5,902 | 1,090 | 3 | `ws` | 仅 Kafka/Pulsar/Bench 共用，职责较清晰 |
| **编解码/原生** | `ng-gateway-native` | 40 | 10,740 | 2,896 | 2 | `ws` | 宿主机动态库治理，残留全仓唯一 `once_cell` |
| **领域与契约** | `ng-gateway-contracts` | 56 | 13,399 | 129 | **1** | `ws` | **仅 `ng-gateway-web` 1 个消费者**，与 `domain` 存在 58 个同名结构 |
| **领域与契约** | `ng-gateway-domain` | 151 | 35,261 | 1,378 | 9 | `ws` | 86 个 `ports/` trait 爆炸 + 595 个 serde derive 破坏纯净假设 |
| **存储与 Web** | `ng-gateway-repository` | 182 | 53,621 | 23,386 | 3 | `ws` | 仓储实现体量庞大，但 SeaORM/SQL 隔离严密 |
| **存储与 Web** | `ng-gateway-web` | 127 | 48,889 | 26,940 | **1** | `ws` | 仅 `ng-gateway-app` 消费；CORS 含全仓唯一真 `unwrap()` |
| **超级巨石** | `ng-gateway-core` | 169 | **92,224** | 58,298 | 2 | `ws` | **单 crate 塞入 10+ 独立业务域**（含 19k 行 OS 网络管理） |
| **启动壳层** | `ng-gateway-app` | 13 | 2,399 | 1,507 | **1** | `ws` | 仅 `ng-gateway-bin` 1 个消费者（组合根） |
| **启动壳层** | `ng-gateway-bin` | 1 | 302 | 5,328 | 0 | `ws` | 极薄可执行入口 |
| **协议库 (6)** | `ng-proto-{dlt645,cjt188,mc,s7,iec104,iec61850}` | 128 | 50,416 | 34,069 | 1~4 | `ws` | 纯协议实现（均为叶子 crate，分层优良） |
| **工程库 (2)** | `ng-engineering-iec61850`, `ng-gateway-opcua-codegen` | 11 | 3,788 | 1,397 | 0~2 | `ws` | 领域工程工具，职责清晰 |
| **南向驱动 (10)** | `ng-driver-*` (10 crates) | 180 | 71,945 | 44,548 | 0~1 | **9/10 硬编码 `2021`** | 仅 `iec61850` 继承 `ws`，其余 9 个硬编码 `edition = "2021"` |
| **北向插件 (4)** | `ng-plugin-{kafka,pulsar,opcua-server,thingsboard}` | 75 | 32,092 | 11,286 | 0 | **4/4 硬编码 `2021`** | 全部硬编码 `edition = "2021"` |
| **治理/压测/验证** | `ng-gateway-xtask` + `peers` + `bench` + `test-support` + `device-label` | 409 | **166,907** | 22,469 | 0 | `xtask`/`bench` 硬编码 | **`xtask` 148,995 行占全仓源码 22.3%**，远超 `core` |

### 2.2 代码健康度与现代范式核心度量总表

| 度量维度 | 实测数据 | 关键定位 |
| :--- | :--- | :--- |
| 生产源文件 > 800 行（扣除内联测试） | **125 个**（>1500 行 **21 个**，>2000 行 **10 个**） | 最大：[linux.rs](../../../ng-gateway-core/src/network/platform/linux.rs#L1-L4561)（4,466 prod 行） |
| 生产函数 ≥ 150 行 | **173 个**（≥300 行 **36 个**，≥500 行 **9 个**） | 最大：[session/mod.rs](../../../ng-gateway-southward/iec61850/src/session/mod.rs#L2090-L2933) `run_owner`（844 行 / 估算分支 ~263） |
| 导入头 ≥ 100 行的生产文件 | **7 个**（最高 **218 行**纯 `use` 导入！） | [gateway/mod.rs](../../../ng-gateway-core/src/gateway/mod.rs#L1-L230)（218 行 `use`） |
| `#[async_trait]` 生产定义 / 实现 | **88 个 trait** / **218 个 impl** | **66 个（75%）仅 1 个实现**；**2 个 trait 0 个 `async fn`**；3 个热路径 trait 0 处 `dyn` |
| 自创标准别名使用次数（RS004） | **5,742 次** | `AnyhowResult` 3,266 + `StdErrorKind` 1,370 + `StdResult` 1,106 |
| `pub use` 重新导出总数（全仓 `src/`） | **0 次**（生产）/ 1 次（xtask） | 被 AR005 铁腕清零 |
| 生产 `unwrap()` / `expect()` / `panic!()` | **1 / 0 / 0**（另 1 处为 `const` 编译期断言） | 唯一真运行时 `unwrap()`：[cors.rs](../../../ng-gateway-web/src/middleware/cors.rs#L21) |
| 并发原语并存套数 | **7 套**（4 种互斥锁 + 2 种无锁/分片结构 + 1 种侵入式通道） | `std::sync` 68 文件、`tokio::sync` 67、`parking_lot` 34、`maitake_sync` 17、`arc_swap` 30、`dashmap` 19、`futures_intrusive` 1 |
| `once_cell` / `lazy_static` 残留 | **1 文件 / 0 文件** | 唯一残留：[resident.rs](../../../ng-gateway-native/src/plugin_identity/resident.rs#L34) |
| 公开项 Rustdoc 覆盖率（非工具 crate） | **90.3%**（6,011 / 6,655） | 业内顶级水平 |
| Workspace Lints 配置项数 | **2 条** | `unexpected_cfgs` + `undocumented_unsafe_blocks` |

---

## 3. 逐项深度问题剖析与破坏式重构方案

---

### 问题 1：Workspace 拓扑四重失衡——微碎片 Crate、双份重复实现、杂物间与巨石 Core

#### 1.1 现象与精确证据

1. **双份重复实现 + 57 行翻译胶水 crate（典型过度切割）**：
   - `ng-gateway-runtime`（5,197 行）与 `ng-gateway-sdk`（47,196 行）各自独立实现了一套高度镜像的 `admission`（`ByteBudget` / `ByteLease` / `future` / `task`）、`allocation`（`Shared`）与 `cancellation`（[ng-gateway-runtime/src/admission/mod.rs](../../../ng-gateway-runtime/src/admission/mod.rs#L1-L160) vs [ng-gateway-sdk/src/admission/mod.rs](../../../ng-gateway-sdk/src/admission/mod.rs#L1-L160)）。
   - 为粘合这两套 `ByteBudget`，专门新建了全仓最小的 crate [ng-gateway-plugin-runtime](../../../ng-gateway-plugin-runtime/src/budget.rs#L1-L53)（**仅 2 文件 57 行**），其唯一逻辑是将 `SdkBudget` 用 `Spinlock` 包进 `ByteBudgetDelegate` 翻译为宿主 `ByteBudget`。
   - 讽刺的是，依赖 `ng-gateway-plugin-runtime` 的 6 个 crate（`ng-driver-opcua`、`ng-plugin-{kafka,pulsar,thingsboard,opcua-server}`、`ng-gateway-native`）**全部同时直接依赖了私有的 `ng-gateway-runtime`**，说明以“隔离私有 `ng-gateway-runtime`”为由拆出双份实现的边界在所有一等插件里早已形同虚设。

2. **空壳化的 75 行 `ng-gateway-error` 与散落的 135 个错误定义**：
   - [ng-gateway-error](../../../ng-gateway-error/src/lib.rs#L1-L9) 全包仅 4 文件 **75 行**，只包含 3 个毫无聚合内聚性的小类型：`CapabilityError`（[capability.rs](../../../ng-gateway-error/src/capability.rs#L1-L25)）、`WritePointErrorKind`（[control.rs](../../../ng-gateway-error/src/control.rs#L1-L28)）、`DeclarationError`（[engineering.rs](../../../ng-gateway-error/src/engineering.rs#L1-L13)）。
   - 与此同时，与它们语义完全平级的 `WriteValueError`、`ControlBindingError`、`RangeError`、`PageWindowError`、`NGValueCastError` 等 12 个错误类型全部直接定义在 [ng-gateway-models](../../../ng-gateway-models/src/lib.rs#L1-L42) 内。

3. **经典的“杂物间 Crate”反模式与死代码/空目录残留**：
   - [ng-gateway-utils](../../../ng-gateway-utils/src/lib.rs#L1-L5)（1,100 行）聚合了 4 个毫无业务关联的碎片：
     - [url_encoder.rs](../../../ng-gateway-utils/src/url_encoder.rs#L1-L5)（5 行）：全仓 **0 调用方**，纯死代码。
     - [hash.rs](../../../ng-gateway-utils/src/hash.rs#L1-L28)（28 行）：一行 `Sha256::digest` + `hex::encode` 包装。
     - [log_files.rs](../../../ng-gateway-utils/src/log_files.rs)（303 行）：**仅 `ng-gateway-common` 1 个消费者**。
     - [zip_stream/mod.rs](../../../ng-gateway-utils/src/zip_stream/mod.rs#L1-L287)（759 行）：**仅 `ng-gateway-web` 1 个消费者**，却迫使整个 `ng-gateway-utils` 引入 `ng-gateway-runtime`、`tokio`、`parking_lot`、`zip` 及全仓唯一一处 `futures-intrusive`（以及一个独立维护的 `third-party/futures-intrusive` patch！）。
   - [ng-gateway-common](../../../ng-gateway-common/src/lib.rs#L1-L6)（12,734 行）内部残留 **4 个完全为空的历史目录**（`src/casbin`、`src/event`、`src/process`、`src/shutdown`），现存模块中 `log`（4,417 行）与 `metrics`（6,218 行）都是强耦合运行时观测基础设施，与 `permission.rs`（115 行，仅被 `ng-gateway-app` 组装）强行拼盘。

4. **大量“单消费者伪分层 Crate”**：
   - `ng-gateway-macros`（275 行，仅 `ng-gateway-repository` 消费，且 `AutoUuid`/`SeedableInitializer` 纯属 SeaORM 持久化宏）。
   - `ng-gateway-storage`（989 行，生产仅 `ng-gateway-repository` 消费）。
   - `ng-gateway-ui-artifact`（934 行，仅 `ng-gateway-xtask` 消费）与 `ng-gateway-ui-manifest`（469 行）人为劈开。
   - `ng-gateway-contracts`（13,399 行，仅 `ng-gateway-web` 消费），与 `ng-gateway-domain` 存在 **58 个同名结构体/枚举**（如 `ConfigureInterfaceRequest`、`WifiConnectRequest`、`BrowseRequest`、`Ipv4Config`），同时 `ng-gateway-domain` 自身仍携带 **595 个 `Serialize`/`Deserialize` derive 和 308 个 `#[serde(rename_all = "camelCase")]`**——导致“domain 干净无 wire 细节、contracts 独占 wire 契约”的理想并未成立，反而付出了两头维护 serde + 中间维护大量翻译代码的双重代价。
   - `ng-gateway-app`（2,399 行，仅 `ng-gateway-bin` 消费，只是为了把 `main.rs` 以外的启动编排拆成 lib 供集成测试调用，其实直接在 `ng-gateway-bin` 内同时提供 `lib.rs` + `main.rs` 是标准 Rust 惯用法）。

5. **超级巨石 `ng-gateway-core`（92,224 生产行）与膨胀失控的 `ng-gateway-xtask`（148,995 源码行）**：
   - `ng-gateway-core` 单 crate 吞并了 10+ 独立业务子域：`network`（19,164 行，完整 Linux/macOS 系统网络与 AP 管理，与工业采集完全正交！）、`southward`（18,361 行）、`northward`（16,286 行）、`engineering`（13,424 行）、`commissioning`（5,605 行）、`control` + `control_runtime`（5,676 行）、`gateway`（3,608 行）、`configuration`（2,567 行）、`auth`（2,423 行）、`capability`（1,510 行）。任何改动哪怕只动了一行 macOS Wi-Fi 探测代码，都会触发 9.2 万行 `core` 的重编。
   - `ng-gateway-xtask`（148,995 行 + 20,411 测试 + `peers` 11,869 行 = **181,275 行**）体量超过整个主核心引擎 96%，已成为比业务本身更重的“第二产品”。

#### 1.2 根因分析

- **历史演进遗留 + 静态依赖策略僵化**：`ng-gateway-xtask/src/architecture/dependency_graph.rs` 中将 `PUBLIC_LAYERS` 硬编码为 `[ng-gateway-error, ng-gateway-models, ng-gateway-plugin-wire, ng-gateway-sdk]`，为满足“公开发布层不得依赖私有 `ng-gateway-runtime`”的静态规则，工程上选择了复制一整套 `admission/cancellation` 并再加一个 57 行桥接 crate，而非把稳定的最小内存/取消底座下沉到公共层。
- **按“技术名词”而非“内聚业务边界 + 编译单元粒度”建 Crate**：建了 `utils`、`common`、`error`、`storage`、`contracts`、`app` 等水平切分包，却把真正需要水平解耦的 `network`、`engineering`、`commissioning` 全塞进巨型 `core`。

#### 1.3 业界标杆调研

- **Alexey Kladov (`matklad`, `rust-analyzer` 联合创始人)** 在大型 Rust Workspace 组织规范中明确指出（[Large Rust Workspaces](https://matklad.github.io/2021/08/22/large-rust-workspaces.html)）：
  1. **扁平优于深层嵌套**（`crates/*` 扁平管理，减少目录树腐化），按**清晰的底层基础能力 / 独立基础设施 / 可并行编译边界**拆 crate。
  2. **警惕过度碎片化与 `utils`/`common` 杂物间**：拆出几十行的微 crate 会凭空增加 `Cargo.toml` 维护、跨 crate 可见性泄露（被迫 `pub`）与版本追踪摩擦；`utils` 目录最终必然演变为无归属代码的垃圾场。
  3. **独立子域应按编译 DAG 水平拆出**：与核心数据面无编译耦合的平台运维能力（如 OS 网络管理）与离线工程编译能力，是拆分巨石 crate 提升增量编译速度的头号候选。

#### 1.4 破坏式重构方案与目标 Crate 拓扑

彻底废弃碎片壳、杂物间与双份重复实现，重塑为**高内聚、低耦合、编译并行度最大化**的 Workspace 拓扑：

```mermaid
flowchart TD
    subgraph PublicSDK["对外发布稳定层 (crates.io)"]
        budget["ng-gateway-admission<br/>(统一唯一的 ByteBudget/Shared/Cancellation)"]
        models["ng-gateway-models<br/>(合并原 error 75行 + plugin-wire 283行)"]
        sdk["ng-gateway-sdk<br/>(零重复实现, 原生 AFIT 热路径)"]
        budget --> sdk
        models --> sdk
    end

    subgraph SharedInfra["共享基础设施层"]
        pki["ng-gateway-pki"]
        comp["ng-gateway-compression"]
        xsd["ng-gateway-xsd"]
        st["ng-gateway-southward-transport"]
        nc["ng-gateway-northward-codec"]
        obs["ng-gateway-observability<br/>(仅含 log + metrics + log_files)"]
    end

    subgraph BoundedCores["拆解后的核心业务域 (原 92k core 拆为 5 个并行编译单元)"]
        domain["ng-gateway-domain<br/>(精简 ports, 去除重复 wire DTO)"]
        repo["ng-gateway-repository<br/>(内聚吸收 storage + seaorm-macros)"]
        native["ng-gateway-native"]
        net["ng-gateway-network<br/>(独立拆出 19k Linux/macOS 网络域)"]
        eng["ng-gateway-engineering<br/>(合并 core/engineering + commissioning + iec61850 eng)"]
        dataplane["ng-gateway-engine<br/>(专注 southward + northward + control + gateway 编排)"]
        web["ng-gateway-web<br/>(内聚吸收 contracts + zip_stream + permission)"]
        bin["ng-gateway-bin<br/>(吸收 app 作为 lib.rs + main.rs)"]
    end

    sdk --> domain
    budget --> obs
    budget --> repo
    domain --> repo
    domain --> net
    domain --> eng
    domain --> dataplane
    domain --> web
    native --> dataplane
    repo --> dataplane
    obs --> dataplane
    net --> bin
    eng --> bin
    dataplane --> bin
    web --> bin
```

**具体删除 / 合并 / 拆分清单（零兼容壳、一步到位）**：
1. **消灭双份 `admission/cancellation` 与 `ng-gateway-plugin-runtime`（-1 crate，预计净减 ~2,500 行重复代码）**：抽出最小、零私有依赖、公开可发布的 `ng-gateway-admission`（承载唯一的 `ByteBudget`/`ByteLease`/`Shared`/`Cancellation`），`ng-gateway-sdk` 与宿主 `ng-gateway-runtime` 共同复用同一套类型，直接删除 `ng-gateway-plugin-runtime`（57 行）及宿主侧重复模块。
2. **解散 `ng-gateway-error`（75 行）与 `ng-gateway-plugin-wire`（283 行）**：将 3 个枚举直接并入 `ng-gateway-models` 对应领域子模块（`models::capability`、`models::control`、`models::engineering`）；`plugin-wire` 合并入 `ng-gateway-models::wire`（或保留于 `ng-gateway-sdk::wire`，取消独立 crate）。
3. **彻底解散 `ng-gateway-utils`（1,100 行）**：
   - 删除死代码 `url_encoder.rs`；
   - `log_files.rs` 迁回唯一消费者 `ng-gateway-observability`（原 `common/log`）；
   - `zip_stream/` 迁回唯一消费者 `ng-gateway-web`（并用 `tokio::sync::mpsc` 替换 `futures_intrusive`）；
   - 28 行 `hash.rs` 改为 3 处调用方直接使用 `sha2`/`hex` 或放进 `ng-gateway-models::digest`。
4. **解散 `ng-gateway-common`（12,734 行）**：删除 4 个空目录（`casbin`/`event`/`process`/`shutdown`）；将其重命名为语义精准的 `ng-gateway-observability`（只保留 `log` + `metrics`）；115 行 `permission.rs` 迁入 `ng-gateway-web::auth`；`settings` 适配器并入 `ng-gateway-domain::settings` 或 `ng-gateway-bin` 启动层。
5. **内聚单消费者伪分层 Crate**：
   - `ng-gateway-storage`（989 行）直接作为私有模块 `persistence::storage` 并入 `ng-gateway-repository`；
   - `ng-gateway-macros`（275 行）移至 `ng-gateway-repository/macros`（明确其为仓储私有 proc-macro）；
   - `ng-gateway-app`（2,399 行）直接合并进 `ng-gateway-bin`（`lib.rs` 暴露组合根供集成测试，`main.rs` 仅调用 `ng_gateway_bin::run()`）；
   - `ng-gateway-ui-artifact` 与 `ng-gateway-ui-manifest` 合并为单个 `ng-gateway-ui-bundle`（仅工具与 Web 共享清单，通过 Cargo feature `artifact-builder` 隔离构建期代码）；
   - `ng-gateway-contracts` 并入 `ng-gateway-web::contracts`（或明确只做“前端 OpenAPI/TS Schema 契约模块”，消除与 `domain` 的 58 个重复 struct 翻译，见问题 6）。
6. **拆解 92k 行巨石 `ng-gateway-core`**：独立拆出 `ng-gateway-network`（19k 行 OS 网络/AP 管理，与工业数采完全解耦）和 `ng-gateway-engineering`（合并 `core/engineering` 13.4k + `core/commissioning` 5.6k + `ng-engineering-iec61850` 3.1k），使核心数据面 `ng-gateway-engine` 瘦身至 ~48k 行，聚焦采集、转发、控制与配置协调。

---

### 问题 2：自创 31 条规则的“教条化与工具链错位”——2.2 万行 HIR 审查器 vs 2 条 Workspace Lints

#### 2.1 现象与精确证据

项目在 [docs/architecture/engineering.md](../../../docs/architecture/engineering.md#L1-L32) 与 [ng-gateway-xtask/src/architecture/](../../../ng-gateway-xtask/src/architecture/mod.rs#L1-L90) 中自建了一套由 **31 条规则**（`AR001–AR009`、`CT001–CT008`、`FD002–FD007`、`RS001–RS008`）驱动的静态与语义审计体系，包含内嵌 `ra_ap_hir` 的独立语义分析器 [ng-gateway-xtask/semantic/](../../../ng-gateway-xtask/semantic/src/rust_use_sites.rs#L1-L831)（仅 `architecture/` + `semantic/` 代码即超 **22,000 行**）。

但对比根 [Cargo.toml](../../../Cargo.toml#L96-L100)：

```toml
[workspace.lints.rust]
unexpected_cfgs = { level = "deny", check-cfg = ["cfg(ng_measurement)"] }

[workspace.lints.clippy]
undocumented_unsafe_blocks = "deny"
```

**全仓标准 rustc/clippy workspace lints 竟然只有区区 2 条！** 连最基础的 `unsafe_op_in_unsafe_fn`、`clippy::unwrap_used`、`clippy::expect_used`、`clippy::panic`、`clippy::await_holding_lock`、`clippy::large_futures`、`clippy::dbg_macro`、`clippy::todo` 都未配置——这直接导致 [ng-gateway-web/src/middleware/cors.rs](../../../ng-gateway-web/src/middleware/cors.rs#L21) 的生产 `unwrap()` 顺利逃过了 31 条规则和 15 万行 xtask 的重重关卡！

逐类审查 31 条自创规则，可以清晰划分为**“高价值真护栏”**与**“反惯用 Rust 形式主义教条”**：

| 规则组 | 规则清单 | 实证定性 | 具体副作用与证据 |
| :--- | :--- | :--- | :--- |
| **高价值架构护栏（保留/精简）** | `AR001`~`AR004`、`AR009`、`CT004`、`CT005`、`FD007`、`body_test_cfg` | **极有价值** | 严格隔离纯模型/Web/存储依赖边界，防止 `From` 吞掉原始错误 cause（[error_policy.rs](../../../ng-gateway-xtask/src/architecture/error_policy.rs#L1-L175)）、防止函数体 `#[cfg(test)]` 污染生产逻辑（[body_test_cfg.rs](../../../ng-gateway-xtask/src/architecture/authored/body_test_cfg.rs#L1-L211)） |
| **反惯用教条 1：`RS001` + `RS004`** | 强制模块头树形展开所有类型，**禁止使用点写 `io::Error` / `tokio::sync::Mutex`**（[rust_use_sites.rs](../../../ng-gateway-xtask/semantic/src/rust_use_sites.rs#L280-L310)）；强迫 `io::Result`/`io::ErrorKind`/`anyhow::Result` 必须命名为 `StdResult`/`StdErrorKind`/`AnyhowResult`（[rust_use_sites.rs](../../../ng-gateway-xtask/semantic/src/rust_use_sites.rs#L469-L485)） | **形式主义教条，产生严重负收益** | 1. **218 行导入墙**：[gateway/mod.rs](../../../ng-gateway-core/src/gateway/mod.rs#L1-L230) 开头 218 行纯 `use`；7 个文件 `use` 超 100 行。<br>2. **5,742 次自创方言**：`StdResult`（1,106）、`StdErrorKind`（1,370）、`AnyhowResult`（3,266），与 Rust 官方惯用法 `io::Result` / `fmt::Result` / `anyhow::Result` 完全背道而驰。<br>3. **制造危险语义混淆**：因为禁止写 `tokio::sync::Mutex` 和 `std::sync::Mutex`，开发者被迫发明了 **27 处锁别名**，最终导致同一个 `SyncMutex` 在 [files.rs](../../../ng-gateway-common/src/log/files.rs#L24-L25)、[linux.rs](../../../ng-gateway-core/src/network/platform/linux.rs#L75)、[resident.rs](../../../ng-gateway-native/src/plugin_identity/resident.rs#L57-L59) 指代**异步锁 `tokio::sync::Mutex`**，而在 [gateway/mod.rs](../../../ng-gateway-core/src/gateway/mod.rs#L213-L220) 和 [modbus/connection.rs](../../../ng-gateway-southward/modbus/src/connection.rs#L474) 却指代**同步锁 `std::sync::Mutex`**！<br>4. **畸形二级导入**：被迫写出 `use tokio::sync::oneshot; use oneshot::{Receiver, Sender};`（[files.rs](../../../ng-gateway-common/src/log/files.rs#L8-L25)）。 |
| **反惯用教条 2：`RS006`** | 一刀切禁止所有 `#[allow(clippy::...)]` 与 **`#[expect(...)]`**（[authored/mod.rs](../../../ng-gateway-xtask/src/architecture/authored/mod.rs#L430-L448)） | **与现代 Rust 最佳实践冲突** | Rust 1.81（RFC 2383）稳定的 `#[expect(lint, reason = "...")]` 正是用于“带原因的局部豁免 + 编译器强制防过期”。一刀切封杀 `#[expect]` 导致项目**不敢在 `[workspace.lints]` 中开启高价值严格 Clippy 规则**（否则一处合理例外就会卡死全仓编译），形成了“越禁止豁免 → 越不敢开严格 lint → 真 bug 反而漏网”的逆向激励！ |
| **反惯用教条 3：`RS008`** | 任何 `#[inline]` 直接判 **`Hard` 违规**，要求提交可复现 benchmark；`#[inline(always)]` 绝对禁止（[authored/mod.rs](../../../ng-gateway-xtask/src/architecture/authored/mod.rs#L401-L408)、[L450-L469](../../../ng-gateway-xtask/src/architecture/authored/mod.rs#L450-L469)） | **误解 Rust 编译模型** | Rust 的 `#[inline]` 并非 C 语言的强制内联指令，而是**使非泛型函数能够跨 Crate 边界进入 MIR 内联候选集**的唯一合法声明（在无 Full LTO 的 dev/测试/cdylib 驱动边界尤为关键）。将普通 `#[inline]` 视为 `Hard` 错误会阻碍 `ng-gateway-models`、`ng-proto-*` 等基础库对热路径 getter/编解码原语提供跨 crate 内联提示。 |
| **重型低 ROI 规则：`FD002`~`FD006`** | 用 HIR 分析每个自由函数是不是工厂/单参读字段/多参变更/尾调用转发（[function_policy.rs](../../../ng-gateway-xtask/src/architecture/function_policy.rs#L1-L520)） | **过度工程化** | 仅此一项消耗数千行 `semantic` + `xtask` 代码和独立 fixture 套件；其中大量规则只能标 `Review`（仍需人工签收），对真实系统稳定性贡献远不如打开标准 `clippy::pedant` 精选 lints 与降低单函数 844 行复杂度。 |
| **辩证评估：`AR005`** | 绝对禁止任何 `pub use`（含 crate 根门面）（[authored/mod.rs](../../../ng-gateway-xtask/src/architecture/authored/mod.rs#L533-L545)） | **内部合理、公开 SDK 需辩证** | 在内部工作区消除历史兼容壳和重导出链条**完全符合零容忍原则**；但结合 `RS001` 叠加后，造成诸如 `ng-gateway-core/src/gateway/mod.rs` 顶部 218 行深层路径墙。在**保持零兼容 re-export** 的前提下，配合允许模块限定名（`quota::HttpIngressQuotaPatch`）即可彻底解决可读性痛点，且无需破坏零 re-export 原则。 |

#### 2.2 业界标杆调研

1. **Rust API Guidelines & Clippy 官方惯用法**：官方明确推荐对通用冲突类型（`io::Error`、`io::Result`、`fmt::Result`、`tokio::sync::Mutex`、`std::sync::Mutex`）保留**单级模块限定前缀**（如 `io::Result<T>`、`fmt::Result`），既免去 5,742 次造别名负担，又在阅读点一眼辨明同步/异步或错误来源。
2. **Rust RFC 2383 (`#[expect(lint, reason = "...")]`) 与 Microsoft Rust Guidelines (2025/2026)**：业界标准做法是启用 `clippy::allow_attributes = "deny"` + `clippy::allow_attributes_without_reason = "deny"` + `unfulfilled_lint_expectations = "deny"`，**用带原因的 `#[expect]` 替代 `#[allow]`**，同时放心在 `[workspace.lints]` 中打开高价值安全/正确性 lints。
3. **Rust Performance Book (`#[inline]`)**：明确指出跨 crate 小函数（如 `NGValue` 访问器、字节序解码 helper）需要 `#[inline]` 才能被调用方 crate 在非 LTO / cdylib 边界内联，不能将其视同 `#[inline(always)]` 封杀。

#### 2.3 破坏式重构方案

1. **立即补齐根 `Cargo.toml` 的 `[workspace.lints]`（一劳永逸拦截真 bug）**：

```toml
[workspace.lints.rust]
unexpected_cfgs = { level = "deny", check-cfg = ["cfg(ng_measurement)"] }
unsafe_op_in_unsafe_fn = "deny"
unfulfilled_lint_expectations = "deny"
unreachable_pub = "warn"
unused_macro_rules = "deny"

[workspace.lints.clippy]
# 基础正确性与安全底线
correctness = { level = "deny", priority = -1 }
suspicious = { level = "deny", priority = -1 }
perf = { level = "warn", priority = -1 }
undocumented_unsafe_blocks = "deny"
# 生产无 panic 硬防线（测试中由独立 clippy.toml 的 allow-unwrap-in-tests = true 放行）
unwrap_used = "deny"
expect_used = "deny"
panic = "deny"
todo = "deny"
unimplemented = "deny"
dbg_macro = "deny"
# 异步与并发高危防线
await_holding_lock = "deny"
await_holding_refcell_ref = "deny"
large_futures = "warn"
# 现代豁免治理（替代 RS006 一刀切）
allow_attributes = "deny"
allow_attributes_without_reason = "deny"
# 强制消除空壳类型与冗余克隆
clone_on_ref_ptr = "warn"
needless_pass_by_value = "warn"
```

2. **大刀阔斧裁撤教条规则，瘦身 `ng-gateway-xtask` 架构检查器**：
   - **废弃 `RS001`（禁止使用点限定路径）与 `RS004`（强制 `StdResult`/`StdErrorKind`/`AnyhowResult` 命名）**：全仓机械消除 5,742 处自创方言，恢复标准 `io::Result`、`io::ErrorKind`、`anyhow::Result`、`tokio::sync::Mutex`、`std::sync::Mutex`（彻底终结 `SyncMutex` 语义灾难和 218 行导入墙）。同时启用 `rustfmt` 的 `imports_granularity = "Crate"` + `group_imports = "StdExternalCrate"` 自动统一导入风格，零人工/HIR 维护成本。
   - **重构 `RS006`**：允许局部 `#[expect(lint, reason = "...")]`，继续封杀无理由 `#[allow]` 和全局 `--cap-lints`。
   - **修正 `RS008`**：放开普通 `#[inline]`（仅对 `#[inline(always)]` 要求审查/基准证据）。
   - **移除 `FD002`~`FD005` 重型 HIR 函数体教条审查**：保留真正防退化的核心护栏 `AR001–AR005`、`AR009`、`CT004`、`CT005`、`FD007`、`body_test_cfg`。预计可直接削减 `ng-gateway-xtask` 中 > 12,000 行低 ROI 静态检查代码。

---

### 问题 3：`#[async_trait]` 泛滥与 Hexagonal 端口爆炸——热路径白交堆分配税

#### 3.1 现象与精确证据

全仓生产代码共定义 **88 个 `#[async_trait]` trait** 与 **218 个 `impl`**，统计发现三大严重失衡：

1. **核心数据面热路径 Trait 零 `dyn` 使用，却每调用强制堆分配 `Pin<Box<dyn Future>>`**：
   - [SouthwardHandle](../../../ng-gateway-sdk/src/southward/supervised.rs#L48-L148)（10 个驱动实现，全仓 `dyn SouthwardHandle` = **0 次**）：注释赫然写着 *"This is the **hot-path** interface... avoid allocations where possible"*，实际唯一调用者是泛型单态化的 `SupervisedDriver<C> where C: Connector, C::Handle: SouthwardHandle`。挂着 `#[async_trait]` 导致**每一次采集 `execute_compiled_plan`、每一次控制 `write_point`/`execute_action`** 在 `SupervisedDriver` 转发层全部产生额外的 `Box::pin` 堆分配与动态虚表分发！
   - [NorthwardHandle](../../../ng-gateway-sdk/src/northward/supervised/mod.rs#L29-L36)（4 个插件实现，全仓 `dyn NorthwardHandle` = **0 次**）：同样仅被泛型 `SupervisedPlugin<C>` 静态调用，每次 `submit_delivery` 北向高频投递都白交一次 `Box::pin` 堆分配！
   - [Connector](../../../ng-gateway-sdk/src/supervision/protocol.rs#L96-L270)（16 个实现，全仓 `dyn Connector` = **0 次**），外加 `WebServer`、`ArtifactPublication`、`AlarmCommitStore`、`WriteCommand`、`DataSeederTrait`、`SeedableInitializerTrait`、`ExtensionStoreExt` 等共 **10 个 `#[async_trait]` trait 零 `dyn` 使用**。

2. **两个纯同步 Trait 竟然贴着无意义的 `#[async_trait]`**：
   - [SouthwardManager](../../../ng-gateway-domain/src/lib.rs#L116-L143)（3 个方法全同步 `fn`，**0 个 `async fn`**）
   - [NorthwardManager](../../../ng-gateway-domain/src/lib.rs#L153-L178)（5 个方法全同步 `fn`，**0 个 `async fn`**）
   - 同文件第 45/79/116/153 行写 `#[async_trait]`，第 179/185/197/208/239 行又写成 `#[async_trait::async_trait]`，风格割裂。

3. **Hexagonal 端口爆炸：75% 的 `#[async_trait]` Trait 仅有 1 个生产实现**：
   - 88 个生产 `#[async_trait]` 中，**66 个（75.0%）全仓只有 1 个具体生产实现**！
   - [ng-gateway-domain/src/ports/](../../../ng-gateway-domain/src/ports/) 目录膨胀至 **39 个文件、5,076 行、86 个 `pub trait`**！
   - 典型极端案例：
     - 同一个 `NGGateway` 被拆成 5 个微小 `#[async_trait]` trait（[ChannelRuntimeCmd](../../../ng-gateway-domain/src/lib.rs#L180) 仅 1 个方法、`DriverRuntimeCmd`、`PluginRuntimeCmd`、`AppRuntimeCmd`、`AppSubRuntimeCmd`），全由 `NGGateway` 实现。
     - 同一个 `AppRepository` 被拆成 6 个独立 `#[async_trait]` trait（`AppReader`、`AppConfigurationStore`、`AppDeletionStore`、`AppReferenceReader`、`AppQueueReader`、`AppQueueStore`，见 [ports/app.rs](../../../ng-gateway-domain/src/ports/app.rs#L60-L195) 与 [ports/app_read.rs](../../../ng-gateway-domain/src/ports/app_read.rs#L122)）。
     - 同一套 `SqliteBranding` 被拆成 `BrandingReader` + `BrandingWriter`；`SqliteQuotaAlarms` 拆成 `QuotaAlarmReader` + `QuotaAlarmWriter`；结果在组合根 `ng-gateway-app/src/build.rs` 和 `ng-gateway-web` 路由构造中四处传递几十个 `Arc<dyn XxxReader>` / `Arc<dyn XxxWriter>`，每次 API 调用都穿过多层虚表与堆分配 Future。

#### 3.2 根因分析

- Rust 1.75 稳定原生 AFIT（Async Fn in Trait）之前养成“凡异步 trait 必贴 `#[async_trait]`”的肌肉记忆，升级到 `rustc 1.99.1` 后从未回溯清理。
- 为满足“Web 不依赖 Repository/Core（AR003）+ 细粒度单测 Mock”需求，照搬了 Java/Clean Architecture 的超细粒度 Interface Segregation 范式，把本可按**聚合根（Aggregate）合并为 8~10 个粗粒度 Port** 或 **静态泛型注入** 的边界，碎裂成了 86 个 `Arc<dyn ...>` trait。

#### 3.3 业界标杆调研

- **Rust Async Working Group 官方指南 (2025/2026)** 与 **`dynosaur` crate**（由 Rust Async WG 成员主导维护）：
  1. **静态分发优先（默认用原生 AFIT / RPITIT + `Send` bound）**：只要不需要运行时异构集合（`Vec<Box<dyn Trait>>`），一律不使用 `#[async_trait]`。在公开库中需要明确 `Send` 约束时，直接返回 `impl Future<Output = T> + Send`（或借助 `trait-variant` 宏生成 `Send` 变体），做到 **零堆分配、编译器完全内联单态化**。
  2. **混合动静边界使用 `dynosaur`**：核心 trait 保持原生零开销 AFIT，仅在真正需要动态派发（如 `Driver`、`Plugin` FFI/多态注册表）的边界生成 `DynDriver` / `DynPlugin` 伴生类型，避免让所有静态调用方一起交 `Box::pin` 税。
  3. **Rust 领域端口粒度原则**：Rust 中每个 `Arc<dyn Trait>` 都会抑制跨模块内联并引入生命周期/Box 复杂度，端口应按**聚合根或业务能力边界**（如 `AppCatalog`、`ChannelCatalog`、`ControlService`）收敛，而非按单个 HTTP Handler 拆成 6 个子接口。

#### 3.4 破坏式重构方案与目标代码结构

**1. 数据面热路径立即切换原生 RPITIT（零堆分配，移除 `async-trait`）**：

```rust
// ng-gateway-sdk/src/southward/supervised.rs (重构后目标形态)
use std::future::Future;

/// Hot-path handle contract for supervised southward drivers.
/// Zero heap allocation per call via native RPITIT + static dispatch in `SupervisedDriver<C>`.
pub trait SouthwardHandle: Send + Sync + 'static {
    fn execute_compiled_plan(
        &self,
        plan: &Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
    ) -> impl Future<Output = DriverResult<CollectionOutcome>> + Send;

    fn write_point(
        &self,
        device: Arc<dyn RuntimeDevice>,
        point: Arc<dyn RuntimePoint>,
        value: &NGValue,
        context: ControlContext,
    ) -> impl Future<Output = DriverResult<ControlOutcome>> + Send;

    fn execute_action(
        &self,
        device: Arc<dyn RuntimeDevice>,
        action: Arc<dyn RuntimeAction>,
        parameters: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
        context: ControlContext,
    ) -> impl Future<Output = DriverResult<ControlOutcome>> + Send;
}
```

同理改造 `NorthwardHandle`、`Connector`（以及全部 10 个 `dyn_uses == 0` 的 trait），并在 `SouthwardManager` / `NorthwardManager` 上直接删除无意义的 `#[async_trait]`。同时删除 `SouthwardHandle: DowncastSync` / `NorthwardHandle: DowncastSync` 上非必需的 `downcast-rs` 依赖（静态泛型已保留具体类型）。

**2. 收敛 `ng-gateway-domain/src/ports/`（86 个 trait → ~15 个聚合级端口）**：
- 将 `AppReader` + `AppConfigurationStore` + `AppDeletionStore` + `AppReferenceReader` + `AppQueueReader` + `AppQueueStore` 合并为单一 `AppRepositoryPort`；
- 将 `ChannelRuntimeCmd` + `DriverRuntimeCmd` + `PluginRuntimeCmd` + `AppRuntimeCmd` + `AppSubRuntimeCmd` 合并为 `GatewayRuntimeAdmin`（或按南向/北向分为 `SouthwardAdmin`、`NorthwardAdmin` 两个聚合接口）；
- 将 `BrandingReader`/`Writer`、`QuotaAlarmReader`/`Writer`、`RoleReader`/`RoleCodeConflicts` 等成对读写接口合一；
- 对只被单一二进制 `ng-gateway-bin` 装配的端口，评估将 `NGWebServer<S: GatewayServices>` 改为泛型或聚合 Trait Object（仅一个 `Arc<dyn GatewayFacade>` 或 10 余个核心聚合），大幅降低组合根样板代码与动态分发开销。

---

### 问题 4：并发原语“七国混战”与用户态自旋锁隐患

#### 4.1 现象与精确证据

全仓生产源码同时混用 **7 套并发/同步原语**，且缺乏任何团队级选型规范：

| 原语类别 | 生产文件数 | 涉及 Crate 数 | 典型热点 / 隐患证据 |
| :--- | ---: | ---: | :--- |
| `std::sync::{Mutex, RwLock}` | 68 | 13 | [resident.rs](../../../ng-gateway-native/src/plugin_identity/resident.rs#L45)（需手工处理 `PoisonError`） |
| `tokio::sync::{Mutex, RwLock}` | 67 | 11 | 跨 `.await` 场景使用，但多处被反直觉重命名为 `SyncMutex` |
| `parking_lot::{Mutex, RwLock, RawMutex}` | 34 | 5 | 主要在 `ng-gateway-core`（25 文件）、`ng-gateway-common`（5 文件） |
| `maitake_sync::{blocking::Mutex<_, Spinlock>, WaitQueue}` | **17** | 6 | [budget.rs](../../../ng-gateway-plugin-runtime/src/budget.rs#L3)、[owner.rs](../../../ng-gateway-web/src/ingress/owner.rs#L6)、[capability/mod.rs](../../../ng-gateway-core/src/capability/mod.rs#L22)、[sdk/admission/mod.rs](../../../ng-gateway-sdk/src/admission/mod.rs#L9) |
| `arc_swap::ArcSwap*` | 30 | 6 | 读多写少句柄替换（`southward` 17 文件、`core` 9 文件）——**用法合理** |
| `dashmap::{DashMap, DashSet}` | 19 | 2 | 仅 `core`（14）和 `common`（5），注意跨 `.await` 持 shard 锁死锁风险 |
| `futures_intrusive::GenericChannel` | **1** | **1** | **全仓仅 [zip_stream/mod.rs](../../../ng-gateway-utils/src/zip_stream/mod.rs#L9-L26) 1 个文件使用**，却为此在 [Cargo.toml](../../../Cargo.toml#L118-L119) 维护整份 `third-party/futures-intrusive` vendor patch！ |

**三大具体风险与反模式**：
1. **用户态全面铺开 `maitake_sync::spin::Spinlock`（17 个核心文件）**：
   - `maitake_sync` 是面向 `no_std`/操作系统内核（Mycelium/Mnemos）设计的同步库，其 `blocking::Mutex<T, Spinlock>` 是**纯用户态忙等自旋锁**，不会调用 OS `futex` 休眠。
   - 在 Linux/macOS 抢占式多线程调度（尤其是网关运行的低核数 ARM 边缘工控机、高负载容器 cgroup CPU quota 限流环境）下，若持锁线程（如执行 `ByteLease::grow` 或 `Capability` 记账期间）被内核抢占，所有竞争线程将在用户态 100% 忙旋空烧 CPU，触发**优先级反转与尾部延迟雪崩**。
2. **一处 ZIP 流通道养活一个独立 Vendor Patch**：
   - [ng-gateway-utils/src/zip_stream/mod.rs](../../../ng-gateway-utils/src/zip_stream/mod.rs#L22-L26) 为了内联 32 槽位零二次堆分配，引入了 `futures_intrusive::GenericChannel<parking_lot::RawMutex, ..., ArrayBuf<..., 32>>`，并为此 fork 了 `third-party/futures-intrusive`。但事实上，一个带 `ByteBudget` 记账的 32 槽位有界通道仅需 40 行基于 `parking_lot::Mutex<VecDeque>` + `tokio::sync::Notify`（或直接用已预留字节额度的 `tokio::sync::mpsc::channel(32)`）即可实现，根本无需维护整份 `futures-intrusive` 依赖和 vendor patch！
3. **同一项目出现 `SyncMutex` 语义完全相反的认知地雷**：
   - 5 个文件把**异步** `tokio::sync::Mutex` 别名为 `SyncMutex`（如 [files.rs](../../../ng-gateway-common/src/log/files.rs#L24-L25)、[linux.rs](../../../ng-gateway-core/src/network/platform/linux.rs#L75)、[manager.rs](../../../ng-gateway-core/src/northward/manager.rs#L27)、[resident.rs](../../../ng-gateway-native/src/plugin_identity/resident.rs#L57-L59)、[runtime_aware/mod.rs](../../../ng-gateway-sdk/src/ffi/runtime_aware/mod.rs#L78)）；
   - 2 个文件把**同步** `std::sync::Mutex` 别名为 `SyncMutex`（[gateway/mod.rs](../../../ng-gateway-core/src/gateway/mod.rs#L213-L220)、[modbus/connection.rs](../../../ng-gateway-southward/modbus/src/connection.rs#L474)）。在 Tokio 代码中误把阻塞锁当异步锁或反之，极易埋下 worker 线程饥饿死锁隐患。

#### 4.2 业界标杆调研

- **Alexey Kladov (`matklad`) — *Spinlocks Considered Harmful* & *Mutexes Are Faster Than Spinlocks***：明确论证了在带抢占式操作系统的用户态程序中**禁止使用自旋锁**；`parking_lot::Mutex`（乐观短自旋 + `futex` 休眠，仅占 1 字节，无 Poison、支持 `const fn new`）在无竞争时与自旋锁几乎同速，高竞争/核抢占场景下则完全避免 CPU 抖动和长尾灾难。
- **现代 Rust Linux `futex`（Rust 1.62+）**：`std::sync::Mutex` 在 Linux 上已基于 `futex` 实现，常规场景已足够快；但若项目需要 **无 `PoisonError`、1 字节紧凑布局、确定性 `const new`、高竞争公平性**，则统一选用 `parking_lot` 是比混用 `std::sync` + `parking_lot` + `maitake_sync::Spinlock` 清晰得多的工程范式。

#### 4.3 破坏式重构方案

将 7 套并存原语**铁腕收敛为 4 套清晰分工的标准原语**，并建立刚性选型矩阵：

| 场景 | 唯一指定原语 | 淘汰对象 |
| :--- | :--- | :--- |
| **所有短临界区同步锁（含 FFI、内存记账、取消状态）** | **`parking_lot::{Mutex, RwLock}`**（1 字节、无 Poison、OS futex 休眠、不自旋空烧 CPU；或无额外特性需求处统一 `std::sync`，但全仓二选一，推荐 `parking_lot`） | **彻底移除 `maitake_sync::spin::Spinlock`**（17 文件）及零散混用的 `std::sync::Mutex`（`Condvar` 同步场景统一迁移至 `parking_lot::Condvar`） |
| **必须跨越 `.await` 的异步互斥** | **`tokio::sync::{Mutex, RwLock}`**（显式写 `tokio::sync::Mutex`，禁用任何 `SyncMutex` 别名） | 清除全部 27 处混乱锁别名 |
| **读多写少句柄/快照原子替换** | **`arc_swap::ArcSwap`**（保持现有优良实践） | — |
| **高并发分片字典** | **`dashmap::DashMap`**（保持现有实践，增加评审纪律：严禁跨 `.await` 持有 `Ref`/`RefMut`） | — |
| **流式 ZIP 有界通道** | `tokio::sync::mpsc` 或自建 40 行 `parking_lot::Mutex` + `tokio::sync::Notify` 环形队列 | **彻底删除 `futures-intrusive` 依赖及 `third-party/futures-intrusive` 整个 vendor 目录！** |

> 注：`maitake_sync::WaitQueue` 若仅用于 `Cancellation`（2 文件：[sdk/cancellation.rs](../../../ng-gateway-sdk/src/cancellation.rs#L6)、[runtime/cancellation.rs](../../../ng-gateway-runtime/src/cancellation.rs#L6)）与 FFI 异步唤醒（2 文件），完全可替换为 `tokio_util::sync::CancellationToken` 或基于 `tokio::sync::Notify` / `parking_lot` 的无自旋实现，从而**彻底清退整个 `maitake-sync` 依赖**。

---

### 问题 5：错误处理“名实分裂”与生产级 CORS 远程 DoS Panic 漏洞

#### 5.1 现象与精确证据

1. **生产代码中唯一真实 `.unwrap()` 构成远程可触发进程崩溃漏洞（P0 安全/稳定性缺陷）**：
   - [ng-gateway-web/src/middleware/cors.rs](../../../ng-gateway-web/src/middleware/cors.rs#L20-L22)：
     ```rust
     .allowed_origin_fn(move |origin, _| {
         origins.contains(&origin.to_str().unwrap().to_string())
     })
     ```
   - 当网关配置 `CorsMode::Whitelist` 时，攻击者或异常客户端只需发送一个包含非可见 ASCII 字节（如 `0x80`）的 HTTP `Origin` Header，`origin.to_str()` 返回 `Err(ToStrError)`，立即触发 `.unwrap()` panic。由于 [Cargo.toml](../../../Cargo.toml#L615) 的 release profile 开启了 **`panic = 'abort'`**，**单个畸形 HTTP 请求即可令整个工业网关进程直接 Abort 宕机！**（且此处每次正常请求还会额外 `.to_string()` 堆分配 + `Vec` 线性扫描）。

2. **`NGError` 演变为 46 变体“上帝垃圾桶错误” + 畸形 `NGResult` 别名**：
   - [ng-gateway-domain/src/error/mod.rs](../../../ng-gateway-domain/src/error/mod.rs#L39)：
     ```rust
     pub type NGResult<T, E = NGError> = AnyhowResult<T, E>;
     pub type StorageResult<T, E = StorageError> = Result<T, E>;
     ```
     用 `anyhow::Result<T, E>` 来定义默认错误为 `NGError` 的 `NGResult`，本质只是绕道 `std::result::Result<T, E>`，平白强迫 `ng-gateway-domain` 依赖 `anyhow`（同时紧接着第 42 行 `StorageResult` 却老老实实用了 `Result<T, E>`）。
   - [NGError](../../../ng-gateway-domain/src/error/mod.rs#L56-L185) 堆积了 **46 个变体**，把高度异构的层级混为一谈：
     - 底层具体运维细节：`ApFile(ApFileFault)`、`ApChange(ApChangeFailure)`、`ApService(ApServiceFailure)`、`ApServiceFault`、`NetworkProbe(ProbeFailure)`；
     - 7 个裸字符串变体：`Error(String)`、`Msg(String)`、`DriverError(String)`、`ConfigurationError(String)`、`ConfigurationConflict(String)`、`InitializationError(String)`、`InvalidStateError(String)`（其中 `Error(String)` 与 `Msg(String)` 语义完全重叠！）；
     - 两个类型擦除黑洞：`Anyhow(#[from] AnyhowError)` 与 `StdError(#[from] Box<dyn StdError + Send + Sync>)`；
     - 极度反模式的宽泛隐式转换：`#[default] ServiceUnavailable` + `impl From<()> for NGError` + `impl From<String> for NGError` + `impl From<&str> for NGError`（[error/mod.rs](../../../ng-gateway-domain/src/error/mod.rs#L243-L259)），以及毫无语义的 `NGError::None` ("Unknown error")！
   - 与此同时，[NorthwardError](../../../ng-gateway-sdk/src/error.rs#L288-L299) 的 `From<JsonError>` 和 `From<SendError<T>>` 通过 `.to_string()` 丢弃原始类型，`DriverError` 甚至包含了一个名为 `DriverError::NorthwardError(String)` 的错位变体（[sdk/src/error.rs](../../../ng-gateway-sdk/src/error.rs#L96-L97)）以及 `LoadError error: {0}` 的重复拼写错误（[L98](../../../ng-gateway-sdk/src/error.rs#L98)）。

3. **全仓 137 个 `#[derive(Error)]` 分散定义 vs 75 行 `ng-gateway-error` 空壳**：
   - 137 个错误类型按 crate 分布：`domain` 36 个、`protocols` 34 个、`repository` 12 个、`models` 12 个、`sdk` 10 个、`southward` 8 个、`web` 6 个、`core` 4 个……而标榜为“共享错误 crate”的 `ng-gateway-error` 只有 2 个 `#[derive(Error)]` + 1 个 enum，实质已经空心化。

#### 5.2 业界标杆调研

- **Rust 错误处理标准范式 (`thiserror` per-crate + `anyhow` only at binary)**（参考 *Error Handling in Large Rust Workspaces*、GreptimeDB / DataFusion / Cargo 架构）：
  1. **严禁单一巨型 God Error enum**：每个 Bounded Context / Crate 拥有自己小而精的 `thiserror` 错误枚举（6–12 个语义清晰变体），顶层应用（`ng-gateway-bin`）才使用 `anyhow` 汇总。
  2. **库层禁止 `impl From<()>`、`From<String>`、`From<&str>`、`Error::Msg(String)`、`Error::Anyhow`**：这些逃生舱会直接摧毁类型化错误匹配与原始 `source()` 链。
  3. **禁止用 `anyhow::Result<T, E>` 别名 `std::result::Result<T, E>`**：库级 `Result<T>` 必须直接基于 `std::result::Result<T, MyError>`。

#### 5.3 破坏式重构方案

1. **P0 立即修复 CORS 远程 DoS 漏洞**：
   ```rust
   // ng-gateway-web/src/middleware/cors.rs
   let origins: HashSet<String> = cors_config.whitelist.origins.iter().cloned().collect();
   let mut cors = Cors::default().allowed_origin_fn(move |origin, _| {
       origin.to_str().is_ok_and(|value| origins.contains(value))
   });
   ```
2. **解体 `NGError` 46 变体巨石并清除 `ng-gateway-error` 独立空壳**：
   - 删除 `ng-gateway-error` crate，将其 3 个类型迁入 `ng-gateway-models` 对应领域子模块；
   - 将 `NGResult<T, E = NGError>` 改为纯 `std::result::Result<T, E>`，从 `ng-gateway-domain` 彻底移除 `anyhow` 依赖；
   - 从 `NGError` 中砍掉 `From<()>`、`From<String>`、`From<&str>`、`Msg`、`Error(String)`、`None`、`Anyhow`、`StdError` 8 个黑洞项，并把 `ApFile`/`ApChange`/`ApService`/`ApServiceFault`/`NetworkProbe`/`NetworkAdmission` 全部迁回新拆出的 `ng-gateway-network::NetworkError`，让各子域（`ControlError`、`ConfigError`、`AuthError`、`NetworkError`、`EngineeringError`、`StorageError`）各自独立闭环，仅在 `WebError`（HTTP 边界）进行一次结构化状态码映射；
   - 清理 `DriverError::NorthwardError` 错位变体及 `NorthwardError` 丢失 `source` 的 `From<JsonError>`。

---

### 问题 6：Rust 2024 演进滞后、过时依赖残留与半截子 `domain`/`contracts` 边界

#### 6.1 现象与精确证据

1. **前沿编译器（`rustc 1.99.1`）运行着 5 年前的 `edition = "2021"` + `resolver = "2"`**：
   - [Cargo.toml](../../../Cargo.toml#L88) 仍为 `resolver = "2"`，[L104](../../../Cargo.toml#L104) 仍为 `edition = "2021"`，[.rustfmt.toml](../../../.rustfmt.toml#L1) 仍为 `edition = "2021"`。
   - 更糟的是，**16 个首方 crate 未继承 `edition.workspace = true`**，而是各自硬编码 `edition = "2021"`（`ng-gateway-sdk`、`ng-gateway-bench`、`ng-gateway-xtask`、9 个南向驱动、4 个北向插件）。
   - 虽然 [Cargo.toml](../../../Cargo.toml#L112) 的注释大书特书“声明 `rust-version` 以启用 Cargo MSRV-aware 依赖解析器”，但**MSRV-aware resolver 仅在 `resolver = "3"`（Rust 2024 默认）下自动开启**，当前配置 `resolver = "2"` 实际上并未启用 `resolver = "3"`！

2. **仅剩 1 个文件的 `once_cell` 残留**：
   - 全仓其余 17 个 crate 已全部迁至标准库 `std::sync::{OnceLock, LazyLock}`（197 处命中），唯独 [ng-gateway-native/src/plugin_identity/resident.rs](../../../ng-gateway-native/src/plugin_identity/resident.rs#L34) 还残留着 `once_cell::sync::OnceCell`，拖累根 `Cargo.toml`、`ng-gateway-native` 和 `ng-gateway-sdk`（[ng-gateway-sdk/Cargo.toml] 仍挂着 `once_cell`！）保留该过时依赖：
     - [resident.rs#L510](../../../ng-gateway-native/src/plugin_identity/resident.rs#L510)：`PROCESS_IMAGES.get_or_try_init(|| Ok::<_, NativeImageError>(Arc::new(...)))?` —— **闭包内部根本没有任何可能失败的语句**，直接换 `OnceLock::get_or_init` 即可！
     - [resident.rs#L888](../../../ng-gateway-native/src/plugin_identity/resident.rs#L888)：`self.cache_ready.get_or_try_init(prepare_cache)?` —— 仅此处需要一次可失败懒初始化，用 `OnceLock<PathBuf>` + `parking_lot::Mutex`（10 行内双重检查锁定）即可彻底清零全仓 `once_cell` 依赖。

3. **`ng-gateway-domain` 与 `ng-gateway-contracts` 的半截子边界（双重序列化成本）**：
   - 原本设计意图：`ng-gateway-contracts`（13,399 行，仅 `ng-gateway-web` 消费）专管 HTTP 线契约、`validator::Validate`、`#[serde(deny_unknown_fields)]` 与 `schemars::JsonSchema`（用于生成 TypeScript 类型）；`ng-gateway-domain` 专管纯粹领域模型。
   - **实测打脸**：`ng-gateway-domain` 内的 953 个公开类型中，竟有 **595 个（62.4%）带有 `Serialize`/`Deserialize` derive**，**308 个硬编码了 HTTP 前端风格 `#[serde(rename_all = "camelCase")]`**！同时 `domain` 与 `contracts` 之间存在 **58 个同名同构类型**（如 `ConfigureInterfaceRequest`、[WifiConnectRequest](../../../ng-gateway-domain/src/domain/network.rs#L574-L583) vs [contracts/network/request.rs](../../../ng-gateway-contracts/src/management/network/request.rs#L94-L106)、`BrowseRequest`、`Ipv4Config`、`Ipv6Config`）。结果既没保住 `domain` 的纯净性，又养了一整套 13k 行翻译层和 28+ 处手工 `From`/`TryFrom` 搬砖代码。

4. **死代码与幽灵目录**：
   - 死代码：[ng-gateway-utils/src/url_encoder.rs](../../../ng-gateway-utils/src/url_encoder.rs#L1-L5)（0 调用方）；
   - 4 个 0 行幽灵目录：`ng-gateway-common/src/{casbin,event,process,shutdown}`；
   - `ng-gateway-sdk/Cargo.toml` 声明了未使用的 `once_cell` 依赖（源码 0 处引用）。

#### 6.2 业界标杆调研

- **The Rust Edition Guide (Rust 2024, stabilized in 1.85)**：
  - `resolver = "3"` 正式激活 MSRV-aware 依赖解析；
  - `unsafe_op_in_unsafe_fn` 默认警告/可 deny，`unsafe extern "C"` 与 `#[unsafe(no_mangle)]` 显式化 FFI 安全边界（对 `ng-gateway-sdk` 702 处 + `ng-gateway-native` 327 处 `unsafe` 价值极高！）；
  - 稳定 **let-chains**（`if let Some(a) = x && let Ok(b) = y && b > 0`），可大幅拍平 `core`/`iec61850` 中深层嵌套的 `if let` 金字塔；
  - RPIT 精准生命周期捕获 `use<...>`，消除原生 AFIT/RPITIT 场景下过捕获痛点；
  - `std::env::set_var` / `remove_var` 标记为 `unsafe`，杜绝多线程环境竞争 UB。

#### 6.3 破坏式重构方案

1. **全仓一次性升至 Rust 2024 Edition + `resolver = "3"`**：
   - 全部 16 个硬编码 crate 改为 `edition.workspace = true`；
   - 根 `Cargo.toml` 切换 `edition = "2024"`、`resolver = "3"`，`.rustfmt.toml` 同步 `edition = "2024"`；
   - 对 1,000+ 处 FFI `unsafe` 执行 `cargo fix --edition --workspace`，补齐 `unsafe extern "C"`、`#[unsafe(no_mangle)]` 与显式内部 `unsafe { ... }` 块。
2. **彻底清除 `once_cell`、死代码与幽灵目录**：
   - 重构 `resident.rs` 两处 `OnceCell`，从根 `Cargo.toml` 与所有成员删除 `once_cell`；
   - 删除 `url_encoder.rs` 与 4 个空目录。
3. **彻底裁决 `domain` vs `contracts` 边界（二选一，不走中间泥潭）**：
   - **推荐方案（清晰纯粹）**：将 `ng-gateway-contracts` 并入 `ng-gateway-web::contracts`，并从 `ng-gateway-domain` 剥离全部 HTTP `#[serde(rename_all = "camelCase")]` 注解（领域模型仅保留确实需要持久化/配置反序列化的 serde，且绝不为前端 JSON 形态妥协）；对请求/响应与领域模型天然完全一致的纯值对象（如 `Ipv4AddressInfo`、`BrowseLocation`），直接复用 `ng-gateway-models` 中的共享类型，消除 58 组无意义逐字段复制。

---

### 问题 7：巨型文件与超高圈复杂度热点失控

#### 7.1 现象与精确证据

扣除所有内联 `#[cfg(test)]` 块后，全仓生产代码仍有 **125 个 > 800 行文件**、**21 个 > 1,500 行文件**、**10 个 > 2,000 行超级巨石文件**，以及 **36 个 ≥ 300 行的超长生产函数**：

**Top 10 生产巨型源文件（纯生产行数）**：

| 排名 | 纯生产行数 | 内联测试行数 | 文件路径 | 核心失控职责 |
| :---: | ---: | ---: | :--- | :--- |
| 1 | **4,466** | 95 | [network/platform/linux.rs](../../../ng-gateway-core/src/network/platform/linux.rs#L1-L4561) | NetworkManager D-Bus、以太网、Wi-Fi、AP 热点、路由、DNS、文件回滚全塞一文件 |
| 2 | **4,244** | 106 | [domain/src/settings.rs](../../../ng-gateway-domain/src/settings.rs#L1-L4350) | 全网关 20+ 子系统的配置结构、默认值、校验与补丁逻辑堆砌于单文件 |
| 3 | **3,549** | 341 | [sdk/src/ui_schema/mod.rs](../../../ng-gateway-sdk/src/ui_schema/mod.rs#L1-L3890) | UI Schema AST、校验、表格构建、序列化全耦合 |
| 4 | **3,338** | 3 | [core/src/gateway/mod.rs](../../../ng-gateway-core/src/gateway/mod.rs#L1-L3341) | 218 行导入墙 + 启动/停机/配额确认/RPC 写点/南向北向编排上帝对象（`confirm_quota_startup` 单函数 **605 行**！） |
| 5 | **2,937** | 59 | [iec61850/src/session/mod.rs](../../../ng-gateway-southward/iec61850/src/session/mod.rs#L1-L2996) | 单函数 `run_owner` 长达 **844 行**（[L2090-L2933](../../../ng-gateway-southward/iec61850/src/session/mod.rs#L2090-L2933)），估算分支数 **~263**！ |
| 6 | **2,863** | 0 | [protocols/iec61850/src/nsd/set.rs](../../../ng-gateway-protocols/iec61850/src/nsd/set.rs#L1-L2863) | IEC 61850 NSD 命名空间集合解析、索引与合并全在一处 |
| 7 | **2,468** | 16 | [core/src/northward/actor/mod.rs](../../../ng-gateway-core/src/northward/actor/mod.rs#L1-L2484) | 北向 Actor 生命周期、事件泵、背压、重试、路由、控制回调全塞一处 |
| 8 | **2,377** | 15 | [core/src/control/mod.rs](../../../ng-gateway-core/src/control/mod.rs#L1-L2392) | 控制协调器（`finish` 单函数 **325 行**，分支 ~69） |
| 9 | **2,348** | **2,094** | [core/src/northward/latest_delivery.rs](../../../ng-gateway-core/src/northward/latest_delivery.rs#L1-L4442) | 生产与 2,094 行内联测试同处一文件，总长 4,442 行 |
| 10 | **2,331** | 0 | [sdk/src/ffi/abi.rs](../../../ng-gateway-sdk/src/ffi/abi.rs#L1-L2331) | 所有 FFI C 结构体、错误码、函数指针表全堆一文件 |

**Top 10 最高圈复杂度生产函数（按分支/控制流节点估算）**：
1. `run_owner` — **844 行 / 分支 ~263**（[iec61850/src/session/mod.rs](../../../ng-gateway-southward/iec61850/src/session/mod.rs#L2090-L2933)）
2. `replay` — **638 行 / 分支 ~206**（[ng-gateway-engineering/iec61850/src/mms_replay.rs](../../../ng-gateway-engineering/iec61850/src/mms_replay.rs#L654-L1291)）
3. `run` — **352 行 / 分支 ~162**（[iec61850/src/report_stream.rs](../../../ng-gateway-southward/iec61850/src/report_stream.rs#L482-L833)）
4. `from_observations` — **542 行 / 分支 ~144**（[protocols/iec61850/src/engineering/observation.rs](../../../ng-gateway-protocols/iec61850/src/engineering/observation.rs#L391-L932)）
5. `compile` — **511 行 / 分支 ~141**（[core/src/engineering/namespace.rs](../../../ng-gateway-core/src/engineering/namespace.rs#L134-L644)）
6. `compile` — **396 行 / 分支 ~134**（[core/src/engineering/mapping.rs](../../../ng-gateway-core/src/engineering/mapping.rs#L249-L644)）
7. `run_connection_with_stream` — **414 行 / 分支 ~129**（[southward/iec104/src/connection/io.rs](../../../ng-gateway-southward/iec104/src/connection/io.rs#L33-L446)）
8. `parse` — **583 行 / 分支 ~128**（[protocols/iec61850/src/xml/mod.rs](../../../ng-gateway-protocols/iec61850/src/xml/mod.rs#L267-L849)）
9. `capture` — **413 行 / 分支 ~116**（[core/src/engineering/capture.rs](../../../ng-gateway-core/src/engineering/capture.rs#L248-L660)）
10. `confirm_quota_startup` — **605 行 / 分支 ~82**（[core/src/gateway/mod.rs](../../../ng-gateway-core/src/gateway/mod.rs#L1031-L1635)）

> 另有一类“声明式巨型 metadata 构建函数”（如 ThingsBoard `build_metadata` 763 行、DNP3/IEC104/Modbus `build_channel_nodes` 462–487 行、Pulsar/Kafka `build_downlink/uplink_event_group` 323–484 行），虽然分支数极低（1–3），属于冗长的 UI Schema 构建样板代码，但可通过声明式宏或嵌入静态 TOML/JSON schema 资产大幅压缩代码噪音。

#### 7.2 破坏式重构方案

1. **状态机显式化拆解超长事件循环**：
   - 将 `iec61850/session/mod.rs::run_owner`（844 行）拆分为独立的状态机结构体 `MmsActorState` + 职责单一的子模块：`session/owner.rs`（事件主循环 ≤ 120 行）、`session/polling.rs`（轮询调度）、`session/control.rs`（SBO/CO 控制事务）、`session/reporting.rs`（报告流）；
   - 将 `iec104/connection/io.rs::run_connection_with_stream`（414 行）拆分为独立无 I/O 状态机（处理 k/w/t1/t2/t3 窗口计时）与薄异步 I/O 驱动层。
2. **按职责拆解 Top 5 巨型单文件**：
   - `network/platform/linux.rs`（4,466 行）→ 新 crate `ng-gateway-network/src/linux/{dbus.rs, ethernet.rs, wifi.rs, ap.rs, routing.rs, rollback.rs}`；
   - `domain/src/settings.rs`（4,244 行）→ 按子系统拆为 `settings/{mod.rs, web.rs, database.rs, collector.rs, northward.rs, control.rs, network.rs, logging.rs, quota.rs}`；
   - `core/src/gateway/mod.rs`（3,338 行）→ 拆分为 `gateway/{mod.rs, startup.rs, quota_confirm.rs, shutdown.rs, rpc.rs, runtime_cmd.rs}`，`confirm_quota_startup` 605 行改用数据驱动的配额表（Trait/数组迭代）而非手写 25 段重复代码；
   - `sdk/src/ffi/abi.rs`（2,331 行）→ 拆分为 `ffi/abi/{mod.rs, types.rs, status.rs, southward.rs, northward.rs, engineering.rs, logging.rs}`；
   - `latest_delivery.rs` 等内联超 500 行测试的文件，统一外置为同 crate `tests/` 或 `#[path = "..."]` 独立测试文件。
3. **配合 Clippy 复杂度门禁防回退**：在 `clippy.toml` 中设置 `too-many-lines-threshold = 150` 与 `cognitive-complexity-threshold = 30`，配合 `#[workspace.lints.clippy]` 启用 `too_many_lines = "warn"` / `cognitive_complexity = "warn"`，让新代码不再长出新的 800 行函数。

---

## 4. 已经做得非常到位的部分（实事求是肯定，建议保持现状）

以下 6 项实践属于业界一流水平，**不应破坏或弱化**：

1. **极强的生产零 Panic 纪律**：50 万行生产源码中，除了 `cors.rs:21` 这 1 处漏网 `unwrap()` 外，**0 处 `expect()`、0 处运行时 `panic!()`**（[discovery.rs](../../../ng-gateway-repository/src/persistence/installation/discovery.rs#L11) 中的 `panic!` 位于 `const` 块内，属于编译期不变式检查，完全正确）。
2. **极高的 Rustdoc 覆盖率与工程注释质量**：非工具生产 crate 公开项 Rustdoc 覆盖率高达 **90.3%（6,011 / 6,655）**，且大量文档深入阐明了所有权边界、取消语义、内存记账和协议标准出处（如 [supervision/protocol.rs](../../../ng-gateway-sdk/src/supervision/protocol.rs#L108-L158)）。
3. **铁腕且有效的核心依赖方向隔离（AR001/AR002/AR003/AR004/AR009）**：`ng-gateway-web` 零依赖 `core`/`repository`/`sea-orm`/`sqlx`；`ng-gateway-models` 与 6 个 `ng-proto-*` 均为干净的纯逻辑/零 I/O 叶子 crate；全仓 0 处 `pub use` 历史兼容壳与 0 处 `lazy_static`。
4. **几条真正高价值的静态护栏**：
   - `body_test_cfg`（[body_test_cfg.rs](../../../ng-gateway-xtask/src/architecture/authored/body_test_cfg.rs#L1-L211)）杜绝了函数体内 `#[cfg(test)]` 暗门；
   - `CT005`（[error_policy.rs](../../../ng-gateway-xtask/src/architecture/error_policy.rs#L1-L175)）用 HIR 拦截丢弃原始 `source()` 的劣质 `From` 实现；
   - `CT004`（[serde_flow_policy.rs](../../../ng-gateway-xtask/src/architecture/serde_flow_policy.rs#L1-L364)）拦截同构结构体之间无意义的内部 JSON 序列化往返。
5. **考究的 Cargo Profile、Toolchain 锁定与 Safety 边界**：
   - [Cargo.toml](../../../Cargo.toml#L550-L633) 的两级构建配置（dev 三方 O2 + `line-tables-only` + macOS `split-debuginfo = "unpacked"` + `build-override` O3；release Full LTO + `opt-level = "s"` + `strip = "symbols"`）和 [rust-toolchain.toml](../../../rust-toolchain.toml#L1-L19) 单一真源非常专业；
   - 全部 52 个首方 crate **100% 启用了 `[lints] workspace = true`**，为后续一键收紧全仓 Workspace Lints 铺平了道路；
   - 选用了安全修复版 `safer_owning_ref = "=0.5.1"`（规避了原版 `owning_ref` 的 RUSTSEC-2022-0040 UB 漏洞），并在纯业务 crate 中广泛声明 `#![forbid(unsafe_code)]`。
6. **读多写少句柄场景合理使用 `arc-swap`**：南向驱动句柄与热配置读取采用 `ArcSwap` 实现无锁热路径读取，完全契合高吞吐工业网关诉求。

---

## 5. 分优先级整改路线图（零兼容包袱）

### P0：高危缺陷与最高杠杆基础建设（1–2 周内优先落地）

| 序号 | 整改项 | 目标收益 | 关键触及范围 |
| :---: | :--- | :--- | :--- |
| **P0-1** | **修复 CORS 生产 `unwrap()` 远程 DoS 漏洞** | 彻底消除单个畸形 `Origin` header 导致 `panic = 'abort'` 宕机风险 | [ng-gateway-web/src/middleware/cors.rs](../../../ng-gateway-web/src/middleware/cors.rs#L21) |
| **P0-2** | **升级全仓至 Rust 2024 Edition + `resolver = "3"`** | 激活真正 MSRV-aware 解析、显式 `unsafe` 边界、let-chains 与 RPIT `use<...>`；统一 16 个硬编码 crate | 根 [Cargo.toml](../../../Cargo.toml)、16 个成员 `Cargo.toml`、`.rustfmt.toml` |
| **P0-3** | **落地现代 `[workspace.lints]` 并裁撤教条规则（RS001/RS004/RS006/RS008）** | 用标准 compiler/clippy 守住 `unwrap_used`/`expect_used`/`await_holding_lock`/`unsafe_op_in_unsafe_fn`；释放 RFC 2383 `#[expect]`；彻底消灭 5,742 次方言别名、218 行导入墙与 `SyncMutex` 语义反转 | 根 [Cargo.toml](../../../Cargo.toml)、[ng-gateway-xtask/src/architecture/](../../../ng-gateway-xtask/src/architecture/) |
| **P0-4** | **数据面热路径 Trait 去除 `#[async_trait]`，迁至原生 RPITIT** | 彻底消除 `SouthwardHandle`、`NorthwardHandle`、`Connector` 每次采集/控制/投递的 `Box::pin` 堆分配；清理 `SouthwardManager`/`NorthwardManager` 无用宏 | [supervised.rs](../../../ng-gateway-sdk/src/southward/supervised.rs)、[northward/supervised/mod.rs](../../../ng-gateway-sdk/src/northward/supervised/mod.rs)、[protocol.rs](../../../ng-gateway-sdk/src/supervision/protocol.rs) 及 14 个驱动/插件 |

### P1：核心架构重构与原语/错误体系收敛（3–5 周）

| 序号 | 整改项 | 目标收益 | 关键触及范围 |
| :---: | :--- | :--- | :--- |
| **P1-1** | **并发原语收敛：清退用户态 `maitake_sync::Spinlock` 与 `futures-intrusive` vendor fork** | 消除边缘低核/容器限流下的自旋锁优先级反转风险；砍掉 1 个 vendor patch 与 2 个并发库依赖，统一收敛为 `parking_lot` + `tokio::sync` + `arc_swap` + `dashmap` | 17 处 `maitake_sync`、[zip_stream/mod.rs](../../../ng-gateway-utils/src/zip_stream/mod.rs)、`third-party/futures-intrusive` |
| **P1-2** | **消除双份 `admission/cancellation` 与微碎片/杂物间 Crate** | 抽出唯一公共底座 `ng-gateway-admission`，删除 `ng-gateway-plugin-runtime`（57L）、`ng-gateway-error`（75L）、`ng-gateway-utils`（1,100L）、解散 `ng-gateway-common` 及 4 个空目录；清零 `once_cell` 与 `url_encoder` 死代码 | 根 `Cargo.toml`、`runtime`、`sdk`、`models`、`utils`、`common`、`native` |
| **P1-3** | **拆解 92k 行巨石 `ng-gateway-core` & 收敛单消费者 Crate** | 独立拆出 `ng-gateway-network`（19k）与 `ng-gateway-engineering`（22k），显著缩短增量编译时间；内聚吸收 `storage`/`macros`/`app`/`ui-artifact` | `ng-gateway-core`、`ng-gateway-repository`、`ng-gateway-bin` |
| **P1-4** | **解体 `NGError` 46 变体垃圾桶 & 收敛 `ports/` 86 个单实现 Trait** | 消除 `NGResult = AnyhowResult<T, E>`、`From<()>`/`From<&str>`/`Anyhow` 黑洞；将 86 个超细粒度端口收敛为 ~15 个聚合级端口，降低 Web/App 装配与动态派发复杂度 | [domain/src/error/mod.rs](../../../ng-gateway-domain/src/error/mod.rs)、[domain/src/ports/](../../../ng-gateway-domain/src/ports/) |

### P2：巨石热点拆解与长期可维护性巩固（持续迭代）

| 序号 | 整改项 | 目标收益 | 关键触及范围 |
| :---: | :--- | :--- | :--- |
| **P2-1** | **拆解 Top 10 巨石文件与超高复杂度函数** | 重点解体 `iec61850/session/mod.rs::run_owner`（844L / 圈复杂度 ~263）、`network/platform/linux.rs`（4,466L）、`domain/settings.rs`（4,244L）、`gateway/mod.rs`（3,338L），并启用 Clippy 长度/复杂度门禁 | Top 10 生产热点文件 |
| **P2-2** | **理顺 `domain` vs `contracts` 边界与精简 `ng-gateway-xtask`** | 彻底消除 `domain` 中 308 个 `camelCase` HTTP 污染与 58 组重复 DTO 搬砖；裁撤 `FD002–FD005` 等低 ROI HIR 规则，控制 `xtask` 维护成本 | `ng-gateway-domain`、`ng-gateway-contracts`、`ng-gateway-web`、`ng-gateway-xtask` |
| **P2-3** | **压缩 14 个驱动/插件的声明式 `metadata.rs` 样板** | 用声明式宏或编译期校验的静态 schema 文件替代每个驱动 350–760 行的重复 builder 函数 | `ng-gateway-southward/*/src/metadata.rs`、`ng-gateway-northward/*/src/metadata.rs` |

---

## 6. 需要用户拍板的开放问题

以下 6 项涉及项目长期工程哲学与架构取舍，建议在启动重构前明确拍板：

1. **是否正式废除 `RS001`（禁止使用点限定路径）与 `RS004`（强制 `StdResult`/`StdErrorKind`/`AnyhowResult`），恢复标准 Rust 惯用法？**
   - 废除后可立即消除 218 行导入墙、5,742 次自创方言与 `SyncMutex` 同步/异步反转陷阱，并用 `rustfmt` 零成本自动治理；但需要同步更新 `AGENTS.md` / `.agent/rules/ng-gateway.md` 与 `ng-gateway-xtask`。
2. **`ng-gateway-admission`（原 `ByteBudget`/`Shared`/`Cancellation`）是否允许加入 `PUBLIC_LAYERS` 对外随 SDK 发布？**
   - 若允许（或直接作为 `ng-gateway-sdk` 最小子模块被宿主反向复用），即可一次性消灭 `sdk` 与 `runtime` 双份重复实现以及 57 行的 `ng-gateway-plugin-runtime` 胶水层。
3. **`ng-gateway-contracts`（仅 `ng-gateway-web` 消费）应内聚并入 `ng-gateway-web::contracts`，还是保留独立 crate 但强制彻底剥离 `ng-gateway-domain` 的 595 个 HTTP Serde 注解？**
   - 两者任选其一都比当前“两头写 serde + 中间 58 组同构复制”干净得多。
4. **同步互斥锁全仓统一选用 `parking_lot::{Mutex, RwLock}` 还是 `std::sync::{Mutex, RwLock}`？**
   - 鉴于仓库内多处 FFI/记账/回调路径强烈依赖无 `PoisonError`、`const fn new` 及 1 字节紧凑布局（这也是此前误用 `maitake_sync::Spinlock` 的核心动因），强烈推荐全仓统一为 **`parking_lot`** 并彻底移除 `maitake_sync::Spinlock`。
5. **`ng-gateway-domain/src/ports/`（86 个 `#[async_trait]` trait）的收敛深度**：
   - 选项 A（推荐）：保留端口反转以维持 `AR003`（Web 不依赖 Repository/Core），但将 86 个细碎接口合并为 **~15 个聚合级端口**；
   - 选项 B（更激进）：对单二进制自用管理面服务取消动态 `dyn Port`，通过泛型组合或直接依赖注入彻底消除 `Arc<dyn ...>` 虚表与 `Box::pin`。
6. **`ng-gateway-xtask`（14.9 万行）的治理瘦身边界**：
   - 是否同意裁撤 `FD002`~`FD005` 及 `RS001`/`RS004`/`RS008` 等重型风格教条，把静态检查职责重心交还给 `rustc` / `clippy` `[workspace.lints]`，让 `xtask` 专注核心架构边界（`AR001–AR005`、`AR009`、`CT004`/`CT005`、`body_test_cfg`）与端到端行为签收？

---

## 7. 参考依据

1. **The Rust Edition Guide — Rust 2024**（stabilized in Rust 1.85）：RPIT `use<...>`、`resolver = "3"` MSRV-aware dependency resolution、`unsafe_op_in_unsafe_fn`、`unsafe extern`、let-chains。
2. **Rust RFC 2383 — Lint Reasons (`#[expect]`)**（stabilized in Rust 1.81）与 Clippy `allow_attributes` / `allow_attributes_without_reason` 最佳实践。
3. **Rust Async Working Group — Async Fn in Traits (AFIT) & `dynosaur`**：静态分发零开销 RPITIT 优先，仅在明确需要动态多态的边界采用 `dynosaur` / `async-trait`。
4. **Alexey Kladov (`matklad`)**：*Large Rust Workspaces*（扁平化 Crate 布局、避免过度碎片化与 `utils` 杂物间）、*Spinlocks Considered Harmful* & *Mutexes Are Faster Than Spinlocks*（用户态禁止自旋锁，优先 `parking_lot` / OS futex）。
5. **Rust Error Handling in Large Workspaces**：每 Crate 精简 `thiserror` 枚举、禁用库级 `anyhow` / `From<()>` / 裸 `String` 错误黑洞，仅在二进制边界聚合 `anyhow::Result`。
6. **RUSTSEC-2022-0040 (`owning_ref` unsoundness)**：确认本仓已采用修复版 `safer_owning_ref = "=0.5.1"`，未受原版 CVE 影响。
