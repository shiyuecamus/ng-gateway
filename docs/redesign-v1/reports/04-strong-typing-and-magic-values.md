# ng-gateway 深度架构审计报告 — 维度 4：强类型建模与魔法值治理

> **审计范围**：全仓 51 个首方 Rust crate（排除 `third-party/`、`target/` 与测试目录后共 1,733 个生产 `.rs` 文件），重点覆盖 `ng-gateway-models`、`ng-gateway-domain`、`ng-gateway-contracts`、`ng-gateway-sdk`、`ng-gateway-repository`、`ng-gateway-core`、`ng-gateway-web`、`ng-gateway-protocols/*`、`ng-gateway-southward/*`、`ng-gateway-northward/*`、`ng-gateway-xtask`。
>
> **设计原则**：零妥协领域建模（Parse, Don't Validate / Make Illegal States Unrepresentable）。不迁就向前兼容、不做 re-export 别名垫片，直接指向语义最精准、编译期消灭非法状态的长期目标架构；同时实事求是肯定仓内已经达到行业高水准的模块，避免制造无意义的 Newtype 样板。

---

## 1. 执行摘要

`ng-gateway` 的类型系统呈现出典型的**“高水位新岛屿 + 广袤原始类型旧大陆”的二元割裂状态**。

在较新构建的子系统（`ng-gateway-models/src/identity.rs`、`generation.rs`、`change.rs`、`query.rs`、`value/range.rs`、`control/` 以及 `ng-gateway-protocols/iec104`）中，团队已经展现出一流的 Rust 类型驱动设计能力：拥有带 `compile_fail` doctest 防串位的 `ChannelId`/`DeviceId`/`PointId`/`ActionId`/`AppId`、防溢出的 `ActivationGeneration`/`ConfigEpoch`/`SessionEpoch`、语义清晰的三态 `Patch<T>`/`NullablePatch<T>`、无非法状态的 `PageWindow`、以及系统化使用 `num_enum` + `bitfield-struct` 的 IEC 104 协议核。

然而，这些强类型资产**几乎没有向仓内主干层扩散**，导致当前存在 6 类系统性架构债务：

1. **强类型 ID“孤岛化”与 SeaORM 断层**：`ChannelId` 等 5 个 ID Newtype 仅在控制子系统约 50 个文件中使用，`ng-gateway-contracts` 和 `ng-gateway-web` 中采用率为 **0%**，全仓 SeaORM 实体仅 **1 处**使用 `DeriveValueType`（`StoredBound`）。与此同时，生产代码中仍残留 `channel_id: i32` **178 处**、`device_id: i32` **151 处**、`app_id: i32` **148 处**、`point_id: i32` **69 处**，`driver_id`/`plugin_id`/`user_id`/`role_id` 甚至连 Newtype 定义都没有，跨边界被迫写大量 `.try_into()` / `i32::from()` 胶水代码。
2. **PATCH 三态治理四分五裂，且存在静默反序列化缺陷**：`ng-gateway-models/src/change.rs` 已定义标准 `Patch<T>` / `NullablePatch<T>`，但 `ng-gateway-web` 刚解出 `NullablePatch<T>` 就通过 `nullable_update()` **降级回 `Option<Option<T>>`** 传给 `domain`；而 `ng-gateway-domain` 内部并存 **4 套互不兼容的三态机制**，其中 `UpdateRole`、`UpdateDriver`、`UpdateApp` 的 `Option<Option<T>>` 字段甚至**缺失 `serde_with::rust::double_option` 和 `#[serde(default)]`**，若经 Serde 反序列化会直接混淆 `null` 与缺省！
3. **违反本仓自身宪章（`versions-and-digests.md` 规则 4）的 JSON 字符串键判定**：尽管规则 4 明令禁止“转成 JSON 后再用字符串键决定资格”，生产代码（不含 `xtask`）仍有 **85 处** `.get("...")` 字符串键判定，甚至出现**把强类型结构体 `serde_json::to_value(sample)` 转回 `Value` 后再 `.remove("value")` / `.get("origin")` 做 OPC UA 回读裁决**（`readback/mod.rs`）的典型反模式；`ng-gateway-xtask` 的资格验收器自身也有 **307 处** `.get("...")` 和 **1,311 处** `serde_json::Value`。
4. **物理量裸数值泛滥与“Validate, Don't Parse”回退**：生产代码中带时间/字节/容量语义的字段有 **1,406 处**使用裸数值（`usize` 596、`u64` 562、`u32` 113、`i64` 90、`f64` 32），仅 **29 处**使用 `Duration`。`ConnectionPolicy`、`RetryPolicy`、`DriverArtifactIdentity`、`UpdateApp.expected_revision`、`ResetUserPassword.new_password` 均暴露公开原始字段并依赖运行期 `.validate()`。
5. **平铺多 `bool` / 多 `Option<T>` 导致非法状态可构造**：全仓扫描出 **86 个**含 ≥3 个 `bool` 字段、**93 个**含 ≥6 个 `Option<T>` 字段的结构体。典型如 `CoWork`（14/25 `Option`）、`WifiStaStatus`（`connected: bool` + 13 `Option`）、`ApStatus`（`active: bool` + 9 `Option`）、`Channel.collection_type + period: Option<u32>`、`alarm_monitor::Task`（`started + running + failure`），大量阶段不变量被迫下沉到运行期分支守卫。
6. **严重的跨层类型镜像漂移**：`OsType`/`OsArch` 在 4 个 crate 中定义了 **4 份独立拷贝**；`Status`/`CollectionType`/`ReportType`/`AccessMode`/`DataPointType` 在 `domain`/`sdk`/`repository` 间存在 **3 份拷贝**；`network.rs` 的 ~20 个类型与 `engineering_goose_publication.rs` 的 ~10 个类型在 `domain` 与 `contracts` 间逐字复制；32 字节 SHA-256 摘要在 6 个 crate 中重复造了 **9 种独立包装类型**。

---

## 2. 全仓统计与热点地图

### 2.1 全仓量化体检总览（仅统计首方生产代码，排除 `third-party/` 与测试）

| 审计指标 | 量化统计 | 核心热点分布 |
|---|---|---|
| 首方生产 `.rs` 文件总数 | **1,733**（含测试共 2,433） | 51 个工作区首方 crate |
| 裸整数 ID 字段声明（`channel_id`/`device_id`/`app_id`/`point_id`/`driver_id`/`user_id`/`plugin_id`） | **645+ 处裸 `i32` / `Option<i32>`** vs 仅 **42 处**强类型 `*Id` | `channel_id: i32` (178) vs `ChannelId` (9)；`device_id: i32` (151) vs `DeviceId` (23)；`app_id: i32` (148) vs `AppId` (0 字段声明) |
| SeaORM `DeriveValueType` 采用率 | **1 个类型**（全仓仅 `StoredBound`） | `ng-gateway-repository/src/persistence/point.rs` |
| `serde_json::Value` / `Map` / `RawValue` 引用数 | **2,299 处**（非 `xtask` **988 处**，`xtask` **1,311 处**） | `domain` (173)、`sdk` (132)、`repository` (118)、`core` (87)、`web` (80)、`contracts` (76)、`models` (60) |
| 运行期字符串键 `.get("...")` 业务提取 | **392 处**（非 `xtask` **85 处**，`xtask` **307 处**） | `domain` (28)、`models` (18)、`repository` (12)、`core` (11)、`web` (8) |
| 物理量/时间/容量裸数值字段 vs `Duration` | **1,406 处裸数值** vs **29 处 `Duration`** | `domain` (316:0)、`protocols/iec61850` (157:0)、`sdk` (150:0)、`core` (119:0)、`repository` (64:0) |
| `Option<Option<T>>` / `double_option` 残留 | **38 处**（与 `NullablePatch<T>` 并存） | `domain` (22)、`web` (9)、其他 (7) |
| 含 ≥3 个 `bool` 字段的结构体 | **86 个** | `protocols/iec61850`、`domain/commissioning`、`contracts/commissioning`、`domain/network`、`core/northward` |
| 含 ≥6 个 `Option<T>` 字段的结构体 | **93 个** | `southward/iec61850::CoWork` (14/25)、`network::WifiStaStatus` (13/15)、`commissioning::comparison::Item` (11/15) |
| 跨核心层同名重复 `pub struct`/`pub enum` | **71 组**（含 ~45 组完全同义镜像） | `domain` ↔ `contracts` (`network` 20+、`engineering_publication` 10+)、`domain` ↔ `sdk` ↔ `repository` (核心业务枚举) |
| 协议层工具链采用对比（`num_enum` / `bitfield-struct` / 手写十六进制分支） | `iec104`: `num_enum`=9, `bitfield`=22；其余 5 个协议 crate 均为 **0** | `protocols/s7` 手写 `0x.. =>` **51 处**；`cjt188`（协议+驱动）**33 处**；`protocols/iec61850` 手写位操作 **33 处** |
| 散落的字节上限/MiB 魔法表达式 | **256 处**（如 `1024 * 1024`、`1_048_576`、`max_source_bytes / 8`） | `settings.rs`、`southward/iec61850`、`southward/*/metadata.rs`、`repository/commissioning/storage` |
| 生产代码内联 `Duration::from_*` 魔法字面量 | **25 处**（非 `const`） | `core/src/network/platform/linux.rs` (10 处)、`northward/kafka`、`northward/thingsboard`、`web/net_debug` |

### 2.2 跨层强类型退化与漂移全景图

```mermaid
flowchart LR
    subgraph Wire["Web 与 Contracts 边界"]
        W1["NullablePatch 与 Patch (部分接口)"]
        W2["裸 i32 ID 与镜像枚举 (OsType / DropPolicy / Network)"]
        W3["HTTP Header 魔法串 (X-Gateway-*)"]
    end

    subgraph Domain["ng-gateway-domain 领域层"]
        D1["退化为双层 Option 与 4 种三态策略"]
        D2["裸 i32 ID / PageQuery 裸整数 / 字符串 Permission 与 Claims"]
        D3["driver_config Value 与字符串键 .get()"]
    end

    subgraph Island["ng-gateway-models 强类型岛屿"]
        M1["ChannelId / DeviceId / PointId / Revision / Patch / PageWindow / TypedRange"]
    end

    subgraph Persist["Repository 与 SeaORM 持久化层"]
        R1["全部实体主键外键为裸 i32 (仅 1 处 DeriveValueType)"]
        R2["第三份枚举拷贝 integer_enum::Stored*"]
        R3["SQL 与 Rust 硬编码行开销常数 (256 / 192 / 160 / 128 / 96)"]
    end

    subgraph Sdk["SDK 与南向北向运行时"]
        S1["Runtime trait 返回裸 i32 与第四份枚举拷贝 southward::types"]
        S2["ConnectionPolicy / RetryPolicy 裸 u64 毫秒与运行期 validate()"]
    end

    W1 -->|"nullable_update() 降级"| D1
    W2 -->|"手写 From 镜像转换"| D2
    M1 -.->|"仅 control 子系统采用, 边界反复 try_from 与 i32::from"| D2
    D2 -->|"裸 i32 透传"| R1
    R2 -->|"双跳转换 Stored -> Domain -> Sdk"| S1
    D3 -->|"无类型 JSON 透传与重复解析"| S1
```

---

## 3. 按类别深度剖析

---

### 类别 1：原始类型偏执（Primitive Obsession）与强类型 ID 割裂

#### 1.1 现象与精确证据

##### A. 强类型 ID 已造好却被架空（“半成品迁移”现象）
[ng-gateway-models/src/identity.rs](../../../ng-gateway-models/src/identity.rs#L210-L249) 已经用 `persistent_id!` 宏定义了基于 `NonZeroI32` 的 5 个核心持久化 ID（`ChannelId`、`DeviceId`、`PointId`、`ActionId`、`AppId`），以及基于 `NonZeroI64` 的 6 个修订号（`ConfigurationRevision`、`AppRevision`、`AuthorityRevision`、`BindingRevision`、`PolicyRevision`、`CredentialGeneration`），甚至在文件头写了 5 个 `compile_fail` doctest 证明不能混传 `ChannelId` 与 `DeviceId`（[identity.rs#L3-L35](../../../ng-gateway-models/src/identity.rs#L3-L35)）。

但全仓实际使用情况严重失衡：
- **Web 与 Contracts 层采用率为 0**：`ng-gateway-contracts` 和 `ng-gateway-web` 中没有任何一处使用 `ChannelId` / `DeviceId` / `PointId` / `ActionId` / `AppId`。[ng-gateway-domain/src/domain/common.rs#L34-L39](../../../ng-gateway-domain/src/domain/common.rs#L34-L39) 的 `PathId { pub id: i32 }` 对所有路径参数使用无区分的裸 `i32`。
- **SDK 根 trait 锁死裸 `i32`**：[ng-gateway-sdk/src/southward/mod.rs#L752-L942](../../../ng-gateway-sdk/src/southward/mod.rs#L752-L942) 的 `RuntimeChannel::id/driver_id`、`RuntimeDevice::id/channel_id`、`RuntimePoint::id/device_id`、`RuntimeAction::id/device_id` 以及 [ng-gateway-sdk/src/southward/model.rs#L25-L108](../../../ng-gateway-sdk/src/southward/model.rs#L25-L108) 的 `ChannelModel`/`DeviceModel`/`PointModel`/`ActionModel`、`SouthwardInitContext.points_by_device: HashMap<i32, ...>`（[model.rs#L156-L163](../../../ng-gateway-sdk/src/southward/model.rs#L156-L163)）全部使用裸 `i32`。
- **SeaORM 实体全部裸 `i32`**：全仓 20+ 张 SeaORM 实体表（如 [channel.rs#L26-L46](../../../ng-gateway-repository/src/persistence/channel.rs#L26-L46)、[point.rs#L78-L110](../../../ng-gateway-repository/src/persistence/point.rs#L78-L110)）主键与外键全部为裸 `i32`，全仓仅有 1 个 `DeriveValueType`（[point.rs#L33-L36](../../../ng-gateway-repository/src/persistence/point.rs#L33-L36) 的 `StoredBound`）。
- **连 `ng-gateway-models` 自身和新建的 `commissioning` 子系统都在退化回裸类型**：
  - [ng-gateway-models/src/commissioning/binding.rs#L76-L103](../../../ng-gateway-models/src/commissioning/binding.rs#L76-L103) 中 `Installed { pub device: i32, pub point: i32 }` 未使用同 crate 的 `DeviceId`/`PointId`，并手写了一遍 `.filter(|n| *n > 0)` 校验逻辑。
  - [ng-gateway-domain/src/domain/commissioning/mod.rs#L52-L140](../../../ng-gateway-domain/src/domain/commissioning/mod.rs#L52-L140) 中 `Authority.policy_revision: i64` 弃用已有的 `PolicyRevision`；`Draft` 的 `channel_id: Option<i32>`、`device_id: Option<i32>`、`base_revision: Option<i64>` 弃用 `ChannelId`/`DeviceId`/`ConfigurationRevision`；`DraftVersion.draft_id: Uuid`、`Draft.change_id: Option<Uuid>`、`Source.id: Uuid` 均为裸 `Uuid`——尽管该文件第 4 行自己定义了 `macro_rules! identifier!` 却只用在了 `PreviewId`、`ChangeId` 等 4 个类型上！
  - [ng-gateway-domain/src/authentication.rs#L43-L157](../../../ng-gateway-domain/src/authentication.rs#L43-L157) 中 `AuthorizationDecision`、`AuthenticatedPrincipal`、`SessionProof`、`ControlAuthorizationLease` 全部用裸 `i64` 表示 `credential_generation` 与 `policy_revision`，无视已存在的 `CredentialGeneration` 与 `PolicyRevision`（甚至同文件第 15 行已导入 `PolicyGeneration`）。
  - [ng-gateway-core/src/northward/latest_delivery.rs#L477-L507](../../../ng-gateway-core/src/northward/latest_delivery.rs#L477-L507) 中 `destination: Option<(i32, u64)>` 用匿名元组表示 `(AppId, AppInstanceId)`，`device_groups`/`announced`/`repair_devices` 全部用裸 `i32` 作 key。
- **缺失的高频领域 ID**：`DriverId`（37 处裸 `i32`）、`PluginId`（26 处）、`UserId`（36 处）、`RoleId`、`MenuId`、`AppSubId`、`SessionId`、`DraftId`、`SourceId`、`TaskId` 均无统一强类型定义。
- **跨边界反复编解码的噪音**：因为相邻 crate 一半强类型、一半裸整数，仅 `control_authority/mod.rs`（15 处）、`southward/index/mod.rs`（14 处）、`control_runtime/mod.rs`（14 处）、`control_operation/feedback.rs`（10 处）、`commissioning/access.rs`（10 处）就充斥大量 `DeviceId::try_from(...)` 与 `i32::from(...)` 往返胶水。

##### B. `PageQuery` 结构体把强枚举退化成裸整数
多份分页查询模型明明在同一文件顶部导入了强枚举，结构体字段却倒退为 `Option<i32>` 或 `Option<i16>`：
- [ng-gateway-domain/src/domain/point.rs#L14-L27](../../../ng-gateway-domain/src/domain/point.rs#L14-L27)：`PointPageQuery` 使用 `r#type: Option<i32>`, `data_type: Option<i32>`, `access_mode: Option<i32>`（而对应枚举都是 `#[repr(i16)]`！）。
- [ng-gateway-domain/src/domain/driver.rs#L10-L27](../../../ng-gateway-domain/src/domain/driver.rs#L10-L27)：`DriverPageQuery` 使用 `source: Option<i16>`, `os_type: Option<i16>`, `os_arch: Option<i16>`，注释还写着 `"Exact previously validated artifact source code"`。
- [ng-gateway-domain/src/domain/channel.rs#L18-L27](../../../ng-gateway-domain/src/domain/channel.rs#L18-L27)、[user.rs#L10-L23](../../../ng-gateway-domain/src/domain/user.rs#L10-L23)、[role.rs#L9-L22](../../../ng-gateway-domain/src/domain/role.rs#L9-L22)：全部使用 `status: Option<i32>` 而非 `Option<Status>`。

##### C. 32 字节 SHA-256 摘要重复造轮子（9 种不兼容包装）
`versions-and-digests.md` 规则 4 强调“会发生混用的身份用领域类型区分”，但当前仓内对 SHA-256 摘要不仅语义区分零散，连底层实现也复制粘贴了 6 遍：
- [ng-gateway-models/src/identity.rs#L149-L208](../../../ng-gateway-models/src/identity.rs#L149-L208)：`fingerprint!` 宏生成 4 个类型（私有 `[u8; 32]`）。
- [ng-gateway-ui-manifest/src/lib.rs#L81-L119](../../../ng-gateway-ui-manifest/src/lib.rs#L81-L119)：`sha256_identity!` 宏。
- [ng-gateway-contracts/src/management/channel.rs#L68-L93](../../../ng-gateway-contracts/src/management/channel.rs#L68-L93)：`Sha256Digest(pub [u8; 32])`。
- [ng-gateway-sdk/src/engineering/mod.rs#L31](../../../ng-gateway-sdk/src/engineering/mod.rs#L31)：`AssetDigest([u8; 32])`。
- [ng-gateway-domain/src/domain/commissioning/publication.rs#L25-L56](../../../ng-gateway-domain/src/domain/commissioning/publication.rs#L25-L56)：`ReviewDigest(pub [u8; 32])`、`IntentDigest(pub [u8; 32])`、`DependencyDigest(pub [u8; 32])`——**且 `IntentDigest`/`DependencyDigest` 使用 `#[serde(transparent)]` 直接把 `[u8; 32]` 序列化为 JSON 数字数组而非 64 位小写 hex 字符串，与 `ReviewDigest` / `fingerprint!` 的线格式完全不一致！**
- [ng-gateway-domain/src/domain/commissioning/verification/record.rs#L25-L66](../../../ng-gateway-domain/src/domain/commissioning/verification/record.rs#L25-L66)：`ContentDigest` + `ReceiptDigest` + `ObservationDigest`。
- [ng-gateway-domain/src/domain/configuration/edit.rs#L69](../../../ng-gateway-domain/src/domain/configuration/edit.rs#L69)：`EditDigest(pub [u8; 32])`；[host_build.rs#L12](../../../ng-gateway-domain/src/lifecycle/host_build.rs#L12)：`HostBuildFingerprint([u8; 32])`。
- 而 [ng-gateway-domain/src/domain/driver.rs#L118](../../../ng-gateway-domain/src/domain/driver.rs#L118) 的 `DriverArtifactIdentity.checksum` 和 `DriverInfo.checksum` 竟然还是裸 `String`！

#### 1.2 危害
- **静默参数串位**：`channel_id: i32`、`device_id: i32`、`driver_id: i32`、`point_id: i32`、`app_id: i32`、`user_id: i32` 全部同型，函数签名（如 `fn foo(channel_id: i32, device_id: i32)` 或 `HashMap<i32, ...>`）完全无法在编译期阻止传参互换；负数和 0 值可穿透到 SQL 与运行时索引。
- **边界转换税与信任链断裂**：底层 `models` 保证了 `NonZeroI32`，却因 `sdk`/`repository`/`domain`/`web` 未贯通，导致每经过一层都要重新 `try_from` 并处理“本不可能发生”的 `InvalidId` 错误分支。
- **摘要编码不一致隐患**：`#[serde(transparent)] struct IntentDigest(pub [u8; 32])` 把 32 字节序列化成 `[171, 205, ...]` 整数数组，而 `ReviewDigest` / `IntentFingerprint` 序列化为 64 位小写 hex 字符串，极易引发持久化/比对契约混淆。

#### 1.3 业界最佳实践
- **Parse, Don't Validate（Alexis King）+ 领域 ID 全栈贯通**：ID 在最外层边界（HTTP Extractor / SeaORM Driver / FFI Decode）一次性解析为 `NonZeroI32` / `NonNilUuid` 包装的 Newtype，全链路（`contracts` → `web` → `domain` → `core` → `repository` → `sdk`）只传递强类型 ID。
- **SeaORM 2.x `#[derive(DeriveValueType)]` 原生集成**：为单字段 ID Newtype 派生 `DeriveValueType`（或在 `ng-gateway-models` 通过可选 `sea-orm` feature 启用，或在 `repository` 侧提供统一薄适配器），让 SeaORM Entity 的主键/外键列直接声明为 `ChannelId`、`DeviceId`、`DriverId`、`UserId`，消灭 DAO/Domain 间所有裸整数映射。
- **Phantom-Tagged 统一摘要原语**：用单一经过严格审计的 `Sha256<Tag>([u8; 32], PhantomData<Tag>)`（统一规范小写 64-hex `Display`/`FromStr`/`Serialize`/`Deserialize`，零运行时开销），通过零大小标记类型实现不同用途摘要的编译期不可互换（完美落实 `versions-and-digests.md` 规则 4）。

#### 1.4 目标强类型设计与 Rust 代码示例

```rust
// ng-gateway-models/src/identity.rs — 补齐全部持久化 ID 并统一可选 SeaORM 支持
macro_rules! persistent_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "i32", into = "i32")]
        #[repr(transparent)]
        pub struct $name(NonZeroI32);

        impl $name {
            pub const fn get(self) -> i32 { self.0.get() }
        }
        // 在启用 `sea-orm` feature 时直接派生/实现 ValueType + TryGetable + Nullable，
        // 供 SeaORM Entity 直接写作 `pub channel_id: ChannelId`！
    };
}

persistent_id!(ChannelId);
persistent_id!(DeviceId);
persistent_id!(PointId);
persistent_id!(ActionId);
persistent_id!(AppId);
persistent_id!(AppSubId);
persistent_id!(DriverId);
persistent_id!(PluginId);
persistent_id!(UserId);
persistent_id!(RoleId);
persistent_id!(MenuId);

// 统一的非空 UUID 标识族（替代 commissioning/mod.rs 的重复 identifier! 宏）
persistent_uuid!(OperationId);
persistent_uuid!(SessionId);
persistent_uuid!(DraftId);
persistent_uuid!(SourceId);
persistent_uuid!(TaskId);
persistent_uuid!(PreviewId);
persistent_uuid!(ChangeId);

// 统一的 Phantom-Tagged 32 字节 SHA-256 摘要（永远规范小写 64-hex，零重复造轮子）
#[repr(transparent)]
pub struct Sha256<Tag>([u8; 32], PhantomData<fn() -> Tag>);

pub enum ReviewTag {}
pub enum IntentTag {}
pub enum AssetTag {}
pub enum DriverArtifactTag {}
pub type ReviewDigest = Sha256<ReviewTag>;
pub type IntentDigest = Sha256<IntentTag>;
pub type AssetDigest = Sha256<AssetTag>;
pub type DriverChecksum = Sha256<DriverArtifactTag>;
```

---

### 类别 2：物理量、时间/容量单位与字符串化边界（Stringly-Typed）

#### 2.1 现象与精确证据

##### A. 物理量与时间单位退化为裸数字（1,406 处 vs 29 处 `Duration`）
- **超时与重试策略**：[ng-gateway-sdk/src/southward/model.rs#L193-L235](../../../ng-gateway-sdk/src/southward/model.rs#L193-L235) 的 `ConnectionPolicy`（`connect_timeout_ms: u64`, `read_timeout_ms: u64`, `write_timeout_ms: u64`）与 [ng-gateway-sdk/src/retry.rs#L17-L90](../../../ng-gateway-sdk/src/retry.rs#L17-L90) 的 `RetryPolicy`（`initial_interval_ms: u64`, `max_interval_ms: u64`, `max_elapsed_time_ms: Option<u64>`, `randomization_factor: f64`, `multiplier: f64`）全部使用 `pub` 裸字段，依赖调用方记得调 `.validate()`；同时 `max_attempts: Option<u32>` 把 `None`（无限重试）、`Some(0)`（不重试）、`Some(n)`（最多 n 次）三种语义塞进一个 `Option<u32>`。
- **采集周期**：[ng-gateway-domain/src/domain/channel.rs#L48](../../../ng-gateway-domain/src/domain/channel.rs#L48) 与 [ng-gateway-sdk/src/southward/model.rs#L33](../../../ng-gateway-sdk/src/southward/model.rs#L33) 的 `period: Option<u32>` 无单位类型（毫秒？秒？全靠注释和上下文记忆）。
- **租约与过期时间**：[ng-gateway-domain/src/domain/commissioning/task.rs#L15-L24](../../../ng-gateway-domain/src/domain/commissioning/task.rs#L15-L24) 使用 `duration_secs: u32`，同文件 [task.rs#L94](../../../ng-gateway-domain/src/domain/commissioning/task.rs#L94) 和 [commissioning/mod.rs#L136](../../../ng-gateway-domain/src/domain/commissioning/mod.rs#L136) 使用 `expires_ms: i64`；而 [ng-gateway-domain/src/authentication.rs#L86](../../../ng-gateway-domain/src/authentication.rs#L86) 的 `SessionProof.expires_at: i64` 却是 Unix **秒**！毫秒与秒混用裸 `i64`，极易差 1000 倍。
- **配置限额与内存预算**：[ng-gateway-domain/src/domain/commissioning/limits.rs#L29-L64](../../../ng-gateway-domain/src/domain/commissioning/limits.rs#L29-L64) 的 `CommissioningSettings` 同时包含 13 个裸 `usize`/`u32` 字段（`max_source_bytes`, `draft_ttl_secs`, `preview_ttl_secs`, `max_task_secs`, `verification_secs`, `max_evidence_bytes` 等）；[ng-gateway-domain/src/domain/driver.rs#L40](../../../ng-gateway-domain/src/domain/driver.rs#L40) 的文件字节大小 `size` 用的是**有符号 `i64`**！

##### B. 字符串化边界（Stringly-Typed）与“Validate, Don't Parse”反模式
- **权限系统完全字符串化**：[ng-gateway-domain/src/authentication.rs#L28-L39](../../../ng-gateway-domain/src/authentication.rs#L28-L39) 定义：
  ```rust
  pub enum Permission {
      Any(Vec<Permission>),
      All(Vec<Permission>),
      AnyRole(Vec<String>),
      Resource { resource: String, operation: String },
      Scope(String),
  }
  ```
  尽管文件第 9 行就导入了强枚举 `EntityType` 和 `Operation`，调用点（[ng-gateway-core/src/commissioning/mod.rs#L207-L230](../../../ng-gateway-core/src/commissioning/mod.rs#L207-L230)、[ng-gateway-web/src/api/boot/ws/monitor.rs#L163-L167](../../../ng-gateway-web/src/api/boot/ws/monitor.rs#L163-L167)、[ng-gateway-domain/src/domain/capability/preview.rs#L26-L36](../../../ng-gateway-domain/src/domain/capability/preview.rs#L26-L36)）却四处拼写 `"engineering:read"`、`"engineering:write"`、`"engineering:publish"`、`"engineering:verify"`、`"control:engineer"`、`"certificate:preview"`、`"monitor:read"`、`format!("device:{id}:read")` 等魔法字符串！任何一处拼写错误（如 `"engineering:pubish"`）编译期完全不可见，只会静默拒绝授权。
- **已认证主体仍保存原始字符串 JWT Claims，导致全仓重复解析 UUID**：[ng-gateway-domain/src/domain/auth.rs#L32-L35](../../../ng-gateway-domain/src/domain/auth.rs#L32-L35) 的 `Claims` 中 `jti: String`、`sub: String`（内容为 `format!("user:{}", session.user_id)`，见 [ng-gateway-core/src/auth/mod.rs#L716-L717](../../../ng-gateway-core/src/auth/mod.rs#L716-L717)）。结果 `AuthenticatedPrincipal` 直接持有裸 `Claims`，迫使 [authentication.rs#L93](../../../ng-gateway-domain/src/authentication.rs#L93)、[authentication.rs#L153](../../../ng-gateway-domain/src/authentication.rs#L153)、[ng-gateway-web/src/streams/mod.rs#L406](../../../ng-gateway-web/src/streams/mod.rs#L406)、[ng-gateway-core/src/auth/mod.rs#L550](../../../ng-gateway-core/src/auth/mod.rs#L550) 在已鉴权热路径上 **4 次重复执行 `Uuid::parse_str(&principal.claims.jti)`**！
- **结构化标识符拼接进单字符串**：
  - [ng-gateway-domain/src/domain/channel.rs#L45-L46](../../../ng-gateway-domain/src/domain/channel.rs#L45-L46)：`ChannelInfo.driver_type: String` 注释明确写着 `e.g. "modbus:0.0.1" (driver_type:version)`，将类型与版本粘成冒号分隔字符串。
  - [ng-gateway-domain/src/domain/driver.rs#L115-L157](../../../ng-gateway-domain/src/domain/driver.rs#L115-L157)：`DriverArtifactIdentity` 全员裸 `String` + `i64`，靠运行期 `validate(&self)` 正则式逐字节校验 `checksum`/`driver_type`/`version`/`sdk_version`。
  - [ng-gateway-domain/src/domain/app.rs#L154-L156](../../../ng-gateway-domain/src/domain/app.rs#L154-L156)：`UpdateApp.expected_revision: String` 仅靠 `#[validate(length(min = 1, max = 19))]`，彻底弃用了早已存在的 `ng_gateway_models::identity::AppRevision`！
  - [ng-gateway-domain/src/domain/user.rs#L67-L73](../../../ng-gateway-domain/src/domain/user.rs#L67-L73)：`ResetUserPassword` 把必填的 `new_password` 建模成 `Option<String>` 再贴 `#[validate(required)]`。
  - [ng-gateway-domain/src/domain/common.rs#L22](../../../ng-gateway-domain/src/domain/common.rs#L22)：`SortParams.sort_by: Option<String>` 允许任意字符串流入仓储排序分发，应为资源专属枚举（如 `ChannelSortField`、`PointSortField`）。
  - [ng-gateway-domain/src/domain/commissioning/task.rs#L92](../../../ng-gateway-domain/src/domain/commissioning/task.rs#L92)：`Progress.generation: Option<String>` 用裸字符串表示单调代次。
  - [ng-gateway-domain/src/domain/network.rs#L436](../../../ng-gateway-domain/src/domain/network.rs#L436)、[network.rs#L502-L504](../../../ng-gateway-domain/src/domain/network.rs#L502-L504)：`SavedWifiConnection.uuid: String`（应为 `Uuid`），`NetworkCapabilities.os: String, arch: String`（应为 `BinaryOsType`、`BinaryArch`）。

#### 2.2 危害
- **单位错位与边界穿透**：Unix 秒 (`expires_at: i64`) 与毫秒 (`expires_ms: i64`)、周期毫秒 (`period: Option<u32>`) 与超时毫秒 (`u64`) 在类型系统里全部不可区分；`RetryPolicy` 构造时不校验会导致 `NaN` jitter、`0ms` 忙循环死锁或溢出 panic/拒绝。
- **权限拼写炸弹**：RBAC 权限字符串分散在 `core`/`web`/`domain` 多个模块，重构权限名时编译器零提示。
- **重复解析与不可达错误分支污染**：已认证 `AuthenticatedPrincipal` 每次提取 `session_id` 都必须返回 `Result<SessionId, AuthError>`，把边界解析责任泄漏到业务深处。

#### 2.3 业界最佳实践
- **时间与物理量**：内部领域模型一律使用 `std::time::Duration`（或带非零/上界约束的 `NonZeroDuration` / `PollInterval`）与 `chrono::DateTime<Utc>`（或精确定义的 `UnixMillis`），仅在 Serde 线边界通过 `serde_with::DurationMilliSeconds<u64>` / `humantime_serde` / `ts_milliseconds` 序列化为整型毫秒或人类可读格式；字节容量用 `ByteSize` / `NonZeroBytes(NonZeroU64)`（禁止有符号 `i64` 表示文件大小）。
- **Parse, Don't Validate（`nutype` 或手写私有构造器 + `#[serde(try_from)]`）**：用类型不变量取代 `validator::Validate` 事后检查。`DriverType`、`ArtifactVersion`、`UnitInterval`（有限且 `0.0..=1.0`）、`BackoffMultiplier`（有限且 `>= 1.0`）、`NonEmptySecret` 等全部在反序列化边界一次性构造，内部不再需要 `.validate()`。
- **闭合枚举权限模型**：将 `Permission::Scope(String)` / `Resource { resource: String, operation: String }` 替换为强枚举 `PermissionScope`（`Engineering(EngineeringScope)`、`Control(ControlScope)`、`DeviceRead(DeviceId)`、`MonitorRead`、`CertificatePreview`）与 `ResourcePermission { resource: EntityType, operation: Operation }`。

#### 2.4 目标强类型设计与 Rust 代码示例

```rust
// 1. 零非法状态的 RetryPolicy & ConnectionPolicy（构造即合法，无需 .validate()）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetryLimit {
    /// Fail immediately after the first attempt.
    None,
    /// Retry at most `n` times.
    Max(NonZeroU32),
    /// Retry indefinitely unless bounded by elapsed time.
    Unlimited,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UnitInterval(f64); // 构造器保证 finite && (0.0..=1.0)
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BackoffMultiplier(f64); // 构造器保证 finite && >= 1.0

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawBackoffBounds", into = "RawBackoffBounds")]
pub struct BackoffBounds {
    initial: NonZeroDuration,
    max: NonZeroDuration, // 不变量：max >= initial 且可加到 Instant::now()
}

// 2. 强类型权限枚举（彻底消灭 "engineering:publish" / format!("device:{id}:read") 魔法串）
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PermissionScope {
    Engineering(EngineeringScope), // Read | Write | Publish | Verify
    Control(ControlScope),         // Engineer | WritePoint | ExecuteAction | Reconcile
    DeviceRead(DeviceId),
    MonitorRead,
    CertificatePreview,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Permission {
    Any(Vec<Permission>),
    All(Vec<Permission>),
    AnyRole(Vec<RoleCode>),
    Resource { resource: EntityType, operation: Operation },
    Scope(PermissionScope),
}

// 3. 已鉴权主体直接持有解析后的强类型身份（永不再调 Uuid::parse_str）
#[derive(Clone, Debug)]
pub struct AuthenticatedPrincipal {
    pub session_id: SessionId,
    pub user_id: UserId,
    pub credential_generation: CredentialGeneration,
    pub expires_at: DateTime<Utc>,
    pub bootstrap_required: bool,
}
```

---

### 类别 3：`serde_json::Value` 与无类型 Map 滥用审计

#### 3.1 现象与精确证据

全仓生产代码中 `serde_json::Value` / `Map` / `RawValue` 引用高达 **2,299 处**（非 `xtask` 988 处，`xtask` 1,311 处），字符串键 `.get("...")` 业务查找高达 **392 处**（非 `xtask` 85 处，`xtask` 307 处）。

最触目惊心的发现是：**本仓 [docs/architecture/versions-and-digests.md#L22](../../../docs/architecture/versions-and-digests.md#L22) 规则 4 白纸黑字规定：“内部判定用已验证的类型和枚举，避免转成 JSON 后再用字符串键决定资格”**，但现网核心代码和验收器多处正面违背了这条铁律：

1. **【严重违背规则 4】先 `serde_json::to_value` 再删键比对做回读裁决**：
   [ng-gateway-core/src/commissioning/readback/mod.rs#L124-L156](../../../ng-gateway-core/src/commissioning/readback/mod.rs#L124-L156) 将强类型的 `sample` 先 `serde_json::to_value(sample)?` 转成无类型 JSON 对象，再用字符串字面量 `.remove("value")`、`.remove("pointId")`、`.remove("pointKey")`，然后用 `actual.get("origin")`、`actual.get("receivedTime")` 与 `fields == actual` 裁定 OPC UA 回读结果是 `Matched`、`Superseded` 还是 `Conflict`！
2. **【跨 4 层重复用字符串键手拆 `driver_config: Value`】**：
   因为通道/设备/点位的 `driver_config` 全链路是无类型 `serde_json::Value`，导致 **4 个不同 crate** 不得不各自手写脆弱的字符串键解析逻辑，彼此隐式耦合于同一组未声明的 JSON schema 字段名：
   - [ng-gateway-models/src/commissioning/binding.rs#L28-L465](../../../ng-gateway-models/src/commissioning/binding.rs#L28-L465)（**18 处 `.get("...")`**）：反复 `.get("protocol")`、`.get("reportSources")`、`.get("sources")`、`.get("ioa")`、`.get("typeId")`、`.get("controlMode")`、`.get("write")`、`.get("valuePath")`、`.get("kind")`、`.get("configuration")`、`.get("memberIndex")`、`.get("nodeId")` 甚至手检 `v.len() == 3`（第 180 行）！
   - [ng-gateway-domain/src/domain/commissioning/task.rs#L154-L176](../../../ng-gateway-domain/src/domain/commissioning/task.rs#L154-L176) 与 [limits.rs#L233](../../../ng-gateway-domain/src/domain/commissioning/limits.rs#L233)、[binding/mod.rs#L471-L472](../../../ng-gateway-domain/src/domain/commissioning/binding/mod.rs#L471-L472)：重复探测 `.get("host")`、`.get("port")`、`.get("protocol") == Some("goose")`、`.get("transport")`、`.get("url")`、`.get("privateKey")`、`.get("configuration")`、`.get("kind")`。
   - [ng-gateway-repository/src/commissioning/publication/projection/mod.rs#L104-L600](../../../ng-gateway-repository/src/commissioning/publication/projection/mod.rs#L104-L600) 与 [engineering.rs#L160-L185](../../../ng-gateway-repository/src/commissioning/publication/projection/engineering.rs#L160-L185)、[write/mod.rs#L309](../../../ng-gateway-repository/src/commissioning/write/mod.rs#L309)、[reconcile.rs#L125](../../../ng-gateway-repository/src/commissioning/inventory/reconcile.rs#L125)：再次手拆 `.get("logicalDevice")`、`.get("ca")`、`.get("serverUri")`、`.get("reportSources")`、`.get("sources")`、`.get("auth")`、`.get("protocol")`。
   - [ng-gateway-core/src/commissioning/target.rs#L94-L100](../../../ng-gateway-core/src/commissioning/target.rs#L94-L100) 与 [verification/output/fields.rs#L178-L269](../../../ng-gateway-core/src/commissioning/verification/output/fields.rs#L178-L269)：再次手拆 `.get("ca")`、`.get("logicalDevice")`、`.get("mapped")`、`.get("pointId")`、`.get("ts")`。
3. **【表格导入 `ValidatedRow` 退化为无类型 `Map<String, Value>`】**：
   [ng-gateway-domain/src/domain/point.rs#L107-L176](../../../ng-gateway-domain/src/domain/point.rs#L107-L176)、[action.rs#L155-L224](../../../ng-gateway-domain/src/domain/action.rs#L155-L224)、[device.rs#L54-L76](../../../ng-gateway-domain/src/domain/device.rs#L54-L76) 与 [ng-gateway-web/src/api/boot/channel/mod.rs#L821-L934](../../../ng-gateway-web/src/api/boot/channel/mod.rs#L821-L934) 全部从 `row.values: Map<String, Value>` 按字符串键逐个手动取值、手动 `as_i64` / `i16::try_from` / `try_from` 转枚举，甚至在 `channel/mod.rs` 的 821-836 行和 918-933 行把 `.get("device_name")` / `.get("device_type")` / `.get("device_driver_config")` 原样复制了两遍！
4. **【孤立目标 TLS 配置与设备额外信息无类型透传】**：
   [ng-gateway-domain/src/domain/commissioning/limits.rs#L24](../../../ng-gateway-domain/src/domain/commissioning/limits.rs#L24) 的 `IsolatedTarget.mms_tls: Option<serde_json::Value>` 把安全敏感的 TLS 策略存成无类型 JSON，后面只能在 `limits.rs:233` 靠 `profile.get("privateKey").is_none()` 做弱检查。
5. **【资格验收器 `ng-gateway-xtask` 自身是最大的 `Value` 黑洞】**：
   `ng-gateway-xtask` 独占 **1,311 处** `Value` 引用和 **307 处** `.get("...")`！例如 [ng-gateway-xtask/src/verify/qualification/status.rs#L120-L181](../../../ng-gateway-xtask/src/verify/qualification/status.rs#L120-L181) 直接用 `result.get("error")`、`.get("input_changes")`、`.get("producer")`、`raw.get("exit_code")` 决定发行资格；[ng-gateway-xtask/src/verify/gateway/observation.rs#L51-L58](../../../ng-gateway-xtask/src/verify/gateway/observation.rs#L51-L58) 用 8 个 `sample.get("...")` 决定观测样本是否有效！这正是 `versions-and-digests.md` 规则 4 明确要求消灭的反模式。

#### 3.2 危害
- **隐式分布式 Schema 漂移**：当某个驱动把 `reportSources`、`logicalDevice`、`serverUri`、`controlMode` 重命名或变更结构时，编译器对 `models`/`domain`/`repository`/`core` 中 40+ 处 `.get("...")` 保持完全沉默，直到现场接入或运行期发布时才以模糊错误崩溃。
- **性能与内存浪费**：`readback/mod.rs` 先把已验证 Rust 结构体分配成 `serde_json::Value` 树再 `remove` 键比较，属于典型的无意义堆分配与拷贝。
- **验收器失信风险**：`xtask` 靠字符串键判定资格，一旦上游报告字段拼写漂移，`.get("error").is_none()` 会把结构错误的报告误判为“无错误”。

#### 3.3 业界最佳实践
- **动态插件边界清晰分层，主机已知协议彻底强类型化**：
  - 对于真正由外部第三方 `cdylib` 驱动私有的未知配置载荷，使用 `Box<RawValue>`（零解析透传，不构建 `serde_json::Value` DOM 树），绝不在主机内部按字符串键偷窥。
  - 对于主机自身内置支持且参与接入/编译/投影/核验的一等协议（`Iec104`、`Iec61850`、`OpcUa`），在边界反序列化为**强类型封闭协议配置枚举**（`ProtocolChannelConfig`、`ProtocolDeviceConfig`、`ProtocolPointBinding`），用 `#[serde(deny_unknown_fields)]` 一次性解析，消灭 `models`/`domain`/`repository`/`core` 中全部 40+ 处 `.get("...")`！
- **强类型回读投影**：`readback/mod.rs` 直接定义 `UaMetadataProjection` 结构体（含 `origin`、`received_time`、质量位等字段）从 `metadata` 反序列化一次，并与 `sample` 的强类型投影做 `PartialEq` 结构比对，彻底禁止 `to_value(sample)`。
- **强类型导入行 DTO**：用 `#[derive(Deserialize)]` 的 `PointImportRow` / `ActionImportRow` / `DeviceImportRow` 直接消费表格行解析器，代替 `Map<String, Value>` 逐键手拆。
- **强类型验收报告结构体**：`ng-gateway-xtask` 中的发行资格收据、观测样本报告、Cargo metadata 子集全部用 `#[derive(Deserialize)]` + `#[serde(deny_unknown_fields)]` 建模。

#### 3.4 目标强类型设计与 Rust 代码示例

```rust
// 1. 强类型一等协议绑定（取代 models/commissioning/binding.rs 的 18 处 .get("...")）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "protocol", rename_all = "camelCase", deny_unknown_fields)]
pub enum Iec61850ChannelConfig {
    Mms {
        transport: TcpEndpointConfig,
        #[serde(default)]
        report_sources: BoundedVec<MmsReportSource, 1024>,
    },
    Goose {
        #[serde(default)]
        sources: BoundedVec<GooseSubscriberSource, 1024>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Iec104CommandBinding {
    pub ioa: Iec104Address,      // 24-bit 非越界新类型，取代 *n <= 0xff_ffff
    pub type_id: Iec104TypeId,   // 复用 protocols/iec104 的强枚举，取代 u8 > 0
    pub control_mode: ControlMode,
}

// 2. 强类型 OPC UA 回读比对（彻底消灭 readback/mod.rs 的 to_value + remove）
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UaSampleMetadata {
    origin: SampleOrigin,
    received_time: DateTime<Utc>,
    quality: SourceQuality,
    freshness: Freshness,
    // ...仅列出协议契约规定的元数据字段
}

fn compare_ua_readback(sample: &RetainedSample, actual_meta: &UaSampleMetadata) -> Finding {
    if sample.origin != actual_meta.origin || sample.received_time != actual_meta.received_time {
        return Finding::Superseded;
    }
    if sample.metadata_view() == *actual_meta {
        Finding::Matched
    } else {
        Finding::Conflict
    }
}
```

---

### 类别 4：魔法数字、魔法字符串与跨 Crate 重复常量治理

#### 4.1 现象与精确证据

##### A. 业务阈值、预留公式与行开销常数在 Rust 与 SQL 间硬编码多份
- **存储预留魔法公式**：[ng-gateway-repository/src/commissioning/storage/mod.rs#L223](../../../ng-gateway-repository/src/commissioning/storage/mod.rs#L223) 将 `(maximum / 8).min(1024 * 1024)` 直接硬编码在函数体中，无具名常量；同时 [storage/mod.rs#L35](../../../ng-gateway-repository/src/commissioning/storage/mod.rs#L35) 硬编码 `(total / 4).max(1)`。
- **SQL 行开销魔法数字跨 3 处散落重复**：`HistoryCharge`（[storage/mod.rs#L112-L135](../../../ng-gateway-repository/src/commissioning/storage/mod.rs#L112-L135)）、`Transfer::read` SQL（[storage/mod.rs#L168-L185](../../../ng-gateway-repository/src/commissioning/storage/mod.rs#L168-L185)）、以及 [accounting.rs#L17-L50](../../../ng-gateway-repository/src/commissioning/storage/accounting.rs#L17-L50) 分别手写了 `256`、`192`、`160`、`128`、`96`、`36`（UUID 字符串字节长度），一旦某处表结构变更，多处静默漂移。
- **字节上限 `1024 * 1024` / `1_048_576` 在全仓出现 256 处**：例如 `iec104`（[types.rs#L235](../../../ng-gateway-southward/iec104/src/types.rs#L235)、[metadata.rs#L290](../../../ng-gateway-southward/iec104/src/metadata.rs#L290)、[state.rs#L109](../../../ng-gateway-southward/iec104/src/connection/state.rs#L109)）、`mc`（[types.rs#L303](../../../ng-gateway-southward/mc/src/types.rs#L303) 写 `1024 * 1024` 而 [metadata.rs#L222](../../../ng-gateway-southward/mc/src/metadata.rs#L222) 写 `1048576`）、`dnp3`（[types.rs#L613](../../../ng-gateway-southward/dnp3/src/types.rs#L613) 写 `1024 * 1024` 而 [metadata.rs#L498](../../../ng-gateway-southward/dnp3/src/metadata.rs#L498) 写 `1_048_576`）——**UI schema `metadata.rs` 的默认值与驱动 `types.rs` 的默认值各自手写同一数字，没有单一事实来源！**
- **生产代码内联超时魔法字面量（25 处）**：
  - [ng-gateway-core/src/network/platform/linux.rs#L1796-L3300](../../../ng-gateway-core/src/network/platform/linux.rs#L1796-L3300) 集中散落 **10 处**内联超时/轮询退避字面量（`5s`、`15s`、`100ms`、`200ms`、`500ms`、`1000ms`）。
  - [ng-gateway-web/src/api/boot/net_debug/mod.rs#L270](../../../ng-gateway-web/src/api/boot/net_debug/mod.rs#L270)（`500ms`）、[ng-gateway-northward/kafka/src/producer/mod.rs#L88](../../../ng-gateway-northward/kafka/src/producer/mod.rs#L88)（`10s`）、[ng-gateway-app/src/application/notify.rs#L86-L90](../../../ng-gateway-app/src/application/notify.rs#L86-L90)（`30s`、`5s`）、[ng-gateway-southward/iec61850/src/goose/runtime.rs#L49](../../../ng-gateway-southward/iec61850/src/goose/runtime.rs#L49)（`1ms..=30s`）、[ng-gateway-protocols/cjt188/src/request.rs#L63](../../../ng-gateway-protocols/cjt188/src/request.rs#L63)（`30ms..=1s`）。
- **默认端口与字段长度上限散落硬编码**：[task.rs#L164](../../../ng-gateway-domain/src/domain/commissioning/task.rs#L164)（`2404`）、[task.rs#L183](../../../ng-gateway-domain/src/domain/commissioning/task.rs#L183)（`4840`）、[fields.rs#L169-L170](../../../ng-gateway-core/src/commissioning/verification/output/fields.rs#L169-L170)（`4096`）、[binding.rs#L39](../../../ng-gateway-models/src/commissioning/binding.rs#L39)（`1024`）、[binding.rs#L295](../../../ng-gateway-models/src/commissioning/binding.rs#L295)（`32`）、[binding.rs#L403](../../../ng-gateway-models/src/commissioning/binding.rs#L403)（`64`）、[channel.rs#L112](../../../ng-gateway-domain/src/domain/channel.rs#L112)（`256`）。

##### B. 魔法文件头、HTTP Header 与错误标签散落多处、无集中契约
- **二进制观测/日志帧魔数跨 `core` 与 `xtask` 各自手写字面量**：
  - `b"NGOUT003"` 同时手写在 [ng-gateway-core/src/northward/commissioning_observation.rs#L207](../../../ng-gateway-core/src/northward/commissioning_observation.rs#L207)、[xtask/build_artifacts.rs#L122](../../../ng-gateway-xtask/src/build_artifacts.rs#L122)、[xtask/delivery/handoff.rs#L280](../../../ng-gateway-xtask/src/verify/gateway/commissioning/delivery/handoff.rs#L280)、[xtask/delivery/report.rs#L153](../../../ng-gateway-xtask/src/verify/gateway/commissioning/delivery/report.rs#L153)；
  - `b"NGCOM001"` 同时手写在 [ng-gateway-core/src/southward/commissioning_observation.rs#L156](../../../ng-gateway-core/src/southward/commissioning_observation.rs#L156) 和 `xtask` 的 3 个文件；
  - `b"NGAPSJ01"`（[ap_manager/journal.rs#L187](../../../ng-gateway-core/src/network/ap_manager/journal.rs#L187)）、`b"NGAPCF01"`（[ap_config/transaction.rs#L187](../../../ng-gateway-core/src/network/ap_config/transaction.rs#L187)）、`b"NGAP001\n"`（[probe/journal.rs#L21](../../../ng-gateway-core/src/network/capability/probe/journal.rs#L21)）、`b"NGPKI001"`（[tls/store.rs#L24](../../../ng-gateway-web/src/tls/store.rs#L24)）命名格式本身都不统一（有的带 `\n`，有的 2 位版本号 `01`，有的 3 位 `001`），且 `NGOUT003` / `NGCOM001` / `NGAPSJ01` / `NGAPCF01` 连模块内 `const` 都没提炼，直接内联字节串字面量！
- **HTTP 自定义 Header 字符串散落硬编码**：`"X-Gateway-Contract"`、`"X-Gateway-Configuration-Revision"` 在 [ng-gateway-web/src/api/boot/mod.rs#L61](../../../ng-gateway-web/src/api/boot/mod.rs#L61)、[channel_capability.rs#L102-L184](../../../ng-gateway-web/src/api/boot/channel_capability.rs#L102-L184)、`bench`、`xtask` 中重复手写，未在 `ng-gateway-contracts` 定义 `HeaderName` 常量。
- **Web 错误码无强类型枚举、且 `output_failure` 手拼原始 JSON 字符串**：[ng-gateway-web/src/response/error.rs#L230-L263](../../../ng-gateway-web/src/response/error.rs#L230-L263) 的 `error` 字段混用了 `PascalCase`（`"EngineeringCapacity"`、`"ConfigurationUnchanged"`）和带空格的英文短语（`"Bad Request"`、`"Not Found"`、`"Service Unavailable"`），且 [error.rs#L313-L327](../../../ng-gateway-web/src/response/error.rs#L313-L327) 手拼 4 段硬编码 JSON 字符串（甚至写成了 `"ServiceUnavailable"` 无空格，与上面 `"Service Unavailable"` 冲突！）。
- **协议寄存器/功能码/掩码魔法十六进制**：[ng-gateway-protocols/s7/src/scalar.rs#L45-L60](../../../ng-gateway-protocols/s7/src/scalar.rs#L45-L60) 与 [transport.rs#L104-L235](../../../ng-gateway-protocols/s7/src/transport.rs#L104-L235) 手写 51 处原始 `0x.. =>` 分支；[ng-gateway-protocols/cjt188/src/value.rs#L131-L160](../../../ng-gateway-protocols/cjt188/src/value.rs#L131-L160)、[identity.rs#L75-L77](../../../ng-gateway-protocols/cjt188/src/identity.rs#L75-L77) 与 [ng-gateway-southward/cjt188/src/metadata.rs#L338-L362](../../../ng-gateway-southward/cjt188/src/metadata.rs#L338-L362) 重复维护同一套表计类型十六进制表（`0x10..=0x40`）。

#### 4.2 危害
- **单一生产来源（Single Source of Truth）失守**：驱动 `metadata.rs`（展示给 UI 的默认配置）与 `types.rs`（运行时实际默认配置）各自维护数字字面量，极易出现 UI 显示默认 `1048576` 而驱动实际按另一套阈值运行的幽灵偏差。
- **格式契约漂移**：`NGOUT003`/`NGCOM001` 等二进制帧头与 `X-Gateway-*` Header 在生产端和验收端各自硬编码，升级格式版本时必须全文 grep 碰运气。
- **Web 错误消费契约脆弱**：无稳定 `ErrorCode` 枚举导致前端/SDK 只能靠字符串匹配 `"ConfigurationUnchanged"` 或 `"Bad Request"`，且 `output_failure` 与 `WebError::serialize` 已出现 `"ServiceUnavailable"` vs `"Service Unavailable"` 不一致。

#### 4.3 业界最佳实践
- **单一事实来源常量（Owner-Local SSOT）**：不建“万能全局巨型常量表”（符合 `versions-and-digests.md` 规则 11），而是在**业务所有权所在 crate**定义具名 `pub const`（例如 `iec104::defaults::MAX_PENDING_ASDU_BYTES` 同时被 `types.rs`、`state.rs`、`metadata.rs` 引用；`commissioning::storage::policy::RESERVED_FRACTION_DIVISOR` / `MAX_ACTIVITY_RESERVE_BYTES` 与行开销结构共享同一定义）。
- **类型化 Header & 二进制帧头结构体**：在 `ng-gateway-contracts` 中统一导出 `pub mod headers { pub const CONTRACT: HeaderName = ...; }`；在帧格式所有者模块定义 `struct FormatMagic([u8; 8])` 常量，写入端与读取端（包括 `xtask`）共用或经独立版本声明校验。
- **统一 `ErrorCode` 强类型枚举**：Web 错误信封引入闭合的 `#[derive(Serialize)] #[serde(rename_all = "SCREAMING_SNAKE_CASE")] pub enum ErrorCode`，并与 OpenAPI / TypeScript codegen 绑定。

#### 4.4 目标强类型设计与 Rust 代码示例

```rust
// 1. ng-gateway-contracts/src/headers.rs — 唯一 HTTP Header 契约源
pub mod headers {
    pub const GATEWAY_CONTRACT: &str = "X-Gateway-Contract";
    pub const CONFIGURATION_REVISION: &str = "X-Gateway-Configuration-Revision";
}

// 2. ng-gateway-contracts/src/error.rs — 闭合错误码枚举，取代散落字符串与手拼 JSON
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    BadRequest,
    Unauthorized,
    Forbidden,
    NotFound,
    Conflict,
    ConfigurationUnchanged,
    UnprocessableEntity,
    TooManyRequests,
    RequestTimeout,
    PayloadTooLarge,
    EngineeringCapacity,
    EngineeringLimit,
    ServiceUnavailable,
    InternalServerError,
}

// 3. 归属协议/存储模块的 SSOT 常量（metadata.rs 与 runtime types.rs 共用同一定义）
pub mod limits {
    pub const MIB: usize = 1024 * 1024;
    pub const ACTIVITY_RESERVE_DIVISOR: usize = 8;
    pub const ACTIVITY_RESERVE_CAP_BYTES: usize = MIB;
    pub const fn activity_reserve(max_source_bytes: usize) -> usize {
        let share = max_source_bytes / ACTIVITY_RESERVE_DIVISOR;
        if share < ACTIVITY_RESERVE_CAP_BYTES { share } else { ACTIVITY_RESERVE_CAP_BYTES }
    }
}
```

---

### 类别 5：状态机与非法状态建模审计

#### 5.1 现象与精确证据

##### A. PATCH 三态建模严重分裂，存在现网反序列化缺陷
仓内对“未传 / 显式 null / 显式值”的 PATCH 三态并存 **4 套实现**：
1. **标准强类型（推荐）**：[ng-gateway-models/src/change.rs#L8-L59](../../../ng-gateway-models/src/change.rs#L8-L59) 已提供 `Patch<T>`（`Keep | Set(T)`）与 `NullablePatch<T>`（`Keep | Set(T) | Clear`），并被 `ng-gateway-contracts` 的 `point`/`device`/`app_sub`/`commissioning`/`app_queue`/`channel` 与 `domain/app_sub.rs` 使用。
2. **Web 层开倒车降级**：[ng-gateway-web/src/api/boot/topology.rs#L23-L29](../../../ng-gateway-web/src/api/boot/topology.rs#L23-L29) 专门写了个 `nullable_update<T>(patch: NullablePatch<T>) -> Option<Option<T>>` 把强枚举降级回晦涩的嵌套 `Option` 传给 `domain::UpdatePoint` / `UpdateDevice`！[app_queue.rs#L334](../../../ng-gateway-web/src/api/boot/system/resource_quotas/app_queue.rs#L334) 的 `edited<T>(Patch<T>) -> Option<T>` 同理。
3. **`serde_with::rust::double_option`**：用于 [point.rs#L220-L257](../../../ng-gateway-domain/src/domain/point.rs#L220-L257)、[device.rs#L103-L105](../../../ng-gateway-domain/src/domain/device.rs#L103-L105)、[system_settings.rs#L511-L527](../../../ng-gateway-domain/src/domain/system_settings.rs#L511-L527)。
4. **私有手写 `fn nullable_patch` 与缺失属性的高危漏洞**：[user.rs#L58-L88](../../../ng-gateway-domain/src/domain/user.rs#L58-L88) 自己手写 `fn nullable_patch`；更危险的是 [role.rs#L49-L56](../../../ng-gateway-domain/src/domain/role.rs#L49-L56)（`UpdateRole`）、[driver.rs#L69-L84](../../../ng-gateway-domain/src/domain/driver.rs#L69-L84)（`UpdateDriver`）、[app.rs#L139-L157](../../../ng-gateway-domain/src/domain/app.rs#L139-L157)（`UpdateApp`）直接声明 `Option<Option<T>>` 却**既无 `#[serde(default)]` 也无 `double_option` 反序列化器**——按标准 Serde 行为，JSON `{"description": null}` 会被反序列化为 `None`（被误判为“未修改”）而非 `Some(None)`（清空），缺失字段则直接报反序列化失败！

##### B. 核心领域与状态机存在大量“平铺多 `Option<T>` / 多 `bool`”非法状态组合
1. **IEC 61850 控制状态机 `CoWork`（14 个 `Option` + 2 个 `bool`）**：
   [ng-gateway-southward/iec61850/src/co_owner.rs#L290-L316](../../../ng-gateway-southward/iec61850/src/co_owner.rs#L290-L316) 把所有阶段专属状态平铺在一个 25 字段巨型结构体中：`phase`, `progress`, `progress_kind`, `ticket`, `phase_started`, `bytes_may_have_left`, `wire_deadline`, `selection_deadline`, `termination_deadline`, `evidence_deadline`, `late_evidence`, `cancel_reason`, `retained_outcome`。不同阶段哪些 deadline 合法、哪些必须为 `None`，全靠人脑和运行期条件分支维护。
2. **网络状态模型 `WifiStaStatus`（13/15 `Option`）与 `ApStatus`（9/13 `Option`）**：
   [ng-gateway-domain/src/domain/network.rs#L405-L494](../../../ng-gateway-domain/src/domain/network.rs#L405-L494) 用 `connected: bool` 配 13 个 `Option`、用 `active: bool` 配 9 个 `Option`，编译期允许 `connected: false` 但携带 `ssid`/`ip_address`/`connected_secs`，或 `connected: true` 但 `interface_name: None`。
3. **通道采集模式与轮询周期分离**：
   [ng-gateway-domain/src/domain/channel.rs#L47-L48](../../../ng-gateway-domain/src/domain/channel.rs#L47-L48) 与 [sdk/src/southward/model.rs#L31-L34](../../../ng-gateway-sdk/src/southward/model.rs#L31-L34) 将 `collection_type: CollectionType`（`Report | Collection`）与 `period: Option<u32>` 拆成两个独立字段，允许 `Report` 模式携带 `period: Some(1000)` 或 `Collection` 模式携带 `period: None` / `Some(0)`。
4. **点位与动作的 `TypedRange` 验证后即丢弃**：
   [ng-gateway-domain/src/domain/point.rs#L47-L60](../../../ng-gateway-domain/src/domain/point.rs#L47-L60) 与 [action.rs#L44-L57](../../../ng-gateway-domain/src/domain/action.rs#L44-L57) 明明在导入时调用了 `TypedRange::new(logical, min_value, max_value)?`（`point.rs:161`），却马上把校验产物扔掉，仍存 6 个彼此存在隐含约束的裸字段（`min_value`, `max_value`, `transform_data_type`, `transform_scale`, `transform_offset`, `transform_negate`）。
5. **控制状态机状态/阶段/掩码三元分离**：
   [ng-gateway-models/src/control/state.rs#L93-L190](../../../ng-gateway-models/src/control/state.rs#L93-L190) 的 `ControlOperationState` 虽然状态标签定义非常严谨，但状态转换方法需要同时传入 `(self, phase: Option<ControlSendPhase>, mask: u8, requires_termination: bool, requires_release: bool)`，由裸 `u8` 位掩码和可为空的 `phase` 在运行期交叉守卫合法性。
6. **北向任务与投递状态平铺布尔标志**：
   - [ng-gateway-core/src/northward/alarm_monitor.rs#L99-L104](../../../ng-gateway-core/src/northward/alarm_monitor.rs#L99-L104)：`struct Task { started: bool, running: Option<JoinHandle<()>>, failure: Option<Arc<NGError>> }`（8 种组合表示 3 种互斥状态）；同文件 [Health#L106-L115](../../../ng-gateway-core/src/northward/alarm_monitor.rs#L106-L115) 含 5 个平铺 `bool`。
   - [ng-gateway-core/src/northward/latest_delivery.rs#L482-L496](../../../ng-gateway-core/src/northward/latest_delivery.rs#L482-L496)：`sink_session_generation: Option<SessionGeneration>` + `has_connected_once: bool` + `fencing_exhausted: bool` 可组合出 `fencing_exhausted: true && sink_session_generation: Some(...)` 等非法状态。
7. **接入草稿/比对项多 `Option` 平铺**：
   [ng-gateway-contracts/src/management/commissioning/mod.rs#L384-L426](../../../ng-gateway-contracts/src/management/commissioning/mod.rs#L384-L426) 的 `DraftView`（9/17 `Option`）把新建通道草稿、已有通道编辑草稿、历史恢复草稿（`restored_from`）、已发布草稿（`change_id`）混为同一扁平结构体；[comparison.rs#L86-L120](../../../ng-gateway-domain/src/domain/commissioning/comparison.rs#L86-L120) 的 `Item`（11/15 `Option`）将新增、变更、删除、冲突 4 种互斥差异平铺在同一结构中。

##### C. 协议枚举与位域工具链高度割裂
工作区 `Cargo.toml` 已锁定 `num_enum = "=0.7.6"` 和 `bitfield-struct = "=0.13.0"`，且 `serde_repr` 被用了 65 次，但实际采用严重偏向单点：
- **只有 `ng-gateway-protocols/iec104` 正确使用了 `num_enum`（9 处）与 `bitfield-struct`（22 处）**。
- **其余 5 个协议 crate（`iec61850`、`s7`、`mc`、`dlt645`、`cjt188`）对 `num_enum` 和 `bitfield-struct` 的采用率全部为 0%**！
  - [ng-gateway-protocols/iec61850/src/mms/report/mod.rs#L33-L108](../../../ng-gateway-protocols/iec61850/src/mms/report/mod.rs#L33-L108) 手工按位拆出 9 个 `bool` 字段的 `ReportedOptions`、6 个 `bool` 的 `Reason`；[engineering/mod.rs#L594-L614](../../../ng-gateway-protocols/iec61850/src/engineering/mod.rs#L594-L614) 又复制出一份 8 个 `bool` 的 `ReportOptions` 与 5 个 `bool` 的 `ReportTriggers`！
  - [ng-gateway-domain/src/domain/commissioning/task.rs#L203-L215](../../../ng-gateway-domain/src/domain/commissioning/task.rs#L203-L215)（7 个 `bool`）与 [contracts/commissioning/mod.rs#L1056](../../../ng-gateway-contracts/src/management/commissioning/mod.rs#L1056)（7 个 `bool`）把能力位展开成 7 个裸 `bool`，尽管 [ng-gateway-sdk/src/southward/commissioning/mod.rs#L42](../../../ng-gateway-sdk/src/southward/commissioning/mod.rs#L42) 已有紧凑位域 `Features(u64)`。
  - [ng-gateway-models/src/snapshot.rs#L71-L155](../../../ng-gateway-models/src/snapshot.rs#L71-L155) 的 `SlotStateFlags(u16)` 手写位偏移（`<< 2`, `<< 4`, `<< 7`, `<< 9`, `<< 11`, `<< 13`）和掩码（`& 0b11`, `& 0b111`），极适合由 `bitfield-struct` 声明式生成零成本编译期校验的位布局。

#### 5.2 目标强类型设计与 Rust 代码示例

```rust
// 1. 全链路统一使用 ng_gateway_models::change::{Patch, NullablePatch}，彻底删除 Option<Option<T>>
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateUser {
    pub id: UserId,
    pub nickname: NonEmptyText,
    #[serde(default)]
    pub avatar: NullablePatch<AvatarUrl>,
    #[serde(default)]
    pub phone: NullablePatch<PhoneNumber>,
    #[serde(default)]
    pub email: NullablePatch<EmailAddress>,
    #[serde(default)]
    pub additional_info: NullablePatch<Box<RawValue>>,
}

// 2. 用和类型（Sum Type）消除非法组合：采集模式、Wi-Fi 状态、报警监控任务
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "collectionType", rename_all = "camelCase")]
pub enum CollectionMode {
    /// Device actively reports; polling period is unrepresentable!
    Report,
    /// Gateway actively polls at a strictly positive interval.
    Collection { period: NonZeroDuration },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum WifiStaStatus {
    Disconnected,
    Connected {
        interface_name: InterfaceName,
        ssid: Ssid,
        bssid: MacAddr,
        security: WifiSecurity,
        radio: WifiRadioLink,
        network: ActiveIpLease,
        connected_for: Duration,
    },
}

enum MonitorTaskState {
    Idle,
    Running(JoinHandle<()>),
    Failed(Arc<NGError>),
}

// 3. IEC 61850 CoWork 阶段枚举状态机（各阶段只携带当前阶段合法的截止时间与票据）
enum CoWorkPhase {
    Granting { phase: SendPhase, wire_deadline: Instant },
    Selecting { ticket: Ticket, wire_deadline: Instant, selection_deadline: Instant },
    Selected { selection_deadline: Instant },
    Operating { ticket: Ticket, wire_deadline: Instant, bytes_may_have_left: bool },
    AwaitingTermination { termination_deadline: Instant },
    CollectingLateEvidence { kind: LateEvidence, grace_deadline: Instant, retained: ControlOutcome },
    Cancelling { reason: String, ticket: Option<Ticket>, wire_deadline: Instant },
}

// 4. IEC 61850 Report 选项改用 bitflags / bitfield-struct，与 IEC 104 对齐
bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub struct ReportOptionFlags: u16 {
        const SEQUENCE_NUMBER      = 1 << 1;
        const REPORT_TIME_STAMP    = 1 << 2;
        const REASON_FOR_INCLUSION = 1 << 3;
        const DATA_SET_NAME        = 1 << 4;
        const DATA_REFERENCE       = 1 << 5;
        const BUFFER_OVERFLOW      = 1 << 6;
        const ENTRY_ID             = 1 << 7;
        const CONF_REV             = 1 << 8;
        const SEGMENTATION         = 1 << 9;
    }
}
```

---

### 类别 6：跨层类型漂移与无意义镜像定义

#### 6.1 现象与精确证据

静态分析共检出核心 crate 间 **71 组同名公开结构体/枚举**，剔除合理异义名称（如不同模块的 `Request`/`Error`）后，存在 **4 组严重的完全同义镜像漂移**：

| 领域概念 | 重复份数 | 精确重复位置 | 维护代价与漂移风险 |
|---|---|---|---|
| `OsType` / `OsArch` | **4 份** | 1. [models/src/artifact_platform.rs#L8-L55](../../../ng-gateway-models/src/artifact_platform.rs#L8-L55) (`BinaryOsType`/`BinaryArch`)<br/>2. [domain/src/enums/common.rs#L418-L435](../../../ng-gateway-domain/src/enums/common.rs#L418-L435)<br/>3. [contracts/src/management/artifact.rs#L21-L45](../../../ng-gateway-contracts/src/management/artifact.rs#L21-L45)<br/>4. [repository/src/persistence/integer_enum.rs#L94-L100](../../../ng-gateway-repository/src/persistence/integer_enum.rs#L94-L100) | 新增架构（如 RISC-V / LoongArch）需同步改 4 处 discriminant 数值与 6 段 `From` 转换！ |
| `Status`、`CollectionType`、`ReportType`、`AccessMode`、`DataPointType` | **3 份** | 1. [domain/src/enums/common.rs#L23-L390](../../../ng-gateway-domain/src/enums/common.rs#L23-L390)<br/>2. [sdk/src/southward/types.rs#L6-L45](../../../ng-gateway-sdk/src/southward/types.rs#L6-L45)<br/>3. [repository/src/persistence/integer_enum.rs#L47-L88](../../../ng-gateway-repository/src/persistence/integer_enum.rs#L47-L88) | 导致 [persistence/channel.rs#L80-L82](../../../ng-gateway-repository/src/persistence/channel.rs#L80-L82) 写出 `CollectionType::from(value.collection_type).into()` 的双跳转换！ |
| 网络管理模型（~20 个类型） | **2 份逐字复制** | [domain/src/domain/network.rs#L15-L648](../../../ng-gateway-domain/src/domain/network.rs#L15-L648) ↔ [contracts/src/management/network/{request,response}.rs](../../../ng-gateway-contracts/src/management/network/response.rs#L11-L447) | `InterfaceKind`、`IpMethod`、`LinkState`、`WifiSecurity`、`WifiBand`、`WifiMode`、`StaApCapability`、`ApMode`、`Ipv4Config`、`Ipv6Config`、`WifiStaStatus`、`ApStatus`、`NetworkCapabilities` 等约 20 个类型逐字段镜像复制。 |
| 工程 GOOSE/MMS 发布模型（~12 个类型） | **2 份逐字复制** | [domain/src/domain/engineering_goose_publication.rs](../../../ng-gateway-domain/src/domain/engineering_goose_publication.rs#L14-L115) & [engineering_publication.rs](../../../ng-gateway-domain/src/domain/engineering_publication.rs#L36-L85) ↔ [contracts/src/management/engineering/publication/](../../../ng-gateway-contracts/src/management/engineering/publication/request.rs#L13-L85) | `TrafficDomain`、`Tag`、`Source`、`Field`、`Step`、`Point`、`Device`、`MappingRequest`、`PublicationTarget`、`PublicationChannel`、`PublicationAcquisition`、`PublicationRequest` 全部双写。 |
| 其余散落双份定义 | **每项 2 份** | - `DropPolicy`：[sdk/src/northward/types.rs#L25](../../../ng-gateway-sdk/src/northward/types.rs#L25) ↔ [contracts/src/management/app_queue/mod.rs#L19](../../../ng-gateway-contracts/src/management/app_queue/mod.rs#L19)<br/>- `ConnectionPhase` / `Phase`：[sdk/src/supervision/state.rs#L17](../../../ng-gateway-sdk/src/supervision/state.rs#L17) ↔ [contracts/src/management/connection.rs#L50](../../../ng-gateway-contracts/src/management/connection.rs#L50)<br/>- `ConfigurationState`：[domain/src/domain/configuration/mod.rs#L152](../../../ng-gateway-domain/src/domain/configuration/mod.rs#L152) ↔ [repository/src/persistence/configuration_state.rs#L11](../../../ng-gateway-repository/src/persistence/configuration_state.rs#L11)<br/>- `TimeQuality`（4 份！）：[models/src/sample/mod.rs#L107](../../../ng-gateway-models/src/sample/mod.rs#L107)、[sdk/src/delivery_view.rs#L660](../../../ng-gateway-sdk/src/delivery_view.rs#L660)、[contracts/src/management/monitor.rs#L301](../../../ng-gateway-contracts/src/management/monitor.rs#L301)、[contracts/src/management/control/observation.rs#L88](../../../ng-gateway-contracts/src/management/control/observation.rs#L88)<br/>- `DecimalU64`：[contracts/src/management/connection.rs#L16](../../../ng-gateway-contracts/src/management/connection.rs#L16) ↔ [sdk/src/delivery_view.rs#L735](../../../ng-gateway-sdk/src/delivery_view.rs#L735) (及 `models/src/sample/mod.rs#L156` 的私有 `Decimal`)<br/>- `EvidenceAccess`、`IsolatedTarget`、`Parameter`、`SourceType` | 每份都在各层维护手动 `From` 转换样板，毫无领域语义差异，纯粹源于 crate 依赖边界未将共享纯值类型下沉至 `ng-gateway-models`。 |

#### 6.2 根因与治本方案
产生这些镜像的根本原因不是“DDD 边界隔离”，而是**基础纯值类型放错了层级**：`ng-gateway-models` 本就是被 `sdk`、`contracts`、`domain`、`repository`、`core`、`web` 共同依赖的**最底层零 I/O 纯模型 crate**（`DataType`、`NumericBound`、`Patch`、`NullablePatch`、`PageWindow` 已成功放在此处供全仓复用）。

**治本策略（零妥协，无 re-export）**：
1. 将所有全仓共享的闭合核心枚举（`Status`、`CollectionMode`、`ReportType`、`AccessMode`、`DataPointType`、`DropPolicy`、`ConnectionPhase`、`SourceType`、`BinaryOsType`、`BinaryArch`、`ConfigurationState`）和基础线值（`DecimalU64`、`TimeQuality`、`Transform`）**唯一下沉归属到 `ng-gateway-models`**。
2. 删除 `domain/enums/common.rs`、`sdk/southward/types.rs`、`contracts/management/artifact.rs`、`contracts/management/app_queue/mod.rs` 中的全部重复定义与双跳转换；所有调用方直接从 `ng_gateway_models` 导入（禁止 re-export）。
3. `ng-gateway-repository` 通过 `#[cfg_attr(feature = "sea-orm", ...)]` 或单一透明 DB 列适配器直接绑定 `ng_gateway_models` 枚举与 ID，彻底删除 `integer_enum.rs` 与 `configuration_state.rs` 的逐变体复制。
4. 明确 `ng-gateway-contracts` 与 `ng-gateway-domain` 的职责边界：对于**网络查询响应、工程发布请求等不存在领域行为转换的纯数据结构**，消除两层逐字镜像（或仅在 `contracts` 保留 HTTP 线契约专有差异如 `DecimalU64`/分页信封，其余值枚举与值对象直接复用 `ng-gateway-models`）。

---

## 4. 已经做得很好的部分（明确肯定与保留结论）

本着实事求是、反对过度包装的原则，以下模块已经达到很高的类型驱动工程水准，**应当作为全仓标杆予以保留与推广，而非推倒重来**：

1. **[ng-gateway-models/src/identity.rs](../../../ng-gateway-models/src/identity.rs)**：
   `ChannelId` / `DeviceId` / `PointId` / `ActionId` / `AppId`（基于 `NonZeroI32`）、`OperationId`（基于 `NonNilUuid`）、`BusinessKey`（带精确堆内存布局计费与不可见控制字符拒绝）、6 个 `NonZeroI64` 修订号类型，以及文件头的 5 个 `compile_fail` doctest 堪称教科书典范。**建议**：保留核心设计与严格反序列化校验，补齐缺失实体 ID 并向全仓（含 SeaORM、SDK、Contracts、Web）推广。
2. **[ng-gateway-models/src/generation.rs](../../../ng-gateway-models/src/generation.rs)**：
   `ActivationGeneration`、`SessionGeneration`、`CapabilityVersion`、`RouteGeneration`、`PolicyGeneration`、`RepairGeneration`、`ConfigEpoch`、`SessionEpoch` 全部基于 `NonZeroU64` + 规范十进制文本线格式 + `checked_next()` 防回绕 fail-closed 设计。**建议**：原样保留，仅需清理旧代码中绕过它们直接用裸 `u64`/`i64`/`String` 传递代次的残留处。
3. **[ng-gateway-models/src/change.rs](../../../ng-gateway-models/src/change.rs)**：
   `Patch<T>` 与 `NullablePatch<T>` 的语义与 Serde 实现非常干净精确。**建议**：原样保留为全仓唯一 PATCH 原语，反向淘汰所有 `Option<Option<T>>` 与 `nullable_update()` 降级适配器。
4. **[ng-gateway-models/src/query.rs](../../../ng-gateway-models/src/query.rs)**：
   `PageWindow` 私有化字段、封装 `1..=500` 约束与防溢出 `offset()`/`page_count()` 计算，且已被仓储多数分页接口采纳。**建议**：原样保留。
5. **[ng-gateway-models/src/value/range.rs](../../../ng-gateway-models/src/value/range.rs)** 与 **[ng-gateway-repository/src/persistence/point.rs#L33-L75](../../../ng-gateway-repository/src/persistence/point.rs#L33-L75)**：
   `NumericBound` / `TypedRange` 与 `StoredBound`（全仓目前唯一使用 `DeriveValueType` 且严格校验规范往返格式）设计非常扎实。**建议**：保留 `TypedRange` 并让 `NewPoint`/`PointModel` 直接持有 `TypedRange`，不要验证完又拆回裸 `min_value`/`max_value`。
6. **[ng-gateway-models/src/commissioning/mod.rs#L48-L145](../../../ng-gateway-models/src/commissioning/mod.rs#L48-L145)** 的闭合 `tags!` 宏与 `Acquisition` 枚举（[mod.rs#L179-L220](../../../ng-gateway-models/src/commissioning/mod.rs#L179-L220)）：
   显式排除了 `arbitrary_precision` 下内部标签反序列化的坑，并严格区分协议采样方式。**建议**：保留（注：私有辅助结构 `AcquisitionFields` 仅用于绕过 `serde` `deserialize_any` 限制，属于合理边界解码技巧，不视为反模式）。
7. **[ng-gateway-protocols/iec104/](../../../ng-gateway-protocols/iec104/src/asdu.rs#L1-L160)**：
   全仓唯一系统化贯彻 `Address`（24-bit 校验新类型）、`num_enum::{IntoPrimitive, TryFromPrimitive}`、`bitfield-struct` 声明式位域的协议核。**建议**：作为协议层的黄金模板，向 `s7`、`iec61850`、`cjt188`、`dlt645`、`mc` 推广。
8. **避免过度包装提示**：对于纯粹透传给日志/展示、无领域不变量、也不可能与其他字段混淆的普通描述文本（如 `description`、`label`、`nickname`、`message`），以及统计计数器（如 `total_requests`、`rx_packets`），**不需要强行套 Newtype**，保持原语类型以维持代码简洁。

---

## 5. 分优先级整改路线图（P0 / P1 / P2）

> 遵循零妥协原则：每一步直接修改目标类型定义与全仓调用方，**不留过渡别名、不留 re-export、不留兼容降级函数**。

### P0（编译期堵漏与契约一致性修复 — 最高优先级）

| 编号 | 整改项 | 涉及范围 | 预期收益 / 验收标准 |
|---|---|---|---|
| **P0-1** | **消灭 `Option<Option<T>>` 分裂与 Serde 缺陷，全仓统一 `Patch<T>` / `NullablePatch<T>`** | `ng-gateway-domain` (`role`, `user`, `driver`, `app`, `device`, `point`, `system_settings`)、`ng-gateway-web` (`topology.rs`, `ingress/decode/types.rs`) | 修复 `UpdateRole`/`UpdateDriver`/`UpdateApp` 缺失 `double_option` 的三态漏洞；删除 `nullable_update()`、`edited()`、私有 `fn nullable_patch`；全仓 `Option<Option<` 降为 0（合法解析器内部逻辑除外）。 |
| **P0-2** | **全栈贯通强类型 ID 与修订号 + SeaORM `DeriveValueType`** | `ng-gateway-models` → `sdk` → `contracts` → `domain` → `repository` → `core` → `web` | 补齐 `DriverId`/`PluginId`/`UserId`/`RoleId`/`MenuId`/`AppSubId`/`SessionId`/`DraftId`/`SourceId`/`TaskId`；`Runtime*` trait、SeaORM Entity、Web Extractor、`UpdateApp.expected_revision`、`AuthenticatedPrincipal` 全部切换强类型；生产代码裸 `*_id: i32` 归零，删除 4 处重复 `Uuid::parse_str(&principal.claims.jti)`。 |
| **P0-3** | **清除违反 `versions-and-digests.md` 规则 4 的 JSON `.get("...")` 业务与资格判定** | `core/commissioning/readback/mod.rs`、`models/commissioning/binding.rs`、`domain/commissioning/task.rs`、`repository/commissioning/publication/projection/`、`xtask/verify/qualification/` & `observation.rs` | 禁止 `to_value(sample)` 后删键比对；一等协议（IEC 104 / IEC 61850 / OPC UA）配置边界一次性反序列化为强类型枚举；`xtask` 资格与观测验收报告全部使用 `#[derive(Deserialize)] #[serde(deny_unknown_fields)]` 结构体。 |
| **P0-4** | **权限模型与 `PageQuery` 枚举强类型化** | `ng-gateway-domain/src/authentication.rs`、`core/commissioning/mod.rs`、`web/api/boot/ws/monitor.rs`、`domain/*PageQuery` | `Permission` 消除所有字符串化 `Scope(String)` / `Resource { String, String }`；所有 `*PageQuery` 的 `status`/`source`/`os_type`/`os_arch`/`type`/`data_type`/`access_mode` 改为强枚举，`SortParams` 改为资源专属排序字段枚举。 |

### P1（非法状态消灭与跨层单一事实来源整合）

| 编号 | 整改项 | 涉及范围 | 预期收益 / 验收标准 |
|---|---|---|---|
| **P1-1** | **下沉共享核心枚举到 `ng-gateway-models`，消除 3~4 份镜像拷贝** | `models`、`domain`、`contracts`、`sdk`、`repository` | 合并 `OsType`/`OsArch`/`SourceType`/`Status`/`CollectionMode`/`ReportType`/`AccessMode`/`DataPointType`/`DropPolicy`/`ConnectionPhase`/`ConfigurationState`/`TimeQuality`/`DecimalU64`；删除 `repository/integer_enum.rs` 与 `configuration_state.rs` 的逐变体复制及双跳转换；归并 `network` 与 `engineering_publication` 的 `domain`↔`contracts` 镜像。 |
| **P1-2** | **统一 32 字节 SHA-256 摘要原语 `Sha256<Tag>`** | `models`、`sdk`、`domain`、`contracts`、`ui-manifest` | 用单一 Phantom-Tagged `Sha256<Tag>` 替代 9 种手写包装和 `DriverArtifactIdentity.checksum: String`；统一 64 位小写 hex 线格式，消灭 `IntentDigest`/`DependencyDigest` 序列化为字节数组的不一致问题。 |
| **P1-3** | **关键状态机重构为 Enum / Typestate，消除平铺多 `Option` / 多 `bool`** | `southward/iec61850/co_owner.rs` (`CoWork`)、`domain/network.rs` (`WifiStaStatus`/`ApStatus`)、`domain/channel.rs` (`CollectionMode`)、`domain/point.rs` (`TypedRange` + `Transform`)、`core/northward/{alarm_monitor,latest_delivery}.rs`、`models/control/state.rs` | 各阶段非法组合不可构造；`ControlOperationState` 的 `mask: u8` 替换为强类型位标志；`ResetUserPassword.new_password` 改为非空强类型。 |
| **P1-4** | **物理量、超时与重试策略强类型化（Parse, Don't Validate）** | `sdk/{retry.rs, southward/model.rs}`、`domain/{settings.rs, commissioning/limits.rs, driver.rs}`、`core/network/platform/linux.rs` | `ConnectionPolicy`/`RetryPolicy` 采用 `NonZeroDuration`、`RetryLimit`、`UnitInterval`、`BackoffMultiplier`、`BackoffBounds` 并在反序列化边界一次性解析；区分 `UnixMillis` 与 `DateTime<Utc>`；文件大小禁用有符号 `i64`；提炼 `linux.rs` 等 25 处内联 `Duration` 魔法字面量。 |

### P2（协议栈现代化与魔法常量收口）

| 编号 | 整改项 | 涉及范围 | 预期收益 / 验收标准 |
|---|---|---|---|
| **P2-1** | **向所有协议核推广 `num_enum` + `bitfield-struct` / `bitflags`** | `protocols/{s7, iec61850, cjt188, dlt645, mc}`、`models/snapshot.rs` (`SlotStateFlags`) | 消灭 `s7` 51 处原始十六进制匹配分支、`iec61850` 9/8/6/5-bool 报告位结构、`cjt188` 跨 crate 重复表计类型表；`SlotStateFlags` 切换为声明式 `bitfield-struct`。 |
| **P2-2** | **建立单一事实来源的格式魔数、Header 常量、驱动默认阈值与 Web `ErrorCode`** | `contracts`、`web/response/error.rs`、`core`、`repository/commissioning/storage`、`southward/*/metadata.rs` | 统一导出 `X-Gateway-*` Header 常量；将 `NGOUT003`/`NGCOM001`/`NGRCB002`/`NGAP*`/`NGPKI001` 纳入具名格式版本常量；`southward/*/metadata.rs` 直接引用各自 `types.rs` 默认常量；`storage` 的行开销与预留比例收口为单一具名常量；`WebError` 与 `output_failure` 共用闭合 `ErrorCode` 枚举。 |
| **P2-3** | **表格导入行反序列化强类型化** | `domain/{point,action,device}.rs`、`web/api/boot/channel/mod.rs` | 用 `#[derive(Deserialize)]` 的导入行结构体替代 `Map<String, Value>` 逐键提取，消除 `channel/mod.rs` 两段重复提取代码。 |

---

## 6. 需要用户拍板的开放问题

以下架构决策涉及外部契约、公共 SDK 边界或依赖策略，建议由项目负责人明确拍板：

1. **SeaORM 强类型列集成路径选择**：
   是允许 `ng-gateway-models` 通过可选 Cargo feature（如 `features = ["sea-orm"]`，默认关闭，零侵入 `sdk` 与外部消费者）直接为 `ChannelId`/`DeviceId`/核心枚举实现 `sea_orm::ValueType` + `TryGetable` + `Nullable`；还是保持 `ng-gateway-models` 对 `sea-orm` 零感知，仅在 `ng-gateway-repository` 内部通过单一通用泛型包装 `DbCol<T>` 适配？
   *（审计倾向：前者最优——让 `ng-gateway-repository` 实体字段直接写作 `pub channel_id: ChannelId`、`pub status: Status`，零包装层，同时默认编译特性下 `ng-gateway-models` 仍 100% 纯净无 I/O 依赖。）*
2. **外部 REST API / UI Wire 破坏式演进的边界接受度**：
   - `CollectionType + period: Option<u32>` 改为 Tagged Enum `CollectionMode`，`WifiStaStatus` / `ApStatus` 改为 Tagged Enum，`WebError` 引入统一 `SCREAMING_SNAKE_CASE` `ErrorCode`，以及 `IntentDigest`/`DependencyDigest` 从字节数组改回 64 位小写 hex 字符串，都会破坏现有 `ng-gateway-ui` TypeScript 契约。
   - 确认是否一步到位破坏式重生成 `ng-gateway-ui` 的 TypeScript 契约（利用本仓已有的 `contract_codegen` 门禁同步更新前后端），绝不保留旧字段兼容层？
3. **动态第三方插件 `driver_config` 的分层边界**：
   对于仓内一等协议（`opcua`/`iec104`/`iec61850`），主机深度参与接入、绑定与投影，强烈建议强类型化；但对于外部动态加载（`cdylib`）的通用/第三方驱动，主机是否同意采用“**核心接入协议强类型枚举 + 未知插件载荷统一封装为不透明 `Box<RawValue>`（严禁主机按 `.get("...")` 窥探）**”的混合边界？
4. **标量 Newtype 工具链选型（`nutype` vs 仓内极简宏）**：
   本仓已有成熟且零外部宏依赖的 `persistent_id!`、`revision!`、`define_generation!`、`tags!` 模式，且 `Cargo.toml` 对供应链依赖管控极严。在补充 `NonEmptyText`、`DriverType`、`UnitInterval`、`BackoffMultiplier`、`NonZeroDuration` 时，是继续采用**仓内自研零依赖宏/小模块**（编译快、零供应链审计负担），还是引入 `nutype` + `bitflags`（减少少量样板）？
   *（审计倾向：仓内已有 `bitfield-struct`、`num_enum`、`serde_with`；对于纯位标志建议按需评估引入无依赖的 `bitflags` 2.x 或复用 `bitfield-struct`，而标量 Newtype 沿用仓内零依赖宏体系最契合本仓供应链治理哲学。）*
5. **时间字段在 JSON 契约上的表示风格**：
   超时期限/周期在 JSON / TOML 线格式上继续采用整型毫秒（如 `serde_with::DurationMilliSeconds<u64>`，前端数值输入框友好，但 Rust 内部全部转为 `Duration`/`NonZeroDuration`），还是对配置类时间全面改用 `humantime` 字符串（如 `"10s"`、`"500ms"`）？
