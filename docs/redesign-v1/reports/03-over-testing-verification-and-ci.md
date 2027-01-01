# ng-gateway 深度架构审计报告 —— 维度 3：过度测试、过度验收、繁琐 CI 与常量摘要校验

> **审计范围**：全仓测试体系、`ng-gateway-xtask`（含 `semantic/`、`peers/`、`verification/`）、GitHub Actions CI/CD（`check-build.yml` / `release-publish.yml`）、本地验证链路及全仓 SHA-256 摘要/历史基线硬编码校验体系。  
> **审计原则**：只读审计、零妥协重构视角、实事求是保留真正不可替代的质量防线。

---

## 执行摘要（Executive Summary）

`ng-gateway` 当前面临严重的**“验证基础设施反客为主”**危机：一套原本用于保障工业物联网网关可靠性的质量工程体系，已经演变成了一个比网关核心业务还庞大的**“司法取证与区块链公证系统”**，成为拖垮日常研发效率的最大头号瓶颈。

### 核心量化事实一览

| 关键维度 | 当前实测数据 | 核心问题定性 |
|---|---|---|
| **首方 Rust 代码倒挂** | 生产代码 **449,944 行**（49.8%）vs 测试+`xtask` **452,964 行**（50.2%） | 为验证 45 万行网关代码，维护了超 45.3 万行测试与验证框架，验证体量超过产品本体 |
| **`ng-gateway-xtask` 巨兽** | **503 个 `.rs` 文件 / 169,406 行**（含 **590 个元测试**）+ `verification/` **320,658 行 / 132.2 MB** | 单一个任务工具 crate 比最大业务 crate `ng-gateway-core`（生产 78,744 行）大 **2.15 倍** |
| **自研准编译器重复造轮子** | `architecture/` + `semantic/` 共 **~30,500 行**（整包引入 `rust-analyzer` HIR 引擎，预算 750 秒） | 根 `Cargo.toml` 仅配置了 1 条 Clippy lint，零使用 `cargo-deny`/`machete`/`semver-checks`/`nextest` |
| **研发精力严重被验收吞噬** | 近 100 次提交 **45%** 改动 xtask/CI；近 25 次提交 **80%（20/25）** 主题为 `verification`/`ci` | 研发陷入“改产品代码 → 触发哈希/注册表爆炸 → 写多轮提交伺候验收工具”的死循环 |
| **CI 流水线严重超重** | `check-build.yml` **1,040 行**；常规 PR 跑 4 Job（`engineering` 超时配额 **300 分钟**）；完整资格 **11 组上游 + 12 份终态回执**，总配额超 **100 机时** | 无 `sccache`、无 `nextest`、无 `lld`/`mold`、无路径过滤，云端锁死 `CARGO_BUILD_JOBS=2`，前 3 Job 甚至 `cache: false` |
| **摘要崇拜与防篡改执念** | 本地 `verification/results/` 堆积 **101 目录 / 124.63 MB / 383,494 条 SHA-256**；源码/配置中硬编码上千处 SHA-256 与历史 Git Commit | 用“对抗恶意内部攻击者”的威胁模型防自己的 CI 和单元测试，连删一行 `console.log` 或 `use` 偏移 19 字节都触发全链报错 |

### 一句话根本诊断与重建目标

- **根本病根**：混淆了**“面向外部不可信供给者的供应链安全（SLSA）”**与**“项目内部开发迭代的工程质量保障”**，把 Git 已经天然解决的版本追溯、Cargo 已经天然解决的锁校验、Rustc/Clippy 已经天然解决的静态分析，用十几万行 Rust 代码和上千条硬编码 SHA-256 强行手工重造了一遍。
- **重建目标**：
  1. **保留真正高价值的防线**：真实协议对端互操作（`libmodbus`/`lib60870`/`libiec61850`/`open62541`/`opendnp3`/`snap7`/Broker）、核心状态机/协议编解码/数据库事务与查询计划回归、C/Rust ABI 实时编译布局探针、精选主链路 E2E、实用构建与多平台打包 CLI。
  2. **彻底砍除官僚主义与自证陷阱**：将 `ng-gateway-xtask` 从 **169,406 行**瘦身至 **< 6,000 行**（削减 **96%+**）；废除 31 条自创准编译器审计、376 项精确 libtest 路径注册表、11 版 `browser-cases` 区块链、7 版 `resource-contracts` 字节偏移逆推、双容器 `strace` 解释器隔离、24 小时稳定性/AB-BA 热锁门禁与内部 SHA-256 回执签收。
  3. **切换到现代 Rust 生态标准栈**：`[workspace.lints]` + `cargo-deny` + `cargo-machete` + `cargo-semver-checks` + `cargo-nextest` + `sccache` + `lld`/`mold` + GitHub 原生 `attest-build-provenance` / `cargo-cyclonedx`，打造 **PR 5–10 分钟、Nightly 30–45 分钟、Tag 自动发布**的极简高效工程流水线。

---

## 一、全仓测试与验证代码体量精准量化盘点

### 1.1 全仓代码与验证资产分布总表

以下数据通过遍历工作区全部文件精准切分统计（排除 `target/`、`.git/`、`node_modules/`）：

| 资产类别 | 文件数 | 代码行数 (LOC) | `#[test]` / `#[tokio::test]` 数 | 占首方 Rust 比例 | 备注 / 磁盘占用 |
|---|---:|---:|---:|---:|---|
| **首方产品生产代码**（不含 `xtask`/`bench`/`tests`） | 1,403 | **449,944** | 0 | **49.83%** | 真正交付运行在用户网关上的 Rust 代码 |
| 首方产品内联单元测试（`#[cfg(test)]`） | — | 51,187 | 1,029 | 5.67% | 位于生产 `.rs` 文件内的测试模块 |
| 首方产品独立/集成测试（`tests/` & `*_test.rs`） | 501 | 226,464 | 2,589 | 25.08% | 产品测试总计 **277,651 行**（测试/生产比 **0.62:1**） |
| 公共测试支撑（`tests/support`） | 9 | 1,475 | 0 | 0.16% | 共享夹具 |
| 性能基准 crate（`ng-gateway-bench`） | 17 | 4,411 | 12 | 0.49% | 压测工具与工作负载生成 |
| `ng-gateway-xtask/src`（验证引擎实现） | 286 | 118,487 | 273 | 13.12% | 不含内联测试块 |
| `ng-gateway-xtask/src`（内联测试） | — | 11,555 | *(计入上行)* | 1.28% | 测试验证引擎的内联测试 |
| `ng-gateway-xtask/tests`（夹具与元测试） | 154 | 20,432 | 281 | 2.26% | “测试验收工具是否防篡改”的元测试 |
| `ng-gateway-xtask/peers`（独立协议/AP 对端） | 41 | 13,206 | 33 | 1.46% | Rust 对端辅助程序 |
| `ng-gateway-xtask/semantic`（自研 HIR 分析器） | 22 | 5,747 | 4 | 0.64% | 独立 Cargo workspace，封装 `ra_ap_hir` |
| **首方 Rust 合计** | **2,433** | **902,908** | **4,221** | **100.0%** | **验证+测试合计 452,964 行（50.17%）> 生产代码！** |
| **UI 前端测试**（`ng-gateway-ui/apps/web-antd/tests`） | 154 | 50,107 | 43 `.spec.ts` (142 条用例) | — | Playwright E2E + 支持辅助代码 |
| **非 Rust 验证资产**（`ng-gateway-xtask/verification/`） | 216 | 320,658 | — | — | **132.2 MB**（44 文件 git tracked；154 文件为本地 `results/` 124.63 MB） |
| **CI/CD 工作流**（`.github/workflows/`） | 2 | 1,621 | — | — | `check-build.yml` (1,040 行) + `release-publish.yml` (581 行) |
| **归档治理目录**（`docs/archive/governance/`） | 59 | — | — | — | 1.53 MB，含 2,621 条 SHA-256（未 git tracked，残留于本地） |
| *(参照)* `third-party/` Vendored Rust 源码 | 2,417 | 1,428,962 | 4,739 | — | 3,245 文件 git tracked，19 个被 `[patch.crates-io]` 接管的第三方库 |

### 1.2 核心 Crate 测试密度与膨胀热点排行

下表列出全仓体量最大及测试/生产代码比最失衡的首方 Crate：

| Crate | 生产 LOC | 测试 LOC（内联+独立） | 测试/生产比 | `#[test]` 总数 (`tokio::test`) | 诊断观察 |
|---|---:|---:|---:|---:|---|
| **`ng-gateway-xtask`** | *(非产品)* 135,150 | **34,256** | — | **590** (6) | 全仓第一大首方 Crate，元测试就写了 3.4 万行 |
| **`ng-gateway-core`** | 78,744 | **71,778** | **0.91x** | **863** (411) | 单 `ingress/mod.rs` 达 6,699 行、`configuration/mod.rs` 3,912 行 |
| **`ng-gateway-protocols/*`** | 50,078 | 33,387 | 0.67x | 560 (0) | 协议编解码/SCL/NSD 单元测试，整体**含金量高** |
| **`ng-gateway-repository`** | 52,006 | 25,001 | 0.48x | 261 (231) | 含大量真 SQLite 事务、索引与查询计划回归，**价值较高**，但受 `EXPECTED_SCHEMA_HASH` 拖累 |
| **`ng-gateway-web`** | 44,152 | 31,677 | 0.72x | 185 (68) | 包含大量为满足 `CT007/CT008` 逐端点契约义务写的测试 |
| **`ng-gateway-southward/iec61850`** | 21,470 | **16,541** | **0.77x** | 180 (126) | 单个 `tests/unit/mod.rs` 高达 **10,099 行**（99 tests），巨型单文件难以维护 |
| **`ng-gateway-northward/pulsar`** | 4,927 | **6,710** | **1.36x** | 90 (68) | 测试超过生产代码 1.36 倍，自建 `producer_peer` 夹具达 3,095 行 |
| **`ng-gateway-southward/ethernet-ip`** | 3,420 | **7,089** | **2.07x** | 70 (49) | 测试是生产代码的 **2.07 倍**，单个 `handle/mod.rs` 测试 2,631 行 |
| **`ng-gateway-bin`** | 209 | **5,421** | **25.94x** | 50 (35) | 启动入口仅 209 行，但挂载了 5,421 行重型真实子进程 E2E 测试（如 `authentication_streams.rs` 2,669 行） |

### 1.3 Git 提交历史实证：开发团队正在为“验收工具”打工

对最近 100 次和最近 25 次 Git 提交进行统计分析，揭示出惊人的“维护税”比例：
- **最近 100 次提交**：**45%（45/100）** 修改了 `ng-gateway-xtask/` 或 `.github/workflows/`；其中 **7%** 纯粹只改了验收/CI/文档而零产品代码改动。
- **最近 25 次提交（2026-12-14 至 2026-12-28）**：**80%（20/25）** 的提交标题直接属于 `fix(verification):`、`fix(ci):`、`test(verification):`、`refactor(verification):` 或 `fix(verify):`（例如 `fix(verify): align macro caller inventory with the migrated control decoder`、`fix(ci): reject invalid engineering identities before exporting seals`、`fix(verification): resolve audited paths through module imports`、`fix(verification): publish platform receipts under one directory lock`）。

> **核心结论**：当前不是测试在服务业务迭代，而是业务团队花了超过一半的认知带宽在**修复、对齐、安抚自己的验收框架**。

### 1.4 抽检诊断：高价值测试 vs 低 ROI / 官僚主义测试

通过对全仓前 30 大测试文件及 `xtask/tests/` 抽样代码审查，测试质量呈明显两极分化：

1. **高价值、高 ROI 的真实工程防线（应保留并优化组织）**：
   - 协议解析与畸形输入容错：如 [ng-gateway-protocols/iec61850/tests/mms.rs](../../../ng-gateway-protocols/iec61850/tests/mms.rs#L1-L50)、`ng-gateway-xsd` 内嵌规则与 `ng-proto-iec61850` 的 SCL/NSD 语义测试、Modbus/IEC104/S7/MC/DLT645/CJT188 帧编解码单测。
   - 真实并发、取消与配额边界测试：如 [ng-gateway-core/tests/unit/southward/ingress/mod.rs](../../../ng-gateway-core/tests/unit/southward/ingress/mod.rs#L1-L160) 中针对跨设备批次原子性、快照一致性与取消排空的测试；[ng-gateway-southward/iec61850/tests/unit/mod.rs](../../../ng-gateway-southward/iec61850/tests/unit/mod.rs#L130-L160) 中对未确认 MMS 诊断长度预算的边界校验（但 10,099 行与 6,699 行巨型单文件需要拆解模块化并消除冗余 mock 样板）。
   - 数据库事务隔离、部分索引与执行计划防退化测试：如 [ng-gateway-repository/tests/control_operation.rs](../../../ng-gateway-repository/tests/control_operation.rs) 与 `commissioning_query.rs`。
   - 真实进程启动与安全边界集成测试：如 [ng-gateway-bin/tests/authentication_streams.rs](../../../ng-gateway-bin/tests/authentication_streams.rs#L1-L160) 验证真实二进制的登录、JWT 吊销、密码修改与 WebSocket Ticket（但应划归集成/Nightly 层，而非拖慢每次单元单测）。

2. **低价值、过度脆弱、纯官僚主义的测试（应彻底删除）**：
   - **元测试（测试验收工具的防篡改逻辑）**：`ng-gateway-xtask/tests/unit/` 下 **74 个文件 / 17,044 行 / 281 个 `#[test]`**。典型如 [qualification_matrix.rs](../../../ng-gateway-xtask/tests/unit/qualification_matrix.rs#L36-L200)（1,468 行），通篇在构造假 JSON 回执、逐字段删掉 `worktree_only`/`artifact_sha256`/改成 `null` 来验证“验收器能否拒绝伪造的回执”；以及 [ci/mod.rs](../../../ng-gateway-xtask/src/verify/ci/mod.rs#L1580-L1901) 尾部 300+ 行构造假 AB/BA 性能回执 JSON 测试 14 种“伪造回执手法”（`all copies`、`swap roles`、`reuse traces`）。
   - **历史 SHA-256 逆向拼接自证测试**：如 [resource_policy.rs](../../../ng-gateway-xtask/src/architecture/resource_policy.rs#L480-L760) 中连续 6 个测试，用字符串替换把当前源码和 `Cargo.lock` 逆向改回历史版本再算 SHA-256，只为证明“这几个历史 JSON 没偷偷漏掉旧队列约束”——**零业务缺陷检出率，100% 维护灾难**。
   - **高度耦合实现细节的样式/契约凑数测试**：为满足 `verify/cases/contracts.rs`（1,780 行、129 项精确 libtest 路径）而拆得极碎的 24 个 `commissioning-*-directional-roots` 导出测试，以及为验证 `RS001..RS008` 自创样式规则而维护的 `ng-gateway-xtask/tests/fixtures/policy/`（184 个文件、多个独立 `Cargo.lock`）。

---

## 二、深度解剖 `ng-gateway-xtask`（16.9 万行巨兽）

`ng-gateway-xtask` 已完全偏离 Rust 社区中 `xtask` 作为“轻量构建/打包脚本替代 Makefile”的定位，膨胀为一个拥有 **22 个 `verify` 子命令**（见 [src/verify/mod.rs](../../../ng-gateway-xtask/src/verify/mod.rs#L120-L280)）、**169,406 行 Rust 代码** 和 **132 MB 辅助资产** 的巨型官僚平台。

### 2.1 `src/architecture/`（~24,800 LOC）+ `semantic/`（5,747 LOC）：重复造低效准编译器

#### 现状解剖
- **重型技术栈**：专门在 [ng-gateway-xtask/semantic/Cargo.toml](../../../ng-gateway-xtask/semantic/Cargo.toml#L1-L24) 建立独立 workspace，锁死版本 `=0.0.358` 引入整套 **rust-analyzer 内部编译器库**（`ra_ap_hir`, `ra_ap_hir_ty`, `ra_ap_load-cargo`, `ra_ap_project_model`, `ra_ap_syntax`, `ra_ap_vfs`）。每次执行完整工程门禁都要用 `--release` 先编译该独立二进制，并给予 **750 秒（12.5 分钟）** 的单次运行预算（见 [verification/README.md](../../../ng-gateway-xtask/verification/README.md#L282)）。
- **自定义 `RUSTC_WRAPPER` 监控编译器参数**：[compiler_audit/mod.rs](../../../ng-gateway-xtask/src/architecture/compiler_audit/mod.rs#L1-L215) 将 `ng-gateway-xtask` 伪装成 `ng-gateway-rustc-audit` 劫持每一次 `rustc` 和 `clippy-driver` 调用，拆解 `CLIPPY_ARGS`（`__CLIPPY_HACKERY__`），防止“开发者在编译参数里偷偷传入 `-A` 压制 lint”，并为每个编译单元生成一份 JSON 回执（含 `crate_root_sha256`、`lint_registry_sha256`）。
- **强推 31 条私定规则与 1,846 行 `semantic.toml`**：在 [authored/coverage.rs](../../../ng-gateway-xtask/src/architecture/authored/coverage.rs#L25) 中定义四大规则族 `AR001..009`、`RS001..008`、`FD002..007`、`CT001..008`（实际 31 条），并配以 `authored/`（5,930 LOC）、`module_layout/`（2,954 LOC）、`semantic_fixtures/`（3,396 LOC）、`source_bindings/`（1,471 LOC）、`dependency_graph.rs`（1,096 LOC）、`resource_policy.rs`（837 LOC）、`vendor_provenance.rs`（670 LOC）。

#### 极其讽刺的工程反差
检查根 [Cargo.toml](../../../Cargo.toml) 的 `[workspace.lints]` 与仓库配置：
- 根 `Cargo.toml` 中 `[workspace.lints.clippy]` **只有区区 1 条** `undocumented_unsafe_blocks = "deny"`！
- **`deny.toml` 不存在**、**`clippy.toml` 不存在**、**`cargo-machete` 未使用**、**`cargo-semver-checks` 未使用**！
- 大量花费数千行 AST/HIR 代码去检查的规则，本身就是 `rustc` / `clippy` / `rustfmt` / `cargo-deny` 的**零成本原生能力**，或者属于收益极低的代码格式微管理：

| 自研规则 / 模块 | 代码量 | 实际检查内容 | 行业标准替代方案 / 处置结论 |
|---|---:|---|---|
| `RS001` / `RS002` / `RS004` (`authored/`, `use_site_policy.rs`) | ~3,500 LOC | 模块头树形导入合并、禁止函数体 `use`、禁止同名 `as` 别名 | `rustfmt` (`imports_granularity = "Crate"`) + `clippy::items_after_statements`；**其余属过度微管理，直接废除** |
| `RS003` (`glob_policy.rs`) | ~400 LOC | 禁止生产代码使用 `use foo::*` | 原生 `clippy::wildcard_imports = "deny"`（**1 行配置**） |
| `RS006` (`lint_inputs.rs`, `compiler_audit/`) | ~2,300 LOC | 禁止在源码或命令行偷偷 `#[allow(...)]` 压制 lint | 原生 `clippy::allow_attributes = "deny"` + CI 命令行 `-D warnings`（**1 行配置**） |
| `RS007` (`authored/native_macro_*`, `native_review.rs`, `native-cases.toml`) | ~4,600 LOC + 1,067 行 TOML | 禁止非原生 crate 使用 `unsafe`、并把所有 `unsafe` 位点与测试强制登记 | 在纯 Rust crate 根加 `#![forbid(unsafe_code)]` + 工作区 `unsafe_code = "deny"` + `undocumented_unsafe_blocks = "deny"`（**原生零成本**） |
| `RS008` (`body_test_cfg.rs`) | ~450 LOC | 禁止函数体内写 `#[cfg(test)]` | Code Review 约定即可，无需 450 行 AST + HIR 宏展开追踪 |
| `AR001` / `AR003` (`dependency_graph.rs`, `protocol_boundary.rs`) | ~1,900 LOC | 领域层不依赖 I/O、协议库不依赖驱动层 | `cargo-deny` `[bans.deny]`（按 crate 边界约束）或极简 ~50 行 `cargo metadata` 检查脚本 |
| `AR008` (`resource_policy.rs` + 7 份 JSON) | ~837 LOC + 850 行 JSON | 校验 3 个队列构造调用的精确字节偏移、40 个文件 SHA-256 及 `Cargo.lock` SHA-256 | **彻底删除**。队列容量与背压应由单元测试断言行为，而非锁死源码字节偏移 |
| `FD002..FD007` (`function_policy.rs`, `fallible_policy.rs`, `error_policy.rs`, `serde_flow_policy.rs`) | ~2,500 LOC + `semantic/` | 用 HIR 检查“转发函数”、“错误转换是否丢弃 source”、“内部 serde 往返” | 收益远低于维护整套 `ra_ap_hir` 准编译器的成本；交由 Code Review + 常规 Clippy |
| `vendor_provenance.rs` + `vendor-provenance.json` | 670 LOC + 1,610 行 JSON | 核对 19 个 `third-party/` 补丁包与历史 commit `4a60f565` 的逐文件改动清单 | 优先清理可移除的 `third-party` patch，必要 fork 用标准 git submodule/upstream patch + `cargo-deny` |

### 2.2 `src/verify/`（~82,000+ LOC）：验收官僚主义大本营

逐一解剖最臃肿、阻力最大的子模块：

1. **精确 libtest 路径注册表与历史 commit `3776c3fe` 逆推（`verify/cases/` — 4,633 LOC）**：
   - 手动登记了 **376 条精确的 `package + target + source + Rust 函数全路径`**（`contracts.rs` 1,780 行 129 条、`lifecycle.rs` 68 条、`foundation.rs` 61 条、`collection.rs` 57 条、`delivery.rs` 52 条、`schema.rs` 9 条）。
   - 更离谱的是 [cases/mod.rs](../../../ng-gateway-xtask/src/verify/cases/mod.rs#L172-L266)：在 `contract_lineage()` 中硬编码历史 commit `3776c3fe` 的 107 项合约测试摘要 `const ORIGINAL: &str = "9cd8db5ecc735cd477954fa55863da53e68fc2f08e3f245880635d8ce1de9277"`，先减掉写死的 24 个 `COMMISSIONING_CASES`，再把 2 个 `RETIRED_CONTRACTS` 加回去，序列化 JSON 后算 SHA-256 与常量比对！
   - **危害**：Rust 开发者连重构、合并、重命名一个 `#[test]` 函数都要同时修改多处注册表并编写逆向数学还原代码；且每个用例单独通过 `cargo test -- --exact` 逐一调度并生成回执，运行极慢。

2. **整机性能配对、历史补丁与 24 小时稳定性巨兽（`verify/gateway/` — 31,678 LOC，72 个文件）**：
   - 单这一个子目录就有 **3.17 万行代码**，超过绝大多数核心业务协议驱动！
   - 包含 `history/frozen.rs`（850 LOC）、`history/mod.rs`（1,079 LOC）、`commissioning/stability.rs`（982 LOC）、`commissioning/oracle/mod.rs`（1,015 LOC）、`dirty.rs`（1,002 LOC）等庞大引擎。
   - **荒谬例证**：在 [history/frozen.rs](../../../ng-gateway-xtask/src/verify/gateway/history/frozen.rs#L43-L115) 中，为了兼容一个根本不参与编译的第三方文件 `third-party/futures-intrusive/benches/utils/mod.rs` 的 LF/CRLF 换行符差异，直接将 LF 与 CRLF 两个 SHA-256 写死进 Rust 源码，并在运行时翻查 `cargo.jsonl` 编译事件流证明它没被编译过。
   - **过度工程例证**：在 `verification/performance/commissioning-events/` 下存放 5 份 `.patch` 文件（`mms-receipts.patch`、`sampling.patch`、`report-cost.patch`、`report-dispatch.patch`、`report-wake.patch`），运行时在临时目录复制驱动/对端源码、校验打补丁前后的每一份文件 SHA-256、再通过自定义编译包装器替换入口，甚至还有 `--assembly` 回执复用机制与中断恢复机制 `NG_GATEWAY_COMPARISON_RESUME_FROM`。

3. **浏览器 11 版区块链清单（`verify/browser/` — 2,322 LOC + 495 KB JSON）**：
   - [browser/catalog.rs](../../../ng-gateway-xtask/src/verify/browser/catalog.rs#L17-L202) 使用 `include_bytes!` 将 **`browser-cases.json` 至 `browser-cases.v11.json` 全部 11 份清单编译进二进制**，每次执行像区块链一样验证 `v1 -> v2 -> ... -> v11` 的 `previous_sha256` 哈希链。
   - 甚至在 Rust 源码中**逐行硬编码每次小修改导致的行号漂移**（如 `point-constraints.spec.ts` 删除 11 行临时日志导致 4 个用例从第 `729` 行移到第 `673` 行；`iec61850-publication.spec.ts` 调整等待逻辑导致第 `3124 -> 3132`、`3270 -> 3278` 行），并且 [browser/mod.rs](../../../ng-gateway-xtask/src/verify/browser/mod.rs#L170-L246) 在运行 Playwright 前还要对 `chrome-headless-shell`、`node`、`pnpm`、`cli.js`、`browsers.json`、`pnpm-lock.yaml`、`playwright.config.ts` 全部计算 SHA-256，跑一次 `--version` 后还要立刻重算一次 `chrome-headless-shell` 的 SHA-256！

4. **双容器 `strace` 解释器隔离实验（`verify/isolation/` — 4,932 LOC）**：
   - [isolation/mod.rs](../../../ng-gateway-xtask/src/verify/isolation/mod.rs#L35-L130) 硬编码历史 commit `a2cb588a127d3a40dcc070d56d888501bbf737cc`，每次运行调用 `git ls-tree` 和 `git cat-file --batch` 把历史上已经删除的 **75 个旧 Python 脚本**全部从 Git 历史捞出来算一遍 SHA-256，确保当前工作区没有同名或同哈希文件复活。
   - CI 中另开一个 **360 分钟（6 小时）超时** 的 `isolation` Job（[check-build.yml](../../../.github/workflows/check-build.yml#L851-L995)），构建两个断网 Docker 镜像（`plain` 无 Python vs `control` 有 Python），用 `strace -ff -v -s 131072 -e trace=%process` 跟踪整个 `cargo build` 和测试的所有进程树，只为证明核心 Rust 程序没有偷偷调用 `python3`！这在纯 Rust 项目中属于极其夸张的算力与工程浪费。

5. **原生 ABI 校验（`verify/abi/` — 1,391 LOC + 6,926 行 JSON）**：
   - **必须实事求是区分精华与糟粕**：[abi/mod.rs](../../../ng-gateway-xtask/src/verify/abi/mod.rs#L78-L250) 解析 Rust `repr(C)` 声明并生成 C11 + Rust 双端探针实时编译比对 `sizeof`/`alignof`/`offsetof`/回调签名的机制**极具工程价值**，能真正拦截 FFI 内存错位与 UB！
   - **但过度包装的部分必须砍掉**：[abi/contract.rs](../../../ng-gateway-xtask/src/verify/abi/contract.rs#L14-L175) 将 `native-abi-v4-lp64.json`（1,505 行）与 `native-abi-v5-lp64.json`（3,967 行）编入二进制，锁死上一版 `0.6.0` 在 crates.io 的 `archive_sha256`、`commit`、`header_sha256`、`rust_sha256` 四个常量（还顺带留着 `native-abi-v3-lp64.json` 1,454 行）。且 `ng-gateway-sdk/build.rs` 把 C 头文件原字节算入运行时指纹，导致连修改头文件注释都会触发全套重建与重验。

6. **独立协议对端准备与 `prepare-wheels`（`verify/peers/` 6,396 LOC + `xtask/peers/` 13,206 LOC）**：
   - **精华部分**：针对 Modbus (`libmodbus`)、IEC 104 (`lib60870`)、IEC 61850 (`libiec61850`)、OPC UA (`open62541`)、DNP3 (`opendnp3`)、S7 (`snap7`) 编译真实第三方 C/C++ 协议栈做互操作测试，**是工业物联网网关极有价值的护城河**。
   - **过度部分**：[runtime/melsec.rs](../../../ng-gateway-xtask/src/verify/peers/runtime/melsec.rs#L1-L100) 为了 MC 协议对端，通过自写代码锁死 GitHub tarball + Cython wheel 下载与 SHA-256、现场用 Cython 翻译编译两个 C 扩展并校验 6 个源码模块与 2 个 `.so` 的哈希；以及每次跑 `ng-gateway-verification-peer` 前要求手动拷贝到 `mktemp -d` 设为 `0500` 只读权限并传递 `NG_GATEWAY_VERIFICATION_PEER_SHA256`（见 [verification/README.md](../../../ng-gateway-xtask/verification/README.md#L25-L42)）。这些完全可以用标准预构建 Docker 测试镜像（`ghcr.io`）一键解决！

7. **CI 编排与签收总账（`verify/ci/` 2,624 LOC + `qualification/` 1,436 LOC + `engineering.rs` 666 LOC + `profiles.rs` 679 LOC + `quality_checks.rs` 397 LOC）**：
   - 正常团队由 GitHub Actions 自身编排 Job 状态；而本项目在 `xtask` 里又写了一套 **~5,800 行** 的“CI 监工系统”，把 4 次 Clippy（`workspace` / `--all-features` / `bench_modbus` / `bench_opcua`）、8 项前端/格式化命令、6 大门禁、11 组上游状态和 12 份终态 JSON 全部加上 `command_sha256`、`stdout_sha256`、`terminal_sha256`、`report_sha256`、`production_sha256`、`verification_sha256`，最后由 `verify signoff` 重算一遍！

### 2.3 `sdk/`、`package/` 与 `verification/results/` 冲突盘点

- **`src/package/`（1,481 LOC）**：版本推导、Linux DEB/RPM（nFPM）、macOS 打包逻辑总体务实，属于**应保留**的真正 `xtask` 职责（仅需剥离 `verify/packaging` 2,245 行的跨平台结果复算与 `production_sha256` 官僚壳子）。
- **`src/sdk/`（9,635 LOC）**：为了发 4 个 crates.io 包（`error`/`models`/`plugin-wire`/`sdk`），竟写了近 1 万行代码来管理本地离线 registry、QEMU 双架构 OCI tar 归档解包验证、3 个仓外消费者编译及发布回读。其中“用最小外部消费者工程验证 4 个 SDK crate 能独立编译并加载”本身有价值（<300 行脚本即可完成），但剩余 9,000+ 行全是对 OCI index/manifest digest、回执格式、离线依赖抓取的过度封装。
- **`ng-gateway-xtask/verification/results/` 与规则自相矛盾**：
  - 虽然该目录位于 [.gitignore](../../../.gitignore#L69)，但本地工作区已堆积 **101 个历史结果子目录、154 个文件、总计 124.63 MB**（含 **383,494 条 SHA-256**），仅 `audit-r0-r6` 就高达 **53.7 MB**，`commissioning` 31.5 MB，`verification-simplification` 15.6 MB，`xtask-typed-evidence-early-checks` 9.4 MB。
  - 这甚至直接突破了 [docs/architecture/build-artifacts.md](../../../docs/architecture/build-artifacts.md#L19) 为它专门破例写的“单份上限 20 MiB，仅 `audit-r0-r6` 上限 40 MiB”规则！
  - 此外 `docs/archive/governance/` 下还遗留 59 个文件（1.53 MB，含一个 33.7 KB 的旧 `check.py` 与 2,621 条 SHA-256）。

---

## 三、深度解剖繁琐 CI 与本地开发验证链路

### 3.1 当前 CI 依赖拓扑与超时配额全景（`check-build.yml` 1,040 行）

```mermaid
flowchart TD
    subgraph PR["每次 Push / Pull Request 自动触发（总超时配额 370 分钟）"]
        Q["quick (15m)<br/>无 Rust cache / 编 xtask & peer<br/>bindings + isolation + compiler-audit"]
        CC["compiler-contexts (45m)<br/>无 cache / 编 rust-analyzer semantic<br/>+ aarch64 cross-target 夹具"]
        WC["wire-contract-fixture (10m)<br/>无 cache / Node+pnpm<br/>Serde+JSON Schema+Ajv+TS"]
        ENG["engineering (300m / 5小时!)<br/>仅缓存 registry，无 target/sccache<br/>构建 UI + libmodbus peer + sdk check<br/>+ 完整 Release 编译&全量测试 + 4次 Clippy<br/>+ 750s HIR 语义审计 + 8项质量命令 + 6大门禁<br/>+ seal-engineering.sh 签封上传"]
        Q --> ENG
        CC --> ENG
        WC --> ENG
    end

    subgraph WD["仅 main 分支手动 workflow_dispatch 触发（完整资格：总配额 > 100 机时）"]
        SYS["system-qualification x3 (各 360m)<br/>collection / delivery / lifecycle<br/>验 verifier+UI 哈希 + 编 peers/Cython<br/>+ 拉 4 Docker 镜像 + Playwright 142 用例"]
        COMP["components (180m)<br/>验 4 历史 commit + 37 坐标 x 5 轮"]
        GW["gateway x4 串行 max-parallel:1 (各 360m)<br/>self-hosted thermal 主机<br/>排他锁 sysfs CPU + 5对 AB/BA 配对"]
        SDK["sdk-qualification (360m)<br/>QEMU arm64 + buildx 双架构 OCI tar<br/>+ 4 crate 打包 + 双平台容器验装"]
        PKG["package-matrix x4 (各 360m)<br/>macOS arm64/x64 + Linux arm64/x64"]
        PKQ["packaging-qualification (30m)<br/>下载 4 平台结果重算 production_sha256"]
        ISO["isolation (360m)<br/>plain/control 双断网容器<br/>strace -ff 全程跟踪 cargo build"]
        SIGN["full-qualification (30m)<br/>校验 11 组上游全绿 + 12 份终态回执<br/>verify signoff"]

        ENG --> SYS
        ENG --> COMP
        ENG --> GW
        ENG --> SDK
        ENG --> PKG
        ENG --> ISO
        PKG --> PKQ
        Q & CC & WC & ENG & SYS & COMP & GW & SDK & PKG & PKQ & ISO --> SIGN
    end
```

### 3.2 `check-build.yml` 与 `release-publish.yml` 量化盘点表

| 工作流 / Job | 触发时机 | 并发/矩阵 | Runner | 超时配额 | 核心痛点与资源浪费 |
|---|---|---|---|---:|---|
| **check-build.yml** (1,040 行) | | | | | |
| `quick` | push / PR / dispatch | 1 | `ubuntu-latest` | 15m | `cache: false`，每次冷编 `xtask`、`peer`、`xsd`、`test-support`，手动拼 `rustc` 编 `performance_observer.rs`（[L64-L72](../../../.github/workflows/check-build.yml#L64-L72)） |
| `compiler-contexts` | push / PR / dispatch | 1 | `ubuntu-latest` | 45m | `cache: false`，每次冷编整个 `ra_ap_hir`（rust-analyzer 依赖树极其庞大）并拉取 `aarch64` target |
| `wire-contract-fixture` | push / PR / dispatch | 1 | `ubuntu-latest` | 10m | `cache: false`，再次冷编 `xtask` 只为跑 `verify fixtures --suite wire` |
| `engineering` | push / PR / dispatch | 1 | `ubuntu-latest` | **300m** | **最大瓶颈**：单 Job 串行干完所有活！无 `sccache`、无 `nextest`、锁死 `CARGO_BUILD_JOBS=2`，单次内跑 Release 编译+测试+4 遍 Clippy+语义 HIR+UI 8 项命令+6 门禁 |
| `system-qualification` | dispatch | 3 并行 | `ubuntu-latest` | 3×360m | 每个矩阵重复安装 apt 包、pnpm 依赖、编译原生 C peers、下载并 `sha256sum` 验 `xtask` 与 UI tar |
| `components` | dispatch | 1 | `ubuntu-latest` | 180m | 强依赖 `fetch-depth: 0` 验证历史 commit `e8791646`/`4a60f565`/`f96e681e`/`51944fdf` |
| `gateway` | dispatch (`main`) | **4 串行** | `self-hosted` thermal | **4×360m** | `max-parallel: 1`，独占热测试机排他锁 `/sys/devices/system/cpu/online`，4 组串行配额高达 **24 小时** |
| `sdk-qualification` | dispatch | 1 | `ubuntu-latest` | 360m | 用 QEMU 模拟 `linux/arm64` 构建完整 Rust Docker 镜像（极慢，动辄数小时） |
| `package-matrix` | dispatch | 4 并行 | macOS×2 + Linux×2 | 4×360m | 每个平台重编完整 Release + 14 个内置驱动/插件，无 `rust-cache`（`cache: false`！） |
| `packaging-qualification` | dispatch | 1 | `ubuntu-24.04` | 30m | 纯汇总复算 4 平台 JSON 的 `production_sha256` |
| `isolation` | dispatch | 1 | `ubuntu-24.04` | 360m | 在两个 Docker 容器里套 `strace -ff` 从空 `target/` 编译两次 `xtask` 跑核心对比 |
| `full-qualification` | dispatch | 1 | `ubuntu-latest` | 30m | 下载全部 12 份终态 JSON 校验 11 组上游全成功 + 重算批次元数据 |
| **release-publish.yml** (581 行) | `release: published` | 8 Job (10 实跑) | 云端 + 2 自托管 Docker VM | ~180m | 整体比 `check-build.yml` 务实得多！但仍存在：`build_ui_tree` 使用 Node 20 与 CI 的 Node 22.21.1 不一致；`validate_release` 强依赖 `ng-gateway-xtask` 解析版本号；`docker_image_push_arch` 与 `build_ui_tree` 重复构建了两次前端 UI；`build_linux_packages` 使用 `cross` 容器编译而非利用 `ubuntu-24.04-arm` 原生 Runner（与 `check-build.yml` 已用原生 arm runner 割裂！） |

### 3.3 四个致命 CI 性能与效率反模式

1. **云端多核机器被强制锁死 `CARGO_BUILD_JOBS: 2`**（[check-build.yml:L18](../../../.github/workflows/check-build.yml#L18)）：
   - `AGENTS.md` 规定“开发机上 Cargo 并行度不超过 `-j 2`”是为了防个人笔记本 OOM；结果这一限制被原封不动照搬到了 GitHub Actions 4 核/16 核云端 Runner 上，直接把编译吞吐砍半甚至四分之一！
2. **完全放弃现代 Rust 增量编译加速体系**：
   - `check-build.yml` 中 `quick`、`compiler-contexts`、`wire-contract-fixture`、`package-matrix` 全部明确写 `cache: false` 且无任何缓存 action；`engineering` 只缓存了 `~/.cargo/registry` 而**没有缓存 `target/` 编译产物，也没有使用 `sccache`**，导致每次 PR 都要把 60+ 个 workspace crate + 第三方库从零编译一遍，然后在同一个 Job 里再跑 4 遍 `cargo clippy`（[profiles.rs:L36-L81](../../../ng-gateway-xtask/src/verify/profiles.rs#L36-L81)）和 1 遍 `ng-gateway-semantic` Release 构建！
   - 未启用 `lld`/`mold` 链接器，未启用 `cargo-nextest` 并行进程隔离测试，未启用路径过滤（`paths-ignore` 仅忽略了 `README.md`！改任何 `docs/*.md` 都要跑满 5 小时配额的 `engineering` 流水线）。
3. **无意义的跨 Job 重复冷启动与自我验证**：
   - 在同一个 GitHub Actions Workflow Run 中，`engineering` 构建 `ng-gateway-xtask` 上传，下游 10 个 Job 下载后都要运行 [authenticate_verifier](../../../.github/workflows/check-build.yml#L276-L287) 校对 `sha256sum -c` 并重新 `apt-get install` 和 `pnpm install`。
4. **本地日常开发检查链路令人窒息**：
   - 翻阅长达 **77.9 KB** 的 [ng-gateway-xtask/verification/README.md](../../../ng-gateway-xtask/verification/README.md#L1-L409)，日常想本地跑完整检查竟然需要：
     1. 手动 `pnpm build:antd` + `stage-ui` + `verify-ui` 并导出 `NG_UI_ARTIFACT_STORE` / `NG_UI_ARTIFACT_TREE`；
     2. 跑对端测试前还要跑一段 12 行 `jq` + `mktemp -d` + `install -m 0500` + `shasum -a 256 -c` 才能凑出 `NG_GATEWAY_VERIFICATION_PEER` 与 `NG_GATEWAY_VERIFICATION_PEER_SHA256`（[L25-L42](../../../ng-gateway-xtask/verification/README.md#L25-L42)）；
     3. 本地修改工作树时必须给每个命令加 `--worktree`，且输出强制标注 `qualification=false`；
     4. 稳定性验证要求保持电脑不休眠连续跑 90 秒预检 + 1,800 秒开发短测 + **86,400 秒（24 小时）** 单进程无人值守后验，还要先用 `jq` 核对 15 个内置制品和 1,440 个采样窗口！

---

## 四、深度解剖“常量摘要校验与防篡改执念”

### 4.1 全仓硬编码 SHA-256 与历史基线分布图

排除 `Cargo.lock`、`pnpm-lock.yaml`、`third-party/` 与 `ng-gateway-ui/` 后，全仓依然充斥着惊人数量的硬编码 64 位 SHA-256 哈希与 40 位 Git Commit ID：

| 所在目录 / 文件 | 硬编码 SHA-256 数 | 40 位 Git SHA 数 | 典型锁定对象与荒谬之处 |
|---|---:|---:|---|
| `ng-gateway-xtask/verification/results/` *(本地未跟踪)* | **383,494** | **20,773** | 101 个历史结果目录，124.63 MB 僵尸回执 |
| `docs/archive/governance/` + `roadmap/` *(本地未跟踪)* | 4,298 | 108 | 历史阶段性封闭审计账本 |
| `ng-gateway-xtask/verification/browser-cases*.json` (v1..v11) | **599** | 0 | 11 份全量浏览器用例文件，每份锁死 43 个 `.spec.ts` + 10 个 helper + `pnpm-lock` + `previous_sha256` |
| `ng-gateway-xtask/verification/architecture/` | **466** | 27 | 7 份 `resource-contracts*.json`、3 份 `native-abi-v3/v4/v5-lp64.json`、`vendor-provenance.json` |
| `ng-gateway-xtask/src/verify/` | **149** | 21 | `cases/mod.rs` (`3776c3fe`)、`isolation/mod.rs` (`a2cb588a`)、`gateway/reference/mod.rs`、`gateway/history/frozen.rs` |
| `ng-gateway-xtask/verification/system/locks/` | 66 | 15 | 锁死 Python wheel、Cython、VirtualMelsecR、OPC UA/Broker 依赖与 SCL 样本 |
| `ng-gateway-protocols/` | 62 | 4 | IEC 61850 官方 SCL/NSD 原件 `provenance.json`（**注：此项用于防止规范原件损坏，属于少数合理用法**） |
| `ng-gateway-xtask/src/architecture/` + `tests/unit/` | 56 | 10 | `resource_policy.rs` 硬编码 15 个 SHA-256 逆向拼接测试 |
| `ng-gateway-repository/` | 8 | 0 | [installation/mod.rs](../../../ng-gateway-repository/src/persistence/installation/mod.rs#L27-L32) 生产代码锁死 `EXPECTED_SCHEMA_HASH` 与 `CATALOG_LIMIT = 292 + 1` |

### 4.2 根因深度剖析：为什么会滑向“防自己人的司法取证系统”？

通读 [docs/architecture/versions-and-digests.md](../../../docs/architecture/versions-and-digests.md#L1-L65) 可以清晰看到整个设计背后的思想误区——**威胁模型严重错配（Threat-Model Mismatch）**：

1. **把 SLSA 供应链防投毒思维误用到内部研发环节**：
   - `versions-and-digests.md` 末尾引用了 `SLSA v1.2 verifying-artifacts`，却把“假设构建环境/报告生成器可能恶意造假”的零信任模型，全面贯彻到了**同一台机器、同一次编译、同一个 Git Commit 的开发与 CI 过程**中。
   - **典型症状 1 — 防“15 秒内本机调包”**：[browser/mod.rs:L170-L189](../../../ng-gateway-xtask/src/verify/browser/mod.rs#L170-L189) 在跑 `chrome-headless-shell --version` 之前算一次 binary SHA-256，跑完立刻再算一次防漂移；[resource_policy.rs:L226-L231](../../../ng-gateway-xtask/src/architecture/resource_policy.rs#L226-L231) 打开 JSON 之前算一次 SHA-256，读取完立刻再算一次防修改；[engineering.rs:L231-L238](../../../ng-gateway-xtask/src/verify/engineering.rs#L231-L238) 每个 gate 跑完还要重新 `recheck` 整个工作区全部源码输入防止中途被改。
   - **典型症状 2 — 假设开发者会“恶意篡改测试计数与报告”**：文档和代码反复强调“防止改写外层摘要、防止相同数量的替换、防止交换两个合法角色、防止从运行结果刷新期望”。然而在同一个由 Git 历史 + Code Review + 分支保护管控的开源/企业代码库里，**如果一个拥有合并权限的攻击者真想作弊，他完全可以同时改掉 `REVIEWED_REGISTRY` 和校验代码本身**！花几万行代码在仓库内部“左脚踩右脚”防自己作弊，在密码学安全上等于 **0 增益**，在工程效率上却是 **100% 负资产**。
   - **典型症状 3 — 把 Git 历史版本控制能力拙劣地重写进 Rust 单元测试**：Git 本身就是一棵密码学 SHA-1/SHA-256 Merkle 树！历史提交 `3776c3fe`、`a2cb588a`、`4a60f565` 的差异和审计记录天然由 `git log` / PR Review / 不可变 Release Tag 保证。把 v1..v11 的 `browser-cases` 和 7 版 `resource-contracts` 塞进 Rust 源码逐版验哈希、甚至用字符串 `replacen()` 把源码和 `Cargo.lock` 逆向拼回上一版（[resource_policy.rs:L510-L605](../../../ng-gateway-xtask/src/architecture/resource_policy.rs#L510-L605)），纯属把代码库活生生变成“不可维护的化石层”。
   - **典型症状 4 — 摘要执念污染生产运行时**：[ng-gateway-repository/src/persistence/installation/mod.rs](../../../ng-gateway-repository/src/persistence/installation/mod.rs#L27-L162) 在网关启动打开 SQLite 数据库时，遍历 `sqlite_schema` 拼字节算 SHA-256 并强制比对编译期常量 `EXPECTED_SCHEMA_HASH`。任何正常的数据库 Schema 升级（加一列、加一个索引）都会直接拒绝启动并要求“重建全新空库”，彻底剥夺了工业现场网关平滑升级的刚需！

### 4.3 “日常改代码维护税清单”（Change Impact Matrix）

下表清晰展示了开发者执行最平常的 6 种开发改动时，会触发多少连锁哈希/清单/元测试爆炸：

| 日常开发动作 | 正常现代 Rust 项目需要改什么 | 当前 `ng-gateway` 触发的连锁爆炸清单 |
|---|---|---|
| **1. `cargo update` 升级任意一个传递依赖（改变 `Cargo.lock`）** | 改 `Cargo.lock`，跑 `cargo test` | ❌ `AR008` `resource_policy::Registry::open` 炸（`cargo_lock_sha256` 不符）<br>❌ `resource_policy` 单元测试 `production_selection_adds_only_the_locked_build_parser_edge` 字符串逆推 `Cargo.lock` 炸<br>❌ 须新增第 8 份 `resource-contracts.*.json`、更新 `REVIEWED_REGISTRY` 常量、手写新的逆推单元测试与 `README.md` 变更段 |
| **2. 在 `ng-gateway-core/src/southward/state/mod.rs` 顶部加一行注释或 `use`** | 改该 `.rs` 文件，跑 `cargo test` | ❌ `ObservationQueue::new(...)` 字节偏移不再是 `12439..12488`，`AR008` 炸<br>❌ 文件 `source_sha256` 改变，`resource_policy::verify_inputs` 与 `test_isolation_preserves_*` 炸<br>❌ 必须重算字节区间、新增 JSON 登记并写逆向字符串还原测试！ |
| **3. 删除一个 Playwright `.spec.ts` 里的一行 `console.log`** | 改 `.spec.ts`，跑 Playwright | ❌ `browser-cases.v11.json` 校验该 `.spec.ts` 文件 SHA-256 失败<br>❌ 行号偏移导致 `catalog.rs` 失败<br>❌ 必须复制生成 `browser-cases.v12.json`、在 `catalog.rs` 加 `include_bytes!`、新增 `(11, 12)` 行号偏移映射与 `APPROVED` 常量、在 `README.md` 补写第十二版迁移说明！ |
| **4. 重命名、合并或新增一个契约单元测试** | 改测试文件，跑 `cargo test` | ❌ `verify/cases/contracts.rs` 精确 libtest 路径找不到该测试<br>❌ `cases/mod.rs` 的 `contract_lineage()` 逆推 `3776c3fe` 107 项 SHA-256 失败<br>❌ `verify/bindings.rs` 20 项义务绑定与 `CT001..CT008` 固定数量断言全部失败 |
| **5. 给 SQLite 业务表增加一个可选列** | 写一个 SeaORM/SQL 增量迁移脚本 + 单测 | ❌ `installation/mod.rs` 的 `EXPECTED_SCHEMA_HASH` 与 `CATALOG_LIMIT` 拒绝初始化和打开数据库<br>❌ 必须手动重算整个 schema 的 SHA-256，且老用户生产数据库无法在线平滑迁移 |
| **6. 修改 `ng-gateway-sdk/abi/ng_gateway_plugin_v5.h` 的一行英文注释** | 改注释，无需任何额外动作 | ❌ `ng-gateway-sdk/build.rs` 头文件原字节摘要变化导致 `SDK_BUILD_ID` / 运行时指纹变化<br>❌ 触发所有 14 个内置驱动/插件与宿主不兼容，强制全套重编、重建 cohort 并重跑 SDK/ABI 验收 |

---

## 五、业界顶级 Rust 大仓最佳实践对标（网络调研实证）

调研 **Tokio**、**Vector (Datadog)**、**RisingWave**、**Databend**、**Meilisearch**、**Ruff (Astral)** 等高并发/高可靠性 Rust 大仓项目的工程体系，可提炼出 4 条与 `ng-gateway` 现状形成鲜明对比的行业共识：

1. **三层测试与 CI 分流，严控 PR 反馈在 5–10 分钟内**：
   - **PR 门禁**：只做快速高信号检查（`cargo fmt --check`、`cargo clippy`、`cargo-deny`、`cargo-machete`、受影响 crate 的单元与轻量集成测试），通过路径过滤（`dorny/paths-filter` 或基于 `cargo metadata` 的变更影响分析）避免改文档/前端触发全仓编译。
   - **Nightly / Main 定期流水线**：承载全特性矩阵、真实外部服务/协议对端集成（Docker Compose）、完整 E2E 浏览器套件、交叉编译、Sanitizer/Miri、以及非阻塞性能基准趋势监控。
2. **用成熟生态基础设施碾压编译与测试耗时**：
   - **`cargo-nextest`**：替代 `cargo test`，为每条测试提供独立进程隔离、清晰超时与重试配置（`.config/nextest.toml`），并支持 `--partition hash:1/N` 在多个 CI Runner 上自动均匀分片，吞吐提升 2–4 倍。
   - **`Swatinem/rust-cache` + `sccache` + `lld`/`mold` + `cargo-hakari`**：`rust-cache` 缓存 Cargo registry 与依赖产物，`sccache`（配合 GHA cache 或 S3）实现跨分支对象级缓存（命中率 70–80%+），`lld`/`mold` 将 Rust 大仓链接耗时降低 50–80%，`cargo-hakari` 统一 workspace-hack 特性避免重复编译公共依赖。
3. **用声明式标准静态检查工具取代自研准编译器**：
   - **`[workspace.lints]` + `clippy.toml`**：零代码成本强制 `unsafe_code`、`unwrap_used`、`wildcard_imports`、`allow_attributes`、`undocumented_unsafe_blocks`。
   - **`cargo-deny`**（`deny.toml`）：毫秒级完成 CVE 漏洞、License 合规、禁用 crate 边界（替代 1,096 行 `dependency_graph.rs`）与源仓库校验。
   - **`cargo-machete`**：秒级清理未使用的依赖。
   - **`cargo-semver-checks`**：针对公开发布的 `ng-gateway-sdk` 4 个 crate，自动对照 crates.io 上一版检查 Rust 公共 API SemVer 破坏性变更。
4. **SLSA Provenance 与 SBOM 的务实边界**：
   - **绝不在内部 CI Job 之间手写 JSON 信封与互相核对 SHA-256**！
   - 仅在**最终对外发布边界**（Tag Release）利用平台原生能力：使用 GitHub 官方 **`actions/attest-build-provenance`**（基于 Sigstore Fulcio/Rekor 无密钥 OIDC 签名）生成标准 SLSA Level 2/3 Provenance，配合 **`cargo-cyclonedx` / `cargo-sbom`** 从 `Cargo.lock` 一键生成 CycloneDX/SPDX SBOM。
   - 消费者与部署准入端只需用标准 CLI（`gh attestation verify` / `cosign`）验证 3 条硬不变量：① 受信 Builder/OIDC 身份；② 二进制 SHA-256 与 provenance `subject` 一致；③ 来源仓库与 Commit Ref 匹配。

---

## 六、实事求是：真正不可替代、必须保留的高价值资产

在“大刀阔斧拆除官僚外壳”的同时，必须清醒保护 `ng-gateway` 团队积累下来的真正硬核质量资产，**绝不能倒洗澡水把孩子一起倒掉**：

1. **真实第三方协议对端互操作测试（核心护城河）**：
   - `libmodbus` (Modbus)、`lib60870` (IEC 104)、`libiec61850` (IEC 61850 MMS/GOOSE)、`open62541` (OPC UA)、`opendnp3` (DNP3)、`snap7` (S7) C 协议栈对端源码（`tests/fixtures/peers/`、`ng-gateway-protocols/*/tests/fixtures/`）以及 Mosquitto / Kafka / Pulsar 真实 Broker 互操作测试。
   - **保留策略**：保留这些真实协议对端与互操作用例，将其预构建为固定版本的测试用容器镜像或独立 `docker-compose.test.yml`，彻底剥离外层的 `prepare-peers` 哈希回执、`prepare-wheels` 现场 Cython 编译和 3.1 万行 `verify/gateway/` 壳子。
2. **协议编解码、SCL/NSD XSD 引擎与核心状态机单元测试**：
   - `ng-gateway-protocols/*` 的 560 个协议帧/边界/容错测试、`ng-gateway-xsd` + `ng-proto-iec61850` 的嵌入规则测试（以及 [schema_probe/mod.rs](../../../ng-gateway-xtask/src/verify/schema_probe/mod.rs#L25-L85) 中那 7 组极其精炼的正反 XML 冒烟样本——保留样本做常规集成测试即可，砍掉 `diagnostic_sha256` 签收包装）。
   - `ng-gateway-core` 中验证采集批次原子性、控制操作竞争与幂等、配额背压、异步取消与优雅排空的高价值行为测试。
   - `ng-gateway-repository` 中验证 SQLite 事务隔离、部分索引与查询计划不退化的真实 SQLite 回归测试。
   - `ng-gateway-protocols/iec61850/assets/` 中对 IEC 官方 SCL/NSD 原始规范 XML 文件的 `provenance.json` 校验（保护外部国际标准原文不被编辑器意外格式化，**合理且低维护成本**）。
3. **C11 vs Rust 原生 FFI ABI 布局与回调签名实时比对探针**：
   - [verify/abi/mod.rs](../../../ng-gateway-xtask/src/verify/abi/mod.rs#L78-L250) 中用 `syn` 解析 Rust `repr(C)` 声明并生成 C11 + Rust 双端探针实时编译运行比对 `sizeof`/`alignof`/`offsetof`/回调签名的核心机制，对防止动态加载驱动/插件 ABI 错位与内存越界极具价值！
   - **精简策略**：保留 ~400 行实时探针引擎（作为一个独立集成测试 `ng-gateway-sdk/tests/abi_layout.rs` 或精简 `xtask abi-check`），彻底删除 6,926 行 `native-abi-v3/v4/v5-lp64.json` 历史锁链。
4. **SDK 仓外消费者编译与装载冒烟测试**：
   - 用一个极简的仓外样例工程（1 南向 + 1 北向 + 1 内存预算用例）验证 `ng-gateway-sdk` 4 个包能独立打包、编译并被宿主正确装载。保留这一核心验证，但从 9,635 行压缩为 < 400 行。
5. **精选核心 UI E2E 冒烟与关键性能 Benchmark**：
   - 保留核心用户旅程（登录鉴权、创建通道/设备/点位、实时采集监控、离线控制台加载）的 Playwright E2E，常规运行标准 `pnpm test:e2e`，彻底废除 `browser-cases.v1..v11.json` 注册表。
   - 保留 `ng-gateway-bench`（4,411 行）作为开发者按需运行和 Nightly 趋势监控的压测工具。
6. **实用构建与发布打包工具**：
   - 保留 `xtask build`、`xtask deploy`、`xtask clean`、`xtask stage-ui`、`xtask package`（版本号统一推导、DEB/RPM/macOS tarball 装配）。

---

## 七、彻底重建方案（极简高效测试与 CI 体系）

### 7.1 全新目标测试金字塔

| 层级 | 定位与覆盖内容 | 运行工具 | 触发频率 | 耗时目标 | 相比现状的瘦身动作 |
|---|---|---|---|---:|---|
| **L0 静态门禁** | `rustfmt`、Workspace `clippy`、`cargo-deny`、`cargo-machete`、UI `typecheck`/`lint` | 标准 CLI（无需自研） | 每次 Push / PR + 本地 pre-push | **< 2 min** | 删除 30,500 行 `architecture/` + `semantic/` + `compiler_audit/` |
| **L1 单元与轻量集成测试** | 全仓纯 Rust 单测、协议编解码、状态机、内存 SQLite/事务回归、ABI 实时布局探针 | `cargo nextest run --workspace`（CI 2–4 分片） | 每次 Push / PR | **3–6 min** | 废除 376 项精确 libtest 注册表与单跑循环；拆分万行巨型测试文件；清理 281 个 xtask 元测试 |
| **L2 真实协议对端互操作测试** | Modbus/IEC104/IEC61850/OPC UA/DNP3/S7 真实 C 对端 + Mosquitto/Kafka/Pulsar Broker | `docker compose`（预构测试镜像）+ `cargo nextest --profile interop` | Nightly + 协议目录变更时触发 | **10–15 min** | 预构 C/Python 对端测试镜像到 GHCR，废除每次现编 Cython/tarball 与 6h 隔离实验 |
| **L3 端到端与 SDK 装载测试** | 精选 Playwright 核心 E2E（~15–25 条主链路）+ 真实二进制启停 + SDK 仓外消费者装载 | 原生 `playwright test` + 轻量 shell/rust 脚本 | Nightly + Web/SDK 变更时触发 | **10–15 min** | 废除 v1..v11 `browser-cases` 区块链与 10+ 项 SHA-256 校验；E2E 按功能分组而非绑定行号 |
| **L4 性能基准与长稳验证** | `ng-gateway-bench` 吞吐/延迟压测（记录趋势，非阻塞）；硬件/24h 稳定性仅发大版本前手动触发 | `ng-gateway-bench` + `bencher`/Prometheus 趋势 | 周度 / 发版前手动 | 按需 | 删除 31,678 行 `verify/gateway/` AB/BA 热锁与历史补丁回放引擎 |

### 7.2 `ng-gateway-xtask` 大瘦身逐模块砍留清单

目标：将 `ng-gateway-xtask` 从 **503 文件 / 169,406 LOC + 320,658 行 `verification/` 资产**，瘦身至 **~25 文件 / < 5,500 LOC**（代码量削减 **96.7%**，彻底回归“轻量构建与打包辅助 CLI”本质）。

| 当前模块 / 目录 | 当前 LOC | 处置动作 | 替代方案 / 保留理由 | 目标 LOC |
|---|---:|---|---|---:|
| `src/architecture/` (全目录) | 24,800+ | **彻底删除** | 用 `[workspace.lints]` + `cargo-deny` + `rustfmt` + `#![forbid(unsafe_code)]` 替代 | **0** |
| `semantic/` (独立 `ra_ap_hir` crate) | 5,747 | **彻底删除** | 取消自研准编译器，省去 750s 预算与 `ra_ap_*` 编译时间 | **0** |
| `src/verify/gateway/` (72 文件) | 31,678 | **彻底删除** | 性能压测回归 `ng-gateway-bench`；历史补丁与热锁配对引擎全删 | **0** |
| `tests/` (元测试 + 184 政策夹具) | 20,432 | **彻底删除**（仅留 ~300 行打包单测） | 验收工具本身瘦身后无需 2 万行防篡改元测试 | **300** |
| `src/verify/cases/` (376 路径注册表) | 4,633 | **彻底删除** | `cargo nextest run --workspace` 自动发现并运行全仓所有测试 | **0** |
| `src/verify/isolation/` (双容器 strace) | 4,932 | **彻底删除** | Rust 二进制通过 `cargo-deny` / `Cargo.lock` 保证零 Python 运行时依赖 | **0** |
| `src/verify/ci/` + `qualification/` + `engineering.rs` + `profiles.rs` + `quality_checks.rs` + `bindings.rs` | ~7,700 | **彻底删除** | 由 GitHub Actions 原生编排 Job 与状态，无需 Rust 内部监工与 12 份回执签收 | **0** |
| `src/verify/browser/` | 2,322 | **彻底删除** | 直接在 CI/本地跑 `pnpm --dir ng-gateway-ui/apps/web-antd test:e2e` | **0** |
| `src/verify/lifecycle/` + `system/` + `broker/` + `kafka/` + `execution/` + `release/` + `packaging/` + `evidence/` + `receipts/` | ~18,000+ | **彻底删除** | 转为标准 `docker-compose.test.yml` + 常规 Rust 集成测试 | **0** |
| `src/verify/peers/` + `xtask/peers/` | 19,602 | **剥离重组** | 删除 Cython/哈希锁外壳；仅保留 C/Rust 协议对端最小源码移入独立 `tools/test-peers/` 或测试容器 Dockerfile | **0** *(在 xtask 内)* |
| `src/sdk/` | 9,635 | **大幅精简（删 95%）** | 删除双架构 OCI 校验/本地注册表签收；保留 1 个轻量 `sdk check`（调 `cargo package --list` + `cargo-semver-checks` + 跑样例消费者编译） | **400** |
| `src/verify/abi/` | 1,391 | **精简保留（去 JSON 链）** | 保留 C11 vs Rust 实时布局与回调签名探针（~400 行），删掉 `native-abi-v3/v4/v5-lp64.json` | **400** |
| `src/verify/schema_probe/` | 287 | **迁移至产品集成测试** | 7 组 SCL/NSD 正反 XML 冒烟用例直接迁入 `ng-gateway-bin/tests/iec_xsd.rs` | **0** |
| `src/package/` + `src/main.rs` + `build_*` | ~4,800 | **精简保留** | 保留 `build`、`deploy`、`clean`、`stage-ui`、`package`（版本解析/DEB/RPM/macOS），去掉多余的 `cohort` 指纹锁与 `isolated_compiler` 包装 | **3,500** |
| `verification/` (非 Rust 资产 + `results/`) | 320,658 行 (132 MB) | **彻底删除** | 删除全部 `results/`、`browser-cases*.json`、`resource-contracts*.json`、`native-abi-*.json`、`native-cases.toml`、`semantic.toml`、`vendor-provenance.json`、`isolation.Dockerfile`、`performance/*.patch` | **0** |
| **总计** | **169,406 LOC + 132 MB** | **削减 > 96%** | 极简、易懂、零心智负担的纯构建/打包/ABI 探针工具 | **~4,600 LOC** |

### 7.3 用 < 150 行标准生态配置替代 30,500 行自研审计

1. **升级根 `Cargo.toml` 的 `[workspace.lints]`**（零维护成本取代 `RS003`/`RS006`/`RS007` 与 `compiler_audit`）：
   ```toml
   [workspace.lints.rust]
   unsafe_code = "deny" # 仅在 ng-gateway-native / ng-gateway-sdk 的 FFI 模块显式局部允许
   unexpected_cfgs = { level = "deny", check-cfg = ["cfg(ng_measurement)"] }

   [workspace.lints.clippy]
   undocumented_unsafe_blocks = "deny"
   unwrap_used = "deny"
   expect_used = "deny"
   wildcard_imports = "deny"
   allow_attributes = "deny"          # 强制用 #[expect(..., reason = "...")] 替代偷偷 #[allow]
   redundant_imports = "warn"
   ```
2. **新增 `deny.toml`（`cargo-deny`）**（取代 1,096 行 `dependency_graph.rs` 与供应链人工核查）：
   - 开启 `[advisories]`（RustSec CVE 扫描）、`[licenses]`（合规白名单）、`[sources]`（只允许 `crates.io` 及显式批准的 git 源）、`[bans]`（禁止纯领域/模型 crate 引入 `tokio`/`sea-orm`/`actix-web` 等 I/O 依赖，且追踪重复版本）。
3. **新增 `.config/nextest.toml`（`cargo-nextest`）**：
   - 定义 `default`（快速本地单测）、`ci`（开启 JUnit 报告、单测超时 60s、零静默重试）、`interop`（较长超时、标记串行/端口资源组 `test-groups`）三个 profile。
4. **启用快速链接器与 `sccache`**：
   - 在 CI 中配置 `RUSTC_WRAPPER=sccache` 与 `RUSTFLAGS="-C link-arg=-fuse-ld=lld"`（Linux），并将云端 `CARGO_BUILD_JOBS` 交由 Cargo 按 Runner 核心数自动决定（移除硬编码 `2`）。

### 7.4 彻底废除内部常量摘要执念与重构数据库迁移

| 类别 | 明确处置策略 |
|---|---|
| **必须保留的 3 类合理完整性校验** | ① `Cargo.lock` & `pnpm-lock.yaml`（生态原生依赖锁）；<br>② 发布产物面向最终用户的 `.sha256` 校验文件 + GitHub 原生 SLSA Provenance / CycloneDX SBOM；<br>③ IEC 61850 官方国际标准原文（`ng-gateway-protocols/iec61850/assets/`）的原文完整性校验（防止规范文件意外损坏）。 |
| **彻底废除的 9 类防篡改执念** | ① CI 同批下游对 `ng-gateway-xtask` 和 `gateway-ui.tar` 的二次 `sha256sum`；<br>② `browser/mod.rs` 对 `chrome-headless-shell`/`node`/`pnpm` 运行前后的双重 SHA-256；<br>③ `browser-cases` v1..v11 区块链与行号硬编码；<br>④ `resource-contracts` 7 份 JSON、字节偏移 `span` 与逆向字符串还原 `Cargo.lock`；<br>⑤ `cases/mod.rs` 对 `3776c3fe` 107 项合约的逆推 SHA-256；<br>⑥ `isolation/mod.rs` 对 `a2cb588a` 75 个已删 `.py` 的 Git 对象回溯；<br>⑦ `history/frozen.rs` 对未编译第三方文件 LF/CRLF 的哈希特判；<br>⑧ `ng-gateway-sdk/build.rs` 将 C 头文件注释字节编入运行时 ABI 指纹（应改为基于**显式语义 ABI 主版本号 `NG_PLUGIN_ABI_V5`** + `verify abi` 实时布局检查，修改注释绝不破坏兼容！）；<br>⑨ 生产代码 `installation/mod.rs` 的 `EXPECTED_SCHEMA_HASH` 僵死锁。 |
| **SQLite 生产 Schema 演进方案** | 废除 [installation/mod.rs](../../../ng-gateway-repository/src/persistence/installation/mod.rs#L27-L162) 中拒绝任何 Schema 变更的 `EXPECTED_SCHEMA_HASH`，回归标准的**单调递增版本化迁移**（SeaORM Migrator 或嵌入式 `migrations/V0001..V000N.sql` + `schema_migrations` 表 + 启动时 `PRAGMA quick_check` / `foreign_key_check`）。通过单元测试覆盖“空库初始化 + 旧版本向新版本幂等迁移 + 失败事务回滚”，彻底解锁工业现场平滑升级能力。 |

### 7.5 全新三层极简 CI/CD 流水线设计

```mermaid
flowchart LR
    subgraph PR["1. ci-pr.yml (Push / PR — 目标 5–10 分钟)"]
        PF["changes (15s)<br/>dorny/paths-filter<br/>rust / ui / docs"]
        LINT["rust-lint (2m)<br/>fmt + clippy + cargo-deny<br/>+ cargo-machete"]
        TEST["rust-test x3 分片 (5-8m)<br/>sccache + lld + cargo-nextest<br/>含 ABI 实时布局探针"]
        UICI["ui-check (3m)<br/>pnpm lint + typecheck + vitest"]
        PF -->|rust| LINT
        PF -->|rust| TEST
        PF -->|ui| UICI
    end

    subgraph NIGHTLY["2. ci-nightly.yml (每日定时 / 手动 — 目标 30–45 分钟)"]
        FEAT["all-features & msrv (15m)<br/>含 cargo-semver-checks (SDK)"]
        INTEROP["protocol-interop (15m)<br/>docker-compose: Broker + 预构 C Peers<br/>nextest --profile interop"]
        E2E["ui-e2e (15m)<br/>精选 15-25 条主链路 Playwright<br/>+ 真实网关二进制"]
        SDKSMOKE["sdk-smoke (10m)<br/>4 crate cargo package + 仓外样例编译装载"]
    end

    subgraph REL["3. release.yml (Tag v* / Release — 目标 20–30 分钟)"]
        VAL["validate-tag (1m)<br/>检查 Cargo.toml / Chart.yaml 版本一致"]
        UI["build-ui (3m)<br/>Node 22 + pnpm 构建一次，共享给全平台"]
        MAC["macos-pkg x2 (15m)<br/>arm64 + x64 tarball + sha256"]
        LIN["linux-pkg x2 (15m)<br/>ubuntu-24.04 & ubuntu-24.04-arm 原生编 DEB/RPM"]
        DOC["docker-multiarch (15m)<br/>复用 build-ui 产物，不再重复构建 UI"]
        PUB["publish & attest (3m)<br/>GH Release + Homebrew Tap + Helm OCI<br/>+ SLSA Provenance + CycloneDX SBOM"]
        VAL --> UI --> MAC & LIN & DOC --> PUB
    end
```

#### 新旧 CI 架构核心指标对比

| 指标 | 当前 CI（`check-build.yml` + `release-publish.yml`） | 重建后 CI（`ci-pr` + `ci-nightly` + `release`） | 改善幅度 |
|---|---|---|---|
| **CI YAML 总行数** | 1,621 行（含大量手工 sha256/jq/strace shell） | **~350–450 行**（3 个清晰小文件） | **-75%** |
| **PR 反馈时间** | 30–90+ 分钟（超时配额 370 分钟） | **5–10 分钟**（热缓存） | **提速 5–10x** |
| **仅改文档/UI 时 Rust 编译** | 强制全仓跑满 4 个 Rust Job | **0 秒跳过**（路径过滤） | **-100%** |
| **全量回归成本** | 11 组上游 + 12 份回执 + 4 组串行热测，配额 > 100 机时 | Nightly 并行 **30–45 分钟**，零人工签收 | **成本降 > 95%** |
| **本地运行全套日常检查** | 78 KB 文档、10+ 环境变量、手拷 `0500` peer、12+ 命令 | **3 条标准命令**：`cargo clippy`、`cargo nextest run`、`cargo deny check` | **开发心智减负 90%+** |
| **供应链安全标准性** | 私有 JSON 信封 + 内部互相校验（外部不可验证） | 行业标准 **SLSA Provenance (Sigstore) + CycloneDX SBOM** | **真正可被外部客户/审厂工具验证** |

---

## 八、分阶段执行路线图（P0 / P1 / P2）

### P0 阶段（第 1 周）：立即止血，立降 80% 研发阻力
1. **清理历史僵尸与解耦日常开发阻塞**：
   - 删除本地 `ng-gateway-xtask/verification/results/`（124.63 MB）与 `docs/archive/governance/`（1.53 MB），清理 `ng-gateway-xtask/verification/README.md` 过时流程。
   - 移除 `resource_policy`（`AR008` 7 份 JSON 字节偏移校验）、`cases/mod.rs` 的 `3776c3fe` 哈希逆推、`browser/catalog.rs` 的 v1..v11 哈希链、`isolation/mod.rs` 的 `a2cb588a` 历史回溯。
2. **上线极速 PR CI（`ci-pr.yml`）**：
   - 引入 `dorny/paths-filter`、`Swatinem/rust-cache` + `sccache` + `lld` + `cargo-nextest`（3 分片），移除云端 `CARGO_BUILD_JOBS=2` 限制。
   - 将原 `check-build.yml` 中 `quick`/`compiler-contexts`/`engineering` 替换为轻量 PR 门禁，立即把 PR 等待从小时级拉回 **< 10 分钟**。

### P1 阶段（第 2–3 周）：大刀阔斧瘦身 `ng-gateway-xtask` 与切换标准工具链
1. **切换标准 Rust 质量工具链**：
   - 补全根 `Cargo.toml` `[workspace.lints]`，新增 `deny.toml` 与 `.config/nextest.toml`，在 CI 中接入 `cargo-deny`、`cargo-machete`、`cargo-semver-checks`。
2. **执行 `ng-gateway-xtask` 彻底瘦身（169,406 → < 5,500 LOC）**：
   - 整体删除 `ng-gateway-xtask/semantic/`、`src/architecture/`、`src/verify/gateway/`、`src/verify/isolation/`、`src/verify/cases/`、`src/verify/ci/`、`src/verify/qualification/`、`src/verify/browser/` 及 2 万行元测试 `tests/`。
   - 将 `verify/abi` 精简为纯实时 C11/Rust 探针（删 `native-abi-v3/v4/v5-lp64.json`）；将 `schema_probe` 7 组用例迁入 `ng-gateway-bin/tests/`；将 `sdk/` 精简为 `cargo package` + 最小外部消费者验证。
3. **解除生产路径上的摘要枷锁**：
   - 将 `ng-gateway-repository/src/persistence/installation/mod.rs` 的 `EXPECTED_SCHEMA_HASH` 改造为标准版本化增量 SQL 迁移框架。
   - 将 `ng-gateway-sdk/build.rs` 的 ABI 兼容判定改为语义版本常量，避免改注释破坏插件兼容性。

### P2 阶段（第 4–6 周）：测试体系现代化与 Nightly/Release 体系完工
1. **测试资产重构与分层**：
   - 拆分巨型单文件测试（如 10,099 行 `iec61850/tests/unit/mod.rs`、6,699 行 `core/tests/unit/southward/ingress/mod.rs`），清理重复的 mock 样板，区分单元层与重型进程/网络层。
   - 将 6 类真实 C 协议对端打包为预构测试 Docker 镜像（发布至 GHCR，随对端源码变动按需重建），编写标准 `docker-compose.test.yml` 支撑 Nightly 协议互操作套件。
   - 梳理 `ng-gateway-ui` 的 43 个 `.spec.ts`，抽离 15–25 条高价值主链路作为稳定 Nightly E2E，常规用标准 `playwright test` 驱动。
2. **升级发布流水线（`release.yml`）**：
   - 统一 Node 版本（22 LTS），让 Linux DEB/RPM 构建直接使用原生 `ubuntu-24.04-arm` Runner（淘汰缓慢的 `cross` 容器），让 Docker 构建复用上游 `build-ui` 产物避免重复编前端。
   - 接入 GitHub 原生 `actions/attest-build-provenance`（SLSA Provenance）与 `cargo-cyclonedx`（SBOM），替代私有签收文件。

---

## 九、需要用户拍板的关键决策问题

在推进重构前，以下 5 个高杠杆问题需要您结合项目实际商业与合规背景最终拍板：

1. **外部工业合规 / 第三方审计签收要求**：
   - 当前这套极其严苛的“双容器 `strace` 解释器隔离、12 份终态回执 `verify signoff`、历史基线不可变取证链”，是否是某家特定工业客户、电力/工控认证机构或内部合规部门强制要求交付的审计材料？
   - 若**否**（纯粹是前期内部追求极致严谨时演进出来的过度设计），建议按本方案 **100% 彻底废除**，改用业界通行的 **GitHub SLSA Provenance + CycloneDX SBOM + 标准 JUnit/Playwright 报告**。
2. **历史性能基线 AB/BA 热锁门禁的去留**：
   - 专用自托管主机上串行跑 4 组（24 小时配额）AB/BA 对照与历史 commit `4a60f565` 的强制 95% 门禁，是否接受降级为**“按需/大版本发版前手动触发的性能基准对比 + Nightly 趋势监控（非阻断合并）”**？
3. **生产 SQLite 数据库 `EXPECTED_SCHEMA_HASH` 改造授权**：
   - 当前 [installation/mod.rs](../../../ng-gateway-repository/src/persistence/installation/mod.rs#L31-L162) 严禁任何 Schema 差异并要求“新建空库”。是否同意彻底移除该硬编码哈希校验，改为标准版本化增量 SQL Migration 以支持现场网关平滑升级？
4. **SDK ABI 兼容边界策略**：
   - 是否同意将插件装载兼容性检查从“对 `ng_gateway_plugin_v5.h` 原字节算 SHA-256（改注释即失配）”改为“**显式 ABI 主版本号 + 实时 C11/Rust 布局探针 + `cargo-semver-checks`**”？
5. **UI E2E 套件（142 条 / 5 万行）的运行定位**：
   - 是选择**“全部保留但移入 Nightly 流水线并用原生 Playwright 运行（仅彻底删掉 `browser-cases.v1..v11.json` 锁链）”**，还是同时对其做一次**去重瘦身（保留核心 20–30 条主链路，把细节表单校验下沉到前端 Vitest 组件单测）**？
