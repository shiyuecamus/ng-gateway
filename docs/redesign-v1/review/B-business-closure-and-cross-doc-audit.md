# 红队反审报告（审查面 B）：全业务闭环查漏、现网误杀排查、跨文档 Schema/API 冲突与打包部署落地审计

> **审计角色**：审查面 B — 全业务闭环查漏、现网误杀排查、跨文档 Schema/API 冲突与打包部署落地审计官  
> **审计基线**：现网源码 `ng-gateway` 仓库根目录 vs 全套 14 份重构设计文档 `docs/redesign-v1/redesign/00..13`  
> **严重级别定义**：
> - **`[P0 致命遗漏/冲突]`**：直接导致编译失败、运行时崩溃/SQLite 约束拒写、核心现网业务误杀、严重安全/密钥灾难或跨文档无法施工的硬阻塞缺陷（**开工前必须定标修平**）。
> - **`[P1 需补充对齐]`**：导致联调返工、现网辅助能力退化或运维/监控链路失效的明显缺口或文档漂移（**Wave 1–2 前必须补齐**）。
> - **`[P2 需细化]`**：边界策略、命名规范或运维体验打磨项（**实施期明确即可**）。

---

## 执行摘要（红队裁决总览）

对现网 `ng-gateway-web/src/api/{boot,public}` 全部 **22 个业务模块 + 3 个公开端点**、现网 `ng-gateway-core/src/auth` & `ng-gateway-repository`、现网 `deploy/{linux,docker,compose,helm,homebrew}` 全量部署脚本，以及 14 份 `redesign/` 文档（26,542+ 行）开展逐行交叉取证后，审查面 B 共检出 **22 项实质性缺陷**（其中 **`[P0]` 14 项**、**`[P1]` 6 项**、**`[P2]` 2 项**）：

| 审计维度 | P0 致命 | P1 需对齐 | P2 需细化 | 最具杀伤力的核心发现摘要 |
| :--- | :---: | :---: | :---: | :--- |
| **一、22 个 Web API 模块业务闭环 & RBAC** | **4** | **3** | 0 | ① `role.permissions_json` (`PermissionScope`) 丢弃全部资源 CRUD 权限与 40+ Scope，且未实现 `Serialize`/`Deserialize`；② 8 条 Excel 模板/导入接口、5 条 OPC UA Server/Client 证书与点表导出、14 条动态日志 TTL 租约与文件下载、`certificate/preview`、`user/userinfo` 全面漏写 |
| **二、跨文档 Schema / 加密 / API 契约冲突** | **5** | **2** | 1 | ① AES-256-GCM 信封加密在文档 04/05/08 存在**三套互不兼容格式与 AAD**（08 密文写入 05 `CHECK` 必崩）；② `point` 漏列、`driver`/`plugin`/`channel` 漏外部插件与隔离列、`config_snapshot`/`control_audit`/`iec61850_channel_binding` 在文档 02/05/11 近乎零一致；③ Wire Tap（11 vs 12）、系统健康（10 vs 11）、`ng-netd` 发现（02 vs 03 vs 11）API 全线分叉；④ 11/04/01/12 出现违背总宪章的废弃特性/依赖回潮 |
| **三、独占硬件双缓冲热更新盲区** | **3** | **1** | 0 | ① 文档 02 依赖 `suspend_transport()`/`resume_transport()`/`Arc<dyn SouthwardDriver>`，但文档 06 的内置 `SouthwardDriver` AFIT Trait **完全未定义这些方法且非对象安全**；② 未冻结在途 `ControlService` 写帧、错将单连接 PLC/单主站 IEC 104/BRCB 归类为 `SharedNetwork`、回滚失败用 `let _ =` 静默吞错却谎报 `"previousRuntimePreserved": true` |
| **四、打包、部署、产线刷机与脚本闭环** | **2** | **0** | 1 | ① **`golden-sanitize.sh` 漏删 `secrets/master.key`（全产线共享同一主密钥！）且以 `root:root 0600` 重建目录致刷机首启 100% `EACCES`**；② `ng-gateway.service` `ReadWritePaths` 漏 `secrets`/`pki`/`custom` 必报 `EROFS`；`postinstall.sh`/`nfpm`/`Dockerfile`/`Helm`/`Homebrew` 未移除 `verify-builtin.sh` 与 15 个 `.so`；**Docker/Helm 均未持久化挂载 `master.key`，Pod 重启永久丢失全库加密凭证** |
| **合计** | **14** | **6** | **2** | **在修平上述 14 项 P0 冲突与遗漏前，不得直接按现状分波次开工** |

---

## 审查面一：现网全量 22 个 Web API 模块（+ Public 路由）业务闭环与 RBAC 误杀核查

### 1.1 现网全量 API 路由逐模块承接核对总表

经实地遍历 [`ng-gateway-web/src/api/boot/mod.rs#L1-L252`](../../../ng-gateway-web/src/api/boot/mod.rs#L1-L252)、[`ng-gateway-web/src/api/public/mod.rs#L1-L21`](../../../ng-gateway-web/src/api/public/mod.rs#L1-L21) 及前端活跃调用方 [`ng-gateway-ui/apps/web-antd/src/api/core/*.ts`](../../../ng-gateway-ui/apps/web-antd/src/api/core/index.ts)，逐一对照 `redesign/02`, `05`, `08`, `10`, `11`, `12`：

| # | 现网模块（挂载前缀） | 现网核心路由（精确源码依据） | 前端实证调用 | 重构设计承接状态（`02/05/10/11/12`） | 审计定级 |
|---:|---|---|---|---| :---: |
| 1 | `auth` (`/auth`) | `POST /login`, `POST /ws-ticket`, `POST /logout`, `PUT /password` ([auth.rs#L28-L38](../../../ng-gateway-web/src/api/boot/auth.rs#L28-L38)) | `auth.ts`, `use-gateway-ws.ts` | `11` 有 `/api/v1/auth/{login,logout,password,ws-ticket}`，但 `12` L1329 误写成 `POST /api/ws/ticket` | **P1 路径冲突** |
| 2 | `user` (`/user`) | `POST/PUT ""`, `GET /list`, `GET /page`, `GET /detail/{id}`, **`GET /userinfo`**, **`PUT /reset-password`**, `PUT /change-status`, **`GET/PUT /{id}/roles`**, `DELETE /{id}` ([user/mod.rs#L132-L160](../../../ng-gateway-web/src/api/boot/user/mod.rs#L132-L160)) | `user.ts`, `role.ts`, `auth store` | `11` L126 仅写了一行 `identity.rs # /api/v1/{users,roles,menus}`；**全套 14 份文档 0 次提及 `GET /userinfo`、`GET/PUT /{id}/roles`、`PUT /reset-password`** | **P0 遗漏** |
| 3 | `role` (`/role`) | `POST/PUT ""`, `GET /list`, `GET /page`, `GET /detail/{id}`, `PUT /change-status`, **`PUT /{id}/permissions`**, `DELETE /{id}` ([role/mod.rs#L142-L157](../../../ng-gateway-web/src/api/boot/role/mod.rs#L142-L157)) | `role.ts` | **`05` 删除 `casbin` 改为 `role.permissions_json`，但 `04` 的 `PermissionScope` 丢弃 80% 权限且无序列化；`PUT /{id}/permissions` 及 `GET/PUT /{id}/menus` 在 `11` 中完全缺失** | **P0 致命** |
| 4 | `menu` (`/menu`) | `GET /all`, `GET /accessable` ([menu/mod.rs#L82-L87](../../../ng-gateway-web/src/api/boot/menu/mod.rs#L82-L87)) | `menu.ts` | `05` 保留 `menu` 与 `role_menu` 表，但 `11` 未列出 `/all` 与 `/accessable`（及是否纠偏拼写为 `/accessible`）与菜单授权更新 API | **P1 需补齐** |
| 5 | `branding` (`/branding` + public root) | 保护：`PUT /branding/title`, `POST /branding/logo`, `POST /branding/favicon` ([boot/branding/mod.rs#L73-L86](../../../ng-gateway-web/src/api/boot/branding/mod.rs#L73-L86))；公开：`GET /branding.json`, `GET /branding/logo`, `GET /branding/favicon.ico`, `GET /favicon.ico` ([public/branding/mod.rs#L42-L73](../../../ng-gateway-web/src/api/public/branding/mod.rs#L42-L73)) | `branding.ts`, `index.html` | `11` L818 将 `/branding.json` 擅改为 `/branding/config`、`/branding/favicon.ico` 改为 `/branding/favicon` 且**遗漏根 `/favicon.ico`**；`05` L329 把 `logo_bytes` 上限从现网 `10 MiB` 缩为 `2 MiB` | **P1 需对齐** |
| 6 | `certificate` (`/certificate`) | `POST /certificate/preview`（上传 X.509 DER/PEM 解析主体/SAN/指纹/有效期预览，[certificate/mod.rs#L31-L32](../../../ng-gateway-web/src/api/boot/certificate/mod.rs#L31-L32)） | `certificate.ts`, `mms-tls.ts` | **全套 14 份文档 0 次提及 `POST /certificate/preview` 路由**（仅 `04` L1820 留了一个权限枚举 `CertificatePreview`） | **P0 遗漏** |
| 7 | `channel` (`/channel`) | 基础 CRUD + `/{id}/sub-devices`, `/{id}/activate`, **`GET/PUT/DELETE /{id}/log-level`**, **`POST {id}/import-device-{preview,review}`**, **`POST {id}/import-device-points-{preview,review}`** ([channel/mod.rs#L103-L148](../../../ng-gateway-web/src/api/boot/channel/mod.rs#L103-L148)) | `channel.ts` | 单步 CRUD + 快照回滚已覆盖，但 **`/{id}/log-level`（3 条）、`import-device*`（4 条）、`/{id}/sub-devices` 全部漏写** | **P0 遗漏** |
| 8 | `channel_capability` (挂于 `/channel`) | `GET /channel/{id}/capabilities`, `POST /channel/{id}/capabilities/{capability_id}` ([channel_capability.rs#L30-L34](../../../ng-gateway-web/src/api/boot/channel_capability.rs#L30-L34)) | `capability.ts` | **全套 14 份文档完全未提及去留**（若退役需交代哪些驱动能力迁移到专用端点，否则前端 `capability.ts` 直接失效） | **P0 遗漏** |
| 9 | `opcua_client` (挂于 `/channel`) | `GET /channel/{id}/opcua-client/certificate`, `GET /channel/{id}/opcua-client/certificate.der` ([opcua_client.rs#L47-L56](../../../ng-gateway-web/src/api/boot/opcua_client.rs#L47-L56)) | `opcua-client.ts` | **全套 14 份文档 0 次提及**！运维配置 OPC UA 安全通道时无法下载网关客户端证书提交给 Kepware/PLC 信任 | **P0 遗漏** |
| 10 | `device` (`/device`) | 基础 CRUD + `POST /batch-delete`, `POST /clear`, **`POST {id}/import-point-{preview,review}`**, **`POST {id}/import-action-{preview,review}`** ([device/mod.rs#L71-L106](../../../ng-gateway-web/src/api/boot/device/mod.rs#L71-L106)) | `device.ts` | 基础 CRUD 已覆盖，但 **4 条 Excel 导入端点 + `/batch-delete` + `/clear` 全部漏写** | **P0 遗漏** |
| 11 | `point` (`/point`) | 基础 CRUD + `POST /batch-delete`, `POST /clear` ([point/mod.rs#L74-L90](../../../ng-gateway-web/src/api/boot/point/mod.rs#L74-L90)) | `point.ts` | 基础 CRUD 已覆盖，批量清空 `/clear` 未提及 | **P1 需补齐** |
| 12 | `action` (`/action`) | 基础 CRUD + `GET /by-device/{id}`, `POST /batch-delete`, `POST /clear` ([action/mod.rs#L137-L154](../../../ng-gateway-web/src/api/boot/action/mod.rs#L137-L154)) | `action.ts` | 基础 CRUD 已覆盖，`/by-device/{id}`、`/batch-delete`、`/clear` 未在 `11` 列出 | **P1 需补齐** |
| 13 | `driver` (`/driver`) | `POST /install`, `POST /probe`, `GET /list`, `GET /page`, `GET /detail/{id}`, `GET /metadata/{id}`, `GET /referenced/{id}`, **`GET /template/{id}/{entity}`**, `DELETE /{id}` ([driver/mod.rs#L88-L110](../../../ng-gateway-web/src/api/boot/driver/mod.rs#L88-L110)) | `driver.ts` | `11` 仅在 UI 处顺口提了“保留点表模板下载”，**未给 `GET /template/{id}/{entity}`、`/metadata/{id}`、`/referenced/{id}` 明确新路由**；`/probe` RBAC 在 `06` 与 `08` 冲突 | **P0 冲突+遗漏** |
| 14 | `import` (内部支撑模块) | 支撑上述 `driver/template` + `channel/import-*` + `device/import-*` + `opcua_server/export-points.xlsx`（[import/mod.rs#L1-L78](../../../ng-gateway-web/src/api/boot/import/mod.rs#L1-L78)） | 间接被 `driver`/`channel`/`device`/`opcua-server` 调用 | `01`/`06` 明确将 Excel 引擎从 SDK 移入 `ng-gateway-web`，但 **`11` 的 `ng-gateway-web/src/` 目录树（L58-L127）压根没有 `import/` 或 `excel/` 模块，也没有说明单通道/单设备 8 条快捷导入接口的归属** | **P0 遗漏** |
| 15 | `commissioning` (`/commissioning`) | 24 条草稿/数据源/工作簿/任务/预览/提交/核验路由 ([commissioning/mod.rs#L53-L120](../../../ng-gateway-web/src/api/boot/commissioning/mod.rs#L53-L120)) | `commissioning.ts` | 有意收敛为 `02` §3.4 的 5 条纯内存 TTL 会话 API（合理瘦身），但 `11` L1315 声称保留旧前端 `sources/candidates/binding/review/outcome.vue` 却未对齐 `02` 的 5 接口契约 | **P1 需对齐** |
| 16 | `engineering` (`/engineering/iec61850`) | 16 条 SCL/NSD/MMS 浏览/对比/GOOSE 规划路由 ([engineering/mod.rs#L88-L145](../../../ng-gateway-web/src/api/boot/engineering/mod.rs#L88-L145)) | `engineering.ts` | NSD 审厂合理迁出至 `ng-iec61850-lint`，GOOSE/MMS 绑定迁至 `iec61850_channel_binding`；但 **`10` L1391 验收用例仍在引用已删除的 `POST /api/engineering/import`** | **P1 文档残留** |
| 17 | `control` (`/control`) | 15 条控制提交/查询/取消/核对/物理授权/路由路由 ([control/mod.rs#L88-L150](../../../ng-gateway-web/src/api/boot/control/mod.rs#L88-L150)) | `control.ts` | 有意收敛为极简 `ControlService` + `control_audit`（砍除 `authorities`/`routes`/`reconcile` 合理），但 `02`/`11` 未给出收敛后的确切控制 REST 路由列表（如 `POST /control/write-point`、`POST /control/execute-action`、`GET /control/audits`） | **P1 需补齐** |
| 18 | `plugin` (`/plugin`) | `POST /install`, `POST /probe`, `GET /list`, `GET /page`, `GET /detail/{id}`, `GET /metadata/{id}`, `GET /referenced/{id}`, `DELETE /{id}` ([plugin/mod.rs#L132-L145](../../../ng-gateway-web/src/api/boot/plugin/mod.rs#L132-L145)) | `plugin.ts` | 基本覆盖，需同步补齐 `/metadata/{id}`、`/referenced/{id}` 及外置插件启停/重启/热升级路由 | **P1 需补齐** |
| 19 | `app` (`/northward-app`) | 基础 CRUD + `PUT /change-status`, **`GET/PUT/DELETE /{id}/log-level`** ([app/mod.rs#L133-L156](../../../ng-gateway-web/src/api/boot/app/mod.rs#L133-L156)) | `app.ts` | **`/{id}/log-level`（3 条）在全套 14 份文档中 0 次提及** | **P0 遗漏** |
| 20 | `opcua_server` (挂于 `/northward-app`) | `GET /northward-app/{id}/opcua-server/export-points.xlsx`, `GET .../certificate`, `GET .../certificate.der` ([opcua_server/mod.rs#L137-L151](../../../ng-gateway-web/src/api/boot/opcua_server/mod.rs#L137-L151)) | `opcua-server.ts` | **全套 14 份文档 0 次提及这 3 条现网活跃接口**；且 `06` §2.2.1 新增了 X.509 用户认证与信任白名单，也未补充客户端信任/拒绝证书（PKI Trust/Rejected List）管理接口！ | **P0 遗漏** |
| 21 | `app_sub` (`/northward-sub`) | `POST/PUT ""`, `GET /list`, `GET /page`, **`GET /device-tree`**, `DELETE /{id}` ([app_sub/mod.rs#L81-L92](../../../ng-gateway-web/src/api/boot/app_sub/mod.rs#L81-L92)) | `app-sub.ts` | `11` 改为嵌套路径 `/api/v1/apps/{id}/subscriptions`，未明确 `GET /device-tree` 键集设备目录分页端点归属（`05` L1697 专门为其写了覆盖索引与仓储方法 `list_channel_device_directory`！） | **P1 需补齐** |
| 22 | `net_debug` (`/net-debug`) | `POST /ping`, `POST /tcp`, `POST /http` ([net_debug/mod.rs#L44-L53](../../../ng-gateway-web/src/api/boot/net_debug/mod.rs#L44-L53)) | `net-debug.ts` | `08` 修复了 SSRF、`11` 保留了 `/api/v1/net-debug/{ping,tcp,http}`；但 **`02` 降权清空 `CapabilityBoundingSet=` 会导致 `POST /ping` ICMP 模式必然失败** | **P1 降权退化** |
| 23 | `network` (`/network`) | 16 条有线/Wi-Fi/AP 接口 ([network/mod.rs#L49-L116](../../../ng-gateway-web/src/api/boot/network/mod.rs#L49-L116)) | `network.ts` | `02` 完整 1:1 映射至 `ng-netd`（优秀）；但前端探测降级端点在 `02`/`03`/`11` 出现三套不一致契约 | **P0 契约冲突** |
| 24 | `system` (`/system` + quota scope) | `/lifecycle`（并入健康页）；`/settings` + `/settings/{collector,northward,southward}`；**`GET/PATCH /settings/logging_{runtime,control,output,cleanup}`**；**`GET /settings/logging_files`**, **`POST /settings/logging_files/{download,cleanup}`**；配额路由退役 ([system/mod.rs#L228-L291](../../../ng-gateway-web/src/api/boot/system/mod.rs#L228-L291)) | `system-settings`, `logging` preferences | 配额路由合理退役；但 **11 条动态日志调级/文件列表/ZIP 下载/清理接口与 3 组运行时设置 PATCH 接口在 `11` 中完全漏写详规** | **P0 遗漏** |
| 25 | `ws` (`/ws`) | `GET /ws/monitor`, `GET /ws/metrics` ([ws/mod.rs#L22-L24](../../../ng-gateway-web/src/api/boot/ws/mod.rs#L22-L24)) | `use-gateway-ws.ts` | `11` L77-80 列了 `monitor.rs`/`metrics.rs`/`wire_tap.rs`，但未给 `monitor`/`metrics` 补 `utoipa` WS 帧清单、未核对与 `SoA + Seqlock` 缓存投影的衔接，且 `wire-tap` WS 路径与 `12` 冲突 | **P1 冲突+需补齐** |
| 26 | `public` (root) | `GET /health/live`, `GET /health/ready`, `GET /metrics`, `GET /branding.json`, `GET /branding/logo`, `GET /branding/favicon.ico`, `GET /favicon.ico` | K8s / Prometheus / Browser | `/health/*` 与 `/metrics` 完整承接；`/branding.json` 与 `/favicon.ico` 在 `11` 发生破坏性偏移 | **P1 需对齐** |

---

### 1.2 业务闭环与 RBAC 深度缺陷详析

#### `[P0 致命遗漏/冲突]` B-1.1：RBAC 权限体系在 `casbin` 退役后断裂 — `role.permissions_json` 丢失全部资源 CRUD 与实例级 API/WS 权限
- **现网实证**：
  - 现网并非“只有菜单权限”！[`ng-gateway-core/src/auth/policy.rs#L22-L195`](../../../ng-gateway-core/src/auth/policy.rs#L22-L195)、[`ng-gateway-repository/src/persistence/auth_session.rs#L469-L505`](../../../ng-gateway-repository/src/persistence/auth_session.rs#L469-L505) 与 [`ng-gateway-repository/src/auth_identity.rs#L190-L216`](../../../ng-gateway-repository/src/auth_identity.rs#L190-L216) 完整运行了一套**双命名空间无锁 RBAC 引擎**：
    1. `user ↔ role`、`role ↔ menu` 存于 `relation` 表；
    2. **所有 API 级与 WebSocket 级细粒度授权规则存于 `casbin` 表**（`ptype='p', v0=role_code, v1=object, v2=action, v3=kind ∈ {"resource", "scope"}`），由 [`PUT /api/role/{id}/permissions`](../../../ng-gateway-web/src/api/boot/role/mod.rs#L152-L155) 维护，并在 [`tables/casbin.rs#L56-L69`](../../../ng-gateway-repository/src/persistence/installation/tables/casbin.rs#L56-L69) 为管理员初始化全量 `(EntityType, Operation)`；
    3. 经脚本扫描全量路由，现网实测使用 **37 组 `Permission::Resource { EntityType, Operation }`**（如 `(Channel, Write)`、`(Device, WritePoint)`、`(Action, DoAction)`）与 **48 个 `Permission::Scope` 权限点**（包含 `channel:{read,create,write,delete}`、`device:*`、`point:{read,create,write,delete,execute}`、`action:*`、`driver:*`、`northward-app:*`、`northward-plugin:*`、`northward-sub:*`、`user:{...,reset-password}`、`role:read`、`system:settings`、`control:{read,engineer,reconcile}`、`monitor:read`、`metrics:global`，以及**实例级权限 `device:{id}:read`、`channel:{id}:read`、`app:{id}:read`**，见 [`ws/monitor.rs#L161-L173`](../../../ng-gateway-web/src/api/boot/ws/monitor.rs#L161-L173) 和 [`ws/metrics/mod.rs#L57-L74`](../../../ng-gateway-web/src/api/boot/ws/metrics/mod.rs#L57-L74)）。
- **设计文档冲突与漏洞**：
  1. [`redesign/05` L119, L122, L252](../redesign/05-seaorm2-and-sqlite-storage-design.md#L119-L122) 删除了 `casbin` 表，改为在 `role` 表新增 `permissions_json` 列，明确注释存 **`闭合 PermissionScope 枚举数组`**；
  2. 但 [`redesign/04` L1814-L1832](../redesign/04-strong-typing-and-magic-values-design.md#L1814-L1832) 定义的 `PermissionScope` **总共只有 7 个变体**（`Engineering` / `Control` / `DeviceRead(DeviceId)` / `MonitorRead` / `CertificatePreview` / `SystemMaintenance` / `NetworkAdmin`），**既没有实现 `Serialize`/`Deserialize`/`ToSchema`（无法直接存入 `permissions_json`！）**，又**彻底丢弃了全部 `Permission::Resource { EntityType, Operation }` 授权、全部 CRUD Scope（`channel:write`、`device:read`、`point:write`、`northward-app:read`、`system:settings`、`user:*`、`role:read`）、`metrics:global`、实例级 `channel:{id}:read`/`app:{id}:read`，以及文档 10/11 新引入的 `system:read`（`10` L100）与 `wire_tap:read`（`11` L805）**！
  3. 同时，[`redesign/11` L126](../redesign/11-web-axum-openapi-and-ui-redesign.md#L126) 完全漏掉了 `GET/PUT /api/v1/roles/{id}/permissions`、`GET/PUT /api/v1/roles/{id}/menus`、`GET/PUT /api/v1/users/{id}/roles` 与 `GET /api/v1/users/userinfo` 路由契约。
- **修复方案**：
  - 在 `ng-gateway-types::auth` 中定义可序列化、带 `ToSchema` 的统一授权条目枚举 `RoleGrant`（`#[serde(tag = "kind", rename_all = "snake_case")]`）：
    - `Resource { resource: EntityType, operation: Operation }`（完整覆盖全部实体的 `Read/Create/Write/Delete/WritePoint/DoAction/ResetPassword`）；
    - `Scope { scope: PermissionScope }`（补齐 `SystemSettings`、`SystemHealthRead`、`MetricsGlobal`、`MonitorRead`、`DeviceRead(DeviceId)`、`ChannelRead(ChannelId)`、`AppRead(AppId)`、`CertificatePreview`、`SupportBundle`、`WireTap`、`NetworkAdmin`、`Engineering(EngineeringScope)`、`Control(ControlScope)`）。
  - `role.permissions_json` 持久化 `Vec<RoleGrant>`；`m20260101_000002_seed_defaults` 为 `SYSTEM_ADMIN` / `ENGINEER` / `VIEWER` 种子写入标准 `RoleGrant` 集合；`redesign/11` `routes/identity.rs` 显式补齐 `GET/PUT /roles/{id}/permissions`、`GET/PUT /roles/{id}/menus`、`GET/PUT /users/{id}/roles`、`PUT /users/{id}/reset-password` 与 `GET /users/userinfo`。

#### `[P0 致命遗漏/冲突]` B-1.2：8 条 Excel 导入接口 + 模板下载接口（`import` 模块）在全套重构文档中失踪
- **现网实证**：
  - 模板下载：[`GET /api/driver/template/{id}/{entity}`](../../../ng-gateway-web/src/api/boot/driver/mod.rs#L102-L105)
  - 通道级导入（4 条）：`POST /api/channel/{id}/import-device-{preview,review}`、`POST /api/channel/{id}/import-device-points-{preview,review}` ([channel/mod.rs#L131-L147](../../../ng-gateway-web/src/api/boot/channel/mod.rs#L131-L147))
  - 设备级导入（4 条）：`POST /api/device/{id}/import-point-{preview,review}`、`POST /api/device/{id}/import-action-{preview,review}` ([device/mod.rs#L89-L105](../../../ng-gateway-web/src/api/boot/device/mod.rs#L89-L105))
  - 核心校验引擎：[`ng-gateway-web/src/api/boot/import/mod.rs#L1-L78`](../../../ng-gateway-web/src/api/boot/import/mod.rs#L1-L78)，被前端 `channel.ts` / `device.ts` / `driver.ts` 直接调用。
- **遗漏核实**：
  - 虽然 `01`/`06` 锁定将 `calamine` / `rust_xlsxwriter` 从 SDK 剥离仅归 `ng-gateway-web`，但全套 14 份文档中 `import-device` / `import-point` / `import-action` 命中次数均为 **`0`**！`redesign/11` `ng-gateway-web/src/` 目录树无 `import/` 模块，`routes/{channel,device,driver}.rs` 也未列模板下载和单步 Excel 预览/提交接口，更未说明原 `*-review`（两阶段审批导入）废除后如何直接升级为单步 `*-commit` 或合并入 `commissioning`。
- **修复方案**：
  - 在 `ng-gateway-web/src/excel/` 集中承接 `calamine` + `rust_xlsxwriter`（含防 Zip Bomb 解压上限，对齐 `08` `SEC-T15`）；
  - 在 `redesign/11` 显式保留并单步化全部 9 条业务闭环接口：
    - `GET /api/v1/drivers/{id}/templates/{entity}`（`device | point | action | device_points`）；
    - `POST /api/v1/channels/{id}/import/{devices|device-points}/preview` & `.../commit`（复用单事务 `batch_insert_chunks` + 双缓冲热更新）；
    - `POST /api/v1/devices/{id}/import/{points|actions}/preview` & `.../commit`；
  - 并在 `redesign/02` §3.4 明确分工：单通道/单设备常规 Excel 批量导入走上述轻量两步（预览→单事务提交），跨源/SCL/在线浏览发现走 Commissioning 内存工作台。

#### `[P0 致命遗漏/冲突]` B-1.3：OPC UA Server/Client 证书与点表导出（5 条）、`POST /certificate/preview` 与 `channel_capability` 全面遗漏
- **现网实证**：
  - OPC UA Server（3 条，[`opcua_server/mod.rs#L137-L151`](../../../ng-gateway-web/src/api/boot/opcua_server/mod.rs#L137-L151)）：
    - `GET /api/northward-app/{id}/opcua-server/export-points.xlsx`（生成包含 `Overview` + `Points` 20 列的 OPC UA NodeId 映射 Excel 工作簿供 SCADA 对接工程师直接使用！）
    - `GET /api/northward-app/{id}/opcua-server/certificate`（服务端证书摘要 + SHA-256）
    - `GET /api/northward-app/{id}/opcua-server/certificate.der`（下载 `.der` 证书供 SCADA 客户端导入信任）
  - OPC UA Client（2 条，[`opcua_client.rs#L47-L56`](../../../ng-gateway-web/src/api/boot/opcua_client.rs#L47-L56)）：
    - `GET /api/channel/{id}/opcua-client/certificate` & `.../certificate.der`（下载网关客户端公钥证书供工业 PLC/OPC UA Server 信任）
  - X.509 证书上传预览（1 条，[`certificate/mod.rs#L31-L32`](../../../ng-gateway-web/src/api/boot/certificate/mod.rs#L31-L32)）：
    - `POST /api/certificate/preview`（供前端 `mms-tls.ts` 与 OPC UA 表单上传证书前解析 Subject/Issuer/SAN/Validity/SHA-256）
  - 通道能力查询/调用（2 条，[`channel_capability.rs#L30-L34`](../../../ng-gateway-web/src/api/boot/channel_capability.rs#L30-L34)）：
    - `GET /api/channel/{id}/capabilities`、`POST /api/channel/{id}/capabilities/{capability_id}`。
- **遗漏核实与业务补充**：
  - 上述 8 条现网活跃接口在 `redesign/11` 与 `redesign/02` 中**全部漏写**（`opcua_client`、`certificate/preview` 全套文档 `0` 命中），重构若照 `11` 施工将直接击穿前端 `opcua-server.ts`、`opcua-client.ts`、`certificate.ts`、`capability.ts`；
  - 另须指出：现网 `opcua_server` **尚未实现** OPC UA Server 信任/拒绝客户端证书列表管理（PKI `trusted/` & `rejected/` 审批）；文档 `06` §2.2.1 新增了 X.509 用户身份认证，但仍遗漏了对应的 REST 管理接口（`GET/POST/DELETE .../opcua-server/pki/{trusted,rejected}`），建议一并补全以形成完整 OPC UA 安全闭环。
- **修复方案**：
  - 在 `redesign/11` `routes/{app,channel,certificate}.rs` 中完整承接上述 6 条现网证书/导出端点（`/apps/{id}/opcua-server/{export-points.xlsx,certificate,certificate.der}`、`/channels/{id}/opcua-client/{certificate,certificate.der}`、`POST /certificates/preview`）；
  - 明确裁决 `channel_capability` 去留：由于 `14` 内置静态驱动不再需要通用 C-ABI Capability 观测壳，可将 `channel_capability` 收敛为协议专属类型化子路由（如 OPC UA 证书、节点浏览），并在前端清理 `capability.ts` 通用探测胶水；
  - 配套补充 `opcua-server` 客户端 PKI 信任/拒绝列表端点（`GET /apps/{id}/opcua-server/pki/certificates`、`POST .../trust`、`DELETE .../reject`）。

#### `[P0 致命遗漏/冲突]` B-1.4：动态日志调级 TTL 租约与日志文件管理（14 条现网接口）在重构设计中漏列
- **现网实证**：
  - 通道级动态调级（3 条，[`channel/mod.rs#L127-L129`](../../../ng-gateway-web/src/api/boot/channel/mod.rs#L127-L129)）：`GET/PUT/DELETE /api/channel/{id}/log-level`（带 TTL 自动恢复）
  - 北向 App 级动态调级（3 条，[`app/mod.rs#L152-L154`](../../../ng-gateway-web/src/api/boot/app/mod.rs#L152-L154)）：`GET/PUT/DELETE /api/northward-app/{id}/log-level`
  - 系统级动态设置与日志管理（17 条，[`system/mod.rs#L232-L290`](../../../ng-gateway-web/src/api/boot/system/mod.rs#L232-L290)）：
    - `GET /system/settings`（总览）
    - `GET/PATCH /system/settings/{collector,northward,southward}`
    - `GET/PATCH /system/settings/{logging_runtime,logging_control,logging_output,logging_cleanup}`
    - `GET /system/settings/logging_files`、`POST /system/settings/logging_files/download`、`POST /system/settings/logging_files/cleanup`
- **遗漏核实**：
  - 全套 14 份文档中 `log-level` 与 `logging_runtime` 均为 **`0` 命中**，`logging_files` 仅在 `10` 被提及 1 次！`redesign/11` L123 仅写了泛泛一句 `system.rs # /api/v1/system/{health,settings,logs,...}`，完全未说明现网 6 条通道/App TTL 动态日志调级租约（`ScopedLogging` — 注意 `06` L2470 外置插件还专门写了 `SetLogLevel` RPC 来同步 `ScopedLogging`！）和 11 条系统设置/日志文件管理接口是否保留、如何映射到新路由与前端 `preferences/blocks/logging/`！
- **修复方案**：
  - 在 `redesign/11` `routes/{channel,app,system}.rs` 显式列出全部 20 条接口（剔除现网 `not_implemented` 的 `/settings/metrics` 死路由），确保 `ScopedLogging` TTL 租约、日志文件列表/下载/清理与系统热配置编辑 100% 闭环不退化。

#### `[P1 需补充对齐]` B-1.5：Branding 公开路由偏移、Logo 体积上限收缩与 `menu`/`ws` 细项遗漏
- **冲突点**：
  1. 现网 [`public/branding/mod.rs#L42-L73`](../../../ng-gateway-web/src/api/public/branding/mod.rs#L42-L73) 公开端点为 `/branding.json`、`/branding/logo`、`/branding/favicon.ico`、`/favicon.ico`（被 `index.html` 与 `branding.ts` 强依赖）；而 [`redesign/11` L818](../redesign/11-web-axum-openapi-and-ui-redesign.md#L818) 写成了 `/branding/logo`、`/branding/favicon`、`/branding/config`，遗漏 `/favicon.ico` 根路径；
  2. 现网 [`boot/branding/mod.rs#L40-L43`](../../../ng-gateway-web/src/api/boot/branding/mod.rs#L40-L43) 限制 `MAX_LOGO_BYTES = 10 MiB`、`MAX_FAVICON_BYTES = 256 KiB`，[`redesign/05` L329-L331](../redesign/05-seaorm2-and-sqlite-storage-design.md#L329-L331) 改为 `logo_bytes <= 2 MiB`、`favicon_bytes <= 512 KiB`（且 `redesign/11` 限流层给普通 API 设 256 KiB Body Limit，**若 `POST /branding/logo` 放进 `api_protected_standard`（256 KiB 上限，见 `11` L325），任何 >256 KiB 的 Logo 上传都会直接 `413 Payload Too Large`！**）；
  3. 现网 [`ws/monitor.rs`](../../../ng-gateway-web/src/api/boot/ws/monitor.rs) 与 [`ws/metrics/mod.rs`](../../../ng-gateway-web/src/api/boot/ws/metrics/mod.rs) 在 `11` 中缺少具体路由注册与帧协议清单（`ws/metrics` 甚至全套文档 `0` 次完整路径定义）。
- **修复方案**：保持公开端点 `/branding.json`、`/branding/logo`、`/branding/favicon.ico`、`/favicon.ico` 与 `index.html` 一致；将 `POST /branding/{logo,favicon}` 移入 `api_protected_heavy`（或单独设 `DefaultBodyLimit::max(2 * 1024 * 1024)`）；统一 Logo/Favicon 体积上下限并在 `11` 明确列出 `/ws/monitor`、`/ws/metrics`、`/ws/wire-tap/{session_id}` 三条 WS 端点。

#### `[P1 需补充对齐]` B-1.6：主进程降权后 `POST /net-debug/ping` 的 ICMP 模式将必然权限失败
- **现网实证**：[`ng-gateway-web/src/api/boot/net_debug/mod.rs#L134-L165`](../../../ng-gateway-web/src/api/boot/net_debug/mod.rs#L134-L165) 使用 `surge_ping::ping` 发送 ICMP Echo，明确注释需 `CAP_NET_RAW`。
- **重构退化**：[`redesign/02` L797-L798](../redesign/02-architecture-simplification-and-netd-design.md#L797-L798) 将 `ng-gateway.service` 降权为 `User=ng-gateway` 且默认 `CapabilityBoundingSet=`（空），但未配置内核非特权 ICMP 组（`net.ipv4.ping_group_range`）或把 ICMP Ping 委托给 `ng-netd`，导致 Linux 生产机上运维点击“网络诊断 → Ping（ICMP）”100% 返回 `Permission denied`。
- **修复方案**：二选一锁定——①（推荐，零提权）在 DEB/RPM 安装包中下发 `/etc/sysctl.d/50-ng-gateway-icmp.conf` 配置 `net.ipv4.ping_group_range = 0 2147483647`（或精确涵盖 `ng-gateway` GID），并让 `surge_ping` 启用 `IcmpSocket` 非特权 `SOCK_DGRAM`（`IPPROTO_ICMP`）模式；② 或由 `ng-netd`（已持 `CAP_NET_ADMIN`，可按需或用 `SOCK_DGRAM`）提供 `/v1/debug/ping` 并在无 `ng-netd` 时自动回退 TCP Ping。

#### `[P1 需补充对齐]` B-1.7：多处现网批量/辅助端点在 `redesign/11` 路由表中缺席
- 需在 `redesign/11` OpenAPI 路由清册中显式核对保留或下线决策的现网接口：
  - `GET /channel/{id}/sub-devices`、`POST /channel/{id}/activate`（单步热更新后可评估是否保留“手动重连/重载”端点）；
  - `POST /{device,point,action}/batch-delete`、`POST /{device,point,action}/clear`、`GET /action/by-device/{id}`；
  - `GET /{driver,plugin}/metadata/{id}`、`GET /{driver,plugin}/referenced/{id}`；
  - `GET /northward-sub/device-tree`（与 `05` L1697 覆盖索引及仓储方法对齐）。

---

## 审查面二：跨文档数据库 Schema、加密格式与接口契约逐字段冲突审计

### 2.1 `[P0 致命冲突]` B-2.1：AES-256-GCM 字段级信封加密在文档 04 / 05 / 08 中存在三套完全互不兼容实现！

| 对比维度 | 文档 00 & 08（安全专题） | 文档 05（存储与 DDL 专题） | 文档 04（强类型专题） | 直接后果 |
| :--- | :--- | :--- | :--- | :--- |
| **KEK 默认文件路径** | `/var/lib/ng-gateway/secrets/master.key`（`00` L84、`08` L1441/L1467） | `<installation_root>/pki/secrets.key`（`05` L50, L677） | 未指定路径（委托 `ng-gateway-common::crypto`，`04` L1676） | 启动时两套路径互找不到密钥！`12` L471 被迫同时禁采两个路径 |
| **环境变量 / 配置键** | `NG__SECURITY__MASTER_KEY_FILE` & `NG_MASTER_KEY_FILE` & `[security].master_key_file`（`08` L1442, L1467） | 仅 `NG_MASTER_KEY_FILE`（`05` L678） | 无 | Helm/Docker/systemd 环境变量名不统一 |
| **SQLite 密文线缆格式** | 扁平 3 段字符串：`v1:<key_id>:<b64url(nonce_12B \|\| ct \|\| tag_16B)>`（`08` L1488, L1522, L1713） | 扁平 5 段字符串：`$enc:v1:aes256gcm:<key_id>:<nonce_b64>:<ct_tag_b64>`（`05` L682, L707, L771） | **JSON 对象包装** 4 段：`{"$enc": "v1:aes256gcm:<key_id>:<nonce_b64>:<ct_b64>"}`（`04` L1597, L1674, L1715） | **致命崩溃**：文档 05 `certificate` 表 DDL L348 写了 `CHECK (private_key_enc IS NULL OR private_key_enc LIKE '$enc:v1:%')`；若按文档 08 生成 `v1:...` 写入，**SQLite 立刻报 `CHECK constraint failed` 拒写！** |
| **AAD 关联数据格式** | `"{table}:{row_id}:{field_path}"`（冒号分隔，`08` L1538） | `"ng-gateway:v1\|{table}\|{row_id}\|{field_path}"`（含前缀、竖线分隔，`05` L687, L741） | `(entity_type, entity_id, json_path)`（`04` L1676） | 密文跨模块绝对无法互解 |
| **明文包装类型名** | `PlainSecret` + `REDACTED_SECRET_SENTINEL`（`08` L1519, L1543） | 无独立明文类型，直接 `&str` / `Zeroizing<String>` + `SECRET_MASK_SENTINEL`（`05` L706） | `SecretString` + `SecretPatch` + `SECRET_MASK_SENTINEL`（`04` L1591, L1611, L1650） | 编译期类型名分裂 |
| **引用已删表** | `08` L1493 仍举例 `credentials:3:password` | `05` L103 已彻底删除 `credentials` 表 | 无 | 过时引用误导施工 |

- **统一定标修复方案**：以 **文档 08 密钥路径 + 文档 05 显式 `$enc:v1:` 前缀防歧义 + 文档 04 `SecretString`/`SecretPatch` 强类型** 合并为全仓唯一 SSOT（归属 `ng-gateway-storage::crypto` + `ng-gateway-types::secret`）：
  1. KEK 唯一路径锁定为 `/var/lib/ng-gateway/secrets/master.key`（相对配置 `<runtime_dir>/secrets/master.key`），覆盖入口统一为 `[security].master_key_file` / `NG__SECURITY__MASTER_KEY_FILE` / `$CREDENTIALS_DIRECTORY/master.key`；
  2. 密文线缆格式唯一锁定为扁平字符串 `$enc:v1:aes256gcm:<key_id>:<b64url(nonce_12B || ct || tag_16B)>`（既满足 SQLite `CHECK (LIKE '$enc:v1:%')` 又能与任意用户明文天然区分、单次 Base64 编解码且无 JSON 嵌套膨胀）；
  3. AAD 唯一锁定为 `"ng-gateway:v1|{table}|{row_id}|{field_path}"`；删除文档 08 对已废 `credentials` 表的引用。

---

### 2.2 `[P0 致命冲突]` B-2.2：`point` 表 DDL 缺列 + 命名冲突 + 文档 04/11 违背宪章私自加回坏值策略与位提取

| 字段/能力 | 总宪章 `00` | 文档 05 `point` DDL（L476–496） | 文档 06（L1225–1318）& 文档 07（L832–858） | 文档 04（L2601–2640） | 文档 11（L90, L1344） |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **死区类型** | 数值死区（Absolute/Percent）（L48） | **❌ 缺失！** 仅有单列 `deadband REAL` | `DeadbandConfig::{None, Absolute{threshold}, Percent{percent, range_span}}` | `DeadbandPolicy::{None, Absolute{threshold}, Percent{percent}}`（**缺 `range_span`!**） | `deadband_mode`, `deadband_value`（**缺 `range_span`!**） |
| **最小上报间隔** | 最小/最大上报间隔（L48） | **❌ 缺失！** | `min_report_interval_ms: u32` | ❌ 缺失 | ❌ 缺失 |
| **最大上报间隔** | 最大上报间隔 | **`max_report_gap_ms`**（❌ 列名冲突！） | **`max_report_interval_ms: u32`** | ❌ 缺失 | **`max_report_interval_ms`** |
| **上行坏值策略** | **明确不纳入**（`00` L48、`06` L1212） | 未建列（合规） | 明确排除（合规） | **❌ 违规新增 `OutOfRangePolicy`**（L2621） | **❌ 违规新增 `out_of_range_policy`**（L90, L1344） |
| **状态字位提取** | **明确不纳入**（`00` L48、`06` L1212） | 未建列（合规） | 明确排除（合规） | **❌ 违规新增 `BitExtract { shift, mask }`**（L2637） | **❌ 违规新增 `bit_mask` / `bit_shift`**（L90, L1344） |

- **修复方案**：
  1. 在文档 05 `point` 表 DDL 中将 `deadband`、`max_report_gap_ms` 修正为 5 列精确对齐文档 06/07：
     ```sql
     deadband_type          INTEGER NOT NULL DEFAULT 0 CHECK (deadband_type IN (0, 1, 2)), -- 0=None, 1=Absolute, 2=Percent
     deadband_value         REAL    NULL     CHECK (deadband_value IS NULL OR deadband_value > 0.0),
     deadband_span          REAL    NULL     CHECK (deadband_span IS NULL OR deadband_span > 0.0),
     min_report_interval_ms INTEGER NOT NULL DEFAULT 0 CHECK (min_report_interval_ms >= 0),
     max_report_interval_ms INTEGER NOT NULL DEFAULT 0 CHECK (max_report_interval_ms >= 0),
     CHECK (min_report_interval_ms = 0 OR max_report_interval_ms = 0 OR min_report_interval_ms <= max_report_interval_ms),
     CHECK ((deadband_type = 0 AND deadband_value IS NULL AND deadband_span IS NULL)
         OR (deadband_type = 1 AND deadband_value IS NOT NULL AND deadband_span IS NULL)
         OR (deadband_type = 2 AND deadband_value IS NOT NULL AND deadband_value <= 100.0))
     ```
  2. 从文档 04 删除 `OutOfRangePolicy` 与 `BitExtract`，在 `DeadbandPolicy::Percent` 补齐 `range_span: Option<PositiveFiniteF64>`；从文档 11 删除 `out_of_range_policy`/`bit_mask`/`bit_shift`，补齐 `deadband_span` 与 `min_report_interval_ms`。

---

### 2.3 `[P0 致命冲突]` B-2.3：`driver`、`plugin`、`channel` 表漏掉外部 `.ngpkg` 插件与进程/分片隔离全部关键列

- **冲突实证**：
  1. **`driver` 与 `plugin` 表**（[`redesign/05` L395–439](../redesign/05-seaorm2-and-sqlite-storage-design.md#L395-L439)）仅沿用了旧版 `cdylib` 时代的列（`source INTEGER (0|1)`, `path`, `checksum`, `metadata_json`），**彻底缺失文档 06 Ch.5（L2247–2295）外部 `.ngpkg` 插件运行所需的核心元数据列**：
     - 缺 `signature_status`（`verified | unsigned_allowed`）与 `ed25519_fingerprint TEXT NULL`（重启审计与信任公钥吊销复核必须）；
     - 缺 `exclusive_hardware INTEGER NOT NULL DEFAULT 0`（驱动外部插件热升级走策略 A 蓝绿还是策略 B 热待命切换）；
     - 缺 `capabilities_json TEXT NOT NULL DEFAULT '{}'`（存储 `serial_devices`、`net_raw`、`supported_modes: ["grpc_stream_v1","shm_spsc_v1"]`、`recommended_memory_max_mb`、`recommended_cpu_quota_percent`）；
     - 同一个“内置 vs 外部”字段在 4 份文档中出现 **3 种不同名字和取值**：`source: 0|1`（`05` L400）、`runtime_kind: "builtin" | "external_grpc"`（`10` L996）、`runtime_kind: "builtin_static" | "external_grpc_uds"`（`11` L1372、`12` L277）。
  2. **`channel` 表**（[`redesign/05` L443–457](../redesign/05-seaorm2-and-sqlite-storage-design.md#L443-L457)）：
     - **彻底缺失** 文档 06 L2355 要求的 `plugin_isolation_mode`（`shared_by_type` | `dedicated_channel`，供用户对关键/串口外部插件通道按需勾选独占进程！）；
     - **彻底缺失** 文档 07 L1023 要求的 `dedicated_forward_shard INTEGER NOT NULL DEFAULT 0`（供超大规模通道勾选独占 Forwarder 泵分片）。
- **修复方案**：
  - 在 `05` 的 `driver` & `plugin` 表补齐 `install_source TEXT CHECK (install_source IN ('builtin_static', 'external_grpc_uds'))`（替代模糊的整数 `source`，并统一 `10`/`11`/`12` 对外 JSON 值为 `builtin_static | external_grpc_uds`）、`ed25519_fingerprint TEXT NULL`、`signature_status TEXT NOT NULL DEFAULT 'builtin'`、`exclusive_hardware INTEGER NOT NULL DEFAULT 0`、`capabilities_json TEXT NOT NULL DEFAULT '{}'`；
  - 在 `05` 的 `channel` 表补齐 `plugin_isolation_mode TEXT NOT NULL DEFAULT 'shared_by_type' CHECK (plugin_isolation_mode IN ('shared_by_type', 'dedicated_channel'))` 与 `dedicated_forward_shard INTEGER NOT NULL DEFAULT 0 CHECK (dedicated_forward_shard IN (0, 1))`。

---

### 2.4 `[P0 致命冲突]` B-2.4：`config_snapshot`、`control_audit`、`iec61850_channel_binding` 三张核心表跨文档严重分裂

| 表名 | 冲突维度 | 文档 02 定义 | 文档 05 定义（权威存储设计） | 文档 11 定义 | 致命后果 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **`config_snapshot`** | 作用域、列名、压缩、时间 | `02` L867：`channel_id`（仅南向）、`version`、`operation`、`actor TEXT`、`payload_zstd BLOB`、`created_at` | `05` L622：`scope_kind ('channel'\|'app')`、`scope_id`、`revision`、`actor_user_id FK`、`encoding ('json'\|'zstd')`、`payload_blob BLOB`、`created_at_ms` | `11` L1343：`GET /channels/{id}/snapshots`、`POST /channels/{id}/rollback`（无 `{sid}`！） | 除 `id`/`summary`/`payload_sha256` 外无一列相同；`02` 不支持北向 App 回滚，且 `11` 回滚路由与 `02` `/snapshots/{sid}/rollback` 冲突 |
| **`control_audit`** | 幂等键、SBO 防重放位图、终态枚举 | `02` L1407：`request_id UNIQUE`、`source_kind ('web_user'\|'northward_app')`、`actor`、`target_kind ('point_write'\|'action_invoke')`、**`physical_target`**、**`phase_mask`**、`payload_json`、`status ('pending'\|'succeeded'\|'failed'\|'cancelled'\|'outcome_unknown'\|'crash_unknown')`、`created_at`/`finished_at` | `05` L587：`operation_id`、`principal`、`actor_user_id`、`source_kind ('rest'\|'northward_rpc'\|'northward_write')`、`UNIQUE(principal, idempotency_key)`、`target_kind ('point'\|'action')`、**❌ 缺失 `physical_target` 与 `phase_mask`**、`request_json`、`state ('pending'\|'dispatched'\|'succeeded'\|'rejected'\|'failed'\|'timeout'\|'cancelled')`（**❌ 缺失 `outcome_unknown` 与 `crash_unknown`**）、`created_at_ms`/`finished_at_ms` | 未写具体字段 | **工业安全 P0**：文档 05 漏掉 SBO 防重放核心列 `phase_mask`、`physical_target` 与崩溃/超时未知态 `outcome_unknown`/`crash_unknown`！启动一行 SQL 崩溃收口（`02` L1399）在 `05` 上直接触发 `CHECK constraint failed`！ |
| **`iec61850_channel_binding`** | 枚举值、列名、API 路径 | `02` L1192：`binding_kind IN ('mms_report', 'goose_source')`、`config_json`、`updated_at`；API `/api/channels/{id}/iec61850-bindings` | `05` L511：`binding_kind IN ('mms_report', 'goose')`、`report_id`、`conf_rev`、`enabled`、`binding_json`、`created_at_ms`/`updated_at_ms`；API `/api/channels/{channel_id}/iec61850-bindings` | `11` L1398：API `/api/v1/channels/{id}/iec61850/bindings?kind=rcb\|dataset\|goose_sub\|goose_pub` | 3 份文档给出了 3 套枚举（`goose_source` vs `goose` vs `rcb/dataset/goose_sub/goose_pub`）、2 套载荷列名、2 套 URL 路径 |

- **修复方案（统一以文档 05 命名风格 `*_at_ms` + `STRICT` 为骨架吸收文档 02 安全字段）**：
  1. `config_snapshot` 采用文档 05 支持 `('channel', 'app')` 的完整表结构，并补入文档 02 的 `operation TEXT NOT NULL` 字段；API 统一为 `GET /api/v1/{channels|apps}/{id}/snapshots`、`GET .../snapshots/{sid}/diff`、`POST .../snapshots/{sid}/rollback`。
  2. `control_audit` 采用文档 05 骨架（保留 `operation_id`, `principal`, `actor_user_id`, `UNIQUE(principal, idempotency_key)`, `*_at_ms`），**强制补入** `physical_target TEXT NOT NULL`、`phase_mask INTEGER NOT NULL DEFAULT 0`，并将 `state CHECK` 扩展包含 `'outcome_unknown'` 与 `'crash_unknown'`（同步修改防删触发器 `trg_control_audit_no_delete_active` 保护 `pending`/`dispatched`）。
  3. `iec61850_channel_binding` 唯一锁定文档 05 的表结构与 `binding_kind IN ('mms_report', 'goose')`；URL 统一为 `/api/v1/channels/{id}/iec61850/bindings`（同步修正文档 02/05/11）。

---

### 2.5 `[P0 致命冲突]` B-2.5：Wire Tap、系统健康、`ng-netd` 发现、`/probe` RBAC、API 前缀与 `[web.tls]` 全线跨文档分叉

| 冲突项 | 文档 A 规定 | 文档 B / C 规定 | 修复定标 |
| :--- | :--- | :--- | :--- |
| **1. Wire Tap 全套 REST & WS API** | `11` L1416–1419：`POST/DELETE /api/v1/channels/{id}/wire-tap`（单通道，TTL≤600s，环≤512KiB）、`GET /api/v1/channels/{id}/wire-tap/export`、`GET /api/v1/ws/wire-tap`；权限 `wire_tap:read` 或 Admin（L805） | `12` L1327, L1348–1355：`POST/GET /api/wire-tap/sessions`（支持南向+北向双目标，TTL≤1800s，环 2–16MiB）、`POST .../stop`、`DELETE .../{id}`、`GET .../{id}/export`、`GET /api/wire-tap/dissector/lua`、`GET /api/ws/wire-tap/{session_id}`；**全员 `SYSTEM_ADMIN`**（L1344） | **采用文档 12 完备会话模型**（统一加 `/api/v1` 前缀，WS 票据走 `POST /api/v1/auth/ws-ticket`），全员 `SYSTEM_ADMIN`，同步重写文档 11 §4.4 ④ 与 §1.6 |
| **2. 系统健康水位端点** | `00` L193 & `10` L835：`GET /api/system/health/resources` | `11` L1388：`GET /api/v1/system/health` | 统一锁定 **`GET /api/v1/system/health/resources`**（DTO 归属 `ng-gateway-web/src/dto/system.rs`，非已删除的 `ng-gateway-contracts`！） |
| **3. `ng-netd` 降级能力探测** | `02` L560, L674：`GET /api/network/capabilities` → `{"supported": false}` | `03` L678：`GET /api/v1/network/capabilities` → `{"daemonAvailable": false}`；`11` L1379：`GET /api/v1/system/capabilities` → `{"host_network_daemon_available": false}`（L1380 又写成 `daemon_available`） | 统一锁定：首屏菜单剪枝调用 `GET /api/v1/system/capabilities`（返回 `{"networkDaemonAvailable": bool, ...}`），同时 `GET /api/v1/network/capabilities` 返回 `{"supported": false, "reason": "netd_unavailable"}` 作页面直达兜底 |
| **4. `/probe` & `/install` RBAC 红线** | `06` L2303：`POST /api/driver/probe` 升格为 `SYSTEM_ADMIN` **或 `driver:create` / `plugin:create`** | `08` L416, L2182 (`SEC-T01`)：**仅限 `SYSTEM_ADMIN`**，持有 `driver:create` 的非管理员调 `/probe` 与 `/install` 必返 `403`！ | **安全从严，锁定文档 08 `SEC-T01`**：`/probe` 与 `/install` 严格仅限 `SYSTEM_ADMIN`（可执行代码安装等同宿主提权，不得下放普通业务角色） |
| **5. 全局 API 前缀** | `02`, `05`, `06`, `10`, `12`：`/api/...`（无 `/v1`） | `04`, `08`, `11`：`/api/v1/...`（带 `/v1`） | 统一锁定 **`/api/v1/...`**（配合零向前兼容 + 废 `X-Gateway-Contract: boot`），全套 14 份文档统一替换 |
| **6. `[web.tls]` 配置键与明文策略** | `02` L1584–1597：`http_port = 8978`, `allow_http_redirect = false`（开启后 `8978` 仅做 308 跳转）, `[web.tls] enabled = true, mode = "self_signed"` | `11` L443, L1434：`port = 8978`, `allow_plaintext_with_tls = false`（开启后 `8978` 完整提供明文 HTTP）, `[web.tls] mode = "disabled" \| "provided" \| "managed"` | 统一锁定 **文档 11 枚举模式** `mode = "disabled" \| "provided" \| "managed"`（消除 `enabled` + `mode` 双变量非法状态！）+ `port = 8978` + `allow_plaintext_with_tls = false`（默认关闭 `8978`；可选 `redirect` 另作枚举 `PlaintextPolicy::{Disabled, RedirectToHttps, ServePlaintext}`） |

---

### 2.6 `[P1 需补充对齐]` B-2.6：已锁定排除范围与已删除 Crate / 依赖在文档 01 / 08 / 10 / 11 / 12 中多处回潮

1. **已明确“暂不纳入”的 4 项功能与 P2 功能在文档 11 & 08 中违规落地**：
   - 总宪章 [`00` L46](../redesign/00-master-redesign-plan.md#L46) 与 [`05` §6.1 L2155](../redesign/05-seaorm2-and-sqlite-storage-design.md#L2155) 明确锁定**本阶段暂不纳入**：`VACUUM INTO` 热备/恢复、声明式配置导入导出（GitOps）、通用 `audit_log` 表，且 `Store-and-Forward` 属于 **P2（文档 13）**；
   - 然而 [`redesign/11` L96, L100, L123-124, L160, L324, L765, L1358, L1392](../redesign/11-web-axum-openapi-and-ui-redesign.md#L123-L124) 把 `backup`/`restore` (`.ngbak`)、`audit-logs`、`config_gitops` (`/api/v1/config/{export,apply}`)、`AuditLogService` 和 P2 的 `DeliveryPolicyDto (disk_store_and_forward)` 全量写进了 Wave 2–4 的 `AppState`、Axum 路由和 Vue 表单；[`redesign/08` L1482](../redesign/08-security-hardening-and-bug-remediation-design.md#L1482) 也引用了 `POST /api/v1/system/backup`。
2. **密码最小长度回潮冲突**：
   - 总宪章 [`00` L24, L49](../redesign/00-master-redesign-plan.md#L49) 与 [`08` §3.2 L1928](../redesign/08-security-hardening-and-bug-remediation-design.md#L1928) 严格锁定**保持 15 位最小密码**；但 [`redesign/11` L618](../redesign/11-web-axum-openapi-and-ui-redesign.md#L618) 写成了 `default 12`！
3. **已撤除 Crate 与第三方依赖残留（会导致直接编译报错）**：
   - [`redesign/01` L134, L465](../redesign/01-code-quality-rust2024-and-workspace-design.md#L465) 根 `Cargo.toml` 模板仍写 **`jmespath = "0.4"`**，违背 `00/06/09/13` 锁定的 **`jaq-core = "3.1.2"`**；
   - [`redesign/11` L43, L149](../redesign/11-web-axum-openapi-and-ui-redesign.md#L43) 仍引用已合并撤除的 **`ng-gateway-models`** 与 **`ng-gateway-domain`**（应全部统一为 `ng-gateway-types` + `ng-gateway-core`）；
   - [`redesign/10` L842](../redesign/10-admission-quota-retirement-and-lifecycle-design.md#L842) 仍将 `SystemResourceHealthView` 放在已删除的 **`ng-gateway-contracts`**；
   - [`redesign/12` L516, L1360](../redesign/12-support-bundle-and-wire-tap-design.md#L1360) 仍派生已移除的 **`validator::Validate`**（应统一为 `garde::Validate`）；
   - [`redesign/00` L21, L46, L115, L196](../redesign/00-master-redesign-plan.md#L46) 与 [`02` L47](../redesign/02-architecture-simplification-and-netd-design.md#L47) 写“21 核心表 / **1** 个保护触发器”，而 [`05` L22, L181, L358, L615](../redesign/05-seaorm2-and-sqlite-storage-design.md#L181) 实际定义了 **2 个**保护触发器（`trg_certificate_crl_monotonic` + `trg_control_audit_no_delete_active`）。

#### `[P2 需细化]` B-2.7：`app.config_json` 中 `mapped_json` 迁移 `jaq-core` 后缺少表达式格式版本标记
- **风险**：Kafka / Pulsar 的 `mapped_json` 表达式存于 `app.config_json` 内部 JSON；从 JMESPath 破坏式切换至 `jaq-core 3.1.2`（`jq` 语法）后，若升级存量数据库，旧 JMESPath 表达式（如 `device_name` 缺少前导点 `.`）既无 `expr_engine: "jq_v1"` / `config_schema_version` 标识，又可能在极少数表达式上“碰巧合法但语义完全不同”（如算术/逻辑差异）。
- **修复方案**：在 `MappedJsonConfig`（归属 `ng-gateway-spi::northward-codec`）显式加入 `#[serde(default)] pub expr_dialect: ExprDialect`（唯一合法值 `JqV1`），启动加载旧未带该字段的 `mapped_json` 配置时明确在日志和健康接口中给出 `422` 迁移提示而非静默误算。

---

## 审查面三：双缓冲预校验热更新在独占硬件（串口、单主站 PLC、GOOSE 网卡）下的盲区审计

精读 [`redesign/02` §3.2（L882–L1180）](../redesign/02-architecture-simplification-and-netd-design.md#L882-L1180) 与 [`redesign/06` §1.1（L129–L240） & §5.6（L3593–L3680）](../redesign/06-drivers-protocols-and-grpc-uds-plugin-design.md#L3593-L3680) 后，发现**外部插件热升级写得很扎实，但内置 10 个静态驱动的热更新存在 4 项严重断层与盲区**：

### `[P0 致命冲突]` B-3.1：内置 `SouthwardDriver` Trait 与 `HotReloadCoordinator` 存在编译级契约断层
- **事实核验**：
  1. `02` L982–1168 的 `HotReloadCoordinator` 依赖：
     - `driver: Arc<dyn SouthwardDriver>`（动态 trait 对象）；
     - `factory.resource_exclusivity(&candidate) -> ResourceExclusivity`；
     - `old.driver.suspend_transport().await`（暂停并释放串口/硬件句柄，保持驱动内存热待命）；
     - `old.driver.resume_transport().await`（新实例失败时毫秒级重开旧串口恢复采集）；
     - `new_handle.driver.start(strict_connect: bool)` 与 `old.driver.stop()`（无参数）。
  2. 然而权威 SPI 设计 `06` L129–L175 定义的 `pub trait SouthwardDriver`：
     - 使用 Rust 2024 AFIT（`-> impl Future<...> + Send`），**根本不是 `dyn`-compatible**，无法构造 `Arc<dyn SouthwardDriver>`（`06` 规定统一持有静态枚举 `Arc<SouthwardDriverHandle>`）；
     - `start(&self)` 无 `strict_connect` 参数、`stop(&self, deadline: Instant)` 必传截止时间；
     - **完全遗漏了 `resource_exclusivity()`、`suspend_transport(deadline)`、`resume_transport(deadline)`！** 文档 06 仅为外部 gRPC-UDS 插件定义了 `SouthwardService::ReleaseHardware` + `ActivateChannel`（`06` L2578, L3667），却忘了给内置静态驱动（Modbus RTU、DL/T 645、CJ/T 188、DNP3 Serial 等）补上对称接口！
- **修复方案**：在 `ng-gateway-spi::SouthwardDriver` 与 `SouthwardDriverHandle` 静态枚举上统一补齐三件套方法（与外部 gRPC 插件的 `ValidateConfig` / `ReleaseHardware` / `ActivateChannel` 100% 同构）：
  - `fn exclusivity_key(&self) -> Option<ExclusiveResourceKey>`（见 B-3.2）；
  - `fn release_transport(&self, deadline: Instant) -> impl Future<Output = DriverResult<()>> + Send`（排空当前总线帧并关闭串口/会话 FD，保留已编译状态热待命）；
  - `fn reacquire_transport(&self, deadline: Instant) -> impl Future<Output = DriverResult<()>> + Send`（失败回切秒级重开旧传输）；
  - `start(&self, mode: StartMode)`（区分 `BackgroundSupervise` 与 `StrictHandshake(Instant)`）。

### `[P0 致命遗漏]` B-3.2：忽略在途物理控制（`ControlService`）、单主站/单连接 TCP PLC 与跨通道资源冲突仲裁
- **盲区 1（在途物理控制竞态）**：`02` L1080–1081 在执行 `ExclusiveHardware` 切换时仅调用了 `self.collector.pause_channel(channel_id).await` + `old.driver.suspend_transport().await`，**完全没有暂停或排空 `ControlService` 对该通道的在途物理写操作！** 若此时北向 MQTT RPC 或 Web 正在经同一 `/dev/ttyUSB0` 下发 Modbus FC06 写寄存器或 CJ/T 188 关阀指令，串口 FD 将在写半帧时被强行关闭或与新通道争抢 `TIOCEXCL` 排他锁。
- **盲区 2（单主站 / 单连接 TCP 工业设备被错归为 `SharedNetwork`）**：`02` L993–997 仅把串口 `/dev/ttyS1` 和 L2 网卡标为 `ExclusiveHardware`，却将所有 TCP 驱动归入 `SharedNetwork`：
  - **老款串口服务器 / 单连接 Modbus TCP 网关**（如 Moxa NPort 默认 `Max Connection = 1`）、**老款 Siemens S7-200/300**（剩余连接槽位仅 1 个）、**严格单主站 IEC 60870-5-104 RTU**（第二条同源 TCP 会被 RTU 直接 RST 或顶掉旧连接）、以及**持有 `ResvTms` 独占预约的 IEC 61850 BRCB**，本质上是**对端独占（Peer-Exclusive）**！
  - 按 `02` 现有逻辑，新通道 `start(strict_connect = true)` 会在旧通道仍占着唯一连接时硬连，导致要么新通道被 PLC 拒绝引发“合法修改永远失败”，要么把旧连接踢下线破坏“旧通道零中断”承诺！
  - 反过来，Linux `AF_PACKET` GOOSE 接收句柄（`06` §4.3）在内核层天然支持双 Socket 并行绑定同一物理网卡（`PACKET_MR_MULTICAST` 按 socket fd 独立引用计数），反倒**不需要**强制中断旧接收！
- **盲区 3（跨通道串口冲突 & 换串口不冲突）**：
  - 当通道 A 从 `/dev/ttyUSB0` 改配到 `/dev/ttyUSB1`（两把不同硬件）时，旧通道根本不占 `/dev/ttyUSB1`，**无需暂停旧通道**即可直接对 `/dev/ttyUSB1` 做 Make-Before-Break 预检；
  - 若 `/dev/ttyUSB1` 已被**通道 B** 占用，目前两份文档均缺少**全网关级 `ExclusiveResourceRegistry`**（以标准化键 `Serial("/dev/ttyUSB1")` / `PeerExclusive("tcp://10.0.0.5:2404")` 做占用仲裁），导致新通道直接撞上通道 B 的串口并相互打架！
- **修复方案**：
  1. 引入全网关级 **`ExclusiveResourceKey`** 与 **`ExclusiveResourceRegistry`**：
     - 键空间：`SerialPort(CanonicalPath)`（经 `realpath` 归一化 `/dev/serial/by-id/...` → `/dev/ttyUSB0`，防符号链接绕过！）、`PeerExclusiveEndpoint(Protocol, Host, Port)`（在通道配置中提供可选项 `single_session_peer: bool`，对 IEC 104 / IEC 61850 BRCB 默认或按配置启用）；
     - 仅当 `old_key.is_some() && old_key == new_key` 时才走 **Break-Before-Make（热待命短暂切换）**；当 `new_key` 被**其他通道**占用时在 Phase 2 直接返回 `409 RESOURCE_IN_USE` 拒绝；当 `old_key != new_key` 且未冲突时直接走 **Make-Before-Break（零中断）**！
  2. Break-Before-Make 切换窗必须执行三步协同冻结：**① `control_service.quiesce_channel(channel_id, drain_timeout)`（阻新控 + 等在途控制收口）→ ② `collector.pause_channel(channel_id)` → ③ `old.driver.release_transport(drain_deadline)`**。

### `[P0 致命缺陷]` B-3.3：Phase 3/4 顺序颠倒诱发无效断采 + 回滚失败 `let _ =` 静默吞错并谎报状态
- **源码级证据**：
  1. [`redesign/02` L1073–1104](../redesign/02-architecture-simplification-and-netd-design.md#L1073-L1104)：Phase 3 先暂停旧硬件并启动新驱动上现场总线发包，Phase 4 才提交 SQLite！这意味着如果请求包含“通道名唯一冲突”或“外键失效”等纯 DB 约束错误，也会白白触发一次现场串口停采与重连；
  2. [`redesign/02` L1167 & L1176](../redesign/02-architecture-simplification-and-netd-design.md#L1167)：
     ```rust
     if exclusive_handover {
         if let Some(old) = previous {
             let _ = old.driver.resume_transport().await; // ❌ 静默吞掉恢复失败！
             self.collector.resume_channel(old.channel_id).await;
         }
     }
     ```
     一旦现场 RS-485 USB 转接头松动或串口句柄未释放导致新通道启动失败 **且** 旧通道 `resume_transport()` 也失败，代码静默丢弃错误，HTTP 响应仍向运维谎报 `"previousRuntimePreserved": true`（L1176）！
- **修复方案**：
  1. 在进入 Phase 3 硬件切换前，增加 **Phase 2.5 纯数据库静态约束预检**（在读事务校验通道/设备/点位唯一键、外键及引用合法性），把所有可静态发现的 DB 错误拦截在触碰现场硬件之前；
  2. `rollback_staged` 必须显式捕获 `reacquire_transport` 返回的 `Result`：若恢复成功则返 `previousRuntimePreserved: true`；若回切也失败，必须将通道状态标记为 `Degraded/Reconnecting`、启动后台监督重连、记 `ERROR` 日志与告警指标，并在 RFC 9457 响应中如实返回 **`"previousRuntimePreserved": false` + `rollbackError`**，严禁谎报！

### `[P1 需补充对齐]` B-3.4：热更新重建全新空 `ChannelStateStore`，未迁移未变更点位的 SoA 状态与死区锚点
- **证据**：[`redesign/02` L1049](../redesign/02-architecture-simplification-and-netd-design.md#L1049) 直接构造全新空白 `ChannelStateStore::from_topology(&candidate)`。
- **业务影响**：运维在 1,000 点通道上仅修改了 1 个点位的名称或新增 1 个点位并热更新后，其余 999 个未变点位丢失最新快照、`anchor_num` 死区锚点与 `last_reported_mono_ms`：
  - 对于变化上报型协议（IEC 104、IEC 61850 BRCB/GOOSE、OPC UA 订阅）或慢速抄表通道（每 5 分钟轮询一次的 DL/T 645 电表），实时监控 WS 与北向 `LatestDelivery` 会长时间变空；
  - 首次新采样全部视为“初次上报”穿透死区，引起 999 点无意义的全量北向推送风暴。
- **修复方案**：提供 `ChannelStateStore::from_topology_inheriting(&candidate, &old.state)`，按 `(device_id, point_id)` 匹配且 `data_type` / `transform` 未变更的点位，直接拷贝原 SoA 热/冷槽位与写者私有死区锚点状态至新槽位索引。

---

## 审查面四：打包、部署、产线刷机与安装脚本闭环查漏

对仓库 `deploy/` 下全部 **Linux（nfpm/hooks/packaging/runtime/systemd/factory）+ Docker + Compose + Helm + Homebrew** 源码逐文件实地排查，对照 14 份重构文档的覆盖情况如下：

### 4.1 全平台打包/部署/产线刷机脚本缺口全景矩阵

| 文件路径（现网精确行号） | 现网硬编码行为 | 与重构架构的冲突点 | 14 份文档覆盖度 | 定级 |
| :--- | :--- | :--- | :---: | :---: |
| [`deploy/linux/scripts/factory/golden-sanitize.sh#L62-L103`](../../../deploy/linux/scripts/factory/golden-sanitize.sh#L62-L103) | ① L81 只清 `data certs pki logs ap config`；② L87/L90 以 `root:root 0700/0600` 建目录与 `gateway.toml`；③ L63/L103 未停/未启用 `ng-netd.service` | ① **漏删 `secrets/master.key`，全产线刷机设备共享同一把主密钥！** ② **`User=ng-gateway` 刷机首启 100% `EACCES` 崩溃循环！** ③ 漏停/启 `ng-netd` | **0%（未提及）** | **P0 致命** |
| [`deploy/linux/scripts/factory/verify-empty-root.sh#L22-L38`](../../../deploy/linux/scripts/factory/verify-empty-root.sh#L22-L38) | 只扫描 `data certs pki logs ap drivers/custom plugins/custom` | **漏检 `secrets/` 残留 `master.key`**；未校验目录属主是否归属 `ng-gateway` / `ng-netd` | **0%（未提及）** | **P0 致命** |
| [`redesign/02` `ng-gateway.service` L824](../redesign/02-architecture-simplification-and-netd-design.md#L824) | `ProtectSystem=strict` + `ReadWritePaths=/var/lib/ng-gateway/data /var/lib/ng-gateway/logs /var/lib/ng-gateway/certs` | **漏列 `/var/lib/ng-gateway/secrets`、`/var/lib/ng-gateway/pki`、`/var/lib/ng-gateway/drivers/custom`、`/var/lib/ng-gateway/plugins/custom`！** 首启生成 `master.key`、OPC UA 建证书、装外部 `.ngpkg` 全报 `EROFS`！ | 自身设计遗漏 | **P0 致命** |
| [`deploy/linux/scripts/hooks/postinstall.sh#L15-L198`](../../../deploy/linux/scripts/hooks/postinstall.sh#L15-L198) | ① L15 跑 `verify-builtin.sh --package-only`；② L17–56 强校验并软链 `drivers/builtin` & `plugins/builtin`；③ 无系统用户创建、无 `dialout` 加组、无 `secrets/`/`logs/`/`ap/` 创建、无升级 `chown root→ng-gateway`；④ 未装/未启 `ng-netd.service` | 去掉 15 个 `.so` 后 **`dpkg -i`/`rpm -i` 第 15 行直接失败**；老版本原地升级后 `root:root 0600` 的 `.db`/`gateway.toml`/`pki` 令 `User=ng-gateway` 全部不可读；`ng-netd` 未拉起 | 仅 `11` 提了一句健康检查端口 | **P0 致命** |
| [`deploy/linux/nfpm/nfpm.deb.yaml.tmpl#L26-L36`](../../../deploy/linux/nfpm/nfpm.deb.yaml.tmpl#L26-L36) & [`nfpm.rpm.yaml.tmpl#L29-L41`](../../../deploy/linux/nfpm/nfpm.rpm.yaml.tmpl#L29-L41) | 打包 `libexec/*`、`drivers/builtin/*`、`plugins/builtin/*`；无 `ng-netd`、无 `ng-netd.service`、无 `50-ng-netd.rules`、无 `polkitd` 推荐依赖 | 静态编译后 glob 找不到文件直接打包报错；安装包缺 `ng-netd` 及 polkit 规则 | 仅 `03` 提了重写 `xtask package linux` | **P0 致命** |
| [`deploy/linux/scripts/runtime/initialize-config.sh#L1-L34`](../../../deploy/linux/scripts/runtime/initialize-config.sh#L1-L34) | `umask 077` + `chmod 0600` 以 `root` 创建 `/var/lib/ng-gateway/config/gateway.toml` | `User=ng-gateway` 无法读取 `root:root 0600` 配置文件，启动即 `EACCES` | **0%（未提及）** | **P0 致命** |
| [`deploy/linux/scripts/runtime/init-network.sh#L3,L340-L460`](../../../deploy/linux/scripts/runtime/init-network.sh#L3) | 以 `root` + `umask 077` 写入 `/var/lib/ng-gateway/ap/{ap-env,hostapd.conf,dnsmasq-ap.conf}` | **`User=ng-netd` 无法读写 `root:root 0600` 的 AP 配置文件**，`ng-netd` AP 管理全面报错 | **0%（未提及）** | **P0 致命** |
| [`deploy/linux/systemd/ng-gateway-installation.service#L10-L18`](../../../deploy/linux/systemd/ng-gateway-installation.service#L10-L18) | `User=root`, `ExecStartPre=...verify-builtin.sh`, `ExecStart=... --init-empty` | ① 调已删 `verify-builtin.sh`；② 以 `root:root 0600` 建出 `ng-gateway.db` 锁死 `User=ng-gateway`；③ **`--init-empty` 在 14 份文档中 `0` 提及**（见 B-4.3） | 仅 `02` L834 一句顺带提改 `User=ng-gateway` | **P0 致命** |
| [`deploy/linux/scripts/hooks/preremove.sh#L56-L108`](../../../deploy/linux/scripts/hooks/preremove.sh#L56-L108) | 升级/卸载未停 `ng-netd.service`，卸载未删 `ng-netd.service`、`ng-gateway-installation.service` 与 `50-ng-netd.rules` | 卸载后残留运行中的 `ng-netd` 与 polkit 规则 | **0%（未提及）** | **P1 需补齐** |
| [`deploy/linux/scripts/runtime/verify-image.sh#L154-L215`](../../../deploy/linux/scripts/runtime/verify-image.sh#L154-L215) | ① 漏检 `ng-netd.service` 与非 root UID；② L166 硬写 `http://127.0.0.1:8978`；③ L176 错查 `/etc/ng-gateway/hostapd.conf`；④ 漏检 `secrets/master.key` 存在性与权限/唯一性 | 产线出厂 QA 脚本漏检核心安全项且开 TLS 后误报 FAIL | 仅 `11` 提了一句端口自适应 | **P1 需补齐** |
| [`deploy/docker/gateway.Dockerfile#L88,L152-L290`](../../../deploy/docker/gateway.Dockerfile#L152-L290) | ① 装 `libpcap0.8-dev`/`libpcap0.8`；② 调废弃 `verify-ui`/`--cohort-path-file`/`verify-builtin.sh` 与 `sdk-reference-builder`；③ 复制 `drivers/builtin`/`plugins/builtin`/`libexec`；④ **无 `USER` 指令（以 `root` 运行！）**；⑤ 缺 `/app/secrets`（`0700`）与 `8978/8979` | Docker 镜像**无法构建**；运行时仍为 `root`；未预建安全密钥目录 | 仅 `11` 提了改 `EXPOSE 8978/8979` | **P0 致命** |
| [`deploy/compose/docker-compose.single.yaml#L14-L24`](../../../deploy/compose/docker-compose.single.yaml#L14-L24)（及 `offline`/`observability`） | 仅挂载 `gateway-data:/app/data`、`drivers/custom`、`plugins/custom`；**未挂载 `/app/secrets`（`master.key`）持久化卷**！ | **`docker compose up -d --force-recreate` 瞬间清空容器层 `master.key`，`gateway-data` 里的所有加密通道/App 凭据永久不可解密！** | **0%（未提及）** | **P0 致命** |
| [`deploy/helm/ng-gateway/templates/{deployment,pvc,installation-job,servicemonitor,podmonitor,configmap}.yaml`](../../../deploy/helm/ng-gateway/templates/deployment.yaml#L155-L185) & [`values.yaml#L60-L235`](../../../deploy/helm/ng-gateway/values.yaml#L60-L235) | ① **未挂载 `/app/secrets`（PVC 或 K8s Secret）**；② `podSecurityContext`/`securityContext` 默认空（root）；③ `servicemonitor.yaml`/`podmonitor.yaml` L26 硬写 `port: http`；④ `values.yaml` & `configmap.yaml` & `values.schema.json` 仍注入 **40+ 个已退役 `ByteBudget`/`nativeLibraries`/`extensionStore` 环境变量**；⑤ `installation-job.yaml` L26 & `deployment.yaml` L72 强依赖 `--init-empty` 且未挂载 `/app/secrets` | ① **Pod 重建永久丢失 `master.key` 导致全库凭据作废**；② 开 TLS 关 `8978` 后 Prometheus Monitor 抓取断裂；③ 废弃 `NG__*` 环境变量触发配置反序列化失败；④ 删 `--init-empty` 会直接打爆 Helm 初始化 | 仅 `11` 补了 `deployment`/`service` 探针，其余全部遗漏 | **P0 致命** |
| [`deploy/homebrew/Formula/ng-gateway.rb.tmpl#L32-L125`](../../../deploy/homebrew/Formula/ng-gateway.rb.tmpl#L32-L125) & [`package-tarball.sh#L71-L95`](../../../deploy/homebrew/scripts/package-tarball.sh#L71-L95) | Formula 安装与每次启动硬调 `verify-builtin.sh` 及 `drivers/builtin` 软链；漏建 `secrets/` 目录；未装 `ng-iec61850-lint`；`package-tarball.sh` 调已删 `verify-ui`/`--cohort-path-file` | macOS `brew install` 与 `brew services start` **100% 失败** | 仅 `03` 提了 `xtask package macos` | **P0 致命** |

### 4.2 关键部署闭环缺失的 3 项硬核修复方案

#### `[P0 致命]` B-4.1：Linux 降权、用户/权限迁移、`ng-netd` 打包与产线母盘脱敏全链修复清单
1. **`ng-gateway.service`（修正 `02` L824）**：
   - 将 `ReadWritePaths` 补齐为：
     `ReadWritePaths=/var/lib/ng-gateway/data /var/lib/ng-gateway/logs /var/lib/ng-gateway/certs /var/lib/ng-gateway/pki /var/lib/ng-gateway/secrets /var/lib/ng-gateway/drivers/custom /var/lib/ng-gateway/plugins/custom`；
   - 增加 `ReadOnlyPaths=/var/lib/ng-gateway/config /etc/ng-gateway/trust`；
   - 增加 `/etc/sysctl.d/50-ng-gateway-icmp.conf` 或 `ng-netd` 代理以保证降权后 ICMP Ping 可用。
2. **`postinstall.sh` 全量升级**：
   - 删除 `verify-builtin.sh` 调用及 `drivers/builtin` / `plugins/builtin` 软链校验（改为仅确保 `drivers/custom` & `plugins/custom` 存在）；
   - 幂等创建系统组与用户：`getent group ng-gateway || groupadd --system ng-gateway`、`id -u ng-gateway || useradd --system --gid ng-gateway --home-dir /var/lib/ng-gateway --shell /usr/sbin/nologin ng-gateway`、`usermod -aG dialout ng-gateway`、`id -u ng-netd || useradd --system --gid ng-gateway --home-dir /nonexistent --shell /usr/sbin/nologin ng-netd`；
   - 创建全部目录并精准赋权：`secrets`（`0700 ng-gateway:ng-gateway`）、`data`/`data/state`/`certs`/`pki`/`logs`/`drivers/custom`/`plugins/custom`（`0700/0750 ng-gateway:ng-gateway`）、`config`（`0750 ng-gateway:ng-gateway`，`gateway.toml` `0640 ng-gateway:ng-gateway`）、`ap`（`0750 ng-netd:ng-gateway`）、`/etc/ng-gateway/env`（`0640 root:ng-gateway`）；
   - **存量 `root -> ng-gateway` 原地升级迁移**：使用 `chown -hR ng-gateway:ng-gateway` 仅迁移非符号链接的常规目录/文件（`data`, `certs`, `pki`, `logs`, `config`, `secrets`, `drivers/custom`, `plugins/custom`），并对 `ap/` 执行 `chown -hR ng-netd:ng-gateway`（`hostapd.conf` `0600 ng-netd:ng-gateway`）；
   - 同步安装并启用 `ng-netd.service`（同时覆盖 live 与 offline chroot 两种模式）。
3. **`nfpm.{deb,rpm}.yaml.tmpl` + `init-network.sh` + `initialize-config.sh` + `preremove.sh`**：
   - `nfpm` 模板移除 `libexec/*`、`drivers/builtin/*`、`plugins/builtin/*`；新增 `/opt/ng-gateway/bin/ng-netd`、`/opt/ng-gateway/bin/ng-iec61850-lint`、`/lib/systemd/system/ng-netd.service`（RPM `/usr/lib/systemd/system/ng-netd.service`）、`/usr/share/polkit-1/rules.d/50-ng-netd.rules`，在 `recommends` 补充 `polkitd` / `polkit`；
   - `initialize-config.sh` 增加可选属主参数或按已存在 `ng-gateway` 用户设置 `0640 ng-gateway:ng-gateway`；
   - `init-network.sh` 在 `boot_publish_files` 完成后对 `/var/lib/ng-gateway/ap` 与 `ap-env`/`hostapd.conf`/`dnsmasq-ap.conf` 执行 `chown ng-netd:ng-gateway`（`hostapd.conf` 设 `0600`，其余 `0640`）；
   - `preremove.sh` 同步停/卸 `ng-netd.service` 与清理 polkit 规则。
4. **产线刷机防雷（`golden-sanitize.sh` + `verify-empty-root.sh` + `verify-image.sh`）**：
   - `golden-sanitize.sh`：停服循环加入 `ng-netd.service`；清理列表**必须加入 `secrets`**（彻底抹除 `master.key`！）；重建空目录与 `gateway.toml` 后显式 `chown ng-gateway:ng-gateway`（`ap` 属 `ng-netd:ng-gateway`）；重新启用 `ng-netd.service`；
   - `verify-empty-root.sh`：**必须将 `secrets` 加入强制空目录扫描列表**，一旦发现母盘残留 `master.key` 立即阻断制镜！并断言 `data`/`config`/`secrets` 属主为 `ng-gateway`；
   - `verify-image.sh`：新增 `ng-netd.service` 存活检查、校验 `ng-gateway-bin` 运行用户为 `ng-gateway`（非 `root`）、校验 `/var/lib/ng-gateway/secrets/master.key` 存在且权限 `0600` 属主 `ng-gateway`（可与 `--golden-master-key-sha256` 比对防克隆碰撞）、修正 `hostapd.conf` 路径为 `/var/lib/ng-gateway/ap/hostapd.conf`、按 `[web.tls].mode` 自适应健康检查 `8978` 或 `8979`。

#### `[P0 致命]` B-4.2：Docker / Compose / Helm `master.key` 持久化、非 root 与清理废弃配置键
1. **Docker 镜像（`deploy/docker/gateway.Dockerfile`）**：
   - 构建期卸载 `libpcap0.8-dev` 与运行期 `libpcap0.8`（已切纯 Rust `AF_PACKET`）；移除 `verify-ui`/`--cohort-path-file`/`verify-builtin.sh`/`sdk-reference-builder` 及 `drivers/builtin`/`plugins/builtin`/`libexec` 复制；
   - 创建固定 UID/GID `10001:10001` 的非特权用户 `ng-gateway`，创建 `/app/{data,data/state,certs,pki,secrets,logs,drivers/custom,plugins/custom}` 并 `chown 10001:10001`（`/app/secrets` 设 `0700`），在末尾显式声明 **`USER 10001:10001`**；
   - `EXPOSE 8978 8979`，`HEALTHCHECK` 改为自适应或明确端口 `8978`（不再误写 `8878`）。
2. **Docker Compose & Helm `master.key` 持久化（防重建毁库）**：
   - `docker-compose.*.yaml`：统一补挂持久化卷 `gateway-secrets:/app/secrets`（或支持 `NG__SECURITY__MASTER_KEY_FILE=/run/secrets/ng_master_key` Docker Secret）；端口统一 `8978:8978` / `8979:8979`；
   - Helm Chart：
     - 在 `values.yaml`、`pvc.yaml`、`deployment.yaml`、`installation-job.yaml` 中新增 **`persistence.gatewaySecrets`**（默认支持 `existingSecret` 注入只读 K8s Secret `/app/secrets/master.key` [推荐生产]，或自动创建 PVC 挂载至 `/app/secrets`，并与 `data` 卷物理分离确保 `data` 快照不含密钥）；
     - `values.yaml` 默认启用 `podSecurityContext: { runAsNonRoot: true, runAsUser: 10001, runAsGroup: 10001, fsGroup: 10001 }` 与 `securityContext: { allowPrivilegeEscalation: false, capabilities: { drop: [ALL] } }`；
     - `servicemonitor.yaml` & `podmonitor.yaml` 与 `deployment.yaml` 保持同构：当 TLS 开启且 `allowPlaintextWithTls == false` 时，自动切换为 `port: https` + `scheme: https`（附 `tlsConfig`）；
     - 全量清理 `values.yaml`、`configmap.yaml`、`values.schema.json` 中 40+ 个已退役的 `ByteBudget`/`nativeLibraries`/`extensionStore`/`snapshotGcWorkers` 配置键，替换为 3 档 `hardwareProfile` + ≤12 个运维硬限。

#### `[P2 需细化]` B-4.3：明确 `--init-empty` CLI 参数与 `ng-gateway-installation.service` 的最终去留
- **现状断层**：`ng-gateway-installation.service`（L17）、`helm/templates/deployment.yaml`（L72）、`helm/templates/installation-job.yaml`（L26）、`homebrew/Formula/ng-gateway.rb.tmpl`（L122）全部依赖 `--init-empty` 初始化空数据库并配合 `.installation-pending` 防止删库误重建；但全套 14 份设计文档对 `--init-empty` 只字未提。
- **修复定标**：在文档 05 §3 与文档 02 明确二选一并同步所有部署模板：
  - **推荐方案**：保留 `ng-gateway-bin --init-empty --config <path>` 子命令/参数（内部执行 `InstallationLock` + 首次建库 + `Migrator::up()` + 首启 `master.key` 生成），维持“缺失 DB 时严禁静默新建空库掩盖丢盘事故”的工业安全纪律；同步更新 `ng-gateway-installation.service` 为 `User=ng-gateway` 且删除 `ExecStartPre=...verify-builtin.sh`，并更新 `homebrew/ng-gateway.rb.tmpl` 去除 `verify-builtin.sh` 与 `drivers/builtin` 软链。

---

## 附：合并/开工前强制修订清单（按优先级排序）

1. **定标一份全局 SSOT 勘误补丁（解阻 Wave 2–4 全部 P0 冲突）**：
   - 统一 **AES-256-GCM 密文格式 + AAD + KEK 路径（`secrets/master.key`）**（对齐 04/05/08/12）；
   - 统一 **`point`、`driver`、`plugin`、`channel`、`config_snapshot`、`control_audit`、`iec61850_channel_binding` 7 张表的最终 DDL**（补齐死区 5 列、外部插件列、`plugin_isolation_mode`、`phase_mask`/`physical_target`/`outcome_unknown`/`crash_unknown`；删除 04/11 违背宪章的坏值策略与位提取）；
   - 统一 **全站 API 路由与契约**：`/api/v1/*` 前缀、Wire Tap 采纳文档 12 会话模型、健康页锁定 `GET /api/v1/system/health/resources`、`/probe` 锁定仅 `SYSTEM_ADMIN`、`[web.tls]` 统一枚举模式、密码最小长度锁定 `15` 位、清除文档 11 中越界写入的 `backup`/`restore`/`audit-logs`/`config_gitops`/P2 `DiskStoreAndForward` 与文档 01/10/11/12 的旧 Crate/依赖残留（`jmespath`/`validator`/`ng-gateway-contracts`/`ng-gateway-models`）。
2. **补全被遗漏的现网业务闭环接口与 RBAC 模型**：
   - 在 `ng-gateway-types` 定义可序列化 `RoleGrant`（`Resource + Scope`）支撑 `role.permissions_json`；
   - 在文档 11 补全 `import`（9 条模板/Excel 预览与单步提交）、`opcua_server`/`opcua_client` 证书与点表导出（5 条 + PKI 信任/拒绝列表）、`certificate/preview`、`log-level`（6 条）与 `system/settings/logging_*`（11 条）、`user/userinfo` & `role/permissions`、`branding` 公开根路径与 2 MiB 上传限额。
3. **补全内置驱动独占硬件热更新闭环**：
   - 在文档 06 `SouthwardDriver` Trait 与 `SouthwardDriverHandle` 补齐 `exclusivity_key()` / `release_transport()` / `reacquire_transport()`；
   - 在文档 02 `HotReloadCoordinator` 补齐全网关 `ExclusiveResourceRegistry`、单主站 PLC `single_session_peer` 分类、在途 `ControlService` 静默排空、Phase 2.5 DB 预检、回滚失败显式上报（去 `let _ =`）与未变点位 SoA/死区锚点继承。
4. **同步落地打包/部署/产线刷机补丁清单**：
   - 修复 `golden-sanitize.sh` & `verify-empty-root.sh`（清除并验收 `secrets/master.key` + 属主 `ng-gateway`）、`ng-gateway.service` `ReadWritePaths`、`postinstall.sh`（删 `verify-builtin.sh` + 建用户 + `dialout` + 升级 `chown` + `ng-netd`）、`nfpm` 模板、`init-network.sh`/`initialize-config.sh` 属主、`Dockerfile`（去 `libpcap` + 非 root + 去 `verify-builtin`）、Compose/Helm 持久化 `master.key` + `ServiceMonitor`/`PodMonitor` TLS 适配 + 清理 40+ 废弃配置键、Homebrew Formula 去 `verify-builtin.sh`，并明确 `--init-empty` 留存契约。
