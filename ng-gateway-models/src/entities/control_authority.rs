//! Persistent physical control identity and immutable exclusion evidence.

use crate::domain::control::ControlVerificationState;
use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "control_authority")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub authority_id: String,
    pub label: String,
    pub state: ControlVerificationState,
    pub revision: i64,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}
impl ActiveModelBehavior for ActiveModel {}
