# 维度 9 深度架构审计报告：大量第三方维护分支（`third-party/` 29 个 Fork 全量剖析与去 Fork 收敛方案）

> **审计范围**：`third-party/` 下全部 **29 个本地维护目录**、根 [Cargo.toml](../../../Cargo.toml#L55-L174) 的 `[patch.crates-io]` 与 `exclude` 声明、工作区 `Cargo.lock` 依赖图，以及全部首方调用点与历史演进文档。  
> **审计立场**：**零妥协第一性原理审计**——不以“最小变更”“向前兼容”为由粉饰结构性毒瘤，逐一追问每个 fork 的存在是否服务于真实工业协议/业务价值，还是仅仅在为过度设计的概念买单。

---

## 一、执行摘要（Executive Summary）

`ng-gateway` 当前在 `third-party/` 目录下本地维护了 **29 个第三方 crate fork**（其中 26 个通过根 [Cargo.toml](../../../Cargo.toml#L118-L174) 的 `[patch.crates-io]` 全局劫持，3 个通过工作区成员或相对路径 `../` 注入：`async-opcua-codegen`、`scrypt`、`sfio-rustls-config`）。

全量统计结果令人触目惊心：

| 指标 | 数值 | 工程含义 |
|---|---:|---|
| 本地维护第三方目录数 | **29 个** | 覆盖异步运行时、HTTP/2、Web 框架、ORM、SQLite、密码学、OPC UA 全家桶与 3 个工业/MQ 协议栈 |
| `third-party/` 文件总数 / Rust 文件数 | **3,253 个 / 2,417 个** | 包含大量上游测试夹具（仅 `h2` 的 HPACK JSON 夹具就占 60 MB / 183 万行） |
| `third-party/` Rust 代码总行数 | **1,428,961 行（142.9 万行）** | 首方全仓 Rust 代码仅 **902,887 行**，**体外 fork 代码竟占全仓 Rust 总量的 61.3%！** |
| 实际被修改 / 新增的 Rust 文件 | **833 修改 + 247 新增 = 1,080 个** | 占 2,417 个 Rust 文件的 **44.7%**（数据核自 [vendor-provenance.json](../../../ng-gateway-xtask/verification/architecture/vendor-provenance.json#L1-L1610)） |
| **反向依赖首方 crate 的第三方 fork** | **11 个（37.9%）** | `actix-http`、`h2`、`sqlx-sqlite`、`sfio-rustls-config` 及 7 个 `async-opcua-*` 直接 `path = "../../ng-gateway-*"`，彻底破坏依赖分层！ |
| 锁文件版本分裂（双版本共存） | **2 组核心网络栈** | `Cargo.lock` 同时存在 `http 0.2.12 (LOCAL)` + `http 1.4.0 (crates.io)`、`h2 0.3.27 (LOCAL)` + `h2 0.4.20 (crates.io)` |
| 高危安全与合规炸弹 | **3 颗红线级地雷** | ① 魔改并冻结底层密码库 `aws-lc-rs 1.18.2`（上游已到 `1.20.0`）；② 为旧 Actix 手动反向移植 `h2 0.3` 的 `RUSTSEC-2026-0258`；③ 在 Apache-2.0 仓库直接拷贝分发**专有非商用、禁止再分发与生产使用**的 Step Function I/O `dnp3` 源码！ |

### 核心诊断结论（一句话穿透本质）

**这 29 个 fork 并非“工业网关不得已的协议定制”，而是一场由“微字节预准入（`ByteBudget`/`ByteLease`）+ 模拟库内 OOM 分配拒绝 + 精确最终析构顺序”这一过度设计执念引发的连锁供应链雪崩。**

- **仅需砍掉侵入第三方内部的微字节计费/分配拒绝体系**，就能将 **21 个 fork（包含 `tokio`、`actix-http`、`actix-server`、`h2`、`http_02`、`sea-orm`、`sqlx-sqlite`、`triomphe`、`futures-intrusive`、`flate2`、`aws-lc-rs`、`pkcs5`、`scrypt`、`sfio-rustls-config` 及 7 个 `async-opcua-*`）100% 彻底清零回归 crates.io**，一次性削减超过 **130 万行**体外代码！
- 真正有工业现场/协议互操作价值的补丁，归拢起来实际上只集中在极少数文件（OPC UA `None` 模式空 nonce / 外部端点 URL、Pulsar raw Snappy 帧兼容、EtherNet/IP CIP `SymbolPage` 解析与单次写、DNP3 `Group50Var4` 与 Select/Operate 控制），而且绝大多数都可以向上游提 PR 或用极简独立协议层替代，**最终完全具备将 29 个 fork 收敛至 0～3 个（目标：0 个基础设施 fork，0～2 个带退场期限的薄协议补丁）的工程可行性**。

---

## 二、因果链透视：29 个 Fork 的根因归类

通过溯源 [ng-gateway-fork-convergence-design.md](../../../docs/archive/design-inputs/ng-gateway-fork-convergence-design.md#L1-L165)、[vendor-provenance.json](../../../ng-gateway-xtask/verification/architecture/vendor-provenance.json#L1-L1610) 与 [ng-gateway-runtime/Cargo.toml](../../../ng-gateway-runtime/Cargo.toml#L1-L26)，29 个 fork 的真实成因可清晰归为五大类：

```mermaid
flowchart TD
    Root["过度设计核心执念：<br/>微字节 ByteBudget/ByteLease + 库内 OOM 分配拒绝 + 精确最终释放顺序"]

    Root --> C1["① 11 个纯为伺候过度设计而生的基础设施 Fork<br/>tokio / triomphe / http_02 / actix-http / actix-server / flate2<br/>sqlx-sqlite / futures-intrusive / sea-orm / pkcs5 / scrypt"]
    Root --> C2["② 1 个被旧 Actix 锁死在 h2 0.3 + 叠加微字节计费<br/>h2 (0.3.27, 60MB, 反向移植 RUSTSEC-2026-0258)"]
    Root --> C3["③ 12 个小协议补丁被微字节计费劫持膨胀成巨型平行分叉<br/>async-opcua-* (10 crates, 95万行!) / pulsar / sfio-rustls-config"]

    Legacy["错误选层的旧协议兼容"] --> C4["④ 1 个高危密码库魔改<br/>aws-lc-rs (放开 1024-bit RSA/SHA-1 给弃用 OPC 策略)"]

    Real["真实协议/现场互操作痛点为主"] --> C5["⑤ 4 个协议/查询库 Fork<br/>dnp3 (专有许可证红线!) / rust-ethernet-ip / rust-ethernet-ip-protocol / jmespath"]

    C1 --> Inv["灾难性后果：11 个第三方 crate 反向依赖 ng-gateway-runtime/pki/compression"]
    C2 --> Inv
    C3 --> Inv
```

### 令人震惊的依赖倒置（11 个第三方 Crate 反向依赖首方代码）

正常分层架构中，首方业务依赖第三方开源库；但在 `ng-gateway` 中，为了把 `ng_gateway_runtime::admission::{ByteBudget, ByteLease, output::Output}`、`ng_gateway_compression` 和 `ng_gateway_pki` 强行塞进第三方库内部，出现了 **11 个第三方 fork 反向 `path` 依赖首方 crate** 的严重架构倒置：

| 反向依赖的第三方 Fork | 依赖的首方 Crate | 证据位置 |
|---|---|---|
| `actix-http` | `ng-gateway-runtime`、`ng-gateway-compression` | [third-party/actix-http/Cargo.toml](../../../third-party/actix-http/Cargo.toml#L227-L228), [L359-L360](../../../third-party/actix-http/Cargo.toml#L359-L360) |
| `h2` | `ng-gateway-runtime` | [third-party/h2/Cargo.toml](../../../third-party/h2/Cargo.toml#L44) |
| `sqlx-sqlite` | `ng-gateway-runtime` | [third-party/sqlx-sqlite/Cargo.toml](../../../third-party/sqlx-sqlite/Cargo.toml#L203-L204) |
| `sfio-rustls-config` | `ng-gateway-pki` | [third-party/sfio-rustls-config/Cargo.toml](../../../third-party/sfio-rustls-config/Cargo.toml#L44-L45) |
| `async-opcua-client` | `ng-gateway-runtime` | [third-party/async-opcua-client/Cargo.toml](../../../third-party/async-opcua-client/Cargo.toml#L113) |
| `async-opcua-codegen` | `ng-gateway-runtime` | [third-party/async-opcua-codegen/Cargo.toml](../../../third-party/async-opcua-codegen/Cargo.toml#L18) |
| `async-opcua-core` | `ng-gateway-runtime` | [third-party/async-opcua-core/Cargo.toml](../../../third-party/async-opcua-core/Cargo.toml#L96) |
| `async-opcua-crypto` | `ng-gateway-pki`、`ng-gateway-runtime` | [third-party/async-opcua-crypto/Cargo.toml](../../../third-party/async-opcua-crypto/Cargo.toml#L123-L126) |
| `async-opcua-nodes` | `ng-gateway-runtime` | [third-party/async-opcua-nodes/Cargo.toml](../../../third-party/async-opcua-nodes/Cargo.toml#L97) |
| `async-opcua-server` | `ng-gateway-runtime` | [third-party/async-opcua-server/Cargo.toml](../../../third-party/async-opcua-server/Cargo.toml#L135) |
| `async-opcua-types` | `ng-gateway-runtime` | [third-party/async-opcua-types/Cargo.toml](../../../third-party/async-opcua-types/Cargo.toml#L122) |

**直接恶果**：
1. 这些补丁**永远不可能向上游社区贡献（upstreamable = 0%）**，因为它们直接 `use ng_gateway_runtime::admission::ByteBudget`；
2. 每次上游发布安全修复或次版本升级，都必须人工三路合并数百个被 `ByteBudget` 污染的文件，导致事实上的**版本冻结**；
3. 迫使 `ng-gateway-runtime` 被压在最底层（仅能依赖 `tokio` + `triomphe` + `bytes`），反而进一步催生了对 `tokio` 和 `triomphe` 的 fork！

---

## 三、29 个第三方目录全景统计与最终裁决总表

> 下表覆盖 `third-party/` 全部 **29 个目录（一个不漏）**。代码行数来自源码全量统计；改动文件数核自 [vendor-provenance.json](../../../ng-gateway-xtask/verification/architecture/vendor-provenance.json#L1-L1610)；上游最新版本来自 crates.io / GitHub 实时调研（截至 2026 年 12 月）。

| # | 类别 | 目录 / Crate | 本地版本 | 上游最新 | Rust LOC | 磁盘 | 改/增 Rust 文件 (占比) | 反向依赖首方 | 根因归类 | 最终裁决 | 执行优先级 |
|---:|:---:|---|---:|---:|---:|---:|---:|:---:|---|---|---|
| 1 | A | `tokio` | 1.53.3 | **1.55.1** | 141,805 | 5.8 MB | 4 / 0 (0.7%) | 否 | 过度设计（阻塞任务拒绝） | **解除过度设计耦合后回归上游** | P1 |
| 2 | A | `actix-http` | 3.20.1 | **3.24.0** | 28,941 | 1.3 MB | 23 / 2 (25.8%) | **是(2)** | 过度设计（响应微字节准入） | **解除耦合后回归上游 / 迁 Axum** | P1 |
| 3 | A | `actix-server` | 2.9.4 | **2.11.0** | 4,461 | 224 KB | 1 / 0 (5.3%) | 否 | 过度设计（启动错误传播） | **解除耦合后回归上游 / 迁 Axum** | P1 |
| 4 | A | `h2` | 0.3.27 | **0.4.21** | 38,820 | **60 MB** | 36 / 31 (77.9%) | **是** | 旧 Actix 锁死 0.3 + 过度设计 | **解除耦合后彻底移除（迁 H2 0.4/Axum）** | P0→P1 |
| 5 | A | `http_02` (`http`) | 0.2.12 | **1.6.0** | 15,267 | 552 KB | 20 / 0 (83.3%) | 否 | 旧 Actix 锁死 0.2 + 过度设计 | **解除耦合后回归上游 / 迁 http 1.x** | P1 |
| 6 | A | `sea-orm` | 2.0.4 | 2.0.4 | 70,943 | 8.0 MB | 46 / 0 (15.5%) | 否 | 过度设计（旁路传 SQLite 租约） | **解除过度设计耦合后回归上游** | P1 |
| 7 | A | `sqlx-sqlite` | 0.9.0 | **0.9.1** | 11,810 | 596 KB | 15 / 3 (33.3%) | **是** | 过度设计（行/槽位微字节计费） | **解除过度设计耦合后回归上游** | P1 |
| 8 | A | `triomphe` | 0.1.17 | 0.1.17+ | 4,233 | 232 KB | 1 / 0 (9.1%) | 否 | 过度设计（`?Sized` 先退额再释放） | **解除过度设计耦合后回归上游** | P1 |
| 9 | A | `futures-intrusive` | 0.5.0 | 0.5.0 | 13,004 | 620 KB | 20 / 0 (60.6%) | 否 | 过度设计（为魔改 SQLite 通道） | **解除过度设计耦合后回归上游** | P1 |
| 10 | A | `flate2` | 1.1.10 | **1.1.11** | 9,122 | 524 KB | 3 / 2 (9.8%) | 否 | 过度设计（取消不写 gzip 尾） | **解除过度设计耦合后回归上游** | P1 |
| 11 | A | `jmespath` | 0.5.0 | 0.5.0 | 6,525 | 424 KB | 8 / 2 (71.4%) | 否 | 历史 feature 污染 + DoS 限额 | **替换社区替代库（或薄封装回归）** | P2 |
| 12 | B | `aws-lc-rs` | 1.18.2 | **1.20.0** | 32,745 | 1.6 MB | 5 / 0 (5.1%) | 否 | 选错层支持弃用 1024-bit RSA | **立即删除回归上游（P0 安全止血）** | **P0** |
| 13 | B | `pkcs5` | 0.7.1 | **0.8.1** | 1,936 | 316 KB | 6 / 0 (66.7%) | 否 | 过度设计（擦除派生密钥） | **立即删除回归上游** | **P0** |
| 14 | B | `scrypt` | 0.11.0 | **0.12.0** | 586 | 80 KB | 1 / 0 (14.3%) | 否 | 过度设计（3 行 `Zeroizing`） | **立即删除回归上游** | **P0** |
| 15 | B | `sfio-rustls-config` | 0.4.0 | **0.4.2** | 1,442 | 112 KB | 5 / 2 (63.6%) | **是** | 显式 Provider + KDF 限额 | **解除耦合后删除（改由 `ng-gateway-pki` 注入）** | **P0** |
| 16 | C | `async-opcua-codegen` | 0.19.0 | **0.20.1** | 10,282 | 492 KB | 27 / 12 (100%) | **是** | 过度设计劫持代码生成器 | **解除过度设计耦合后回归上游** | P2 |
| 17 | C | `async-opcua-xml` | 0.19.0 | **0.20.1** | 4,417 | 200 KB | 8 / 6 (82.4%) | 否 | 重写 XML DOM 适配自定义生成 | **解除过度设计耦合后回归上游** | P2 |
| 18 | C | `async-opcua-types` | 0.19.0 | **0.20.1** | 123,576 | 7.4 MB | 367 / 40 (98.3%) | **是** | 过度设计注入 `DecodeScope` | **解除过度设计耦合后回归上游** | P2 |
| 19 | C | `async-opcua-macros` | 0.19.0 | **0.20.1** | 2,940 | 172 KB | 12 / 1 (92.9%) | 否 | 为 `AdmittedClone` 改宏 | **解除过度设计耦合后回归上游** | P2 |
| 20 | C | `async-opcua-core-namespace` | 0.19.0 | **0.20.1** | **710,084** | **31 MB** | 3 / 54 (100%) | 否 | 被魔改 codegen 全量重生成 | **解除过度设计耦合后回归上游** | P2 |
| 21 | C | `async-opcua-nodes` | 0.19.0 | **0.20.1** | 11,887 | 536 KB | 19 / 8 (100%) | **是** | 过度设计（`NodeAllocation` 计费） | **解除过度设计耦合后回归上游** | P2 |
| 22 | C | `async-opcua-crypto` | 0.19.0 | **0.20.1** | 9,275 | 412 KB | 13 / 7 (87.0%) | **是(2)** | 改用魔改 `aws-lc-rs` + 计费 | **解除耦合后回归上游（旧策略隔离至 `rsa`）** | P0→P2 |
| 23 | C | `async-opcua-core` | 0.19.0 | **0.20.1** | 13,503 | 656 KB | 21 / 12 (89.2%) | **是** | 2 处真实协议修复 + 重度计费 | **剥离计费，极薄补丁提 PR 设退场期限** | P2 |
| 24 | C | `async-opcua-client` | 0.19.0 | **0.20.1** | 32,574 | 1.4 MB | 33 / 30 (96.9%) | **是** | 绝对超时修复 + 重度计费 | **剥离计费，极薄补丁提 PR 设退场期限** | P2 |
| 25 | C | `async-opcua-server` | 0.19.0 | **0.20.1** | 32,116 | 1.4 MB | 55 / 13 (94.4%) | **是** | 1 处外部端点修复 + 重度计费 | **剥离计费，极薄补丁提 PR 设退场期限** | P2 |
| 26 | D | `pulsar` | 6.9.1 | 6.9.1 | 20,815 | 1.0 MB | 25 / 10 (76.1%) | 否 | 真实 Snappy/关闭修复 + 重度计费 | **剥离微字节计费后提上游 PR 并设退场期限** | P3 |
| 27 | D | `dnp3` | 1.7.0 | **1.8.0+** | 51,817 | 2.1 MB | 44 / 5 (24.7%) | 否 | 真实控制/互操作 + **专有许可证红线** | **替换开源替代库 / 自研内核（或私有隔离）** | **P0** |
| 28 | D | `rust-ethernet-ip` | 1.2.1 | 1.2.1 | 22,049 | 1.0 MB | 10 / 6 (47.1%) | 否 | 真实 CIP 控制修复 + 少量计费 | **剥离计费后提上游 PR 设退场期限（或吸收为协议内核）** | P3 |
| 29 | D | `rust-ethernet-ip-protocol` | 1.2.1 | 1.2.1 | 1,986 | 96 KB | 2 / 1 (50.0%) | 否 | 真实 CIP 线协议/文本编码修复 | **向上游提 PR 并设退场期限（或吸收为协议内核）** | P3 |
| **合计** | **4 类** | **29 个目录** | — | — | **1,428,961** | **~128 MB** | **833 / 247 (44.7%)** | **11 个** | — | **立即删除 3 + 解耦回归 18 + 替换 2 + 提 PR 退场 6** | — |

### 裁决汇总统计

| 最终裁决类别 | 数量 | 占比 | 对应 Rust LOC | 涉及 Crate |
|---|---:|---:|---:|---|
| **立即删除回归上游（P0 止血）** | **3** | 10.3% | 35,267 | `aws-lc-rs`、`pkcs5`、`scrypt` |
| **解除过度设计耦合后回归上游** | **18** | 62.1% | 1,182,782 | `tokio`、`actix-http`、`actix-server`、`h2`、`http_02`、`sea-orm`、`sqlx-sqlite`、`triomphe`、`futures-intrusive`、`flate2`、`sfio-rustls-config` + 7 个 `async-opcua-*` |
| **替换社区替代库 / 解决许可证合规** | **2** | 6.9% | 58,342 | `dnp3`（专有许可证红线）、`jmespath` |
| **剥离过度设计后向上游提 PR 并设退场期限** | **6** | 20.7% | 152,570 | `async-opcua-core`、`async-opcua-client`、`async-opcua-server`、`pulsar`、`rust-ethernet-ip`、`rust-ethernet-ip-protocol` |
| **永久合理保留** | **0** | 0.0% | 0 | **没有任何一个 crate 值得无期限永久维护体外全量 fork** |

---

## 四、按类别逐个深度剖析（29/29 全覆盖）

---

### A 类：核心异步 / Web / HTTP / ORM / 压缩 / 查询基础设施（11 个，344,931 LOC —— 最高危供应链技术债！）

这 11 个 crate 全部位于 Rust 基础设施最核心层，**无一涉及工业协议专有语义**，却给全项目带来了最沉重的升级阻断与安全债。

#### A1. `tokio`（`1.53.3` vs 上游 `1.55.1`｜141,805 LOC｜仅改 4/556 文件 = 0.7%）

- **本地究竟改了什么**：
  - 全库 556 个 Rust 文件中 552 个原封不动，仅改了 4 个文件（[pool.rs](../../../third-party/tokio/src/runtime/blocking/pool.rs#L125-L212)、[blocking/mod.rs](../../../third-party/tokio/src/runtime/blocking/mod.rs#L24-L28)、[builder.rs](../../../third-party/tokio/src/runtime/builder.rs)、[runtime/mod.rs](../../../third-party/tokio/src/runtime/mod.rs#L615)）。
  - 唯一功能新增：`PreparedBlockingTask::new` 与 `PreparedBlockingTask::try_spawn`（[pool.rs#L126-L204](../../../third-party/tokio/src/runtime/blocking/pool.rs#L126-L204)），用于在 OS 无法创建阻塞工作线程（`EAGAIN`/`ENOMEM`）或运行时关闭时返回 `Err((io::Error, Self))` 而不 panic。
- **首方全部调用点（共 9 处）**：
  - [ng-gateway-runtime/src/admission/task.rs#L13-L169](../../../ng-gateway-runtime/src/admission/task.rs#L13-L169)（封装为 `try_spawn_blocking_on`）、[ng-gateway-runtime/src/admission/native/mod.rs#L21-L239](../../../ng-gateway-runtime/src/admission/native/mod.rs#L21-L239)、[ng-gateway-web/src/ingress/owner.rs#L45-L410](../../../ng-gateway-web/src/ingress/owner.rs#L45-L410)、[ng-gateway-southward-transport/src/tcp/mod.rs#L24-L436](../../../ng-gateway-southward-transport/src/tcp/mod.rs#L24-L436)、[ng-gateway-native/src/plugin_identity/log_retirement/mod.rs#L13-L132](../../../ng-gateway-native/src/plugin_identity/log_retirement/mod.rs#L13-L132)、[ng-gateway-native/src/plugin_identity/resident.rs#L58-L716](../../../ng-gateway-native/src/plugin_identity/resident.rs#L58-L716)、[ng-gateway-core/src/engineering/service/jobs.rs#L23-L104](../../../ng-gateway-core/src/engineering/service/jobs.rs#L23-L104)、[ng-gateway-core/src/engineering/service/mod.rs#L63-L307](../../../ng-gateway-core/src/engineering/service/mod.rs#L63-L307)、[ng-gateway-core/src/capability/mod.rs#L77-L571](../../../ng-gateway-core/src/capability/mod.rs#L77-L571)。
- **上游调研**：
  - 上游 Tokio 已推进至 **`1.55.1`**（包含 `1.54.0` 共享注入队列 cache-padding 性能优化、`1.55.0` 移除了 `full` 默认强制依赖 `parking_lot`、`#[cfg]` on `select!` 分支、`TcpListener::take_error`、以及多项 `sync`/`rt` 并发修复；注：`1.54.0` 曾出现严重 `Interval` UAF 漏洞 `CVE-2026-115567` 并在 `1.54.1` 紧急撤回修复，说明核心异步运行时必须能随时无摩擦升级安全补丁！）。
  - Tokio 上游刻意不提供 `try_spawn_blocking`，官方推荐的模式是用 `tokio::sync::Semaphore::try_acquire_owned()` 在应用层做有界准入，或使用固定线程数的专用线程池（启动期用 `std::thread::Builder::spawn` 预创建，天然返回 `io::Result` 且运行期零线程创建失败风险）。
- **零妥协裁决**：**解除过度设计耦合后回归上游 `1.55.1`**。为 80 行阻塞线程拒绝逻辑去 fork 并冻结 14.2 万行全生态最核心的异步运行时，是极其失衡的投入产出比。在 `ng-gateway-runtime` 中用“启动期预分配的固定阻塞工作池（例如 4～16 线程 + 有界 channel `try_send`）”替代 `PreparedBlockingTask`，不仅能彻底删除 `third-party/tokio`，在 OS 线程耗尽场景下反而比动态按需建线程的 Tokio blocking pool 更确定、更安全！

---

#### A2–A5. Actix 栈 4 连 Fork：`actix-http` + `actix-server` + `h2` + `http_02`（87,489 RS LOC，磁盘占用 **62 MB**！）

这是全仓库最经典的**“陈旧技术栈债务 + 微字节过度设计”双杀案例**：

1. **`actix-http`（`3.20.1` vs 上游 `3.24.0`｜28,941 LOC｜23 改 + 2 增）**：
   - **反向依赖**：[third-party/actix-http/Cargo.toml#L227-L228](../../../third-party/actix-http/Cargo.toml#L227-L228) 依赖 `ng-gateway-runtime`，[L359-L360](../../../third-party/actix-http/Cargo.toml#L359-L360) 依赖 `ng-gateway-compression`。
   - **改动本质**：在 [src/h1/output.rs#L1-L105](../../../third-party/actix-http/src/h1/output.rs#L1-L105)、[src/responses/head.rs#L18](../../../third-party/actix-http/src/responses/head.rs#L18)、[src/h1/dispatcher.rs#L211-L212](../../../third-party/actix-http/src/h1/dispatcher.rs#L211-L212)、[src/h2/dispatcher.rs](../../../third-party/actix-http/src/h2/dispatcher.rs#L373) 等 16 个文件中硬编码注入 `OutputOwner`/`ByteBudget`/`ByteLease`，在响应头/响应体每次 `BytesMut` 扩容前先向 `ByteBudget` 申请额度、flush 后归还；并在 [src/encoding/encoder.rs#L470-L537](../../../third-party/actix-http/src/encoding/encoder.rs#L470-L537) 插入 `AdmittedBrotli` / `AdmittedZstd` 变体直接调用 `ng_gateway_compression`，在 [L654-L656](../../../third-party/actix-http/src/encoding/encoder.rs#L654-L656) 与 [src/encoding/decoder.rs#L513-L518](../../../third-party/actix-http/src/encoding/decoder.rs#L513-L518) 调用魔改 `flate2` 的 `.abort()`。
   - **升级阻断**：上游 `actix-http 3.24.0` / `actix-web 4.25.0` 已落地 WebSocket 1 MiB 默认载荷安全上限、HTTP/1 管道与 1xx Early Hints 修正及多项依赖安全更新，但本地被锁死在 `actix-http 3.20.1` / `actix-web =4.18.2`。

2. **`actix-server`（`2.9.4` vs 上游 `2.11.0`｜4,461 LOC｜仅改 1/19 文件 = 5.3%）**：
   - **改动本质**：仅修改 [src/worker.rs#L345-L390](../../../third-party/actix-server/src/worker.rs#L345-L390)，把启动期 worker Tokio runtime 构建的 `.unwrap()` 改为通过 `factory_tx.send(Err(error))` 向上传播 `io::Error`。
   - **荒谬之处**：网关启动期如果连创建 HTTP worker 线程都失败了，返回 `Err` 退出进程和 panic 退出进程在部署运维层面几乎等价，却为此永久维护一个 `actix-server` fork（已落后上游 2 个 minor 版本）！

3. **`h2`（`0.3.27` vs 上游 `0.4.21`｜38,820 RS LOC，**60 MB / 183 万行**｜36 改 + 31 增）**：
   - **锁文件分裂**：`Cargo.lock` 里**同时编译了两套 `h2`**：`h2 0.3.27 (LOCAL)` 给 `actix-http`，`h2 0.4.20 (crates.io)` 给 `reqwest`/`hyper 1.x`！
   - **双重原罪**：
     1. **安全补丁自扛**：因为 `actix-http 3.x` 仍绑定古老的 `http 0.2` / `h2 0.3`，而 HTTP/2 空 `DATA` 帧内存耗尽 DoS 漏洞 **`RUSTSEC-2026-0258`** 仅在上游 `h2 0.4.16+` 修复，项目被迫把 `h2 0.4.20` 的安全补丁手工反向移植到已停止演进的 `h2 0.3.27`（见 [NG_GATEWAY_SECURITY.json](../../../third-party/h2/NG_GATEWAY_SECURITY.json#L1-L107)）。
     2. **反向依赖污染**：顺手又在 [Cargo.toml#L44](../../../third-party/h2/Cargo.toml#L44) 引入 `ng-gateway-runtime`，在 18 个核心文件（[slots.rs](../../../third-party/h2/src/proto/streams/slots.rs#L1-L100)、[receive.rs](../../../third-party/h2/src/codec/receive.rs#L1-L158)、HPACK `table.rs`/`decoder.rs`/`encoder.rs`、`framed_read.rs`/`framed_write.rs`）中把每一个 `Slab` 槽位、每一个 HTTP/2 接收缓冲区和 HPACK 表项全部挂上 `ByteBudget`/`ByteLease`！
     3. 连 60 MB 的上游 HPACK 测试 JSON 夹具也被一股脑提交进了 Git 仓库（`third-party/h2/fixtures/hpack/...`）！

4. **`http_02`（`http 0.2.12` vs 上游 `1.6.0`｜15,267 LOC｜20/24 文件修改）**：
   - **锁文件分裂**：`Cargo.lock` 同时存在 `http 0.2.12 (LOCAL)` 与 `http 1.4.0 (crates.io)`。
   - **改动本质**：在 [src/byte_str.rs#L88-L95](../../../third-party/http_02/src/byte_str.rs#L88-L95) 增加 `TryFrom<Bytes> for ByteStr`，在 [src/header/name.rs#L1282-L1294](../../../third-party/http_02/src/header/name.rs#L1282-L1294) 增加 `HeaderName::from_lowercase_owned(Bytes)`，唯一调用点是魔改后的 [third-party/h2/src/hpack/table.rs#L506](../../../third-party/h2/src/hpack/table.rs#L506)，只为了让自定义 HTTP/2 Header Name 在克隆时继续绑定 `ByteBudget` 支撑而不走 `Bytes::copy_from_slice`！

- **零妥协架构评估：Actix 栈 vs `axum 0.8 + hyper 1.x + tower-http`**
  - 查看 [ng-gateway-web/Cargo.toml](../../../ng-gateway-web/Cargo.toml#L1-L150)：`ng-gateway-web` 只是网关管理后台 API + 嵌入式前端静态资源 + WebSocket 实时监控（并发连接数极低，典型为个位数到几十个运维会话，根本不是高并发公网反向代理！）。
  - 继续坚守 `actix-web 4.x` / `actix-http 3.x`，就意味着继续背负 `http 0.2` + `h2 0.3` 生态断层、以及 Actix 独特的单线程 `Arbiter`/`!Send` 执行模型（甚至为此专门 fork 了 `actix-server`）。
  - **强硬建议**：
    - **方案 A（彻底根治，强烈推荐）**：将 `ng-gateway-web` 整体迁移至 **`axum 0.8.9` + `hyper 1.x` + `tower-http` + `http 1.x` + `h2 0.4.21`**。全面融入 Tokio 原生多线程模型，天然消除 `http 0.2`/`h2 0.3` 双版本分裂与 `RUSTSEC-2026-0258` 反向移植死循环，**一举永久删除 `actix-http`、`actix-server`、`h2`、`http_02`、`flate2` 整整 5 个 fork（9.66 万行代码 + 62 MB 磁盘）**！HTTP 内存防护用 `tower_http::limit::RequestBodyLimitLayer` + 连接数 `Semaphore` + `h2` 原生流控窗口即可 100% 搞定，绝不需要深入 HPACK 表项数微字节！
    - **方案 B（若坚持留在 Actix）**：立刻剥离 `actix-http`/`h2` 对 `ng-gateway-runtime` 的全部微字节计费改造，删除 `actix-http`、`actix-server`、`http_02`、`flate2` 4 个 fork 回归 crates.io 最新版（`actix-web 4.25` / `actix-http 3.24` / `actix-server 2.11`），并在 `actix-web` 关闭 `http2` feature（边缘网关管理端口通常前置 Nginx/Ingress 或仅需 HTTP/1.1）以顺带消灭 `h2 0.3` fork！

---

#### A6–A8. 数据库栈 3 连 Fork：`sea-orm` + `sqlx-sqlite` + `futures-intrusive`（95,757 RS LOC）

这 3 个 fork 构成了一条荒诞的“为了微字节计费一环套一环”的连环锁：

1. **`sqlx-sqlite`（`0.9.0` vs 上游 `0.9.1`｜11,810 LOC｜15 改 + 3 增）**：
   - **反向依赖**：[third-party/sqlx-sqlite/Cargo.toml#L203-L204](../../../third-party/sqlx-sqlite/Cargo.toml#L203-L204) 直接依赖 `ng-gateway-runtime`。
   - **改动本质**：
     - [src/connection/transport.rs#L87-L160](../../../third-party/sqlx-sqlite/src/connection/transport.rs#L87-L160)：将 `sqlx-sqlite` 原生的 `flume` 通道替换成自研 `AdmittedChannel<T>`（底层用 `futures_intrusive::channel::GenericChannel` + `atomic_wait`），只为了把 `Layout::array::<T>(capacity)` 算进 `ByteBudget`；
     - [src/row.rs#L127-L175](../../../third-party/sqlx-sqlite/src/row.rs#L127-L175)：在物化每一行 `SqliteRow` 时按 `column_count * slot_size + size_of::<SqliteRow>()` 向 `ByteBudget` 扣款；
     - [src/arguments.rs#L7-L40](../../../third-party/sqlx-sqlite/src/arguments.rs#L7-L40)：让调用方给 `SqliteArguments` 挂载 `DataLease`；
     - [src/connection/establish.rs#L11-L35](../../../third-party/sqlx-sqlite/src/connection/establish.rs#L11-L35)：接入 `NativeJoinScope` 管理工作线程退出。
   - **本质批判**：SQLite 本身通过 `PRAGMA cache_size`、`SQLITE_LIMIT_LENGTH`、`SQLITE_CONFIG_HEAP`/`sqlite3_soft_heap_limit64` 以及分页 `LIMIT` 就能优雅控制内存上限；在边缘网关低频配置库（设备/点位配置 CRUD）的每一行 `SqliteRow` 上做 Rust 堆字节 lease 记账，纯属徒增复杂度、零生产收益！

2. **`futures-intrusive`（`0.5.0` vs 上游 `0.5.0`｜13,004 LOC｜20 改）**：
   - **改动本质**：在 [src/channel/mpmc.rs#L118-L122](../../../third-party/futures-intrusive/src/channel/mpmc.rs#L118-L122) 把 `debug_assert!(self.buffer.capacity() > 0)` 改成 `assert!(...)`（另外 19 个文件主要是 Rust 新版编译/行尾调整），唯一目的就是配合 `sqlx-sqlite/src/connection/transport.rs` 的 `AdmittedChannel`（以及 `ng-gateway-utils/src/zip_stream/mod.rs`）。
   - **上游状态**：`futures-intrusive` 上游长期停留在 `0.5.0` 极少更新。

3. **`sea-orm`（`2.0.4` vs 上游 `2.0.4`｜70,943 LOC｜46 改）**：
   - **改动本质**：核心新增 API 只有一个——[src/database/transaction.rs#L166-L235](../../../third-party/sea-orm/src/database/transaction.rs#L166-L235) 的 `DatabaseTransaction::with_sqlite_connection`，注释赤裸裸地写着目的：*"In particular, attach a data owner to owned SQLite arguments before binding"*！全仓仅被 `ng-gateway-repository` 中 4 个文件（[fingerprint.rs#L299](../../../ng-gateway-repository/src/control_authority/fingerprint.rs#L299)、[branding/mod.rs#L310](../../../ng-gateway-repository/src/branding/mod.rs#L310)、[history/mod.rs#L99](../../../ng-gateway-repository/src/control_operation/history/mod.rs#L99)、[native/mod.rs#L232](../../../ng-gateway-repository/src/control_operation/native/mod.rs#L232)）调用。
   - **荒诞之处**：为了绕过 ORM 调用魔改 `sqlx-sqlite` 的 `DataLease` 参数绑定，竟然 fork 了 **7.1 万行 `sea-orm`**！
- **零妥协裁决**：**全部解除过度设计耦合后回归 crates.io 上游**（`sea-orm 2.0.4`、`sqlx-sqlite 0.9.1`、`futures-intrusive 0.5.0`）。4 处 repository 调用直接回归标准 SeaORM Query/Statement API，一步砍掉 **9.58 万行**体外代码！

---

#### A9. `triomphe`（`0.1.17` vs 上游 `0.1.17+`｜4,233 LOC｜仅改 1/11 文件 = 9.1%）

- **本地究竟改了什么**：
  - 全库 11 个 `.rs` 文件中 10 个未动，仅修改 [src/arc.rs#L162-L215](../../../third-party/triomphe/src/arc.rs#L162-L215)，将 `Arc::into_unique` 的泛型约束从 `impl<T>` 放宽为 `impl<T: ?Sized>`，以支持 `triomphe::Arc<dyn AllocationOwner>`。
- **唯一调用链**：
  - 仅服务于 [ng-gateway-runtime/src/allocation/mod.rs#L160-L178](../../../ng-gateway-runtime/src/allocation/mod.rs#L160-L178) 中的 `Finalizer::drop`：在最后一个共享引用析构时，强行把 `Arc<dyn AllocationOwner>` 转为 `UniqueArc`，先取出 `ByteLease`、再 `drop(unique)` 物理释放 `Arc` 内存、最后 `drop(receipt)` 归还 `ByteBudget` 额度！
  - 注意：[ng-gateway-runtime/src/allocation/mod.rs#L121](../../../ng-gateway-runtime/src/allocation/mod.rs#L121) 甚至硬编码假设了 `triomphe 0.1.17` 的 `ArcInner<T>` `#[repr(C)]` 内存布局！而且上游 `triomphe` 对 `into_unique` 曾因多线程竞态（Miri 边界条件）多次反复讨论与调整。
- **零妥协裁决**：**解除过度设计耦合后回归上游**。放弃“微字节精确到 `ArcInner` 释放先于 `ByteLease` 退额 10 纳秒”的病态契约后，`Finalizer` 与整个 `ng-gateway-runtime/src/allocation` 复杂封装都应彻底简化，连 `triomphe` fork（乃至 `triomphe` 依赖本身）都可直接删除！

---

#### A10. `flate2`（`1.1.10` vs 上游 `1.1.11`｜9,122 LOC｜仅改 3 个源码文件 = 9.8%）

- **本地究竟改了什么**：
  - 仅修改 [src/zio.rs#L226-L229](../../../third-party/flate2/src/zio.rs#L226-L229)、[src/gz/write.rs#L65](../../../third-party/flate2/src/gz/write.rs#L65)、[src/zlib/write.rs#L38](../../../third-party/flate2/src/zlib/write.rs#L38)，加了 3 行 `pub fn abort(&mut self) { drop(self.obj.take()); }`，以便在 HTTP 响应取消时丢弃压缩器而不自动写入 gzip/zlib `FINISH` 尾部字节。
- **全部调用点**：
  - 全仓**仅有 4 处**调用 `.abort()`，**100% 全部位于魔改的 `third-party/actix-http`**（[encoder.rs#L654-L656](../../../third-party/actix-http/src/encoding/encoder.rs#L654-L656)、[decoder.rs#L513-L518](../../../third-party/actix-http/src/encoding/decoder.rs#L513-L518)）！首方业务代码**零调用**！
- **更讽刺的事实**：`ng-gateway-compression` 自己就已经直接依赖了 `miniz_oxide` + `crc32fast`（[ng-gateway-compression/Cargo.toml#L14-L16](../../../ng-gateway-compression/Cargo.toml#L14-L16)），而且上游 `flate2` 本就公开了低层无 `Drop`-flush 副作用的 `flate2::Compress` / `flate2::Decompress`！
- **零妥协裁决**：**随 `actix-http` 解耦一并立即删除回归上游 `1.1.11`**。

---

#### A11. `jmespath`（`0.5.0` vs 上游 `0.5.0`｜6,525 LOC｜8 改 + 2 增 = 71.4%）

- **本地改了什么**（核自 [NG-GATEWAY-PATCHES.md](../../../third-party/jmespath/NG-GATEWAY-PATCHES.md#L1-L15)）：
  1. **修复 `serde_json/arbitrary_precision` 反引号字面量错解析 Bug**：[src/variable.rs#L248-L260](../../../third-party/jmespath/src/variable.rs#L248-L260) 改用 `serde_json::value::RawValue` 解析反引号 JSON 字面量。**但是**，该 Bug 的唯一诱因原本是 `async-opcua-types` 测试启用了 `serde_json/arbitrary_precision`——而 [third-party/async-opcua-types/PROVENANCE.md#L67-L71](../../../third-party/async-opcua-types/PROVENANCE.md#L67-L71) 已明确说明**生产及测试依赖已经去掉了 `arbitrary_precision`**！当前全仓只有 `ng-gateway-xtask` 的几个历史架构检查测试还在显式引用 `arbitrary_precision`！
  2. **新增表达式求值 DoS 限额**：[src/limits.rs#L1-L150](../../../third-party/jmespath/src/limits.rs#L1-L150)（662 行）引入 `Limits`（最大表达式字节、深度、节点数、输出字节、work units）和 `Control`（deadline/cancellation）。
- **首方调用点**：仅被 `ng-gateway-northward-codec` 的 payload 映射引擎使用（[mapping/mod.rs#L13-L578](../../../ng-gateway-northward-codec/src/mapping/mod.rs#L13-L578)、[direct_var.rs#L15](../../../ng-gateway-northward-codec/src/mapping/direct_var.rs#L15)）。
- **上游调研**：原 `mtdowling/jmespath.rs`（`jmespath 0.5.0`）已基本处于维护停滞状态；社区出现了现代替代 `jmespath_community`（`0.1.2`，Rust 2024 edition）及活跃的 `jaq-core`（`3.2.0`，jq 语法，适合复杂转换）。
- **零妥协裁决**：**评估替换社区替代库，或剥离非必要补丁**。注意：北向映射表达式是由**网关管理员配置**而非不可信公网匿名用户输入的！在配置保存/编译期校验 AST 深度、表达式长度与函数白名单（`ng-gateway-northward-codec/src/mapping/dependency.rs` 已在遍历 AST！），运行期对已裁剪的 `DeliveryView` 求值根本无需深度魔改 `jmespath` 解释器内核 8 个文件！若坚持保留 JMESPath 语法且不信任管理员输入，建议评估切换 `jmespath_community` 或在配置期静态限界后回归上游 `jmespath 0.5.0`。

---

### B 类：密码学与 TLS 安全敏感库（4 个，36,709 LOC —— 极高安全与合规风险！）

> **铁律**：在安全工程中，**绝对禁止随意 fork 并冻结底层密码学原语库**。因为密码学库（尤其是 C/汇编混合的 BoringSSL/AWS-LC）的侧信道漏洞、X.509 验证绕过与内存越界漏洞（如 2026 年 `aws-lc-rs` 连续曝出的 `CVE-2026-3336`、`CVE-2026-3337`、`CVE-2026-3338`、`CVE-2026-4428`、`CVE-2026-134056`）必须做到 24 小时内 `cargo update` 零摩擦升级！

#### B1. `aws-lc-rs`（`1.18.2` vs 上游 `1.20.0`｜32,745 LOC｜仅改 5/99 文件 = 5.1%）

- **本地究竟改了什么**：
  - 修改 5 个文件：[src/rsa/encryption.rs#L48-L78](../../../third-party/aws-lc-rs/src/rsa/encryption.rs#L48-L78)、[src/rsa/encryption.rs#L198-L206](../../../third-party/aws-lc-rs/src/rsa/encryption.rs#L198-L206)、[src/rsa/key.rs#L150-L190](../../../third-party/aws-lc-rs/src/rsa/key.rs#L150-L190)、[src/rsa/signature.rs#L206-L207](../../../third-party/aws-lc-rs/src/rsa/signature.rs#L206-L207) / [L857-L858](../../../third-party/aws-lc-rs/src/rsa/signature.rs#L857-L858)、`src/rsa/encryption/oaep.rs`、`src/signature.rs`。
  - 全部改动内容：在 `#[cfg(feature = "legacy-rsa")]` 下强行放开 AWS-LC 刻意禁用的弱密码学能力——**1024-bit RSA 密钥导入与生成（`from_legacy_pkcs8`/`from_legacy_der`/`generate_legacy`）、RSA-PKCS#1 v1.5 加密（易受 Bleichenbacher 攻击）与 SHA-1 签名（`RSA_PKCS1_SHA1_FOR_LEGACY_USE_ONLY`）**，以及 `From<&KeyPair> for PrivateDecryptingKey`。
- **全部调用点**：
  - 全仓**唯一消费者**是 [third-party/async-opcua-crypto/src/rsa_key.rs#L304-L440](../../../third-party/async-opcua-crypto/src/rsa_key.rs#L304-L440)（仅用于已弃用的 OPC UA `Basic128Rsa15` 和 `Basic256` 历史安全策略）！
  - 然而因为它在根 `Cargo.toml` 中通过 `[patch.crates-io]` **全局劫持**了 `aws-lc-rs`，导致全网关的 **HTTPS（Actix/Rustls）、JWT 鉴权（jsonwebtoken）、PKI（rcgen）、MQTT TLS（ThingsBoard）、IEC 61850 TLS、DNP3 TLS、Pulsar TLS** 全部被绑定并冻结在这个本地 1.18.2 分叉上！
- **上游安全现状**：
  - 上游 `aws-lc-rs` 已发布到 **`1.20.0`**（`1.18.0` 曾存在严重的填充块密码解密越界写漏洞 **`CVE-2026-134056`**，后续 `1.19.x`/`1.20.x` 持续同步上游 `aws-lc-sys` 安全修复与 FIPS v4 / 后量子能力）。每次 AWS-LC 发 CVE，本地都必须人工核对并重基 3.27 万行密码库！
- **零妥协裁决**：**P0 最高优先级立即删除 fork，回归 crates.io `aws-lc-rs 1.20.0`！**
  - 若业务确认必须兼容老旧 PLC 的 `Basic128Rsa15`/`Basic256`：在 OPC UA 加密层将其隔离至独立的 `legacy-opcua-rsa` feature，底层用纯 Rust `rsa` crate（恰是上游 `FreeOpcUa/async-opcua 0.20` 自己的实现！）承接弱算法，**绝对不碰全网关的 TLS/JWT 基石 `aws-lc-rs`**！
  - 若现场 PLC 均已支持 `Basic256Sha256` / `Aes128_Sha256_RsaOaep`（OPC UA 1.04+ 标配），建议直接宣布废弃 `Basic128Rsa15`（该策略已被 OPC 基金会正式废止）。

---

#### B2–B4. DNP3 私有密钥链 3 连 Fork：`sfio-rustls-config` + `pkcs5` + `scrypt`（3,964 LOC）

这 3 个加密相关 fork 在全仓中**只有唯一的消费者：`third-party/dnp3`**（见 [third-party/dnp3/Cargo.toml#L75-L77](../../../third-party/dnp3/Cargo.toml#L75-L77), [L141](../../../third-party/dnp3/Cargo.toml#L141)）！

1. **`scrypt`（`0.11.0` vs 上游 `0.12.0`｜586 LOC｜仅改 1/7 文件）**：
   - 全库唯一改动在 [src/lib.rs#L109-L115](../../../third-party/scrypt/src/lib.rs#L109-L115)：把 3 个 `vec![0u8; ...]` 改成 `Zeroizing::new(vec![0u8; ...])`——**为了 3 行代码 fork 了 RustCrypto 的 `scrypt`！**（上游 `RustCrypto/password-hashes#938` 正在讨论同一议题，直接提一个 3 行 PR 即可！）
2. **`pkcs5`（`0.7.1` vs 上游 `0.8.1`｜1,936 LOC｜6/9 文件改）**：
   - 核心改动仅在 [src/pbes2/encryption.rs#L56-L83](../../../third-party/pkcs5/src/pbes2/encryption.rs#L56-L83) 把临时密钥数组包进 `Zeroizing::new([0u8; MAX_KEY_LEN])`，并在 [Cargo.toml#L72](../../../third-party/pkcs5/Cargo.toml#L72) 指向 `../scrypt`。已落后上游 `0.8.1` 一个不兼容大版本。
3. **`sfio-rustls-config`（`0.4.0` vs 上游 `0.4.2`｜1,442 LOC｜5 改 + 2 增）**：
   - **反向依赖**：[Cargo.toml#L44-L45](../../../third-party/sfio-rustls-config/Cargo.toml#L44-L45) 反向依赖 `ng-gateway-pki`！
   - 改动内容：在 [src/client.rs#L21-L111](../../../third-party/sfio-rustls-config/src/client.rs#L21-L111) 改用 `ClientConfig::builder_with_provider(provider)` 避免依赖全局默认 CryptoProvider；在 [src/pem.rs#L1-L150](../../../third-party/sfio-rustls-config/src/pem.rs#L1-L150) 改用 `ng_gateway_pki::pem`；新增 [src/pem/kdf.rs#L1-L120](../../../third-party/sfio-rustls-config/src/pem/kdf.rs#L1-L120) 对加密 PKCS#8 密钥的 PBKDF2/scrypt 参数做上限检查。
- **荒谬之处**：查看 [ng-gateway-southward/dnp3/src/tls.rs#L219](../../../ng-gateway-southward/dnp3/src/tls.rs#L219) 和 [third-party/dnp3/src/tcp/tls/master.rs#L26](../../../third-party/dnp3/src/tcp/tls/master.rs#L26)——`dnp3::tcp::tls::TlsClientConfig` 内部不过就是包了一个 `Arc<rustls::ClientConfig>`！而 `ng-gateway-web`、`ng-gateway-southward/iec61850`、`ng-gateway-northward/thingsboard` 全都在**自己用 `ng-gateway-pki` + `rustls::ClientConfig::builder_with_provider(aws_lc_rs::default_provider())` 构建 `Arc<rustls::ClientConfig>`**！
- **零妥协裁决**：让 DNP3 TLS 直接接受调用方构造好的 `Arc<rustls::ClientConfig>`（由 `ng-gateway-pki` 统一生成，且 DNP3 `authority_pem` 甚至连密码都没传：`parse_key(key_pem, None)` 见 [client.rs#L101](../../../third-party/sfio-rustls-config/src/client.rs#L101)！）。**一步即可永久删除 `sfio-rustls-config`、`pkcs5`、`scrypt` 全部 3 个加密库 fork！**

---

### C 类：OPC UA 家族 10 个 Crate Fork（950,654 LOC —— 占 `third-party/` 总量的 66.5%！）

> **最震撼真相**：这 10 个 crate **没有一个是“被动凑数未改动”的！**  
> 核对 [vendor-provenance.json](../../../ng-gateway-xtask/verification/architecture/vendor-provenance.json#L54-L980)：全部 10 个 crate 共 740 个 Rust 文件，**其中 716 个（96.8%！）被修改或新增，仅有 24 个上游文件幸存未动！**

回顾 Git 历史（`91d0dd0ab` → `8a21d5304` → `45358763b` → `7f6fbf07`），可以清楚看到一场灾难性的**架构失控演进**：
- **起点（合理）**：最初在 `91d0dd0ab` 中，项目只为了 2 个非常具体、非常合理的现场互操作/部署 Bug 而 vendor 了 `async-opcua-core` 和 `async-opcua-server`（合计改动不过百余行）：
  1. **KepServerEX 互操作 Bug**：`SecurityMode=None` 时上游仍返回 32 字节非空 nonce，严格客户端立即断开；补丁在 `None` 模式下返回空 nonce（[secure_channel.rs#L655](../../../third-party/async-opcua-core/src/comms/secure_channel.rs#L655)，[async-opcua-core/PATCHES.md#L9-L22](../../../third-party/async-opcua-core/PATCHES.md#L9-L22)）。
  2. **K8s NodePort / 反代外部地址 Bug**：`Server::run_with(listener)` 用容器内监听端口覆盖了运维配置的外部端点 URL（[server.rs#L341](../../../third-party/async-opcua-server/src/server.rs#L341)，[async-opcua-server/PATCHES.md#L7-L20](../../../third-party/async-opcua-server/PATCHES.md#L7-L20)）。
  3. 随后增加的几处真正有价值的协议修复：token 续期把毫秒误当秒的单位 Bug（[secure_channel.rs#L747](../../../third-party/async-opcua-core/src/comms/secure_channel.rs#L747)）、UACP 8 字节头长度预校验、客户端 `Write`/`Read`/`Call` 绝对超时与 `ResponseHeader.requestHandle` 校验。
- **失控（灾难）**：为了强行将 `ng-gateway-runtime` 的 `ByteBudget`/`ByteLease`/`DecodeScope`/`AdmittedClone` 贯穿 OPC UA 从 XML 解析、代码生成、基础类型、宏派生、核心命名空间、节点存储、加解密到客户端/服务端的**每一个内存分配点**，项目把整个 `async-opcua` 10-crate 生态彻底魔改成了一个 **95 万行、无法与上游合并的平行分叉宇宙**！

逐一解剖 10 个 crate：

| # | Crate | Rust LOC | 改/增文件 | 真实修改内容与必要性剖析 | 裁决 |
|---:|---|---:|---:|---|---|
| 16 | `async-opcua-codegen` | 10,282 | 27 / 12 (100%) | 反向依赖 `ng-gateway-runtime`（[input/context.rs#L3](../../../third-party/async-opcua-codegen/src/input/context.rs#L3)、[ids/csv.rs#L6](../../../third-party/async-opcua-codegen/src/ids/csv.rs#L6)），只为了离线代码生成工具也走 `ByteBudget` 计费并生成带 `AdmittedClone` 的代码！一个离线构建工具做微字节 `ByteBudget` 计费荒谬至极！ | **彻底删除回归上游 `0.20.1`** |
| 17 | `async-opcua-xml` | 4,417 | 8 / 6 (82.4%) | 重写基于 `quick-xml 0.42` + `roxmltree` 的扁平 DOM（[element.rs#L1-L20](../../../third-party/async-opcua-xml/src/element.rs#L1-L20)、[source.rs#L1-L20](../../../third-party/async-opcua-xml/src/source.rs#L1-L20)），服务于魔改 `codegen` 和 `types`。 | **彻底删除回归上游 `0.20.1`** |
| 18 | `async-opcua-types` | 123,576 | 367 / 40 (98.3%) | 反向依赖 `ng-gateway-runtime`；新增 [src/admission.rs#L1-L120](../../../third-party/async-opcua-types/src/admission.rs#L1-L120)（`DecodeScope`/`Decoded`/`SharedDecoded`/`AdmittedClone`），重生成全部 367 个标准 OPC UA 类型；同时改写了 `Array`、`NumericRange` 和少量 JSON 数值映射（[PROVENANCE.md](../../../third-party/async-opcua-types/PROVENANCE.md#L1-L92)）。 | **彻底删除回归上游 `0.20.1`**（有价值的 `Int64` JSON 字符串等小修向上游提 PR） |
| 19 | `async-opcua-macros` | 2,940 | 12 / 1 (92.9%) | 新增 [src/encoding/cloning.rs#L1-L59](../../../third-party/async-opcua-macros/src/encoding/cloning.rs#L1-L59) 派生 `AdmittedClone` 并适配魔改 `types`。 | **彻底删除回归上游 `0.20.1`** |
| 20 | `async-opcua-core-namespace` | **710,084** | 3 / 54 (100%) | **71 万行全是自动生成的 OPC UA 标准节点空间 Rust 源码**（`nodeset_1.rs`..`nodeset_52.rs`），纯粹因魔改 `codegen`/`types`/`nodes` 被迫整包重生成并提交入库！ | **彻底删除回归上游 `0.20.1`**（立删 71 万行 + 31 MB！） |
| 21 | `async-opcua-nodes` | 11,887 | 19 / 8 (100%) | 反向依赖 `ng-gateway-runtime`；新增 [src/allocation.rs#L1-L81](../../../third-party/async-opcua-nodes/src/allocation.rs#L1-L81) 用 `NodeAllocation<T>` 为每个节点的 `Box<T>` 记 `ByteLease`。 | **彻底删除回归上游 `0.20.1`** |
| 22 | `async-opcua-crypto` | 9,275 | 13 / 7 (87.0%) | 反向依赖 `ng-gateway-pki` + `ng-gateway-runtime`；新增 [src/rsa_key.rs#L1-L160](../../../third-party/async-opcua-crypto/src/rsa_key.rs#L1-L160) 绑定魔改 `aws-lc-rs` 的 `legacy-rsa`，正是它**倒逼了整个网关去魔改 `aws-lc-rs`**！ | **彻底删除回归上游 `0.20.1`**（上游 0.20 已升级 `rsa` 依赖并修复漏洞） |
| 23 | `async-opcua-core` | 13,503 | 21 / 12 (89.2%) | 反向依赖 `ng-gateway-runtime`；除 2 处真实协议修复（None 模式空 nonce、token 续期单位）和 UACP 头上限外，竟为了 `ChannelKeys` 写出了依赖 **`hashbrown 0.15.5` 私有控制字节/物理桶内存布局** 的 `ByteBudget` 计费代码（[PATCHES.md#L109-L116](../../../third-party/async-opcua-core/PATCHES.md#L109-L116)），脆弱到连升级 `hashbrown` 都会炸！ | **剥离全部 `ByteBudget` 代码，切至上游 `0.20.1`**；仅保留极薄补丁并将 None nonce + token 单位修复提上游 PR（设 6 个月退场期限） |
| 24 | `async-opcua-client` | 32,574 | 33 / 30 (96.9%) | 反向依赖 `ng-gateway-runtime`；30 个新增文件中绝大部分是 `transport/admission/*`、`browser/storage.rs`、`custom_types/operation.rs` 等微字节/控制模型重写。真正不可替代的只有绝对截止时间（`Write`/`Read`/`Call`）与 `requestHandle` 校验。 | **剥离 `ByteBudget` 迁至上游 `0.20.1`**；绝对超时通过外层 `tokio::time::timeout_at` + 必要时最小 PR 补齐（设退场期限） |
| 25 | `async-opcua-server` | 32,116 | 55 / 13 (94.4%) | 反向依赖 `ng-gateway-runtime`；把原本 20 行的 `run_with` 外部端点补丁，膨胀成了 55 改 + 13 增的巨型魔改服务端。 | **剥离 `ByteBudget` 迁至上游 `0.20.1`**；将 `run_with` 外部端点 URL 能力提上游 PR（设退场期限） |

- **上游调研**：`FreeOpcUa/async-opcua` 维护非常活跃，已发布至 **`0.20.1`**（修复了 `rsa` 依赖安全漏洞及 `OpenSecureChannel`/`CreateSession` nonce 相关问题）。继续停留在魔改的 `0.19.0` 平行宇宙，意味着永远与社区脱节，独自维护近百万行 OPC UA 协议栈。

---

### D 类：其他工业与消息中间件协议库（4 个，96,667 LOC）

#### D1. `pulsar`（`6.9.1` vs 上游 `6.9.1`｜20,815 LOC｜25 改 + 10 增 = 76.1%）

- **本地改了什么**（详见长达 103 段的 [NG-GATEWAY-PATCHES.md](../../../third-party/pulsar/NG-GATEWAY-PATCHES.md#L1-L103)）：
  - **真正有价值的协议/互操作修复（约占 20% 改动）**：
    1. **Raw Snappy 线协议修复**：Apache Pulsar Java Broker（4.0.6）使用 raw Snappy 块格式，而上游 `pulsar` 使用了 framed Snappy 导致互通失败；本地改用 `snap::raw`（[NG-GATEWAY-PATCHES.md#L49](../../../third-party/pulsar/NG-GATEWAY-PATCHES.md#L49)）。
    2. **`prost 0.14` 升级对齐**与**显式 AWS-LC Rustls Provider**（去掉全局默认 provider 依赖与废弃 Ring 别名）。
    3. **单物理主题精确 Producer（[producer.rs#L1707](../../../third-party/pulsar/src/producer.rs#L1707) `build_single_topic`）**、**`submit_once` 单次投递不盲目重发（[producer.rs#L518](../../../third-party/pulsar/src/producer.rs#L518)）**、**`settle_entry` 精确确认（[consumer/mod.rs#L102](../../../third-party/pulsar/src/consumer/mod.rs#L102)）**，以及 receiver 在 EOF 前先排空已注册请求的 `SendReceipt` 避免丢确认。
  - **过度设计的微字节计费污染（约占 80% 改动！）**：
    - 虽然没有直接 `Cargo.toml` 依赖 `ng-gateway-runtime`，但用 `data_owner: Option<Bytes>` + executor 回调的方式，把**每一条 Protobuf `BaseCommand`、每一条消息 metadata、每一次 Zstd/Zlib/LZ4/Snappy 压缩工作区、每一个 `Framed` 读写 buffer、甚至 Proxy CONNECT 字符串**都逐字段写了一整套微字节预估与扣费系统（[command_capacity.rs](../../../third-party/pulsar/src/message/command_capacity.rs)、[metadata_backing.rs](../../../third-party/pulsar/src/message/metadata_backing.rs)、[compress/workspace.rs](../../../third-party/pulsar/src/producer/compress/workspace.rs)、[executor.rs#L173](../../../third-party/pulsar/src/executor.rs#L173) `JoinHandle::External`）！
- **上游调研 & 对比**：
  - `streamnative/pulsar-rs` 最新版本即 `6.9.1`（2026-10 发布），社区活跃度中等。对比 `ng-gateway-northward/kafka`（[Cargo.toml#L27](../../../ng-gateway-northward/kafka/Cargo.toml#L27)），Kafka 驱动干净地使用官方 `rdkafka = "=0.39.0"` 且**零 fork**，同样跑得稳稳当当！
- **零妥协裁决**：**剥离全部微字节计费钩子（削减 ~80% 补丁体量），将 raw Snappy、receiver EOF drain、explicit rustls provider 和 `build_single_topic` 作为干净 PR 提交给 `streamnative/pulsar-rs`，并设 6 个月退场期限**；若上游拒绝合入且无需高级 exact-consumer 特性，用官方 `pulsar` + 外置帧长/并发限流替代。

---

#### D2. `dnp3`（`1.7.0` vs 上游 `1.8.0+`｜51,817 LOC｜44 改 + 5 增 = 24.7%）—— **最高危法律/许可证合规红线！**

- **【红线级法律风险】专有非商用源码被直接拷贝进 Apache-2.0 仓库**：
  - 根 [Cargo.toml#L101](../../../Cargo.toml#L101) 声明本项目为 **`Apache-2.0`** 开源许可证（公开仓 `github.com/shiyuecamus/ng-gateway`）。
  - 但 [third-party/dnp3/LICENSE.txt#L53-L73](../../../third-party/dnp3/LICENSE.txt#L53-L73) 明确规定：
    > *"Unless and until the parties enter into a subsequent agreement under Section 2.4 that provides to the contrary, **Developer shall not distribute or sublicense any portion of the Licensed Software. Developer may not publish or disseminate any benchmarking results of Licensed Software performance.** ... **For clarity, the Purpose excludes commercial use and use in production.**"*
  - [third-party/dnp3/PATCHES.md#L7](../../../third-party/dnp3/PATCHES.md#L7) 也承认 *"the license file is not an open-source grant"*。
  - **严重后果**：
    1. 将 5.18 万行 Step Function I/O 专有源码直接 vendoring 在公开 Git 仓库中构成潜在**未经授权的分发违约风险**（即使个人/公司购有商用部署许可，通常也禁止把修改后的专有源码公开发布在开源仓库中！）；
    2. 任何使用开源版 `ng-gateway` 的企业用户只要编译启用了 DNP3 驱动，就会瞬间陷入**生产环境无证商用侵权**；
    3. 许可证甚至禁止发布包含该库的性能基准测试结果，且禁止以其代码/测试为参考开发竞品！
- **技术改动剖析**（核自 [third-party/dnp3/PATCHES.md](../../../third-party/dnp3/PATCHES.md#L1-L26)）：
  - **真实工业现场价值**：修复 OpenDNP3 3.1.2 暴露的 Class 0 `Group50Var4` range 解析失败（[ranged.rs#L123-L185](../../../third-party/dnp3/src/app/gen/ranged.rs#L123-L185)）；保留 `PARAMETER_ERROR` IIN 与对象级状态关联；为 Select/Operate 增加独立授权与单次物理任务所有权（[control.rs#L1-L211](../../../third-party/dnp3/src/master/control.rs#L1-L211)）。
  - **不必要耦合**：强绑定了魔改的 `sfio-rustls-config` + `pkcs5` + `scrypt` 三连 fork！
- **上游调研 & 开源替代生态**：
  - Step Function I/O `dnp3` 已更新至 `1.8.0+`，依然为专有非开源许可（老 C++ `opendnp3` 已于 2022 EOL）。
  - 社区已出现真正的 MIT/Apache-2.0 开源纯 Rust 替代项目：**`opendnp3-rs`** / **`rusty-dnp3`**（`rusty-dnp3-master`），且 `ng-gateway` 自己已经高质量自研了 `ng-gateway-protocols/{iec104,iec61850,s7,mc,dlt645,cjt188}` 六大工业协议内核！
- **零妥协裁决（二选一，P0 立即决策）**：
  - **路线 A（开源合规彻底解法，推荐）**：立即将 `third-party/dnp3` 移出公开仓库，基于干净的 DNP3 IEEE 1815 标准文档（**注意：严禁参照 Step Function 源码，遵守洁净室原则**）评估采用 MIT/Apache-2.0 开源 crate（如 `rusty-dnp3` / `opendnp3-rs`）或在 `ng-gateway-protocols/dnp3` 自研纯开源 DNP3 Master 协议内核！
  - **路线 B（商业版闭源隔离）**：若确已签订允许修改与商业分发的书面协议，也必须将 `ng-gateway-southward/dnp3` 与 `third-party/dnp3` 彻底迁出公开 Apache-2.0 主仓至独立私有商业插件仓（利用网关现有动态插件架构加载），同时断开 `sfio-rustls-config`/`pkcs5`/`scrypt` 耦合，并跟进上游 `1.8.0+`！

---

#### D3–D4. EtherNet/IP（CIP）双 Fork：`rust-ethernet-ip` + `rust-ethernet-ip-protocol`（24,035 LOC）

> **客观认可**：在全部 29 个 fork 中，**这是唯一一对没有反向依赖 `ng-gateway-runtime`、没有污染全局基础库、且主要聚焦于真实工业 PLC（Allen-Bradley ControlLogix/CompactLogix）协议与控制安全痛点的 fork。**

1. **`rust-ethernet-ip-protocol`（`1.2.1` vs 上游 `1.2.1`｜1,986 LOC｜2 改 + 1 增 = 50.0%）**：
   - **真实协议修复**：
     - [src/cip/symbol.rs#L1-L149](../../../third-party/rust-ethernet-ip-protocol/src/cip/symbol.rs#L1-L149)：新增零拷贝借用式 `SymbolPage` 解析器，修复上游把 Symbol Object attribute 1/2 响应首字节误当 item-count 前缀的线协议解析缺陷，严格校验单调递增 instance ID；
     - [src/values.rs#L54-L200](../../../third-party/rust-ethernet-ip-protocol/src/values.rs#L54-L200)：新增显式 `TextEncoding` + 有界 `ValueCodec`，解决 PLC 非 UTF-8 字符串编码与无界长度风险。
2. **`rust-ethernet-ip`（`1.2.1` vs 上游 `1.2.1`｜22,049 LOC｜10 改 + 6 增 = 47.1%）**：
   - **真实控制安全修复**：[src/client/write.rs#L1-L160](../../../third-party/rust-ethernet-ip/src/client/write.rs#L1-L160)（`WritePlan::prepare` 单次控制写入、区分 `writer_entered` 杜绝盲目重放）、[src/client/operation.rs#L1-L160](../../../third-party/rust-ethernet-ip/src/client/operation.rs#L1-L160)（`IoAuthority` 绝对超时与取消注入，且设计得非常干净——通过 trait 注入而非反向依赖 `ng-gateway-runtime`！）、`controller.rs` / `qualified.rs` / `schema.rs` / `selection.rs`。
   - **可剥离的过度设计残留**：`WriteLimits::required_working_bytes`（[write.rs#L67-L79](../../../third-party/rust-ethernet-ip/src/client/write.rs#L67-L79) 用 `value_bytes * 8 + response_bytes * 4 + 8192 + size_of::<WritePlan>()` 拍脑袋估算内存）、`Operation::storage_bytes()`（[operation.rs#L71-L75](../../../third-party/rust-ethernet-ip/src/client/operation.rs#L71-L75)）。
- **上游调研 & 替代方案**：
  - 上游 [sergiogallegos/rust-ethernet-ip](https://github.com/sergiogallegos/rust-ethernet-ip) 处于活跃维护状态（最新 `1.2.1`）。业界另有 `rseip`（`0.3.1`，较老）与 C 绑定 `plctag`（引入 C 依赖且控制粒度不如纯 Rust）。
- **客观裁决**：**剥离微字节估算样板，向上游 `sergiogallegos/rust-ethernet-ip` 提交干净 PR（`SymbolPage`、`TextEncoding`、`WritePlan` 单次写入、绝对超时）并设 6 个月退场期限**；若上游因架构分歧不接受，则鉴于 `ng-gateway` 已有 6 个自研工业协议内核（`ng-gateway-protocols/{iec104,iec61850,s7,mc,dlt645,cjt188}`），不如将 CIP 显式报文与 Logix 符号读写直接精简吸收为自有 `ng-gateway-protocols/cip`（仅需 ~3,000 行干净代码），彻底告别跟追 `rust-ethernet-ip` 2.4 万行（含 C#/Python FFI 壳）的体外 fork！

---

## 五、总账清算：29 个 Fork 的真实工程代价

| 成本维度 | 量化现状 | 长期危害 |
|---|---|---|
| **体外代码膨胀** | **1,428,961 行 Rust（占全仓 61.3%）**，3,253 个文件，约 **128 MB** 源码入 Git | 代码检索（`rg`）、IDE `rust-analyzer` 索引、CI clone/diff 全面拖慢 |
| **构建与校验开销** | 10 个 OPC UA fork 直接列入 workspace members（含 71 万行 `core-namespace`）；`Cargo.lock` 双份编译 `http 0.2+1.4`、`h2 0.3+0.4`；另需维护 1,610 行 [vendor-provenance.json](../../../ng-gateway-xtask/verification/architecture/vendor-provenance.json) 和配套哈希门禁 | 每次改 `ng-gateway-runtime`，不仅重编首方 crate，还会触发 `actix-http`、`h2`、`sqlx-sqlite`、7 个 `async-opcua-*` 级联全量重编！ |
| **安全升级阻断** | `aws-lc-rs` 落后 2 个 minor（1.18.2 → 1.20.0）；`tokio` 落后 2 个 minor（1.53.3 → 1.55.1）；`actix-http` 落后 4 个 minor（3.20.1 → 3.24.0）；`h2` 停在死分支 0.3.27 被迫人肉移植 `RUSTSEC-2026-0258` | 遇到高危 CVE（如 BoringSSL/Tokio/h2 远程崩溃或加密绕过）无法 `cargo update` 分钟级修复，只能手工 rebase |
| **依赖分层溃败** | 11 个第三方 crate 反向依赖 `ng-gateway-runtime`/`pki`/`compression` | 上游合入率为 0%，一旦开始 fork 即锁死永久维护债务 |
| **法律合规风险** | 专有非商用 `dnp3`（5.18 万行）直接提交进 Apache-2.0 仓库 | 潜在开源协议冲突、再分发违约与下游用户商用合规雷区 |

---

## 六、合理保留清单（诚实评估）

经过逐包第一性原理审查：
- **永久保留：0 个**。没有任何一个基础设施或协议 fork 值得在缺乏退场路径的情况下永久维护。
- **短期有条件临时保留（最多 6 个，且必须先剥离 `ByteBudget` 反向依赖 + 提交上游 PR + 设定 6 个月硬性退场期限）**：
  1. `async-opcua-core` / `async-opcua-client` / `async-opcua-server`（基于上游 `0.20.1` 仅保留 <300 行的极薄工业互操作补丁：None 模式空 nonce、token 续期单位、外部端点 URL、绝对超时；待上游合入立即删除）
  2. `pulsar`（基于上游 `6.9.1` 仅保留 raw Snappy 块格式与精确单主题/EOF 排空补丁；待上游合入立即删除）
  3. `rust-ethernet-ip` / `rust-ethernet-ip-protocol`（仅保留 `SymbolPage`、`TextEncoding`、`WritePlan` 单次写补丁；若 6 个月内上游未合入，则精简为自有 `ng-gateway-protocols/cip` 后删除 fork）

---

## 七、分阶段去 Fork 收敛路线图（目标：29 → 0～3 个）

```mermaid
flowchart LR
    P0["Phase 0 (P0, 1~2周)<br/>安全与合规紧急止血<br/>29 → 24 个"]
    P1["Phase 1 (P1, 3~6周)<br/>拆除微字节入侵入侵 + 迁 Axum<br/>24 → 13 个"]
    P2["Phase 2 (P2, 4~8周)<br/>解散 OPC UA 平行宇宙迁 0.20.1<br/>13 → 6 个 (且均为薄补丁)"]
    P3["Phase 3 (P3, 持续 3~6月)<br/>协议补丁上游化 / 自研内核<br/>6 → 0~2 个"]

    P0 --> P1 --> P2 --> P3
```

### Phase 0：P0 安全与合规紧急止血（第 1～2 周｜消除 5 个最高危风险）
1. **拔除 `aws-lc-rs` fork（→ `1.20.0`）**：
   - 将 `async-opcua-crypto` 中的 `Basic128Rsa15`/`Basic256` 弱 RSA 隔离至独立 feature（使用纯 Rust `rsa` crate）或直接废弃；
   - 删除 `[patch.crates-io] aws-lc-rs` 与 `third-party/aws-lc-rs`，立即恢复全网关 TLS/JWT/PKI 密码库的安全自动更新能力。
2. **拔除 DNP3 私有密钥 3 连 fork（`sfio-rustls-config`、`pkcs5`、`scrypt`）**：
   - 改为由 `ng-gateway-pki` 统一构造 `Arc<rustls::ClientConfig>` 传入 DNP3，直接删除这 3 个目录和 `[patch.crates-io] pkcs5`。
3. **拆弹 `dnp3` 专有许可证合规危机**：
   - 立即按用户拍板结论执行：移出公开 Apache-2.0 仓库（迁至私有插件仓，或启动洁净室开源替代/自研 `ng-gateway-protocols/dnp3`）。
4. **立刻止血 `h2 0.3`**：
   - 在完全迁移至 Axum 前，先行在 `ng-gateway-web` 评估关闭 `actix-web` 的 `http2` feature（管理 API 通过 HTTP/1.1 或前置反代提供 H2），第一时间卸下 60 MB 的 `third-party/h2` 与 `RUSTSEC-2026-0258` 手动移植重担。

### Phase 1：砍掉第三方内部微字节计费 + 清理全部基础设施 Fork（第 3～6 周｜再删 11 个）
> **架构前提**：确立一条不可逾越的架构边界——**资源限额只做在进程/连接/消息边界（连接数 `Semaphore`、最大帧长/Body 限额、有界队列容量、SQLite `LIMIT`/PRAGMA、Linux cgroup memory.max），严禁把 `ByteBudget`/`ByteLease` 注入任何第三方库的内部容器、Slot、HashMap、Row 或编码器！**

1. **移除 `tokio` fork（→ `1.55.1`）**：在 `ng-gateway-runtime` 用固定线程数预建阻塞池 + 有界通道 `try_send` 替换全部 9 处 `PreparedBlockingTask`。
2. **移除 `triomphe` fork（→ crates.io 或 `std::sync::Arc`）**：删除 `ng-gateway-runtime/src/allocation/mod.rs` 里的 `Finalizer` 精确退额黑魔法。
3. **移除数据库 3 连 fork（`sea-orm`、`sqlx-sqlite`、`futures-intrusive`）**：将 `ng-gateway-repository` 4 处 `with_sqlite_connection` 迁回标准 SeaORM API，彻底删除三者本地副本并升级 `sqlx-sqlite 0.9.1`。
4. **移除 Web/HTTP/压缩 5 连 fork（`actix-http`、`actix-server`、`h2`、`http_02`、`flate2`）**：
   - **推荐**：直接将 `ng-gateway-web` 迁移至 **`axum 0.8 + hyper 1.x + tower-http + http 1.x + h2 0.4.21`**，一步统一全仓 HTTP 协议栈与 Tokio 多线程模型，彻底终结 `http 0.2`/`h2 0.3` 双版本分裂；
   - **备选**：留在 Actix，则删除全部 `ng-gateway-runtime`/`ng-gateway-compression` 反向依赖，升级上游 `actix-web 4.25` / `actix-http 3.24` / `actix-server 2.11` / `flate2 1.1.11`。
5. **移除 `jmespath` fork**：在 `ng-gateway-northward-codec` 配置校验期完成 AST 深度/复杂度静态限制，清理历史 `arbitrary_precision` 残留，回归上游 `jmespath 0.5.0` 或切换 `jmespath_community` / `jaq-core`。

### Phase 2：解散 95 万行 OPC UA 平行分叉宇宙（第 7～14 周｜再删 7 个，瘦身 3 个）
1. 整体升级 OPC UA 基线至官方 crates.io **`FreeOpcUa/async-opcua 0.20.1`**。
2. 彻底删除以下 **7 个 crate（直接削减 87.2 万行代码）**：`async-opcua-core-namespace`、`async-opcua-types`、`async-opcua-nodes`、`async-opcua-codegen`、`async-opcua-xml`、`async-opcua-macros`、`async-opcua-crypto`。
3. 对 `ng-gateway-southward/opcua` 和 `ng-gateway-northward/opcua-server` 移除所有 `DecodeScope`/`SharedDecoded`/`AdmittedClone` 调用，回归官方 `async-opcua` 公开类型。
4. 仅在必要时，在官方 `0.20.1` 之上以**极薄补丁（<300 行，零 `ng-gateway-*` 依赖）**临时承载 `async-opcua-core`/`client`/`server` 的 3 项真实工业/部署修复，并立即向 `FreeOpcUa/async-opcua` 提上游 PR，设定 **6 个月退场倒计时**。

### Phase 3：协议栈上游化与最终收口（第 15 周～6 个月｜6 → 0～2 个）
1. **`pulsar`**：剥离 80% 的微字节计费补丁，将 raw Snappy、exact-topic、receiver EOF drain 向上游 `streamnative/pulsar-rs` 提 PR；合入后删除 `third-party/pulsar`。
2. **`rust-ethernet-ip` + `rust-ethernet-ip-protocol`**：剥离 `working_bytes`/`storage_bytes` 样板，向 `sergiogallegos/rust-ethernet-ip` 提交 `SymbolPage`/`TextEncoding`/`WritePlan` PR；若 6 个月内上游未合入，则将精简后的 CIP 协议内核吸收为自有 `ng-gateway-protocols/cip`，删除两个外部 fork。
3. **建立硬性架构门禁（替换旧 `vendor-provenance.json` 膨胀式护城河）**：
   - 在 `ng-gateway-xtask` 中增设**禁止第三方 crate 反向依赖 `ng-gateway-*`** 的硬门禁；
   - 严禁对核心运行时（`tokio`）、密码学（`aws-lc-rs`/`rustls`/`ring`）、序列化与数据库基础库新增 `[patch.crates-io]`。

---

## 八、需要用户拍板的 6 个关键决策

1. **【P0 法律合规】`third-party/dnp3` 专有许可证处置路线**：
   - 项目是否确实拥有 Step Function I/O 允许**公开源码分发**的书面商用协议？若**没有**，请立即拍板：① 将 DNP3 拆出公开 Apache-2.0 主仓作为闭源商业插件，还是 ② 启动洁净室开源替代（评估 `rusty-dnp3`/`opendnp3-rs` 或自研 `ng-gateway-protocols/dnp3`）？
2. **【P0 安全策略】是否正式废弃 OPC UA 弱加密策略 `Basic128Rsa15`（1024-bit RSA + SHA-1）？**
   - 若彻底废弃，可零成本立刻切回官方 `aws-lc-rs 1.20.0`；若因老旧 PLC 必须兼容，是否同意将其隔离在可选 feature 的纯 Rust `rsa` crate 中，严禁再碰 `aws-lc-rs`？
3. **【P1 核心架构】是否正式废止“向第三方库内部注入 `ByteBudget`/`ByteLease` 微字节计费与库内 OOM 分配拒绝”的设计范式？**
   - 这是能否一次性删除 21+ 个 fork（>130 万行代码）的总开关！建议改以**边界限额（最大帧长/Body/队列/连接数/超时）+ 进程级 cgroup 内存保护**取代。
4. **【P1 Web 技术栈】`ng-gateway-web` 是否彻底从 Actix 4（`http 0.2` / `h2 0.3`）迁移至 `axum 0.8 + hyper 1.x + http 1.x + h2 0.4`？**
   - 迁移可直接消灭 5 个 Web/HTTP/压缩 fork 及锁文件双版本分裂；若暂不迁移，是否同意先在 `actix-web` 关闭 `http2` 以立即卸掉 60 MB 的 `h2 0.3` fork？
5. **【P2 OPC UA 路线】是否批准放弃魔改版 0.19 全家桶，整体迁回上游 `FreeOpcUa/async-opcua 0.20.1`？**
   - 需接受同步清理首方 OPC UA 驱动/服务端中对 `DecodeScope`/`SharedDecoded` 的调用，换取永久卸下 95 万行维护重担。
6. **【P3 协议自研边界】对于 `rust-ethernet-ip` 与 `pulsar`**：
   - 若上游 6 个月内不合并 PR，EtherNet/IP 是否像 S7/MC/IEC104 一样收编为精简自有协议内核 `ng-gateway-protocols/cip`？Pulsar 是否愿意接受标准上游 `pulsar` 能力边界（不再维护私有分叉）？
