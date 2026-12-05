//! SQLite rows and typed JSON for northward subscriptions.

use super::app;
use crate::persistence::app::Entity as AppEntity;
use ng_gateway_domain::domain::app_sub::AppSubInfo;
use sea_orm::{entity::prelude::*, FromJsonQueryResult};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(table_name = "app_sub")]
pub struct Model {
    /// Primary key
    #[sea_orm(primary_key)]
    pub id: i32,
    pub app_id: i32,
    pub all_devices: bool,
    pub device_ids: Option<Ids>,
    pub priority: i16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, FromJsonQueryResult)]
pub struct Ids(pub Vec<i32>);

/// Relations for northward subscription
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    /// Belongs to a northward app
    #[sea_orm(
        belongs_to = "app::Entity",
        from = "Column::AppId",
        to = "app::Column::Id"
    )]
    App,
}

impl Related<AppEntity> for Entity {
    fn to() -> RelationDef {
        Relation::App.def()
    }
}

impl Related<Entity> for AppEntity {
    fn to() -> RelationDef {
        Relation::App.def().rev()
    }
}

impl From<Model> for AppSubInfo {
    fn from(row: Model) -> Self {
        Self {
            id: row.id,
            app_id: row.app_id,
            all_devices: row.all_devices,
            device_ids: row.device_ids.map(|ids| ids.0),
            priority: row.priority,
        }
    }
}

impl ActiveModelBehavior for ActiveModel {}
