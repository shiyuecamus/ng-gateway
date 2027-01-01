//! Point storage and exact logical bound adapters for the installed SQLite format.

use super::integer_enum::{
    AccessMode as StoredAccessMode, DataPointType as StoredDataPointType,
    DataType as StoredDataType,
};
use crate::persistence::device::Entity as DeviceEntity;
use ng_gateway_domain::{
    domain::point::NewPoint,
    enums::common::{AccessMode, DataPointType},
};
use ng_gateway_models::value::{
    data_type::DataType,
    range::{NumericBound, RangeError},
};
use ng_gateway_sdk::{southward::model::PointModel, transform::Transform};
use sea_orm::{
    entity::prelude::{
        ActiveModelBehavior, DeriveEntityModel, DerivePrimaryKey, DeriveRelation, EntityTrait,
        EnumIter, PrimaryKeyTrait, Related, RelationDef, RelationTrait,
    },
    DeriveValueType, IntoActiveValue,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fmt::{Display, Formatter, Result as FmtResult},
    str::FromStr,
};

/// SQLite TEXT avoids REAL affinity. The prefix makes the encoding independent
/// of later edits to the point type. Noncanonical database values fail closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, DeriveValueType, Serialize, Deserialize)]
#[sea_orm(value_type = "String", column_type = "Text")]
#[serde(transparent)]
pub struct StoredBound(NumericBound);

impl Display for StoredBound {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        if let Some(n) = self.0.finite_number() {
            write!(f, "f:{:016x}", n.to_bits())
        } else {
            write!(f, "i:{}", self.0)
        }
    }
}

impl FromStr for StoredBound {
    type Err = RangeError;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let value = if let Some(decimal) = text.strip_prefix("i:") {
            decimal.parse()?
        } else if let Some(bits) = text.strip_prefix("f:").filter(|v| v.len() == 16) {
            let bits = u64::from_str_radix(bits, 16).map_err(|_| RangeError::InvalidBound)?;
            NumericBound::try_from(f64::from_bits(bits))?
        } else {
            return Err(RangeError::InvalidBound);
        };
        let stored = Self(value);
        if stored.to_string() != text {
            return Err(RangeError::InvalidBound);
        }
        Ok(stored)
    }
}

impl From<NumericBound> for StoredBound {
    fn from(value: NumericBound) -> Self {
        Self(value)
    }
}
impl From<StoredBound> for NumericBound {
    fn from(value: StoredBound) -> Self {
        value.0
    }
}

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "point")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    /// Device ID
    pub device_id: i32,
    /// Name
    pub name: String,
    /// Key
    pub key: String,
    /// Type
    pub r#type: StoredDataPointType,
    /// Data Type
    pub data_type: StoredDataType,
    /// Access Mode
    pub access_mode: StoredAccessMode,
    /// Unit
    pub unit: Option<String>,
    /// Min Value
    pub min_value: Option<StoredBound>,
    /// Max Value
    pub max_value: Option<StoredBound>,
    /// Logical data type for transform (optional).
    pub transform_data_type: Option<StoredDataType>,
    /// Transform scale factor (optional).
    pub transform_scale: Option<f64>,
    /// Transform offset (optional).
    pub transform_offset: Option<f64>,
    /// Whether to negate after affine mapping.
    pub transform_negate: bool,
    /// Driver configuration
    pub driver_config: Value,
}

/// Meaning of an installed point for write authority and feedback. Point
/// display names are labels. The device route and external key are identities.
#[derive(Serialize, PartialEq)]
pub(crate) struct Binding<'a> {
    device_id: i32,
    key: &'a str,
    kind: StoredDataPointType,
    data_type: StoredDataType,
    access_mode: StoredAccessMode,
    unit: Option<&'a str>,
    min_value: Option<StoredBound>,
    max_value: Option<StoredBound>,
    transform_data_type: Option<StoredDataType>,
    transform_scale: Option<f64>,
    transform_offset: Option<f64>,
    transform_negate: bool,
    driver_config: &'a Value,
}

impl Model {
    /// The corresponding SQLite invalidation triggers compare these same columns.
    pub(crate) fn binding(&self) -> Binding<'_> {
        Binding {
            device_id: self.device_id,
            key: &self.key,
            kind: self.r#type,
            data_type: self.data_type,
            access_mode: self.access_mode,
            unit: self.unit.as_deref(),
            min_value: self.min_value,
            max_value: self.max_value,
            transform_data_type: self.transform_data_type,
            transform_scale: self.transform_scale,
            transform_offset: self.transform_offset,
            transform_negate: self.transform_negate,
            driver_config: &self.driver_config,
        }
    }
}

impl From<Model> for PointModel {
    fn from(value: Model) -> Self {
        Self {
            id: value.id,
            device_id: value.device_id,
            name: value.name,
            key: value.key,
            r#type: DataPointType::from(value.r#type).into(),
            data_type: DataType::from(value.data_type),
            access_mode: AccessMode::from(value.access_mode).into(),
            unit: value.unit,
            min_value: value.min_value.map(Into::into),
            max_value: value.max_value.map(Into::into),
            transform: Transform {
                transform_data_type: value.transform_data_type.map(DataType::from),
                transform_scale: value.transform_scale,
                transform_offset: value.transform_offset,
                transform_negate: value.transform_negate,
            },
            driver_config: value.driver_config,
        }
    }
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::device::Entity",
        from = "Column::DeviceId",
        to = "super::device::Column::Id"
    )]
    Device,
}

impl Related<DeviceEntity> for Entity {
    fn to() -> RelationDef {
        Relation::Device.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}

impl From<NewPoint> for ActiveModel {
    fn from(input: NewPoint) -> Self {
        Self {
            device_id: input.device_id.into_active_value(),
            name: input.name.into_active_value(),
            key: input.key.into_active_value(),
            r#type: StoredDataPointType::from(input.r#type).into_active_value(),
            data_type: StoredDataType::from(input.data_type).into_active_value(),
            access_mode: StoredAccessMode::from(input.access_mode).into_active_value(),
            unit: input.unit.into_active_value().into(),
            min_value: input
                .min_value
                .map(StoredBound::from)
                .into_active_value()
                .into(),
            max_value: input
                .max_value
                .map(StoredBound::from)
                .into_active_value()
                .into(),
            transform_data_type: input
                .transform_data_type
                .map(StoredDataType::from)
                .into_active_value()
                .into(),
            transform_scale: input.transform_scale.into_active_value().into(),
            transform_offset: input.transform_offset.into_active_value().into(),
            transform_negate: input.transform_negate.into_active_value(),
            driver_config: input.driver_config.into_active_value(),
            ..Self::default()
        }
    }
}
