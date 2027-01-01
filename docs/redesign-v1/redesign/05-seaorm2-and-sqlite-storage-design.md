# 文档 05：SeaORM 2.0 最佳实践、SQLite WAL+FULL 存储重构与 ThingsBoard Checkpoint 独立状态层详细设计

> **文档定位**：`ng-gateway` 终极架构重构蓝图 · 持久化与运行态存储层工程级详细设计  
> **基准工作区**：`ng-gateway` 仓库根目录（Workspace `0.4.0-rc.1`，上游 `sea-orm = 2.0.4`、`sea-orm-migration = 2.0.4`、`sea-query = 1.0.2`、`sqlx-sqlite` crates.io 官方版）  
> **设计原则**：零向前兼容包袱、零 `re-export` 胶水、100% 编译期类型安全、工业边缘断电安全与极致低写放大  
> **上游实证依据**：[维度 5 SeaORM 审计报告](../reports/05-seaorm-best-practices.md)、[深潜专题 1：NSD 与 ThingsBoard Checkpoint 剖析](../deep-dives/01-nsd-cli-and-thingsboard-checkpoint.md)

---

## 0. 架构重构总纲与锁定决策核对

### 0.1 已锁定核心架构决策（零偏差执行基准）

| 决策维度 | 现网痛点实证 | 终极重构锁定方案 |
| :--- | :--- | :--- |
| **数据库后端定位** | 名义抽象多库、实质 144 个 SQLite 触发器与方言锁死，却又未用好 SQLite 特性 | 长期**唯一聚焦 SQLite 嵌入式单机**；在 100% 采用 SeaORM 2.0 类型安全 API 的前提下，充分利用 SQLite `STRICT`、部分索引、覆盖索引与 WAL 能力 |
| **日志、同步与连接池** | [sqlite.rs](../../../ng-gateway-storage/src/sql/sqlite.rs#L49) 锁死 `DELETE + EXTRA` 致读写互斥；[settings.rs](../../../ng-gateway-domain/src/settings.rs#L3546-L3552) 将 `max_lifetime`/`idle_timeout` 设为 **5 秒**反复销毁 OS 线程与清空缓存 | 全面切换 **`WAL + synchronous = FULL`**；写池（1 常驻连接，强制 `BEGIN IMMEDIATE`）+ 读池（按硬件档位 2–8 常驻连接，`max_lifetime(None)` / `idle_timeout(None)`）；全套 PRAGMA 调优与定期 `PRAGMA optimize` |
| **第三方本地 Fork** | 为逐字节 `ByteBudget`/`DataLease` 魔改 [`third-party/sea-orm`](../../../third-party/sea-orm/src/database/transaction.rs#L200-L230) 与 [`third-party/sqlx-sqlite`](../../../third-party/sqlx-sqlite/Cargo.toml#L203-L204)（反向依赖 `ng-gateway-runtime`），并衍生 6,270 行 SQLx 旁路读 | 彻底废止 `ByteBudget`/`DataLease` 后 **100% 删除 `third-party/sea-orm` 与 `third-party/sqlx-sqlite`**，回归 crates.io 官方上游 `sea-orm 2.0.x` |
| **Crate 收敛整合** | `ng-gateway-storage`（池/锁）与 `ng-gateway-repository`（77,007 行，含 44,569 行生产代码 + 业务状态机）边界割裂且严重膨胀 | 合并为单一精干 Crate **`ng-gateway-storage`**，内聚 `sqlite`、`lock`、`crypto`、`migration`、`entity`、`repo`、`writer` 模块，无任何兼容 `re-export` |
| **Schema 极简收敛** | **73 张表 + 144 个触发器**（原审计初估 145，核验详述见 1.1），其中 56 张表无 Entity；`commissioning.sql` 独占 23 表 66 触发器；`EXPECTED_SCHEMA_HASH` 硬冻结无法原地升级 | 砍掉审批怪兽、8 张配额告警表、事后控制核验与反馈表、NSD 资产表；新增 `iec61850_channel_binding`（废除 `retained_driver_fields`）与 `config_snapshot`；收敛至 **21 张干净核心表（19 实体表 + 2 关联表）+ 2 个轻量保护触发器（`trg_control_audit_no_delete_active` + `trg_installed_run_singleton`）**；全面接入 **`sea-orm-migration`**（含存量库禁用旧配额菜单 `id: 20` 的幂等数据迁移） |
| **凭证静态加密** | 北向 ThingsBoard/Kafka/Pulsar 密钥明文存于 `app.config`，南向 OPC UA 另搞文件，形成安全割裂 | SQLite 内所有南/北向敏感凭证统一启用 **`EncryptedSecret`（`aws-lc-rs` AES-256-GCM 字段级信封加密）**，唯一密文格式 **`$enc:v1:aes256gcm:<kid>:<b64_nonce_12B>:<b64_ct_and_tag>`**，唯一 KEK 路径 **`/var/lib/ng-gateway/secrets/master.key`**（JSON KeyRing 支持多版本 Key）+ `installed_run.kek_fingerprint` 启动防呆，AAD 绑定不可变稳定逻辑 `uid`，UI 采用 `"********"` 哨兵留空保原 |
| **ThingsBoard 状态拆出** | 高频 `rumqttc::SessionStore` 经 Base64 + JSON + 32 KiB 分块写入主库 `app_ext`，单次保存触发 8–44 次 `DELETE+EXTRA` 事务阻塞全网关 | 彻底剥离主库至每 App 独立自治目录 `data/state/northward/thingsboard/app_<app_id>/` 的**紧凑二进制原子快照 `mqtt_checkpoint.bin`**（`tmp + sync_data + rename`），坏文件默认 **`AutoResetCleanSession`** 自动降级自愈；低频 `mqtt_client_id` / `provision_credentials` 留在加密 `app_ext` |
| **本阶段范围边界** | — | 暂不纳入 SQLite `VACUUM INTO` 在线热备/恢复、声明式配置全量导入导出、systemd 升级自动回滚与通用 `audit_log` 表（仅在 6.1 节保留简洁接口预留说明） |

### 0.2 新 `ng-gateway-storage` Crate 模块架构与目录布局

合并原 `ng-gateway-storage` 与 `ng-gateway-repository` 后，新 `ng-gateway-storage` 仅负责**存储引擎、迁移、加密信封、Entity 定义与类型安全仓储访问**，所有领域状态机（如通道激活调度、协议发现、控制业务编排）全部归还 `ng-gateway-core`：

```mermaid
flowchart TB
    subgraph UP["上层调用方 (零 SQL / 零 SeaORM 泄漏)"]
        CORE["ng-gateway-core\n(服务编排 / 热重载 / 认证业务)"]
        WEB["ng-gateway-web\n(Axum 0.8 REST API)"]
        TYPES["ng-gateway-types\n(ChannelId / DeviceId / Enums\n可选 feature='sea-orm')"]
    end

    subgraph STORAGE["新 ng-gateway-storage (合并原 storage + repository)"]
        direction TB
        POOL["sqlite/ — WAL+FULL 双池 + PRAGMA 调优 + 定时 optimize"]
        LOCK["lock.rs — OS 级 InstallationLock (.gateway-lock)"]
        CRYPTO["crypto/ — EncryptedSecret (AES-256-GCM + master.key JSON KeyRing)"]
        WRITER["writer.rs — 单写者串行执行器 + 类型强制 WriteTx(BEGIN IMMEDIATE)"]
        MIG["migration/ — sea-orm-migration Migrator + 版本化迁移"]
        ENT["entity/ — 21 张表 SeaORM 2.0 #[sea_orm::model] + DerivePartialModel"]
        REPO["repo/ — 100% 类型安全 CRUD / Eager Load / cursor_by / 分片批量写"]
    end

    subgraph DISK["嵌入式本地文件系统 (严格数据平面/配置平面隔离)"]
        DB[("data/ng-gateway.db\n+ -wal / -shm\n(WAL + FULL, 21 核心表)")]
        KEY[("/var/lib/ng-gateway/secrets/master.key\n(0600 独立 JSON KeyRing 主密钥)")]
        STATE["data/state/northward/thingsboard/app_<id>/\n(.lock + mqtt_checkpoint.bin 原子快照)"]
    end

    CORE --> REPO
    WEB --> CORE
    REPO --> WRITER --> POOL --> DB
    REPO --> ENT --> TYPES
    REPO --> CRYPTO --> KEY
    MIG --> POOL
    LOCK --> DB
    CORE -. "注入 state_dir" .-> STATE

    style STORAGE fill:#eff6ff,stroke:#2563eb,stroke-width:2px
    style DISK fill:#ecfdf5,stroke:#059669,stroke-width:2px
```

**目标目录结构（预计全 Crate 生产代码控制在 6,500–9,000 行，较原 `storage`+`repository` 45,500+ 生产代码瘦身 >80%）**：

```text
ng-gateway-storage/
├── Cargo.toml                  # 依赖 crates.io 上游 sea-orm = "2.0.4", sea-orm-migration = "2.0.4", aws-lc-rs
└── src/
    ├── lib.rs                  # 统一暴露 StorageEngine, StorageConfig, HardwareProfile, WriteTx, repo::*
    ├── lock.rs                 # 保留并精炼原 InstallationLock (O_NOFOLLOW | O_NONBLOCK)
    ├── error.rs                # StorageError 统一错误映射 (SQLITE_BUSY / UNIQUE / FK / FULL / Crypto)
    ├── sqlite/
    │   ├── mod.rs              # SqlitePoolPair (1 写池 + N 读池) 初始化与优雅停机
    │   ├── config.rs           # 按 HardwareProfile 派生的连接池与 PRAGMA 参数矩阵
    │   └── pragma.rs           # 【全仓唯一合法原生 SQL 白名单】PRAGMA 常量、quick_check、optimize、checkpoint
    ├── writer.rs               # 极简单写者协调器，强制所有写操作仅能经由 WriteTx<'_> (BEGIN IMMEDIATE)
    ├── crypto/
    │   ├── mod.rs              # SecretCipher (AES-256-GCM), MasterKeyRing, EncryptedSecret
    │   └── json_mask.rs        # 递归扫描 Schema sensitive 字段：入库加密、出库掩码 "********"、更新保原
    ├── migration/
    │   ├── mod.rs              # Migrator (impl MigratorTrait) + 启动迁移入口
    │   ├── m20260101_000001_initial_schema.rs   # 21 张核心表 + 索引 + 2 轻量保护触发器基线
    │   ├── m20260101_000002_seed_defaults.rs    # system_admin、内置角色(完整RBAC权限集)、默认菜单、默认 branding 种子
    │   └── m20260101_000003_retire_quota_menu.rs # 存量库幂等禁用旧配额菜单 id: 20 数据迁移
    ├── entity/
    │   ├── mod.rs              # 21 张表的 SeaORM 2.0 #[sea_orm::model] 定义 + StoredBound 等 ValueType
    │   ├── user.rs, role.rs, menu.rs, user_role.rs, role_menu.rs, auth_session.rs
    │   ├── branding.rs, certificate.rs, installed_run.rs
    │   ├── driver.rs, plugin.rs
    │   ├── channel.rs, device.rs, point.rs, action.rs, iec61850_channel_binding.rs
    │   ├── app.rs, app_sub.rs, app_ext.rs
    │   └── control_audit.rs, config_snapshot.rs
    └── repo/
        ├── mod.rs              # 泛型 batch_insert_chunks 分片批量写工具 + 公共分页辅助
        ├── auth.rs             # user / role / menu / user_role / role_menu / auth_session
        ├── system.rs           # branding / certificate / installed_run / config_snapshot
        ├── artifact.rs         # driver / plugin
        ├── southward.rs        # channel / device / point / action / iec61850_channel_binding
        ├── northward.rs        # app / app_sub / app_ext (含旧 mqtt.protocol.v1.* 清理方法)
        └── control.rs          # control_audit (轻量控制执行记录与北向下行幂等)
```

---

## 1. 目标 SQLite 全量 Schema 设计（73 表 → 21 张核心表完整清册）

### 1.1 旧 73 张表 + 144 个触发器逐表去留/合并/删除完整清册

#### 1.1.1 全量 73 张旧表逐表处置清单

经对 [`ng-gateway-repository/src/persistence/installation/`](../../../ng-gateway-repository/src/persistence/installation/mod.rs#L1-L227) 全部建表源码逐行核验，现网共 **73 张表**（16 张 SeaQuery 基础表 + 57 张手写 SQL 扩展表）。下表给出 100% 全覆盖的逐表处置决策：

| 序号 | 旧表名 | 现网定义源码 | 处置方式 | 目标表 / 替代去向 | 精确重构理由 |
| :---: | :--- | :--- | :---: | :--- | :--- |
| 1 | `user` | [tables/user.rs](../../../ng-gateway-repository/src/persistence/installation/tables/user.rs#L39) | **保留重构** | `user` | 吸收 `auth_user_state`（`credential_generation`, `bootstrap_required`），移除硬编码第三方头像 URL 默认值，密码列升级兼容 `Argon2id` |
| 2 | `role` | [tables/role.rs](../../../ng-gateway-repository/src/persistence/installation/tables/role.rs#L37) | **保留重构** | `role` | 吸收角色权限声明列 `permissions_json`（对齐文档 04 完整细粒度 RBAC `Vec<RoleGrant>`：全量 37 组 `Resource(EntityType, Operation)` + 48 个 `PermissionScope` + 实例级 `ResourceScope`），彻底淘汰 `casbin` 表 |
| 3 | `menu` | [tables/menu.rs](../../../ng-gateway-repository/src/persistence/installation/tables/menu.rs#L46) | **保留重构** | `menu` | 保留前端动态菜单树，补齐 `parent_id` 索引与标准 `STRICT` 约束 |
| 4 | `relation` | [tables/relation.rs](../../../ng-gateway-repository/src/persistence/installation/tables/relation.rs#L33) | **拆分重构** | `user_role`, `role_menu` | 消除多态弱关联表（无法建外键级联），拆为 2 张纯复合主键关联表，原生 `ON DELETE CASCADE` |
| 5 | `casbin` | [tables/casbin.rs](../../../ng-gateway-repository/src/persistence/installation/tables/casbin.rs#L32) | **合并删除** | `role.permissions_json` | 嵌入式单机网关无需 6 列通用 Casbin 字符串规则表（`v0..v5`），改由 `role.permissions_json` 强类型存储 |
| 6 | `credentials` | [tables/credentials.rs](../../../ng-gateway-repository/src/persistence/installation/tables/credentials.rs#L27) | **彻底删除** | 无（凭证随配置加密） | 历史死表（连 SeaORM Entity 都从未建过），凭证统一归入 `EncryptedSecret` 字段级信封加密 |
| 7 | `branding` | [tables/branding.rs](../../../ng-gateway-repository/src/persistence/installation/tables/branding.rs#L46) | **保留重构** | `branding` | 保留单行（`id = 1`）品牌标题/Logo/Favicon 配置，补 `CHECK(id = 1)` 单例约束 |
| 8 | `driver` | [tables/driver.rs](../../../ng-gateway-repository/src/persistence/installation/tables/driver.rs#L44) | **保留重构** | `driver` | 保留南向驱动目录（含内置静态编译驱动与外部 gRPC-UDS 驱动元数据），删冗余 `boot_contract` 硬编码约束 |
| 9 | `plugin` | [tables/plugin.rs](../../../ng-gateway-repository/src/persistence/installation/tables/plugin.rs#L49) | **保留重构** | `plugin` | 保留北向插件目录，结构与 `driver` 对称 |
| 10 | `channel` | [tables/channel.rs](../../../ng-gateway-repository/src/persistence/installation/tables/channel.rs#L28) | **保留重构** | `channel` | 补齐 `FOREIGN KEY(driver_id) REFERENCES driver(id) ON DELETE RESTRICT`；吸收简化版 `revision`；`driver_config` 启用 `EncryptedSecret` |
| 11 | `device` | [tables/device.rs](../../../ng-gateway-repository/src/persistence/installation/tables/device.rs#L28) | **保留重构** | `device` | 补齐 `FOREIGN KEY(channel_id) REFERENCES channel(id) ON DELETE CASCADE` 与 `(channel_id, id)` 覆盖索引（消灭 `INDEXED BY`） |
| 12 | `point` | [tables/point.rs](../../../ng-gateway-repository/src/persistence/installation/tables/point.rs#L36) | **保留重构** | `point` | 保留精确 `StoredBound` 文本边界与仿射变换列；补齐 `FOREIGN KEY(device_id) REFERENCES device(id) ON DELETE CASCADE` |
| 13 | `action` | [tables/action.rs](../../../ng-gateway-repository/src/persistence/installation/tables/action.rs#L26) | **保留重构** | `action` | 补齐 `FOREIGN KEY(device_id) REFERENCES device(id) ON DELETE CASCADE` |
| 14 | `app` | [tables/app.rs](../../../ng-gateway-repository/src/persistence/installation/tables/app.rs#L34) | **保留重构** | `app` | 补齐 `FOREIGN KEY(plugin_id) REFERENCES plugin(id) ON DELETE RESTRICT`；去掉 5 个过重的修订/审批状态列，保留精简 `revision`；`config` 启用 `EncryptedSecret` |
| 15 | `app_sub` | [tables/app_sub.rs](../../../ng-gateway-repository/src/persistence/installation/tables/app_sub.rs#L24) | **保留重构** | `app_sub` | 补齐 `UNIQUE(app_id)` + `FOREIGN KEY(app_id) REFERENCES app(id) ON DELETE CASCADE`，彻底消灭 `INSERT ... WHERE NOT EXISTS` 手写 SQL |
| 16 | `app_ext` | [tables/app_ext.rs](../../../ng-gateway-repository/src/persistence/installation/tables/app_ext.rs#L33) | **保留重构** | `app_ext` | 补齐 `FOREIGN KEY(app_id) REFERENCES app(id) ON DELETE CASCADE`；仅存低频凭据/身份（如 `mqtt_client_id`, `provision_credentials`），值支持 `EncryptedSecret` |
| 17 | `auth_policy_state` | [auth.rs](../../../ng-gateway-repository/src/persistence/installation/auth.rs#L21) | **合并删除** | `installed_run.policy_revision`（或内存 `AtomicU64`） | 删掉挂在 `role`/`relation`/`casbin` 上的 9 个动态触发器，角色变更事务内原子自增即可 |
| 18 | `auth_identity` | [auth.rs](../../../ng-gateway-repository/src/persistence/installation/auth.rs#L23) | **合并删除** | `installed_run.signing_key_digest` | 单行单例字段直接并入 `installed_run`，消除 1 张冗余单行表 |
| 19 | `auth_user_state` | [auth.rs](../../../ng-gateway-repository/src/persistence/installation/auth.rs#L24) | **合并删除** | `user`（`credential_generation`, `bootstrap_required`） | 与 `user` 严格 1:1，拆表只会增加每次鉴权的额外 JOIN 与 3 个触发器 |
| 20 | `auth_session` | [auth.rs](../../../ng-gateway-repository/src/persistence/installation/auth.rs#L26) | **保留重构** | `auth_session` | 保留持久化会话表，时间戳统一为毫秒，配合 `user_id` + `expires_at` 覆盖索引 |
| 21 | `channel_configuration` | [channel.rs](../../../ng-gateway-repository/src/persistence/installation/channel.rs#L9) | **合并删除** | `channel`（运行激活态放内存，持久态留 `channel.revision`） | 通道的瞬态激活状态（`activating`/`confirming`/`active`/`failed`）属于内存运行态，持久配置仅需 `channel.revision` + `updated_at_ms` |
| 22–44 | **23 张 `commissioning.sql` 审批/草稿/修订/核验/反馈表**：<br>22.`commissioning_draft`、23.`commissioning_source`、24.`commissioning_iec61850`、25.`commissioning_candidate`、26.`commissioning_intent`、27.`commissioning_preview`、28.`commissioning_edit`、29.`commissioning_comparison`、30.`configuration_change`、31.`channel_revision`、32.`configuration_change_channel`、33.`activation_attempt`、34.`control_exposure`、35.`control_exposure_event`、36.`feedback_definition`、37.`operation_feedback`、38.`configuration_member`、39.`commissioning_prune`、40.`commissioning_storage`、41.`verification_storage`、42.`verification_run`、43.`verification_evidence`、44.`verification_compaction` | [commissioning.sql](../../../ng-gateway-repository/src/persistence/installation/commissioning.sql#L1-L631) | **彻底删除（极简替代）** | 仅日常配置回滚由新单表 **`config_snapshot`** 承接；IEC 61850 映射由 **`iec61850_channel_binding`** 承接 | **全仓最大过度工程源头**（23 表 + 66 触发器 + 13,535 行仓储代码）：日常 CRUD 废除两阶段“提案→预览→确认”审批与字节级数据库内记账；事后自动观测反馈（`feedback_definition`/`operation_feedback`）与配置核验流（`verification_*`）全部砍除；向导类大批量导入改为前端/内存态解析 + 单事务 `insert_many` |
| 45 | `control_authority` | [control.rs](../../../ng-gateway-repository/src/persistence/installation/control.rs#L11) | **彻底删除** | 无（物理通道归属直接由 `channel`/`device` 表达） | 事后核验/物理控制权多表审批子系统过度设计，砍除 |
| 46 | `control_authority_event` | [control.rs](../../../ng-gateway-repository/src/persistence/installation/control.rs#L19) | **彻底删除** | 无 | 同上 |
| 47 | `control_authority_route_binding` | [control.rs](../../../ng-gateway-repository/src/persistence/installation/control.rs#L32) | **彻底删除** | 无 | 同上 |
| 48 | `control_operation_capacity` | [control.rs](../../../ng-gateway-repository/src/persistence/installation/control.rs#L49) | **彻底删除** | 固定保留行数上限滚动淘汰 | 废除单行字节计数表及锁热点触发器 |
| 49 | `control_operation` | [control.rs](../../../ng-gateway-repository/src/persistence/installation/control.rs#L55) | **重构精简** | `control_audit` | 保留核心控制指令幂等（`(principal, idempotency_key)` 唯一）与执行结果留痕，去除 34 列冗余配额/指纹/位掩码 |
| 50 | `control_operation_claim` | [control.rs](../../../ng-gateway-repository/src/persistence/installation/control.rs#L104) | **彻底删除** | 内存设备/点位级互斥锁 | 瞬时在途占坑属于运行态并发控制，放 `ng-gateway-core` 内存锁即可，无需每次遥控落库 2 张表 |
| 51 | `control_operation_occupancy` | [control.rs](../../../ng-gateway-repository/src/persistence/installation/control.rs#L118) | **彻底删除** | 内存设备/点位级互斥锁 | 同上 |
| 52 | `control_operation_event` | [control.rs](../../../ng-gateway-repository/src/persistence/installation/control.rs#L135) | **合并删除** | `control_audit`（`events_json` 或精简终态记录） | 消除 200 行 SQLite 触发器内嵌状态机，单条控制记录直接在 `control_audit` 留存终态与关键阶段摘要 |
| 53 | `broker_ingress` | [control.rs](../../../ng-gateway-repository/src/persistence/installation/control.rs#L368) | **合并精简** | `control_audit`（`source_kind`, `app_id`, `broker_position`） | 北向 MQTT/Kafka/Pulsar 下行控制防重放凭据复用 `control_audit` 的 `(principal, idempotency_key)` 幂等键，不再单独维护 `WITHOUT ROWID` 收据表 |
| 54 | `broker_ingress_usage` | [control.rs](../../../ng-gateway-repository/src/persistence/installation/control.rs#L389) | **彻底删除** | 无 | 废除字节级计数单行表 |
| 55 | `control_operation_discovery` | [discovery.rs](../../../ng-gateway-repository/src/persistence/installation/discovery.rs#L74) | **合并删除** | `control_audit` 复合索引直接覆盖 | 原表仅是 `control_operation` 的镜像投影表（为避开原表宽行而建 + 6 个同步触发器 + `INDEXED BY`），重构后 `control_audit` 本身紧凑精干，直接用复合索引覆盖即可 |
| 56–61 | **6 张 NSD / 工程发布资产表**：<br>56.`engineering_asset`、57.`engineering_publication_capacity`、58.`engineering_publication`、59.`engineering_publication_document`、60.`engineering_publication_dependency`、61.`engineering_asset_usage` | [engineering.rs](../../../ng-gateway-repository/src/persistence/installation/engineering.rs#L8-L51) | **彻底删除** | NSD 迁入离线 CLI `ng-iec61850-lint`；GOOSE/MMS 运行态绑定存 **`iec61850_channel_binding`** | 锁定决策：主网关砍掉 NSD 资产与 6-Part 合同发布存证表（及 14 个触发器）；SCL 文件上传解析为纯内存向导并产出干净的 `channel`/`device`/`point`/`iec61850_channel_binding` |
| 62 | `gateway_run` | [lifecycle.rs](../../../ng-gateway-repository/src/persistence/installation/lifecycle.rs#L9) | **合并重构** | `installed_run` | 与 `gateway_boot`、`auth_identity` 整合为统一的 `installed_run`（记录 `installation_id`、当前/前一次 `run_id`、`started_at_ms`、密钥指纹等） |
| 63 | `gateway_writer_witness` | [installation/mod.rs](../../../ng-gateway-repository/src/persistence/installation/mod.rs#L90) | **彻底删除** | 标准 `BEGIN IMMEDIATE` 提交结果 | 随 `WAL + FULL`、单连接写池及移除 TEMP View 探针彻底废弃 |
| 64 | `gateway_boot` | [installation/mod.rs](../../../ng-gateway-repository/src/persistence/installation/mod.rs#L101) | **合并替代** | `installed_run` + `seaql_migrations` | 彻底废除 `EXPECTED_SCHEMA_HASH` 冻结机制，Schema 版本演进交由 `sea-orm-migration` 管理 |
| 65–72 | **8 张配额变更与配额告警表**：<br>65.`resource_quota_change`、66.`app_queue_quota_change`、67.`quota_alarm_rule`、68.`quota_alarm_rule_event`、69.`quota_alarm`、70.`quota_alarm_event`、71.`quota_alarm_app_sample`、72.`quota_alarm_app_history_budget` | [resource_quota.rs](../../../ng-gateway-repository/src/persistence/installation/resource_quota.rs#L8-L140) | **彻底删除** | 3 档静态 `HardwareProfile` 配置 + Prometheus 指标 | 锁定决策：彻底废止 UC-35 32 套微字节配额控制台与 8 张配额/告警表 |
| 73 | `security_crl_generation` | [revocation.rs](../../../ng-gateway-repository/src/persistence/installation/revocation.rs#L8) | **合并重构** | `certificate`（`crl_scope`, `crl_number`, `crl_this_update_ms`, `crl_next_update_ms`） | 纳入统一 **`certificate`** 证书与 CRL 管理表，并保留单调防回滚保护 |

> **新增表汇总（2 张）**：
> - **`iec61850_channel_binding`**：独立存储 IEC 61850 MMS Report（URCB/BRCB）与 GOOSE 订阅绑定，彻底将大型工程映射移出 `channel.driver_config`，**100% 废除 `retained_driver_fields`**；
> - **`config_snapshot`**：单表轻量配置快照，支持日常 `channel`/`device`/`point`/`app` 变更前自动抓拍与一键原子回滚，以 **1 张表 + ~150 行 Rust** 取代原 23 表 66 触发器审批怪兽；
> - 另将原 `security_crl_generation` 升级拓展为统一 **`certificate`** 表，支撑南北向 mTLS（IEC 61850 / OPC UA / ThingsBoard / Kafka）的证书、CA 与加密私钥引用管理。

#### 1.1.2 全量 144 个旧 SQLite 触发器清理清册

> **核验勘误说明**：经 Python 语法扫描 [`installation/`](../../../ng-gateway-repository/src/persistence/installation/mod.rs) 全部源码，现网实际运行时共创建 **144 个 SQLite Trigger**（前期审计报告 05 初估 145 个系将 [`tables/app_ext.rs#L17`](../../../ng-gateway-repository/src/persistence/installation/tables/app_ext.rs#L17) 注释中的 `updated_at` 计入动态 `base.rs` 循环所致，实际 `app_ext` 并无 `UpdatedAt` 枚举变体）。

| 来源文件 | 旧触发器数量 | 触发器职责归类 | 重构去向 | 保留数量 |
| :--- | :---: | :--- | :--- | :---: |
| [`commissioning.sql`](../../../ng-gateway-repository/src/persistence/installation/commissioning.sql) | **66** | 草稿/修订不可变保护（19）、字节配额实时记账（27）、授权/反馈失效联动（16）、核验证据压缩防改（4） | 随 23 张表整体删除；`config_snapshot` 由 Rust 写事务管理 | **0** |
| [`control.rs`](../../../ng-gateway-repository/src/persistence/installation/control.rs) | **34** | 驱动/通道防删检查（4）、控制状态机与事件校验（13）、控制授权/路由审计联动（10）、容量与 `broker_ingress` 记账（7） | 驱动/通道引用改用标准 `FOREIGN KEY ... ON DELETE RESTRICT`；状态机回归 Rust 领域层；保留 1 个轻量保护触发器 `trg_control_audit_no_delete_active` 保护在途控制审计防误删 | **1** |
| [`engineering.rs`](../../../ng-gateway-repository/src/persistence/installation/engineering.rs) | **14** | 工程资产与发布合同不可变及容量计费 | 随 NSD 与 6 张工程发布表整体删除 | **0** |
| [`auth.rs`](../../../ng-gateway-repository/src/persistence/installation/auth.rs) | **12** | 3 个静态用户触发器 + 9 个动态 `auth_policy_{role,relation,casbin}_{insert,update,delete}` | 改由 `AuthRepo` 单写者 `WriteTx` 显式执行（改密码/禁用用户时同一事务自增 `credential_generation` 并 `UPDATE auth_session SET revoked_at_ms = ?`） | **0** |
| [`base.rs`](../../../ng-gateway-repository/src/persistence/installation/base.rs#L37) | **7** | `trg_{app,branding,driver,menu,plugin,role,user}_updated_at` | 改由 SeaORM 2.0 `ActiveModelBehavior::before_save` 自动填充 `updated_at_ms`，消除递归 `UPDATE` 开销 | **0** |
| [`discovery.rs`](../../../ng-gateway-repository/src/persistence/installation/discovery.rs) | **6** | `control_operation` → `control_operation_discovery` 镜像同步 | 随 `control_operation_discovery` 表删除 | **0** |
| [`resource_quota.rs`](../../../ng-gateway-repository/src/persistence/installation/resource_quota.rs) | **3** | App 创建时自动 seed 5 条配额告警规则 + 历史预算计费 | 随 8 张配额告警表删除 | **0** |
| [`revocation.rs`](../../../ng-gateway-repository/src/persistence/installation/revocation.rs) | **2** | `security_crl_generation_monotonic` + `security_crl_generation_retained` | CRL 单调防回滚校验收归单写者 `WriteTx` 内 `CertificateRepo::upsert_crl` 领域校验（无数据库业务触发器） | **0** |
| *(新增实例运行身份保护)* | **—** | 保护 `installed_run` 活跃槽位 `slot = 0` 不被删除（配合 `slot IN (0, 1)` 单例主键约束与 `WriteTx` 不可变 `installation_id` 校验） | 新增 1 个轻量保护触发器 **`trg_installed_run_singleton`** 挂在 `installed_run` 表 | **1** |
| **合计** | **144** | — | **净削减 142 个触发器（-98.6%），仅留 2 个轻量保护触发器（`trg_control_audit_no_delete_active` + `trg_installed_run_singleton`），零业务状态机与字节记账残留** | **2** |

---

### 1.2 目标 21 张核心表完整 DDL、关系约束与索引设计

#### 1.2.1 全局 Schema 统一工程铁律

1. **全表启用 SQLite `STRICT`**：自 SQLite 3.37+ 原生支持，编译期（`sqlx-sqlite` 绑定 SQLite 3.46+）即可在存储层强校验 `INTEGER`/`TEXT`/`BLOB`/`REAL` 类型，杜绝 SQLite 历史动态弱类型陷阱（如字符串写入 `INTEGER` 列）。
2. **时间戳统一为 `INTEGER`（UTC Unix Epoch 毫秒 `*_at_ms`）**：彻底淘汰现网混用 `TEXT DEFAULT CURRENT_TIMESTAMP`、ISO-8601 字符串、`julianday()` 与秒级 `unixepoch()` 的 4 种时间格式分裂；毫秒整型自带 8 字节定长比较、无需 `created_at_key` 虚拟生成列、直接映射 Rust `i64` / `TimestampMs` Newtype。
3. **全面启用显式外键 + 精确级联规则**：
   - `driver`/`plugin`/`certificate` 等基础设施被引用时使用 `ON DELETE RESTRICT`（防止误删仍在运行的驱动/证书）；
   - `channel → device → point/action/iec61850_channel_binding`、`app → app_sub/app_ext`、`user → user_role/auth_session`、`role → user_role/role_menu` 使用 `ON DELETE CASCADE`（单条删除原子级联，彻底消除手工多表清理与孤儿记录）。
4. **枚举统一使用整数（`INTEGER`）或紧凑静态 `TEXT` + `CHECK`**：与 SeaORM `DeriveActiveEnum` 严格一一对应，零魔法字面量。
5. **覆盖索引与左前缀设计，100% 杜绝 `INDEXED BY`**：所有分页与过滤查询按 `(等值过滤列, 范围/游标排序列, 覆盖投影列)` 建复合索引，配合第 2 章 `PRAGMA optimize` 统计信息自动维护，使 SQLite 查询优化器原生稳定选择最优 B-Tree 路径。

#### 1.2.2 全局实体关系图（ER Diagram）

```mermaid
erDiagram
    user ||--o{ user_role : "CASCADE"
    role ||--o{ user_role : "CASCADE"
    role ||--o{ role_menu : "CASCADE"
    menu ||--o{ role_menu : "CASCADE"
    user ||--o{ auth_session : "CASCADE"

    driver ||--o{ channel : "RESTRICT"
    channel ||--o{ device : "CASCADE"
    channel ||--o{ iec61850_channel_binding : "CASCADE"
    device ||--o{ point : "CASCADE"
    device ||--o{ action : "CASCADE"

    plugin ||--o{ app : "RESTRICT"
    app ||--o| app_sub : "CASCADE"
    app ||--o{ app_ext : "CASCADE"

    certificate }o--o{ channel : "TLS ref (logical/checked)"
    certificate }o--o{ app : "TLS ref (logical/checked)"

    control_audit }o--o| user : "actor_user_id (SET NULL)"
    config_snapshot }o--o| user : "created_by (SET NULL)"
```

---

#### 1.2.3 域 A：身份认证与 RBAC（6 张表）

```sql
-- 1. user: 网关系统用户（吸收原 auth_user_state 的 credential_generation 与 bootstrap_required）
CREATE TABLE user (
    id                    INTEGER PRIMARY KEY AUTOINCREMENT,
    username              TEXT    NOT NULL CHECK (length(username) BETWEEN 1 AND 128),
    password_hash         TEXT    NOT NULL CHECK (length(password_hash) BETWEEN 1 AND 255), -- Argon2id PHC（支持存量 bcrypt 惰性升级）
    nickname              TEXT    NOT NULL CHECK (length(nickname) BETWEEN 1 AND 128),
    avatar                TEXT    NULL     CHECK (avatar IS NULL OR length(avatar) <= 255),
    phone                 TEXT    NULL     CHECK (phone IS NULL OR length(phone) <= 64),
    email                 TEXT    NULL     CHECK (email IS NULL OR length(email) <= 255),
    status                INTEGER NOT NULL DEFAULT 0 CHECK (status IN (0, 1)),              -- 0=Enabled, 1=Disabled
    credential_generation INTEGER NOT NULL DEFAULT 1 CHECK (credential_generation > 0),     -- 改密/禁用时应用层事务自增
    bootstrap_required    INTEGER NOT NULL DEFAULT 1 CHECK (bootstrap_required IN (0, 1)),  -- 1=首次启动须重设密码
    additional_info       TEXT    NULL     CHECK (additional_info IS NULL OR json_valid(additional_info)),
    created_at_ms         INTEGER NOT NULL CHECK (created_at_ms > 0),
    updated_at_ms         INTEGER NOT NULL CHECK (updated_at_ms >= created_at_ms)
) STRICT;
CREATE UNIQUE INDEX ux_user_username ON user(username);
CREATE INDEX ix_user_status_id ON user(status, id);

-- 2. role: 角色与完整细粒度 RBAC 权限集（吸收原 casbin 规则表）
CREATE TABLE role (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    name             TEXT    NOT NULL CHECK (length(name) BETWEEN 1 AND 128),
    code             TEXT    NOT NULL CHECK (length(code) BETWEEN 1 AND 64),
    sort             INTEGER NOT NULL DEFAULT 0,
    role_type        INTEGER NOT NULL DEFAULT 1 CHECK (role_type IN (0, 1)), -- 0=BuiltIn, 1=Custom
    status           INTEGER NOT NULL DEFAULT 0 CHECK (status IN (0, 1)),    -- 0=Enabled, 1=Disabled
    -- 对齐文档 04 `Vec<RoleGrant>`: 完整包含 37 组 Resource(EntityType, Operation) + 48 个 PermissionScope + 实例级 ResourceScope
    permissions_json TEXT    NOT NULL DEFAULT '[]' CHECK (json_valid(permissions_json) AND json_type(permissions_json) = 'array'),
    additional_info  TEXT    NULL     CHECK (additional_info IS NULL OR json_valid(additional_info)),
    created_at_ms    INTEGER NOT NULL CHECK (created_at_ms > 0),
    updated_at_ms    INTEGER NOT NULL CHECK (updated_at_ms >= created_at_ms)
) STRICT;
CREATE UNIQUE INDEX ux_role_code ON role(code);
CREATE INDEX ix_role_status_sort ON role(status, sort, id);

-- 3. menu: 前端路由与菜单树
CREATE TABLE menu (
    id                    INTEGER PRIMARY KEY AUTOINCREMENT,
    parent_id             INTEGER NOT NULL DEFAULT 0 CHECK (parent_id >= 0),
    name                  TEXT    NOT NULL CHECK (length(name) BETWEEN 1 AND 128),
    menu_type             INTEGER NOT NULL DEFAULT 1 CHECK (menu_type IN (0, 1)), -- 0=Directory, 1=Menu
    path                  TEXT    NOT NULL CHECK (length(path) BETWEEN 1 AND 255),
    component             TEXT    NOT NULL CHECK (length(component) <= 255),
    sort                  INTEGER NOT NULL DEFAULT 0,
    title                 TEXT    NOT NULL CHECK (length(title) BETWEEN 1 AND 255),
    icon                  TEXT    NULL     CHECK (icon IS NULL OR length(icon) <= 128),
    affix_tab             INTEGER NOT NULL DEFAULT 0 CHECK (affix_tab IN (0, 1)),
    keep_alive            INTEGER NOT NULL DEFAULT 0 CHECK (keep_alive IN (0, 1)),
    hide_in_menu          INTEGER NOT NULL DEFAULT 0 CHECK (hide_in_menu IN (0, 1)),
    hide_children_in_menu INTEGER NOT NULL DEFAULT 0 CHECK (hide_children_in_menu IN (0, 1)),
    status                INTEGER NOT NULL DEFAULT 0 CHECK (status IN (0, 1)),
    created_at_ms         INTEGER NOT NULL CHECK (created_at_ms > 0),
    updated_at_ms         INTEGER NOT NULL CHECK (updated_at_ms >= created_at_ms)
) STRICT;
CREATE INDEX ix_menu_parent_sort ON menu(parent_id, sort, id);

-- 4. user_role: 用户-角色标准多对多关联表（取代多态 relation）
CREATE TABLE user_role (
    user_id INTEGER NOT NULL REFERENCES user(id) ON DELETE CASCADE,
    role_id INTEGER NOT NULL REFERENCES role(id) ON DELETE CASCADE,
    PRIMARY KEY (user_id, role_id)
) STRICT, WITHOUT ROWID;
CREATE INDEX ix_user_role_role_id ON user_role(role_id, user_id);

-- 5. role_menu: 角色-菜单标准多对多关联表（取代多态 relation）
CREATE TABLE role_menu (
    role_id INTEGER NOT NULL REFERENCES role(id) ON DELETE CASCADE,
    menu_id INTEGER NOT NULL REFERENCES menu(id) ON DELETE CASCADE,
    PRIMARY KEY (role_id, menu_id)
) STRICT, WITHOUT ROWID;
CREATE INDEX ix_role_menu_menu_id ON role_menu(menu_id, role_id);

-- 6. auth_session: 持久化认证会话（支持精确主动吊销与过期回收）
CREATE TABLE auth_session (
    session_id            TEXT    PRIMARY KEY NOT NULL CHECK (length(session_id) = 36),
    request_id            TEXT    NOT NULL CHECK (length(request_id) = 36),
    user_id               INTEGER NOT NULL REFERENCES user(id) ON DELETE CASCADE,
    credential_generation INTEGER NOT NULL CHECK (credential_generation > 0),
    client_ip             TEXT    NULL     CHECK (client_ip IS NULL OR length(client_ip) <= 64),
    created_at_ms         INTEGER NOT NULL CHECK (created_at_ms > 0),
    expires_at_ms         INTEGER NOT NULL CHECK (expires_at_ms > created_at_ms),
    revoked_at_ms         INTEGER NULL     CHECK (revoked_at_ms IS NULL OR revoked_at_ms >= created_at_ms),
    UNIQUE (user_id, request_id)
) STRICT, WITHOUT ROWID;
-- 活跃会话按用户校验 + 按过期时间后台清理
CREATE INDEX ix_auth_session_user_active ON auth_session(user_id, expires_at_ms) WHERE revoked_at_ms IS NULL;
CREATE INDEX ix_auth_session_expires ON auth_session(expires_at_ms);
```

- **索引与免 `INDEXED BY` 证明**：
  - 登录/Token 鉴权按主键 `session_id` 直接 O(log N) 点查 `WITHOUT ROWID` 聚簇表，再按主键 `user.id` JOIN，零多余二级查找；
  - 定期清理过期会话走 `ix_auth_session_expires` 范围扫描；
  - 加载用户权限通过 `user_role` 主键左前缀 `(user_id, ...)` 与 `role_menu` 主键左前缀 `(role_id, ...)` 走纯覆盖主键扫描，彻底告别 `relation(from_type, from_id, type)` 的多态字符串筛选。

---

#### 1.2.4 域 B：系统品牌、证书 PKI 与运行实例（3 张表）

```sql
-- 7. branding: 系统品牌定制单例表
CREATE TABLE branding (
    id            INTEGER PRIMARY KEY CHECK (id = 1),
    app_title     TEXT    NOT NULL CHECK (length(app_title) BETWEEN 1 AND 128),
    logo_mime     TEXT    NOT NULL CHECK (length(logo_mime) BETWEEN 1 AND 128),
    logo_bytes    BLOB    NOT NULL CHECK (length(logo_bytes) <= 2097152),     -- <= 2 MiB
    favicon_mime  TEXT    NOT NULL CHECK (length(favicon_mime) BETWEEN 1 AND 128),
    favicon_bytes BLOB    NOT NULL CHECK (length(favicon_bytes) <= 524288),   -- <= 512 KiB
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms > 0),
    updated_at_ms INTEGER NOT NULL CHECK (updated_at_ms >= created_at_ms)
) STRICT;

-- 8. certificate: 统一 TLS 证书、信任锚、加密私钥与 CRL 单调代际管理表
CREATE TABLE certificate (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    uid                TEXT    NOT NULL UNIQUE CHECK (length(uid) = 36),             -- 不可变稳定逻辑 UUID (CertificateUid)，用于私钥加密 AAD 绑定
    name               TEXT    NOT NULL CHECK (length(name) BETWEEN 1 AND 128),
    kind               TEXT    NOT NULL CHECK (kind IN ('ca', 'client_cert', 'server_cert', 'crl')),
    scope_key          TEXT    NOT NULL CHECK (length(scope_key) BETWEEN 1 AND 128), -- 业务作用域或 CRL issuer+scope SHA-256
    fingerprint_sha256 TEXT    NOT NULL CHECK (length(fingerprint_sha256) = 64 AND fingerprint_sha256 NOT GLOB '*[^0-9a-f]*'),
    subject            TEXT    NULL     CHECK (subject IS NULL OR length(subject) <= 512),
    issuer             TEXT    NULL     CHECK (issuer IS NULL OR length(issuer) <= 512),
    not_before_ms      INTEGER NOT NULL CHECK (not_before_ms > 0),
    not_after_ms       INTEGER NOT NULL CHECK (not_after_ms > not_before_ms),
    pem_public         TEXT    NOT NULL CHECK (length(CAST(pem_public AS BLOB)) BETWEEN 1 AND 262144),
    private_key_enc    TEXT    NULL     CHECK (private_key_enc IS NULL OR private_key_enc LIKE '$enc:v1:aes256gcm:%'), -- AES-256-GCM 唯一纯字符串信封加密私钥
    -- CRL 专用防回滚代际列（仅 kind = 'crl' 非空；单调防回滚由 CertificateRepo::upsert_crl 在单写者 WriteTx 内原子校验）
    crl_number_hex     TEXT    NULL     CHECK (crl_number_hex IS NULL OR (length(crl_number_hex) = 40 AND crl_number_hex NOT GLOB '*[^0-9a-f]*')),
    crl_this_update_ms INTEGER NULL,
    crl_next_update_ms INTEGER NULL,
    created_at_ms      INTEGER NOT NULL CHECK (created_at_ms > 0),
    updated_at_ms      INTEGER NOT NULL CHECK (updated_at_ms >= created_at_ms),
    CHECK ((kind = 'crl' AND crl_number_hex IS NOT NULL AND crl_this_update_ms IS NOT NULL
            AND crl_next_update_ms IS NOT NULL AND crl_next_update_ms > crl_this_update_ms AND private_key_enc IS NULL)
        OR (kind <> 'crl' AND crl_number_hex IS NULL AND crl_this_update_ms IS NULL AND crl_next_update_ms IS NULL))
) STRICT;
CREATE UNIQUE INDEX ux_certificate_scope_kind ON certificate(kind, scope_key);
CREATE INDEX ix_certificate_expiry ON certificate(kind, not_after_ms);

-- 9. installed_run: 安装唯一身份 + KEK 指纹强绑定 + 当前/前次运行实例槽位（取代 gateway_boot / gateway_run / auth_identity / auth_policy_state）
CREATE TABLE installed_run (
    slot               INTEGER PRIMARY KEY CHECK (slot IN (0, 1)), -- 0=当前运行, 1=上一代归档运行
    installation_id    TEXT    NOT NULL CHECK (length(installation_id) = 36),
    run_id             TEXT    NOT NULL UNIQUE CHECK (length(run_id) = 36),
    build_fingerprint  TEXT    NOT NULL CHECK (length(build_fingerprint) = 64),
    signing_key_digest TEXT    NOT NULL CHECK (length(signing_key_digest) = 64),
    kek_key_id         TEXT    NOT NULL CHECK (length(kek_key_id) BETWEEN 1 AND 64), -- 当前活跃 KEK KeyRing 版本 ID
    kek_fingerprint    TEXT    NOT NULL CHECK (length(kek_fingerprint) = 64 AND kek_fingerprint NOT GLOB '*[^0-9a-f]*'), -- HMAC-SHA256(active_kek, "ng-gateway:kek-fingerprint:v1")，防容器漏挂 secrets/ 静默重建主密钥！
    policy_revision    INTEGER NOT NULL DEFAULT 1 CHECK (policy_revision > 0),
    started_at_ms      INTEGER NOT NULL CHECK (started_at_ms > 0),
    stopped_at_ms      INTEGER NULL     CHECK (stopped_at_ms IS NULL OR stopped_at_ms >= started_at_ms)
) STRICT;

-- 轻量保护触发器 #1：保护 installed_run 活跃槽位单例完整性，禁止删除 slot=0（配合 slot IN (0,1) 与应用层不可变 installation_id 校验）
CREATE TRIGGER trg_installed_run_singleton
BEFORE DELETE ON installed_run
WHEN OLD.slot = 0
BEGIN
    SELECT RAISE(ABORT, 'active installed_run singleton row (slot=0) cannot be deleted');
END;
```

---

#### 1.2.5 域 C：驱动与插件制品目录（2 张表）

```sql
-- 10. driver: 南向协议驱动注册表（内置静态编译 + 外部 gRPC-UDS .ngpkg 插件完整元数据）
CREATE TABLE driver (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    name                TEXT    NOT NULL CHECK (length(name) BETWEEN 1 AND 64),
    driver_type         TEXT    NOT NULL CHECK (length(driver_type) BETWEEN 1 AND 64),
    description         TEXT    NULL     CHECK (description IS NULL OR length(description) <= 512),
    source_kind         TEXT    NOT NULL DEFAULT 'builtin' CHECK (source_kind IN ('builtin', 'external_grpc')),
    version             TEXT    NOT NULL CHECK (length(version) BETWEEN 1 AND 32),
    api_version         TEXT    NOT NULL CHECK (length(api_version) BETWEEN 1 AND 32),
    os_type             INTEGER NOT NULL DEFAULT 1 CHECK (os_type BETWEEN 0 AND 3),
    os_arch             INTEGER NOT NULL DEFAULT 0 CHECK (os_arch BETWEEN 0 AND 3),
    size                INTEGER NOT NULL DEFAULT 0 CHECK (size >= 0),
    path                TEXT    NOT NULL CHECK (length(path) <= 512),
    checksum            TEXT    NOT NULL CHECK (length(checksum) <= 64),
    ed25519_fingerprint TEXT    NULL     CHECK (ed25519_fingerprint IS NULL OR (length(ed25519_fingerprint) = 64 AND ed25519_fingerprint NOT GLOB '*[^0-9a-f]*')),
    signature_status    TEXT    NOT NULL DEFAULT 'builtin' CHECK (signature_status IN ('builtin', 'verified', 'unsigned_allowed')),
    exclusive_hardware  INTEGER NOT NULL DEFAULT 0 CHECK (exclusive_hardware IN (0, 1)), -- 1=独占串口/单主站硬件，驱动热升级策略 B
    capabilities_json   TEXT    NOT NULL DEFAULT '{}' CHECK (json_valid(capabilities_json) AND json_type(capabilities_json) = 'object'), -- serial_devices/net_raw/supported_modes/cgroup 建议上限
    metadata_json       TEXT    NOT NULL CHECK (json_valid(metadata_json)),
    created_at_ms       INTEGER NOT NULL CHECK (created_at_ms > 0),
    updated_at_ms       INTEGER NOT NULL CHECK (updated_at_ms >= created_at_ms)
) STRICT;
CREATE UNIQUE INDEX ux_driver_type_ver_platform ON driver(driver_type, version, os_type, os_arch);
CREATE INDEX ix_driver_platform ON driver(os_type, os_arch, source_kind);

-- 11. plugin: 北向应用插件注册表（与 driver 完全对称）
CREATE TABLE plugin (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    name                TEXT    NOT NULL CHECK (length(name) BETWEEN 1 AND 64),
    plugin_type         TEXT    NOT NULL CHECK (length(plugin_type) BETWEEN 1 AND 64),
    description         TEXT    NULL     CHECK (description IS NULL OR length(description) <= 512),
    source_kind         TEXT    NOT NULL DEFAULT 'builtin' CHECK (source_kind IN ('builtin', 'external_grpc')),
    version             TEXT    NOT NULL CHECK (length(version) BETWEEN 1 AND 32),
    api_version         TEXT    NOT NULL CHECK (length(api_version) BETWEEN 1 AND 32),
    os_type             INTEGER NOT NULL DEFAULT 1 CHECK (os_type BETWEEN 0 AND 3),
    os_arch             INTEGER NOT NULL DEFAULT 0 CHECK (os_arch BETWEEN 0 AND 3),
    size                INTEGER NOT NULL DEFAULT 0 CHECK (size >= 0),
    path                TEXT    NOT NULL CHECK (length(path) <= 512),
    checksum            TEXT    NOT NULL CHECK (length(checksum) <= 64),
    ed25519_fingerprint TEXT    NULL     CHECK (ed25519_fingerprint IS NULL OR (length(ed25519_fingerprint) = 64 AND ed25519_fingerprint NOT GLOB '*[^0-9a-f]*')),
    signature_status    TEXT    NOT NULL DEFAULT 'builtin' CHECK (signature_status IN ('builtin', 'verified', 'unsigned_allowed')),
    exclusive_hardware  INTEGER NOT NULL DEFAULT 0 CHECK (exclusive_hardware IN (0, 1)),
    capabilities_json   TEXT    NOT NULL DEFAULT '{}' CHECK (json_valid(capabilities_json) AND json_type(capabilities_json) = 'object'),
    metadata_json       TEXT    NOT NULL CHECK (json_valid(metadata_json)),
    created_at_ms       INTEGER NOT NULL CHECK (created_at_ms > 0),
    updated_at_ms       INTEGER NOT NULL CHECK (updated_at_ms >= created_at_ms)
) STRICT;
CREATE UNIQUE INDEX ux_plugin_type_ver_platform ON plugin(plugin_type, version, os_type, os_arch);
CREATE INDEX ix_plugin_platform ON plugin(os_type, os_arch, source_kind);
```

---

#### 1.2.6 域 D：南向拓扑与 IEC 61850 独立绑定（5 张表）

```sql
-- 12. channel: 南向采集通道（含不可变 uid、外部插件隔离模式与独占转发分片开关）
CREATE TABLE channel (
    id                      INTEGER PRIMARY KEY AUTOINCREMENT,
    uid                     TEXT    NOT NULL UNIQUE CHECK (length(uid) = 36),               -- 不可变稳定逻辑 UUID (ChannelUid)，绑定 driver_config 密文 AAD
    driver_id               INTEGER NOT NULL REFERENCES driver(id) ON DELETE RESTRICT,
    name                    TEXT    NOT NULL CHECK (length(name) BETWEEN 1 AND 128),
    collection_type         INTEGER NOT NULL DEFAULT 1 CHECK (collection_type IN (0, 1)),   -- 0=Report, 1=Collection
    period_ms               INTEGER NULL     CHECK (period_ms IS NULL OR period_ms > 0),
    report_type             INTEGER NOT NULL DEFAULT 0 CHECK (report_type IN (0, 1)),       -- 0=Change, 1=Always
    status                  INTEGER NOT NULL DEFAULT 0 CHECK (status IN (0, 1)),            -- 0=Enabled, 1=Disabled
    revision                INTEGER NOT NULL DEFAULT 1 CHECK (revision > 0),                -- 每次配置变更递增，驱动热重载版本号
    plugin_isolation_mode   TEXT    NOT NULL DEFAULT 'shared_by_type' CHECK (plugin_isolation_mode IN ('shared_by_type', 'dedicated_channel')), -- 外部 gRPC 插件复用/独占进程模式
    dedicated_forward_shard INTEGER NOT NULL DEFAULT 0 CHECK (dedicated_forward_shard IN (0, 1)), -- 1=为超大规模通道分配独立 Forwarder 分片（对齐文档 07）
    connection_policy       TEXT    NOT NULL CHECK (json_valid(connection_policy)),
    driver_config           TEXT    NOT NULL CHECK (json_valid(driver_config)),             -- 仅含轻量连接参数，敏感字段 AES-256-GCM 加密
    created_at_ms           INTEGER NOT NULL CHECK (created_at_ms > 0),
    updated_at_ms           INTEGER NOT NULL CHECK (updated_at_ms >= created_at_ms)
) STRICT;
CREATE INDEX ix_channel_driver_status ON channel(driver_id, status, id);
CREATE INDEX ix_channel_status_id ON channel(status, id);

-- 13. device: 南向设备
CREATE TABLE device (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    uid           TEXT    NOT NULL UNIQUE CHECK (length(uid) = 36), -- 不可变稳定逻辑 UUID (DeviceUid)，绑定 device.driver_config 密文 AAD
    channel_id    INTEGER NOT NULL REFERENCES channel(id) ON DELETE CASCADE,
    device_name   TEXT    NOT NULL CHECK (length(device_name) BETWEEN 1 AND 128),
    device_type   TEXT    NOT NULL CHECK (length(device_type) BETWEEN 1 AND 64),
    status        INTEGER NOT NULL DEFAULT 0 CHECK (status IN (0, 1)),
    driver_config TEXT    NULL     CHECK (driver_config IS NULL OR json_valid(driver_config)),
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms > 0),
    updated_at_ms INTEGER NOT NULL CHECK (updated_at_ms >= created_at_ms)
) STRICT;
CREATE UNIQUE INDEX ux_device_channel_name ON device(channel_id, device_name);
-- 覆盖索引：直接服务 app_sub 设备目录键集游标分页与通道下设备计数，无需回表且 100% 无需 INDEXED BY！
CREATE INDEX ix_device_channel_id_cover ON device(channel_id, id, device_name, status);

-- 14. point: 采集/可写点位（完整对齐文档 04/06/07 数值死区与最小/最大上报间隔，零坏值策略与位提取列）
CREATE TABLE point (
    id                     INTEGER PRIMARY KEY AUTOINCREMENT,
    uid                    TEXT    NOT NULL UNIQUE CHECK (length(uid) = 36),               -- 不可变稳定逻辑 UUID (PointUid)
    device_id              INTEGER NOT NULL REFERENCES device(id) ON DELETE CASCADE,
    name                   TEXT    NOT NULL CHECK (length(name) BETWEEN 1 AND 128),
    key                    TEXT    NOT NULL CHECK (length(key) BETWEEN 1 AND 256),
    point_type             INTEGER NOT NULL DEFAULT 1 CHECK (point_type IN (0, 1)),        -- 0=Attribute, 1=Telemetry
    data_type              INTEGER NOT NULL DEFAULT 5 CHECK (data_type BETWEEN 0 AND 14),  -- 0..=14 永久冻结
    access_mode            INTEGER NOT NULL DEFAULT 0 CHECK (access_mode IN (0, 1, 2)),    -- 0=Read, 1=Write, 2=ReadWrite
    unit                   TEXT    NULL     CHECK (unit IS NULL OR length(unit) <= 64),
    min_value              TEXT    NULL,                                                   -- StoredBound ("i:..." / "f:...")
    max_value              TEXT    NULL,
    transform_data_type    INTEGER NULL     CHECK (transform_data_type IS NULL OR transform_data_type BETWEEN 0 AND 14),
    transform_scale        REAL    NULL,
    transform_offset       REAL    NULL,
    transform_negate       INTEGER NOT NULL DEFAULT 0 CHECK (transform_negate IN (0, 1)),
    deadband_type          TEXT    NOT NULL DEFAULT 'none' CHECK (deadband_type IN ('none', 'absolute', 'percent')),
    deadband_value         REAL    NULL     CHECK (deadband_value IS NULL OR deadband_value > 0.0),
    deadband_span          REAL    NULL     CHECK (deadband_span IS NULL OR deadband_span > 0.0),
    min_report_interval_ms INTEGER NOT NULL DEFAULT 0 CHECK (min_report_interval_ms >= 0),
    max_report_interval_ms INTEGER NOT NULL DEFAULT 0 CHECK (max_report_interval_ms >= 0),
    driver_config          TEXT    NOT NULL CHECK (json_valid(driver_config)),
    CHECK (min_report_interval_ms = 0 OR max_report_interval_ms = 0 OR min_report_interval_ms <= max_report_interval_ms),
    CHECK ((deadband_type = 'none'     AND deadband_value IS NULL AND deadband_span IS NULL)
        OR (deadband_type = 'absolute' AND deadband_value IS NOT NULL AND deadband_span IS NULL)
        OR (deadband_type = 'percent'  AND deadband_value IS NOT NULL AND deadband_value <= 100.0))
) STRICT;
CREATE UNIQUE INDEX ux_point_device_key ON point(device_id, key);
CREATE INDEX ix_point_device_id ON point(device_id, id);
CREATE INDEX ix_point_device_access_id ON point(device_id, access_mode, id);

-- 15. action: 设备控制动作
CREATE TABLE action (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    device_id   INTEGER NOT NULL REFERENCES device(id) ON DELETE CASCADE,
    name        TEXT    NOT NULL CHECK (length(name) BETWEEN 1 AND 128),
    command     TEXT    NOT NULL CHECK (length(command) BETWEEN 1 AND 256),
    inputs_json TEXT    NOT NULL CHECK (json_valid(inputs_json)),
    target_json TEXT    NOT NULL CHECK (json_valid(target_json))
) STRICT;
CREATE UNIQUE INDEX ux_action_device_command ON action(device_id, command);
CREATE INDEX ix_action_device_id ON action(device_id, id);

-- 16. iec61850_channel_binding: 【新增】IEC 61850 报告(URCB/BRCB)与 GOOSE 绑定独立子表（与文档 02 100% 统一）
CREATE TABLE iec61850_channel_binding (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    channel_id    INTEGER NOT NULL REFERENCES channel(id) ON DELETE CASCADE,
    binding_kind  TEXT    NOT NULL CHECK (binding_kind IN ('report_source', 'goose_source')),
    binding_key   TEXT    NOT NULL CHECK (length(binding_key) BETWEEN 1 AND 256), -- report_source: rcb_ref (LD/LN$BR$rcb); goose_source: source_id 或 gocbRef
    report_id     TEXT    NULL     CHECK (report_id IS NULL OR length(report_id) <= 1024),
    conf_rev      INTEGER NOT NULL CHECK (conf_rev > 0),
    enabled       INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    binding_json  TEXT    NOT NULL CHECK (json_valid(binding_json) AND json_type(binding_json) = 'object'
                                          AND length(CAST(binding_json AS BLOB)) <= 4194304), -- <= 4 MiB 单块绑定载荷
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms > 0),
    updated_at_ms INTEGER NOT NULL CHECK (updated_at_ms >= created_at_ms)
) STRICT;
CREATE UNIQUE INDEX ux_iec61850_binding_key ON iec61850_channel_binding(channel_id, binding_kind, binding_key);
CREATE UNIQUE INDEX ux_iec61850_report_id ON iec61850_channel_binding(channel_id, report_id)
    WHERE binding_kind = 'report_source' AND report_id IS NOT NULL;
CREATE INDEX ix_iec61850_channel_enabled ON iec61850_channel_binding(channel_id, binding_kind, enabled, id);
```

- **索引与免 `INDEXED BY` 证明**：
  - 现网 [`app_sub/read.rs#L418-L419`](../../../ng-gateway-repository/src/app_sub/read.rs#L418-L419) 与 [`persistence/access.rs#L56`](../../../ng-gateway-repository/src/persistence/access.rs#L56) 曾被迫手写 `FROM device INDEXED BY idx_device_channel_id WHERE channel_id = ? AND id > ? ORDER BY id LIMIT ?`，根本原因是旧索引仅含 `(channel_id)`，需要回表取 `device_name`；
  - 新覆盖索引 `ix_device_channel_id_cover(channel_id, id, device_name, status)` 完美同时满足等值匹配 `channel_id = ?`、游标排序 `id > ? ORDER BY id`、以及无回表覆盖投影 `device_name`/`status`——SQLite 优化器必定产出 `SEARCH device USING COVERING INDEX ix_device_channel_id_cover (channel_id=? AND id>?)`，绝不需要任何 `INDEXED BY`！
  - `point` 表将高频的 `(device_id, access_mode, id)` 合并为单复合索引，覆盖按设备读取全部点位与按设备筛选可写点位（`access_mode IN (1, 2)`）两类主查询。

---

#### 1.2.7 域 E：北向应用、订阅与低频扩展（3 张表）

```sql
-- 17. app: 北向应用实例（含不可变 uid 与 jaq 表达式方言版本标记，config 敏感凭据 AES-256-GCM 加密）
CREATE TABLE app (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    uid           TEXT    NOT NULL UNIQUE CHECK (length(uid) = 36),            -- 不可变稳定逻辑 UUID (AppUid)，绑定 config_json / app_ext 密文 AAD
    plugin_id     INTEGER NOT NULL REFERENCES plugin(id) ON DELETE RESTRICT,
    name          TEXT    NOT NULL CHECK (length(name) BETWEEN 1 AND 64),
    description   TEXT    NULL     CHECK (description IS NULL OR length(description) <= 512),
    expr_dialect  TEXT    NOT NULL DEFAULT 'jaq_v1' CHECK (expr_dialect IN ('jaq_v1')), -- mapped_json 表达式引擎方言版本（防旧 JMESPath 误算）
    config_json   TEXT    NOT NULL CHECK (json_valid(config_json)),            -- 含 EncryptedSecret 纯字符串信封
    retry_policy  TEXT    NOT NULL CHECK (json_valid(retry_policy)),
    queue_policy  TEXT    NOT NULL CHECK (json_valid(queue_policy)),
    status        INTEGER NOT NULL DEFAULT 0 CHECK (status IN (0, 1)),         -- 0=Enabled, 1=Disabled
    revision      INTEGER NOT NULL DEFAULT 1 CHECK (revision > 0),
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms > 0),
    updated_at_ms INTEGER NOT NULL CHECK (updated_at_ms >= created_at_ms)
) STRICT;
CREATE INDEX ix_app_plugin_status ON app(plugin_id, status, id);
CREATE INDEX ix_app_status_id ON app(status, id);

-- 18. app_sub: 北向设备订阅关系（1:1 绑定 app_id 唯一约束，彻底消灭手写 WHERE NOT EXISTS）
CREATE TABLE app_sub (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    app_id          INTEGER NOT NULL UNIQUE REFERENCES app(id) ON DELETE CASCADE,
    all_devices     INTEGER NOT NULL DEFAULT 0 CHECK (all_devices IN (0, 1)),
    device_ids_json TEXT    NOT NULL DEFAULT '[]' CHECK (json_valid(device_ids_json) AND json_type(device_ids_json) = 'array'),
    priority        INTEGER NOT NULL DEFAULT 0,
    updated_at_ms   INTEGER NOT NULL CHECK (updated_at_ms > 0)
) STRICT;

-- 19. app_ext: 北向插件低频扩展 KV（严禁写入高频 MQTT Checkpoint！仅存 mqtt_client_id / provision_credentials）
CREATE TABLE app_ext (
    app_id        INTEGER NOT NULL REFERENCES app(id) ON DELETE CASCADE,
    key           TEXT    NOT NULL CHECK (length(key) BETWEEN 1 AND 255),
    value_json    TEXT    NOT NULL CHECK (json_valid(value_json) AND length(CAST(value_json AS BLOB)) <= 262144),
    is_secret     INTEGER NOT NULL DEFAULT 0 CHECK (is_secret IN (0, 1)),   -- 1=value_json 经 AES-256-GCM 加密封装
    updated_at_ms INTEGER NOT NULL CHECK (updated_at_ms > 0),
    PRIMARY KEY (app_id, key)
) STRICT, WITHOUT ROWID;
```

- **结构优化亮点**：
  - `app_ext` 去掉冗余自增代理主键 `id`，改用 `(app_id, key)` 复合主键的 `WITHOUT ROWID` 聚簇表：既天然唯一、又省掉额外 `uk_nw_app_ext_app_key` 和 `idx_nw_app_ext_app_id` 两棵二级 B-Tree，按 `app_id` 范围读取与 `OnConflict` Upsert 均直达单棵聚簇树！

---

#### 1.2.8 域 F：轻量控制审计与日常配置回滚快照（2 张表）

```sql
-- 20. control_audit: 轻量控制执行审计与幂等表（与文档 02 100% 统一，补齐 SBO 防重放与崩溃/超时未知态）
CREATE TABLE control_audit (
    id              INTEGER PRIMARY KEY AUTOINCREMENT, -- 单调递增序列，天然兼任键集游标，无需独立 discovery 表！
    operation_id    TEXT    NOT NULL UNIQUE CHECK (length(operation_id) = 36),
    principal       TEXT    NOT NULL CHECK (length(principal) BETWEEN 1 AND 128),  -- 'user:<id>' 或 'app:<id>'
    actor_user_id   INTEGER NULL     REFERENCES user(id) ON DELETE SET NULL,
    source_kind     TEXT    NOT NULL CHECK (source_kind IN ('rest', 'northward_rpc', 'northward_write')),
    idempotency_key TEXT    NOT NULL CHECK (length(idempotency_key) BETWEEN 1 AND 256),
    channel_id      INTEGER NOT NULL CHECK (channel_id > 0),
    device_id       INTEGER NOT NULL CHECK (device_id > 0),
    target_kind     TEXT    NOT NULL CHECK (target_kind IN ('point', 'action')),
    target_id       INTEGER NOT NULL CHECK (target_id > 0),
    physical_target TEXT    NOT NULL CHECK (length(physical_target) BETWEEN 1 AND 256),       -- 协议物理坐标（如 'IOA=4001'、'HR:100'），供并发防误动与排障追溯
    phase_mask      INTEGER NOT NULL DEFAULT 0 CHECK (phase_mask >= 0 AND phase_mask <= 255), -- SBO/遥控已下发线缆阶段位图（ControlSendPhase 防重放）
    request_json    TEXT    NOT NULL CHECK (json_valid(request_json) AND length(CAST(request_json AS BLOB)) <= 32768),
    state           TEXT    NOT NULL CHECK (state IN ('pending', 'dispatched', 'succeeded', 'rejected', 'failed', 'timeout', 'cancelled', 'outcome_unknown', 'crash_unknown')),
    error_message   TEXT    NULL     CHECK (error_message IS NULL OR length(CAST(error_message AS BLOB)) <= 4096),
    result_json     TEXT    NULL     CHECK (result_json IS NULL OR (json_valid(result_json) AND length(CAST(result_json AS BLOB)) <= 32768)),
    created_at_ms   INTEGER NOT NULL CHECK (created_at_ms > 0),
    finished_at_ms  INTEGER NULL     CHECK (finished_at_ms IS NULL OR finished_at_ms >= created_at_ms),
    UNIQUE (principal, idempotency_key)
) STRICT;
-- 精准复合索引 + 部分索引：100% 替代原 control_operation_discovery 镜像表与 2 处 INDEXED BY！
CREATE INDEX ix_control_audit_unresolved ON control_audit(id DESC) WHERE state IN ('pending', 'dispatched');
CREATE INDEX ix_control_audit_principal_id ON control_audit(principal, id DESC);
CREATE INDEX ix_control_audit_device_id ON control_audit(device_id, id DESC);
CREATE INDEX ix_control_audit_channel_state ON control_audit(channel_id, state, id DESC);
CREATE INDEX ix_control_audit_created_id ON control_audit(created_at_ms DESC, id DESC);

-- 轻量保护触发器 #2：禁止删除尚未终结的控制审计记录（允许后台按保留期淘汰已终结历史，防爆盘）
CREATE TRIGGER trg_control_audit_no_delete_active
BEFORE DELETE ON control_audit
WHEN OLD.state IN ('pending', 'dispatched')
BEGIN
    SELECT RAISE(ABORT, 'active in-flight control audit record cannot be deleted');
END;

-- 21. config_snapshot: 【新增】轻量通用多实体配置回滚快照表（与文档 02 100% 统一，以 1 张表替代 23 表 66 触发器审批怪兽）
CREATE TABLE config_snapshot (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    scope_kind      TEXT    NOT NULL CHECK (scope_kind IN ('channel', 'app')),
    scope_id        INTEGER NOT NULL CHECK (scope_id > 0),
    revision        INTEGER NOT NULL CHECK (revision > 0),
    operation       TEXT    NOT NULL CHECK (length(operation) BETWEEN 1 AND 64), -- 'channel.update' | 'point.batch' | 'commissioning.commit' | 'app.update' | 'rollback'
    actor_user_id   INTEGER NULL     REFERENCES user(id) ON DELETE SET NULL,
    summary         TEXT    NOT NULL CHECK (length(summary) BETWEEN 1 AND 256),
    payload_zstd    BLOB    NOT NULL CHECK (length(payload_zstd) BETWEEN 2 AND 16777216), -- Zstd 压缩规范化配置树 (<= 16 MiB)
    payload_sha256  TEXT    NOT NULL CHECK (length(payload_sha256) = 64 AND payload_sha256 NOT GLOB '*[^0-9a-f]*'),
    created_at_ms   INTEGER NOT NULL CHECK (created_at_ms > 0),
    UNIQUE (scope_kind, scope_id, revision)
) STRICT;
CREATE INDEX ix_config_snapshot_scope_latest ON config_snapshot(scope_kind, scope_id, id DESC);
```

- **崩溃重启收口 SQL 100% 合法核验**：网关冷启动执行 `UPDATE control_audit SET state = 'crash_unknown', error_message = 'gateway restarted before terminal confirmation', finished_at_ms = strftime('%s','now') * 1000 WHERE state IN ('pending', 'dispatched');`，`'crash_unknown'` 与 `'outcome_unknown'` 均在 `state` `CHECK` 枚举内，100% 通过约束校验。
- **总计核对**：6（Auth/RBAC）+ 3（System/PKI/Run）+ 2（Artifact）+ 5（Southward + IEC 61850 Binding）+ 3（Northward）+ 2（Control Audit + Config Snapshot）= **21 张业务核心表**（含 2 张多对多纯关联表与 19 张实体表，外加 `sea-orm-migration` 自动维护的 `seaql_migrations` 表）与 **2 个轻量保护触发器（`trg_installed_run_singleton` + `trg_control_audit_no_delete_active`）**。相较现网 73 表 / 144 触发器，**表数量锐减 71.2%，触发器锐减 98.6%**！

---

### 1.3 `iec61850_channel_binding` 独立子表设计：彻底终结 `retained_driver_fields`

现网 [`ng-gateway-southward/iec61850/src/config.rs#L556-L561`](../../../ng-gateway-southward/iec61850/src/config.rs#L556-L561) 将可能包含数百个 FCDA 成员的 `report_sources: Vec<ReportSource>` 以及 `GooseConfig.sources` 全部内联进 `channel.driver_config` JSON。这导致普通通道编辑表单不敢回传巨型 JSON，被迫发明了反直觉的 `retained_driver_fields` 字段级白名单差分协议（污染了全部协议的 `PUT /api/channel` 接口与前端 `form.vue`）。

重构后的物理与逻辑切割如下：
1. **`channel.driver_config` 彻底轻量化**：对于 IEC 61850 通道，仅保留极简传输与会话参数（`protocol: "mms" | "goose"`, `transport`, `association`, `limits` 或 GOOSE 网卡接口名 `interface`），体积恒定 < 2 KiB，前端普通表单直接全量读写，**零 `retained_driver_fields`**。
2. **大型工程映射独立落入 `iec61850_channel_binding`（与文档 02 100% 统一）**：
   - **MMS Report 行**（`binding_kind = 'report_source'`）：`binding_key = "{ld}/{ln}$BR${rcb}"`（或 `$RP$`），`report_id = source.report_id`，`conf_rev = source.conf_rev`，`binding_json` 存单个 `ReportSource`（`rcb`, `kind`, `dataSet`, `reservation`, `members`, `points`）；
   - **GOOSE 订阅行**（`binding_kind = 'goose_source'`）：`binding_key = source.id`（如 `go_trip_01`），`report_id = NULL`，`conf_rev = declaration.conf_rev`，`binding_json` 存深潜专题 1 定义的纯 SCL `GooseSourceV2`（**零 NSD 依赖**，`scl`, `mmsCalibration`, `publisherMac`, `tag`, `trafficDomain`, `members` 等）；
3. **热加载与独立 API**：
   - 新增独立子资源接口 **`GET/PUT/DELETE /api/v1/channels/{id}/iec61850-bindings`**；
   - 启动或热重载 IEC 61850 通道时，`SouthwardRepo::load_channel_bundle(channel_id)` 通过 SeaORM `Entity::load().with(iec61850_channel_binding::Entity)` 一次预加载通道与全部启用绑定，组装为驱动启动参数；
   - 删除 `channel` 时，`ON DELETE CASCADE` 自动原子清理全部绑定行。

---

### 1.4 `config_snapshot` 轻量日常配置回滚设计

针对已锁定的“日常通道/设备/点位/动作/App 修改直接校验→原子落库→热生效，同时提供一键回滚”需求，`config_snapshot` 工作机制极为简洁：
1. **自动抓拍时机**：每次修改 `channel`（含其下 `device`/`point`/`action`/`iec61850_channel_binding`）或 `app`（含 `app_sub`）时，在**同一个 `WriteTx`（`BEGIN IMMEDIATE`）** 内：
   - 序列化变更后的完整规范化配置树（敏感字段**保持数据库中的 `$enc:v1:aes256gcm:...` 纯字符串密文形态**，绝不落明文！因所有密文 AAD 绑定实体不可变稳定逻辑 `uid` 而非自增 `row_id`，回滚或重建实体后 100% 可解密！）；
   - 经 `zstd` 级别 3 压缩存入 `payload_zstd`（典型 1,000 点通道快照压缩后仅 ~18 KiB），计算 `payload_sha256` 并写入 `config_snapshot`；
   - 同一 `(scope_kind, scope_id)` 自动按环形上限（默认保留最近 **20 个版本**）`DELETE` 超出窗口的最旧快照，彻底杜绝历史表无限膨胀。
2. **一键原子回滚**：运维点击回滚至指定 `snapshot_id` 后，单次 `WriteTx` 校验 `payload_sha256`、解压 `payload_zstd` 配置树、将目标通道/App 配置（保持原稳定 `uid`）覆写回当前表、递增 `revision` 并插入一条新的回滚快照（保证版本单调递增），随后触发 `ng-gateway-core` 热重载。

---

### 1.5 SQLite 敏感凭证 AES-256-GCM 字段级信封加密（`EncryptedSecret`）与 KEK 防呆机制

为彻底根治现网 ThingsBoard / Kafka / Pulsar 等密码与 Token 明文落盘在 SQLite 的高危隐患，并借 `"********"` 掩码哨兵机制顺手消灭任何密文回传需求，在 `ng-gateway-storage/src/crypto/` 实现全仓唯一的字段级信封加密（与文档 04/08 100% 对齐）：

#### 1.5.1 加密原语、统一 KEK 路径、防呆状态机与稳定 `uid` AAD 设计

- **算法与依赖**：直接复用仓库已引入的 [`aws-lc-rs`](../../../Cargo.toml#L334)（回归 crates.io 上游版本 `>= 1.20.0`）提供硬件加速的 **`AES_256_GCM`**（256-bit 密钥、96-bit CSPRNG 随机 Nonce、128-bit 认证标签），**零新增密码学依赖**。
- **唯一 KEK 路径与 JSON KeyRing 多版本格式**：
  - **默认物理路径唯一锁定为 `/var/lib/ng-gateway/secrets/master.key`**（相对部署根为 `<runtime_dir>/secrets/master.key`，目录 `0700`、文件 `0600`、`nlink == 1`，启动校验权限若同组/其他用户可读则拒绝启动）；
  - 覆盖加载优先级：`$CREDENTIALS_DIRECTORY/master.key`（Linux systemd `LoadCredentialEncrypted`）→ 环境变量 `NG__SECURITY__MASTER_KEY_FILE` → 配置项 `[security].master_key_file` → 默认 `/var/lib/ng-gateway/secrets/master.key`；
  - **JSON KeyRing 格式（原生支持多版本 Key 无缝轮换）**：
    ```json
    {
      "version": 1,
      "activeKeyId": "k2026q1",
      "keys": {
        "k2026q1": "<64-char-hex-32B-aes256-key>"
      }
    }
    ```
    写入始终使用 `activeKeyId`，解密按信封内 `<kid>` 自动索引；执行 `ng-gateway-bin rotate-key --prune-old` 前强制全库重加密并零残留校验全部 6 处密文源（`channel.driver_config`、`device.driver_config`、`app.config_json`、`app_ext.value_json WHERE is_secret=1`、`certificate.private_key_enc`、`config_snapshot.payload_zstd`）。
- **`installed_run.kek_fingerprint` 启动期运维防呆状态机（根治容器漏挂 `secrets/` 卷静默毁库）**：
  - 严格在获取 `InstallationLock` 排他锁**之后**加载 KEK，计算 `HMAC-SHA256(active_kek, b"ng-gateway:kek-fingerprint:v1")` 的 64 位小写 hex：
    1. 若 `installed_run(slot=0)` 已有记录，但 `master.key` 缺失 → **绝对禁止自动生成新密钥！** 立即以 `exit 78 (EX_CONFIG)` 硬拒启动并输出明确排障提示（防止 Docker/K8s 只挂 `data/` 漏挂 `secrets/` 后静默新建 KEK 报废全库凭证）；
    2. 若 `master.key` 存在，但 KeyRing 中没有任何密钥指纹匹配 `installed_run.kek_fingerprint` → 同样硬拒启动（防止错挂另一台网关的密钥文件）；
    3. 仅在全新初始化（`--init-empty` 且 `installed_run` 为空）且 `master.key` 不存在时，以 `O_CREAT | O_EXCL`（`0600`）+ `sync_all` + 父目录 `fsync` 原子创建并写入 `installed_run.kek_fingerprint`。
- **全仓唯一纯字符串信封格式**：
  ```text
  $enc:v1:aes256gcm:<kid>:<b64_nonce_12B>:<b64_ct_and_tag>
  ```
- **强制绑定稳定逻辑 `uid` 的 AAD（防剪贴攻击 + 100% 兼容快照回滚/重建）**：
  - 每次加密/解密强制构造上下文关联数据：**`AAD = "ng-gateway:v1|<table>|<stable_uid>|<field_or_key_path>"`**（例如 `"ng-gateway:v1|app|<app_uid>|connection.password"`、`"ng-gateway:v1|certificate|<cert_uid>|private_key_enc"`）；
  - **数组元素铁律**：以稳定业务键绑定（如 `"ng-gateway:v1|app|<app_uid>|users[username=alice].password"`），**绝不绑定自增 `row_id` 或易变数组下标 `0`/`1`**！确保 `config_snapshot` 回滚、实体删除重建以及数组增删前置元素时 100% 可解密，同时彻底阻断跨实体/跨字段密文复制粘贴攻击！
- **REST API `"********"` 掩码保原闭环**：
  - 读取配置供 Web UI 渲染时，按驱动/插件 Schema 标注的 `sensitive: true` 路径 **+** 全树扫描任何以 `$enc:v1:aes256gcm:` 开头的值（双保险），统一替换为固定哨兵 `"********"`（空值保持 `null`）；
  - Web UI 提交更新时，后端在 `WriteTx` 内加载旧记录：若提交的敏感字段等于 `"********"`（或 PATCH 省略），**自动保留库中原密文不变**；若为新非空字符串则用新随机 Nonce 重新加密；若显式为 `null` 则清空该凭证。

#### 1.5.2 核心 Rust 接口设计骨架

```rust
use aws_lc_rs::{
    aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM, NONCE_LEN},
    rand::{SecureRandom, SystemRandom},
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use sea_orm::DeriveValueType;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use zeroize::Zeroizing;

/// Masked sentinel returned to Web UI and recognized on update to retain existing ciphertext.
pub const SECRET_MASK_SENTINEL: &str = "********";
const ENVELOPE_PREFIX: &str = "$enc:v1:aes256gcm:";

/// Strongly-typed encrypted column value stored in SQLite TEXT columns (e.g., `certificate.private_key_enc`).
/// Canonical wire format: `$enc:v1:aes256gcm:<kid>:<b64_nonce_12B>:<b64_ct_and_tag>`.
#[derive(Clone, Debug, PartialEq, Eq, DeriveValueType, Serialize, Deserialize)]
#[sea_orm(value_type = "String", column_type = "Text")]
#[serde(transparent)]
pub struct EncryptedSecret(String);

impl EncryptedSecret {
    /// Wrap an already-validated envelope string loaded from storage.
    pub fn from_envelope(raw: String) -> Result<Self, CryptoError> {
        if !raw.starts_with(ENVELOPE_PREFIX) {
            return Err(CryptoError::InvalidEnvelope);
        }
        Ok(Self(raw))
    }

    /// Borrow the wire/storage envelope text.
    pub fn as_envelope(&self) -> &str {
        &self.0
    }
}

/// Associated data binding a ciphertext to its exact SQLite table, immutable logical `uid`,
/// and logical field or business-keyed array path (NEVER auto-increment `row_id` or array index).
#[derive(Clone, Copy, Debug)]
pub struct SecretContext<'a> {
    pub table: &'a str,
    /// Immutable logical UUID (`channel.uid`, `device.uid`, `app.uid`, `certificate.uid`).
    pub stable_uid: &'a str,
    /// Logical field path or business-keyed array path (e.g. `users[username=alice].password`).
    pub field_or_key_path: &'a str,
}

impl<'a> SecretContext<'a> {
    fn to_aad_bytes(self) -> Vec<u8> {
        format!(
            "ng-gateway:v1|{}|{}|{}",
            self.table, self.stable_uid, self.field_or_key_path
        )
        .into_bytes()
    }
}

/// AES-256-GCM envelope cipher backed by an OS-protected `/var/lib/ng-gateway/secrets/master.key` JSON KeyRing.
pub struct SecretCipher {
    active_key_id: String,
    keys: HashMap<String, LessSafeKey>,
    rng: SystemRandom,
}

impl SecretCipher {
    /// Encrypt UTF-8 plaintext with a fresh 96-bit CSPRNG nonce and row-bound AAD.
    pub fn encrypt(
        &self,
        ctx: SecretContext<'_>,
        plaintext: &str,
    ) -> Result<EncryptedSecret, CryptoError> {
        let key = self
            .keys
            .get(&self.active_key_id)
            .ok_or(CryptoError::MissingKey)?;
        let mut nonce_bytes = [0u8; NONCE_LEN];
        self.rng
            .fill(&mut nonce_bytes)
            .map_err(|_| CryptoError::RngFailed)?;
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        let mut in_out = plaintext.as_bytes().to_vec();
        key.seal_in_place_append_tag(nonce, Aad::from(ctx.to_aad_bytes()), &mut in_out)
            .map_err(|_| CryptoError::SealFailed)?;
        let envelope = format!(
            "{ENVELOPE_PREFIX}{}:{}:{}",
            self.active_key_id,
            URL_SAFE_NO_PAD.encode(nonce_bytes),
            URL_SAFE_NO_PAD.encode(&in_out),
        );
        Ok(EncryptedSecret(envelope))
    }

    /// Decrypt and authenticate an envelope, returning a zeroizing plaintext buffer.
    pub fn decrypt(
        &self,
        ctx: SecretContext<'_>,
        secret: &EncryptedSecret,
    ) -> Result<Zeroizing<String>, CryptoError> {
        let rest = secret
            .0
            .strip_prefix(ENVELOPE_PREFIX)
            .ok_or(CryptoError::InvalidEnvelope)?;
        let mut parts = rest.splitn(3, ':');
        let (Some(key_id), Some(nonce_b64), Some(ct_b64)) =
            (parts.next(), parts.next(), parts.next())
        else {
            return Err(CryptoError::InvalidEnvelope);
        };
        let key = self.keys.get(key_id).ok_or(CryptoError::MissingKey)?;
        let nonce_raw = URL_SAFE_NO_PAD
            .decode(nonce_b64)
            .map_err(|_| CryptoError::InvalidEnvelope)?;
        let nonce_arr: [u8; NONCE_LEN] = nonce_raw
            .try_into()
            .map_err(|_| CryptoError::InvalidEnvelope)?;
        let mut buffer = URL_SAFE_NO_PAD
            .decode(ct_b64)
            .map_err(|_| CryptoError::InvalidEnvelope)?;
        let plain_bytes = key
            .open_in_place(
                Nonce::assume_unique_for_key(nonce_arr),
                Aad::from(ctx.to_aad_bytes()),
                &mut buffer,
            )
            .map_err(|_| CryptoError::AuthenticationFailed)?;
        let plain_utf8 = String::from_utf8(plain_bytes.to_vec())
            .map_err(|_| CryptoError::InvalidUtf8)?;
        Ok(Zeroizing::new(plain_utf8))
    }
}
```

---

## 2. SQLite 连接池、PRAGMA 与并发模型完整工程配置

### 2.1 读写双池架构与硬件档位自适应参数

SQLite 在 **`WAL` 模式**下支持 **单写多读（Single-Writer, Multiple-Concurrent-Readers）** 且读写互不阻塞。现网的致命配置缺陷在于：一方面建立了写池+读池，另一方面却锁死了 `DELETE` 日志模式使读写互相死磕，更将 `max_lifetime` 与 `idle_timeout` 误设为 **5,000 ms（5 秒）**（[`settings.rs#L3546-L3552`](../../../ng-gateway-domain/src/settings.rs#L3546-L3552)），导致 `sqlx-sqlite` 每 5 秒销毁 OS 工作线程、清空 Page Cache 与 Prepared Statement Cache！

新 `ng-gateway-storage` 按 3 档工业边缘硬件画像（`HardwareProfile`）自动派生最优常驻连接池配置：

| 配置维度 | `Constrained`（512 MiB RAM / 1–2 Core ARM） | `Standard`（2–4 GiB RAM / 4 Core） | `High`（8+ GiB RAM / 8+ Core） | 设计依据 |
| :--- | :---: | :---: | :---: | :--- |
| **写池连接数** (`min` / `max`) | `1` / `1` | `1` / `1` | `1` / `1` | SQLite 物理单写锁，单连接串行化彻底杜绝进程内多线程争抢写锁 |
| **读池连接数** (`min` / `max`) | `1` / `2` | `2` / `4` | `2` / `8` | WAL 模式下读连接互不阻塞，按核数匹配避免过多 SQLite OS 线程占用栈与页缓存 |
| **连接生命周期** (`max_lifetime`) | **`None`（常驻）** | **`None`（常驻）** | **`None`（常驻）** | 本地嵌入式文件句柄无 TCP 半开风险，常驻保留热 Page Cache 与 Statement Cache |
| **空闲回收** (`idle_timeout`) | **`None`（常驻）** | **`None`（常驻）** | **`None`（常驻）** | 消除 5 秒反复建连、重跑 `after_connect` 与清空预编译计划的抖动 |
| **获取超时** (`acquire_timeout`) | `5,000 ms` | `5,000 ms` | `5,000 ms` | 与 `busy_timeout` 对齐，防止极端长查询无限悬挂 |
| **Statement Cache 容量** | `128` 条/连接 | `256` 条/连接 | `512` 条/连接 | 覆盖 21 张表全部高频 SeaORM 查询语句，消除重复 SQL 解析与编译 |
| **每连接 `cache_size`** | **`-4000`**（4 MiB） | **`-16000`**（16 MiB） | **`-16000`**（16 MiB） | Constrained 全池总页缓存封顶 `3 × 4 = 12 MiB`；Standard 封顶 `5 × 16 = 80 MiB` |
| **数据库磁盘上限** (`max_page_count`) | `65,536`（256 MiB @ 4KiB） | `262,144`（1 GiB @ 4KiB） | `524,288`（2 GiB @ 4KiB） | 硬护栏防异常写入打爆边缘工控机根分区（满前返回 `SQLITE_FULL`） |

### 2.2 完整 PRAGMA 清单与精确工程数值依据

每一条在 `SqliteConnectOptions` / `after_connect` 中下发的 PRAGMA 均有明确工业现场依据，禁止拍脑袋凑参数：

| PRAGMA | 精确设定值 | 作用范围 | 工业边缘工程依据 |
| :--- | :--- | :---: | :--- |
| `journal_mode` | **`WAL`** | 数据库持久 | 彻底解除读写互斥：Web UI 分页查询、通道热加载读池与后台写池 100% 并发执行，消除原 `DELETE` 模式的读阻塞写与 `TransactionStream` 死锁焦虑 |
| `synchronous` | **`FULL` (`2`)** | 每连接必设 | **锁定决策**：工业变电站/工控现场存在突然拉闸断电风险。在 `WAL + FULL` 下，每次写事务提交都会对 `-wal` 文件顺序 `fsync`，保证**任意单笔已向运维返回 HTTP 200 的配置修改/控制审计在硬件瞬间掉电后 100% 零丢失**；同时因 WAL 仅为顺序追加（且高频 ThingsBoard Checkpoint 已剥离主库），单次配置提交延迟仅 ~2–8 ms，相比旧 `DELETE + EXTRA`（每次 3–5 次随机+目录 fsync）性能提升数倍且介质磨损大幅下降 |
| `busy_timeout` | **`5000`**（5 秒） | 每连接必设 | 当后台 Checkpoint 或短时锁转换发生时由 SQLite 内部渐进退避等待，避免误报 `SQLITE_BUSY` |
| `foreign_keys` | **`ON` (`1`)** | 每连接必设 | 强制执行全部 21 张表的 `ON DELETE CASCADE` 与 `ON DELETE RESTRICT` 引用完整性（SQLite 默认关闭，必须在每条物理连接上显式开启并断言校验！） |
| `temp_store` | **`MEMORY` (`2`)** | 每连接必设 | 将排序、聚合、子查询产生的临时 B-Tree 留在内存而非写入 eMMC `/tmp`，既提速又减少边缘 Flash 写磨损 |
| `mmap_size` | **`0`**（显式禁用） | 每连接必设 | **工业嵌入式必守红线**：① 工业 SD/eMMC 发生底层 I/O 坏块时，`mmap` 访问会直接触发操作系统 `SIGBUS` 导致整个 Rust 网关进程瞬间崩溃（绕过所有 `Result` 错误处理）；② `mmap` 页缓存计入进程 RSS，易在 512 MiB 容器/cgroup 下诱发 Linux OOM Killer 误杀；③ 已有精确可控的 `cache_size`，无需 `mmap` |
| `cache_size` | **`-4000`** / **`-16000`** | 每连接必设 | 负值单位为 KiB。4 MiB / 16 MiB 足以将整棵 21 张核心配置表（通常 1–10 MiB）100% 常驻 SQLite 用户态页缓存，常规读取达到微秒级零磁盘 I/O |
| `wal_autocheckpoint` | **`1000`**（4 MiB） | 写连接设置 | 每累积 1,000 页（约 4 MiB）自动触发被动 Checkpoint 将 WAL 页回写主库，保证重启崩溃恢复时间恒定在毫秒级，且避免单次大回写造成 I/O 毛刺 |
| `journal_size_limit` | **`67108864`**（64 MiB） | 写连接设置 | 当偶发大批量导入导致 `-wal` 临时膨胀后，在下次 Checkpoint 完成后强制将 `-wal` 截断收缩回 <= 64 MiB，防止长期占死有限磁盘空间 |
| `max_page_count` | `65536` / `262144` / `524288` | 写连接设置 | 按 4 KiB 页大小计算，把主配置库物理上限严格锁死在 256 MiB / 1 GiB / 2 GiB，绝不允许配置库失控侵占操作系统的日志与根分区空间 |
| `optimize` | 初始化 **`0x10002`**；周期 & 停机 **`PRAGMA optimize`** | 写连接执行 | SQLite 3.46+ 官方最佳实践：建连时运行 `PRAGMA optimize = 0x10002` 为所有未分析表建立初始 `sqlite_stat1`；后台定时任务每 **6 小时**及优雅停机前运行 `PRAGMA optimize` 增量刷新陈旧统计信息，**从根本上消灭 7 处 `INDEXED BY` 的历史根源** |
| `wal_checkpoint(TRUNCATE)` | 仅优雅停机 `close()` | 写连接执行 | 网关正常退出前将残余 `-wal` 干净刷回 `.db` 并截断为 0 字节，确保离线拷贝单个 `.db` 文件即可获得完整一致快照 |

> **关于移除 `third-party/sqlx-sqlite` 后的单值体积防线**：原 fork 在驱动层植入了 `max_value_bytes`。回归 crates.io 上游 `sqlx-sqlite` 后，我们在 `after_connect` 中既不需要 fork，也不再逐字节追踪，而是直接通过双层标准防线实现同等安全边界：① 表 DDL `CHECK(length(CAST(col AS BLOB)) <= ...)` + Web Axum `DefaultBodyLimit` 入口拦截；② 所有列表查询强制 `limit.clamp(1, 200)` 硬上限，彻底杜绝无界 `SELECT` OOM。

### 2.3 重构连接池工厂、`SqliteWriter` 与根治 10 处漏用 `BEGIN IMMEDIATE`

#### 2.3.1 现网 10 处漏用 `BEGIN IMMEDIATE` 与 3 处伪写锁 Hack 核销清册

现网虽然在 [`persistence/mod.rs#L42-L50`](../../../ng-gateway-repository/src/persistence/mod.rs#L42-L50) 定义了 `begin_writer`，但由于 `WriteCommand::execute` 仍把裸 `&DatabaseConnection` 暴露给每个业务实现，导致 **10 处写路径绕过 `begin_writer` 直接调用了默认 `DEFERRED` 模式的 `db.begin().await`**（[`app_ext.rs#L334`](../../../ng-gateway-repository/src/app_ext.rs#L334)、[`revocation.rs#L217`](../../../ng-gateway-repository/src/revocation.rs#L217)、[`control_operation/mod.rs#L604`](../../../ng-gateway-repository/src/control_operation/mod.rs#L604)、[`app/configuration.rs#L232,L288`](../../../ng-gateway-repository/src/app/configuration.rs#L232)、[`app/mod.rs#L120`](../../../ng-gateway-repository/src/app/mod.rs#L120)、[`app/queue_quota.rs#L445,L514`](../../../ng-gateway-repository/src/app/queue_quota.rs#L445)、[`persistence/resource_quota.rs#L361,L419`](../../../ng-gateway-repository/src/persistence/resource_quota.rs#L361)），并滋生了 3 处 `UPDATE ... SET x=x WHERE id=1` 伪写锁升级 hack（[`auth_identity.rs#L63`](../../../ng-gateway-repository/src/auth_identity.rs#L63)、[`control_operation/mod.rs#L606`](../../../ng-gateway-repository/src/control_operation/mod.rs#L606)、[`control_authority/configuration/mod.rs#L116`](../../../ng-gateway-repository/src/control_authority/configuration/mod.rs#L116)）。

**根治架构（用 Rust 类型系统在编译期消灭漏用）**：
1. 写连接池 `write_db: DatabaseConnection` **设为私有字段，绝不向外暴露**；
2. 暴露唯一写事务包装类型 **`WriteTx<'a>(&'a DatabaseTransaction)`**（内部只由 `SqliteWriter::write(...)` 经 `TransactionOptions { sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate), .. }` 唯一构造）；
3. 所有仓储的写方法签名一律强制接收 **`tx: &WriteTx<'_>`**（例如 `PointRepo::batch_create(tx: &WriteTx<'_>, ...)`），无法传入 `&DatabaseConnection`！
4. `SqliteWriter::write` 统一负责：`BEGIN IMMEDIATE` → 执行用户闭包 → 成功则 `commit()`，返回 `Err` 或发生 drop 自动 `rollback()`，彻底消除每个仓储里重复的 `begin/commit/rollback` 样板与伪写锁 hack，同时去掉现网 [`writer/mod.rs`](../../../ng-gateway-repository/src/writer/mod.rs#L1-L318) 中全部 `ByteBudget`/`AdmittedFuture`/`writer_identity` TEMP View 复杂度！

#### 2.3.2 标准无 Fork 连接池与 `SqliteWriter` 工程代码实现

```rust
// ng-gateway-storage/src/sqlite/mod.rs
use crate::{error::StorageError, lock::InstallationLock, sqlite::pragma};
use sea_orm::{
    sqlx::{
        self,
        sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
        ConnectOptions,
    },
    DatabaseConnection, SqliteTransactionMode, SqlxSqliteConnector, TransactionOptions,
    TransactionTrait,
};
use std::{path::Path, sync::Arc, time::Duration};
use tokio::sync::Mutex;
use tracing::{info, warn, log::LevelFilter};

/// Hardware resource tier driving SQLite cache, reader concurrency and disk guardrails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HardwareProfile {
    /// <= 512 MiB RAM, 1-2 core ARM industrial box.
    Constrained,
    /// 2-4 GiB RAM, 4 core gateway (default).
    Standard,
    /// 8+ GiB RAM, 8+ core edge server.
    High,
}

impl HardwareProfile {
    pub const fn max_readers(self) -> u32 {
        match self {
            Self::Constrained => 2,
            Self::Standard => 4,
            Self::High => 8,
        }
    }

    pub const fn cache_size_kib(self) -> i32 {
        match self {
            Self::Constrained => -4_000,  // 4 MiB per connection
            Self::Standard => -16_000,    // 16 MiB per connection
            Self::High => -16_000,        // 16 MiB per connection
        }
    }

    pub const fn max_page_count(self) -> u64 {
        match self {
            Self::Constrained => 65_536,  // 256 MiB @ 4 KiB page
            Self::Standard => 262_144,    // 1 GiB @ 4 KiB page
            Self::High => 524_288,        // 2 GiB @ 4 KiB page
        }
    }

    pub const fn statement_cache_capacity(self) -> usize {
        match self {
            Self::Constrained => 128,
            Self::Standard => 256,
            Self::High => 512,
        }
    }
}

/// Owned write transaction witness; can ONLY be constructed via `BEGIN IMMEDIATE`.
pub struct WriteTx<'a> {
    inner: &'a sea_orm::DatabaseTransaction,
}

impl<'a> WriteTx<'a> {
    /// Access the underlying SeaORM transaction for typed Entity/Query operations.
    #[inline]
    pub fn conn(&self) -> &'a sea_orm::DatabaseTransaction {
        self.inner
    }
}

/// Dual-pool SQLite engine: 1 persistent immediate-writer + N persistent WAL readers.
pub struct SqliteEngine {
    /// Private single-connection write pool; never exposed directly to callers.
    writer_db: DatabaseConnection,
    /// Process-level serialization mutex ensures deterministic FIFO ordering on write pool.
    write_gate: Mutex<()>,
    /// Multi-connection read-only pool for lock-free concurrent WAL reads.
    reader_db: DatabaseConnection,
    /// OS-level exclusive lock held until pools close and WAL checkpoints complete.
    lock: Arc<InstallationLock>,
}

impl SqliteEngine {
    /// Acquire exclusive OS lock, open WAL+FULL pools, verify PRAGMAs and run initial optimize.
    pub async fn open(path: &Path, profile: HardwareProfile) -> Result<Self, StorageError> {
        let lock = Arc::new(InstallationLock::acquire(path)?);
        let busy_timeout = Duration::from_millis(5_000);

        let build_opts = |read_only: bool| {
            let mut opts = SqliteConnectOptions::new()
                .filename(&lock.path)
                .create_if_missing(!read_only)
                .read_only(read_only)
                .journal_mode(SqliteJournalMode::Wal)
                .synchronous(SqliteSynchronous::Full)
                .foreign_keys(true)
                .busy_timeout(busy_timeout)
                .pragma("temp_store", "MEMORY")
                .pragma("mmap_size", "0")
                .pragma("cache_size", profile.cache_size_kib().to_string())
                .statement_cache_capacity(profile.statement_cache_capacity());
            if !read_only {
                opts = opts
                    .pragma("wal_autocheckpoint", "1000")
                    .pragma("journal_size_limit", "67108864")
                    .pragma("max_page_count", profile.max_page_count().to_string());
            }
            if cfg!(debug_assertions) {
                opts.log_statements(LevelFilter::Debug)
            } else {
                opts.disable_statement_logging()
            }
        };

        // 1) Persistent 1-connection write pool (max_lifetime=None, idle_timeout=None)
        let write_pool = SqlitePoolOptions::new()
            .min_connections(1)
            .max_connections(1)
            .acquire_timeout(busy_timeout)
            .idle_timeout(None)
            .max_lifetime(None)
            .after_connect(|conn, _| {
                Box::pin(async move { pragma::verify_connection(conn, false).await })
            })
            .connect_with(build_opts(false))
            .await
            .map_err(StorageError::connect)?;

        // 2) Persistent N-connection read-only pool (lock-free WAL concurrent readers)
        let read_pool = SqlitePoolOptions::new()
            .min_connections(1)
            .max_connections(profile.max_readers())
            .acquire_timeout(busy_timeout)
            .idle_timeout(None)
            .max_lifetime(None)
            .after_connect(|conn, _| {
                Box::pin(async move { pragma::verify_connection(conn, true).await })
            })
            .connect_with(build_opts(true))
            .await
            .map_err(StorageError::connect)?;

        let writer_db = SqlxSqliteConnector::from_sqlx_sqlite_pool(write_pool);
        let reader_db = SqlxSqliteConnector::from_sqlx_sqlite_pool(read_pool);

        // Run lightweight SQLite 3.46+ startup planner statistics warm-up.
        pragma::optimize_on_open(&writer_db).await?;
        info!(path = %lock.path.display(), ?profile, "SQLite WAL+FULL dual-pool engine opened");

        Ok(Self {
            writer_db,
            write_gate: Mutex::new(()),
            reader_db,
            lock,
        })
    }

    /// Borrow the read-only pool for all concurrent read queries.
    #[inline]
    pub fn reader(&self) -> &DatabaseConnection {
        &self.reader_db
    }

    /// Execute an atomic write unit of work inside a mandatory `BEGIN IMMEDIATE` transaction.
    /// Guarantees compile-time prevention of `DEFERRED` write-upgrade deadlocks.
    pub async fn write<T, E, F>(&self, op: F) -> Result<T, E>
    where
        E: From<StorageError>,
        F: for<'tx> AsyncFnOnce(&WriteTx<'tx>) -> Result<T, E>,
    {
        let _guard = self.write_gate.lock().await;
        let tx = self
            .writer_db
            .begin_with_options(TransactionOptions {
                sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
                ..TransactionOptions::default()
            })
            .await
            .map_err(StorageError::from)?;
        let write_tx = WriteTx { inner: &tx };
        match op(&write_tx).await {
            Ok(output) => {
                tx.commit().await.map_err(StorageError::from)?;
                Ok(output)
            }
            Err(err) => {
                if let Err(rb_err) = tx.rollback().await {
                    warn!(%rb_err, "SQLite write transaction rollback failed");
                }
                Err(err)
            }
        }
    }

    /// Periodic maintenance hook (recommended every 6 hours via tokio::time::interval).
    pub async fn run_periodic_optimize(&self) -> Result<(), StorageError> {
        let _guard = self.write_gate.lock().await;
        pragma::optimize_incremental(&self.writer_db).await
    }

    /// Graceful shutdown: run final `PRAGMA optimize`, truncate WAL, close pools, release OS lock.
    pub async fn close(self) -> Result<(), StorageError> {
        let _guard = self.write_gate.lock().await;
        let _ = pragma::optimize_incremental(&self.writer_db).await;
        self.reader_db.close().await.map_err(StorageError::from)?;
        let _ = pragma::checkpoint_truncate(&self.writer_db).await;
        self.writer_db.close().await.map_err(StorageError::from)?;
        self.lock.release()?;
        Ok(())
    }
}
```

---

## 3. `sea-orm-migration` 版本化迁移体系设计

### 3.1 彻底取代 `installation/mod.rs` + `EXPECTED_SCHEMA_HASH`

现网 [`ng-gateway-repository/src/persistence/installation/mod.rs#L27-L185`](../../../ng-gateway-repository/src/persistence/installation/mod.rs#L27-L185) 对 `sqlite_schema` 全部对象做 SHA-256 并与编译期硬编码常量 `EXPECTED_SCHEMA_HASH` 比对，导致任何版本新增 1 列或 1 个索引都会直接拒绝启动并要求现场运维删库重装。同时 16 张老表走 `NGInitializer` 宏、57 张新表走手写字符串，割裂严重。

重构后彻底删除整个 `persistence/installation/` 目录（28 个文件、2,594 行代码）以及原 `ng-gateway-macros` 中的数据库建表宏 `SeedableInitializer` / `UnseedableInitializer`（注：独立 proc-macro Crate `ng-gateway-macros` 保留用于驱动元数据派生 `#[derive(DriverMetadata)]` / `#[derive(ConfigSchema)]`，对应 12 核心 Crate / 32 首方 Crate 拓扑），全面接入官方 **`sea-orm-migration = "2.0.4"`**：

```rust
// ng-gateway-storage/src/migration/mod.rs
pub use sea_orm_migration::prelude::*;

mod m20260101_000001_initial_schema;
mod m20260101_000002_seed_defaults;
mod m20260101_000003_retire_quota_menu;

/// Single authoritative schema migrator for `ng-gateway`.
pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20260101_000001_initial_schema::Migration),
            Box::new(m20260101_000002_seed_defaults::Migration),
            Box::new(m20260101_000003_retire_quota_menu::Migration),
        ]
    }
}

/// Startup bootstrap sequence executed on the exclusive writer connection after `InstallationLock`.
pub async fn migrate_and_verify(engine: &crate::sqlite::SqliteEngine) -> Result<(), crate::error::StorageError> {
    // 1) Fast startup structural health check (O(1) page scan) before applying DDL.
    crate::sqlite::pragma::quick_check(engine.writer_for_migration()).await?;
    // 2) Apply all pending versioned migrations atomically via `seaql_migrations`.
    Migrator::up(engine.writer_for_migration(), None)
        .await
        .map_err(crate::error::StorageError::migration)?;
    // 3) Verify zero foreign-key violations post-migration.
    crate::sqlite::pragma::foreign_key_check(engine.writer_for_migration()).await?;
    Ok(())
}
```

### 3.2 基线迁移 `m20260101_000001_initial_schema` 编写范式

基线迁移采用 **SeaQuery 1.0 强类型 DDL API**（原仓 `sea-query = "1.0.2"` 已原生支持 `Index::create().and_where(...)` 部分索引、`ColumnDef::check(...)` 与 `.extra("STRICT")` 表尾选项），仅对 2 个安全底线触发器使用最小化静态 DDL 常量：

```rust
// ng-gateway-storage/src/migration/m20260101_000001_initial_schema.rs (典型片段示例)
use sea_orm_migration::{prelude::*, schema::*};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // 1) 示例：device 表（STRICT + 外键 CASCADE + 覆盖索引，零手写 CREATE TABLE）
        manager
            .create_table(
                Table::create()
                    .table(Device::Table)
                    .col(pk_auto(Device::Id))
                    .col(integer(Device::ChannelId))
                    .col(string_len(Device::DeviceName, 128))
                    .col(string_len(Device::DeviceType, 64))
                    .col(integer(Device::Status).default(0).check(Expr::col(Device::Status).is_in([0, 1])))
                    .col(text_null(Device::DriverConfig).check(
                        Expr::col(Device::DriverConfig).is_null()
                            .or(Expr::cust("json_valid(driver_config)")),
                    ))
                    .col(big_integer(Device::CreatedAtMs).check(Expr::col(Device::CreatedAtMs).gt(0)))
                    .col(big_integer(Device::UpdatedAtMs).check(
                        Expr::col(Device::UpdatedAtMs).gte(Expr::col(Device::CreatedAtMs)),
                    ))
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk_device_channel")
                            .from(Device::Table, Device::ChannelId)
                            .to(Channel::Table, Channel::Id)
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .extra("STRICT")
                    .to_owned(),
            )
            .await?;

        manager
            .create_index(
                Index::create()
                    .name("ux_device_channel_name")
                    .table(Device::Table)
                    .col(Device::ChannelId)
                    .col(Device::DeviceName)
                    .unique()
                    .to_owned(),
            )
            .await?;

        // 覆盖索引：直接消除原 app_sub/read.rs 中 2 处 INDEXED BY！
        manager
            .create_index(
                Index::create()
                    .name("ix_device_channel_id_cover")
                    .table(Device::Table)
                    .col(Device::ChannelId)
                    .col(Device::Id)
                    .col(Device::DeviceName)
                    .col(Device::Status)
                    .to_owned(),
            )
            .await?;

        // 2) 示例：SeaQuery 1.0 原生部分索引（WHERE 谓词，无需手写 CREATE INDEX SQL！）
        manager
            .create_index(
                Index::create()
                    .name("ix_control_audit_unresolved")
                    .table(ControlAudit::Table)
                    .col((ControlAudit::Id, IndexOrder::Desc))
                    .and_where(Expr::col(ControlAudit::State).is_in(["pending", "dispatched"]))
                    .to_owned(),
            )
            .await?;

        // 3) 仅有的 2 个轻量保护触发器（其余 142 个旧触发器彻底废除）
        let db = manager.get_connection();
        db.execute_unprepared(TRG_INSTALLED_RUN_SINGLETON).await?;
        db.execute_unprepared(TRG_CONTROL_AUDIT_NO_DELETE_ACTIVE).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // 按外键依赖逆序安全销毁全部 21 张表
        for table in [
            Alias::new("config_snapshot"),
            Alias::new("control_audit"),
            Alias::new("app_ext"),
            Alias::new("app_sub"),
            Alias::new("app"),
            Alias::new("iec61850_channel_binding"),
            Alias::new("action"),
            Alias::new("point"),
            Alias::new("device"),
            Alias::new("channel"),
            Alias::new("plugin"),
            Alias::new("driver"),
            Alias::new("installed_run"),
            Alias::new("certificate"),
            Alias::new("branding"),
            Alias::new("auth_session"),
            Alias::new("role_menu"),
            Alias::new("user_role"),
            Alias::new("menu"),
            Alias::new("role"),
            Alias::new("user"),
        ] {
            manager
                .drop_table(Table::drop().table(table).if_exists().to_owned())
                .await?;
        }
        Ok(())
    }
}
```

### 3.3 后续增量迁移编写铁律（SQLite 方言避坑规范）

1. **已合入主线的迁移文件绝对不可篡改**：任何列/索引/约束演进都必须新增 `mYYYYMMDD_HHMMSS_<snake_name>.rs` 文件并在 `Migrator::migrations()` 末尾注册。
2. **区分“在线轻变更”与“SQLite 12 步表重建”**：
   - 新增可空列或带常量默认值的非空列、重命名列、删无引用普通列、增删索引：直接使用 `manager.alter_table(...)` / `create_index(...)` / `drop_index(...)`（SQLite O(1) 元数据变更，安全走单事务）；
   - 修改列类型、增删 `CHECK` 或 `FOREIGN KEY` 约束：SQLite 不支持 `ALTER COLUMN`，必须在迁移中采用标准表重建范式（建 `*_new` 表 → `INSERT INTO *_new SELECT ...` → `DROP TABLE` → `ALTER TABLE *_new RENAME TO ...` → 重建索引 → `PRAGMA foreign_key_check`）。
3. **Seed 幂等纪律**：`m20260101_000002_seed_defaults` 使用 SeaORM `OnConflict::do_nothing()` 写入初始 `system_admin`（`bootstrap_required = 1`，强制首次登录设密）、内置 `SYSTEM_ADMIN` / `ENGINEER` / `VIEWER` 角色（`permissions_json` 完整写入对齐文档 04 的细粒度 `Vec<RoleGrant>` 权限集）、初始菜单树（不含已退役的旧配额菜单 `id: 20`）与 `branding(id=1)`，确保重复测试与冷启动 100% 幂等。
4. **存量库禁用旧配额菜单 `id: 20` 的幂等数据迁移（`m20260101_000003_retire_quota_menu`）**：
   - 原 [`tables/menu.rs#L418-L429`](../../../ng-gateway-repository/src/persistence/installation/tables/menu.rs#L418-L429) 在历史库中写入了 `id = 20`（`name = "资源配额"`, `path = "/maintenance/resource-quotas"`）。若现场从存量库直接升级，前端下线 `resource-quotas` 页面后侧边栏仍会渲染该废旧菜单导致点击 404！
   - `m20260101_000003_retire_quota_menu` 在迁移中幂等执行两步清理（全新空库下 0 行受影响，存量老库下精确禁用）：
     ```rust
     // 1) 幂等禁用旧配额菜单 id: 20（按 id=20 或 path='/maintenance/resource-quotas' 双重匹配）
     menu::Entity::update_many()
         .col_expr(menu::Column::Status, Expr::value(1))       // 1 = Disabled
         .col_expr(menu::Column::HideInMenu, Expr::value(1))   // 隐藏出侧边栏导航
         .filter(
             Condition::any()
                 .add(menu::COLUMN.id.eq(20))
                 .add(menu::COLUMN.path.eq("/maintenance/resource-quotas")),
         )
         .exec(db)
         .await?;
     // 2) 同步移除 role_menu 中对已禁用旧配额菜单 id=20 的陈旧授权绑定
     role_menu::Entity::delete_many()
         .filter(role_menu::COLUMN.menu_id.eq(20))
         .exec(db)
         .await?;
     ```
   - 配套的只读「系统健康与资源水位」页面作为独立新菜单项由种子迁移写入，彻底避免老现场升级后导航栏 404。

### 3.4 保留并强化 `InstallationLock` 文件锁机制

现网 [`ng-gateway-storage/src/installation.rs`](../../../ng-gateway-storage/src/installation.rs#L1-L189) 的进程级排他锁是全仓最优秀的基础设施之一，在 WAL 模式下**必须完整保留**（防止误启动两个 `ng-gateway` 守护进程同时竞争同一个 SQLite 文件与同一个 `data/state/` 目录）：
- **锁独立 inode**：锁定 `<db_name>.gateway-lock` 而非 `.db` 本身（规避 POSIX `fcntl` 同进程任意 fd 关闭连带释锁的著名陷阱）；
- **安全打开标志**：保留 `mode(0o600)` + `O_NOFOLLOW | O_NONBLOCK` + `metadata.is_file() && metadata.nlink() == 1` 校验，彻底防御符号链接/硬链接重定向攻击；
- **严格生命周期顺序**：`InstallationLock::acquire()`（进程启动最先执行）→ `SqliteEngine::open()` → `Migrator::up()` → 业务运行 → 优雅停机 `reader_db.close()` → `PRAGMA wal_checkpoint(TRUNCATE)` → `writer_db.close()` → `InstallationLock::release()`（最后释放）。

---

## 4. SeaORM 2.0 最佳实践代码设计模板（彻底消灭 6,270 行 SQLx 旁路读与手写 SQL）

### 4.1 删除 2 个本地 Fork 并回归 crates.io 上游 `sea-orm 2.0.x`

废除驱动级逐字节 `ByteBudget`/`DataLease` 后，[`Cargo.toml#L80-L132`](../../../Cargo.toml#L80-L132) 中两个重量级数据库本地 Fork 失去全部存在理由，立即执行彻底移除：

1. **删除目录**：`rm -rf third-party/sea-orm third-party/sqlx-sqlite`；
2. **清理根 `Cargo.toml`**：
   - 从 `[workspace] exclude` 中移除 `"third-party/sea-orm"` 与 `"third-party/sqlx-sqlite"`；
   - 从 `[patch.crates-io]` 中删除 `sea-orm = { path = "./third-party/sea-orm" }` 与 `sqlx-sqlite = { path = "./third-party/sqlx-sqlite" }`；
   - 在 `[workspace.dependencies]` 中统一钉死上游版本并补充 `sea-orm-migration`：
     ```toml
     [workspace.dependencies.sea-orm]
     version = "2.0.4"
     default-features = false
     features = [
       "macros",
       "runtime-tokio",
       "sqlx-sqlite",
       "with-json",
       "with-uuid",
       "sqlite-use-returning-for-3_35",
     ]

     [workspace.dependencies.sea-orm-migration]
     version = "2.0.4"
     default-features = false
     features = ["runtime-tokio-rustls", "sqlx-sqlite"]

     [workspace.dependencies.sea-query]
     version = "1.0.2"
     default-features = false
     features = ["derive", "backend-sqlite", "itoa"]
     ```
3. **直通 `ng-gateway-types` 强类型 ID（零包装层、零裸 `i32` 串位）**：
   - 在基础类型 Crate `ng-gateway-types` 中开放可选 Cargo feature `sea-orm`（默认关闭，确保 `ng-gateway-sdk` 与协议库对数据库零感知；仅 `ng-gateway-storage` 启用 `ng-gateway-types = { path = "../ng-gateway-types", features = ["sea-orm"] }`）；
   - 通过单一声明宏为全部持久实体 ID（`UserId`, `RoleId`, `MenuId`, `DriverId`, `PluginId`, `ChannelId`, `DeviceId`, `PointId`, `ActionId`, `AppId`, `CertificateId`, `BindingId`, `SnapshotId`, `ControlAuditId`）以及 UUID 标识（`OperationId`, `SessionId`）派生 `sea_orm::DeriveValueType`，实现 Entity 字段直接声明为强类型 ID：

```rust
// ng-gateway-types/src/identity.rs
macro_rules! define_i32_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
        #[cfg_attr(feature = "sea-orm", derive(sea_orm::DeriveValueType))]
        #[cfg_attr(feature = "sea-orm", sea_orm(value_type = "i32", column_type = "Integer"))]
        #[serde(transparent)]
        #[repr(transparent)]
        pub struct $name(i32);

        impl $name {
            pub const fn new(raw: i32) -> Option<Self> {
                if raw > 0 { Some(Self(raw)) } else { None }
            }
            pub const fn get(self) -> i32 { self.0 }
        }

        impl TryFrom<i32> for $name {
            type Error = InvalidIdError;
            fn try_from(raw: i32) -> Result<Self, Self::Error> {
                Self::new(raw).ok_or(InvalidIdError)
            }
        }

        impl From<$name> for i32 {
            fn from(id: $name) -> Self { id.0 }
        }
    };
}

define_i32_id!(/// Primary key for `channel`.
    ChannelId);
define_i32_id!(/// Primary key for `device`.
    DeviceId);
define_i32_id!(/// Primary key for `point`.
    PointId);
define_i32_id!(/// Primary key for `action`.
    ActionId);
define_i32_id!(/// Primary key for `app`.
    AppId);
define_i32_id!(/// Primary key for `user`.
    UserId);
define_i32_id!(/// Primary key for `role`.
    RoleId);
```

### 4.2 SeaORM 2.0 现代核心范式标准模板

全仓 21 张表的 Entity 全部统一遵循以下 **5 条 SeaORM 2.0 铁律**：
1. **强制使用 `#[sea_orm::model]` Dense Entity 宏**：替代老旧 SeaORM 1.x 的手写 `enum Relation` + `impl Related`，在字段上直接声明 `#[sea_orm(has_many)]` / `#[sea_orm(has_one)]` / `#[sea_orm(belongs_to, from = "...", to = "...")]` / `#[sea_orm(has_many, via = "user_role")]`，自动生成 `COLUMN` 强类型列模块、`ModelEx` 与 `Entity::load().with(...)` 预加载能力；
2. **所有过滤条件使用强类型 `entity::COLUMN.<field>`**：禁止在编译期无类型约束的旧式 `Column::X.eq(...)`（例如 `StringColumn` 专属 `.contains()`、`NumericColumn` 专属 `.gt()`，传错类型直接编译报错）；
3. **用 `ActiveModelBehavior::before_save` 统一自动更新 `updated_at_ms`**：彻底替代现网 7 个 `trg_*_updated_at` 触发器（且避免触发器二次 `UPDATE` 写放大）；
4. **读列表/联表投影 100% 使用 `DerivePartialModel`（含 `#[sea_orm(nested)]`）**：精准生成 `SELECT col1, col2, ...`，既杜绝 `SELECT *` 拉取大 JSON/BLOB，又 100% 淘汰全部 62 个临时 `FromQueryResult` 结构体；
5. **大批量列表使用 `cursor_by(...)` 键集分页，大批量写入使用分片 `insert_many` + `on_conflict`**。

```rust
// ng-gateway-storage/src/entity/channel.rs — SeaORM 2.0 Dense Entity 标准模板
use ng_gateway_types::{
    enums::{CollectionType, ReportType, Status},
    id::{ChannelId, ChannelUid, DriverId},
};
use sea_orm::{entity::prelude::*, ActiveValue::Set};
use serde_json::Value;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "channel")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: ChannelId,
    pub uid: ChannelUid,
    pub driver_id: DriverId,
    pub name: String,
    pub collection_type: CollectionType,
    pub period_ms: Option<i64>,
    pub report_type: ReportType,
    pub status: Status,
    pub revision: i64,
    pub plugin_isolation_mode: String,
    pub dedicated_forward_shard: bool,
    pub connection_policy: Value,
    pub driver_config: Value,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,

    // SeaORM 2.0 内联关联声明：自动生成 Relation / Related / Entity::load().with(...)
    #[sea_orm(belongs_to, from = "driver_id", to = "id")]
    pub driver: HasOne<super::driver::Entity>,
    #[sea_orm(has_many)]
    pub devices: HasMany<super::device::Entity>,
    #[sea_orm(has_many)]
    pub iec61850_bindings: HasMany<super::iec61850_channel_binding::Entity>,
}

#[async_trait::async_trait]
impl ActiveModelBehavior for ActiveModel {
    /// Automatically stamp `created_at_ms` / `updated_at_ms` without SQLite recursive triggers.
    async fn before_save<C>(mut self, _db: &C, insert: bool) -> Result<Self, DbErr>
    where
        C: ConnectionTrait,
    {
        let now_ms = crate::util::unix_now_ms();
        if insert && self.created_at_ms.is_not_set() {
            self.created_at_ms = Set(now_ms);
        }
        self.updated_at_ms = Set(now_ms);
        Ok(self)
    }
}
```

---

### 4.3 五大核心代表场景 Before vs After 完整 Rust 代码对照

#### 场景 1：`point` 多条件筛选与游标/页码分页（消灭 630 行 [`point/read.rs`](../../../ng-gateway-repository/src/point/read.rs#L39-L630) SQLx 旁路）

**Before（现网代码，630 行模板代码在 13 个实体间重复 6,270 行）**：
```rust
// ❌ Before: ng-gateway-repository/src/point/read.rs (节选)
const SELECT: &str = "SELECT id,device_id,name,key,type,data_type,access_mode,unit,min_value,max_value,transform_data_type,transform_scale,transform_offset,transform_negate,driver_config FROM point";
// 180 行手工 PointPrefix / PointRow 解码顺序对齐 + 手工 format! 拼接 WHERE/ORDER BY
let sql = format!("{SELECT}{where_clause} ORDER BY id LIMIT ? OFFSET ?");
let mut arguments = SqliteArguments::default();
arguments.retain_data(&owner).map_err(|_| ReadError::Capacity)?; // 依赖魔改 third-party/sqlx-sqlite
let mut conn = db.get_sqlite_connection_pool().acquire().await?; // 穿透 SeaORM
let rows = sqlx::query_with(sqlx::AssertSqlSafe(sql), arguments) // 绕过 SQLx 静态安全检查
    .fetch_all(&mut *conn).await?;
```

**After（SeaORM 2.0 最佳实践，~55 行，100% 编译期校验表/列/类型）**：
```rust
// ✅ After: ng-gateway-storage/src/repo/southward.rs
use crate::entity::point::{self, Entity as PointEntity, StoredBound};
use crate::error::StorageError;
use ng_gateway_types::{
    enums::{AccessMode, DataPointType, DataType},
    identity::{DeviceId, PointId},
};
use sea_orm::{
    ColumnTrait, Condition, DatabaseConnection, DerivePartialModel, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect,
};
use serde_json::Value;

/// Compile-time verified projection for point listing; never triggers `SELECT *`.
#[derive(Debug, DerivePartialModel)]
#[sea_orm(entity = "PointEntity")]
pub struct PointSummary {
    pub id: PointId,
    pub device_id: DeviceId,
    pub name: String,
    pub key: String,
    pub point_type: DataPointType,
    pub data_type: DataType,
    pub access_mode: AccessMode,
    pub unit: Option<String>,
    pub min_value: Option<StoredBound>,
    pub max_value: Option<StoredBound>,
    pub driver_config: Value,
}

/// Filtered offset pagination for management UI (hard-capped page size <= 200).
pub async fn page_points(
    reader: &DatabaseConnection,
    query: &PointPageFilter,
) -> Result<(u64, Vec<PointSummary>), StorageError> {
    let mut cond = Condition::all();
    if let Some(device_id) = query.device_id {
        cond = cond.add(point::COLUMN.device_id.eq(device_id));
    }
    if let Some(access_mode) = query.access_mode {
        cond = cond.add(point::COLUMN.access_mode.eq(access_mode));
    }
    if let Some(name) = query.name_contains.as_deref().filter(|s| !s.is_empty()) {
        cond = cond.add(point::COLUMN.name.contains(name));
    }
    if let Some(key) = query.exact_key.as_deref() {
        cond = cond.add(point::COLUMN.key.eq(key));
    }

    let page_size = u64::from(query.page_size.clamp(1, 200));
    let paginator = PointEntity::find()
        .filter(cond)
        .order_by_asc(point::COLUMN.id)
        .into_partial_model::<PointSummary>()
        .paginate(reader, page_size);

    let total = paginator.num_items().await?;
    let items = paginator
        .fetch_page(u64::from(query.page.saturating_sub(1)))
        .await?;
    Ok((total, items))
}

/// O(log N) keyset cursor traversal for large point tables (zero OFFSET drift).
pub async fn list_device_points_cursor(
    reader: &DatabaseConnection,
    device_id: DeviceId,
    after_id: Option<PointId>,
    limit: u64,
) -> Result<Vec<PointSummary>, StorageError> {
    let mut cursor = PointEntity::find()
        .filter(point::COLUMN.device_id.eq(device_id))
        .into_partial_model::<PointSummary>()
        .cursor_by(point::Column::Id);
    if let Some(last) = after_id {
        cursor.after(last);
    }
    Ok(cursor.first(limit.clamp(1, 200)).all(reader).await?)
}
```

---

#### 场景 2：用户角色批量更新与 Eager Loading（消灭 [`auth_identity.rs#L160-L208`](../../../ng-gateway-repository/src/auth_identity.rs#L160-L208) N+1 查询与循环单插）

**Before（现网代码：三重反模式）**：
```rust
// ❌ Before: ng-gateway-repository/src/auth_identity.rs#L160-L189
for id in &role_ids {
    let role = RoleEntity::find_by_id(*id).one(transaction).await?...; // ❌ N+1 查询!
    if role.status != Status::Enabled { return Err(AuthError::InvalidRequest); }
}
transaction.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
    "DELETE FROM relation WHERE from_type='USER' AND from_id=? AND to_type='ROLE' AND type='contains'",
    [user_id.into()])).await?; // ❌ 硬编码多态表与魔法字符串!
for id in role_ids {
    transaction.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
        "INSERT INTO relation(from_id,from_type,to_id,to_type,type) VALUES(?,'USER',?,'ROLE','contains')",
        [user_id.into(), id.into()])).await?; // ❌ 循环内逐条手写 INSERT!
}
```

**After（SeaORM 2.0 最佳实践：1 次批量校验 + 1 次 `delete_many` + 1 次 `insert_many` + `Entity::load().with(...)` 预加载）**：
```rust
// ✅ After: ng-gateway-storage/src/repo/auth.rs
use crate::entity::{installed_run, role, user, user_role};
use crate::error::StorageError;
use crate::sqlite::WriteTx;
use ng_gateway_types::{enums::Status, identity::{RoleId, UserId}};
use sea_orm::{
    ActiveValue::Set, ColumnTrait, DatabaseConnection, EntityLoaderTrait, EntityTrait,
    PaginatorTrait, QueryFilter,
};
use std::collections::BTreeSet;

/// Atomically replace a user's roles inside a mandatory `BEGIN IMMEDIATE` WriteTx.
pub async fn set_user_roles(
    tx: &WriteTx<'_>,
    user_id: UserId,
    role_ids: Vec<RoleId>,
) -> Result<(), StorageError> {
    let db = tx.conn();
    let unique_ids: Vec<RoleId> = role_ids.into_iter().collect::<BTreeSet<_>>().into_iter().collect();

    // 1) 单次 SQL 批量校验全部角色存在且启用（彻底消灭 N+1）
    if !unique_ids.is_empty() {
        let enabled_count = role::Entity::find()
            .filter(role::COLUMN.id.is_in(unique_ids.clone()))
            .filter(role::COLUMN.status.eq(Status::Enabled))
            .count(db)
            .await?;
        if enabled_count != unique_ids.len() as u64 {
            return Err(StorageError::InvalidReference("one or more roles are missing or disabled"));
        }
    }

    // 2) 强类型批量清理 user_role
    user_role::Entity::delete_many()
        .filter(user_role::COLUMN.user_id.eq(user_id))
        .exec(db)
        .await?;

    // 3) 单条批量 insert_many（无循环单插，SeaORM 2.0 原生支持）
    if !unique_ids.is_empty() {
        let rows = unique_ids.into_iter().map(|role_id| user_role::ActiveModel {
            user_id: Set(user_id),
            role_id: Set(role_id),
        });
        user_role::Entity::insert_many(rows)
            .exec_without_returning(db)
            .await?;
    }

    // 4) 显式递增 policy_revision（取代 9 个 auth_policy_* SQLite 触发器！）
    installed_run::Entity::update_many()
        .col_expr(
            installed_run::Column::PolicyRevision,
            sea_orm::sea_query::Expr::col(installed_run::Column::PolicyRevision).add(1),
        )
        .filter(installed_run::COLUMN.slot.eq(0))
        .exec(db)
        .await?;

    Ok(())
}

/// SeaORM 2.0 `Entity::load().with(...)` Eager Loading: 一次加载用户及其全部角色（零 N+1）
pub async fn load_users_with_roles(
    reader: &DatabaseConnection,
    user_ids: Vec<UserId>,
) -> Result<Vec<user::ModelEx>, StorageError> {
    if user_ids.is_empty() {
        return Ok(Vec::new());
    }
    Ok(user::Entity::load()
        .filter(user::COLUMN.id.is_in(user_ids))
        .with(role::Entity) // 通过 user_role 自动批量 IN 预加载
        .all(reader)
        .await?)
}
```

---

#### 场景 3：活跃会话多表鉴权查询（消灭 [`persistence/auth_session.rs#L39`](../../../ng-gateway-repository/src/persistence/auth_session.rs#L39) 四表手写 `SESSION_QUERY`）

**Before（现网代码）**：
```rust
// ❌ Before: ng-gateway-repository/src/persistence/auth_session.rs#L39 & L169-L185
pub(super) const SESSION_QUERY: &str = "SELECT s.session_id,s.user_id,s.credential_generation,s.created_at,s.expires_at,u.username,a.bootstrap_required,p.revision AS policy_revision FROM auth_session s JOIN user u ON u.id=s.user_id JOIN auth_user_state a ON a.user_id=u.id JOIN auth_policy_state p ON p.id=1 WHERE s.revoked_at IS NULL AND u.status=0 AND s.credential_generation=a.generation";
// 再手工拼接 " AND s.session_id=?" + query_one_raw + 8 次 row.try_get("", "...")
```

**After（SeaORM 2.0 最佳实践：表合并消掉 2 次冗余 JOIN + 嵌套 `DerivePartialModel` 零字符串列名）**：
```rust
// ✅ After: ng-gateway-storage/src/repo/auth.rs
use crate::entity::{auth_session, user};
use crate::error::StorageError;
use ng_gateway_types::{enums::Status, identity::{SessionId, UserId}};
use sea_orm::{
    sea_query::Expr, ColumnTrait, DatabaseConnection, DerivePartialModel, EntityTrait,
    QueryFilter, QuerySelect,
};

#[derive(Debug, DerivePartialModel)]
#[sea_orm(entity = "auth_session::Entity")]
pub struct ActiveSessionProjection {
    pub session_id: SessionId,
    pub user_id: UserId,
    pub credential_generation: i64,
    pub created_at_ms: i64,
    pub expires_at_ms: i64,
    #[sea_orm(nested)]
    pub user: SessionUserSlice,
}

#[derive(Debug, DerivePartialModel)]
#[sea_orm(entity = "user::Entity")]
pub struct SessionUserSlice {
    pub username: String,
    pub bootstrap_required: bool,
}

/// Type-safe active session validation: zero raw SQL, zero string column names.
pub async fn find_active_session(
    reader: &DatabaseConnection,
    session_id: SessionId,
    now_ms: i64,
) -> Result<Option<ActiveSessionProjection>, StorageError> {
    let row = auth_session::Entity::find()
        .inner_join(user::Entity)
        .filter(auth_session::COLUMN.session_id.eq(session_id))
        .filter(auth_session::COLUMN.revoked_at_ms.is_null())
        .filter(auth_session::COLUMN.expires_at_ms.gt(now_ms))
        .filter(user::COLUMN.status.eq(Status::Enabled))
        // 编译期校验跨表等值谓词：session.credential_generation == user.credential_generation
        .filter(
            Expr::col((auth_session::Entity, auth_session::Column::CredentialGeneration))
                .equals((user::Entity, user::Column::CredentialGeneration)),
        )
        .into_partial_model::<ActiveSessionProjection>()
        .one(reader)
        .await?;
    Ok(row)
}
```

---

#### 场景 4：设备目录键集游标分页 + `app_sub` 幂等 Upsert + `app_ext` 投影（消灭 [`app_sub/read.rs#L418`](../../../ng-gateway-repository/src/app_sub/read.rs#L418) `INDEXED BY`、[`app_sub/write.rs#L222`](../../../ng-gateway-repository/src/app_sub/write.rs#L222) 与 [`app_ext.rs#L279`](../../../ng-gateway-repository/src/app_ext.rs#L279)）

**Before（现网代码）**：
```rust
// ❌ Before 1: app_sub/read.rs#L418 — 硬编码 INDEXED BY + 两次 SQLx 往返测长度
"SELECT id,CASE WHEN id<=? THEN device_name END FROM device INDEXED BY idx_device_channel_id WHERE channel_id=? AND id>? ORDER BY id LIMIT ?"
// ❌ Before 2: app_sub/write.rs#L222 — 手写 INSERT ... SELECT WHERE NOT EXISTS
"INSERT INTO app_sub(app_id,all_devices,device_ids,priority) SELECT ?,?,?,? WHERE NOT EXISTS (SELECT 1 FROM app_sub WHERE app_id=?)"
// ❌ Before 3: app_ext.rs#L279 — 构完 SeaORM 查询又 .build() 退回 query_all_raw()!
let statement = AppExt::find().select_only()...build(DatabaseBackend::Sqlite);
let rows = db.query_all_raw(statement).await?;
```

**After（SeaORM 2.0 最佳实践：覆盖索引自动走 `COVERING INDEX` + `OnConflict` + `into_tuple()`）**：
```rust
// ✅ After: ng-gateway-storage/src/repo/northward.rs
use crate::entity::{app_ext, app_sub, device};
use crate::error::StorageError;
use crate::sqlite::WriteTx;
use ng_gateway_types::identity::{AppId, ChannelId, DeviceId};
use sea_orm::{
    sea_query::OnConflict, ActiveValue::Set, ColumnTrait, DatabaseConnection,
    DerivePartialModel, EntityTrait, QueryFilter, QuerySelect,
};
use serde_json::Value;

#[derive(Debug, DerivePartialModel)]
#[sea_orm(entity = "device::Entity")]
pub struct DeviceDirectoryItem {
    pub id: DeviceId,
    pub device_name: String,
}

/// 1) 键集游标分页：SQLite 自动命中 `ix_device_channel_id_cover` 覆盖索引，零回表、零 INDEXED BY！
pub async fn list_channel_device_directory(
    reader: &DatabaseConnection,
    channel_id: ChannelId,
    after_id: Option<DeviceId>,
    limit: u64,
) -> Result<(Vec<DeviceDirectoryItem>, Option<DeviceId>), StorageError> {
    let page_limit = limit.clamp(1, 200);
    let mut cursor = device::Entity::find()
        .filter(device::COLUMN.channel_id.eq(channel_id))
        .into_partial_model::<DeviceDirectoryItem>()
        .cursor_by(device::Column::Id);
    if let Some(last) = after_id {
        cursor.after(last);
    }
    let mut rows = cursor.first(page_limit + 1).all(reader).await?;
    let next_cursor = if rows.len() > page_limit as usize {
        rows.pop();
        rows.last().map(|r| r.id)
    } else {
        None
    };
    Ok((rows, next_cursor))
}

/// 2) `app_sub` 幂等创建/更新：利用 `UNIQUE(app_id)` + SeaQuery `OnConflict` 消灭手写 WHERE NOT EXISTS
pub async fn upsert_app_subscription(
    tx: &WriteTx<'_>,
    app_id: AppId,
    all_devices: bool,
    device_ids: Vec<DeviceId>,
    priority: i32,
) -> Result<(), StorageError> {
    let now_ms = crate::util::unix_now_ms();
    let model = app_sub::ActiveModel {
        app_id: Set(app_id),
        all_devices: Set(all_devices),
        device_ids_json: Set(serde_json::to_value(device_ids)?),
        priority: Set(priority),
        updated_at_ms: Set(now_ms),
        ..Default::default()
    };
    app_sub::Entity::insert(model)
        .on_conflict(
            OnConflict::column(app_sub::Column::AppId)
                .update_columns([
                    app_sub::Column::AllDevices,
                    app_sub::Column::DeviceIdsJson,
                    app_sub::Column::Priority,
                    app_sub::Column::UpdatedAtMs,
                ])
                .to_owned(),
        )
        .exec_without_returning(tx.conn())
        .await?;
    Ok(())
}

/// 3) `app_ext` 极简字段投影：直接 `into_tuple()`，彻底删掉 `.build()` + `query_all_raw()`
pub async fn get_app_ext_keys(
    reader: &DatabaseConnection,
    app_id: AppId,
    keys: Vec<String>,
) -> Result<Vec<(String, Value, bool)>, StorageError> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    Ok(app_ext::Entity::find()
        .filter(app_ext::COLUMN.app_id.eq(app_id))
        .filter(app_ext::COLUMN.key.is_in(keys))
        .select_only()
        .column(app_ext::Column::Key)
        .column(app_ext::Column::ValueJson)
        .column(app_ext::Column::IsSecret)
        .into_tuple::<(String, Value, bool)>()
        .all(reader)
        .await?)
}
```

---

#### 场景 5：控制审计动态筛选游标分页 + 泛型安全分片批量写（消灭 [`control_operation/list/mod.rs`](../../../ng-gateway-repository/src/control_operation/list/mod.rs#L80-L163) `ListSql` + `INDEXED BY` 与手拼 `ValuesPage`）

**Before（现网代码）**：
- `control_operation/list/mod.rs`（582 行）：手拼 `ListSql`、硬写 `INDEXED BY control_discovery_unresolved`、包 `sqlx::AssertSqlSafe`、自造 300 行 `ListArguments` 与 `PageReceiving`；
- `commissioning/publication/commit/mod.rs#L421-L445`：手拼 `INSERT INTO ... VALUES (?,?,...),(?,?,...)`。

**After（SeaORM 2.0 最佳实践：`Condition::all()` + `cursor_by` + 通用 `batch_insert_chunks`）**：
```rust
// ✅ After 1: ng-gateway-storage/src/repo/control.rs — 动态多条件筛选 + 降序键集游标分页
use crate::entity::control_audit::{self, ControlAuditState, Entity as ControlAuditEntity};
use crate::error::StorageError;
use ng_gateway_types::identity::{ChannelId, ControlAuditId, DeviceId, OperationId};
use sea_orm::{
    ColumnTrait, Condition, DatabaseConnection, DerivePartialModel, EntityTrait, QueryFilter,
    QuerySelect,
};

#[derive(Debug, DerivePartialModel)]
#[sea_orm(entity = "ControlAuditEntity")]
pub struct ControlAuditSummary {
    pub id: ControlAuditId,
    pub operation_id: OperationId,
    pub principal: String,
    pub channel_id: ChannelId,
    pub device_id: DeviceId,
    pub state: ControlAuditState,
    pub created_at_ms: i64,
    pub finished_at_ms: Option<i64>,
}

pub async fn list_control_audits(
    reader: &DatabaseConnection,
    filter: &ControlAuditFilter,
) -> Result<(Vec<ControlAuditSummary>, Option<ControlAuditId>), StorageError> {
    let mut cond = Condition::all();
    if filter.unresolved_only {
        // 精确命中部分索引 `ix_control_audit_unresolved` (WHERE state IN ('pending','dispatched'))
        cond = cond.add(control_audit::COLUMN.state.is_in([
            ControlAuditState::Pending,
            ControlAuditState::Dispatched,
        ]));
    } else if let Some(state) = filter.state {
        cond = cond.add(control_audit::COLUMN.state.eq(state));
    }
    if let Some(principal) = filter.principal.as_deref() {
        cond = cond.add(control_audit::COLUMN.principal.eq(principal));
    }
    if let Some(channel_id) = filter.channel_id {
        cond = cond.add(control_audit::COLUMN.channel_id.eq(channel_id));
    }
    if let Some(device_id) = filter.device_id {
        cond = cond.add(control_audit::COLUMN.device_id.eq(device_id));
    }
    if let Some(from_ms) = filter.from_ms {
        cond = cond.add(control_audit::COLUMN.created_at_ms.gte(from_ms));
    }
    if let Some(until_ms) = filter.until_ms {
        cond = cond.add(control_audit::COLUMN.created_at_ms.lt(until_ms));
    }

    let limit = u64::from(filter.limit.clamp(1, 100));
    let mut cursor = ControlAuditEntity::find()
        .filter(cond)
        .into_partial_model::<ControlAuditSummary>()
        .cursor_by(control_audit::Column::Id);
    if let Some(before_id) = filter.before_id {
        cursor.before(before_id);
    }
    // 降序取 limit + 1 行（SeaORM `last()` 生成 ORDER BY id DESC LIMIT ?）
    let mut rows = cursor.last(limit + 1).all(reader).await?;
    rows.reverse(); // cursor.last() returns ascending order within window; restore newest-first
    let next_before = if rows.len() > limit as usize {
        rows.pop();
        rows.last().map(|r| r.id)
    } else {
        None
    };
    Ok((rows, next_before))
}

// ✅ After 2: ng-gateway-storage/src/repo/mod.rs — 全仓通用 SQLite 变量安全分片批量插入器
use crate::sqlite::WriteTx;
use sea_orm::{ActiveModelTrait, IntoActiveModel, Iterable};

/// Conservative SQLite bound-parameter ceiling (well below SQLite 3.32+ default 32,766).
const SAFE_SQLITE_BIND_BUDGET: usize = 900;

/// Chunked bulk insert for any SeaORM Entity, eliminating hand-rolled `VALUES (?,...)` strings.
pub async fn batch_insert_chunks<A>(
    tx: &WriteTx<'_>,
    mut models: Vec<A>,
) -> Result<(), StorageError>
where
    A: ActiveModelTrait + Send + 'static,
    <A::Entity as EntityTrait>::Model: IntoActiveModel<A>,
{
    if models.is_empty() {
        return Ok(());
    }
    let cols_per_row = <A::Entity as EntityTrait>::Column::iter().count().max(1);
    let chunk_size = (SAFE_SQLITE_BIND_BUDGET / cols_per_row).max(1);

    let mut drain = models.drain(..).peekable();
    while drain.peek().is_some() {
        let chunk: Vec<A> = drain.by_ref().take(chunk_size).collect();
        <A::Entity as EntityTrait>::insert_many(chunk)
            .exec_without_returning(tx.conn())
            .await?;
    }
    Ok(())
}
```

### 4.4 原生 SQL 极小合法白名单与 CI 静态红线门禁

经过上述 SeaORM 2.0 全面改造后，全仓生产代码的常规 CRUD、多表联表、条件过滤、游标分页、Upsert 与批量写入实现 **0 行手写业务 SQL**。明确划定全仓仅允许保留的 **2 类极小原生 SQL 白名单**：

| 白名单类别 | 允许存放的唯一物理位置 | 具体允许语句 | 禁止事项 |
| :--- | :--- | :--- | :--- |
| **1. SQLite 连接级 `PRAGMA` 与健康维护** | `ng-gateway-storage/src/sqlite/pragma.rs`（加 2 条迁移安全底线触发器位于 `m20260101_000001_initial_schema.rs`） | `PRAGMA journal_mode`、`PRAGMA synchronous`、`PRAGMA foreign_keys`、`PRAGMA quick_check(1)`、`SELECT 1 FROM pragma_foreign_key_check LIMIT 1`、`PRAGMA optimize = 0x10002`、`PRAGMA optimize`、`PRAGMA wal_checkpoint(TRUNCATE)` | 严禁任何业务参数拼接或 `AssertSqlSafe` |
| **2. 自动化测试查询计划回归断言** | 仅限 `#[cfg(test)]` 与 `ng-gateway-storage/tests/query_plan.rs` | `EXPLAIN QUERY PLAN <seaorm_built_sql>`（由 SeaORM `QueryTrait::build(Sqlite)` 导出 SQL 后注入） | 严禁进入生产编译产物 |

**CI 自动化静态红线（写入 `ng-gateway-xtask` 检查项）**：
- 扫描所有非测试生产源码 `**/src/**/*.rs`（白名单排除 `ng-gateway-storage/src/sqlite/pragma.rs` 与 `ng-gateway-storage/src/migration/`）：
  - 禁止出现：`execute_raw`、`query_one_raw`、`query_all_raw`、`stream_raw`、`execute_unprepared`、`raw_sql!`、`find_by_statement`、`AssertSqlSafe`、`get_sqlite_connection_pool`、`INDEXED BY`、`sqlx::query`；
  - 禁止在 `ng-gateway-storage/src/repo/` 任何文件调用 `.begin()`（强制只能通过 `SqliteEngine::write` 获得 `WriteTx<'_>`）；
  - 违反任意一条直接阻断 PR 合并。

---

## 5. ThingsBoard MQTT Checkpoint 独立状态层完整工程设计

### 5.1 业务分层、目录规范与 `flock` 独占锁

严格落实审计与锁定决策：**“低频身份配置留加密主库，高频易失传输态迁独立文件”**。

| ThingsBoard 状态项 | 存储位置 | 读写频率 | 备份/恢复归属 | 加密要求 |
| :--- | :--- | :--- | :--- | :--- |
| `mqtt_client_id`（首次自动生成的客户端标识） | 主配置 SQLite `app_ext` | 一次性（终生 1 次） | **随主配置库迁移备份** | 非敏感（`is_secret = 0`） |
| `provision_credentials`（动态注册换取的 Token/密码/证书） | 主配置 SQLite `app_ext` | 一次性（设备注册时） | **随主配置库迁移备份** | **AES-256-GCM 加密**（`is_secret = 1`） |
| `rumqttc::PersistedSession`（在途 QoS1/2 PUBLISH、PUBREL、pkid 与 Lane 映射） | 独立文件 `data/state/northward/thingsboard/app_<app_id>/mqtt_checkpoint.bin` | **极高频（每出站包 & 每批 PUBACK）** | **明确排除出主配置备份**，跨机/坏块自动自愈重建 | 运行态本地 0600 文件（不含静态登录密码） |

#### 自治目录布局与 `flock` 独占锁生命周期

宿主 `ng-gateway-core` 在初始化北向插件（无论进程内静态编译还是外部 gRPC-UDS 插件进程）时，通过 `NorthwardInitContext.state_dir` 注入该 App 专属且隔离的目录路径：

```text
<installation_root>/data/state/northward/thingsboard/
└── app_<app_id>/
    ├── .lock                                # flock 独占锁文件 (0600, O_NOFOLLOW)，进程退出由内核自动释放
    ├── mqtt_checkpoint.bin                  # 当前已原子提交的最新紧凑二进制快照 (0600)
    ├── mqtt_checkpoint.tmp.<seq>            # 仅写入瞬间存在的临时文件，启动时自动清理任何孤立残留
    └── mqtt_checkpoint.corrupt.<unix_ts>.bin # 仅损坏隔离时生成，严格最多保留最新 1 份防撑爆磁盘
```

- **独占锁规则**：`LocalCheckpointStore::open(state_dir)` 打开或创建 `.lock`（`mode(0o600)` + `O_NOFOLLOW`）并执行非阻塞 `File::try_lock()`。若返回 `WouldBlock` 说明上一个插件实例尚未完成优雅停机，宿主等待其退出后再启动新实例，100% 杜绝双实例并发覆写同一快照。
- **App 删除与孤儿回收**：管理员删除 App 时，主库事务提交后由核心管理器先停止插件释锁再 `tokio::fs::remove_dir_all(state_dir)`；网关每次启动完成数据库加载后，对 `data/state/northward/thingsboard/` 执行一次轻量孤儿扫描，自动清理对应 `app_id` 已不存在于 `app` 表的僵尸目录。

---

### 5.2 `mqtt_checkpoint.bin` 紧凑二进制帧格式（零 Base64、零 32 KiB 分块）

彻底废弃现网 [`protocol_store/mod.rs`](../../../ng-gateway-northward/thingsboard/src/protocol_store/mod.rs#L61-L176) 与 [`protocol_store/journal.rs`](../../../ng-gateway-northward/thingsboard/src/protocol_store/journal.rs#L25-L53) 中的 3 层膨胀封装（`PersistedSession` → Base64 +33% → JSON `Envelope` → 32 KiB 分块 + `pending`/`root` 5 段式事务），设计单一固定头 + 零拷贝原始载荷的紧凑二进制帧（全部整型采用 **Little-Endian** 字节序）：

```text
 0                   1                   2                   3
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                      Magic: "NGTBMQCK"                        |  [0..8]   8 B  固定魔数
|                                                               |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|         Version (u16 = 3)     |         Flags (u16)           |  [8..12]  4 B  格式版本=3; bit0=has_owner, bit1=has_outgoing
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                                                               |
|                  ScopeDigest (BLAKE3, 32 B)                   |  [12..44] 32 B 绑定 (broker/tls/credentials/client_id)
|                                                               |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                  OwnerUuid (16 B, 全 0 = None)                 |  [44..60] 16 B 实时进程会话归属 UUID
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|        LaneCount (u16)        |        Reserved (u16 = 0)     |  [60..64] 4 B  在途 Lane 记录条数 (<= 65535)
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                      PayloadLen (u32)                         |  [64..68] 4 B  原始 PersistedSession 字节数 (上限校验!)
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                    HeaderCrc32c (u32)                         |  [68..72] 4 B  [0..68] 头部 CRC32C 快速校验
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|    Lanes[0..LaneCount]: 每条 3 字节 (packet_id: u16 + reply: u8) |  [72 .. 72 + 3*N]
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                                                               |
|      Native `rumqttc::PersistedSession` 原始二进制字节流        |  零 Base64! 零 JSON! 零分块!
|                                                               |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                 FrameDigest (BLAKE3, 32 B)                    |  尾部 32 B 覆盖 [0 .. end-32] 全帧完整性校验
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
```

**格式工程亮点**：
1. **双重校验与 OOM 防御**：读取时先校验 72 字节头部 `Magic`、`Version == 3`、`HeaderCrc32c` 与 `PayloadLen <= max_checkpoint_bytes`（默认 4 MiB），再校验尾部全帧 `BLAKE3`（单核 ARM NEON/x86 AVX2 吞吐 >1 GB/s，校验 100 KiB 仅需 **~10 μs**），最后保留 [`layout.rs#L19-L66`](../../../ng-gateway-northward/thingsboard/src/protocol_store/layout.rs#L19-L66) 的 `DecodeLayout::inspect` 做反序列化前边界预检，杜绝坏字节诱发恶意 `Vec::with_capacity` OOM。
2. **文件体积骤降**：以常态 10 条 9 KiB 在途遥测为例：
   - 现网：91 KiB 原始二进制 → 122 KiB Base64+JSON → 切 4 个 32 KiB 块存入 SQLite `app_ext` JSON 列 + `root`/`pending` 元数据行 ≈ **150+ KiB 逻辑写 / 8 次 `DELETE+EXTRA` 事务**；
   - 新方案：72 B 头 + 30 B Lanes + 91 KiB 原始载荷 + 32 B BLAKE3 = **91.13 KiB 单帧连续写**，体积直接立减 **~39%**，且只需 **1 次顺序写 + 1 次原子 `rename`**！

---

### 5.3 写入防抖（Coalescing）、零 I/O 去重与原子落盘流程

#### 完整异步写路径与原子落盘时序

```mermaid
sequenceDiagram
    autonumber
    participant EL as rumqttc EventLoop<br/>(handle_request / complete_read_batch)
    participant LS as LocalCheckpointStore<br/>(插件自治，零宿主锁!)
    participant FS as 本地文件系统<br/>(data/state/.../app_<id>/)

    EL->>LS: save(&key, &PersistedSession, lanes)
    Note over LS: 1. 构建紧凑二进制帧 (72B头 + Lanes + Native + 32B BLAKE3)<br/>2. 若 (frame_len, frame_blake3) == last_persisted_hash → 直接 Ok(()) 零 I/O!
    alt 正常高吞吐流 & Coalesced 模式 (窗口内合并抖动)
        Note over LS: 写入内存 latest_dirty 槽位<br/>若距上次落盘 < coalesce_window_ms (如 20ms) 且非关键事件:<br/>合并多条紧邻的发送/PUBACK，仅对最新全量快照落盘一次!
    else 关键事件 (断线 / 优雅停机 / 首次建连 / Strict 模式)
        Note over LS: 绕过防抖窗口，立即执行同步原子落盘
    end
    LS->>FS: spawn_blocking: open("mqtt_checkpoint.tmp.<seq>", O_WRONLY|O_CREAT|O_EXCL, 0600)
    LS->>FS: write_all(&frame_bytes) (单次连续顺序写)
    LS->>FS: file.sync_data() (确保新快照数据落入非易失介质)
    LS->>FS: fs::rename("mqtt_checkpoint.tmp.<seq>", "mqtt_checkpoint.bin") (POSIX 原子替换!)
    opt 首次创建文件或 Strict 断电安全模式
        LS->>FS: parent_dir.sync_all() (确保目录项 rename 持久化)
    end
    FS-->>LS: Ok(()) — 更新 last_persisted_hash = (len, blake3)
    LS-->>EL: Ok(()) (零触碰主配置 SQLite 与 SqliteWriter!)
```

#### 核心工程细节与性能/写放大精确对比

- **为什么支持可配置写入防抖（Coalescing）而不破坏 MQTT 语义？**
  - 当连续发出 8 条 QoS 1 遥测并在 5 ms 内陆续收回 8 个 PUBACK 时，`rumqttc` 会触发多达 16 次全量快照回调。
  - 在默认的 **`Coalesced(coalesce_window_ms = 20)`** 策略下，插件对高并发脉冲进行 20 ms 级尾部合并（每个快照本身都是完整的最新状态，后一代 100% 覆盖前一代），同时在**首次建连、手动 ACK 确认关键下行 RPC、优雅断线、进程停机**时强制立即落盘并 `sync_data()`；高严格场景可在 App 配置中将 `coalesce_window_ms = 0`（即每变更立即 `write + sync_data + rename`）。
  - 无论哪种模式，单次原子落盘均严格执行 **`write(.tmp.<seq>) → sync_data() → rename(.bin)`**，确保磁盘上的 `mqtt_checkpoint.bin` 在任何毫秒断电时要么是完整的上一代、要么是完整的最新一代，**绝对不存在半写截断态**！

| 性能与介质寿命指标 | 现网方案（主库 `app_ext` + 32KiB 分块 + `DELETE+EXTRA`） | 新方案（独立 `mqtt_checkpoint.bin` 原子快照） | 提升幅度 |
| :--- | :--- | :--- | :---: |
| **常态 10 条在途包单次持久化事务数** | **8 次**独立 SQLite 事务（~32 次 `fsync`） | **1 次**连续写 + `sync_data` + `rename` | **-87.5% I/O 步骤 / -97% fsync** |
| **满窗 100 条在途包单次持久化事务数** | **44 次**独立 SQLite 事务（~180 次 `fsync`） | **1 次**连续写 + `sync_data` + `rename` | **-97.7% I/O 步骤** |
| **单次落盘有效字节（10 条 9 KiB 包）** | ~150 KiB（Base64 + JSON + SQLite 页） | **~91.1 KiB**（零 Base64 / 零 JSON） | **-39% 磁盘写量** |
| **工业 eMMC 5.1 写放大因子（WAF）** | **25× – 80×**（随机 B-Tree + Rollback Journal + Dir sync） | **≈ 1.0×**（单文件连续顺序覆盖） | **寿命延长 1–2 个数量级** |
| **单次保存 P99 延迟（eMMC 5.1）** | **50 ms – 200 ms**（高并发下超时触发 5s `Timeout`） | **`< 0.2 ms`**（页缓存合并）/ **`1–3 ms`**（强制 `sync_data`） | **加速 100×+** |
| **对主配置库 `SqliteWriter` 阻塞干扰** | **极高**（20 msg/s 即打满 `HostExtensionStoreHub` 并阻塞 Web/控制写） | **0%**（物理文件与线程彻底隔离） | **完全解耦** |

---

### 5.4 `AutoResetCleanSession` 损坏自愈状态机

现网 [`session/mod.rs#L116-L132`](../../../ng-gateway-northward/thingsboard/src/session/mod.rs#L116-L132) 与 [`protocol_store/mod.rs#L213-L250`](../../../ng-gateway-northward/thingsboard/src/protocol_store/mod.rs#L213-L250) 遇到任何坏文件、配置变更导致 `scope` 不匹配、或进程重启导致 `owner` 过期时，直接返回致命 `ConfigurationError` 永久锁死插件，运维体验极差。新架构默认启用 **`CheckpointRecoveryPolicy::AutoResetCleanSession`**（同时保留可选 `Quarantine` 给严苛合规站点）：

```mermaid
stateDiagram-v2
    [*] --> BootLoad: ThingsBoard App 启动 / 获取目录 flock

    BootLoad --> CleanTmp: 扫描并删除任何孤立 mqtt_checkpoint.tmp.*
    CleanTmp --> CheckFile: 检查 mqtt_checkpoint.bin 是否存在

    CheckFile --> NormalConnect: 不存在 (首次启动)\n按配置 clean_session 连接
    CheckFile --> ValidateFrame: 存在 → 读入并校验 Magic / Version / HeaderCRC32C / BLAKE3 / DecodeLayout

    ValidateFrame --> CheckScope: 帧校验全部通过
    ValidateFrame --> CorruptDetected: 帧截断 / 魔数错 / CRC或BLAKE3失败 / Layout越界

    CheckScope --> NormalResume: Scope 一致 且 (无在途出站包 或 Owner 有效)\n恢复会话正常连接
    CheckScope --> StaleDetected: Scope 变更 (Broker/TLS/凭据已改)\n或 跨重启存在过期未发完在途包

    CorruptDetected --> QuarantineHold: policy == Quarantine\n(阻断该 App 等待 UI 手动重置)
    CorruptDetected --> AutoHealCorrupt: policy == AutoResetCleanSession (默认)

    AutoHealCorrupt --> OneShotCleanConnect: 1. 清理更早 .corrupt.* (仅留最新1份)\n2. rename 坏文件 → mqtt_checkpoint.corrupt.<ts>.bin\n3. 打 ERROR 日志 + 指标 ng_tb_checkpoint_corrupt_total++

    StaleDetected --> OneShotCleanConnect: 1. 删除过期 mqtt_checkpoint.bin\n2. 打 WARN 日志 (记录丢弃的过期在途包数)

    OneShotCleanConnect --> NormalConnect: 临时强制 clean_session=true 握手 1 次\n收到 CONNACK 清空 Broker 侧陈旧会话 →\n落盘全新空白 checkpoint 并切回 clean_session=false

    NormalResume --> Running: 进入正常遥测/RPC 收发循环
    NormalConnect --> Running
```

**损坏隔离严格护栏代码实现**：
```rust
// ng-gateway-northward/thingsboard/src/protocol_store/local.rs
use std::{fs, path::{Path, PathBuf}, time::{SystemTime, UNIX_EPOCH}};
use tracing::{error, info, warn};

/// Quarantine a corrupted checkpoint while keeping at most ONE `.corrupt.<ts>.bin` artifact.
fn quarantine_corrupt_file(state_dir: &Path, active_file: &Path, reason: &str) -> PathBuf {
    // 1) Purge older `.corrupt.*.bin` files so repeated storage faults can NEVER fill disk.
    if let Ok(entries) = fs::read_dir(state_dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if name.starts_with("mqtt_checkpoint.corrupt.") && name.ends_with(".bin") {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let quarantine_path = state_dir.join(format!("mqtt_checkpoint.corrupt.{ts}.bin"));
    match fs::rename(active_file, &quarantine_path) {
        Ok(()) => {
            error!(
                path = %quarantine_path.display(),
                reason,
                "ThingsBoard MQTT checkpoint corrupted; quarantined (max 1 retained) and scheduling one-shot clean_session=true self-heal"
            );
        }
        Err(cause) => {
            warn!(%cause, "Failed to rename corrupt checkpoint; removing directly to prevent boot stall");
            let _ = fs::remove_file(active_file);
        }
    }
    quarantine_path
}
```

### 5.5 首次升级清理主库旧 `mqtt.protocol.v1.*` 遗留键逻辑

从旧版本原地升级至新版本后，主配置库 `app_ext` 表中可能仍残留旧分块键（`mqtt.protocol.v1.root`、`mqtt.protocol.v1.pending`、`mqtt.protocol.v1.<uuid>.<0..K>`）。由于跨版本重启后旧内存 `owner: Uuid` 本身已过期失效，升级首次启动无需也不应重放旧在途包，而应在 `NorthwardRepo` 提供**幂等且严格限定前缀的一次性清理接口**：

```rust
// ng-gateway-storage/src/repo/northward.rs
use crate::entity::app_ext;
use crate::error::StorageError;
use crate::sqlite::WriteTx;
use ng_gateway_types::identity::AppId;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

/// Legacy prefix strictly owned by old ThingsBoard chunked protocol journal.
/// NEVER matches `mqtt_client_id` or `provision_credentials`!
const LEGACY_TB_CHECKPOINT_PREFIX: &str = "mqtt.protocol.v1.";

/// Idempotently purge legacy ThingsBoard checkpoint rows from `app_ext` on first upgrade boot.
/// Strictly preserves `mqtt_client_id` and `provision_credentials`.
pub async fn purge_legacy_tb_checkpoint_keys(
    tx: &WriteTx<'_>,
    app_id: AppId,
) -> Result<u64, StorageError> {
    let result = app_ext::Entity::delete_many()
        .filter(app_ext::COLUMN.app_id.eq(app_id))
        .filter(app_ext::COLUMN.key.starts_with(LEGACY_TB_CHECKPOINT_PREFIX))
        .exec(tx.conn())
        .await?;
    Ok(result.rows_affected)
}
```

**调用时机**：ThingsBoard 插件启动时若检测到 `state_dir/mqtt_checkpoint.bin` 不存在，且未标记过 `.legacy_cleaned`，则通过控制面调用一次 `purge_legacy_tb_checkpoint_keys(app_id)`；若 `rows_affected > 0` 则打印 `INFO` 级别升级清理日志（含删除键数），随后以单次 `clean_session = true` 握手初始化全新的本地 `mqtt_checkpoint.bin`。

---

## 6. 范围边界声明、分阶段迁移清单与 `EXPLAIN QUERY PLAN` 回归验收标准

### 6.1 本阶段明确不纳入范围（Out-of-Scope & 演进接口预留）

为确保本轮核心存储与 ORM 重构节奏可控、避免范围蔓延，以下 **4 项运维/治理能力明确不纳入本阶段交付**，仅在设计中保持天然兼容的演进位：

1. **SQLite `VACUUM INTO` 在线热备与一键恢复**：暂不实现热备 API 与恢复编排；但因新存储已切换到 `WAL + FULL`、优雅停机自动 `wal_checkpoint(TRUNCATE)`、且剥离了易失 `data/state/` 目录，后续迭代仅需在 `SqliteEngine` 上增加 1 个 `backup_to(dest)` 方法执行 `VACUUM INTO ?` 即可零破坏接入。
2. **声明式配置全量导入导出（GitOps YAML/JSON `dryRun`/`apply`）**：暂不实现跨表拓扑全量导入导出器；当前 `config_snapshot` 已定义了单通道/单 App 规范化序列化格式，未来可直接复用为全量导出器的基础单元。
3. **systemd 升级自动回滚脚本与启动前自动冷备**：暂不改动 `deploy/linux/systemd/` 升级回滚链；本阶段 `sea-orm-migration` 已具备版本化 `up()`/`down()` 基础能力，可供后续打包脚本挂接。
4. **通用系统操作审计表 `audit_log`**：本阶段仅保留面向物理设备遥控安全的 `control_audit` 表，暂不建全系统通用 `audit_log`（登录/配置变更/网络修改异步审计）；未来只需追加一条增量迁移 `m2026xxxx_add_audit_log.rs` 即可平滑引入。

---

### 6.2 分阶段零返工迁移执行清单（对接文档 00 `Stage 2 → Stage 4`）

为彻底消除“先基于旧类型写一遍存储、再翻新强类型模型返工重写”的双倍返工，本存储与状态层重构严格对齐 [文档 00 §4.3](00-master-redesign-plan.md) 的 **Zero-Rework 7 阶段路线图**：L0 `ng-gateway-types` 先行立宪，随后一次性建成合并版 `ng-gateway-storage`，最后统一收口清理旧仓与激活 CI 红线门禁。

| 阶段 / 会话 | 核心交付物 | 精确操作清单 | 量化验收出口标准 |
| :---: | :--- | :--- | :--- |
| **Stage 2**<br/>(`S2.6`) | **L0 `ng-gateway-types` 先行立宪** | 1. **直上 `edition = "2024"`** 率先新建 L0 `ng-gateway-types`（并同步落地独立 `ng-gateway-macros`）；<br>2. 在 `ng-gateway-types` 开启 `feature = "sea-orm"`，一次性定义全套 `DeriveValueType` 强类型 ID、稳定逻辑 `Uid`（`ChannelUid`/`AppUid` 等）、核心领域枚举、`Patch<T>`、`EncryptedSecret` 与完整 37 资源 + 48 Scope + 实例级 RBAC 类型模型，为 `S3.1` 零返工铺平底座 | `ng-gateway-types`（含 `--features sea-orm`）零 `unwrap` 编过；强类型 ID/`Uid`/枚举往返序列化与 `trybuild` 宏单测全绿 |
| **Stage 3**<br/>(`S3.1`)<br/>*前置 `S2.5`, `S2.6`* | **一次性写对统一 `ng-gateway-storage`** | 1. **直上 `edition = "2024"`** 一次性建成合并版 `ng-gateway-storage`（融合原 `storage` + `repository` 职责，消灭 6,270 行 `*/read.rs` 旁路读与 8 张配额表），**同步删除 `third-party/{sea-orm,sqlx-sqlite,futures-intrusive}`** 及 `[patch.crates-io]` 条目，切上游 `sea-orm 2.0.4` + `sea-orm-migration 2.0.4`；<br>2. 落地 `SqliteEngine`（`WAL + FULL`、`mmap_size = 0`、常驻写池 + 硬件分档读池、`max_page_count`、`PRAGMA optimize` 定时钩子、`WriteTx` 强制 `BEGIN IMMEDIATE`）与精炼版 `InstallationLock`；<br>3. 落地 `crypto::SecretCipher`（AES-256-GCM 唯一密文 `$enc:v1:aes256gcm:<kid>:<b64_nonce_12B>:<b64_ct_and_tag>` + `/var/lib/ng-gateway/secrets/master.key` `0600` JSON KeyRing + `installed_run.kek_fingerprint` 启动防呆 + 稳定逻辑 `uid` AAD + `"********"` 掩码器 + 全覆盖 7 处密文的 `rotate-key`）及 **`argon2 0.6.0`**（单参自动生盐、15 位最小口令、512MB 机夹紧并发 2 + `auth_session` `revocation_epoch`）；<br>4. 编写 `sea-orm-migration` 基线迁移 `m20260101_000001_initial_schema`（21 张 `STRICT` 核心表 + 2 轻量保护触发器 `trg_control_audit_no_delete_active` / `trg_installed_run_singleton`）、`m20260101_000002_seed_defaults`、`m20260101_000003_retire_quota_menu`；<br>5. 一次性完成全部 **21 表** `#[sea_orm::model]` Entity、`DeriveActiveEnum`、`ActiveModelBehavior::before_save` 及全量 `repo/{auth,system,artifact,southward,northward,control}.rs`（含 `iec61850_channel_binding`、`config_snapshot` 与 `DerivePartialModel`/`Entity::load().with(...)`/`cursor_by`/`OnConflict`/`batch_insert_chunks`），并落盘 `crates/ng-gateway-storage/AGENTS.md` 与 **12 条 `EXPLAIN QUERY PLAN` 回归测试** | `cargo metadata` 中 `sea-orm`/`sqlx-sqlite`/`futures-intrusive` 100% 指向 crates.io 官方源、`third-party/` 零数据库 Fork；`Migrator::up`/`down`/`up` 幂等通过且 `WAL`/`FULL`/`foreign_keys=1`/`mmap_size=0`/`max_lifetime=None` 全绿；AES-GCM 跨 `uid` AAD 篡改、7 处 `rotate-key`、漏挂 `master.key` 防呆、存量库旧菜单 `id: 20` 幂等禁用与 `argon2 0.6.0` 单测全绿；生产代码 `execute_raw`/`query_*_raw`/`AssertSqlSafe`/`INDEXED BY` 归 **0**（除 `sqlite/pragma.rs`）；原 10 处漏用 `BEGIN IMMEDIATE` 与 6 处 N+1 清零；21/21 表 100% 拥有 Entity；12/12 `EXPLAIN QUERY PLAN` 回归 0 `SCAN` / 0 `TEMP B-TREE` |
| **Stage 3**<br/>(`S3.2` & `S3.5`) | **ThingsBoard 独立状态层与插件接入** | 1. **`S3.2`**：落地 ThingsBoard 独立原子快照引擎 `LocalCheckpointStore`（`mqtt_checkpoint.bin`：目录 `flock` + 72B 头 + BLAKE3/CRC32C 紧凑帧 + 防抖合并 + `tmp + sync_data + rename`）、`AutoResetCleanSession` 自愈状态机与 `.corrupt.<ts>.bin` 限留 1 份机制；<br>2. **`S3.5`**：在静态化 `ng-gateway-northward/thingsboard` 插件中接入 `LocalCheckpointStore`，实现升级首次幂等 `purge_legacy_tb_checkpoint_keys`（仅清 `mqtt.protocol.v1.*`，严格保护 `mqtt_client_id` 与 `provision_credentials`），彻底移除旧 `protocol_store/journal.rs` 分块逻辑 | 压测 50 条在途包连续 1,000 次保存：单次 P99 < 2ms、主库 `SqliteWriter` 零写请求；注入截断 / 改字节 / 篡改 Scope 3 类故障均在 1 秒内自动隔离自愈且不阻断网关启动 |
| **Stage 4**<br/>(`S4.4` & `S4.7`) | **删旧收口与 CI 红线门禁激活** | 1. **`S4.4`**：在合并组合根 `ng-gateway-bin` 接入 `--init-empty` 幂等初始化与 `rotate-key` CLI，物理删除旧 `ng-gateway-repository` crate、`commissioning.sql`、8 张配额表及 `EXPECTED_SCHEMA_HASH` 逻辑；<br>2. **`S4.7`**：彻底解散残留的 `ByteBudget`/`DataLease` 数据库耦合，在 `ng-gateway-xtask` 与 `deny.toml` 激活终态原生 SQL / `INDEXED BY` / 裸 `.begin()` CI 红线门禁，并随全仓收口完成 `edition = "2024"` 与 12 条 `EXPLAIN QUERY PLAN` 全工作区回归验收 | `cargo test --workspace` 全绿；12/12 核心查询计划 100% 走目标索引且零 `SCAN` / 零 `TEMP B-TREE`；旧 `ng-gateway-repository` / `commissioning.sql` / 8 配额表 / `EXPECTED_SCHEMA_HASH` 彻底归零；存储层代码总规模较现网减少 >75% |

---

### 6.3 `EXPLAIN QUERY PLAN` 自动化回归验收标准

彻底拔除 7 处生产 `INDEXED BY` 后，我们通过**“合理复合/覆盖索引 + `PRAGMA optimize` 统计信息保鲜 + 测试期 `EXPLAIN QUERY PLAN` 强断言”**三道防线，确保 SQLite 查询优化器在万级数据与非均匀分布下依然 100% 锁定 O(log N) 计划，绝不退化为全表扫描。

#### 6.3.1 12 条核心查询计划验收矩阵

| 编号 | 核心业务查询（100% SeaORM 2.0 构造） | 预期命中索引 | 强制 `EXPLAIN QUERY PLAN` 断言规则 | 严禁出现的退化词 |
| :---: | :--- | :--- | :--- | :--- |
| **Q1** | 活跃会话鉴权（`auth_session` INNER JOIN `user` by `session_id`） | `sqlite_autoindex_auth_session_1` + `INTEGER PRIMARY KEY` (`user`) | `SEARCH auth_session USING PRIMARY KEY` + `SEARCH user USING INTEGER PRIMARY KEY` | `SCAN` |
| **Q2** | 加载用户全部角色（`user::Entity::load().with(role::Entity)`） | `sqlite_autoindex_user_role_1` (`user_id, role_id`) | `SEARCH user_role USING PRIMARY KEY (user_id=?)` | `SCAN` |
| **Q3** | 后台清理过期会话（`expires_at_ms < ?`） | `ix_auth_session_expires` | `SEARCH auth_session USING INDEX ix_auth_session_expires (expires_at_ms<?)` | `SCAN` |
| **Q4** | 按驱动筛选通道列表（`driver_id = ? AND status = ? ORDER BY id`） | `ix_channel_driver_status` | `SEARCH channel USING INDEX ix_channel_driver_status` | `SCAN`, `TEMP B-TREE` |
| **Q5** | **通道下设备目录游标分页**（原 `app_sub/read.rs` 2 处 `INDEXED BY` 替代！） | `ix_device_channel_id_cover` | `SEARCH device USING COVERING INDEX ix_device_channel_id_cover (channel_id=? AND id>?)` | `SCAN`, `TEMP B-TREE` |
| **Q6** | 设备下点位键集分页（`device_id = ? AND id > ? ORDER BY id LIMIT ?`） | `ix_point_device_access_id` 或 `ux_point_device_key` / 建议按需加 `(device_id, id)` | `SEARCH point USING INDEX`（若按 `access_mode` 过滤命中 `ix_point_device_access_id`，无 `TEMP B-TREE`） | `SCAN`, `TEMP B-TREE` |
| **Q7** | 设备下可写点位筛选（`device_id = ? AND access_mode IN (1, 2) ORDER BY id`） | `ix_point_device_access_id` | `SEARCH point USING INDEX ix_point_device_access_id (device_id=? AND access_mode=?)` | `SCAN` |
| **Q8** | 加载通道启用态 IEC 61850 报告/GOOSE 绑定 | `ix_iec61850_channel_enabled` | `SEARCH iec61850_channel_binding USING INDEX ix_iec61850_channel_enabled` | `SCAN`, `TEMP B-TREE` |
| **Q9** | 北向 `app_ext` 按 `(app_id, key IN (...))` 读取低频凭据 | `sqlite_autoindex_app_ext_1` (`WITHOUT ROWID` PK) | `SEARCH app_ext USING PRIMARY KEY (app_id=? AND key=?)` | `SCAN` |
| **Q10** | **未终结控制审计降序游标检索**（原 `control_operation/list/mod.rs` `INDEXED BY` 替代！） | `ix_control_audit_unresolved`（部分索引） | `SEARCH control_audit USING INDEX ix_control_audit_unresolved` | `SCAN`, `TEMP B-TREE` |
| **Q11** | 按操作主体/设备查控制审计历史（`principal = ? AND id < ? ORDER BY id DESC`） | `ix_control_audit_principal_id` / `ix_control_audit_device_id` | `SEARCH control_audit USING INDEX ix_control_audit_principal_id (principal=? AND id<?)` | `SCAN`, `TEMP B-TREE` |
| **Q12** | 拉取某通道最近 20 个配置回滚快照（`scope_kind = 'channel' AND scope_id = ? ORDER BY id DESC LIMIT 20`） | `ix_config_snapshot_scope_latest` | `SEARCH config_snapshot USING INDEX ix_config_snapshot_scope_latest (scope_kind=? AND scope_id=?)` | `SCAN`, `TEMP B-TREE` |

> **微调补充建议**：为使 **Q6**（仅按 `device_id = ? AND id > ? ORDER BY id` 无 `access_mode` 过滤的大设备万点游标分页）同样 100% 避免 `USE TEMP B-TREE FOR ORDER BY`，在基线迁移中为 `point` 同步建立 `CREATE INDEX ix_point_device_id ON point(device_id, id)`（紧凑双整型索引，10 万点仅占 ~1.8 MiB），即可使全部 Q1–Q12 均达成 **0 `SCAN`、0 `TEMP B-TREE`**！

#### 6.3.2 自动化 `EXPLAIN QUERY PLAN` 回归测试骨架

将以下测试纳入 `ng-gateway-storage/tests/query_plan.rs`，构造真实大基数倾斜数据集（如 50,000 条已终结 `control_audit` + 50 条未终结 `pending` 记录、50 通道 × 500 设备），分别在**`PRAGMA optimize` 之前与之后**验证 SeaORM 2.0 生成的实际 SQL 走期望索引：

```rust
// ng-gateway-storage/tests/query_plan.rs (仅编译于集成测试，合法使用 EXPLAIN QUERY PLAN)
use ng_gateway_storage::{
    entity::{control_audit, device},
    migration::migrate_and_verify,
    sqlite::{HardwareProfile, SqliteEngine},
};
use ng_gateway_types::identity::{ChannelId, DeviceId};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect, QueryTrait, Statement,
};
use tempfile::TempDir;

/// Assert that a SeaORM-built query uses expected SQLite index without table scan or temp sort.
async fn assert_query_plan(
    engine: &SqliteEngine,
    seaorm_stmt: Statement,
    must_contain: &[&str],
    must_not_contain: &[&str],
) {
    let explain = Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        format!("EXPLAIN QUERY PLAN {}", seaorm_stmt.sql),
        seaorm_stmt.values.unwrap_or_default().0,
    );
    let rows = engine
        .reader()
        .query_all_raw(explain)
        .await
        .expect("EXPLAIN QUERY PLAN must succeed");
    let plan: Vec<String> = rows
        .into_iter()
        .map(|row| row.try_get::<String>("", "detail").expect("detail column"))
        .collect();
    let joined = plan.join("\n");

    for expected in must_contain {
        assert!(
            joined.contains(expected),
            "Query plan missing expected fragment `{expected}`.\nSQL: {}\nPlan:\n{joined}",
            seaorm_stmt.sql
        );
    }
    for forbidden in must_not_contain {
        assert!(
            !joined.contains(forbidden),
            "Query plan regressed with forbidden `{forbidden}`.\nSQL: {}\nPlan:\n{joined}",
            seaorm_stmt.sql
        );
    }
}

#[tokio::test]
async fn skewed_dataset_keeps_optimal_plans_without_indexed_by() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("plan_regression.db");
    let engine = SqliteEngine::open(&db_path, HardwareProfile::Standard)
        .await
        .expect("open engine");
    migrate_and_verify(&engine).await.expect("migrate");

    // 1) 造数：50,000 条已终结 control_audit + 20 条未终结记录，以及多通道大量设备
    seed_skewed_fixtures(&engine).await;

    // 2) 模拟生产定期维护：执行 PRAGMA optimize 刷新 sqlite_stat1
    engine.run_periodic_optimize().await.expect("optimize");

    // 3) Q5: 验证原 app_sub/read.rs 设备目录游标分页 100% 走覆盖索引（零 INDEXED BY、零回表）
    let q5_stmt = device::Entity::find()
        .select_only()
        .column(device::Column::Id)
        .column(device::Column::DeviceName)
        .filter(device::COLUMN.channel_id.eq(ChannelId::new(1).expect("id")))
        .filter(device::COLUMN.id.gt(DeviceId::new(100).expect("id")))
        .order_by_asc(device::COLUMN.id)
        .limit(50)
        .build(DatabaseBackend::Sqlite);

    assert_query_plan(
        &engine,
        q5_stmt,
        &["USING COVERING INDEX ix_device_channel_id_cover"],
        &["SCAN", "USE TEMP B-TREE"],
    )
    .await;

    // 4) Q10: 验证原 control_operation/list 未终结检索 100% 命中部分索引（零 INDEXED BY）
    let q10_stmt = control_audit::Entity::find()
        .filter(control_audit::COLUMN.state.is_in([
            control_audit::ControlAuditState::Pending,
            control_audit::ControlAuditState::Dispatched,
        ]))
        .order_by_desc(control_audit::COLUMN.id)
        .limit(50)
        .build(DatabaseBackend::Sqlite);

    assert_query_plan(
        &engine,
        q10_stmt,
        &["USING INDEX ix_control_audit_unresolved"],
        &["SCAN", "USE TEMP B-TREE"],
    )
    .await;

    engine.close().await.expect("close");
}
```

---

## 总结

本设计将 `ng-gateway` 的持久化与运行态存储层彻底从“73 表 / 144 触发器 / 2 个侵入式数据库 Fork / 6,270 行 SQLx 旁路读 / 5 秒连接销毁 / `DELETE+EXTRA` 全局锁争抢”的泥潭中解放出来：
- **配置与审计层**：合并为单一精干的 **`ng-gateway-storage`**，回归 crates.io 官方 **`sea-orm 2.0.4`**，采用 **`WAL + FULL` 常驻双池 + `sea-orm-migration`（含存量库禁用旧配额菜单 `id: 20` 幂等迁移）+ 21 张 `STRICT` 核心表 + 2 个轻量保护触发器（`trg_control_audit_no_delete_active` + `trg_installed_run_singleton`）+ `EncryptedSecret`（`/var/lib/ng-gateway/secrets/master.key` JSON KeyRing + `kek_fingerprint` 防呆 + 稳定 `uid` AAD + `$enc:v1:aes256gcm:...`）**，生产代码常规业务 SQL 归零且编译期 100% 强制 `BEGIN IMMEDIATE`；
- **高频传输运行态层**：将 ThingsBoard MQTT Checkpoint 彻底剥离主库至自治目录的 **72 字节头 + BLAKE3/CRC32C 紧凑二进制原子快照 `mqtt_checkpoint.bin`**，配合 **`AutoResetCleanSession`** 自动隔离自愈机制，将写放大压低至 **≈ 1.0×**、延迟压低至 **亚毫秒级**，并彻底消除对主配置库的任何锁竞争与磁盘污染。
