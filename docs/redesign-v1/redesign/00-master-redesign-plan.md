# `ng-gateway` 全面架构重构总体蓝图与 7 阶段零返工施工总纲（终版 v4.0 · 终极完整交付版）

> **文档性质**：总架构宪章、全套 **17 份**终极施工设计文档总索引与最优 **7 阶段零返工（Zero-Rework）**施工总指挥书（`Stage 0` → `Stage 6`，**31 个原子 Green-PR 会话**，支持 `git worktree` 2–4 路并行）。
> **质量声明**：全套文档已完成**两轮深度审计（10 维度 + 2 拓展维度 + 3 深潜白皮书）**、**4 路红队二次反审**（100% 闭环修正 **50 项 P0 级真坑 + 25 项 P1 缺陷** 并增补文档 14 打包/容器/产线刷机闭环）、**长效治理闭环**（新增文档 15 四层性能保障与压测体系、文档 16 AI 防腐化文档/规则重构 + 双轨版本迭代 + 四级依赖生命周期），以及 **v4.0 零返工拓扑重排**（从旧版 `Wave 0A–4` 升级为最优 `Stage 0–6` 7 阶段零返工路线图并全套 17 文档 100% 对齐）。全程严格只读，**零修改仓库内任何源码或配置**。

---

## 一、全套交付文档总索引（17 份终极设计 + 5 份红队反审 + 16 份前期审计，共 38 份）

### 1.1 终极整改方案与详细施工设计文档包（`redesign/`，17 份 · 36,400+ 行 · ~2.3 MB）

| 文档编号 | 专项主题 | 文件链接 | 规模 | 核心交付内容（均已吸收红队反审与 v4.0 阶段对齐） |
| :---: | :--- | :--- | :---: | :--- |
| **00** | **总体架构蓝图与 7 阶段零返工施工总纲** | **本文档** ([00-master-redesign-plan.md](00-master-redesign-plan.md)) | 总纲 | 架构约束、32 个基线 Crate 与 S3.3 新增的 CIP 协议库、最优 7 阶段（`Stage 0–6`）31 会话原子 PR 矩阵、AI Agent 并行 SOP、M1–M4 验收门禁与工期表 |
| **01** | **代码质量、Rust 2024 范式与 32-Crate 拓扑** | [01-code-quality-rust2024-and-workspace-design.md](01-code-quality-rust2024-and-workspace-design.md) | ~2,500 行 | 文档 01 的 **32 个首方 Crate** 基线（12 核心含独立 `ng-gateway-macros`，S3.3 另增 CIP）、2026 实证根 `Cargo.toml`（去 `arc-swap/rwlock-strategy`、`tonic 0.14.11+tonic-prost`）、新建 Crate 自 Stage 2 直上 Rust 2024 + 全仓 Stage 4.7 收口翻转 + `resolver="3"`、RPITIT+`ChannelRuntimeHandle`、唯一 `crates.io` 发布规范 |
| **02** | **系统瘦身、`ng-netd`、南向 CRUD 与极简控制/UI** | [02-architecture-simplification-and-netd-design.md](02-architecture-simplification-and-netd-design.md) | ~2,000 行 | 独立 Linux `ng-netd`（Stage 2.8 并行交付，`SO_PEERCRED` PID/exe 三重鉴权 + 非 root ICMP ping）、单步 CRUD + 双缓冲热更新（`ExclusiveResourceRegistry` + 排空控制写帧 + 单连接 PLC 归类 + 零吞错 + `migrate_for_topology`）、极简控制、≤120 行静态 UI、清 53 文件测量宏 |
| **03** | **测试金字塔、极简 `xtask` 与三层现代 CI** | [03-testing-verification-and-ci-redesign.md](03-testing-verification-and-ci-redesign.md) | ~1,950 行 | 双仓 `refactor/v1` + **Stage 0 Day 1 规则/CI 联合解锁 PR (`S0.1`)**、Stage 1.1 先提 **7 大协议对端**至 `tools/test-peers/` 后删源、`xtask` 169k→~4.6k、按 `Stage 0–6` 分阶段激活的 `deny.toml`/`ci-nightly.yml`、子进程 `--bin ng-openapi-export`、根 `test:unit` 与 Miri/双进程边界 |
| **04** | **全链路强类型建模、非法状态消灭与魔法值治理** | [04-strong-typing-and-magic-values-design.md](04-strong-typing-and-magic-values-design.md) | ~3,480 行 | **Stage 2.6 先行落地 `ng-gateway-types`+`macros`** 杜绝后续返工：强类型 ID + 稳定 `Uid`（`ChannelUid`/`AppUid` 等）、完整 **37 组资源 + 48 Scope + 实例级 RBAC 权限模型**、统一 `Patch<T>`、唯一纯串 `EncryptedSecret` + 逻辑 `uid` AAD、仅留死区/间隔（清除违宪预处理）、协议位域 SSOT |
| **05** | **SeaORM 2.0 最佳实践、SQLite WAL+FULL 与独立状态层** | [05-seaorm2-and-sqlite-storage-design.md](05-seaorm2-and-sqlite-storage-design.md) | ~2,410 行 | **Stage 3.1 基于已就位的 `types` 一次性写对**旧 73 表/145 触发器→新 **21 核心表 / 2 轻量保护触发器**完整 `STRICT` DDL（含 `kek_fingerprint`、`uid`、死区列、外部插件列、`control_audit` `phase_mask`/`physical_target`、菜单 `id:20` 迁移）、`WAL+FULL`+`mmap_size=0`+常驻池、`sea-orm-migration`、ThingsBoard `mqtt_checkpoint.bin` 原子快照 |
| **06** | **南北向静态驱动、工业协议修复、IEC 61850 解耦与 gRPC-UDS+memfd 插件** | [06-drivers-protocols-and-grpc-uds-plugin-design.md](06-drivers-protocols-and-grpc-uds-plugin-design.md) | ~4,760 行 | Stage 2.7 `ng-gateway-spi` AFIT+`MonomorphizedDriverRunner<D>`（组合根移回 `bin`）+ 独立 `ng-gateway-macros` + **补全 P2 7 项断链挂点**；Stage 3.3–3.5 三路并行 10+4 静态驱动与协议修复；Stage 2.9 离线 `ng-iec61850-lint`+Stage 3.4 纯 Rust `AF_PACKET`（`protocol=0`+`SKF_AD_*` BPF+VLAN 重插）；Stage 5.1–5.2 双轨 gRPC-UDS+FD4 `socketpair`+`fstat`+原子槽+对称 `SeqCst` `memfd`+Landlock LSM+cgroup v2 叶节点迁移 |
| **07** | **极致性能重构与纯安全原子 `SoA + Per-Slot Seqlock`** | [07-extreme-performance-and-soa-seqlock-design.md](07-extreme-performance-and-soa-seqlock-design.md) | ~2,150 行 | Stage 4.1–4.2 0-`unsafe` ARM64 Sound `AtomicHotSlot`（全 `generation` 避 Rust 2024 `gen`、64 位 `cold_gen`、零触冷列）+ **`migrate_for_topology` 热更新零闪烁继承**、修复 `StripedAppInbox` 丢唤醒、`mmap_size=0`、`OutboxBuffer` 挂点、Stage 5.5 PGO/BOLT+`jemalloc`+真实全链路 `bench` |
| **08** | **安全加固、18 项高危 Bug 根治、AES-256-GCM 加密与 Argon2id** | [08-security-hardening-and-bug-remediation-design.md](08-security-hardening-and-bug-remediation-design.md) | ~2,650 行 | 现网应急可独立拉 `hotfix/0.4.x`、`refactor/v1` 按 Stage 1–5 一次性根治全部 18 项 Bug：唯一 `$enc:v1:aes256gcm:...` + 逻辑 `uid` AAD + `installed_run.kek_fingerprint` + `rotate-key` 全覆盖 7 处密文、**`argon2 0.6.0` 单参 API**（15 位最小密码、512MB 机夹紧并发 2）+ `auth_session` `revocation_epoch`、`.ngpkg` `tar.zst`、Landlock+cgroup v2 修正 |
| **09** | **29 个第三方 Fork 清零收敛 & 自研轮子替换 2026 权威库** | [09-third-party-fork-elimination-and-crate-adoption.md](09-third-party-fork-elimination-and-crate-adoption.md) | ~1,770 行 | 29 个 Fork 的退场与豁免（Stage 1.3 密码学 3 Fork 必改点 → Stage 2 Track A `S2.1–S2.5` Leaf-First 删 10 Fork → Stage 3.1 删 `sea-orm`/`sqlx`/`futures-intrusive` → S3.3 收编 CIP 并删两份 EtherNet/IP Fork → Stage 4.5 删 5 Web Fork → Stage 4.7 解散 `runtime`/`triomphe` → Stage 6 收口 4 个协议薄 Fork，仅留豁免 `dnp3`）、全部 2026 实证版本与修复 API |
| **10** | **准入/配额/计费彻底退役与极简工业生命周期** | [10-admission-quota-retirement-and-lifecycle-design.md](10-admission-quota-retirement-and-lifecycle-design.md) | ~1,430 行 | 40k+ 后端/15k 前端/142 配置键/8 表退役清单、五层正交物理防护（统一 `8978/8979`、3 档硬件预设、75%/90% RSS 软熔断、`Delegate=memory cpu pids` 叶节点自迁移、严禁 `ProtectControlGroups=true`）、Stage 3.2 ~2k 极简生命周期内核 + Stage 4.5–4.7 全量收口清零 |
| **11** | **Axum 0.8 + Hyper 1.x、RFC 9457、OpenAPI 3.1 与 `ng-gateway-ui` 改造** | [11-web-axum-openapi-and-ui-redesign.md](11-web-axum-openapi-and-ui-redesign.md) | ~1,990 行 | **Stage 4.5–4.6 基于终态 `types`/`storage`/`core` 一次性写对**现网 **22 模块全量业务闭环路由**（Excel 9 条/OPC UA 证书/动态日志 14 条/RBAC 4 条/`branding.json`+10MiB Logo/WS）、`(client_ip,username)` 限流+`ListenerScheme`+15 位密码、唯一 **`@vben/types/openapi` (`packages/types/src/generated/openapi.d.ts`)** 破循环依赖、不动 6 个 Vben 壳体 |
| **12** | **【P1 重点】一键脱敏诊断支持包（Support Bundle）与协议环形抓包（Wire Tap）** | [12-support-bundle-and-wire-tap-design.md](12-support-bundle-and-wire-tap-design.md) | ~1,600 行 | Stage 5.3 并行交付：`<4 MiB` `async_zip` 诊断包 + 修复驼峰键/JSON 引号/URL Query/ThingsBoard Token/`ng-netd` 错误清洗/`PathGuard` 禁 `data/state/**` & `signing.key`；`pcap-file 3.0` `write_pcapng_block` + 修复 Kafka `USER1`/串口 `USER2`/`TlsPlain` 强制端口归一化/TCP `seq`+校验和/OPC UA `MSGF` 封壳 + `PluginControl` 统一 `.proto` + WS Ticket 绑定 |
| **13** | **【P2 Roadmap】通用 MQTT v5 + Protobuf / Sparkplug B 3.0、断网续传与 `rskafka`** | [13-roadmap-mqtt5-sparkplug-and-store-forward.md](13-roadmap-mqtt5-sparkplug-and-store-forward.md) | ~1,200 行 | `ng-plugin-mqtt`（MQTT 5.0 + `.proto` + `jaq` + Sparkplug B 3.0）、在线零写盘分段 WAL 断网续传（`#[async_trait] OutboxBuffer` 消除 `E0038`）、纯 Rust `rskafka`（RPITIT `+ Send` `KafkaTransportBackend`）及 16 项本轮（Stage 2.7/3.1/3.2/3.5/4.2/5.3）预留挂点 100% 闭环验证 |
| **14** | **【红队新增】打包分发、Docker/Compose/Helm、产线黄金镜像刷机与降权迁移** | [14-packaging-deployment-and-factory-imaging-design.md](14-packaging-deployment-and-factory-imaging-design.md) | ~2,830 行 | Stage 5.4 并行交付（前置 CLI 契约随 Stage 4.4 就位）：FHS 权限与非 root 双账户矩阵、`nfpm` deb/rpm + `postinstall`/`preremove`（去 `libpcap`/`verify-builtin`/15 `.so`）、**`golden-sanitize.sh` 强清 `master.key` 根治全产线共享密钥漏洞**、Docker/Compose/Helm 持久化 `/app/secrets` 卷与 TLS 自适应 Monitor、Homebrew Formula 与 `--init-empty` CLI 权威契约 |
| **15** | **【治理新增】端到端性能保障体系、四层压测工程与硬件额定认证** | [15-performance-governance-and-benchmarking-design.md](15-performance-governance-and-benchmarking-design.md) | ~1,500 行 | 四层性能金字塔（Stage 1.1 清旧伪压测建骨架 → Stage 4.1 接入 SoA 基准 → Stage 5.5 完整落地 **L1 `gungraun 0.20.2` `<0.1%` 确定性指令门禁** + L2 `criterion 0.8.2`/`dhat 0.3.3` 零分配硬断言 + L3 重写零侵入全链路黑盒 `ng-gateway-bench` S1–S8 + `ci-bench.yml` → Stage 6 L4 RK3588J-RT 24h/72h $0.70 \times L_{\max}$ Soak）、火焰图/`jeprof` 排查 SOP |
| **16** | **【治理新增】AI 时代防腐化规则/文档重构、双轨版本管理与依赖生命周期** | [16-ai-governance-versioning-and-dependency-lifecycle-design.md](16-ai-governance-versioning-and-dependency-lifecycle-design.md) | ~1,310 行 | **Stage 0 Day 1 率先落盘新版 `AGENTS.md`（86 行）、`.agent/rules/ng-gateway.md`（27 行）、`docs/adr/ADR-001..006` 与 `check-docs-hygiene.sh`** 彻底阻断 AI 毒化；4 份子目录微 `AGENTS.md` 随模块就位落盘；主产品 `v1.0.0` vs 独立 `plugin-sdk-vX.Y.Z`（Stage 5.1 `release-plz`+`git-cliff`+`buf breaking`）；Stage 1.2 破除 141 处 `=` 锁死 + Stage 5.5 `renovate.json5` |

### 1.2 红队二次反审档案（`review/`，5 份）
- **红队反审与精修闭环总报告**：[00-red-team-audit-and-remediation-summary.md](../review/00-red-team-audit-and-remediation-summary.md)
- **4 路独立红队原始审计报告**：[审查面 A（2026 API 与底层技术坑）](../review/A-tech-feasibility-and-api-audit.md) · [审查面 B（业务闭环/跨文档/打包）](../review/B-business-closure-and-cross-doc-audit.md) · [审查面 C（编译死锁/Fork/CI/前端）](../review/C-wave-deps-forks-and-ci-audit.md) · [审查面 D（安全红队/cgroup/Landlock/Wire Tap）](../review/D-security-redteam-and-p1-p2-audit.md)

### 1.3 前期 12 维度审计与 3 份深潜白皮书
- **总览与决策**：[audit-master-report.md](../overview/audit-master-report.md) · [architecture-deep-dive-and-decisions.md](../overview/architecture-deep-dive-and-decisions.md)
- **12 份审计报告**：[01](../reports/01-code-quality-and-paradigms.md) · [02](../reports/02-over-engineering.md) · [03](../reports/03-over-testing-verification-and-ci.md) · [04](../reports/04-strong-typing-and-magic-values.md) · [05](../reports/05-seaorm-best-practices.md) · [06](../reports/06-southward-northward-drivers-and-protocols.md) · [07](../reports/07-extreme-performance.md) · [08](../reports/08-potential-risks-and-bugs.md) · [09](../reports/09-third-party-forks.md) · [10](../reports/10-admission-quota-accounting-lifecycle.md) · [11](../reports/11-build-vs-buy-third-party-crates.md) · [12](../reports/12-architecture-extensions-ops-ui-observability.md)
- **3 份深潜专题**：[深潜 01](../deep-dives/01-nsd-cli-and-thingsboard-checkpoint.md) · [深潜 02](../deep-dives/02-crate-topology-and-crates-io-publishing.md) · [深潜 03](../deep-dives/03-grpc-uds-plugin-and-retirement-assessment.md)

---

## 二、全套 17 份设计文档唯一权威契约总宪章（Single Source of Truth）

以下契约已通过跨文档自动化扫描验证在 `redesign/00–16` 中 **100% 字节级一致**：

| 域 | 唯一权威规范（SSOT） | 明确排除项 / 红线 |
|---|---|---|
| **Workspace 与发布** | **33 个首方 Crate**（文档 01 的 32 个基线加 S3.3 新增的 CIP）= **12 核心**（`types`, `macros` [独立 proc-macro], `spi` [含 `northward-codec`/`transport`/`pki`], `plugin-sdk`, `common`, `storage`, `core`, `web`, `bin`, `ng-netd`, `ng-iec61850-lint`, `xtask`）+ **7 协议** + **10 南向** + **4 北向**；Rust 2024 + `resolver="3"`；`opt-level=3` + `panic='unwind'`；统一锁 `parking_lot`/`tokio::sync`/`arc-swap`(禁 `rwlock-strategy`)/`dashmap` | **仅 `ng-gateway-plugin-sdk`（`publish = true`）+ BSR `.proto` 公开发布**；旧 `0.7.0` 四件套保留不 yank 声明弃用；`core` 零具体驱动依赖（14 驱动仅在 `bin` 组合根装配） |
| **2026 实证依赖锁** | `tokio 1.55.1`（精确子特性，禁 `full`/`tracing`）、`axum 0.8.9`、`axum-extra 0.12.7`、`hyper 1.13`、`tower-http 0.7.1`、`utoipa 6.0.0` + `utoipa-axum 0.3.0` + `utoipa-scalar 0.4.0`、`garde 0.23.0`、`governor 0.10.4` + `tower_governor 0.8.0`（`GovernorLayer::new`）、`prometheus-client 0.26.0`、`jaq-core 3.2.0` + `jaq-std 3.0.5` + `jaq-json 2.0.4`、`serde_json 1.0.158`、`url 2.5.9`（S2.1 根锁版本）、`argon2 0.6.0`（单参 `hash_password`）、`tonic 0.14.11` + `tonic-prost 0.14` + `prost 0.14.4`、`pcap-file 3.0.0`（`write_pcapng_block`）、`sea-orm 2.0.4`、`async-opcua 0.20.1`、`async_zip 0.0.19`、`sfio-rustls-config 0.4.3`（S2.2 根锁与 DNP3 独立锁均来自 crates.io，清单声明 `version = "0.4.0"`） | 零 `third-party/` 反向依赖首方 Crate；Stage 4 结束剩 5 个 Fork（Pulsar、3 个 OPC UA 核心包及 `dnp3`），Stage 6 收口后仅留豁免 `third-party/dnp3`（`deny.toml` 显式带注释白名单） |
| **API、契约与前端** | 业务前缀统一 **`/api/v1`**（公开例外 `/metrics`, `/healthz`, `/health/{live,ready}`, `/branding.json`, `/favicon.ico`）；全平台统一端口 **`8978`(HTTP)/`8979`(HTTPS)**，`[web.tls] allow_plaintext_http = false`；**RFC 9457** 废 `X-Gateway-Contract: boot`；`xtask openapi export/check` 经子进程 `--bin ng-openapi-export` 产出至 **`ng-gateway-ui/packages/types/src/generated/openapi.d.ts`**（`@vben/types/openapi` 单向导出破循环依赖）；完整承接现网 **22 模块全部有效业务路由** | **`/metrics` 不移口不加鉴权**；**不动 6 个闲置 Vben 壳体**；**不含 `backup`/`restore`/`audit-logs`/`config_gitops`**；前端单测走根 `pnpm --dir ng-gateway-ui test:unit` |
| **安全与凭证加密** | 唯一 KEK：`/var/lib/ng-gateway/secrets/master.key`（`0600`, `ng-gateway`, 多版本 JSON KeyRing，`O_CREAT\|O_EXCL`）+ `installed_run.kek_fingerprint` 容器防呆；唯一密文 **`$enc:v1:aes256gcm:<kid>:<b64_nonce_12B>:<b64_ct_and_tag>`**；AAD 绑稳定逻辑 `uid`（数组绑业务键如 `username`）；`rotate-key` 覆盖全部 7 处密文；`PUT` 省略或 `"********"` 均保原密文；Argon2id 最小密码 **`15` 位**（512MB 机夹紧并发 2）+ `auth_session` `revocation_epoch`；登录限流 `(client_ip, username)` 双维键；`/probe` 与 Wire Tap 全员严格仅 **`SYSTEM_ADMIN`**；产线 `golden-sanitize.sh` 强清 `master.key` | **OPC UA 无安全端点不强制只读**；**`ng-gateway.service` 严禁 `ProtectControlGroups=true`**；外部插件 `pre_exec` 强制 **Linux Landlock LSM + `close_range`** 且 `ng-netd` 通过 `SO_PEERCRED` 校验 UID+PID+`/proc/<pid>/exe` |
| **存储与状态层** | 永久仅定位 SQLite 嵌入式单机；**`WAL + FULL` + `mmap_size = 0`** + 常驻连接 + `sea-orm-migration`；**21 核心表 / 2 保护触发器**（`point` 含死区/间隔列、`driver`/`plugin` 含外部插件列、`control_audit` 含 `phase_mask`/`physical_target`/`outcome_unknown`/`crash_unknown`、`iec61850_channel_binding` 枚举 `report_source`/`goose_source`、`config_snapshot` 通用多实体结构、`role` 承接 37 资源+48 Scope+实例级 RBAC）；ThingsBoard 独立快照 `mqtt_checkpoint.bin`（`AutoResetCleanSession` 自愈）；南向 **0 `unsafe` ARM64 Sound `SoA + Seqlock`**（`generation`、`64b cold_gen`、`migrate_for_topology` 热更新零闪烁继承） | **不引入 `redb`/`fjall`**；**不纳入 `OutOfRangePolicy`/`BitExtract`**；**高频遥测不默认轻量标量 JSON**；保留 `--init-empty` CLI 幂等初始化契约 |
| **驱动、插件与 P1/P2** | 14 内置静态化 + 4 档 Feature 裁剪 + `#[derive(DriverMetadata)]` + 数值死区/心跳；IEC 61850 XSD+NSD 迁离线 `ng-iec61850-lint`，GOOSE 纯 SCL + 纯 Rust `AF_PACKET`（`protocol=0`+`SKF_AD_*` BPF+VLAN 重插）；外部 `.ngpkg` (`tar.zst`+Ed25519 `strict`/`allow_unsigned`) 双轨 gRPC-UDS + **FD 4 `socketpair` `memfd/SCM_RIGHTS`+`fstat`+`[AtomicU64;8]`+对称 `SeqCst` `eventfd`** + 双策略热升级；**P1**：Support Bundle（修复驼峰/JSON/URL/`ng-netd`/`PathGuard`）+ Wire Tap（`USER1`/`USER2`/`TlsPlain` 强制端口归一化/TCP `seq`+校验和/OPC UA `MSGF`/`PluginControl`）；**P2 预留**：16 项挂点 100% 闭环 | **Stage 0–6 不编码落地 P2**（通用 MQTT v5/Sparkplug B、分段 WAL 断网续传、`rskafka`） |
| **性能保障、AI 治理、版本与依赖** | **四层性能金字塔**：L1 `gungraun 0.20.2` PR 指令数门禁（`+3%` 警告/`+8%` 阻断）+ L2 `criterion`/`dhat`（热路径 0 堆分配）+ L3 重写全链路零侵入 `ng-gateway-bench`（S1–S8）+ L4 硬件 24h/72h Soak；**AI 防腐化**：Stage 0 首日落盘极简 `AGENTS.md`(86 行)+`.agent/rules/`(27 行)+6 篇 `docs/adr/`+`check-docs-hygiene.sh` CI 守卫；**双轨版本**：主产品 `v1.0.0` (`vX.Y.Z`) 与唯一公开 SDK `plugin-sdk-vX.Y.Z`（独立 `release-sdk.yml` + `release-plz` + `git-cliff` + `buf breaking`）；**依赖哲学**：`Cargo.lock`/`pnpm-lock.yaml` 锁快照、`Cargo.toml` 用 SemVer 范围（SDK 0 个 `=`），四级升级 SLA + `renovate.json5`（3 天冷却） | 严禁再向生产代码注入 `#[cfg(ng_measurement)]` 或硬编码测试点名；严禁在无 ADR 评审下新增 `third-party/` Fork 或恢复已退役架构 |

---

## 三、重构前后全量量化靶标对比

| 核心指标 | 重构前（现网 `main`） | 重构后（目标态） | 变化幅度 |
|---|---:|---:|---:|
| **全仓 Rust 总代码量（首方 + 第三方）** | **2,331,900 LOC** | **~290,000–350,000 LOC** *(含豁免 `dnp3` 51.8k)* | **↓ 85%–88%** |
| **第三方 Fork 目录 / 反向依赖首方数** | **29 个（142.9 万行）/ 11 个** | **Stage 3 末 11 个 → Stage 4 末 5 个 → Stage 6 末 1 个** *(仅 `dnp3`)* **/ 0 个** | **↓ 96.6% / ↓ 100%** |
| **Workspace 总成员 / 核心 Crate 数** | **62 成员（52 首方 / 32 核心）** | **33 首方（12 核心 + 21 叶子，含 CIP）** | **↓ 47% / ↓ 62.5%** |
| **主干串行编译关键路径** | **10 跳 / 238.7k LOC** | **4–5 跳 / ~65k LOC** | **↓ 73%** |
| **`ng-gateway-xtask` & 验证资产** | **169,406 LOC + 132.2 MB** | **~4,600 LOC + <1 MB** | **↓ 97.3%** |
| **SQLite 表 / 触发器 / 手写 SQL 占比** | **73 表 / 145 触发器 / 64.3%** | **21 核心表 / 2 保护触发器 / <2%** | **↓ 71% / ↓ 98.6% / ↓ 97%** |
| **进程内 Tokio Runtime / 运行权限** | **15 套（单核瓶颈）/ `User=root`** | **1 套（全核共享）/ `User=ng-gateway`** | **↓ 93% / 零 root 暴露** |
| **配额配置键 / 前端配额代码** | **154 键 / 15,202 LOC** | **≤12 运维硬限 / ~800 LOC 只读水位页** | **↓ 92% / ↓ 95%** |
| **PR CI 反馈耗时** | **~300 分钟（5 小时）** | **5–10 分钟** | **↓ 97%** |
| **南向单点写放大 / 100k pts/s 端到端** | **~900× / 伪测长 + 单核 + 1–8ms 睡等** | **1×（0 分配）/ 吞吐 ↑ 5–10×，p99 ↓ 1–2 数量级** | **数量级跃升** |

---

## 四、最优 7 阶段零返工落地路线图（`Stage 0` → `Stage 6`，31 个原子 Green-PR 会话）

### 4.1 为什么从旧版 `Wave 0A–4` 升级为 `Stage 0–6` 零返工拓扑？（3 项核心结构优化）

旧版 `Wave 0A–4` 虽然解决了 Cargo/CI 死锁，但在实际 AI Agent + 工程师落地时仍存在 3 处结构性返工点。v4.0 路线图将其彻底消除：

1. **优化 1：AI 规则立宪前置至 Stage 0（Day 1）+ 生产应急剥离为可选 `hotfix/0.4.x`**
   - **根因**：旧规划将新版 `AGENTS.md` / `docs/adr/` 放进较后波次，导致前置会话仍会被旧 `AGENTS.md` 与 `.agent/rules/` 毒化；同时在重构分支中修补旧 Actix `/probe`、旧 `core/network` 与旧 `QuotaAlarmMonitor` 纯属给即将删除的代码做无用功。
   - **v4.0 方案**：**Stage 0 (`S0.1`，Day 1)** 首件事即落盘新版 `AGENTS.md`（86L）、`.agent/rules/ng-gateway.md`（27L）、`docs/adr/ADR-001..006`、`check-docs-hygiene.sh` 与过渡 CI/deny/nextest + `resolver="3"` + `panic='unwind'`；若现网 `0.4.x` 站点需立刻止血，从 `main` 独立拉出可选 **`hotfix/0.4.x`**，绝不污染 `refactor/v1`。
2. **优化 2：L0/L1 新地基（`types` + `macros` + `spi`）前置至 Stage 2，早于 SeaORM 2.0 与 Axum 0.8**
   - **根因**：若在旧类型模型下先写 SeaORM 2.0（21 张表）和 Axum 0.8（22 模块路由 + OpenAPI + UI），随后落位强类型 ID/`Uid`/`Patch<T>`/RBAC 时必须将存储、Web、OpenAPI、UI **全部返工重写第二遍**。
   - **v4.0 方案**：**Stage 2** 双轨并行 —— Track A 按 Leaf-First 逐一拔除外围 Fork（`S2.1`–`S2.5`），Track B 同步建成终态 **`ng-gateway-types` + `ng-gateway-macros` + `ng-gateway-spi`**（直接含 P2 预留挂点）及独立进程 **`ng-netd`**、**`ng-iec61850-lint`**（`S2.6`–`S2.9`）。于是 **Stage 3 (`S3.1`)** 一次性写对 `ng-gateway-storage`（SeaORM 2.0 + 21 表 + AES-GCM + Argon2id），**Stage 4 (`S4.5–S4.6`)** 一次性写对 Axum 0.8 + OpenAPI 3.1 + `ng-gateway-ui`，实现真正的 **Write Once, Zero Rework**。
3. **优化 3：全仓 `edition = "2024"` 翻转后置至 Stage 4.7（待 15 万+行死代码物理删除之后）**
   - **根因**：Rust 1.99.1 在 `resolver = "3"` 下原生支持单 Workspace 混编 `edition = "2021"` 与 `"2024"`。过早对全仓旧代码执行 Rust 2024 迁移，相当于耗费数天去修复即将被删除的 `ByteBudget`、Actix、35k FFI 与 `core/network` 中的 RPIT/unsafe/gen 语法报错。
   - **v4.0 方案**：Stage 2 起**所有新建或重写 Crate 直接采用 `edition = "2024"`**；老代码保持 `2021` 直至 Stage 4 彻底删光废弃模块后，在 **Stage 4.7 (`S4.7`)** 一次性完成全仓剩余 Crate 的 `edition = "2024"` 翻转与严格 `[workspace.lints]` 收口，节省约 70% 无效迁移工时。

> [!CAUTION]
> **三条零死锁施工铁律（任何会话不可违反）**：
> 1. **必须先提 7 大协议对端再删源**（`S1.1` 先提取 EtherNet/IP、`open62541` `subscription.c`、`VirtualMelsecR`、`libiec61850`+`mbedtls` 至 `tools/test-peers/` 再删 `verify/`/`verification/`）；
> 2. **必须 Leaf-First 拔光 19 个外部 Fork 的反向依赖**（`S1.3` → `S2.1–S2.5` → `S3.1` → `S4.5`），**最后在 `S4.7` 才解散 `ng-gateway-runtime` 与 `triomphe`**；
> 3. **双仓改动严格执行 UI-First 合并铁律**（先合并 `ng-gateway-ui` `refactor/v1` 再更新主仓 Submodule gitlink，严禁悬空 commit）。

### 4.2 7 阶段并行拓扑与 4 大 Go/No-Go 里程碑（M1–M4）

> **Stage 1 按 `S1.1 → S1.2 → S1.3` 串行推进。** S1.2 以 S1.1 合入后的 `d9b60e82` 为基线。40 个文件按条件编译命中统计，22 个文件按整文件删除统计，两者有重叠。根清单启用 `unexpected_cfgs = "deny"`，仅保留带 `PIN-REASON` 的 `dnp3 = "=1.7.0"`，`Cargo.lock` 字节不变。

```mermaid
flowchart TB
    S0["Stage 0 · 规则立宪与分支建制 (Day 1 · 1 串行)<br/>S0.1: 双仓 refactor/v1 + 新 AGENTS.md/ADR/hygiene + 过渡 CI/deny/nextest + resolver=3 + panic=unwind<br/>(可选独立支线 hotfix/0.4.x 承接现网应急)"]

    S0 --> S11["Stage 1 · S1.1<br/>提取并核验 8 项对端，清理旧验证工具和文档"]
    S11 --> S12["S1.2 · 已验收<br/>清零 40 个文件中的测量条件编译，删除 22 个文件<br/>保留 6 个生产模块，放宽 126 处精确锁中的 125 处"]
    S12 --> S13["S1.3<br/>清退 aws-lc-rs、pkcs5、scrypt，更新 OPC UA 和 DNP3 调用"]
    S13 --> M1{{"M1 Gate<br/>CI<=10m / 7 对端可构建 / 0 测量宏"}}

    M1 --> S2A["Stage 2 Track A · 外围 Fork 串行清退<br/>S2.1 jaq-core 3.2.0 -> S2.2 dnp3/sfio 0.4.3 -> S2.3 Pulsar 与 EtherNet/IP 审计整改（待复审）<br/>-> S2.4 async-opcua 0.20 (删 7 Fork) -> S2.5 tokio 1.55"]
    M1 --> S2B1["Stage 2 Track B1 (并行 · 直上 2024)<br/>S2.6 types + macros<br/>-> S2.7 spi (含 P2 挂点)"]
    M1 --> S2B2["Stage 2 Track B2 (并行 · 直上 2024)<br/>S2.8 独立 Linux ng-netd"]
    M1 --> S2B3["Stage 2 Track B3 (并行 · 直上 2024)<br/>S2.9 离线 CLI ng-iec61850-lint"]

    S2A --> S3Sync["Stage 3 汇合入口"]
    S2B1 --> S3Sync
    S2B2 --> S3Sync
    S2B3 --> S3Sync

    S3Sync --> S31["S3.1 存储一次性写对<br/>SeaORM 2.0(21表/2触发器)+WAL+FULL<br/>+AES-GCM+Argon2id + 删 sea-orm/sqlx/intrusive"]
    S3Sync --> S32["S3.2 底座与快照<br/>common(prometheus-client 0.26 + ~2k 生命周期 + RSS 熔断)<br/>+ ThingsBoard mqtt_checkpoint.bin"]
    S3Sync --> S33["S3.3 南向驱动组 1<br/>Modbus/S7/MC/EIP/DNP3 静态化+宏<br/>收编 ng-gateway-protocols/cip，删除两份 EtherNet/IP Fork"]
    S3Sync --> S34["S3.4 南向驱动组 2<br/>IEC61850(AF_PACKET)/104/OPCUA/645/188"]
    S32 --> S35["S3.5 北向 4 插件<br/>TB/Kafka/Pulsar/OPCUA-Srv 静态化"]

    S31 --> M2{{"M2 Gate<br/>21 表+EXPLAIN+加密绿 / 14 驱动零 FFI 静态编过"}}
    S33 --> M2
    S34 --> M2
    S35 --> M2

    M2 --> S4A["Stage 4 Track A (并行)<br/>S4.1 0-unsafe SoA+Seqlock+migrate+死区<br/>-> S4.2 分片 Forwarder+Inbox+LatestDelivery"]
    M2 --> S4B["Stage 4 Track B (并行)<br/>S4.3 core(CRUD+双缓冲+极简控制+netd)<br/>-> S4.4 bin 组合根(4 档裁剪)+删 35k FFI/旧 network"]
    M2 --> S4C["Stage 4 Track C (接 S4.3)<br/>S4.5 Web Axum 0.8+22模块+OpenAPI+删 5 Web Fork<br/>-> S4.6 UI 同步(@vben/types/openapi+删 15k 配额)"]

    S4A --> S47["S4.7 串行收口<br/>解散 runtime/plugin-runtime/triomphe/ByteBudget<br/>全仓翻转 edition=2024 + 严格 lints + 全量 deny.toml"]
    S4B --> S47
    S4C --> S47

    S47 --> M3{{"M3 Gate · 全业务端到端主干可用!<br/>33 Crate（含 CIP）/ 1 Runtime / 0 ByteBudget / 前后端契约全绿"}}

    M3 --> S5A["Stage 5 Track A (并行)<br/>S5.1 proto+plugin-sdk+release-sdk<br/>-> S5.2 ExternalGrpcHost+FD4 memfd+Landlock+cgroup"]
    M3 --> S5B["Stage 5 Track B (并行)<br/>S5.3 P1 Support Bundle + Wire Tap + UI"]
    M3 --> S5C["Stage 5 Track C (并行)<br/>S5.4 Doc14 打包/Docker/Helm/golden-sanitize<br/>S5.5 Doc15 L1-L3 压测+ci-bench+renovate"]

    S5A --> S6["Stage 6 · 联验、72h 硬件 Soak 与发版 (S6.1)<br/>7 大对端 Nightly + 28 条 E2E + 512MB/RK3588J Soak + 协议薄 Fork 收口<br/>-> 合并 main + v1.0.0 & plugin-sdk-v0.1.0 正式发布"]
    S5B --> S6
    S5C --> S6
    S6 --> M4{{"M4 Gate · GA 签收发版"}}
```

### 4.3 全部 31 个原子 Green-PR 会话执行总矩阵（`S0.1` – `S6.1`）

> 每个会话均严格设计为 **1 个独立可编译、可过单测、可独立合入 `refactor/v1` 的 Green PR**（常规改动 5–25 文件 / 800–2,500 净 LOC）。

| 会话 | 所属阶段 | 并行轨道 | 精准交付范围与关键防踩坑动作 | 主责文档 | 前置依赖 | 刚性 Exit Gate |
| :---: | :---: | :---: | :--- | :---: | :---: | :--- |
| **`S0.1`** | **Stage 0**<br/>*(Day 1)* | 串行 | 双仓建 `refactor/v1`；落盘新版 `AGENTS.md`(86L)、`.agent/rules/ng-gateway.md`(27L)、`docs/adr/ADR-001..006`、`scripts/check-docs-hygiene.sh`、`.github/commit-convention.md`、`.github/contributing.md`；上线过渡 `ci-pr.yml` + 阶段 0 `deny.toml`（显式白名单 `dnp3`，暂不禁 `actix`/`libloading`）+ `nextest.toml`；根 `Cargo.toml` 切 `resolver="3"` + `panic="unwind"`。*(现网应急另拉可选 `hotfix/0.4.x`)* | [03](03-testing-verification-and-ci-redesign.md) · [16](16-ai-governance-versioning-and-dependency-lifecycle-design.md) | 无 | `ci-pr.yml` 基础检查 + `check-docs-hygiene.sh` ≤10 分钟全绿 |
| **`S1.1`** | **Stage 1**<br/>*(2–3 天)* | 串行 | **先提取并核验 8 项对端。** Modbus、IEC 104、IEC 61850、OPC UA、DNP3、S7、EtherNet/IP 七个协议族与三菱 MC（`VirtualMelsecR`）共用 [`tools/test-peers/`](../../../tools/test-peers/README.md) 的本机与 Compose 构建配方。4 组 SCL 和 3 组 NSD 正反样本暂迁 [`ng-proto-iec61850/tests/schema_smoke.rs`](../../../ng-gateway-protocols/iec61850/tests/schema_smoke.rs)，S2.9 再迁入 `ng-iec61850-lint`。<br/>**归档后清理。** 给 `main` 创建附注标签 `archive/pre-v1-legacy-docs`。将标签未覆盖的 `docs/archive/` 98 个文件和 `verification/results/` 154 个文件共 252 个未跟踪本地文件在仓外私有目录归档，独立试恢复并逐文件核对 SHA-256 后再删除。清理旧文档，架构文档暂留 `native-abi.md` 至 S4.4。<br/>**精简工程工具。** 移除旧验证体系和伪压测。保留 `build`、`stage-ui`、`openapi`、`package`、`peers`，六处发版校验迁至 `stage-ui --check`，保留最小打包过渡至 S5.4。集成测试辅助程序迁入 [`tests/support/examples/`](../../../tests/support/examples/)，测试指南迁至 [`docs/development/testing.md`](../../../docs/development/testing.md)。 | [03](03-testing-verification-and-ci-redesign.md) · [15](15-performance-governance-and-benchmarking-design.md) · [16](16-ai-governance-versioning-and-dependency-lifecycle-design.md) | `S0.1` | 8 项对端本机与 Compose 构建通过，252 个文件恢复校验通过，旧归档和验证目录清零。文档守卫、`xtask` 库测试和独立 `schema_smoke` 均纳入 PR CI 并通过。 |
| **`S1.2`** | **Stage 1** | 串行 | **S1.2 已验收。** 清零 40 个首方 Rust 文件中的 214 处 `ng_measurement` 条件编译，删除 22 个测量相关文件（17 个专用源文件、5 个测试文件），保留 6 个真实生产模块及业务断言。根清单收紧为 `unexpected_cfgs = "deny"`。<br/>根与首方成员清单实测 126 处精确锁，125 处已放宽为 SemVer 兼容范围，仅保留带 `PIN-REASON` 的 `dnp3 = "=1.7.0"`。 | [02](02-architecture-simplification-and-netd-design.md) · [15](15-performance-governance-and-benchmarking-design.md) · [16](16-ai-governance-versioning-and-dependency-lifecycle-design.md) | `S1.1` | 首方生产与测试源码中测量插桩及硬编码点名零命中，`Cargo.lock` 字节不变。全工作区 `cargo check --workspace --locked --all-targets` 通过，SARIF 的 wildcard 和 workspace-duplicate 零新增。 |
| **`S1.3`** | **Stage 1** | 串行 | 清退 `third-party/{aws-lc-rs,pkcs5,scrypt}`。使用 crates.io 的 `aws-lc-rs 1.20.0`、`aws-lc-sys 0.48.0`、`pkcs5 0.7.1` 和 `scrypt 0.11.0`。保留 OPC UA 旧策略解析，拒用 `Basic128Rsa15`、`Basic256` 及不足 2048 位的 RSA 密钥。更新 `rand` 至 `0.8.8` 和 `0.9.5`，保留 `0.10.3`。统一 `calamine 0.41.0`，锁定 `zip 9.1.3`。移除 `RUSTSEC-2026-0097` 和 `RUSTSEC-2026-0628` 豁免。 | [08](08-security-hardening-and-bug-remediation-design.md) · [09](09-third-party-fork-elimination-and-crate-adoption.md) | `S1.2` | 根、DNP3、sfio、Actix HTTP 四份锁与各自目录的 `cargo metadata` 来源一致，全工作区 `--all-targets`、OPC UA、DNP3、Excel 和 ZIP 回归通过。完整 M1 另需七个对端人工抽检和 PR CI ≤10 分钟。 |
| **`S2.1`** | **Stage 2**<br/>*(4–6 天)* | Track A<br/>*(串行链)* | **S2.1 已完成本地验收。** 已清退 `third-party/jmespath`，`ng-gateway-northward-codec` 原位迁至 `jaq-core 3.2.0`、`jaq-std 3.0.5`、`jaq-json 2.0.4`。上下行强制 `exprDialect` 为 `jq_v1`，每条规则只产出一个 JSON 值，整次事件共享默认 50 ms 的协作式超时。根锁升级至 `serde_json 1.0.158`、`url 2.5.9`。已启用 `jmespath` 禁令，移除 `RUSTSEC-2026-0592`、`RUSTSEC-2026-0649`、`RUSTSEC-2026-0650`、`RUSTSEC-2026-0659` 豁免。 | [06](06-drivers-protocols-and-grpc-uds-plugin-design.md) · [09](09-third-party-fork-elimination-and-crate-adoption.md) | `S1.3` | 格式、全工作区全目标编译、Clippy、`cargo deny --locked check` 和文档检查通过。相对 `e1b77176`，SARIF 的 `b:wildcard` 与 `b:workspace-duplicate` 均零新增。codec、Kafka、Pulsar、bench 与 SDK 五包完整 nextest 共 424 项通过、6 项跳过。Core 两个真实 broker 用例已编译并列入测试清单，未连接 broker 执行。 |
| **`S2.2`** | **Stage 2** | Track A | **S2.2 已完成方案 B 去耦。** 已删除本地 sfio Fork。`ng-driver-dnp3` 用 `ng-gateway-pki` 严格校验 PEM，显式选择 AWS-LC，向 `dnp3` 注入 `rustls::ClientConfig`。原生文件接口遵循 crates.io `sfio-rustls-config 0.4.3` 语义，生产驱动不调用。 | [09](09-third-party-fork-elimination-and-crate-adoption.md) | `S2.1` | DNP3 独立依赖树无首方包。仅 `dnp3` 直接依赖 sfio。驱动回归覆盖密钥准入、SAN 校验、强制双向认证和连接资源释放。 |
| **`S2.3`** | **Stage 2** | Track A | **S2.3 审计整改待复审。** 从 crates.io `pulsar 6.9.1` 重建，保留六项协议补丁，生产逻辑差异实测 595 行，预算 600 行。移除 UC-11 计费与八项配置。EtherNet/IP 删除五处跨边界估算，计入批读状态并复用混合别名的二进制载荷。两个连接器仍使用 `ng-gateway-sdk 0.7.0`。 | [09](09-third-party-fork-elimination-and-crate-adoption.md) · [补丁台账](../../../third-party/PATCH_MANIFEST.toml) | `S2.2` | 三个协议包均无首方依赖。验证精确主题、帧和解压上限、断线回执、V14 认证、整批确认及 CIP 读写向量。 |
| **`S2.4`** | **Stage 2** | Track A | OPC UA 升 `async-opcua 0.20.1`，一次删 7 个 OPC UA 外围 Fork，3 核心薄 Fork 剥离 `ByteBudget`；同步修单坏点降级与无安全端点非强制只读 | [06](06-drivers-protocols-and-grpc-uds-plugin-design.md) · [09](09-third-party-fork-elimination-and-crate-adoption.md) | `S2.3` | 7 个外围 OPC UA Fork 物理清零；客户端/服务端单测全绿 |
| **`S2.5`** | **Stage 2** | Track A | 撤 `third-party/tokio`，切上游 `tokio 1.55.1`（精确子特性，严禁 `full`/`tracing`） | [01](01-code-quality-rust2024-and-workspace-design.md) · [09](09-third-party-fork-elimination-and-crate-adoption.md) | `S2.4` | 全工作区使用 crates.io `tokio 1.55.1` 编过且单测全绿 |
| **`S2.6`** | **Stage 2** | Track B1<br/>*(并行)* | **直上 Rust 2024** 新建 `ng-gateway-types`（强类型 ID/逻辑 `Uid`/`Patch<T>`/完整 37 资源+48 Scope+实例级 RBAC/统一错误/死区与心跳/唯一纯串 `EncryptedSecret`）+ 独立 `ng-gateway-macros`（`#[derive(DriverMetadata)]`+位域宏） | [01](01-code-quality-rust2024-and-workspace-design.md) · [04](04-strong-typing-and-magic-values-design.md) | `S1.3` | `types`+`macros` 零 `unwrap` 编过；`trybuild` 宏与强类型反序列化单测全绿 |
| **`S2.7`** | **Stage 2** | Track B1 | **直上 Rust 2024** 新建 `ng-gateway-spi`（AFIT+`MonomorphizedDriverRunner<D>`、可选 `northward-codec`/`transport`/`pki` features、**100% 预留文档 13 全部 P2 SPI 挂点**：`DeliveryMeta`/`is_replay`/`ReplyEnvelope`/`#[async_trait] OutboxBuffer`/`DeliveryPolicyMode`/`UplinkEncoder`/`NorthwardInitContext`/`KafkaTransportBackend`） | [01](01-code-quality-rust2024-and-workspace-design.md) · [06](06-drivers-protocols-and-grpc-uds-plugin-design.md) · [13](13-roadmap-mqtt5-sparkplug-and-store-forward.md) | `S2.6` | `spi` 独立编过且各 feature 组合 `cargo hack check` 全绿 |
| **`S2.8`** | **Stage 2** | Track B2<br/>*(并行)* | **直上 Rust 2024** 独立新建 Linux 伴生守护进程 `ng-netd`（~2–2.5k LOC，`/run/ng-netd/api.sock`、`SO_PEERCRED` UID+PID+`/proc/<pid>/exe` 三重鉴权、非 root ICMP ping、修 AP `\r\n` 注入与 `net-debug` 三重 SSRF、彻底零 macOS/零字节记账）；同步升全仓 `zbus >= 6.12.0` 并从 `deny.toml` 销账 `RUSTSEC-2026-0724/0740/0752` | [02](02-architecture-simplification-and-netd-design.md) · [08](08-security-hardening-and-bug-remediation-design.md) | `S1.3` | `ng-netd` 鉴权正反例/SSRF/AP 注入拦截与协议单测全绿；`deny.toml` 销账 3 条 `zbus` RustSec |
| **`S2.9`** | **Stage 2** | Track B3<br/>*(并行)* | **直上 Rust 2024** 独立新建离线 CLI `ng-iec61850-lint`，完整迁入 `ng-gateway-xsd`（764 KiB SCL XSD）与 11.5k NSD 编译器 | [06](06-drivers-protocols-and-grpc-uds-plugin-design.md) | `S1.3` | 离线校验真实 `.icd/.scd/.cid` 样件正反例通过 |
| **`S3.1`** | **Stage 3**<br/>*(5–7 天)* | Track A<br/>*(并行)* | **一次性写对** `ng-gateway-storage`（`2024`、`sea-orm 2.0.4` + `sea-orm-migration 2.0.4`、合并 `repository` 消灭 6.2k 旁路读与 8 配额表）：21 核心 `STRICT` 表/2 保护触发器、`WAL+FULL`+`mmap_size=0`+常驻池、`max_page_count`；AES-256-GCM `$enc:v1:aes256gcm:...`+逻辑 `uid` AAD+`master.key`(`0600`)+`kek_fingerprint`+7 处 `rotate-key`；`argon2 0.6.0` 单参 API（15 位/512MB 并发 2）+`revocation_epoch`；**删 `third-party/{sea-orm,sqlx-sqlite,futures-intrusive}`**；落盘 `crates/ng-gateway-storage/AGENTS.md` | [05](05-seaorm2-and-sqlite-storage-design.md) · [08](08-security-hardening-and-bug-remediation-design.md) · [09](09-third-party-fork-elimination-and-crate-adoption.md) | `S2.5`, `S2.6` | 21 表迁移+全量 `EXPLAIN QUERY PLAN` 零意外全表扫+AES-GCM 7 处轮换+Argon2id 单测全绿；3 数据库 Fork 归零 |
| **`S3.2`** | **Stage 3** | Track B<br/>*(并行)* | 重构 `ng-gateway-common`（`2024`）：`prometheus-client 0.26.0` 替 `prometheus 0.14`、~2k 极简工业生命周期、75%/90% 真实 RSS 软熔断、3 档硬件预设、统一 `8978/8979` & `allow_plaintext_http=false` 配置模型；落地 ThingsBoard 独立原子二进制快照 `mqtt_checkpoint.bin`（`AutoResetCleanSession`） | [05](05-seaorm2-and-sqlite-storage-design.md) · [10](10-admission-quota-retirement-and-lifecycle-design.md) | `S2.5`, `S2.6` | `common` 与 `mqtt_checkpoint.bin` 断电损坏自愈单测全绿 |
| **`S3.3`** | **Stage 3** | Track C<br/>*(并行)* | 静态化南向驱动组 1（Modbus 修 `8N1`/`CDAB` & RS-485 共享总线隔离、S7、MC、EtherNet/IP、DNP3）至 `ng-gateway-spi` + `#[derive(DriverMetadata)]`（删手写 `metadata.rs`）+ 死区/心跳。EtherNet/IP 同步收编为纯 Sans-IO `ng-gateway-protocols/cip`，删除 `rust-ethernet-ip` 与 `rust-ethernet-ip-protocol` 两份 Fork。 | [06](06-drivers-protocols-and-grpc-uds-plugin-design.md) | `S2.5`, `S2.7` | 5 驱动静态编译与协议单测全绿，0 手写 `metadata.rs`，CIP 向量通过且两份 Fork 及其 patch 均已删除 |
| **`S3.4`** | **Stage 3** | Track D<br/>*(并行)* | 静态化南向驱动组 2（IEC 61850 去运行时 XSD/NSD 与启动 18 次自 fork 探针 + 纯 SCL GOOSE + 纯 Rust `AF_PACKET` `protocol=0`+`SKF_AD_*` BPF+VLAN 重插；IEC 104；OPC UA；DL/T 645；CJT 188）至 `ng-gateway-spi` + `#[derive(DriverMetadata)]` | [06](06-drivers-protocols-and-grpc-uds-plugin-design.md) | `S2.5`, `S2.7`, `S2.9` | 5 驱动静态编过；无 `.nsd` 纯 Rust `AF_PACKET` GOOSE 测试通过；0 `libpcap` 依赖 |
| **`S3.5`** | **Stage 3** | Track B | 静态化 4 内置北向插件（ThingsBoard 接 `mqtt_checkpoint.bin`、Kafka 预留 `KafkaTransportBackend`、Pulsar、OPC UA Server）至 `ng-gateway-spi` + `#[derive(DriverMetadata)]` + 保留完整语义载荷 | [06](06-drivers-protocols-and-grpc-uds-plugin-design.md) · [13](13-roadmap-mqtt5-sparkplug-and-store-forward.md) | `S2.7`, `S3.2` | **M2 Gate**：14 驱动/插件 100% 静态化无 C FFI；存储与加密底座全绿 |
| **`S4.1`** | **Stage 4**<br/>*(5–7 天)* | Track A<br/>*(并行)* | 落地 0-`unsafe` ARM64 Sound `SoA + Per-Slot Seqlock`（`generation`/`64b cold_gen`/零触冷列）+ `ChannelSoaStore::migrate_for_topology` 热更新零闪烁继承 + 统一死区/心跳过滤 | [07](07-extreme-performance-and-soa-seqlock-design.md) | `S3.2` | `cargo miri test` + `loom` 并发模型检查 0 UB/0 撕裂读；L1 SoA 微基准入库 |
| **`S4.2`** | **Stage 4** | Track A | 落地分片并行 `Forwarder` + 修复丢唤醒后的 `StripedAppInbox` + 无锁分片 `LatestDelivery`（含 P2 `OutboxBuffer` 挂点与 `is_replay` 传递） | [07](07-extreme-performance-and-soa-seqlock-design.md) · [13](13-roadmap-mqtt5-sparkplug-and-store-forward.md) | `S4.1` | 100k pts/s 内存压测无丢唤醒、热路径 0 堆分配 |
| **`S4.3`** | **Stage 4** | Track B<br/>*(并行)* | 重构 `ng-gateway-core`（零具体驱动依赖！）：单步原子 CRUD + 双缓冲热更新（`ExclusiveResourceRegistry` + 排空写帧 + 单连接 PLC 归类 + 零吞错 + `migrate_for_topology`）、极简控制（砍事后窗口核验与反馈守护）、纯内存 Commissioning 工作台（废 `retained_driver_fields`）、接入 `ng-netd` UDS 客户端 | [02](02-architecture-simplification-and-netd-design.md) · [07](07-extreme-performance-and-soa-seqlock-design.md) | `S2.8`, `S3.1`, `S4.2` | 激活失败自动保旧通道回滚单测绿；0 具体驱动依赖；0 `retained_driver_fields` |
| **`S4.4`** | **Stage 4** | Track B | 建成合并组合根 `ng-gateway-bin`（合并 `app`+`bin`，4 档 Feature 裁剪静态装配 14 驱动、`--init-empty` 幂等初始化、`rotate-key` CLI、cgroup v2 `host/` 叶节点自迁移）；**物理删除** 35k `native` FFI、旧 `core/network`、旧 `commissioning` 与 `docs/architecture/native-abi.md` | [01](01-code-quality-rust2024-and-workspace-design.md) · [02](02-architecture-simplification-and-netd-design.md) · [14](14-packaging-deployment-and-factory-imaging-design.md) | `S3.3–3.5`, `S4.3` | 4 档 Feature 矩阵均可独立编译；单一 Tokio Runtime；`--init-empty` 幂等通过 |
| **`S4.5`** | **Stage 4** | Track C | **一次性写对** `ng-gateway-web`（`axum 0.8.9`+`hyper 1.13`+`tower-http 0.7.1`+`garde 0.23.0`+`tower_governor 0.8.0`/`governor 0.10.4` `(client_ip,username)` 限流+`utoipa 6.0.0`/`utoipa-axum 0.3.0`/`utoipa-scalar 0.4.0`）：`/api/v1` + 22 模块全量业务路由（Excel 9 条归 `web`/OPC UA 证书/动态日志 14 条/RBAC 4 条/`branding.json`+10MiB Logo/只读资源水位/免鉴权 `/metrics`）+ RFC 9457（废 `X-Gateway-Contract: boot`）+ `--bin ng-openapi-export`；**删 5 Web Fork 与 3 空壳 Crate**；落盘 `crates/ng-gateway-web/AGENTS.md` | [09](09-third-party-fork-elimination-and-crate-adoption.md) · [11](11-web-axum-openapi-and-ui-redesign.md) | `S3.1`, `S4.3` | 22 模块集成测试+RFC 9457+`(ip,user)` 限流+`/probe` `SYSTEM_ADMIN` 测试全绿；5 Web Fork 归零 |
| **`S4.6`** | **Stage 4** | Track C | 同步改造 `ng-gateway-ui`（**UI-First 合并**）：接入 `@vben/types/openapi` (`packages/types/src/generated/openapi.d.ts`)、适配 RFC 9457/`8978/8979`/单步 CRUD/`"********"` 凭证哨兵/15 位密码；删 15,202 行 UC-35 配额页收敛为单页只读「系统健康与资源水位」；**不动 6 个闲置 Vben 壳体**；落盘 `ng-gateway-ui/AGENTS.md` | [10](10-admission-quota-retirement-and-lifecycle-design.md) · [11](11-web-axum-openapi-and-ui-redesign.md) | `S4.5` | `xtask openapi check` + `vue-tsc` + `vsh check-circular` + 根 `pnpm --dir ng-gateway-ui test:unit` 全绿 |
| **`S4.7`** | **Stage 4** | 串行收口 | 解散 `ng-gateway-runtime`/`plugin-runtime`/`third-party/triomphe`/`maitake_sync::Spinlock`/全部 `ByteBudget` 残留；剩余 Crate 统一翻转为 **`edition = "2024"`** + 严格 `[workspace.lints]`（彻底废 `RS001/004/006/008`）+ 激活全量 `deny.toml` 禁令（含 `sqlx-sqlite` `wrappers = ["sqlx"]` 与恢复 `multiple-versions`/`duplicates = "deny"`）；补齐 5 份新鲜 `docs/architecture/*.md` | [01](01-code-quality-rust2024-and-workspace-design.md) · [09](09-third-party-fork-elimination-and-crate-adoption.md) · [10](10-admission-quota-retirement-and-lifecycle-design.md) | `S4.1–S4.6` | **M3 Gate**：33 个首方 Crate（含 CIP） / 0 `ByteBudget` / 0 反向依赖 / `deny.toml` 0 存量 RustSec 忽略 / 全仓 2024 + `clippy -D warnings` + `nextest` + `deny` + 端到端业务闭环全绿 |
| **`S5.1`** | **Stage 5**<br/>*(5–7 天)* | Track A<br/>*(并行)* | 落地 `proto/`（含 Wire Tap `PluginControl` 统一 `.proto`）+ 唯一公开 Crate `ng-gateway-plugin-sdk`（`publish=true`, `version="0.1.0"`, `tonic 0.14.11`+`tonic-prost`, 0 `=` 锁死, 0 私有依赖）+ `crates/ng-gateway-plugin-sdk/AGENTS.md` + `release-sdk.yml` + `release-plz.toml` + `cliff.toml` + `buf breaking` + `cargo-semver-checks` | [01](01-code-quality-rust2024-and-workspace-design.md) · [06](06-drivers-protocols-and-grpc-uds-plugin-design.md) · [16](16-ai-governance-versioning-and-dependency-lifecycle-design.md) | `S4.7` | `cargo package --list` 洁净；`buf breaking` & `cargo-semver-checks` 通过 |
| **`S5.2`** | **Stage 5** | Track A | 落地 `ExternalGrpcHost`（Phase 1 双轨：微批双向流 `point_slot: u32`+Credit + **FD 4 `socketpair` `memfd/SCM_RIGHTS`+`fstat`+`[AtomicU64;8]`+对称 `SeqCst` `eventfd`**）、`.ngpkg`（`tar.zst`+Ed25519 `strict`/`allow_unsigned`）、单进程多通道+按需独占、`pre_exec` **Landlock LSM + `close_range`**、cgroup v2 配额与双策略热升级/热卸载 | [06](06-drivers-protocols-and-grpc-uds-plugin-design.md) · [08](08-security-hardening-and-bug-remediation-design.md) | `S5.1` | 堆模拟 RingBuffer 过 Miri+Loom；双进程 `memfd` 故障注入+压测 >1M pts/s；Landlock 越权拒访实测通过 |
| **`S5.3`** | **Stage 5** | Track B<br/>*(并行)* | **P1 Support Bundle**（`<4 MiB` `async_zip 0.0.19` + 全修补脱敏 + `PathGuard` 禁 `data/state/**` & `signing.key`）+ **P1 Wire Tap**（`pcap-file 3.0.0` + `USER1`/`USER2`/`TlsPlain` 归一化/TCP `seq`+校验和/OPC UA `MSGF`/WS Ticket 绑定/`SYSTEM_ADMIN`）+ 配套 UI 诊断/抓包界面 | [12](12-support-bundle-and-wire-tap-design.md) | `S4.7`, `S5.1`*(Wire Tap proto)* | `tshark` 零 Malformed 解析 `.pcapng`；Support Bundle 红队零泄密 |
| **`S5.4`** | **Stage 5** | Track C<br/>*(并行)* | 全量落地文档 14 打包分发与产线刷机：`nfpm` deb/rpm（去 `libpcap`/15 `.so`，非 root `postinstall`/`preremove`，严禁 `ProtectControlGroups=true`）、**`golden-sanitize.sh` 强清 `master.key`** & `verify-empty-root.sh`、Docker/Compose/Helm（`/app/secrets` PVC + `kek_fingerprint` + TLS Monitor）、Homebrew Formula、现代 `release.yml`（SLSA+SBOM+Cosign OIDC） | [03](03-testing-verification-and-ci-redesign.md) · [14](14-packaging-deployment-and-factory-imaging-design.md) | `S4.7` | Docker 漏挂 `secrets/` 明确 `exit 78`；`verify-empty-root.sh` 零密钥残留；deb/rpm 实装非 root 正常启停 |
| **`S5.5`** | **Stage 5** | Track C<br/>*(并行)* | 全量落地文档 15 四层性能自动化（L1 `gungraun 0.20.2` M1–M7、L2 `criterion 0.8.2`+`dhat 0.3.3` 0 堆分配、L3 重写零侵入 `ng-gateway-bench` S1–S8、`ci-bench.yml`、PGO/BOLT/`jemalloc`）与文档 16 主/前端 `renovate.json5` | [15](15-performance-governance-and-benchmarking-design.md) · [16](16-ai-governance-versioning-and-dependency-lifecycle-design.md) | `S4.7` | L1 `gungraun` / L2 `dhat` 0 分配 / L3 S1–S8 全绿；`renovate.json5` 校验通过 |
| **`S6.1`** | **Stage 6**<br/>*(2–3 天 + 72h Soak)* | 终验发版 | 激活全量 Nightly CI（7 大真实 C 对端互操作 + 精选 28 条 Playwright E2E + Miri/Loom）；512MB 低配 RSS ≤90MB 压测 + RK3588J-RT 硬件 24h/72h $0.70 \times L_{\max}$ Soak；追踪 Pulsar 和 OPC UA 三核心包共 4 个薄 Fork 的上游合入与退场；合入 `refactor/v1` → `main`（UI-First）；发布 `v1.0.0-rc.1` → `v1.0.0` & `plugin-sdk-v0.1.0` | [03](03-testing-verification-and-ci-redesign.md) · [09](09-third-party-fork-elimination-and-crate-adoption.md) · [15](15-performance-governance-and-benchmarking-design.md) · [16](16-ai-governance-versioning-and-dependency-lifecycle-design.md) | `S5.2–S5.5` | **M4 Gate**：7 大对端 Nightly + 28 E2E + 72h Soak 零泄露 + `v1.0.0` & `plugin-sdk-v0.1.0` 签名/SBOM 全链路演练通过 |

### 4.4 AI Coding Agent 会话粒度、`git worktree` 并行与人工把关 SOP

为最大化高质量一次性交付效率、杜绝上下文漂移与合并冲突，每个 Agent 会话严格遵守以下执行规范：

1. **会话黄金颗粒度（`1 Session = 1 Green PR`）**
   - **代码规模**：单会话 **5–25 个文件 / 800–2,500 净 LOC / 15–35 次工具调用**；超过此规模必须按表 4.3 拆分为独立会话。
   - **精准上下文预算（3-Item Rule）**：启动每个会话时，仅向 Agent 投喂 **① 本文档 00 第二章 SSOT 表格 + ② 当前会话对应的 1 份专项设计文档的精确章节 + ③ 本会话的 Exit Gate 验收命令**，禁止一次性塞入全部 17 份文档稀释注意力。
   - **严禁半成品交接**：每个会话结束前必须在其独立分支跑通 Exit Gate 的编译、单测、`clippy` 与检查脚本，零编译错误合入 `refactor/v1`。
2. **`git worktree` 物理隔离并行规范（甜点并发度：2–3 个 Agent）**
   - **目录布局**：在同一本地仓下通过 `git worktree` 为并行轨道建立独立工作目录（例如 `../ng-wt-track-a`、`../ng-wt-track-b`、`../ng-wt-track-c`），每个 worktree 共享对象库、按需使用本地 `sccache` 避免重复编译。
   - **互斥文件边界**：只有**互不重叠 crate/目录**的轨道才允许并行（如 Stage 2 Track A 改 `third-party/` 与老驱动 vs Track B1 建 `types`/`macros`/`spi` vs Track B2 建 `ng-netd` vs Track B3 建 `ng-iec61850-lint`）；修改根 `Cargo.toml` `[workspace.members]` 或 `[workspace.dependencies]` 时按合入顺序快速 rebase 即可，零语义冲突。
   - **最优并发度**：单人架构师主导时，**2–3 个并行 Agent 会话**是审阅带宽与吞吐的黄金平衡点（并行 >4 个时人工 Code Review 成为瓶颈）。
3. **4 大强制人工 Go/No-Go 里程碑（M1–M4）**
   - **M1（Stage 1 结束）**：人工抽检 7 大协议对端完整性与 PR CI ≤10 分钟，确认清障无误伤。
   - **M2（Stage 3 结束）**：人工重点审查 21 表 `STRICT` DDL、AES-256-GCM 7 处密文轮换、Argon2id 参数与 14 静态驱动注册表。
   - **M3（Stage 4 结束）**：人工实测全业务闭环（UI 登录→建通道/设备/点位→实时采集→控制下发→热更新回滚→资源水位），确认主干已 100% 达生产可用态。
   - **M4（Stage 6 结束）**：人工签收 72h RK3588J-RT 实机 Soak 报告、512MB 低配压测、Docker `exit 78` 演练与正式 Release 制品。

### 4.5 多模式交付工期估算（对比传统纯人工 16–18 周基线）

| 执行模式 | 人力与 Agent 配置 | Stage 0–1 | Stage 2–3 | Stage 4 | Stage 5 | Stage 6 *(含物理 72h Soak)* | 完整闭环总工期 |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| **模式 A（推荐）** | **1 名核心架构师 + 2–3 路并行 Agent (`git worktree`)** | 3–4 天 | 10–13 天 | 6–7 天 | 6–7 天 | 5–6 天 | **5 – 6.5 周** |
| **模式 B（稳健串行）** | **1 名核心架构师 + 1 路串行 Agent** | 4–5 天 | 16–20 天 | 10–12 天 | 10–12 天 | 5–6 天 | **8 – 10 周** |
| **模式 C（双人加速）** | **2–3 名工程师 × 各带 2 路并行 Agent** | 2–3 天 | 7–9 天 | 4–5 天 | 4–5 天 | 5–6 天 | **3.5 – 4.5 周** |
| *传统纯人工基线* | *1–2 名工程师无 AI 加速（含返工）* | *2–3 周* | *6–7 周* | *4 周* | *3 周* | *1–2 周* | *16 – 18 周* |

> **注**：Stage 6 包含不可压缩的 **72 小时真实硬件 Soak 物理时间**；其余编码与自动化测试均可通过 `git worktree` 并行压缩。

---

## 五、P2 下一阶段演进预留（已 100% 在本轮文档 `05/06/07/12/13` 闭环）
- 文档 13 规划的三大 P2 方向（通用 `ng-plugin-mqtt` [MQTT v5 + `.proto` + Sparkplug B 3.0]、在线零写盘低写放大分段 WAL 断网续传、纯 Rust `rskafka` 双后端）所依赖的全部 **16 项架构挂点**（`DeliveryMeta`/`is_replay`、错误重试分类、`ReplyEnvelope`、`#[async_trait] OutboxBuffer`、`DeliveryPolicyMode`、`UplinkEncoder`、`NorthwardInitContext`、`data/state/northward/<plugin>/app_<id>/` 隔离目录与 Support Bundle `PathGuard` 排除、`KafkaTransportBackend` RPITIT `+ Send` 等）均已在 `S2.7` / `S3.1` / `S3.2` / `S3.5` / `S4.2` / `S5.3` 逐一落位，P2 启动时零破坏、零返工。
