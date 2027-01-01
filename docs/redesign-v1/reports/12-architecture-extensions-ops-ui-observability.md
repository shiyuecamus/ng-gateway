# 维度 12：补充拓展维度深度审计报告（UI 与 OpenAPI 契约、边缘断网续传、可观测与排障、配置/OTA 原地升级、边缘计算治理、硬件画像与运维安全）

> **审计基准日期**：2026-12-31  
> **审计范围**：`ng-gateway-ui/`、`ng-gateway-xtask/src/verify/contracts/`、`ng-gateway-core/src/northward/`、`ng-gateway-northward/`、`ng-gateway-common/src/{log,metrics}/`、`ng-gateway-web/src/api/`、`ng-gateway-storage/`、`ng-gateway-repository/`、`ng-gateway-sdk/`、`deploy/`、`gateway.toml`、`Cargo.toml`  
> **前置已拍板约束**：废除微字节计费与 UC-35 32 套配额控制台；Web 迁移至 Axum 0.8 + Hyper 1.x；SQLite 迁移至 WAL + FULL + `sea-orm-migration`；内置驱动/插件静态编译 + 外部插件 gRPC-UDS；拆分独立 `ng-netd`；废除日常 CRUD 两阶段审批与 `retained_driver_fields`；`ng-gateway-ui` 同步破坏式改造；`/metrics` 保持现状无鉴权不移口；OPC UA 无安全端点不强制只读；TLS 启用后默认关闭明文 5678 端口。

---

## 执行摘要（Executive Summary）

本次拓展维度审计横跨“前端工程契约—边缘数据可靠性—现场可观测性—交付升级闭环—边缘数据治理—硬件与运维安全”六大生产级维度。源码核查表明：`ng-gateway` 已经具备极高的底层工程水准（如 TTL 租约动态日志调级、低基数 Prometheus 指标防线、无 URL Token 泄漏的 WS Ticket 机制、RK3588 量产 Maskrom 烧录 SOP），但在**“脱离实验室进入真实无人值守工厂现场”**的最后 10 公里存在 6 处结构性短板：

1. **前端与契约债务极重**：`ng-gateway-ui/apps/web-antd/src` 共 **75,378 LOC**，其中即将废弃的 UC-35 配额控制台及相关测试独占 **~15,000+ LOC**；手工维护的 `CT007` 契约体系产出 **179 个零散 `.d.ts`（23,089 LOC）** 与 **51,075 LOC 测试**，且仓库内残留 6 个未使用的 Vben 模板应用（600+ 文件）。借 Axum 0.8 迁移引入 `utoipa` v5 + `openapi-typescript`/`orval` 可一次性根治前后端契约漂移。
2. **边缘断网续传存在致命缺口**：现网遥测数据全部经 `LatestDelivery` 在内存中按测点覆盖存储；`QueuePolicy.buffer_enabled` 仅是面向事件/回复的内存 `VecDeque`；ThingsBoard `ProtocolJournal` 明确声明“仅会话检查点，非 Outbox”。**工厂断网数小时或断电重启后，所有历史时序数据永久丢失**，无法满足能源抄表、碳排审计、新能源场站集控等刚性合规场景。
3. **排障工具链缺“一键抓全”与“报文透视”**：日志与 `/metrics` 架构基础良好，但默认日志留存高达 **2048 MB 未压缩**（危及 8GB eMMC 寿命），`/metrics` 混杂大量已废止的 `ng_gateway_resource_quota_*` 指标且直方图桶数偏多；现场最刚需的**一键脱敏诊断支持包（Support Bundle）**与**协议原始报文环形抓包（Wire Tap）**完全缺失。
4. **配置备份、GitOps 与原地 OTA 升级缺少安全护栏**：全系统无 SQLite 在线热备（`VACUUM INTO`）与整机声明式 JSON/YAML 导入导出 API；`preremove.sh`/`postinstall.sh` 在包升级时**零自动备份、零迁移失败回滚**，无人值守现场升级失败极易变砖；`ng-gateway.service` 仍以 `User=root` 运行且开发/Linux 默认端口（5678 vs 8978）分裂。
5. **边缘数据治理能力不闭环**：`Transform` 仅支持线性仿射 `y = ±(x*s + o)`；`ReportType::Change` 无数值死区与最大心跳间隔，模拟量微噪会架空变化上报；`PointModel.min_value`/`max_value` 仅用于下行写校验，上行坏值/越限（`NaN`/`-9999`）不做过滤或质量降级；数据库 40+ 张表中**无通用系统操作审计日志表**。
6. **低配硬件画像失配与静态凭证裸奔**：`gateway.toml` 默认配额按 512MB+ 托管内存设计，未对 512MB RAM / 8GB eMMC 低配 ARM64 盒子做分档与 Flash 寿命预算；南向 OPC UA 已采用本地凭证文件引用，但北向 ThingsBoard/Kafka/Pulsar 的密码、Token、私钥口令仍以**明文 JSON 直接落入 SQLite `app.config`**；认证仍使用 `bcrypt`（72 字节截断上限），应平滑演进至 `Argon2id`（惰性重哈希）。

---

## 一、前端 `ng-gateway-ui` 全景盘点与 OpenAPI 自动契约链

### 1.1 现网代码与工程全景实测

通过源码与目录扫描，确认 `ng-gateway-ui` 基于 **Vue Vben Admin v5.5.9**（`pnpm@10.28.2` + `Turborepo` + `Vue 3` + `Ant Design Vue` + `Pinia` + `VxeGrid` + `@vben/request`），配置文件见 [package.json](../../../ng-gateway-ui/package.json#L1-L78) 与 [apps/web-antd/package.json](../../../ng-gateway-ui/apps/web-antd/package.json#L1-L67)。实际交付给网关嵌入/容器部署的唯一前端应用是 `apps/web-antd`，其真实代码体量拆解如下：

| 目录 / 模块 | 文件数 | 代码行数（LOC） | 业务职责与架构现状 |
| --- | ---: | ---: | --- |
| `apps/web-antd/src/views/southward/commissioning` | 33 | **15,743** | IEC 61850 / OPC UA 离线工程化与调试向导（含 `engineering-mapping.vue` 1,504 LOC 等） |
| `apps/web-antd/src/api/generated` | 144 | **15,858** | 由 `ng-gateway-contracts` 生成的局部 `.d.ts`（含 `packages/` 共 **179 文件 / 23,089 LOC**） |
| `apps/web-antd/src/views/maintenance/resource-quotas` | 18 | **10,527** | **UC-35 配额控制台**（单文件 `quota-overview.vue` 高达 2,137 LOC，`index.vue` 1,369 LOC） |
| `apps/web-antd/src/views/southward/channel` | 22 | **7,024** | 通道/子设备/点位/动作管理（耦合 `edit-review.vue` 751 LOC 两阶段审批流） |
| `apps/web-antd/src/shared` | 19 | **4,633** | 动态 Schema 渲染引擎（899 LOC）、WS 监控与指标投影（`use-gateway-ws.ts` 等） |
| `apps/web-antd/src/api/core` | 28 | **4,374** | 手工编写的 REST API 封装（其中 `resource-quota.ts` 独占 **1,074 LOC**） |
| `apps/web-antd/src/views/northward` | 19 | **3,879** | 北向应用与插件管理（编辑态被强制锁掉队列策略并导流至配额控制台） |
| `apps/web-antd/src/views/maintenance/network` | 13 | **3,169** | 有线/Wi-Fi/AP 热点配置（即将改走 `ng-netd` 代理） |
| `apps/web-antd/src/views/maintenance/device-operations` | 8 | **3,036** | 设备控制下发与控制审计历史 |
| `apps/web-antd/src/views/maintenance/{monitor,net-debug,branding}` | 14 | **2,171** | 实时监控点表、网络排障工具、品牌定制 |
| `apps/web-antd/src/views/{southward/driver,dashboard,system}` | 15 | **2,143** | 驱动列表、首页大盘、用户管理 |
| **前端源码合计（`apps/web-antd/src`）** | **~330+** | **75,378** | 含大量手工类型映射与已废止功能 |
| **测试代码合计（`apps/web-antd/tests`）** | **~140+** | **51,075** | Playwright E2E（30+ 协议级 Spec，最长达 3,874 LOC）+ Vitest 单测（配额单测占 3,239 LOC）+ 80+ `tests/types/*.ts` |

**额外发现的“模板壳体”债务**：
1. `ng-gateway-ui/apps/` 下仍完整保留 4 个未使用的 Vben 模板应用：`web-ele`（41 文件）、`web-naive`（42 文件）、`web-tdesign`（42 文件）、`backend-mock`（47 文件），以及根目录 `playground`（58 文件）和 `docs`（376 文件）、`views/demos/antd`、空目录 `views/ai`（0 文件）。在 [gateway.Dockerfile](../../../deploy/docker/gateway.Dockerfile#L48-L60) 中 `COPY ng-gateway-ui/ ./` 会将全部无关目录复制进构建上下文。
2. **现网契约同步链路的脆弱性**：
   - 查阅 [ng-gateway-xtask/src/verify/contracts/mod.rs](../../../ng-gateway-xtask/src/verify/contracts/mod.rs#L65-L215)，现网契约由 `ng-gateway-contracts` 中 78 个硬编码 `CT007` 测试名逐一绑定环境变量 `NG_GATEWAY_*_SCHEMA_OUTPUT`，先吐出 `input.schema.json`/`output.schema.json`，再用自研代码生成器散落输出到 3 个目录（`apps/web-antd/src/api/generated`、`packages/types/src/generated`、`packages/effects/layouts/src/widgets/preferences/blocks/logging/generated`），产出 179 个 `.d.ts` 文件；
   - 这些 `.d.ts` **不包含 URL 路径、HTTP Method、Query/Path 参数绑定或错误响应体**，开发者仍需在 `src/api/core/*.ts` 中手工逐条拼接路径和参数，并维护 80+ 个 `tests/types/*.ts` 做反向编译校验；
   - 为迁就 Rust 的十进制字符串编码，前端遍地充斥手工胶水函数（如 [channel-update.ts](../../../ng-gateway-ui/apps/web-antd/src/api/core/channel-update.ts#L22-L75) 的 `decimalMilliseconds()` 与 [driver/index.vue](../../../ng-gateway-ui/apps/web-antd/src/views/southward/driver/index.vue#L55-L57) 的 `page: String(page.currentPage)`）；
   - 请求拦截器 [request.ts](../../../ng-gateway-ui/apps/web-antd/src/api/request.ts#L40-L60) 强行注入 `X-Gateway-Contract: boot` 头并硬编码 `{ code: 0, data }` 包装解包，一旦引入标准 REST 状态码或 RFC 9457 错误体需全链路同步切换。

### 1.2 本轮后端重构后的 `ng-gateway-ui` 精确破坏式删改清单

结合已拍板的后端重构决策，`ng-gateway-ui` 应按以下清单一次性同步执行破坏式清理与重构（预计净删减前端业务+测试代码 **~20,000+ LOC**）：

#### A. 直接下线删除清单（Zero-Mercy Deletion）

| 类别 | 精确路径与代码定位 | 删除原因 | 估算减重 |
| --- | --- | --- | --- |
| **UC-35 配额页面与状态** | `ng-gateway-ui/apps/web-antd/src/views/maintenance/resource-quotas/`（全部 18 文件，含 `index.vue`、`recovery.vue`、`modules/*`） | 废除微字节计费与 32 套配额控制台 | -10,527 LOC |
| **配额与配额告警 API** | [resource-quota.ts](../../../ng-gateway-ui/apps/web-antd/src/api/core/resource-quota.ts#L1-L1074)、`src/api/core/resource-alarms.ts`、`src/api/generated/app-queue-change-*.d.ts` | 后端 `/system/resource-quotas/*` 全量下线 | -1,350 LOC |
| **配额恢复静态路由** | [router/routes/core.ts](../../../ng-gateway-ui/apps/web-antd/src/router/routes/core.ts#L11-L12) 与 [L71-L82](../../../ng-gateway-ui/apps/web-antd/src/router/routes/core.ts#L71-L82) | 下线 `/maintenance/resource-quotas/recovery` 模式 | -25 LOC |
| **后端动态菜单种子** | [tables/menu.rs](../../../ng-gateway-repository/src/persistence/installation/tables/menu.rs#L418-L429)（`id: 20`“资源配额”菜单项） | 避免升级后左侧栏残留死链（附 SeaORM migration 删除旧库 `id=20`） | -12 LOC |
| **配额单测与 i18n** | `tests/unit/views/maintenance/resource-quotas/`（含 `index.test.ts` 2,857 LOC、`quota-alarms.test.ts` 382 LOC）、`tests/types/app-queue-change.ts`、`src/locales/langs/*/page.json` 中 `resourceQuotas` 节 | 消除失效测试与数百条孤儿翻译键 | -3,600+ LOC |
| **两阶段审批弹窗引擎** | `src/views/southward/channel/modules/widgets/edit-review.vue`（751 LOC）与 [edits.ts](../../../ng-gateway-ui/apps/web-antd/src/views/southward/channel/modules/widgets/edits.ts#L1-L168) | 废除日常 CRUD 两阶段预审/提交审批流 | -919 LOC |
| **旧契约生成物与类型单测** | 全量 `*/generated/*.d.ts`（179 文件）与 `tests/types/*.ts`（80+ 文件） | 由新 OpenAPI 3.1 自动生成链路完全取代 | -24,500 LOC |
| **Vben 废弃示例壳体** | `apps/{web-ele,web-naive,web-tdesign,backend-mock}`、`playground/`、`docs/`、`src/views/{demos,ai}` | 精简 monorepo 与 Docker 构建上下文 | -600+ 文件 |

#### B. 破坏式重构与契约适配清单（Breaking Refactor）

1. **通道/设备/点位/动作日常 CRUD 直连化**：
   - **受影响文件**：[channel.ts](../../../ng-gateway-ui/apps/web-antd/src/api/core/channel.ts#L85-L150)、[channel-update.ts](../../../ng-gateway-ui/apps/web-antd/src/api/core/channel-update.ts#L120-L135)、`api/core/{device,point,action}.ts`、[channel/index.vue](../../../ng-gateway-ui/apps/web-antd/src/views/southward/channel/index.vue#L36-L45)、[channel/modules/widgets/form.vue](../../../ng-gateway-ui/apps/web-antd/src/views/southward/channel/modules/widgets/form.vue#L70-L105)、`{sub-device,point,action}-manager.vue`。
   - **改造要点**：
     - 彻底删除 `driverIntent()` 与 `retainedDriverFields` / `retained_driver_fields`（[form.vue#L83-L105](../../../ng-gateway-ui/apps/web-antd/src/views/southward/channel/modules/widgets/form.vue#L83-L105)）；表单直接提交完整 `driverConfig`，敏感凭证字段按统一哨兵值 `"********"` 留空保原（见第六章）。
     - 删除 `useGridEdits()` 与 `<EditReview />`，将 `reviewCreateChannel` / `reviewUpdateChannel` / `reviewDeleteChannel` 改为直接同步 CRUD（提交后直接关闭弹窗并刷新表格，必要时用 `If-Match` / `version` 乐观锁防并发覆盖，不再返回 `CommissioningEditView`）。
     - **注意保留边界**：`views/southward/commissioning/`（IEC 61850 SCL/GOOSE 离线工程化、OPC UA 地址空间发现与批量导入向导）属于真正的工程组态工作流，应保留并仅移除其对 `resource-quotas` 和旧两阶段通用 CRUD 契约的耦合。
2. **北向 App 表单恢复策略编辑 + 扩展断网续传配置**：
   - **受影响文件**：[northward/app/modules/widgets/form.vue](../../../ng-gateway-ui/apps/web-antd/src/views/northward/app/modules/widgets/form.vue#L494-L512)。
   - **改造要点**：移除 `v-if="type === FormOpenType.CREATE"` 对 `QueuePolicyForm` Tab 的编辑态隐藏限制，删除指向 `resourceQuotas.apps.editor.appFormNote` 的 `<Alert>`；将策略表单升级为“实时投递 / 磁盘断网续传（Store-and-Forward）”配置页（详见第二章）。
3. **驱动与插件管理页适配“内置静态化 + 外部 gRPC-UDS”**：
   - **受影响文件**：[southward/driver/index.vue](../../../ng-gateway-ui/apps/web-antd/src/views/southward/driver/index.vue#L1-L120)、[northward/plugin/index.vue](../../../ng-gateway-ui/apps/web-antd/src/views/northward/plugin/index.vue#L1-L120)、[api/core/driver.ts](../../../ng-gateway-ui/apps/web-antd/src/api/core/driver.ts#L1-L120)、[api/core/plugin.ts](../../../ng-gateway-ui/apps/web-antd/src/api/core/plugin.ts#L1-L111)。
   - **改造要点**：内置驱动/插件标记 `runtime_kind: "builtin_static"`（仅展示版本、协议能力、模板下载，不展示安装/卸载/文件路径）；外部扩展标记 `runtime_kind: "external_grpc_uds"`，上传表单改为接收插件包（manifest + binary），列表增加子进程 PID、存活状态、重启次数及手动重启按钮。
4. **网络管理页适配 `ng-netd` 可选降级**：
   - **受影响文件**：`views/maintenance/network/`、`api/core/network.ts`。
   - **改造要点**：根据后端 `GET /api/v1/network/capabilities` 新增的 `daemonAvailable: boolean` 字段，当运行在无 `ng-netd` 环境（如 Docker/K8s/macOS）时，页面渲染清晰的只读降级横幅，隐藏所有 Wi-Fi/AP 写操作按钮。
5. **WebSocket 与 TLS 默认关明文 5678 适配**：
   - 核查 [use-gateway-ws.ts](../../../ng-gateway-ui/apps/web-antd/src/shared/composables/use-gateway-ws.ts#L18-L26)：前端已正确根据 `window.location.origin` 自动切换 `wss://` 与 `ws://`，且采用一次性 `AuthTicket` 握手不将 JWT 放入 URL——**此设计极为优秀，迁移 Axum 0.8 WebSocket 时必须完整保留**。
   - **新增注意**：TLS 开启后默认关闭明文 5678，需同步修正 Vite 开发代理配置与 Playwright E2E harness（[gateway.ts](../../../ng-gateway-ui/apps/web-antd/tests/e2e/gateway.ts)）默认探测 HTTPS（或测试夹具显式开启 `http_enabled = true`）。
6. **统一错误码与拦截器重构**：
   - 改造 [request.ts](../../../ng-gateway-ui/apps/web-antd/src/api/request.ts#L40-L96)：移除无意义的 `X-Gateway-Contract: boot` 自定义请求头；迁移至标准 HTTP Status + **RFC 9457 `Problem Details`（`application/problem+json`）**（含 `code` 机器错误码、`title`、`detail`、`trace_id`、`errors[]` 字段级校验错误），使前端表单可直接高亮后端校验失败的字段（例如 `driver_config.port`），替代目前仅 `message.error(errorMessage)` 的粗暴弹窗。

### 1.3 Axum 0.8 + `utoipa` OpenAPI 3.1 + TS SDK 自动契约链架构

2026 年 Rust + TypeScript 全栈最成熟的零漂移方案，是利用 **Axum 0.8 原生 `{id}` 路径语法**（与 OpenAPI 3.1 路径模板完全一致）叠加 `utoipa` v5 + `utoipa-axum` v0.3：

```mermaid
flowchart LR
    A["Rust Handler & DTO\n(axum 0.8 + utoipa::ToSchema\n+ utoipa_axum::OpenApiRouter)"] -->|"xtask openapi export\n(无需启DB/进程, <100ms)"| B["docs/api/openapi.v1.json\n(OpenAPI 3.1 单一真源)"]
    B -->|"pnpm openapi:gen\n(openapi-typescript + orval)"| C["src/api/generated/schema.d.ts\n+ 类型安全 API Client"]
    C --> D["Vue 3 组件 / Pinia\nvue-tsc 编译期全量校验"]
    B -->|"Swagger / Scalar UI\n(仅 dev/按开关挂载)"| E["交互式 API 文档\n/api/docs"]
    B -->|"CI Diff Gate"| F["git diff --exit-code\n零漂移强门禁"]
```

#### Rust 侧核心落地方案

1. **路由即文档（杜绝路由与 OpenAPI 漂移）**：使用 `utoipa_axum::router::OpenApiRouter` 与 `routes!()` 宏，在注册 Axum 路由的同时自动聚合 `OpenApi` 结构，不再手工在 `#[openapi(paths(...))]` 中维护冗长列表。
2. **DTO 统一与 64 位整数策略**：
   - 普通分页/超时毫秒等业务字段（`page: u32`, `page_size: u32`, `timeout_ms: u64`）在安全整数范围（`<= 2^53 - 1`）内直接用 JSON number，消除 `String(page)` / `decimalMilliseconds()` 胶水；
   - 仅真正可能超出 IEEE-754 53 位精度的雪花 ID 或纳秒时间戳，在 DTO 上统一标注 `#[schema(value_type = String, format = "int64")]`。
3. **无副作用离线导出命令**：在 `ng-gateway-xtask` 中新增 `cargo xtask openapi export --out ng-gateway-ui/apps/web-antd/openapi.json`（或内建于 `ng-gateway-bin --dump-openapi`），直接调用 `ng_gateway_web::openapi_spec()` 序列化为确定性排序的 JSON（无需启动 SQLite 或 Tokio 业务运行时）。

#### 前端代码生成选型对比：`openapi-typescript` + `openapi-fetch` vs `Orval`

| 维度 | 方案 A：`openapi-typescript` + `openapi-fetch`（**推荐主方案**） | 方案 B：`Orval`（`client: 'axios'` + custom mutator） |
| --- | --- | --- |
| **生成产物形态** | **单文件** `schema.d.ts`（纯 TS 类型，零运行时代码生成）+ 5KB `openapi-fetch` | 生成按 Tag 分模块的强类型函数文件（如 `channels.ts`, `apps.ts`） |
| **与 `@vben/request` 集成** | 用 40 行适配层把 JWT 注入、401 登出、RFC 9457 错误提示挂在 `openapi-fetch` middleware 上 | 通过 `override.mutator` 直接复用现有 `@vben/request` Axios 实例 |
| **对 Vue 3 / Vben 侵入度** | 极低，逐步替换 `src/api/core/*.ts`，无需引入 TanStack Query | 中等，但若只想生成纯函数客户端（`client: 'axios-functions'`）也非常干净 |
| **生成速度与维护成本** | 毫秒级，Git Diff 极清晰，社区 2025–2026 事实标准 | 秒级，配置项较丰富，偶有 OpenAPI 3.1 复杂 `oneOf` 兼容坑 |
| **WebSocket 协议契约** | WS 消息结构（`ws/monitor`, `ws/metrics`）可通过 `utoipa::ToSchema` 注册进 `components.schemas` 一并生成 TS 类型！ | 同左，可共享 `components.schemas` |

**落地建议**：优先采用 **`openapi-typescript` v7 + `openapi-fetch`**（将当前 179 个零散 `.d.ts` 收敛为 **1 个 `src/api/generated/openapi.d.ts`**），并把 WS 消息帧类型通过 `components.schemas` 同源导出；CI 仅需跑两条命令（`xtask openapi export --check` + `pnpm -F @vben/web-antd typecheck`），彻底淘汰 `ng-gateway-contracts` 与 `xtask verify contracts` 沉重的 78 条手工注册机。

---

## 二、边缘断网续传（Store-and-Forward / Disk Buffer）与数据可靠性缺口

### 2.1 现网真实行为源码铁证

针对“工厂外网中断数小时甚至数天”场景，逐层核查南向→北向完整数据流：

1. **遥测与属性数据（Telemetry / Attributes）—— 纯内存最新值覆盖，无磁盘持久化**：
   - 采集数据通过 [NGNorthwardManager::route_canonical_batch](../../../ng-gateway-core/src/northward/manager.rs#L228-L240) 路由至各个 `AppActor`，最终写入 [LatestDelivery](../../../ng-gateway-core/src/northward/latest_delivery.rs#L112-L120) 的 `PointSlot`。
   - 每个 `PointSlot` 仅维护单个 `latest: Option<Arc<CanonicalPointEntry>>` 槽位。当云端断网或背压无法确认投递时，新采集点直接覆写旧值——**断网期间除最后一个点外，全部历史时序采样永久丢失**；若期间网关断电重启，连最后一份最新值也归零。
2. **看似存在实则误导的 `QueuePolicy.buffer_enabled`**：
   - [QueuePolicy](../../../ng-gateway-sdk/src/northward/model.rs#L676-L694) 定义了 `buffer_enabled`、`buffer_capacity`、`buffer_expire_ms`。
   - 但实测 [AppActor::try_send_data_immediate](../../../ng-gateway-core/src/northward/actor/mod.rs#L789-L832) 与 [send_data](../../../ng-gateway-core/src/northward/actor/mod.rs#L954-L990) 可见：该缓冲区**仅服务于非遥测的独立事件/回复（Alarm/Lifecycle/RPC Reply）**，其底层只是内存 `VecDeque`，满容量即报 `DropReason::BufferFull` 丢弃，**完全不落盘、不保遥测时序**。
3. **北向插件自身亦无 Outbox 续传**：
   - ThingsBoard 插件虽实现了 [ProtocolJournal](../../../ng-gateway-northward/thingsboard/src/protocol_store/mod.rs#L76-L80)，但代码注释明确指出：`One app-scoped publication slot, containing a complete official checkpoint, never an outbox.`——它仅持久化 `rumqttc` 的 in-flight QoS 1/2 协议会话状态，不是离线数据积压队列；
   - Kafka、Pulsar、OPC UA Server 插件均直接消费 `LatestDelivery`，无本地磁盘积压。

### 2.2 2026 工业边缘网关断网续传标杆调研

| 业界标杆 | 断网续传机制 | 存储介质与关键特性 | 借鉴要点 |
| --- | --- | --- | --- |
| **ThingsBoard IoT Gateway** | 生产默认 `storage.type = sqlite` | 独立 SQLite `.db`（WAL）落盘，断网写库，重连按 FIFO 批量读出并删除 | 简单可靠、跨平台零依赖，但需独立数据库防锁主配置库 |
| **EMQX NeuronEX (+ eKuiper)** | 采集+流引擎双层缓冲 | 内存环形队列 + SQLite/磁盘持久化队列，支持配置最大条数与过期淘汰 | 按数据流/App 粒度开关，避免对实时监控类通道强加写盘开销 |
| **EdgeX Foundry** | Application Service Store-and-Forward | 可配置本地持久化重试队列，带最大重试次数、重试间隔与批量导出 | 强调“按导出目标独立队列”，单云故障不影响其他北向通道 |
| **Datadog Vector (`disk_v2`)** | 分段只追加日志（Segmented WAL） | 定长段文件 + CRC32 校验 + 读写游标账本 + `when_full = block\|drop_newest`，抗突然断电零损坏 | **工业 eMMC Flash 写放大最低（≈1.1x）**，满容量直接 `unlink` 整段文件，无需 `VACUUM` 空间回收 |

### 2.3 三种边缘断网续传策略深度对比与工程设计

#### 策略全景对比

| 维度 | 策略 ①：仅内存最新值覆盖（精简版 `LatestDelivery`） | 策略 ②-A：按 App 可选独立 SQLite WAL 缓冲（`buffer_app_{id}.db`） | 策略 ②-B：按 App 可选分段 WAL 环形文件缓冲（`disk_v2` 范式） | 策略 ②-C：`redb` 嵌入式 B-Tree 缓冲 |
| --- | --- | --- | --- | --- |
| **历史时序完整性** | 丢全部中间点，仅留最新值 | 完整保留断网区间历史时序 | 完整保留断网区间历史时序 | 完整保留断网区间历史时序 |
| **断电耐受性** | 归零 | 强（WAL + `synchronous=NORMAL`，最多丢最后 1 批攒批） | 强（定长 Frame + CRC32 尾校验，截断受损尾帧自动恢复） | 强（Copy-on-Write B-Tree） |
| **eMMC Flash 写放大** | 0（零写盘） | 中（B-Tree 索引 + WAL + Checkpoint ≈ 3x–5x，需攒批与定时增量回收） | **极低（≈ 1.1x 顺序追加，满配额直接删整段文件）** | 中高（CoW 写整条 B-Tree 路径，高频小写入写放大较明显） |
| **空间回收（防爆盘）** | N/A | SQLite `DELETE` 不缩文件体积，需 `auto_vacuum=INCREMENTAL` 或双库轮转 | **天然 O(1) 回收**（消费完或超限直接 `unlink` 旧段文件） | 内部页复用，文件体积难自动收缩 |
| **实现复杂度与维护成本** | 已存在（精简配额耦合后 < 800 LOC） | **低（~400 LOC）**，直接复用现有 `sqlx-sqlite` 与 `zstd` | 中（~800–1,200 LOC，需自写段管理/CRC/恢复测试） | 低–中，但引入全新存储引擎依赖 |

#### 推荐工程架构：**主库物理隔离 + App 级双车道可配缓冲（Live + Backfill）**

> **核心铁律**：**绝对禁止将高频遥测断网缓冲写入主配置库 `ng-gateway.db`！** 主配置库为保障强一致采用 `WAL + FULL`，高频遥测落盘会造成主库写锁抖动、延迟 Web 配置保存、并大幅加剧数据库文件碎片与备份体积膨胀。

```mermaid
flowchart TB
    South["南向采集聚合批次\n(已过死区/坏值过滤)"] --> Router["Northward Router\n(按 App 独立扇出)"]
    Router --> AppMode{"App.delivery_policy.mode"}
    AppMode -->|"LatestOnly\n(SCADA/OPC UA)"| Mem["内存 LatestCache\n(每点仅保最新态)"]
    AppMode -->|"DiskStoreAndForward\n(能源/抄表/合规)"| ConnCheck{"北向连接健康 & 队列未满?"}
    ConnCheck -->|"是 (零写盘快路径!)"| LiveTx["Live 实时通道直接发送"]
    ConnCheck -->|"否 (断网/背压/发送失败)"| Batcher["内存攒批器\n(每 1s 或 500 条 / 64KB\n+ zstd 块压缩)"]
    Batcher --> DiskBuf["独立磁盘环形缓冲\n/var/lib/ng-gateway/buffers/app_{id}/\n(分段 WAL 或 独立 SQLite WAL)"]
    DiskBuf -->|"重连恢复 · 令牌桶限速\n(如 max 200 msg/s)"| Backfill["Backfill 补传协程\n(FIFO 严格有序 / LIFO 优先最新)"]
    LiveTx --> Plugin["北向插件\n(MQTT/Kafka/Pulsar)"]
    Backfill --> Plugin
```

**关键工业级设计细节（必须落实）**：
1. **正常在线零写盘快路径（Zero-Wear Fast Path）**：网络健康且发送成功时，数据**完全不落盘**，0 Flash 磨损；仅在连接断开、发送超时/失败、或内存发送通道高水位时，才自动切换溢写（Spill-to-Disk），兼顾 eMMC 寿命与可靠性！
2. **双车道防饥饿与云端防雪崩（Throttled Drain）**：
   - 断网 3 天可能积压 500 MB（数百万点），重连瞬间若全速补传，会立刻把企业内网 MQTT Broker 或云端限流触发踢断，陷入“重连→洪峰→被踢→再重连”死循环！
   - 必须在 `AppActor` 补传层内置**令牌桶限速器**（`drain_max_batches_per_sec` / `drain_max_kb_per_sec`）与 **FIFO / Live-First 双模式**：
     - **FIFO 严格有序**：先补完旧积压再发实时（适合强顺序时序消费或计费账单）；
     - **Live-First（实时优先 + 后台回填）**：重连后立刻恢复当前实时数据上报（让大屏 1 秒恢复鲜活），同时用剩余带宽按限速把历史积压慢慢回填（云端按样本原始 `timestamp` 写入时序库）。
3. **单 App 配置 Schema 草案**：
   ```toml
   # 存储在 app.delivery_policy JSON 中
   mode = "disk_store_and_forward"  # latest_only | disk_store_and_forward
   max_disk_mb = 128                # 单 App 磁盘上限（全局再设总上限防写满分区）
   max_retention_secs = 604800      # 7 天过期自动丢弃
   eviction_policy = "drop_oldest"  # drop_oldest (环形覆盖) | drop_newest
   replay_order = "live_first"      # fifo | live_first
   drain_rate_kb_per_sec = 512      # 恢复补传限速（默认 512 KB/s）
   flush_interval_ms = 1000         # 断网攒批落盘间隔（防频繁 fsync 磨坏 eMMC）
   compression = "zstd"             # 现网已有 zstd-sys，工业遥测 JSON/Proto 压缩比常达 5x–10x
   ```
4. **分阶段实现建议**：**首选自研轻量分段 WAL（Ring Segments）**——单段 4–8 MB，每帧 `[len:u32][crc32:u32][ts_ms:i64][zstd_payload]`，配合单个 64 字节游标文件记录 `read_seg/read_offset`；相比 SQLite，在工业 eMMC 上写放大降低 3–4 倍、满容量淘汰只需 `fs::remove_file` 无碎片且零 SQL 事务开销（如首版时间紧，也可用独立 SQLite WAL 过渡并封装在统一 `trait DiskBuffer` 后）。

#### 场景选配矩阵

| 典型工业场景 | 推荐模式 | 推荐策略组合 | 理由 |
| --- | --- | --- | --- |
| **工厂车间 SCADA / OPC UA Server 实时大屏** | `latest_only` | 内存最新值覆盖 | 仅关心当前设备状态，历史补传无意义且零 Flash 损耗 |
| **能源抄表（DLT645 / CJT188）、碳排与环保合规审计** | `disk_store_and_forward` | `fifo` + `drop_oldest` + `max_disk_mb=256` + `7天` | 法规要求每 15 分钟冻结电量/排放数据不可缺漏 |
| **偏远光伏/风电/油气井场（4G/5G 弱网）** | `disk_store_and_forward` | `live_first` + `zstd` + `drain_rate=256KB/s` | 弱网恢复后先看实时监控，后台限速回填历史曲线不压垮无线链路 |
| **高频振动/PLC 毫秒级采控（本地直连局域网 Kafka）** | `latest_only` 或短时大内存队列 | 视下游吞吐按需开 64MB 磁盘防抖 | 10k+ pts/s 全量长期写 eMMC 会迅速击穿 Flash 寿命 |

---

## 三、可观测性、动态日志与工业现场排障体验（Observability & Field Diagnostics）

### 3.1 现网日志系统深度审计

查阅 [ng-gateway-common/src/log/mod.rs](../../../ng-gateway-common/src/log/mod.rs#L1-L155)、[host.rs](../../../ng-gateway-common/src/log/host.rs#L65-L180)、[control.rs](../../../ng-gateway-common/src/log/control.rs#L1-L200) 及 [system/mod.rs](../../../ng-gateway-web/src/api/boot/system/mod.rs#L224-L295)，评估如下：

- **应完整保留的优秀设计**：
  1. **TTL 租约式动态调级**：支持全局、单通道（`PUT /api/channel/{id}/log-level`）、单 App（`PUT /api/app/{id}/log-level`）独立临时调至 `DEBUG`/`TRACE`，强制绑定 TTL（默认 5 分钟、最大 30 分钟），到期自动回滚基线——彻底杜绝工业现场“调完 debug 忘记关导致三天写爆磁盘”的经典事故；
  2. **按驱动/插件分文件输出 + 流式 ZIP 日志下载**：现场排查单一 PLC 通道时无需从混合大日志中 `grep`。
- **必须修复的 4 项现网隐患**：
  1. **默认磁盘保留预算过大且无压缩**：[gateway.toml](../../../gateway.toml#L254-L267) 与 [deploy/linux/resources/gateway.toml](../../../deploy/linux/resources/gateway.toml#L204-L209) 默认 `size_mb = 100`、`max_files = 200`、`max_total_size_mb = 2048`（**2 GB 未压缩文本日志**），对 8GB eMMC 边缘盒子过于危险。建议按硬件档位调整默认值为 `size_mb = 20`、`max_total_size_mb = 256`（低配 `64` MB），并在轮转归档后自动 `zstd` 压缩（体积可缩至 1/10）。
  2. **热路径日志过滤开销可优化**：[LogFilter::enabled](../../../ng-gateway-common/src/log/host.rs#L71-L120) 将 `callsite_enabled` 设为 `Interest::sometimes()`，每次调用都经过 `ACTIVE.load()` + `ctx.lookup_current()` + `span.extensions()` 锁读 + `DashMap` 查询。建议在 `LogOverrideManager` 中增加 `has_scoped_overrides: AtomicBool`：当没有任何活跃租约（99.9% 的正常运行时间）时，**零 span lookup、零 DashMap 访问，仅一次 `AtomicU8::load(Relaxed)` 直接短路返回**！
  3. **静态化与外部插件迁移后的日志桥接瘦身**：内置驱动静态编译后直接原生共享宿主 `tracing` subscriber，不再需要 `cdylib -> host` FFI 队列（[log/driver.rs](../../../ng-gateway-common/src/log/driver.rs)）；外部 gRPC-UDS 插件只需通过子进程 `stderr` JSON 行日志或 gRPC Log Stream 汇入宿主，大幅简化 FFI 日志拒绝计数逻辑。
  4. **清理死路由**：[system/mod.rs](../../../ng-gateway-web/src/api/boot/system/mod.rs#L290-L291) 存在未实现的 `.route("/metrics", web::get().to(not_implemented))` 残留。

### 3.2 Prometheus 指标体系与高基数风险审计

全面核查 [ng-gateway-common/src/metrics/](../../../ng-gateway-common/src/metrics/mod.rs#L1-L250) 全部 12 个源码文件及 [api/public/metrics.rs](../../../ng-gateway-web/src/api/public/metrics.rs#L1-L37)（`/metrics` 保持无鉴权、同端口挂载，符合已拍板决策）：

| 检查项 | 现网源码实证 | 风险评级 | 改造建议 |
| --- | --- | :---: | --- |
| **`point_id` / `device_id` 基数防线** | [metrics/southward/devices.rs](../../../ng-gateway-common/src/metrics/southward/devices.rs#L1-L150) 刻意不注册到 Prometheus，仅留内存中供 WS/UI 拉取；全库无任何 `point_id`/`device_id` 标签 | **良好** | **严格保持此架构红线**，写入工程规范禁止向 Prometheus 注册设备/点位级标签 |
| **UC-35 废弃配额指标残留** | [metrics/resource_quotas.rs](../../../ng-gateway-common/src/metrics/resource_quotas.rs#L1-L250)（1,003 LOC）+ [metrics/mod.rs#L525-L535](../../../ng-gateway-common/src/metrics/mod.rs#L525-L535) 每次 scrape 拼装 7 个 `ng_gateway_resource_quota_*` 族 | **高（死代码噪声）** | **全量删除** `resource_quotas.rs`、`QuotaAlarmMetrics` 及 `native_log_refusals`，预计减少 60%+ scrape 输出体积 |
| **Histogram 桶数 × 通道/应用数膨胀** | `southward_collect_cycle_seconds`、`southward_io_latency_seconds`（14 桶 × 3 `result` = 48 序列/通道）、`control` 3 个直方图、`northward_message_latency_seconds`（14 桶 × 2 `dir` × 3 `result` = 96 序列/App） | **中** | 将 14 桶收敛为 8 个工业分位桶 `[0.005, 0.02, 0.05, 0.1, 0.25, 0.5, 2.0, 10.0]`；延迟直方图移除 `result` 标签（失败统计已由 Counter 承担），**直方图时间序列立减 75%** |
| **`SystemMetrics` 全机进程扫描开销** | [metrics/system.rs](../../../ng-gateway-common/src/metrics/system.rs#L50-L56) 使用 `System::new_all()` | **中（低配 ARM64）** | 改为按需初始化（仅采集自身 PID 进程 RSS/CPU、系统总 CPU/RAM 及 `runtime_dir` 所在挂载点磁盘），避免扫描无关 OS 进程 |
| **缺失的关键工业运维指标** | 未暴露断网缓冲深度、SQLite WAL 大小、外部插件健康、单通道“最后成功采样时间戳” | **高（运维盲区）** | 新增 5 组黄金指标（见下表） |

**建议补齐的 5 组核心工业 Prometheus 指标（严格低基数）**：
1. `ng_gateway_southward_channel_last_sample_timestamp_seconds{channel_id, driver}`（Gauge）—— 配合 PromQL `time() - ... > 300` 1 秒揪出“TCP 连着但 PLC 数据僵死”的隐蔽故障；
2. `ng_gateway_northward_disk_buffer_bytes{app_id}` 与 `ng_gateway_northward_disk_buffer_records{app_id}`（Gauge）—— 实时监控断网积压与补传消化进度；
3. `ng_gateway_storage_sqlite_size_bytes{file="db|wal"}`（Gauge）—— 监控 WAL checkpoint 是否积压；
4. `ng_gateway_external_plugin_up{plugin_id}` 与 `ng_gateway_external_plugin_restarts_total{plugin_id}`（Gauge/Counter）—— 监控外部 gRPC-UDS 插件进程健康；
5. `ng_gateway_southward_point_filtered_total{channel_id, reason="deadband|out_of_range|bad_quality"}`（Counter）—— 量化边缘死区与坏值治理带来的流量节省收益。

### 3.3 工业现场排障利器设计

#### ① 一键诊断支持包（Support Bundle）

工业现场绝大多数处于无公网/无 SSH 权限的封闭车间，工程师通过浏览器“一键下载诊断包”发给厂商研发，是 NeuronEX/EdgeX 等成熟网关的标配能力。复用现网已有流式压缩能力 [zip_stream.rs](../../../ng-gateway-utils/src/zip_stream.rs)，提供 `POST /api/v1/system/support-bundle`（管理员权限，流式返回 `ng-gateway-support-<host>-<ts>.zip`，零大文件驻留内存）：

| 包内条目 | 内容与脱敏铁律 | 排障价值 |
| --- | --- | --- |
| `manifest.json` | 网关版本、Git SHA、编译目标、内核/OS、启动时间、CPU/RAM/eMMC 占用、活跃外部插件清单 | 锁定运行环境 |
| `config-redacted.toml` | 当前生效 `gateway.toml` + `NG__*` 环境变量覆盖列表（JWT 密钥/密码等正则全脱敏） | 排查配置漂移 |
| `topology-redacted.json` | 通道/设备/点位计数与配置摘要、App 列表与缓冲配置（**`sensitive: true` 字段与 `$enc` 密文一律替换为 `"__REDACTED__"`**） | 复现拓扑结构不泄密 |
| `runtime-health.json` | 各通道连接状态机、最近 20 条断连错误、设备采集错误 Top 20、南北向队列/磁盘缓冲深度、Tokio 活跃任务数 | 秒定位故障通道 |
| `sqlite-health.json` | `PRAGMA quick_check` 结果、表行数统计、`.db` 与 `-wal` 字节数、`sea_orm_migrations` 已执行版本号 | 排查数据库锁/损坏 |
| `metrics.prom` | 抓取瞬间完整 `/metrics` 快照 | 离线分析性能曲线 |
| `logs/` | 最近 N 分钟（默认 30m，可按 `channel_id` 过滤，上限 16MB）的网关与对应驱动/插件日志 | 还原故障前后文 |
| `wire-captures/` | （可选）当前通道已开启的协议原始报文抓包记录 | 定位 PLC/串口协议兼容性 |

#### ② 轻量协议原始报文环形抓包（Protocol Wire Tap）

工业现场对接 Modbus RTU/TCP、DLT645、CJT188、S7、IEC104 时，**80% 的扯皮是“到底网关发没发、PLC 回了什么十六进制字节”**。
- **架构挂点**：直接挂在南向传输层统一抽象 `SouthwardTransportMeter`（串口/TCP/UDP 必经之路），**无需每个驱动重复开发**！
- **零日常开销**：默认关闭（每个通道一个 `ArcSwapOption<WireTapRing>`，`None` 时热路径仅一次原子判空）；
- **安全护栏**：通过 `POST /api/v1/channels/{id}/wire-tap` 开启，**强制 TTL 自动过期**（默认 3 分钟，上限 10 分钟），内存硬上限单通道 256 帧 / 512 KB（每帧截断前 256 字节，记录单调毫秒时间戳 + `RX`/`TX` + hex + ASCII 预览），通过现有 WebSocket 通道实时推送到“通道监控”页并支持导出 `.jsonl`/PCAP-NG。

#### ③ OpenTelemetry (OTLP) 导出评估

- **结论**：**本轮不默认编译/启用 OTLP 全量分布式链路追踪**（引入 `opentelemetry-otlp` + `tonic`/HTTP exporter 会增加 4–6 MB 二进制体积与持续内存/CPU 占用，单机边缘盒无 Jaeger/Tempo 后端时纯属浪费）。
- **预留策略**：保持基于 `tracing` 的结构化 Span（在控制下发、配置变更、北向投递边界保留标准 `trace_id`/`span_id`），在 `ng-gateway-common` 预留 `#[cfg(feature = "otlp")]` 可选特性开关，未来面向 K8s/云边协同大客户按需打开。

---

## 四、配置管理、备份恢复、GitOps 与现场 OTA 原地平滑升级

### 4.1 现网打包、部署与升级脚本深度审查

核查了 [postinstall.sh](../../../deploy/linux/scripts/hooks/postinstall.sh#L1-L211)、[preremove.sh](../../../deploy/linux/scripts/hooks/preremove.sh#L1-L142)、[ng-gateway.service](../../../deploy/linux/systemd/ng-gateway.service#L1-L48)、[ng-gateway-installation.service](../../../deploy/linux/systemd/ng-gateway-installation.service#L1-L22)、[nfpm.deb.yaml.tmpl](../../../deploy/linux/nfpm/nfpm.deb.yaml.tmpl#L1-L54)、[initialize-config.sh](../../../deploy/linux/scripts/runtime/initialize-config.sh#L1-L34)、[FLASH-SOP.md](../../../deploy/linux/scripts/factory/FLASH-SOP.md#L1-L188)、[gateway.Dockerfile](../../../deploy/docker/gateway.Dockerfile#L1-L150) 及 [values.yaml](../../../deploy/helm/ng-gateway/values.yaml#L1-L200)，发现 **6 个关键交付与运维缺口**：

1. **升级链路零热备、零自动回滚（致命生产风险）**：
   - 升级时 dpkg/rpm 触发 `preremove.sh upgrade` 仅停掉 `ng-gateway.service`（[preremove.sh#L56-L80](../../../deploy/linux/scripts/hooks/preremove.sh#L56-L80)），随后直接覆盖 `/opt/ng-gateway/bin/ng-gateway-bin` 并由 [postinstall.sh#L131](../../../deploy/linux/scripts/hooks/postinstall.sh#L131) 拉起新服务。
   - 未来引入 `sea-orm-migration` 后，一旦新版本迁移脚本在某个脏历史库上失败或新二进制启动崩溃，既没有升级前的数据库快照可恢复，也没有自动回滚到旧版本的机制，无人值守远程现场直接失联！
2. **整机备份/恢复与声明式配置导入导出完全空白**：
   - 现网 [api/boot/import/](../../../ng-gateway-web/src/api/boot/import/mod.rs) 仅支持面向单通道的 Excel 点表导入（`.xlsx`），**完全没有数据库热备下载、整机恢复、以及支持 GitOps/批量克隆的声明式 JSON/YAML 配置导出导入 API**。
3. **内置驱动静态化后遗留大量冗余包钩子**：
   - [postinstall.sh#L15-L58](../../../deploy/linux/scripts/hooks/postinstall.sh#L15-L58)、[nfpm.deb.yaml.tmpl#L29-L33](../../../deploy/linux/nfpm/nfpm.deb.yaml.tmpl#L29-L33)、[ng-gateway.service#L28](../../../deploy/linux/systemd/ng-gateway.service#L28) 的 `drivers/builtin` 与 `plugins/builtin` 软链接及 `verify-builtin.sh` 验签脚本在内置驱动静态编译后均不再必要，可大幅精简；同时 [nfpm.deb.yaml.tmpl#L16-L20](../../../deploy/linux/nfpm/nfpm.deb.yaml.tmpl#L16-L20) 中的 `hostapd`/`dnsmasq-base`/`iw`/`iptables` 推荐依赖应随 `ng-netd` 拆分迁移至独立 `ng-netd` 包。
4. **主服务仍以 `User=root` 运行**：[ng-gateway.service#L16-L17](../../../deploy/linux/systemd/ng-gateway.service#L16-L17) 因历史网络管理需求以 root 运行；拆分 `ng-netd` 后应立刻降权为 `User=ng-gateway`。
5. **默认端口跨环境分裂**：根 [gateway.toml#L276](../../../gateway.toml#L276) 与 Helm [values.yaml#L114](../../../deploy/helm/ng-gateway/values.yaml#L114) 为 `5678/5679`，而 Linux 包 [deploy/linux/resources/gateway.toml#L218](../../../deploy/linux/resources/gateway.toml#L218) 与 [postinstall.sh#L169](../../../deploy/linux/scripts/hooks/postinstall.sh#L169) 为 `8978/8979`，且开启 TLS 后默认关闭明文端口需同步更新所有健康检查脚本（`postinstall.sh`、Helm `livenessProbe`/`readinessProbe`、`FLASH-SOP.md`）。
6. **Helm `values.yaml` 深度耦合废止配置**：[values.yaml#L130-L200](../../../deploy/helm/ng-gateway/values.yaml#L130-L200) 硬编码了 50+ 条旧微字节配额参数，需随本次重构大瘦身。

### 4.2 在线热备、一键恢复与 GitOps 声明式配置设计

#### ① SQLite `VACUUM INTO` 原子在线热备与安全恢复

切换到 SQLite WAL 模式后，**严禁直接 `cp ng-gateway.db` 做在线备份**（可能拷贝出未 checkpoint 的撕裂页导致库损坏）。标准工程实现如下：

- **在线热备 API（`POST /api/v1/system/backup`） & CLI（`ng-gateway-bin backup --output <file>`）**：
  1. 在写池或独立连接执行 `VACUUM INTO '/var/lib/ng-gateway/backups/.tmp-<uuid>.db'`——SQLite 3.27+ 原生原子快照，**全程不阻塞采集与读写**，且生成**紧致、自包含、无需 `-wal`/`-shm` 的单文件 `.db`**；
  2. 以只读方式打开快照执行 `PRAGMA quick_check;` 校验一致性；
  3. 计算 SHA-256，与 `gateway.toml`、`manifest.json`（含 `schema_migration_version`、`gateway_version`、`created_at`）打包为 `.ngbak`（ZIP/TAR.ZST）流式返回（**默认不包含 `/var/lib/ng-gateway/pki/master.key`**，防备份泄密；整机容灾模式可由管理员二次确认显式导出带口令加密的完整备份包）。
- **安全恢复 API（`POST /api/v1/system/restore`）**：
  1. 解包到临时目录，校验 `manifest.json` 版本兼容性（禁止用高于当前二进制的 schema 版本覆盖）及 `PRAGMA integrity_check;`；
  2. 触发网关进入维护态，停止采集与北向并关闭全部 SQLite 连接池；
  3. 将现网库备份为 `ng-gateway.db.pre-restore`，原子 `rename` 替换 `ng-gateway.db`，**并且强制删除残留的 `ng-gateway.db-wal` 和 `ng-gateway.db-shm` 文件（否则重启后 SQLite 会将旧 WAL 帧重放到新库上引发灾难性损坏！）**；
  4. 触发优雅自重启（由 systemd / K8s 拉起完成全新加载）。

#### ② 声明式配置导入/导出（单通道模板 & 全网关 GitOps）

为解决产线 100 台同构机台“配好一台、克隆百台”以及 DevOps GitOps 纳管诉求，新增版本化声明式配置契约（JSON / YAML 双格式）：
- **导出（`GET /api/v1/config/export?scope=all|channel:{id}&redact=true`）**：
  - 默认 `redact=true`：所有加密凭证字段替换为占位符 `{"$secret_ref": "env:MQTT_PASSWORD"}` 或 `"__REDACTED__"`，可直接提交 Git 仓库；
  - 结构：`apiVersion: ng-gateway/v1` → `channels[]`（嵌套 `devices[]` → `points[]`, `actions[]`）+ `apps[]`（嵌套 `subscriptions`）+ `settings`。
- **预检与幂等应用（`POST /api/v1/config/apply?dryRun=true|false`）**：
  - `dryRun=true` 返回精确 Diff 计划（新增/修改/删除计数与校验错误）；
  - `dryRun=false` 在**单个 SQLite 事务内**按自然键（`channel.name`、`device.device_name`、`point.key`、`app.name`）幂等 upsert，失败全量回滚，成功统一触发热重载。

### 4.3 工业现场无损原地 OTA 升级流程（systemd + 自动回滚状态机）

在现有 deb/rpm + systemd（已具备 `Type=notify` + `WatchdogSec=30s` + `StartLimitBurst=3`）基础上，构建无需复杂云平台即可落地的**工业级无损原地升级闭环**：

```mermaid
stateDiagram-v2
    [*] --> PreUpgrade: 触发 apt/dpkg/OTA 升级
    PreUpgrade --> BackupDB: 停服前/停服后 VACUUM INTO\n生成 pre-upgrade-oldver.db\n保留旧二进制至 bin.prev
    BackupDB --> InstallNew: 解包新版本二进制\n写入 .ota-pending 状态文件\n(from_ver, to_ver, backup_db)
    InstallNew --> BootNew: systemctl start ng-gateway
    BootNew --> Migrate: 事务内执行 sea-orm-migration
    Migrate --> ReadyCheck: 启动核心子系统\nsd_notify READY=1
    Migrate --> BootFail: 迁移异常/配置不兼容/崩溃
    ReadyCheck --> BootFail: Watchdog 超时或 60s 内崩溃
    BootFail --> Retry: 重试 < 3 次 (StartLimitBurst=3)
    Retry --> BootNew
    BootFail --> AutoRollback: 达失败上限!\nsystemd OnFailure 触发\nng-gateway-rollback.service
    AutoRollback --> Restored: 1. 恢复 bin.prev -> bin\n2. 恢复 pre-upgrade.db -> db\n3. 强删 -wal/-shm\n4. 写入回滚告警日志\n5. 拉起旧版 ng-gateway
    ReadyCheck --> CommitOTA: 稳定运行 >= 60s\n删除 .ota-pending\n清理 bin.prev
    CommitOTA --> [*]
    Restored --> [*]
```

- **systemd 单元关键增强**（在 [ng-gateway.service](../../../deploy/linux/systemd/ng-gateway.service#L1-L48) 中增加）：
  - `OnFailure=ng-gateway-rollback.service`：仅当存在 `/var/lib/ng-gateway/.ota-pending` 且 `StartLimitBurst=3` 触发进入 `failed` 状态时，回滚服务才会执行自动降级恢复，避免普通运行故障误回滚！
  - **高阶扩展（中长期）**：对于产线 RK3588 等整机出货设备（参考 [FLASH-SOP.md](../../../deploy/linux/scripts/factory/FLASH-SOP.md#L1-L188)），可将应用数据与配置全部收敛在独立持久分区 `/var/lib/ng-gateway`（`/data`），根文件系统预留 **RAUC / Mender A/B 双分区**，实现 OS 内核 + 驱动 + `ng-gateway` + `ng-netd` 的整机原子 OTA。

---

## 五、边缘计算与数据治理能力缺口（对照项目核心定位）

### 5.1 现网南向→北向数据管道真实能力核查

源码审计 [ng-gateway-sdk/src/transform.rs](../../../ng-gateway-sdk/src/transform.rs#L1-L153)、[ng-gateway-sdk/src/southward/model.rs](../../../ng-gateway-sdk/src/southward/model.rs#L64-L95)、[tables/point.rs](../../../ng-gateway-repository/src/persistence/installation/tables/point.rs#L15-L112) 及 [southward/state/snapshot.rs](../../../ng-gateway-core/src/southward/state/snapshot.rs#L118-L125) 证实：

| 边缘治理能力 | 现网实现状态 | 源码实证与痛点分析 |
| --- | :---: | --- |
| **线性缩放 / 偏移 / 取反 / 类型投影** | **已实现** | `Transform` 支持 `y = ±(x*s + o)` + `transform_data_type` + `IntegerTransform` 精确反算（[transform.rs#L27-L153](../../../ng-gateway-sdk/src/transform.rs#L27-L153)） |
| **变化上报 + 数值死区 + 最大心跳** | **严重残缺** | 仅有通道级 `ReportType::Change`（严格等值比对，[snapshot.rs#L118-L125](../../../ng-gateway-core/src/southward/state/snapshot.rs#L118-L125)）；**无绝对/百分比死区、无最大静默心跳间隔**，模拟量传感器底噪导致变化上报形同虚设 |
| **上行坏值 / 越限过滤** | **完全缺失** | `PointModel.min_value`/`max_value` 仅在 [topology/mod.rs#L447-L489](../../../ng-gateway-core/src/southward/topology/mod.rs#L447-L489) 用于**下行控制写校验**；上行传感器断线吐出 `NaN`、`Inf`、`-9999`、`65535` 直接透传至云端污染时序库与 AI 预测模型 |
| **位提取 / 掩码 / 枚举映射 / 非线性表达式** | **完全缺失** | 工业 PLC 极常见“1 个 16 位状态字寄存器打包 16 个布尔故障位”或“枚举状态码转文本”，目前无法在边缘直接拆位/映射 |
| **边缘本地告警与联动规则** | **完全缺失** | 仅有即将废弃的内部配额告警，无业务测点越限告警（如“温度 > 80℃ 持续 10s 告警”或本地急停联动写 DO） |
| **多点聚合 / 时间窗口计算** | **完全缺失** | 无法做 1 分钟滑动平均、总功率 `Pa+Pb+Pc`、增量电表差值 |
| **通用系统操作审计日志（Audit Log）** | **完全缺失** | 查阅 [installation/](../../../ng-gateway-repository/src/persistence/installation/mod.rs) 全部 40+ 张表：仅有 `control_operation`（设备写控制审计），**登录/权限变更/配置CRUD/网络修改/日志下载/备份恢复均无审计表** |

### 5.2 克制的能力分层设计（拒绝重蹈“过度设计”覆辙）

工业边缘网关的核心定位是 **“高性能、高可靠的协议采集与数据枢纽”**，切忌为了追赶 NeuronEX+eKuiper 而在网关内重头造一个大而全的分布式流计算/Flink 引擎。建议按**三档边界**清晰切分：

#### Tier 1：工业网关刚需 —— 纳入本轮 / 近期核心（高 ROI、零重依赖、热路径 O(1)）

1. **点位级死区（Deadband）+ 最大上报间隔（Heartbeat）**（顺接已拍板方向，在 `Point` 表与 Ingress 热路径落地）：
   - 字段：`deadband_mode: None | Absolute | Percent`、`deadband_value: Option<f64>`、`max_report_interval_ms: Option<u64>`（即使数值未变，超过最大静默间隔强制心跳上报 1 次，避免云端误判设备离线）。
   - 执行位置：位于 `Transform` 之后、`ChannelStateStore` 更新与 Dirty 标记之前，纯标量浮点差值比对，零堆分配，工业现场可直接削减 **60%–90%** 上行带宽与云端写入账单。
2. **点位级上行坏值/越限治理（复用已有 `min_value`/`max_value`）**：
   - 在 `Point` 上新增 `out_of_range_policy: Pass (默认兼容) | Drop | Clamp | MarkBadQuality`，且默认对非有限浮点（`NaN`/`Inf`）强制拦截或标 `RawQuality::Bad`，彻底保护下游时序库。
3. **内置零开销工业位/枚举转换（扩展 `Transform` POD 结构）**：
   - 在 [Transform](../../../ng-gateway-sdk/src/transform.rs#L27-L38) 中增加极简硬件级变换：`bit_mask: Option<u64>` + `bit_shift: Option<u8>`（直接支持 16/32 位 PLC 状态字拆位/提取位段，无需引入脚本解释器！）。
4. **通用系统操作审计日志（`audit_log`）**：
   - 详见第六章 6.2.3，作为安全与工业合规刚需纳入本轮。

#### Tier 2：边缘增值能力 —— 列入中长期 Roadmap（独立可选模块，可静态裁剪）

1. **轻量嵌入式计算点与阈值告警引擎**（基于 Rust `cel-interpreter` 或 `evalexpr`，配置加载期预编译为 AST）：
   - 支持单设备内公式计算点（如 `total_power = pa + pb + pc`）、多段线性校准、以及带防抖时间（`for_duration_secs`）+ 迟滞回差（`hysteresis`）的边缘阈值告警事件（作为 `NorthwardData::Alarm` 上报，可选联动触发本地控制动作）。
2. **固定窗口降采样统计（1m/5m avg/min/max/count/delta）**：面向卫星/4G 按流量计费的偏远能源站点。

#### Tier 3：明确不做（Anti-Goals · 生态协同）

- **绝不自研 SQL 流计算引擎（类 eKuiper）或复杂跨设备 CEP 编排器**；
- **绝不在网关内核集成 Python/JS/Lua 重型运行时或 AI 推理框架**（复杂流处理与 AI 推理通过北向 MQTT/Kafka 交给上游生态，或以独立外部进程通过 gRPC-UDS 插件形态按需接入）。

---

## 六、边缘硬件画像与运维安全补充

### 6.1 三档典型工控机硬件画像与资源预算靶标

对照现网 [deploy/linux/resources/gateway.toml](../../../deploy/linux/resources/gateway.toml#L19-L32)（默认 `worker_threads=4`、`max_executor_threads=68`、`managed_bytes=512MB`、`ingress_max_state_bytes=256MB`、`logging.max_total_size_mb=2048MB`）与 [Cargo.toml](../../../Cargo.toml#L412-L420)（全局启用 `tikv-jemallocator`），明显是按中高配服务器设定的默认参数，直接部署在 512MB ARM64 工控机上极易 OOM 或写爆 eMMC。

建议引入**三档预设运行画像（`[general].profile = "constrained" | "standard" | "high"`，支持启动自动按宿主 RAM 推导默认值）**：

| 指标维度 | 档位 L：低配 ARM64 盒<br>(512MB–1GB RAM / 2核 A53 / 8GB eMMC) | 档位 M：标准产线网关 *(产线基准 RK3588)*<br>(2–4GB RAM / 4–8核 / 32–64GB eMMC) | 档位 H：变电站/厂区边缘服务器<br>(8GB+ RAM / 8核+ / NVMe SSD) |
| --- | --- | --- | --- |
| **常驻 RSS / 峰值 RSS 靶标** | **≤ 60–90 MB** / 峰值 ≤ 160 MB | **≤ 150–250 MB** / 峰值 ≤ 600 MB | **≤ 512 MB–1 GB** / 峰值 ≤ 2.5 GB |
| **单二进制体积靶标** | ≤ 25 MB（可选裁剪重型协议 feature） | ≤ 35–45 MB（全内置静态驱动） | ≤ 50 MB |
| **冷启动至 `/health/ready`** | ≤ 2.0 s | ≤ 2.5 s | ≤ 3.5 s |
| **推荐承载规模上限** | ≤ 10 通道 / 300 设备 / 5,000 点位 | ≤ 60 通道 / 2,000 设备 / 50,000 点位 | ≤ 200 通道 / 10,000 设备 / 200,000+ 点位 |
| **Tokio / HTTP 线程配置** | `worker_threads=2`, `max_blocking=4` | `worker_threads=4`, `max_blocking=8` | `worker_threads=8`, `max_blocking=16` |
| **`jemalloc` 调优 (`MALLOC_CONF`)** | `narenas:2,dirty_decay_ms:1000,muzzy_decay_ms:1000` | `narenas:4,dirty_decay_ms:3000` | 默认或按核数绑定 |
| **日志留存上限（开启 zstd）** | 64 MB / 单文件 10 MB / 3 天 | 256 MB / 单文件 20 MB / 7 天 | 1024 MB / 单文件 50 MB / 14 天 |
| **断网磁盘缓冲全局上限** | ≤ 128 MB（每 2s 攒批落盘） | ≤ 1 GB（每 1s 攒批落盘） | ≤ 8–16 GB |
| **Flash 日写入量寿命预算** | **≤ 50 MB/天**（8GB eMMC 3000 P/E × WA3 可稳跑 **> 10 年**） | ≤ 500 MB/天（32GB eMMC 可稳跑 **> 10 年**） | NVMe SSD 不构成瓶颈 |
| **Argon2id 并发与内存参数** | `m=7 MiB, t=5, p=1`, `max_crypto=2`（峰值 14 MiB） | `m=19 MiB, t=2, p=1`, `max_crypto=2`（峰值 38 MiB） | `m=19 MiB, t=2, p=1`, `max_crypto=4`（峰值 76 MiB） |

> **关键细节提醒**：[Cargo.toml#L412-L420](../../../Cargo.toml#L412-L420) 中为 `tikv-jemallocator` 配置了 `unprefixed_malloc_on_supported_platforms` 以兼容旧 `dlopen` 的 `cdylib` 驱动；在**内置驱动静态化 + 外部插件改走 gRPC-UDS 独立进程**后，不再存在跨 `dlopen` 共享分配器需求，可简化配置并通过 `systemd` `Environment="MALLOC_CONF=..."` 精准压低低配网关的 RSS 水位（实测可降 20%–35% 虚拟/常驻内存）。

### 6.2 运维安全深度审查与补强方案

#### ① 密码哈希算法：`bcrypt` → `Argon2id` 无感平滑迁移

- **现网实证**：[ng-gateway-core/src/auth/mod.rs](../../../ng-gateway-core/src/auth/mod.rs#L389-L455) 使用 `bcrypt::hash(password, 12)`，并强约束密码长度为 `15..=72` 字节（72 字节源于 bcrypt 内部算法截断上限；且固定 4KB 内存占用对现代 GPU 暴力破解防御较弱）。
- **2026 OWASP 标杆方案**：
  - 引入纯 Rust `argon2` crate（RustCrypto 维护，零 C 依赖），采用 OWASP 推荐参数：标准/高配 `Argon2id(m=19456 KiB, t=2, p=1)`，低配 512MB RAM 设备自动降档至 OWASP 等效低内存档位 `Argon2id(m=7168 KiB, t=5, p=1)`；
  - 保留现网优秀的 `max_crypto_workers = 2` 并发信号量与账号令牌桶限流，**完全杜绝并发登录触发 Argon2id 内存 DoS**；
  - **零破坏平滑升级**：验证时按 PHC 前缀自动分发（`$2b$`/`$2a$` 走旧 `bcrypt::verify`，`$argon2id$` 走 `argon2`）；老用户使用旧 bcrypt 密码登录成功后，**在后台自动用 Argon2id 惰性重哈希（Lazy Rehash）写回 `user.password`**，彻底解除 72 字节上限。

#### ② 敏感配置静态加密存储（根治 SQLite 凭证裸奔，顺手消除 `retained_driver_fields`）

- **现网安全割裂实证**：
  - 南向 OPC UA 驱动（[opcua/src/credential.rs](../../../ng-gateway-southward/opcua/src/credential.rs#L51-L120)）极其严格地将凭证存为独立 0600 文件 `credentials/opcua/{sha256}.json`；
  - 然而北向 **ThingsBoard**（`connection.password`、`access_token`、`provision_device_secret`，见 [thingsboard/src/config.rs#L117-L166](../../../ng-gateway-northward/thingsboard/src/config.rs#L117-L166)）、**Kafka**（`password`、`key_password`，见 [kafka/src/config.rs#L187-L205](../../../ng-gateway-northward/kafka/src/config.rs#L187-L205)）与 **Pulsar**（`auth.token`，见 [pulsar/src/config.rs#L571](../../../ng-gateway-northward/pulsar/src/config.rs#L571)），全部以**明文 JSON 直接落盘在 SQLite `app.config` 列中**（[tables/app.rs#L53-L56](../../../ng-gateway-repository/src/persistence/installation/tables/app.rs#L53-L56)）！
- **统一信封加密方案（零新增加密依赖！）**：
  1. **零新增依赖**：复用仓库已引入的 `aws-lc-rs`（[Cargo.toml#L334](../../../Cargo.toml#L334)）实现 **AES-256-GCM** 字段级信封加密；
  2. **密钥分离存储**：首次初始化在 `/var/lib/ng-gateway/pki/secrets.key` 生成 32 字节随机 KEK（权限 `0600`，支持通过环境变量 `NG_MASTER_KEY_FILE` 或未来 TPM 2.0/systemd `LoadCredentialEncrypted` 注入），与 `ng-gateway.db` 物理分离；
  3. **密文信封与 UI 闭环**：
     - 驱动/插件 UI Schema 在敏感字段上声明 `sensitive: true`；
     - 写入 SQLite 前，统一加密为 `{"$enc":"v1:aes256gcm:<key_id>:<nonce_b64>:<ciphertext_b64>"}`（AAD 绑定 `entity_type + entity_id + json_path`，防止密文跨记录剪切粘贴攻击！）；
     - REST API 查询统一脱敏返回 `"********"`（绝不向浏览器回传明文或密文）；
     - REST API 更新时若某 `sensitive: true` 字段值为 `"********"`，后端自动保留库中原密文不变；仅当传入新值或显式 `null` 时重加密或清空——**以极简 30 行通用逻辑彻底替代复杂的 `retained_driver_fields` 机制！**

#### ③ 通用系统操作审计日志（System Audit Log）

为满足工业等保 2.0 / IEC 62443 追溯要求，在 SQLite 中通过 `sea-orm-migration` 新增轻量 `audit_log` 表：
- **核心列**：`id`、`ts_ms`、`actor_user_id`、`actor_username`、`client_ip`、`action`（如 `auth.login_failed`, `channel.update`, `control.write`, `network.ap_update`, `system.backup`, `system.restore`）、`resource_type`、`resource_id`、`result`（`ok | denied | error`）、`summary_json`（严格脱敏）、`trace_id`；
- **防爆盘护栏**：通过有界内存通道异步批量写入，默认按 `max_rows = 50_000` 或 `retention_days = 90` 定时滚动淘汰，支持前端“运维 → 审计日志”分页检索与 CSV 导出（只读不可删改）。

#### ④ 拆分 `ng-netd` 后的最小权限落地

将网络/Wi-Fi/AP/iptables 特权操作完全剥离至独立 `ng-netd` 守护进程后，主网关进程 [ng-gateway.service](../../../deploy/linux/systemd/ng-gateway.service#L15-L45) 立刻具备降权条件：
- `User=ng-gateway`、`Group=ng-gateway`、`SupplementaryGroups=dialout`（串口设备 `/dev/ttyS*`/`/dev/ttyUSB*` 读写权限）；
- 仅部署 IEC 61850 GOOSE L2 抓包时，通过 drop-in 授予 `AmbientCapabilities=CAP_NET_RAW`，彻底告别主网关以 `root` 暴露 HTTPS/Web/协议解析攻击面的历史包袱。

---

## 七、面向用户的头脑风暴与待拍板问题清单

为避免在瘦身重构的同时再次陷入过度设计，下面将上述 6 大拓展维度的能力明确划分为 **“本轮必做（P0/P1）”**、**“中长期 Roadmap（P2）”** 与 **“明确不做”**，并提炼 **7 个需要您最终拍板的架构决策题**。

### 7.1 范围分层总览

| 优先级 | 建议纳入范围 | 价值与边界说明 |
| --- | --- | --- |
| **本轮必做（P0，随重构同步落地）** | 1. `ng-gateway-ui` 全面删除 UC-35（~15k LOC）、`edit-review`/`retained_driver_fields` 及废弃 Vben 壳体<br>2. Axum 0.8 + `utoipa` v5 + `openapi-typescript` 自动契约链取代 `CT007`<br>3. `/metrics` 清理配额死指标 + 精简直方图桶 + 新增 5 组工业黄金指标<br>4. 日志默认留存瘦身 + `LogFilter` 无租约零开销快路径<br>5. SQLite `VACUUM INTO` 在线热备/恢复 + 原地升级自动备份与 systemd 回滚<br>6. 统一端口规范与 `ng-gateway.service` 去 root 降权 | 与已拍板主重构高度同源、直接消除技术债与生产高危风险 |
| **本轮高优（P1，紧随主骨架补齐）** | 1. 按 App 可选的**边缘断网续传磁盘环形缓冲**（支持限速补传）<br>2. **一键脱敏诊断支持包（Support Bundle）**<br>3. 点位级**数值死区 + 最大心跳间隔 + 上行坏值/越限处理** + 状态字位提取<br>4. SQLite 敏感字段 **AES-256-GCM 信封加密** + 通用**操作审计日志 `audit_log`**<br>5. 3 档硬件画像预设（`constrained`/`standard`/`high`）与 `Argon2id` 惰性升级 | 补齐工业现场最核心的可靠性、排障与安全合规短板 |
| **中长期 Roadmap（P2，独立迭代）** | 1. 协议原始报文环形抓包（Wire Tap + UI 实时十六进制查看器）<br>2. 声明式配置全网关 GitOps JSON/YAML `dryRun` + `apply`<br>3. 轻量嵌入式计算点 / 边缘本地阈值告警规则（`cel-interpreter`）<br>4. RAUC/Mender A/B 根文件系统整机 OTA 对接<br>5. Cargo feature 可选 OpenTelemetry OTLP 导出 | 高价值但不阻塞本轮核心架构焕新，可模块化演进 |
| **明确不做（Anti-Goals）** | 1. 不自研重型 SQL 流计算引擎（类 eKuiper）或复杂跨设备 CEP<br>2. 不在网关内核嵌入 Python/JS/Lua 脚本或 AI 推理框架<br>3. 不向 Prometheus 暴露 `device_id`/`point_id` 高基数标签<br>4. 不把高频遥测断网缓冲写进主配置库 `ng-gateway.db` | 守住 Rust 高性能边缘网关的简洁与稳定护城河 |

### 7.2 请用户最终拍板的 7 个核心决策问题

1. **【决策 1 · 前端 OpenAPI 契约与错误响应格式】**
   - 在迁移 Axum 0.8 + `utoipa` 后：
     - **A（推荐）**：全面采用 `openapi-typescript` + `openapi-fetch`（单文件 `openapi.d.ts` 取代 179 个零散 `.d.ts`），同时废除 `X-Gateway-Contract: boot` 头，错误响应升级为标准 **RFC 9457 Problem Details**（支持表单字段级报错高亮），成功响应直接返回 JSON body（用 HTTP 2xx 表达成功，去掉 `{ code: 0, data }` 冗余包装）；
     - **B**：采用 `Orval`（复用现有 `@vben/request` Axios 拦截器），保持 `{ code: 0, message, data }` 外层信封不变以减少前端页面改动面。
   - **请拍板**：倾向方案 A（彻底 REST 现代化，一步到位）还是方案 B（最小化请求层改动）？

2. **【决策 2 · 边缘断网续传的存储引擎与交付节奏】**
   - 是否将**按 App 可选的本地磁盘断网续传**纳入本轮 P1？若纳入，底层引擎二选一：
     - **A（推荐）**：封装统一 `trait DiskBuffer`，直接实现**分段只追加 WAL 环形文件**（zstd 块压缩 + CRC32 + O(1) 删段回收，eMMC 写放大最低，≈1.1x）；
     - **B**：首版用**独立 SQLite WAL 库（`buffer_app_{id}.db`）**快速上线（开发量减半，复用现网 `sqlx-sqlite`），后续按需无缝替换底层引擎。

3. **【决策 3 · Vben 前端 Monorepo 冗余应用清理范围】**
   - 是否授权在本轮直接彻底删除 `ng-gateway-ui/` 中未使用的 `apps/{web-ele,web-naive,web-tdesign,backend-mock}`、`playground/`、`docs/`、`views/{demos,ai}`，只保留唯一的 `apps/web-antd` 与其依赖的 `packages/`？（可显著缩短依赖安装与 Docker 构建时间）

4. **【决策 4 · 一键诊断支持包（Support Bundle）与协议报文抓包（Wire Tap）优先级】**
   - Support Bundle 实现成本极低（复用现有 `zip_stream.rs`，约 2–3 天工作量），强烈建议纳入本轮 P1；
   - **协议原始报文环形抓包（Wire Tap）**是否同样提前至 P1，还是留待 P2 迭代？

5. **【决策 5 · 敏感配置静态加密范围与 OPC UA 凭证机制统一】**
   - 现网南向 OPC UA 走独立 `0600` 文件引用，而北向 ThingsBoard/Kafka/Pulsar 把密码明文存在 SQLite。是否在本轮统一为**基于 `aws-lc-rs` AES-256-GCM 的 SQLite 字段级信封加密（独立 `master.key` 文件）**，并在 UI 表单统一采用 `"********"` 留空保原机制（从而彻底废除 `retained_driver_fields`，并让 OPC UA 也可选复用同一套凭证管理）？

6. **【决策 6 · 密码策略与 `Argon2id` 迁移】**
   - 是否采纳 **Argon2id（按硬件档位自适应 `19MiB/t=2` 或 `7MiB/t=5`）+ 登录时对存量 `bcrypt` 哈希自动惰性升级**？同时，现网硬编码的 **15 位最小密码长度**（`ng-gateway-core/src/auth/mod.rs#L431`）是否继续坚持高安全基线，还是对工业现场调整为可配置（如默认 12 位含复杂度检查）？

7. **【决策 7 · 统一产品默认端口】**
   - 当前仓库根 `gateway.toml`/Helm 默认 `5678/5679`，而 Linux 包/产线刷机 SOP 默认 `8978/8979`。借本轮“TLS 启用后默认关明文端口”改造契机，建议全平台统一为单一端口组（例如统一 **`8978` (HTTP) / `8979` (HTTPS)** 或统一 **`5678` / `5679`**），避免文档、Helm、deb 与产线工具持续分裂——您倾向统一到哪一组？
