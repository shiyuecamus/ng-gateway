//! Private SQLite row for one northward application extension entry.

use sea_orm::{
    ActiveModelBehavior, DeriveEntityModel, DerivePrimaryKey, DeriveRelation, EntityTrait,
    EnumIter, PrimaryKeyTrait,
};
use serde_json::Value;

/// Stored JSON extension value keyed by its owning application and name.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "app_ext")]
pub struct Model {
    /// Primary key
    #[sea_orm(primary_key)]
    pub id: i32,

    /// Owning application ID
    pub app_id: i32,

    /// Extension key (unique per app)
    pub key: String,

    /// Extension value as JSON
    pub value: Value,
}

/// Application deletion owns extension cleanup in the same transaction.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
