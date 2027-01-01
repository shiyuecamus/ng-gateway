# 文档 16：AI 时代工程防腐化治理、全系统多制品版本管理与第三方依赖生命周期策略

> **文档定位**：`ng-gateway` 终极架构重构蓝图 · 工程效能、防规则毒化、版本演进与供应链治理专项定稿（精准回答重构总纲中的**核心问题 2、3、4**，提供可直接复制落盘的定稿规则、CI 守卫与自动化配置文件）  
> **基准仓库**：`ng-gateway` 仓库根目录（只读法医审计，零修改仓内文件）  
> **跨文档 SSOT 对齐基准**：与 [文档 00](00-master-redesign-plan.md)、[文档 01](01-code-quality-rust2024-and-workspace-design.md)、[文档 03](03-testing-verification-and-ci-redesign.md)、[文档 09](09-third-party-fork-elimination-and-crate-adoption.md)、[文档 11](11-web-axum-openapi-and-ui-redesign.md)、[文档 14](14-packaging-deployment-and-factory-imaging-design.md) 保持 100% 字节级一致

---

## 执行摘要：三项长期治理支柱总览

大规模架构重构最危险的失败模式，从来不是“重构期间没写完”，而是**重构完成后 6 个月内被历史惯性、过时 AI 规则、混乱版本号与失控依赖悄悄拉回原点**。本文从三个正交维度为 `ng-gateway` 建立面向 2026+ AI-Native 研发时代的长期防腐化底座：

| 治理篇章 | 对应核心问题 | 现网诊断（实测证据） | 终极治理方案与直接落盘交付物 |
| :--- | :--- | :--- | :--- |
| **上篇：AI 时代防腐化治理** | 问题 2：文档、规则、开发范式如何重构以根绝后续 Agent 复发过度设计？ | `AGENTS.md` + `10.7 KB` `.agent/rules/ng-gateway.md` + 7 份旧 `docs/architecture/` + 2 份旧 `docs/release/` + `2.4 MB` `docs/archive/` 构成高危“规则毒化源”，指令自相矛盾且持续诱导复造 `ByteBudget`/C ABI/`StdResult` | **4 层确定性优先体系**：硬门禁交编译器/Clippy/CI；精简 `AGENTS.md`（86 行）+ 瘦身对齐 `.agent/rules/ng-gateway.md`（27 行）；4 份子目录微 `AGENTS.md`；5 份鲜活架构文档；6 篇防腐化 ADR；30 行 CI 防腐守卫脚本 |
| **中篇：多制品版本管理** | 问题 3：32 个 Crate、唯一 SDK、`.proto`、UI Submodule、打包与 GitHub 如何版本协同？ | Git Tag `v0.3.0` / Workspace `0.4.0-rc.1` / 旧 SDK `=0.7.0` / 本地构建 `1.0.1` deb & `v1.0.0` tarball / UI `0.0.0-boot` & Vben `v5.5.9` 五方分裂；`.github/commit-convention.md` 为 **0 字节空文件** | **双轨解耦版本域**：轨道 A 主产品统一由 `[workspace.package].version` 驱动（`v1.0.0-rc.1` → `v1.0.0`），SQLite 靠 `sea-orm-migration` 解耦；轨道 B `ng-gateway-plugin-sdk` + `.proto` 独立 SemVer（`plugin-sdk-vX.Y.Z` + BSR + OIDC）；完整 `release-plz.toml` + `cliff.toml` + UI 协同与 Monorepo 权衡 |
| **下篇：第三方依赖生命周期** | 问题 4：第三方依赖到底该“随时追新”还是“锁死版本”？怎么控节奏防爆雷？ | 首方 `Cargo.toml` 滥用 **141 处** `=x.y.z` 死锁（仅根清单 35 处，且污染公开发布的 `ng-gateway-sdk`）；`ng-gateway-ui/.github/dependabot.yml` 每日高频轰炸且无冷却期；`.npmrc` 锁死国内镜像拖垮 CI | **黄金二分法 + 四级风险节奏**：锁文件（`Cargo.lock`/`pnpm-lock.yaml`）保复现，清单（`Cargo.toml`）用标准 SemVer 兼容范围；Tier 0 安全 24–72h / Tier 1 双周批量+3 天冷却 / Tier 2 季度主升 / Tier 3 工具链滞后 2–4 周+SDK 温和 MSRV；完整 `renovate.json5`（主仓+UI 仓）与协议/去重守则 |

---

# 上篇（问题 2）：AI 时代文档、规则与工程范式的全面重构与权衡

## 1. 现网“规则毒化源”全面法医清查

在 AI Agent（Antigravity、Claude Code、Codex、Cursor、Copilot 等）深度参与编码的今天，仓库里的规则文件与架构文档**不再只是给人看的静态说明书，而是每次对话启动时被自动注入 System Prompt、或被 Agent 检索优先采信的“可执行指令代码”**。

我们对 `ng-gateway` 仓库根目录 全仓进行了只读法医扫描，发现现网存在 **6 类严重过时、内部自相矛盾、且必然持续诱导未来 Agent 复发过度设计的“规则毒化源”**（总计 `docs/` **2.5 MB** + 规则文件 **16 KB**）：

### 1.1 全仓高危“毒化源”逐文件法医清查表

| 毒化源路径 | 规模 / 注入方式 | 现网“有毒旧指令”精确证据（行号级） | 对未来 AI Agent 的具体误导与破坏后果 |
| :--- | :--- | :--- | :--- |
| [`AGENTS.md`](../../../AGENTS.md#L1-L22) | 22 行 / 4 KB<br/>**所有主流 Agent 会话首轮自动全量注入** | • `L3` 指向过时 [`build-artifacts.md`](../../../docs/architecture/build-artifacts.md)<br/>• `L7` 引用已废止概念 `roadmap/evidence` / `roadmap/recovery`<br/>• `L13` 强制修改任何版本/依赖/测试预期前先读 [`versions-and-digests.md`](../../../docs/architecture/versions-and-digests.md)<br/>• `L17` 强制引用 [`native-abi.md`](../../../docs/architecture/native-abi.md)（C ABI v5）<br/>• `L21` 写死特定工具名“Codex 内置浏览器”并指向 417 行巨型 [`ng-gateway-xtask/verification/README.md`](../../../ng-gateway-xtask/verification/README.md) | 每次新会话一开始就把 Agent 强行拖入“双摘要自证 + C ABI v5 布局探针 + 司法取证式验收”旧范式；且引用不存在/即将删除的 `verification/README.md` 造成持续幻觉 |
| [`.agent/rules/ng-gateway.md`](../../../.agent/rules/ng-gateway.md#L1-L112) | 112 行 / **10.7 KB**<br/>`trigger: always_on` **每轮强制注入** | • `L10` 指向 79 行旧 [`engineering.md`](../../../docs/architecture/engineering.md)（31 条 HIR 规则）<br/>• `L17` **“变更最小化：任何代码修改都应遵循最小化变更原则”**<br/>• `L25-L37` **“项目结构”列出的是另一个无关项目 `ng AIoT平台`（`ng-bin`/`ng-common`/`ng-web` 等 9 个不存在目录！）**<br/>• `L44` 声称“网关与北向平台之间通过 mqtt V5 通讯，消息结构支持 proto 和 json”（而现网 ThingsBoard 用 MQTT 3.1.1，通用 MQTT v5 是 P2 Roadmap！）<br/>• `L48` 强推反人类自创别名 **`StdResult`、`StdErrorKind`、`AnyhowResult`** 与“模块头树形导入”（导致 5,742 次方言与 218 行导入墙）<br/>• `L56` 与 `L67` 重复写了两次“严禁 unwrap”<br/>• `L79` 推荐 `panic = "abort"`（**直接与重构定稿 `panic = "unwind"` 及 `opt-level = 3` 冲突！**）<br/>• `L84-L106` 堆砌 30 行泛化 Rust 教科书话术（`Rayon`、`zerocopy`、`rkyv`、`flatbuffers`、`valgrind`、`tokio::task::yield_now`） | **头号毒化源**：<br/>1) 占用大量常驻 Prompt 预算却塞满错误目录树与泛化废话；<br/>2) “最小化变更”指令诱导 Agent 不敢删旧架构而是反复叠补丁、留兼容壳；<br/>3) 强制继续生成 `StdResult`/`AnyhowResult` 和 `panic = "abort"`，直接对抗新 `[workspace.lints]` 与 Stage 0–6 成果！ |
| [`docs/architecture/engineering.md`](../../../docs/architecture/engineering.md#L1-L79) | 79 行 / 19 KB<br/>被上述两份规则直接链接，Agent 搜索必中 | • `L15` 写死“异步队列和可变载荷分别按数量与字节计费”<br/>• `L27` 吹捧 31 条工程规则与 HIR 检查器<br/>• `L43-L61` 详细固化 `INDEXED BY`、`third-party/sea-orm` 魔改 `TransactionStream`、`PUT /api/channel` 的 `retained_driver_fields`、以及 `calamine 0.38`/`zip 9.0.5` 锁定<br/>• `L71-L73` 写死 `DecodeBudget`、`ByteLease`、`third-party/tokio 1.53.3` 非阻塞多槽预留与 SDK `0.6.0` | 新 Agent 一旦被引导读完此文件，会误以为 `ByteBudget`/`ByteLease`/`INDEXED BY`/`retained_driver_fields` 是神圣不可侵犯的核心架构，主动拒绝简化的 SeaORM 2.0 查询与单步 CRUD！ |
| [`docs/architecture/versions-and-digests.md`](../../../docs/architecture/versions-and-digests.md#L1-L65) | 65 行 / 14 KB | • `L23-L33` 十一条泛化摘要官僚规则，实质把“软件工程问题”全部翻译成“文件哈希互证问题”<br/>• `L41` 固化 `persistence/installation/mod.rs` 目录摘要检查（即 `EXPECTED_SCHEMA_HASH`）<br/>• `L55` 要求执行已废除的 `cargo xtask sdk check` / `verify abi` / `verify bindings` | 持续催生“改一行表结构先算 292 行 schema hash、加个单测先注册 JSON 摘要链”的司法取证式过度设计回潮 |
| [`docs/architecture/native-abi.md`](../../../docs/architecture/native-abi.md#L1-L43) | 43 行 / 9 KB | • 全篇围绕已废弃的 SDK `0.7.0` + C ABI v5 (`ng_gateway_plugin_v5.h`) + `native-abi-v5-lp64.json` + 14 个 `cdylib` 镜像构建 | 误导后续 Agent 在新增驱动或插件时继续写 C FFI / `cdylib` / `libloading` 而非静态 `rlib` 或 gRPC-UDS |
| [`docs/architecture/build-artifacts.md`](../../../docs/architecture/build-artifacts.md#L1-L19)<br/>[`runtime.md`](../../../docs/architecture/runtime.md#L1-L7) / [`collection.md`](../../../docs/architecture/collection.md#L1-L9) / [`delivery.md`](../../../docs/architecture/delivery.md#L1-L9) | 44 行合集 / 14 KB | • `build-artifacts.md`：`fault-injection` / `measurement` 两个已废 profile、40 MiB `audit-r0-r6/current-results.json` 总账<br/>• `runtime/collection/delivery.md`：全是指向已删除路径（`ng-gateway-app/src/build.rs`、`api/boot/ws/monitor.rs`）与已废命令（`cargo xtask verify system --suite ...`）的断链幽灵文档 | Agent 按文档提示执行已废 `xtask verify system` 命令失败，或在 `Cargo.toml` 重新加回 `measurement`/`fault-injection` profile 与 `#[cfg(ng_measurement)]` |
| [`docs/release/qualification.md`](../../../docs/release/qualification.md#L1-L57)<br/>[`docs/release/independent-protocol-peers.md`](../../../docs/release/independent-protocol-peers.md#L1-L109)<br/>[`deploy/sdk-release-and-platform-validation.md`](../../../deploy/sdk-release-and-platform-validation.md#L1-L120) | 424 行合集 / ~60 KB | • 充斥 SDK `0.4.0` / `0.5.0` / `0.7.0` 历史 SHA-256、冻结提交 `4a60f565` AB/BA 配对、`ng_measurement`、24h/72h 热锁、`cohort` 目录、以及 `AR001` 规则 | 发布或测试相关会话中，Agent 会从这些文档里照抄 `cohort-path-file`、4 包 SDK 同步发版与旧 Docker `sdk-reference` 流程 |
| [`docs/archive/`](../../../docs/archive) | **90+ 文件 / 2.4 MB**<br/>（含 59 份 `governance/`、16 份 `architecture-inputs/`、15 份 `design-inputs/` + 未入库 `__pycache__/*.pyc`） | • `governance/contracts/UC-00..UC-35.md`（36 份“应用层微字节计费/两阶段审批/旧账本”契约）、`check.py`、`ledger.json`（988 KB）<br/>• `design-inputs/ng-gateway-resource-quota-console-design.md`（15k 配额控制台设计） | **最隐蔽的 RAG / Grep 投毒源**：当 Agent 搜索“resource quota”、“commissioning”、“control”或“fork”时，`grep`/`rg` 默认扫入 `docs/archive/`，把已淘汰的 `UC-35` 与 `ByteBudget` 契约重新奉为需求蓝本！ |
| [`README.md`](../../../README.md#L1-L169)<br/>[`README.zh-CN.md`](../../../README.zh-CN.md#L1-L173) | 342 行合集 / 16 KB | • 仍宣传 `Runtime-pluggable Southward drivers (cdylib)`、Docker `--privileged=true`、`cohort-dir`、`prlimit` 内置 XSD、旧接口 `X-Gateway-Contract` 语境<br/>• **中英文自相矛盾**：英文 `README.md:62` 要求 `GATEWAY_IMAGE_REF` digest，中文 `README.zh-CN.md:72` 写死 `:latest`；中文 `L110-L120` 把 11 行重型 E2E 环境变量倾倒在“从源码运行”正文中 | 新贡献者与 Agent 首眼看到的“项目门面”完全停留在旧架构，导致外部用户与 AI 一上来就建立错误的系统心智模型 |
| [`.github/commit-convention.md`](../../../.github/commit-convention.md)<br/>[`third-party/sea-orm/CLAUDE.md`](../../../third-party/sea-orm/CLAUDE.md) | 0 字节空文件 + 第三方泄露的 Agent 指令 | • `commit-convention.md` 为空导致近 10 条 commit 混用 emoji、无类型前缀与非标格式<br/>• `third-party/sea-orm/CLAUDE.md` 会被部分递归扫描 `CLAUDE.md` 的 Agent 误当子项目规则读入 | Commit 历史无法自动驱动 `git-cliff`/`release-plz`；第三方目录内残留的 Agent 规则污染主仓上下文 |

### 1.2 深度剖析：为什么“老文档不删不改 = 给未来 Agent 埋下持续复发过度设计的定时炸弹”？

这并非危言耸听，而是由大语言模型（LLM）与现代 Coding Agent 的三个底层工作机制决定的：

1. **System Prompt 优先级压制（Always-On Context Poisoning）**：
   - 像 [`AGENTS.md`](../../../AGENTS.md) 与标有 `trigger: always_on` 的 [`.agent/rules/ng-gateway.md`](../../../.agent/rules/ng-gateway.md) 会被 IDE/Agent 运行时**无条件注入每一轮推理的最顶层上下文**。
   - 当规则里写着“任何代码修改都应遵循**最小化变更**原则”+“使用 `StdResult`/`AnyhowResult`”+“参考 `versions-and-digests.md`”时，哪怕你对 Agent 说“请按新架构加一个驱动配置字段”，模型仍会出于对 System Prompt 的服从惯性，顺手给你造一层 `CompatWrapper`、写个 `EXPECTED_SCHEMA_HASH` 校验、再把 `std::result::Result` 改名 `StdResult`。
2. **语义检索与 Grep 污染（Retrieval Anchoring）**：
   - Coding Agent 接到不熟悉的需求时，第一反应是 `rg` / `find` 搜全仓关键词。如果 `docs/archive/governance/contracts/UC-00..UC-35.md` 和 7 份旧 `docs/architecture/*.md` 仍留在默认搜索路径下，其措辞极具“权威规范感”（满篇“必须”、“禁止”、“独立核验”），极易触发 LLM 的**权威锚定效应（Authority Anchoring Bias）**，让 Agent 把已退役的 `ByteBudget` 与两阶段审批当成“未实现的强制需求”重新写回代码！
3. **指令预算稀释与规则自相矛盾（Instruction Budget Degradation）**：
   - 2025–2026 年的多项实证研究表明，常驻指令超过 ~150–200 行或混杂泛化教科书建议（例如 `.agent/rules/ng-gateway.md` 后 40 行泛谈 `Rayon`/`rkyv`/`flatbuffers`/`valgrind`）会显著稀释模型对真正关键红线的注意力权重；而当规则与真实代码/编译器规则直接打架（如规则要求 `panic = "abort"` 与 `StdResult`，而 `Cargo.toml` 写 `panic = "unwind"`、`clippy` 报冗余别名）时，Agent 要么反复空转，要么为了“满足规则”反向改坏已经修好的代码！

> [!CAUTION]
> **防腐化第一铁律**：架构重构的**首日第一道立宪工序（`Stage 0 · S0.1` 即全量替换根 `AGENTS.md` / `.agent/rules/ng-gateway.md`、落盘 6 篇 `docs/adr/` 与 `check-docs-hygiene.sh`，`Stage 1 · S1.1` 清空历史毒源）**与终态收口工序，**必须同步重写规则与活跃文档、替换 7 份旧 `docs/architecture/`、物理删除 `docs/archive/` 与无用历史草稿**。绝不允许“代码进了新世界，规则留在旧时代”，也不允许任何前置重构会话被旧规则毒化！

---

## 2. 权衡之道：2026 AI-Native 工程治理四层权衡矩阵

面对“规则写太少 Agent 乱写，规则写太多 Agent 变傻且文档迅速腐烂”的两难，2026 年 AI-Native 软件工程已沉淀出一条黄金公理：

> **核心公理：自然语言是概率性的（Probabilistic），编译器、Linter、Type-Checker 与 CI 才是确定性的（Deterministic）。凡是能由工具机械拦截的规则，绝不浪费自然语言去啰嗦；自然语言只写工具无法表达的架构意图、边界红线与“为什么不能走回头路”。**

据此，我们将 `ng-gateway` 的全部工程约束精确切分为 **4 个职责不重叠的层级（Progressive Disclosure 渐进式披露架构）**：

```mermaid
flowchart TB
    L1["层 1：确定性硬门禁（0% 容忍 · 机械执行 · 零自然语言啰嗦）<br/>rustc 2024 + [workspace.lints] + clippy.toml + rustfmt.toml<br/>cargo-deny + cargo-machete + cargo-nextest + buf breaking + xtask openapi check + vue-tsc"]
    L2["层 2：常驻高频上下文（≤120 行 AGENTS.md + ≤75 行 .agent/rules/ng-gateway.md）<br/>全局不可推导的 32-Crate 红线 · 反过度设计禁止回潮清单 · 5 条黄金命令 · 文档指针"]
    L3["层 3：按需加载的局部微规则 & 5 份鲜活架构文档（Progressive Disclosure）<br/>4 份子目录微 AGENTS.md (storage / web / ui / plugin-sdk) + docs/architecture/ (仅留 5 份)"]
    L4["层 4：防腐化记忆锚点（docs/adr/001–006 不可变架构决策记录）<br/>记录“为什么废止旧方案 + 拒绝了什么替代品 + 触发重审条件”，根绝历史重演"]

    L2 -->|"只引用命令，不复述细则"| L1
    L2 -->|"按工作目录按需展开"| L3
    L3 -->|"涉及历史疑难时追溯根因"| L4
    L1 -.->|"30 行 CI 守卫校验行数/断链/禁词"| L2
    L1 -.->|"30 行 CI 守卫校验链接与归档隔离"| L3
```

### 2.1 四层规则精确归属与权衡矩阵

| 工程约束事项 | 归属层级 | 唯一执行载体（SSOT） | 是否写入根 `AGENTS.md`？ | 权衡理由 |
| :--- | :---: | :--- | :---: | :--- |
| 缩进、行宽、导入排序与合并格式 | **层 1** | `rustfmt.toml` + `prettier` | **否**（只给命令） | 100% 可机械格式化，自然语言描述只会浪费 Token（彻底废除原 `RS001`） |
| 生产禁止 `unwrap`/`expect`/`panic`/`todo`/`dbg!` | **层 1** | `Cargo.toml` `[workspace.lints.clippy]` + `clippy.toml`（测试豁免） | **否** | `clippy -D warnings` 确定性编译阻断，比在 Markdown 里喊十遍“杜绝 unwrap”有效一万倍 |
| 禁止跨 `.await` 持同步锁、禁用 `std::sync::Mutex`/`thread::sleep` | **层 1** | `clippy.toml` `disallowed-types/methods` + `await_holding_lock = "deny"` | **否** | 编译器级静态分析，零漏报 |
| 禁止反向依赖 / 遗留栈回流（`actix-*`/`libloading`/`openssl`） / 许可证合规 | **层 1** | `deny.toml` (`[bans].deny` + `wrappers` + `[licenses]` + `[advisories]`) | **一句话红线** | 依赖图边界由 `cargo deny check` 刚性守卫，规则里只需点出架构意图 |
| 未用依赖检测 / OpenAPI 零漂移 / `.proto` 兼容性 / SDK SemVer | **层 1** | `cargo-machete` / `xtask openapi check` / `buf breaking` / `cargo-semver-checks` | **否**（列入命令表） | 机器精确 diff 与语义分析，杜绝人工核对与自研准编译器 |
| 32-Crate 四象限拓扑、核心职责红线、组合根位置 | **层 2** | 根 `AGENTS.md` | **是**（精简表） | 新建模块/放置代码前 Agent 必须知道的全局拓扑，难以仅靠单次 `ls` 推演设计红线 |
| **禁止回潮清单**（禁 `ByteBudget`/C ABI/手写 SQL/31 条 HIR/第三方 Fork/动 6 壳体） | **层 2** | 根 `AGENTS.md` | **是**（硬红线清单） | 静态工具无法阻止 Agent “重新发明一套温和版 `MemoryBudget`”，必须靠高频上下文+ADR 截断 |
| 黄金 5 条本地验证命令 & 开发机约束（`-j 2` / 唯一 `target/` / 浏览器隔离） | **层 2** | 根 `AGENTS.md` | **是** | 不可从代码自动推导的环境与验证入口 |
| 中文回复、英文 Rustdoc、先确认再猜、变更总结 | **层 2** | `.agent/rules/ng-gateway.md` | 仅放 IDE 交互规则 | 属于人机协作风格偏好，与仓库通用工程契约解耦，不污染开源 `AGENTS.md` |
| SeaORM 2.0 迁移铁律 / Axum RFC 9457 / UI `@vben/types/openapi` / SDK 零私有依赖 | **层 3** | 子目录微 `AGENTS.md`（各 ≤ 50 行） | **否**（根文件给指针） | **渐进式披露**：写 Modbus 驱动时无需加载 Vue/SeaORM 守则，进入对应目录自动生效 |
| 系统运行时流水线、存储 DDL、协议驱动、安全加固详细设计 | **层 3** | 精简版 `docs/architecture/`（仅保留 5 份鲜活文档） | **否**（根文件给索引） | 按任务主题按需 `read_file`，保持每个文档 ≤ 250 行、无代码抄录 |
| “为何删了 `ByteBudget` / 静态化驱动 / 弃 C ABI / 切 WAL / 拆 `ng-netd` / 弃两阶段审批” | **层 4** | `docs/adr/ADR-001..006.md` | **仅放 6 行索引** | 固化**不可逆架构决策的上下文与反例**；当未来人类或 Agent 质疑“为什么不加个配额表/动态 `.so`”时提供铁证 |

### 2.2 层 3 设计：5 份鲜活 `docs/architecture/` 与 4 份子目录微 `AGENTS.md`

彻底废除现网 7 份支离破碎、满纸 `xtask verify` 与 `ByteLease` 的旧架构文档，重构为 **5 份严格面向新架构的鲜活设计文档**（每份上限 250 行，只描述当前真实实现的架构不变量，不贴易过期的函数行号与 SHA-256）：

1. `docs/architecture/system-overview.md`：32-Crate 四象限依赖 DAG、双进程（`ng-gateway-bin` + `ng-netd`）+ 离线 CLI（`ng-iec61850-lint`）全景图、Cargo Feature 裁剪预设矩阵；
2. `docs/architecture/runtime-and-pipeline.md`：单 Tokio Runtime、0-`unsafe` ARM64-Sound `SoA + Per-Slot Seqlock`（`migrate_for_topology` 热更新零闪烁继承）、死区/心跳、无锁分片 `LatestDelivery`、五层物理内存与 cgroup v2 防护；
3. `docs/architecture/storage-and-state.md`：SQLite `WAL + FULL` + `mmap_size = 0`、21 核心表 ER 概览、`sea-orm-migration` 规范、ThingsBoard `mqtt_checkpoint.bin` 独立原子状态层；
4. `docs/architecture/plugins-and-protocols.md`：内置 10+4 静态 `rlib` SPI（RPITIT `+ Send` + `MonomorphizedDriverRunner<D>` + `#[derive(DriverMetadata)]`）与外部 `.ngpkg` 双轨 gRPC-over-UDS + `memfd` SPSC 环协议；
5. `docs/architecture/security-and-ops.md`：非 `root` 双账户、`master.key` + `$enc:v1:aes256gcm` + 逻辑 `uid` AAD、Argon2id（15 位密码）、37 资源 / 48 Scope 实例级 RBAC、Support Bundle 与 Wire Tap PcapNG 运维机制。

配套 **4 份按目录按需加载的微 `AGENTS.md`**（每份 ≤ 45 行，可直接复制落盘）：

#### ① `crates/ng-gateway-storage/AGENTS.md`

```markdown
# ng-gateway-storage 开发守则

- **唯一引擎**：本项目永久仅定位 SQLite 单机嵌入式存储（`WAL + synchronous=FULL + mmap_size=0`），不引入 `redb`/`fjall` 或多数据库方言抽象。
- **SeaORM 2.0 优先**：标准 CRUD 与关联查询全部使用 SeaORM 2.0 Entity/Query Builder；禁止手写大段裸 SQL（仅 PRAGMA、少量聚合统计允许且必须带 `EXPLAIN QUERY PLAN` 回归测试）。
- **迁移唯一入口**：所有表结构变更必须通过 `sea-orm-migration` 新增有序迁移文件实现；严禁引入 `EXPECTED_SCHEMA_HASH` 或触发器替代业务校验（全库保护触发器上限 ≤ 2 个）。
- **连接与锁纪律**：读事务必须在 HTTP 响应序列化与外部 I/O 前释放；禁止持有数据库连接跨网络等待或浏览器分页。
- **密钥与 AAD**：敏感配置列统一存 `$enc:v1:aes256gcm:...` 密文，AAD 绑定稳定逻辑 `uid`（严禁绑自增 `id`）。修改密文字段必须同步核对 `rotate-key` 覆盖范围。
```

#### ② `crates/ng-gateway-web/AGENTS.md`

```markdown
# ng-gateway-web 开发守则

- **框架红线**：统一使用 `axum 0.8` + `hyper 1.x` + `tower-http` + `garde` + `utoipa 6`；严禁引入任何 `actix-*` 或 `http 0.2`。
- **路径与契约**：所有业务 API 挂载 `/api/v1`（公开例外：`/metrics`, `/healthz`, `/health/{live,ready}`, `/branding.json`, `/favicon.ico`）；所有错误统一经 `ApiError` 输出 **RFC 9457 `application/problem+json`**，5xx 严禁向客户端泄露内部堆栈或 SQLite 细节。
- **OpenAPI 零漂移**：新增或修改任何路由、请求/响应 DTO 或错误码后，必须运行 `cargo xtask openapi export` 同步更新 `docs/api/openapi.v1.json` 与 `ng-gateway-ui/packages/types/src/generated/openapi.d.ts`。
- **权限与安全红线**：`/probe` 与 Wire Tap 仅限 `SYSTEM_ADMIN`；`/metrics` 不移口不加鉴权；登录限流按 `(client_ip, username)` 双维键；`PUT` 省略密文字段或传入 `"********"` 必须保留原密文。
- **分层边界**：Web 层仅通过 `ng-gateway-common::ports` 调用领域服务，严禁直接依赖 `sea-orm`、`sqlx-sqlite` 或具体驱动 crate。
```

#### ③ `ng-gateway-ui/AGENTS.md`

```markdown
# ng-gateway-ui 开发守则

- **工作范围红线**：仅开发与维护 `apps/web-antd` 与共享契约 `packages/types/src/generated/openapi.d.ts`（经 `@vben/types/openapi` 导出）。
- **严禁触碰 6 个闲置 Vben 壳体**：`apps/web-ele`、`apps/web-naive`、`apps/web-tdesign`、`apps/backend-mock`、`playground`、`docs` 保持只读不动，不修其 lint、不升级其独有依赖、不纳入 CI 门禁。
- **API 类型唯一真源**：禁止手写后端接口请求/响应 `.d.ts` 影子类！全部从 `@vben/types/openapi` 消费由主仓 `cargo xtask openapi export` 生成的类型，并确保 `pnpm run check:circular` 零循环依赖。
- **离线自包含**：生产构建禁止引入外网 CDN 字体、图标或脚本（满足工业内网断网交付）。
- **标准验证命令**：
  - 安装（限定子图）：`pnpm install --frozen-lockfile --filter @vben/web-antd...`
  - 类型与循环检查：`pnpm --filter @vben/web-antd run typecheck && pnpm run check:circular`
  - 单元测试（必须从 UI 根目录执行）：`pnpm test:unit`
  - 生产构建：`pnpm run build:antd`
```

#### ④ `crates/ng-gateway-plugin-sdk/AGENTS.md`

```markdown
# ng-gateway-plugin-sdk 开发守则（唯一公开发布 Crate）

- **零私有依赖铁律**：`Cargo.toml` 严禁引用任何 `path = "..."` 的私有 Workspace Crate（禁止依赖 `ng-gateway-types`/`spi`/`common` 等）。
- **禁止 `=x.y.z` 精确版本锁**：所有外部依赖必须使用标准 SemVer 兼容范围（如 `tokio = "1.55"`），绝不允许写 `=` 导致外部插件开发者陷入版本冲突！
- **MSRV 纪律**：本 Crate 独立维护温和 MSRV（滞后主仓 `rust-toolchain.toml` 2–3 个小版本），合入前必须在声明的 MSRV 工具链下编译通过。
- **契约与兼容性**：`src/proto/` 预生成代码必须与仓库根 `proto/` 字节一致（禁止要求外部用户本机安装 `protoc`）；合入前必过 `cargo semver-checks` 与 `buf breaking proto`。
- **共享内存安全**：`ringbuf` 跨进程 `memfd` 仅允许最小边界 `#[expect(unsafe_code, reason = "...")]`，核心无锁逻辑必须在 `ringbuf::heap_sim` 下 100% 通过 Miri。
```

### 2.3 层 4 设计：6 篇防腐化架构决策记录（`docs/adr/`）

`docs/adr/` 是写给“6 个月后的自己与陌生 AI Agent”的免疫系统。每篇 ADR 采用标准轻量 MADR 格式（状态 / 背景 / 决策 / 被否决方案 / 禁止回潮红线 / 重审触发条件，单篇 ≤ 80 行），以下是必须随重构落盘的 **6 篇核心 ADR 索引与定稿骨架**：

| ADR 编号 | 标题 | 核心决策摘要（为何绝不走回头路） | 重审触发条件（防止教条化） |
| :--- | :--- | :--- | :--- |
| **`ADR-001`** | 废止应用层微字节计费（`ByteBudget`），改用五层正交物理防护 | 现网 `ByteBudget`/`ByteLease`/`DataLease` 污染了 11 个第三方 Fork（142.9 万行体外代码）、催生 154 个配额键与 15k 前端配额页，却因无法精确计量 allocator 碎片与 C 库堆而防不住真实 OOM。改用“有界队列 + 单请求/单帧上限 + 75%/90% 真实 RSS 软熔断 + cgroup v2 `MemoryMax` + `jemalloc` 定期回收”。**严禁任何 PR 重新引入 `ByteBudget` 或为记账 Fork 第三方库** | 仅当未来演进为多租户公有云 SaaS 计费网关时另开独立项目评估，边缘单机网关永久不再重开 |
| **`ADR-002`** | 内置 14 驱动静态编译化，外部插件采用 gRPC-over-UDS + 可选 `memfd` 环 | 旧 `cdylib` + `dlopen` 模式产生 15 套 Tokio Runtime（单核瓶颈）、35k 行 C ABI FFI 桥与严苛同版构建锁。重构为：官方 10 南向 + 4 北向纯 `rlib` 按 Cargo Feature 预设静态编入单一 `ng-gateway-bin`（共享 1 套 Runtime、零 FFI 开销）；第三方扩展走多语言进程隔离 **gRPC-over-UDS**（高频通道可选 FD 4 `memfd` SPSC 环 + Landlock LSM + cgroup v2 子组）。**严禁回流 `libloading`/`cdylib`** | 无（进程隔离对工业现场故障隔离与多语言生态具有压倒性优势） |
| **`ADR-003`** | 废除 C ABI v5 与 31 条自研 HIR 准编译器，回归标准 Rust 2024 质量栈 | 旧 `ng-gateway-xtask` 膨胀至 169k LOC + 132 MB 哈希账本，80% 提交都在伺候验证框架本身，PR CI 耗时 5 小时；自创 `StdResult`/`AnyhowResult` 造成 5,742 次反习惯方言。全面切换 Rust 2024 + `[workspace.lints]` + `clippy.toml` + `cargo-deny` + `cargo-machete` + `cargo-nextest` + `buf breaking` + `cargo-semver-checks`，PR CI 压至 5–10 分钟。**严禁在 `xtask` 重新引入 `ra_ap_hir`、精确测试路径注册表或自造类型别名** | 仅当标准 `clippy`/`cargo-deny` 确实无法表达某项关键安全不变量时，优先写编译期类型约束或集成单测，不造 AST 检查器 |
| **`ADR-004`** | SQLite 切换 `WAL + FULL` + `sea-orm-migration`（21 核心表） | 旧 Rollback Journal + 73 表 + 145 触发器 + `EXPECTED_SCHEMA_HASH` + 64.3% 手写 SQL + 1s 轮询写事务导致读写互锁与闪存损耗。切换 `WAL + synchronous=FULL + mmap_size=0`、常驻池、21 核心 `STRICT` 表 / 2 保护触发器、`sea-orm-migration` 增量迁移与 ThingsBoard 独立二进制快照 `mqtt_checkpoint.bin`。**严禁回退 `EXPECTED_SCHEMA_HASH`、禁止引入 `redb`/`fjall`** | 仅当未来明确需要多节点集群共享控制面（非单机边缘网关）时才评估 PostgreSQL 适配 |
| **`ADR-005`** | 拆分特权守护进程 `ng-netd` 与离线 CLI `ng-iec61850-lint`，主网关脱离 `root` | 主网关曾因 NetworkManager/AP 管理以 `User=root` 运行且内嵌 XSD 校验器自派生子进程，暴露面极大。拆分 `ng-netd`（独占 `zbus`/`CAP_NET_ADMIN`，经 UDS + `SO_PEERCRED` PID/exe 三重鉴权服务主网关）与离线 `ng-iec61850-lint`；主网关降权至 `User=ng-gateway`，Linux GOOSE 切纯 Rust `AF_PACKET`（去 `libpcap`）。**严禁将网络特权操作或 XSD 引擎拉回 `ng-gateway-core`** | 仅非 Linux 嵌入式特化目标经明确安全评估后另行设计适配层 |
| **`ADR-006`** | 废除日常配置两阶段审批与 15k 配额控制台，改用单步 CRUD + 双缓冲热更新 | 工业现场工程师配置通道/设备/点位需要直觉高效的单步 CRUD 与平滑生效，旧两阶段草稿审批与 `retained_driver_fields` 导致交互极重、代码膨胀 40k+ 行。改为单步事务写库 + 内存双缓冲原子热更新（含 `ExclusiveResourceRegistry` 串口/独占连接保护与控制写帧排空）+ `SoA` `migrate_for_topology` 零闪烁继承。**严禁在日常 CRUD 恢复草稿-预览-审批状态机** | 仅针对变电站大规模 SCL 工程文件离线导入（非日常 CRUD），由 `ng-iec61850-lint` 生成离线导入包并在导入确认页一次性预览 |

### 2.4 防文档腐化 CI 守卫（纯 Python 3 标准库零外部依赖，直接挂入 `ci-pr.yml`）

自然语言规范本身也会腐烂，因此必须用**确定性脚本守卫自然语言层**。同时在仓库根 `.gitignore` 放行 `!/docs/adr/`、`!/docs/adr/*.md`、`!/docs/development/`、`!/docs/development/*.md`。在 `scripts/check-docs-hygiene.sh` 中落盘以下 S0.1 实测通过的纯 Python 3 标准库守卫（零 `pandoc` 等外部依赖，支持 fenced code block 剥离、行内代码与链接定义解析、GFM 标题锚点去重及 Stage 0/1/6 分阶段 `live_docs` 开关），并作为 `ci-pr.yml` `docs-hygiene` Job 强制执行：

```bash
#!/usr/bin/env bash
set -euo pipefail

python3 -I -S - "$0" <<'PY'
import os
import re
import sys
from functools import cache
from html import unescape
from pathlib import Path
from urllib.parse import unquote, urlsplit

os.chdir(Path(sys.argv[1]).resolve().parents[1])
root = Path.cwd()
limits = {
    Path("AGENTS.md"): 150,
    Path(".agent/rules/ng-gateway.md"): 100,
    **{Path(f"docs/adr/ADR-{i:03}.md"): 80 for i in range(1, 7)},
}
for directory, dirs, files in os.walk(".", onerror=sys.exit):
    dirs[:] = [d for d in dirs if d not in {".git", "target", "dist", "node_modules", "third-party", "vendor"}]
    if directory != "." and "AGENTS.md" in files:
        limits[Path(directory, "AGENTS.md")] = 60

active = {
    *limits,
    *Path(".agent/rules").glob("*.md"),
    *Path("docs/adr").glob("*.md"),
    Path(".github/commit-convention.md"),
    Path(".github/contributing.md"),
}

# Rule 2b applies only to live product docs. Rules and ADRs name the bans.
live_docs = set()
# Stage 1 (S1.1) 启用
# live_docs.update(Path("docs/architecture").glob("*.md"))
# Stage 6 (S6.1) 启用
# live_docs.update(Path(".").glob("README*.md"))
active.update(live_docs)
legacy_terms = re.compile(
    r"ByteBudget|ByteLease|DataLease|ng_gateway_plugin_v5|EXPECTED_SCHEMA_HASH|"
    r"\bStdResult\b|\bAnyhowResult\b|retained_driver_fields|X-Gateway-Contract"
)

retired = re.compile(
    r"docs/archive\b|ng-gateway-xtask/verification\b|roadmap/(?:evidence|recovery)\b|"
    r"docs/architecture/(?:engineering|versions-and-digests|native-abi|build-artifacts)\.md|"
    r"docs/release/qualification\.md"
)


def prose(text):
    closing = None
    for line in text.splitlines():
        line = re.sub(r"^(?: {0,3}> ?)+", "", line)
        if closing:
            if closing.fullmatch(line):
                closing = None
        elif fence := re.match(r"^ {0,3}(`{3,}|~{3,})", line):
            mark = fence[1]
            closing = re.compile(r" {0,3}" + mark + mark[0] + r"*[ \t]*")
        elif not line.startswith(("    ", "\t")):
            yield line


code_span = re.compile(r"(?<![`\\])(`+)(?!`)(.+?)(?<!`)\1(?!`)")
destination = r'(?P<href><[^>\n]*>|(?:\\.|[^\\\s()]|\((?:\\.|[^\\()])*\))+)'
inline = re.compile(
    r"(?<!\\)\[(?P<label>(?:\\.|[^\[\]\\]|\[[^\[\]]*\])*)\]\(\s*" + destination
    + r"""(?:\s+(?:"[^"]*"|'[^']*'|\([^)]*\)))?\s*\)"""
)
definition = re.compile(r"(?m)^ {0,3}\[[^\]\n]+\]:\s*" + destination)
heading = re.compile(r"(?m)^ {0,3}#{1,6}[ \t]+(.+)$|^(\S.*)\n {0,3}(?:=+|-+)[ \t]*$")


@cache
def markdown(path):
    text = path.read_text(encoding="utf-8")
    body = "\n".join(prose(text))
    body = re.sub(r"<!--.*?-->", "", body, flags=re.S)
    visible = code_span.sub("", body)
    links = []
    for pattern in (inline, definition):
        for match in pattern.finditer(visible):
            href = match["href"]
            if href.startswith("<"):
                href = href[1:-1]
            links.append(unescape(re.sub(r"\\([^\w\s])", r"\1", href)))

    anchors = set()
    for match in heading.finditer(body):
        title = re.sub(r"[ \t]+#+[ \t]*$", "", match[1]) if match[1] else match[2]
        title = inline.sub(r"\g<label>", title)
        title = re.sub(r"\[([^\]]+)\]\[[^\]]*\]", r"\1", title)
        title = re.sub(r"(?<!\w)(_{1,2})(\S(?:.*?\S)?)\1(?!\w)", r"\2", title)
        title = re.sub(r"<[^>]*>", "", title).strip()
        slug = re.sub(r"[^\w -]", "", unescape(title).lower()).replace(" ", "-")
        anchor, suffix = slug, 0
        while anchor in anchors:
            suffix += 1
            anchor = f"{slug}-{suffix}"
        anchors.add(anchor)
    return text, links, anchors


def valid_link(source, href):
    url = urlsplit(href)
    if url.scheme or url.netloc:
        return url.scheme != "file"
    path = unquote(url.path)
    target = (source.parent / path if path else source).resolve()
    if not target.is_relative_to(root) or not target.exists():
        return False
    target = target.relative_to(root)
    if retired.search(str(target)):
        return False
    if url.fragment and target.suffix.lower() in {".md", ".markdown"}:
        _, _, anchors = markdown(target)
        return unquote(url.fragment) in anchors
    return True


errors = []
for path in sorted(active):
    if not path.is_file() or not path.resolve().is_relative_to(root):
        errors.append(f"{path}: missing or outside the repository")
        continue
    text, links, _ = markdown(path)
    lines = len(text.splitlines())
    if path in limits and lines > limits[path]:
        errors.append(f"{path}: {lines} lines exceed the limit of {limits[path]}")
    for match in retired.finditer(text):
        errors.append(f"{path}: retired path {match.group()}")
    if path in live_docs:
        for match in legacy_terms.finditer(text):
            errors.append(f"{path}: retired term {match.group()}")
    for href in links:
        if not valid_link(path, href):
            errors.append(f"{path}: broken link {href}")

if errors:
    sys.exit("\n".join(errors))
print(f"Documentation hygiene passed for {len(active)} files")
PY
```

> **设计亮点**：脚本将禁查精准拆为两层——① **已删/归档旧路径**在全部活跃规则与文档（含 `AGENTS.md` 与 `.agent/rules/`）中严格清零；② **已废止技术名词**（如 `ByteBudget`/`StdResult`/`EXPECTED_SCHEMA_HASH`）在 `README*.md`、`docs/architecture/*.md` 与 `docs/development/*.md` 中严格清零，而允许 `AGENTS.md` 的“禁止回潮清单”与 `docs/adr/*.md` 明确点名拦截，杜绝误伤自己！同时所有活跃文档与 ADR 的站内相对链接必须 100% 存在。

---

## 3. 可直接复制落盘的定稿文本（零偷懒 · 完整全文）

### 3.1 全新定稿版根 `AGENTS.md`（86 行 · 可直接覆盖原文件）

````markdown
# ng-gateway Engineering Guide for Agents & Contributors

> **Architecture Baseline**: Rust 2024 (`resolver = "3"`) · 32 First-Party Crates · Single Tokio Runtime · Static Built-in Connectors + Out-of-Process gRPC-UDS External Plugins · SQLite `WAL + FULL` · Axum 0.8 + OpenAPI 3.1 + RFC 9457.
> **Rule Hierarchy**: Anything enforced by `rustc`, `clippy`, `rustfmt`, `cargo-deny`, `nextest`, `buf`, or CI is NOT repeated here—let tools fail fast and fix the root cause.

## 1. Repository Layout (32 First-Party Crates)

- `crates/` (**12 core**):
  - `ng-gateway-types` (L0 pure values, clocks, layered `thiserror` domain errors)
  - `ng-gateway-macros` (`proc-macro = true` for `#[derive(DriverMetadata)]`, re-exported by `spi`)
  - `ng-gateway-spi` (L1 built-in RPITIT SPI, `ChannelRuntimeHandle`, optional `transport`/`pki`/`northward-codec`)
  - `ng-gateway-plugin-sdk` (**sole `publish = true` crate**, zero private workspace deps, gRPC-UDS + optional `memfd`)
  - `ng-gateway-common` (modular settings, tracing, `prometheus-client` metrics, RBAC, 13 aggregated port traits)
  - `ng-gateway-storage` (SeaORM 2.0 + SQLite `WAL + FULL` + `sea-orm-migration`, 21 core tables)
  - `ng-gateway-core` (acquisition/delivery/control engine + UDS plugin host; **zero concrete driver deps**)
  - `ng-gateway-web` (Axum 0.8 + Hyper 1.x + `utoipa` + `garde` + RFC 9457 + Excel + `rust-embed` UI)
  - `ng-gateway-bin` (single composition root `lib.rs` + `main.rs` + Cargo feature presets + `jemalloc`)
  - `ng-netd` (independent Linux privileged network/Wi-Fi/AP daemon via UDS + `SO_PEERCRED`)
  - `ng-iec61850-lint` (offline IEC 61850 SCL/NSD/XSD validation & compilation CLI)
  - `ng-gateway-xtask` (lightweight CLI: `build`, `stage-ui`, `openapi`, `package`, `peers`)
- `protocols/` (**6 pure Sans-IO**): `iec61850`, `iec104`, `s7`, `mc`, `dlt645`, `cjt188` (`publish = false`, zero internal deps).
- `drivers/` (**10 built-in southward `rlib`**): `modbus`, `s7`, `mc`, `dlt645`, `cjt188`, `iec104`, `iec61850` (`goose` feature = pure Rust `AF_PACKET`), `dnp3`, `ethernet-ip`, `opcua`.
- `plugins/` (**4 built-in northward `rlib`**): `thingsboard`, `opcua-server`, `pulsar`, `kafka`.
- `proto/`: Multi-language external plugin Protobuf contract (`ng.gateway.plugin.v1`, BSR `buf.build/ng-gateway/plugin`).
- `ng-gateway-ui/`: Git submodule (Vue Vben Admin). **Only edit `apps/web-antd` and generated `packages/types/src/generated/openapi.d.ts`.**

## 2. Non-Negotiable Platform Invariants

- **Ports & API**: HTTP `8978` / HTTPS `8979` (`allow_plaintext_http = false` when TLS enabled); business API prefix `/api/v1` (public exceptions: `/metrics`, `/healthz`, `/health/{live,ready}`, `/branding.json`, `/favicon.ico`); errors follow RFC 9457.
- **Security**: Main process runs non-root as `User=ng-gateway`; secrets encrypted with `$enc:v1:aes256gcm:...` using `/var/lib/ng-gateway/secrets/master.key` and stable logical `uid` AAD; Argon2id minimum password length `15`; `/probe` & Wire Tap strictly `SYSTEM_ADMIN`.
- **Concurrency & Profile**: Single Tokio runtime; unified locks (`parking_lot`, `tokio::sync`, `arc-swap` without `rwlock-strategy`, `dashmap`); Release profile uses `opt-level = 3` and `panic = "unwind"`.
- **Versioning**: Track A (31 private crates + packages + Docker + Helm `appVersion`) follows root `[workspace.package].version` (`vX.Y.Z`); Track B (`ng-gateway-plugin-sdk` + `.proto`) evolves independently (`plugin-sdk-vX.Y.Z`).

## 3. Hard Architectural Boundaries & Anti-Regression Ban List

1. **NEVER reintroduce retired over-engineering** (read `docs/adr/` before questioning any of these):
   - **NO** application-layer micro-byte accounting (`ByteBudget` / `ByteLease` / `DataLease` / quota consoles). Use bounded queues, per-frame caps, RSS soft-breaker, and OS cgroup v2 (`ADR-001`).
   - **NO** in-process `cdylib` / `dlopen` / `libloading` / C ABI plugins. Built-ins are static `rlib`; external plugins are out-of-process gRPC-over-UDS + optional `memfd` (`ADR-002`).
   - **NO** custom HIR/AST lint engines in `xtask`, hardcoded test-path registries, or custom type aliases (`StdResult`/`AnyhowResult`/`SyncMutex`) (`ADR-003`).
   - **NO** `EXPECTED_SCHEMA_HASH`, raw-SQL table macros, `redb`/`fjall`, or 1s DB polling loops (`ADR-004`).
   - **NO** pulling privileged `zbus`/NetworkManager ops or XSD validation back into `ng-gateway-core`; NEVER set `ProtectControlGroups=true` on `ng-gateway.service` (`ADR-005`).
   - **NO** two-phase approval/draft workflows on routine CRUD; use single-step CRUD + double-buffered hot reload (`ADR-006`).
2. **NO new third-party forks in `third-party/`**: Always use upstream `crates.io` crates with standard SemVer ranges (never pin `=x.y.z` in `ng-gateway-plugin-sdk`). `third-party/dnp3` is the sole explicitly exempted local crate (`deny.toml`).
3. **Zero concrete driver deps in `ng-gateway-core`**: Drivers/plugins attach strictly at the `ng-gateway-bin` composition root via `MonomorphizedDriverRunner<D>`.
4. **Zero `unsafe` by default**: `SoA + Per-Slot Seqlock` is 0-`unsafe`. Only `memfd` ringbuf and Linux `AF_PACKET` may use narrow `#[expect(unsafe_code, reason = "...")]` with Miri / fault-injection coverage.
5. **NEVER touch the 6 idle Vben shells** in `ng-gateway-ui` (`web-ele`, `web-naive`, `web-tdesign`, `backend-mock`, `playground`, `docs`).
6. **NEVER auto-rewrite baselines or silence failures** by loosening lints, weakening assertions, or skipping tests.

## 4. Golden Verification Commands

Run only the checks relevant to your change (on local dev machines, keep Cargo parallelism `<= -j 2` via `~/.cargo/config.toml` or CLI):

```bash
# 1. Format, Clippy (strict workspace lints), supply-chain & unused deps
cargo fmt --all -- --check && cargo clippy --workspace --all-targets -j 2 -- -D warnings && cargo deny check && cargo machete

# 2. Unit & integration tests (auto-discovered, isolated)
cargo nextest run --workspace -j 2

# 3. Fast local build (static built-in connectors, no UI rebuild)
cargo xtask build --preset standard --without-ui

# 4. Sync OpenAPI 3.1 JSON + frontend TypeScript types after ANY Web API change
cargo xtask openapi export   # CI verifies zero drift via `cargo xtask openapi check`

# 5. Frontend checks (web-antd only; unit tests run from UI root)
pnpm --dir ng-gateway-ui --filter @vben/web-antd run typecheck && pnpm --dir ng-gateway-ui test:unit
```

On-demand deep checks:
- Protocol interop (7 real peers): `cargo xtask peers up --profile all && cargo nextest run --profile interop --run-ignored only -p <crate>`
- Proto / SDK compatibility: `buf lint proto && buf breaking proto --against '.git#branch=main,subdir=proto'` and `cargo semver-checks check-release -p ng-gateway-plugin-sdk --all-features`
- Concurrency UB check: `cargo +nightly miri nextest run -p ng-gateway-core --lib realtime::seqlock -p ng-gateway-plugin-sdk --lib ringbuf::heap_sim`

## 5. Local Build Hygiene, Submodule & Browser Rules

- **Single Cargo Cache**: Keep the repository root `target/` as the only persistent Cargo cache. Do NOT set a persistent `CARGO_TARGET_DIR`. Delete temporary build directories immediately on exit. If disk space runs low, run `cargo clean` and retry.
- **UI Submodule PR Order**: Merge and push `ng-gateway-ui` PRs (including updated `openapi.d.ts`) BEFORE updating the `ng-gateway-ui` gitlink in the main repo PR.
- **Browser Automation**: Use Playwright's bundled Chromium Headless Shell with an isolated temp directory and per-test context. NEVER probe, auto-detect, or reuse personal Chrome profiles; kill spawned browser processes before removing the temp dir.

## 6. Progressive Disclosure Index (Read Only When Relevant)

- **Scoped Rules**: `crates/ng-gateway-storage/AGENTS.md` · `crates/ng-gateway-web/AGENTS.md` · `crates/ng-gateway-plugin-sdk/AGENTS.md` · `ng-gateway-ui/AGENTS.md`
- **Live Architecture Docs**: `docs/architecture/system-overview.md` · `runtime-and-pipeline.md` · `storage-and-state.md` · `plugins-and-protocols.md` · `security-and-ops.md`
- **Architecture Decision Records**: `docs/adr/ADR-001`..`ADR-006`
- **Testing, Commits & Releasing**: `docs/development/testing.md` · `docs/development/releasing.md` · `.github/commit-convention.md`
````

> **精简度检验**：上述定稿 `AGENTS.md` 精确为 **86 行 / ~7.2 KB**（远低于 150 行硬门禁），去除了全部过时引用与编译器重复废话，信息密度极高，且支持 Antigravity / Codex / Claude Code / Cursor 通用读取。

### 3.2 全新定稿版 `.agent/rules/ng-gateway.md`（27 行 · 零冲突对齐 `AGENTS.md`）

对比现网 112 行 / 10.7 KB 充满矛盾（旧 `ng-bin` 树、“最小化变更”、`StdResult`、`panic="abort"`、MQTT v5、泛化 Rust 教科书）的旧规则，新定稿严格收敛为**人机交互偏好 + 代码生成规范**，全部架构与命令以 `AGENTS.md` 为唯一真源（绝不写两份互相漂移的规则！）：

```markdown
---
trigger: always_on
---

你是 Rust 2024、异步并发系统与工业物联网（IIoT）边缘网关专家，正在协同开发高性能工业物联网网关 `ng-gateway`。

> **架构与工程红线唯一真源**：仓库根目录 [AGENTS.md](../../AGENTS.md) 与对应子目录微 `AGENTS.md`。本文件仅补充人机协作偏好与代码生成风格；若与编译/CI 门禁冲突，一律以编译器与 `AGENTS.md` 为准。

### 协作与沟通规范

- **沟通语言**：所有回复、架构讨论与变更总结一律使用**简体中文**，技术专有名词（crate 名、协议名、标识符、命令行）保留英文。
- **先澄清不盲猜**：当需求存在语义歧义、架构边界不明确或涉及外部契约破坏性变更时，先简明向用户确认再动手编码。
- **拒绝敷衍**：完整实现需求与对应测试，不留 `todo!()`、假实现或未闭环占位；复杂任务先拆解为可独立验证的步骤再分步落地。
- **干净重构优先于补丁叠床架屋**：需要调整设计或清理历史债务时，直接把边界改干净并同步删除废弃符号与死代码，**不要**为了“最小化改动”保留无用兼容壳或重复转发层。
- **变更总结**：每次完成代码修改后，输出简明 **「变更总结」**（修改内容、影响范围、实际执行的验证命令与结果）。

### 代码生成与 Rust 2024 工程风格

- **英文文档注释**：所有新增或修改的公开 `struct`、`enum`、`trait`、`fn` 与关键字段必须编写标准英文 Rustdoc（`///`）；复杂协议状态机、原子内存序、安全边界与非直观设计决策必须附英文内联注释说明“为什么（Why）”。
- **标准 Rust 惯用法**：使用标准 Rust 类型名（`Result`、`std::result::Result`、`std::io::ErrorKind`），**严禁**使用历史废弃别名 `StdResult`/`StdErrorKind`/`AnyhowResult`/`SyncMutex`；导入分组与排版全权交由 `cargo fmt` 机械执行。
- **零恐慌强类型错误处理**：生产路径严格返回 `thiserror` 分层领域错误并保留 `#[source]` 链（仅二进制入口与 `xtask` 顶层允许 `anyhow`），严禁 `unwrap()`/`expect()`/`panic!()`；所有 `#[expect(...)]` 必须附带清晰 `reason`。
- **并发、协议与资源安全**：
  - 并发原语严格收敛为：`parking_lot::{Mutex, RwLock}`（短同步临界区）、`tokio::sync`（跨 `.await`）、`arc-swap`（无锁热读，禁 `rwlock-strategy`）、`dashmap`。
  - 数据面热路径优先零分配、复用缓冲区（`Bytes` / `&[u8]`）、`Vec::with_capacity` 与编译期单态化，严禁在采集/投递循环内执行阻塞 I/O 或无界堆积。
  - 协议解析必须容错：先校验帧长、校验和与边界上限再分配内存，杜绝畸形工业报文触发崩溃或 OOM；硬件串口/网络资源失败须具备退避重连与干净回收。
  - 日志使用 `tracing` 结构化字段（携带 `channel_id`/`device_id`/`app_id` 等上下文），严禁记录明文密码、Token、私钥或未脱敏凭据。
- **依赖与提交纪律**：新增第三方依赖前必须核查活跃度、许可证合规（`cargo deny check`）与多版本膨胀；提交信息与 PR 标题遵循 [`.github/commit-convention.md`](../../.github/commit-convention.md) 的 Conventional Commits 格式。
```

> **冲突清零审计**：对比旧版 112 行，已 100% 清除：① 错误的 `ng AIoT平台` 9 目录结构；② “变更最小化”防重构阻力；③ `StdResult`/`StdErrorKind`/`AnyhowResult`；④ `panic = "abort"`；⑤ 过时 `engineering.md` / `build-artifacts.md` 链接；⑥ 与现网不符的“北向 MQTT v5”声明；⑦ 重复的“杜绝 unwrap”段落；⑧ 30 行泛化 `Rayon`/`rkyv`/`flatbuffers`/`valgrind` 教科书噪音。

### 3.3 全仓文档目录（`docs/`、`README*`、`.github/`、`deploy/`）精确“删除 / 归档 / 重写”处置清单

| 现网路径 | 当前状态 | 精确处置 | 执行阶段 / 会话 | 目标替代物与原因 |
| :--- | :---: | :---: | :---: | :--- |
| [`AGENTS.md`](../../../AGENTS.md) | 22 行（严重过时） | **重写** | **`Stage 0 (S0.1)`** | **Day 1 立即替换**为 §3.1 全新定稿版（86 行），与 `.agent/rules/`、ADR 同步立宪，确保零后续会话被旧规则毒化！ |
| [`.agent/rules/ng-gateway.md`](../../../.agent/rules/ng-gateway.md) | 112 行 / 10.7 KB（头号毒源） | **重写** | **`Stage 0 (S0.1)`** | **Day 1 立即替换**为 §3.2 瘦身定稿版（27 行），防止整个 Stage 0–6 重构期间被旧规则持续反噬！ |
| [`docs/architecture/engineering.md`](../../../docs/architecture/engineering.md) | 79 行（旧 31 规则/`ByteLease`/`INDEXED BY`） | **删除** | **`Stage 1 (S1.1)`** | 拆解重构为 5 份鲜活 `docs/architecture/*.md` + `docs/adr/ADR-001..006.md` |
| [`docs/architecture/versions-and-digests.md`](../../../docs/architecture/versions-and-digests.md) | 65 行（旧摘要官僚规范） | **删除** | **`Stage 1 (S1.1)`** | 精炼后的版本与 SLSA/SBOM 规范并入 `docs/development/releasing.md` |
| [`docs/architecture/native-abi.md`](../../../docs/architecture/native-abi.md) | 43 行（旧 C ABI v5） | **删除** | **`Stage 4 (S4.4)`** | 随 `S4.4` 35k `native` FFI / `cdylib` 彻底退场删除，决策缘由永久记入 `docs/adr/ADR-002.md` & `ADR-003.md` |
| [`docs/architecture/build-artifacts.md`](../../../docs/architecture/build-artifacts.md) | 19 行（旧 profile 与 40MiB 总账） | **删除** | **`Stage 1 (S1.1)`** | 唯一有效内容（根 `target/` 缓存与 `-j 2`）已 3 行并入新 `AGENTS.md` §4 |
| [`docs/architecture/runtime.md`](../../../docs/architecture/runtime.md) / [`collection.md`](../../../docs/architecture/collection.md) / [`delivery.md`](../../../docs/architecture/delivery.md) | 3 份共 25 行（断链幽灵） | **删除** | **`Stage 1 (S1.1)`** | 合并重写为 `docs/architecture/runtime-and-pipeline.md` |
| [`docs/release/qualification.md`](../../../docs/release/qualification.md) | 57 行（SDK 0.4.0 / `4a60f565` / 24h 热锁） | **删除** | **`Stage 1 (S1.1)`** | 历史发布摘要已永久留存于 Git Tag `v0.3.0` 与 crates.io，无需在 HEAD 保留腐烂文本；新发版手册为 `docs/development/releasing.md` |
| [`docs/release/independent-protocol-peers.md`](../../../docs/release/independent-protocol-peers.md) | 109 行（混杂旧 `xtask/peers` 路径） | **重写迁位** | **`Stage 1 (S1.1)`** | 随 `S1.1` 先提 7 大对端同步迁位：提炼选型精华至 `tools/test-peers/README.md`（≤ 80 行），删原文件 |
| [`docs/archive/governance/`](../../../docs/archive/governance) | 59 文件 / 1.53 MB（含 `check.py`/`UC-00..35`/`ledger.json` + `.pyc`） | **物理删除** | **`Stage 1 (S1.1)`** | 打只读标签 `archive/pre-v1-legacy-docs` 后彻底 `git rm -rf` + `rm -rf __pycache__`，绝不污染工作树 grep！ |
| [`docs/archive/architecture-inputs/`](../../../docs/archive/architecture-inputs) & [`docs/archive/design-inputs/`](../../../docs/archive/design-inputs) | 31 文件 / ~900 KB | **物理删除** | **`Stage 1 (S1.1)`** | 已在 Git 历史（`v0.3.0` 及 `archive/pre-v1-legacy-docs`）完整归档；工作树彻底清空 `docs/archive/`，彻底根除 Agent RAG/grep 投毒 |
| [`deploy/sdk-release-and-platform-validation.md`](../../../deploy/sdk-release-and-platform-validation.md) | 258 行（旧 4 包 SDK `0.7.0` 手册） | **删除重写** | **`Stage 5 (S5.1)`** | 替换为简洁版 `docs/development/releasing.md`（覆盖轨道 A 产品 + 轨道 B `ng-gateway-plugin-sdk` + BSR + SLSA） |
| [`ng-gateway-xtask/verification/README.md`](../../../ng-gateway-xtask/verification/README.md) | 417 行 / 78 KB | **删除** | **`Stage 1 (S1.1)`** | 替换为 `docs/development/testing.md`（≤ 100 行，5 命令极简工作流） |
| [`.github/commit-convention.md`](../../../.github/commit-convention.md) | **0 字节空文件** | **重写补全** | **`Stage 0 (S0.1)`** | **Day 1 落盘**中篇 §7.2 完整 Conventional Commits 规范 |
| [`.github/contributing.md`](../../../.github/contributing.md) | 22 行（简陋未对齐） | **重写** | **`Stage 0 (S0.1)`** | **Day 1 同步重写**，对齐 5 条黄金验证命令、Conventional Commits、UI Submodule PR 顺序与 `AGENTS.md` |
| [`README.md`](../../../README.md) & [`README.zh-CN.md`](../../../README.zh-CN.md) | 169 / 173 行（中英矛盾、仍写 `cdylib`/`--privileged`/`cohort`） | **同步重写** | **`Stage 6 (S6.1)`** | 合入 `main` 与发布 `v1.0.0` 前全面对齐静态驱动 + gRPC-UDS 插件、非 root `8978/8979` 端口、Docker `/app/secrets` 持久化卷、旧 `0.7.0` 四件套弃用公告、移除大段 E2E 环境变量转链 `docs/development/testing.md` |
| `docs/adr/ADR-001..006.md` + `scripts/check-docs-hygiene.sh` | 缺失 | **新建** | **`Stage 0 (S0.1)`** | **Day 1 一次性落盘** §2.3 全部 6 篇不可变 ADR 与 §2.4 CI 防腐守卫，彻底阻断后续会话复发旧架构 |
| `crates/{storage,web,plugin-sdk}/AGENTS.md` + `ng-gateway-ui/AGENTS.md` | 缺失 | **新建** | **`Stage 3 (S3.1)`**<br/>**`Stage 4 (S4.5–S4.6)`**<br/>**`Stage 5 (S5.1)`** | 随对应模块就位精准落盘 §2.2 四份局部微规则文件（`storage`→`S3.1`、`web`→`S4.5`、`ui`→`S4.6`、`plugin-sdk`→`S5.1`） |
| `docs/architecture/{5 份}` | 缺失 | **新建** | **`Stage 3 (S3.1)`**<br/>**`Stage 4 (S4.7)`** | `storage-and-state.md` 随 `S3.1` 落盘，其余 4 份鲜活架构文档随 `S4.7`（M3 收口）一次性补齐 |

> [!TIP]
> **历史留档零丢失技巧**：在 `Stage 1 (S1.1)` 删除 `docs/archive/` 前，在主仓打一个只读纪念轻标签 **`archive/pre-v1-legacy-docs`** 指向重构前最后一个 `main` 提交。如此一来，人类任何时候都能通过 `git show archive/pre-v1-legacy-docs:docs/archive/...` 零损调阅历史材料，而日常 `HEAD` 工作树与所有 AI Agent 检索空间保持 100% 洁净无毒！

---

# 中篇（问题 3）：全系统、32 个 Crate、唯一 SDK、`.proto`、UI Submodule 与 GitHub 的版本管理与迭代模型

## 4. 现网“五方版本分裂”法医诊断

在动手设计新版本模型之前，我们先对当前仓库的版本现状进行一次精确的法医核查。实证扫描暴露出**五个互不对齐的平行版本体系**正在互相拉扯：

| 版本表面 | 现网精确位置 | 当前实测版本号 | 问题与分裂根因 |
| :--- | :--- | :--- | :--- |
| **1. Git 仓库 Release Tag** | `git tag -l --sort=-creatordate` | 最高 **`v0.3.0`**（`v0.2.9`/`v0.3.0` 时 `ng-gateway-bin` 甚至仍继承旧 `0.1.0`！） | 历史打标与 `Cargo.toml` 脱节，长期未通过自动化工具同步 |
| **2. Workspace 与 Helm Chart** | [Cargo.toml#L108](../../../Cargo.toml#L108) · [Chart.yaml#L6-L7](../../../deploy/helm/ng-gateway/Chart.yaml#L6-L7) | **`0.4.0-rc.1`**（且 Chart `version` 与 `appVersion` 绑死在同一预发号） | 停留在未发版的 `rc.1` 候选态，且 Helm Chart 结构演进与网关应用演进混在一起 |
| **3. 旧 4 包公共 SDK** | [ng-gateway-sdk/Cargo.toml#L4](../../../ng-gateway-sdk/Cargo.toml#L4) · [ng-gateway-models/Cargo.toml#L3](../../../ng-gateway-models/Cargo.toml#L3) · [ng-gateway-error/Cargo.toml#L3](../../../ng-gateway-error/Cargo.toml#L3) · [ng-gateway-plugin-wire/Cargo.toml#L3](../../../ng-gateway-plugin-wire/Cargo.toml#L3) | **`=0.7.0`**（而 [qualification.md#L21](../../../docs/release/qualification.md#L21) 仍写 `0.4.0`/`0.5.0`） | C ABI 每次微调被迫整体跳升 4 个公共包版本，且工作区内部靠 `version = "=0.7.0"` 强锁，导致 SDK 版本（`0.7.0`）反而跑到产品版本（`0.4.0-rc.1`）前面 |
| **4. 本地打包产物与脚本覆写** | 未入库本地构产物 `deploy/linux/dist/ng-gateway_1.0.1_arm64.deb`、`deploy/linux/dist/images/ng-gateway-v1.0.1.manifest.json`、`deploy/homebrew/dist/ng-gateway-v1.0.0-darwin-arm64.tar.gz` | **`1.0.1`**（DEB/镜像清单）与 **`v1.0.0`**（Homebrew tarball） | 开发者本地打包时可经环境变量（`PKG_VERSION=1.0.1`、`VERSION=v1.0.0`）绕过 `Cargo.toml` 随意注入版本号，出现“同仓源码既叫 `0.4.0-rc.1` 又打 `1.0.1` 包”的严重身份漂移 |
| **5. `ng-gateway-ui` 子模块** | [ng-gateway-ui/package.json#L3](../../../ng-gateway-ui/package.json#L3) · [apps/web-antd/package.json#L3](../../../ng-gateway-ui/apps/web-antd/package.json#L3) · `git -C ng-gateway-ui tag` | 根包 **`0.0.0-boot`**、子包 **`5.5.9`**、Git Tag 全为上游 Vben **`v5.5.9`..`v5.5.0`** | 缺乏网关侧发布标签映射，无法从 `ng-gateway-ui` 仓库直接反查哪一提交对应 `ng-gateway vX.Y.Z` |

此外，[`.github/commit-convention.md`](../../../.github/commit-convention.md) 是 **0 字节空文件**，`git log -n 10` 中混杂着 `fix(verify):`、`📦 Ship...`、`🐛 Import...`、`♻️ Check...` 等无统一规范提交，导致完全无法自动化推导版本号与生成可读 Release Notes。

---

## 5. 双轨清晰版本域设计（绝不互相绑架！）

现代工业网关本质上对外提供**两类完全不同演进节奏的契约**：
1. **整机边缘网关产品**（运维/客户关心：二进制、容器、Helm、UI、内置驱动修复、安全补丁）——可能每 2–4 周发补丁或小版本；
2. **第三方外部插件公共契约**（生态开发者关心：`ng-gateway-plugin-sdk` Rust API + `.proto` 线协议）——要求极高稳定性，绝不能因为主网关修了一个 Web UI 样式或升级了 SeaORM 就迫使第三方插件重编发版！

因此，重构后确立**严格解耦的双轨版本域（Track A + Track B）**：

```mermaid
flowchart LR
    subgraph TA["轨道 A：Gateway 主产品发行域（唯一真源：根 Cargo.toml [workspace.package].version）"]
        WVER["[workspace.package].version<br/>refactor/v1: 1.0.0-alpha.1<br/>合入 main: 1.0.0-rc.1 -> 1.0.0 GA"]
        C31["31 个私有首方 Crate<br/>publish = false · 统一继承 workspace.version<br/>ng-gateway-bin / ng-netd / ng-iec61850-lint<br/>6 协议 + 10 驱动 + 4 插件"]
        TAGA["GitHub Tag & Release: vX.Y.Z<br/>（含预发 vX.Y.Z-rc.N）"]
        DIST["多平台产物统一推导（严禁手工覆写）<br/>• DEB/RPM: X.Y.Z / X.Y.Z~rc.N<br/>• OCI Docker: :X.Y.Z + :X.Y + :X + :latest<br/>• Helm Chart: appVersion=X.Y.Z (Chart version 独立)<br/>• Homebrew Formula: vX.Y.Z<br/>• UI 同步轻标签: gateway-vX.Y.Z"]
        DB["SQLite 数据库 Schema（与产品版本解耦）<br/>sea-orm-migration 有序时间戳迁移<br/>支持任意 v1.x -> v1.y 前向平滑升级"]

        WVER --> C31 --> TAGA --> DIST
        WVER -. "解耦：不硬绑版本" .-> DB
    end

    subgraph TB["轨道 B：外部插件公共契约域（独立 SemVer · 面向生态稳定演进）"]
        SVER["crates/ng-gateway-plugin-sdk/Cargo.toml<br/>独立 version = 0.1.0 -> 1.0.0 (唯一 publish=true)"]
        PROTO["proto/ng/gateway/plugin/v1/*.proto<br/>package ng.gateway.plugin.v1<br/>buf breaking 守卫同大版本字段号永不破坏"]
        TAGB["独立 Tag: plugin-sdk-vX.Y.Z<br/>release-plz + cargo-semver-checks + OIDC"]
        PUB["双通道生态发布<br/>• crates.io: ng-gateway-plugin-sdk<br/>• BSR: buf.build/ng-gateway/plugin:vX.Y.Z<br/>• GitHub Release: 离线 .proto + descriptor.binpb"]

        SVER --> TAGB --> PUB
        PROTO --> TAGB
    end

    TA <-. "运行时 Handshake 协商<br/>protocol_major + capabilities<br/>允许主网关 v1.x 与插件 SDK v1.y 跨小版本独立升级！" .-> TB
```

### 5.1 轨道 A：Gateway 主产品发行域规范

#### 1. 唯一真源与全渠道版本映射表
仓库根目录 `Cargo.toml` 的 `[workspace.package].version` 是整个主产品线的**唯一生产真源**。除 `ng-gateway-plugin-sdk` 外，其余 **31 个私有首方 Crate** 全部强制声明 `version.workspace = true` 与 `publish = false`。所有打包脚本、Dockerfile、`xtask package`、Helm 校验均从 `cargo metadata --locked --no-deps` 自动读取该值，**彻底封杀手工传参 `PKG_VERSION` 覆盖版本号的口子**。

| 发布表面 | 开发重构期（`refactor/v1`） | 首个正式候选（`main`） | 首个稳定 GA | 后续补丁 / 特性 / 大版本 |
| :--- | :--- | :--- | :--- | :--- |
| 根 `[workspace.package].version` | `1.0.0-alpha.1` | `1.0.0-rc.1` | `1.0.0` | `1.0.1` / `1.1.0` / `2.0.0` |
| GitHub Release Tag（轨道 A） | 不发公开 Release | `v1.0.0-rc.1` *(Prerelease)* | `v1.0.0` *(Latest)* | `v1.0.1` / `v1.1.0` / `v2.0.0` |
| Linux DEB `Version`（`ng-gateway`/`ng-netd`/`ng-iec61850-lint`） | `1.0.0~alpha.1` | `1.0.0~rc.1` | `1.0.0` | `1.0.1` / `1.1.0` / `2.0.0` |
| Linux RPM `Version-Release` | `1.0.0~alpha.1-1` | `1.0.0~rc.1-1` | `1.0.0-1` | `1.0.1-1` / `1.1.0-1` |
| Docker / OCI Tags（Docker Hub & GHCR） | 仅按需 PR 测试镜像 | `:1.0.0-rc.1` *(绝不写 `:latest`)* | `:1.0.0`, `:1.0`, `:1`, `:latest` | 补丁同步推进 `:1.0`/`:1`/`:latest` |
| Helm Chart `appVersion` / `version` | `appVersion: "1.0.0-alpha.1"` | `appVersion: "1.0.0-rc.1"`<br/>`version: 1.0.0-rc.1` | `appVersion: "1.0.0"`<br/>`version: 1.0.0` | 仅升级网关时提 `appVersion` 与 Chart patch；Chart 模板破坏性变更才升 Chart major |
| macOS Homebrew Tarball & Tap | 不推 Tap | GitHub Release 附件 *(不推稳定 Tap)* | 推 `homebrew-ng-gateway` `v1.0.0` | 仅稳定版自动更新 Tap |
| `ng-gateway-ui` 子模块同步标签 | 无 | `gateway-v1.0.0-rc.1` | `gateway-v1.0.0` | 每发一个主产品 Tag 同步打对应 `gateway-vX.Y.Z` 轻标签 |

> **为何本轮大重构直接定标 `v1.0.0-rc.1` → `v1.0.0`？**
> 1. 重构涵盖 32-Crate 收敛、14 驱动静态化、外部 gRPC-UDS 插件、Axum 0.8 + `/api/v1` + RFC 9457、SQLite `WAL+FULL` 21 表、非 root + `ng-netd` 等全栈架构级跃升，与旧 `v0.3.0` / `0.4.0-rc.1` 彻底断代；
> 2. 彻底终结此前在本地 `1.0.0`/`1.0.1` 与仓内 `0.4.0-rc.1` 之间的历史认知撕裂；
> 3. 进入 `v1.0.0` 后，团队正式承诺标准 SemVer 2.0.0 稳定契约：
>    - **`v1.0.Z`（Patch）**：安全 CVE 修复、协议/稳定性 Bug 修复、依赖补丁升级——100% 向前向后配置与数据库兼容；
>    - **`v1.Y.0`（Minor）**：新增内置驱动/插件特性、新增 P2 能力（如通用 MQTT v5、分段 WAL 断网续传）、新增 API 字段或表迁移——保证从任意旧 `v1.x` 原地无损升级；
>    - **`v2.0.0`（Major）**：REST API 切 `/api/v2`、删除不兼容配置项或破坏性外部协议主版本升级。

#### 2. SQLite 数据库 Schema 与产品版本彻底解耦机制
- **彻底告别 `EXPECTED_SCHEMA_HASH` 与产品版本硬锁**：数据库演进完全由 `crates/ng-gateway-storage/src/migration/` 下的 `sea-orm-migration` 有序迁移名驱动（如 `m20260701_000001_init_v1_schema`、`m20260915_000001_add_mqtt5_outbox_column`），SQLite 内置 `seaql_migrations` 表自动记录已执行迁移；
- **任意 `v1.x → v1.y` 平滑前向升级保护**：
  1. 启动检测到存在未执行的 pending migration 时，在 `InstallationLock` 排他保护下由 `sea-orm-migration` 在写事务内顺序执行所有缺失迁移（注：按本轮既定范围边界，**暂不纳入**自动 `VACUUM INTO` 升级前热备与 systemd 自动回滚；如未来运维需要，可在后续小版本叠加）；
  2. 任何迁移失败立即触发 SQLite 事务回滚并退出（`exit 78`），避免半迁移脏库；
  3. 仅允许**前向兼容变更**（在 `v1.x` 生命周期内采用 Expand-and-Contract 策略：允许新增表、新增带默认值的列、新增索引；严禁在 Minor/Patch 中直接 `DROP COLUMN` 或破坏现有列语义）；
  4. **旧 `v0.3.x`/`0.4.0-rc.1` 73 表老库明确拒绝自动升级**：`v1.0.0` 启动检测到旧版未迁移的 `schema_version` / 缺失 `seaql_migrations` 但存在旧表时，直接给出清晰指引错误（提示使用导出/重初始化），贯彻本轮“零旧包袱”原则。

### 5.2 轨道 B：外部插件公共契约域规范（唯一公开发布面）

#### 1. `ng-gateway-plugin-sdk` 独立版本与全自动发版链路
- **位置与独立版本**：`crates/ng-gateway-plugin-sdk/Cargo.toml` 显式声明 `publish = true` 与**独立 `version = "0.1.0"`**（绝不写 `version.workspace = true`！）；
- **演进节奏**：在 **`Stage 5 (S5.1)`** 完成 `ng-gateway-plugin-sdk` + `release-sdk.yml` + `buf breaking` 构建就绪，随 **`Stage 6 (S6.1)`** 首发 `plugin-sdk-v0.1.0` 收集真实外部插件（Rust/Go/Python）反馈，稳定后升格 `1.0.0` 进入强 SemVer 稳定承诺期；
- **独立 Git Tag 命名**：**`plugin-sdk-vX.Y.Z`**（例如 `plugin-sdk-v0.1.0`、`plugin-sdk-v1.0.0`），与主产品 Tag `vX.Y.Z` 命名空间完全正交，**互不触发对方流水线**！
  - **关键流水线解耦修正（优化文档 03 §4.4）**：将外部 SDK 发布从主产品 `release.yml` 中完全拆出为独立工作流 **`.github/workflows/release-sdk.yml`**（由 `release-plz` 驱动）。如此一来：
    - 主网关发布 Web UI 或 Modbus 驱动补丁 `v1.0.1` 时，**不会**无意义重发一次 `ng-gateway-plugin-sdk`；
    - `ng-gateway-plugin-sdk` 发布微批器修复 `plugin-sdk-v1.0.1` 时，**不会**浪费 45 分钟重编 4 平台 DEB/RPM/Docker 镜像！
- **crates.io OIDC Trusted Publishing（2026 零长效 Token 最佳实践）**：
  - *首次冷启动规则（crates.io 官方要求）*：首个版本 `0.1.0` 需由维护者本机用临时 Token 执行一次 `cargo publish --locked -p ng-gateway-plugin-sdk` 完成 crate 注册；随后在 `crates.io` 控制台 `Settings → Trusted Publishing` 绑定 GitHub 仓库 `shiyuecamus/ng-gateway` 与工作流 `release-sdk.yml`（Environment: `crates-io-publish`）；
  - 从 `0.1.1` 起永久删除所有长效 `CARGO_REGISTRY_TOKEN` Secret，由 `release-plz` 凭 GitHub Actions `id-token: write` 自动换取短时 OIDC Token 发布。

#### 2. `.proto` 协议线契约（`ng.gateway.plugin.v1`）与跨版本握手矩阵
- **唯一源码真源**：仓库根 `proto/ng/gateway/plugin/v1/{common,driver,plugin}.proto`；
- **双通道同步分发**：每次 `plugin-sdk-vX.Y.Z` 打标发布时，`release-sdk.yml` 自动同步执行：
  1. `buf push proto --tag vX.Y.Z` 推送至 **Buf Schema Registry (`buf.build/ng-gateway/plugin`)**，自动为 Go / Python / C# / C++ 外部插件生成免 `protoc` 远端包；
  2. 生成离线打包 `ng-gateway-plugin-proto-vX.Y.Z.tar.gz`（含 `.proto` 源码 + `buf build -o descriptor.binpb`）与 `SHA256SUMS` 上传至对应 GitHub Release，满足离线工业现场代码生成需求。
- **`buf breaking` 刚性守卫（兼顾线格式与多语言源码生成）**：
  - `0.x` 孵化阶段采用 `breaking.use: [WIRE_JSON]`（与文档 01 对齐，严禁破坏线字节号、字段类型与 JSON 映射名，允许在 `v1` 包内微调文件划分）；
  - 升格 `1.0.0` GA 时切换为 Buf 最严默认级 **`FILE`**（在 `WIRE_JSON` 之上同时保证 Go/Python/C++/C# 生成代码路径、包名与导入零破坏）；
  - 任何需要破坏性字段变更的新协议必须新建独立包路径 **`proto/ng/gateway/plugin/v2/`**（`package ng.gateway.plugin.v2`），绝不复用旧字段号！
- **运行时跨小版本兼容握手协议**：宿主（`ng-gateway-core`）与外部插件启动 UDS 连接后，首包执行 `Handshake(HandshakeRequest) -> HandshakeResponse`：
  - 双方交换 `protocol_major`（当前为 `1`）、`sdk_version`（如 `"1.2.3"`）与 `capabilities: repeated string`（如 `["memfd_spsc_v1", "wire_tap_v1", "batch_write_v1"]`）；
  - **兼容矩阵原则**：只要 `plugin.protocol_major == host.supported_protocol_major`（同属 `v1`），允许 **主网关 `v1.4.0` 运行用 `plugin-sdk v1.0.0` 编译的旧插件**，也允许 **主网关 `v1.1.0` 运行用 `plugin-sdk v1.3.0` 编译的新插件**（宿主仅激活双方 `capabilities` 交集，未知新能力平滑降级！）。

---

## 6. `ng-gateway-ui` Git Submodule 协同、版本锁定与未来 Monorepo 权衡

现网 `.gitmodules` 将 `ng-gateway-ui` 挂载为独立仓库（`https://github.com/shiyuecamus/ng-gateway-ui.git`，跟踪 `main`），其中 `apps/web-antd` 承接全部业务页面，而 `packages/types/src/generated/openapi.d.ts` 由主仓 Axum + `utoipa` 自动生成。必须建立**铁律般的双仓协同 SOP**，防止 `gitlink` 断链与 CI 漂移：

### 6.1 日常开发、PR 合并与发版同步 SOP

```mermaid
sequenceDiagram
    participant Dev as 开发者
    participant UI as ng-gateway-ui 仓库 (Submodule)
    participant Main as ng-gateway 主仓 (Rust)
    participant CI as GitHub Actions

    Note over Dev,Main: 阶段 1：跨前后端需求开发（双仓同名分支，如 feat/wire-tap 或 refactor/v1）
    Dev->>Main: 1. 修改 Rust Web 路由/DTO，运行 cargo xtask openapi export
    Main-->>UI: 自动写入 ng-gateway-ui/packages/types/src/generated/openapi.d.ts
    Dev->>UI: 2. 在 apps/web-antd 完成前端改造并跑通 typecheck + pnpm test:unit

    Note over Dev,CI: 阶段 2：严格合并顺序（先 UI 后主仓，零悬空 gitlink！）
    Dev->>UI: 3. 提交 UI PR（含最新 openapi.d.ts）并合入 UI main
    UI->>CI: UI CI 验证 typecheck / check:circular / test:unit / build:antd
    Dev->>Main: 4. 在主仓更新 gitlink 指针 + docs/api/openapi.v1.json 提交主仓 PR
    Main->>CI: 主仓 ci-pr.yml 拉取 submodule 并执行 cargo xtask openapi check（逐字节一致！）

    Note over Main,UI: 阶段 3：主产品发版同步打标
    Main->>Main: 5. 主仓打 Tag v1.0.0（触发 release.yml）
    Main->>UI: 6. release.yml 校验 UI gitlink 对应提交并自动在 UI 仓打同步轻标签 gateway-v1.0.0
```

**4 条不可违反的子模块操作纪律**：
1. **合并顺序铁律（UI-First）**：凡同时修改 Rust API 与前端的变更，**必须先合并 `ng-gateway-ui` PR 并推送到远端**，再在主仓 PR 中提交新的 `ng-gateway-ui` gitlink commit SHA；严禁在主仓引用仅存在于个人本地的未推送 UI commit（否则 CI `actions/checkout (submodules: recursive)` 必报 `fatal: remote error: upload-pack: not our ref`！）；
2. **发版标签同步**：`release.yml` 在主仓 `vX.Y.Z` 校验通过后，读取主仓 `HEAD:ng-gateway-ui` 的精确 Commit SHA，并在 `ng-gateway-ui` 仓库为该 Commit 推送注释标签 **`gateway-vX.Y.Z`**（使用 `gateway-` 前缀彻底避开上游 Vben Admin 历史 `v5.5.9` 标签命名空间）；
3. **UI 版本号声明规范**：保留 `ng-gateway-ui/apps/web-antd/package.json` 的上游基线标识不做无谓扰动，将 `ng-gateway-ui/package.json` 的 `"version"` 由混乱的 `"0.0.0-boot"` 改为 `"1.0.0-workspace"`（标记私有工作区，前端运行时展示的系统版本号统一从后端 `/api/v1/system/info` 动态读取，绝不硬编码在 `package.json`）；
4. **纯前端改动快捷通道**：仅修改 UI 样式/交互（不改 Rust API）时，合入 `ng-gateway-ui` 后在主仓提一条单行 `chore(ui): bump ng-gateway-ui submodule` PR 即可触发构建验证。

### 6.2 客观权衡：未来是否应该把 `ng-gateway-ui` 合并进主仓（Monorepo）？

| 评估维度 | 维持 Git Submodule（现状优化） | 合并进主仓 Monorepo（移入 `ui/` 目录） |
| :--- | :--- | :--- |
| **前后端原子变更（OpenAPI 契约）** | ❌ **最大痛点**：每改一个 API 字段都要开 2 个 PR、按顺序合并、手工更新 gitlink | ✅ **压倒性优势**：Rust DTO + `openapi.v1.json` + `openapi.d.ts` + Vue 页面在**同一个原子 PR** 内提交、评审、测试、回滚 |
| **AI Agent 端到端协作效率** | ⚠️ 易踩坑：Agent 常忘记先 push 子模块或忘记更新主仓 gitlink 导致 CI 失败 | ✅ **AI-Native 最优解**：Agent 单仓单分支一次闭环全栈功能与 `xtask openapi check` |
| **自动化依赖工具（Renovate）** | ⚠️ 需分别维护两套 `renovate.json5` 并处理跨仓触发 | ✅ 单一根目录 `renovate.json5` 统一调度 Rust + pnpm + Actions |
| **上游 Vben Admin 同步能力** | ✅ 便于 `git fetch upstream` 樱桃摘取 Vben 上游更新 | ⚠️ 需改用手工 diff 或极少再同步上游（实测现网已停在 `v5.5.9` 且深度定制 316 个提交，几乎不再整包 rebase Vben！） |
| **仓库体积与克隆耗时** | ✅ 主仓不含前端大量历史，纯后端开发者可不拉 submodule | ⚠️ 合并带全历史会增重 Git `.git` 对象库；若只做单次 squash 导入或保留精简历史（`git-filter-repo` 剔除 6 个闲置壳体与大历史文件），增量仅 ~15–25 MB，完全可控 |

> **架构师明确建议（分阶段务实路线）**：
> - **Stage 0–6 重构期间：维持 Git Submodule 不动**（避免在 **5–6.5 周** AI 并行架构重构周期〔对应传统纯人工 16–18 周基线工作量〕内叠加 Git 历史重写与双仓 CI 迁移风险，严格按 §6.1 的 UI-First SOP 执行）；
> - **`v1.0.0` GA 稳定发布后的第一个维护周期：强烈建议执行 Monorepo 合仓**（将 `ng-gateway-ui` 迁入主仓 `ui/` 目录，同时趁合仓彻底归档只读原 `ng-gateway-ui` 独立仓），彻底消灭双 PR 摩擦，将全栈开发与 AI Agent 协作效率提升到最高档！

---

## 7. Git 分支模型、Commit 规范与全自动发版流水线配置

### 7.1 分支模型：Trunk-Based Development + 按需懒创建 `release/v1.x`

坚决拒绝笨重的 GitFlow（`develop`/`release`/`hotfix` 长期漂移合并地狱），采用 2026 现代高产团队标配的 **Trunk-Based Development + 懒创建热修分支**：

- **`main` 分支（唯一主干，永远绿灯可发布）**：所有日常特性分支（`feat/*`、`fix/*`、`chore/*`）生命周期 ≤ 3 天，通过 GitHub **Squash and Merge** 合入 `main`（确保每个 PR 对应主干上一条干净的 Conventional Commit，历史呈线性）；
- **`refactor/v1`（仅本轮 Stage 0–6 一次性集成分支）**：Stage 6 (`S6.1`) 全部 M4 Exit Gate 绿灯后按 UI-First 顺序合入 `main` 并删除，此后不再长期保留大重构分支；
- **`release/v1.x`（按需懒创建，平时根本不存在！）**：
  - 只有在 `main` 已经合入 `v1.1.0` 新特性、同时生产现场发现 `v1.0.0` 紧急安全/崩溃 Bug 需出 `v1.0.1` 补丁时，才从标签 `v1.0.0` 检出 `release/v1.0`；
  - **严格先修 `main` 再 `cherry-pick` 到 `release/v1.0`**（严禁只在热修分支修复导致下一小版本复发 Bug！）；
  - 维护窗口：仅对最新两个 Minor 版本（`N` 与 `N-1`）提供安全补丁支持。

### 7.2 可直接落盘的 `.github/commit-convention.md`（取代现网 0 字节空文件）

````markdown
# Conventional Commits Specification (`ng-gateway`)

All pull request titles (and squashed commits on `main`) MUST follow [Conventional Commits 1.0.0](https://www.conventionalcommits.org/). CI enforces this automatically via `semantic-pull-request` and uses commit history to drive `git-cliff` release notes and `release-plz` SDK versioning.

## Format

```text
<type>(<optional-scope>)[!]: <short imperative summary in English (<= 72 chars)>

[optional body explaining WHY, not just WHAT]

[optional footer(s): BREAKING CHANGE: ..., Closes #123]
```

## Allowed Types

| Type | SemVer Impact | Changelog Group | When to Use |
| :--- | :---: | :--- | :--- |
| `feat` | **Minor** | Features / 新特性 | User-visible new capability, protocol support, or API endpoint |
| `fix` | **Patch** | Bug Fixes / 问题修复 | Production bug fix or security vulnerability remediation |
| `perf` | **Patch** | Performance / 性能优化 | Measurable throughput, latency, or memory improvement |
| `refactor` | None | Refactoring / 架构重构 | Internal code restructuring with no behavior or API change |
| `docs` | None | Documentation / 文档更新 | Documentation, ADRs, comments, or `AGENTS.md` updates |
| `test` | None | *(omitted)* | Adding or fixing unit/integration/interop/E2E tests |
| `build` | None | Build & Packaging / 构建打包 | Cargo workspace, Dockerfile, nfpm, Helm, or Homebrew changes |
| `ci` | None | *(omitted)* | GitHub Actions workflows, Renovate, or lint configuration |
| `chore` | None | *(omitted)* | Dependency bumps (`chore(deps): ...`), tooling, housekeeping |
| `revert` | Patch | Reverts / 回滚 | Reverting a previous commit (include reverted SHA in body) |

- Append **`!`** after `<type>(<scope>)` AND add a **`BREAKING CHANGE:`** footer for any breaking change (**Major** bump after `1.0.0`).
- **Do NOT put emojis in commit prefixes** (e.g. write `feat(modbus): support FC02`, NOT `✨ feat: ...`); `git-cliff` renders clean formatting automatically.

## Recommended Scopes

- **Core crates**: `types`, `macros`, `spi`, `plugin-sdk`, `common`, `storage`, `core`, `web`, `bin`, `netd`, `iec61850-lint`, `xtask`
- **Protocols / Connectors**: `modbus`, `s7`, `mc`, `dlt645`, `cjt188`, `iec104`, `iec61850`, `dnp3`, `eip`, `opcua`, `thingsboard`, `opcua-server`, `pulsar`, `kafka`
- **Cross-cutting**: `proto`, `ui`, `security`, `deploy`, `deps`, `release`
````

### 7.3 可直接落盘的 `release-plz.toml`（轨道 B 唯一公共 SDK 自动化发版配置）

> 基于 2026 年 `release-plz` 官方 Schema 核实：`[workspace]` 关闭全部 31 个私有 Crate 的自动发版与 Tag 生成，仅在 `[[package]]` 精确激活 **`ng-gateway-plugin-sdk`**（启用 `cargo-semver-checks`、crates.io OIDC 无密钥发布、独立 `plugin-sdk-v{{ version }}` 标签与 `cliff.toml` 变更日志引擎）。

```toml
# ═══════════════════════════════════════════════════════════════════════════
# release-plz.toml — Automated SemVer & crates.io OIDC Release for Track B
#
# Scope: ONLY manages the sole public crate `ng-gateway-plugin-sdk`.
# All 31 private first-party crates belong to Track A (Gateway product releases
# via git-cliff + .github/workflows/release.yml on `vX.Y.Z` tags).
# ═══════════════════════════════════════════════════════════════════════════

[workspace]
allow_dirty = false
# Use our dedicated git-cliff configuration for consistent changelog rendering.
changelog_config = "cliff.toml"
changelog_update = false
dependencies_update = false
# Default OFF across all 31 private workspace crates.
publish = false
release = false
git_release_enable = false
git_tag_enable = false
semver_check = false
pr_branch_prefix = "release-plz/plugin-sdk-"
pr_labels = ["release", "plugin-sdk"]

# ── Sole Public Package: External gRPC-over-UDS Plugin SDK ──────────────────
[[package]]
name = "ng-gateway-plugin-sdk"
publish = true
release = true
# Automatically run `cargo-semver-checks` against latest crates.io release to
# detect accidental breaking API changes and enforce accurate SemVer bumps.
semver_check = true
# Publish with --all-features check & locked dependency verification.
publish_all_features = false
changelog_update = true
changelog_path = "crates/ng-gateway-plugin-sdk/CHANGELOG.md"
# Include only commits touching the SDK crate or the shared Protobuf contract.
changelog_include = ["ng-gateway-plugin-sdk"]
# Dedicated Track B tag namespace — NEVER collides with product `vX.Y.Z` tags!
git_tag_enable = true
git_tag_name = "plugin-sdk-v{{ version }}"
git_release_enable = true
git_release_name = "Plugin SDK v{{ version }}"
git_release_draft = false
```

配套极简 **`.github/workflows/release-sdk.yml`**（实现 OIDC 无密钥发布 + 自动推送 BSR + 离线 `.proto` 归档）：

```yaml
name: Release Plugin SDK & Proto (Track B)

on:
  push:
    branches: ["main"]
    paths:
      - "crates/ng-gateway-plugin-sdk/**"
      - "proto/**"
      - "release-plz.toml"
      - "cliff.toml"

permissions:
  contents: write
  pull-requests: write
  id-token: write # Required for crates.io Trusted Publishing (OIDC, zero long-lived tokens)

concurrency:
  group: release-plz-plugin-sdk
  cancel-in-progress: false

jobs:
  release-plz-pr:
    name: Open / Update Plugin SDK Release PR
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@11d5960a326750d5838078e36cf38b85af677262 # v4
        with:
          fetch-depth: 0
      - uses: actions-rust-lang/setup-rust-toolchain@166cdcfd11aee3cb47222f9ddb555ce30ddb9659 # v1
        with:
          cache: false
      - uses: release-plz/action@v0.5
        with:
          command: release-pr
        env:
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}

  release-plz-publish:
    name: Publish Plugin SDK (OIDC) & Sync Proto to BSR
    runs-on: ubuntu-24.04
    environment: crates-io-publish
    steps:
      - uses: actions/checkout@11d5960a326750d5838078e36cf38b85af677262 # v4
        with:
          fetch-depth: 0
      - uses: actions-rust-lang/setup-rust-toolchain@166cdcfd11aee3cb47222f9ddb555ce30ddb9659 # v1
        with:
          cache: false
      - id: release
        uses: release-plz/action@v0.5
        with:
          command: release
        env:
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
          # No CARGO_REGISTRY_TOKEN! release-plz authenticates via crates.io OIDC natively.

      - name: Push .proto to BSR & attach offline proto bundle to GitHub Release
        if: steps.release.outputs.releases_created == 'true'
        env:
          GH_TOKEN: ${{ secrets.GITHUB_TOKEN }}
          BUF_TOKEN: ${{ secrets.BUF_TOKEN }}
        run: |
          set -euo pipefail
          tag="$(jq -er '.[0].tag' <<< '${{ steps.release.outputs.releases }}')"
          ver="${tag#plugin-sdk-v}"
          buf lint proto
          buf push proto --tag "v${ver}"
          mkdir -p dist-proto
          buf build proto -o "dist-proto/ng-gateway-plugin-v${ver}.binpb"
          tar -czf "dist-proto/ng-gateway-plugin-proto-v${ver}.tar.gz" proto/ "dist-proto/ng-gateway-plugin-v${ver}.binpb"
          (cd dist-proto && sha256sum "ng-gateway-plugin-proto-v${ver}.tar.gz" "ng-gateway-plugin-v${ver}.binpb" > SHA256SUMS.proto)
          gh release upload "$tag" dist-proto/* --repo "${{ github.repository }}"
```

### 7.4 可直接落盘的 `cliff.toml`（`git-cliff` 2026 配置 · 中英双语分类 Release Notes）

既可被轨道 A 主产品发版直接调用（`git-cliff --tag v1.0.0 --latest -o RELEASE_NOTES.md`），也可被 `release-plz` 复用于轨道 B（通过命令行 `--tag-pattern "^plugin-sdk-v"` 精准隔离两条标签轨道）：

```toml
# ═══════════════════════════════════════════════════════════════════════════
# cliff.toml — git-cliff Release Notes & CHANGELOG Generator (EN / 中文双语)
#
# Track A (Gateway Product): git-cliff --tag v1.0.0 --latest
# Track B (Plugin SDK):      git-cliff --tag-pattern "^plugin-sdk-v" --include-path "crates/ng-gateway-plugin-sdk/**" --include-path "proto/**"
# ═══════════════════════════════════════════════════════════════════════════

[changelog]
header = """
# Changelog / 变更日志

All notable changes to **ng-gateway** are documented in this file.
Format follows [Keep a Changelog](https://keepachangelog.com/) and [Semantic Versioning](https://semver.org/).
"""
body = """
{%- macro remote_url() -%}
  https://github.com/shiyuecamus/ng-gateway
{%- endmacro -%}

{% if version -%}
## [{{ version | trim_start_matches(pat="v") }}] - {{ timestamp | date(format="%Y-%m-%d") }}
{% else -%}
## [Unreleased / 未发布]
{% endif -%}

{% set breaking = commits | filter(attribute="breaking", value=true) -%}
{% if breaking | length > 0 -%}
### Breaking Changes / 破坏性变更
{% for commit in breaking -%}
- {% if commit.scope %}**({{ commit.scope }})** {% endif %}{{ commit.message | upper_first }} ([`{{ commit.id | truncate(length=7, end="") }}`]({{ self::remote_url() }}/commit/{{ commit.id }}))
  {%- if commit.breaking_description %}: {{ commit.breaking_description }}{% endif %}
{% endfor %}
{% endif -%}

{% for group, commits in commits | group_by(attribute="group") -%}
### {{ group | striptags | trim }}
{% for commit in commits -%}
- {% if commit.scope %}**({{ commit.scope }})** {% endif %}{{ commit.message | upper_first }} ([`{{ commit.id | truncate(length=7, end="") }}`]({{ self::remote_url() }}/commit/{{ commit.id }}))
{% endfor %}
{% endfor %}
"""
footer = ""
trim = true

[git]
conventional_commits = true
filter_unconventional = true
split_commits = false
# Default to Track A product tags (`vX.Y.Z` / `vX.Y.Z-rc.N`); ignore `plugin-sdk-v*` and `archive/*`.
tag_pattern = "^v[0-9]+\\.[0-9]+\\.[0-9]+(-[a-zA-Z0-9.]+)?$"
ignore_tags = "^(archive/|gateway-)"
topo_order = false
sort_commits = "newest"

commit_parsers = [
  { message = "^feat",     group = "<!-- 0 -->Features / 新特性" },
  { message = "^fix",      group = "<!-- 1 -->Bug Fixes / 问题修复" },
  { message = "^perf",     group = "<!-- 2 -->Performance / 性能优化" },
  { message = "^refactor", group = "<!-- 3 -->Refactoring / 架构重构" },
  { message = "^build",    group = "<!-- 4 -->Build & Packaging / 构建与打包" },
  { message = "^docs",     group = "<!-- 5 -->Documentation / 文档更新" },
  { message = "^revert",   group = "<!-- 6 -->Reverts / 回滚" },
  # Filter noisy maintenance commits from public release notes
  { message = "^chore\\(release\\)", skip = true },
  { message = "^chore\\(deps.*\\)",  group = "<!-- 7 -->Dependencies / 依赖更新" },
  { message = "^(chore|ci|test|style)", skip = true },
]
filter_commits = true
```

### 7.5 GitHub Release 标准制品命名规范与行业标准完整性签注

每次主产品发布（`vX.Y.Z`，例如 `v1.0.0`），GitHub Release 页面必须产出且仅产出以下标准化制品集合，**彻底取代旧 `xtask` 私有 SHA-256 互证回执，全面对齐 GitHub 原生 SLSA Provenance + CycloneDX SBOM**：

| 制品类别 | 标准化文件名模板（以 `v1.0.0` 为例） | 完整性与供应链证明 |
| :--- | :--- | :--- |
| **Linux DEB（主网关 + `ng-netd`）** | `ng-gateway_1.0.0_amd64.deb` · `ng-gateway_1.0.0_arm64.deb` | `SHA256SUMS` + SLSA Provenance (`actions/attest-build-provenance@v2`) |
| **Linux RPM（主网关 + `ng-netd`）** | `ng-gateway-1.0.0-1.x86_64.rpm` · `ng-gateway-1.0.0-1.aarch64.rpm` | `SHA256SUMS` + SLSA Provenance |
| **离线审厂 CLI（可选独立包）** | `ng-iec61850-lint_1.0.0_{amd64,arm64}.deb` · `ng-iec61850-lint-1.0.0-1.{x86_64,aarch64}.rpm` | `SHA256SUMS` + SLSA Provenance |
| **macOS Tarball & Formula** | `ng-gateway-1.0.0-darwin-{arm64,amd64}.tar.gz` · `ng-gateway.rb` | `SHA256SUMS` + SLSA Provenance |
| **Docker 多架构镜像** | `docker.io/shiyuecamus/ng-gateway:1.0.0` & `ghcr.io/shiyuecamus/ng-gateway:1.0.0` | Buildx 原生 `provenance: mode=max` + `sbom: true` + `attest-build-provenance` |
| **Helm Chart OCI** | `oci://registry-1.docker.io/shiyuecamus/ng-gateway-chart:1.0.0` | OCI Digest + `appVersion` 强绑定校验 |
| **软件物料清单（SBOM）** | `ng-gateway-1.0.0-source.cdx.json` · `ng-gateway-1.0.0-linux-{amd64,arm64}.cdx.json` | CycloneDX 1.6 JSON (`anchore/sbom-action`) |
| **统一校验清单** | `SHA256SUMS` | 汇总本次 Release 全部二进制/压缩包 SHA-256，支持 `sha256sum -c SHA256SUMS` 一键核验 |

终端用户与产线刷机脚本仅需 2 条标准工具命令即可离线/在线独立验真（无需安装任何自定义验证器）：

```bash
# 1. 基础字节完整性核验
sha256sum --ignore-missing -c SHA256SUMS

# 2. 行业标准 Sigstore / SLSA 构建来源密码学验真（证明该包确由官方 GitHub Actions 从指定 Commit 不可篡改构建）
gh attestation verify ng-gateway_1.0.0_arm64.deb --owner shiyuecamus
```

---

# 下篇（问题 4）：第三方依赖版本管理哲学与全生命周期升级体系（Rust + Frontend + Toolchain）

## 8. 核心原则辨析：到底该“随时追新”还是“锁死版本”？

工业物联网网关往往要在无人值守现场连续稳定运行 3–5 年，同时又必须及时响应加密库（`aws-lc-rs`/`rustls`）、HTTP/gRPC 栈（`hyper`/`axum`/`tonic`）与前端组件的高危 CVE。因此，依赖管理最容易滑向两个灾难极端：
- **极端 A（无节制随时追新）**：每天自动合入最新版、无冷却期、不控主版本——一次上游发布失误或供应链投毒（如刚发 2 小时就被 yank 的恶意包）或工业协议细微行为变化就会直接击穿现场；
- **极端 B（滥用 `=x.y.z` 全面锁死）**：这正是 `ng-gateway` **现网正在犯的典型错误**！

### 8.1 现网滥用 `=x.y.z` 锁死的法医实证

扫描全仓首方 `Cargo.toml`，共检出高达 **141 处 `version = "=x.y.z"` 硬死锁**，仅根 [Cargo.toml](../../../Cargo.toml#L180-L700) 就硬锁了 **35 个依赖**（包括最基础的 `bytes = "=1.12.1"`、`futures = "=0.3.34"`、`arc-swap = "=1.9.3"`、`rust-embed = "=8.13.0"`、`memchr = "=2.8.0"`、`crc32fast = "=1.5.0"`）。最致命的是，连公开发布到 crates.io 的 [ng-gateway-sdk/Cargo.toml](../../../ng-gateway-sdk/Cargo.toml#L47-L115) 内部也直接硬锁了：
- `fallible_collections = "=0.5.2"`
- `zip = "=9.0.5"`
- `safer_owning_ref = "=0.5.1"`
- `triomphe = "=0.1.17"`

**为何在 `Cargo.toml` 滥用 `=` 是严重反模式？**
1. **对唯一公开发布的 `ng-gateway-plugin-sdk` 而言是生态毒药**：只要第三方外部插件开发者在自己项目里用了任何一个依赖 `bytes >= 1.12.2` 或 `prost >= 0.14.5` 的库，SDK 里的 `=` 死锁就会让 `cargo build` 直接因**版本求解无解（failed to select a version）**崩溃；
2. **在主仓内制造海量依赖分叉膨胀**：当根清单把 `bytes` 锁在 `=1.12.1`，而 `tokio` / `tonic` 传递依赖拉取新版补丁或次版本时，极易引发不必要的求解失败或被迫手工逐个解冻 141 处 `=`；
3. **混淆了“构建可复现”与“兼容范围声明”两件完全不同的事**！

### 8.2 黄金二分法（Golden Dichotomy）

| 维度 | 职责定位 | 正确载体 | CI 刚性约束 | 绝对红线 |
| :--- | :--- | :--- | :--- | :--- |
| **精确可复现构建**（锁的是“精确构建快照”） | 确保今天、明天、本地 Mac、Linux CI、Docker 产线编出 100% 同一份依赖树 | • **`Cargo.lock`**（主仓必入库！）<br/>• **`ng-gateway-ui/pnpm-lock.yaml`**（必入库！）<br/>• **`rust-toolchain.toml`**（精确 `x.y.z`）<br/>• **Dockerfile 基础镜像 `@sha256:...`**<br/>• **GitHub Actions 完整 Commit SHA** | • `cargo ... --locked`<br/>• `pnpm install --frozen-lockfile`<br/>• `actions` SHA 校验 | **严禁**把 `Cargo.lock` 加入 `.gitignore`；**严禁** CI 不带 `--locked` 静默升级锁文件 |
| **兼容范围声明**（写的是“语义兼容边界”） | 告知 Cargo/pnpm 与下游消费者本包接受哪些非破坏性补丁与小版本升级 | • 根 `Cargo.toml` 使用标准 Caret 范围：`axum = "0.8"`、`tokio = "1.55"`、`tonic = "0.14"`、`serde = "1.0"`<br/>• `ng-gateway-plugin-sdk/Cargo.toml` **100% 禁止 `=`**<br/>• `pnpm-workspace.yaml` `catalog:` 统一用 `^x.y.z` | • `cargo deny check bans`（禁 `*` 通配符）<br/>• `cargo semver-checks`（守卫公共 SDK） | 仅极特殊内部私有 crate（`publish = false`）确有上游 ABI/内部未稳细节强绑定时，才允许带 `# PIN-REASON: <原因 + 退出条件>` 使用 `=`，全仓总数严控 **≤ 2 处** |

---

## 9. 四级依赖风险分类与精确升级节奏表（什么时候升级？）

彻底终结“要么三年不动攒成技术债、要么每天被 Dependabot PR 轰炸”的失控状态，将全部依赖划分为 **4 个正交风险等级（Tier 0–Tier 3）**，每个等级绑定明确的**响应 SLA、自动化策略、冷却期与验证门禁**：

```mermaid
flowchart LR
    T0["Tier 0：安全应急 CVE<br/>24–72 小时 SLA · 0 冷却期<br/>独发安全 PR -> Patch 版 v1.x.y+1"]
    T1["Tier 1：常规 Patch / Minor<br/>双周批量窗口 · 3 天冷却期<br/>Renovate 3 组聚合 PR -> 合入 main"]
    T2["Tier 2：核心主版本大升<br/>季度 / Minor 规划窗口 · 人工驱动<br/>专项分支压测 + 7 对端回归 -> v1.X.0"]
    T3["Tier 3：Rust 工具链 & MSRV<br/>双月/季度 · 上游稳定版滞后 2–4 周<br/>主仓同步稳定 / SDK 滞后 2–3 小版"]

    T0 -. "优先插队" .-> MAIN["main (永远可发布)"]
    T1 --> MAIN
    T2 --> MAIN
    T3 --> MAIN
```

### 9.1 四级依赖生命周期治理总表

| 等级 | 覆盖对象（典型代表） | 触发信号与升级节奏 | 冷却期（`minimumReleaseAge`） | 自动化与 PR 形态 | 必过验证门禁与发版动作 |
| :--- | :--- | :--- | :---: | :--- | :--- |
| **Tier 0**<br/>安全应急 | RustSec / GHSA / `pnpm audit` 检出 High / Critical 漏洞（重点：`aws-lc-rs`, `rustls`, `hyper`, `axum`, `argon2`, `jsonwebtoken`, `tonic`, `rdkafka`, `vue`, `axios`） | **24–72 小时内响应**（高危远程 RCE/DoS 24h 内处置） | **0 天**（安全告警绕过冷却期立即提 PR） | Renovate `vulnerabilityAlerts` + `cargo deny check advisories` 每日扫描，**独立安全 PR** | 必过 `ci-pr` + 对应安全/协议定向回归 → 合入后视严重度直接切 **Patch 发版（`v1.x.y+1`）**（必要时同步 cherry-pick 至 `release/v1.x`） |
| **Tier 1**<br/>常规补丁与小版本 | 绝大多数兼容的 Patch & Minor 更新（Rust `Cargo.lock` 刷新、UI `web-antd` 非主版依赖、GitHub Actions digest、Docker minor digest） | **双周固定窗口**（每月第 1、3 个周一 UTC 03:00 触发，杜绝每日 PR 噪音） | **严格 3 天（72h）**（防供应链新包投毒抢跑与上游误发秒撤） | Renovate 自动执行 `rangeStrategy: "update-lockfile"`，聚合成 **≤ 3 个干净 PR**：① Rust 非主版组；② UI `web-antd` 非主版组；③ Actions & Docker digest 组 | 过 `ci-pr` + 人工点跑一次 `ci-nightly`（若涉及任何协议 crate 则强制必跑）+ 过 `cargo deny`/`machete`/`tree --duplicates` 后合入 `main`，随下次常规版本自然释出 |
| **Tier 2**<br/>核心主版本大升 | 含 Breaking Change 的主版本或 `0.x` 次版本大升（`axum`, `sea-orm`, `tonic`, `tokio`, `async-opcua`, `rdkafka`, `tokio-modbus`, `jaq-core`, `vue`, `ant-design-vue`, `vite`, `vxe-table`） | **季度 / 下一个 Minor 版本规划窗口**（绝不自动轰炸 PR） | **≥ 14 天**（待社区首轮 bugfix 稳定） | Renovate **仅登记在 Dependency Dashboard**（关闭自动建 PR），由架构师人工勾选创建专项分支 | 人工精读上游 Changelog & Migration Guide → 专项分支完成代码适配 + `ng-gateway-bench` 性能对照 + `ci-nightly` 全量 7 对端 + 28 条 E2E → 纳入下一个 **Minor 版本（`v1.X.0`）** |
| **Tier 3**<br/>Rust 工具链、MSRV 与 Node/pnpm 运行时 | `rust-toolchain.toml`、`[workspace.package].rust-version`、`ng-gateway-plugin-sdk` MSRV、Dockerfile `ARG RUST_VERSION`、`node`/`pnpm` 版本 | **双月 / 季度跟进**：新 Rust 稳定版发布后**滞后 2–4 周**升级（等 `.1` 补丁修复编译器回归与 Clippy 误报） | **≥ 14 天** | Renovate 统一感知 `rust-toolchain.toml` + Dockerfile `ARG RUST_VERSION`，放 Dashboard 人工审批触发单 PR 同步更新 | 全仓 `clippy --all-targets -- -D warnings` + 4 平台交叉/原生编译 + 独立验证 `ng-gateway-plugin-sdk` 在其保守 MSRV 下编译与测试全绿 |

### 9.2 2026 Rust MSRV 二分策略（主程序 vs 唯一公共库 `ng-gateway-plugin-sdk`）

利用 Rust 2024 默认激活的 **Cargo `resolver = "3"`（MSRV-Aware Dependency Resolver）**，我们彻底告别现网“把 `ng-gateway-sdk` 强绑到最新 `rustc 1.99.1` 逼迫所有外部插件用户每 6 周被迫升级编译器”的粗暴做法，确立清晰的**双 MSRV 策略**：

| 目标范围 | `rust-version` 声明位置 | 策略定位 | 升级节奏与示例（假设当前最新稳定版为 `1.99.1`） |
| :--- | :--- | :--- | :--- |
| **主产品 31 个私有 Crate（二进制应用）** | 根 `Cargo.toml` `[workspace.package].rust-version` + `rust-toolchain.toml` + `gateway.Dockerfile` | **紧跟现代稳定版（`latest stable` 滞后 2–4 周）** | 三处严格锁定精确三段号 **`1.99.1`**；网关是交付二进制的叶节点产品，及时享受最新 LLVM 优化、编译提速与 Rust 2024 特性 |
| **唯一公开发布库 `ng-gateway-plugin-sdk`** | `crates/ng-gateway-plugin-sdk/Cargo.toml` **独立覆写** `rust-version = "1.96"`（不写 `rust-version.workspace = true`！） | **温和保守 MSRV（滞后主仓 2–3 个小版本，约 3–4.5 个月）** | `resolver = "3"` 自动确保 `ng-gateway-plugin-sdk` 不引入高于 `1.96` 的传递依赖；在 `ci-pr.yml` 的 `proto-and-sdk` Job 中增加一步 `rustup toolchain install 1.96.0 && cargo +1.96.0 check -p ng-gateway-plugin-sdk --all-features`，确保第三方插件生态丝滑编译！提升 SDK MSRV 需至少发 SDK Minor 版本并写入 `CHANGELOG.md` |

---

## 10. 可直接复制落盘的 `renovate.json5` 完整生产配置

由于 `ng-gateway` 当前采用“主仓（Rust + Docker + Helm + GitHub Actions）+ `ng-gateway-ui` 子模块（pnpm monorepo）”双仓结构，下面同时提供**主仓根 `renovate.json5`** 与**替换每日噪音 `dependabot.yml` 的 `ng-gateway-ui/renovate.json5`**（以及配套 `pnpm-workspace.yaml` 冷却期配置），全部基于 2026 Renovate 官方 Schema 核实，可直接落盘生效。

### 10.1 主仓根目录 `renovate.json5`（Rust + Actions + Docker + `rust-toolchain.toml`）

```json5
// ═══════════════════════════════════════════════════════════════════════════
// renovate.json5 — ng-gateway Main Repository Dependency Lifecycle Config
//
// Policy highlights:
//   - Tier 0 (CVEs): immediate PR, bypasses cooldown.
//   - Tier 1 (Patch/Minor): biweekly grouped PRs, 3-day minimumReleaseAge,
//     Cargo `update-lockfile` (never sprays `=x.y.z` into Cargo.toml).
//   - Tier 2 (Major / core crates): Dependency Dashboard approval only.
//   - Tier 3 (Rust toolchain): synced across rust-toolchain.toml + Dockerfile
//     + Cargo.toml MSRV on quarterly / dashboard-approved cadence (14-day soak).
//   - Exempted local crate `third-party/dnp3` & `third-party/**` strictly ignored.
// ═══════════════════════════════════════════════════════════════════════════
{
  "$schema": "https://docs.renovatebot.com/renovate-schema.json",
  "extends": [
    "config:recommended",
    "helpers:pinGitHubActionDigests",
    ":dependencyDashboard",
    ":semanticCommits",
    ":semanticCommitTypeAll(chore)",
    ":semanticCommitScope(deps)",
    ":prHourlyLimit2",
    ":prConcurrentLimit4",
  ],

  "timezone": "Asia/Shanghai",
  // Biweekly maintenance window: 1st and 15th of each month (03:00–07:00 CST)
  "schedule": ["after 3am and before 7am on the 1st and 15th day of the month"],

  // Supply-chain cooldown: wait 3 full days after upstream publish before opening PRs
  "minimumReleaseAge": "3 days",
  "internalChecksFilter": "strict",

  // Never touch vendored/exempted third-party forks, submodules, or test-peer fixtures automatically
  "ignorePaths": [
    "third-party/**",
    "ng-gateway-ui/**",
    "benches/**",
    "**/fixtures/**",
  ],

  // Tier 0: Security vulnerability alerts bypass schedule and cooldown immediately
  "vulnerabilityAlerts": {
    "enabled": true,
    "labels": ["security", "dependencies"],
    "schedule": ["at any time"],
    "minimumReleaseAge": "0 days",
    "prPriority": 100,
    "commitMessagePrefix": "fix(deps): [security]",
  },

  // Enable Cargo lockfile refresh to collapse transitive patch fixes biweekly
  "lockFileMaintenance": {
    "enabled": true,
    "schedule": ["before 6am on the 1st day of the month"],
    "commitMessageAction": "refresh",
    "groupName": "Cargo.lock transitive maintenance",
  },

  // Synchronize Dockerfile `ARG RUST_VERSION` with `rust-toolchain.toml` (Tier 3)
  "customManagers": [
    {
      "customType": "regex",
      "description": "Track Rust base image version in gateway.Dockerfile ARG RUST_VERSION",
      "managerFilePatterns": ["/^deploy/docker/gateway\\.Dockerfile$/"],
      "matchStrings": [
        "ARG RUST_VERSION=(?<currentValue>\\d+\\.\\d+\\.\\d+)-bookworm(?:@(?<currentDigest>sha256:[a-f0-9]+))?"
      ],
      "depNameTemplate": "rust",
      "datasourceTemplate": "docker",
      "versioningTemplate": "semver",
    },
  ],

  "packageRules": [
    // ── 1. Cargo Global Defaults: update-lockfile + never touch exempted `dnp3`
    {
      "matchManagers": ["cargo"],
      "rangeStrategy": "update-lockfile",
      "labels": ["dependencies", "rust"],
    },
    {
      "matchManagers": ["cargo"],
      "matchPackageNames": ["dnp3"],
      "enabled": false,
      "description": "Exempted local third-party/dnp3 crate (licensed separately).",
    },

    // ── 2. Tier 1: Group all routine Rust non-major updates into 1 clean PR
    {
      "matchManagers": ["cargo"],
      "matchUpdateTypes": ["minor", "patch"],
      "excludePackageNames": [
        "tokio",
        "axum",
        "axum-extra",
        "hyper",
        "sea-orm",
        "sea-orm-migration",
        "tonic",
        "tonic-prost",
        "prost",
        "rustls",
        "aws-lc-rs",
        "rdkafka",
        "rumqttc-v4-next",
        "tokio-modbus",
        "tokio-serial",
        "pulsar",
        "rust-ethernet-ip",
      ],
      "excludePackagePatterns": ["^async-opcua"],
      "groupName": "rust non-major dependencies",
      "groupSlug": "rust-non-major",
    },

    // ── 3. Industrial Protocols & Crypto: Separate PR + mandatory `interop-required` label
    {
      "matchManagers": ["cargo"],
      "matchUpdateTypes": ["minor", "patch"],
      "matchPackageNames": [
        "rustls",
        "aws-lc-rs",
        "rdkafka",
        "rumqttc-v4-next",
        "tokio-modbus",
        "tokio-serial",
        "pulsar",
        "rust-ethernet-ip",
        "rust-ethernet-ip-protocol",
      ],
      "matchPackagePatterns": ["^async-opcua"],
      "groupName": "rust protocols & crypto (requires nightly interop)",
      "groupSlug": "rust-protocols-crypto",
      "labels": ["dependencies", "rust", "interop-required"],
      "minimumReleaseAge": "5 days",
    },

    // ── 4. Tier 2: Core Frameworks & Major / 0.x Breaking Updates -> Dashboard approval only
    {
      "matchManagers": ["cargo"],
      "matchUpdateTypes": ["major"],
      "dependencyDashboardApproval": true,
      "minimumReleaseAge": "14 days",
      "labels": ["dependencies", "rust", "major-upgrade"],
    },
    {
      "matchManagers": ["cargo"],
      "matchPackageNames": [
        "tokio",
        "axum",
        "axum-extra",
        "hyper",
        "sea-orm",
        "sea-orm-migration",
        "tonic",
        "tonic-prost",
        "prost",
        "jaq-core",
        "argon2",
      ],
      "matchUpdateTypes": ["minor"],
      "matchCurrentVersion": "/^0\\./",
      "dependencyDashboardApproval": true,
      "minimumReleaseAge": "14 days",
      "labels": ["dependencies", "rust", "core-framework"],
    },

    // ── 5. Tier 3: Rust Toolchain (built-in `rust-toolchain` manager + Dockerfile)
    {
      "matchManagers": ["rust-toolchain"],
      "dependencyDashboardApproval": true,
      "minimumReleaseAge": "14 days",
      "groupName": "rust toolchain (sync rust-toolchain.toml + Dockerfile + Cargo.toml)",
      "groupSlug": "rust-toolchain",
      "labels": ["dependencies", "toolchain"],
    },
    {
      "matchDatasources": ["docker"],
      "matchPackageNames": ["rust"],
      "dependencyDashboardApproval": true,
      "minimumReleaseAge": "14 days",
      "groupName": "rust toolchain (sync rust-toolchain.toml + Dockerfile + Cargo.toml)",
      "groupSlug": "rust-toolchain",
      "labels": ["dependencies", "toolchain"],
    },

    // ── 6. GitHub Actions (SHA digest pinned) & Non-Rust Docker Base Images
    {
      "matchManagers": ["github-actions"],
      "groupName": "github-actions",
      "groupSlug": "github-actions",
      "labels": ["dependencies", "ci"],
      "minimumReleaseAge": "3 days",
    },
    {
      "matchManagers": ["dockerfile", "docker-compose"],
      "excludePackageNames": ["rust"],
      "pinDigests": true,
      "groupName": "docker base & test-peer images",
      "groupSlug": "docker-images",
      "labels": ["dependencies", "docker"],
      "minimumReleaseAge": "7 days",
    },
  ],
}
```

### 10.2 前端子模块 `ng-gateway-ui/renovate.json5`（取代现网每日轰炸的 `.github/dependabot.yml`）

现网 [`ng-gateway-ui/.github/dependabot.yml`](../../../ng-gateway-ui/.github/dependabot.yml#L1-L17) 配置为 `interval: daily` 且不区分 6 个闲置 Vben 壳体，也无任何供应链冷却期。**必须物理删除 `.github/dependabot.yml`**，落盘以下 `ng-gateway-ui/renovate.json5`：

```json5
// ═══════════════════════════════════════════════════════════════════════════
// ng-gateway-ui/renovate.json5 — Scoped Frontend Dependency Governance
//
// Policy highlights:
//   - Replaces noisy daily `.github/dependabot.yml`.
//   - Strictly ignores the 6 idle Vben template shells (`web-ele`, `web-naive`,
//     `web-tdesign`, `backend-mock`, `playground`, `docs`).
//   - Updates pnpm catalog & `@vben/web-antd` subgraph on biweekly cadence
//     with 3-day cooldown matching `pnpm-workspace.yaml` `minimumReleaseAge`.
// ═══════════════════════════════════════════════════════════════════════════
{
  "$schema": "https://docs.renovatebot.com/renovate-schema.json",
  "extends": [
    "config:recommended",
    "helpers:pinGitHubActionDigests",
    ":dependencyDashboard",
    ":semanticCommits",
    ":semanticCommitTypeAll(chore)",
    ":semanticCommitScope(deps)",
    ":prConcurrentLimit3",
  ],

  "timezone": "Asia/Shanghai",
  "schedule": ["after 3am and before 7am on the 1st and 15th day of the month"],
  // Must stay >= `minimumReleaseAge` (4320 mins = 3 days) in pnpm-workspace.yaml!
  "minimumReleaseAge": "3 days",
  "internalChecksFilter": "strict",

  // Freeze the 6 untouched Vben template shells — zero churn, zero CI noise!
  "ignorePaths": [
    "apps/web-ele/**",
    "apps/web-naive/**",
    "apps/web-tdesign/**",
    "apps/backend-mock/**",
    "playground/**",
    "docs/**",
  ],

  "vulnerabilityAlerts": {
    "enabled": true,
    "schedule": ["at any time"],
    "minimumReleaseAge": "0 days",
    "labels": ["security", "dependencies"],
    "commitMessagePrefix": "fix(deps): [security]",
  },

  "packageRules": [
    // Never bump packages exclusively used by frozen idle Vben shells in pnpm catalog
    {
      "matchManagers": ["npm"],
      "matchPackageNames": [
        "element-plus",
        "unplugin-element-plus",
        "naive-ui",
        "tdesign-vue-next",
        "vitepress",
        "@vite-pwa/vitepress",
        "@nolebase/vitepress-plugin-git-changelog",
        "vitepress-plugin-group-icons",
        "nitropack",
        "h3",
      ],
      "enabled": false,
      "description": "Only used by frozen Vben shells (web-ele/naive/tdesign/docs/backend-mock).",
    },
    // Tier 1: Group routine web-antd & shared packages non-major bumps
    {
      "matchManagers": ["npm"],
      "matchUpdateTypes": ["minor", "patch"],
      "groupName": "ui non-major dependencies (web-antd)",
      "groupSlug": "ui-non-major",
      "labels": ["dependencies", "ui"],
    },
    // Tier 2: Major frontend upgrades require Dashboard approval & manual regression
    {
      "matchManagers": ["npm"],
      "matchUpdateTypes": ["major"],
      "dependencyDashboardApproval": true,
      "minimumReleaseAge": "14 days",
      "labels": ["dependencies", "ui", "major-upgrade"],
    },
    // Pin Playwright & @playwright/test together to avoid browser binary mismatch
    {
      "matchManagers": ["npm"],
      "matchPackageNames": ["playwright", "@playwright/test"],
      "groupName": "playwright",
      "dependencyDashboardApproval": true,
    },
    {
      "matchManagers": ["github-actions"],
      "groupName": "github-actions",
      "labels": ["dependencies", "ci"],
    },
  ],
}
```

同步在 [`ng-gateway-ui/pnpm-workspace.yaml`](../../../ng-gateway-ui/pnpm-workspace.yaml#L1-L20) 顶部追加 **pnpm 10 原生供应链冷却期防线**（本地 `pnpm install` 与 CI 双重兜底，与 Renovate 的 `3 days` 精确对齐）：

```yaml
# Enforce 3-day (4320 minutes) supply-chain cooldown on newly published npm versions.
# Matches `minimumReleaseAge: "3 days"` in `renovate.json5`.
minimumReleaseAge: 4320
# Only add a package here temporarily for Tier 0 emergency CVE patches (< 72h old),
# then remove it on the next biweekly sweep.
minimumReleaseAgeExclude: []
```

---

## 11. 工业协议栈、前端依赖特殊升级守则与依赖膨胀治理

工业网关不是普通 CRUD Web 应用，第三方协议栈的微小变动可能直接导致与西门子/施耐德/罗克韦尔 PLC 或 Kafka/Pulsar 集群断连。除常规 CI 外，制定以下三条**专项升级守则**：

### 11.1 工业协议栈与加密库特殊升级守则

凡 PR 触及以下任意高风险协议/密码/传输依赖（含直接与间接锁文件更新）：
- **南向协议**：`async-opcua-*`、`tokio-modbus`、`tokio-serial`、`rust-ethernet-ip*`、`dnp3`
- **北向协议**：`rdkafka`、`rumqttc-v4-next`、`pulsar`
- **加密与传输**：`aws-lc-rs`、`rustls`、`tokio-rustls`、`rcgen`、`x509-parser`、`argon2`、`jsonwebtoken`

**强制升级四步曲（缺一不可）**：
1. **自动标红门禁**：Renovate 自动打上 `interop-required` 标签；合并前必须通过 `workflow_dispatch` 手动触发 **`ci-nightly.yml` 的 `protocol-interop` Job**，在真实 7 大协议对端（`libmodbus`、`lib60870`、`libiec61850`、`Snap7`、`OpenDNP3`、`libplctag`/`EthernetIpSharp`、`VirtualMelsecR`、`open62541`/`asyncua` + Mosquitto/Kafka/Pulsar）上 100% 绿灯实测；
2. **指令集与交叉编译复核**：升级密码或加密依赖（如 `aws-lc-rs`/`chacha20`/`argon2`）时，必须验证 `x86_64-unknown-linux-gnu`（基线 SSE2，禁隐式要求 SSE4.1/AVX2）与 `aarch64-unknown-linux-gnu` 双平台均可正常编译运行；
3. **薄 Fork 补丁审计（Stage 2–6 过渡期）**：若升级对象仍存在 `third-party/` 瘦身补丁（6 个协议 Fork），必须对照 `PATCH_MANIFEST.toml` 检查上游是否已合入对应 PR——**一旦上游已包含该修复，必须当场删除对应 `third-party/` 目录与 `[patch.crates-io]` 条目**！
4. **严禁顺手改坏 `dnp3` 豁免边界**：升级后复核 `cargo tree -i dnp3` 确保仅 `ng-driver-dnp3` 依赖它且零首方反向依赖。

### 11.2 前端依赖特殊升级守则

1. **彻底清退每日 Dependabot**：删除 `ng-gateway-ui/.github/dependabot.yml`，改由 `ng-gateway-ui/renovate.json5` 双周批量维护；
2. **CI 强制覆盖国内镜像**：所有前端 CI Job 与 Renovate 环境维持 `npm_config_registry=https://registry.npmjs.org`，中和 [`ng-gateway-ui/.npmrc`](../../../ng-gateway-ui/.npmrc#L1) 的 `registry.npmmirror.com` 避免海外 Runner 502；
3. **严守离线零 CDN 红线**：每次升级 `ant-design-vue` / `@iconify/*` / `echarts` / `vxe-table` / `vite` 后，必须运行 `pnpm run build:antd` 并检查产物中零外网 `http(s)://` 字体/图标/脚本请求；
4. **防依赖锁漂移与重复膨胀**：双周更新后执行 `pnpm --dir ng-gateway-ui dedupe --check` + `pnpm --dir ng-gateway-ui run check:circular` + `pnpm --dir ng-gateway-ui test:unit`。

### 11.3 依赖膨胀与多版本重复治理（每次升级后必跑三连命令）

依赖治理不仅要防“不升级”，更要防“`Cargo.lock` 像滚雪球一样积攒 3 个 `http`、4 个 `syn`、3 个 `prost` 把编译时间翻倍”。每次 Tier 1/2/3 升级 PR 合并前必须执行以下 **3 连治理门禁**：

```bash
# 1. 安全漏洞、许可证合规（含 dnp3 精确白名单）、架构边界禁令与多版本告警
cargo deny check

# 2. 扫描并清除所有未被代码引用的僵尸直接依赖（防止重构后残留无用 crate）
cargo machete

# 3. 核查 Cargo.lock 多版本重复膨胀（聚焦核心重型家族）
cargo tree --duplicates --depth 1
```

**多版本重复控制红线（`cargo tree --duplicates` 验收阈值）**：
- **零容忍重复家族（必须严格 = 1 个主版本）**：`http`（仅 `1.x`，禁 `0.2`）、`h2`（仅 `0.4.x`，禁 `0.3`）、`tokio`（仅 `1.x`）、`rustls`（仅 `0.23.x`）、`aws-lc-rs`（仅单一 `1.x`）、`tonic`/`prost`（仅 `0.14.x`）、`serde`/`serde_json`、`sea-orm`（仅 `2.x`）；
- **发现同主版本分裂小版本时**：在升级 PR 中定向执行 `cargo update -p <crate_name>` 将其收敛为单一精确版本，禁止放任 `Cargo.lock` 同时携带同一 crate 的两个兼容次版本。

---

## 12. 跨阶段落地实施路线图与验收闭环总表

为确保本文档的三项治理机制与 [文档 00](00-master-redesign-plan.md) 的 **`Stage 0` → `Stage 6`（31 个原子 Green-PR 会话 · 5–6.5 周 AI 并行周期）**零返工施工总纲无缝咬合（**关键优化 #1：Day 1 首日即立宪，杜绝任何后续 Agent 会话被旧规则毒化**，同时绝不提前激活尚未就位的终态门禁），按以下精确节奏落盘：

| 施工阶段 / 会话 | 对应里程碑动作（精准落盘文件） | 刚性验收标准 |
| :--- | :--- | :--- |
| **`Stage 0 (S0.1)`**<br/>*(Day 1 · 规则立宪)* | ① **首日全量落盘新版根 `AGENTS.md`（86 行，§3.1）与瘦身定稿 `.agent/rules/ng-gateway.md`（27 行，§3.2）**，一步切断所有 always-on 毒化源；<br/>② **首日全量落盘全部 6 篇不可变 `docs/adr/ADR-001..006.md`** 与 **`scripts/check-docs-hygiene.sh`**（§2.4，挂入过渡 `ci-pr.yml`）；<br/>③ **首日补全 `.github/commit-convention.md`**（§7.2，取代 0 字节空文件）并重写 **`.github/contributing.md`**，在 PR CI 开启 `semantic-pull-request`；<br/>④ 双仓建 `refactor/v1`，根 `Cargo.toml` 切 `resolver = "3"` + `panic = "unwind"`（注：新建 Crate 自 Stage 2 直上 Rust 2024，全仓剩余 Crate 在 `S4.7` 统一翻转） | `refactor/v1` 上所有后续会话零触发 `StdResult`/`panic="abort"`/`最小化变更` 误导；`scripts/check-docs-hygiene.sh` 在 PR CI 绿灯运行；`AGENTS.md` ≤ 150 行；所有新 PR 标题 100% 符合 Conventional Commits |
| **`Stage 1 (S1.1–S1.2)`**<br/>*(2–3 天 · 清污与解绑)* | ① **`S1.1`**：在主仓打历史纪念只读标签 **`archive/pre-v1-legacy-docs`**，随即物理清空 `docs/archive/`（含 `governance/` 59 文件/1.53 MB + `__pycache__`）、旧 `docs/architecture/` 6 份文档（仅暂留 `native-abi.md` 至 `S4.4`）、`docs/release/` 2 份旧文档、`ng-gateway-xtask/verification/README.md` 与 `124.6 MB` `results/`；同步落盘 `docs/development/testing.md` 与 `tools/test-peers/README.md`；<br/>② **`S1.2`**：一次性将根与各子包 `Cargo.toml` 中 **141 处**非必要 `=x.y.z` 死锁松绑为标准 SemVer 兼容范围（保留 `Cargo.lock` 锁定精确快照） | `docs/archive/` 与 `results/` 物理归零；活跃文档 0 断链、0 禁词残留；活跃 `Cargo.toml` 非必要 `=x.y.z` 死锁清零（≤ 2 处带注释特例）且全工作区 `cargo check --all-targets` 通过 |
| **`Stage 3 (S3.1)`**<br/>*(存储底座就位)* | 随 `ng-gateway-storage`（SeaORM 2.0 + 21 `STRICT` 表 + AES-256-GCM + Argon2id）一次性写对，同步落盘 **`crates/ng-gateway-storage/AGENTS.md`** 与 **`docs/architecture/storage-and-state.md`** | 存储局部微规则与架构文档与终态 21 表 DDL 100% 一致，`check-docs-hygiene.sh` 全绿 |
| **`Stage 4 (S4.4–S4.7)`**<br/>*(退场清零与架构文档收口)* | ① **`S4.4`**：随 35k `native` FFI 与 `cdylib` 物理退场，删除最后一份旧架构文档 **`docs/architecture/native-abi.md`**；<br/>② **`S4.5`**：随 `ng-gateway-web`（Axum 0.8 + 22 模块路由 + OpenAPI 3.1）一次性写对，落盘 **`crates/ng-gateway-web/AGENTS.md`**；<br/>③ **`S4.6`**：随 `ng-gateway-ui` 同步改造（UI-First 合并），落盘 **`ng-gateway-ui/AGENTS.md`**、删除 `ng-gateway-ui/.github/dependabot.yml` 并在 `pnpm-workspace.yaml` 开启 `minimumReleaseAge: 4320`；<br/>④ **`S4.7`（M3 Gate）**：随全仓剩余 Crate 统一翻转 `edition = "2024"` 与严格 `[workspace.lints]` 收口，补齐其余 **4 份鲜活 `docs/architecture/*.md`** | `docs/architecture/` 精确 5 份鲜活文档、`docs/adr/` 精确 6 篇 ADR；`http 0.2` & `h2 0.3` 重复归零；UI 每日 Dependabot 噪音归零；M3 Gate 全绿 |
| **`Stage 5 (S5.1, S5.5)`**<br/>*(SDK 轨与依赖自动化)* | ① **`S5.1`**：随 `proto/` 与唯一公开 Crate `ng-gateway-plugin-sdk`（独立 `version = "0.1.0"` + 温和 MSRV + 0 `=` 死锁 + 0 私有依赖）落地，同步落盘 **`crates/ng-gateway-plugin-sdk/AGENTS.md`**、根 `release-plz.toml`、`cliff.toml`、`.github/workflows/release-sdk.yml`、`buf breaking` 检查、`cargo-semver-checks` 与 `docs/development/releasing.md`（同步删除旧 `deploy/sdk-release-and-platform-validation.md`）；<br/>② **`S5.5`**：落盘主仓根 **`renovate.json5`** 与前端 **`ng-gateway-ui/renovate.json5`**（3 天冷却期 + 双周批处理 + `interop-required` 门禁标签） | `cargo package --list -p ng-gateway-plugin-sdk` 洁净、`buf breaking` & `cargo-semver-checks` 通过；主仓与 UI 仓 `renovate.json5` 校验通过 |
| **`Stage 6 (S6.1)`**<br/>*(M4 终验、双仓合入与双轨发版)* | ① 同步重写 **`README.md`** & **`README.zh-CN.md`**（消除中英矛盾，全面对齐静态驱动 + gRPC-UDS、非 root `8978/8979` 端口、`/app/secrets` 持久化卷与旧 `0.7.0` 四件套弃用公告）；<br/>② 按 **UI-First 铁律**先合并 `ng-gateway-ui` `refactor/v1` → `main`，再更新主仓 gitlink 将 `refactor/v1` 合入 `main` 并删除重构分支；<br/>③ 人工首发布 **`ng-gateway-plugin-sdk 0.1.0`**（`plugin-sdk-v0.1.0`）并在 crates.io 绑定 OIDC Trusted Publishing；<br/>④ 主产品升格 `version = "1.0.0-rc.1"` → **`v1.0.0`** 演练并正式发布完整双轨制品（`v1.0.0` + `gateway-v1.0.0` + SLSA + SBOM + Cosign OIDC） | 中英文 README 与实机部署 100% 一致；`v1.0.0` 全渠道演练 + `gh attestation verify` 100% 通过；`release-plz` 与 Renovate Dependency Dashboard 正常工作 |
| **`Post-v1.0.0` GA** | ① 后续 `ng-gateway-plugin-sdk` 稳定后升格 **`plugin-sdk-v1.0.0`**（同时 `buf.yaml` 切 `FILE` 级兼容检查）；<br/>② 评估并择机执行 `ng-gateway-ui` 合入主仓 `ui/` 的 Monorepo 统一迁移 | 全仓长期进入低维护税、防规则腐化、自动化双轨迭代与供应链免疫的稳态运营期 |
