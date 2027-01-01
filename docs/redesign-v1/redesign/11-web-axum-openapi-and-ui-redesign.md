# 文档 11：Axum 0.8.9 + Hyper 1.13、RFC 9457、OpenAPI 3.1 自动契约链与 `ng-gateway-ui` 同步改造详细设计

> **文档角色**：`ng-gateway` 终极重构蓝图 · Web 控制面与前端全栈架构详设（红队精修定稿版）  
> **基准工作目录**：`ng-gateway` 仓库根目录  
> **架构基线**：零向前兼容、零 `re-export`、一次性破坏式切换  
> **锁定技术栈**：`axum 0.8.9` + `axum-extra 0.12.7` + `hyper 1.13` + `tower-http 0.7.1` + `garde 0.23.0` + `governor 0.10.4` + `tower_governor 0.8.0` + `rust-embed 8.13.0` + `prometheus-client 0.26.0` + `utoipa 6.0.0` + `utoipa-axum 0.3.0` + `utoipa-scalar 0.4.0` + `openapi-typescript` + `openapi-fetch` + `Vue Vben Admin v5.5.9`（仅改造 `apps/web-antd` 与 `packages/types` 共享契约）  
> **跨文档 SSOT 对齐基准**：严格与文档 `00`/`01`/`02`/`03`/`04`/`05`/`06`/`07`/`08`/`09`/`10`/`12`/`13` 红队精修定稿 100% 一致

---

## 0. 架构改造全景与锁定决策总览

### 0.1 现网痛点与重构量化收益

通过对 [ng-gateway-web](../../../ng-gateway-web/src/lib.rs)、[ng-gateway-contracts](../../../ng-gateway-contracts/src/lib.rs)、[ng-gateway-compression](../../../ng-gateway-compression/src/lib.rs)、[ng-gateway-ui-artifact](../../../ng-gateway-ui-artifact/src/lib.rs)、[ng-gateway-xtask/src/verify/contracts](../../../ng-gateway-xtask/src/verify/contracts/mod.rs) 与 [ng-gateway-ui/apps/web-antd](../../../ng-gateway-ui/apps/web-antd/package.json) 的全量源码审计，现网 Web 与前端体系背负了以下结构性债务：

1. **Actix 4 / `http 0.2` / `h2 0.3` 生态锁死**：被迫在 `third-party/` 维护 `actix-http`、`actix-server`、`h2 0.3`（手工反向移植 `RUSTSEC-2026-0258`）、`http 0.2`、`flate2` 等 5 个本地 Fork（~9.66 万行代码）。
2. **`ByteBudget` 侵入 Web 全链路**：仅在 `ng-gateway-web` 内部就手写了 8,172 行 `ingress/` + `extractors/` 逐字节反序列化宏、2,382 行 `static_ui/` 手写 HTTP `Range`/预压响应引擎，外加 `ng-gateway-compression`（2,473 行）与 `ng-gateway-ui-{artifact,manifest}`（2,311 行）。
3. **契约双写与 58+ 双胞胎类型**：旧 `ng-gateway-contracts`（8,595 行，359 个公开类型）与旧 `ng-gateway-domain`/`ng-gateway-models` 高度镜像复制；`xtask` 维护 4,443 行自研 `CT007` 契约生成机，产出 179 个零散 `.d.ts`（首方 155 个）与 78 个类型单测文件，却仍不包含 REST 路径、Method 与错误响应体。
4. **前端历史业务债**：UC-35 配额控制台独占 ~15,202 行代码与测试；日常 CRUD 强绑 `edit-review.vue` 两阶段审批与反直觉 `retainedDriverFields` 协议；IEC 61850 页面混杂 NSD 国际标准合规审查；端口在 `5678/5679` 与 `8978/8979` 间跨平台分裂。

| 治理模块 | 现网规模 | 重构后形态 | 预计净减负 |
| --- | ---: | --- | ---: |
| `third-party/{actix-*,h2,http_02,flate2}` | ~96,600 LOC | 全部删除，回归上游 `hyper 1.13` + `h2 0.4` + `tower-http 0.7.1` | **-96,600 LOC** |
| `ng-gateway-compression` + `ui-{artifact,manifest}` | 4,784 LOC | 全部删除，改用 `tower-http::CompressionLayer` + `ServeDir` + `rust-embed 8.13.0` | **-4,784 LOC** |
| 旧 `ng-gateway-contracts` + `web/{ingress,extractors,static_ui}` | 19,149 LOC | 共享值类型归 `ng-gateway-types`，HTTP/WS DTO 内收至 `ng-gateway-web/src/dto/`，`ValidatedJson` + `static_ui` 精简至 ~1,800 LOC | **-17,300 LOC** |
| `xtask` 自研 `CT007` 契约生成链 | 4,443 LOC | 替换为 `cargo xtask openapi export/check`（子进程 `--bin ng-openapi-export`，零库依赖 `ng-gateway-web`） | **-4,000+ LOC** |
| `ng-gateway-ui` 业务+类型+单测 | ~126,453 LOC | 删配额/审批/NSD/155 `.d.ts`/78 类型测试，统一 `@vben/types/openapi`，新增健康/61850 绑定/支持包/Wire Tap | **-39,000+ LOC** |

### 0.2 100% 锁定架构红线与范围围栏（实施零偏差约束）

- **框架、校验与限流**：`axum 0.8.9` + `axum-extra 0.12.7` + `hyper 1.13` + `tower-http 0.7.1` + `garde 0.23.0`（动态 Context 校验）+ `governor 0.10.4` + `tower_governor 0.8.0`（L1 可信代理 IP 桶 + L2 `(client_ip, username)` 双维无锁复合桶 + 登录舱壁隔离）+ `rust-embed 8.13.0` + `ServeDir`；全站密码最小长度严格锁定 **`15` 位**（`MIN_PASSWORD_CHARS = 15`，上限 `128`，Argon2id）。
- **契约、前缀与错误**：`utoipa 6.0.0` + `utoipa-axum 0.3.0` + `utoipa-scalar 0.4.0` + `openapi-typescript` + `openapi-fetch`；业务 API 统一前缀 **`router_prefix = "/api/v1"`**（零 `/api` vs `/api/v1` 分裂；唯一根/公开路径例外：`/metrics`、`/healthz`、`/health/live`、`/health/ready`、`/branding.json`、`/branding/logo`、`/branding/favicon.ico`、`/favicon.ico`）；彻底废除 `X-Gateway-Contract: boot` 请求头与 `{ code: 0, message, data }` 旧包装；错误响应 100% 统一为 **RFC 9457 Problem Details**（`application/problem+json` + `SCREAMING_SNAKE_CASE` `code`）。
- **端口、TLS 与指标**：全平台默认端口统一为 **`8978` (HTTP) / `8979` (HTTPS)**；`[web.tls].allow_plaintext_http = false`（开启 TLS 时**默认关闭明文 HTTP `8978`**，与文档 02/08/10 100% 统一）；`/metrics` 保持在**同一监听端口且不加鉴权**（基于 `prometheus-client 0.26.0`，配 1 秒单飞只读缓存与只读防放大护栏）。
- **高危管理权限红线**：`POST /api/v1/{drivers,plugins}/probe`、`POST /api/v1/{drivers,plugins}/install`、Support Bundle 全部端点、以及 Wire Tap 全部 REST 与 WS 端点（`/api/v1/wire-tap/sessions*`、`WS /api/v1/ws/wire-tap/{session_id}`）**全员严格仅限 `SYSTEM_ADMIN`**，绝不下放任何普通 Scope（彻底禁止 `wire_tap:read` 或 `driver:create` 绕过）。
- **明确排除范围（严禁本阶段偷跑）**：遵循总宪章（文档 00）与存储设计（文档 05），本阶段**不纳入、不注册路由、不进入 `AppState`**：
  1. 通用 `audit_log` 表与 `/api/v1/system/audit-logs`（仅保留工业写点/动作专用的轻量 `control_audit`）；
  2. 数据库热备/恢复 `backup` / `restore`（`.ngbak`）；
  3. 声明式 GitOps 配置导入导出（`config_gitops` / `/api/v1/config/{export,apply}`）；
  4. P2 磁盘断网续传实现（`DiskStoreAndForward` 及其磁盘参数配置表单与校验逻辑；本轮仅保留实时 `LatestOnly` 投递与队列容量编辑，并仅在 OpenAPI 契约中预留开放式 `DeliveryPolicyMode` 枚举扩展位以对齐文档 13 `R-16`）；
  5. 点位坏值过滤策略（`OutOfRangePolicy`）与状态字位提取（`BitExtract` / `bit_mask` / `bit_shift`）——点位边缘治理**严格仅保留 `DeadbandConfig`（`none | absolute | percent`，含 `deadband_value` 与 `deadband_span`）+ `min_report_interval_ms` / `max_report_interval_ms`**。
- **前端边界红线**：**原封不动保留** `ng-gateway-ui` 中的 **6 个闲置 Vben 模板壳体**（`apps/web-ele`、`apps/web-naive`、`apps/web-tdesign`、`apps/backend-mock`、`playground`、`docs`）；唯一生成的前端 OpenAPI 类型文件落盘于 **`ng-gateway-ui/packages/types/src/generated/openapi.d.ts`**（经 `@vben/types/openapi` 单向导出给 `packages/effects` 与 `apps/web-antd`，彻底根绝 Monorepo 循环依赖）。

---

## 1. `ng-gateway-web` 基于 Axum 0.8.9 + Hyper 1.13 完整后端架构设计

### 1.1 Crate 收敛与全新目录拓扑

严格遵循文档 01 的 32-Crate 扁平工作空间边界，彻底删除以下 4 个独立历史 crate，不留任何 `re-export` 桥接模块：
- **删除旧 `ng-gateway-contracts`**（8,595 LOC）：共享领域值对象、强类型 ID（`ChannelId`, `DeviceId`, `PointId`, `ActionId`, `AppId`, `UserId`, `RoleId`, `DriverId`, `PluginId`）、闭合枚举（`SourceKind`, `DeadbandConfig`, `RoleGrant`, `PermissionScope`, `EntityType`, `Operation`, `Status`, `AccessMode`, `DataType`）与分层领域错误唯一归属 **`ng-gateway-types`**；协议插件 SPI、UI Schema、`ChannelRuntimeHandle` 归属 **`ng-gateway-spi`**；模块化 `Settings`、Tracing/ScopedLogging、`prometheus-client 0.26.0` Metrics 与 13 个聚合业务 Port Trait 归属 **`ng-gateway-common`**；SQLite `WAL + FULL` 仓储、AES-256-GCM 密文加解密与 `sea-orm-migration` 归属 **`ng-gateway-storage`**；Web 专属 HTTP/WS 请求与响应 DTO 直接内收至 **`ng-gateway-web/src/dto/`**，**彻底消除 58 个跨层双胞胎镜像类型**。
- **删除旧 `ng-gateway-compression`**（2,473 LOC）：HTTP 响应压缩由 `tower-http 0.7.1::compression::CompressionLayer` 接管（请求侧**绝不**开启 Brotli 自动解压，防 `HIGH-01` 压缩炸弹）；日志与支持包流式归档使用上游 `async_zip 0.0.19` + `zstd` / `flate2`。
- **删除旧 `ng-gateway-ui-artifact`**（1,499 LOC）、**`ng-gateway-ui-manifest`**（812 LOC）及 `ng-gateway-web/embed_ui/`（138 LOC）：直接嵌入或托管 Vite 产物目录 `dist/`。
- **独占收拢 Excel 引擎**：依据文档 01/06 裁决，`calamine` 与 `rust_xlsxwriter` 从驱动/插件 SDK 彻底剥离，**唯一归属 `ng-gateway-web/src/excel/`**，服务全部 9 条模板下载/批量导入路由与 OPC UA Server 点表导出。

新 `crates/ng-gateway-web` 内部目录结构如下：

```text
crates/ng-gateway-web/
├── Cargo.toml                     # 零 Actix、零 ng-gateway-runtime/contracts/compression/ui-*
├── build.rs                       # 仅在 feature="ui-embedded" 时声明 rerun-if-changed=ui-dist
└── src/
    ├── lib.rs                     # 导出 NGWebServer、build_app_router、openapi::build_openapi_spec
    ├── bin/
    │   └── ng-openapi-export.rs   # 独立轻量子进程入口，供 `cargo xtask openapi export|check` 调用
    ├── server.rs                  # Hyper 1.13 + tokio-rustls 双栈启动器、ListenerScheme 注入、明文关闭策略、优雅停机
    ├── state.rs                   # AppState 根状态与 #[derive(FromRef)] 子状态切片（零偷跑服务）
    ├── tls/
    │   ├── mod.rs                 # ProvidedTls / ManagedTls 证书加载与 ArcSwap<CertifiedKey> 动态热切
    │   └── store.rs               # 私有 CA / 叶子证书安全落盘与到期自动续签
    ├── error/
    │   ├── mod.rs                 # ProblemDetails (RFC 9457)、ProblemCode、FieldViolation、IntoResponse
    │   └── mapping.rs             # From<ng_gateway_types::error::* / garde::Report / JsonRejection>
    ├── extract/
    │   ├── mod.rs                 # ValidatedJson<T>、ValidatedQuery<T>、ValidatedPath<T>、CurrentUser、ListenerScheme
    │   └── context.rs             # garde ValidationContext（注入实时 Settings，含 min_password_len = 15）
    ├── middleware/
    │   ├── mod.rs                 # ServiceBuilder 装配辅助
    │   ├── request_id.rs          # X-Request-Id 生成与 tracing Span trace_id 透传
    │   ├── cors.rs                # 基于 tower-http 0.7.1 CorsLayer（修复原 cors.rs unwrap 缺陷）
    │   ├── rate_limit.rs          # L1 tower_governor 0.8.0 TrustedProxyIpExtractor + L2 (client_ip, username) 双维无锁桶 + 登录舱壁
    │   ├── readiness.rs           # ApplicationReadiness 503 闸门（豁免 /healthz / /health/* / /metrics）
    │   ├── auth.rs                # Bearer JWT 验签、首启强制改密拦截、Cache-Control: no-store 保护
    │   └── rbac.rs                # MatchedPath + Method → ArcSwap<PolicySnapshot> 纳秒级无锁鉴权（完整 RoleGrant）
    ├── excel/                     # 全仓唯一 Excel 引擎（calamine + rust_xlsxwriter + SEC-T15 Zip Bomb 防线）
    │   ├── mod.rs                 # 流式体积/解压比/行数护栏与统一导入预览模型
    │   ├── template.rs            # 驱动实体模板生成（GET /api/v1/drivers/{id}/template/{entity}）
    │   ├── import.rs              # 通道/设备 8 条批量导入预览与单事务提交引擎
    │   └── opcua_export.rs        # OPC UA Server 20 列 NodeId 映射 Excel 导出
    ├── openapi/
    │   └── mod.rs                 # ApiDoc (#[derive(OpenApi)])、WS 帧 Schema 注册、确定性排序导出、Scalar UI 挂载
    ├── static_ui/
    │   ├── mod.rs                 # WebUiMode::{Embedded, Filesystem} 路由装配与安全响应头
    │   └── embedded.rs            # rust-embed 8.13.0 预压协商（.br/.gz）、ETag/304 与 SPA 回退
    ├── ws/
    │   ├── mod.rs                 # WS 路由装配（monitor / metrics / wire-tap/{session_id}）与一次性 Ticket 管理
    │   ├── ticket.rs              # Origin + ListenerScheme 严格同源校验、bound_resource_id 绑定与单次消耗 Ticket
    │   ├── monitor.rs             # 点位实时订阅推送（零拷贝 Utf8Bytes 批帧 + Ack 流控 + 实例级 RBAC）
    │   ├── metrics.rs             # 网关/通道/应用实时指标推送（含 metrics:global 与实例级 RBAC）
    │   └── wire_tap.rs            # 对齐文档 12：WS /api/v1/ws/wire-tap/{session_id}（仅 SYSTEM_ADMIN + 会话 ID 强绑定）
    ├── dto/                       # 单一真源 DTO（#[derive(Serialize, Deserialize, ToSchema, Validate)]）
    │   ├── mod.rs                 # 通用 PageQuery、PageResult<T>、IdResponse、Patch<T>、SECRET_SENTINEL 辅助
    │   ├── auth.rs                # LoginRequest/Response、ChangePasswordRequest、WsTicketRequest（含 wiretap_session_id）
    │   ├── channel.rs             # Channel CRUD / Snapshot / Rollback / LogLevel / Capabilities（无 retained_driver_fields）
    │   ├── device.rs              # Device CRUD、BatchDelete、Clear、Excel 导入预览/提交 DTO
    │   ├── point.rs               # Point CRUD（仅保留 DeadbandConfig + min/max_report_interval_ms；无坏值策略/位提取）
    │   ├── action.rs              # Action CRUD、BatchDelete、Clear、ByDevice DTO
    │   ├── iec61850_binding.rs    # IEC 61850 独立绑定表 DTO（binding_kind: 'report_source' | 'goose_source'）
    │   ├── commissioning.rs       # 纯内存 TTL Commissioning 会话工作台 DTO（5 接口，无 NSD/合规字段）
    │   ├── driver.rs              # 驱动目录 DTO（source_kind: 'builtin' | 'external_grpc'、metadata、referenced、probe/install）
    │   ├── plugin.rs              # 插件目录 DTO（source_kind: 'builtin' | 'external_grpc'、metadata、referenced、probe/install）
    │   ├── northward_app.rs       # 北向 App CRUD、DeliveryPolicyMode (LatestOnly + P2 预留位)、LogLevel、Snapshots
    │   ├── northward_sub.rs       # 北向订阅管理与 /topology/device-tree 键集分页设备树 DTO
    │   ├── opcua.rs               # OPC UA Server/Client 证书摘要、PKI 信任/拒绝列表、X.509 预览 DTO
    │   ├── control.rs             # 写点/执行动作与 control_audit 分页/取消 DTO
    │   ├── network.rs             # 宿主机网络代理 DTO（GET /api/v1/network/capabilities -> supported: bool）
    │   ├── net_debug.rs           # Ping / TCP / HTTP 排障工具 DTO
    │   ├── system_health.rs       # 对齐文档 10：GET /api/v1/system/health/resources 只读健康视图
    │   ├── system_settings.rs     # 运行时设置、动态日志控制/输出/清理与日志文件列表/下载/清理 DTO
    │   ├── support_bundle.rs      # 对齐文档 12：Support Bundle 请求与脱敏摘要 DTO
    │   ├── wire_tap.rs            # 对齐文档 12：WireTapSession 创建/列表/详情/停止/导出 DTO
    │   ├── identity.rs            # User(含 userinfo/reset-password/roles)、Role(含 Vec<RoleGrant> permissions)、Menu、Branding
    │   └── ws_frames.rs           # WebSocket 上下行帧 Schema（monitor / metrics / wire-tap 全部注册入 components.schemas）
    └── routes/                    # 按业务域拆分的 Axum 0.8.9 + utoipa-axum 0.3.0 OpenApiRouter 模块
        ├── mod.rs                 # 汇总 infra_router()、public_branding_router()、api_v1_router()、ws_router()
        ├── health.rs              # GET /healthz, GET /health/live, GET /health/ready
        ├── metrics.rs             # GET/HEAD /metrics（无鉴权、同端口、prometheus-client 0.26.0 + 1s 单飞缓存）
        ├── auth.rs                # /api/v1/auth/{login,logout,password,ws-ticket}
        ├── channel.rs             # /api/v1/channels/*（单步 CRUD、sub-devices、snapshots/rollback、log-level、import-*、capabilities）
        ├── iec61850_bindings.rs   # /api/v1/channels/{id}/iec61850-bindings（report_source | goose_source）
        ├── opcua_client.rs        # /api/v1/channels/{id}/opcua-client/{certificate,certificate.der}
        ├── device.rs              # /api/v1/devices/*（单步 CRUD、batch-delete、clear、import-{points,actions}/{preview,commit}）
        ├── point.rs               # /api/v1/points/*（单步 CRUD、batch-delete、clear）
        ├── action.rs              # /api/v1/actions/*（单步 CRUD、by-device/{id}、batch-delete、clear）
        ├── commissioning.rs       # /api/v1/commissioning/sessions/*（5 条纯内存 TTL 会话接口，彻底无 NSD）
        ├── driver.rs              # /api/v1/drivers/*（list/page/detail/metadata/referenced/template、仅 SYSTEM_ADMIN probe/install/delete）
        ├── plugin.rs              # /api/v1/plugins/*（list/page/detail/metadata/referenced、仅 SYSTEM_ADMIN probe/install/restart/delete）
        ├── northward_app.rs       # /api/v1/northward-apps/*（单步 CRUD、status、snapshots/rollback、log-level、subscriptions）
        ├── opcua_server.rs        # /api/v1/northward-apps/{id}/opcua-server/{export-points.xlsx,certificate,certificate.der,trust-list}
        ├── northward_sub.rs       # /api/v1/northward-subs/* + GET /api/v1/topology/device-tree
        ├── control.rs             # /api/v1/control/{write-point,execute-action,audits,audits/{operation_id},.../cancel}
        ├── certificate.rs         # POST /api/v1/certificates/preview
        ├── network.rs             # /api/v1/network/*（代理 /run/ng-netd/api.sock；capabilities 恒返 200 supported: bool）
        ├── net_debug.rs           # /api/v1/net-debug/{ping,tcp,http}
        ├── wire_tap.rs            # 对齐文档 12：/api/v1/wire-tap/sessions/* + /api/v1/wire-tap/dissector/lua（仅 SYSTEM_ADMIN）
        ├── system.rs              # /api/v1/system/{health/resources,settings/*,logging-files/*,support-bundle}（零 backup/audit-logs/gitops）
        ├── branding.rs            # 根公开 /branding.json /branding/logo /branding/favicon.ico /favicon.ico + 受保护 /api/v1/branding/*
        └── identity.rs            # /api/v1/{users,roles,menus}（完整 userinfo、reset-password、users/{id}/roles、roles/{id}/permissions）
```

#### `crates/ng-gateway-web/Cargo.toml` 核心依赖切换清单（与文档 09 精确锁定一致）

| 变更类型 | Crate 清单与精确版本 | 架构职责 |
| --- | --- | --- |
| **彻底移除** | `actix-web`, `actix-cors`, `actix-service`, `actix-multipart`, `actix-ws`, `actix-files`, `validator`, `ng-gateway-contracts`, `ng-gateway-models`, `ng-gateway-domain`, `ng-gateway-runtime`, `ng-gateway-compression`, `ng-gateway-ui-artifact`, `ng-gateway-ui-manifest`, `ng-gateway-utils`, `fallible_collections`, `maitake-sync` | 消除 Actix 生态、`ByteBudget` 侵入、旧双胞胎 Crate 与 5 个 HTTP/Actix 本地 Fork |
| **首方依赖** | `ng-gateway-types`、`ng-gateway-spi`（`features = ["pki"]`）、`ng-gateway-common`、`ng-gateway-storage` | 严格遵循四象限分层依赖，无循环依赖、无直连驱动实现 |
| **HTTP 引擎** | `axum = { version = "0.8.9", features = ["ws", "multipart", "macros", "http2"] }`<br>`axum-extra = { version = "0.12.7", features = ["typed-header"] }`<br>`hyper = { version = "1.13", features = ["http1", "http2", "server"] }`<br>`hyper-util = { version = "0.1", features = ["tokio", "server-auto", "http1", "http2"] }`<br>`tower = { version = "0.5", features = ["limit", "timeout", "util"] }`<br>`tower-http = { version = "0.7.1", features = ["cors", "compression-full", "fs", "limit", "request-id", "set-header", "timeout", "trace"] }` | Tokio 原生异步 Web 框架、HTTP/1.1 + HTTP/2、零自研压缩与静态文件服务 |
| **校验与限流** | `garde = { version = "0.23.0", features = ["derive", "email", "regex", "url"] }`<br>`governor = "0.10.4"`<br>`tower_governor = "0.8.0"`<br>`ipnet = "2"` | 动态 Context 声明式 DTO 校验；可信代理 CIDR 剥离 + `(client_ip, username)` 双维无锁 GCRA 限流 |
| **OpenAPI 契约** | `utoipa = { version = "6.0.0", features = ["axum_extras", "chrono", "uuid", "non_strict_integers"] }`<br>`utoipa-axum = "0.3.0"`<br>`utoipa-scalar = { version = "0.4.0", features = ["axum"] }` | 编译期路由与 Schema 单一真源 + 内置交互文档 |
| **静态/指标/Excel/TLS** | `rust-embed = { version = "8.13.0", default-features = false, features = ["debug-embed", "deterministic-timestamps", "interpolate-folder-path"], optional = true }`<br>`prometheus-client = "0.26.0"`<br>`tokio-rustls = "0.26"`（配 `rustls 0.23` + 上游 `aws-lc-rs`）<br>`calamine` + `rust_xlsxwriter` + `async_zip = "0.0.19"` | 单二进制 UI 嵌入、零锁 OpenMetrics 文本暴露、Web 独占 Excel 引擎、流式诊断归档 |

---

### 1.2 `AppState` 依赖注入与分层子状态设计

旧版 [ng-gateway-web/src/lib.rs#L172-L380](../../../ng-gateway-web/src/lib.rs#L172-L380) 堆砌了 40+ 个冗余端口与 12 个分散的 `actix_web::web::Data<T>`。新版统一收敛为廉价克隆的根 `AppState`，全部依赖 `ng-gateway-common::ports::*` 聚合端口与 `ng-gateway-storage` 能力，并利用 `axum::extract::FromRef` 按业务边界拆分子状态（**零偷跑 `AuditLogService` / `BackupService` / `GitOpsService`**）：

```rust
use crate::{
    middleware::rate_limit::LoginAccountIpLimiter,
    ws::ticket::WsHub,
};
use arc_swap::ArcSwap;
use axum::extract::FromRef;
use ng_gateway_common::{
    lifecycle::{ApplicationReadiness, ProcessInspectionSource},
    ports::{
        auth::AuthenticationAuthority,
        branding::BrandingService,
        certificate::CertificateService,
        channel::ChannelService,
        commissioning::CommissioningService,
        control::ControlService,
        driver::DriverCatalog,
        identity::IdentityService,
        logging::LoggingService,
        metrics::MetricsRegistryPort,
        network::NetdClient,
        northward_app::NorthwardAppService,
        plugin::PluginCatalog,
        support_bundle::SupportBundleService,
        system_health::SystemHealthService,
        system_settings::SystemSettingsService,
        wire_tap::WireTapService,
    },
    rbac::PolicySnapshot,
    settings::Settings,
};
use std::sync::Arc;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

/// Root shared state cloned cheaply across every Axum handler and middleware.
#[derive(Clone)]
pub struct AppState {
    /// Live runtime settings snapshot (hot-swapped atomically via ArcSwap).
    pub settings: Arc<ArcSwap<Settings>>,
    /// Process liveness and readiness gates.
    pub readiness: Arc<dyn ApplicationReadiness>,
    /// Process inspection metadata (PID, run_id, startup status).
    pub inspection: Arc<dyn ProcessInspectionSource>,
    /// Graceful shutdown coordination replacing legacy custom cancellation primitives.
    pub shutdown: CancellationToken,
    /// Structured task tracker for active HTTP/WS connections.
    pub tasks: TaskTracker,
    /// Authentication, session, RBAC snapshot, and composite `(ip, username)` limiter.
    pub auth: AuthState,
    /// Southward channel, device/point/action, driver, commissioning, control, and wire-tap ports.
    pub southward: SouthwardState,
    /// Northward plugin, app, subscription, and OPC UA server management ports.
    pub northward: NorthwardState,
    /// Read-only system health, settings, dynamic logging, branding, PKI, support-bundle, and metrics.
    pub system: SystemState,
    /// Optional host network management client talking to `ng-netd` over `/run/ng-netd/api.sock`.
    /// `None` in containers, macOS, or Linux nodes without `ng-netd`.
    pub netd: Option<Arc<dyn NetdClient>>,
    /// WebSocket ticket registry and live stream coordinator.
    pub ws: Arc<WsHub>,
}

/// Authentication, identity, and lock-free RBAC sub-state.
#[derive(Clone)]
pub struct AuthState {
    /// JWT verification, session revocation epoch, and Argon2id password authentication authority.
    pub authority: Arc<dyn AuthenticationAuthority>,
    /// User, role (`Vec<RoleGrant>`), and menu management port.
    pub identity: Arc<dyn IdentityService>,
    /// Lock-free immutable RBAC policy table swapped atomically on role/permission mutation.
    pub rbac_policy: Arc<ArcSwap<PolicySnapshot>>,
    /// Layer 2 lock-free `(client_ip, username)` composite GCRA limiter (prevents HIGH-06).
    pub login_limiter: Arc<LoginAccountIpLimiter>,
}

/// Southward management, commissioning, control, and wire-tap sub-state.
#[derive(Clone)]
pub struct SouthwardState {
    /// Channel/device/point/action CRUD, IEC 61850 bindings, snapshots, and OPC UA client PKI.
    pub channels: Arc<dyn ChannelService>,
    /// Built-in static and external gRPC-UDS driver catalog & static `.ngpkg` prober.
    pub drivers: Arc<dyn DriverCatalog>,
    /// In-memory TTL commissioning workbench sessions (zero SQLite draft tables).
    pub commissioning: Arc<dyn CommissioningService>,
    /// Point write, action invocation, and `control_audit` tracking service.
    pub control: Arc<dyn ControlService>,
    /// Session-based Wire Tap manager (southward + northward targets, SYSTEM_ADMIN only).
    pub wire_tap: Arc<dyn WireTapService>,
}

/// Northward management sub-state.
#[derive(Clone)]
pub struct NorthwardState {
    /// Northward apps, subscriptions, device tree, snapshots, and OPC UA server export/PKI.
    pub apps: Arc<dyn NorthwardAppService>,
    /// Built-in static and external gRPC-UDS plugin catalog & static `.ngpkg` prober.
    pub plugins: Arc<dyn PluginCatalog>,
}

/// System observability, dynamic settings, logging, branding, and support-bundle sub-state.
#[derive(Clone)]
pub struct SystemState {
    /// Lock-free read-only resource health snapshot (`GET /api/v1/system/health/resources`).
    pub health: Arc<dyn SystemHealthService>,
    /// Hot-editable collector/southward/northward/logging settings service.
    pub settings_service: Arc<dyn SystemSettingsService>,
    /// Scoped TTL log-level leases and log file listing/download/cleanup service.
    pub logging: Arc<dyn LoggingService>,
    /// Streaming redacted Support Bundle generator (`SYSTEM_ADMIN` only).
    pub support_bundle: Arc<dyn SupportBundleService>,
    /// X.509 certificate inspection preview service.
    pub certificates: Arc<dyn CertificateService>,
    /// Global branding title, logo, and favicon store.
    pub branding: Arc<dyn BrandingService>,
    /// `prometheus-client 0.26.0` OpenMetrics encoder with 1s single-flight cache.
    pub metrics: Arc<dyn MetricsRegistryPort>,
}

impl FromRef<AppState> for AuthState {
    fn from_ref(state: &AppState) -> Self {
        state.auth.clone()
    }
}

impl FromRef<AppState> for SouthwardState {
    fn from_ref(state: &AppState) -> Self {
        state.southward.clone()
    }
}

impl FromRef<AppState> for NorthwardState {
    fn from_ref(state: &AppState) -> Self {
        state.northward.clone()
    }
}

impl FromRef<AppState> for SystemState {
    fn from_ref(state: &AppState) -> Self {
        state.system.clone()
    }
}
```

---

### 1.3 Axum 0.8.9 `Router` 分层装配、精确中间件洋葱圈与 `(client_ip, username)` 登录双层限流

Axum 0.8.9 强制采用 `{id}` 与 `{*path}` 路径参数语法（与 OpenAPI 3.1 路径模板天然同构）。为彻底规避 `.layer()` 倒序包裹导致的中间件顺序陷阱，**全站强制使用 `tower::ServiceBuilder::new()` 按自外向内（Request 进入顺序）声明洋葱圈**，并按负载类型精确分档 `DefaultBodyLimit` 与 `TimeoutLayer`：

- **公共登录路由（`/api/v1/auth/login`）**：`16 KiB` Body Limit + 独立舱壁 `ConcurrencyLimitLayer`（`constrained = 4`、`standard/high = 8`）+ L1 `tower_governor 0.8.0` 可信代理 IP 限流（`constrained burst = 8`、`standard/high burst = 20`）+ L2 `LoginAccountIpLimiter` `(client_ip, username)` 双维无锁桶（彻底根治 `HIGH-06` 与登录排队打满全站并发池 DoS）；
- **标准受保护管理 API**：`256 KiB` Body Limit + `15s` Timeout；
- **品牌 Logo 上传路由（`POST /api/v1/branding/logo`）**：**独立设置 `DefaultBodyLimit::max(10 * 1024 * 1024)`（`10 MiB`）** 与 `30s` Timeout（绝不撞 `256 KiB` 标准限体！`POST /api/v1/branding/favicon` 独立设为 `256 KiB`）；
- **重型/流式受保护路由**：`32 MiB` Body Limit + `120s` Timeout（覆盖 Excel 批量导入 8 路由、Commissioning 上传、`.ngpkg` 驱动/插件 `/probe` & `/install`、Support Bundle ZIP 流式导出、Wire Tap PcapNG 导出、日志文件 ZIP 下载、OPC UA 点表 Excel 导出与证书预览）。

```mermaid
flowchart LR
    Req["HTTP / HTTP2 Request"] --> L1["1. SetRequestId + PropagateRequestId\n+ TraceLayer (X-Request-Id & trace_id)"]
    L1 --> L2["2. CorsLayer\n(tower-http 0.7.1, 启动期校验, 零 unwrap)"]
    L2 --> L3["3. 分档 Timeout & BodyLimit\n(登录16KiB / 标准256KiB / Logo 10MiB / 重型32MiB / WS豁免)"]
    L3 --> L4["4. CompressionLayer\n(响应侧 zstd/br/gzip; 请求侧禁 Brotli 炸弹)"]
    L4 --> L5["5. 登录舱壁 + L1 tower_governor 0.8.0\n(TrustedProxyIpExtractor 3泛型 GovernorLayer::new)"]
    L5 --> L6["6. ReadinessLayer\n(非就绪返 503; 豁免 /healthz /health/* /metrics)"]
    L6 --> L7["7. AuthLayer\n(JWT 验签 + revocation_epoch 防复活 + 首启改密拦截 + no-store)"]
    L7 --> L8["8. RbacLayer\n(MatchedPath + Method -> ArcSwap PolicySnapshot 无锁鉴权)"]
    L8 --> H["9. Axum Handler\n(ValidatedJson / garde 0.23.0 + L2 (client_ip, username) 桶)"]
```

#### L1 `tower_governor 0.8.0`（3 泛型 + `GovernorLayer::new`）与 L2 `(client_ip, username)` 双维限流核心实现

```rust
use axum::{body::Body, extract::ConnectInfo, http::Request};
use governor::{
    clock::{Clock, DefaultClock},
    middleware::NoOpMiddleware,
    state::keyed::DashMapStateStore,
    Quota, RateLimiter,
};
use ipnet::IpNet;
use std::{
    net::{IpAddr, SocketAddr},
    num::NonZeroU32,
    sync::Arc,
    time::Duration,
};
use tower_governor::{
    errors::GovernorError,
    governor::GovernorConfigBuilder,
    key_extractor::KeyExtractor,
    GovernorLayer,
};

/// Extracts the real client IP while blocking spoofed `X-Forwarded-For` headers
/// unless the TCP peer matches an explicitly configured `trusted_proxies` CIDR.
#[derive(Debug, Clone)]
pub struct TrustedProxyIpExtractor {
    trusted_proxies: Arc<[IpNet]>,
}

impl TrustedProxyIpExtractor {
    /// Construct an extractor that trusts proxy hops only within `trusted_proxies`.
    pub fn new(trusted_proxies: Vec<IpNet>) -> Self {
        Self {
            trusted_proxies: trusted_proxies.into(),
        }
    }

    /// Resolve the real client IP from `ConnectInfo<SocketAddr>` and optional `X-Forwarded-For`.
    pub fn resolve<B>(&self, req: &Request<B>) -> Result<IpAddr, GovernorError> {
        let peer_ip = req
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ci| ci.0.ip())
            .ok_or(GovernorError::UnableToExtractKey)?;

        if !self.is_trusted(peer_ip) {
            return Ok(peer_ip);
        }

        if let Some(xff) = req
            .headers()
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
        {
            for raw in xff.rsplit(',') {
                if let Ok(ip) = raw.trim().parse::<IpAddr>() {
                    if !self.is_trusted(ip) {
                        return Ok(ip);
                    }
                }
            }
        }
        Ok(peer_ip)
    }

    fn is_trusted(&self, ip: IpAddr) -> bool {
        self.trusted_proxies.iter().any(|net| net.contains(&ip))
    }
}

impl KeyExtractor for TrustedProxyIpExtractor {
    type Key = IpAddr;

    fn extract<T>(&self, req: &Request<T>) -> Result<Self::Key, GovernorError> {
        self.resolve(req)
    }
}

/// Build the Layer 1 per-IP GCRA rate limiter for `/api/v1/auth/login`.
///
/// `tower_governor 0.8.0` defines `GovernorLayer<K, M, RespBody>` with three generic
/// parameters and private fields; always construct it through `GovernorLayer::new(config)`.
pub fn build_login_ip_governor_layer(
    trusted_proxies: Vec<IpNet>,
    burst_size: u32,
) -> Result<GovernorLayer<TrustedProxyIpExtractor, NoOpMiddleware, Body>, String> {
    let config = GovernorConfigBuilder::default()
        .key_extractor(TrustedProxyIpExtractor::new(trusted_proxies))
        .per_second(3) // Replenish 1 token every 3 seconds
        .burst_size(burst_size) // constrained: 8; standard/high: 20
        .finish()
        .ok_or_else(|| "invalid login IP rate limit configuration".to_owned())?;
    Ok(GovernorLayer::new(config))
}

/// Layer 2 lock-free composite `(client_ip, username)` GCRA limiter.
///
/// Isolates credential-stuffing attacks per `(source IP, account)` pair so an attacker
/// from IP-A hammering `admin` can NEVER lock out a legitimate operator logging in from IP-B.
pub struct LoginAccountIpLimiter {
    limiter: RateLimiter<(IpAddr, String), DashMapStateStore<(IpAddr, String)>, DefaultClock>,
    max_keys: usize,
}

impl LoginAccountIpLimiter {
    /// Create a composite `(client_ip, username)` limiter (burst = 5, refill 1 / 30s).
    pub fn new(max_keys: usize) -> Self {
        let burst = NonZeroU32::new(5).unwrap_or(NonZeroU32::MIN);
        let quota = Quota::with_period(Duration::from_secs(30))
            .unwrap_or_else(|| Quota::per_minute(NonZeroU32::MIN))
            .allow_burst(burst);
        Self {
            limiter: RateLimiter::dashmap(quota),
            max_keys,
        }
    }

    /// Admit a login attempt for `(client_ip, username)` in O(1) without global lock contention.
    pub fn check(&self, client_ip: IpAddr, username: &str) -> Result<(), Duration> {
        let key = (client_ip, username.to_ascii_lowercase());
        if self.limiter.len() >= self.max_keys {
            self.limiter.retain_recent();
            if self.limiter.len() >= self.max_keys {
                return Err(Duration::from_secs(30));
            }
        }
        self.limiter
            .check_key(&key)
            .map_err(|not_until| not_until.wait_time_from(DefaultClock::default().now()))
    }

    /// Periodic background maintenance called every 60s to reclaim idle keys.
    pub fn gc(&self) {
        self.limiter.retain_recent();
        self.limiter.shrink_to_fit();
    }
}
```

#### 完整路由树装配（`router_prefix = "/api/v1"`，零 `/api` 分裂）

```rust
use crate::{
    middleware::{
        auth::require_auth,
        cors::build_cors_layer,
        rate_limit::build_login_ip_governor_layer,
        rbac::require_rbac,
        readiness::require_ready,
    },
    openapi::{base_openapi, docs_routes},
    routes,
    state::AppState,
    static_ui::build_ui_service,
    ws,
};
use axum::{
    extract::DefaultBodyLimit,
    http::{HeaderName, StatusCode},
    middleware,
    routing::get,
    Router,
};
use std::time::Duration;
use tower::{limit::ConcurrencyLimitLayer, ServiceBuilder};
use tower_http::{
    compression::CompressionLayer,
    request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer},
    timeout::TimeoutLayer,
    trace::{DefaultMakeSpan, DefaultOnResponse, TraceLayer},
};
use tracing::Level;
use utoipa::openapi::OpenApi;
use utoipa_axum::router::OpenApiRouter;

/// Assemble the complete Axum 0.8.9 router and compiled OpenAPI 3.1 document from one source tree.
///
/// Business endpoints mount strictly under `settings.web.router_prefix` (default `"/api/v1"`).
/// Root/public exceptions (`/healthz`, `/health/live`, `/health/ready`, `/metrics`,
/// `/branding.json`, `/branding/logo`, `/branding/favicon.ico`, `/favicon.ico`) stay at root.
pub fn build_app_router(state: AppState) -> Result<(Router, OpenApi), String> {
    let settings = state.settings.load();
    // Canonical prefix locked to "/api/v1" (never split between "/api" and "/api/v1").
    let api_prefix = settings.web.router_prefix.trim_end_matches('/');
    let request_id_header = HeaderName::from_static("x-request-id");

    // 1. Public unauthenticated login route (16 KiB limit + bulkhead concurrency + L1 IP governor)
    let login_burst = settings.general.profile.login_ip_burst();
    let login_concurrency = settings.general.profile.login_max_concurrency();
    let login_governor = build_login_ip_governor_layer(
        settings.web.trusted_proxies.clone(),
        login_burst,
    )?;
    let auth_public = OpenApiRouter::new()
        .merge(routes::auth::public_routes())
        .layer(
            ServiceBuilder::new()
                .layer(ConcurrencyLimitLayer::new(login_concurrency))
                .layer(login_governor)
                .layer(TimeoutLayer::with_status_code(
                    StatusCode::REQUEST_TIMEOUT,
                    Duration::from_secs(10),
                ))
                .layer(DefaultBodyLimit::max(16 * 1024)),
        );

    // 2. Standard protected management API routes (256 KiB JSON limit, 15s timeout)
    let api_protected_standard = OpenApiRouter::new()
        .merge(routes::auth::protected_routes())
        .merge(routes::identity::routes())
        .merge(routes::branding::standard_protected_routes())
        .merge(routes::channel::standard_routes())
        .merge(routes::iec61850_bindings::routes())
        .merge(routes::opcua_client::routes())
        .merge(routes::device::standard_routes())
        .merge(routes::point::routes())
        .merge(routes::action::routes())
        .merge(routes::driver::standard_routes())
        .merge(routes::plugin::standard_routes())
        .merge(routes::northward_app::routes())
        .merge(routes::opcua_server::standard_routes())
        .merge(routes::northward_sub::routes())
        .merge(routes::control::routes())
        .merge(routes::network::routes())
        .merge(routes::net_debug::routes())
        .merge(routes::wire_tap::standard_routes())
        .merge(routes::system::standard_routes())
        .layer(
            ServiceBuilder::new()
                .layer(TimeoutLayer::with_status_code(
                    StatusCode::REQUEST_TIMEOUT,
                    Duration::from_secs(15),
                ))
                .layer(DefaultBodyLimit::max(256 * 1024)),
        );

    // 3. Branding logo upload route (dedicated 10 MiB limit so it never hits the 256 KiB cap)
    let api_protected_branding_logo = OpenApiRouter::new()
        .merge(routes::branding::logo_upload_routes())
        .layer(
            ServiceBuilder::new()
                .layer(TimeoutLayer::with_status_code(
                    StatusCode::REQUEST_TIMEOUT,
                    Duration::from_secs(30),
                ))
                .layer(DefaultBodyLimit::max(10 * 1024 * 1024)),
        );

    // 4. Heavy / streaming protected routes (32 MiB limit, 120s timeout):
    //    Excel imports (8 routes), Commissioning upload, .ngpkg probe/install, X.509 preview,
    //    OPC UA Excel export, Support Bundle ZIP, Wire Tap PcapNG export, Log files ZIP download.
    let api_protected_heavy = OpenApiRouter::new()
        .merge(routes::channel::heavy_routes())
        .merge(routes::device::heavy_routes())
        .merge(routes::commissioning::routes())
        .merge(routes::driver::heavy_routes())
        .merge(routes::plugin::heavy_routes())
        .merge(routes::opcua_server::heavy_routes())
        .merge(routes::certificate::routes())
        .merge(routes::wire_tap::export_routes())
        .merge(routes::system::heavy_routes())
        .layer(
            ServiceBuilder::new()
                .layer(TimeoutLayer::with_status_code(
                    StatusCode::REQUEST_TIMEOUT,
                    Duration::from_secs(120),
                ))
                .layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
        );

    // Apply Auth -> RBAC to all protected API routes (route-level so MatchedPath is populated)
    let protected_api = api_protected_standard
        .merge(api_protected_branding_logo)
        .merge(api_protected_heavy)
        .layer(
            ServiceBuilder::new()
                .layer(middleware::from_fn_with_state(state.clone(), require_auth))
                .layer(middleware::from_fn_with_state(state.clone(), require_rbac)),
        );

    // Mount all OpenAPI business endpoints directly under `api_prefix` (default "/api/v1")
    let (api_router, openapi) = OpenApiRouter::with_openapi(base_openapi())
        .nest(api_prefix, auth_public.merge(protected_api))
        .split_for_parts();

    // WebSocket upgrade endpoints under `{api_prefix}/ws` (exempt from Timeout & Compression;
    // authenticated via one-time AuthTicket + Origin/ListenerScheme + bound_resource_id)
    let ws_router = Router::new()
        .nest(&format!("{api_prefix}/ws"), ws::routes())
        .layer(middleware::from_fn_with_state(state.clone(), require_ready));

    // Ready-gated API + public root branding endpoints + response compression
    let mut ready_router = Router::new()
        .merge(api_router)
        .merge(routes::branding::public_root_routes())
        .layer(CompressionLayer::new())
        .layer(middleware::from_fn_with_state(state.clone(), require_ready));

    // Optional Scalar interactive API documentation at `{api_prefix}/docs` & `{api_prefix}/openapi.json`
    if settings.web.openapi_docs_enabled {
        ready_router = ready_router.merge(docs_routes(api_prefix, openapi.clone()));
    }

    // Mount static UI fallback (ServeDir or rust-embed 8.13.0) if enabled
    if settings.web.ui.enabled {
        ready_router = ready_router.fallback_service(build_ui_service(&settings.web.ui));
    }

    // Root infrastructure endpoints (ALWAYS available, NO auth, SAME port)
    let infra_router = Router::new()
        .route("/healthz", get(routes::health::ready))
        .route("/health/live", get(routes::health::live))
        .route("/health/ready", get(routes::health::ready))
        .route(
            "/metrics",
            get(routes::metrics::prometheus_scrape).head(routes::metrics::prometheus_scrape),
        )
        .layer(DefaultBodyLimit::max(0))
        .layer(CompressionLayer::new());

    // Outermost global onion: RequestId -> Trace -> CORS
    let app = Router::new()
        .merge(infra_router)
        .merge(ws_router)
        .merge(ready_router)
        .layer(
            ServiceBuilder::new()
                .layer(SetRequestIdLayer::new(
                    request_id_header.clone(),
                    MakeRequestUuid,
                ))
                .layer(PropagateRequestIdLayer::new(request_id_header))
                .layer(
                    TraceLayer::new_for_http()
                        .make_span_with(
                            DefaultMakeSpan::new()
                                .level(Level::INFO)
                                .include_headers(false),
                        )
                        .on_response(DefaultOnResponse::new().level(Level::INFO)),
                )
                .layer(build_cors_layer(&settings.web.cors)?),
        )
        .with_state(state);

    Ok((app, openapi))
}
```

> **关键安全细节**：
> - **route-level `MatchedPath`**：`require_auth` / `require_rbac` 挂载在受保护子路由器上，通过 `req.extensions().get::<axum::extract::MatchedPath>()` 精确提取注册模板路径（如 `"/api/v1/channels/{id}"`），实现纳秒级无锁策略匹配。
> - **CORS 零 `unwrap()`**：`build_cors_layer` 启动期校验所有合法 `HeaderValue` 白名单，彻底消灭现网 [cors.rs#L21](../../../ng-gateway-web/src/middleware/cors.rs#L21) 非 ASCII `Origin` 远程 panic 漏洞。
> - **登录舱壁隔离（对齐文档 08/10）**：为 `/api/v1/auth/login` 单独挂载 `ConcurrencyLimitLayer`，避免单 IP 多随机账号触发 Argon2id 排队拖垮全站管理接口。

---

### 1.4 TLS 启动器（`axum::serve` / Hyper 1.13 + `tokio-rustls`）、`ListenerScheme` 注入与明文 `8978` 默认关闭策略

#### 统一 `[web.tls]` 配置键与明文关闭真值表（与文档 02/08/10 100% 统一）

```toml
[web]
host = "0.0.0.0"
port = 8978
router_prefix = "/api/v1"
trusted_proxies = []

[web.tls]
mode = "disabled"              # "disabled" | "provided" | "managed"
port = 8979
allow_plaintext_http = false   # 开启 TLS 后默认彻底关闭 8978 明文 HTTP！
certificate = "./certs/cert.pem"
private_key = "./certs/key.pem"
```

| `web.tls.mode` | `web.tls.allow_plaintext_http`（默认 `false`） | HTTP 明文 `8978` 监听器 | HTTPS `8979` 监听器 | 典型场景 |
| --- | :---: | :---: | :---: | --- |
| `"disabled"` | 忽略 | **开启 (`:8978`)** | 关闭 | 开发机、内网反向代理后端、出厂首次配网 |
| `"provided"` | `false`（**默认**） | **关闭** | **开启 (`:8979`)** | 生产标准安全部署（企业自签/CA 证书） |
| `"managed"` | `false`（**默认**） | **关闭** | **开启 (`:8979`)** | 边缘盒子自动托管私钥与自动续签证书 |
| `"provided"` / `"managed"` | `true`（显式放开） | 开启 (`:8978`) | 开启 (`:8979`) | 工业隔离局域网过渡期双协议兼容 |

> **配置校验规则**：仅当 `web.tls.mode != "disabled"` **且** `web.tls.allow_plaintext_http == true` 时，才校验 `web.port != web.tls.port`。当 TLS 开启且明文关闭时，启动日志明确输出：`INFO HTTP plaintext listener disabled because web.tls.mode is active (set web.tls.allow_plaintext_http=true to override)`。

#### `ListenerScheme` 注入与双栈接入实现（根治 D-14：确保 WS `Origin` 同源校验真实可用）

由于 HTTP/1.1 请求行通常为 origin-form（`/api/v1/ws/...`，不含 scheme），Handler 中 `req.uri().scheme()` 为 `None`。若不在监听器入口层注入不可伪造的传输层协议标识，WS 同源校验就无法区分 HTTP 与 HTTPS（绝不能盲信可伪造的 `X-Forwarded-Proto`）。

因此在 **`serve_listener`** 中，对明文 HTTP 监听器（通过 `axum::serve` 或共享连接循环）注入 `ListenerScheme::Http`，对 TLS 监听器（`tokio-rustls` + Hyper 1.13 `AutoConnBuilder`）注入 `ListenerScheme::Https`，同时统一注入 `ConnectInfo<SocketAddr>`：

```rust
use arc_swap::ArcSwap;
use axum::{
    extract::{ConnectInfo, Request},
    middleware::{self, Next},
    response::Response,
    Router,
};
use hyper::body::Incoming;
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder as AutoConnBuilder,
    service::TowerToHyperService,
};
use rustls::{
    server::{ClientHello, ResolvesServerCert},
    sign::CertifiedKey,
    ServerConfig,
};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tower::ServiceExt;

/// Unforgeable transport scheme injected per listener for strict WebSocket Origin validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenerScheme {
    /// Accepted on the plaintext HTTP listener.
    Http,
    /// Accepted on the TLS-terminated HTTPS listener.
    Https,
}

impl ListenerScheme {
    /// Return canonical lowercase URI scheme string (`"http"` or `"https"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
        }
    }

    /// Return whether the connection is protected by TLS.
    pub const fn is_tls(self) -> bool {
        matches!(self, Self::Https)
    }
}

/// Lock-free certificate resolver allowing ManagedTls background renewal
/// to hot-swap leaf certificates without restarting listeners or dropping active connections.
#[derive(Debug)]
pub struct DynamicCertResolver {
    active: Arc<ArcSwap<CertifiedKey>>,
}

impl ResolvesServerCert for DynamicCertResolver {
    fn resolve(&self, _client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.active.load_full())
    }
}

/// Build Rustls ServerConfig supporting HTTP/2 and HTTP/1.1 ALPN with upstream `aws-lc-rs`.
pub fn build_tls_server_config(
    resolver: Arc<DynamicCertResolver>,
) -> Result<Arc<ServerConfig>, String> {
    let mut cfg = ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| format!("failed to configure TLS protocol versions: {e}"))?
    .with_no_client_auth()
    .with_cert_resolver(resolver);
    // Advertise h2 first, falling back to http/1.1 (required for WebSocket RFC 6455 upgrades)
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

/// Attach `ListenerScheme` onto every incoming request handled by an `axum::serve` router.
async fn inject_listener_scheme(
    scheme: ListenerScheme,
    mut req: Request,
    next: Next,
) -> Response {
    req.extensions_mut().insert(scheme);
    next.run(req).await
}

/// Serve either plaintext HTTP (via `axum::serve` with `ListenerScheme::Http` + `ConnectInfo`)
/// or TLS HTTPS (via Hyper 1.13 + `tokio-rustls` with `ListenerScheme::Https` + `ConnectInfo`).
pub async fn serve_listener(
    listener: TcpListener,
    app: Router,
    tls: Option<TlsAcceptor>,
    shutdown: CancellationToken,
    tasks: TaskTracker,
) -> Result<(), String> {
    let Some(acceptor) = tls else {
        // Plaintext HTTP listener uses `axum::serve` directly with `ListenerScheme::Http`
        // and `into_make_service_with_connect_info::<SocketAddr>()` for TrustedProxyIpExtractor.
        let http_app = app.layer(middleware::from_fn(move |req, next| {
            inject_listener_scheme(ListenerScheme::Http, req, next)
        }));
        let graceful_shutdown = shutdown.clone();
        axum::serve(
            listener,
            http_app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            graceful_shutdown.cancelled().await;
        })
        .await
        .map_err(|e| format!("plaintext HTTP server error: {e}"))?;
        return Ok(());
    };

    // TLS HTTPS listener uses Hyper 1.13 `AutoConnBuilder` (HTTP/1.1 + HTTP/2 + WS upgrades)
    // and injects both `ConnectInfo<SocketAddr>` and `ListenerScheme::Https`.
    loop {
        let accepted = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            res = listener.accept() => res,
        };
        let (tcp_stream, peer_addr) = match accepted {
            Ok(pair) => pair,
            Err(err) => {
                tracing::warn!(error = %err, "TLS TCP accept error; backing off briefly");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        // Disable Nagle's algorithm for low-latency control and telemetry frames.
        let _ = tcp_stream.set_nodelay(true);

        let app = app.clone();
        let acceptor = acceptor.clone();
        let conn_shutdown = shutdown.clone();
        tasks.spawn(async move {
            let service = TowerToHyperService::new(app.map_request(
                move |mut req: axum::http::Request<Incoming>| {
                    req.extensions_mut().insert(ConnectInfo::<SocketAddr>(peer_addr));
                    req.extensions_mut().insert(ListenerScheme::Https);
                    req
                },
            ));
            let mut builder = AutoConnBuilder::new(TokioExecutor::new());
            builder
                .http1()
                .keep_alive(true)
                .header_read_timeout(Duration::from_secs(10));
            builder
                .http2()
                .keep_alive_interval(Some(Duration::from_secs(30)))
                .keep_alive_timeout(Duration::from_secs(10))
                .max_concurrent_streams(128);

            let tls_stream = match tokio::time::timeout(
                Duration::from_secs(10),
                acceptor.accept(tcp_stream),
            )
            .await
            {
                Ok(Ok(stream)) => stream,
                Ok(Err(err)) => {
                    tracing::debug!(peer = %peer_addr, error = %err, "TLS handshake failed");
                    return;
                }
                Err(_) => {
                    tracing::debug!(peer = %peer_addr, "TLS handshake timed out");
                    return;
                }
            };
            let io = TokioIo::new(tls_stream);
            let conn = builder.serve_connection_with_upgrades(io, service);
            tokio::pin!(conn);
            tokio::select! {
                res = &mut conn => {
                    if let Err(err) = res {
                        tracing::debug!(peer = %peer_addr, error = %err, "HTTPS connection ended");
                    }
                }
                _ = conn_shutdown.cancelled() => {
                    conn.as_mut().graceful_shutdown();
                    let _ = tokio::time::timeout(Duration::from_secs(10), conn).await;
                }
            }
        });
    }
    Ok(())
}
```

> **安全与性能收益**：明文入口直用 `axum::serve` 并强制打标 `ListenerScheme::Http`，TLS 入口用 Hyper 1.13 `serve_connection_with_upgrades`（支持 HTTP/2 多路复用 + HTTP/1.1 WebSocket 升级 + 10s 握手与读头超时抗 Slowloris）并强制打标 `ListenerScheme::Https`。WS 票据签发与升级握手直接读取 `req.extensions().get::<ListenerScheme>()`，彻底封死跨协议降级与 CSWSH 绕过。

---

### 1.5 通用 `ValidatedJson<T>` 自定义 Extractor（集成 `garde 0.23.0` 动态 Context 校验，密码最小长度锁定 `15`）

彻底删除现网 8,172 行 `ingress/` + `extractors/` 手写 `Decode` 宏，统一采用 **`garde 0.23.0`** 动态上下文校验：

```rust
use crate::{
    error::{FieldViolation, ProblemCode, ProblemDetails},
    state::AppState,
};
use axum::{
    extract::{
        rejection::{JsonRejection, QueryRejection},
        FromRequest, FromRequestParts, Json, Query, Request,
    },
    http::{request::Parts, StatusCode},
};
use garde::Validate;
use ng_gateway_types::auth::MIN_PASSWORD_CHARS;
use serde::de::DeserializeOwned;

/// Dynamic validation context injected from live `AppState` into every `garde` check.
#[derive(Clone, Debug)]
pub struct ValidationContext {
    /// Minimum password length policy (locked default: 15 Unicode chars, max 128).
    pub min_password_len: usize,
    /// Maximum allowed page size for list pagination endpoints.
    pub max_page_size: u32,
    /// Maximum allowed Wire Tap session TTL in seconds (hard ceiling: 1800s).
    pub max_wire_tap_ttl_secs: u32,
}

impl ValidationContext {
    /// Build a lightweight context snapshot from current live settings.
    pub fn from_state(state: &AppState) -> Self {
        let settings = state.settings.load();
        Self {
            min_password_len: settings
                .web
                .authentication
                .min_password_length
                .max(MIN_PASSWORD_CHARS), // Always enforce >= 15 chars baseline
            max_page_size: 500,
            max_wire_tap_ttl_secs: 1800,
        }
    }
}

/// JSON body extractor that deserializes via `serde_json` and validates via `garde`
/// using the live `ValidationContext`, mapping every failure cleanly to RFC 9457.
pub struct ValidatedJson<T>(pub T);

impl<T> FromRequest<AppState> for ValidatedJson<T>
where
    T: DeserializeOwned + Validate<Context = ValidationContext> + Send,
{
    type Rejection = ProblemDetails;

    async fn from_request(req: Request, state: &AppState) -> Result<Self, Self::Rejection> {
        let uri = req.uri().path().to_owned();
        let Json(payload) = Json::<T>::from_request(req, state)
            .await
            .map_err(|rej| map_json_rejection(rej, &uri))?;

        let ctx = ValidationContext::from_state(state);
        if let Err(report) = payload.validate_with(&ctx) {
            return Err(ProblemDetails::from_garde_report(report, &uri));
        }
        Ok(Self(payload))
    }
}

/// Query string extractor with the same `garde` dynamic context validation pipeline.
pub struct ValidatedQuery<T>(pub T);

impl<T> FromRequestParts<AppState> for ValidatedQuery<T>
where
    T: DeserializeOwned + Validate<Context = ValidationContext> + Send,
{
    type Rejection = ProblemDetails;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let uri = parts.uri.path().to_owned();
        let Query(query) = Query::<T>::from_request_parts(parts, state)
            .await
            .map_err(|rej| map_query_rejection(rej, &uri))?;

        let ctx = ValidationContext::from_state(state);
        if let Err(report) = query.validate_with(&ctx) {
            return Err(ProblemDetails::from_garde_report(report, &uri));
        }
        Ok(Self(query))
    }
}

/// Convert `garde::Report` nested field paths into structured RFC 9457 `errors[]`.
pub fn report_to_violations(report: garde::Report) -> Vec<FieldViolation> {
    report
        .iter()
        .map(|(path, err)| {
            let field = path.to_string();
            FieldViolation {
                field: if field.is_empty() { "$".to_owned() } else { field },
                code: "VALIDATION_FAILED".to_owned(),
                message: err.message().to_owned(),
            }
        })
        .collect()
}

fn map_json_rejection(rej: JsonRejection, instance: &str) -> ProblemDetails {
    match rej {
        JsonRejection::JsonDataError(err) => ProblemDetails::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            ProblemCode::ValidationFailed,
            "Invalid JSON payload structure or field type",
            err.body_text(),
        )
        .with_instance(instance),
        JsonRejection::JsonSyntaxError(err) => ProblemDetails::new(
            StatusCode::BAD_REQUEST,
            ProblemCode::MalformedJson,
            "Malformed JSON syntax",
            err.body_text(),
        )
        .with_instance(instance),
        JsonRejection::MissingJsonContentType(_) => ProblemDetails::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ProblemCode::UnsupportedMediaType,
            "Content-Type must be application/json",
            "Expected header `Content-Type: application/json`",
        )
        .with_instance(instance),
        JsonRejection::BytesRejection(err) => ProblemDetails::new(
            err.status(),
            if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
                ProblemCode::PayloadTooLarge
            } else {
                ProblemCode::BadRequest
            },
            "Request body rejected",
            err.body_text(),
        )
        .with_instance(instance),
        other => ProblemDetails::new(
            StatusCode::BAD_REQUEST,
            ProblemCode::BadRequest,
            "Invalid request body",
            other.body_text(),
        )
        .with_instance(instance),
    }
}

fn map_query_rejection(rej: QueryRejection, instance: &str) -> ProblemDetails {
    ProblemDetails::new(
        StatusCode::BAD_REQUEST,
        ProblemCode::InvalidQueryParams,
        "Invalid query parameters",
        rej.body_text(),
    )
    .with_instance(instance)
}
```

**DTO 动态 Context 校验示例**（强制 15 位最小口令 + 点位死区/上报间隔校验，零越界偷跑字段）：

```rust
use crate::extract::ValidationContext;
use garde::Validate;
use ng_gateway_types::{point_policy::DeadbandConfig, secret::SecretString};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Request payload for `PUT /api/v1/auth/password` or `PUT /api/v1/users/reset-password`.
#[derive(Debug, Deserialize, ToSchema, Validate)]
#[garde(context(ValidationContext))]
pub struct ChangePasswordRequest {
    /// Current user password (required for self-service password change).
    #[garde(skip)]
    pub old_password: Option<SecretString>,
    /// New password enforced against the locked >= 15 Unicode character baseline (max 128).
    #[garde(custom(validate_password_policy))]
    pub new_password: SecretString,
}

fn validate_password_policy(value: &SecretString, ctx: &ValidationContext) -> garde::Result {
    let chars = value.expose_secret().chars().count();
    if chars < ctx.min_password_len {
        return Err(garde::Error::new(format!(
            "password must be at least {} characters",
            ctx.min_password_len
        )));
    }
    if chars > 128 {
        return Err(garde::Error::new("password must not exceed 128 characters"));
    }
    Ok(())
}

/// Edge reporting policy attached to a southward point (strictly Deadband + Min/Max Intervals only).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, Validate)]
#[garde(context(ValidationContext))]
#[serde(rename_all = "camelCase")]
pub struct PointReportPolicyDto {
    /// Numeric deadband filter (`None`, `Absolute { threshold }`, `Percent { percent, range_span }`).
    #[garde(custom(validate_deadband))]
    pub deadband: DeadbandConfig,
    /// Minimum reporting interval in milliseconds (`0` disables rate throttling).
    #[garde(range(min = 0, max = 86_400_000))]
    pub min_report_interval_ms: u32,
    /// Maximum silent heartbeat interval in milliseconds (`0` disables forced heartbeat).
    #[garde(range(min = 0, max = 86_400_000), custom(validate_max_report_interval(&self.min_report_interval_ms)))]
    pub max_report_interval_ms: u32,
}

fn validate_deadband(deadband: &DeadbandConfig, _ctx: &ValidationContext) -> garde::Result {
    deadband.validate().map_err(garde::Error::new)
}

fn validate_max_report_interval(
    min_ms: &u32,
) -> impl FnOnce(&u32, &ValidationContext) -> garde::Result + '_ {
    move |max_ms, _ctx| {
        if *min_ms > 0 && *max_ms > 0 && *min_ms > *max_ms {
            return Err(garde::Error::new(
                "minReportIntervalMs must be <= maxReportIntervalMs",
            ));
        }
        Ok(())
    }
}
```

---

### 1.6 WebSocket 升级（`axum::extract::ws` 零拷贝 `Utf8Bytes`）、一次性 Ticket 与 Wire Tap 会话强绑定

完整承接并升级现网 [use-gateway-ws.ts](../../../ng-gateway-ui/apps/web-antd/src/shared/composables/use-gateway-ws.ts#L1-L200) 与 [streams/mod.rs](../../../ng-gateway-web/src/streams/mod.rs#L1-L250) 的安全握手体系，并与文档 12 第 8–9 章 100% 对齐：

1. **全站三条 WebSocket 端点清单**：
   - **`WS /api/v1/ws/monitor`**：南向设备/点位实时监控流（衔接文档 07 `SoA + Seqlock` 投影，要求 `PermissionScope::MonitorRead` 及目标设备/通道的实例级 `ResourceScope` 权限）；
   - **`WS /api/v1/ws/metrics`**：网关全局/单通道/单北向 App 实时指标推流（要求 `PermissionScope::MetricsGlobal` 或 `MetricsRead` + 实例级 `ResourceScope` 权限）；
   - **`WS /api/v1/ws/wire-tap/{session_id}`**：协议原始报文环形抓包实时推送流（**严格仅限 `SYSTEM_ADMIN`**，彻底删除一切降权 scope 绕过！）。
2. **零 URL 凭证泄漏 + `ListenerScheme` 同源校验 + `wiretap_session_id` 强绑定**：
   - 前端先携带 Bearer JWT 调用 **`POST /api/v1/auth/ws-ticket`**，请求体：
     ```json
     {
       "endpoint": "monitor" | "metrics" | "wire_tap",
       "wiretapSessionId": "<uuid, endpoint == 'wire_tap' 时必填>"
     }
     ```
   - 后端校验 `Origin` 必须与 **`ListenerScheme`（`http` / `https`）+ 请求 `Host` / HTTP/2 `:authority`** 严格同源（或显式命中 `web.allowed_ws_origins`）；
   - 若 `endpoint == "wire_tap"`：后端强制检查调用者具备 **`RoleCode::SystemAdmin`** 且目标 `wiretap_session_id` 存在，随后签发 30 秒有效期、单次消耗的高熵票据，并将 **`bound_resource_id: Some(wiretap_session_id)`** 写入 `AuthTicket`；
   - 前端以 `new WebSocket(wssUrl, ["ng-gateway-stream.v2", ticket.ticketProtocol])` 建连（URL 零凭据）；
   - 在 WS 升级握手 `consume()` 原子弹出票据时，强断言 5 项不变式全部成立方允许升级：
     1. `ticket.endpoint` 与当前路由精确匹配；
     2. 对于 `wire_tap`，**`ticket.bound_resource_id == Some(path_session_id)`**（彻底阻断将 A 会话票据复用到 B 会话！）；
     3. `Origin` 与 `ListenerScheme` 同源校验通过；
     4. `!ticket.session.is_cancelled()`（监听 `watch::Receiver<PolicyGeneration>` 与 `revocation_epoch`）；
     5. `now < ticket.expires_at`。
3. **Axum 0.8.9 零拷贝帧传输与背压流控**：
   - 使用 `axum::extract::ws::Message::Text(Utf8Bytes)` / `Message::Binary(Bytes)`，多订阅者扇出只需 `Utf8Bytes::clone()`（O(1) 原子引用计数递增，彻底取代旧 `ByteLease` / `BackingOwner`）；
   - `ws.protocols([STREAM_PROTOCOL]).max_frame_size(max_frame).max_message_size(max_msg)`；
   - 保留单连接 `Ack` 滑窗机制 + 客户端心跳超时检测 + 角色权限变更即时踢下线 + `shutdown.cancelled()` 发送 `CloseCode::Normal`。

---

### 1.7 静态 UI 托管（`rust-embed 8.13.0` / `ServeDir`）与 `/metrics` 端点

#### A. 静态 UI 双模式托管（替换 4,831 行旧 `ui-artifact`/`static_ui`）

| 托管模式 | 适用分发形态 | 实现机制 | 缓存与安全头策略 |
| --- | --- | --- | --- |
| **`WebUiMode::Filesystem`** | Docker 镜像（`/app/ui`）、本地开发 | `tower_http::services::ServeDir::new(&root).precompressed_br().precompressed_gzip().fallback(ServeFile::new(root.join("index.html")))` | `/assets/*`（带 Vite 内容哈希）：`Cache-Control: public, max-age=31536000, immutable`<br>`index.html` 与 SPA 回退：`Cache-Control: no-cache` |
| **`WebUiMode::Embedded`**（`--features ui-embedded`） | Homebrew / Linux 单二进制离线包 | `#[derive(RustEmbed)] #[folder = "ui-dist/"] struct EmbeddedUi;`（`rust-embed 8.13.0`）<br>1. 按 `Accept-Encoding` 优先匹配已预压 `{path}.br` / `{path}.gz`；<br>2. 用 `file.metadata.sha256_hash()` 直接拼出强 `ETag`，命中 `If-None-Match` 零拷贝返回 `304 Not Modified`；<br>3. 未命中文件且非 `/api/*`、`/healthz`、`/health/*`、`/metrics` 路径回退至 `index.html`；<br>4. `/api/*` 未匹配路径返回 RFC 9457 `404 NOT_FOUND`，**绝不回退返回 HTML！** | 同上，且统一通过 `SetResponseHeaderLayer` 注入：<br>`X-Content-Type-Options: nosniff`<br>`X-Frame-Options: SAMEORIGIN`<br>`Referrer-Policy: strict-origin-when-cross-origin`<br>`Content-Security-Policy`（无内联脚本，匹配 `vite.config.mts` 的 `injectAppLoading: 'module'`） |

> **品牌定制公开根路径保留**：公开端点 **`GET /branding.json`**、**`GET /branding/logo`**、**`GET /branding/favicon.ico`** 与 **`GET /favicon.ico`** 严格在静态 UI 回退服务之前注册，确保 `index.html` 与登录页定制标题/图标即时生效且零破坏现网前端。

#### B. `/metrics` 端点设计（`prometheus-client 0.26.0`，同端口、无鉴权、抗抓取放大）

- **挂载位置**：根路径 `GET /metrics`（与 `HEAD /metrics`），**不迁移至独立端口，也不添加任何认证中间件**（完全遵守锁定决策）。
- **端口跟随规则**：当 `web.tls.mode = "disabled"` 时通过 `http://<host>:8978/metrics` 拉取；当 TLS 开启且默认 `web.tls.allow_plaintext_http = false` 时，通过 `https://<host>:8979/metrics` 拉取。
- **底层实现与 4 重只读护栏（对齐文档 08/10）**：
  1. 迁移至官方 **`prometheus-client 0.26.0`**（零全局锁、强类型 `EncodeLabelSet`、零 `protobuf` 依赖），全量剔除 UC-35 的 7 组 `ng_gateway_resource_quota_*` 指标族；
  2. 延迟直方图收敛为 8 桶 `[0.005, 0.02, 0.05, 0.1, 0.25, 0.5, 2.0, 10.0]`；新增工业黄金低基数指标（`southward_channel_last_sample_timestamp_seconds`、`storage_sqlite_size_bytes`、`external_plugin_up` / `restarts_total`、`southward_point_filtered_total`、`memory_pressure_level`，并按文档 13 `R-11` 仅预留 `northward_disk_buffer_*` 命名空间）；严禁 `point_id`/`device_id` 进入标签；
  3. 仅开放 `GET`/`HEAD` 且挂载 `DefaultBodyLimit::max(0)` 拒收请求体；
  4. **1 秒只读内存单飞缓存（Single-Flight Coalescing）+ `Semaphore(8)` 并发上限 + 5s 编码超时**，响应头固定 `Cache-Control: no-store`、`X-Content-Type-Options: nosniff`，防止并发抓取放大 CPU。

```rust
use crate::state::SystemState;
use axum::{
    extract::State,
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};

/// Expose OpenMetrics 1.0 text metrics on the primary listener without authentication.
pub async fn prometheus_scrape(State(system): State<SystemState>) -> Response {
    match system.metrics.encode_openmetrics_cached().await {
        Ok(bytes) => (
            StatusCode::OK,
            [
                (
                    header::CONTENT_TYPE,
                    HeaderValue::from_static(
                        "application/openmetrics-text; version=1.0.0; charset=utf-8",
                    ),
                ),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
                (
                    header::X_CONTENT_TYPE_OPTIONS,
                    HeaderValue::from_static("nosniff"),
                ),
            ],
            bytes,
        )
            .into_response(),
        Err(err) => {
            tracing::warn!(error = %err, "Failed to encode OpenMetrics registry");
            (StatusCode::INTERNAL_SERVER_ERROR, "metrics scrape failed").into_response()
        }
    }
}
```

---

### 1.8 现网 22 模块 + 公开端点 100% 业务闭环路由清册（严防误杀）

为彻底消除重构期遗漏现网有效业务接口的风险，下表逐一锁定全站所有路由的规范路径、HTTP 方法、权限要求（对齐文档 04 `RoleGrant` / `PermissionScope` 与文档 08/12 `SYSTEM_ADMIN` 红线）及体量分档：

| # | 业务域 | 规范路由（统一 `/api/v1`；根公开例外单独标明） | 方法 | 鉴权与权限约束 | 备注 / 现网闭环说明 |
|---:|---|---|---|---|---|
| 1 | **基础设施 (公开根路径)** | `/healthz`、`/health/live`、`/health/ready`、`/metrics` | `GET` (`HEAD`) | 公开免鉴权、同端口 | 豁免 `ReadinessLayer`（`/health/ready` 内部报就绪态） |
| 2 | **Branding (公开根路径)** | `/branding.json`、`/branding/logo`、`/branding/favicon.ico`、`/favicon.ico` | `GET` | 公开免鉴权 | 100% 兼容 `index.html` 与登录前品牌展示 |
| 3 | **Branding (受保护管理)** | `/api/v1/branding/title`<br>`/api/v1/branding/logo`<br>`/api/v1/branding/favicon` | `PUT`<br>`POST`<br>`POST` | `SYSTEM_ADMIN` | **`/branding/logo` 独立 `10 MiB` BodyLimit**（不撞 `256 KiB` 限体）；`/favicon` 限 `256 KiB` |
| 4 | **认证与 WS 票据** | `/api/v1/auth/login`（公开，L1+L2 限流）<br>`/api/v1/auth/logout`<br>`/api/v1/auth/password`<br>`/api/v1/auth/ws-ticket` | `POST`<br>`POST`<br>`PUT`<br>`POST` | 登录公开；其余需有效 JWT（`ws-ticket` 对 `wire_tap` 强制 `SYSTEM_ADMIN` 且强绑定 `wiretap_session_id`） | 废除 `X-Gateway-Contract: boot`；强制最小密码 **15 位** |
| 5 | **用户与角色与菜单 (`identity`)** | `/api/v1/users` (`POST`/`PUT`)、`/list`、`/page`、`/detail/{id}`、`/{id}` (`DELETE`)、`/change-status` (`PUT`)<br>**`/api/v1/users/userinfo`** (`GET`)<br>**`/api/v1/users/reset-password`** (`PUT`)<br>**`/api/v1/users/{id}/roles`** (`GET`/`PUT`)<br>`/api/v1/roles` (`POST`/`PUT`)、`/list`、`/page`、`/detail/{id}`、`/{id}` (`DELETE`)、`/change-status` (`PUT`)<br>**`/api/v1/roles/{id}/permissions`** (`GET`/`PUT`)<br>`/api/v1/roles/{id}/menus` (`GET`/`PUT`)<br>`/api/v1/menus/all`、`/api/v1/menus/accessible` (`GET`) | 见左 | 对齐文档 04 完整细粒度 RBAC（`User`/`Role`/`Menu` 资源操作 + `user:reset_password` 等 Scope）；`userinfo` 仅需已认证 JWT | **`GET /api/v1/users/userinfo` 为 Vben 登录启动必调**；`roles/{id}/permissions` 直接读写 `role.permissions_json` (`Vec<RoleGrant>`，完整承接 **37 组资源 + 48 Scope + 实例级 `ResourceScope`**) |
| 6 | **南向通道 (`channel`)** | `/api/v1/channels` (`POST`/`PUT`)、`/list`、`/page`、`/detail/{id}`、`/{id}` (`DELETE`)、`/{id}/change-status` (`PUT`)、`/{id}/sub-devices` (`GET`)<br>**`/api/v1/channels/{id}/capabilities`** (`GET`，含按需 `/{capability_id}` `POST`)<br>**`/api/v1/channels/{id}/log-level`** (`GET`/`PUT`/`DELETE`)<br>`/api/v1/channels/{id}/snapshots` (`GET`)、`/snapshots/{sid}/diff` (`GET`)、`/snapshots/{sid}/rollback` (`POST`)<br>**`/api/v1/channels/{id}/import-devices/{preview,commit}`** (`POST`)<br>**`/api/v1/channels/{id}/import-device-points/{preview,commit}`** (`POST`) | 见左 | `Resource(Channel, *)` / `channel:*` Scope；`log-level` 需 `system:settings` 或 `Channel:Write` | 彻底废除两阶段审批与 `retained_driver_fields`；`import-*` 走 `ng-gateway-web/src/excel/` 独占引擎（32 MiB / 120s） |
| 7 | **IEC 61850 独立绑定** | **`/api/v1/channels/{id}/iec61850-bindings`** (`GET`/`PUT`)<br>**`/api/v1/channels/{id}/iec61850-bindings/{binding_id}`** (`DELETE`) | `GET`/`PUT`/`DELETE` | `Resource(Channel, Read/Write)` | 统一 `binding_kind: 'report_source' | 'goose_source'`（对齐文档 02/05），彻底替代 `retainedDriverFields` |
| 8 | **OPC UA Client 证书** | **`/api/v1/channels/{id}/opcua-client/certificate`** (`GET`)<br>**`/api/v1/channels/{id}/opcua-client/certificate.der`** (`GET`) | `GET` | `Resource(Channel, Read)` | 下载网关 OPC UA 客户端公钥供工业 PLC / Kepware 信任 |
| 9 | **设备 (`device`)** | `/api/v1/devices` (`POST`/`PUT`)、`/list`、`/page`、`/detail/{id}`、`/{id}` (`DELETE`)、`/change-status` (`PUT`)<br>**`/api/v1/devices/batch-delete`** (`POST`)、**`/api/v1/devices/clear`** (`POST`)<br>**`/api/v1/devices/{id}/import-points/{preview,commit}`** (`POST`)<br>**`/api/v1/devices/{id}/import-actions/{preview,commit}`** (`POST`) | 见左 | `Resource(Device, *)` / `device:*` Scope | `import-{points,actions}` 走 `ng-gateway-web/src/excel/` 单事务预览与提交（32 MiB / 120s） |
| 10 | **点位与动作 (`point` / `action`)** | `/api/v1/points` (`POST`/`PUT`)、`/list`、`/page`、`/detail/{id}`、`/{id}` (`DELETE`)、`/batch-delete` (`POST`)、`/clear` (`POST`)<br>`/api/v1/actions` (`POST`/`PUT`)、`/list`、`/page`、`/detail/{id}`、`/by-device/{id}` (`GET`)、`/{id}` (`DELETE`)、`/batch-delete` (`POST`)、`/clear` (`POST`) | 见左 | `Resource(Point/Action, *)` | 点位仅含 `DeadbandConfig` + `min_report_interval_ms` / `max_report_interval_ms` |
| 11 | **驱动目录与模板 (`driver`)** | `/api/v1/drivers/list`、`/page`、`/detail/{id}`、**`/metadata/{id}`**、`/referenced/{id}` (`GET`)<br>**`/api/v1/drivers/{id}/template/{entity}`** (`GET`，`entity ∈ {device,point,action,device-points}`)<br>**`/api/v1/drivers/probe`** (`POST`)、`/api/v1/drivers/install` (`POST`)、`/api/v1/drivers/{id}` (`DELETE`) | 见左 | 列表/元数据/模板需 `Resource(Driver, Read)`；**`/probe`、`/install`、`DELETE` 严格仅限 `SYSTEM_ADMIN`！** | `source_kind: 'builtin' | 'external_grpc'`；零执行静态解析 `.ngpkg` (`tar.zst`) |
| 12 | **插件目录 (`plugin`)** | `/api/v1/plugins/list`、`/page`、`/detail/{id}`、**`/metadata/{id}`**、`/referenced/{id}` (`GET`)<br>**`/api/v1/plugins/probe`** (`POST`)、`/api/v1/plugins/install` (`POST`)、`/api/v1/plugins/{id}/restart` (`POST`)、`/api/v1/plugins/{id}` (`DELETE`) | 见左 | 列表/元数据需 `Resource(Plugin, Read)`；**`/probe`、`/install`、`/restart`、`DELETE` 严格仅限 `SYSTEM_ADMIN`！** | `source_kind: 'builtin' | 'external_grpc'` |
| 13 | **北向 App 与订阅与设备树** | `/api/v1/northward-apps` (`POST`/`PUT`)、`/list`、`/page`、`/detail/{id}`、`/{id}` (`DELETE`)、`/{id}/change-status` (`PUT`)<br>**`/api/v1/northward-apps/{id}/log-level`** (`GET`/`PUT`/`DELETE`)<br>`/api/v1/northward-apps/{id}/snapshots` (`GET`)、`/snapshots/{sid}/diff` (`GET`)、`/snapshots/{sid}/rollback` (`POST`)<br>`/api/v1/northward-apps/{id}/subscriptions`（及 `/api/v1/northward-subs` CRUD/list/page/delete）<br>**`/api/v1/topology/device-tree`** (`GET`) | 见左 | `Resource(App, *)` / `northward_sub:*` | `GET /api/v1/topology/device-tree` 键集分页直击文档 05 覆盖索引，服务北向订阅与监控树 |
| 14 | **OPC UA Server 导出与 PKI** | **`/api/v1/northward-apps/{id}/opcua-server/export-points.xlsx`** (`GET`)<br>**`/api/v1/northward-apps/{id}/opcua-server/certificate`** (`GET`)<br>**`/api/v1/northward-apps/{id}/opcua-server/certificate.der`** (`GET`)<br>**`/api/v1/northward-apps/{id}/opcua-server/trust-list`** (`GET`/`POST` + `/{thumbprint}` `DELETE`) | 见左 | 读/导出需 `Resource(App, Read)`；信任列表增删需 `Resource(App, Write)` 或 `SYSTEM_ADMIN` | 补齐文档 06 X.509 客户端证书 `trusted`/`rejected` 管理闭环 |
| 15 | **X.509 证书预览** | **`/api/v1/certificates/preview`** (`POST`) | `POST` | `PermissionScope::CertificatePreview` | 解析 PEM/DER Subject/Issuer/SAN/SHA-256/Validity 供前端表单预览 |
| 16 | **Commissioning 内存工作台** | `/api/v1/commissioning/sessions` (`POST`)<br>`/api/v1/commissioning/sessions/{id}/candidates` (`GET`)<br>`/api/v1/commissioning/sessions/{id}/selection` (`PATCH`)<br>`/api/v1/commissioning/sessions/{id}/diff` (`GET`)<br>`/api/v1/commissioning/sessions/{id}/commit` (`POST`) | 见左 | `PermissionScope::EngineeringRead` / `EngineeringWrite` / `EngineeringPublish` | 纯内存 TTL 会话（~900 LOC），支持多源 Excel / 容错 SCL / 在线浏览；彻底剥离 NSD 合规审查 |
| 17 | **极简控制下发 (`control`)** | `/api/v1/control/write-point` (`POST`)、`/api/v1/control/execute-action` (`POST`)<br>`/api/v1/control/audits` (`GET`)、`/api/v1/control/audits/{operation_id}` (`GET`)、`/api/v1/control/audits/{operation_id}/cancel` (`POST`) | 见左 | `Resource(Point, WritePoint)` / `Resource(Action, DoAction)` / `control:*` | 对齐文档 02/05 `control_audit` 单表（含 `physical_target`、`phase_mask`、`outcome_unknown`/`crash_unknown`） |
| 18 | **宿主机网络 (`network` → `ng-netd`)** | **`/api/v1/network/capabilities`** (`GET`，返回 `{"supported": bool, ...}`)<br>其余 15 条有线/Wi-Fi/AP 路由（`/interfaces*`、`/wired/status`、`/wifi/*`、`/ap*`，1:1 代理至 `/run/ng-netd/api.sock`） | 见左 | `PermissionScope::NetworkAdmin` / `SYSTEM_ADMIN`（`capabilities` 对已认证用户只读放行供导航剪枝） | 无 `ng-netd` 时 `capabilities` 恒返 `200 {"supported": false}`，其余端点返 RFC 9457 `503 NETD_UNAVAILABLE` |
| 19 | **网络排障 (`net-debug`)** | `/api/v1/net-debug/ping`、`/api/v1/net-debug/tcp`、`/api/v1/net-debug/http` | `POST` | `SYSTEM_ADMIN` 或 `NetworkAdmin` | 含文档 08 SSRF 防线；非 root Linux 通过 `net.ipv4.ping_group_range` DGRAM ICMP 正常工作 |
| 20 | **系统健康、设置、日志与支持包 (`system`)** | **`/api/v1/system/health/resources`** (`GET`)<br>`/api/v1/system/settings` (`GET`)<br>**`/api/v1/system/settings/{collector,northward,southward,logging_runtime,logging_control,logging_output,logging_cleanup}`** (`GET`/`PATCH`)<br>**`/api/v1/system/logging-files/{list,download,cleanup}`** (`GET` / `POST` / `POST`)<br>**`/api/v1/system/support-bundle`** (`POST`，流式脱敏 ZIP) | 见左 | `health/resources`：`SYSTEM_ADMIN` 或 `SystemHealthRead`；设置/日志：`SystemSettings`；**`support-bundle` 严格仅限 `SYSTEM_ADMIN`** | 彻底剔除原 `not_implemented` `/settings/metrics` 死路由与本阶段排除的 `backup`/`audit-logs`/`config_gitops` |
| 21 | **协议报文抓包 (`wire-tap`)** | **`/api/v1/wire-tap/sessions`** (`POST`/`GET`)<br>`/api/v1/wire-tap/sessions/{id}` (`GET`/`DELETE`)<br>`/api/v1/wire-tap/sessions/{id}/stop` (`POST`)<br>**`/api/v1/wire-tap/sessions/{id}/export`** (`GET`，`?format=pcapng\|jsonl`)<br>`/api/v1/wire-tap/dissector/lua` (`GET`) | 见左 | **全员严格仅限 `SYSTEM_ADMIN`！** | 100% 对齐文档 12 会话模型（南向+北向双目标、TTL ≤ 1800s、TLS 明文端口强制归一化） |
| 22 | **实时 WebSocket (`ws`)** | **`WS /api/v1/ws/monitor`**<br>**`WS /api/v1/ws/metrics`**<br>**`WS /api/v1/ws/wire-tap/{session_id}`** | `GET` (Upgrade) | 一次性 `AuthTicket` + `Origin`/`ListenerScheme` 同源校验；`wire-tap` **严格仅限 `SYSTEM_ADMIN` + `wiretap_session_id` 强绑定** | 全部 WS 帧结构注册进 `utoipa` `components.schemas` |

---

## 2. RFC 9457 Problem Details 标准错误体系详细规范

### 2.1 标准 Wire Format 与完整 JSON Schema

所有 `4xx` / `5xx` HTTP 错误响应必须返回 `Content-Type: application/problem+json`（字符集 UTF-8），严格遵循 **IETF RFC 9457**，并在扩展成员中固定携带 `code`（`SCREAMING_SNAKE_CASE` 闭合枚举）、`trace_id` 及可选字段明细 `errors[]`：

```json
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "title": "ProblemDetails",
  "type": "object",
  "required": ["type", "title", "status", "detail", "instance", "code", "trace_id"],
  "properties": {
    "type": {
      "type": "string",
      "format": "uri",
      "description": "Stable problem type URI, e.g. https://ng-gateway.dev/problems/validation-failed"
    },
    "title": {
      "type": "string",
      "description": "Short, human-readable summary of the problem type (English canonical)."
    },
    "status": {
      "type": "integer",
      "minimum": 400,
      "maximum": 599,
      "description": "HTTP status code generated by the origin server."
    },
    "detail": {
      "type": "string",
      "description": "Human-readable explanation specific to this occurrence (sanitized for 5xx)."
    },
    "instance": {
      "type": "string",
      "description": "Request path that triggered the problem, e.g. /api/v1/channels/42"
    },
    "code": {
      "type": "string",
      "pattern": "^[A-Z][A-Z0-9_]*$",
      "description": "Closed machine-readable SCREAMING_SNAKE_CASE error code for i18n and branching."
    },
    "trace_id": {
      "type": "string",
      "description": "Correlated X-Request-Id / tracing span identifier for log lookup."
    },
    "retry_after_secs": {
      "type": "integer",
      "minimum": 1,
      "description": "Present on 429 / 503 responses mirroring Retry-After header."
    },
    "errors": {
      "type": "array",
      "description": "Field-level validation or hot-reload diagnostic items.",
      "items": {
        "type": "object",
        "required": ["field", "code", "message"],
        "properties": {
          "field": { "type": "string", "description": "JSON pointer/dot path, e.g. driver_config.port" },
          "code": { "type": "string", "pattern": "^[A-Z][A-Z0-9_]*$" },
          "message": { "type": "string" }
        }
      }
    }
  }
}
```

#### 典型报文示例

**示例 A：`422 Unprocessable Entity`（`garde 0.23.0` 字段级校验失败，前端直接标红对应表单项）**
```json
{
  "type": "https://ng-gateway.dev/problems/validation-failed",
  "title": "Request validation failed",
  "status": 422,
  "detail": "2 fields failed validation",
  "instance": "/api/v1/channels/12",
  "code": "VALIDATION_FAILED",
  "trace_id": "0194b8c1-7a3e-7c10-9a1f-4d2e8b70c311",
  "errors": [
    {
      "field": "connection_policy.connect_timeout_ms",
      "code": "OUT_OF_RANGE",
      "message": "greater than maximum of 60000"
    },
    {
      "field": "driver_config.port",
      "code": "VALIDATION_FAILED",
      "message": "TCP port must be in 1..=65535"
    }
  ]
}
```

**示例 B：`409 Conflict`（双缓冲热更新失败并已自动回滚，携带回滚诊断供 UI 弹窗展示）**
```json
{
  "type": "https://ng-gateway.dev/problems/hot-reload-rolled-back",
  "title": "Configuration hot-reload failed and rolled back",
  "status": 409,
  "detail": "Channel #12 failed to activate new driver config; previous snapshot #7 remains active",
  "instance": "/api/v1/channels/12",
  "code": "HOT_RELOAD_ROLLED_BACK",
  "trace_id": "0194b8c2-11a0-7f02-8c44-92a11c3f8820",
  "errors": [
    {
      "field": "driver_config.serial_port",
      "code": "DEVICE_OPEN_FAILED",
      "message": "serial device /dev/ttyS9 does not exist"
    }
  ]
}
```

**示例 C：`429 Too Many Requests`（`tower_governor 0.8.0` 或 `(client_ip, username)` 限流触发，同时返回 `Retry-After` 头）**
```json
{
  "type": "https://ng-gateway.dev/problems/rate-limited",
  "title": "Too many requests",
  "status": 429,
  "detail": "Login rate limit exceeded for (client_ip, username); retry after 12 seconds",
  "instance": "/api/v1/auth/login",
  "code": "RATE_LIMITED",
  "trace_id": "0194b8c2-4091-71a8-b502-77a010ee49d2",
  "retry_after_secs": 12
}
```

---

### 2.2 全域错误源到 HTTP 状态码与 `ProblemCode` 完整映射总表

在 `ng-gateway-web/src/error/mod.rs` 中定义闭合枚举 `ProblemCode`（导出至 OpenAPI `components.schemas.ProblemCode` 供前端 TypeScript `switch` 穷尽检查与 i18n 字典映射），承接 `ng-gateway-types::error` 六大分层领域错误：

| 错误来源类型 | 具体变体 / 场景 | HTTP 状态码 | `code` (`SCREAMING_SNAKE_CASE`) | 附加头 / `errors[]` | 对外 `detail` 脱敏策略 |
| --- | --- | :---: | --- | --- | --- |
| **`garde::Report`** | `ValidatedJson` / `ValidatedQuery` 校验失败（含密码 <15 位、Create 传 `"********"`） | `422` | `VALIDATION_FAILED` | 填充 `errors[]` 精确字段路径 | 返回校验失败字段总数 |
| **`axum::JsonRejection`** | 语法错误 (`JsonSyntaxError`) | `400` | `MALFORMED_JSON` | — | 返回行列号，不含敏感值 |
| **`axum::JsonRejection`** | 类型/缺字段 (`JsonDataError`) | `422` | `VALIDATION_FAILED` | 提取 serde path 填 `errors[]` | 返回字段类型不匹配摘要 |
| **`axum::JsonRejection`** | 非 `application/json` | `415` | `UNSUPPORTED_MEDIA_TYPE` | — | 固定说明 |
| **`DefaultBodyLimit` / Multipart** | 请求体、Logo (>10 MiB) 或上传包 (>32 MiB) 超限 | `413` | `PAYLOAD_TOO_LARGE` | — | 返回允许的最大字节数 |
| **`AuthError`** | `InvalidCredentials` | `401` | `INVALID_CREDENTIALS` | `Cache-Control: no-store` | 统一模糊文案，防账号枚举 |
| **`AuthError`** | `InvalidSession` / 缺失或过期 JWT | `401` | `SESSION_EXPIRED` | `WWW-Authenticate: Bearer` | 固定说明 |
| **`AuthError`** | `PasswordChangeRequired`（首启强制改密） | `403` | `PASSWORD_CHANGE_REQUIRED` | — | 提示先完成密码修改 |
| **`AuthError` / `RbacError`** | `Forbidden` / 非 `SYSTEM_ADMIN` 调 `/probe`·Wire Tap·Support Bundle / WS 同源或票据绑定不匹配 | `403` | `PERMISSION_DENIED` | — | 不暴露缺失的具体内部角色名 |
| **`AuthError`** | `LastAdministrator` | `409` | `LAST_ADMIN_PROTECTED` | — | 说明至少保留一名启用管理员 |
| **`tower_governor` / `LoginAccountIpLimiter`** | L1 IP 限流 / L2 `(client_ip, username)` 限流 / Argon2id 信号量超时 | `429` | `RATE_LIMITED` | `Retry-After: <secs>` + `retry_after_secs` | 提示冷却秒数 |
| **`ConfigError` / `DomainError`** | 实体不存在（Channel/Device/Point/App/User/WireTapSession 等） | `404` | `RESOURCE_NOT_FOUND` | — | 仅返回资源类型，防越权探测 |
| **`ConfigError` / `DomainError`** | 名称/Key 唯一冲突、独占串口被占用或乐观锁 `version` 过期 | `409` | `RESOURCE_CONFLICT` / `RESOURCE_IN_USE` / `VERSION_CONFLICT` | — | 提示冲突键或版本过期需刷新 |
| **`ConfigError`** | 双缓冲热更新失败并自动回滚旧快照（若回切亦失败则标 `CHANNEL_ROLLBACK_DEGRADED`） | `409` | `HOT_RELOAD_ROLLED_BACK` / `CHANNEL_ROLLBACK_DEGRADED` | 填充 `errors[]` 激活故障项 | 如实标明 `previousRuntimePreserved` |
| **`ConfigError` / `DriverError`** | 配置业务规则不合法（端口/死区/区间/jq 表达式编译拒收） | `422` | `CONFIGURATION_INVALID` | 尽量提供 `field` | 返回业务规则错误原因 |
| **`ControlError`** | 写控制拒绝（不可写/越界/设备离线/通道禁用/SBO 冲突） | `422` | `CONTROL_WRITE_REJECTED` | — | 携带 `WritePointErrorKind` |
| **`DriverError` / `PluginError`** | 驱动/外部插件调用超时或通道连接超时 | `504` | `UPSTREAM_TIMEOUT` | — | 返回超时毫秒数 |
| **`PluginError`** | 外部 gRPC-UDS 插件进程宕机或未就绪 | `503` | `EXTERNAL_PLUGIN_UNAVAILABLE` | `Retry-After: 3` | 返回插件 ID 与重启状态 |
| **`NetdError`** | `ng-netd` 未安装 / `/run/ng-netd/api.sock` 不存在 / 容器降级 | `503` | `NETD_UNAVAILABLE` | — | 说明宿主机网络守护进程未运行 |
| **`NetdError`** | `ng-netd` Wi-Fi/AP 参数无效或无线网卡不支持（不含原始配置文件行） | `422` | `NETWORK_CONFIG_INVALID` | — | 返回脱敏后的安全网卡限制原因 |
| **`StorageError`** | `EntityNotFound` | `404` | `RESOURCE_NOT_FOUND` | — | 安全实体类型名 |
| **`StorageError`** | SQLite `UNIQUE` / `FOREIGN KEY` 约束违反 | `409` | `RESOURCE_CONFLICT` | — | 映射为可读业务冲突，**不泄 SQL** |
| **`StorageError`** | SQLite `SQLITE_BUSY` / 写池超时 / `MemoryPressure` Level 1/2 软熔断 | `503` | `STORAGE_BUSY` / `MEMORY_PRESSURE_SHED` | `Retry-After: <secs>` | 提示稍后重试，**不泄 SQL** |
| **`StorageError` / Unknown** | 数据库未就绪 / 损坏 / 未知内部故障 | `500` | `INTERNAL_ERROR` | — | **仅返通用提示 + `trace_id`**，全量落日志 |
| **`TimeoutLayer`** | HTTP 请求全局超时 | `408` | `REQUEST_TIMEOUT` | — | 固定说明 |
| **`ReadinessLayer`** | 网关启动中或停机排空中 | `503` | `SERVICE_UNAVAILABLE` | `Retry-After: 2` | 提示服务尚未就绪 |

> **安全红线（5xx 零信息泄漏）**：所有 `500 INTERNAL_ERROR` 在 `IntoResponse` 内部以 `tracing::error!(trace_id = %trace_id, error = ?source, "Unhandled server error")` 记录完整因果链，向客户端返回的 `detail` 严格固定为 `"An unexpected internal error occurred. Provide trace_id to the administrator."`，杜绝任何 SQL 语句、磁盘绝对路径、堆栈或凭证片段外泄。

---

### 2.3 彻底废除 `X-Gateway-Contract: boot` 头与旧双轨包装

本次切换同步清除所有历史双轨痕迹：
1. **后端彻底删除**：
   - 删除 [ng-gateway-web/src/api/boot/mod.rs#L48-L59](../../../ng-gateway-web/src/api/boot/mod.rs#L48-L59) 中的 `ApiBootGuard` 守卫与 `SDK_BOOT_CONTRACT` 常量；
   - 删除 [ng-gateway-web/src/response/mod.rs#L17-L79](../../../ng-gateway-web/src/response/mod.rs#L17-L79) 中的 `WebResponse<T> { code, message, data }` 信封结构、`response/handler.rs` 的 `RetainedHandler` 及 `response/error.rs` 的旧错误结构；
   - 所有 REST 成功端点直接返回语义化状态码 + 纯净 JSON 实体（`200 OK` 返回对象或 `PageResult<T>`、`201 Created` 返回新建实体、`204 No Content` 用于无返回体的删除/状态切换/登出）。
2. **数值精度契约现代化**：
   - 普通页码（`page: u32`, `page_size: u32`）、超时毫秒、端口、重试次数等处于 IEEE-754 安全整数（`<= 2^53 - 1`）内的字段，**全部使用标准 JSON `number`**，彻底消除前端 [channel-update.ts#L22-L28](../../../ng-gateway-ui/apps/web-antd/src/api/core/channel-update.ts#L22-L28) 的 `decimalMilliseconds()` 与 `page: String(page.currentPage)` 胶水代码；
   - 仅真正超出 53 位精度的高频计数器（如总字节数 `u64`）或纳秒时间戳，显式标注 `#[schema(value_type = String, format = "uint64")]`。

---

## 3. `utoipa 6.0.0` + `openapi-typescript` 全自动前后端契约链设计（零 Monorepo 循环依赖）

### 3.1 端到端零漂移契约流水线（子进程隔离 + `@vben/types/openapi` 单向 DAG）

```mermaid
flowchart LR
    subgraph Rust["Rust 单一真源 (crates/ng-gateway-web)"]
        DTO["dto/*.rs\n#[derive(ToSchema, Validate)]"]
        RT["routes/*.rs\nOpenApiRouter + routes!()"]
        WS["dto/ws_frames.rs\nWS 帧注册入 components.schemas"]
        BIN["bin/ng-openapi-export.rs\n独立轻量导出二进制"]
        DTO --> RT --> BIN
        WS --> BIN
    end

    BIN -->|"cargo xtask openapi export\n(经子进程 --bin ng-openapi-export\nxtask 零库依赖 ng-gateway-web!)"| SPEC["docs/api/openapi.v1.json\n(确定性键序 OpenAPI 3.1)"]
    RT -->|"utoipa-scalar 0.4.0\n(开发/按开关挂载)"| SCALAR["/api/v1/docs\n交互式 API 文档"]
    SPEC -->|"openapi-typescript\n(pnpm-workspace.yaml catalog)"| TS["ng-gateway-ui/packages/types/src/generated/openapi.d.ts\n(唯一生成文件, 经 @vben/types/openapi 单向导出)"]
    TS --> PKG["packages/types & packages/effects\n(metrics/monitor/network/logging 零循环依赖)"]
    TS --> CLIENT["apps/web-antd/src/api/client.ts\nopenapi-fetch 强类型客户端 + RFC 9457 中间件"]
    CLIENT --> VUE["apps/web-antd Vue 3 页面 & Pinia Store\nvue-tsc --noEmit 编译期零漂移"]
```

### 3.2 Rust 侧 `utoipa 6.0.0` + `utoipa-axum 0.3.0` + `utoipa-scalar 0.4.0` 落地规范

1. **路由即文档（零人工同步列表）**：每个路由子模块返回 `OpenApiRouter<AppState>`，通过 `utoipa_axum::routes!(...)` 宏同时完成 Axum 路由注册与 OpenAPI Path 收集：

```rust
use crate::{
    dto::{
        channel::{
            ChannelCreateRequest, ChannelDetailDto, ChannelPageQuery, ChannelUpdateRequest,
        },
        PageResult,
    },
    error::ProblemDetails,
    extract::{ValidatedJson, ValidatedQuery},
    state::AppState,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use ng_gateway_types::id::ChannelId;
use utoipa_axum::{router::OpenApiRouter, routes};

/// Register standard channel management endpoints into both Axum and OpenAPI 3.1.
pub fn standard_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(page_channels, create_channel))
        .routes(routes!(get_channel, update_channel, delete_channel))
        .routes(routes!(change_channel_status, list_channel_sub_devices))
        .routes(routes!(get_channel_capabilities))
        .routes(routes!(
            get_channel_log_level,
            set_channel_log_level,
            clear_channel_log_level
        ))
        .routes(routes!(
            list_channel_snapshots,
            diff_channel_snapshot,
            rollback_channel_snapshot
        ))
}

/// Paginate configured southward channels.
#[utoipa::path(
    get,
    path = "/channels/page",
    tag = "Southward / Channels",
    params(ChannelPageQuery),
    responses(
        (status = 200, description = "Paginated channels", body = PageResult<ChannelDetailDto>),
        (status = 401, description = "Unauthorized", body = ProblemDetails),
        (status = 422, description = "Invalid query", body = ProblemDetails),
    ),
    security(("bearer_jwt" = []))
)]
async fn page_channels(
    State(state): State<AppState>,
    ValidatedQuery(query): ValidatedQuery<ChannelPageQuery>,
) -> Result<Json<PageResult<ChannelDetailDto>>, ProblemDetails> {
    let page = state.southward.channels.page(query.into()).await?;
    Ok(Json(page.into()))
}

/// Create a channel in a single atomic step (persist + hot-activate).
#[utoipa::path(
    post,
    path = "/channels",
    tag = "Southward / Channels",
    request_body = ChannelCreateRequest,
    responses(
        (status = 201, description = "Channel created and activated", body = ChannelDetailDto),
        (status = 409, description = "Name conflict or hot-reload rolled back", body = ProblemDetails),
        (status = 422, description = "Validation failed", body = ProblemDetails),
    ),
    security(("bearer_jwt" = []))
)]
async fn create_channel(
    State(state): State<AppState>,
    ValidatedJson(req): ValidatedJson<ChannelCreateRequest>,
) -> Result<(StatusCode, Json<ChannelDetailDto>), ProblemDetails> {
    let created = state.southward.channels.create(req.into()).await?;
    Ok((StatusCode::CREATED, Json(created.into())))
}
```

2. **WebSocket 协议帧与强类型 RBAC 模型同源挂载进 `components.schemas`**：
   在 `ng-gateway-web/src/openapi/mod.rs` 的 `#[derive(OpenApi)]` 声明中，将全部 WebSocket 实时帧类型（`WsMonitorClientFrame`, `WsMonitorServerFrame`, `WsMetricsClientFrame`, `WsMetricsServerFrame`, `WsWireTapClientFrame`, `WsWireTapServerFrame`）、强类型 RBAC 契约（`RoleGrant`, `PermissionScope`, `EntityType`, `Operation`, `ResourceScope`）、`ProblemDetails`、`ProblemCode`、`FieldViolation` 与 `DeliveryPolicyMode` 全部显式挂入 `components(schemas(...))`。前端统一从 `@vben/types/openapi` 导入，**不引入 `ts-rs` 双引擎**。
3. **交互式文档挂载（`utoipa-scalar 0.4.0`）**：
   ```rust
   use axum::{routing::get, Json, Router};
   use utoipa::openapi::OpenApi;
   use utoipa_scalar::{Scalar, Servable};

   /// Mount Scalar UI at `{prefix}/docs` and raw OpenAPI 3.1 JSON at `{prefix}/openapi.json`.
   pub fn docs_routes<S: Clone + Send + Sync + 'static>(prefix: &str, spec: OpenApi) -> Router<S> {
       let json_spec = spec.clone();
       Router::new()
           .merge(Scalar::with_url(format!("{prefix}/docs"), spec))
           .route(
               &format!("{prefix}/openapi.json"),
               get(move || async move { Json(json_spec.clone()) }),
           )
   }
   ```
   - 默认开发态 `web.openapi_docs_enabled = true`；生产部署默认关闭（或仅对管理员开放）。

---

### 3.3 `cargo xtask openapi export/check`（子进程隔离）、`@vben/types/openapi` 单向导出与 `openapi-fetch` 客户端

1. **进程隔离约束（严禁 `xtask` 库依赖 `ng-gateway-web`，对齐文档 03 C-11）**：
   - `crates/ng-gateway-xtask/Cargo.toml` **绝对禁止**直接添加 `ng-gateway-web` 依赖（否则拖入整套 Axum/SeaORM/Rustls 依赖树，导致 `xtask` 冷编译从 `< 4s` 恶化到 `> 60s`）；
   - `crates/ng-gateway-web/src/bin/ng-openapi-export.rs` 仅在纯内存中构造确定性键序的 OpenAPI 3.1 JSON（无需数据库、无需网络），经命令行参数 `--out <path>` 输出；
   - **`cargo xtask openapi export`** 依次执行：
     1. 子进程执行 `cargo run --locked -p ng-gateway-web --bin ng-openapi-export -- --out docs/api/openapi.v1.json`；
     2. 执行 `pnpm --dir ng-gateway-ui exec openapi-typescript ../docs/api/openapi.v1.json -o packages/types/src/generated/openapi.d.ts --alphabetize`；
   - **`cargo xtask openapi check`**（PR CI 强制门禁）：将上述两步输出至临时目录，与仓内 `docs/api/openapi.v1.json` 和 **`ng-gateway-ui/packages/types/src/generated/openapi.d.ts`** 逐字节 `diff`，发现漂移立即报明确 diff 并以非零码退出。
2. **修复 Monorepo 循环依赖与 `pnpm-workspace.yaml` Catalog 注册（根治 C-09 & C-15）**：
   - 实地确认 `packages/types/src/{metrics,monitor,network}.ts` 与 `packages/effects/layouts/src/widgets/preferences/blocks/logging/{log-download-modal,logging-files}.vue` 均直接消费契约类型。pnpm workspace 拓扑为 `@vben/web-antd → @vben/layouts → @vben/types`，**若将 `openapi.d.ts` 放在 `apps/web-antd/`，将立刻破坏单向 DAG 并引爆 `vsh check-circular` 与 `pnpm build:antd` 崩溃！**
   - **唯一正解**：将 `openapi.d.ts` 落盘至 **`ng-gateway-ui/packages/types/src/generated/openapi.d.ts`**，并在 [ng-gateway-ui/packages/types/package.json](../../../ng-gateway-ui/packages/types/package.json) 替换旧 `"./generated/ws-*"` 导出为：
     ```json
     {
       "exports": {
         ".": { "types": "./src/index.ts", "default": "./src/index.ts" },
         "./openapi": { "types": "./src/generated/openapi.d.ts" },
         "./monitor": { "types": "./src/monitor.ts" },
         "./metrics": { "types": "./src/metrics.ts" },
         "./ws": { "types": "./src/ws.ts" },
         "./global": { "types": "./global.d.ts" }
       }
     }
     ```
   - 在 [ng-gateway-ui/pnpm-workspace.yaml](../../../ng-gateway-ui/pnpm-workspace.yaml) 的 `catalog:` 中注册 **`openapi-typescript`** 与 **`openapi-fetch`**（在 `packages/types` 或根 `devDependencies` 引用 `"openapi-typescript": "catalog:"`，在 `apps/web-antd/package.json` 的 `dependencies` 引用 `"openapi-fetch": "catalog:"`），同步更新 `pnpm-lock.yaml` 与 Docker 离线 `/pnpm/store` 缓存，并确保 `apps/web-antd/build/verify-offline.mjs` 离线资产校验通过。
3. **前端生成脚本（挂于 `ng-gateway-ui/package.json` 根脚本，统一调用单源产物）**：
   ```json
   {
     "scripts": {
       "api:gen": "openapi-typescript ../docs/api/openapi.v1.json -o packages/types/src/generated/openapi.d.ts --alphabetize",
       "api:check": "openapi-typescript ../docs/api/openapi.v1.json -o packages/types/src/generated/openapi.d.ts.tmp --alphabetize && diff -u packages/types/src/generated/openapi.d.ts packages/types/src/generated/openapi.d.ts.tmp && rm -f packages/types/src/generated/openapi.d.ts.tmp",
       "test:unit": "vitest run --dom"
     }
   }
   ```
4. **全新 `openapi-fetch` 客户端与 RFC 9457 拦截器（`ng-gateway-ui/apps/web-antd/src/api/client.ts`）**：

```ts
import type { Middleware } from 'openapi-fetch';
import createClient from 'openapi-fetch';
import type { components, paths } from '@vben/types/openapi';

import { useAppConfig } from '@vben/hooks';
import { preferences } from '@vben/preferences';
import { useAccessStore } from '@vben/stores';
import { message } from 'ant-design-vue';

import { $t } from '#/locales';
import { useAuthStore } from '#/store';

export type ProblemDetails = components['schemas']['ProblemDetails'];
export type ProblemCode = components['schemas']['ProblemCode'];
export type FieldViolation = components['schemas']['FieldViolation'];

/** Strongly typed error carrying RFC 9457 metadata for toast and form field highlighting. */
export class GatewayProblemError extends Error {
  readonly problem: ProblemDetails;
  readonly status: number;

  constructor(problem: ProblemDetails, status: number) {
    super(problem.detail || problem.title);
    this.name = 'GatewayProblemError';
    this.problem = problem;
    this.status = status;
  }

  get code(): ProblemCode {
    return this.problem.code;
  }

  get traceId(): string {
    return this.problem.trace_id;
  }

  get fieldErrors(): FieldViolation[] {
    return this.problem.errors ?? [];
  }
}

const { apiURL } = useAppConfig(import.meta.env, import.meta.env.PROD);

const gatewayMiddleware: Middleware = {
  async onRequest({ request }) {
    const accessStore = useAccessStore();
    if (accessStore.accessToken) {
      request.headers.set('Authorization', `Bearer ${accessStore.accessToken}`);
    }
    request.headers.set('Accept-Language', preferences.app.locale);
    // Explicitly NO `X-Gateway-Contract: boot` header!
    return request;
  },

  async onResponse({ request, response }) {
    if (response.ok) return response;

    // Parse RFC 9457 Problem Details safely
    const contentType = response.headers.get('content-type') ?? '';
    let problem: ProblemDetails | null = null;
    if (
      contentType.includes('application/problem+json') ||
      contentType.includes('application/json')
    ) {
      try {
        problem = (await response.clone().json()) as ProblemDetails;
      } catch {
        problem = null;
      }
    }

    // Handle 401 session expiry (skip login endpoint itself)
    if (response.status === 401 && !new URL(request.url).pathname.endsWith('/auth/login')) {
      const accessStore = useAccessStore();
      const authStore = useAuthStore();
      if (accessStore.accessToken) {
        accessStore.setAccessToken(null);
        await authStore.clearSession();
      }
    }

    // Handle first-boot forced password change
    if (response.status === 403 && problem?.code === 'PASSWORD_CHANGE_REQUIRED') {
      const authStore = useAuthStore();
      authStore.mustChangePassword = true;
    }

    const fallback: ProblemDetails = problem ?? {
      type: 'about:blank',
      title: response.statusText || 'Request failed',
      status: response.status,
      detail: response.statusText || `HTTP ${response.status}`,
      instance: new URL(request.url).pathname,
      code: 'INTERNAL_ERROR',
      trace_id: response.headers.get('x-request-id') ?? '',
    };

    // Suppress generic toast when caller handles 422 field-level errors or silent probes
    if (!request.headers.has('X-Silent-Error')) {
      const i18nKey = `errors.codes.${fallback.code}`;
      const localized = $t(i18nKey);
      const text = localized !== i18nKey ? localized : fallback.detail;
      message.error(fallback.trace_id ? `${text} (${fallback.trace_id.slice(0, 8)})` : text);
    }

    throw new GatewayProblemError(fallback, response.status);
  },
};

// Paths generated by `OpenApiRouter::nest("/api/v1", ...)` already start with `/api/v1/...`.
// Derive origin-only `baseUrl` (empty string for same-origin relative `apiURL`) to prevent
// double-prefixing `/api/v1/api/v1/...`.
const apiOrigin = /^https?:\/\//i.test(apiURL) ? new URL(apiURL).origin : '';

export const apiClient = createClient<paths>({
  baseUrl: apiOrigin,
});
apiClient.use(gatewayMiddleware);
```

### 3.4 CI 契约防漂移守卫、`.npmrc` 覆写、根目录单测与 Git Submodule 双仓协同规范

1. **CI 覆写 `.npmrc`（根治 C-15）**：[ng-gateway-ui/.npmrc](../../../ng-gateway-ui/.npmrc#L1) 为国内开发机配置了 `registry=https://registry.npmmirror.com`，在 GitHub Actions 美区 Runner 易触发间歇性 502 抖动；所有 CI 工作流（`ci-pr.yml` / `ci-nightly.yml` / `release.yml`）中的前端与 `openapi-drift` Job **必须统一注入环境变量 `npm_config_registry: https://registry.npmjs.org`**。
2. **前端单测命令唯一入口（根治 C-10）**：`ng-gateway-ui/apps/web-antd/package.json` **不存在** `test:unit` 脚本，Vitest 入口仅定义在根 [ng-gateway-ui/package.json#L37](../../../ng-gateway-ui/package.json#L37)；CI 与本地统一执行根目录命令 **`pnpm --dir ng-gateway-ui test:unit`**，严禁调用 `pnpm --filter @vben/web-antd test:unit`。
3. **Git Submodule 双仓提交规范（根治 C-15）**：因 `ng-gateway-ui` 为独立 Git Submodule（`.gitmodules` 指向 `ng-gateway-ui.git`），在长期集成分支 `refactor/v1` 与后续日常开发中，凡修改 Rust Web API/DTO 的 PR **必须严格按两步顺序提交**：
   - **Step A（先推子模块）**：在主仓运行 `cargo xtask openapi export` 生成最新的 `docs/api/openapi.v1.json` 与 `ng-gateway-ui/packages/types/src/generated/openapi.d.ts` → 在 `ng-gateway-ui` 子模块提交 `packages/types/src/generated/openapi.d.ts` 及配套前端改动并 **`git push` 到远端 `refactor/v1`（或特性分支）**；
   - **Step B（再推主仓）**：在主仓提交 Rust 变更、`docs/api/openapi.v1.json` 与更新后的 `ng-gateway-ui` gitlink 指针 → 发起主仓 PR，确保 GitHub Actions `actions/checkout (submodules: recursive)` 能正确检出子模块 commit 并通过 `cargo xtask openapi check`。
4. **CI `openapi-drift` + `ui-check` 门禁示例（替代 4,443 行自研 `CT007`）**：

```yaml
env:
  npm_config_registry: https://registry.npmjs.org

steps:
  - name: Verify OpenAPI 3.1 JSON & packages/types/src/generated/openapi.d.ts have zero drift
    run: cargo xtask openapi check
  - name: Verify Vue + TypeScript strict compilation against @vben/types/openapi
    run: pnpm --dir ng-gateway-ui --filter @vben/web-antd run typecheck
  - name: Run frontend unit tests (root package.json script)
    run: pnpm --dir ng-gateway-ui test:unit
```

---

## 4. `ng-gateway-ui` 逐目录 / 逐文件破坏式改造详单

### 4.1 明确保持不变清单（严格冻结边界）

以下目录与核心底座在本次重构中 **100% 保持原封不动**，严禁删除、重命名或大改框架结构：

| 冻结对象 | 精确路径 | 保持不变说明 |
| --- | --- | --- |
| **6 个闲置 Vben 模板壳体（绝对不动！）** | `ng-gateway-ui/apps/web-ele/`<br>`ng-gateway-ui/apps/web-naive/`<br>`ng-gateway-ui/apps/web-tdesign/`<br>`ng-gateway-ui/apps/backend-mock/`<br>`ng-gateway-ui/playground/`<br>`ng-gateway-ui/docs/` | **严格遵守锁定红线：绝对不动，零增删改！** Docker 与 CI 继续通过 `pnpm --filter @vben/web-antd build` 仅构建目标应用 |
| **Vue Vben Admin v5.5.9 主框架** | `ng-gateway-ui/packages/@core/`、`packages/effects/`、`packages/styles/`、`packages/utils/`、`apps/web-antd/src/layouts/` | 维持现有布局、主题、多语言与 VxeGrid 封装；仅将 `packages/types/src/{metrics,monitor,network}.ts` 与 `packages/effects/layouts/.../logging/*.vue` 的类型导入切换至 `@vben/types/openapi` |
| **WS 一次性 Ticket 鉴权核心** | [use-gateway-ws.ts](../../../ng-gateway-ui/apps/web-antd/src/shared/composables/use-gateway-ws.ts#L1-L431) | 保留 `POST /api/v1/auth/ws-ticket` + `Sec-WebSocket-Protocol` 传票 + `wss://` 自适应 + Ack 滑窗流控；扩展支持 `'wire_tap'`（传入必填 `wiretapSessionId` 并连接 `/api/v1/ws/wire-tap/{session_id}`）并切换至 `@vben/types/openapi` 类型 |
| **独立 Commissioning 批量导入工作台** | [views/southward/commissioning/index.vue](../../../ng-gateway-ui/apps/web-antd/src/views/southward/commissioning/index.vue) 及工作台子页 | 保留面向 OPC UA / Modbus / S7 / IEC 104 / IEC 61850 离线/在线发现与批量导入的工作台骨架，API 精确对齐文档 02 的 5 条纯内存 TTL 会话接口，彻底剥离 NSD 合规审查与配额耦合 |

---

### 4.2 精确删除清单（Zero-Mercy Deletion）

| 删除模块 | 精确路径与文件清单 | 删除行数 | 联动清理点 |
| --- | --- | ---: | --- |
| **1. UC-35 配额控制台页面** | `apps/web-antd/src/views/maintenance/resource-quotas/` 全部 18 文件：<br>`index.vue` (1,369)、`recovery.vue` (281)、`modules/{quota-overview.vue (2,137), quota-alarms.vue (996), presentation.ts (980), use-quota-console.ts (956), quota-app-queue-editor.vue (838), quota-edit-drawer.vue (603), quota-policy-table.vue (402), quota-app-delivery.vue (391), quota-diagnostics.vue (369), quota-resource-directory.vue (314), quota-channel-state.vue (241), use-quota-scope-selection.ts (206), process-lifecycle.vue (153), quota-archived-app-history.vue (147), use-workbook-quota-fields.ts (76), quota-scope-picker.vue (68)}` | **-10,527** | — |
| **2. 配额 API、单测与路由** | [api/core/resource-quota.ts](../../../ng-gateway-ui/apps/web-antd/src/api/core/resource-quota.ts) (1,074)<br>[api/core/resource-alarms.ts](../../../ng-gateway-ui/apps/web-antd/src/api/core/resource-alarms.ts) (192)<br>`tests/unit/views/maintenance/resource-quotas/` 全部文件 (3,239)<br>[router/routes/core.ts#L11-L12](../../../ng-gateway-ui/apps/web-antd/src/router/routes/core.ts#L11-L12) & [#L71-L82](../../../ng-gateway-ui/apps/web-antd/src/router/routes/core.ts#L71-L82)<br>[router/guard.ts#L13-L16](../../../ng-gateway-ui/apps/web-antd/src/router/guard.ts#L13-L16), [#L55-L68](../../../ng-gateway-ui/apps/web-antd/src/router/guard.ts#L55-L68), [#L147-L155](../../../ng-gateway-ui/apps/web-antd/src/router/guard.ts#L147-L155) | **-4,675** | 同步删除 `locales/langs/{zh-CN,en-US}/page.json` 中 `maintenance.resourceQuotas` 节；后端菜单种子 `id: 20` 改为 `/maintenance/system-health` 且在 `sea-orm-migration` 中补充存量库幂等 `UPDATE menu` 迁移（防老库升级点击 404） |
| **3. 两阶段 CRUD 审批与 `retainedDriverFields`** | `apps/web-antd/src/views/southward/channel/modules/widgets/edit-review.vue` (751)<br>[edits.ts](../../../ng-gateway-ui/apps/web-antd/src/views/southward/channel/modules/widgets/edits.ts) (168)<br>[channel-update.ts](../../../ng-gateway-ui/apps/web-antd/src/api/core/channel-update.ts) 中 `retainedDriverFields` / `decimalMilliseconds` (131) | **-1,050** | 同步移除 `channel/index.vue`、`form.vue`、`sub-device-manager.vue`、`point-manager.vue`、`action-manager.vue` 中所有 `useGridEdits` / `<EditReview>` / `driverIntent()` |
| **4. NSD / 工程合规审查页与 E2E** | `apps/web-antd/src/views/southward/commissioning/iec61850/engineering-nsd.vue` (249)<br>`engineering-namespace.vue` (395)<br>`engineering-presence.vue` (134)<br>[ied-contract.vue](../../../ng-gateway-ui/apps/web-antd/src/views/southward/commissioning/iec61850/ied-contract.vue) (845)<br>`ied-contract-evidence.vue` (224)<br>[tests/e2e/iec61850-nsd.spec.ts](../../../ng-gateway-ui/apps/web-antd/tests/e2e/iec61850-nsd.spec.ts) | **-2,000+** | 清理 [engineering.vue](../../../ng-gateway-ui/apps/web-antd/src/views/southward/commissioning/iec61850/engineering.vue#L55-L85) 中 NSD/Contract Tab 引用；精简 `api/core/engineering.ts` |
| **5. 旧契约生成物与类型单测** | `apps/web-antd/src/api/generated/*.d.ts` (144 文件)<br>`packages/types/src/generated/*.d.ts` (6 旧文件)<br>`packages/effects/layouts/src/widgets/preferences/blocks/logging/generated/*.d.ts` (5 文件)<br>`apps/web-antd/tests/types/*.ts` (78 文件) | **-24,500+** | 全部由单一 **`packages/types/src/generated/openapi.d.ts`**（`@vben/types/openapi`）取代 |

---

### 4.3 精确改造清单（逐文件改造规格）

#### ① 请求拦截器、表单级 RFC 9457 报错高亮与 `packages/*` 类型单向收敛
- **文件**：
  - [apps/web-antd/src/api/request.ts](../../../ng-gateway-ui/apps/web-antd/src/api/request.ts) → 替换为 `src/api/client.ts`（见 3.3 节）+ 保留轻量 `downloadBlob()` 辅助函数供 Support Bundle ZIP / PcapNG / 日志 ZIP / Excel 模板与点表流式下载使用；
  - [packages/types/src/{metrics,monitor,network}.ts](../../../ng-gateway-ui/packages/types/src/metrics.ts) 与 `packages/effects/layouts/src/widgets/preferences/blocks/logging/{log-download-modal,logging-files}.vue` → 全部改从 `@vben/types/openapi`（或 `./generated/openapi`）读取类型，彻底消除旧 `./generated/*.d.ts` 依赖。
- **表单错误精准绑定辅助（`src/shared/composables/use-problem-form.ts`）**：
  - 提交表单捕获 `GatewayProblemError` 且 `err.status === 422` 含 `fieldErrors` 时，遍历 `err.fieldErrors` 自动调用 `formApi.setFieldError(violation.field, violation.message)` 将校验错误精准标红在具体控件下方。

#### ② Channel / Device / Point / Action 恢复单步直接 CRUD + 双缓冲热更新诊断 + 快照回滚 + Excel 快捷导入
- **受影响文件**：
  - [views/southward/channel/index.vue](../../../ng-gateway-ui/apps/web-antd/src/views/southward/channel/index.vue)、`modules/widgets/{form,sub-device-manager,point-manager,action-manager,sub-device-form,point-form,action-form}.vue`
  - `api/core/{channel,device,point,action,driver,opcua-client,opcua-server,certificate,user,role,menu,branding,system-settings}.ts`
- **具体改造动作**：
  1. 彻底移除 `provide(edits, ...)`、`useGridEdits()`、`<EditReview />` 与 `readHead()` 预审调用；点击「保存 / 删除 / 启停」直接调用单步 `POST / PUT / DELETE` 接口；
  2. 编辑提交附带 `version` 乐观锁字段（并发冲突返回 `409 VERSION_CONFLICT`）；
  3. **双缓冲热更新错误展示**：当触发 `409 HOT_RELOAD_ROLLED_BACK` 或 `CHANNEL_ROLLBACK_DEGRADED` 时弹窗不关闭，在表单顶部渲染 `<Alert type="error">` 如实展示旧快照是否保持运行及 `problem.errors[]` 具体激活错误项；
  4. **配置快照回滚抽屉**：在通道与北向 App 操作栏提供「配置快照」按钮，对接 `GET /api/v1/{channels,northward-apps}/{id}/snapshots`、`GET .../snapshots/{sid}/diff` 与 `POST .../snapshots/{sid}/rollback`；
  5. **完整保留全部现网业务闭环入口**：
     - 模板下载与 Excel 快捷导入：对接 `GET /api/v1/drivers/{id}/template/{entity}` 与 8 条 `/import-{devices,device-points,points,actions}/{preview,commit}`；
     - 通道与北向 App 动态日志 TTL 调级：保留 `GET/PUT/DELETE /api/v1/{channels,northward-apps}/{id}/log-level` 与偏好设置中的 `system/settings/*`、`system/logging-files/{list,download,cleanup}`；
     - OPC UA Client/Server 证书与 PKI 信任列表：保留 `opcua-client/{certificate,certificate.der}`、`opcua-server/{export-points.xlsx,certificate,certificate.der,trust-list}` 与 `POST /api/v1/certificates/preview`；
     - RBAC 角色权限与用户管理：完整对接 `GET /api/v1/users/userinfo`、`PUT /api/v1/users/reset-password`、`GET/PUT /api/v1/users/{id}/roles`、`GET/PUT /api/v1/roles/{id}/permissions`（基于强类型 `Vec<RoleGrant>` 动态渲染 37 组资源操作 + 48 Scope + 实例级作用域）；
  6. **点位表单边缘治理字段（严格遵守宪章围栏）**：在 `point-form.vue` 新增可折叠「边缘数据治理」分组，**仅包含**：
     - `deadband.kind` (`none | absolute | percent`)、`deadband.threshold` / `deadband.percent`、`deadband.rangeSpan`（百分比死区量程跨度）；
     - `minReportIntervalMs`（最小上报间隔 ms）与 `maxReportIntervalMs`（最大静默心跳间隔 ms）；
     - **严禁出现**已排除的 `outOfRangePolicy` / `bitMask` / `bitShift`。

#### ③ `"********"` 敏感凭证哨兵语义统一支持（与文档 08 §2.5 100% 统一）
- **受影响文件**：
  - [shared/dynamic-schema/index.ts](../../../ng-gateway-ui/apps/web-antd/src/shared/dynamic-schema/index.ts#L85-L135) & `types.ts`
  - 新增公共组件 `shared/components/secret-input.vue`
  - `views/southward/channel/modules/widgets/form.vue` & `views/northward/app/modules/widgets/form.vue`
- **交互与提交契约（覆盖嵌套对象与数组节点如 `opcua-server.users[].password`）**：
  1. 后端 `FieldNode` 声明 `sensitive?: boolean`，`mapField()` 自动映射为 `SecretInput` 控件；
  2. **常量定义**：`export const SECRET_SENTINEL = '********';`；
  3. **四态契约与后端文档 08 精确对齐**：
     - **创建（POST）**：不得提交 `"********"`（后端返回 `422 VALIDATION_FAILED`），必须输入新明文或留空可选字段；
     - **编辑保持原凭证（PUT/PATCH）**：后端详情接口对已设 AES-256-GCM 密文统一返回 `"********"`，控件显示只读加密占位态「已配置凭证（未修改将保持原值）」+ `[修改]` / `[清空]` 按钮；用户未点修改时，**无论透传 `"********"` 还是省略该键，后端均 100% 保留 SQLite 中原密文不变**（数组元素按业务键如 `username` 精准匹配保原！）；
     - **更新凭证**：点击 `[修改]` 进入 `InputPassword` 键入新明文提交，后端用新 Nonce 重新加密落库；
     - **清空凭证**（可选字段）：点击 `[清空]` 显式提交 `null`，后端清空密文（必填字段传 `null` 返 `422`）；
  4. **校验器适配**：`buildRuleForNode()` 对编辑态下的 `SECRET_SENTINEL` 视为满足 `required` 且跳过格式校验，杜绝保存误拦。

#### ④ 北向 App 表单恢复策略编辑（仅实现当前 `LatestOnly` + 预留 P2 扩展位）
- **受影响文件**：[views/northward/app/modules/widgets/form.vue#L494-L518](../../../ng-gateway-ui/apps/web-antd/src/views/northward/app/modules/widgets/form.vue#L494-L518) 与 `views/northward/app/modules/schemas/form.ts`。
- **具体改造动作**：
  1. 移除第 495 行 `v-if="type === FormOpenType.CREATE"`，使投递与内存队列容量（`queueCapacity`、背压丢弃策略等）在**新建与编辑态均开放修改**（单 App 轻量热重启生效）；
  2. 删除第 504–512 行指向旧 `page.maintenance.resourceQuotas.apps.editor.appFormNote` 的 `<Alert>`；
  3. 仅在表单组件结构上保留 `DeliveryPolicySection` + OpenAPI `DeliveryPolicyMode` 联合类型（当前唯一活跃模式为 `latest_only`，**不实现、不展示**属于 P2 的 `disk_store_and_forward` 磁盘配额与补传参数表单，待 P2 落地时平滑扩展）。

#### ⑤ 驱动与插件列表页适配 `source_kind: 'builtin' | 'external_grpc'`
- **受影响文件**：[views/southward/driver/index.vue](../../../ng-gateway-ui/apps/web-antd/src/views/southward/driver/index.vue)、[views/northward/plugin/index.vue](../../../ng-gateway-ui/apps/web-antd/src/views/northward/plugin/index.vue)、`widgets/install.vue`。
- **具体改造动作**：
  - 按跨文档统一字段 **`sourceKind`**（`builtin` | `external_grpc`）分流渲染：
    - `builtin`：标签展示「内置静态」，隐藏安装/卸载/二进制路径列，保留协议版本、支持能力与点表模板下载（`GET /api/v1/drivers/{id}/template/{entity}`）；
    - `external_grpc`：展示独立进程 PID、连接状态 (`running | restarting | stopped`)、累计重启次数、独立 cgroup 内存占用、Ed25519 验签状态，并仅对 **`SYSTEM_ADMIN`** 开放「上传外部 `.ngpkg` 插件包（`/probe` + `/install`）」、「重启子进程」、「卸载」操作。

#### ⑥ `ng-netd` 不可用时的平滑降级隐藏（统一 `GET /api/v1/network/capabilities`）
- **受影响文件**：[router/access.ts](../../../ng-gateway-ui/apps/web-antd/src/router/access.ts#L50-L85)、[views/maintenance/network/index.vue](../../../ng-gateway-ui/apps/web-antd/src/views/maintenance/network/index.vue#L1-L160)。
- **双层平滑降级设计（与文档 02 100% 统一）**：
  1. **菜单级动态隐藏（第一道防线）**：`generateAccess()` 启动拉取用户菜单与权限时，并行调用 **`GET /api/v1/network/capabilities`**（耗时 < 5ms）；当返回 **`supported === false`**（Docker / K8s / macOS / 未装 `ng-netd` 的轻量节点）时，`router/access.ts` 在构建 `accessibleMenus` 时自动剔除 `path === '/maintenance/network'` 节点；
  2. **路由直达兜底（第二道防线）**：若用户通过书签直接访问 `/maintenance/network`，`network/index.vue` 读取同一 `GET /api/v1/network/capabilities`，当 `supported === false` 时渲染中性说明卡片（`Empty` +「当前部署环境未启用宿主机网络守护进程 `ng-netd`（`/run/ng-netd/api.sock`），宿主机网卡/Wi-Fi/AP 管理已自动降级隐藏」），绝不发无效写请求、绝不弹 500 红色报错！

#### ⑦ Playwright E2E Harness 同步瘦身（根治 C-16）
- 改造 [apps/web-antd/tests/e2e/gateway.ts](../../../ng-gateway-ui/apps/web-antd/tests/e2e/gateway.ts) 与 `apps/web-antd/package.json` `test:e2e` 脚本：
  - 移除旧 `api/generated/commissioning-*.d.ts` 导入与通过 `node:sqlite` 直写已删表 `commissioning_draft` / `commissioning_source` / `gateway_boot` 的胶水代码；
  - 移除对已废除 `NG_TEST_NATIVE_ARTIFACT_DIR` cohort 与 `--cohort-path-file` 的依赖，改为直接接收 `NG_E2E_GATEWAY_BIN` 单静态二进制路径与独立临时目录。

---

### 4.4 精确新增功能页面与组件详单

#### ① 单页只读「系统健康与资源水位」面板（取代 15,202 LOC 配额控制台，100% 对齐文档 10）
- **路径与路由**：`apps/web-antd/src/views/maintenance/system-health/index.vue`（路由 `/maintenance/system-health`，复用并迁移原菜单种子 `id: 20`，图标 `mdi:heart-pulse`）。
- **数据来源**：每 5 秒轮询（失焦暂停）**`GET /api/v1/system/health/resources`**（无锁 `ArcSwap<ResourceHealthSnapshot>`，零编辑表单、零 2PC、零配额配置入口）+ 可选接入 `WS /api/v1/ws/metrics` 实时曲线。
- **核心区块（纯只读、~380 LOC）**：
  1. **顶栏身份与快捷诊断区**：网关版本 / 运行硬件档位（`constrained` / `standard` / `high`）/ 连续运行时长 / 上一轮退出取证（`clean | failed | unconfirmed_crash`）/ 顶栏操作按钮：**仅「导出诊断支持包 (Support Bundle)」（仅 `SYSTEM_ADMIN` 可见，零 `.ngbak` 热备按钮！）**；
  2. **宿主机与进程物理资源水位卡片（4 列进度条）**：进程 CPU 占用、物理 RSS vs `effectiveSoftLimitBytes`（含 Level 0/1/2 物理软熔断徽标与近期状态切换日志）、数据分区磁盘占用（高亮 `< 15%` 告警）、SQLite 主库 `ng-gateway.db` 与 `-wal` 字节体积；
  3. **采集与北向运行总览表**：南向在线通道/设备/活跃点位率（每通道标注 `sourceKind: 'builtin' | 'external_grpc'`）、北向在线 App 率、实时队列深度与背压丢弃计数；
  4. **外部 gRPC-UDS 插件进程健康表**：插件名、PID、存活状态、重启次数、独立 cgroup 内存水位。

#### ② IEC 61850 独立绑定表管理 UI（终结 `retainedDriverFields` 的根本解法，100% 对齐文档 02/05）
- **路径与入口**：`apps/web-antd/src/views/southward/channel/modules/widgets/iec61850-bindings.vue`（在通道列表对 `driver_type === 'iec61850'` 的行展示「61850 绑定表」操作按钮，进入独立抽屉）。
- **后端 API（100% 统一）**：
  - `GET /api/v1/channels/{id}/iec61850-bindings?kind=report_source|goose_source&page=1&page_size=50`
  - `PUT /api/v1/channels/{id}/iec61850-bindings`（按 `binding_kind: 'report_source' | 'goose_source'` 批量/增量原子提交，走双缓冲预校验热更新）
  - `DELETE /api/v1/channels/{id}/iec61850-bindings/{binding_id}`（单条删除并热更新）
- **UI 能力**：分页 VxeGrid 分别管理 **MMS 报告源（`report_source`）** 与 **GOOSE 订阅源（`goose_source`）**，支持关键字搜索、启停开关、单条删除、导出 JSON 及跳转到纯 SCL Commissioning 工作台导入（彻底无 NSD 合规审查）。

#### ③ 一键诊断支持包（Support Bundle）下载模态框（100% 对齐文档 12，仅 `SYSTEM_ADMIN`）
- **路径与入口**：`apps/web-antd/src/views/maintenance/system-health/modules/support-bundle-modal.vue`（仅向 `SYSTEM_ADMIN` 渲染入口）。
- **后端 API**：`POST /api/v1/system/support-bundle`（流式 `application/zip`，带 `Content-Disposition: attachment; filename="ng-gateway-support-<host>-<ts>.zip"`）。
- **UI 表单参数**：
  - 日志时间窗口：`15 分钟` / `30 分钟（默认）` / `2 小时` / `24 小时`；
  - 通道日志过滤：可选多选特定故障通道；
  - 附带项勾选：`[x] 脱敏拓扑与配置`、`[x] SQLite 健康与 /metrics 快照`、`[ ] 附带当前选定的活跃/保留 Wire Tap 会话快照（wiretap_session_ids）`；
  - 安全声明 Banner：「所有密码、Token、私钥、JWT 密钥与 URL 凭据均在服务端强制三道防线自动脱敏为 `[REDACTED]`，且硬排除 `secrets/` 与 `data/state/`，可安全发给技术支持」；
  - 展示流式下载状态与已接收字节数，支持 `AbortController` 随时取消。

#### ④ 协议原始报文环形抓包（Wire Tap）实时控制台 UI（100% 对齐文档 12 会话模型，仅 `SYSTEM_ADMIN`）
- **路径与入口**：`apps/web-antd/src/views/southward/channel/modules/widgets/wire-tap-console.vue`（嵌入通道与北向 App 监控抽屉的「报文抓包 / Wire Tap」Tab，**严格仅对 `SYSTEM_ADMIN` 可见**）。
- **后端 API + WS（100% 对齐文档 12）**：
  - `POST /api/v1/wire-tap/sessions`：创建并激活会话（支持 `target_kind: 'southward_channel' | 'northward_app'`、`target_id`、`ttl_secs ∈ [10, 1800]`、`max_bytes`、`snaplen`、`direction_filter`、`device_id`、`redact_credentials`）；
  - `GET /api/v1/wire-tap/sessions` / `GET /api/v1/wire-tap/sessions/{id}`：列举 `Active` 与 `Retained` 会话、实时帧数/丢帧/脱敏计数与剩余 TTL；
  - `POST /api/v1/wire-tap/sessions/{id}/stop`：停止热路径采集，进入 `Retained` 保留窗便于从容分析与导出；
  - `DELETE /api/v1/wire-tap/sessions/{id}`：立即停止并释放环形缓冲区（热路径 `WireTapSlot` 原子开关归零，零日常开销）；
  - `POST /api/v1/auth/ws-ticket`（`{"endpoint": "wire_tap", "wiretapSessionId": "<uuid>"}`）→ **`WS /api/v1/ws/wire-tap/{session_id}`**：实时订阅该会话微批协议报文帧；
  - `GET /api/v1/wire-tap/sessions/{id}/export?format=pcapng|jsonl&normalize_ports=true&serial_mode=wrapped|raw`：一键下载可在 Wireshark 零畸形包打开的 `.pcapng` 或 `.jsonl` 文件；
  - `GET /api/v1/wire-tap/dissector/lua`：一键下载官方配套串口 Wireshark Lua 脚本 `ng_gateway_serial.lua`。
- **UI 交互细节**：
  - 顶部控制栏：`[新建抓包会话]` / `[停止采集]` / `[释放会话]`、实时 TTL 剩余倒计时进度条、方向过滤（`全部 / TX / RX`）、关键字十六进制高亮搜索、`[暂停滚屏]`、`[导出 PCAPNG]`、`[导出 JSONL]`、`[下载串口 Lua Dissector]`；
  - 若勾选关闭凭据脱敏排查认证报文，强制弹窗二次确认并同时提交 `redact_credentials: false` + `acknowledge_unredacted_risk: true`；
  - 主体表格（虚拟滚动，固定最多渲染 500 帧防浏览器卡顿）：序号、毫秒时间（含与上一帧间隔 `Δms`）、`TX`/`RX` 彩色徽章、字节长、截断/脱敏标记、16 字节对齐等宽 Hex 转储与可读 ASCII 预览。

---

## 5. 统一端口 `8978` (HTTP) / `8979` (HTTPS) 与默认关闭明文 HTTP 全量改造清单

本次彻底消除全仓 `5678/5679` 与 `8978/8979` 端口分裂，并将 **`[web.tls].allow_plaintext_http = false`**（启用 TLS 后默认关闭明文 `8978`）同步贯彻到所有配置模板、容器编排、健康探针与文档：

### 5.1 精确文件逐项改造矩阵

| 分类 | 精确文件路径与定位 | 现网值 | 改造后目标值 |
| --- | --- | --- | --- |
| **Rust 默认配置** | 现网 [ng-gateway-domain/src/settings.rs#L2375-L2377](../../../ng-gateway-domain/src/settings.rs#L2375-L2377) → 重构迁入 **`crates/ng-gateway-common/src/settings/web.rs`** | `port_default() = 5678`<br>`WebTls::default_port() = 5679`<br>`router_prefix = "/api"`<br>始终同时绑定 HTTP + HTTPS | `port_default() = 8978`<br>`WebTls::default_port() = 8979`<br>`router_prefix = "/api/v1"`<br>`[web.tls].allow_plaintext_http = false`；同步更新单测 |
| **仓库根配置** | [gateway.toml#L251](../../../gateway.toml#L251), [#L270](../../../gateway.toml#L270)<br>[gateway.toml.bak#L116](../../../gateway.toml.bak#L116), [#L138](../../../gateway.toml.bak#L138) | `port = 5678`<br>`[web.tls] port = 5679` | `port = 8978`<br>`router_prefix = "/api/v1"`<br>`[web.tls] mode = "disabled", port = 8979, allow_plaintext_http = false`（删除冗余 `gateway.toml.bak`） |
| **Docker 镜像与模板** | [deploy/docker/gateway.Dockerfile#L221](../../../deploy/docker/gateway.Dockerfile#L221), [#L282-L287](../../../deploy/docker/gateway.Dockerfile#L282-L287)<br>[deploy/docker/resources/gateway.toml#L216](../../../deploy/docker/resources/gateway.toml#L216)<br>[deploy/docker/resources/sdk-reference.toml#L6](../../../deploy/docker/resources/sdk-reference.toml#L6)<br>[deploy/docker/scripts/package-offline.sh#L208-L209](../../../deploy/docker/scripts/package-offline.sh#L208-L209) | `EXPOSE 5678` / `5679`<br>注释误写 `8878`<br>`port = 5678`<br>`-p "${GATEWAY_HTTP_PORT}:5678"` | `EXPOSE 8978` / `8979`<br>修正健康检查为 `8978`（非 root `USER 10001:10001`）<br>`port = 8978`、`allow_plaintext_http = false`<br>`-p "${GATEWAY_HTTP_PORT}:8978"` / `-p "${GATEWAY_HTTPS_PORT}:8979"` |
| **Docker Compose & Prometheus** | [deploy/compose/docker-compose.single.yaml#L14-L15](../../../deploy/compose/docker-compose.single.yaml#L14-L15)<br>[docker-compose.observability.yaml#L45-L46](../../../deploy/compose/docker-compose.observability.yaml#L45-L46)<br>[docker-compose.offline.yaml#L6-L7](../../../deploy/compose/docker-compose.offline.yaml#L6-L7)<br>[bench/docker-compose.yaml#L36-L37](../../../deploy/compose/bench/docker-compose.yaml#L36-L37)<br>[prometheus.yml#L33](../../../deploy/compose/observability/prometheus/prometheus.yml#L33), [prometheus.host.yml#L23](../../../deploy/compose/observability/prometheus/prometheus.host.yml#L23) | `8978:5678` / `8979:5679`<br>`gateway:5678`<br>`host.docker.internal:5678` | 全部容器内端口改为 `8978:8978` / `8979:8979`（并补挂 `gateway-secrets:/app/secrets` 持久化卷）<br>环境变量名 `GATEWAY_WS_PORT` 正名为 `GATEWAY_HTTPS_PORT`<br>Prometheus target 统一为 `gateway:8978` / `host.docker.internal:8978` |
| **Helm Chart（含 TLS 探针与 Monitor 自适应！）** | [deploy/helm/ng-gateway/values.yaml#L120-L121](../../../deploy/helm/ng-gateway/values.yaml#L120-L121), [#L261-L269](../../../deploy/helm/ng-gateway/values.yaml#L261-L269)<br>[templates/configmap.yaml#L208-L210](../../../deploy/helm/ng-gateway/templates/configmap.yaml#L208-L210)<br>[templates/deployment.yaml#L86-L140](../../../deploy/helm/ng-gateway/templates/deployment.yaml#L86-L140)<br>[templates/service.yaml#L16-L36](../../../deploy/helm/ng-gateway/templates/service.yaml#L16-L36)<br>`templates/{servicemonitor,podmonitor}.yaml`<br>[deploy/helm/ng-gateway/README.md#L217-L221](../../../deploy/helm/ng-gateway/README.md#L217-L221) | `httpPort: 5678`, `httpsPort: 5679`<br>`config.web.port: 5678`, `tls.port: 5679`<br>探针与 ServiceMonitor 硬编码 `port: http` | 全部默认端口改为 `8978` / `8979`；<br>新增 `config.web.tls.allowPlaintextHttp: false`；<br>**关键修复**：在 `deployment.yaml`、`service.yaml`、`servicemonitor.yaml` 与 `podmonitor.yaml` 中计算 `$httpEnabled := or (not $tlsEnabled) (default false $web.tls.allowPlaintextHttp)`——仅当 `$httpEnabled` 时暴露 `http: 8978`，否则探针与 Prometheus Monitor 自动切换 `scheme: HTTPS` + `port: https`！ |
| **Linux 包与产线 SOP** | [deploy/linux/resources/gateway.toml#L216-L262](../../../deploy/linux/resources/gateway.toml#L216-L262)<br>[deploy/linux/scripts/hooks/postinstall.sh#L193-L198](../../../deploy/linux/scripts/hooks/postinstall.sh#L193-L198)<br>[deploy/linux/scripts/runtime/verify-image.sh#L165](../../../deploy/linux/scripts/runtime/verify-image.sh#L165)<br>[deploy/linux/scripts/factory/FLASH-SOP.md#L124](../../../deploy/linux/scripts/factory/FLASH-SOP.md#L124) | 端口已是 `8978` / `8979`，但未说明启用 TLS 后明文关闭行为 | 保持 `8978` / `8979`；`gateway.toml` 补充 `[web.tls].allow_plaintext_http = false` 与 `router_prefix = "/api/v1"`；`postinstall.sh` 与 `verify-image.sh` 根据 `[web.tls]` 自适应检查 `http://127.0.0.1:8978/health/ready` 或 `https://127.0.0.1:8979/health/ready` |
| **Homebrew 分发** | [deploy/homebrew/resources/gateway.toml#L204-L249](../../../deploy/homebrew/resources/gateway.toml#L204-L249)<br>[deploy/homebrew/Formula/ng-gateway.rb.tmpl#L135-L140](../../../deploy/homebrew/Formula/ng-gateway.rb.tmpl#L135-L140) | 已为 `8978` / `8979` | `gateway.toml` 补充 `[web.tls].allow_plaintext_http = false`；Caveats 注明启用 TLS 后 `8978` 默认关闭 |
| **前端开发与测试** | [ng-gateway-ui/apps/web-antd/vite.config.mts#L35-L50](../../../ng-gateway-ui/apps/web-antd/vite.config.mts#L35-L50)<br>[tests/e2e/gateway.ts](../../../ng-gateway-ui/apps/web-antd/tests/e2e/gateway.ts)<br>[ng-gateway-web/tests/unit/tls/](../../../ng-gateway-web/tests/unit/tls/crypto.rs#L21) | `target: 'http://localhost:5678'`<br>单测写死 `5678` | `const target = process.env.VITE_GATEWAY_TARGET ?? 'http://localhost:8978'`（支持自签 HTTPS 开发 `secure: false`）；E2E harness 与单测统一至 `8978/8979` 且增加“TLS 开启且 `allow_plaintext_http = false` 时 8978 拒绝连接”专项用例 |
| **项目文档** | [README.md#L71-L80](../../../README.md#L71-L80), [#L153](../../../README.md#L153)<br>[README.zh-CN.md#L71-L80](../../../README.zh-CN.md#L71-L80), [#L157](../../../README.zh-CN.md#L157)<br>[deploy/README.md#L114-L211](../../../deploy/README.md#L114-L211) | `-p 8978:5678` / `-p 8979:5679`<br>`port = 5679` | 全部统一为 `-p 8978:8978` / `-p 8979:8979` 与 `8978/8979` 说明，并补充 `[web.tls].allow_plaintext_http = false` 安全说明 |

---

## 6. 零返工分阶段前后端联调计划（`Stage 2`–`Stage 6`）与可验证验收清单

### 6.1 对齐 v4.0 零返工 7 阶段路线图的实施与联调里程碑

为彻底杜绝“先基于旧类型/旧表结构编写 Axum 与 UI，待强类型和 SeaORM 2.0 落地后再全部返工第二遍”的结构性浪费，本文档前后端改造严格对齐总纲（[文档 00](00-master-redesign-plan.md)）的 **v4.0 零返工 7 阶段拓扑**：先在 `Stage 2 (S2.6)`、`Stage 3 (S3.1–S3.2)` 与 `Stage 4 (S4.3)` 定型全部上游强类型、存储与核心领域服务，再于 **`Stage 4 (S4.5–S4.6)` 一次性写对 `ng-gateway-web` 与 `ng-gateway-ui`（Write Once, Zero Rework）**，随后于 `Stage 5 (S5.3–S5.4)` 补齐 P1 运维面板与全平台打包，最终在 `Stage 6 (S6.1)` 通过 28 条精选 Playwright E2E 签收 GA。

```mermaid
flowchart LR
    PRE["零返工前置地基 (已定型)\nS2.6: types(强类型/RBAC/RFC9457)\nS3.1-S3.2: storage(21表/AES-GCM/Argon2id 15位)+8978/8979\nS4.3: core(单步CRUD/双缓冲热更/极简控制/ng-netd)"]
    S45["Stage 4 (S4.5)\n一次性写对 ng-gateway-web\nAxum 0.8.9 + utoipa 6.0 + garde 0.23\n+ 22 模块 + RFC 9457 + ng-openapi-export\n+ 删 5 Web Fork & 3 空壳 Crate"]
    S46["Stage 4 (S4.6 · UI-First)\nng-gateway-ui 同步改造\n@vben/types/openapi + 删 15.2k 配额页\n+ 单步 CRUD/闭环回归 + 不动 6 Vben 壳体"]
    S53["Stage 5 (S5.3 & S5.4)\nP1 Support Bundle + Wire Tap\n后端路由与 UI 控制台联调\n+ Docker/Helm/deb/rpm 端口与 TLS 探针"]
    S61["Stage 6 (S6.1)\n28 条精选 Playwright E2E\n+ TLS 关明文 + UI-First 合入 main\n+ v1.0.0 GA 签收"]

    PRE --> S45 --> S46 --> S53 --> S61
```

| 阶段 / 会话 | 后端交付件 | 前端交付件 | 联调退出门禁（Exit Gate） |
| --- | --- | --- | --- |
| **零返工前置地基**<br/>*(`Stage 2 S2.6`, `Stage 3 S3.1–S3.2`, `Stage 4 S4.3`)* | • **`S2.6`**：落地 `ng-gateway-types`（强类型 ID/逻辑 `Uid`/`Patch<T>`/完整 37 组资源+48 Scope+实例级 RBAC/RFC 9457 领域错误/死区与心跳/唯一纯串 `EncryptedSecret`）；<br>• **`S3.1–S3.2`**：落地 `ng-gateway-storage`（SeaORM 2.0 21 核心 `STRICT` 表/2 保护触发器、`iec61850_channel_binding`、`config_snapshot`、菜单种子 `id: 20` 迁移、AES-256-GCM 7 处密文+逻辑 `uid` AAD、Argon2id 15 位最小密码）与 `ng-gateway-common`（`prometheus-client 0.26.0`、统一端口 `8978/8979` & `[web.tls].allow_plaintext_http = false`、~2k 生命周期内核）；<br>• **`S4.3`**：落地 `ng-gateway-core`（单步 CRUD + 双缓冲热更新回滚 + 极简控制 + 纯内存 Commissioning 废 `retained_driver_fields` + `ng-netd` UDS 客户端 `/run/ng-netd/api.sock`）。 | 无需提前触碰前端或编写过渡适配器，等待终态 OpenAPI 契约就位后于 `S4.6` 一次性生成并同步改造。 | **零返工前置保障**：`types`/`storage`/`common`/`core` 全量单测与 M2/S4.3 门禁绿，保证后续 `S4.5`/`S4.6` 写一次定终态、零二次返工。 |
| **`Stage 4 (S4.5)`**<br/>*一次性写对 `ng-gateway-web`* | 1. 一次性迁至 **`axum 0.8.9` + `axum-extra 0.12.7` + `hyper 1.13` + `tower-http 0.7.1` + `utoipa 6.0.0`/`utoipa-axum 0.3.0`/`utoipa-scalar 0.4.0` + `garde 0.23.0`（15 位最小密码）+ `governor 0.10.4`/`tower_governor 0.8.0`（L1 可信代理 IP 3 泛型 + L2 `(client_ip, username)` 双维复合限流 + 登录舱壁）+ `rust-embed 8.13.0`/`ServeDir`**；<br>2. 落地 `serve_listener`（`ListenerScheme` + `allow_plaintext_http = false` 默认关 `8978`）、统一端口 `8978/8979`、`/metrics`（1s 缓存免鉴权）、`/healthz`、**RFC 9457**（彻底废除 `X-Gateway-Contract: boot`）；<br>3. 100% 补齐 1.8 节 **全部 22 模块业务路由**（含 Excel 9 条路由独占归 `web`、OPC UA Server/Client 证书与信任列表、动态日志 14 条 TTL 租约/文件管理、RBAC 4 条、`userinfo`、`device-tree`、`branding.json`+10 MiB Logo、`GET /api/v1/system/health/resources`、`GET /api/v1/network/capabilities`、`/api/v1/channels/{id}/iec61850-bindings`、`/probe` 严格仅 `SYSTEM_ADMIN`、缺失/`"********"` 哨兵保原）；<br>4. 新增独立子进程入口 **`--bin ng-openapi-export`** 与 `cargo xtask openapi export/check`（零库依赖 `ng-gateway-web`，彻底替代 4,443 行 `CT007`）；<br>5. 物理删除 **5 个 Web/压缩本地 Fork**（`third-party/{actix-http,actix-server,h2,http_02,flate2}`）、**3 个空壳 Crate**（`ng-gateway-compression`、`ng-gateway-ui-artifact`、`ng-gateway-ui-manifest`）与旧 `ng-gateway-contracts`；<br>6. 落盘 **`crates/ng-gateway-web/AGENTS.md`**。 | 无（与 `S4.6` 解耦为前后两个原子 Green PR）。 | 22 模块集成测试全绿；`curl` 验证 `/healthz`、`/health/ready`、`/metrics`、`/branding.json`、`POST /api/v1/auth/login`（15 位密码/429 `(ip,username)` 限流/422 RFC 9457）、`/probe` 仅 `SYSTEM_ADMIN`、HTTPS `8979` 开启时 `8978` 拒连；5 Web Fork 与 3 空壳 Crate 物理归零。 |
| **`Stage 4 (S4.6)`**<br/>*严格 UI-First 同步 `ng-gateway-ui`* | 配合联调并冻结 OpenAPI 3.1 契约，准备更新主仓 Submodule gitlink（严禁先合主仓悬空 commit）。 | 1. 接入唯一生成契约 **`ng-gateway-ui/packages/types/src/generated/openapi.d.ts`**（经 **`@vben/types/openapi`** 单向导出破循环依赖），删除 155 个旧 `*/generated/*.d.ts` 与 78 个 `tests/types/*.ts`；更新 `vite.config.mts` 代理至 `8978`、在 `pnpm-workspace.yaml` 注册 `openapi-typescript` & `openapi-fetch`，编写 RFC 9457 `src/api/client.ts`（去 `X-Gateway-Contract: boot`）；<br>2. **破坏式瘦身**：物理删除 **15,202 LOC** UC-35 `resource-quotas/` 18 文件及单测/路由/守卫并替换为单页只读「系统健康与资源水位」页；删除 `edit-review.vue`、`edits.ts`、`retainedDriverFields`、5 个 NSD/合规 `.vue` 与 `iec61850-nsd.spec.ts`；<br>3. 改造全部核心业务闭环：单步 CRUD + 热更新回滚弹窗、`SecretInput`（缺失/`"********"` 哨兵保原）、15 位密码、点位死区/间隔治理、IEC 61850 独立绑定抽屉、Excel 导入/OPC UA 证书/日志调级/角色权限、`ng-netd` `supported: false` 菜单隐藏；<br>4. **原封不动保留 6 个闲置 Vben 壳体**（`web-ele`/`web-naive`/`web-tdesign`/`backend-mock`/`playground`/`docs`）；<br>5. 落盘 **`ng-gateway-ui/AGENTS.md`**。 | `cargo xtask openapi check` + `vue-tsc`（`pnpm --dir ng-gateway-ui --filter @vben/web-antd run typecheck`）+ `vsh check-circular` + 根 **`pnpm --dir ng-gateway-ui test:unit`** 全绿；22 模块 CRUD、热更新回滚、密文哨兵与 `ng-netd` 降级全部回归通过；按 **UI-First** 先合入 `ng-gateway-ui` `refactor/v1` 再更新主仓 Submodule。 |
| **`Stage 5 (S5.3)`**<br/>*(衔接 `S5.4` 打包)* | 1. **`S5.3`**：落地 **P1 Support Bundle**（`POST /api/v1/system/support-bundle`，仅 `SYSTEM_ADMIN`）与 **P1 Wire Tap**（`/api/v1/wire-tap/sessions*`、`WS /api/v1/ws/wire-tap/{session_id}`、`POST /api/v1/auth/ws-ticket` 强绑定 `wiretap_session_id`、`GET /api/v1/wire-tap/dissector/lua`，全员仅 `SYSTEM_ADMIN`）；<br>2. *(并行 `S5.4`)*：完成 Docker、Compose、Helm、Linux deb/rpm、Homebrew 全端口 `8978/8979` 与 `[web.tls].allow_plaintext_http` 探针/Monitor 对齐。 | **`S5.3`**：上线 Support Bundle 一键脱敏下载弹窗与 Wire Tap 会话实时抓包、PcapNG/JSONL 导出及串口 Lua Dissector 下载控制台（严格仅对 `SYSTEM_ADMIN` 可见）。 | 实机/模拟器联调：非管理员调 `/probe`/Support Bundle/Wire Tap 全返 `403`；跨会话复用 WS Ticket 返 `403`；Support Bundle 红队零泄密；导出 `.pcapng` 在 Wireshark/`tshark` 零 `Malformed Packet` 解析。 |
| **`Stage 6 (S6.1)`**<br/>*28 条精选 Playwright E2E 与 GA* | 配合 Nightly CI 与 72h 硬件 Soak 完成全链路验收，执行 `refactor/v1` → `main` 合并与 `v1.0.0` GA 正式发布。 | 改造 `tests/e2e/gateway.ts` 接入 `NG_E2E_GATEWAY_BIN`；运行 **28 条精选 Playwright E2E**（Playwright 随附 Chromium Headless Shell，隔离临时目录，覆盖 `Filesystem` 与 `Embedded` 双 UI 模式及 TLS 开启关 `8978` 专项用例；CI 注入 `npm_config_registry: https://registry.npmjs.org`）。 | **M4 Gate**：满足下述 6.2 节全部验收项，28 条精选 E2E 全绿，按 UI-First 双仓 Git Submodule 规范合入 `main` 并签收 `v1.0.0` GA。 |

---

### 6.2 终极验收清单（Definition of Done）

#### A. 后端架构、范围围栏与安全验收
- [ ] **零 Actix & 零旧 Crate 残留**：`Cargo.toml` 与 `Cargo.lock` 中不再出现 `actix-*`、`h2 0.3`、`http 0.2`、`ng-gateway-contracts`、`ng-gateway-models`、`ng-gateway-domain`、`ng-gateway-compression`、`ng-gateway-ui-artifact`、`ng-gateway-ui-manifest`、`third-party/flate2`、`third-party/actix-*`、`third-party/h2`；核心版本精确锁定为 `axum 0.8.9`、`axum-extra 0.12.7`、`tower-http 0.7.1`、`utoipa 6.0.0`、`utoipa-axum 0.3.0`、`utoipa-scalar 0.4.0`、`garde 0.23.0`、`prometheus-client 0.26.0`、`governor 0.10.4`、`tower_governor 0.8.0`、`rust-embed 8.13.0`。
- [ ] **零违宪偷跑**：文档与代码中均不存在 `backup`/`restore`（`.ngbak`）、通用 `audit-logs`、`config_gitops`、P2 `DiskStoreAndForward` 实现、以及 `OutOfRangePolicy` / `BitExtract`。
- [ ] **零 `X-Gateway-Contract: boot` & 统一 `/api/v1` 前缀**：全仓 `rg "X-Gateway-Contract"` 返回 0 命中；全部业务端点统一挂载于 `/api/v1`，仅 `/metrics`、`/healthz`、`/health/live`、`/health/ready`、`/branding.json`、`/branding/logo`、`/branding/favicon.ico`、`/favicon.ico` 保持根/公开路径。
- [ ] **密码基线 & HIGH-06 双维限流**：密码长度 14 位返回 `422`，15–128 位正常接受；攻击 IP-A 持续爆破 `admin` 触发 `429 RATE_LIMITED` + `Retry-After` 后，合法运维 IP-B 登录 `admin` **100% 立即成功**（无单 `username` 全局锁死 DoS）。
- [ ] **高危端点 `SYSTEM_ADMIN` 红线 & WS 同源/绑定**：非 `SYSTEM_ADMIN`（含持有 `driver:create` / `plugin:create` 或普通角色）调用 `/api/v1/{drivers,plugins}/{probe,install}`、Support Bundle 或任意 Wire Tap REST/WS 端点一律返回 RFC 9457 `403`；用会话 A 票据连接 `WS /api/v1/ws/wire-tap/{B}` 握手立即返回 `403`；`serve_listener` 注入 `ListenerScheme` 令跨协议伪造 `Origin` 握手失败。
- [ ] **TLS 端口与明文关闭**：`web.tls.mode != "disabled"` 且默认 `web.tls.allow_plaintext_http = false` 时，`:8979` HTTPS（HTTP/2 + `wss://` + 无鉴权 `/metrics`）返回 `200`，`:8978` TCP 连接返回 `ECONNREFUSED`；Helm 探针与 `ServiceMonitor`/`PodMonitor` 自动切至 `HTTPS` + `port: https`。
- [ ] **22 模块业务闭环零误杀**：Excel 模板下载与 8 条导入接口、OPC UA Server/Client 证书与点表导出与 X.509 信任列表、`POST /api/v1/certificates/preview`、通道/App 动态日志 TTL 租约与日志文件管理、`GET /api/v1/users/userinfo`、`GET/PUT /api/v1/roles/{id}/permissions`（完整 37 组资源 + 48 Scope + 实例级）、`POST /api/v1/branding/logo`（10 MiB 上传成功不撞 256 KiB 限体）、`GET /api/v1/topology/device-tree` 与 `WS /api/v1/ws/{monitor,metrics,wire-tap/{session_id}}` 全部联调通过。

#### B. OpenAPI 契约链与前端改造验收
- [ ] **子进程导出 + 单向 DAG 零循环依赖**：`ng-gateway-xtask/Cargo.toml` 无 `ng-gateway-web` 依赖；`cargo xtask openapi check`、`pnpm --dir ng-gateway-ui --filter @vben/web-antd run typecheck`、`pnpm --dir ng-gateway-ui test:unit` 与 `vsh check-circular` 全绿通过；唯一生成的 TS 契约文件位于 **`ng-gateway-ui/packages/types/src/generated/openapi.d.ts`**（经 `@vben/types/openapi` 导出），旧 155 个 `*/generated/*.d.ts` 与 78 个 `tests/types/*.ts` 全部清空。
- [ ] **6 个闲置 Vben 壳体绝对未动**：执行 `git status -- ng-gateway-ui/apps/web-ele ng-gateway-ui/apps/web-naive ng-gateway-ui/apps/web-tdesign ng-gateway-ui/apps/backend-mock ng-gateway-ui/playground ng-gateway-ui/docs` 输出为空。
- [ ] **彻底下线旧页面**：`views/maintenance/resource-quotas/`、`edit-review.vue`、`edits.ts`、`engineering-nsd.vue`、`engineering-namespace.vue`、`engineering-presence.vue`、`ied-contract.vue`、`ied-contract-evidence.vue` 与 `iec61850-nsd.spec.ts` 均已物理删除；`rg "retainedDriverFields|RESOURCE_QUOTA_RECOVERY_PATH"` 返回 0 命中。
- [ ] **单步 CRUD & 密文哨兵统一**：创建传 `"********"` 返 `422`；更新省略敏感字段或回传 `"********"` 均保留原 AES-256-GCM 密文不断连；提交新明文成功重加密；传 `null` 显式清空可选凭证。
- [ ] **四大新增 UI 闭环 & `ng-netd` 平滑降级**：
  - 「系统健康与资源水位」页对接 `GET /api/v1/system/health/resources`，正确展示 `sourceKind: 'builtin' | 'external_grpc'`，无热备与配额编辑入口；
  - IEC 61850 独立绑定表对接 `/api/v1/channels/{id}/iec61850-bindings`（`report_source` | `goose_source`）；
  - Support Bundle 下载包经正则扫描零明文凭据泄漏；
  - Wire Tap 控制台对接 `/api/v1/wire-tap/sessions*` + `WS /api/v1/ws/wire-tap/{session_id}`，导出 `.pcapng` 在 Wireshark 零畸形包解析；
  - 未运行 `ng-netd` 时 `GET /api/v1/network/capabilities` 返回 `200 {"supported": false}`，左侧导航栏自动隐藏「网络配置」，直达 `/maintenance/network` 展示友好只读降级页且零 500 报错。
