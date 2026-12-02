//! Private persisted role rows and exact role mutation mappings.

use super::integer_enum::{RoleType, Status};
use ng_gateway_domain::domain::role::{ChangeRoleStatus, NewRole, UpdateRole};
use sea_orm::{
    entity::prelude::{
        ActiveModelBehavior, DateTimeUtc, DeriveEntityModel, DerivePrimaryKey, DeriveRelation,
        EntityTrait, EnumIter, Json, PrimaryKeyTrait,
    },
    ActiveValue::{NotSet, Set},
};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "role")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub name: String,
    pub code: String,
    pub sort: Option<i32>,
    pub r#type: RoleType,
    pub status: Status,
    pub additional_info: Option<Json>,
    pub created_at: Option<DateTimeUtc>,
    pub updated_at: Option<DateTimeUtc>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}

impl From<NewRole> for ActiveModel {
    fn from(role: NewRole) -> Self {
        Self {
            name: Set(role.name),
            code: Set(role.code),
            sort: role.sort.map_or(NotSet, |sort| Set(Some(sort))),
            r#type: Set(role.r#type.into()),
            additional_info: role.additional_info.map_or(NotSet, |info| Set(Some(info))),
            ..Self::default()
        }
    }
}

impl From<UpdateRole> for ActiveModel {
    fn from(role: UpdateRole) -> Self {
        Self {
            id: Set(role.id),
            name: Set(role.name),
            code: Set(role.code),
            sort: role.sort.map_or(NotSet, Set),
            r#type: Set(role.r#type.into()),
            additional_info: role.additional_info.map_or(NotSet, Set),
            ..Self::default()
        }
    }
}

impl From<ChangeRoleStatus> for ActiveModel {
    fn from(role: ChangeRoleStatus) -> Self {
        Self {
            id: Set(role.id),
            status: Set(role.status.into()),
            ..Self::default()
        }
    }
}
