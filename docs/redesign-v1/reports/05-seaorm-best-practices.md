# 维度 5 专项深度审计报告：SeaORM 2.0 最佳实践（尽量避免手写 SQL）

> **审计基准**：仓库 `ng-gateway` 仓库根目录（Workspace `0.4.0-rc.1`，依赖 `sea-orm = 2.0.4`、`sea-query = 1.0.2`、`sqlx-sqlite = 0.9.0`）  
> **审计定位**：零妥协架构重构视角——追求 SeaORM 2.0 原生、编译期类型安全、简洁可维护、高性能的最佳实践，不考虑最小侵入或历史包袱。

---

## 执行摘要（Executive Summary）

**核心结论**：`ng-gateway` 虽然已在依赖层面升级至 **SeaORM 2.0.4 + SeaQuery 1.0.2**，但在工程落地上处于严重的 **“名义 SeaORM 2.0、实质重度手写 SQL + SQLx 旁路逃逸 + 145 个 SQLite Trigger + 侵入式本地 Fork 绑架”** 状态。

真正的问题不是“零星几处用了原生 SQL”，而是整个持久层架构已经**实质放弃了 ORM**：在全库 **73 张业务表**中，高达 **56 张（76.7%）没有任何 SeaORM Entity**；即便在已有 Entity 的 17 张基础表中，它们的读路径（13 个 `*/read.rs` 文件、6,270 行代码）也全部绕过 SeaORM 直连底层 `sqlx::SqlitePool` 手拼 SQL；而 SeaORM 2.0 标志性的现代特性（`#[sea_orm::model]`、`Entity::COLUMN` 强类型列、`Entity::load()`、`cursor_by()`）在全仓生产代码中**全部为 0 次使用**。

### 核心量化指标一览

| 审计维度 | 实测量化数据（严格生产代码，不含测试） | 健康基线 / 目标 | 评级 |
| :--- | :--- | :--- | :---: |
| `ng-gateway-repository` 规模 | **242 文件 / 77,007 行**（其中生产代码 174 文件 / 44,569 行；测试 68 文件 / 32,438 行，含 8 个挂在 `src/` 的 `#[cfg(test)]` 模块） | 精简至 ≤15,000 行纯数据访问层 | 🔴 严重膨胀 |
| 含手写 SQL / SQLx 旁路的仓储生产文件 | **77 / 174 文件（44.3%）**，覆盖 **28,666 / 44,569 行（64.3%）** | <5% 文件（仅限 PRAGMA / 极少数特例） | 🔴 严重泛滥 |
| 生产手写 SQL 调用点 & SQL 字面量 | 原始执行/查询 API **213 处** + 内部 SQL 包装器调用 **213 处** + SQL 语句字面量 **598 条**（含 631 行 `commissioning.sql`） | 常规业务 CRUD/分页/联表 **0 处**手写 SQL | 🔴 严重泛滥 |
| 数据库表 vs SeaORM Entity 覆盖率 | 总表 **73 张**（SeaQuery 16 张 + 手写 DDL 57 张），仅 **17 张（23.3%）** 有 Entity，**56 张（76.7%）完全裸奔** | **100%** 业务表拥有 SeaORM 2.0 Entity | 🔴 严重断层 |
| SeaORM 2.0 现代特性采用率 | `#[sea_orm::model]` **0**、`Entity::COLUMN` **0**、`Entity::load()` **0**、`cursor_by` **0**、`DerivePartialModel` **2**、`DeriveValueType` **2**、`on_conflict` **1**、`insert_many` **4** | 全面迁移至 SeaORM 2.0 原生范式 | 🔴 停留在 0.x/1.x |
| SQLite 触发器与自建安装机制 | **145 个 SQLite Trigger**（128 静态 + 17 动态），`sea-orm-migration` 使用 **0 处**，冻结 `EXPECTED_SCHEMA_HASH` 无法原地升级 | 独立 `sea-orm-migration` + 触发器缩减 90%+ | 🔴 无法演进 |
| 脆弱反模式 & 写锁缺陷 | 生产 `INDEXED BY` **7 处**、`sqlx::AssertSqlSafe` **21 处**、漏用 `BEGIN IMMEDIATE` 的写事务 **10 处**、N+1 / 循环单条写 **6+ 处** | **0 处** `INDEXED BY`、写事务 100% `IMMEDIATE` | 🔴 高风险 |
| SQLite 连接池配置缺陷 | 强制 `DELETE` 日志 + `synchronous=EXTRA` 却配读写分离双池；`max_lifetime` & `idle_timeout` 默认仅 **5,000 ms（5 秒）** | `WAL` + `NORMAL` + 合理连接生命周期 + `PRAGMA optimize` | 🔴 性能严重退化 |
| 第三方数据库栈本地 Fork | **`third-party/sea-orm`**（私有逃逸舱）+ **`third-party/sqlx-sqlite`**（反向依赖 `ng-gateway-runtime`） | **0 个**本地 Fork，回归 crates.io 上游 | 🔴 维护黑洞 |
| 架构分层隔离（亮点） | `ng-gateway-web` / `ng-gateway-core` / `ng-gateway-domain` / `ng-gateway-models` 生产代码 **0 处** SQL 泄漏 | 保持 100% 隔离 | 🟢 表现优秀 |

### 造成现状的三大深层根因

1. **为了“驱动级逐字节内存会计（`ByteBudget`/`DataLease`）”绑架了整套 ORM 与驱动栈**：为了把每条 SQL 绑定参数、SQL 文本字符串和返回行字节纳入 `ng-gateway-runtime` 的 `ByteBudget`，工程上反向魔改了 `third-party/sqlx-sqlite`（直接依赖 `ng-gateway-runtime`），并给 `third-party/sea-orm` 打补丁暴露 `with_sqlite_connection`，进而在 13 个基础实体的 `*/read.rs`（6,270 行）里彻底抛弃 SeaORM，手工复刻 `DerivePartialModel` 的字段解码顺序与 `SqliteArguments::retain_data`。这是**因果倒置的过度工程**。
2. **新子系统全面放弃 Entity 与 Migration，退回裸 SQL + 数据库触发器编程**：`commissioning`（14,836 行）、`control_operation`（6,589 行）、`control_authority`（2,775 行）、`auth_*`、`resource_alarm`、`resource_quota` 等后发子系统全部以手写字符串建表、不建 Entity、把大量业务状态机和存储字节核算塞进 **145 个 SQLite Trigger**，并通过自建 `EXPECTED_SCHEMA_HASH` 硬冻结替代 `sea-orm-migration`。
3. **停留在 `DELETE` 回滚日志思维下的复杂防御性补丁**：[`ng-gateway-storage/src/sql/sqlite.rs`](../../../ng-gateway-storage/src/sql/sqlite.rs#L49) 强行锁定 `journal_mode = DELETE` 与 `synchronous = EXTRA`，造成读写互斥与极高 fsync 成本，被迫衍生出大量手工短读事务、`TransactionStream` 严防阻塞写、单写者 witness 等防御代码。

---

## 一、全仓手写 SQL 全景量化普查与分类

### 1.1 统计口径与严格清洗说明

为确保数据 100% 经得起核验，本审计**严格剥离测试代码**，不仅排除了所有 `tests/`、`benches/`、`ng-gateway-xtask/` 目录和源码末尾的 `#[cfg(test)] mod tests` 块，还识别并剔除了 **8 个位于 `ng-gateway-repository/src/` 目录下、但实际通过 `#[cfg(test)] mod ...;` 挂载的纯测试文件**（共 1,301 行，包括 `commissioning/storage/accounting.rs`、`commissioning/read/directory.rs`、`commissioning/publication/catalog/queries.rs`、`commissioning/candidates/queries.rs`、`commissioning/retirement/{expiry,history_cost}.rs`、`commissioning/verification/{destinations/membership,read/queries}.rs`）。

### 1.2 生产代码手写 SQL 与 Typed ORM API 对比总表

在全部首方生产代码（`src/`，排除所有测试）中，SQL 仅出现在 `ng-gateway-repository` 和 `ng-gateway-storage` 两个 crate 中：

| 类别 | API / 模式 | 生产代码调用次数 | 所在 Crate | 说明 |
| :--- | :--- | :---: | :--- | :--- |
| **SeaORM 原始 SQL** | `.execute_raw(...)` | **79** | `repository` | 绕过 ActiveModel/Entity 直接执行原始 DML/DDL |
| **SeaORM 原始 SQL** | `Statement::from_sql_and_values(...)` | **72** | `repository` | 手写参数化 SQL 构造 |
| **SeaORM 原始 SQL** | `.query_one_raw(...)` | **69** | `repository` | 原始单行查询，靠字符串列名 `try_get` 解码 |
| **SeaORM 原始 SQL** | `sea_orm::raw_sql!(Sqlite, ...)` | **62** | `repository` | 编译期插值但无列/表类型校验的原始 SQL 宏 |
| **SeaORM 原始 SQL** | `Statement::from_string(...)` | **30** | `repository` | 无参或 `format!` 拼装的原始 SQL 构造 |
| **SeaORM 原始 SQL** | `.query_all_raw(...)` | **24** | `repository` | 原始多行查询 |
| **SeaORM 原始 SQL** | `::find_by_statement(...)` | **21** | `repository` | 配合 62 个临时 `FromQueryResult` 结构体接管原始 SQL |
| **SeaORM 原始 SQL** | `.stream_raw(...)` | **10** | `repository` | 原始 SQL 流式查询（占用 `TransactionStream` 锁） |
| **SeaORM 原始 SQL** | `.execute_unprepared(...)` | **5** | `repository` | 执行整块 SQL 脚本（含 631 行 `commissioning.sql`） |
| **SeaORM 原始 SQL** | `Expr::cust` / `Expr::cust_with_values` | **4** | `repository` | 在 SeaQuery 中嵌入原生 SQL 片段 |
| **SQLx 旁路逃逸** | `.get_sqlite_connection_pool()` | **27** | `repository` | 直接穿透 SeaORM 取底层 `sqlx::SqlitePool` |
| **SQLx 旁路逃逸** | `sqlx::AssertSqlSafe(...)` | **21** | `repository`(20), `storage`(1) | 绕过 SQLx 0.9 SQL 注入静态检查执行动态拼装 SQL |
| **SQLx 旁路逃逸** | `sqlx::query*` (`query_with`/`query_scalar`) | **19** | `repository`(16), `storage`(3) | 完全绕过 SeaORM 直调 SQLx |
| **SQLx 旁路逃逸** | `.with_sqlite_connection(...)` | **6** | `repository` | **调用本地 fork 私有 API** 在事务内逃逸至 SQLx |
| **SQLite 强绑定** | `INDEXED BY` | **7** | `repository` | 强制锁死查询计划索引（SQLite 官方明确警告的反模式） |
| **SQLite 强绑定** | `PRAGMA` | **5** | `storage`(4), `repository`(1) | 连接校验与完整性检查 |
| **SQLite 强绑定** | `include_str!("commissioning.sql")` | **1** | `repository` | 631 行纯手写 SQL DDL + 66 个触发器 |
| **对照组：Typed ORM** | `ActiveModel.{insert,update,save,delete}` | **48** | `repository` | 仅限 17 张老表写操作 |
| **对照组：Typed ORM** | `Entity::find` / `find_by_id` | **27** | `repository` | 几乎全部用于内部存在性/主键校验，管理列表读基本已弃用 |
| **对照组：Typed ORM** | `Entity::delete*` / `insert*` / `update*` | **17** | `repository` | 其中 `insert_many` 仅 4 处，`on_conflict` 仅 1 处 |
| **对照组：Typed ORM** | `Query::select` (SeaQuery) | **3** | `repository` | 使用率极低 |

> 此外，仓内还自建了 **7 套私有手写 SQL 包装器**（如 [`commissioning/mod.rs#L122-L169`](../../../ng-gateway-repository/src/commissioning/mod.rs#L122-L169) 的 `statement`/`execute`/`change_one`/`find`/`required`、[`control_operation/native/mod.rs#L204-L440`](../../../ng-gateway-repository/src/control_operation/native/mod.rs#L204-L440) 的 `AuditArguments::{one,all,execute}`、[`control_operation/mod.rs#L883`](../../../ng-gateway-repository/src/control_operation/mod.rs#L883) 等），在生产代码中额外产生了 **213 次** 包装器调用。

### 1.3 按 8 大业务场景的手写 SQL 全景分类矩阵

| 业务场景 | 生产文件数 | 涉及行数 | 直接原始 API | 包装器调用 | SQL 字面量 | `INDEXED BY` | 可改造为 SeaORM 2.0 / SeaQuery 比例 |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :--- |
| **1. 常规实体读投影与分页**（13 个 `*/read.rs` + `read_snapshot.rs`） | 13 | **6,270** | 26 | 88 | 38 | 2 | **100%** 必须改为 `DerivePartialModel` + `Entity::find` + `cursor_by`/`paginate` |
| **2. 安装初始化 / DDL / 145 个触发器**（`persistence/installation/*`） | 12 | **1,963** | 24 | 0 | 256 | 0 | **95%+** 改为 `sea-orm-migration` + SeaQuery DDL；业务触发器收回应用层 |
| **3. 鉴权 / 会话 / 身份与角色权限**（`auth_write`/`auth_session`/`auth_identity`/`revocation`） | 4 | **1,486** | 49 | 0 | 48 | 0 | **100%** 必须改为 SeaORM 2.0 Entity + `insert_many` + `DerivePartialModel` |
| **4. 设备接入（Commissioning）**（目录/候选/预览/发布/存储核算/核验） | 24 | **9,001** | 57 | 58 | 133 | 3 | **85~90%** 改为 Entity + SeaQuery + `insert_many`；仅极少数 JSON 数组运算留最小化 SeaQuery `Expr` |
| **5. 控制操作 / 授权 / 反馈 / 发现**（`control_operation/*`、`control_authority/*`、`access.rs`） | 13 | **6,271** | 12 | 40 | 53 | 2 | **95%+** 改为 Entity + `Condition` + `cursor_by`；彻底移除 `AuditArguments` 逃逸层 |
| **6. 配置发布 / 版本快照 / 拓扑批量变更 / 工程资产** | 10 | **3,720** | 22 | 7 | 33 | 0 | **95%** 改为 Entity + `Batch::insert` + SeaQuery；仅 `pragma_compile_options` 保留 1 条 |
| **7. 资源配额 / 告警 / App 订阅与扩展 / 进程运行 / 驱动变更** | 7 | **2,547** | 16 | 20 | 29 | 0 | **100%** 改为 Entity + `OnConflict` + `into_partial_model` / `into_tuple` |
| **8. SQLite 连接初始化 / PRAGMA / 单写者提交证明**（`storage/*`, `writer/*`, `persistence/mod.rs`） | 4 | **481** | 7 | 0 | 8 | 0 | **合理保留 PRAGMA**（最小化），但 `writer_identity` TEMP View 可随架构简化移除 |
| **合计** | **87** | **31,739** | **213** | **213** | **598** | **7** | **整体 ~92%+ 手写 SQL 完全应该且可以消除** |

### 1.4 专题剖析一：`INDEXED BY` 脆弱反模式与 SQLite 查询优化器误用

仓内生产代码共存在 **7 处 `INDEXED BY`**（全仓含测试 9 处）：

1. [`ng-gateway-repository/src/commissioning/read/mod.rs#L179`](../../../ng-gateway-repository/src/commissioning/read/mod.rs#L179) — `FROM commissioning_draft INDEXED BY commissioning_recent`
2. [`ng-gateway-repository/src/commissioning/read/mod.rs#L185`](../../../ng-gateway-repository/src/commissioning/read/mod.rs#L185) — `FROM commissioning_draft INDEXED BY commissioning_open`
3. [`ng-gateway-repository/src/app_sub/read.rs#L418-L419`](../../../ng-gateway-repository/src/app_sub/read.rs#L418-L419) — 2 处 `FROM device INDEXED BY idx_device_channel_id`
4. [`ng-gateway-repository/src/commissioning/retirement/mod.rs#L56`](../../../ng-gateway-repository/src/commissioning/retirement/mod.rs#L56) — `FROM commissioning_source AS s INDEXED BY commissioning_source_hidden`
5. [`ng-gateway-repository/src/control_operation/list/mod.rs#L37`](../../../ng-gateway-repository/src/control_operation/list/mod.rs#L37)（在 [`L126-L157`](../../../ng-gateway-repository/src/control_operation/list/mod.rs#L126-L157) 动态拼接 `INDEXED BY`）— 强绑 `OWNER_UNRESOLVED_INDEX` / `UNRESOLVED_INDEX`
6. [`ng-gateway-repository/src/commissioning/publication/rows/mod.rs#L51`](../../../ng-gateway-repository/src/commissioning/publication/rows/mod.rs#L51) — `JOIN commissioning_candidate seen INDEXED BY commissioning_identity`
7. [`ng-gateway-repository/src/persistence/access.rs#L56`](../../../ng-gateway-repository/src/persistence/access.rs#L56) — `FROM device d INDEXED BY idx_device_channel_id CROSS JOIN ...`

**权威文档对照与根因剖析**：
- **SQLite 官方文档（[`lang_indexedby.html`](https://www.sqlite.org/lang_indexedby.html)）发出过措辞极其严厉的警告**：
  > *"The `INDEXED BY` clause is not intended for use in tuning the performance of a query. [...] **Application developers are admonished to omit all use of `INDEXED BY` during application design, implementation, testing, and tuning.**"*
- 为什么它是脆弱反模式？
  1. **硬性报错而非 Hint**：SQLite 的 `INDEXED BY` 不是其他数据库的优化器提示，而是强约束——一旦索引更名、升级为更优复合覆盖索引、或查询条件微调导致部分索引谓词不完全匹配，SQLite 不会回退，而是**直接在生产运行时抛出 `SQLITE_ERROR: cannot use index`**。
  2. **迫使查询放弃 ORM / SeaQuery**：SeaQuery 刻意不支持 `INDEXED BY`（遵循 SQL 标准与跨库抽象），为了写 `INDEXED BY`，这 7 个模块全部被迫降级到纯字符串 SQL 或 `raw_sql!`。
  3. **掩盖了真正的根因——缺失 `PRAGMA optimize` 与索引/表设计失衡**：
     - 看 [`docs/architecture/engineering.md#L43`](../../../docs/architecture/engineering.md#L43) 和 [`commissioning/read/directory.rs#L179-L194`](../../../ng-gateway-repository/src/commissioning/read/directory.rs#L179-L194) 的回归场景：“先分析 5 万条记录，再追加 5 万条快捷编辑历史导致旧 `sqlite_stat1` 统计信息陈旧，优化器误选全表/rowid 扫描”。
     - 这恰恰是因为整个仓库**在生产代码中 0 次执行 `PRAGMA optimize`**！SQLite 官方推荐在长连接生命周期内定期（以及关闭连接前、大批量写入后）运行 [`PRAGMA optimize`](https://www.sqlite.org/pragma.html#pragma_optimize)，由 SQLite 轻量增量刷新 `sqlite_stat1`。
     - 更深一层：把“快捷编辑历史（`protocol IS NULL`）”和“正常接入草稿（`protocol IS NOT NULL`）”强行塞进同一张 `commissioning_draft` 表，再靠互斥部分索引 + `INDEXED BY` 隔离，本身就是反范式的表设计！如果拆分为独立的 `commissioning_draft` 与 `quick_edit_session` 表，或由 `PRAGMA optimize` 维护新鲜统计信息，再配合 `EXPLAIN QUERY PLAN` 自动化回归测试验证（把计划断言留在测试中，而非把 `INDEXED BY` 写死在生产 SQL 中！），就能**兼得可验证的 O(log N) 查询计划与 100% 类型安全的 SeaORM 查询**。

### 1.5 专题剖析二：手写 SQL 的维护与安全隐患清单

1. **大量动态字符串拼装 + `sqlx::AssertSqlSafe`（21 处）**：
   - 如 [`role/read.rs#L113`](../../../ng-gateway-repository/src/role/read.rs#L113)、[`driver/read.rs#L369-L390`](../../../ng-gateway-repository/src/driver/read.rs#L369-L390)、[`user/read.rs#L228`](../../../ng-gateway-repository/src/user/read.rs#L228)、[`channel/read.rs#L386-L415`](../../../ng-gateway-repository/src/channel/read.rs#L386-L415)、[`device/read.rs#L201-L237`](../../../ng-gateway-repository/src/device/read.rs#L201-L237)、[`control_operation/list/mod.rs#L118-L163`](../../../ng-gateway-repository/src/control_operation/list/mod.rs#L118-L163) 等处，普遍使用 `format!("SELECT {COLUMNS} FROM device{filter} ORDER BY {order} LIMIT ? OFFSET ?")` 并包一层 `sqlx::AssertSqlSafe(...)` 告诉编译器“我人工保证安全”。虽然当前拼接的 `filter`/`order` 来自受控枚举，但只要未来二次开发者误将未校验字段拼入 `order` 或 `filter`，**编译器完全无法拦截 SQL 注入**。
2. **硬编码列名/表名极易静默漂移**：
   - 全仓生产代码充斥着 `row.try_get("", "signing_key_digest")`、`row.try_get_by_index(0)`、`const SELECT: &str = "SELECT id,device_id,name,key,type,..."`（[`point/read.rs#L40`](../../../ng-gateway-repository/src/point/read.rs#L40)）以及 **62 个临时 `#[derive(FromQueryResult)]`**（仅校验字段名字符串匹配，不绑定任何表定义）。一旦列改名或增删列，编译全部通过，直到运行时或特定分支触发 `ColumnNotFound` / 类型解码失败。
3. **混用 `SELECT *` 导致 Schema 演进脆弱**：
   - 如 [`control_operation/mod.rs#L616`](../../../ng-gateway-repository/src/control_operation/mod.rs#L616)（`SELECT * FROM control_operation WHERE operation_id=?`）与 [`control_authority/configuration/mod.rs#L127`](../../../ng-gateway-repository/src/control_authority/configuration/mod.rs#L127)（`SELECT * FROM control_authority_route_binding WHERE channel_id=? ORDER BY device_id`），既过度拉取不需要的大 JSON 字段，又在列顺序变动时埋雷。
4. **重复造轮子拼装 `IN (?,?,...)` 和 `VALUES (?,?,...)`**：
   - 如 [`menu/read.rs#L179-L198`](../../../ng-gateway-repository/src/menu/read.rs#L179-L198) 手动计算 `roles.len() * 2 - 1` 拼 `from_id IN (?,?,?)`、[`persistence/topology.rs#L244-L250`](../../../ng-gateway-repository/src/persistence/topology.rs#L244-L250) 和 [`L511-L517`](../../../ng-gateway-repository/src/persistence/topology.rs#L511-L517) 手拼 `IN ({binds})` / `VALUES {keys}`、[`commissioning/publication/commit/mod.rs#L421-L445`](../../../ng-gateway-repository/src/commissioning/publication/commit/mod.rs#L421-L445) 手搓 `ValuesPage` 拼批量 `INSERT`。这些都是 SeaORM `Column::is_in(...)` 和 `Entity::insert_many(...)` 开箱即用的基础能力。

### 1.6 实事求是：原生 SQL 的合理边界与最小化规范

零妥协不代表教条主义。在 SQLite 嵌入式架构下，以下 **4 类极少数底层操作**使用原生 SQL 是合理且必要的，应明确划定边界并加以收敛：

| 合理保留的原生 SQL 场景 | 仓库现状对应位置 | 最小化 & 类型安全最佳实践 |
| :--- | :--- | :--- |
| **1. SQLite 连接级 `PRAGMA` 配置与健康检查** | [`ng-gateway-storage/src/sql/sqlite.rs#L134-L143`](../../../ng-gateway-storage/src/sql/sqlite.rs#L134-L143)、[`installation/mod.rs#L164-L176`](../../../ng-gateway-repository/src/persistence/installation/mod.rs#L164-L176) | 优先用 `SqliteConnectOptions` 强类型 builder（`.journal_mode(Wal)`、`.synchronous(Normal)`、`.foreign_keys(true)`、`.busy_timeout(...)`、`.pragma("cache_size", "-16000")`），仅对 `PRAGMA optimize` / `PRAGMA quick_check(1)` / `pragma_foreign_key_check` 保留集中封装在 `ng-gateway-storage` 的常量语句。 |
| **2. 读取 SQLite 编译期能力表（`pragma_compile_options`）** | [`persistence/topology.rs#L34-L39`](../../../ng-gateway-repository/src/persistence/topology.rs#L34-L39) | 连接初始化时读一次并缓存到 `SqliteCapabilities`（无需每次写事务 `Batch::new` 都重复查询一次 `pragma_compile_options`！当前实现每个写批次都在查系统表）。 |
| **3. 极少数无 ORM 抽象的 SQLite 专有 DDL 语法** | 仅限确实必要的部分索引 `WHERE`（SeaQuery 1.0 已支持 `Index::create().and_where(...)`！）或特殊虚拟生成列 | 先检查 SeaQuery 1.0 是否原生支持（SeaQuery 1.0 **已原生支持** `IndexCreateStatement::and_where` 部分索引、生成列 `generated`、以及 `OnConflict`）；仅当确无表达能力时在 `sea-orm-migration` 中使用最小化静态常量 DDL。 |
| **4. 极复杂的 JSON 数组位置映射 / 递归 CTE** | [`commissioning/candidates/mod.rs#L40-L43`](../../../ng-gateway-repository/src/commissioning/candidates/mod.rs#L40-L43)（`i.positions ->> ...`） | 如果数据模型短期内保留位图数组 JSON，仅将不可表达的单个 SQL 表达式封装为带强类型入参的 `SimpleExpr` 辅助函数（`Expr::cust_with_values`），外层 `SELECT`/`JOIN`/`WHERE`/`ORDER BY`/`LIMIT` 仍 100% 由 SeaORM / SeaQuery 构造；长远应直接将 `commissioning_intent` 正规化为 `(draft_id, source_id, ordinal)` 关系表，从根本上消灭 JSON 位图黑魔法。 |

---

## 二、按场景的 SeaORM 2.0 改造对照（Before vs After）

下面针对本仓最具代表性的 **6 类生产高频场景**，给出 **现网手写 SQL（Before） vs 标准 SeaORM 2.0（After）** 的直接改造方案，完整示范 `#[sea_orm::model]`、`Entity::COLUMN` 强类型列表达式、`DerivePartialModel`、`Entity::load().with(...)`、`cursor_by` 键集分页、`OnConflict` Upsert 与 `insert_many`。

### 场景 A：常规实体查询与分页（消灭 6,270 行 `*/read.rs` SQLx 旁路）

**Before（现网代码）**：[`ng-gateway-repository/src/point/read.rs#L39-L630`](../../../ng-gateway-repository/src/point/read.rs#L39-L630)  
仅为了查询已经有 `point::Entity` 的 `point` 表，写了 **630 行**绕过 SeaORM 的代码：手写 `const SELECT: &str`、手动 `format!` 拼装 `WHERE`/`ORDER BY`、包 `sqlx::AssertSqlSafe`、手动 `SqliteArguments::retain_data` + `owner.grow(size_of::<i32>())`、以及 180 行 `PointPrefix`/`PointRow`/`deferred`/`required` 去人工模拟 `DerivePartialModel` 的解码顺序！类似代码在 `action/channel/device/driver/plugin/user/role/app/app_sub/menu` 重复了 **12 遍**！

```rust
// Before: ng-gateway-repository/src/point/read.rs (节选，总计 630 行)
const SELECT: &str = "SELECT id,device_id,name,key,type,data_type,access_mode,unit,min_value,max_value,transform_data_type,transform_scale,transform_offset,transform_negate,driver_config FROM point";
// ... 180 行 PointPrefix / PointRow 手动解码 ...
let sql = PointSql::selected(original, " WHERE id = ? LIMIT 1")?;
let mut arguments = SqliteArguments::default();
arguments.retain_data(&owner).map_err(|_| ReadError::Capacity)?;
arguments.add(id)...;
// 直接穿透 SeaORM 取底层池
let connection = db.get_sqlite_connection_pool().acquire().await?;
```

**After（SeaORM 2.0 最佳实践）**：利用 `#[sea_orm::model]` + 强类型 `COLUMN` + `DerivePartialModel` + `Paginator` / `cursor_by`，**630 行直接缩减至 ~55 行**，编译期 100% 校验表名、列名与类型：

```rust
use crate::persistence::point::{self, Entity as PointEntity, StoredBound};
use crate::persistence::integer_enum::{AccessMode, DataPointType, DataType};
use sea_orm::{
    ColumnTrait, Condition, DatabaseConnection, DerivePartialModel, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect,
};
use serde_json::Value;

/// Compile-time checked projection mapped directly to `point` columns.
#[derive(Debug, DerivePartialModel)]
#[sea_orm(entity = "PointEntity")]
pub struct PointProjection {
    pub id: i32,
    pub device_id: i32,
    pub name: String,
    pub key: String,
    pub r#type: DataPointType,
    pub data_type: DataType,
    pub access_mode: AccessMode,
    pub unit: Option<String>,
    pub min_value: Option<StoredBound>,
    pub max_value: Option<StoredBound>,
    pub transform_data_type: Option<DataType>,
    pub transform_scale: Option<f64>,
    pub transform_offset: Option<f64>,
    pub transform_negate: bool,
    pub driver_config: Value,
}

/// Type-safe filtered page query using SeaORM 2.0 strongly-typed `COLUMN`.
pub async fn page_points(
    db: &DatabaseConnection,
    params: &PointPageQuery,
) -> StorageResult<(u64, Vec<PointProjection>)> {
    let mut cond = Condition::all();
    if let Some(name) = params.name.as_deref().filter(|s| !s.is_empty()) {
        // SeaORM 2.0 strongly-typed StringColumn: `.contains()` is only available on string columns!
        cond = cond.add(point::COLUMN.name.contains(name));
    }
    if let Some(key) = params.key.as_deref() {
        cond = cond.add(point::COLUMN.key.eq(key));
    }
    if let Some(device_id) = params.device_id {
        cond = cond.add(point::COLUMN.device_id.eq(device_id));
    }
    // ... 其余枚举过滤条件全部强类型检查 ...

    // For WAL read consistency across COUNT + SELECT, wrap in a lightweight read txn if strict snapshot is needed.
    let paginator = PointEntity::find()
        .filter(cond)
        .order_by_asc(point::COLUMN.id)
        .into_partial_model::<PointProjection>()
        .paginate(db, u64::from(params.page_size.clamp(1, 200)));

    let total = paginator.num_items().await.map_err(StorageError::database)?;
    let rows = paginator
        .fetch_page(u64::from(params.page.saturating_sub(1)))
        .await
        .map_err(StorageError::database)?;
    Ok((total, rows))
}

/// For large datasets / infinite scrolling, prefer O(log N) keyset pagination via `cursor_by`:
pub async fn list_points_after(
    db: &DatabaseConnection,
    after_id: Option<i32>,
    limit: u64,
) -> StorageResult<Vec<PointProjection>> {
    let mut cursor = PointEntity::find()
        .into_partial_model::<PointProjection>()
        .cursor_by(point::Column::Id);
    if let Some(last_id) = after_id {
        cursor.after(last_id);
    }
    cursor.first(limit.clamp(1, 200)).all(db).await.map_err(StorageError::database)
}
```

### 场景 B：鉴权身份 CRUD、消除 N+1 查询与循环内逐条 INSERT

**Before（现网代码）**：[`ng-gateway-repository/src/auth_identity.rs#L160-L208`](../../../ng-gateway-repository/src/auth_identity.rs#L160-L208)  
明明 `role`、`relation`、`casbin` 全有 Entity，却出现**三重反模式**：(1) 循环逐条 `RoleEntity::find_by_id(*id)`（N+1 查询）；(2) 手写 `DELETE FROM relation` / `DELETE FROM casbin` 忽略已有 Entity 和 `DeriveActiveEnum`；(3) 循环逐条手写 `INSERT INTO relation` / `INSERT INTO casbin`。

```rust
// Before: ng-gateway-repository/src/auth_identity.rs#L160-L206
for id in &role_ids {
    let role = RoleEntity::find_by_id(*id).one(transaction).await?...; // ❌ N+1 查询!
    if role.status != Status::Enabled { return Err(AuthError::InvalidRequest); }
}
transaction.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
    "DELETE FROM relation WHERE from_type='USER' AND from_id=? AND to_type='ROLE' AND type='contains'",
    [user_id.into()])).await?; // ❌ 硬编码表名与枚举字符串!
for id in role_ids {
    transaction.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
        "INSERT INTO relation(from_id,from_type,to_id,to_type,type) VALUES(?,'USER',?,'ROLE','contains')",
        [user_id.into(), id.into()])).await?; // ❌ 循环内逐条 INSERT!
}
```

**After（SeaORM 2.0 最佳实践）**：1 条批量校验 `SELECT` + 1 条类型安全 `delete_many` + 1 条批量 `insert_many`（注：SeaORM 2.0 修复了空迭代器 `insert_many` 的历史陷阱，且返回强类型结果）：

```rust
use crate::persistence::{
    casbin, integer_enum::Status,
    relation::{self, EntityType, RelationType},
    role,
};
use sea_orm::{ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter};

// 1) 单次批量校验全部 role_id（彻底消除 N+1）
let unique_ids: Vec<i32> = role_ids.into_iter().collect::<BTreeSet<_>>().into_iter().collect();
if !unique_ids.is_empty() {
    let enabled_count = role::Entity::find()
        .filter(role::COLUMN.id.is_in(unique_ids.clone()))
        .filter(role::COLUMN.status.eq(Status::Enabled))
        .count(transaction)
        .await
        .map_err(AuthError::storage)?;
    if enabled_count != unique_ids.len() as u64 {
        return Err(AuthError::InvalidRequest);
    }
}

// 2) 类型安全批量删除（枚举由 DeriveActiveEnum 保证与数据库一致）
relation::Entity::delete_many()
    .filter(relation::COLUMN.from_type.eq(EntityType::User))
    .filter(relation::COLUMN.from_id.eq(user_id))
    .filter(relation::COLUMN.to_type.eq(EntityType::Role))
    .filter(relation::COLUMN.r#type.eq(RelationType::Contains))
    .exec(transaction)
    .await
    .map_err(AuthError::storage)?;

// 3) 单条批量 insert_many（无需循环单插）
if !unique_ids.is_empty() {
    let models = unique_ids.into_iter().map(|role_id| relation::ActiveModel {
        from_id: Set(user_id),
        from_type: Set(EntityType::User),
        to_id: Set(role_id),
        to_type: Set(EntityType::Role),
        r#type: Set(RelationType::Contains),
        ..Default::default()
    });
    relation::Entity::insert_many(models)
        .exec_without_returning(transaction)
        .await
        .map_err(AuthError::storage)?;
}
```

### 场景 C：Upsert / 条件插入与精简字段投影（消灭 `app_sub/write.rs` 与 `app_ext.rs` 原始查询）

**Before（现网代码）**：
- [`ng-gateway-repository/src/app_sub/write.rs#L222-L234`](../../../ng-gateway-repository/src/app_sub/write.rs#L222-L234) 手写 `INSERT INTO app_sub(...) SELECT ?,?,?,? WHERE NOT EXISTS (SELECT 1 FROM app_sub WHERE app_id=?)`（根本原因竟是 `app_sub.app_id` 缺少唯一约束，又不想用 `ON CONFLICT`）；
- [`ng-gateway-repository/src/app_ext.rs#L279-L299`](../../../ng-gateway-repository/src/app_ext.rs#L279-L299) 明明已经用 `Entity::find().select_only().column(...)` 构好了查询，最后却调 `.build()` + `db.query_all_raw(statement)` 手动 `row.try_get("", "key")`！

**After（SeaORM 2.0 最佳实践）**：在迁移中为 `app_sub(app_id)` 建立唯一索引后，使用 `OnConflict::column(...).do_nothing()` 配合 SeaORM 2.0 `exec_without_returning`；读取直接用 `into_tuple` / `into_partial_model`：

```rust
// 1) app_sub 幂等条件插入：使用原生 OnConflict::do_nothing（需唯一约束 ux_app_sub_app_id）
let affected = app_sub::Entity::insert(app_sub::ActiveModel {
    app_id: Set(input.app_id),
    all_devices: Set(input.all_devices),
    device_ids: Set(ids),
    priority: Set(input.priority),
    ..Default::default()
})
.on_conflict(OnConflict::column(app_sub::Column::AppId).do_nothing().to_owned())
.exec_without_returning(tx)
.await
.map_err(StorageError::database)?;
if affected == 0 {
    return Err(NGError::ConfigurationConflict(format!(
        "northward app {} already has a saved subscription", input.app_id
    )));
}

// 2) app_ext 零原始 SQL 字段投影：直接 into_tuple，删掉 .build() + query_all_raw()
let entries: Vec<(String, Value)> = app_ext::Entity::find()
    .filter(app_ext::COLUMN.app_id.eq(app_id))
    .filter(app_ext::COLUMN.id.is_in(ids))
    .select_only()
    .column(app_ext::Column::Key)
    .column(app_ext::Column::Value)
    .into_tuple()
    .all(db)
    .await?;
```

### 场景 D：多表联表查询与关系预加载（消灭 `auth_session.rs` 四表手写 JOIN）

**Before（现网代码）**：[`ng-gateway-repository/src/persistence/auth_session.rs#L39`](../../../ng-gateway-repository/src/persistence/auth_session.rs#L39) & [`L169-L185`](../../../ng-gateway-repository/src/persistence/auth_session.rs#L169-L185)  
将 4 张表（`auth_session`, `user`, `auth_user_state`, `auth_policy_state`）的 JOIN 写成一条超长无格式字符串常量 `SESSION_QUERY`，然后通过 `query_one_raw` + 8 个硬编码列名 `row.try_get("", ...)` 手工解析。

**After（SeaORM 2.0 最佳实践）**：给 `auth_session`、`auth_user_state`、`auth_policy_state` 补齐 `#[sea_orm::model]` Entity，使用 **SeaORM 2.0 嵌套 `DerivePartialModel`**（一次 JOIN 查询直接反序列化为强类型结构体），或在复杂层级场景下使用 `Entity::load().with(...)`：

```rust
// 1) SeaORM 2.0 Dense Entity 定义（自动生成 Relation + Related + ModelEx + 强类型 COLUMN）
#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "auth_session")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub session_id: SessionId, // DeriveValueType Newtype!
    pub request_id: Uuid,
    pub user_id: i32,
    pub credential_generation: i64,
    pub created_at: i64,
    pub expires_at: i64,
    pub revoked_at: Option<i64>,
    #[sea_orm(belongs_to, from = "user_id", to = "id")]
    pub user: HasOne<super::user::Entity>,
}

// 2) 嵌套 PartialModel 强类型联表投影（零字符串列名、零手写 JOIN SQL）
#[derive(Debug, DerivePartialModel)]
#[sea_orm(entity = "auth_session::Entity")]
pub struct ActiveSessionProjection {
    pub session_id: SessionId,
    pub user_id: i32,
    pub credential_generation: i64,
    pub created_at: i64,
    pub expires_at: i64,
    #[sea_orm(nested)]
    pub user: SessionUserSlice,
}

#[derive(Debug, DerivePartialModel)]
#[sea_orm(entity = "user::Entity")]
pub struct SessionUserSlice {
    pub username: String,
    #[sea_orm(nested)]
    pub state: AuthUserStateSlice,
}

#[derive(Debug, DerivePartialModel)]
#[sea_orm(entity = "auth_user_state::Entity")]
pub struct AuthUserStateSlice {
    pub bootstrap_required: bool,
    pub generation: i64,
}

// 查询调用：编译期验证所有关联路径与字段类型
let session: Option<ActiveSessionProjection> = auth_session::Entity::find()
    .filter(auth_session::COLUMN.session_id.eq(session_id))
    .filter(auth_session::COLUMN.revoked_at.is_null())
    .inner_join(user::Entity)
    .join(JoinType::InnerJoin, user::Relation::AuthUserState.def())
    .filter(user::COLUMN.status.eq(Status::Enabled))
    .filter(
        Expr::col((auth_session::Entity, auth_session::Column::CredentialGeneration))
            .equals((auth_user_state::Entity, auth_user_state::Column::Generation)),
    )
    .into_partial_model()
    .one(db)
    .await?;
```

### 场景 E：动态多条件筛选 + 游标分页（消灭 `control_operation/list/mod.rs` 手拼 SQL 与 `INDEXED BY`）

**Before（现网代码）**：[`ng-gateway-repository/src/control_operation/list/mod.rs#L80-L201`](../../../ng-gateway-repository/src/control_operation/list/mod.rs#L80-L201)  
为了 9 个可选筛选条件 + 游标续读，手写了 120 行 `ListSql::new`（精确累加每个 SQL 片段字节数、手拼 `INDEXED BY`、调 `sqlx::AssertSqlSafe`），再配 300 行 `ListArguments` 和 `PageReceiving`！

**After（SeaORM 2.0 最佳实践）**：用 `Condition::all()` 动态组合类型安全谓词 + `cursor_by` 键集分页（彻底去掉 `INDEXED BY`、`ListSql`、`AssertSqlSafe`，由 `PRAGMA optimize` + 合理复合部分索引保证 O(log N)，并在测试中用 `EXPLAIN QUERY PLAN` 守卫计划）：

```rust
let mut cond = Condition::all();
if let Some(principal) = search.principal {
    cond = cond.add(discovery::COLUMN.principal.eq(principal));
}
if search.unresolved_only {
    cond = cond.add(discovery::COLUMN.state.is_not_in(ControlOperationState::TERMINAL));
} else if let Some(state) = search.state {
    cond = cond.add(discovery::COLUMN.state.eq(state));
}
if let Some(channel_id) = search.channel_id {
    cond = cond.add(discovery::COLUMN.channel_id.eq(channel_id));
}
if let Some(device_id) = search.device_id {
    cond = cond.add(discovery::COLUMN.device_id.eq(device_id));
}
if let Some(authority_id) = search.authority_id {
    cond = cond.add(discovery::COLUMN.authority_id.eq(authority_id));
}
if let Some(from) = search.from {
    cond = cond.add(discovery::COLUMN.created_at_key.gte(from));
}
if let Some(until) = search.until {
    cond = cond.add(discovery::COLUMN.created_at_key.lt(until));
}

let mut cursor = discovery::Entity::find()
    .inner_join(control_operation::Entity)
    .filter(cond)
    .into_partial_model::<ControlHistoryProjection>()
    .cursor_by(discovery::Column::RecordSequence);

if let Some(before_seq) = search.continuation {
    cursor.before(before_seq);
}
// 降序取 limit + 1 判断 has_more，无需手写 ORDER BY / LIMIT / INDEXED BY
let rows = cursor.last(u64::from(search.limit) + 1).all(db).await?;
```

### 场景 F：大批量分片写入（消灭手搓字符串 `ValuesPage`）

**Before（现网代码）**：[`ng-gateway-repository/src/commissioning/publication/commit/mod.rs#L421-L445`](../../../ng-gateway-repository/src/commissioning/publication/commit/mod.rs#L421-L445)  
因为 `configuration_member` 没有定义 Entity，被迫手搓了一套 `ValuesPage` 自己拼接 `"INSERT INTO configuration_member(...) VALUES (?,?,...),(?,?,...)"` 与 `Vec<sea_orm::Value>`。

**After（SeaORM 2.0 最佳实践）**：补齐 `configuration_member::Entity`，直接复用仓内已有的优秀泛型分片写入器 [`persistence::topology::Batch::insert`](../../../ng-gateway-repository/src/persistence/topology.rs#L172-L209)（或 SeaORM 2.0 原生 `Entity::insert_many(chunk).exec_without_returning(tx)`）：

```rust
let models: Vec<configuration_member::ActiveModel> = self.origins
    .into_iter()
    .map(|origin| configuration_member::ActiveModel {
        change_id: Set(change_id),
        channel_id: Set(channel_id),
        revision: Set(revision),
        device_id: Set(origin.device),
        kind: Set(origin.kind.into()),
        target_id: Set(origin.id),
        source_id: Set(Some(origin.source)),
        ordinal: Set(Some(origin.ordinal)),
        business_key: Set(origin.business_key),
        rebind: Set(origin.rebind),
        collect: Set(origin.collect),
    })
    .collect();

// 按 SQLite MAX_VARIABLE_NUMBER 自动分片批量写入，零字符串拼接
batch.insert(models).await?;
```

---

## 三、Entity、Model 与 Repository 架构深度审计

### 3.1 拆解 `ng-gateway-repository` 高达 77,007 行的真实构成

通过全目录精确统计，这 **77,007 行**代码（242 文件）的构成如下：

| 构成层级 | 文件数 | 代码行数 | 占 Crate 比例 | 诊断定性 |
| :--- | :---: | :---: | :---: | :--- |
| 测试代码（`tests/` 60 文件 + `src/` 内嵌 8 个 `#[cfg(test)]` 文件） | 68 | **32,438** | 42.1% | 大量测试本身也在用原始 SQL 造数与反向核对触发器逻辑（如 `tests/unit/installation.rs` 含 42 处原始 SQL） |
| `src/commissioning/`（不含 8 个测试文件） | 34 | **13,535** | 17.6% | **严重越界**：将草稿生命周期、差异比对、存储字节预估、候选索引缓存、发布编排等大量业务逻辑直接写进仓储层 |
| 13 个基础实体 `*/read.rs` + `read_snapshot.rs` | 13 | **6,270** | 8.1% | **重度模板浪费**：为了逐字节 `ByteLease` 与手工复刻 `DerivePartialModel`，把本应 ~600 行的查询膨胀了 **10 倍** |
| `src/control_operation/` + `src/control_authority/` | 20 | **9,364** | 12.2% | 包含 505 行 `native/mod.rs` SQLx 逃逸层、582 行 `list/mod.rs` 手拼 SQL、以及控制状态机/指纹/反馈业务规则 |
| `src/persistence/`（含 `installation/` 28 文件 + 17 个 Entity + `auth_*` + `resource_quota` + `topology`） | 57 | **9,281** | 12.1% | 安装 DDL（2,594 行含 `.sql`）+ 17 个老式 Entity + 手写鉴权/配额 CRUD |
| 其余模块（`channel_configuration`、`resource_alarm`、`engineering_publication`、`writer`、`app*` 等） | 50 | **6,119** | 7.9% | 夹杂着事务状态机、配额告警观测算法（`resource_alarm/mod.rs` 933 行）、与单写者 actor 队列 |

**核心架构诊断**：`ng-gateway-repository` 已经从“数据持久化适配层”异化成了**“裹挟了领域状态机、内存会计框架、自定义迁移引擎、与手写 SQL 拼装层的巨无霸核心层”**。如果将业务规则归还 `ng-gateway-domain` / `ng-gateway-core`，将 13 个 `*/read.rs` 回归 SeaORM 2.0 `DerivePartialModel`，将安装 DDL 迁入独立 `ng-gateway-migration`，**`ng-gateway-repository` 生产代码可从 44,569 行瘦身超过 60%（降至 ~15,000 行以内）**！

### 3.2 Entity 架构审计与 SeaORM 2.0 全面现代化方案

**现状盘点**：
- **存放边界正确**：所有 17 个 Entity 均私藏在 `ng-gateway-repository/src/persistence/` 中，[`ng-gateway-models`](../../../ng-gateway-models) 保持 0 个 `DeriveEntityModel`、不依赖任何数据库框架——这一点**严格遵循了干净架构与 `engineering.md` 规范，应继续保持**。
- **严重问题 1（Entity 覆盖率仅 23.3%）**：73 张表中仅 17 张（`action`, `app`, `app_ext`, `app_sub`, `branding`, `casbin`, `channel`, `channel_configuration`, `device`, `driver`, `engineering_asset`, `menu`, `plugin`, `point`, `relation`, `role`, `user`）有 Entity，其余 **56 张表**（含 `credentials` 甚至在 SeaQuery 里建了表却连 Entity 都没有）完全裸奔！
- **严重问题 2（全员停留在 SeaORM 1.1.4 遗留范式）**：
  - 多个实体文件头部仍保留 `//! SeaORM Entity, @generated by sea-orm-codegen 1.1.4`（如 [`persistence/channel.rs#L1`](../../../ng-gateway-repository/src/persistence/channel.rs#L1)、[`persistence/relation.rs#L1`](../../../ng-gateway-repository/src/persistence/relation.rs#L1)）；
  - 全仓 **0 处**使用 SeaORM 2.0 `#[sea_orm::model]` 紧凑实体宏与内联 `HasOne`/`HasMany`/`BelongsTo` 关系声明，手写了大量冗余 `pub enum Relation` + `impl Related<...>` 样板；
  - 全仓 **0 处**使用 SeaORM 2.0 强类型 `Entity::COLUMN` 列表达式（仍用旧版弱类型 `Column::X.eq(...)`）；
  - 仅 [`persistence/point.rs#L31`](../../../ng-gateway-repository/src/persistence/point.rs#L31) 的 `StoredBound` 使用了 `DeriveValueType`，其余大量领域强类型标识（`Uuid` / `OperationId` / `PreviewId` / `ChangeId` / `AssetDigest` / `ConfigurationRevision` / `ControlOperationState` / `SourceKind` / `Protocol`）在手写 SQL 里全部退化为裸 `String` / `i64` / `Vec<u8>`，再在每个查询点重复手写 `.to_string()`、`uuid(&row.draft_id)?`、`digest(row.intent)?`、`row.protocol.parse()?`！
  - `persistence/channel.rs#L89-L119` 甚至手写了一个奇怪的 `ActiveModel::merge_with_model` 方法，说明对 `ActiveModel` 局部更新和 `Model::into_active_model()` 的用法不规范。

**SeaORM 2.0 Entity 现代化整改方案**：
1. **统一采用 `#[sea_orm::model]` Dense Entity 语法**为全部核心表生成/定义 Entity：直接通过结构体字段上的 `#[sea_orm(has_one)]`、`#[sea_orm(has_many)]`、`#[sea_orm(belongs_to, from = "...", to = "...")]` 声明关系，自动解锁 `ModelEx`、`Entity::load().with(...)` 和强类型 `COLUMN`。
2. **用 `DeriveValueType`（支持主键与普通列，SeaORM 2.0 原生强化）统一封装核心 Newtype**：在 `persistence/types.rs` 定义 `StoredUuid<Tag>`（映射 `TEXT` 或 `BLOB(16)`）、`StoredSha256`（`BLOB(32)` 强校验长度）、`StoredRevision`（非零正整数）、`StoredTimestampMs`、`StoredBound` 等，**在驱动解码边界一次性完成反序列化与不变式校验**，彻底消灭各处散落的 `uuid(...)`、`digest(...)`、`try_from(...)` 重复防御代码。
3. **用 `DeriveActiveEnum` 覆盖全部枚举状态列**：除已有的 `integer_enum.rs`、`ConfigurationState`、`ControlVerificationState` 外，为 `Protocol`、`DraftState`、`SourceKind`、`CandidatePurpose`、`ControlOperationState`、`ControlPhase`、`QuotaChangePhase`、`FeedbackVerdict` 等全部补齐 `DeriveActiveEnum`，与表约束严格同步。
4. **用 `DerivePartialModel` 替代全部 62 个临时 `FromQueryResult` 结构体与 13 个 `*/read.rs` 手工投影器**：让 SeaORM 在编译期生成精确的 `SELECT col1, col2, ...` 投影，既杜绝 `SELECT *` 过量拉取，又杜绝列名拼写错误。

### 3.3 145 个 SQLite 触发器与数据库内嵌业务状态机反思

统计显示，安装脚本共创建了 **145 个 SQLite Trigger**（`commissioning.sql` 66 个、`control.rs` 34 个、`engineering.rs` 14 个、`auth.rs` 12 个、`base.rs` 8 个、`discovery.rs` 6 个、`resource_quota.rs` 3 个、`revocation.rs` 2 个）。

其中仅约 8 个 `updated_at` 触发器属于常见数据库工具性质，其余 **130+ 个触发器**实际上在 SQLite 内部用 SQL 重新实现了一整套：
- **存储字节实时增量记账系统**（每插入/更新/删除一行 `commissioning_*`/`configuration_*`，触发器用 `length(CAST(... AS BLOB))` 实时增减 `commissioning_storage` 单行表）；
- **不可变状态机与授权撤销联动**（如 `control_event_apply` 在插入事件后反向更新 `control_operation` 状态与配额、`retire_point_grants_update` 在修改 `point` 时级联更新/作废授权、`auth_user_credentials` 修改密码时自动推进 `generation` 并吊销 `auth_session`）。

**架构代价**：
1. **写性能放大与隐蔽锁竞争**：每次对 `point`/`action`/`commissioning_*`/`control_operation*` 的写操作都会隐式触发多张单行计数器表（`commissioning_storage`、`control_operation_capacity`、`auth_policy_state`）的写锁竞争与级联 SQL 执行。
2. **双份真相与调试黑盒**：同一套字节计费公式在 SQLite 触发器（[`commissioning.sql`](../../../ng-gateway-repository/src/persistence/installation/commissioning.sql)）和 Rust 代码（[`commissioning/storage/mod.rs`](../../../ng-gateway-repository/src/commissioning/storage/mod.rs#L114-L148)）中各写了一遍，靠 355 行的 `accounting.rs` 专门核对两边公式是否算岔！
3. **彻底锁死 SQLite 语法方言**：大量使用 SQLite 专有 `RAISE(ABORT, ...)`、`json_extract`、`typeof()`、`GLOB`、`CAST(... AS BLOB)`。

**整改方向**：将**状态机流转、事件投影、会话吊销与配额记账**全部收回到 `ng-gateway-domain` + `ng-gateway-repository` 的**显式 Rust 写事务服务**中（因为网关本身已实行单写者串行化 `BEGIN IMMEDIATE`，根本不存在多进程并发绕过应用层直接改库的场景！），数据库层仅保留**主键、外键、唯一索引、以及最基础的列非空/枚举值 `CHECK`**。

---

## 四、Storage 连接池、SQLite 配置与 Migration 机制审计

### 4.1 `ng-gateway-storage` 连接池与 SQLite PRAGMA 深度审计（重大缺陷）

审计 [`ng-gateway-storage/src/sql/sqlite.rs`](../../../ng-gateway-storage/src/sql/sqlite.rs) 与 [`ng-gateway-domain/src/settings.rs#L3448-L3556`](../../../ng-gateway-domain/src/settings.rs#L3448-L3556)，发现 **4 个严重的生产级配置缺陷**：

1. **【严重缺陷 1】`DELETE` 回滚日志 + `synchronous = EXTRA` 与读写分离双池自相矛盾**
   - 位置：[`ng-gateway-storage/src/sql/sqlite.rs#L49`](../../../ng-gateway-storage/src/sql/sqlite.rs#L49)、[`L120-L122`](../../../ng-gateway-storage/src/sql/sqlite.rs#L120-L122)、[`L134-L144`](../../../ng-gateway-storage/src/sql/sqlite.rs#L134-L144)。
   - 现状：代码专门建立了 1 个 `write_connection`（`max_connections=1`）和 1 个独立 `read_pool`（`max_read_connections=4`, `read_only=true`），这本是 SQLite **WAL 模式的黄金读写分离架构**——结果却在 `after_connect` 中强行断言 `journal_mode == "delete"` 且 `synchronous == 3 (EXTRA)`，不是就直接报错拒绝启动！
   - 后果：
     - 在 `DELETE` 模式下，**读写完全互斥**：任何写提交申请 `EXCLUSIVE` 锁时都会阻塞全部 4 条读连接；任何活跃读连接（特别是流式读）也会拖延或打断写提交！仓内文档 [`docs/architecture/engineering.md#L47`](../../../docs/architecture/engineering.md#L47) 中对“未结束的读事务拖延写提交”的如履薄冰，正是自选 `DELETE` 模式亲手制造的枷锁！
     - `synchronous = EXTRA` 在 `DELETE` 模式下每次提交除了 fsync 数据文件与 rollback journal，还要额外 fsync 父目录 inode，在工业边缘网关常见的 eMMC / SD / 工业级 Flash 上不仅写延迟飙升数倍，而且显著缩短闪存寿命。
   - **最佳实践**：切换到 **`PRAGMA journal_mode = WAL`** + **`PRAGMA synchronous = NORMAL`**（在 WAL 模式下，SQLite 官方保证 `NORMAL` 具备完整的崩溃一致性与数据库无损性；如果工业现场有极端硬件断电掉电要求要求单笔已提交事务绝对不丢，可选 **`WAL + FULL`**，依然享受完全非阻塞的读写并发，远优于 `DELETE + EXTRA`！）。

2. **【严重缺陷 2】`max_lifetime` 与 `idle_timeout` 默认值仅 5,000 ms（5 秒！）**
   - 位置：[`ng-gateway-domain/src/settings.rs#L3546-L3552`](../../../ng-gateway-domain/src/settings.rs#L3546-L3552) 与 [`ng-gateway-storage/src/sql/sqlite.rs#L126-L130`](../../../ng-gateway-storage/src/sql/sqlite.rs#L126-L130)：
     ```rust
     fn idle_timeout_default() -> u64 { 5000 }  // 5 秒！
     fn max_lifetime_default() -> u64 { 5000 }  // 5 秒！
     ```
   - 后果：在 `sqlx-sqlite` 中，**每条物理 SQLite 连接绑定 1 条独立 OS 原生线程、1 份 SQLite Page Cache、以及 1 份 Prepared Statement Cache**。将 `max_lifetime` 设为 5 秒意味着：**哪怕网关正常持续运行，每 5 秒就会强制销毁并重建全部物理连接与 OS 线程**，持续清空页面缓存和预编译语句缓存，并反复执行 `after_connect` 里的 3 次 `PRAGMA` 查询 + `CREATE TEMP VIEW`！这大概率是早年误把网络数据库 `timeout` 拷贝到了 `idle_timeout`/`max_lifetime`！
   - **最佳实践**：对于嵌入式本地 SQLite 文件连接池，**不应设置 5 秒短生命周期**：
     - 写连接池（`max_connections(1)`）：`min_connections(1)`、`idle_timeout(None)`、`max_lifetime(None)`（常驻不回收，最大化保留 Page Cache 与 Statement Cache；异常断开时由连接池健康检查重建）。
     - 读连接池（`max_connections(4..8)`）：`idle_timeout(Some(Duration::from_secs(300)))`（5 分钟）、`max_lifetime(Some(Duration::from_secs(1800)))` 或 `None`（结合退出/回收前执行 `PRAGMA optimize`）。

3. **【缺失项】缺少关键 SQLite 性能与统计 PRAGMA**
   - 未配置 `PRAGMA cache_size = -16000`（如 16 MiB/连接，替代默认仅 ~2 MiB）；
   - 未配置 `PRAGMA temp_store = MEMORY`（避免排序、CTE、子查询在边缘存储上生成临时文件 I/O）；
   - 未配置 `PRAGMA wal_autocheckpoint = 1000` 与 `PRAGMA journal_size_limit = 67108864`（限制 WAL 文件无限膨胀，适配边缘网关有限磁盘空间）；
   - **完全未调用 `PRAGMA optimize`**（导致前述 `INDEXED BY` 反模式滋生）。在读/写连接初始化完成后可执行一次 `PRAGMA optimize = 0x10002`（SQLite 3.46+ 官方推荐的建连轻量初始化模式），并在后台定期（如每数小时）或优雅停机 `close()` 前执行 `PRAGMA optimize`。

4. **【推荐标准连接初始化示例（零 Fork，纯上游 SeaORM 2.0 + SQLx）】**：
```rust
use sea_orm::{
    sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
    DatabaseConnection, SqlxSqliteConnector,
};
use std::{path::Path, time::Duration};

fn base_options(path: &Path, read_only: bool, busy_timeout_ms: u64) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(!read_only)
        .read_only(read_only)
        .journal_mode(SqliteJournalMode::Wal)
        // 工业边缘设备如要求单笔事务绝对抗硬件掉电可选 Full，常规场景选 Normal
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(true)
        .busy_timeout(Duration::from_millis(busy_timeout_ms))
        .pragma("temp_store", "MEMORY")
        .pragma("cache_size", "-16000")          // 16 MiB page cache
        .pragma("journal_size_limit", "67108864") // 64 MiB WAL ceiling
        .pragma("wal_autocheckpoint", "1000")
        .statement_cache_capacity(256)
}

pub async fn open_sqlite_pools(
    path: &Path,
    max_readers: u32,
    busy_timeout_ms: u64,
) -> Result<(DatabaseConnection, DatabaseConnection), sea_orm::DbErr> {
    // 1) 单连接常驻写池：串行化写锁，彻底规避多线程 SQLITE_BUSY 踩踏
    let writer_pool = SqlitePoolOptions::new()
        .min_connections(1)
        .max_connections(1)
        .acquire_timeout(Duration::from_millis(busy_timeout_ms))
        .idle_timeout(None)
        .max_lifetime(None)
        .connect_with(base_options(path, false, busy_timeout_ms))
        .await
        .map_err(|e| sea_orm::DbErr::Conn(sea_orm::RuntimeErr::SqlxError(e.into())))?;

    // 2) 多连接只读池：WAL 模式下完全无锁并发读，互不阻塞写者
    let reader_pool = SqlitePoolOptions::new()
        .max_connections(max_readers.clamp(2, 16))
        .acquire_timeout(Duration::from_millis(busy_timeout_ms))
        .idle_timeout(Some(Duration::from_secs(300)))
        .max_lifetime(None)
        .connect_with(base_options(path, true, busy_timeout_ms))
        .await
        .map_err(|e| sea_orm::DbErr::Conn(sea_orm::RuntimeErr::SqlxError(e.into())))?;

    Ok((
        SqlxSqliteConnector::from_sqlx_sqlite_pool(writer_pool),
        SqlxSqliteConnector::from_sqlx_sqlite_pool(reader_pool),
    ))
}
```

### 4.2 自建 `persistence/installation` 哈希冻结机制 vs 标准 `sea-orm-migration`

**现网机制剖析**（[`ng-gateway-repository/src/persistence/installation/mod.rs#L26-L185`](../../../ng-gateway-repository/src/persistence/installation/mod.rs#L26-L185)）：
- 全仓 **未使用 `sea-orm-migration`**。
- 建表逻辑割裂为两套：16 张老表用 SeaQuery `Table::create()`（`tables/*.rs` + 自定义宏 `UnseedableInitializer` / `SeedableInitializer`），57 张新表用纯字符串 SQL（`control.rs` 475 行、`commissioning.sql` 631 行、`resource_quota.rs` 143 行、`discovery.rs` 103 行等）。
- 启动校验机制：遍历 `sqlite_schema` 最多 292 个对象计算 SHA-256，与源码硬编码常量 `EXPECTED_SCHEMA_HASH = "4bcee51e..."` 与 `FORMAT_ID = "ng-gateway.sqlite.4"` 比对；**不匹配直接拒绝启动**，报错：`"boot database does not match this executable; create a fresh database"`！
- **致命缺陷**：
  1. **工业现场零原地升级能力**：边缘网关部署在变电站/工厂后，不可能每次版本迭代增加一列或一张表就要求运维“删库重新配置所有通道、设备、点位与工程资产”！
  2. **研发迭代极度脆弱**：哪怕调整一条注释空白、增删一个索引，都会改变 `sqlite_schema` 的 `sql` 文本哈希，导致全量哈希测试与手工基线维护噩梦。
  3. **无法支持回滚与分步数据迁移**。

**零妥协整改方案：迁移到标准 `sea-orm-migration`**
1. 新建独立 workspace crate `ng-gateway-migration`（依赖 `sea-orm-migration = "2.0"`），遵循官方 `MigratorTrait` 架构：
   - `m20260101_000001_baseline_core.rs`（基础拓扑、用户、角色、菜单、驱动、插件、App，全部用 SeaQuery `Table::create` / `Index::create` 编写）；
   - `m20260101_000002_auth_and_session.rs`、`m20260101_000003_control_authority_and_ops.rs`、`m20260101_000004_commissioning.rs`、`m20260101_000005_quota_and_alarms.rs`、`m20260101_000006_seed_defaults.rs`；
   - 后续任何 Schema 演进严格以新的时间戳 Migration 增量演进，实现 `up()`（以及可行的 `down()`），由标准 `seaql_migrations` 表记录迁移历史。
2. 保留有益的完整性检查（保留 `gateway_boot` 记录 `installation_id` 与创建元数据；启动时执行轻量 `PRAGMA quick_check(1)`，必要时校验外键），但**彻底废除硬编码 `EXPECTED_SCHEMA_HASH` 冻结拒绝机制**。
3. 在应用启动组合根（`ng-gateway-storage` / `ng-gateway-app`）通过 `Migrator::up(&writer_db, None).await?` 在单写者连接上原子执行待应用迁移（SeaORM 2.0 支持每个迁移独立事务，且支持 `run_cli_with_connection` 定制 SQLite 选项）。
4. 开发测试环境可额外利用 SeaORM 2.0 新增的 **Entity-First Schema Sync**（`db.get_schema_builder().register(Entity).sync(&db).await`）快速构造内存测试库，无需在单元测试里手写上百条 `CREATE TABLE`。

---

## 五、事务、锁、流式查询与本地 Fork 因果深度剖析

### 5.1 事务边界与锁模式审计

仓内同时存在 `begin_writer()`（28 处）与裸 `.begin()`（29 处），暴露出 **3 个显著问题**：

1. **10 处生产写事务漏用 `begin_writer`（退化为 `BEGIN DEFERRED`）**：
   - 虽然 [`persistence/mod.rs#L42-L50`](../../../ng-gateway-repository/src/persistence/mod.rs#L42-L50) 已经优雅地封装了使用 SeaORM 2.0 `SqliteTransactionMode::Immediate` 的 `begin_writer`，但以下 **10 处写命令** 却绕过 `begin_writer` 直接调用了默认 `DEFERRED` 模式的 `db.begin().await`：
     - [`app_ext.rs#L334`](../../../ng-gateway-repository/src/app_ext.rs#L334)
     - [`revocation.rs#L217`](../../../ng-gateway-repository/src/revocation.rs#L217)
     - [`control_operation/mod.rs#L604`](../../../ng-gateway-repository/src/control_operation/mod.rs#L604)（为弥补 `DEFERRED`，被迫多发一条脏 SQL `UPDATE control_operation_capacity SET used_operations=used_operations WHERE singleton=1` 抢写锁！）
     - [`app/configuration.rs#L232`](../../../ng-gateway-repository/src/app/configuration.rs#L232)、[`#L288`](../../../ng-gateway-repository/src/app/configuration.rs#L288)
     - [`app/mod.rs#L120`](../../../ng-gateway-repository/src/app/mod.rs#L120)
     - [`app/queue_quota.rs#L445`](../../../ng-gateway-repository/src/app/queue_quota.rs#L445)、[`#L514`](../../../ng-gateway-repository/src/app/queue_quota.rs#L514)
     - [`persistence/resource_quota.rs#L361`](../../../ng-gateway-repository/src/persistence/resource_quota.rs#L361)、[`#L419`](../../../ng-gateway-repository/src/persistence/resource_quota.rs#L419)
   - 此外，[`auth_identity.rs#L63`](../../../ng-gateway-repository/src/auth_identity.rs#L63) 与 [`control_authority/configuration/mod.rs#L116`](../../../ng-gateway-repository/src/control_authority/configuration/mod.rs#L116) 仍残留历史 `UPDATE ... SET x=x WHERE id=1` 伪写锁升级 hack！
   - **整改方案**：将 `begin_writer` 提升为 `SqliteWriter` 内部统一开启写事务的唯一入口，由 `WriteCommand::execute(&self, tx: &DatabaseTransaction)` 直接接收已处于 `BEGIN IMMEDIATE` 的事务引用，既消除 10 处漏用风险，又删掉所有伪写 `UPDATE` hack 与手工 `commit`/`rollback` 样板！

2. **事务内执行重 CPU / JSON 序列化与重复系统表查询**：
   - [`control_authority/configuration/mod.rs#L179-L202`](../../../ng-gateway-repository/src/control_authority/configuration/mod.rs#L179-L202) 在写事务循环内逐条计算完整拓扑指纹 `configuration_fingerprint`、逐条 `json_copy`、逐条 `append_event`、逐条 `UPDATE`；
   - [`commissioning/mod.rs#L278-L291`](../../../ng-gateway-repository/src/commissioning/mod.rs#L278-L291) 在持有 `TransactionStream` 连接锁的循环内逐行解析 `serde_json::Value`（`row.json("driver_config")`）；
   - [`persistence/topology.rs#L34`](../../../ng-gateway-repository/src/persistence/topology.rs#L34) 每次 `Batch::new` 都在写事务中查询一次 `pragma_compile_options`。

3. **N+1 查询与循环内单条写入实证清单**：

| 位置 | 反模式类型 | 现状说明 | 最佳实践整改 |
| :--- | :--- | :--- | :--- |
| [`auth_identity.rs#L172-L189`](../../../ng-gateway-repository/src/auth_identity.rs#L172-L189) | N+1 查询 + 循环单插 | `for id in &role_ids { RoleEntity::find_by_id }` + `for id in role_ids { INSERT INTO relation }` | 单条 `is_in` `count()` + `relation::Entity::insert_many` |
| [`auth_identity.rs#L195-L208`](../../../ng-gateway-repository/src/auth_identity.rs#L195-L208) | 循环单插 | `for permission in permissions { INSERT INTO casbin }` | `casbin::Entity::insert_many` |
| [`control_authority/configuration/mod.rs#L124-L135`](../../../ng-gateway-repository/src/control_authority/configuration/mod.rs#L124-L135) | N+1 查询 | `for id in channel_ids { SELECT * FROM control_authority_route_binding WHERE channel_id=? }` + 内层逐个 `ensure_unoccupied` | 单条 `channel_id.is_in(channel_ids)` 查询 + 单条 `authority_id.is_in(...)` 校验占用 |
| [`control_authority/configuration/mod.rs#L180-L202`](../../../ng-gateway-repository/src/control_authority/configuration/mod.rs#L180-L202) | N+1 读 + 循环单改 | `for previous in previous_routes { read_route; append_event; UPDATE route_binding }` | 批量预读 `device_id.is_in(...)`，事务外算指纹，事务内批量 `insert_many` 事件 |
| [`engineering_publication/mod.rs#L385-L396`](../../../ng-gateway-repository/src/engineering_publication/mod.rs#L385-L396) | 循环单插 | `for digest in dependencies { INSERT INTO engineering_publication_dependency }` | `engineering_publication_dependency::Entity::insert_many` |
| [`control_operation/recovery.rs#L107-L115`](../../../ng-gateway-repository/src/control_operation/recovery.rs#L107-L115) | N+1 查询 | 外层查出 ID 列表后 `for row in rows { required(&transaction, id) }` 逐条再查整行 | 直接在首次查询中通过 `DerivePartialModel` / `Entity::find` 一次投影完整所需列 |
| [`channel_configuration/write_change.rs#L63-L65`](../../../ng-gateway-repository/src/channel_configuration/write_change.rs#L63-L65) | N+1 查询 | `for id in related { ChannelTopology::channel(&read, *id).await? }` 逐个通道加载整棵拓扑 | 使用 SeaORM 2.0 `channel::Entity::load().filter(channel::COLUMN.id.is_in(related)).with((device::Entity, point::Entity)).all(&read)` 批量预加载 |

### 5.2 流式查询（`TransactionStream` / `stream_raw`）审计

生产代码共有 **10 处 `.stream_raw(...)`** 与 **1 处 `.stream(...)`**（[`commissioning/verification/mod.rs#L98`](../../../ng-gateway-repository/src/commissioning/verification/mod.rs#L98)）。
- **值得肯定的纪律**：大部分流式读取（如 [`commissioning/candidates/mod.rs#L222-L246`](../../../ng-gateway-repository/src/commissioning/candidates/mod.rs#L222-L246)、[`commissioning/publication/scope.rs#L114-L185`](../../../ng-gateway-repository/src/commissioning/publication/scope.rs#L114-L185)）都限制了行数/字节上限，并尽量在 `TransactionStream` 释放、短读事务结束后再做外层处理。
- **存在的隐患与根治**：
  1. [`third-party/sea-orm/src/database/stream/transaction.rs#L24-L30`](../../../third-party/sea-orm/src/database/stream/transaction.rs#L24-L30) 明确指出：`TransactionStream` 通过自引用持有 `MutexGuard<'a, InnerConnection>`，不仅 `!Send`，且在流存活期间独占物理事务连接锁；
  2. 在当前 `DELETE` 日志模式下，任何流式读事务都会阻塞单写者的 COMMIT；
  3. **根治之道**：切换至 **WAL 模式**（彻底解除读流对写的阻塞）+ 对分页列表全面改用 **SeaORM `cursor_by` 有限页批读（`all()`）**，仅对真正需要顺序扫描万级快照计算摘要的场景（如 `scope.rs` 计算证据 Transcript）保留类型安全的 `Select::stream(&read_tx)`，同时严禁在流循环内做重 JSON 反序列化（修复 `commissioning/mod.rs#L287`）。

### 5.3 本地 Fork 深度因果剖析：`third-party/sea-orm` 与 `third-party/sqlx-sqlite`

这是本次审计最核心的架构解耦发现。查看 [`Cargo.toml#L106-L115`](../../../Cargo.toml#L106-L115) 的 `[patch.crates-io]`：

```toml
sea-orm = { path = "./third-party/sea-orm" }
sqlx-sqlite = { path = "./third-party/sqlx-sqlite" }
```

经逐文件源码核查，这两个重量级第三方数据库 fork 的**全部私有改动及其与仓储层反模式的因果链**如下：

1. **`third-party/sea-orm`（基于上游 `2.0.4`）**：
   - **真实私有改动仅 1 项**：在 [`third-party/sea-orm/src/database/transaction.rs#L200-L230`](../../../third-party/sea-orm/src/database/transaction.rs#L200-L230) 新增了私有逃逸方法 `DatabaseTransaction::with_sqlite_connection`（注：`SqliteTransactionMode`、`TransactionOptions`、`begin_with_options`、`QueryResult::try_as_sqlite_row` 均为上游 SeaORM 2.0.4 原生提供！）。
   - **生产调用点仅 6 处**：全部位于 [`control_operation/native/mod.rs`](../../../ng-gateway-repository/src/control_operation/native/mod.rs)（3 处）、[`control_operation/history/mod.rs`](../../../ng-gateway-repository/src/control_operation/history/mod.rs)（2 处）和 [`control_authority/fingerprint.rs`](../../../ng-gateway-repository/src/control_authority/fingerprint.rs)（1 处）。
   - **为什么被迫 fork `sea-orm`？** 仅仅因为这 3 个模块想在 SeaORM 事务内绕过 SeaORM、直接把带有私有 `.retain_data(&owner)` 的 `SqliteArguments` 喂给魔改版 `sqlx-sqlite`！
   - **结论**：**零理由保留该 fork！** 回归标准 SeaORM 2.0 查询后，`third-party/sea-orm` 可 **100% 立即删除**，恢复 crates.io 官方 `sea-orm = "2.0.4"`。

2. **`third-party/sqlx-sqlite`（基于上游 `0.9.0`）**：
   - **反向依赖业务层 Crate**：[`third-party/sqlx-sqlite/Cargo.toml#L203-L204`](../../../third-party/sqlx-sqlite/Cargo.toml#L203-L204) 直接依赖 `ng-gateway-runtime = { path = "../../ng-gateway-runtime" }`！导致一个本应通用的底层数据库驱动强耦合了网关内部运行时。
   - **核心私有改动**：在 `options/mod.rs`、`arguments.rs`、`row.rs`、`connection/{establish,execute,mod,transport,worker}.rs` 等 9 个文件中植入了：
     - `SqliteConnectOptions::{admitted_on, max_value_bytes, max_result_rows, max_result_bytes, row_data_budget}`；
     - `SqliteArguments::retain_data(&Shared<DataLease>)`；
     - `SqliteResultLimitError::{Rows, Bytes, RetainedData}`。
   - **灾难性的架构多米诺骨牌**：
     ```
     为防 OOM 在 sqlx-sqlite 驱动内强行植入逐字节 ByteBudget/DataLease 记账
       ──▶ SeaORM 的 Statement / Entity::find 无法透传 DataLease
         ──▶ 被迫在 13 个基础实体 */read.rs 中彻底抛弃 SeaORM，直调 get_sqlite_connection_pool() + sqlx::query_with（+6,270 行样板）
         ──▶ 被迫 fork third-party/sea-orm 添加 with_sqlite_connection() 事务逃逸舱（+505 行 control_operation/native）
         ──▶ 被迫在 ng-gateway-web/src/api/boot/plugin/receiver.rs 等处人工复刻 DerivePartialModel 解码顺序
         ──▶ 彻底失去升级上游 sqlx / sea-orm 的能力，且背负 2 个巨型 vendor 目录的维护成本！
     ```
   - **标准且优雅的替代方案（零 Fork 达成同等内存安全边界）**：
     1. **查询侧硬上限**：所有列表/分页接口通过 SeaORM 强制校验 `LIMIT <= 200`（游标分页/页大小硬上限），绝不发出无界 `SELECT`；
     2. **SQLite 原生值体积限制**：如果确实需要限制单列最大体积，SQLite 原生提供 `SQLITE_LIMIT_LENGTH`（可在上游 `sqlx` `after_connect` 中通过 `connection.lock_handle().await?` + `libsqlite3_sys::sqlite3_limit` 或在写入口校验实现，无需 fork 整个 `sqlx-sqlite`）；
     3. **连接池并发与请求级背压**：通过固定连接数（1 写 + 4~8 读）+ Web 层请求并发信号量 + 响应体/请求体体积上限（Actix-web payload limit）控制整体内存峰值，配合 `jemalloc` 分配器即可将网关内存牢牢锁在确定性上限内，**完全不需要把内存会计入侵到每条 SQL 参数的 `size_of::<i32>()`**！

---

## 六、实事求是：现有架构中做得很好的部分

在零妥协批评反模式的同时，必须客观肯定团队在以下方面展现出的优秀工程素养，重构时应**保留并放大**这些优点：

1. **极其严格的架构分层隔离**：经全仓生产代码扫描，**0 条 SQL、0 个 `DeriveEntityModel` 泄漏到 `ng-gateway-web`、`ng-gateway-core`、`ng-gateway-domain` 或 `ng-gateway-models`**。所有数据库细节被 100% 封装在 `ng-gateway-repository` 与 `ng-gateway-storage` 内，领域层保持完全纯净。
2. **单写者串行化模型与 OS 级安装锁设计精良**：[`ng-gateway-storage/src/installation.rs`](../../../ng-gateway-storage/src/installation.rs) 使用独立的 `.gateway-lock` 文件锁（`O_NOFOLLOW | O_NONBLOCK` + 防硬链/软链绕过）防止多进程同时写入同一 SQLite 文件；[`SqliteWriter`](../../../ng-gateway-repository/src/writer/mod.rs) 在进程内对写操作进行统一排队调度，非常适合 SQLite 单写者模型。
3. **率先落地 SeaORM 2.0 `SqliteTransactionMode::Immediate`**：[`persistence/mod.rs#L42-L50`](../../../ng-gateway-repository/src/persistence/mod.rs#L42-L50) 的 `begin_writer` 准确使用了 SeaORM 2.0 原生 `TransactionOptions { sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate), .. }`，方向完全正确，只需推广覆盖全部写路径。
4. **几处高水准的 SeaORM 局部典范**：
   - [`persistence/integer_enum.rs`](../../../ng-gateway-repository/src/persistence/integer_enum.rs) 用声明宏批量生成带 `DeriveActiveEnum` 与领域枚举双向 `From` 的存储枚举，整洁优雅；
   - [`persistence/point.rs#L29-L76`](../../../ng-gateway-repository/src/persistence/point.rs#L29-L76) 的 `StoredBound` (`DeriveValueType`) 完美示范了如何用精确编码避开 SQLite REAL 精度陷阱；
   - [`persistence/topology.rs#L172-L209`](../../../ng-gateway-repository/src/persistence/topology.rs#L172-L209) 的 `Batch::insert` 按 `MAX_VARIABLE_NUMBER` 自动分片调用 `A::Entity::insert_many(...).exec_without_returning(self.db)`，是仓内批量写入的标杆；
   - [`app_ext.rs#L337-L350`](../../../ng-gateway-repository/src/app_ext.rs#L337-L350) 是全仓唯一且规范的 `OnConflict::columns(...).update_column(...)` Upsert 实现。
5. **参数化绑定纪律与查询计划回归意识**：即便在手写 SQL 区域，用户输入值也普遍使用 `?` 占位符或 `raw_sql!` 绑定，未发现直接将原始用户字符串拼进 `WHERE` 字面量的低级注入漏洞；且 `commissioning/read/directory.rs` 引入 SQLite VM 指令步数 + `EXPLAIN QUERY PLAN` 回归测试的理念非常好（只需保留该测试机制，去掉生产 SQL 里的 `INDEXED BY`）。

---

## 七、分优先级整改路线图（P0 / P1 / P2）

### P0（立即执行：止血、释放性能与消除锁缺陷）
1. **修复 `ng-gateway-domain/src/settings.rs` SQLite 池灾难默认值**：将 `max_lifetime_default` 从 `5000ms` 改为 `None`（常驻连接），`idle_timeout_default` 对读池设为 `300_000ms`（5 分钟）、写池设为 `None`，立刻消除每 5 秒重建 OS 线程与清空 SQLite 缓存的性能黑洞。
2. **切换 SQLite 运行模式为 `WAL` + `synchronous = NORMAL`（或按需 `FULL`）**：修改 [`ng-gateway-storage/src/sql/sqlite.rs`](../../../ng-gateway-storage/src/sql/sqlite.rs)，补充 `temp_store = MEMORY`、`cache_size = -16000`、`wal_autocheckpoint = 1000`、`journal_size_limit`，接入 `PRAGMA optimize` 生命周期调用。
3. **统一写事务入口为 `BEGIN IMMEDIATE`**：将全部 10 处漏用 `begin_writer` 的写路径收敛到 `SqliteWriter` 统一托管的 `BEGIN IMMEDIATE` 事务中，删除 `auth_identity.rs#L63`、`control_operation/mod.rs#L606`、`control_authority/configuration/mod.rs#L116` 的伪写锁升级 hack。
4. **修复 6 处实证 N+1 查询与循环单条写**：优先改造 `auth_identity.rs`、`control_authority/configuration/mod.rs`、`engineering_publication/mod.rs`、`control_operation/recovery.rs`、`channel_configuration/write_change.rs`。

### P1（核心架构重塑：去 Fork、建 Migration、消灭常规手写 SQL）
1. **引入独立 `ng-gateway-migration` Crate**：采用标准 `sea-orm-migration` + SeaQuery DDL 管理全部表与索引，取代 `persistence/installation/` 的哈希冻结机制（实现工业现场安全原地升级）。
2. **补齐全部 56 张缺失表的 SeaORM 2.0 `#[sea_orm::model]` Entity**，并将已有 17 张老表升级为 2.0 Dense Entity + 强类型 `COLUMN` + `DeriveValueType` Newtype。
3. **彻底重写 13 个 `*/read.rs` 与 `auth_*` / `app_sub` / `app_ext` / `resource_alarm` / `resource_quota`**：全面采用 `DerivePartialModel`、`Entity::find`、`Entity::load().with(...)`、`cursor_by`、`on_conflict`、`insert_many`，预计**净删 6,000~8,000 行手写 SQL 与手工解码样板**。
4. **移除 `third-party/sea-orm` 与 `third-party/sqlx-sqlite` 两个本地 Fork**：解除 `sqlx-sqlite -> ng-gateway-runtime` 反向耦合，回归 crates.io 官方依赖，用标准 `LIMIT` + 投影裁剪 + 请求/连接并发限制替代驱动级逐字节 `ByteBudget`。

### P2（深层领域瘦身：去 `INDEXED BY`、去业务 Trigger、拆解巨型仓储）
1. **拔除全部 7 处生产 `INDEXED BY`**：拆分 `commissioning_draft` 与快捷编辑历史表（或优化复合覆盖索引）+ 依赖 `PRAGMA optimize`，在集成测试中保留 `EXPLAIN QUERY PLAN` 与 VM 步数防退化回归。
2. **逐步回收 130+ 业务触发器与仓储层业务状态机**：将 `commissioning_storage` 字节记账、`control_operation` 事件投影、`auth_user_credentials` 联动从 SQLite Trigger 收回 `ng-gateway-domain` / `ng-gateway-core` 的显式服务与事务编排中；将 `commissioning_intent` 位图 JSON 正规化为关系表。
3. **精简 `writer_identity` TEMP View 探针**：在单一进程写连接 + `WAL` + 标准事务错误传播下重新评估是否仍需 `gateway_writer_witness` / TEMP View 机制，消除不必要的 `AssertSqlSafe`。

---

## 八、需要用户拍板的关键架构决策

在启动大规模重构前，以下 **5 项关键架构决策**需要项目所有者明确拍板：

1. **数据库后端长期战略**：`ng-gateway` 未来是**永久仅以 SQLite 作为唯一嵌入式存储引擎**，还是有计划支持 **PostgreSQL / MySQL**（例如集群版或高规格工控机外接数据库）？
   - *影响*：如果未来需要多后端，则必须彻底清除全部 SQLite 方言（`STRICT`/`WITHOUT ROWID`/Trigger `RAISE`/`json_extract`/`unixepoch()`）并 100% 走 SeaORM 2.0 + SeaQuery；如果明确只做 SQLite 嵌入式，则可在 100% 用 SeaORM 2.0 覆盖 CRUD/联表/分页/迁移的前提下，有节制地保留少量 SQLite 优化能力（如 `WITHOUT ROWID`、WAL PRAGMA）。
2. **是否批准废弃“驱动级逐字节 `ByteBudget`/`DataLease` 追踪”，以换取彻底删除 `third-party/sea-orm` 和 `third-party/sqlx-sqlite` 本地 Fork？**
   - *权衡*：继续保留驱动级逐字节记账意味着**永远无法摆脱这两个本地 fork 与 6,270+ 行 SQLx 旁路读代码**；改用“连接数上限 + 查询 `LIMIT` 上限 + 强类型投影裁剪 + Actix 请求/响应上限 + `SQLITE_LIMIT_LENGTH`”可获得更简洁可维护、且在工程上同样可控的内存上界。
3. **SQLite 持久化与并发模式拍板**：是否同意废除 `DELETE + EXTRA`，切换为 **`WAL + NORMAL`**（最佳边缘性能与并发，抗进程崩溃无损）或 **`WAL + FULL`**（牺牲少量写延迟换取极端断电场景下单笔已提交事务零丢失，同时依然享有完全无阻塞读写并发）？
4. **Schema 演进策略拍板**：是否废除当前 `EXPECTED_SCHEMA_HASH` 冻结校验（老版本升级只能删库重装），全面启用 **`sea-orm-migration` 版本化增量原地升级**？
5. **145 个 SQLite Trigger 的归属拍板**：是否同意将“存储字节实时核算”和“控制/鉴权业务状态机”从 SQLite 触发器迁移回 Rust 领域层 + 显式 `BEGIN IMMEDIATE` 写事务，数据库层回归简洁的 PK / FK / UNIQUE / 基础 CHECK 约束？
