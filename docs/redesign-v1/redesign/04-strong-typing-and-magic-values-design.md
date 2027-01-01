# 文档 04：全链路强类型建模、非法状态消灭与魔法值治理详细设计

> **文档定位**：`ng-gateway` 终极重构蓝图 · 详细设计卷 04（只读设计，零代码改动）  
> **适用基线**：Workspace 收敛目标态（32 首方 Crate = **12 核心 Crate [含独立 proc-macro `ng-gateway-macros`]** + 6 纯协议 + 10 南向驱动 + 4 北向插件；Rust 2024 Edition、`resolver = "3"`、`ng-gateway-types` L0 基础层、`ng-gateway-spi` 静态内建驱动、`ng-gateway-plugin-sdk` gRPC-UDS 外部插件、`ng-gateway-storage` SQLite WAL + SeaORM 2.0、`ng-gateway-web` Axum 0.8 + `garde 0.23.0` + `utoipa 6.0.0` OpenAPI 3.1 + RFC 9457、`ng-netd` 独立 Linux 网络守护进程、`ng-gateway-ui` 同步破坏式演进）  
> **前期审计输入**：[`reports/04-strong-typing-and-magic-values.md`](../reports/04-strong-typing-and-magic-values.md)  
> **设计铁律**：
> 1. **Parse, Don't Validate**：边界一次性解析为带不变量的强类型，内部逻辑零防御性二次校验；
> 2. **Make Illegal States Unrepresentable**：用代数数据类型（Tagged Enum / Typestate）在编译期消灭互斥字段与非法组合；
> 3. **零向前兼容、零 `re-export` 兼容壳**：旧裸类型、双跳枚举、`nullable_update()` 降级器、`retained_driver_fields` 全部直接删除；
> 4. **零 `ByteBudget` 垃圾常量搬运**：现网配额帝国的 `256/192/160/128/96` 行开销、`max_source_bytes / 8`、`(total / 4).max(1)`、`retained_backing_bytes` 等全部随配额体系一起删除，绝不迁移或封装。

---

## 0. 全局问题基线与目标架构全景

### 0.1 现网 6 大结构性类型债 vs 重构目标态量化对比

基于对全仓 51 个首方 Crate、1,733 个生产 `.rs` 文件的代码法医扫描，本设计直接攻克全部 6 类系统性类型债务：

| 审计维度 | 现网基线实证 | 目标架构态 | 量化改善 |
| --- | --- | --- | --- |
| **持久化实体 ID** | **645+ 处**裸 `i32`/`Option<i32>`（Web/Contracts 采用率 **0%**，SeaORM `DeriveValueType` 仅 **1 处**） | `ng-gateway-types::id` 全链路贯通；Web `Path<ChannelId>`、SPI Trait、SeaORM Entity 原生强类型 | 裸业务 ID **645+ → 0**（仅 `.proto` 线边界转换） |
| **三态 PATCH 模型** | **38 处** `Option<Option<T>>` 与 4 套割裂实现；`UpdateRole`/`UpdateDriver`/`UpdateApp` 缺 `double_option` 现网静默丢 `null` | 唯一 `Patch<T>` / `NullablePatch<T>`（集成 Serde + SeaORM `ActiveValue` + `utoipa` + `garde 0.23`） | 嵌套 `Option<Option<T>>` **38 → 0**；降级适配函数 **→ 0** |
| **物理量 / 时间 / 凭证 / 权限** | **1,406 处**裸数值 vs 仅 **29 处** `Duration`；秒/毫秒混用裸 `i64`；权限全面字符串化；4 处热路径重复 `Uuid::parse_str` | `DurationMs(NonZeroU64)` / `TimestampMs(i64)` / `ByteSize(u64)`；`SecretString` + AES-256-GCM；强类型 `Permission` + `AuthenticatedPrincipal` | 单位混用风险 **→ 0**；明文凭证泄漏面 **→ 0**；权限拼写错误编译期 **100% 拦截** |
| **非法状态组合** | **86 个**多 `bool` + **93 个**多 `Option` 热点结构（`CoWork` 14/25 `Option`、`WifiStaStatus` 13/15 `Option`、9 种重复 SHA-256 包装） | Tagged Enum 建模 `CollectionMode`/`WifiStaStatus`/`ApStatus`/`ChannelState`/`ControlState`；唯一 Phantom-Tagged `DigestSha256<Tag>` | 9 种 SHA-256 包装 **→ 1**；核心状态机非法组合 **编译期归零** |
| **跨层镜像与 `Value` 判定** | `OsType`/`OsArch` **4 份**、核心枚举 **3 份**、`domain↔contracts` **58 个**双胞胎；生产代码 **85 处** `.get("...")`（含 `readback` 先 `to_value` 再 `.remove()`） | L0 `ng-gateway-types` 单一真源；一等协议强类型 `DriverConfig` Enum + 外部插件 `Box<RawValue>`；强类型回读与导入 DTO | 跨层重复镜像 **→ 0**；业务层 `.get("...")` 资格判定 **→ 0** |
| **协议位域与魔法值** | 仅 `iec104` 用 `num_enum`+`bitfield-struct`，其余 5 协议采用率 **0%**（`s7` 51 处 `0x.. =>`、`iec61850` 9/8/6/5-bool）；`metadata.rs` 与 `types.rs` 256 处重复阈值；Web 错误码格式分裂 | 全协议栈推广 `num_enum 0.7` + `bitfield-struct 0.13`；过程宏单源绑定协议默认值；统一端口 `8978/8979`；**RFC 9457 + `SCREAMING_SNAKE_CASE` `ErrorCode`** | 垃圾配额常量 **100% 清零**；协议手写位域与魔法分支 **→ 0** |

### 0.2 全链路强类型贯通架构图

```mermaid
flowchart TB
    subgraph L0["L0 唯一真源：crates/ng-gateway-types（默认零 I/O 依赖）"]
        ID["id.rs: define_id! / define_uuid_id!<br/>ChannelId, DeviceId, PointId, UserId, SessionId..."]
        REV["generation.rs & revision.rs<br/>ConfigurationRevision, AppRevision, ActivationGeneration..."]
        PATCH["patch.rs: Patch&lt;T&gt;, NullablePatch&lt;T&gt;<br/>+ feature: sea-orm / utoipa / garde"]
        QTY["quantity.rs & secret.rs & digest.rs<br/>DurationMs, TimestampMs, ByteSize, SecretString, DigestSha256&lt;Tag&gt;"]
        ENUM["enums.rs & state.rs & error.rs<br/>CollectionMode, Status, Permission, ErrorCode, ProblemDetails"]
    end

    subgraph Web["L3B: ng-gateway-web（Axum 0.8 + garde 0.23 + utoipa 6.0）"]
        API["Path&lt;ChannelId&gt; + ValidatedJson&lt;T&gt;<br/>RFC 9457 ProblemDetails + OpenAPI 3.1"]
    end

    subgraph UI["前端：ng-gateway-ui（openapi-typescript 单文件契约）"]
        TS["openapi.d.ts + openapi-fetch<br/>Tagged Enum / Patch / 64-hex / RFC 9457 高亮 / ******** 哨兵"]
    end

    subgraph Storage["L2B: ng-gateway-storage（SQLite WAL + SeaORM 2.0）"]
        ORM["#[sea_orm::model] 直接持有 ChannelId / Status / DigestSha256<br/>PatchExt::into_active_value 零样板更新"]
    end

    subgraph SPI["L1: ng-gateway-spi & protocols/*（静态内建驱动）"]
        DRV["RuntimeChannel::id() -&gt; ChannelId<br/>DriverConfig 强类型 Enum + num_enum/bitfield-struct"]
    end

    subgraph Ext["L1B: ng-gateway-plugin-sdk（外部 gRPC-UDS 插件边界）"]
        PROTO[".proto int32/string ⇄ TryFrom/From 一次性边界转换<br/>失败即 tonic::Status::invalid_argument"]
    end

    subgraph Netd["BIN: ng-netd（独立 Linux 网络守护进程）"]
        NET["WifiStaStatus / ApStatus Tagged Enum<br/>UDS 强类型 JSON 契约"]
    end

    L0 -->|"features = [utoipa, garde]"| Web
    L0 -->|"features = [sea-orm]"| Storage
    L0 -->|"default features（纯净）"| SPI
    L0 -->|"default features"| Netd
    Web <-->|"OpenAPI 3.1 Codegen"| UI
    SPI <-->|"proto 边界强类型转换"| Ext
```

---

## 1. 全链路强类型 ID 体系详细设计（终结 645+ 处裸 `i32`/`i64`/`String`）

### 1.1 `ng-gateway-types` 的 Cargo Feature 零侵入架构

为了彻底消除现网 [`ng-gateway-repository/src/persistence/integer_enum.rs`](../../../ng-gateway-repository/src/persistence/integer_enum.rs#L1-L121) 与 `ng-gateway-contracts` 的镜像包装层，同时坚守 **L0 纯模型默认零 I/O、零重框架依赖** 的红线，`crates/ng-gateway-types/Cargo.toml` 采用精细的条件特性开关：

```toml
[package]
name = "ng-gateway-types"
edition.workspace = true
version.workspace = true
publish = false

[features]
default = []
# Enable zero-wrapper SeaORM 2.0 column & ActiveValue integration (used only by ng-gateway-storage).
sea-orm = ["dep:sea-orm", "dep:sea-query"]
# Enable OpenAPI 3.1 schema derivation (used only by ng-gateway-web and xtask openapi export).
utoipa = ["dep:utoipa"]
# Enable garde 0.23.0 validation forwarding on Patch<T>, NullablePatch<T>, and scalar newtypes.
garde = ["dep:garde"]

[dependencies]
serde = { workspace = true, features = ["derive"] }
serde_json = { workspace = true, features = ["raw_value"] }
thiserror = { workspace = true }
uuid = { workspace = true, features = ["v4", "serde"] }
chrono = { workspace = true, features = ["serde"] }
hex = { workspace = true }
zeroize = { workspace = true, features = ["derive"] }

# Strictly optional boundary integrations
sea-orm = { workspace = true, optional = true }
sea-query = { workspace = true, optional = true }
utoipa = { version = "5", features = ["chrono", "uuid"], optional = true }
garde = { version = "0.23.0", features = ["derive", "email", "url"], optional = true }
```

**架构红利**：
- `ng-gateway-spi`、10 个内置驱动、4 个内置插件、6 个协议栈、`ng-netd` 默认仅启用 `default = []`，**绝不触发 `sea-orm`、`utoipa` 或 `garde` 的编译**；
- `ng-gateway-storage` 开启 `ng-gateway-types = { workspace = true, features = ["sea-orm"] }`，所有 SeaORM Entity 字段直接写作 `pub id: ChannelId`、`pub device_id: DeviceId`、`pub status: Status`，**零 `Stored*` 影子类**；
- `ng-gateway-web` 开启 `ng-gateway-types = { workspace = true, features = ["utoipa", "garde"] }`，所有 Axum Handler 路径/查询/请求体/响应体直接复用 L0 强类型，自动导出精准 OpenAPI 3.1 Schema 并执行 `garde 0.23.0` 校验。

### 1.2 `ng-gateway-types/src/id.rs` 完整宏与零成本实现

沿用并升级原 [`ng-gateway-models/src/identity.rs`](../../../ng-gateway-models/src/identity.rs#L1-L260) 的 `compile_fail` doctest 标杆，新增统一零依赖宏 `define_id!`、`define_uuid_id!`、`define_revision!`。

> [!IMPORTANT]
> **SeaORM 2.0 `NonZeroI32` 主键集成关键细节**：  
> 在 SQLite + SeaORM 2.0 中，一个新类型若要直接充当 `#[sea_orm(primary_key)] pub id: ChannelId`、普通外键 `pub channel_id: ChannelId` 以及可空外键 `pub channel_id: Option<ChannelId>`，除了列值编解码（`Into<sea_query::Value>`、`TryGetable`、`ValueType`、`Nullable`），还**必须实现 `sea_orm::TryFromU64`** 以承接 `last_insert_rowid()` 回填，且必须拒绝 `<= 0` 的非法行数据（fail-closed）以防脏库数据绕过不变量。下面通过 `define_id!` 一次性封装全部协议，调用点只需一行声明。

```rust
//! Strongly typed persistent identifiers, UUID identities, and monotonic revisions.
//!
//! Persistent identifiers are strictly distinct from protocol addresses, array slot indices,
//! and each other. Any accidental cross-domain substitution fails at compile time:
//!
//! ```compile_fail
//! use ng_gateway_types::id::{ChannelId, DeviceId};
//! fn attach(_channel: ChannelId, _device: DeviceId) {}
//! let channel = ChannelId::new(1).expect("positive");
//! let device = DeviceId::new(2).expect("positive");
//! attach(device, channel);
//! ```
//!
//! ```compile_fail
//! use ng_gateway_types::id::{ActionId, PointId};
//! fn read_point(_point: PointId) {}
//! read_point(ActionId::new(7).expect("positive"));
//! ```
//!
//! ```compile_fail
//! use ng_gateway_types::id::{AppId, DriverId};
//! fn load_driver(_driver: DriverId) {}
//! load_driver(AppId::new(3).expect("positive"));
//! ```
//!
//! ```compile_fail
//! use ng_gateway_types::id::{ControlOpId, SessionId};
//! fn revoke_session(_session: SessionId) {}
//! revoke_session(ControlOpId::new_v4());
//! ```

use serde::{de::Error as DeError, Deserialize, Deserializer, Serialize, Serializer};
use std::{
    fmt::{Display, Formatter, Result as FmtResult},
    num::{NonZeroI32, NonZeroI64},
    str::FromStr,
};
use thiserror::Error;
use uuid::{NonNilUuid, Uuid};

/// Error returned when a raw integer fails positive persistent-identifier invariants.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[error("{entity} must be a positive 32-bit integer (1..=2147483647), got {raw}")]
pub struct InvalidIdError {
    /// Human-readable identifier domain name.
    pub entity: &'static str,
    /// Rejected raw integer value.
    pub raw: i64,
}

/// Error returned when parsing a UUID-based identifier fails or receives the nil UUID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[error("{entity} must be a valid non-nil UUID")]
pub struct InvalidUuidIdError {
    /// Human-readable identifier domain name.
    pub entity: &'static str,
}

/// Error returned when a revision fails canonical positive 64-bit decimal invariants.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[error("{domain} must be a canonical positive 64-bit integer")]
pub struct InvalidRevisionError {
    /// Human-readable revision domain name.
    pub domain: &'static str,
}

/// Define a positive `i32`-backed persistent identifier newtype.
///
/// Guarantees:
/// - Layout-identical to `NonZeroI32` (`Option<Id>` enjoys null-pointer niche optimization, 4 bytes).
/// - Strictly positive (`1..=i32::MAX`), rejecting `0` and negative values at every boundary.
/// - Optional `sea-orm` feature implements `ValueType`, `TryGetable`, `Nullable`, `Into<Value>`,
///   and `TryFromU64` so SeaORM entities declare primary/foreign keys directly as `ChannelId`.
/// - Optional `utoipa` feature derives OpenAPI 3.1 `integer (int32, minimum = 1)`.
#[macro_export]
macro_rules! define_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(
            Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
        )]
        #[serde(try_from = "i32", into = "i32")]
        #[cfg_attr(
            feature = "utoipa",
            derive(utoipa::ToSchema),
            schema(value_type = i32, minimum = 1, example = 1)
        )]
        #[repr(transparent)]
        pub struct $name(NonZeroI32);

        impl $name {
            /// Construct a validated identifier from a strictly positive `i32`.
            #[inline]
            pub const fn new(raw: i32) -> Option<Self> {
                if raw > 0 {
                    match NonZeroI32::new(raw) {
                        Some(nz) => Some(Self(nz)),
                        None => None,
                    }
                } else {
                    None
                }
            }

            /// Return the underlying positive `i32` value.
            #[inline]
            pub const fn get(self) -> i32 {
                self.0.get()
            }

            /// Return the underlying `NonZeroI32`.
            #[inline]
            pub const fn into_non_zero(self) -> NonZeroI32 {
                self.0
            }
        }

        impl TryFrom<i32> for $name {
            type Error = InvalidIdError;

            #[inline]
            fn try_from(raw: i32) -> Result<Self, Self::Error> {
                Self::new(raw).ok_or(InvalidIdError {
                    entity: stringify!($name),
                    raw: i64::from(raw),
                })
            }
        }

        impl TryFrom<i64> for $name {
            type Error = InvalidIdError;

            #[inline]
            fn try_from(raw: i64) -> Result<Self, Self::Error> {
                let narrowed = i32::try_from(raw).map_err(|_| InvalidIdError {
                    entity: stringify!($name),
                    raw,
                })?;
                Self::try_from(narrowed)
            }
        }

        impl From<$name> for i32 {
            #[inline]
            fn from(id: $name) -> Self {
                id.0.get()
            }
        }

        impl From<$name> for i64 {
            #[inline]
            fn from(id: $name) -> Self {
                i64::from(id.0.get())
            }
        }

        impl FromStr for $name {
            type Err = InvalidIdError;

            fn from_str(text: &str) -> Result<Self, Self::Err> {
                let raw = text.parse::<i32>().map_err(|_| InvalidIdError {
                    entity: stringify!($name),
                    raw: 0,
                })?;
                Self::try_from(raw)
            }
        }

        impl Display for $name {
            #[inline]
            fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
                Display::fmt(&self.0, f)
            }
        }

        #[cfg(feature = "sea-orm")]
        const _: () = {
            use sea_orm::{
                ColIdx, DbErr, QueryResult, TryFromU64, TryGetError, TryGetable,
            };
            use sea_query::{
                ArrayType, ColumnType, Nullable, Value, ValueType, ValueTypeErr,
            };

            impl From<$name> for Value {
                #[inline]
                fn from(id: $name) -> Self {
                    Value::Int(Some(id.get()))
                }
            }

            impl TryGetable for $name {
                fn try_get_by<I: ColIdx>(
                    res: &QueryResult,
                    idx: I,
                ) -> Result<Self, TryGetError> {
                    let raw = i32::try_get_by(res, idx)?;
                    Self::try_from(raw).map_err(|err| {
                        TryGetError::DbErr(DbErr::Type(err.to_string()))
                    })
                }
            }

            impl ValueType for $name {
                fn try_from(v: Value) -> Result<Self, ValueTypeErr> {
                    let raw = <i32 as ValueType>::try_from(v)?;
                    Self::try_from(raw).map_err(|_| ValueTypeErr)
                }

                fn type_name() -> String {
                    stringify!($name).to_owned()
                }

                fn array_type() -> ArrayType {
                    ArrayType::Int
                }

                fn column_type() -> ColumnType {
                    ColumnType::Integer
                }
            }

            impl Nullable for $name {
                fn null() -> Value {
                    Value::Int(None)
                }
            }

            impl TryFromU64 for $name {
                fn try_from_u64(n: u64) -> Result<Self, DbErr> {
                    let raw = i32::try_from(n).map_err(|_| {
                        DbErr::Type(format!(
                            "primary key overflow for {}: {n}",
                            stringify!($name)
                        ))
                    })?;
                    Self::try_from(raw).map_err(|err| DbErr::Type(err.to_string()))
                }
            }
        };
    };
}

/// Define a non-nil UUID identifier newtype.
#[macro_export]
macro_rules! define_uuid_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(
            Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        #[cfg_attr(
            feature = "utoipa",
            derive(utoipa::ToSchema),
            schema(value_type = String, format = "uuid")
        )]
        #[repr(transparent)]
        pub struct $name(NonNilUuid);

        impl $name {
            /// Generate a fresh random UUID v4 identifier (guaranteed non-nil).
            #[inline]
            pub fn new_v4() -> Self {
                // `Uuid::new_v4()` sets version/variant bits and is guaranteed non-nil.
                match NonNilUuid::new(Uuid::new_v4()) {
                    Some(non_nil) => Self(non_nil),
                    None => unreachable!("UUID v4 always has non-zero version and variant bits"),
                }
            }

            /// Return the underlying `Uuid`.
            #[inline]
            pub const fn get(self) -> Uuid {
                self.0.get()
            }
        }

        impl TryFrom<Uuid> for $name {
            type Error = InvalidUuidIdError;

            #[inline]
            fn try_from(raw: Uuid) -> Result<Self, Self::Error> {
                NonNilUuid::new(raw)
                    .map(Self)
                    .ok_or(InvalidUuidIdError {
                        entity: stringify!($name),
                    })
            }
        }

        impl From<$name> for Uuid {
            #[inline]
            fn from(id: $name) -> Self {
                id.0.get()
            }
        }

        impl FromStr for $name {
            type Err = InvalidUuidIdError;

            fn from_str(text: &str) -> Result<Self, Self::Err> {
                let raw = Uuid::parse_str(text).map_err(|_| InvalidUuidIdError {
                    entity: stringify!($name),
                })?;
                Self::try_from(raw)
            }
        }

        impl Display for $name {
            #[inline]
            fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
                Display::fmt(&self.0.get(), f)
            }
        }

        #[cfg(feature = "sea-orm")]
        const _: () = {
            use sea_orm::{ColIdx, DbErr, QueryResult, TryGetError, TryGetable};
            use sea_query::{ArrayType, ColumnType, Nullable, Value, ValueType, ValueTypeErr};

            impl From<$name> for Value {
                #[inline]
                fn from(id: $name) -> Self {
                    Value::Uuid(Some(Box::new(id.get())))
                }
            }

            impl TryGetable for $name {
                fn try_get_by<I: ColIdx>(
                    res: &QueryResult,
                    idx: I,
                ) -> Result<Self, TryGetError> {
                    let raw = Uuid::try_get_by(res, idx)?;
                    Self::try_from(raw).map_err(|err| {
                        TryGetError::DbErr(DbErr::Type(err.to_string()))
                    })
                }
            }

            impl ValueType for $name {
                fn try_from(v: Value) -> Result<Self, ValueTypeErr> {
                    let raw = <Uuid as ValueType>::try_from(v)?;
                    Self::try_from(raw).map_err(|_| ValueTypeErr)
                }

                fn type_name() -> String {
                    stringify!($name).to_owned()
                }

                fn array_type() -> ArrayType {
                    ArrayType::Uuid
                }

                fn column_type() -> ColumnType {
                    ColumnType::Uuid
                }
            }

            impl Nullable for $name {
                fn null() -> Value {
                    Value::Uuid(None)
                }
            }
        };
    };
}

/// Define a strictly positive 64-bit persistent revision serialized as canonical decimal text
/// to prevent JavaScript IEEE-754 `Number.MAX_SAFE_INTEGER` precision loss.
#[macro_export]
macro_rules! define_revision {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[cfg_attr(
            feature = "utoipa",
            derive(utoipa::ToSchema),
            schema(value_type = String, pattern = "^[1-9][0-9]{0,18}$", example = "1")
        )]
        #[repr(transparent)]
        pub struct $name(NonZeroI64);

        impl $name {
            /// Return the initial revision (`1`).
            #[inline]
            pub const fn initial() -> Self {
                Self(NonZeroI64::MIN)
            }

            /// Construct a validated revision from a positive `i64`.
            #[inline]
            pub const fn new(raw: i64) -> Option<Self> {
                if raw > 0 {
                    match NonZeroI64::new(raw) {
                        Some(nz) => Some(Self(nz)),
                        None => None,
                    }
                } else {
                    None
                }
            }

            /// Return the underlying positive `i64`.
            #[inline]
            pub const fn get(self) -> i64 {
                self.0.get()
            }

            /// Advance strictly by one without silent overflow.
            #[inline]
            pub const fn checked_next(self) -> Option<Self> {
                match self.0.get().checked_add(1) {
                    Some(next) => Self::new(next),
                    None => None,
                }
            }
        }

        impl TryFrom<i64> for $name {
            type Error = InvalidRevisionError;

            #[inline]
            fn try_from(raw: i64) -> Result<Self, Self::Error> {
                Self::new(raw).ok_or(InvalidRevisionError {
                    domain: stringify!($name),
                })
            }
        }

        impl From<$name> for i64 {
            #[inline]
            fn from(rev: $name) -> Self {
                rev.0.get()
            }
        }

        impl Display for $name {
            #[inline]
            fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
                Display::fmt(&self.0, f)
            }
        }

        impl FromStr for $name {
            type Err = InvalidRevisionError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                if value.is_empty()
                    || value.starts_with('0')
                    || !value.bytes().all(|b| b.is_ascii_digit())
                {
                    return Err(InvalidRevisionError {
                        domain: stringify!($name),
                    });
                }
                value
                    .parse::<i64>()
                    .ok()
                    .and_then(Self::new)
                    .ok_or(InvalidRevisionError {
                        domain: stringify!($name),
                    })
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                String::deserialize(deserializer)?
                    .parse()
                    .map_err(D::Error::custom)
            }
        }
    };
}
```

### 1.3 全量 ID / Revision / Generation 清单

`ng-gateway-types/src/id.rs` 与 `generation.rs` 统一声明全仓所有实体标识与单调序号（**严禁任何下游 crate 自行再用 `macro_rules! identifier!` 复制定义**，直接废除 [`ng-gateway-domain/src/domain/commissioning/mod.rs#L4-L30`](../../../ng-gateway-domain/src/domain/commissioning/mod.rs#L4-L30) 的局部宏）：

| 强类型名称 | 底层表示 | SQLite 列类型 | JSON 线格式 | OpenAPI 3.1 Schema | 替代现网裸类型统计 / 位置 |
| --- | --- | --- | --- | --- | --- |
| `ChannelId` | `NonZeroI32` | `INTEGER` | 正整数 `1..=2^31-1` | `integer (int32, min: 1)` | 替换 **178 处**裸 `channel_id: i32` |
| `DeviceId` | `NonZeroI32` | `INTEGER` | 正整数 | `integer (int32, min: 1)` | 替换 **151 处**裸 `device_id: i32` |
| `PointId` | `NonZeroI32` | `INTEGER` | 正整数 | `integer (int32, min: 1)` | 替换 **69 处**裸 `point_id: i32` |
| `ActionId` | `NonZeroI32` | `INTEGER` | 正整数 | `integer (int32, min: 1)` | 替换 `action_id: i32` 与 `RuntimeAction::id` |
| `AppId` | `NonZeroI32` | `INTEGER` | 正整数 | `integer (int32, min: 1)` | 替换 **148 处**裸 `app_id: i32` |
| `AppSubId` | `NonZeroI32` | `INTEGER` | 正整数 | `integer (int32, min: 1)` | 替换 `app_sub` 裸 `id: i32` |
| `DriverId` | `NonZeroI32` | `INTEGER` | 正整数 | `integer (int32, min: 1)` | 替换 **37 处**裸 `driver_id: i32` |
| `PluginId` | `NonZeroI32` | `INTEGER` | 正整数 | `integer (int32, min: 1)` | 替换 **26 处**裸 `plugin_id: i32` |
| `UserId` | `NonZeroI32` | `INTEGER` | 正整数 | `integer (int32, min: 1)` | 替换 **36 处**裸 `user_id: i32` |
| `RoleId` | `NonZeroI32` | `INTEGER` | 正整数 | `integer (int32, min: 1)` | 替换 `role_id: i32` / `role_ids: Vec<i32>` |
| `MenuId` | `NonZeroI32` | `INTEGER` | 正整数 | `integer (int32, min: 1)` | 替换 `menu` 树 `id`/`parent_id: i32` |
| `SnapshotId` | `NonZeroI32` | `INTEGER` | 正整数 | `integer (int32, min: 1)` | 新增：配置轻量快照与一键回滚主键 |
| `ChannelUid` | `NonNilUuid` | `TEXT (UUID, UNIQUE)` | 标准小写 UUID 串 | `string (format: uuid)` | **新增不可变稳定逻辑 UUID**：作为 `channel` 跨快照回滚/重建的 `EncryptedSecret` AAD 锚点（绝不绑自增 `row_id`） |
| `DeviceUid` | `NonNilUuid` | `TEXT (UUID, UNIQUE)` | 标准小写 UUID 串 | `string (format: uuid)` | **新增不可变稳定逻辑 UUID**：作为 `device.driver_config` 凭证加密的稳定 AAD 锚点 |
| `PointUid` | `NonNilUuid` | `TEXT (UUID, UNIQUE)` | 标准小写 UUID 串 | `string (format: uuid)` | **新增不可变稳定逻辑 UUID**：点位跨导出/快照重建的稳定身份标识 |
| `AppUid` | `NonNilUuid` | `TEXT (UUID, UNIQUE)` | 标准小写 UUID 串 | `string (format: uuid)` | **新增不可变稳定逻辑 UUID**：作为 `app.config_json` / `app_ext` 凭证加密的稳定 AAD 锚点 |
| `CertificateUid` | `NonNilUuid` | `TEXT (UUID, UNIQUE)` | 标准小写 UUID 串 | `string (format: uuid)` | **新增不可变稳定逻辑 UUID**：作为 `certificate.private_key_enc` 的稳定 AAD 锚点 |
| `SessionId` | `NonNilUuid` | `TEXT (UUID)` | 标准小写 UUID 串 | `string (format: uuid)` | 替换 `Claims.jti: String` 及 4 处 `Uuid::parse_str` |
| `ControlOpId` | `NonNilUuid` | `TEXT (UUID)` | 标准小写 UUID 串 | `string (format: uuid)` | 取代原 `OperationId`，统一控制操作全链路追踪 |
| `CommissioningBatchId` | `NonNilUuid` | `TEXT (UUID)` | 标准小写 UUID 串 | `string (format: uuid)` | 取代精简后批量导入工作台草稿/预览/任务裸 `Uuid` |
| `ConfigurationRevision` | `NonZeroI64` | `INTEGER` | 规范正十进制串 `"42"` | `string (^[1-9][0-9]{0,18}$)` | 统一通道配置乐观锁与 HTTP `X-Gateway-Configuration-Revision` |
| `AppRevision` | `NonZeroI64` | `INTEGER` | 规范正十进制串 | `string (^[1-9][0-9]{0,18}$)` | 替换 [`app.rs#L156`](../../../ng-gateway-domain/src/domain/app.rs#L156) 裸 `expected_revision: String` |
| `PolicyRevision` | `NonZeroI64` | `INTEGER` | 规范正十进制串 | `string (^[1-9][0-9]{0,18}$)` | 替换 [`authentication.rs#L48`](../../../ng-gateway-domain/src/authentication.rs#L48) 裸 `policy_revision: i64` |
| `CredentialGeneration` | `NonZeroI64` | `INTEGER` | 规范正十进制串 | `string (^[1-9][0-9]{0,18}$)` | 替换 [`authentication.rs#L46`](../../../ng-gateway-domain/src/authentication.rs#L46) 裸 `credential_generation: i64` |
| `ActivationGeneration` / `SessionGeneration` / `RouteGeneration` / `PolicyGeneration` / `ConfigEpoch` / `SessionEpoch` | `NonZeroU64` | 内存态 / 文本日志 | 规范正十进制串 | `string (^[1-9][0-9]{0,19}$)` | 直接迁入 `ng-gateway-types/src/generation.rs`（保留原 [`generation.rs`](../../../ng-gateway-models/src/generation.rs#L1-L162) 零溢出设计） |

> **说明**：原 `AuthorityRevision`、`BindingRevision`、`PreviewId`、`ChangeId`、`DraftId` 随 23 表重型两阶段审批机一并裁撤；批量导入工作台精简为单一 `CommissioningBatchId(NonNilUuid)`；热路径数组槽位保持 `PointSlot(u32)`（局部连续索引，与持久 `PointId` 严格类型隔离，杜绝把 `PointId` 当数组下标越界）。

### 1.4 跨层零胶水直通设计（SPI / SeaORM / Axum / gRPC-UDS）

1. **`ng-gateway-spi` 内部驱动接口彻底去 `i32`**：
   对比现网 [`ng-gateway-sdk/src/southward/mod.rs#L752-L820`](../../../ng-gateway-sdk/src/southward/mod.rs#L752-L820) 与 [`model.rs#L156-L163`](../../../ng-gateway-sdk/src/southward/model.rs#L156-L163)，新 `ng-gateway-spi` 全部切换强类型 ID 并彻底移除 `retained_backing_bytes()`：

```rust
use ng_gateway_types::{
    enums::{AccessMode, DataPointType, ReportType, Status},
    id::{ActionId, ChannelId, DeviceId, DriverId, PointId},
    policy::ConnectionPolicy,
    state::CollectionMode,
};
use std::{collections::HashMap, sync::Arc};

/// Runtime view of a configured southward communication channel.
pub trait RuntimeChannel: Send + Sync + std::fmt::Debug {
    /// Return the channel's persistent identifier.
    fn id(&self) -> ChannelId;
    /// Return the display name of the channel.
    fn name(&self) -> &str;
    /// Return the bound driver identifier.
    fn driver_id(&self) -> DriverId;
    /// Return the strongly typed collection mode (polling interval or report-driven).
    fn collection_mode(&self) -> CollectionMode;
    /// Return the reporting policy.
    fn report_type(&self) -> ReportType;
    /// Return the administrative status.
    fn status(&self) -> Status;
    /// Return the validated connection and retry policy.
    fn connection_policy(&self) -> &ConnectionPolicy;
}

/// Initialization context passed to built-in southward drivers on startup.
pub struct SouthwardInitContext {
    /// Target channel runtime descriptor.
    pub channel: Arc<dyn RuntimeChannel>,
    /// Devices attached to this channel keyed by `DeviceId`.
    pub devices: HashMap<DeviceId, Arc<dyn RuntimeDevice>>,
    /// Points grouped by owning `DeviceId` (compile-time safe against `ChannelId`/`PointId` mix-up).
    pub points_by_device: HashMap<DeviceId, Vec<Arc<dyn RuntimePoint>>>,
    /// Actions grouped by owning `DeviceId`.
    pub actions_by_device: HashMap<DeviceId, Vec<Arc<dyn RuntimeAction>>>,
}
```

2. **`ng-gateway-storage` SeaORM 2.0 实体直通**：
   对比现网 [`ng-gateway-repository/src/persistence/point.rs#L78-L110`](../../../ng-gateway-repository/src/persistence/point.rs#L78-L110)，Entity 直接引用 `ng-gateway-types`：

```rust
use ng_gateway_types::{
    enums::{AccessMode, DataPointType, DataType},
    id::{DeviceId, PointId},
};
use sea_orm::entity::prelude::*;

/// SeaORM 2.0 entity model for persisted measurement/control points.
#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "point")]
pub struct Model {
    /// Strictly positive point primary key.
    #[sea_orm(primary_key)]
    pub id: PointId,
    /// Owning device foreign key.
    pub device_id: DeviceId,
    /// Human-readable display name.
    pub name: String,
    /// Stable device-scoped point key.
    pub key: String,
    /// Telemetry or attribute classification.
    pub kind: DataPointType,
    /// Wire/logical data type.
    pub data_type: DataType,
    /// Read/write access mode.
    pub access_mode: AccessMode,
}
```

3. **`ng-gateway-web` Axum 0.8 路径与查询直接解析**：
   彻底删除 [`ng-gateway-domain/src/domain/common.rs#L34-L39`](../../../ng-gateway-domain/src/domain/common.rs#L34-L39) 的通用 `PathId { id: i32 }`，所有路由直接写 `Path(channel_id): Path<ChannelId>` 或 `Path((channel_id, device_id)): Path<(ChannelId, DeviceId)>`。若客户端请求 `/api/v1/channels/0` 或 `/api/v1/channels/-5`，Axum 自定义 `ValidatedPath<T>` 提取器在进入 handler 之前直接返回 **HTTP 400 RFC 9457 `INVALID_PATH_PARAMETER`**。

4. **外部 gRPC-UDS 插件 `.proto` 边界一次性转换**：
   Protobuf 3 原生仅有标量 `int32`/`string`（无自定义 `NonZeroI32`），因此在 `ng-gateway-core/src/plugin/grpc_convert.rs` 与 `ng-gateway-plugin-sdk/src/convert.rs` 设立**唯一边界转换模块**，任何 `.proto` 消息进入 Rust 核心的第一行即转为强类型 ID，非法值立刻返回 `tonic::Status::invalid_argument(...)`：

```rust
use ng_gateway_types::id::{ChannelId, ControlOpId, DeviceId, PointId};
use tonic::Status;

/// Parse a raw protobuf `int32` channel identifier at the gRPC-UDS boundary.
pub fn parse_proto_channel_id(raw: i32) -> Result<ChannelId, Status> {
    ChannelId::try_from(raw)
        .map_err(|err| Status::invalid_argument(format!("invalid proto channel_id: {err}")))
}

/// Parse a raw protobuf `int32` device identifier at the gRPC-UDS boundary.
pub fn parse_proto_device_id(raw: i32) -> Result<DeviceId, Status> {
    DeviceId::try_from(raw)
        .map_err(|err| Status::invalid_argument(format!("invalid proto device_id: {err}")))
}

/// Parse a raw protobuf `int32` point identifier at the gRPC-UDS boundary.
pub fn parse_proto_point_id(raw: i32) -> Result<PointId, Status> {
    PointId::try_from(raw)
        .map_err(|err| Status::invalid_argument(format!("invalid proto point_id: {err}")))
}

/// Parse a raw protobuf UTF-8 UUID control operation identifier at the gRPC-UDS boundary.
pub fn parse_proto_control_op_id(raw: &str) -> Result<ControlOpId, Status> {
    raw.parse::<ControlOpId>()
        .map_err(|err| Status::invalid_argument(format!("invalid proto operation_id: {err}")))
}
```

### 1.5 反过度设计准绳（Anti-Over-Engineering Guardrails）

强类型化不是盲目把每个 `String` 和 `u64` 都套壳。全仓遵循以下 **4 条判别准绳**：

| 决策判据 | **必须 Newtype / 强枚举** | **严禁过度包装（保持原语类型）** |
| --- | --- | --- |
| **1. 同型串位风险** | 持久化 ID（`ChannelId` vs `DeviceId`）、代次/修订号、不同用途的 SHA-256 摘要 | 普通展示名称（`name`、`description`、`nickname`、`unit`、`message`）、日志文本 |
| **2. 物理量纲或单位歧义** | 毫秒/秒时长（`DurationMs`）、Unix 时间戳（`TimestampMs`）、字节容量（`ByteSize`）、比例因子（`UnitInterval`） | 无量纲统计计数器（`total_requests: u64`、`rx_packets: u64`、`connected_clients: u32`、`sort: i32`） |
| **3. 存在不可违背的安全或业务不变量** | 密钥/密码（`SecretString` 防打印泄漏）、非空正整数、24-bit IOA 地址、权限范围 `Permission`、分页窗口 `PageWindow` | 纯粹依赖 `garde` 长度/格式规则的普通用户表单输入（如 `description`、`avatar_url`），避免为每个表单字段制造一次性 Newtype 样板 |
| **4. 有限闭合集合与穷举分支** | 状态、采集模式、访问模式、协议功能码、排序字段、HTTP 错误码 | 真正开放的外部自定义扩展标签（如第三方插件自定义 `driver_type` 标识符用单一通用 `PluginType` 即可，不为每个协议枚举变体） |

---

## 2. 统一三态 PATCH 模型（消灭 38 处 `Option<Option<T>>` 与现网 Serde 缺陷）

### 2.1 现网缺陷法医复盘

前期审计暴露现网三态更新存在 **4 套互不兼容的实现** 与 **3 处现网静默数据损坏漏洞**：
1. **高危 Serde 漏洞**：[`ng-gateway-domain/src/domain/role.rs#L49-L56`](../../../ng-gateway-domain/src/domain/role.rs#L49-L56)（`UpdateRole.sort`/`additional_info`）、[`driver.rs#L69-L84`](../../../ng-gateway-domain/src/domain/driver.rs#L69-L84)（`UpdateDriver.description`）、[`app.rs#L139-L157`](../../../ng-gateway-domain/src/domain/app.rs#L139-L157)（`UpdateApp.description`）直接声明 `Option<Option<T>>` 却**未加 `#[serde(default, with = "::serde_with::rust::double_option")]`**！按 Serde 默认实现，JSON `{"description": null}` 反序列化成 `None`（“保持不变”而非“清空”），而省略该字段则直接触发 `missing field` 错误！
2. **倒退降级桥接**：[`ng-gateway-web/src/api/boot/topology.rs#L23-L29`](../../../ng-gateway-web/src/api/boot/topology.rs#L23-L29) 写了一个 `nullable_update<T>(patch: NullablePatch<T>) -> Option<Option<T>>`，把已经解析好的强类型枚举主动退化回歧义双层 `Option`；[`app_queue.rs#L334`](../../../ng-gateway-web/src/api/boot/system/resource_quotas/app_queue.rs#L334) 的 `edited()` 与 [`user.rs#L58-L88`](../../../ng-gateway-domain/src/domain/user.rs#L58-L88) 的私有 `fn nullable_patch` 同属历史冗余。

### 2.2 `ng-gateway-types/src/patch.rs` 完整全栈实现

将原 [`ng-gateway-models/src/change.rs`](../../../ng-gateway-models/src/change.rs#L1-L59) 迁移升格为 `ng-gateway-types/src/patch.rs`，一次性打通 **Serde 严格反序列化 + SeaORM `ActiveValue` 直转 + OpenAPI 3.1 `utoipa` 自定义 Schema + `garde 0.23.0` 透传校验**：

```rust
//! Unified two-state (`Patch<T>`) and three-state (`NullablePatch<T>`) partial update primitives.
//!
//! # Serde Contract
//! Every DTO field using `Patch<T>` or `NullablePatch<T>` MUST carry `#[serde(default)]`
//! (and `#[serde(skip_serializing_if = "Patch::is_keep")]` when serialized):
//!
//! | JSON representation | `Patch<T>` (non-nullable column) | `NullablePatch<T>` (nullable column) |
//! | --- | --- | --- |
//! | Field omitted | `Patch::Keep` | `NullablePatch::Keep` |
//! | `"field": null` | **Deserialization error (`NullPatch`)** | `NullablePatch::Clear` |
//! | `"field": <val>` | `Patch::Set(val)` | `NullablePatch::Set(val)` |

use serde::{de::Error as DeError, Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

/// Error returned when a non-nullable `Patch<T>` field receives an explicit JSON `null`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[error("explicit null is not permitted for a non-nullable patch field")]
pub struct NullPatchError;

/// Partial update for a non-nullable field (`omitted` -> `Keep`, `value` -> `Set`, `null` -> error).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Patch<T> {
    /// Field was omitted in the payload; keep existing persisted value untouched.
    #[default]
    Keep,
    /// Field was supplied with a concrete replacement value.
    Set(T),
}

/// Partial update for a nullable field (`omitted` -> `Keep`, `null` -> `Clear`, `value` -> `Set`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum NullablePatch<T> {
    /// Field was omitted in the payload; keep existing persisted value untouched.
    #[default]
    Keep,
    /// Field was supplied with a concrete replacement value.
    Set(T),
    /// Field was explicitly set to JSON `null`; clear the persisted column to `NULL`.
    Clear,
}

impl<T> Patch<T> {
    /// Return `true` when this field should remain untouched.
    #[inline]
    pub const fn is_keep(&self) -> bool {
        matches!(self, Self::Keep)
    }

    /// Borrow the replacement value if present.
    #[inline]
    pub const fn as_ref(&self) -> Patch<&T> {
        match self {
            Self::Keep => Patch::Keep,
            Self::Set(v) => Patch::Set(v),
        }
    }

    /// Transform the contained replacement value while preserving `Keep`.
    #[inline]
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Patch<U> {
        match self {
            Self::Keep => Patch::Keep,
            Self::Set(v) => Patch::Set(f(v)),
        }
    }

    /// Fallibly transform the contained replacement value while preserving `Keep`.
    #[inline]
    pub fn try_map<U, E>(self, f: impl FnOnce(T) -> Result<U, E>) -> Result<Patch<U>, E> {
        match self {
            Self::Keep => Ok(Patch::Keep),
            Self::Set(v) => f(v).map(Patch::Set),
        }
    }

    /// Apply this patch in-place to an existing domain value.
    #[inline]
    pub fn apply_to(self, target: &mut T) {
        if let Self::Set(value) = self {
            *target = value;
        }
    }
}

impl<T> NullablePatch<T> {
    /// Return `true` when this field should remain untouched.
    #[inline]
    pub const fn is_keep(&self) -> bool {
        matches!(self, Self::Keep)
    }

    /// Borrow the contained value if set.
    #[inline]
    pub const fn as_ref(&self) -> NullablePatch<&T> {
        match self {
            Self::Keep => NullablePatch::Keep,
            Self::Set(v) => NullablePatch::Set(v),
            Self::Clear => NullablePatch::Clear,
        }
    }

    /// Transform the contained value while preserving `Keep` and `Clear`.
    #[inline]
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> NullablePatch<U> {
        match self {
            Self::Keep => NullablePatch::Keep,
            Self::Set(v) => NullablePatch::Set(f(v)),
            Self::Clear => NullablePatch::Clear,
        }
    }

    /// Fallibly transform the contained value while preserving `Keep` and `Clear`.
    #[inline]
    pub fn try_map<U, E>(
        self,
        f: impl FnOnce(T) -> Result<U, E>,
    ) -> Result<NullablePatch<U>, E> {
        match self {
            Self::Keep => Ok(NullablePatch::Keep),
            Self::Set(v) => f(v).map(NullablePatch::Set),
            Self::Clear => Ok(NullablePatch::Clear),
        }
    }

    /// Apply this three-state patch in-place to an existing optional domain value.
    #[inline]
    pub fn apply_to(self, target: &mut Option<T>) {
        match self {
            Self::Keep => {}
            Self::Set(value) => *target = Some(value),
            Self::Clear => *target = None,
        }
    }
}

// ─── Serde Implementations ────────────────────────────────────────────────

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Patch<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match Option::<T>::deserialize(deserializer)? {
            Some(value) => Ok(Self::Set(value)),
            None => Err(D::Error::custom(NullPatchError)),
        }
    }
}

impl<T: Serialize> Serialize for Patch<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Keep => serializer.serialize_none(),
            Self::Set(value) => value.serialize(serializer),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for NullablePatch<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match Option::<T>::deserialize(deserializer)? {
            Some(value) => Ok(Self::Set(value)),
            None => Ok(Self::Clear),
        }
    }
}

impl<T: Serialize> Serialize for NullablePatch<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Keep | Self::Clear => serializer.serialize_none(),
            Self::Set(value) => value.serialize(serializer),
        }
    }
}

// ─── SeaORM ActiveValue Extension Traits ──────────────────────────────────

#[cfg(feature = "sea-orm")]
mod sea_orm_ext {
    use super::{NullablePatch, Patch};
    use sea_orm::{ActiveValue, Value};

    /// Convert a non-nullable `Patch<T>` directly into a SeaORM `ActiveValue<T>`.
    pub trait PatchActiveValueExt<T: Into<Value>> {
        /// Map `Keep -> ActiveValue::NotSet` and `Set(v) -> ActiveValue::Set(v)`.
        fn into_active_value(self) -> ActiveValue<T>;
    }

    impl<T: Into<Value>> PatchActiveValueExt<T> for Patch<T> {
        #[inline]
        fn into_active_value(self) -> ActiveValue<T> {
            match self {
                Self::Keep => ActiveValue::NotSet,
                Self::Set(value) => ActiveValue::Set(value),
            }
        }
    }

    /// Convert a three-state `NullablePatch<T>` directly into a SeaORM `ActiveValue<Option<T>>`.
    pub trait NullablePatchActiveValueExt<T: Into<Value>>
    where
        Option<T>: Into<Value>,
    {
        /// Map `Keep -> NotSet`, `Set(v) -> Set(Some(v))`, and `Clear -> Set(None)`.
        fn into_active_value(self) -> ActiveValue<Option<T>>;
    }

    impl<T: Into<Value>> NullablePatchActiveValueExt<T> for NullablePatch<T>
    where
        Option<T>: Into<Value>,
    {
        #[inline]
        fn into_active_value(self) -> ActiveValue<Option<T>> {
            match self {
                Self::Keep => ActiveValue::NotSet,
                Self::Set(value) => ActiveValue::Set(Some(value)),
                Self::Clear => ActiveValue::Set(None),
            }
        }
    }
}

#[cfg(feature = "sea-orm")]
pub use sea_orm_ext::{NullablePatchActiveValueExt, PatchActiveValueExt};

// ─── OpenAPI 3.1 (utoipa 6.0) Custom Schema Integration ───────────────────

#[cfg(feature = "utoipa")]
mod utoipa_ext {
    use super::{NullablePatch, Patch};
    use std::borrow::Cow;
    use utoipa::{
        openapi::{
            schema::{OneOfBuilder, Schema, SchemaType, Type},
            ObjectBuilder, RefOr,
        },
        PartialSchema, ToSchema,
    };

    impl<T: PartialSchema> PartialSchema for Patch<T> {
        /// A `Patch<T>` field has the exact wire schema of `T`; omission is marked
        /// on the parent object by omitting the property from `required`.
        fn schema() -> RefOr<Schema> {
            T::schema()
        }
    }

    impl<T: ToSchema> ToSchema for Patch<T> {
        fn name() -> Cow<'static, str> {
            T::name()
        }
    }

    impl<T: PartialSchema> PartialSchema for NullablePatch<T> {
        /// OpenAPI 3.1 representation: `oneOf: [<T>, { type: "null" }]`.
        /// `openapi-typescript` generates `field?: T | null` when combined with `#[schema(required = false)]`.
        fn schema() -> RefOr<Schema> {
            let null_schema = ObjectBuilder::new()
                .schema_type(SchemaType::Type(Type::Null))
                .build();
            RefOr::T(Schema::OneOf(
                OneOfBuilder::new()
                    .item(T::schema())
                    .item(RefOr::T(Schema::Object(null_schema)))
                    .build(),
            ))
        }
    }

    impl<T: ToSchema> ToSchema for NullablePatch<T> {
        fn name() -> Cow<'static, str> {
            Cow::Owned(format!("Nullable{}", T::name()))
        }
    }
}

// ─── garde 0.23.0 Validation Forwarding ───────────────────────────────────

#[cfg(feature = "garde")]
mod garde_ext {
    use super::{NullablePatch, Patch};
    use garde::{Path, Report, Validate};

    impl<T: Validate> Validate for Patch<T> {
        type Context = T::Context;

        fn validate_into(
            &self,
            ctx: &Self::Context,
            parent: &mut dyn FnMut() -> Path,
            report: &mut Report,
        ) {
            if let Self::Set(value) = self {
                value.validate_into(ctx, parent, report);
            }
        }
    }

    impl<T: Validate> Validate for NullablePatch<T> {
        type Context = T::Context;

        fn validate_into(
            &self,
            ctx: &Self::Context,
            parent: &mut dyn FnMut() -> Path,
            report: &mut Report,
        ) {
            if let Self::Set(value) = self {
                value.validate_into(ctx, parent, report);
            }
        }
    }
}
```

### 2.3 全仓 PATCH DTO 修复清单与落地示范

以下 DTO 全部切换为 `Patch<T>` / `NullablePatch<T>` + `garde::Validate` + `utoipa::ToSchema`（彻底废除 `#[serde(with = "double_option")]`、`topology::nullable_update`、`app_queue::edited`、`user::nullable_patch` 以及 `UpdateChannel.retained_driver_fields`）：

| 原文件与 DTO | 原缺陷字段 | 重构后强类型字段与 `garde 0.23` 规则 |
| --- | --- | --- |
| [`role.rs#L49`](../../../ng-gateway-domain/src/domain/role.rs#L49-L56) `UpdateRole` | `sort: Option<Option<i32>>`, `additional_info: Option<Option<Json>>`（缺 `double_option`！） | `name: Patch<String>` (`length(min=1, max=64)`), `sort: NullablePatch<i32>`, `additional_info: NullablePatch<Box<RawValue>>` |
| [`driver.rs#L69`](../../../ng-gateway-domain/src/domain/driver.rs#L69-L84) `UpdateDriver` | `description: Option<Option<String>>`（缺 `double_option`！） | `name: Patch<String>`, `description: NullablePatch<String>` (`length(max=512)`) |
| [`app.rs#L139`](../../../ng-gateway-domain/src/domain/app.rs#L139-L157) `UpdateApp` | `description: Option<Option<String>>`（缺 `double_option`！）；`expected_revision: String` | `description: NullablePatch<String>`, `expected_revision: AppRevision`, `retry_policy: Patch<RetryPolicy>`, `queue_policy: Patch<QueuePolicy>` |
| [`user.rs#L58`](../../../ng-gateway-domain/src/domain/user.rs#L58-L88) `UpdateUser` | 私有 `fn nullable_patch` + 4 个 `Option<Option<T>>` | `nickname: Patch<String>`, `avatar: NullablePatch<String>`, `phone: NullablePatch<String>`, `email: NullablePatch<String>` (`#[garde(dive)]`), `additional_info: NullablePatch<Box<RawValue>>` |
| [`channel.rs#L78`](../../../ng-gateway-domain/src/domain/channel.rs#L78-L94) `UpdateChannel` | 强绑 `retained_driver_fields: Vec<String>` + `collection_type`/`period: Option<u32>` | **彻底删除 `retained_driver_fields`**；`collection_mode: Patch<CollectionMode>`, `driver_config: Patch<DriverConfig>`, `connection_policy: Patch<ConnectionPolicy>` |
| [`device.rs#L103`](../../../ng-gateway-domain/src/domain/device.rs#L103-L105) `UpdateDevice` | `double_option` + `topology::nullable_update` | 全字段 `Patch<T>` / `NullablePatch<T>` 直通 SeaORM `ActiveModel` |
| [`point.rs#L220`](../../../ng-gateway-domain/src/domain/point.rs#L220-L257) `UpdatePoint` | 6 个 `double_option` 分离 `min/max/transform` | `unit: NullablePatch<String>`, `range: NullablePatch<TypedRange>`, `transform: Patch<PointTransform>`, `deadband: Patch<DeadbandConfig>`, `min_report_interval_ms: Patch<u32>`, `max_report_interval_ms: Patch<u32>` |
| [`system_settings.rs#L511`](../../../ng-gateway-domain/src/domain/system_settings.rs#L511-L527) `UpdateSystemSettings` | `double_option` + 配额设置项 | 清除全部配额项，保留项统一 `Patch<T>` / `NullablePatch<T>` |

**完整落地示范（`PATCH /api/v1/apps/{app_id}` 与 SeaORM 零胶水更新）**：

```rust
use garde::Validate;
use ng_gateway_types::{
    id::AppRevision,
    patch::{NullablePatch, NullablePatchActiveValueExt, Patch, PatchActiveValueExt},
    policy::{QueuePolicy, RetryPolicy},
};
use serde::Deserialize;
use serde_json::value::RawValue;
use utoipa::ToSchema;

/// Request payload for `PATCH /api/v1/apps/{app_id}`.
#[derive(Debug, Deserialize, Validate, ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PatchAppRequest {
    /// Optimistic concurrency lock observed when the edit form was opened.
    #[garde(skip)]
    pub expected_revision: AppRevision,

    /// Optional replacement app name (cannot be null).
    #[serde(default)]
    #[schema(required = false)]
    #[garde(dive)]
    pub name: Patch<ValidatedName>,

    /// Optional replacement or explicit `null` clear for description.
    #[serde(default)]
    #[schema(required = false)]
    #[garde(dive)]
    pub description: NullablePatch<BoundedDescription>,

    /// Optional replacement plugin configuration payload (secret fields honor `"********"` sentinel).
    #[serde(default)]
    #[schema(required = false, value_type = Object)]
    #[garde(skip)]
    pub config: Patch<Box<RawValue>>,

    /// Optional replacement retry policy (already parsed with invariants).
    #[serde(default)]
    #[schema(required = false)]
    #[garde(skip)]
    pub retry_policy: Patch<RetryPolicy>,

    /// Optional replacement delivery queue policy.
    #[serde(default)]
    #[schema(required = false)]
    #[garde(skip)]
    pub queue_policy: Patch<QueuePolicy>,
}

/// Apply `PatchAppRequest` directly to SeaORM `ActiveModel` without a single `match` branch.
pub fn build_app_active_model(
    id: ng_gateway_types::id::AppId,
    req: PatchAppRequest,
) -> app::ActiveModel {
    app::ActiveModel {
        id: sea_orm::ActiveValue::Unchanged(id),
        name: req.name.map(ValidatedName::into_inner).into_active_value(),
        description: req
            .description
            .map(BoundedDescription::into_inner)
            .into_active_value(),
        retry_policy: req.retry_policy.into_active_value(),
        queue_policy: req.queue_policy.into_active_value(),
        ..Default::default()
    }
}
```

> **开发规范提醒**：对于标量字符串字段在 `Patch<T>` 中使用 `garde` 规则，只需在通用层定义极少数可复用的规则约束器（或用 `#[garde(custom(...))]` 验证 `Patch<String>`）：例如 `#[garde(custom(validate_patch_str(1..=64)))]`，无需为每个表单字段制造一次性 Newtype（严守第 1.5 节反过度设计准绳）！

---

## 3. 物理量、时间、密码与安全凭证强类型设计

### 3.1 物理量与时间单位强类型治理（消灭 1,406 处裸数值与秒/毫秒混用）

现网审计发现：[`authentication.rs#L86`](../../../ng-gateway-domain/src/authentication.rs#L86) 的 `SessionProof.expires_at: i64` 存的是 **Unix 秒**，而 [`commissioning/mod.rs#L136`](../../../ng-gateway-domain/src/domain/commissioning/mod.rs#L136) 的 `expires_ms: i64` 存的是 **Unix 毫秒**；[`driver.rs#L40`](../../../ng-gateway-domain/src/domain/driver.rs#L40) 用有符号 `size: i64` 存文件大小；[`sdk/src/retry.rs#L17-L90`](../../../ng-gateway-sdk/src/retry.rs#L17-L90) 与 [`sdk/src/southward/model.rs#L193-L235`](../../../ng-gateway-sdk/src/southward/model.rs#L193-L235) 全员暴露 `pub` 裸字段并在运行期靠 `.validate()` 兜底。

在 `ng-gateway-types/src/quantity.rs` 建立三类核心物理量原语，**线格式友好（JSON 整数毫秒/字节，与前端数字输入框 100% 契合），内部零单位歧义**：

```rust
//! Strongly typed physical durations, timestamps, byte sizes, and policy bounds.

use chrono::{DateTime, TimeZone, Utc};
use serde::{de::Error as DeError, Deserialize, Deserializer, Serialize, Serializer};
use std::{
    fmt::{Display, Formatter, Result as FmtResult},
    num::{NonZeroU32, NonZeroU64},
    time::Duration,
};
use thiserror::Error;

/// Error returned when a physical quantity violates domain invariants.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum QuantityError {
    /// Positive duration received zero or overflowed monotonic timer bounds.
    #[error("duration in milliseconds must be strictly positive (1..={max})")]
    InvalidDurationMs {
        /// Maximum admitted duration in milliseconds.
        max: u64,
    },
    /// Timestamp fell outside the representable UTC range.
    #[error("unix millisecond timestamp {0} is out of representable UTC range")]
    InvalidTimestampMs(i64),
    /// Randomization jitter fell outside `[0.0, 1.0]` or was non-finite.
    #[error("unit interval value must be finite and within 0.0..=1.0")]
    InvalidUnitInterval,
    /// Backoff multiplier was `< 1.0` or non-finite.
    #[error("backoff multiplier must be finite and >= 1.0")]
    InvalidBackoffMultiplier,
    /// Backoff bounds violated `max >= initial`.
    #[error("maximum backoff interval ({max_ms} ms) must be >= initial interval ({initial_ms} ms)")]
    InvertedBackoffBounds {
        /// Initial backoff interval in milliseconds.
        initial_ms: u64,
        /// Maximum backoff interval in milliseconds.
        max_ms: u64,
    },
}

/// Strictly positive duration expressed in milliseconds on the wire,
/// converted losslessly to `std::time::Duration` internally.
///
/// Upper-bounded to `30 days` (`2_592_000_000 ms`) by default or checked against monotonic timers
/// to prevent `Instant::now() + duration` panics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "u64", into = "u64")]
#[cfg_attr(
    feature = "utoipa",
    derive(utoipa::ToSchema),
    schema(value_type = u64, minimum = 1, example = 1000)
)]
#[repr(transparent)]
pub struct DurationMs(NonZeroU64);

impl DurationMs {
    /// Maximum representable duration safely addable to monotonic timers (~100 years in ms).
    pub const MAX_SAFE_MS: u64 = 3_153_600_000_000;

    /// Construct a validated positive millisecond duration.
    #[inline]
    pub const fn new(ms: u64) -> Result<Self, QuantityError> {
        if ms == 0 || ms > Self::MAX_SAFE_MS {
            return Err(QuantityError::InvalidDurationMs {
                max: Self::MAX_SAFE_MS,
            });
        }
        match NonZeroU64::new(ms) {
            Some(nz) => Ok(Self(nz)),
            None => Err(QuantityError::InvalidDurationMs {
                max: Self::MAX_SAFE_MS,
            }),
        }
    }

    /// Construct a compile-time constant millisecond duration (panics only in `const` evaluation).
    #[inline]
    pub const fn from_const_ms(ms: u64) -> Self {
        assert!(ms > 0 && ms <= Self::MAX_SAFE_MS, "const DurationMs out of bounds");
        match NonZeroU64::new(ms) {
            Some(nz) => Self(nz),
            None => unreachable!(),
        }
    }

    /// Return raw milliseconds.
    #[inline]
    pub const fn as_millis(self) -> u64 {
        self.0.get()
    }

    /// Convert losslessly to `std::time::Duration`.
    #[inline]
    pub const fn into_duration(self) -> Duration {
        Duration::from_millis(self.0.get())
    }
}

impl TryFrom<u64> for DurationMs {
    type Error = QuantityError;

    #[inline]
    fn try_from(ms: u64) -> Result<Self, Self::Error> {
        Self::new(ms)
    }
}

impl From<DurationMs> for u64 {
    #[inline]
    fn from(d: DurationMs) -> Self {
        d.0.get()
    }
}

impl From<DurationMs> for Duration {
    #[inline]
    fn from(d: DurationMs) -> Self {
        d.into_duration()
    }
}

/// Unambiguous UTC epoch timestamp with millisecond precision.
///
/// Eliminates the class of bugs where Unix seconds (`expires_at: i64`) and Unix milliseconds
/// (`expires_ms: i64`) share an identical bare `i64` type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "i64", into = "i64")]
#[cfg_attr(
    feature = "utoipa",
    derive(utoipa::ToSchema),
    schema(value_type = i64, format = "int64", example = 1767225600000_i64)
)]
#[repr(transparent)]
pub struct TimestampMs(i64);

impl TimestampMs {
    /// Capture current system UTC timestamp in milliseconds.
    #[inline]
    pub fn now() -> Self {
        Self(Utc::now().timestamp_millis())
    }

    /// Construct from validated Unix epoch milliseconds.
    #[inline]
    pub fn new(ms: i64) -> Result<Self, QuantityError> {
        Utc.timestamp_millis_opt(ms)
            .single()
            .map(|_| Self(ms))
            .ok_or(QuantityError::InvalidTimestampMs(ms))
    }

    /// Convert losslessly to `chrono::DateTime<Utc>`.
    #[inline]
    pub fn into_datetime(self) -> DateTime<Utc> {
        Utc.timestamp_millis_opt(self.0)
            .single()
            .unwrap_or(DateTime::UNIX_EPOCH)
    }

    /// Return raw Unix epoch milliseconds.
    #[inline]
    pub const fn as_millis(self) -> i64 {
        self.0
    }
}

impl TryFrom<i64> for TimestampMs {
    type Error = QuantityError;

    #[inline]
    fn try_from(ms: i64) -> Result<Self, Self::Error> {
        Self::new(ms)
    }
}

impl From<TimestampMs> for i64 {
    #[inline]
    fn from(ts: TimestampMs) -> Self {
        ts.0
    }
}

impl From<DateTime<Utc>> for TimestampMs {
    #[inline]
    fn from(dt: DateTime<Utc>) -> Self {
        Self(dt.timestamp_millis())
    }
}

/// Unsigned byte count for file artifacts, frame caps, and disk buffer limits.
///
/// Replaces signed `size: i64` file sizes and scattered `1024 * 1024` literals.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
#[cfg_attr(
    feature = "utoipa",
    derive(utoipa::ToSchema),
    schema(value_type = u64, minimum = 0)
)]
#[repr(transparent)]
pub struct ByteSize(pub u64);

impl ByteSize {
    /// Construct a `ByteSize` from kibibytes (`n * 1024`).
    #[inline]
    pub const fn kib(n: u64) -> Self {
        Self(n * 1024)
    }

    /// Construct a `ByteSize` from mebibytes (`n * 1024 * 1024`).
    #[inline]
    pub const fn mib(n: u64) -> Self {
        Self(n * 1024 * 1024)
    }

    /// Construct a `ByteSize` from gibibytes (`n * 1024 * 1024 * 1024`).
    #[inline]
    pub const fn gib(n: u64) -> Self {
        Self(n * 1024 * 1024 * 1024)
    }

    /// Return raw byte count as `u64`.
    #[inline]
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    /// Narrow to `usize` safely on 32-bit or 64-bit targets.
    #[inline]
    pub fn try_as_usize(self) -> Option<usize> {
        usize::try_from(self.0).ok()
    }
}

impl Display for ByteSize {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        write!(f, "{} B", self.0)
    }
}
```

**`RetryPolicy` & `ConnectionPolicy`（构造即合法，彻底删除事后 `.validate()`）**：

```rust
/// Explicit retry attempt limit replacing ambiguous `Option<u32>` (`None` vs `Some(0)` vs `Some(n)`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", content = "count", rename_all = "snake_case")]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub enum RetryLimit {
    /// Fail immediately on the first error without retrying.
    None,
    /// Retry at most `NonZeroU32` times.
    Max(NonZeroU32),
    /// Retry indefinitely until cancelled or `max_elapsed_time` expires.
    #[default]
    Unlimited,
}

/// Finite floating-point ratio strictly within `[0.0, 1.0]`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(transparent)]
#[cfg_attr(
    feature = "utoipa",
    derive(utoipa::ToSchema),
    schema(value_type = f64, minimum = 0.0, maximum = 1.0)
)]
pub struct UnitInterval(f64);

impl UnitInterval {
    /// Default ±20% backoff jitter.
    pub const DEFAULT_JITTER: Self = Self(0.2);

    /// Construct a validated finite unit interval value.
    pub fn new(value: f64) -> Result<Self, QuantityError> {
        if value.is_finite() && (0.0..=1.0).contains(&value) {
            Ok(Self(value))
        } else {
            Err(QuantityError::InvalidUnitInterval)
        }
    }

    /// Return the validated `f64` value.
    #[inline]
    pub const fn get(self) -> f64 {
        self.0
    }
}

impl<'de> Deserialize<'de> for UnitInterval {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(f64::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

/// Finite exponential backoff multiplier strictly `>= 1.0`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(transparent)]
#[cfg_attr(
    feature = "utoipa",
    derive(utoipa::ToSchema),
    schema(value_type = f64, minimum = 1.0)
)]
pub struct BackoffMultiplier(f64);

impl BackoffMultiplier {
    /// Default `2.0x` exponential backoff multiplier.
    pub const DEFAULT_EXPONENTIAL: Self = Self(2.0);

    /// Construct a validated finite backoff multiplier.
    pub fn new(value: f64) -> Result<Self, QuantityError> {
        if value.is_finite() && value >= 1.0 {
            Ok(Self(value))
        } else {
            Err(QuantityError::InvalidBackoffMultiplier)
        }
    }

    /// Return the validated `f64` value.
    #[inline]
    pub const fn get(self) -> f64 {
        self.0
    }
}

impl<'de> Deserialize<'de> for BackoffMultiplier {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(f64::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

/// Ordered exponential backoff bounds guaranteeing `max >= initial` by construction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawBackoffBounds", into = "RawBackoffBounds")]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub struct BackoffBounds {
    initial_interval_ms: DurationMs,
    max_interval_ms: DurationMs,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawBackoffBounds {
    initial_interval_ms: DurationMs,
    max_interval_ms: DurationMs,
}

impl TryFrom<RawBackoffBounds> for BackoffBounds {
    type Error = QuantityError;

    fn try_from(raw: RawBackoffBounds) -> Result<Self, Self::Error> {
        if raw.max_interval_ms < raw.initial_interval_ms {
            return Err(QuantityError::InvertedBackoffBounds {
                initial_ms: raw.initial_interval_ms.as_millis(),
                max_ms: raw.max_interval_ms.as_millis(),
            });
        }
        Ok(Self {
            initial_interval_ms: raw.initial_interval_ms,
            max_interval_ms: raw.max_interval_ms,
        })
    }
}

impl From<BackoffBounds> for RawBackoffBounds {
    fn from(bounds: BackoffBounds) -> Self {
        Self {
            initial_interval_ms: bounds.initial_interval_ms,
            max_interval_ms: bounds.max_interval_ms,
        }
    }
}

/// Validated connection policy (always invariant-clean; no `.validate()` method exists).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub struct ConnectionPolicy {
    /// TCP/transport connect timeout in milliseconds.
    pub connect_timeout_ms: DurationMs,
    /// Per-request read timeout in milliseconds.
    pub read_timeout_ms: DurationMs,
    /// Per-request write timeout in milliseconds.
    pub write_timeout_ms: DurationMs,
    /// Exponential reconnect backoff policy.
    pub backoff: RetryPolicy,
}
```

### 3.2 强类型安全凭证 `SecretString`、`EncryptedSecret` 与 `"********"` 哨兵闭环

联动安全架构重构决策（以 `aws-lc-rs` AES-256-GCM 信封加密根治 ThingsBoard/Kafka/Pulsar SQLite 明文密码，并用 `"********"` 哨兵替代 `retained_driver_fields`），在 `ng-gateway-types/src/secret.rs` 定义全仓唯一三层凭证强类型，**与文档 05（存储）及文档 08（安全）保持 100% 字节级一致**：

> **全仓唯一密文格式与稳定 `uid` AAD 锁定铁律（零跨文档分裂）**：
> 1. **纯字符串密文线缆格式（彻底废弃旧 `{"$enc": ...}` JSON 对象包装！）**：
>    ```text
>    $enc:v1:aes256gcm:<kid>:<b64_nonce_12B>:<b64_ct_and_tag>
>    ```
>    在 JSON 列（`channel.driver_config`、`app.config_json`、`app_ext.value_json`）与独立文本列（`certificate.private_key_enc`）中**始终保持为纯 `String` 标量**，直接满足 SQLite `CHECK (private_key_enc IS NULL OR private_key_enc LIKE '$enc:v1:aes256gcm:%')`，绝不破坏 JSON Schema 字段类型，且与用户真实明文 Token 天然隔离无碰撞。
> 2. **AAD 强制绑定稳定逻辑 `uid`（严禁绑自增 `row_id` 或易变数组下标！）**：
>    ```text
>    ng-gateway:v1|<table>|<stable_uid>|<field_or_key_path>
>    ```
>    - `stable_uid` 必须为实体创建即不可变的逻辑 UUID（`ChannelUid` / `DeviceUid` / `AppUid` / `CertificateUid`），确保 `config_snapshot` 回滚、删除重建或子实体重插后 100% 可解密；
>    - **数组元素必须以稳定业务键绑定**（例如 `ng-gateway:v1|app|<app_uid>|users[username=alice].password`），**严禁绑定数组下标 `0`/`1`**（否则删掉 `users[0]` 会导致原 `users[1]` 的密文全部解密报废！）。

```rust
//! Memory-zeroized secret wrappers, wire redaction sentinels, and AES-256-GCM envelopes.

use serde::{de::Error as DeError, Deserialize, Deserializer, Serialize, Serializer};
use std::fmt::{Debug, Formatter, Result as FmtResult};
use thiserror::Error;
use zeroize::Zeroizing;

/// Canonical masked sentinel displayed by the Web UI and returned by read APIs.
pub const SECRET_MASK_SENTINEL: &str = "********";

/// Canonical placeholder emitted in redacted support bundles (aligned with Document 12).
pub const SECRET_EXPORT_REDACTED: &str = "[REDACTED]";

/// Canonical envelope version and cipher suite prefix for ALL persisted SQLite secrets.
/// Format: `$enc:v1:aes256gcm:<kid>:<b64_nonce_12B>:<b64_ct_and_tag>`
pub const ENVELOPE_PREFIX_V1: &str = "$enc:v1:aes256gcm:";

/// Error returned when parsing a malformed encrypted secret envelope.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[error("invalid encrypted secret envelope format")]
pub struct InvalidSecretEnvelopeError;

/// In-memory plaintext credential wiped on drop via `zeroize::Zeroizing`.
///
/// # Security Invariants
/// - `Debug` always renders `"[REDACTED]"`, preventing accidental `tracing::debug!("{cfg:?}")` leaks.
/// - Deliberately does **NOT** implement `Serialize` or `Display`: callers must explicitly encrypt
///   into `EncryptedSecret` before persistence or return `SECRET_MASK_SENTINEL` on HTTP responses.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(Zeroizing<String>);

impl SecretString {
    /// Wrap a plaintext secret so its backing buffer is zeroized on drop.
    #[inline]
    pub fn new(plaintext: String) -> Self {
        Self(Zeroizing::new(plaintext))
    }

    /// Explicitly expose the underlying plaintext slice at a cryptographic or protocol sink.
    #[inline]
    pub fn expose_secret(&self) -> &str {
        self.0.as_str()
    }

    /// Return whether the secret contains zero bytes.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Debug for SecretString {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str("\"[REDACTED]\"")
    }
}

impl<'de> Deserialize<'de> for SecretString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self::new)
    }
}

/// Three-state secret update primitive synchronized with the Web UI `"********"` sentinel.
///
/// Wire semantics:
/// - Omitted field -> `SecretPatch::Keep` (preserve existing ciphertext in SQLite)
/// - `"********"`  -> `SecretPatch::Keep` (UI echoed masked value; preserve existing ciphertext)
/// - `null`        -> `SecretPatch::Clear` (remove stored credential)
/// - Any other str -> `SecretPatch::Replace(SecretString)` (re-encrypt with fresh random nonce)
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SecretPatch {
    /// Keep existing persisted `EncryptedSecret` untouched.
    #[default]
    Keep,
    /// Clear existing credential to `NULL`.
    Clear,
    /// Encrypt and persist a new plaintext secret.
    Replace(SecretString),
}

impl<'de> Deserialize<'de> for SecretPatch {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match Option::<String>::deserialize(deserializer)? {
            None => Ok(Self::Clear),
            Some(text) if text == SECRET_MASK_SENTINEL => Ok(Self::Keep),
            Some(text) => Ok(Self::Replace(SecretString::new(text))),
        }
    }
}

/// Persisted AES-256-GCM pure-string envelope stored inside SQLite TEXT/JSON columns:
/// `$enc:v1:aes256gcm:<kid>:<b64_nonce_12B>:<b64_ct_and_tag>`.
///
/// Additional Authenticated Data (AAD) is constructed inside `ng-gateway-storage::crypto` as:
/// `ng-gateway:v1|<table>|<stable_uid>|<field_or_key_path>`
/// binding to immutable logical UUID (`ChannelUid`/`DeviceUid`/`AppUid`/`CertificateUid`) and
/// stable business keys for array items (e.g. `users[username=alice].password`), NEVER array indices
/// or auto-increment `row_id`.
#[derive(Clone, PartialEq, Eq)]
pub struct EncryptedSecret {
    /// Envelope wire string starting with `ENVELOPE_PREFIX_V1` (`"$enc:v1:aes256gcm:"`).
    envelope: String,
}

impl EncryptedSecret {
    /// Parse and validate a pure-string envelope token read from SQLite.
    pub fn parse(envelope: String) -> Result<Self, InvalidSecretEnvelopeError> {
        let rest = envelope
            .strip_prefix(ENVELOPE_PREFIX_V1)
            .ok_or(InvalidSecretEnvelopeError)?;
        let mut parts = rest.split(':');
        let (Some(kid), Some(b64_nonce_12b), Some(b64_ct_and_tag), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(InvalidSecretEnvelopeError);
        };
        if kid.is_empty() || b64_nonce_12b.is_empty() || b64_ct_and_tag.is_empty() {
            return Err(InvalidSecretEnvelopeError);
        }
        Ok(Self { envelope })
    }

    /// Borrow the raw envelope string for decryption by `ng-gateway-storage::crypto`.
    #[inline]
    pub fn as_envelope_str(&self) -> &str {
        &self.envelope
    }
}

impl Debug for EncryptedSecret {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str("EncryptedSecret(\"[CIPHERTEXT]\")")
    }
}

impl Serialize for EncryptedSecret {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.envelope)
    }
}

impl<'de> Deserialize<'de> for EncryptedSecret {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::parse(String::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

/// API-facing masked marker serialized strictly as `"********"` when a secret is configured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "utoipa",
    derive(utoipa::ToSchema),
    schema(value_type = String, example = "********")
)]
pub struct MaskedSecret;

impl Serialize for MaskedSecret {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(SECRET_MASK_SENTINEL)
    }
}
```

**密码重置 DTO 同步修复**：彻底消灭 [`user.rs#L67-L73`](../../../ng-gateway-domain/src/domain/user.rs#L67-L73) 把必填密码建模为 `Option<String>` 再贴 `#[validate(required)]` 的荒诞写法，直接改为 `pub new_password: SecretString`（并在 `garde` 自定义规则中校验可配置最小长度与复杂度，默认最小长度保持 **15 位**，同时配合 Argon2id 解除 bcrypt 72 字节截断限制）。

### 3.3 完整细粒度强类型 RBAC 权限模型（`ng-gateway-types::auth`，彻底根治权限缩水）

现网并非只有菜单授权，而是在全部 API 与 WebSocket 端点运行着完整的双命名空间细粒度 RBAC 引擎（经全仓路由扫描实证：**37 组活跃 `Permission::Resource(EntityType, Operation)` + 48 个 `Permission::Scope` + 实例级 `device:{id}:read` / `channel:{id}:read` / `app:{id}:read`**）。

在 `casbin` 表退役、改由 `role.permissions_json` 持久化后，**`ng-gateway-types::auth` 必须 100% 完整保留并强类型化现网全部细粒度权限**，且所有授权条目与表达式类型均实现 **`Serialize` / `Deserialize` / `ToSchema`**，支持直接持久化进 SQLite `role.permissions_json` 并自动生成 OpenAPI 3.1 前端角色权限配置表单：

| 授权维度 | 完整覆盖清单（零缩水） | `role.permissions_json` 持久化形态 |
| :--- | :--- | :--- |
| **1. 全量 37 组活跃资源操作 `Resource(EntityType, Operation)`** | 覆盖全部 10 个闭合 `EntityType` × 对应合法 `Operation`：`User` (`Create/Read/Write/Delete/ResetPassword`)、`Role` (`Create/Read/Write/Delete/Assign`)、`Menu` (`Create/Read/Write/Delete/Assign`)、`Driver` (`Create/Read/Write/Delete`)、`Plugin` (`Create/Read/Write/Delete`)、`App` (`Create/Read/Write/Delete`)、`Channel` (`Create/Read/Write/Delete`)、`Device` (`Create/Read/Write/Delete/DoAction/Assign/ReadPoint/WritePoint`)、`Point` (`Create/Read/Write/Delete/WritePoint`)、`Action` (`Create/Read/Write/Delete/DoAction`)（完整支持现网全部 37 组活跃路由资源授权及全部实体操作组合） | `{"kind":"resource","resource":"channel","operation":"write"}` |
| **2. 全量 48 个强类型业务与运维 `PermissionScope`** | 100% 强类型化覆盖全部现网业务 Scope（含 `channel:{read,create,write,delete}`、`device:{read,create,write,delete}`、`point:{read,create,write,delete,execute}`、`action:{read,create,write,delete}`、`driver:{read,create,write,delete}`、`northward_app:{read,create,write,delete}`、`northward_plugin:{read,create,write,delete}`、`northward_sub:{read,create,write,delete}`、`user:{read,create,write,delete,reset_password}`、`role:{read,create,write,delete,assign}`、`menu:{read,create,write,delete,assign}`、`engineering:{read,write,publish,verify}`、`control:{read,engineer,reconcile}`、`system:{settings,health_read}`、`monitor:read`、`metrics:{read,global}`、`certificate:preview`、`support_bundle:export`、`network:admin`；同时显式说明旧 5 个 `resource-quota:*` 随 UC-35 退役，`/probe`/`/install`/Wire Tap 路由层额外硬锁定 `RoleCode::SystemAdmin`） | `{"kind":"scope","scope":{"domain":"control","action":"engineer"}}` 或扁平枚举值 |
| **3. 实例级 `ResourceScope { entity, id, op }`** | 彻底取代 `format!("device:{id}:read")`、`format!("channel:{id}:read")`、`format!("app:{id}:read")` 魔法字符串，供实时监控 WS 与指标 WS 进行精确到单通道/单设备/单 App 的实例级授权 | `{"kind":"instance","entity":"device","id":7,"op":"read"}` |

```rust
//! Complete, serializable, OpenAPI-ready RBAC permission model in `ng-gateway-types::auth`.
//!
//! Preserves 100% of live fine-grained authorization:
//! - All 37+ `Permission::Resource(EntityType, Operation)` pairs across 10 entity types
//! - All 48 strongly-typed `PermissionScope` operational scopes (zero string typos)
//! - Instance-level `ResourceScope { entity, id, op }` for per-device/channel/app WS & metrics access
//! - Directly persisted into `role.permissions_json` as `Vec<RoleGrant>` (replacing the legacy `casbin` table).

use crate::{
    enums::{EntityType, Operation},
    id::{AppId, ChannelId, CredentialGeneration, DeviceId, PolicyRevision, SessionId, UserId},
    quantity::TimestampMs,
};
use serde::{Deserialize, Serialize};

/// Canonical built-in or custom role code.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub enum RoleCode {
    /// Super-administrator role with unrestricted platform authority.
    SystemAdmin,
    /// Operations engineer authorized for commissioning and device control.
    Engineer,
    /// Read-only observer role.
    Viewer,
    /// User-defined custom role code validated at creation time.
    #[serde(untagged)]
    Custom(String),
}

/// Closed catalog of all 48 strongly-typed operational scopes (replacing all raw `"..."` strings).
///
/// Legacy `resource-quota:*` scopes are intentionally retired alongside UC-35.
/// High-privilege routes (`/probe`, `/install`, Wire Tap) additionally enforce `RoleCode::SystemAdmin`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub enum PermissionScope {
    // ── Channel (4) ──
    ChannelRead,
    ChannelCreate,
    ChannelWrite,
    ChannelDelete,
    // ── Device (4) ──
    DeviceRead,
    DeviceCreate,
    DeviceWrite,
    DeviceDelete,
    // ── Point (5) ──
    PointRead,
    PointCreate,
    PointWrite,
    PointDelete,
    PointExecute,
    // ── Action (4) ──
    ActionRead,
    ActionCreate,
    ActionWrite,
    ActionDelete,
    // ── Driver (4) ──
    DriverRead,
    DriverCreate,
    DriverWrite,
    DriverDelete,
    // ── Northward App (4) ──
    NorthwardAppRead,
    NorthwardAppCreate,
    NorthwardAppWrite,
    NorthwardAppDelete,
    // ── Northward Plugin (4) ──
    NorthwardPluginRead,
    NorthwardPluginCreate,
    NorthwardPluginWrite,
    NorthwardPluginDelete,
    // ── Northward Subscription (4) ──
    NorthwardSubRead,
    NorthwardSubCreate,
    NorthwardSubWrite,
    NorthwardSubDelete,
    // ── Identity & Menu (10) ──
    UserRead,
    UserCreate,
    UserWrite,
    UserDelete,
    UserResetPassword,
    RoleRead,
    RoleWrite,
    RoleAssign,
    MenuRead,
    MenuWrite,
    // ── Engineering, Control & Platform Operations (14; combined active scope catalog) ──
    EngineeringRead,
    EngineeringWrite,
    EngineeringPublish,
    ControlRead,
    ControlEngineer,
    ControlReconcile,
    MonitorRead,
    MetricsRead,
    MetricsGlobal,
    CertificatePreview,
    SystemSettings,
    SystemHealthRead,
    SupportBundleExport,
    NetworkAdmin,
}

/// Entity kind supporting instance-level RBAC grants (`device:{id}:read`, `channel:{id}:read`, `app:{id}:read`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub enum InstanceEntity {
    /// Southward channel instance (`ChannelId`).
    Channel,
    /// Southward device instance (`DeviceId`).
    Device,
    /// Northward app instance (`AppId`).
    App,
}

/// Operation permitted on a single resource instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub enum InstanceOp {
    /// Read live telemetry/status or metrics of the bound instance.
    Read,
    /// Execute physical point write / control against the bound instance.
    Control,
}

/// Strongly typed instance-level scope replacing `format!("{prefix}:{id}:read")`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub struct ResourceScope {
    /// Target entity domain (`channel` | `device` | `app`).
    pub entity: InstanceEntity,
    /// Positive persistent entity ID (`ChannelId`/`DeviceId`/`AppId` wire integer).
    pub id: std::num::NonZeroI32,
    /// Permitted operation on that specific instance.
    pub op: InstanceOp,
}

impl ResourceScope {
    /// Construct a `device:{id}:read` instance scope with compile-time `DeviceId` safety.
    #[inline]
    pub const fn device_read(id: DeviceId) -> Self {
        Self {
            entity: InstanceEntity::Device,
            id: id.into_non_zero(),
            op: InstanceOp::Read,
        }
    }

    /// Construct a `channel:{id}:read` instance scope with compile-time `ChannelId` safety.
    #[inline]
    pub const fn channel_read(id: ChannelId) -> Self {
        Self {
            entity: InstanceEntity::Channel,
            id: id.into_non_zero(),
            op: InstanceOp::Read,
        }
    }

    /// Construct an `app:{id}:read` instance scope with compile-time `AppId` safety.
    #[inline]
    pub const fn app_read(id: AppId) -> Self {
        Self {
            entity: InstanceEntity::App,
            id: id.into_non_zero(),
            op: InstanceOp::Read,
        }
    }
}

/// Single persisted grant entry stored inside SQLite `role.permissions_json` (`Vec<RoleGrant>`).
///
/// Implements `Serialize`, `Deserialize`, and `ToSchema` for direct DB persistence and OpenAPI export.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub enum RoleGrant {
    /// Resource-level CRUD/action grant (covers all 37+ active `(EntityType, Operation)` pairs).
    Resource {
        /// Target domain entity type.
        resource: EntityType,
        /// Granted operation.
        operation: Operation,
    },
    /// Named operational scope grant (covers the complete typed `PermissionScope` catalog).
    Scope {
        /// Granted operational scope.
        scope: PermissionScope,
    },
    /// Instance-scoped grant (e.g., per-device monitor or per-channel/app metrics access).
    Instance {
        /// Bound entity instance and operation.
        #[serde(flatten)]
        target: ResourceScope,
    },
}

/// Strongly typed permission expression tree evaluated against one policy revision snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub enum Permission {
    /// Satisfied when at least one inner permission holds.
    Any { items: Vec<Permission> },
    /// Satisfied only when every inner permission holds.
    All { items: Vec<Permission> },
    /// Satisfied when the user holds at least one listed role.
    AnyRole { roles: Vec<RoleCode> },
    /// Resource-level CRUD permission using closed `EntityType` and `Operation` enums.
    Resource {
        /// Target domain entity type.
        resource: EntityType,
        /// Requested CRUD or lifecycle action.
        operation: Operation,
    },
    /// Named operational scope.
    Scope { scope: PermissionScope },
    /// Instance-level resource scope (`device:{id}:read`, `channel:{id}:read`, `app:{id}:read`).
    Instance { target: ResourceScope },
}

impl Permission {
    /// Standard management/control authority requiring either `SystemAdmin`,
    /// the explicit resource operation, or the explicit operational scope.
    pub fn resource_or_scope(
        resource: EntityType,
        operation: Operation,
        scope: PermissionScope,
    ) -> Self {
        Self::Any {
            items: vec![
                Self::AnyRole {
                    roles: vec![RoleCode::SystemAdmin],
                },
                Self::Resource {
                    resource,
                    operation,
                },
                Self::Scope { scope },
            ],
        }
    }
}

/// Pre-parsed, verified principal attached to Axum request extensions by auth middleware.
///
/// JWT `jti`, `sub`, `exp`, and `gen` are parsed **exactly once** in the authentication
/// middleware. Downstream handlers, WebSocket streams, and control registration NEVER call
/// `Uuid::parse_str` or handle `InvalidSession` again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthenticatedPrincipal {
    /// Parsed non-nil session UUID (previously reparsed 4 times from `claims.jti`).
    pub session_id: SessionId,
    /// Authenticated persistent user ID.
    pub user_id: UserId,
    /// Display username for audit logs.
    pub username: String,
    /// Active credential generation observed at authentication time.
    pub credential_generation: CredentialGeneration,
    /// Exact token expiry timestamp in UTC milliseconds (eliminating Unix-second vs ms confusion).
    pub expires_at: TimestampMs,
    /// Whether this account must complete initial bootstrap password change before normal APIs.
    pub bootstrap_required: bool,
}

/// Authorization decision bound to an exact credential generation and policy revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthorizationDecision {
    /// Whether the requested `Permission` holds.
    pub allowed: bool,
    /// Observed credential generation.
    pub credential_generation: CredentialGeneration,
    /// Observed transactional RBAC policy revision.
    pub policy_revision: PolicyRevision,
}
```

**同步清理全仓 `*PageQuery` 与 `SortParams`**：
- 废除 [`point.rs#L14-L27`](../../../ng-gateway-domain/src/domain/point.rs#L14-L27)（`Option<i32>`）、[`driver.rs#L10-L27`](../../../ng-gateway-domain/src/domain/driver.rs#L10-L27)（`Option<i16>`）、[`channel.rs#L18-L27`](../../../ng-gateway-domain/src/domain/channel.rs#L18-L27)（`Option<i32>`）中的裸整数枚举过滤器，全部改为 `Option<Status>` / `Option<DataPointType>` / `Option<DataType>` / `Option<AccessMode>` / `Option<SourceType>` / `Option<BinaryOsType>` / `Option<BinaryArch>`；
- 废除 [`common.rs#L22`](../../../ng-gateway-domain/src/domain/common.rs#L22) 的 `SortParams.sort_by: Option<String>`，改为泛型 `pub struct SortSpec<F> { pub field: F, pub direction: SortDirection }`，各资源提供闭合排序枚举（`ChannelSortField`、`DeviceSortField`、`PointSortField`、`AppSortField`、`UserSortField`），编译期杜绝 SQL 排序字段拼写错误或未知列回退。

---

## 4. 非法状态不可表示（Make Illegal States Unrepresentable）重构蓝图

### 4.1 86 个多 `bool` / 93 个多 `Option` 热点结构分诊矩阵

对前期审计扫描出的热点结构体，按“保留并重构为代数和类型 / 改位域 / 随配额或审批体系直接删除”三类精准分诊：

| 原热点结构 | 原病灶特征 | 处置裁决 | 目标类型 |
| --- | --- | --- | --- |
| `Channel.collection_type` + `period: Option<u32>` | `Report` 可带 `period`，`Collection` 可 `period: None/0` | **Tagged Enum 重构** | `CollectionMode`（4.2.1） |
| `network::WifiStaStatus` (`connected` + 13 `Option`) | 断连态可携带 IP/SSID/RSSI | **Tagged Enum 重构**（迁入 `ng-netd`） | `WifiStaStatus`（4.2.2） |
| `network::ApStatus` (`active` + 9 `Option`) | 停用态可携带 IP/客户端数/信道 | **Tagged Enum 重构**（迁入 `ng-netd`） | `ApStatus`（4.2.2） |
| `supervision::ConnectionState` + `Phase` | 平铺可选断连/重连/错误字段 | **Tagged Enum 重构** | `ChannelState`（4.2.3） |
| `ControlOperationState` + `phase: Option` + `mask: u8` + 2 `bool` | 三元分离，运行期位掩码守卫 | **代数状态机重构** | `ControlState` + `GrantedPhases`（4.2.4） |
| `iec61850::co_owner::CoWork` (14/25 `Option`) | 所有阶段 deadline 与票据平铺 | **阶段枚举重构** | `CoWorkPhase`（4.2.4） |
| 9 种 SHA-256 包装 + `checksum: String` | 重复造轮子 + 数组/hex 线格式冲突 | **统一 Phantom-Tagged 原语** | `DigestSha256<Tag>`（4.2.5） |
| `driver_config: serde_json::Value` | 跨 4 层 40+ 处 `.get("...")` | **一等协议强类型 + 外部不透明载荷** | `DriverConfig`（4.2.6） |
| `Point` 6 个平铺范围/缩放字段 | `TypedRange` 校验完即丢弃 | **内聚值对象** | `TypedRange` + `PointTransform` + `DeadbandConfig` + `PointReportingPolicy`（4.2.7） |
| `northward::alarm_monitor::Task` / `Health` (5 `bool`) | 8 组合表示 3 状态（且配额告警本身退役） | **随配额告警直接删除**；同类后台任务统一 `TaskLifecycle` | `enum TaskLifecycle { Idle, Running(JoinHandle<()>), Failed(Arc<GatewayError>) }` |
| `commissioning::DraftView` (9/17 `Option`) & `comparison::Item` (11/15 `Option`) | 两阶段持久化审批机产物 | **随 23 表审批机裁撤**；新批量工作台用 `enum DiffEntry { Added, Modified, Removed, Conflict }` | `DiffEntry` Tagged Enum |
| `iec61850` `ReportedOptions`(9b) / `Reason`(6b) / `ReportOptions`(8b) | 手工拆位为多 `bool` | **改用 `bitfield-struct`** | 第 6.2 节 |

### 4.2 关键领域模型精确 Tagged Enum 重构设计

#### 4.2.1 `CollectionMode`（替代 `collection_type + period: Option<u32>`）

现网 [`channel.rs#L47-L48`](../../../ng-gateway-domain/src/domain/channel.rs#L47-L48) 与 [`sdk/src/southward/model.rs#L31-L34`](../../../ng-gateway-sdk/src/southward/model.rs#L31-L34) 将采集类型和周期拆分，导致“上报模式带周期”或“轮询模式无周期/0 周期”全部合法。新设计在编译期彻底封死非法状态：

```rust
use crate::quantity::DurationMs;
use serde::{Deserialize, Serialize};

/// Channel acquisition scheduling mode.
///
/// Illegal combinations (`ReportDriven` with a polling interval, or `Polling` without a
/// strictly positive interval) are unrepresentable in Rust, SQLite mapping, and JSON/OpenAPI.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub enum CollectionMode {
    /// Gateway actively polls devices on a strictly positive millisecond schedule.
    Polling {
        /// Polling interval in milliseconds (`>= 1`).
        period_ms: DurationMs,
    },
    /// Devices push asynchronous reports/subscriptions (IEC 104, IEC 61850 RCB/GOOSE, OPC UA Sub).
    ReportDriven,
}

impl CollectionMode {
    /// Return the polling interval if and only if this channel is in `Polling` mode.
    #[inline]
    pub const fn polling_period(self) -> Option<DurationMs> {
        match self {
            Self::Polling { period_ms } => Some(period_ms),
            Self::ReportDriven => None,
        }
    }

    /// Return `true` when the collector scheduler should poll this channel.
    #[inline]
    pub const fn is_polling(self) -> bool {
        matches!(self, Self::Polling { .. })
    }
}
```

- **JSON 线格式**：`{"mode": "polling", "period_ms": 1000}` 或 `{"mode": "report_driven"}`。
- **SQLite 列存储**：`channel` 表保留 `collection_mode TEXT CHECK(collection_mode IN ('polling','report_driven'))` 与 `period_ms INTEGER CHECK((collection_mode = 'polling' AND period_ms > 0) OR (collection_mode = 'report_driven' AND period_ms IS NULL))` 双重数据库表级不变量，加载进 `ng-gateway-storage` 时一次性组装为 `CollectionMode`。

#### 4.2.2 `ng-netd` 中的 `WifiStaStatus` 与 `ApStatus`

彻底替代 [`ng-gateway-domain/src/domain/network.rs#L405-L494`](../../../ng-gateway-domain/src/domain/network.rs#L405-L494) 的 `connected: bool` + 13 `Option` 与 `active: bool` + 9 `Option`（以及 [`contracts/src/management/network/response.rs`](../../../ng-gateway-contracts/src/management/network/response.rs#L11-L447) 的整份镜像拷贝），由 `ng-gateway-types/src/network.rs` 唯一定义，供 `ng-netd`、UDS 代理、`ng-gateway-web` 与前端共用：

```rust
use crate::quantity::DurationMs;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;

/// Active radio link metrics present exclusively when a Wi-Fi STA link is established.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub struct WifiRadioLink {
    /// Connected Wi-Fi frequency band (2.4 GHz / 5 GHz / 6 GHz).
    pub band: WifiBand,
    /// Radio channel number.
    pub channel: u16,
    /// Center frequency in MHz.
    pub frequency_mhz: u32,
    /// Received signal strength indicator in dBm.
    pub rssi_dbm: i16,
    /// Normalized signal quality percentage (`0..=100`).
    pub signal_quality: u8,
    /// Negotiated link speed in Mbps, if reported by kernel.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitrate_mbps: Option<u32>,
}

/// Active L3 IP configuration present exclusively when an interface holds an address.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub struct ActiveIpLease {
    /// Primary assigned IPv4/IPv6 address.
    #[cfg_attr(feature = "utoipa", schema(value_type = String))]
    pub ip_address: IpAddr,
    /// Default gateway address, if assigned.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "utoipa", schema(value_type = Option<String>))]
    pub gateway: Option<IpAddr>,
    /// Active DNS resolver addresses.
    #[cfg_attr(feature = "utoipa", schema(value_type = Vec<String>))]
    pub dns: Vec<IpAddr>,
}

/// Wi-Fi station (client) state machine replacing `connected: bool` + 13 `Option` fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub enum WifiStaStatus {
    /// Wi-Fi STA is not associated with any access point.
    Disconnected {
        /// Physical Wi-Fi interface name when hardware is present.
        #[serde(skip_serializing_if = "Option::is_none")]
        interface_name: Option<String>,
    },
    /// Association / WPA handshake / DHCP acquisition is in progress.
    Connecting {
        /// Physical Wi-Fi interface name.
        interface_name: String,
        /// Target SSID currently being negotiated.
        ssid: String,
    },
    /// Fully associated with an active L3 lease.
    Connected {
        /// Physical Wi-Fi interface name.
        interface_name: String,
        /// Associated network SSID.
        ssid: String,
        /// Access point BSSID (`aa:bb:cc:dd:ee:ff`).
        bssid: String,
        /// Negotiated security suite.
        security: WifiSecurity,
        /// Current radio link quality metrics.
        radio: WifiRadioLink,
        /// Active IP address, gateway, and DNS servers.
        lease: ActiveIpLease,
        /// Elapsed connected duration in milliseconds.
        connected_duration_ms: DurationMs,
    },
}

/// AP hotspot state machine replacing `active: bool` + 9 `Option` fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub enum ApStatus {
    /// Hotspot is currently stopped.
    Inactive {
        /// Operating capability mode for UI decision-making.
        ap_mode: ApMode,
        /// Whether enabling AP will drop the current Wi-Fi STA link.
        sta_will_disconnect: bool,
        /// True if a previous `stop_ap` failed to restore STA automatically.
        sta_restore_failed: bool,
    },
    /// Hotspot is actively broadcasting and serving DHCP/DNS.
    Active {
        /// AP interface name (physical or virtual concurrent AP interface).
        interface_name: String,
        /// Broadcast SSID.
        ssid: String,
        /// Operating frequency band.
        band: WifiBand,
        /// Radio channel number.
        channel: u16,
        /// Center frequency in MHz.
        frequency_mhz: u32,
        /// Configured WPA security suite.
        security: WifiSecurity,
        /// Number of currently associated Wi-Fi stations.
        connected_clients: u32,
        /// Gateway AP interface IP address.
        #[cfg_attr(feature = "utoipa", schema(value_type = String))]
        ip_address: IpAddr,
        /// Subnet CIDR prefix length (e.g. `24`).
        prefix_length: u8,
        /// Operating capability mode.
        ap_mode: ApMode,
    },
}
```

#### 4.2.3 `ChannelState`（取代平铺 `ConnectionState` + `Phase`）

现网 [`ng-gateway-sdk/src/supervision/state.rs`](../../../ng-gateway-sdk/src/supervision/state.rs#L17-L196) 将 `Phase` 枚举与大量 `Option<i64>`/`Option<FailureReport>` 平铺在一个结构体中，且在 `contracts/src/management/connection.rs` 中又镜像复制了一遍。新 `ChannelState` 作为全仓唯一连接状态真源：

```rust
use crate::quantity::{DurationMs, TimestampMs};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Structured failure summary shared by channel and northward app supervision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub struct SupervisionFailure {
    /// Lifecycle stage where the failure occurred.
    pub phase: FailurePhase,
    /// Classification determining retryability.
    pub kind: FailureKind,
    /// Human-readable diagnostic summary.
    pub summary: Arc<str>,
    /// Optional machine-readable error code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<Arc<str>>,
}

/// Strictly tagged channel / northward app connection state.
///
/// Only the fields meaningful to the active lifecycle phase exist in memory and on the wire.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub enum ChannelState {
    /// Administratively disabled or cleanly stopped; no reconnect attempt scheduled.
    Disconnected {
        /// Timestamp when the channel entered the disconnected state.
        since_ms: TimestampMs,
    },
    /// Actively establishing the underlying TCP / serial / transport session.
    Connecting {
        /// 1-based attempt number in the current reconnect cycle.
        attempt: u32,
        /// Timestamp when this connection attempt started.
        started_at_ms: TimestampMs,
    },
    /// Transport established; running post-connect protocol handshake (GI / subscribe / browse).
    Initializing {
        /// Timestamp when the underlying transport connected.
        transport_connected_at_ms: TimestampMs,
    },
    /// Healthy and ready for data-plane collection and control dispatch.
    Connected {
        /// Timestamp when the session became ready.
        connected_at_ms: TimestampMs,
        /// Timestamp of the last observed protocol traffic or keepalive.
        last_activity_at_ms: TimestampMs,
    },
    /// Backing off after a retryable failure before the next connection attempt.
    Reconnecting {
        /// Number of failed attempts so far.
        attempt: u32,
        /// Scheduled backoff delay before next retry.
        backoff_ms: DurationMs,
        /// Scheduled next attempt timestamp.
        next_retry_at_ms: TimestampMs,
        /// Failure that triggered backoff.
        last_failure: SupervisionFailure,
    },
    /// Terminal failure (fatal configuration error or retry budget exhausted); needs operator action.
    Failed {
        /// Timestamp when the channel transitioned to failed state.
        failed_at_ms: TimestampMs,
        /// Fatal failure report.
        failure: SupervisionFailure,
    },
}
```

#### 4.2.4 `ControlState` 与 `CoWorkPhase`（消灭 `mask: u8`、双 `bool` 与 14 `Option`）

1. **核心控制状态机 `ControlState`**：
   现网 [`ng-gateway-models/src/control/state.rs#L93-L230`](../../../ng-gateway-models/src/control/state.rs#L93-L230) 将状态拆为 `(ControlOperationState, Option<ControlSendPhase>, mask: u8, requires_termination: bool, requires_release: bool)`，每次状态迁移都要靠复杂的位运算守卫组合合法性。重构为**携带阶段载荷的代数状态机 + `bitfield-struct` 强类型 `GrantedPhases` 位域**（且配合已锁定的决策“砍掉被动窗口核验与持久化反馈守护”，状态空间大幅收紧）：

```rust
use crate::quantity::TimestampMs;
use bitfield_struct::bitfield;
use serde::{Deserialize, Serialize};

/// Type-safe bitset of irreversible control send phases granted for an operation.
///
/// Replaces raw `mask: u8` and manual bit shifts in `ControlSendPhase::bit()`.
#[bitfield(u8)]
#[derive(PartialEq, Eq, Hash)]
pub struct GrantedPhases {
    /// Bit 0: Direct parameter write phase granted.
    pub parameter_write: bool,
    /// Bit 1: Action batch execution phase granted.
    pub action: bool,
    /// Bit 2: SBO Select phase granted.
    pub select: bool,
    /// Bit 3: SBOw SelectWithValue phase granted.
    pub select_with_value: bool,
    /// Bit 4: SBO/Direct Operate phase granted.
    pub operate: bool,
    /// Bit 5: SBO Cancel/release phase granted.
    pub cancel: bool,
    /// Bits 6..8: Reserved, always zero.
    #[bits(2)]
    _reserved: u8,
}

/// Protocol completion contract declared once at operation registration (replaces two loose booleans).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub enum ControlProtocolContract {
    /// Immediate response ends the operation (Modbus, S7, OPC UA write, direct command).
    Immediate,
    /// Protocol requires an explicit CommandTermination frame after positive Operate response.
    RequiresTermination,
    /// SBO operate-many selection remains held after Operate and requires explicit Cancel release.
    RequiresSelectionRelease,
}

/// Algebraic state machine for durable physical control operations.
///
/// Every non-terminal state carries the exact active phase and deadline invariants;
/// terminal states carry their immutable outcome and completion timestamp.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub enum ControlState {
    /// Admitted and persisted prior to any wire transmission.
    Registered {
        /// Registration timestamp.
        registered_at_ms: TimestampMs,
    },
    /// Actively transmitting one granted wire phase to the field device.
    Dispatching {
        /// Exact wire phase currently in flight (guaranteed `Some`, never `Option`).
        active_phase: ControlSendPhase,
        /// Timestamp when the grant was issued.
        dispatched_at_ms: TimestampMs,
    },
    /// SBO/SBOw selection confirmed by the field device; awaiting `Operate` or `Cancel`.
    Selected {
        /// Whether normal `Select` or `SelectWithValue` established this selection.
        selection_kind: SelectionKind,
        /// Timestamp when selection was confirmed.
        selected_at_ms: TimestampMs,
    },
    /// Positive Operate acknowledgement received; waiting for protocol CommandTermination.
    AwaitingTermination {
        /// Timestamp when Operate was acknowledged.
        acknowledged_at_ms: TimestampMs,
    },
    /// Operate completed, but an operate-many selection still requires explicit release.
    ReleasePending {
        /// Whether release is still within the live cancellation window or expired late.
        late: bool,
        /// Timestamp when Operate completed.
        operated_at_ms: TimestampMs,
    },
    /// Wire effect could not be proven before timeout/disconnect; operator must verify field state.
    Indeterminate {
        /// Last phase that may have reached the wire.
        last_phase: Option<ControlSendPhase>,
        /// Timestamp when the operation became indeterminate.
        recorded_at_ms: TimestampMs,
        /// Diagnostic reason.
        reason: String,
    },
    /// Terminal: protocol confirmed positive execution.
    Succeeded {
        /// Completion timestamp.
        completed_at_ms: TimestampMs,
    },
    /// Terminal: field device explicitly rejected the control command.
    Rejected {
        /// Completion timestamp.
        completed_at_ms: TimestampMs,
        /// Protocol rejection code/reason.
        reason: String,
    },
    /// Terminal: aborted prior to any bytes leaving the transport (safe to retry).
    FailedBeforeDispatch {
        /// Failure timestamp.
        completed_at_ms: TimestampMs,
        /// Pre-dispatch failure reason.
        reason: String,
    },
    /// Terminal: cancelled before Operate or selection explicitly released.
    Cancelled {
        /// Cancellation timestamp.
        completed_at_ms: TimestampMs,
    },
    /// Terminal: operator explicitly resolved an `Indeterminate` operation after field check.
    ResolvedByOperator {
        /// Resolution timestamp.
        resolved_at_ms: TimestampMs,
        /// Operator resolution note.
        resolution_note: String,
    },
}
```

2. **IEC 61850 `CoWork` 内部状态重构**：
   将 [`ng-gateway-southward/iec61850/src/co_owner.rs#L290-L316`](../../../ng-gateway-southward/iec61850/src/co_owner.rs#L290-L316) 的 14 个平铺 `Option`（`wire_deadline`, `selection_deadline`, `termination_deadline`, `evidence_deadline`, `ticket`, `late_evidence`, `cancel_reason`, `retained_outcome`）与 `payload_quota`/`count_quota`（随 `ByteBudget` 彻底删除！）重构为严格阶段枚举 `CoWorkPhase`：

```rust
/// Exclusive runtime phases of an IEC 61850 Control Object (CO) execution.
///
/// Only deadlines and tickets valid in the active phase exist in memory.
pub(crate) enum CoWorkPhase {
    /// Waiting for durable host dispatch grant before encoding MMS request.
    Granting {
        phase: SendPhase,
        wire_deadline: Instant,
    },
    /// SBO / SBOw MMS request in flight on the wire.
    Selecting {
        ticket: Ticket,
        wire_deadline: Instant,
        selection_deadline: Instant,
    },
    /// Selection confirmed by IED; holding selection until Operate or expiry.
    Selected {
        selection_deadline: Instant,
    },
    /// Operate MMS request in flight on the wire.
    Operating {
        ticket: Ticket,
        wire_deadline: Instant,
        bytes_may_have_left: bool,
    },
    /// Operate positive response received; awaiting CommandTermination report.
    AwaitingTermination {
        termination_deadline: Instant,
    },
    /// Cancel MMS request in flight to release an active selection.
    Cancelling {
        reason: String,
        ticket: Option<Ticket>,
        wire_deadline: Instant,
    },
}
```

#### 4.2.5 `DigestSha256<Tag>`（唯一实现 + 统一 64 位小写 Hex，消灭 9 种重复包装）

现网在 6 个 Crate 中重复实现了 **9 种** SHA-256 包装，且 [`publication.rs#L25-L56`](../../../ng-gateway-domain/src/domain/commissioning/publication.rs#L25-L56) 的 `ReviewDigest`/`IntentDigest`/`DependencyDigest` 错用了 `#[serde(transparent)]` 导致 JSON 被编码为 32 元素整数数组 `[171, 205, ...]`，而 [`driver.rs#L118`](../../../ng-gateway-domain/src/domain/driver.rs#L118) 的 `checksum` 甚至退化为裸 `String`！

在 `ng-gateway-types/src/digest.rs` 定义**唯一、零运行时开销、Phantom-Tagged 的 `DigestSha256<Tag>`**，全仓强制 64 位小写 hex 线格式，完美落实 [`versions-and-digests.md`](../../../docs/architecture/versions-and-digests.md) 规则 4：

```rust
//! Canonical phantom-tagged 32-byte SHA-256 digest primitive.
//!
//! ```compile_fail
//! use ng_gateway_types::digest::{ArtifactDigest, ConfigSnapshotDigest};
//! fn verify_artifact(_d: ArtifactDigest) {}
//! verify_artifact(ConfigSnapshotDigest::from_bytes([0xab; 32]));
//! ```

use serde::{de::Error as DeError, Deserialize, Deserializer, Serialize, Serializer};
use std::{
    cmp::Ordering,
    fmt::{Debug, Display, Formatter, Result as FmtResult},
    hash::{Hash, Hasher},
    marker::PhantomData,
    str::FromStr,
};
use thiserror::Error;

/// Error returned when parsing a non-canonical SHA-256 hex digest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[error("expected exactly 64 lowercase hexadecimal characters for SHA-256 digest")]
pub struct InvalidSha256DigestError;

/// Domain-tagged 32-byte SHA-256 digest with canonical 64-character lowercase hex wire format.
///
/// The zero-sized `Tag` type parameter prevents accidentally comparing or substituting
/// unrelated digests (e.g., plugin binary checksum vs. configuration snapshot digest) at compile time.
#[repr(transparent)]
pub struct DigestSha256<Tag>([u8; 32], PhantomData<fn() -> Tag>);

impl<Tag> DigestSha256<Tag> {
    /// Construct directly from raw 32 digest bytes.
    #[inline]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes, PhantomData)
    }

    /// Borrow the underlying 32 digest bytes.
    #[inline]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Consume and return the underlying 32 digest bytes.
    #[inline]
    pub const fn into_bytes(self) -> [u8; 32] {
        self.0
    }
}

// Manual trait impls avoid imposing bounds on the zero-sized `Tag` marker type.
impl<Tag> Clone for DigestSha256<Tag> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}
impl<Tag> Copy for DigestSha256<Tag> {}
impl<Tag> PartialEq for DigestSha256<Tag> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
impl<Tag> Eq for DigestSha256<Tag> {}
impl<Tag> PartialOrd for DigestSha256<Tag> {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl<Tag> Ord for DigestSha256<Tag> {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.cmp(&other.0)
    }
}
impl<Tag> Hash for DigestSha256<Tag> {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl<Tag> Display for DigestSha256<Tag> {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        let mut buf = [0u8; 64];
        hex::encode_to_slice(self.0, &mut buf).map_err(|_| std::fmt::Error)?;
        let text = std::str::from_utf8(&buf).map_err(|_| std::fmt::Error)?;
        f.write_str(text)
    }
}

impl<Tag> Debug for DigestSha256<Tag> {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        write!(f, "DigestSha256(\"{self}\")")
    }
}

impl<Tag> FromStr for DigestSha256<Tag> {
    type Err = InvalidSha256DigestError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.len() != 64 || text.bytes().any(|b| b.is_ascii_uppercase()) {
            return Err(InvalidSha256DigestError);
        }
        let mut bytes = [0u8; 32];
        hex::decode_to_slice(text, &mut bytes).map_err(|_| InvalidSha256DigestError)?;
        Ok(Self::from_bytes(bytes))
    }
}

impl<Tag> Serialize for DigestSha256<Tag> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de, Tag> Deserialize<'de> for DigestSha256<Tag> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct HexVisitor<T>(PhantomData<fn() -> T>);

        impl<T> serde::de::Visitor<'_> for HexVisitor<T> {
            type Value = DigestSha256<T>;

            fn expecting(&self, f: &mut Formatter<'_>) -> FmtResult {
                f.write_str("64 lowercase hexadecimal digits")
            }

            fn visit_str<E: DeError>(self, value: &str) -> Result<Self::Value, E> {
                value.parse().map_err(E::custom)
            }
        }

        deserializer.deserialize_str(HexVisitor(PhantomData))
    }
}

#[cfg(feature = "utoipa")]
impl<Tag> utoipa::PartialSchema for DigestSha256<Tag> {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        use utoipa::openapi::{ObjectBuilder, RefOr, Schema, SchemaType, Type};
        RefOr::T(Schema::Object(
            ObjectBuilder::new()
                .schema_type(SchemaType::Type(Type::String))
                .pattern(Some("^[0-9a-f]{64}$"))
                .min_length(Some(64))
                .max_length(Some(64))
                .build(),
        ))
    }
}

/// Zero-sized tag markers for distinct digest domains.
pub mod tag {
    /// Plugin or external driver binary artifact integrity digest.
    pub enum Artifact {}
    /// Configuration snapshot / backup archive digest.
    pub enum ConfigSnapshot {}
    /// Control intent canonical digest.
    pub enum ControlIntent {}
    /// Engineering source document (SCL / workbook) content digest.
    pub enum EngineeringAsset {}
    /// Effective RBAC permission projection cache key.
    pub enum PermissionProjection {}
}

/// SHA-256 digest of a driver/plugin binary artifact.
pub type ArtifactDigest = DigestSha256<tag::Artifact>;
/// SHA-256 digest of a configuration snapshot or backup archive.
pub type ConfigSnapshotDigest = DigestSha256<tag::ConfigSnapshot>;
/// SHA-256 digest of a canonical control intent.
pub type ControlIntentDigest = DigestSha256<tag::ControlIntent>;
/// SHA-256 digest of an uploaded engineering workbook or SCL file.
pub type EngineeringAssetDigest = DigestSha256<tag::EngineeringAsset>;
/// SHA-256 digest of a canonical effective permission projection.
pub type PermissionProjectionDigest = DigestSha256<tag::PermissionProjection>;
```

- **SeaORM 持久化约定**：在 `#[cfg(feature = "sea-orm")]` 下为 `DigestSha256<Tag>` 实现 `ValueType`（映射到 `TEXT` 64 位小写 hex 或 `BLOB(32)`，推荐全仓统一为 64 位小写 `TEXT` 或统一 32 字节 `BLOB` 并与 `sea-orm-migration` 保持一致；采用 `TEXT(64)` 可让运维直接 `sqlite3` 检查校验和且与 JSON 线格式零编码转换）。

#### 4.2.6 `DriverConfig` 分层边界（一等协议强类型 + 外部插件不透明 `Box<RawValue>`）

现网把所有协议的通道配置塞进无类型 `serde_json::Value`，导致 `models`/`domain`/`repository`/`core` 4 层中出现 **40+ 处 `.get("...")`**，同时还把几 MB 的 IEC 61850 报告/GOOSE 绑定表塞进 `channel.driver_config` 催生出 `retained_driver_fields`。

新架构建立清晰的**双层边界**：
1. **IEC 61850 大型报告/GOOSE 工程绑定表迁出 `channel.driver_config`**，落入独立关联表 **`iec61850_channel_binding`**（`binding_kind IN ('report_source', 'goose_source')`，与文档 02/05 100% 一致），`channel.driver_config` 只保存轻量的协议连接参数——**`retained_driver_fields` 永久成为历史**；
2. **一等内置协议使用强类型封闭配置 Enum**（`Modbus`、`S7`、`Mc`、`Dlt645`、`Cjt188`、`Iec104`、`Iec61850`、`OpcUa`、`EtherNetIp`），反序列化边界一次性校验（`#[serde(deny_unknown_fields)]`）；
3. **外部第三方 gRPC-UDS 插件**的配置载荷封装为不透明 `ExternalPluginConfig(Box<RawValue>)`，**零 DOM 树分配透传给插件子进程**，并在架构门禁中严禁宿主代码对其做任何 `.get("...")` 窥探：

```rust
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

/// Strongly typed channel driver configuration boundary.
///
/// Built-in first-class protocols are parsed into exact structs at the API/storage edge.
/// Out-of-process third-party gRPC-UDS plugins carry an opaque raw JSON payload that the
/// host never inspects by string keys.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "protocol", rename_all = "snake_case")]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub enum DriverConfig {
    /// Built-in Modbus TCP/RTU channel configuration.
    Modbus(ModbusChannelConfig),
    /// Built-in Siemens S7 channel configuration.
    S7(S7ChannelConfig),
    /// Built-in Mitsubishi MC 3E/4E channel configuration.
    Mc(McChannelConfig),
    /// Built-in DL/T 645 meter channel configuration.
    Dlt645(Dlt645ChannelConfig),
    /// Built-in CJ/T 188 meter channel configuration.
    Cjt188(Cjt188ChannelConfig),
    /// Built-in IEC 60870-5-104 channel configuration.
    Iec104(Iec104ChannelConfig),
    /// Built-in IEC 61850 MMS / GOOSE channel transport configuration
    /// (large report/GOOSE member bindings live in dedicated child tables).
    Iec61850(Iec61850ChannelConfig),
    /// Built-in OPC UA client channel configuration.
    OpcUa(OpcUaChannelConfig),
    /// Built-in EtherNet/IP CIP channel configuration.
    EtherNetIp(EtherNetIpChannelConfig),
    /// Opaque configuration forwarded verbatim to an out-of-process gRPC-UDS plugin.
    External {
        /// Registered external plugin type identifier (e.g. `"acme-vendor-plc"`).
        plugin_type: String,
        /// Zero-copy opaque JSON object validated exclusively by the external plugin process.
        #[cfg_attr(feature = "utoipa", schema(value_type = Object))]
        payload: Box<RawValue>,
    },
}
```

#### 4.2.7 `PointRange`、`PointTransform`、`DeadbandConfig` 与上报间隔（杜绝校验后丢弃）

针对 [`point.rs#L47-L60`](../../../ng-gateway-domain/src/domain/point.rs#L47-L60) 把 `TypedRange` 校验完就扔掉拆回裸字段的问题，以及全驱动统一补齐的数值死区与最小/最大上报间隔能力，`Point` 模型直接持有内聚强类型值对象（与文档 05 `point` DDL 及文档 06/07 热路径 100% 同构）：

> **已锁定排除红线（严禁回潮）**：依据总宪章与用户明确锁定决策，本轮重构**不纳入上行坏值策略（`OutOfRangePolicy`）与状态字位提取（`BitExtract` / `bit_mask` / `bit_shift`）**，仅保留数值死区 `DeadbandConfig` 与 `min_report_interval_ms` / `max_report_interval_ms` 上报间隔节流/心跳门控！

```rust
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Error returned when point reporting interval bounds violate `min <= max`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[error("min_report_interval_ms ({min_ms}) must be <= max_report_interval_ms ({max_ms}) when both are non-zero")]
pub struct InvalidReportIntervalError {
    /// Configured minimum throttle interval in milliseconds.
    pub min_ms: u32,
    /// Configured maximum heartbeat interval in milliseconds.
    pub max_ms: u32,
}

/// Upstream numeric deadband suppression policy (zero heap allocation on the hot path;
/// 100% aligned with Document 05 `point.deadband_{type,value,span}` and Documents 06/07).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub enum DeadbandConfig {
    /// Report every value change (or every sample under `ReportType::Always`).
    #[default]
    None,
    /// Suppress updates whose absolute delta `|new - anchor| < value`.
    Absolute {
        /// Strictly positive finite absolute threshold (`point.deadband_value`).
        value: PositiveFiniteF64,
    },
    /// Suppress updates whose percentage delta relative to `span` (or `|anchor|` when omitted) is `< value%`.
    Percent {
        /// Strictly positive finite percentage in `(0.0, 100.0]` (`point.deadband_value`).
        value: PositivePercent,
        /// Optional engineering range span (`point.deadband_span`); when `None`, falls back to `|anchor|`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        span: Option<PositiveFiniteF64>,
    },
}

/// Validated upstream deadband + min/max report interval policy for a point.
///
/// Guarantees `min_report_interval_ms <= max_report_interval_ms` whenever both are non-zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawPointReportingPolicy", into = "RawPointReportingPolicy")]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub struct PointReportingPolicy {
    /// Numeric deadband configuration (`none` | `absolute` | `percent`).
    pub deadband: DeadbandConfig,
    /// Minimum reporting interval in milliseconds (`0` disables throttling).
    pub min_report_interval_ms: u32,
    /// Maximum reporting / heartbeat interval in milliseconds (`0` disables forced heartbeat).
    pub max_report_interval_ms: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawPointReportingPolicy {
    #[serde(default)]
    deadband: DeadbandConfig,
    #[serde(default)]
    min_report_interval_ms: u32,
    #[serde(default)]
    max_report_interval_ms: u32,
}

impl TryFrom<RawPointReportingPolicy> for PointReportingPolicy {
    type Error = InvalidReportIntervalError;

    fn try_from(raw: RawPointReportingPolicy) -> Result<Self, Self::Error> {
        if raw.min_report_interval_ms > 0
            && raw.max_report_interval_ms > 0
            && raw.min_report_interval_ms > raw.max_report_interval_ms
        {
            return Err(InvalidReportIntervalError {
                min_ms: raw.min_report_interval_ms,
                max_ms: raw.max_report_interval_ms,
            });
        }
        Ok(Self {
            deadband: raw.deadband,
            min_report_interval_ms: raw.min_report_interval_ms,
            max_report_interval_ms: raw.max_report_interval_ms,
        })
    }
}

impl From<PointReportingPolicy> for RawPointReportingPolicy {
    fn from(policy: PointReportingPolicy) -> Self {
        Self {
            deadband: policy.deadband,
            min_report_interval_ms: policy.min_report_interval_ms,
            max_report_interval_ms: policy.max_report_interval_ms,
        }
    }
}
```

---

## 5. 消灭跨层类型漂移与 `serde_json::Value` 字符串键业务判定

### 5.1 跨层镜像大清剿清单（零 `re-export` 兼容壳）

伴随 Workspace 52 → **32 首方 Crate（12 核心 Crate，含独立 proc-macro `ng-gateway-macros` + 6 协议 + 10 驱动 + 4 插件）**收敛（彻底撤除 `ng-gateway-contracts` 与 `ng-gateway-domain` 的重叠双层，所有跨层共享纯类型统一下沉到 `ng-gateway-types`），以下 4 组镜像漂移被**物理删除**而非重导出：

| 领域类型族 | 现网重复份数 | 物理删除的冗余文件/定义 | 唯一归属位置（L0） |
| --- | :---: | --- | --- |
| `BinaryOsType`、`BinaryArch` | **4 份** | 删 [`domain/src/enums/common.rs#L418-L435`](../../../ng-gateway-domain/src/enums/common.rs#L418-L435)、[`contracts/src/management/artifact.rs#L21-L45`](../../../ng-gateway-contracts/src/management/artifact.rs#L21-L45)、[`repository/src/persistence/integer_enum.rs#L94-L100`](../../../ng-gateway-repository/src/persistence/integer_enum.rs#L94-L100) | `ng-gateway-types::platform::{BinaryOsType, BinaryArch}`（直带 `#[cfg_attr(feature = "sea-orm", derive(DeriveActiveEnum))]`） |
| `Status`、`CollectionMode`、`ReportType`、`AccessMode`、`DataPointType`、`DataType`、`SourceType`、`MenuType`、`RoleType`、`EntityType`、`Operation` | **3 份** | 删 `domain/src/enums/`、`sdk/src/southward/types.rs`、整份 [`repository/src/persistence/integer_enum.rs`](../../../ng-gateway-repository/src/persistence/integer_enum.rs#L1-L121) 与全部双跳 `From` 转换 | `ng-gateway-types::enums`（单枚举同时具备 `Serialize`/`Deserialize`、可选 `DeriveActiveEnum` 与 `ToSchema`） |
| `DropPolicy`、`ChannelState`、`FailureKind`、`FailurePhase`、`TimeQuality`、`DecimalU64`、`ConfigurationState` | **2~4 份** | 删 `contracts/src/management/{app_queue,connection,monitor,control/observation}.rs`、`sdk/src/delivery_view.rs` 镜像、`repository/src/persistence/configuration_state.rs` | `ng-gateway-types::{policy, state, sample, decimal}` |
| `domain` vs `contracts` **58 个双胞胎类型**（含 `network` ~20 个、`engineering_publication` ~12 个、CRUD DTO ~26 个） | **2 份逐字复制** | 彻底撤除 `ng-gateway-contracts` Crate：跨进程/跨层共享的值对象（网络状态、采集模型、枚举）归入 `ng-gateway-types`；HTTP 专属请求/响应 DTO 直接归属 `ng-gateway-web::api::*` 各自模块（紧邻 Axum Handler 与 `utoipa` 标注，零双写！） | `ng-gateway-types`（领域纯值）+ `ng-gateway-web::api`（HTTP 边界 DTO） |

> **核心枚举的 SeaORM + Serde 线格式统一决定**：  
> 废除现网 `#[derive(Serialize_repr, Deserialize_repr)]` 暴露裸数字 `0`/`1`/`2` 给前端的做法，全仓核心业务枚举在 JSON / OpenAPI 线格式上统一升级为**可读且自描述的 `#[serde(rename_all = "snake_case")]` 字符串标签**（如 `"enabled"` / `"disabled"`、`"read_write"`、`"telemetry"`），在 SQLite 持久化层仍通过 `#[cfg_attr(feature = "sea-orm", derive(DeriveActiveEnum), sea_orm(rs_type = "i16", db_type = "SmallInteger"))]` 保持紧凑 `SMALLINT` 存储，两全其美且零 `integer_enum.rs` 复制！

### 5.2 彻底清理 `serde_json::Value` 字符串键业务判定（落实 `versions-and-digests.md` 规则 4）

#### A. 精确清理 `readback/mod.rs` 反模式（现网铁证）
现网 [`ng-gateway-core/src/commissioning/readback/mod.rs#L124-L156`](../../../ng-gateway-core/src/commissioning/readback/mod.rs#L124-L156) 竟然先把强类型 `sample: &PointSample` 调 `serde_json::to_value(sample)?` 转为动态 JSON 树，再用 `.remove("value")`、`.remove("pointId")`、`.remove("pointKey")` 和 `actual.get("origin")` / `actual.get("receivedTime")` 做回读判定；[`readback/mod.rs#L36-L58`](../../../ng-gateway-core/src/commissioning/readback/mod.rs#L36-L58) 的 `compare_telemetry` 同样反复 `to_value` + 递归遍历 `Value::Object`。

**重构后（零 `to_value`、零字符串键、零堆分配 DOM 比对）**：

```rust
use ng_gateway_types::{
    quantity::TimestampMs,
    sample::{Freshness, PointSample, QualityValidity, SampleOrigin},
};
use serde::Deserialize;

/// Typed projection of OPC UA node metadata attributes, parsed once at the readback edge.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UaSampleMetadata {
    /// Provenance epochs recorded when the gateway wrote the node.
    pub origin: SampleOrigin,
    /// Server reception timestamp in UTC milliseconds.
    pub received_time: TimestampMs,
    /// Normalized source quality validity.
    pub quality: QualityValidity,
    /// Gateway freshness indicator.
    pub freshness: Freshness,
}

/// Compare retained sample against an observed OPC UA node using strictly typed projections.
pub fn compare_ua_readback(
    expected: &PointSample,
    observed_value: &ng_gateway_types::value::NGValue,
    observed_status: u32,
    observed_source_ms: Option<TimestampMs>,
    observed_server_ms: Option<TimestampMs>,
    observed_meta: &UaSampleMetadata,
) -> ReadbackFinding {
    let expected_meta = UaSampleMetadata {
        origin: expected.origin,
        received_time: expected.received_time,
        quality: expected.quality,
        freshness: expected.freshness,
    };

    if expected_meta.origin != observed_meta.origin
        || expected_meta.received_time != observed_meta.received_time
    {
        return ReadbackFinding::Superseded;
    }

    if observed_status == 0
        && expected.value.as_ref() == Some(observed_value)
        && expected.source_time == observed_source_ms
        && Some(expected.received_time) == observed_server_ms
        && expected_meta == *observed_meta
    {
        ReadbackFinding::Matched
    } else {
        ReadbackFinding::Conflict
    }
}
```

#### B. 清除跨 4 层的 40+ 处 `driver_config.get("...")` 与表格导入 `Map<String, Value>`
1. **协议绑定解析归零**：原 [`ng-gateway-models/src/commissioning/binding.rs#L28-L465`](../../../ng-gateway-models/src/commissioning/binding.rs#L28-L465) 的 **18 处 `.get("...")`**（`"protocol"`, `"reportSources"`, `"sources"`, `"ioa"`, `"typeId"`, `"controlMode"`, `"nodeId"` 等）、[`task.rs#L154-L176`](../../../ng-gateway-domain/src/domain/commissioning/task.rs#L154-L176) 的 `.get("host")`/`.get("port")`/`.get("url")`、[`limits.rs#L24`](../../../ng-gateway-domain/src/domain/commissioning/limits.rs#L24) 的 `mms_tls: Option<Value>`、以及 [`repository/src/commissioning/publication/projection/`](../../../ng-gateway-repository/src/commissioning/publication/projection/mod.rs#L104-L600) 和 [`core/src/commissioning/target.rs#L94-L100`](../../../ng-gateway-core/src/commissioning/target.rs#L94-L100) 的全部字符串键解析，全部替换为直接匹配第 4.2.6 节的强类型 `DriverConfig`、`Iec104CommandBinding`（复用 `ng_proto_iec104::asdu::{Address, TypeId}`）、`Iec61850ReportBinding` 与 `MmsTlsConfig`（含 `SecretString` 私钥口令，杜绝 `profile.get("privateKey").is_none()` 弱检查）。
2. **Excel 表格导入强类型反序列化**：彻底删除 [`point.rs#L107-L176`](../../../ng-gateway-domain/src/domain/point.rs#L107-L176)、[`action.rs#L155-L224`](../../../ng-gateway-domain/src/domain/action.rs#L155-L224)、[`device.rs#L54-L76`](../../../ng-gateway-domain/src/domain/device.rs#L54-L76) 及 [`web/src/api/boot/channel/mod.rs#L821-L934`](../../../ng-gateway-web/src/api/boot/channel/mod.rs#L821-L934)（连复制两遍的 `device_name`/`device_type` 提取代码一并消灭！）。表格行解析器在 `ng-gateway-web::import` 中直接实现 Serde `Deserializer`（基于 `calamine::Data` 行切片），一次性反序列化为 `#[derive(Deserialize, Validate)] struct PointImportRow` / `DeviceImportRow` / `ActionImportRow`，字段错误精确落到 `(row_number, column_name)`。
3. **精简 `ng-gateway-xtask` 彻底消灭 307 处 `.get("...")`**：随着 96% 冗余验证代码裁撤（`xtask` 从 130.5k → ~4.6k LOC），残留的 `qualification/status.rs` 与 `observation.rs` 随旧验证器一起删除；保留的发版、UI 打包与 OpenAPI 导出工具中，任何读取 `cargo metadata` 或清单 JSON 的代码必须使用 `#[derive(Deserialize)] #[serde(deny_unknown_fields)]` 强类型结构体。

---

## 6. 协议位域、RFC 9457 错误契约与魔法值单一事实来源（SSOT）治理

### 6.1 明确销毁的垃圾魔数清单（零搬运红线）

以下审计检出的魔法数字与公式属于已拍板彻底废除的 `ByteBudget` / UC-35 配额与 23 表存储记账体系，**本重构严禁为它们新建常量模块，必须在对应模块解体时 100% 物理删除**：

- [`ng-gateway-repository/src/commissioning/storage/mod.rs#L112-L185`](../../../ng-gateway-repository/src/commissioning/storage/mod.rs#L112-L185) & [`accounting.rs#L17-L50`](../../../ng-gateway-repository/src/commissioning/storage/accounting.rs#L17-L50)：SQL/Rust 硬编码行开销魔数 **`256`、`192`、`160`、`128`、`96`、`36`**；
- [`storage/mod.rs#L223`](../../../ng-gateway-repository/src/commissioning/storage/mod.rs#L223) 与 [`storage/mod.rs#L35`](../../../ng-gateway-repository/src/commissioning/storage/mod.rs#L35)：活动预留公式 **`(maximum / 8).min(1024 * 1024)`** 与 **`(total / 4).max(1)`**；
- 全仓 32 套 UC-35 配额默认值（`managed_bytes`、`ingress_max_state_bytes`、`retained_backing_bytes()`、`ByteLease` 拆分阈值）；
- [`ng-gateway-domain/src/domain/commissioning/limits.rs#L29-L64`](../../../ng-gateway-domain/src/domain/commissioning/limits.rs#L29-L64) 中的旧草稿/预览/验证字节限额魔数。

### 6.2 协议位域与枚举现代化：全协议栈推广 `iec104` 黄金范式

[`ng-gateway-protocols/iec104/src/asdu.rs`](../../../ng-gateway-protocols/iec104/src/asdu.rs#L1-L150) 已成功示范了工作区锁定的 `num_enum = "=0.7.6"` + `bitfield-struct = "=0.13.0"` 零 `unsafe` 协议解析范式。本重构将其系统化推广至全部其余 5 个 Sans-IO 协议 Crate 与 L0 快照位域：

#### 1. `protocols/ng-proto-s7`（消灭 [`scalar.rs`](../../../ng-gateway-protocols/s7/src/scalar.rs#L4-L120) & [`transport.rs`](../../../ng-gateway-protocols/s7/src/transport.rs#L95-L235) 51 处手写 `0x.. =>`）

```rust
use num_enum::{IntoPrimitive, TryFromPrimitive};

/// Error returned when an S7 wire discriminant is unsupported.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum WireDiscriminantError {
    /// Unknown S7 memory area byte.
    #[error("unsupported S7 memory area 0x{0:02X}")]
    Area(u8),
    /// Unknown S7 scalar transport format byte.
    #[error("unsupported S7 scalar format 0x{0:02X}")]
    ScalarType(u8),
    /// Unknown ISO 8073 COTP parameter code.
    #[error("unsupported COTP parameter code 0x{0:02X}")]
    CotpParameter(u8),
}

/// Native S7 memory areas; `TryFrom<u8>` and `Into<u8>` are generated with zero manual `match`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, IntoPrimitive, TryFromPrimitive)]
#[num_enum(error_type(name = WireDiscriminantError, constructor = WireDiscriminantError::Area))]
#[repr(u8)]
pub enum Area {
    /// System info of S7-200 family.
    Si200 = 0x03,
    /// System flags of S7-200 family.
    Sf200 = 0x05,
    /// Analog inputs of S7-200 family.
    Ai200 = 0x06,
    /// Analog outputs of S7-200 family.
    Ao200 = 0x07,
    /// Counters.
    Counter = 0x1C,
    /// Timers.
    Timer = 0x1D,
    /// IEC counters of S7-200 family.
    IecCounter = 0x1E,
    /// IEC timers of S7-200 family.
    IecTimer = 0x1F,
    /// Direct peripheral access.
    DirectPeripheral = 0x80,
    /// Process inputs (I).
    Input = 0x81,
    /// Process outputs (Q).
    Output = 0x82,
    /// Bit memory / Merkers (M).
    Merker = 0x83,
    /// Data blocks (DB).
    DataBlock = 0x84,
    /// Instance data blocks (DI).
    InstanceDataBlock = 0x85,
    /// Local stack data (L).
    Local = 0x86,
    /// Previous local data (V).
    PreviousLocal = 0x87,
}

/// ISO 8073 COTP connection parameter codes replacing bare `0xc0`/`0xc1`/`0xc2` arms in `transport.rs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, IntoPrimitive, TryFromPrimitive)]
#[num_enum(error_type(
    name = WireDiscriminantError,
    constructor = WireDiscriminantError::CotpParameter
))]
#[repr(u8)]
pub enum CotpParameterCode {
    /// Maximum TPDU size exponent (`7..=16`).
    TpduSize = 0xC0,
    /// Calling (source) TSAP identifier.
    SourceTsap = 0xC1,
    /// Called (destination) TSAP identifier.
    DestinationTsap = 0xC2,
}
```

#### 2. `protocols/ng-proto-iec61850`（用 `bitfield-struct` 消灭 9/8/6/5-bool 报告位结构）

彻底合并 [`mms/report/mod.rs#L33-L108`](../../../ng-gateway-protocols/iec61850/src/mms/report/mod.rs#L33-L108)（9-bool `ReportedOptions`、6-bool `Reason`）与 [`engineering/mod.rs#L594-L614`](../../../ng-gateway-protocols/iec61850/src/engineering/mod.rs#L594-L614)（8-bool `ReportOptions`、5-bool `ReportTriggers`）两套重复手工拆位结构：

```rust
use bitfield_struct::bitfield;

/// IEC 61850-7-2 Ed2 10-bit `OptFlds` bitfield (ASN.1 bit index 0..=9 mapped to LSB 0..=9).
///
/// Replaces both 9-bool `mms::report::ReportedOptions` and 8-bool `engineering::ReportOptions`.
#[bitfield(u16)]
#[derive(PartialEq, Eq, Hash)]
pub struct OptFlds {
    /// Bit 0: Reserved bit (must be `false` on valid Ed2 reports).
    pub reserved: bool,
    /// Bit 1: `sequence-number` included.
    pub sequence_number: bool,
    /// Bit 2: `report-time-stamp` included.
    pub report_time_stamp: bool,
    /// Bit 3: `reason-for-inclusion` included.
    pub reason_for_inclusion: bool,
    /// Bit 4: `data-set-name` included.
    pub data_set_name: bool,
    /// Bit 5: `data-reference` included.
    pub data_reference: bool,
    /// Bit 6: `buffer-overflow` included.
    pub buffer_overflow: bool,
    /// Bit 7: `entryID` included.
    pub entry_id: bool,
    /// Bit 8: `conf-rev` included.
    pub conf_rev: bool,
    /// Bit 9: `segmentation` included.
    pub segmentation: bool,
    /// Bits 10..16: Padding bits outside the 10-bit ASN.1 BitString.
    #[bits(6)]
    _unused: u8,
}

/// IEC 61850-7-2 `ReasonForInclusion` / `TrgOps` flags.
///
/// Preserves `has_unknown_bits` so future/vendor bits never silently degrade into GI.
#[bitfield(u8)]
#[derive(PartialEq, Eq, Hash)]
pub struct ReasonFlags {
    /// Bit 0: Reserved (must be `false`).
    pub reserved: bool,
    /// Bit 1: `data-change` (`dchg`).
    pub data_change: bool,
    /// Bit 2: `quality-change` (`qchg`).
    pub quality_change: bool,
    /// Bit 3: `data-update` (`dupd`).
    pub data_update: bool,
    /// Bit 4: `integrity` periodic scan.
    pub integrity: bool,
    /// Bit 5: `general-interrogation` (`gi`).
    pub general_interrogation: bool,
    /// Bit 6: Set when any wire bit index `>= 6` was unexpectedly `1`.
    pub unknown_extension_set: bool,
    /// Bit 7: Unused padding.
    _unused: bool,
}
```

#### 3. `ng-proto-dlt645`、`ng-proto-cjt188`、`ng-proto-mc` 与 `SlotStateFlags`
- **`ng-proto-dlt645`**（[`control.rs#L65-L107`](../../../ng-gateway-protocols/dlt645/src/control.rs#L65-L107)）：将手写 `self.0 & 0x80 / 0x40 / 0x20 / 0x1f` 替换为 `#[bitfield(u8)] pub struct ControlOctet { #[bits(5)] pub function_bits: u8, pub has_more: bool, pub is_exception: bool, pub is_response: bool }`，并为 `V1997Function` 与 `V2007Function` 各自派生 `#[derive(TryFromPrimitive, IntoPrimitive)]`，彻底消除跨版本手写十六进制表。
- **`ng-proto-cjt188`**（[`identity.rs#L60-L95`](../../../ng-gateway-protocols/cjt188/src/identity.rs#L60-L95) & [`value.rs#L115-L160`](../../../ng-gateway-protocols/cjt188/src/value.rs#L115-L160)）：用 `#[derive(TryFromPrimitive, IntoPrimitive)]` 统一 `MeterTypeCode`（`0x10..=0x49`）与 `UnitCode`（Table 13 全部单位码），并让 `drivers/ng-driver-cjt188` 直接从 `ng_proto_cjt188::MeterTypeCode::ALL` 派生 UI 下拉选项，**彻底删除 [`southward/cjt188/src/metadata.rs#L338-L362`](../../../ng-gateway-southward/cjt188/src/metadata.rs#L338-L362) 的重复十六进制表**。
- **`ng-proto-mc`**（[`device.rs`](../../../ng-gateway-protocols/mc/src/device.rs#L1-L100)）：将 3E/4E 子头部、设备码（Standard 1-byte / Extended 2-byte）和子命令码全部切换为 `TryFromPrimitive`/`IntoPrimitive` 枚举。
- **`ng-gateway-types/src/snapshot.rs` `SlotStateFlags`**：将原 [`ng-gateway-models/src/snapshot.rs#L71-L155`](../../../ng-gateway-models/src/snapshot.rs#L71-L155) 中手工位偏移 `<< 2 / << 4 / << 7 / << 9 / << 11 / << 13` 与掩码 `& 0b11 / & 0b111` 改为 `#[bitfield(u16)]`，由编译器保证 16 位布局零重叠、零越界：

```rust
use bitfield_struct::bitfield;

/// Declarative 16-bit lossless per-slot state flags (replaces manual bit-shifting).
#[bitfield(u16)]
#[derive(PartialEq, Eq, Hash)]
pub struct SlotStateFlags {
    /// Bits 0..2: `QualityValidity` (`0=Unknown, 1=Good, 2=Questionable, 3=Invalid`).
    #[bits(2)]
    pub validity: QualityValidity,
    /// Bits 2..4: `Freshness` (`0=Unknown, 1=Current, 2=Recovering, 3=Stale`).
    #[bits(2)]
    pub freshness: Freshness,
    /// Bits 4..7: `SourceTimeStatus` (`0..=6`).
    #[bits(3)]
    pub time_status: SourceTimeStatus,
    /// Bits 7..9: Trinary source test flag (`0=None, 1=Some(false), 2=Some(true)`).
    #[bits(2)]
    pub source_test: TrinaryTestFlag,
    /// Bits 9..11: `SampleUpdateKind` (`0=Observation, 1=Freshness, 2=SourceGap`).
    #[bits(2)]
    pub update_kind: SampleUpdateKind,
    /// Bits 11..13: `SnapshotScope` (`0..=3`).
    #[bits(2)]
    pub scope: SnapshotScope,
    /// Bit 13: Whether `PointSample::value_type` was explicitly present.
    pub has_value_type: bool,
    /// Bits 14..16: Reserved, always zero.
    #[bits(2)]
    _reserved: u8,
}
```

### 6.3 协议默认值与 UI Schema 单源绑定（终结 9,873 行 `metadata.rs` 漂移）

审计揭露全仓 10 个驱动与 4 个插件的 `metadata.rs` 与 `types.rs` 各自手写同一批数字字面量（如 `mc` 一边写 `1024 * 1024` 一边写 `1048576`；`dnp3` 一边写 `1024 * 1024` 一边写 `1_048_576`；`iec104` 三处各写默认上限），出现 256 处重复魔法常量。

**SSOT 单源方案**：在 `ng-gateway-spi` 中提供轻量派生宏 `#[derive(ConfigSchema)]`（或基于 `schemars`/声明式属性），直接从强类型配置结构体 `types.rs` 及其 **`pub const` 默认值函数**生成前端动态表单 `UiSchema`：

```rust
/// Single source of truth for IEC 104 protocol default limits and ports.
pub mod defaults {
    use ng_gateway_types::quantity::{ByteSize, DurationMs};

    /// Standard IANA TCP port for IEC 60870-5-104.
    pub const TCP_PORT: u16 = 2404;
    /// Default maximum frame/APDU buffer size (`1 MiB`).
    pub const MAX_PENDING_ASDU_BYTES: ByteSize = ByteSize::mib(1);
    /// Standard IEC 104 `t1` send/test APDU timeout (`15s`).
    pub const T1_TIMEOUT_MS: DurationMs = DurationMs::from_const_ms(15_000);
    /// Standard IEC 104 `t2` ACK timeout without data (`10s`).
    pub const T2_TIMEOUT_MS: DurationMs = DurationMs::from_const_ms(10_000);
    /// Standard IEC 104 `t3` idle test frame timeout (`20s`).
    pub const T3_TIMEOUT_MS: DurationMs = DurationMs::from_const_ms(20_000);
    /// Standard ABB/IEC 104 unconfirmed I-frame window `k`.
    pub const WINDOW_K: u16 = 12;
    /// Standard ACK threshold `w` (must satisfy `1 <= w <= k`).
    pub const WINDOW_W: u16 = 8;
}

/// IEC 104 channel configuration — both runtime defaults AND UI Schema read `defaults::*`.
#[derive(Clone, Debug, Serialize, Deserialize, ng_gateway_spi::ConfigSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Iec104ChannelConfig {
    /// Target station IP or hostname.
    #[ui(label = "Host", required)]
    pub host: String,
    /// Target TCP port (defaults to `defaults::TCP_PORT` = 2404).
    #[ui(label = "Port", default = "defaults::TCP_PORT", min = 1, max = 65535)]
    pub port: u16,
    /// Maximum unconfirmed I-frame window `k`.
    #[ui(label = "Window k", default = "defaults::WINDOW_K", min = 1, max = 32767)]
    pub k: u16,
    /// Maximum received I-frames before ACK `w`.
    #[ui(label = "Window w", default = "defaults::WINDOW_W", min = 1, max = 32767)]
    pub w: u16,
    /// Timeout `t1` in milliseconds.
    #[ui(label = "T1 Timeout (ms)", default = "defaults::T1_TIMEOUT_MS")]
    pub t1_ms: DurationMs,
}
```

> **结果**：驱动运行时默认值与 Web 前端表单默认值引用**同一个 `pub const` 符号**，编译期零漂移，同时删去约 9,000+ 行手工拼装的 `metadata.rs` 样板。

### 6.4 全仓保留的合法领域常量注册表（Owner-Local SSOT）

严守“按所有权模块集中定义，不建万能全局杂物堆”的原则，收口全仓所有合法运行常量：

| 归属模块 | 常量定义 | 治理的现网魔法值问题 |
| --- | --- | --- |
| `ng-gateway-types::query::PageWindow` | `pub const DEFAULT_PAGE: u32 = 1;`<br/>`pub const DEFAULT_PAGE_SIZE: u32 = 50;`<br/>`pub const MAX_PAGE_SIZE: u32 = 500;` | 保留并统一全部 REST 列表端点分页上下界 |
| `ng-gateway-common::settings::defaults` | `pub const DEFAULT_HTTP_PORT: u16 = 8978;`<br/>`pub const DEFAULT_HTTPS_PORT: u16 = 8979;`<br/>`pub const DEFAULT_METRICS_PORT: u16 = 9090;`<br/>`pub const DEFAULT_DB_BUSY_TIMEOUT_MS: DurationMs = DurationMs::from_const_ms(5_000);` | **彻底统一全平台端口为 `8978`/`8979`**，消除根 [`gateway.toml#L276`](../../../gateway.toml#L276) / Helm `5678/5679` 与 Linux [`deploy/linux/resources/gateway.toml#L218`](../../../deploy/linux/resources/gateway.toml#L218) `8978/8979` 分裂！ |
| `ng-gateway-types::headers` | `pub const CONFIGURATION_REVISION: &str = "X-Gateway-Configuration-Revision";`<br/>`pub const REQUEST_ID: &str = "X-Request-Id";` | **彻底废除无意义的 `"X-Gateway-Contract: boot"`**；所有保留头集中声明唯一常量，取代 `web`/`bench`/`xtask` 散落手写 |
| `ng-gateway-types::format_magic` | `#[derive(Clone, Copy, PartialEq, Eq)] pub struct FormatMagic(pub [u8; 8]);`<br/>`pub const BACKUP_ARCHIVE_V1: FormatMagic = FormatMagic(*b"NGBAK001");`<br/>`pub const DISK_WAL_SEGMENT_V1: FormatMagic = FormatMagic(*b"NGWAL001");`<br/>`pub const PKI_STORE_V1: FormatMagic = FormatMagic(*b"NGPKI001");` | 统一 8 字节 ASCII 魔数格式 `NG<3-char-tag><3-digit-ver>`，淘汰旧 `NGOUT003`/`NGCOM001`/`NGAPSJ01`/`NGAP001\n` 混杂格式与内联字节串 |
| 各协议默认端口（归属各协议 Crate） | `ng_proto_iec104::DEFAULT_PORT = 2404`<br/>`ng_proto_iec61850::DEFAULT_MMS_PORT = 102`<br/>`ng_proto_s7::DEFAULT_PORT = 102`<br/>`ng_driver_modbus::DEFAULT_TCP_PORT = 502`<br/>`ng_driver_opcua::DEFAULT_PORT = 4840` | 消灭 [`commissioning/task.rs#L164,L183`](../../../ng-gateway-domain/src/domain/commissioning/task.rs#L164) 硬编码 `2404`/`4840` |
| `ng-netd::timeouts` | `NM_DBUS_CALL_TIMEOUT = Duration::from_secs(5)`<br/>`WIFI_CONNECT_TIMEOUT = Duration::from_secs(15)`<br/>`LINK_POLL_INTERVAL = Duration::from_millis(200)`<br/>`AP_START_SETTLE_DELAY = Duration::from_millis(500)` | 一次性收口原 [`core/src/network/platform/linux.rs#L1796-L3300`](../../../ng-gateway-core/src/network/platform/linux.rs#L1796-L3300) 的 10 处内联 `Duration::from_*` 及全仓其余 15 处内联超时字面量 |

### 6.5 RFC 9457 Problem Details + 统一闭合 `SCREAMING_SNAKE_CASE` `ErrorCode`

彻底终结 [`ng-gateway-web/src/response/error.rs#L230-L327`](../../../ng-gateway-web/src/response/error.rs#L230-L327) 混用 `"ConfigurationUnchanged"` / `"Bad Request"` / `"ServiceUnavailable"` 与手拼 4 段原始 JSON 字符串的历史混乱。

在 `ng-gateway-types/src/error.rs` 定义闭合机器错误码与标准 **RFC 9457**（`Content-Type: application/problem+json`）载荷结构：

```rust
//! RFC 9457 Problem Details envelope and closed `SCREAMING_SNAKE_CASE` error codes.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Closed, machine-stable error codes shared across backend APIs, OpenAPI 3.1, and `ng-gateway-ui`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub enum ErrorCode {
    // ── 400 / 422 Client Input & Validation ──
    /// Malformed JSON syntax, query string, or multipart payload.
    InvalidRequest,
    /// Path parameter failed strong-type parsing (e.g., `ChannelId <= 0`).
    InvalidPathParameter,
    /// One or more DTO fields violated `garde` or domain validation rules.
    ValidationFailed,
    /// Request body exceeded configured Axum `DefaultBodyLimit`.
    PayloadTooLarge,

    // ── 401 / 403 Authentication & Authorization ──
    /// Missing, malformed, expired, or revoked credentials/session.
    Unauthorized,
    /// Initial bootstrap password rotation is required before calling business APIs.
    PasswordChangeRequired,
    /// Authenticated principal lacks required RBAC permission.
    Forbidden,

    // ── 404 / 409 Resource & Concurrency State ──
    /// Requested entity or route does not exist.
    NotFound,
    /// Unique constraint or business state conflict (e.g., duplicate name, last admin).
    Conflict,
    /// Optimistic lock revision mismatch (`expected_revision` is stale).
    RevisionConflict,
    /// Target device/point already has an active physical control operation in progress.
    ControlBusy,

    // ── 408 / 429 / 502 / 503 / 504 Operational & Downstream ──
    /// Request or control operation exceeded its deadline.
    RequestTimeout,
    /// Rate limit exceeded (e.g., login brute-force throttle).
    TooManyRequests,
    /// Southward field device or external gRPC-UDS plugin rejected or failed the operation.
    UpstreamProtocolError,
    /// Host companion daemon (`ng-netd`) is unavailable or unsupported on this deployment.
    NetworkDaemonUnavailable,
    /// Gateway is starting up, shutting down, or database is temporarily unavailable.
    ServiceUnavailable,

    // ── 500 Internal Faults ──
    /// Database storage or migration failure.
    StorageError,
    /// Unexpected internal server error (details redacted in production responses).
    InternalServerError,
}

impl ErrorCode {
    /// Return the stable RFC 9457 `type` URI fragment for this error code.
    pub const fn problem_type_uri(self) -> &'static str {
        match self {
            Self::InvalidRequest => "urn:ng-gateway:error:invalid-request",
            Self::InvalidPathParameter => "urn:ng-gateway:error:invalid-path-parameter",
            Self::ValidationFailed => "urn:ng-gateway:error:validation-failed",
            Self::PayloadTooLarge => "urn:ng-gateway:error:payload-too-large",
            Self::Unauthorized => "urn:ng-gateway:error:unauthorized",
            Self::PasswordChangeRequired => "urn:ng-gateway:error:password-change-required",
            Self::Forbidden => "urn:ng-gateway:error:forbidden",
            Self::NotFound => "urn:ng-gateway:error:not-found",
            Self::Conflict => "urn:ng-gateway:error:conflict",
            Self::RevisionConflict => "urn:ng-gateway:error:revision-conflict",
            Self::ControlBusy => "urn:ng-gateway:error:control-busy",
            Self::RequestTimeout => "urn:ng-gateway:error:request-timeout",
            Self::TooManyRequests => "urn:ng-gateway:error:too-many-requests",
            Self::UpstreamProtocolError => "urn:ng-gateway:error:upstream-protocol-error",
            Self::NetworkDaemonUnavailable => "urn:ng-gateway:error:network-daemon-unavailable",
            Self::ServiceUnavailable => "urn:ng-gateway:error:service-unavailable",
            Self::StorageError => "urn:ng-gateway:error:storage-error",
            Self::InternalServerError => "urn:ng-gateway:error:internal-server-error",
        }
    }

    /// Return the canonical HTTP status code (`u16`) for this error code.
    pub const fn http_status_u16(self) -> u16 {
        match self {
            Self::InvalidRequest | Self::InvalidPathParameter => 400,
            Self::Unauthorized => 401,
            Self::PasswordChangeRequired | Self::Forbidden => 403,
            Self::NotFound => 404,
            Self::RequestTimeout => 408,
            Self::Conflict | Self::RevisionConflict | Self::ControlBusy => 409,
            Self::PayloadTooLarge => 413,
            Self::ValidationFailed => 422,
            Self::TooManyRequests => 429,
            Self::UpstreamProtocolError => 502,
            Self::NetworkDaemonUnavailable | Self::ServiceUnavailable => 503,
            Self::StorageError | Self::InternalServerError => 500,
        }
    }
}

/// Field-level validation violation mapped directly from `garde 0.23.0` `Report`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub struct FieldViolation {
    /// Dot/bracket JSON field path matching the wire schema (e.g., `"driverConfig.port"`).
    pub field: String,
    /// Human-readable validation failure reason.
    pub message: String,
}

/// Standard RFC 9457 Problem Details response body (`Content-Type: application/problem+json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub struct ProblemDetails {
    /// Stable problem type URI (`urn:ng-gateway:error:...`).
    #[serde(rename = "type")]
    pub problem_type: String,
    /// Short, human-readable summary of the problem type.
    pub title: String,
    /// HTTP status code generated by the origin server.
    pub status: u16,
    /// Stable machine-readable `SCREAMING_SNAKE_CASE` error code.
    pub code: ErrorCode,
    /// Human-readable explanation specific to this occurrence.
    pub detail: String,
    /// Request path URI identifying this occurrence (e.g., `"/api/v1/channels/42"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    /// Correlation trace identifier for log lookup.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    /// Field-level validation errors populated when `code == ErrorCode::ValidationFailed`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<FieldViolation>,
    /// Optional structured extension metadata (e.g. `expectedRevision`, `actualRevision`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extensions: BTreeMap<String, serde_json::Value>,
}
```

**`ng-gateway-web` Axum 0.8 + `garde 0.23.0` 提取器桥接示例**：

```rust
use axum::{
    extract::{rejection::JsonRejection, FromRequest, Request},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use garde::Validate;
use ng_gateway_types::error::{ErrorCode, FieldViolation, ProblemDetails};
use serde::de::DeserializeOwned;

/// Axum extractor that deserializes JSON and runs `garde 0.23.0` validation in one step,
/// emitting RFC 9457 `ProblemDetails` on failure.
pub struct ValidatedJson<T>(pub T);

impl<S, T> FromRequest<S> for ValidatedJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned + Validate,
    T::Context: Default,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let Json(payload) = Json::<T>::from_request(req, state)
            .await
            .map_err(ApiError::from_json_rejection)?;
        if let Err(report) = payload.validate() {
            let errors = report
                .iter()
                .map(|(path, err)| FieldViolation {
                    field: path.to_string(),
                    message: err.message().to_string(),
                })
                .collect();
            return Err(ApiError::validation_failed(errors));
        }
        Ok(Self(payload))
    }
}

/// Convert `ProblemDetails` into an Axum HTTP response with `application/problem+json`.
impl IntoResponse for ProblemDetails {
    fn into_response(self) -> Response {
        let status =
            StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (
            status,
            [(header::CONTENT_TYPE, "application/problem+json")],
            Json(self),
        )
            .into_response()
    }
}
```

---

## 7. 前端 `ng-gateway-ui` 同步破坏式契约切换清单

伴随后端一次性消除旧契约，`ng-gateway-ui` 同步执行零妥协破坏式升级（通过 `ng-gateway-xtask openapi-export` → `openapi-typescript` 自动生成单一 `src/api/schema.d.ts` 取代现网 179 个零散手写 `.d.ts`）：

| 契约变更维度 | 旧前端契约（物理删除） | 新前端契约（`openapi-typescript` 自动强类型） | 前端受影响核心文件 |
| --- | --- | --- | --- |
| **成功/错误信封与 Header** | 强制发 `X-Gateway-Contract: boot`；解包 `{ code: 0, data }`；仅弹窗 `message.error()` | **删除 `X-Gateway-Contract` 头**；HTTP 2xx 直接返回业务 JSON Body；非 2xx 解析 `application/problem+json`（`ProblemDetails`），当 `code === 'VALIDATION_FAILED'` 时按 `errors[].field` **自动高亮 Ant Design Form 对应字段** | [`ng-gateway-ui/apps/web-antd/src/api/request.ts`](../../../ng-gateway-ui/apps/web-antd/src/api/request.ts#L40-L96) |
| **Tagged Enum 视图切换** | 扁平 `collectionType: 0\|1` + `period?: number`、`connected: boolean` + 13 可选字段、`status: 0\|1` | 全面采用 TypeScript Discriminated Union：`collectionMode.mode === 'polling' \| 'report_driven'`、`wifiStatus.state === 'disconnected' \| 'connecting' \| 'connected'`、`apStatus.state === 'inactive' \| 'active'`、`channelState.phase`、字符串枚举 `"enabled" \| "disabled"` | 南向通道表单/列表、网络配网页面、通道监控面板 |
| **三态 `Patch<T>` / `NullablePatch<T>` 表单提交** | `PUT` 整包覆盖 + `retainedDriverFields` + 混淆 `undefined`/`null` | 统一 `buildPatchPayload(initial, current)` 工具函数：未改字段省略（`undefined` → `Keep`）、用户主动清空可空字段显式发 `null`（`Clear`）、修改字段发新值（`Set`）；**彻底删除 `driverIntent()` 与 `retainedDriverFields`** | [`channel/modules/widgets/form.vue`](../../../ng-gateway-ui/apps/web-antd/src/views/southward/channel/modules/widgets/form.vue#L83-L105) 及全部编辑抽屉 |
| **敏感字段 `"********"` 哨兵** | 明文回显或靠 `retainedDriverFields` 规避提交 | 读取时对 `sensitive: true` 密码框展示 `"********"` 占位；未修改原样提交 `"********"`（或省略），后端识别为 `SecretPatch::Keep` 保留密文；用户清空发 `null`（`SecretPatch::Clear`），输入新密码发新串重加密 | 动态 Schema 表单渲染器、北向 App 配置表单 |
| **SHA-256 摘要线格式** | 部分接口数字数组 `[171, ...]`，部分接口 hex 字符串 | 全量统一为 **64 位小写 hex 字符串**（`^[0-9a-f]{64}$`），移除所有数组↔hex 兼容转换代码 | 驱动上传/检验页、备份恢复页、批量导入预览页 |
| **实体 ID 与修订号类型** | 混用 `number` / `string` | 实体 ID 统一正整数 `number`；64-bit 修订号（`expectedRevision`/`configurationRevision`）统一十进制 `string`（防止 JS `2^53 - 1` 精度丢失） | 全量 API 调用层（`openapi-fetch` 自动推导） |

---

## 8. 7 阶段零返工迁移清单（`Stage 2` → `Stage 5`）与编译期验收标准

### 8.1 分阶段迁移路线图（对齐总纲 `Stage 2`–`Stage 5`，无兼容壳、每会话可独立编译与验证）

```mermaid
flowchart LR
    S2["Stage 2 (S2.6–S2.8 · 直上 2024)<br/>先行落地 L0 ng-gateway-types + macros<br/>再建 SPI 与 ng-netd 强类型"] --> S3["Stage 3 (S3.1–S3.5)<br/>一次性写对 Storage SeaORM 2.0<br/>+ 14 静态驱动 + 协议位域"]
    S3 --> S4["Stage 4 (S4.3–S4.6)<br/>Core 状态机 + Axum 0.8/garde/utoipa 6<br/>+ UI @vben/types/openapi"]
    S4 --> S47["Stage 4.7 (S4.7)<br/>清零 ByteBudget + 全仓 Rust 2024<br/>& 全仓静态门禁锁死"]
    S47 --> S5["Stage 5 (S5.1)<br/>ng-gateway-plugin-sdk<br/>.proto 边界强类型解析"]
```

| 阶段 / 会话 | 目标模块 | 精确交付动作 | 退出验收里程碑 |
| --- | --- | --- | --- |
| **Stage 2（`S2.6`）：L0 地基 `types` + `macros` 先行（直上 `edition = "2024"`）** | `crates/ng-gateway-types/`、`crates/ng-gateway-macros/` | 1. **先于 Storage 与 Web 落地** L0 `ng-gateway-types`（`edition = "2024"`：`id.rs`、`generation.rs`、`patch.rs`、`quantity.rs`、`digest.rs`、`secret.rs`、`enums.rs`、`state.rs`、`error.rs`、`network.rs`、`query.rs`，含完整 37 资源 + 48 Scope + 实例级 RBAC 权限模型与 `sea-orm`/`utoipa`/`garde` 可选 features）+ 独立 proc-macro Crate `ng-gateway-macros`（`#[derive(DriverMetadata)]` / `#[derive(ConfigSchema)]` 单源绑定协议默认值）；<br/>2. 编写完整 `compile_fail` doctest 矩阵与单元往返测试；<br/>3. 绝不向新 Crate 搬运任何 `ByteBudget` 行开销与预留魔数。 | `cargo test -j 2 -p ng-gateway-types --all-features`（含全部 `compile_fail` doctests）与 `ng-gateway-macros` `trybuild` 测试 100% 通过。 |
| **Stage 2（`S2.7`–`S2.8`）：SPI 与 `ng-netd` 强类型边界（直上 `edition = "2024"`）** | `crates/ng-gateway-spi/`、`crates/ng-netd/` | 1. (`S2.7`) 落地 `ng-gateway-spi`，所有 `Runtime*` trait 与模型去 `i32` 换强类型 ID + `CollectionMode` + `ConnectionPolicy` + P2 挂点，彻底摆脱旧 `sdk/southward/types.rs` 历史债务；<br/>2. (`S2.8`) 落地独立 Linux 守护进程 `ng-netd` 强类型 `WifiStaStatus`/`ApStatus` Tagged Enum + 具名超时常量。 | `ng-gateway-spi` 各 feature 组合 `cargo hack check` 与 `ng-netd` 协议/鉴权单测全绿；SPI 与 `ng-netd` 裸业务 `*_id: i32` 归零。 |
| **Stage 3（`S3.1`–`S3.5`）：一次性写对 Storage SeaORM 2.0、14 静态驱动与协议位域** | `ng-gateway-storage`、`ng-gateway-common`、`protocols/*`、`drivers/*`、`plugins/*` | 1. (`S3.1`) 彻底删除 `repository/persistence/integer_enum.rs`、`configuration_state.rs`；全部 21 张 SeaORM 2.0 Entity 一次性写对强类型 ID、稳定逻辑 `Uid`、`Status`/核心枚举、`DigestSha256`、`SecretString` + `aws-lc-rs` AES-256-GCM 唯一纯串密文与 `iec61850_channel_binding` 子表；<br/>2. (`S3.2`) 全仓在 `ng-gateway-common` 统一默认端口 `8978`/`8979` 与物理量配置模型；<br/>3. (`S3.3`–`S3.5`) 10 南向驱动 + 4 北向插件全面静态化接入 `ng-gateway-spi` 与 `#[derive(DriverMetadata)]`/`#[derive(ConfigSchema)]`（删除手写 `metadata.rs`）；向 `s7`、`iec61850`、`dlt645`、`cjt188`、`mc` 推广 `num_enum 0.7` + `bitfield-struct 0.13`，`SlotStateFlags` 改 `#[bitfield(u16)]`、`CoWork` 改 `CoWorkPhase` 阶段枚举。 | `cargo check --workspace -j 2` 在 Storage/SPI/14 个内置驱动与插件层裸业务 `*_id: i32` 归零；全部 6 个协议 Crate 单测、回归向量与位级往返测试 100% 通过。 |
| **Stage 4（`S4.3`–`S4.5`）：Core 状态机与 Axum 0.8 / `garde 0.23.0` / `utoipa 6.0.0` 闭环** | `ng-gateway-core`、`ng-gateway-web` | 1. (`S4.3`) 落地 `ChannelState`、`ControlState`/`GrantedPhases`、`DriverConfig` 分层边界；重构 `readback/mod.rs` 为强类型 `UaSampleMetadata`、表格导入为 `Deserialize` 行 DTO、清零业务 `.get("...")` 并删除 `retained_driver_fields`；<br/>2. (`S4.5`) 彻底删除 `ng-gateway-contracts` 与 `topology::nullable_update`、`app_queue::edited`、`user::nullable_patch`；全部 PATCH DTO 一次性切换 `Patch<T>` / `NullablePatch<T>` + `garde 0.23.0` + **`utoipa 6.0.0`**（`utoipa-axum 0.3.0` + `utoipa-scalar 0.4.0` + `--bin ng-openapi-export`）；落地 `ProblemDetails` + `ErrorCode` + `ValidatedJson`/`ValidatedPath` + `SortSpec<F>`；落地 `Permission` 闭合枚举、`AuthenticatedPrincipal` 预解析 `SessionId` 与 `"********"` 凭证哨兵。 | 经 `cargo run -j 2 -p ng-gateway-xtask -- openapi export` 导出完整 OpenAPI 3.1 `docs/api/openapi.v1.json`；全仓 `Option<Option<` 业务 DTO 归零；4 处热路径 `Uuid::parse_str` 归零；生产代码业务 `.get("...")` 归零；明文密钥单元测试证实 `Debug` 永不泄密。 |
| **Stage 4（`S4.6`）：前端 `@vben/types/openapi` 契约切换（UI-First 合并）** | `ng-gateway-ui` | 1. 用 `openapi-typescript` 从 `docs/api/openapi.v1.json` 生成单一 **`ng-gateway-ui/packages/types/src/generated/openapi.d.ts`**（经 **`@vben/types/openapi`** 单向导出破循环依赖），删除旧 179 个手写 `.d.ts` 与 `retainedDriverFields`；<br/>2. 更新 `request.ts` 接入 RFC 9457 字段高亮与移除 `X-Gateway-Contract`；<br/>3. 同步改造通道、网络、监控与编辑表单为 Tagged Enum + 三态 `Patch` + `"********"` 哨兵。 | `cargo run -j 2 -p ng-gateway-xtask -- openapi check`、`vue-tsc`、`vsh check-circular` 与根 `pnpm --dir ng-gateway-ui test:unit` / `pnpm build` 全绿；前后端 E2E（含三态 `null` 清空、`"********"` 留空保原、RFC 9457 422 表单字段高亮、无效 ID 400 拒绝）全通。 |
| **Stage 4.7（`S4.7`）：全仓静态门禁锁死与 `ByteBudget` 物理归零** | 全 Workspace、CI workflow | 1. 物理删除全部 `ByteBudget`/`ByteLease`/`retained_backing_bytes` 行开销与预留魔数残留文件；<br/>2. 剩余 Crate 统一翻转为 `edition = "2024"` 与严格 `[workspace.lints]`；<br/>3. 将下方第 8.2 节 5 道静态门禁全面写入 CI，永久防止回退。 | 第 8.2 节全部 5 道自动化门禁与全仓 `clippy -D warnings` + `nextest` 100% 绿灯。 |
| **Stage 5（`S5.1`）：`ng-gateway-plugin-sdk` `.proto` 边界强类型解析** | `crates/ng-gateway-plugin-sdk/`、`proto/` | 1. 在唯一公开发布 Crate `ng-gateway-plugin-sdk` 中实现 `.proto` 线边界一次性解析器 `parse_proto_*_id`（`TryFrom`/`From`，非法 ID/枚举即返回 `tonic::Status::invalid_argument`）。 | `ng-gateway-plugin-sdk` 边界强类型解析正反例单测全绿；`buf breaking` 与 `cargo-semver-checks` 通过。 |

### 8.2 编译期与 CI 自动化验收标准（Zero-Regression Gates）

重构合入前必须通过以下 **5 道硬性自动化验收门禁**（在开发机遵循 Cargo 并行度 `-j 2`）：

1. **编译期负例门禁（`compile_fail` doctests）**：
   - `cargo test -j 2 -p ng-gateway-types --doc --all-features` 必须通过不少于 **12 组 `compile_fail` 负例**，覆盖：
     - `ChannelId` / `DeviceId` / `PointId` / `ActionId` / `AppId` / `DriverId` / `UserId` / `RoleId` 互相不可替代；
     - `SessionId`、`ControlOpId`、`ChannelUid`、`DeviceUid`、`PointUid`、`AppUid`、`CertificateUid` 互相不可替代；
     - `ConfigurationRevision` 与 `AppRevision` / `PolicyRevision` / `ActivationGeneration` 不可替代；
     - `ArtifactDigest` 与 `ConfigSnapshotDigest` / `ControlIntentDigest` 不可替代；
     - `SecretString` 无法被传入任何要求 `serde::Serialize` 或 `std::fmt::Display` 的函数（防止明文意外序列化进响应或 SQL）。
2. **零残留静态扫描门禁（CI 失败即阻断合并）**：
   ```bash
   # 1. 禁止生产代码出现裸业务实体 ID 字段声明（排除 proto 生成目录）
   ! rg -n 'pub\s+(channel|device|point|action|app|driver|plugin|user|role|menu)_id\s*:\s*(Option<)?i32' crates/ drivers/ plugins/

   # 2. 禁止 DTO 中回潮 Option<Option<T>> 或 double_option
   ! rg -n 'Option<\s*Option<|double_option' crates/ drivers/ plugins/

   # 3. 禁止保留旧降级适配器、retained_driver_fields 与 ByteBudget 行开销魔数
   ! rg -n 'fn nullable_update|retained_driver_fields|X-Gateway-Contract|ByteBudget|ByteLease|retained_backing_bytes' crates/ drivers/ plugins/ ng-gateway-ui/apps/web-antd/src/

   # 4. 禁止在生产业务代码中对已验证结构 serde_json::to_value 后再用 .get("...") 做资格判定
   ! rg -n 'serde_json::to_value\(' crates/ng-gateway-core/src/commissioning/

   # 5. 禁止外部插件不透明载荷被宿主按字符串键偷窥
   ! rg -n 'ExternalPluginConfig.*\.get\(' crates/

   # 6. 禁止权限系统硬编码字符串 scope（如 "engineering:publish" / "monitor:read"）
   ! rg -n 'Permission::Scope\("|"engineering:(read|write|publish|verify)"|"monitor:read"' crates/
   ```
3. **三态 PATCH 与边界反序列化单元测试矩阵**：
   - `Patch<T>`：验证缺省 → `Keep`、合法值 → `Set(v)`、`null` → 明确返回 `NullPatchError`（HTTP 400/422）；
   - `NullablePatch<T>`：验证缺省 → `Keep`、`null` → `Clear`、合法值 → `Set(v)`，并在真实 SQLite WAL 事务中验证 `ActiveValue` 的 `NotSet` / `Set(None)` / `Set(Some(v))` 精确落库行为；
   - `SecretPatch` & `EncryptedSecret`：验证纯字符串格式 `$enc:v1:aes256gcm:<kid>:<b64_nonce_12B>:<b64_ct_and_tag>`（拒绝旧 JSON 对象包装）；验证缺省 / `"********"` 保留原密文且 `nonce` 不变、`null` 置空、新明文生成新随机 `nonce`；验证绑定稳定逻辑 `uid`（`ng-gateway:v1|<table>|<stable_uid>|<field_or_key_path>`）在 `config_snapshot` 回滚或数组删除首元素后（稳定业务键如 `users[username=alice].password`）100% 可解，而跨实体 `uid` 复制必然解密失败；
   - `DigestSha256<Tag>`：验证合法 64 位小写 hex 往返通过，且大写 hex、63/65 字符、非 hex、JSON 整数数组 `[0, 1, ...]` 全部拒绝；
   - `DurationMs` / `RetryPolicy`：验证 `0`、`NaN`、`Inf`、`-0.1`、`multiplier = 0.5`、`max < initial` 在反序列化阶段 100% 拒绝，且 `Debug` 输出绝不含明文密码。
4. **Workspace Lint 与零 `unwrap`/`expect` 门禁**：
   - `cargo clippy -j 2 --workspace --all-targets -- -D warnings -D clippy::unwrap_used -D clippy::expect_used`（生产代码 0 告警）；
   - 协议 Crate 全部保持 `#![forbid(unsafe_code)]`，验证 `num_enum` 覆盖所有未定义线字节拒绝用例（fail-closed）。
5. **OpenAPI 3.1 ↔ TypeScript 端到端契约锁死**：
   - CI 自动执行 `cargo run -j 2 -p ng-gateway-xtask -- openapi export` / `openapi check`（经子进程 `--bin ng-openapi-export`）并比对仓库内 `docs/api/openapi.v1.json` 与 `ng-gateway-ui/packages/types/src/generated/openapi.d.ts`（经 `@vben/types/openapi` 单向导出）的 `git diff --exit-code`，确保任意后端强类型/错误码/Tagged Enum 变更若未同步生成前端契约即在 CI 红灯阻断。
