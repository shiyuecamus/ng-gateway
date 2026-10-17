//! Persistent physical control identity and immutable exclusion evidence.

use crate::domain::control::ControlVerificationState;
use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "control_authority_route_binding")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub device_id: i32,
    pub channel_id: i32,
    pub authority_id: String,
    pub revision: i64,
    pub authority_revision: Option<i64>,
    pub state: ControlVerificationState,
    pub route_snapshot: Json,
    pub configuration_fingerprint: String,
    pub verified_by: Option<String>,
    pub verified_at: Option<DateTimeUtc>,
    pub verification_evidence: Option<Json>,
    pub updated_at: DateTimeUtc,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}
impl ActiveModelBehavior for ActiveModel {}
