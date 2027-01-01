# 文档 03：测试体系、验收重构、极简 `xtask` 与三层现代 CI 详细设计

> **文档定位**：`ng-gateway` 终极重构蓝图 —— 质量工程、构建工具链与 CI/CD 基础设施详设文档  
> **设计范围**：`ng-gateway-xtask`（169.4k → ~4.6k LOC 重构）、现代 Rust 静态门禁栈、四层高信噪比测试金字塔、预构协议对端镜像体系、三层 GitHub Actions 流水线、开发者 5 命令极简工作流与分阶段迁移验收方案  
> **前置锁定架构对齐**：14 个内置驱动/插件随 Feature 预设静态编译入 `ng-gateway-bin`；外部插件采用 gRPC-UDS + 可选 `memfd` 共享内存环（彻底废除 `dlopen` C ABI v5）；唯一发布至 `crates.io` 的包为 `ng-gateway-plugin-sdk`；Web 迁移至 Axum 0.8 + `utoipa` OpenAPI 3.1 + RFC 9457；SQLite 迁移至 WAL + `FULL` + `sea-orm-migration`（彻底废除 `EXPECTED_SCHEMA_HASH`）；拆分特权守护进程 `ng-netd` 与独立校验工具 `ng-iec61850-lint`；`third-party/dnp3` 暂维持现状并在 `deny.toml` 显式带注释白名单豁免；`ng-gateway-ui` 不触碰 6 个闲置模板壳体。

---

## 执行总览：从“司法取证式验收巨兽”回归现代 Rust 质量工程

基于前期审计报告 [`03-over-testing-verification-and-ci.md`](../reports/03-over-testing-verification-and-ci.md) 的实测基线，`ng-gateway` 当前存在严重的**验证代码倒挂**（生产代码 449,944 LOC vs 测试与验证 452,964 LOC；单 [`ng-gateway-xtask`](../../../ng-gateway-xtask/Cargo.toml) 即达 **503 文件 / 169,406 LOC**，附加 **320,658 行 / 132.2 MB** `verification/` 资产与 **1,621 行** GitHub Actions YAML），导致近 25 次提交中有 **80%** 在修复或伺候验证框架本身。

本次重构的核心原则是**“只留真防线、彻底砍官僚、全面拥抱 Rust 原生标准生态”**：

| 工程指标 | 重构前实测基线 | 重构后目标基线 | 降幅 / 提速 |
|---|---:|---:|---:|
| `ng-gateway-xtask` 代码规模 | 503 文件 / **169,406 LOC**（含 590 元测试） | **~16 文件 / ~4,600 LOC**（含 ~25 单测） | **-97.3%** |
| `ng-gateway-xtask/verification/` + `results/` | 216 文件 / 320,658 行 / **132.2 MB**（38.3 万 SHA-256） | **0 文件 / 0 MB**（目录整体删除） | **-100%** |
| `docs/archive/governance/` 残留账本 | 59 文件 / **1.53 MB**（2,621 SHA-256） | **0 文件 / 0 MB**（整体删除） | **-100%** |
| 自研准编译器（`architecture/` + `semantic/` + `rustc-audit`） | **~30,500 LOC**（`ra_ap_hir` 750s 预算） | **0 LOC**（`[workspace.lints]` + `clippy.toml` + `cargo-deny` + `cargo-machete`） | **-100%** |
| 精确路径注册表 & 历史哈希链（`cases/` + `browser-cases.v1..v11` + `resource-contracts`） | 376 项硬编码路径 + 11 版浏览器链 + 8 份字节偏移 JSON | **0**（`cargo-nextest` 自动发现 + 原生 Playwright + `sea-orm-migration`） | **-100%** |
| PR CI 反馈时长与超时配额 | 实跑 30–90+ min（配额 **370 min**，4 遍冷编译） | **5–10 min**（路径过滤 + `sccache` + `mold`/`lld` + `nextest` 3 分片） | **提速 5–10x** |
| 全量回归（Nightly）耗时与算力 | 手动触发 11 上游 + 12 回执 + 24h 串行热锁（**>100 机时**） | **30–45 min**（并行矩阵 + 预构 GHCR 对端镜像） | **算力降 >95%** |
| 供应链安全证明 | 内部私有 JSON 回执互相核对 SHA-256（外部不可验） | GitHub 原生 **SLSA Provenance (Sigstore OIDC)** + **CycloneDX SBOM (`syft`)** | 行业标准可验 |
| 本地日常开发校验流程 | [`verification/README.md`](../../../ng-gateway-xtask/verification/README.md) 417 行 / 78 KB，12+ 命令 | **5 条日常命令**覆盖 99% 开发场景 | 心智负担 **-90%+** |

---

## 一、`ng-gateway-xtask`（169.4k → ~4.6k LOC）精确删留清单与新架构设计

### 1.1 精确到目录与文件的全仓清理清单（Deletion Manifest）

下表列出本次重构中必须**整目录或整文件彻底删除**的验证与历史债务资产。删除遵循“**删前确认替代门禁已就位**”原则（详见第六章分阶段路线图）。

#### A. `ng-gateway-xtask` 内部彻底删除清单

| 序号 | 精确路径（目录 / 文件） | 当前规模 | 删除原因与替代去向 |
|---:|---|---:|---|
| 1 | [`ng-gateway-xtask/semantic/`](../../../ng-gateway-xtask/semantic/Cargo.toml) | 22 `.rs` / 5,747 LOC | 整包引入 `ra_ap_hir = 0.0.358` 的自研准编译器（750s 预算）。彻底废除，由 `rustc` + `[workspace.lints]` + `clippy.toml` 原生承担 |
| 2 | [`ng-gateway-xtask/src/architecture/`](../../../ng-gateway-xtask/src/architecture/mod.rs)（含 `authored/`、`compiler_audit/`、`module_layout/`、`semantic_*/`、`source_bindings/`、`dependency_graph.rs`、`resource_policy.rs`、`vendor_provenance.rs` 等全部 26 项） | ~24,800 LOC | 31 条私定静态规则与 `RUSTC_WRAPPER` 参数劫持。`RS003/006/007` 切 `[workspace.lints]`，`AR001/003` 切 `deny.toml [bans].wrappers`，`AR008` 切行为单测，其余废除 |
| 3 | [`ng-gateway-xtask/src/verify/gateway/`](../../../ng-gateway-xtask/src/verify/gateway)（72 文件，含 `history/frozen.rs`、`commissioning/stability.rs`、`commissioning/oracle/`、`dirty.rs`） | **31,678 LOC** | 24h 热锁、AB/BA 配对与 LF/CRLF 历史补丁回放巨兽。**先提取**唯一 `open62541` 构建脚本 [`commissioning/events/build.rs`](../../../ng-gateway-xtask/src/verify/gateway/commissioning/events/build.rs) 至 `tools/test-peers/` 后整目录删除；性能压测回归 [`ng-gateway-bench`](../../../ng-gateway-bench/Cargo.toml) 非阻断趋势监控 |
| 4 | [`ng-gateway-xtask/src/verify/cases/`](../../../ng-gateway-xtask/src/verify/cases/mod.rs)（`contracts.rs`、`lifecycle.rs`、`foundation.rs`、`collection.rs`、`delivery.rs`、`schema.rs`） | 4,633 LOC | 376 项精确 libtest 路径注册表与历史 commit `3776c3fe` 的 107 项 SHA-256 数学逆推。由 `cargo nextest run --workspace` 自动发现全仓测试取代 |
| 5 | [`ng-gateway-xtask/src/verify/isolation/`](../../../ng-gateway-xtask/src/verify/isolation/mod.rs) | 4,932 LOC | 回溯 commit `a2cb588a` 75 个已删 `.py` 脚本与双断网容器 `strace -ff` 360m 隔离实验。由 `Cargo.lock` + `deny.toml` 零 Python 运行时依赖保证 |
| 6 | [`ng-gateway-xtask/src/verify/browser/`](../../../ng-gateway-xtask/src/verify/browser/catalog.rs) | 2,322 LOC | `include_bytes!` 编入 `browser-cases.v1..v11.json` 11 版区块链与运行前后双重 `chrome-headless-shell` 哈希。直接由 Playwright 原生命令取代 |
| 7 | [`ng-gateway-xtask/src/verify/abi/`](../../../ng-gateway-xtask/src/verify/abi/mod.rs) | 1,391 LOC | C ABI v5 布局探针与 v3/v4/v5 静态 JSON 锁链。新架构下 14 内置驱动全静态编译、外部插件切 gRPC-UDS，**彻底不再存在 `dlopen` C ABI**；协议演进改由 `buf breaking` + `cargo-semver-checks` 守护 |
| 8 | [`ng-gateway-xtask/src/verify/ci/`](../../../ng-gateway-xtask/src/verify/ci/mod.rs)、`qualification/`、`engineering.rs`、`profiles.rs`、`quality_checks.rs`、`bindings.rs`、`receipts.rs`、`evidence.rs`、`terminal.rs`、`execution/`、`checkout.rs`、`command.rs`、`compiled.rs`、`compiler.rs`、`coordinates.rs`、`discovery.rs`、`libtest.rs`、`retired/` | ~16,500 LOC | 自研 CI 监工引擎、12 份终态 JSON 回执签收、4 遍 Clippy 调度壳子。全部由 GitHub Actions 原生 Job 拓扑与 JUnit 报告取代 |
| 9 | [`ng-gateway-xtask/src/verify/`](../../../ng-gateway-xtask/src/verify/mod.rs) 剩余子目录（`benchmarks.rs`、`broker/`、`cargo/`、`config/`、`contract_codegen/`、`contracts/`、`device/`、`docker.rs`、`ethernet_ip/`、`foundation.rs`、`iec61850/`、`iec_assets.rs`、`kafka/`、`lifecycle/`、`native_build.rs`、`native_cases/`、`packaging/`、`peer.rs`、`peers/`、`performance/`、`profilers/`、`release/`、`schema_probe/`、`system/`、`ui_assertions.rs`、`wire_fixtures/`） | ~21,000 LOC | **严禁先删后迁！必须先完成资产提取**：① `schema_probe/` 7 组正反 SCL/NSD XML 样本在 **Stage 1 (`S1.1`) 暂迁入已存在的 `ng-gateway-protocols/iec61850/tests/schema_smoke.rs`**（Stage 2 `S2.9` 建好 `ng-iec61850-lint` 后再随 `ng-gateway-xsd` 移入 `ng-iec61850-lint/tests/schema_smoke.rs`）；② `contract_codegen/` 废除，改用 `xtask openapi export/check` + `openapi-typescript`；③ 先提取全部 **7 大协议对端**（含补漏的 **`ethernet_ip/`** `cip-scalar-reference`/`logix-reference`、`iec61850/build.rs`、`peers/runtime/melsec.rs`、`peers/{modbus,native}.rs`）配方至 `tools/test-peers/`；④ 其余全删 |
| 10 | [`ng-gateway-xtask/src/sdk/`](../../../ng-gateway-xtask/src/sdk/mod.rs) 与 [`sdk_public_paths.rs`](../../../ng-gateway-xtask/src/sdk_public_paths.rs) | 9,700 LOC | 4 个旧 SDK crate 的离线 registry、QEMU 双架构 OCI tar 解包与发布回读。唯一发往 crates.io 的新包为 `ng-gateway-plugin-sdk`，由 `cargo package --locked` + `cargo-semver-checks` + crates.io OIDC 取代 |
| 11 | [`ng-gateway-xtask/src/build_artifacts.rs`](../../../ng-gateway-xtask/src/build_artifacts.rs)、[`build_cohort.rs`](../../../ng-gateway-xtask/src/build_cohort.rs)、[`build_inputs.rs`](../../../ng-gateway-xtask/src/build_inputs.rs)、[`isolated_compiler.rs`](../../../ng-gateway-xtask/src/isolated_compiler.rs)、[`protocol_boundary.rs`](../../../ng-gateway-xtask/src/protocol_boundary.rs)、[`test_layout.rs`](../../../ng-gateway-xtask/src/test_layout.rs) | ~3,500 LOC | 14 个 `cdylib` 驱动队列指纹锁、`isolated_compiler` 劫持包装与重复边界检查。内置驱动静态链接入单一二进制后彻底不再需要 `cohort` 机制 |
| 12 | [`ng-gateway-xtask/peers/`](../../../ng-gateway-xtask/peers/Cargo.toml) | 41 文件 / 13,206 LOC | `ng-gateway-verification-peer`（含 `0500` 权限检查、AP/hostapd 模拟器、Excel 压测表生成器等）。剔除官僚壳子后，保留真正被集成测试使用的极简辅助工具迁移至 [`tests/support/`](../../../tests/support)（~600 LOC）或协议对端镜像，原 crate 移出 Workspace |
| 13 | [`ng-gateway-xtask/tests/`](../../../ng-gateway-xtask/tests)（74 个元测试 `tests/unit/*.rs` + 184 个 `tests/fixtures/policy/` + `retired_commands.rs` + `.mjs` 脚本） | 154 文件 / 20,432 LOC | 281 个“测试验收工具是否防篡改”的元测试。仅将 [`tests/fixtures/peers/modbus_tcp.c`](../../../ng-gateway-xtask/tests/fixtures/peers/modbus_tcp.c) 迁入 `tools/test-peers/fixtures/modbus/`，其余整目录清空，新 `xtask` 仅留 ~300 LOC 常规单测 |

#### B. 非 Rust 历史资产、仓内哈希锁与过时工作流清理清单

| 序号 | 精确路径（目录 / 文件） | 当前规模 / 占用 | 处置动作与原因 |
|---:|---|---:|---|
| 1 | [`ng-gateway-xtask/verification/results/`](../../../ng-gateway-xtask/verification/results) | 101 目录 / 154 文件 / **124.63 MB** | **立即 `rm -rf` 物理删除**（含 383,494 条 SHA-256，突破了 [`build-artifacts.md`](../../../docs/architecture/build-artifacts.md#L19) 上限） |
| 2 | [`ng-gateway-xtask/verification/`](../../../ng-gateway-xtask/verification)（其余全部目录与文件：`browser-cases*.json` v1..v11、`architecture/native-abi-v3..v5-lp64.json`、`architecture/resource-contracts*.json` 8 份、`architecture/semantic.toml`、`architecture/native-cases.toml`、`architecture/vendor-provenance.json`、`contracts/page_contract_codegen.mjs`、`fixture-cases.json`、`isolation.Dockerfile`、`performance/`、`system/locks/*.json`、`README.md` 417 行） | 62 文件 / **~7.6 MB**（git tracked） | **先提取后 `git rm -rf` 删除**：删除前必须先将 [`performance/commissioning-events/subscription.c`](../../../ng-gateway-xtask/verification/performance/commissioning-events/subscription.c)（`open62541` 唯一 C 服务端源码）、[`performance/commissioning-events/reports.c`](../../../ng-gateway-xtask/verification/performance/commissioning-events/reports.c)（IEC 61850 URCB 事件源）及 [`system/locks/{melsec,opcua,mms,broker}.json`](../../../ng-gateway-xtask/verification/system/locks/melsec.json) 版本锁抽入 `tools/test-peers/`；`verification/README.md` 由 `docs/development/testing.md`（<120 行）替代 |
| 3 | [`docs/archive/governance/`](../../../docs/archive/governance) | 59 文件 / **1.53 MB** | **立即 `rm -rf` 删除**（残留旧 `check.py`、988 KB `ledger.json` 与 2,621 条历史 SHA-256） |
| 4 | [`.github/workflows/check-build.yml`](../../../.github/workflows/check-build.yml) & [`.github/workflows/release-publish.yml`](../../../.github/workflows/release-publish.yml) | 1,621 行 YAML | **整体替换**为三层标准流水线 `ci-pr.yml`、`ci-nightly.yml`、`release.yml`（合计 ~480 行） |
| 5 | [`ng-gateway-repository/src/persistence/installation/mod.rs`](../../../ng-gateway-repository/src/persistence/installation/mod.rs#L27-L32) 中 `EXPECTED_SCHEMA_HASH` 与 `CATALOG_LIMIT = 292 + 1` | 生产运行时僵死校验 | **废除**，替换为标准 `sea-orm-migration` 增量迁移与 L2 SQLite 回归测试 |
| 6 | [`ng-gateway-sdk/abi/ng_gateway_plugin_v5.h`](../../../ng-gateway-sdk/Cargo.toml#L18-L35) 与 `build_identity/`、`build.rs` 字节指纹 | 旧 C ABI v5 契约 | 随外部插件切向 gRPC-UDS（`.proto` + `ng-gateway-plugin-sdk`）**彻底归档删除** |
| 7 | `deploy/linux/scripts/runtime/verify-builtin.sh` 与 [`package.sh`](../../../deploy/linux/scripts/packaging/package.sh#L67-L94) 中 `sha256sum` 重复自检循环 | 旧 `cdylib` 验签壳子 | **Stage 5.4 (`S5.4`) 新版打包体系切换时删除**：Stage 1–4 过渡期保留 `ng-gateway-xtask/src/package/version/mod.rs`（235 LOC）与最小兼容打包入口衔接现网 `deploy/{linux,homebrew,docker}`，待 Stage 4 组合根静态化（`S4.4`，协同 `S2.8` `ng-netd` + `S2.9` `ng-iec61850-lint`）及 Stage 5.4 (`S5.4`) 完成后统一切换到新 `xtask package linux/macos` 并清除旧 `verify-builtin.sh` |

> [!IMPORTANT]
> **唯一明确保留的静态原文完整性校验**：[`ng-gateway-protocols/iec61850/assets/`](../../../ng-gateway-protocols/iec61850/assets) 下的 IEC 61850 官方国际标准 SCL/NSD XML 原件 `provenance.json` 校验予以**保留**（仅保护只读国际标准原文不被 IDE 自动格式化破坏，零日常研发摩擦，作为一个轻量单测运行在 `ng-proto-iec61850` 内）。

---

### 1.2 新 `ng-gateway-xtask` 极简架构设计（目标 ~4,600 LOC）

重构后的 `ng-gateway-xtask` 彻底回归 Rust 社区中 `cargo xtask` 的本来定位：**零魔法、零自证、零编译器劫持的跨平台构建与工程任务编排器**。全 crate 控制在 **~16 个文件、~4,600 LOC**，冷编译耗时 **< 4 秒**。

#### A. 新目录结构与精确代码行预算

```text
ng-gateway-xtask/
├── Cargo.toml                  # 精简至 9 个核心依赖（移除 syn/proc-macro2/goblin/rustix/cap-std 等）
├── src/
│   ├── main.rs                 # ~180 LOC  — Clap CLI 入口、5 个顶级子命令分发、统一退出码
│   ├── workspace.rs            # ~220 LOC  — workspace 根目录定位、Cargo.toml 版本解析、预设 Feature 映射表
│   ├── cmd.rs                  # ~200 LOC  — 统一子进程执行封装（实时流式输出、超时、清晰错误上下文）
│   ├── build/
│   │   ├── mod.rs              # ~420 LOC  — `xtask build` 主逻辑：Preset Feature 拼装、UI 按需联动、目标三元组构建
│   │   └── presets.rs          # ~260 LOC  — 官方 Feature 预设矩阵（minimal/standard/power/factory/full）与组合校验
│   ├── ui/
│   │   └── mod.rs              # ~480 LOC  — `xtask stage-ui`：pnpm 构建 web-antd、确定性目录拷贝、Gzip/Brotli 预压缩与清单输出
│   ├── openapi/
│   │   └── mod.rs              # ~520 LOC  — `xtask openapi export|check`：子进程调 `--bin ng-openapi-export`，生成 openapi.v1.json + openapi.d.ts 并校验漂移
│   ├── package/
│   │   ├── mod.rs              # ~320 LOC  — `xtask package` 主入口（version / linux / macos / checksums）
│   │   ├── version.rs          # ~280 LOC  — 统一产品 SemVer / Git Tag / Linux dpkg-rpm 版本映射 & Chart.yaml 校验
│   │   ├── linux.rs            # ~540 LOC  — 装配 rootfs（ng-gateway + ng-netd + ng-iec61850-lint + systemd）并调 nfpm 生成 DEB/RPM
│   │   └── macos.rs            # ~340 LOC  — 装配单顶层目录 macOS tarball（含 --no-mac-metadata）+ Homebrew Formula 渲染
│   └── peers/
│       ├── mod.rs              # ~360 LOC  — `xtask peers` 主入口（pull / build / status / up / down）
│       └── catalog.rs          # ~220 LOC  — 读取 tools/test-peers/peers.toml，管理 GHCR 预构镜像拉取或本地源码构建
└── tests/
    └── cli_contract.rs         # ~260 LOC  — 仅测版本映射规则、Preset Feature 解析与 CLI 参数契约（零元测试）
                                # ─────────────────────────────────────────────────────────────
                                # 合计：16 文件，~4,600 LOC（相比原 169,406 LOC 削减 97.3%）
```

#### B. 精简后的 `ng-gateway-xtask/Cargo.toml`

对比原 [`ng-gateway-xtask/Cargo.toml`](../../../ng-gateway-xtask/Cargo.toml)（28 个依赖，含重型 `syn`/`proc-macro2`/`goblin`/`cap-std`/`quick-xml`/`zip`），新依赖树削减 68%：

```toml
[package]
name = "ng-gateway-xtask"
version = { workspace = true }
edition = { workspace = true }
publish = false
rust-version = { workspace = true }

[[bin]]
name = "ng-gateway-xtask"
path = "src/main.rs"

[dependencies]
anyhow = { workspace = true }
clap = { version = "4.6.7", features = ["derive", "env"] }
flate2 = { workspace = true }
hex = { workspace = true }
semver = "1.0"
serde = { workspace = true, features = ["derive"] }
serde_json = { workspace = true }
sha2 = { workspace = true }
tar = { version = "0.4", default-features = false }
toml = "0.9"
walkdir = "2.5"

[dev-dependencies]
tempfile = { workspace = true }

[lints]
workspace = true
```

#### C. 五大核心子命令 CLI 完整契约

```mermaid
flowchart LR
    CLI["cargo xtask"] --> B["build<br/>预设 Feature 编译<br/>ng-gateway / ng-netd / ng-iec61850-lint"]
    CLI --> U["stage-ui<br/>构建并装配 web-antd<br/>静态资源至 ui-dist"]
    CLI --> O["openapi<br/>export / check<br/>子进程导出 openapi.v1.json<br/>生成 packages/types openapi.d.ts"]
    CLI --> P["package<br/>version / linux (deb+rpm)<br/>macos (tarball+formula)"]
    CLI --> R["peers<br/>拉取/构建 7 大真实协议对端镜像<br/>启停 compose.interop.yml"]
```

1. **`cargo xtask build` — 预设 Feature 静态构建（取代旧 `cohort` / `deploy` / 14 个 `cdylib` 编译）**
   - **背景**：新架构下 14 个内置南向驱动（`modbus`/`s7`/`iec104`/`iec61850`/`opcua`/`mc`/`dlt645`/`dnp3`/`cjt188`/`ethernet-ip`）与北向插件（`thingsboard`/`kafka`/`pulsar`/`opcua-server`）全部静态编入 `ng-gateway-bin`，彻底取消 `drivers/builtin/*.so` 动态扫描与部署目录。
   - **预设 Feature 矩阵（定义于 `ng-gateway-bin/Cargo.toml` 并由 `xtask/src/build/presets.rs` 统一驱动）**：
     | Preset 名称 | 包含静态编译模块 | 典型适用场景 | 预估增量编译耗时 |
     |---|---|---|---:|
     | `minimal` | 核心引擎 + `driver-modbus` + `plugin-thingsboard` + 外部 gRPC-UDS 插件宿主 | 本地快速迭代、轻量边缘盒子、PR 冒烟 | 极快 |
     | `standard` *(默认)* | `minimal` + `driver-s7`, `driver-opcua`, `driver-mc`, `driver-ethernet-ip`, `plugin-kafka`, `plugin-opcua-server` | 通用工厂制造边缘网关 | 中 |
     | `power` | `minimal` + `driver-iec104`, `driver-iec61850`, `driver-dnp3`, `driver-dlt645`, `driver-cjt188` | 电力变电站 / 能源计量网关 | 中 |
     | `full` | 全部 10 个内置南向驱动 + 全部 4 个内置北向插件 + `ui-embedded`（可选） | 官方全功能发行版 / Nightly 全量测试 | 完整 |
   - **核心参数**：
     ```bash
     cargo xtask build \
       --preset standard|minimal|power|full \
       --features driver-iec61850,ui-embedded \   # 附加单项 feature
       --profile dev|release \
       --target <triple> \                         # 可选，默认宿主三元组
       --bins gateway,netd,iec61850-lint \         # 默认按 OS 自动选择（Linux 含 ng-netd）
       --with-ui | --without-ui                    # 默认 dev 为 --without-ui，release 需先 stage-ui 或自动触发
     ```

2. **`cargo xtask stage-ui` — 确定性前端产物装配（仅锁定 `@vben/web-antd`）**
   - 仅构建和装配 [`ng-gateway-ui/apps/web-antd`](../../../ng-gateway-ui/apps/web-antd/package.json)，**绝不扫描、安装或构建** 6 个闲置 Vben 模板壳体（`web-ele`/`web-naive`/`web-tdesign`/`backend-mock`/`playground`/`docs`）。
   - 支持 `--dist-dir <path>`（复用 CI 上游单次构建的 `dist` 产物，消除 Docker 与打包流程重复构建 UI）或 `--build`（本地自动调 `pnpm --dir ng-gateway-ui run build:antd`）。
   - 输出至 `ng-gateway-web/ui-dist/`（清理旧目录 → 拷贝静态文件 → 生成静态资产预压缩 `.gz`/`.br` → 写入轻量 `manifest.json` 含文件数与总字节，**废弃原 `UiArtifactStore` 追加式对象仓与 `CURRENT` 软链复杂度**）。

3. **`cargo xtask openapi export` / `cargo xtask openapi check` — OpenAPI 3.1 单一事实来源与前后端契约防漂移**
   - 彻底取代原 4,000+ LOC 的 `verify/contract_codegen/`、`page_contract_codegen.mjs` 与 179 个手工 `.d.ts`（同时与文档 11 完全统一子命令、进程隔离架构与落盘路径）。
   - **进程隔离硬约束**：`ng-gateway-xtask/Cargo.toml` **严禁**直接库依赖 `ng-gateway-web`（否则拖入 Axum/Storage 依赖树，冷编译从 `<4s` 恶化至 `>60s`），必须经子进程调用 `--bin ng-openapi-export`！
   - 执行链条：
     1. 子进程调用 `cargo run --locked -p ng-gateway-web --bin ng-openapi-export -- --out docs/api/openapi.v1.json`（由 Axum 0.8 + `utoipa 6.0` + `utoipa-axum 0.3` 派生确定性 OpenAPI 3.1.0 JSON，键按字母排序）；
     2. 调用 `pnpm --dir ng-gateway-ui exec openapi-typescript ../docs/api/openapi.v1.json -o packages/types/src/generated/openapi.d.ts` 生成前端共享强类型契约——**统一落盘 `packages/types/src/generated/openapi.d.ts`**（经 `@vben/types/openapi` 导出，彻底消除 `packages/types` 与 `packages/effects/layouts` 无法反向 import `apps/web-antd` 的 pnpm monorepo 循环依赖！）；
     3. **`cargo xtask openapi export`**：写入并更新上述两份产物；
     4. **`cargo xtask openapi check`**（PR CI 强制门禁，Stage 4.5–4.6 `S4.5`–`S4.6` 迁完 Axum 与 UI 契约后激活）：输出至临时目录并与仓内 `docs/api/openapi.v1.json` 及 `ng-gateway-ui/packages/types/src/generated/openapi.d.ts` 逐字节 `diff`，发现漂移即精准报错提示 `请运行 cargo xtask openapi export 更新契约`；
     5. **Git Submodule 双仓协同规范**：因 `ng-gateway-ui` 为独立子模块（`.gitmodules`），改动 Rust Web API 的 PR 须先在 `ng-gateway-ui` 的 `refactor/v1` 分支提交更新后的 `packages/types/src/generated/openapi.d.ts` 并 push，再在主仓 PR 更新 `docs/api/openapi.v1.json` 与 `ng-gateway-ui` gitlink 指针，确保 `actions/checkout (submodules: recursive)` 可拉取对应 commit。

4. **`cargo xtask package` — 跨平台发行包装配（Linux DEB/RPM + macOS Homebrew，含 Stage 1–4 过渡兼容）**
   - **Stage 1–4 最小打包过渡兼容承诺**：复用现有 [`ng-gateway-xtask/src/package/version/mod.rs`](../../../ng-gateway-xtask/src/package/version/mod.rs)（235 LOC SemVer 与 `~rc.1` 映射），并在 Stage 1–4 保留最小打包过渡入口衔接现网 `deploy/{linux,homebrew,docker}` 脚本，避免静态化与新版打包体系完成前全平台打包与本地 E2E 失能；待 Stage 4 组合根静态化（`S4.4`，协同 `S2.8` `ng-netd` + `S2.9` `ng-iec61850-lint`）及 Stage 5.4 (`S5.4`) 完成后切至下述终态子命令并清理旧过渡胶水。
   - `cargo xtask package version [--release-tag vX.Y.Z] [--target <triple>]`：解析根 [`Cargo.toml`](../../../Cargo.toml) 版本、映射 Debian/RPM 合法预发布版本号（如 `0.4.0-rc.1` → `0.4.0~rc.1`），并校验 [`deploy/helm/ng-gateway/Chart.yaml`](../../../deploy/helm/ng-gateway/Chart.yaml) `appVersion` 一致。
   - `cargo xtask package linux --target <x86_64|aarch64>-unknown-linux-gnu --format deb|rpm|both --out-dir deploy/linux/dist`：
     - 统一打包 3 个独立发行包（或组合组件）：
       - `ng-gateway`（核心主二进制 `ng-gateway-bin` + 内嵌/文件系统 UI + 非特权 `User=ng-gateway` `systemd` unit + 默认配置）；
       - `ng-netd`（独立特权网络守护进程 + 最小化 `CapabilityBoundingSet=CAP_NET_ADMIN CAP_NET_RAW` `systemd` unit + `hostapd`/`dnsmasq-base`/`iw` 推荐依赖）；
       - `ng-iec61850-lint`（独立无状态 IEC 61850 SCL/NSD 校验命令行工具）。
     - 调用宿主机/预装的 `nfpm`（不再在 xtask 内自己下载解压校验 `nfpm` 二进制，CI 直接由 `goreleaser/nfpm-action` 或 `taiki-e/install-action` 提供），并输出标准 `.sha256` 校验文件。
   - `cargo xtask package macos --target <aarch64|x86_64>-apple-darwin --out-dir deploy/homebrew/dist`：
     - 装配单顶层目录 tarball（含 `ng-gateway-bin`、`ng-iec61850-lint`、默认 `gateway.toml`），强制 `--no-mac-metadata --no-xattrs`，校验顶层目录唯一性并生成 `.sha256`；配套 `package formula` 子命令生成 `ng-gateway.rb`。

5. **`cargo xtask peers` — 真实协议对端测试环境一键管理（取代 19.6k LOC `verify/peers/` + `xtask/peers/`）**
   - `cargo xtask peers pull [--tag <ver>]`：从 `ghcr.io/shiyuecamus/ng-test-peers:<tag>` 拉取预构多架构测试对端镜像（含全部 **7 大真实协议对端** + `VirtualMelsecR`），本地和 Nightly CI **秒级就绪，零 C/C++/Cython 编译耗时**。
   - `cargo xtask peers build-image [--push]`：仅当 `tools/test-peers/` 下 C 对端源码或版本锁更新时，按 `tools/test-peers/Dockerfile` 重新构建测试镜像。
   - `cargo xtask peers up [--profile all|southward|northward]` / `down` / `status`：封装 `docker compose -f tools/test-peers/compose.interop.yml`，带健康检查就绪等待，并打印各对端宿主机端口映射环境变量供 `cargo nextest run --profile interop` 直接消费。

---

## 二、现代 Rust 质量门禁完整配置文件（可直接复制落地）

以下所有配置均可**零修改直接落盘到仓库根目录与 `.config/`**，以 **~260 行声明式配置**彻底替代原有 **30,500 行**自研准编译器、依赖图脚本与编译参数劫持器。

### 2.1 根 `Cargo.toml` `[workspace.lints]` + `clippy.toml` + `rustfmt.toml`

#### ① 根 [`Cargo.toml`](../../../Cargo.toml) 新增/强化段

```toml
[workspace.lints.rust]
# 除极少数显式标记的系统调用/跨进程共享内存边界（memfd ringbuf / Linux AF_PACKET）外，
# 全仓默认禁止 unsafe（替代原 4,600 LOC RS007 检查；SoA + Per-Slot Seqlock 本身为 0 unsafe 纯安全原子实现！）
unsafe_code = "deny"
unexpected_cfgs = { level = "deny", check-cfg = ["cfg(loom)", "cfg(miri)"] }
unused_qualifications = "warn"
trivial_numeric_casts = "warn"
elided_lifetimes_in_paths = "warn"

[workspace.lints.clippy]
# 基础与正确性门禁
all = { level = "deny", priority = -1 }
correctness = { level = "deny", priority = -1 }
suspicious = { level = "deny", priority = -1 }
perf = { level = "warn", priority = -1 }

# 安全与错误处理硬规则（对齐 AGENTS.md / ng-gateway.md 零 unwrap 规范）
undocumented_unsafe_blocks = "deny"
unwrap_used = "deny"
expect_used = "deny"
panic = "deny"
todo = "deny"
unimplemented = "deny"
indexing_slicing = "warn"

# 导入与抑制属性治理（原生 3 行配置取代原 ~6,200 LOC RS003/RS006/compiler_audit）
wildcard_imports = "deny"
allow_attributes = "deny"           # 强制使用 #[expect(..., reason = "...")] 说明理由
allow_attributes_without_reason = "deny"
redundant_imports = "deny"
dbg_macro = "deny"
print_stdout = "warn"
print_stderr = "warn"

# 异步与资源安全（针对 Tokio 网关热路径防死锁与防阻塞）
await_holding_lock = "deny"
await_holding_refcell_ref = "deny"
large_futures = "warn"
mutex_atomic = "warn"
```

> [!NOTE]
> **局部豁免与 0-`unsafe` 边界约定**：测试代码（`#[cfg(test)]`）与 CLI/xtask 入口通过 `clippy.toml` 的 `allow-unwrap-in-tests = true`、`allow-expect-in-tests = true`、`allow-panic-in-tests = true` 自动放行，避免单测充斥无意义样板；**`SoA + Per-Slot Seqlock`（`ng-gateway-core::realtime::seqlock`）严格保持 0 `unsafe` 纯安全原子实现（与文档 00/07 一致，无需 `#[expect(unsafe_code)]` 豁免）**；仅跨进程共享内存 `ringbuf`（`ng-gateway-plugin-sdk::ringbuf`）与 Linux `AF_PACKET` 套接字封装允许在最小边界声明 `#[expect(unsafe_code, reason = "...")]`，并分别接受堆模拟 Miri/Loom 与双进程故障注入测试审查。

#### ② 仓库根目录 `clippy.toml`

```toml
# 根目录 clippy.toml — 与 rust-toolchain.toml MSRV 同步
msrv = "1.99.1"

# 测试代码中允许使用 unwrap/expect/panic，保证生产代码零容忍且测试简洁可读
allow-unwrap-in-tests = true
allow-expect-in-tests = true
allow-panic-in-tests = true
allow-indexing-in-tests = true
allow-dbg-in-tests = false

# 防止 async 状态机栈帧爆炸（超过 4 KiB 提示 Box::pin）
future-size-threshold = 4096

# 防止单个枚举或返回值在栈上过大导致热路径 memcpy 退化
enum-variant-size-threshold = 256
large-error-threshold = 256

# 禁止在 Tokio 异步上下文中误用标准库阻塞锁/睡眠/进程同步等待
disallowed-types = [
  { path = "std::sync::Mutex", reason = "Use parking_lot::Mutex for short sync critical sections or tokio::sync::Mutex across .await" },
  { path = "std::sync::RwLock", reason = "Use parking_lot::RwLock or arc_swap::ArcSwap for hot-path reads" },
]

disallowed-methods = [
  { path = "std::thread::sleep", reason = "Blocking sleep stalls Tokio worker threads; use tokio::time::sleep instead" },
  { path = "std::env::set_var", reason = "Mutating process environment is unsound in multi-threaded Rust (unsafe in Edition 2024)" },
  { path = "std::env::remove_var", reason = "Mutating process environment is unsound in multi-threaded Rust (unsafe in Edition 2024)" },
]
```

#### ③ 仓库根目录 `rustfmt.toml`（取代原 3,500 LOC `RS001/RS002` 模块头树形导入检查）

```toml
edition = "2024"
max_width = 100
use_small_heuristics = "Default"
newline_style = "Unix"
# 使用 stable 字段保证与 rust-toolchain.toml 稳定版完全兼容；
# 若 CI 启用 nightly fmt 校验，可通过命令行附加 --config imports_granularity=Crate,group_imports=StdExternalCrate
reorder_imports = true
reorder_modules = true
```

---

### 2.2 按 Stage 分阶段激活的完整 `deny.toml`（适配 `cargo-deny 0.22.3`，含 `dnp3` 显式带注释豁免）

> [!IMPORTANT]
> **按 Stage 分阶段激活纪律（彻底杜绝 Stage 0/1 把后续 Stage 终态门禁提前硬编码导致连续数周红灯！）**：
> `deny.toml` 的 `[advisories]`、`[licenses]`（含 `dnp3 = 1.7.0` 显式白名单）与 `[sources]` 在 **Stage 0 (`S0.1`，Day 1) 即刻全量激活**；而 `[bans].deny` 中的遗留栈/Fork 禁令与架构 `wrappers` 边界必须**严格随对应退场/建包会话逐步启用**：
>
> | 激活阶段 | 对应原子会话 | 本阶段激活的 `deny.toml` 规则与边界收紧 |
> |---|---|---|
> | **Stage 0** | `S0.1` *(Day 1)* | **S0.1 实测通过基线 `deny.toml`**：`allow-wildcard-paths = true`（消灭工作区本地 path 依赖 42 条通配误报）+ 4 个本地 Fork 精确版本 `skip`（配套 `ci-pr.yml` 无例外 SARIF 基线增量比对阻断新增通配与重复声明）；`openssl` / `native-tls` 全禁；`openssl-sys` 允许 `rdkafka-sys`（Kafka 直至 P2 `rskafka` 才去 OpenSSL）；`dnp3 = 1.7.0`（实测 FNV 哈希 `0x61b99a4d`，`wrappers = ["ng-driver-dnp3"]`）；12 条存量 RustSec 按精确 ID 登记并逐条绑定清退会话（含高危 `RUSTSEC-2026-0628` `calamine >= 0.39.0` 归属 `S1.3`）；`multiple-versions = "warn"`、`[bans.workspace-dependencies].duplicates = "warn"`；**暂不启用** `sea-orm`/`sqlx-sqlite` wrapper 与未退场栈禁令 |
> | **Stage 1** | `S1.3` *(M1)* | 撤除 `aws-lc-rs`/`pkcs5`/`scrypt` 本地 Fork；同步升级 `rand >= 0.8.6` 与 `calamine >= 0.39.0`（重验 SDK/Web 电子表格单测）并从 `deny.toml` 销账 `RUSTSEC-2026-0097` 与 `RUSTSEC-2026-0628` |
> | **Stage 2** | `S2.1`–`S2.8` | ① `S2.1` 迁完 `jaq 3.1` 激活 `jmespath` 禁令，同步升 `url >= 2.5.9`、`serde_json >= 1.0.157` 并销账 `RUSTSEC-2026-0592/0649/0650/0659`；② `S2.2` 切上游 `sfio-rustls-config 0.4.0`，移出 `skip` 并激活 `{ name = "sfio-rustls-config", wrappers = ["dnp3"] }`；③ `S2.5` 切上游 `tokio 1.55.1` 禁本地 patch；④ `S2.8` 升 `zbus >= 6.12.0` 并销账 `RUSTSEC-2026-0724/0740/0752` |
> | **Stage 3** | `S3.1`–`S3.2` | ① `S3.1` 合并 `repository→storage` 并升级 `sea-orm 2.0.4`、删 `sea-orm`/`sqlx-sqlite`/`futures-intrusive` Fork，移出 `sqlx-sqlite` 的 `skip`，激活 `{ name = "sea-orm", wrappers = ["ng-gateway-storage"] }` 与 `futures-intrusive` 禁令，并处理 `RUSTSEC-2026-0543` (`chrono`)；② `S3.2` 迁完 `prometheus-client 0.26.0` 激活旧版 `prometheus` 禁令 |
> | **Stage 4** | `S4.4`–`S4.7` | ① `S4.4` 组合根静态化 + 删旧 `native`/`core/network` 后激活 `libloading` 与 `{ name = "zbus", wrappers = ["ng-netd"] }`；② `S4.5` 迁完 Axum 0.8 移出 `actix-http`/`h2` 的 `skip`，销账 `RUSTSEC-2026-0443/0594`，激活 `actix-*`/`awc` 禁令与 `{ name = "axum", wrappers = ["ng-gateway-web"] }`；③ `S4.7` 解散 `runtime`/`triomphe` 与收口 Rust 2024 后，激活 `{ name = "sqlx-sqlite", wrappers = ["sqlx"] }`、`maitake-sync`/`triomphe`/`once_cell` 禁令，并将 `multiple-versions` 与 `[bans.workspace-dependencies].duplicates` 恢复收紧为 `"deny"` |
> | **Stage 5** | `S5.1`–`S5.2` | 外部插件 gRPC-UDS 与 `ng-gateway-plugin-sdk` 落地后激活 `tonic` (`wrappers = ["ng-gateway-core", "ng-gateway-plugin-sdk"]`，对齐文档 01 32-Crate 命名——外部插件宿主归属 `ng-gateway-core`，无独立 `ng-gateway-plugin-host` Crate) |
> | **Stage 6** | `S6.1` | 6 个协议薄 Fork 终态收敛清退，全仓 `third-party/` 与白名单豁免**仅留显式带注释的 `dnp3 = 1.7.0`** |

> [!CAUTION]
> **关于 `third-party/dnp3` 的锁定合规策略**：  
> [`third-party/dnp3/Cargo.toml`](../../../third-party/dnp3/Cargo.toml#L25) 仅声明 `license-file = "LICENSE.txt"`（Step Function I/O LLC 非商业/非生产许可，原文位于 [`third-party/dnp3/LICENSE.txt`](../../../third-party/dnp3/LICENSE.txt)）。由于当前客户现场依赖 DNP3 协议且商业授权由用户直接与原作者沟通处理，本 `deny.toml` 采用**最严格的最小权限白名单豁免**：
> 1. 通过 `[[licenses.clarify]]` 将 `dnp3 = 1.7.0` 显式映射为自定义 SPDX 标识符 `LicenseRef-StepFunc-NonCommercial` 并锚定 `LICENSE.txt` 文件哈希；
> 2. **绝不**将 `LicenseRef-StepFunc-NonCommercial` 加入全局 `[licenses].allow`，而是通过 `[[licenses.exceptions]]` **仅对 `dnp3 = "=1.7.0"` 单独放行**；
> 3. 在 `[bans].deny` 中为 `dnp3` 配置 `wrappers = ["ng-driver-dnp3"]`，禁止仓库内任何其他 crate 直接引入 `dnp3`；
> 4. 对全仓其余所有新增依赖**严格执行零妥协许可与漏洞拦截**。

```toml
# ═══════════════════════════════════════════════════════════════════════════
# cargo-deny 0.22.3 供应链安全、许可证合规与架构边界配置（S0.1 实测通过基线）
# 运行命令：cargo deny check
# ═══════════════════════════════════════════════════════════════════════════

[graph]
targets = [
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
]
all-features = true
no-default-features = false
exclude-dev = false

[output]
feature-depth = 1

[advisories]
version = 2
db-path = "~/.cargo/advisory-db"
db-urls = ["https://github.com/rustsec/advisory-db"]
yanked = "deny"
# 仅登记 S0.1 存量锁文件实测诊断，随对应会话整改逐条删除；任何新增漏洞立刻阻断。
ignore = [
    # rand 0.8.5 (S1.3)
    { id = "RUSTSEC-2026-0097", reason = "S1.3 upgrade rand on the 0.8 line to at least 0.8.6" },
    # actix-files 0.7.1 (S4.5)
    { id = "RUSTSEC-2026-0443", reason = "S4.5 remove the Actix test dependency during the Axum migration" },
    # chrono 0.4.45 (S3.1)
    { id = "RUSTSEC-2026-0543", reason = "S3.1 review unmaintained chrono with SeaORM time mappings and migrate the remaining users" },
    # url 2.5.8 (S2.1)
    { id = "RUSTSEC-2026-0592", reason = "S2.1 upgrade url to at least 2.5.9 across connectors" },
    # cookie 0.16.2 (S4.5)
    { id = "RUSTSEC-2026-0594", reason = "S4.5 retire the Actix cookie dependency and verify no affected version remains" },
    # calamine 0.38.0 (S1.3), CVSS 7.5 High. Update both SDK and Web.
    { id = "RUSTSEC-2026-0628", reason = "S1.3 upgrade calamine to >=0.39.0 and rerun Excel reader unit tests" },
    # serde_json 1.0.154 (S2.1)
    { id = "RUSTSEC-2026-0649", reason = "S2.1 upgrade serde_json to at least 1.0.157 for RawValue validation" },
    # serde_json 1.0.154 (S2.1)
    { id = "RUSTSEC-2026-0650", reason = "S2.1 upgrade serde_json to at least 1.0.157 for Value parsing" },
    # serde_json 1.0.154 (S2.1)
    { id = "RUSTSEC-2026-0659", reason = "S2.1 upgrade serde_json together with the other JSON fixes for map keys" },
    # zbus 6.0.0 (S2.8)
    { id = "RUSTSEC-2026-0724", reason = "S2.8 upgrade zbus for ng-netd and Core, including header handling" },
    # zbus 6.0.0 (S2.8)
    { id = "RUSTSEC-2026-0740", reason = "S2.8 upgrade zbus for ng-netd and Core, including message handling" },
    # zbus 6.0.0 (S2.8)
    { id = "RUSTSEC-2026-0752", reason = "S2.8 move all zbus 6 users to at least 6.12.0 and recheck D-Bus liveness" },
]

[licenses]
version = 2
confidence-threshold = 0.92
allow = [
    "MIT",
    "Apache-2.0",
    "Apache-2.0 WITH LLVM-exception",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "ISC",
    "Zlib",
    "Unicode-3.0",
    "CC0-1.0",
    "CDLA-Permissive-2.0",
    "BSL-1.0",
    "MPL-2.0",
    "bzip2-1.0.6",
]

# This exception grants no commercial rights. The project owner handles
# production licensing separately with Step Function I/O LLC.
[[licenses.clarify]]
name = "dnp3"
version = "=1.7.0"
expression = "LicenseRef-StepFunc-NonCommercial"
license-files = [{ path = "LICENSE.txt", hash = 0x61b99a4d }]

[[licenses.exceptions]]
name = "dnp3"
version = "=1.7.0"
allow = ["LicenseRef-StepFunc-NonCommercial"]

[licenses.private]
ignore = true

[bans]
# S4.7 tighten to deny after the 29-fork cleanup. S6.1 retires the final protocol forks.
multiple-versions = "warn"
wildcards = "deny"
allow-wildcard-paths = true
highlight = "all"
# cargo-deny 0.22.3 treats these local forks as publishable. Its path
# exception misses their five local edges. CI compares all manifests without
# these four version-specific skips against the PR base via SARIF diff.
skip = [
    { name = "actix-http", version = "=3.20.1", reason = "S4.5 remove the local runtime and compression edges" },
    { name = "h2", version = "=0.3.27", reason = "S4.5 remove the local runtime edge" },
    { name = "sfio-rustls-config", version = "=0.4.0", reason = "S2.2 remove the local PKI edge" },
    { name = "sqlx-sqlite", version = "=0.9.0", reason = "S3.1 remove the local runtime edge" },
]
deny = [
    { name = "openssl", reason = "Use rustls for Rust TLS endpoints" },
    { name = "native-tls", reason = "Use rustls for Rust TLS endpoints" },
    # Kafka needs vendored OpenSSL until the P2 rskafka migration.
    { name = "openssl-sys", wrappers = ["rdkafka-sys"], reason = "Only librdkafka may link OpenSSL" },
    { name = "dnp3", wrappers = ["ng-driver-dnp3"], reason = "Keep the license exception inside the DNP3 driver" },

    # S2.1 after the jaq migration
    # "jmespath",
    # S2.2 remove the local sfio-rustls-config patch and require crates.io.
    # { name = "sfio-rustls-config", wrappers = ["dnp3"] },
    # S2.5 remove the tokio fork and reject local patches, not upstream tokio.
    # S3.1 retire the sea-orm, sqlx-sqlite and futures-intrusive forks.
    # Enforce the SeaORM boundary after moving repository and test users.
    # { name = "sea-orm", wrappers = ["ng-gateway-storage"] },
    # "futures-intrusive",
    # S3.2 after the prometheus-client migration
    # "prometheus",
    # S4.4 after static composition and network privilege separation
    # "libloading",
    # { name = "zbus", wrappers = ["ng-netd"] },
    # S4.5 after migrating actix-* and awc to Axum
    # "actix-web", "actix-http", "actix-server", "actix-rt", "awc",
    # { name = "axum", wrappers = ["ng-gateway-web"] },
    # S4.7 confirm the final SQLx graph and retire the legacy runtime.
    # { name = "sqlx-sqlite", wrappers = ["sqlx"] },
    # "maitake-sync", "triomphe", "once_cell",
    # S5.1/S5.2 after introducing the plugin host and SDK
    # { name = "tonic", wrappers = ["ng-gateway-core", "ng-gateway-plugin-sdk"] },
    # S6.1 only third-party/dnp3 1.7.0 retains a local fork exception.
]

[bans.workspace-dependencies]
# S4.7 restores deny after consolidation. PRs already block new declarations via SARIF diff.
duplicates = "warn"
include-path-dependencies = false
unused = "warn"

[sources]
unknown-registry = "deny"
unknown-git = "deny"
allow-registry = ["https://github.com/rust-lang/crates.io-index"]
allow-git = []
```

> **S0.1 实测补充**：`cargo nextest list` 不支持 `-j` 参数，枚举测试编译并发度必须使用 **`--build-jobs 2`**（如 `cargo nextest list --workspace --lib --build-jobs 2`），而 `cargo nextest run` 中 `--build-jobs 2` 控制编译并发、`-j 2` 控制测试线程并发。

---

### 2.3 完整 `.config/nextest.toml`（适配 `cargo-nextest 0.9.154`）

通过 `test-groups` 与 `overrides` 精准区分毫秒级纯单测、SQLite 文件/WAL 集成测试、gRPC-UDS 进程测试与 Nightly 协议对端互操作测试，无需再维护 376 项路径注册表！

```toml
# ═══════════════════════════════════════════════════════════════════════════
# cargo-nextest 0.9.154 工作区测试执行策略
# ═══════════════════════════════════════════════════════════════════════════

[store]
dir = "target/nextest"

# ─── 资源并发组（替代手工端口/文件串行锁） ────────────────────────────────
[test-groups.sqlite-heavy]
# 含大规模 WAL/Migration/并发事务压测的 SQLite 测试，限制并发防磁盘 IO 抖动
max-threads = 4

[test-groups.uds-plugin]
# 拉起真实外部插件子进程 + Unix Domain Socket + memfd 的集成测试
max-threads = 2

[test-groups.protocol-peers]
# 连接外部容器 C 协议对端或 Broker 的互操作测试，限制并发避免端口与会话争抢
max-threads = 2

[test-groups.process-e2e]
# 拉起完整 ng-gateway-bin 子进程的集成测试
max-threads = 2

# ─── 本地默认开发 Profile（快速反馈、零重试、不隐藏偶现缺陷） ───────────────
[profile.default]
fail-fast = true
retries = 0
status-level = "pass"
final-status-level = "flaky"
slow-timeout = { period = "30s", terminate-after = 2, grace-period = "5s" }
leak-timeout = "500ms"
# 默认跳过标记为 #[ignore] 的重型互操作测试（由 --profile interop 运行）
default-filter = "not test(/^interop_/)"

[[profile.default.overrides]]
filter = "(package(ng-gateway-storage) | package(ng-gateway-repository)) & kind(test)"
test-group = "sqlite-heavy"

[[profile.default.overrides]]
filter = "package(ng-gateway-core) & (test(/^uds_/) | test(/^plugin_host_/))"
test-group = "uds-plugin"

[[profile.default.overrides]]
filter = "package(ng-gateway-bin) & kind(test)"
test-group = "process-e2e"
slow-timeout = { period = "45s", terminate-after = 2, grace-period = "10s" }

# ─── PR CI 快速 Profile（配合 --partition hash:i/3 跑满 5-10 分钟预算） ─────
[profile.ci-pr]
inherits = "default"
fail-fast = false
# 单元测试零静默重试（确保发现真实确定性缺陷）；仅网络/子进程测试在下文局部豁免
retries = 0
status-level = "retry"
final-status-level = "slow"
slow-timeout = { period = "45s", terminate-after = 2, grace-period = "10s" }
leak-timeout = "1s"
# PR 阶段跳过需外部 Docker 协议对端的 interop_* 与超长压测 stress_*
default-filter = "not (test(/^interop_/) | test(/^stress_/))"

[profile.ci-pr.junit]
path = "junit-pr.xml"
store-success-output = false
store-failure-output = true

[[profile.ci-pr.overrides]]
# 仅允许真实子进程/UDS 集成测试在 CI 偶发调度抖动时最多重试 1 次（并在报告中标记 flaky）
filter = "package(ng-gateway-bin) | (package(ng-gateway-core) & (test(/^uds_/) | test(/^plugin_host_/)))"
retries = { backoff = "fixed", count = 1, delay = "2s" }

# ─── Nightly 完整 Profile（含重型集成测试与压测，不跳过 stress_*） ───────────
[profile.ci-nightly]
inherits = "ci-pr"
default-filter = "not test(/^interop_/)"
slow-timeout = { period = "120s", terminate-after = 2, grace-period = "15s" }

[profile.ci-nightly.junit]
path = "junit-nightly.xml"
store-success-output = false
store-failure-output = true

# ─── 真实协议对端互操作 Profile（仅运行 interop_*，配合 compose.interop.yml） ─
[profile.interop]
inherits = "ci-nightly"
# 明确包含标记了 #[ignore] 的真实对端互操作测试（在命令行配合 --run-ignored only）
default-filter = "test(/^interop_/)"
retries = { backoff = "exponential", count = 2, delay = "3s", max-delay = "15s" }
slow-timeout = { period = "90s", terminate-after = 3, grace-period = "15s" }
leak-timeout = "2s"

[[profile.interop.overrides]]
filter = "all()"
test-group = "protocol-peers"

[profile.interop.junit]
path = "junit-interop.xml"
store-success-output = false
store-failure-output = true
```

---

### 2.4 `cargo-machete` + `cargo-semver-checks` + `sccache` + `mold`/`lld` 提速配置

#### ① `cargo-machete`（秒级未使用依赖清零）
在根 [`Cargo.toml`](../../../Cargo.toml) 中添加极简元数据块，避免宏展开隐式依赖产生误报：

```toml
[workspace.metadata.cargo-machete]
ignored = [
  # 过程宏或构建期隐式消费的依赖，仅按实际需要登记
  "tikv-jemallocator",
  "prost-types",
]
```

#### ② `cargo-semver-checks`（仅守护唯一发往 `crates.io` 的 `ng-gateway-plugin-sdk`）
新架构下废除原有 4 包联发（`error`/`models`/`plugin-wire`/`sdk`）与 9,635 LOC `xtask/src/sdk/`，唯一对外公开的 Rust 包为 **`ng-gateway-plugin-sdk`**（定位为轻量、零宿主内部类型泄漏的外部插件开发 SDK）。
- 在 PR CI 中，只要 `ng-gateway-plugin-sdk/` 或 `proto/` 发生改动即执行：
  ```bash
  cargo semver-checks check-release \
    --package ng-gateway-plugin-sdk \
    --only-explicit-features \
    --all-features
  ```
- 首次发布 `0.1.0` 前在 CI 中通过 `--baseline-rev origin/main`（或检测 crates.io 存在性后自动切至 crates.io registry 基线）无缝衔接；一旦首次发布上线，每次破坏性公共 API 修改若未按 SemVer 升级主/次版本号即自动阻断合并。

#### ③ `sccache` + `mold`/`lld` + 平台链接器提速（[`.cargo/config.toml`](../../../.cargo/config.toml)）

> [!TIP]
> **开发机 vs 云端 CI 并行度解耦**：
> - 个人开发机（遵从 [`AGENTS.md`](../../../AGENTS.md)）可在本地 `~/.cargo/config.toml` 或 shell 环境设置 `CARGO_BUILD_JOBS=2` 防止笔记本 OOM；
> - **绝不在仓库 `.cargo/config.toml` 或 CI YAML 中写死 `CARGO_BUILD_JOBS=2`**！云端 GitHub Actions 4/8/16 核 Runner 默认自动释放全部物理核，结合 `sccache`（编译对象级跨分支复用）与 `mold`/`lld`（链接耗时直降 60–80%），彻底消除冷编译瓶颈。

```toml
# .cargo/config.toml — ng-gateway 极速构建与开发者别名配置

[alias]
xtask = "run --package ng-gateway-xtask --"
# 日常高频开发单行别名
nt = "nextest run"
bench-modbus = "run --package ng-gateway-bench --release -- --protocol modbus"
bench-opcua = "run --package ng-gateway-bench --release --no-default-features --features opcua -- --protocol opcua"

# Linux 优先使用 mold（CI 预装）或回退 lld，由 CI 环境变量或本地 config 注入，
# 避免未安装 mold 的开发者本机开箱报错；CI 通过 RUSTFLAGS 统一开启：
#   Linux x86_64/arm64: RUSTFLAGS="-C link-arg=-fuse-ld=mold" (或 lld)
#   macOS: 默认 Apple ld-prime + Cargo.toml 中的 split-debuginfo = "unpacked"

[env]
# 统一确定性测试日志过滤，避免测试刷屏
NG_LOG = { value = "warn", force = false }
```

在 CI 环境变量中开启 `sccache` + `mold`（Linux）的标准组合：
```yaml
env:
  RUSTC_WRAPPER: sccache
  SCCACHE_GHA_ENABLED: "true"
  CARGO_INCREMENTAL: "0"          # sccache 与 incremental 互斥，CI 必须置 0 才能 100% 命中对象缓存
  CARGO_TERM_COLOR: always
  # Linux Runner 注入快速链接器（CI step 中预装 mold）
  RUSTFLAGS: "-C link-arg=-fuse-ld=mold"
```

---

## 三、全新四层高信噪比测试金字塔设计

彻底摆脱“测试代码比生产代码还大、单测文件破万行、281 个元测试防自己作弊”的怪圈，构建**职责清晰、故障定位精确、运行速度指数级提升**的四层测试金字塔：

```mermaid
flowchart TB
    L4["L4 端到端 & 性能趋势层（Nightly / 15-20 min）<br/>精选 28 条主链路 Playwright E2E + ng-gateway-bench 非阻断趋势监控"]
    L3["L3 真实协议对端互操作层（Nightly + 协议变更触发 / 12-15 min）<br/>预构 GHCR 镜像（7 大真实协议对端 + VirtualMelsecR）+ compose.interop.yml（Mosquitto/Kafka/Pulsar）"]
    L2["L2 真实存储 / Web / 插件进程集成层（PR CI 分片 / 2-4 min）<br/>SQLite WAL+Migration 回归 | Axum+RFC9457+OpenAPI | gRPC-UDS+memfd 双进程故障注入 | ng-netd"]
    L1["L1 纯逻辑单元测试 + Miri/Loom 并发专项（PR CI 分片 2-4 min + Nightly Miri 8 min）<br/>协议编解码 | SCL/NSD XSD 引擎 | 0-unsafe SoA Seqlock + 堆模拟 RingBuffer Miri/Loom"]

    L4 --- L3 --- L2 --- L1
```

### 3.1 L1 单元测试层（毫秒级）+ `cargo miri test` 专项门禁

#### ① 核心覆盖范围与高价值资产保留
1. **工业协议帧编解码与畸形输入容错**（全量保留并持续增强）：
   - [`ng-gateway-protocols/*`](../../../ng-gateway-protocols/iec61850/tests/mms.rs) 现有 ~560 个纯 Rust 单测（Modbus TCP/RTU、IEC 104 ASDU/APCI、IEC 61850 MMS/GOOSE/SCL/NSD、S7 PDU、MC 3E/4E、DLT645-1997/2007、CJT188）全数保留，确保任何畸形报文返回结构化 `Err` 而不 panic。
   - **保留规范原文完整性单测**：保留 [`ng-gateway-protocols/iec61850/assets/`](../../../ng-gateway-protocols/iec61850/assets) 官方 SCL/NSD XML `provenance.json` 校验。
   - **迁移 `schema_probe` 精华（分两步避免跨阶段悬空路径）**：将原 [`ng-gateway-xtask/src/verify/schema_probe/mod.rs`](../../../ng-gateway-xtask/src/verify/schema_probe/mod.rs) 的 7 组精炼正反 SCL/NSD XML 冒烟样本去掉 `diagnostic_sha256` 签收壳子，**在 Stage 1 (`S1.1`) 先暂迁入已存在的 `ng-gateway-protocols/iec61850/tests/schema_smoke.rs`**；待 **Stage 2 (`S2.9`)** 建好 `ng-iec61850-lint` 后再随 `ng-gateway-xsd` 整包移入 `ng-iec61850-lint/tests/schema_smoke.rs`。
2. **核心状态机、数据管线与 SoA Seqlock 无锁内存模型**：
   - 保留 [`ng-gateway-core`](../../../ng-gateway-core/tests/unit/southward/ingress/mod.rs) 针对采集批次原子性、控制命令竞态与幂等、异步取消排空、有界通道背压的高价值行为测试；删除与已废弃 UC-35 32 套微字节配额及两阶段审批强绑定的测试。
3. **巨型测试文件拆解治理清单**：
   将当前难以维护与并行调度的巨型单文件按业务子域拆解为标准 Rust 集成测试模块（便于 `nextest` 跨分片均匀调度）：
   - [`ng-gateway-southward/iec61850/tests/unit/mod.rs`](../../../ng-gateway-southward/iec61850/tests/unit/mod.rs)（**10,099 LOC**）→ 拆分为 `association.rs`、`reporting.rs`、`control.rs`、`goose.rs`、`diagnostics.rs`，删除重复 mock 样板（目标缩减至 ~4,500 LOC）。
   - [`ng-gateway-core/tests/unit/southward/ingress/mod.rs`](../../../ng-gateway-core/tests/unit/southward/ingress/mod.rs)（**6,699 LOC**）→ 拆分为 `batch_atomicity.rs`、`snapshot_seqlock.rs`、`backpressure.rs`、`cancellation.rs`。
   - [`ng-gateway-southward/ethernet-ip/tests/unit/handle/mod.rs`](../../../ng-gateway-southward/ethernet-ip/tests/unit/handle)（**2,631 LOC**）→ 拆分为 `session.rs`、`tag_read_write.rs`、`reconnect.rs`。
   - [`ng-gateway-northward/pulsar/tests/`](../../../ng-gateway-northward/pulsar)（3,095 LOC 自建 `producer_peer`）→ 精简 mock 桩，复杂协议交互下沉至 L3 真实 Pulsar 容器互操作。

#### ② `cargo miri test` + `loom` + 双进程故障注入三层并发验证门禁（清晰划分工具边界）
明确与文档 00/06/07 的安全边界口径，并杜绝“用单进程沙盒 Miri 验证跨进程 `memfd` syscall”的工具边界误判：
1. **`SoA + Per-Slot Seqlock`（`ng-gateway-core::realtime::seqlock`）为 0 `unsafe` 纯安全原子实现**：本身**不申请 `#[expect(unsafe_code)]` 豁免**，但在 Nightly 中仍用 Miri + Loom 验证 Acquire/Release/Fence 内存序、奇偶版本号重试与跨线程读零撕裂语义；
2. **`RingBuffer` 核心逻辑（`ng-gateway-plugin-sdk::ringbuf`）走“堆模拟 Miri/Loom”**：Miri 运行于单进程抽象机，无法执行 `memfd_create`/`mmap`/`SCM_RIGHTS`/`eventfd` 系统调用。因此将无锁 SPSC 环（基于 `[AtomicU64; 8]` 原子槽位与对称双侧 `fence(SeqCst)` 唤醒协议）抽象为纯内存核心 `RawRingRegion`，在**堆内存双线程夹具下运行 `cargo +nightly miri nextest` + `loom`**，严格检验 Tree Borrows、严格溯源、自然对齐与无丢唤醒；
3. **Linux `memfd` 真实跨进程边界走“双进程故障注入 L2/Nightly 测试”**：在真实 Linux 双进程测试中专门验证 `fstat` 尺寸校验防 `SIGBUS`、`F_SEAL_SHRINK|F_SEAL_GROW|F_SEAL_SEAL` 封条检验、匿名 `socketpair` FD 4 + `MSG_CMSG_CLOEXEC` 传递、以及**恶意/故障插件篡改共享 `write_head` 越界或尝试 `ftruncate` 时宿主立即判协议违规并强杀恢复**。
- **Miri 专项命令（Stage 4.1 `S4.1` 建完 `realtime::seqlock` 后先行激活；Stage 5.2 `S5.2` 落地 `ringbuf::heap_sim` 后补齐双目标全量激活）**：
  ```bash
  MIRIFLAGS="-Zmiri-strict-provenance -Zmiri-symbolic-alignment-check -Zmiri-preemption-rate=0.05 -Zmiri-tree-borrows" \
    cargo +nightly miri nextest run \
      -p ng-gateway-core --lib realtime::seqlock \
      -p ng-gateway-plugin-sdk --lib ringbuf::heap_sim
  ```

---

### 3.2 L2 集成测试层（秒级，PR CI 默认执行）

L2 聚焦**真实边界、零伪造、进程内或轻量本地 IPC 闭环**，全面适配重构后的四大新架构底座：

| 集成测试子域 | 所属 Crate / 目录 | 核心验证断言（高信号、低脆弱） | 运行隔离方式 |
|---|---|---|---|
| **1. SQLite WAL + SeaORM Migration 回归** | `ng-gateway-storage/tests/`（Stage 3.1 `S3.1` 合并原 `repository`） | ① 空库从 V1 全量迁移至最新 Version 成功且幂等；<br>② **旧版本历史快照库 → 最新版本在线平滑升级**成功且历史业务数据零丢失（含 `menu` `id:20` 幂等迁移，彻底取代已废除的 `EXPECTED_SCHEMA_HASH`！）；<br>③ 启动 `PRAGMA journal_mode=WAL`、`synchronous=FULL`、`foreign_keys=ON`、`mmap_size=0` 断言；<br>④ 关键高频查询的 `EXPLAIN QUERY PLAN` 索引命中回归（保留原 [`control_operation.rs`](../../../ng-gateway-repository/tests/control_operation.rs) 与 `commissioning_query.rs` 精华）；<br>⑤ 并发读写事务隔离与外键级联删除完整性 | `tempfile::tempdir()` 独立 SQLite 文件，`nextest` 归入 `sqlite-heavy` 组 |
| **2. Axum 0.8 路由 / 鉴权 / RFC 9457 / OpenAPI 契约** | `ng-gateway-web/tests/` | ① 使用 `tower::ServiceExt::oneshot` 进程内直测全量 REST 路由（毫秒级，无需绑端口）；<br>② JWT 签发/刷新/登出吊销、密码修改立即失效、WebSocket Ticket 单次消费；<br>③ 异常响应 100% 符合 **RFC 9457 `application/problem+json`** 结构（`type`/`title`/`status`/`detail`/`instance`/`code`）；<br>④ TLS 开启时自动关闭明文 8978 端口、`/metrics` 保持无鉴权可采集断言；<br>⑤ OpenAPI 3.1 导出结构合法性断言（所有 Handler 均已注册至 `utoipa` 路由树） | 进程内内存路由 + 临时 SQLite，毫秒级全并发 |
| **3. 外部插件 gRPC-UDS + `memfd` 双进程故障注入契约** | `ng-gateway-core/tests/uds_plugin_*.rs` | ① 使用仓内轻量参考测试插件（`tests/fixtures/echo-plugin`），通过 **Unix Domain Socket** 完成握手、能力发现、配置热下发、遥测上报与控制下行；<br>② **`memfd` 零拷贝共享内存环双进程故障注入**：验证匿名 `socketpair` FD 4 `SCM_RIGHTS + MSG_CMSG_CLOEXEC` 跨进程传递、`fstat` 尺寸与 `F_SEAL_*` 封条检验、高频批量遥测帧 `[AtomicU64; 8]` 一致性，以及**恶意插件篡改 `write_head` 越界 / 试图 `ftruncate` 时宿主立即熔断强杀**；<br>③ **崩溃自愈**：主动 `SIGKILL` 杀掉外部插件进程，验证宿主在退避窗口内拉起新进程、重建 UDS/memfd、且不泄漏 fd 或崩溃宿主；<br>④ **热升级**：不停机切换插件二进制版本（新进程就绪 → 原子切流 → 旧进程优雅排空退出），验证零数据丢失；<br>⑤ **版本不兼容拒绝**：高/低不匹配协议主版本返回明确错误码 | 临时目录独立 `.sock` 路径，`nextest` 归入 `uds-plugin` 组 |
| **4. `ng-netd` 网络管理守护进程契约与降级** | `ng-netd/tests/` & `ng-gateway-web/tests/network_capabilities.rs` | ① 无 `ng-netd` 运行环境（Docker/macOS/CI）下 `GET /api/v1/network/capabilities` 返回 `daemonAvailable: false`，所有写接口安全返回 `503 Service Unavailable`（RFC 9457）；<br>② Mock UDS 对端下验证有线/Wi-Fi/AP 请求编码、权限边界（校验 peer `SO_PEERCRED` UID）与输入防注入校验 | 进程内 mock UDS，零 root 权限需求 |
| **5. 真实二进制启停与安全边界集成** | `ng-gateway-bin/tests/` | 精简保留原 [`authentication_streams.rs`](../../../ng-gateway-bin/tests/authentication_streams.rs) 核心场景（真实二进制冷启动、登录/吊销、实时 WebSocket 推送、优雅 `SIGTERM` 排空退出）；拆解过长单文件并去掉所有动态 `.so` cohort 装载断言 | `nextest` 归入 `process-e2e` 组 |

---

### 3.3 L3 真实协议对端互操作测试层（Nightly + 协议目录变更触发）

真实第三方 C/C++ 协议栈与主流 Broker 的跨实现互操作测试，是 `ng-gateway` 作为工业物联网网关**最硬核、不可替代的质量护城河**。本次重构**100% 保留全部真实对端能力**，同时彻底根除“每次 CI 从源码现编 6 套 C/C++ 库 + 现场跑 Cython + 20 份 SHA-256 回执”的效率灾难。

#### ① 预构多架构对端镜像：`ghcr.io/shiyuecamus/ng-test-peers`（覆盖全部 7 大真实协议对端 + `VirtualMelsecR`）

将全部 **7 大真实第三方协议栈（含补漏的 EtherNet/IP）+ 三菱 MC `VirtualMelsecR`** 及其仓内实证参考夹具一次性预构建为轻量多架构镜像（`linux/amd64` + `linux/arm64`），推送至 GHCR，版本由 `tools/test-peers/peers.toml` 声明管理（仅当夹具或上游版本升级时由独立轻量 workflow 重建，**日常 PR/Nightly 零 C/C++/C#/Cython 编译耗时**）：

| 协议家族 | 第三方真实参考协议栈 | 锁定版本 / Commit（沿用仓内已验证基线） | 仓内实证参考夹具与待提取构建源码坐标 | 暴露测试服务与端口 |
|---|---|---|---|---|
| **Modbus TCP** | `stephane/libmodbus` | `v3.2.0` | [`ng-gateway-southward/modbus/tests/fixtures/reference_peer.c`](../../../ng-gateway-southward/modbus/tests/fixtures/reference_peer.c) + 提取 [`ng-gateway-xtask/tests/fixtures/peers/modbus_tcp.c`](../../../ng-gateway-xtask/tests/fixtures/peers/modbus_tcp.c) 与 [`verify/peers/modbus.rs`](../../../ng-gateway-xtask/src/verify/peers/modbus.rs) | TCP `15020`（保持/输入寄存器 + 线圈 + 异常码） |
| **IEC 60870-5-104** | `mz-automation/lib60870` | `7a388e3e` (`v2.4.1`) | [`ng-gateway-protocols/iec104/tests/fixtures/`](../../../ng-gateway-protocols/iec104/tests/fixtures)（`reference_peer.c` / `interrogation_peer.c` / `cadence_peer.c`）+ 提取 [`verify/peers/native.rs`](../../../ng-gateway-xtask/src/verify/peers/native.rs) 配方 | TCP `12404` / `12405`（总召唤、突发、控制与时标） |
| **IEC 61850 MMS/GOOSE** | `mz-automation/libiec61850` + `Mbed-TLS/mbedtls-3.6.0` | `a1396111` + `2ca6c285` | [`ng-gateway-protocols/iec61850/tests/fixtures/`](../../../ng-gateway-protocols/iec61850/tests/fixtures)（`{mms,control,engineering,goose}_peer_driver.c` / `goose_*.c`）+ **提取** [`verification/performance/commissioning-events/reports.c`](../../../ng-gateway-xtask/verification/performance/commissioning-events/reports.c) 与 [`verify/iec61850/build.rs`](../../../ng-gateway-xtask/src/verify/iec61850/build.rs)（含 `-DCONFIG_MMS_SUPPORT_TLS=1`） | TCP `10102`（明文 MMS）+ `10378`（TLS MMS） |
| **OPC UA** | `open62541/open62541` | `0efcedd7`（提取自 `locks/opcua.json`） | **提取唯一实证源码**：[`verification/performance/commissioning-events/subscription.c`](../../../ng-gateway-xtask/verification/performance/commissioning-events/subscription.c)（迁至 `tools/test-peers/fixtures/opcua/subscription.c`）+ 唯一构建脚本 [`verify/gateway/commissioning/events/build.rs`](../../../ng-gateway-xtask/src/verify/gateway/commissioning/events/build.rs) | TCP `14840`（`None` + `Basic256Sha256`） |
| **DNP3 (IEEE 1815)** | `dnp3/opendnp3` | `26b4c01e` | [`ng-gateway-southward/dnp3/tests/fixtures/reference_peer.cpp`](../../../ng-gateway-southward/dnp3/tests/fixtures/reference_peer.cpp) + [`verify/peers/native.rs`](../../../ng-gateway-xtask/src/verify/peers/native.rs) | TCP `20000`（Outstation 轮询 + CROB/Analog 控制） |
| **Siemens S7** | `snap7` | `1.4.2` | [`ng-gateway-southward/s7/tests/fixtures/snap7_peer.c`](../../../ng-gateway-southward/s7/tests/fixtures/snap7_peer.c) + [`verify/peers/native.rs`](../../../ng-gateway-xtask/src/verify/peers/native.rs)（`snap7 1.4.2.7z` 静态库配方） | TCP `11102`（DB/M/I/Q 块读写模拟） |
| **EtherNet/IP (CIP + Logix)** | `cip-scalar-reference` (C/CMake) + `logix-reference` (C#/.NET) | 锁定于 `verify/ethernet_ip/` | [`ng-gateway-southward/ethernet-ip/tests/fixtures/{cip-scalar-reference/,logix-reference/}`](../../../ng-gateway-southward/ethernet-ip/tests/fixtures)（含 `loopback.cmake`、5 份 `.patch`、`Program.cs`）+ 提取 [`verify/ethernet_ip/{mod.rs,logix/mod.rs}`](../../../ng-gateway-xtask/src/verify/ethernet_ip/mod.rs) 构建配方 | TCP `44818`（CIP Scalar & Logix 符号/标签读写） |
| **三菱 MC** | `VirtualMelsecR` (Cython) | 锁定于 `locks/melsec.json` (`0b0e021b` + `cython 3.3.2`) | [`ng-gateway-southward/mc/tests/fixtures/vendor_peer.py`](../../../ng-gateway-southward/mc/tests/fixtures/vendor_peer.py) + **提取** [`verification/system/locks/melsec.json`](../../../ng-gateway-xtask/verification/system/locks/melsec.json) 与 [`verify/peers/runtime/melsec.rs`](../../../ng-gateway-xtask/src/verify/peers/runtime/melsec.rs) 预编进镜像独立 builder stage | TCP `15000`（3E/4E 帧读写） |

> [!CAUTION]
> **删除顺序红线（必须先提取后删除）**：`open62541` 的 `subscription.c`、`libiec61850` 的 `reports.c`、`VirtualMelsecR` 的 `melsec.json`/`melsec.rs` 以及 `ethernet_ip` 的构建配方在仓库内**没有第二份副本**。Stage 1 (`S1.1`) 严禁在抽离并打通 `tools/test-peers/Dockerfile` 之前 `git rm -rf` 删除 `ng-gateway-xtask/src/verify/` 与 `ng-gateway-xtask/verification/`！

#### ② 标准编排文件：`tools/test-peers/compose.interop.yml`

```yaml
# tools/test-peers/compose.interop.yml
# 一键拉起全套南向 7 大真实协议对端 (+ VirtualMelsecR) + 北向真实消息 Broker（供 Nightly CI 与开发者按需使用）
services:
  c-peers:
    image: ghcr.io/shiyuecamus/ng-test-peers:${NG_PEERS_TAG:-v1}
    restart: unless-stopped
    ports:
      - "15020:15020"   # libmodbus
      - "12404:12404"   # lib60870 (IEC 104)
      - "10102:10102"   # libiec61850 MMS
      - "10378:10378"   # libiec61850 MMS-TLS
      - "14840:14840"   # open62541 (OPC UA)
      - "20000:20000"   # opendnp3 (DNP3)
      - "11102:11102"   # snap7 (S7)
      - "44818:44818"   # EtherNet/IP (cip-scalar-reference / logix-reference)
      - "15000:15000"   # VirtualMelsecR (MC 3E/4E)
    healthcheck:
      test: ["CMD", "/usr/local/bin/peers-healthcheck"]
      interval: 2s
      timeout: 3s
      retries: 15

  mosquitto:
    image: eclipse-mosquitto:2.0.22
    profiles: ["all", "northward"]
    ports:
      - "11883:1883"
    volumes:
      - ./mosquitto.conf:/mosquitto/config/mosquitto.conf:ro
    healthcheck:
      test: ["CMD", "mosquitto_sub", "-t", "$$SYS/#", "-C", "1", "-W", "2"]
      interval: 3s
      timeout: 3s
      retries: 10

  kafka:
    image: apache/kafka:3.9.0
    profiles: ["all", "northward"]
    ports:
      - "19092:9092"
    environment:
      KAFKA_NODE_ID: 1
      KAFKA_PROCESS_ROLES: broker,controller
      KAFKA_LISTENERS: PLAINTEXT://:9092,CONTROLLER://:9093
      KAFKA_ADVERTISED_LISTENERS: PLAINTEXT://127.0.0.1:19092
      KAFKA_CONTROLLER_LISTENER_NAMES: CONTROLLER
      KAFKA_LISTENER_SECURITY_PROTOCOL_MAP: CONTROLLER:PLAINTEXT,PLAINTEXT:PLAINTEXT
      KAFKA_CONTROLLER_QUORUM_VOTERS: 1@localhost:9093
      KAFKA_OFFSETS_TOPIC_REPLICATION_FACTOR: 1
      KAFKA_AUTO_CREATE_TOPICS_ENABLE: "true"
    healthcheck:
      test: ["CMD-SHELL", "/opt/kafka/bin/kafka-topics.sh --bootstrap-server localhost:9092 --list >/dev/null 2>&1"]
      interval: 5s
      timeout: 5s
      retries: 20

  pulsar:
    image: apachepulsar/pulsar:4.0.2
    profiles: ["all", "northward"]
    command: ["bin/pulsar", "standalone", "--no-functions-worker", "--no-stream-storage"]
    ports:
      - "16650:6650"
      - "18080:8080"
    healthcheck:
      test: ["CMD", "curl", "-fsS", "http://localhost:8080/admin/v2/brokers/health"]
      interval: 5s
      timeout: 5s
      retries: 25
```

#### ③ Rust 互操作用例规范约定
- 所有真实对端测试函数统一以 `interop_` 前缀命名并加 `#[ignore = "requires tools/test-peers/compose.interop.yml"]`；
- 通过环境变量读取对端地址（带默认本地端口 `127.0.0.1:15020` 等），彻底废除 `NG_GATEWAY_VERIFICATION_PEER_SHA256` 与 `0500` 只读权限拷贝流程；
- 运行指令极简：`cargo xtask peers up && cargo nextest run --profile interop --run-ignored only`。

---

### 3.4 L4 端到端 & 性能趋势监控层（Nightly）

#### ① 精选 28 条核心主链路 Playwright E2E 梳理清单（从 43 `.spec.ts` / 142 用例收敛）

彻底删除 [`browser-cases.v1..v11.json`](../../../ng-gateway-xtask/verification/browser-cases.v11.json) 哈希链与行号硬编码，将 [`ng-gateway-ui/apps/web-antd/tests/e2e/`](../../../ng-gateway-ui/apps/web-antd/tests/e2e) 现有 43 个测试文件重构为 **28 个高价值核心主链路用例（分布在 14 个清晰 `.spec.ts` 文件中）**，其余细节校验下沉至前端 Vitest 组件单测或直接随废弃特性删除：

| 业务域 | 精选保留核心主链路 E2E（共 28 条用例） | 对应原 `.spec.ts` 资产来源与重构动作 |
|---|---|---|
| **认证、权限与控制台底座**（5 条） | 1. 管理员登录/登出/Token 续期<br>2. 密码修改与旧会话即时吊销<br>3. 菜单树与角色权限隔离<br>4. 用户管理 CRUD<br>5. 离线纯内网控制台资源零外链加载 | 保留精简 [`authentication.spec.ts`](../../../ng-gateway-ui/apps/web-antd/tests/e2e/authentication.spec.ts)、[`menu-tree.spec.ts`](../../../ng-gateway-ui/apps/web-antd/tests/e2e/menu-tree.spec.ts)、[`user-page.spec.ts`](../../../ng-gateway-ui/apps/web-antd/tests/e2e/user-page.spec.ts)、[`offline-console.spec.ts`](../../../ng-gateway-ui/apps/web-antd/tests/e2e/offline-console.spec.ts)、[`branding-write.spec.ts`](../../../ng-gateway-ui/apps/web-antd/tests/e2e/branding-write.spec.ts) |
| **南向通道 / 设备 / 点位配置与采集**（9 条） | 6. 通道创建/编辑/启停/删除（单步直接 CRUD，适配取消两阶段审批）<br>7. 设备与点位批量导入/约束校验<br>8. Modbus TCP 真实采集与控制写回<br>9. S7 协议采集主链路<br>10. IEC 104 总召唤与遥信遥测<br>11. IEC 61850 SCL 导入 + MMS 报告采集 + 遥控<br>12. OPC UA 证书管理 + 订阅采集<br>13. DNP3 原生主链路采集与控制<br>14. MC / DLT645 / CJT188 / EtherNet-IP 表单与内核采集冒烟（合并为参数化驱动矩阵） | 精简整合 `channel-creation-permissions`、`point-management`、`modbus-kernel`、`s7-kernel`、`iec104-interrogation`、`iec61850-{engineering,publication,control}`、`opcua-{certificates,subscription}`、`dnp3-native`、`{mc,dlt645,cjt188,ethernet-ip-native}`；将 `point-constraints` 纯表单边界规则下沉至 Vitest |
| **实时监控与控制审计**（4 条） | 15. 实时数据监控页 WebSocket 推送与断线重连恢复<br>16. 设备远程写点 / RPC 下发与响应回显<br>17. 控制操作历史审计检索与筛选<br>18. 网关时间语义（UTC/本地时区渲染） | 保留精简 [`monitor-delta-recovery.spec.ts`](../../../ng-gateway-ui/apps/web-antd/tests/e2e/monitor-delta-recovery.spec.ts)、[`device-rpc-response.spec.ts`](../../../ng-gateway-ui/apps/web-antd/tests/e2e/device-rpc-response.spec.ts)、[`control-history.spec.ts`](../../../ng-gateway-ui/apps/web-antd/tests/e2e/control-history.spec.ts)、[`time-semantics.spec.ts`](../../../ng-gateway-ui/apps/web-antd/tests/e2e/time-semantics.spec.ts) |
| **北向应用与订阅路由**（4 条） | 19. ThingsBoard MQTT 北向通道创建与遥测上云<br>20. Kafka / Pulsar 北向转发配置与状态展示<br>21. 订阅目录树管理与局部 Patch 更新<br>22. 外部 gRPC-UDS 插件列表/状态/热加载 UI 展示（新增适配） | 保留精简 `iec61850-thingsboard`、`subscription-directory`、`subscription-patch`，新增 gRPC-UDS 插件状态页校验 |
| **系统运维、网络降级与进程生命周期**（6 条） | 23. 系统设置读写与配置来源标识<br>24. 无 `ng-netd` 时网络管理页只读降级横幅展示（新架构适配）<br>25. 有 Mock `ng-netd` 时网卡/Wi-Fi 回读展示<br>26. 网关优雅重启后状态与配置完整恢复<br>27. 外部插件崩溃后 UI 告警与自愈恢复展示<br>28. OpenAPI 导出文档 / `/metrics` 探针可达性冒烟 | 适配 [`network-readback.spec.ts`](../../../ng-gateway-ui/apps/web-antd/tests/e2e/network-readback.spec.ts)、[`system-settings-source.spec.ts`](../../../ng-gateway-ui/apps/web-antd/tests/e2e/system-settings-source.spec.ts)、[`process-lifecycle.spec.ts`](../../../ng-gateway-ui/apps/web-antd/tests/e2e/process-lifecycle.spec.ts) |
| **明确删除 / 下沉的冗余测试** | - **删除**：`native-cohort-installation.spec.ts`（旧动态 `.so` 队列已废除）、**`iec61850-nsd.spec.ts`**（NSD 在线页面已随文档 11 整体下线，迁入离线 `ng-iec61850-lint`）、全部 UC-35 配额控制台相关测试、重复的 `commissioning*.spec.ts`（保留 1 条核心调试向导即可）；清理/整合 [`tests/e2e/fixtures/`](../../../ng-gateway-ui/apps/web-antd/tests/e2e/fixtures) 下 3 个 Python 探针脚本与 `time-brokers.compose.yaml` 至 `tools/test-peers/compose.interop.yml`<br>- **下沉至 Vitest**：`point-constraints`、`iec104-timing`、`opcua-read-window`、`iec61850-parameter` 中纯前端表单字段/正则校验 | 彻底消除浏览器跑表单正则校验的巨大时间开销；**不触碰 `ng-gateway-ui/apps/{web-ele,web-naive,web-tdesign,backend-mock}` 及 `playground`/`docs` 6 个闲置壳体** |

> [!NOTE]
> **浏览器验收合规守则、`gateway.ts` 重构与 CI `.npmrc` 镜像源覆写（严格遵循 [`AGENTS.md`](../../../AGENTS.md)）**：
> 1. [`playwright.config.ts`](../../../ng-gateway-ui/apps/web-antd/playwright.config.ts) 继续严格使用 Playwright 随附的 Chromium Headless Shell，禁止探测或回退到个人 Chrome，使用独立临时目录运行并在退出后清理本次临时目录。
> 2. **必须同步重构 [`apps/web-antd/tests/e2e/gateway.ts`](../../../ng-gateway-ui/apps/web-antd/tests/e2e/gateway.ts)**：① 移除 L4–L5 对已删旧 `api/generated/commissioning-{change,edit}-view` 的导入；② 重写 L67–L80 `seedPublishedSources()`，彻底移除通过 `node:sqlite` 向 Stage 3.1 (`S3.1`) 已删表 `commissioning_draft`/`commissioning_source`/`gateway_boot` 直插数据的逻辑（改为调 REST API 或写新表结构）；③ 将 L126 与 `apps/web-antd/package.json` 中的 `NG_TEST_NATIVE_ARTIFACT_DIR` cohort / `--cohort-path-file` 依赖彻底改造为接收单二进制 `NG_E2E_GATEWAY_BIN`（Nightly CI 直接复用上游已编译二进制，避免重复冷编）。
> 3. **CI 覆写 `.npmrc`**：[`ng-gateway-ui/.npmrc`](../../../ng-gateway-ui/.npmrc#L1) 为国内开发机硬编码了 `registry=https://registry.npmmirror.com`，在 GitHub Actions 美区 Runner 存在抖动与间歇 502 风险，因此 `ci-pr.yml`、`ci-nightly.yml`、`release.yml` 全部前端 Job 统一注入环境变量 **`npm_config_registry: https://registry.npmjs.org`**。

#### ② 全链路 `ng-gateway-bench` 非阻断性能趋势监控
- 彻底删除 31,678 LOC `verify/gateway/`、专用自托管热锁主机排他锁与 24 小时串行门禁。
- 在 Nightly CI 尾部运行轻量 60 秒吞吐与延迟采样（基于现有 [`ng-gateway-bench`](../../../ng-gateway-bench/Cargo.toml) 静态编译 `preset-standard`，无需再因重复符号切 `modbus`/`opcua` 互斥 feature！）：
  - 指标输出为标准 JSON（`points_per_sec`、`ingress_p50_us`、`ingress_p99_us`、`rss_mb`、`alloc_bytes_per_point`）；
  - 推送至 `github-action-benchmark`（`gh-pages` 趋势图）或 **Bencher**，采用**非阻断告警模式**（`continue-on-error: true` + 退化 >15% 时发 PR/Issue 评论提示），绝不因共享云端 Runner 噪声阻塞正常研发交付。

---

## 四、全新三层 GitHub Actions 流水线完整设计

彻底淘汰 1,040 行的 [`check-build.yml`](../../../.github/workflows/check-build.yml) 与 581 行的 [`release-publish.yml`](../../../.github/workflows/release-publish.yml)，重构为三个职责泾渭分明、高度可维护的现代工作流文件。

### 4.1 流水线拓扑与多级缓存策略全景

```mermaid
flowchart TD
    subgraph T1["Tier 1: .github/workflows/ci-pr.yml (Push / PR — 5–10 min)"]
        P0["changes (15s)<br/>dorny/paths-filter<br/>rust / ui / proto / sdk / docs"]
        P1["rust-lint (2m)<br/>fmt + clippy + cargo-deny + cargo-machete"]
        P2["rust-test x3 分片 (5–7m)<br/>sccache + mold + nextest --profile ci-pr<br/>--partition hash:1..3/3"]
        P3["openapi-drift (3m)<br/>xtask openapi check"]
        P4["proto-and-sdk (2m)<br/>buf lint/breaking + cargo-semver-checks"]
        P5["ui-check (2–3m)<br/>Node 22 + pnpm 10 仅检 @vben/web-antd<br/>vue-tsc + 根目录 test:unit"]
        P0 -->|rust| P1 & P2 & P3
        P0 -->|proto/sdk| P4
        P0 -->|ui| P5
    end

    subgraph T2["Tier 2: .github/workflows/ci-nightly.yml (每日 02:00 UTC / 手动 — 30–45 min)"]
        N1["feature-matrix (12m)<br/>minimal / standard / power / full / all-features"]
        N2["miri-concurrency (8m, Stage 4.1/5.2 激活)<br/>cargo +nightly miri nextest<br/>0-unsafe Seqlock + 堆模拟 RingBuffer"]
        N3["protocol-interop (15m)<br/>pull ghcr.io/.../ng-test-peers<br/>compose.interop.yml + nextest --profile interop"]
        N4["plugin-uds-stress (10m)<br/>gRPC-UDS + memfd 热升级/SIGKILL 自愈压测"]
        N5["ui-e2e (15m)<br/>精选 28 条 Playwright 核心主链路"]
        N6["bench-trend (8m, 非阻断)<br/>ng-gateway-bench 60s 吞吐/p99 趋势上报"]
    end

    subgraph T3["Tier 3: .github/workflows/release.yml (Tag v* / Release — 20–30 min)"]
        R0["validate-tag (1m)<br/>Cargo.toml + Chart.yaml 版本一致性"]
        R1["build-ui (3m, 仅构建一次!)<br/>Node 22 + pnpm build:antd -> ui-dist artifact"]
        R2["linux-packages x2 (12m)<br/>ubuntu-24.04 & ubuntu-24.04-arm 原生编<br/>ng-gateway + ng-netd + ng-iec61850-lint DEB/RPM"]
        R3["macos-packages x2 (14m)<br/>macos-14(arm64) & macos-15-intel(x64) + Formula"]
        R4["docker-multiarch (12m)<br/>复用 build-ui 产物 + manifest + Helm OCI"]
        R5["sdk-and-proto-publish (4m)<br/>ng-gateway-plugin-sdk crates.io OIDC<br/>+ buf push BSR"]
        R6["attest-and-sbom (3m)<br/>actions/attest-build-provenance (SLSA)<br/>+ syft CycloneDX SBOM 上传 Release"]
        R0 --> R1 --> R2 & R3 & R4
        R0 --> R5
        R2 & R3 & R4 & R5 --> R6
    end
```

#### 三级缓存协同设计（杜绝冷编译）

| 缓存层 | 作用对象 | 使用方案 | 关键参数与命中率预期 |
|---|---|---|---|
| **L1 对象级编译缓存** | 全仓所有 Rust crate（跨 PR / 跨分支共享） | **`sccache`** (`SCCACHE_GHA_ENABLED=true`) + `CARGO_INCREMENTAL=0` | `mozilla-actions/sccache-action`，PR 增量命中率 **75–85%** |
| **L2 Cargo 注册表与依赖缓存** | `~/.cargo/registry`、`~/.cargo/git`、依赖产物元数据 | **`Swatinem/rust-cache@v2`** | 配合 `cache-all-crates: true`、`shared-key: rust-${{ runner.os }}`，跳过依赖下载与重解包 |
| **L3 前端与工具链缓存** | `pnpm` store + CI 工具二进制（`nextest`/`deny`/`machete`/`mold`） | `actions/setup-node` (`cache: pnpm`) + **`taiki-e/install-action`**（预编译二进制直下，3 秒装完零编译） | 彻底消除每次 `cargo install` 工具链浪费的 3–5 分钟 |

---

### 4.2 `.github/workflows/ci-pr.yml` 完整可落地配置（目标 5–10 分钟）

> [!NOTE]
> **PR CI 分 Stage 激活节奏**：**Stage 0 (`S0.1`)** 率先上线过渡版 `ci-pr.yml`（`fmt` + 基础 `clippy`/`deny` + `nextest` 3 分片 + `check-docs-hygiene.sh` + UI 基础单测）；**Stage 4.5–4.6 (`S4.5`–`S4.6`)** 激活 `openapi-drift` 与新版 UI 门禁；**Stage 4.7 (`S4.7`)** 全仓翻转为 Rust 2024 后收口启用全量严格 `clippy -D warnings` 与全量 `deny.toml`；**Stage 5.1 (`S5.1`)** 激活 `proto-and-sdk`；**Stage 5.5 (`S5.5`)** 协同配套 `ci-bench.yml` 接入 L1 `gungraun 0.20.2` 确定性指令数门禁（详见文档 15）。

```yaml
name: CI (Pull Request & Main)

on:
  pull_request:
    branches: [main]
  push:
    branches: [main]

concurrency:
  group: ci-pr-${{ github.workflow }}-${{ github.ref }}
  cancel-in-progress: ${{ github.ref != 'refs/heads/main' }}

permissions:
  contents: read

env:
  CARGO_TERM_COLOR: always
  CARGO_INCREMENTAL: "0"
  RUST_BACKTRACE: "1"

jobs:
  # ── 1. 变更路径精准过滤（改文档/纯前端/纯后端互不触发无关构建） ─────────
  changes:
    name: Detect changed scopes
    runs-on: ubuntu-24.04
    timeout-minutes: 5
    outputs:
      rust: ${{ steps.filter.outputs.rust }}
      ui: ${{ steps.filter.outputs.ui }}
      openapi: ${{ steps.filter.outputs.openapi }}
      proto_sdk: ${{ steps.filter.outputs.proto_sdk }}
    steps:
      - uses: actions/checkout@v4
      - uses: dorny/paths-filter@v3
        id: filter
        with:
          filters: |
            rust:
              - 'Cargo.toml'
              - 'Cargo.lock'
              - 'rust-toolchain.toml'
              - 'deny.toml'
              - 'clippy.toml'
              - '.config/nextest.toml'
              - 'ng-gateway-*/**'
              - 'ng-netd/**'
              - 'ng-iec61850-lint/**'
              - 'tests/**'
              - 'third-party/**'
              - '.github/workflows/ci-pr.yml'
            ui:
              - 'ng-gateway-ui/apps/web-antd/**'
              - 'ng-gateway-ui/packages/**'
              - 'ng-gateway-ui/package.json'
              - 'ng-gateway-ui/pnpm-lock.yaml'
            openapi:
              - 'crates/ng-gateway-web/**'
              - 'crates/ng-gateway-types/**'
              - 'ng-gateway-web/**'
              - 'ng-gateway-models/**'
              - 'docs/api/openapi.v1.json'
              - 'ng-gateway-ui/packages/types/src/generated/openapi.d.ts'
            proto_sdk:
              - 'proto/**'
              - 'buf.yaml'
              - 'crates/ng-gateway-plugin-sdk/**'

  # ── 2. Rust 静态质量门禁（Stage 0 S0.1 启用过渡版；Stage 4.7 S4.7 收口严格 clippy/deny；Stage 5.5 S5.5 协同 ci-bench.yml 接入 L1 gungraun）
  rust-lint:
    name: Rust Lint / Deny / Machete
    needs: [changes]
    if: needs.changes.outputs.rust == 'true' || github.event_name == 'push'
    runs-on: ubuntu-24.04
    timeout-minutes: 15
    env:
      RUSTC_WRAPPER: sccache
      SCCACHE_GHA_ENABLED: "true"
      RUSTFLAGS: "-C link-arg=-fuse-ld=mold"
    steps:
      - uses: actions/checkout@v4

      - name: Install system build deps & mold
        run: |
          sudo apt-get update
          # Stage 3.4 (S3.4) 切 Linux 纯 Rust AF_PACKET 后已彻底移除 libpcap0.8-dev（Stage 0 S0.1–Stage 3.3 过渡期按需临时保留）
          sudo apt-get install -y --no-install-recommends \
            mold clang pkg-config protobuf-compiler libsasl2-dev cmake

      - uses: actions-rust-lang/setup-rust-toolchain@v1
        with:
          components: rustfmt, clippy
          cache: false

      - uses: mozilla-actions/sccache-action@v0.0.9

      - uses: Swatinem/rust-cache@v2
        with:
          shared-key: pr-lint-linux
          cache-on-failure: true

      - name: Install cargo-deny & cargo-machete (prebuilt)
        uses: taiki-e/install-action@v2
        with:
          tool: cargo-deny@0.22.3,cargo-machete

      - name: Format check
        run: cargo fmt --all -- --check

      # Stage 0 (S0.1) 起运行基础版 deny.toml，随 Stage 2–5 逐步解禁，Stage 4.7 (S4.7) 完成全量严格收口
      - name: Supply-chain, license (with dnp3 whitelist) & boundary check
        run: cargo deny check

      - name: Unused dependency check
        run: cargo machete --with-metadata

      # Stage 0 (S0.1) 起基础运行；Stage 4.7 (S4.7) 全仓翻转 Rust 2024 后严格阻断全部 [workspace.lints]
      - name: Clippy check (standard preset + tests)
        run: |
          cargo clippy --workspace --locked --all-targets \
            -- -D warnings

      - name: Print sccache stats
        if: always()
        run: sccache --show-stats

  # ── 3. Rust 单元与 L2 集成测试（Stage 0 S0.1 启用；nextest 3 分片并行，5-7 分钟完成）
  rust-test:
    name: Rust Test (Shard ${{ matrix.shard }}/3)
    needs: [changes]
    if: needs.changes.outputs.rust == 'true' || github.event_name == 'push'
    runs-on: ubuntu-24.04
    timeout-minutes: 20
    strategy:
      fail-fast: false
      matrix:
        shard: [1, 2, 3]
    env:
      RUSTC_WRAPPER: sccache
      SCCACHE_GHA_ENABLED: "true"
      RUSTFLAGS: "-C link-arg=-fuse-ld=mold"
    steps:
      - uses: actions/checkout@v4

      - name: Install system build deps & mold
        run: |
          sudo apt-get update
          # Stage 3.4 (S3.4) 切 Linux 纯 Rust AF_PACKET 后已彻底移除 libpcap0.8-dev（Stage 0 S0.1–Stage 3.3 过渡期按需临时保留）
          sudo apt-get install -y --no-install-recommends \
            mold clang pkg-config protobuf-compiler libsasl2-dev cmake

      - uses: actions-rust-lang/setup-rust-toolchain@v1
        with:
          cache: false

      - uses: mozilla-actions/sccache-action@v0.0.9

      - uses: Swatinem/rust-cache@v2
        with:
          shared-key: pr-test-linux
          cache-on-failure: true

      - name: Install cargo-nextest (prebuilt)
        uses: taiki-e/install-action@v2
        with:
          tool: cargo-nextest@0.9.154

      - name: Run L1 unit & L2 integration tests (partition ${{ matrix.shard }}/3)
        run: |
          cargo nextest run \
            --workspace \
            --locked \
            --profile ci-pr \
            --partition "hash:${{ matrix.shard }}/3"

      - name: Upload JUnit report
        if: always()
        uses: actions/upload-artifact@v4
        with:
          name: junit-pr-shard-${{ matrix.shard }}
          path: target/nextest/ci-pr/junit-pr.xml
          if-no-files-found: ignore

  # ── 4. OpenAPI 3.1 与前端 TS 契约零漂移校验（Stage 4.5–4.6 S4.5–S4.6 迁完 Axum 与 UI 契约后激活）
  openapi-drift:
    name: OpenAPI 3.1 & TS Contract Drift Check
    needs: [changes]
    if: needs.changes.outputs.openapi == 'true' || github.event_name == 'push'
    runs-on: ubuntu-24.04
    timeout-minutes: 15
    env:
      RUSTC_WRAPPER: sccache
      SCCACHE_GHA_ENABLED: "true"
      RUSTFLAGS: "-C link-arg=-fuse-ld=mold"
      npm_config_registry: https://registry.npmjs.org
    steps:
      - uses: actions/checkout@v4
        with:
          submodules: recursive

      - name: Install mold
        run: sudo apt-get update && sudo apt-get install -y --no-install-recommends mold

      - uses: actions-rust-lang/setup-rust-toolchain@v1
        with:
          cache: false

      - uses: mozilla-actions/sccache-action@v0.0.9

      - uses: Swatinem/rust-cache@v2
        with:
          shared-key: pr-lint-linux

      - uses: pnpm/action-setup@v4
        with:
          version: 10.28.2
          run_install: false

      - uses: actions/setup-node@v4
        with:
          node-version: "22"
          cache: pnpm
          cache-dependency-path: ng-gateway-ui/pnpm-lock.yaml

      - name: Install UI deps (scoped for openapi-typescript)
        working-directory: ng-gateway-ui
        run: pnpm install --frozen-lockfile --filter @vben/web-antd...

      - name: Verify OpenAPI 3.1 JSON & packages/types/src/generated/openapi.d.ts are up to date
        run: cargo xtask openapi check

  # ── 5. gRPC Proto 演进与 ng-gateway-plugin-sdk SemVer 门禁（Stage 5.1 S5.1 落地 proto/ 与 plugin-sdk 后激活）
  proto-and-sdk:
    name: Proto Breaking & Plugin SDK SemVer Check
    needs: [changes]
    if: needs.changes.outputs.proto_sdk == 'true' || github.event_name == 'push'
    runs-on: ubuntu-24.04
    timeout-minutes: 15
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0

      - uses: bufbuild/buf-action@v1
        with:
          input: proto

      - uses: actions-rust-lang/setup-rust-toolchain@v1
        with:
          cache: false

      - uses: Swatinem/rust-cache@v2
        with:
          shared-key: pr-sdk-linux

      - name: Install cargo-semver-checks (prebuilt)
        uses: taiki-e/install-action@v2
        with:
          tool: cargo-semver-checks

      - name: Check SemVer compatibility for ng-gateway-plugin-sdk
        run: |
          cargo semver-checks check-release \
            --package ng-gateway-plugin-sdk \
            --all-features

      - name: Verify ng-gateway-plugin-sdk packages cleanly
        run: cargo package --locked --package ng-gateway-plugin-sdk --allow-dirty

  # ── 6. 前端类型检查与 Vitest 单测（Stage 0 S0.1 启用基础门禁，Stage 4.6 S4.6 同步新版 UI；严控只测 @vben/web-antd，不动 6 闲置壳体）
  ui-check:
    name: UI Typecheck / Lint / Vitest (web-antd only)
    needs: [changes]
    if: needs.changes.outputs.ui == 'true' || github.event_name == 'push'
    runs-on: ubuntu-24.04
    timeout-minutes: 10
    env:
      # 覆写 ng-gateway-ui/.npmrc 的 npmmirror.com，防止 GitHub Actions 美区 Runner 502/超时
      npm_config_registry: https://registry.npmjs.org
    steps:
      - uses: actions/checkout@v4
        with:
          submodules: recursive

      - uses: pnpm/action-setup@v4
        with:
          version: 10.28.2
          run_install: false

      - uses: actions/setup-node@v4
        with:
          node-version: "22"
          cache: pnpm
          cache-dependency-path: ng-gateway-ui/pnpm-lock.yaml

      - name: Install deps strictly for @vben/web-antd workspace subgraph
        working-directory: ng-gateway-ui
        run: pnpm install --frozen-lockfile --filter @vben/web-antd...

      - name: Vue TypeScript check (web-antd only)
        working-directory: ng-gateway-ui/apps/web-antd
        run: pnpm run typecheck && pnpm run typecheck:e2e

      - name: Unit tests (Vitest, root script `test:unit` — `apps/web-antd` has no `test:unit`)
        run: pnpm --dir ng-gateway-ui test:unit

      - name: Build production bundle & verify offline zero-external-CDN
        working-directory: ng-gateway-ui
        run: pnpm run build:antd
```

---

### 4.3 按 Stage 分阶段激活的 `.github/workflows/ci-nightly.yml`（目标 30–45 分钟）

> [!IMPORTANT]
> **Nightly Job 分 Stage 激活矩阵（严禁在 Stage 1 提前编译尚未创建的 `ng-netd`/`ng-iec61850-lint` 或对尚未落地的 Stage 4/5 模块跑 Miri/`memfd` 压测！）**：
> - **Stage 1 (`S1.1`) 激活**：预构 7 大协议对端 Docker 镜像（`tools/test-peers/Dockerfile` → GHCR）与基础 `protocol-interop`、`bench-trend`（非阻断趋势；`S5.5` 升级为重写零侵入 `ng-gateway-bench` S1–S8）；
> - **Stage 4.1 (`S4.1`) 激活**：`miri-concurrency` 先行对 0-`unsafe` `realtime::seqlock` 启用 Miri + Loom 并发验证；**Stage 4.4 (`S4.4`)** 完成组合根静态化（协同 `S2.8` `ng-netd` + `S2.9` `ng-iec61850-lint` + `S3.4` 纯 Rust `AF_PACKET`）后激活 `feature-matrix`（`--bins gateway,netd,iec61850-lint`），并同步全流水线移除 `libpcap0.8-dev`；
> - **Stage 5.2 (`S5.2`) 激活**：`miri-concurrency` 补齐堆模拟 `ringbuf::heap_sim` Miri + Loom 验证，并同步激活 `plugin-uds-stress`（`ng-gateway-core` 双进程 `memfd`/UDS 故障注入、热升级与崩溃自愈压测）；
> - **Stage 6 (`S6.1`) 全量收口激活**：全量 7 大真实协议对端 Nightly 互操作 + 重构 `gateway.ts`（`S4.6`）后收敛的 28 条精选 Playwright E2E（`ui-e2e`）+ 512MB 低配 RSS / RK3588J-RT 24h/72h $0.70 \times L_{\max}$ 硬件 Soak。

```yaml
name: CI Nightly (Deep Interop, Miri, UDS Stress, E2E & Bench Trend)

on:
  schedule:
    - cron: "0 2 * * *"   # 每日 UTC 02:00（北京时间 10:00 前出日报）
  workflow_dispatch:
    inputs:
      run_bench:
        description: "Run non-blocking 60s ng-gateway-bench trend sample"
        type: boolean
        default: true

concurrency:
  group: ci-nightly-${{ github.ref }}
  cancel-in-progress: false

permissions:
  contents: read
  packages: read

env:
  CARGO_TERM_COLOR: always
  CARGO_INCREMENTAL: "0"
  RUSTC_WRAPPER: sccache
  SCCACHE_GHA_ENABLED: "true"
  RUSTFLAGS: "-C link-arg=-fuse-ld=mold"

jobs:
  # ── 1. [Stage 4.4 (S4.4) 激活] 全 Feature 预设组合编译校验（S2.8/S2.9/S3.4/S4.4 完成后启用 3 二进制）
  feature-matrix:
    name: Feature Preset Build (${{ matrix.preset }})
    runs-on: ubuntu-24.04
    timeout-minutes: 25
    strategy:
      fail-fast: false
      matrix:
        preset: [minimal, standard, power, full]
    steps:
      - uses: actions/checkout@v4
      - run: |
          sudo apt-get update && sudo apt-get install -y --no-install-recommends \
            mold clang pkg-config protobuf-compiler libsasl2-dev cmake
      - uses: actions-rust-lang/setup-rust-toolchain@v1
        with:
          cache: false
      - uses: mozilla-actions/sccache-action@v0.0.9
      - uses: Swatinem/rust-cache@v2
        with:
          shared-key: nightly-preset-${{ matrix.preset }}
      - name: Build preset=${{ matrix.preset }} + companion binaries (Stage 4.4+)
        run: |
          cargo xtask build \
            --preset "${{ matrix.preset }}" \
            --profile dev \
            --without-ui \
            --bins gateway,netd,iec61850-lint

  # ── 2. [Stage 4.1 (S4.1) 启用 Seqlock Miri+Loom；Stage 5.2 (S5.2) 补齐堆模拟 RingBuffer] 并发与 UB 专项门禁
  miri-concurrency:
    name: Miri UB & Seqlock / Heap-Sim RingBuffer Audit
    runs-on: ubuntu-24.04
    timeout-minutes: 20
    env:
      RUSTC_WRAPPER: ""
      RUSTFLAGS: ""
      MIRIFLAGS: "-Zmiri-strict-provenance -Zmiri-symbolic-alignment-check -Zmiri-preemption-rate=0.05 -Zmiri-tree-borrows"
    steps:
      - uses: actions/checkout@v4
      - uses: actions-rust-lang/setup-rust-toolchain@v1
        with:
          toolchain: nightly
          components: miri, rust-src
          cache: false
      - uses: taiki-e/install-action@v2
        with:
          tool: cargo-nextest@0.9.154
      - name: Run Miri on 0-unsafe SoA Seqlock & heap-simulated RingBuffer core
        run: |
          cargo +nightly miri nextest run \
            --locked \
            -p ng-gateway-core --lib realtime::seqlock \
            -p ng-gateway-plugin-sdk --lib ringbuf::heap_sim

  # ── 3. [Stage 1 (S1.1) 起预构 7 对端镜像，Stage 6 (S6.1) 全量收口] L3 真实协议对端互操作测试（零 C 源码编译）
  protocol-interop:
    name: Real Protocol Peers & Brokers Interop
    runs-on: ubuntu-24.04
    timeout-minutes: 30
    steps:
      - uses: actions/checkout@v4
      - run: |
          sudo apt-get update && sudo apt-get install -y --no-install-recommends \
            mold clang pkg-config protobuf-compiler libsasl2-dev cmake
      - uses: actions-rust-lang/setup-rust-toolchain@v1
        with:
          cache: false
      - uses: mozilla-actions/sccache-action@v0.0.9
      - uses: Swatinem/rust-cache@v2
        with:
          shared-key: nightly-interop
      - uses: taiki-e/install-action@v2
        with:
          tool: cargo-nextest@0.9.154

      - name: Pull prebuilt 7-protocol peers & start interop stack
        run: |
          docker compose -f tools/test-peers/compose.interop.yml --profile all pull --quiet
          docker compose -f tools/test-peers/compose.interop.yml --profile all up -d --wait

      - name: Run all real-peer & broker interop suites
        run: |
          cargo nextest run \
            --workspace \
            --all-features \
            --locked \
            --profile interop \
            --run-ignored only

      - name: Collect container logs on failure & tear down
        if: always()
        run: |
          if [ "${{ job.status }}" != "success" ]; then
            docker compose -f tools/test-peers/compose.interop.yml --profile all logs --tail=200
          fi
          docker compose -f tools/test-peers/compose.interop.yml --profile all down -v

      - uses: actions/upload-artifact@v4
        if: always()
        with:
          name: junit-nightly-interop
          path: target/nextest/interop/junit-interop.xml
          if-no-files-found: ignore

  # ── 4. [Stage 5.2 (S5.2) 激活] 外部插件 gRPC-UDS + memfd 双进程故障注入与崩溃自愈压测 ──
  plugin-uds-stress:
    name: Plugin gRPC-UDS & memfd Dual-Process Fault Injection / Stress
    runs-on: ubuntu-24.04
    timeout-minutes: 25
    steps:
      - uses: actions/checkout@v4
      - run: |
          sudo apt-get update && sudo apt-get install -y --no-install-recommends \
            mold clang pkg-config protobuf-compiler
      - uses: actions-rust-lang/setup-rust-toolchain@v1
        with:
          cache: false
      - uses: mozilla-actions/sccache-action@v0.0.9
      - uses: Swatinem/rust-cache@v2
        with:
          shared-key: nightly-uds
      - uses: taiki-e/install-action@v2
        with:
          tool: cargo-nextest@0.9.154
      - name: Run gRPC-UDS + memfd dual-process fault injection, hot-upgrade & SIGKILL stress
        run: |
          cargo nextest run \
            --locked \
            --profile ci-nightly \
            -p ng-gateway-core \
            -E 'test(/^stress_/) | test(/^uds_/) | test(/^memfd_/)'

  # ── 5. [Stage 4.6 (S4.6) 适配 gateway.ts，Stage 6 (S6.1) 全量收口] L4 精选 28 条核心主链路 Playwright E2E（独立临时目录 + Headless Shell）
  ui-e2e:
    name: Curated Core Playwright E2E (28 journeys)
    runs-on: ubuntu-24.04
    timeout-minutes: 30
    env:
      npm_config_registry: https://registry.npmjs.org
    steps:
      - uses: actions/checkout@v4
        with:
          submodules: recursive
      - run: |
          sudo apt-get update && sudo apt-get install -y --no-install-recommends \
            mold clang pkg-config protobuf-compiler libsasl2-dev cmake
      - uses: actions-rust-lang/setup-rust-toolchain@v1
        with:
          cache: false
      - uses: mozilla-actions/sccache-action@v0.0.9
      - uses: Swatinem/rust-cache@v2
        with:
          shared-key: nightly-e2e-bin

      - uses: pnpm/action-setup@v4
        with:
          version: 10.28.2
          run_install: false
      - uses: actions/setup-node@v4
        with:
          node-version: "22"
          cache: pnpm
          cache-dependency-path: ng-gateway-ui/pnpm-lock.yaml

      - name: Build web-antd & stage UI
        run: |
          pnpm --dir ng-gateway-ui install --frozen-lockfile --filter @vben/web-antd...
          cargo xtask stage-ui --build

      - name: Build gateway binary (preset full, embedded UI)
        run: |
          cargo xtask build --preset full --features ui-embedded --profile release --without-ui --bins gateway

      - name: Install Playwright bundled Chromium Headless Shell
        working-directory: ng-gateway-ui/apps/web-antd
        run: pnpm exec playwright install --with-deps chromium-headless-shell

      - name: Start lightweight C peers for live E2E journeys
        run: docker compose -f tools/test-peers/compose.interop.yml up -d --wait c-peers mosquitto

      - name: Run curated 28 core Playwright E2E specs (isolated temp dir)
        working-directory: ng-gateway-ui/apps/web-antd
        env:
          NG_E2E_GATEWAY_BIN: ${{ github.workspace }}/target/release/ng-gateway-bin
          NG_PLAYWRIGHT_CHANNEL: ""
        run: |
          work="$(mktemp -d)"
          trap 'rm -rf "$work"' EXIT
          TMPDIR="$work" pnpm exec playwright test \
            --reporter=list,html \
            --output "$work/test-results"

      - name: Tear down peers
        if: always()
        run: docker compose -f tools/test-peers/compose.interop.yml down -v

      - uses: actions/upload-artifact@v4
        if: failure()
        with:
          name: playwright-e2e-report
          path: ng-gateway-ui/apps/web-antd/playwright-report
          retention-days: 7

  # ── 6. [Stage 1 (S1.1) 起跑趋势基线，Stage 5.5 (S5.5) 升级重写零侵入 S1–S8，Stage 6 (S6.1) 协同 72h Soak] 非阻断性能趋势采样
  bench-trend:
    name: Non-blocking Performance Trend Sample
    if: github.event_name == 'schedule' || inputs.run_bench == true
    runs-on: ubuntu-24.04
    timeout-minutes: 20
    continue-on-error: true
    steps:
      - uses: actions/checkout@v4
      - run: sudo apt-get update && sudo apt-get install -y --no-install-recommends mold clang pkg-config protobuf-compiler
      - uses: actions-rust-lang/setup-rust-toolchain@v1
        with:
          cache: false
      - uses: mozilla-actions/sccache-action@v0.0.9
      - uses: Swatinem/rust-cache@v2
        with:
          shared-key: nightly-bench
      - name: Run 60s Modbus & OPC UA pipeline throughput benchmark
        run: |
          mkdir -p bench-out
          cargo run --locked --release -p ng-gateway-bench -- \
            --duration-secs 60 --format json --out bench-out/nightly-summary.json
      - uses: actions/upload-artifact@v4
        with:
          name: nightly-bench-summary
          path: bench-out/nightly-summary.json
          retention-days: 30
```

---

### 4.4 `.github/workflows/release.yml` 完整可落地配置（Stage 5.4 落地 / Stage 6.1 发版：多平台 + OIDC + BSR + SLSA + SBOM）

> **阶段对齐**：本工作流随 **Stage 5.4 (`S5.4`)** 打包与产线刷机体系一并上线（独立 SDK 轨 `release-sdk.yml` 于 **Stage 5.1 (`S5.1`)** 就位），并在 **Stage 6.1 (`S6.1`)** 完成 `v1.0.0-rc.1` 演练与 `v1.0.0` / `plugin-sdk-v0.1.0` 正式发版。

相较原 [`release-publish.yml`](../../../.github/workflows/release-publish.yml) 的 5 大结构性升级：
1. **统一 Node 22 + UI 单次构建全平台共享**：`build-ui` 构建产物同时注入 Linux、macOS 与 Docker（通过 `--build-context ui-dist=...` 注入，彻底消灭原 Docker stage 重复 `pnpm build`！）；
2. **原生 `ubuntu-24.04-arm` Runner 编译 ARM64 DEB/RPM**：彻底淘汰缓慢易崩的 `cross` 容器交叉编译；
3. **统一打包三大二进制**：`ng-gateway`、`ng-netd`（独立特权网络守护进程）与 `ng-iec61850-lint`；
4. **`ng-gateway-plugin-sdk` 采用 crates.io Trusted Publishing (OIDC) 自动发布**（无长效 Token、fail-closed），并同步推送 `.proto` 至 **Buf Schema Registry (BSR)**；
5. **行业标准供应链安全证明**：采用 GitHub 原生 **`actions/attest-build-provenance`**（SLSA Level 2/3 Sigstore 无密钥签名）+ **`anchore/sbom-action` (`syft`)** 生成 CycloneDX JSON SBOM 并随 Release 产物一并发布与签注。

```yaml
name: Release (Multi-Platform, SDK OIDC, BSR, SLSA & SBOM)

on:
  release:
    types: [published]

concurrency:
  group: ng-gateway-release
  cancel-in-progress: false

permissions:
  contents: read

env:
  RELEASE_TAG: ${{ github.event.release.tag_name }}
  REPO: ${{ github.repository }}
  CARGO_TERM_COLOR: always

jobs:
  # ── 1. 标签与版本号一致性校验 ────────────────────────────────────────────
  validate-tag:
    name: Validate release tag & chart versions
    runs-on: ubuntu-24.04
    timeout-minutes: 10
    outputs:
      product: ${{ steps.ver.outputs.product }}
      linux: ${{ steps.ver.outputs.linux }}
      chart: ${{ steps.ver.outputs.chart }}
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0
      - uses: actions-rust-lang/setup-rust-toolchain@v1
        with:
          cache: false
      - id: ver
        name: Resolve & validate Cargo / Tag / Helm Chart versions
        env:
          PRERELEASE: ${{ github.event.release.prerelease }}
        run: |
          set -euo pipefail
          meta="$(cargo xtask package version --release-tag "$RELEASE_TAG")"
          product="$(jq -er '.version' <<< "$meta")"
          linux="$(jq -er '.linux_version' <<< "$meta")"
          chart="$(yq -er '.version' deploy/helm/ng-gateway/Chart.yaml)"
          test "$(yq -er '.appVersion' deploy/helm/ng-gateway/Chart.yaml)" = "$product"
          if [[ "$product" == *-* ]]; then test "$PRERELEASE" = "true"; else test "$PRERELEASE" = "false"; fi
          {
            echo "product=$product"
            echo "linux=$linux"
            echo "chart=$chart"
          } >> "$GITHUB_OUTPUT"

  # ── 2. 唯一一次前端 UI 构建（全平台 + Docker 共享） ──────────────────────
  build-ui:
    name: Build web-antd UI bundle (shared once)
    needs: [validate-tag]
    runs-on: ubuntu-24.04
    timeout-minutes: 15
    env:
      npm_config_registry: https://registry.npmjs.org
    steps:
      - uses: actions/checkout@v4
        with:
          submodules: recursive
      - uses: pnpm/action-setup@v4
        with:
          version: 10.28.2
          run_install: false
      - uses: actions/setup-node@v4
        with:
          node-version: "22"
          cache: pnpm
          cache-dependency-path: ng-gateway-ui/pnpm-lock.yaml
      - uses: actions-rust-lang/setup-rust-toolchain@v1
        with:
          cache: false
      - name: Build @vben/web-antd & stage immutable ui-dist
        run: |
          pnpm --dir ng-gateway-ui install --frozen-lockfile --filter @vben/web-antd...
          cargo xtask stage-ui --build --out-dir ng-gateway-web/ui-dist
      - uses: actions/upload-artifact@v4
        with:
          name: ui-dist-shared
          path: ng-gateway-web/ui-dist/
          if-no-files-found: error

  # ── 3. Linux 原生双架构构建 DEB/RPM（含 ng-gateway + ng-netd + ng-iec61850-lint）
  linux-packages:
    name: Build Linux DEB/RPM (${{ matrix.arch }})
    needs: [validate-tag, build-ui]
    runs-on: ${{ matrix.runner }}
    timeout-minutes: 45
    permissions:
      contents: write
      id-token: write
      attestations: write
    strategy:
      fail-fast: false
      matrix:
        include:
          - runner: ubuntu-24.04
            arch: amd64
            target: x86_64-unknown-linux-gnu
          - runner: ubuntu-24.04-arm
            arch: arm64
            target: aarch64-unknown-linux-gnu
    steps:
      - uses: actions/checkout@v4
      - uses: actions/download-artifact@v4
        with:
          name: ui-dist-shared
          path: ng-gateway-web/ui-dist
      - name: Install native build deps, mold & nfpm
        run: |
          # Stage 3.4 (S3.4) 切 Linux 纯 Rust AF_PACKET 后已移除 libpcap0.8-dev；本 release.yml 随 Stage 5.4 (S5.4) 落地并于 Stage 6.1 (S6.1) 正式启用
          sudo apt-get update && sudo apt-get install -y --no-install-recommends \
            mold clang pkg-config protobuf-compiler libsasl2-dev cmake rpm
      - uses: goreleaser/nfpm-action@v2
      - uses: actions-rust-lang/setup-rust-toolchain@v1
        with:
          cache: false
      - uses: Swatinem/rust-cache@v2
        with:
          shared-key: release-linux-${{ matrix.arch }}

      - name: Build preset=full binaries & package DEB/RPM
        env:
          RUSTFLAGS: "-C link-arg=-fuse-ld=mold"
        run: |
          cargo xtask build \
            --preset full \
            --profile release \
            --without-ui \
            --target "${{ matrix.target }}" \
            --bins gateway,netd,iec61850-lint
          cargo xtask package linux \
            --target "${{ matrix.target }}" \
            --format both \
            --out-dir dist/linux

      - name: Generate CycloneDX SBOM (syft)
        uses: anchore/sbom-action@v0
        with:
          path: dist/linux
          format: cyclonedx-json
          output-file: dist/linux/ng-gateway-linux-${{ matrix.arch }}.cdx.json

      - name: Attest SLSA Build Provenance (Sigstore OIDC)
        uses: actions/attest-build-provenance@v2
        with:
          subject-path: |
            dist/linux/*.deb
            dist/linux/*.rpm

      - name: Upload Linux packages, checksums & SBOM to GitHub Release
        env:
          GH_TOKEN: ${{ github.token }}
        run: gh release upload "$RELEASE_TAG" dist/linux/* --repo "$REPO"

  # ── 4. macOS 双架构 Tarball + Homebrew Formula ──────────────────────────
  macos-packages:
    name: Build macOS Tarball (${{ matrix.arch }})
    needs: [validate-tag, build-ui]
    runs-on: ${{ matrix.runner }}
    timeout-minutes: 45
    permissions:
      contents: write
      id-token: write
      attestations: write
    strategy:
      fail-fast: false
      matrix:
        include:
          - runner: macos-14
            arch: arm64
            target: aarch64-apple-darwin
          - runner: macos-15-intel
            arch: amd64
            target: x86_64-apple-darwin
    steps:
      - uses: actions/checkout@v4
      - uses: actions/download-artifact@v4
        with:
          name: ui-dist-shared
          path: ng-gateway-web/ui-dist
      - run: brew install protobuf cyrus-sasl pkg-config cmake
      - uses: actions-rust-lang/setup-rust-toolchain@v1
        with:
          target: ${{ matrix.target }}
          cache: false
      - uses: Swatinem/rust-cache@v2
        with:
          shared-key: release-macos-${{ matrix.arch }}

      - name: Build embedded-UI macOS binaries & package tarball
        run: |
          cargo xtask build \
            --preset full \
            --features ui-embedded \
            --profile release \
            --without-ui \
            --target "${{ matrix.target }}" \
            --bins gateway,iec61850-lint
          cargo xtask package macos \
            --target "${{ matrix.target }}" \
            --out-dir dist/macos

      - name: Attest SLSA Build Provenance
        uses: actions/attest-build-provenance@v2
        with:
          subject-path: dist/macos/*.tar.gz

      - name: Upload macOS tarball & sha256
        env:
          GH_TOKEN: ${{ github.token }}
        run: gh release upload "$RELEASE_TAG" dist/macos/* --repo "$REPO"

  # ── 5. Docker 多架构镜像（复用 build-ui，零重复构建 UI）+ Helm OCI ───────
  docker-and-helm:
    name: Docker Multi-Arch Image (reuse UI) & Helm OCI
    needs: [validate-tag, build-ui]
    runs-on: ubuntu-24.04
    timeout-minutes: 60
    permissions:
      contents: read
      id-token: write
      attestations: write
    steps:
      - uses: actions/checkout@v4
      - uses: actions/download-artifact@v4
        with:
          name: ui-dist-shared
          path: .ui-dist-context
      - uses: docker/setup-qemu-action@v3
      - uses: docker/setup-buildx-action@v3
      - uses: docker/login-action@v3
        with:
          username: ${{ secrets.DOCKERHUB_USERNAME }}
          password: ${{ secrets.DOCKERHUB_TOKEN }}

      - id: docker
        uses: docker/build-push-action@v6
        with:
          context: .
          file: deploy/docker/gateway.Dockerfile
          # 将上游单次构建好的 ui-dist 作为命名 build-context 注入 Dockerfile，零重复 pnpm build！
          build-contexts: |
            ui-dist=.ui-dist-context
          platforms: linux/amd64,linux/arm64
          push: true
          sbom: true
          provenance: mode=max
          tags: |
            shiyuecamus/ng-gateway:${{ needs.validate-tag.outputs.product }}
            ${{ github.event.release.prerelease == false && 'shiyuecamus/ng-gateway:latest' || '' }}
          cache-from: type=gha
          cache-to: type=gha,mode=max

      - name: Attest Docker Image SLSA Provenance
        uses: actions/attest-build-provenance@v2
        with:
          subject-name: index.docker.io/shiyuecamus/ng-gateway
          subject-digest: ${{ steps.docker.outputs.digest }}
          push-to-registry: true

      - uses: azure/setup-helm@v4
        with:
          version: v3.16.4
      - name: Lint, package & push Helm chart OCI
        env:
          DOCKERHUB_USERNAME: ${{ secrets.DOCKERHUB_USERNAME }}
          DOCKERHUB_TOKEN: ${{ secrets.DOCKERHUB_TOKEN }}
        run: |
          helm lint deploy/helm/ng-gateway
          helm package deploy/helm/ng-gateway --destination /tmp/charts
          printf '%s' "$DOCKERHUB_TOKEN" | helm registry login registry-1.docker.io -u "$DOCKERHUB_USERNAME" --password-stdin
          helm push "/tmp/charts/ng-gateway-chart-${{ needs.validate-tag.outputs.chart }}.tgz" oci://registry-1.docker.io/shiyuecamus

  # ── 6. 唯一对外包 ng-gateway-plugin-sdk (crates.io OIDC) + BSR Proto 推送 ─
  publish-sdk-and-proto:
    name: Publish ng-gateway-plugin-sdk (OIDC) & Push Proto to BSR
    needs: [validate-tag]
    if: github.event.release.prerelease == false
    runs-on: ubuntu-24.04
    timeout-minutes: 20
    environment: crates-io-publish
    permissions:
      contents: read
      id-token: write       # crates.io Trusted Publishing 必需
    steps:
      - uses: actions/checkout@v4
      - uses: actions-rust-lang/setup-rust-toolchain@v1
        with:
          cache: false
      - uses: taiki-e/install-action@v2
        with:
          tool: cargo-semver-checks

      - name: Final SemVer gate before publish
        run: cargo semver-checks check-release --package ng-gateway-plugin-sdk --all-features

      - name: Authenticate to crates.io via OIDC Trusted Publishing (fail-closed)
        uses: rust-lang/crates-io-auth-action@v1

      - name: Publish ng-gateway-plugin-sdk to crates.io
        run: cargo publish --locked --package ng-gateway-plugin-sdk

      - name: Push plugin .proto contract to Buf Schema Registry (BSR)
        uses: bufbuild/buf-action@v1
        with:
          input: proto
          token: ${{ secrets.BUF_TOKEN }}
          push: true
          push_tag: ${{ env.RELEASE_TAG }}

  # ── 7. 源码级 CycloneDX SBOM + Homebrew Tap 更新 ─────────────────────────
  finalize-release:
    name: Publish Source CycloneDX SBOM & Update Homebrew Tap
    needs: [validate-tag, linux-packages, macos-packages, docker-and-helm]
    runs-on: ubuntu-24.04
    timeout-minutes: 15
    permissions:
      contents: write
      id-token: write
      attestations: write
    steps:
      - uses: actions/checkout@v4

      - name: Generate full workspace Cargo.lock CycloneDX SBOM (syft)
        uses: anchore/sbom-action@v0
        with:
          path: .
          format: cyclonedx-json
          output-file: ng-gateway-${{ needs.validate-tag.outputs.product }}-source.cdx.json

      - name: Attest SBOM & upload to Release
        env:
          GH_TOKEN: ${{ github.token }}
        run: |
          gh release upload "$RELEASE_TAG" \
            "ng-gateway-${{ needs.validate-tag.outputs.product }}-source.cdx.json" \
            --repo "$REPO"

      - name: Update Homebrew Formula & Tap (stable releases only)
        if: github.event.release.prerelease == false
        env:
          GH_TOKEN: ${{ github.token }}
          HOMEBREW_TAP_TOKEN: ${{ secrets.HOMEBREW_TAP_TOKEN }}
        run: |
          cargo xtask package formula \
            --release-tag "$RELEASE_TAG" \
            --repo "$REPO" \
            --push-tap shiyuecamus/homebrew-ng-gateway
```

---

## 五、全新本地开发者极简工作流（取代 417 行 `verification/README.md`）

原有 [`ng-gateway-xtask/verification/README.md`](../../../ng-gateway-xtask/verification/README.md) 长达 417 行 / 78 KB，充斥着 `NG_UI_ARTIFACT_STORE`、`NG_GATEWAY_VERIFICATION_PEER_SHA256`、`install -m 0500`、`--worktree`、`NG_GATEWAY_COMPARISON_RESUME_FROM` 与 24 小时不休眠脚本。重构后将其删除并替换为极简的 `docs/development/testing.md`（< 100 行），**日常 99% 开发验证压缩为 5 条零负担命令**：

### 5.1 黄金 5 命令（日常 99% 开发闭环）

| 序号 | 场景 | 唯一标准命令 | 预期耗时 |
|---:|---|---|---:|
| **1** | **格式化 + 静态门禁 + 供应链/许可证检查** | `cargo fmt --all && cargo clippy --workspace --all-targets -- -D warnings && cargo deny check` | 15–45 秒 |
| **2** | **全仓 L1 单元 + L2 集成测试（自动发现、隔离运行）** | `cargo nextest run --workspace` | 20–90 秒 |
| **3** | **快速编译并启动网关（内置驱动静态链接，零部署步骤）** | `cargo xtask build --preset standard --without-ui && ./target/debug/ng-gateway-bin` | 5–30 秒 |
| **4** | **修改 REST 接口后一键同步 OpenAPI 3.1 与前端 TS 类型** | `cargo xtask openapi export` | 5–15 秒 |
| **5** | **前端类型检查、单测与离线打包（仅针对 `web-antd`）** | `pnpm --dir ng-gateway-ui --filter @vben/web-antd run typecheck && pnpm --dir ng-gateway-ui test:unit` | 10–25 秒 |

### 5.2 按需深度自检速查（仅改动对应专项模块时运行）

```bash
# A. 改动了南向/北向协议驱动：一键拉起预构 7 协议对端镜像 + Broker 跑真实互操作（零 C 编译）
cargo xtask peers up --profile all
cargo nextest run --profile interop --run-ignored only -p ng-driver-modbus
cargo xtask peers down

# B. 改动了 0-unsafe SoA Seqlock 或堆模拟 RingBuffer 核心：运行 Miri UB 与内存序检查
cargo +nightly miri nextest run -p ng-gateway-core --lib realtime::seqlock -p ng-gateway-plugin-sdk --lib ringbuf::heap_sim
#    改动了 Linux memfd 跨进程边界：运行双进程故障注入集成测试
cargo nextest run -p ng-gateway-core -E 'test(/^memfd_/) | test(/^uds_/)'

# C. 改动了 ng-gateway-plugin-sdk 或 proto/：本地校验 SemVer 与 Proto 兼容性
buf lint proto && buf breaking proto --against '.git#branch=main,subdir=proto'
cargo semver-checks check-release -p ng-gateway-plugin-sdk --all-features

# D. 运行精选主链路 Playwright E2E（指定单文件秒级调试）
pnpm --dir ng-gateway-ui/apps/web-antd exec playwright test tests/e2e/authentication.spec.ts
```

> [!TIP]
> **本地开发机内存护栏**：个人开发机继续遵守 [`AGENTS.md`](../../../AGENTS.md) 规则，推荐在个人 `~/.cargo/config.toml` 中设置 `[build] jobs = 2`（不提交进仓库，不影响云端多核 CI Runner），并在磁盘吃紧时执行 `cargo clean` 清理唯一根 `target/`。

---

## 六、分阶段迁移清单与可量化验收标准

为确保重构全程**“先立规则与解旧 CI 死锁、先提取后删除、按 Stage 分步激活门禁、随时可回滚、主干零失守”**，严格按以下前置分支契约与 5 个里程碑推进块（100% 对齐总纲 [`00-master-redesign-plan.md`](00-master-redesign-plan.md) 的 **`Stage 0` → `Stage 6` / 31 个原子 Green-PR 会话 `S0.1`–`S6.1`**）推进：

> [!CAUTION]
> **前置强制步骤（严禁跳过！）**：现网 `main` 的 [`.github/workflows/check-build.yml`](../../../.github/workflows/check-build.yml) 与 `ng-gateway-xtask` 中的 [`native_review.rs:488`](../../../ng-gateway-xtask/src/architecture/authored/native_review.rs#L488)（硬断言 `panic = "abort"`）、`AR008`（锁死 `Cargo.lock` SHA-256）、`vendor_provenance.rs`（锁死 29 个 Fork 清单）及 `native-cases.toml` 会 **100% 拒收 Stage 1 (`S1.1`–`S1.3`) 的全部资产瘦身与密码学 Fork 清退**！因此**必须先在 Stage 0 (`S0.1`，Day 1) 创建双仓 `refactor/v1` 分支并合入规则立宪与 CI/xtask 联合解锁 PR**，随后再进入 Stage 1。若现网 `0.4.x` 站点确需紧急安全热修，从 `main` 独立拉出可选 **`hotfix/0.4.x`** 支线，绝不污染 `refactor/v1`。

### Stage 0（`S0.1`，Day 1）：规则立宪、双仓 `refactor/v1` 建支与 CI/xtask 联合解锁 PR
- [ ] **创建双仓长期重构集成分支**：从 `main` 同步切出主仓 **`refactor/v1`** 与子模块 `ng-gateway-ui` **`refactor/v1`**（严格执行 UI-First 合并铁律，主仓 gitlink 始终指向 `ng-gateway-ui/refactor/v1` 最新提交；严禁向生产 `main` 合入破坏性半成品；现网紧急补丁另走可选独立 `hotfix/0.4.x`）。
- [ ] **首日落盘新版 AI 治理规则与防腐化基线**：落地新版 [`AGENTS.md`](../../../AGENTS.md)（86 行）、`.agent/rules/ng-gateway.md`（27 行）、`docs/adr/ADR-001..006`、`scripts/check-docs-hygiene.sh`、`.github/commit-convention.md` 与 `.github/contributing.md`（详见文档 16），从源头阻断旧规则毒化后续会话。
- [ ] **落地 Stage 0 过渡版门禁与 Workspace 底座**：根 [`Cargo.toml`](../../../Cargo.toml) 切换 `resolver = "3"` + `panic = "unwind"` + 基础 `[workspace.lints]`（老代码保持 `edition = "2021"` 直至 `S4.7` 一次性收口，Stage 2 起新建 Crate 直上 `edition = "2024"`）；落盘 `clippy.toml`、`rustfmt.toml`、Stage 0 基础版 **`deny.toml`**（激活 `advisories` + `licenses` 含实跑锁定的 `dnp3 = 1.7.0` 32-bit FNV hash + `sources` + 仅限 Stage 0 已满足的 `[bans]`，**暂不禁止** `actix-*`/`awc`/`libloading`/`prometheus`/`jmespath`/`tokio` 本地 Fork）与 `.config/nextest.toml`。
- [ ] **解除旧 CI 死锁**：在 `refactor/v1` 上线过渡版 `.github/workflows/ci-pr.yml`（先跑 `fmt` + 基础 `clippy` + `cargo deny check` + `nextest` 3 分片 + `check-docs-hygiene.sh` + 根目录 `pnpm --dir ng-gateway-ui test:unit` + `npm_config_registry: https://registry.npmjs.org`），移除旧 `check-build.yml` 强制阻断与 `AR008`/`native_review.rs:488`/`vendor_provenance` 闸门（**暂不删除**待迁移的 `verify/` 与 `verification/` 协议对端源码！）。
- **验收标准**：
  - `cargo deny check`、`cargo machete`、`scripts/check-docs-hygiene.sh`、`cargo nextest run --workspace --profile ci-pr` 全绿通过；
  - 模拟引入非白名单 GPL crate 时 `cargo deny check` 必拦截，而 `dnp3 = 1.7.0` 精准放行；
  - 过渡版 `ci-pr.yml` 热缓存端到端耗时 **≤ 10 分钟**，修改文档时 Rust Job **0 秒跳过**。

### Stage 1（`S1.1`–`S1.3`，M1 Gate）：先提取 7 大协议对端 → 拆除 97% `xtask`/历史垃圾/测量宏与 3 个密码学 Fork
- [ ] **`S1.1` Step A（强制先提取，严禁先删！）**：在删除 `verify/` 与 `verification/` **之前**，提取全部 **7 大真实协议对端 + `VirtualMelsecR`** 源码与锁配方落盘 `tools/test-peers/{Dockerfile,peers.toml,compose.interop.yml,fixtures/}`：
  - `libmodbus`（`modbus_tcp.c` + `verify/peers/modbus.rs`）；`lib60870` / `opendnp3` / `snap7`（`verify/peers/native.rs`）；
  - `libiec61850` + `mbedtls-3.6.0`（`verify/iec61850/build.rs` + **`verification/performance/commissioning-events/reports.c`**）；
  - `open62541`（**`verify/gateway/commissioning/events/build.rs`** + 唯一 C 服务端源码 **`verification/performance/commissioning-events/subscription.c`**）；
  - **补漏第 7 对端 EtherNet/IP**（`ethernet-ip/tests/fixtures/{cip-scalar-reference/,logix-reference/}` + `verify/ethernet_ip/{mod.rs,logix/mod.rs}`）；
  - 三菱 MC `VirtualMelsecR`（**`verification/system/locks/melsec.json`** + **`verify/peers/runtime/melsec.rs`**），并提取 `locks/{opcua,mms,broker}.json` 版本号。
- [ ] **`S1.1` Step B（暂迁 `schema_probe`、归档清旧文档并重写极简 `xtask`）**：将 `schema_probe/mod.rs` 7 组 XML 样本先暂迁入已存在的 **`ng-gateway-protocols/iec61850/tests/schema_smoke.rs`**（待 `S2.9` 创建 `ng-iec61850-lint` 时再整包迁入 `ng-iec61850-lint/tests/schema_smoke.rs`）；打 `archive/pre-v1-legacy-docs` 标签后物理清空 [`docs/archive/`](../../../docs/archive/governance)（含 1.53 MB `governance/`）与旧 `docs/architecture/`（暂留 `native-abi.md` 至 `S4.4`）；物理删除 124.63 MB [`ng-gateway-xtask/verification/results/`](../../../ng-gateway-xtask/verification/results)、剩余 `verification/`、97% `ng-gateway-xtask`（`semantic/`、`src/architecture/`、`src/verify/`、`src/sdk/`、`peers/`、`tests/unit/`、`tests/fixtures/policy/`）与旧 `gateway_bench.rs`；实现第 1.2 节极简 `ng-gateway-xtask`（`build` / `stage-ui` / `openapi export|check` / `package` / `peers` 5 子命令，并在 **Stage 1–4 过渡期保留 `package/version/mod.rs` 与最小打包过渡入口衔接现网 `deploy/*`**）；搭建 L1 `gungraun` 基准目录骨架，并在 `ci-nightly.yml` 先行激活 7 对端镜像构建与基础 `protocol-interop`/`bench-trend`。
- [ ] **`S1.2`（清 53 文件测量宏与解 141 处 `=` 锁死）**：清除 53 个源文件的 `#[cfg(ng_measurement)]` 生产插桩与旧 `.cargo/config.toml` 配置；将根 `Cargo.toml` 141 处非必要 `=` 精确锁松绑为 SemVer 兼容范围（保留 `Cargo.lock` 锁精确快照）。
- [ ] **`S1.3`（删 3 个密码学 Fork）**：删除 `third-party/{aws-lc-rs,pkcs5,scrypt}`，同步补改 `async-opcua-crypto/src/rsa_key.rs:304`、`tests/authentication.rs`、`opcua/trust.rs`、`sfio-rustls-config/Cargo.toml` 双硬路径与 `dnp3/Cargo.toml:141`，升级上游 `aws-lc-rs >= 1.20.0`。
- **验收标准（M1 Gate）**：
  - `tools/test-peers/Dockerfile` 构建并推送 `ghcr.io/shiyuecamus/ng-test-peers:v1` 成功，全部 7 大对端 + `VirtualMelsecR` 健康检查通过；
  - `tokei ng-gateway-xtask` 显示 Rust 代码总量 **≤ 5,000 LOC**（目标 ~4,600 LOC），冷编译耗时 **< 10 秒**；
  - `rg ng_measurement` 结果为 0、`cargo deny check advisories` 0 漏洞、`aws-lc-rs >= 1.20.0` 全仓 `--all-targets` 绿、PR CI **≤ 10 分钟**；
  - 仓内不再存在 `browser-cases*.json`、`resource-contracts*.json`、`native-abi-v*.json`、`ra_ap_*` 依赖或 376 项 libtest 注册表。

### Stage 2–4（`S2.1`–`S4.7`，M2 & M3 Gate）：测试金字塔重构、门禁分步激活与全仓 Rust 2024 收口
- [ ] **Stage 2 (`S2.1`–`S2.9`) 外围 Fork 禁令与新底座测试落地**：
  - 改造全部协议互操作测试为 `interop_*` + `#[ignore]` 标准形态，脱离旧 `prepare-peers` 壳子；拆解 3 个巨型单文件测试（`iec61850/tests/unit/mod.rs`、`core/tests/unit/southward/ingress/mod.rs`、`ethernet-ip/tests/unit/handle/mod.rs`）；
  - 随 `S2.1`→`S2.2`→`S2.5` 依次激活 `deny.toml` 中的 `jmespath` 禁令、`sfio-rustls-config` 本地 patch 禁令（仅豁免 `dnp3` 引用 crates.io `0.4.0`）与 `tokio` Fork 禁令；
  - 随 `S2.6`–`S2.9` 直上 Rust 2024 落位 `types`/`macros`/`spi`/`ng-netd`/`ng-iec61850-lint`，将 `schema_smoke.rs` 从 `iec61850` 移入 `ng-iec61850-lint/tests/schema_smoke.rs`。
- [ ] **Stage 3 (`S3.1`–`S3.5`，M2 Gate) 存储/指标/14 静态驱动门禁激活**：
  - `S3.1` 补齐 SQLite `WAL + FULL` + `sea-orm-migration`（含 `menu id:20` 迁移、删 `EXPECTED_SCHEMA_HASH`、`EXPLAIN QUERY PLAN` 索引回归与 AES-GCM/Argon2id 测试），收窄 `sea-orm`/`sqlx-sqlite` `wrappers = ["ng-gateway-storage"]` 并激活 `sea-orm`/`sqlx-sqlite`/`futures-intrusive` Fork 禁令；
  - `S3.2` 切完 `prometheus-client 0.26.0` 后激活 `deny.toml` 旧版 `prometheus` (`0.14`) 禁令；
  - `S3.3`–`S3.5` 完成 14 内置驱动/插件零 FFI 静态化，且 `S3.4` 切纯 Rust `AF_PACKET` 后**移除全流水线 `libpcap0.8-dev`**。
- [ ] **Stage 4 (`S4.1`–`S4.7`，M3 Gate) 核心/Web/UI 联调、Miri 启动与严格门禁收口**：
  - `S4.1` 落地 0-`unsafe` ARM64 Sound `realtime::seqlock` 后，在 `ci-nightly.yml` 先行激活 `miri-concurrency`（Miri + Loom 0 UB/0 撕裂读）与 L1 SoA 微基准；
  - `S4.4` 建成合并组合根 `ng-gateway-bin` 并物理删除 35k `native` FFI、旧 `core/network` 与 `docs/architecture/native-abi.md`，激活 `deny.toml` 的 `libloading` 禁令、`zbus` (`wrappers = ["ng-netd"]`) 与 `ci-nightly.yml` 的 `feature-matrix`（`--bins gateway,netd,iec61850-lint`）；
  - `S4.5`–`S4.6` 完成 Axum 0.8 + RFC 9457 + `--bin ng-openapi-export` 与 `ng-gateway-ui`（UI-First 合并、接入 `@vben/types/openapi`、删 15k 配额页、重构 **`tests/e2e/gateway.ts`** 去旧 generated 类型/已删表直插并切 `NG_E2E_GATEWAY_BIN`），激活 `deny.toml` 的 `actix-*`/`awc` 禁令、`axum` (`wrappers = ["ng-gateway-web"]`) 与 `ci-pr.yml` 的 `cargo xtask openapi check`；
  - `S4.7` 串行收口解散 `ng-gateway-runtime`/`plugin-runtime`/`triomphe`/`maitake-sync`/`ByteBudget`，全仓剩余 Crate 翻转为 **`edition = "2024"`** + 全量严格 `[workspace.lints]` + `clippy -D warnings` + 激活 `deny.toml` 的 `maitake-sync`/`triomphe`/`once_cell` 全量禁令，并上线极简 `docs/development/testing.md`。
- **验收标准（M2 & M3 Gate）**：
  - `cargo xtask peers up && cargo nextest run --profile interop --run-ignored only` 在无任何 C 编译器的机器上 **≤ 15 分钟**全绿跑完 7 大协议栈 + `VirtualMelsecR` + 3 大 Broker 互操作；
  - `cargo xtask openapi check` 可精准拦截未同步的 Axum 接口/响应结构体修改；
  - Miri + Loom 对 0-`unsafe` `realtime::seqlock` 0 UB、0 内存泄漏通过；全仓精确 32 首方 Crate / 0 `ByteBudget` / 全仓 Rust 2024 + `clippy -D warnings` + `deny` + 端到端业务闭环全绿。

### Stage 5（`S5.1`–`S5.5`）：外部插件 UDS+`memfd` 压测、现代发布流水线与四层性能自动化
- [ ] **`S5.1`–`S5.2`（外部插件 SDK 与 `memfd` 双进程门禁激活）**：落地 `proto/` + 唯一公开包 `ng-gateway-plugin-sdk` + 独立 `release-sdk.yml`（完成 crates.io 首次人工占位与 GitHub Actions OIDC Trusted Publisher 绑定，BSR 绑定 `BUF_TOKEN`），激活 `ci-pr.yml` 的 `proto-and-sdk`（`buf breaking` + `cargo-semver-checks`）与 `deny.toml` 的 `tonic` (`wrappers = ["ng-gateway-core", "ng-gateway-plugin-sdk"]`)；落地 `ExternalGrpcHost` + FD 4 `socketpair` `memfd` 后，在 `ci-nightly.yml` 补齐 `ringbuf::heap_sim` Miri+Loom 检查并激活双进程故障注入压测 `plugin-uds-stress`。
- [ ] **`S5.3`（P1 诊断与抓包验收）**：完成 Support Bundle 红队零泄密测试与 Wire Tap `tshark` 零 Malformed `.pcapng` 解析校验。
- [ ] **`S5.4`（打包分发与现代 `release.yml` 上线）**：改造 [`deploy/docker/gateway.Dockerfile`](../../../deploy/docker/gateway.Dockerfile) 接收命名上下文 `ui-dist` 移除镜像内重复 `pnpm build`，落地 `nfpm` deb/rpm、`/app/secrets` PVC 漏挂 `exit 78` 校验、`golden-sanitize.sh` 与 `verify-empty-root.sh`；上线 `.github/workflows/release.yml` 并删除旧 `.github/workflows/release-publish.yml`、`verify-builtin.sh` 与 Stage 1–4 过渡打包胶水。
- [ ] **`S5.5`（L1–L3 性能自动化与依赖治理）**：全量落地文档 15 四层性能自动化（PR CI 协同 `ci-bench.yml` 接入 L1 `gungraun 0.20.2` `<0.1%` 确定性指令门禁 + L2 `criterion 0.8.2`/`dhat 0.3.3` 零分配硬断言 + L3 重写零侵入 `ng-gateway-bench` S1–S8）与文档 16 主/前端 `renovate.json5`。
- **验收标准**：
  - Miri + Loom 对堆模拟 `ringbuf::heap_sim` 0 UB 通过；双进程故障注入验证恶意篡改 `write_head` / `ftruncate` 被宿主 100% 拦截并自愈；
  - L1 `gungraun` / L2 `dhat` 0 分配 / L3 S1–S8 全绿；`release.yml` 与 `release-sdk.yml` 预发布干跑校验通过。

### Stage 6（`S6.1`，M4 Gate）：全量 Nightly / 28 条 Playwright E2E / 72h 硬件 Soak 收口与 GA 发版
- [ ] **收敛 28 条核心主链路 E2E 并激活全量 Nightly**：梳理 [`ng-gateway-ui/apps/web-antd/tests/e2e/`](../../../ng-gateway-ui/apps/web-antd/tests/e2e) 至第 3.4 节 **28 条核心主链路用例**（删除 `native-cohort-installation.spec.ts`、**`iec61850-nsd.spec.ts`** 与 UC-35 配额测试，整合 `tests/e2e/fixtures/` 至 `compose.interop.yml`，绝不触碰 6 个闲置 Vben 壳体）；全量激活 `ci-nightly.yml`（7 大真实协议对端互操作 + 28 条 `ui-e2e` 注入 `npm_config_registry: https://registry.npmjs.org` + Miri/Loom + `plugin-uds-stress`）并连续观察 7 天稳定性。
- [ ] **硬件 Soak 与 6 个协议薄 Fork 终态收敛**：执行 512MB 低配 RSS ≤ 90MB 压测与 RK3588J-RT 实机 24h/72h $0.70 \times L_{\max}$ Soak；完成 6 个协议薄 Fork 终态清退，全仓仅保留 `deny.toml` 显式带注释白名单豁免的 `third-party/dnp3 = 1.7.0`。
- [ ] **主干合并与双轨 GA 发版**：按 **UI-First** 顺序合并 `refactor/v1` → `main`；以预发布 Tag（`v1.0.0-rc.1`）全链路演练后正式发布 **`v1.0.0`**（`release.yml`）与 **`plugin-sdk-v0.1.0`**（`release-sdk.yml`）。
- **验收标准（M4 Gate）**：
  - Nightly 完整流水线端到端并行耗时 **≤ 45 分钟**，连续 7 次零基础设施抖动误报（Flaky 率 < 1%）；
  - 72h RK3588J-RT 硬件 Soak 零内存泄漏、零崩溃；全仓仅剩 `dnp3` 唯一显式白名单 Fork；
  - 发布单次 Tag 自动产出 Linux `amd64`/`arm64`（DEB+RPM，含 `ng-gateway`/`ng-netd`/`ng-iec61850-lint`）、macOS `arm64`/`amd64` tarball、多架构 Docker 镜像、Helm OCI、CycloneDX SBOM 与 GitHub SLSA Provenance；
  - 在外部干净机器上使用官方 `gh attestation verify ng-gateway_*.deb --repo shiyuecamus/ng-gateway` **验证通过**；
  - 首个正式版发布验证 `ng-gateway-plugin-sdk` 通过 OIDC 无长效密钥成功推送至 crates.io，且 `.proto` 同步到达 BSR。
