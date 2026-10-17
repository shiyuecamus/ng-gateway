//! Persistent physical control identity and immutable exclusion evidence.

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "control_authority_event")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    pub authority_id: String,
    pub device_id: Option<i32>,
    pub kind: String,
    pub principal: String,
    pub reason: String,
    pub snapshot: Json,
    pub evidence: Option<Json>,
    pub recorded_at: DateTimeUtc,
    pub encoded_bytes: i64,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}
impl ActiveModelBehavior for ActiveModel {}
