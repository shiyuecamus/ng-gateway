# `ng-gateway` v1.0 全面架构审计与重构设计权威文档（v4.0）

> **唯一权威维护路径**：本目录 `docs/redesign-v1/` 是 `refactor/v1` 分支上全部架构重构设计与修订的**唯一版本控制真源**。所有后续 PR 若在真实编译或工具链预审中发现需校准的条款，应直接在此目录下同步修订并随 PR 提交。

## 目录权威分级（给人类与 AI Agent 的严格阅读指引）

| 目录 | 数量 | 权威等级 | 使用说明 |
| :--- | :---: | :---: | :--- |
| **`redesign/`** | **17 份** | **权威执行真源（SSOT）** | 施工落地的唯一设计依据（已吸收 4 路红队反审、v4.0 7 阶段零返工路线图及 `S0.1` 实测回写） |
| `review/` | 5 份 | 历史反审归档（只读） | 4 路红队二次反审原始记录与修正闭环摘要；**绝不可覆盖 `redesign/` 现行结论** |
| `overview/` | 2 份 | 历史背景归档（只读） | 初期审计总览与决策演进白皮书；仅作背景溯源 |
| `reports/` | 12 份 | 历史取证归档（只读） | 重构前 12 维度代码法医审计报告；仅作问题背景参考 |
| `deep-dives/` | 3 份 | 历史专题归档（只读） | 关键技术方案选型对比深潜记录；已收敛至 `redesign/` |

## 核心施工入口（按需按节阅读，避免一次性全量加载）

- **总纲与 31 会话执行矩阵（必读）**：[`redesign/00-master-redesign-plan.md`](redesign/00-master-redesign-plan.md)
- **01** [代码质量、Rust 2024 与 32-Crate 拓扑](redesign/01-code-quality-rust2024-and-workspace-design.md)
- **02** [系统瘦身、`ng-netd`、单步 CRUD 与双缓冲热更新](redesign/02-architecture-simplification-and-netd-design.md)
- **03** [测试金字塔、极简 `xtask`、分阶段 `deny.toml` 与三层 CI](redesign/03-testing-verification-and-ci-redesign.md)
- **04** [全链路强类型建模、非法状态消灭与魔法值治理](redesign/04-strong-typing-and-magic-values-design.md)
- **05** [SeaORM 2.0、SQLite `WAL+FULL`（21 表）与 `mqtt_checkpoint.bin`](redesign/05-seaorm2-and-sqlite-storage-design.md)
- **06** [14 内置静态驱动、协议修复、离线 `ng-iec61850-lint`、`AF_PACKET` 与 gRPC-UDS+`memfd` 外部插件](redesign/06-drivers-protocols-and-grpc-uds-plugin-design.md)
- **07** [极致性能与 0-`unsafe` ARM64 Sound `SoA + Per-Slot Seqlock`](redesign/07-extreme-performance-and-soa-seqlock-design.md)
- **08** [安全加固、18 项高危 Bug 根治、AES-256-GCM 加密与 Argon2id](redesign/08-security-hardening-and-bug-remediation-design.md)
- **09** [29/29 第三方 Fork 清零收敛序列与 2026 权威库选型](redesign/09-third-party-fork-elimination-and-crate-adoption.md)
- **10** [准入/配额/计费彻底退役与五层正交物理防护](redesign/10-admission-quota-retirement-and-lifecycle-design.md)
- **11** [Axum 0.8 + Hyper 1.13、RFC 9457、OpenAPI 3.1 与 `ng-gateway-ui` 改造](redesign/11-web-axum-openapi-and-ui-redesign.md)
- **12** [【P1】一键脱敏 Support Bundle 与协议环形抓包 Wire Tap](redesign/12-support-bundle-and-wire-tap-design.md)
- **13** [【P2 Roadmap】通用 MQTT v5 / Sparkplug B 3.0、断网续传与 `rskafka`](redesign/13-roadmap-mqtt5-sparkplug-and-store-forward.md)
- **14** [打包分发、Docker/Compose/Helm、产线黄金镜像刷机与降权迁移](redesign/14-packaging-deployment-and-factory-imaging-design.md)
- **15** [四层端到端性能保障体系、压测工程与硬件额定认证](redesign/15-performance-governance-and-benchmarking-design.md)
- **16** [AI 防腐化规则重构、双轨版本管理与四级依赖生命周期](redesign/16-ai-governance-versioning-and-dependency-lifecycle-design.md)

> **生命周期约定**：本目录仅服务于 `refactor/v1` 大重构周期；在 **Stage 6 (`S6.1`)** 合入 `main` 发布 `v1.0.0` 前，可按需保留为只读历史标签并从 `main` 移除，确保正式主干文档始终保持精炼。
