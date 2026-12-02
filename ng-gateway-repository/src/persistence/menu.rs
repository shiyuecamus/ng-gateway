//! Private menu row used by SQLite boot seeding.

use super::integer_enum::{MenuType, Status};
use sea_orm::{
    prelude::DateTimeUtc, ActiveModelBehavior, DeriveEntityModel, DerivePrimaryKey, DeriveRelation,
    EntityTrait, EnumIter, PrimaryKeyTrait,
};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
#[sea_orm(table_name = "menu")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub name: String,
    pub parent_id: i32,
    pub r#type: MenuType,
    pub path: Option<String>,
    pub component: Option<String>,
    pub sort: Option<i32>,
    pub title: Option<String>,
    pub icon: Option<String>,
    pub affix_tab: bool,
    pub keep_alive: bool,
    pub hide_in_menu: bool,
    pub hide_children_in_menu: bool,
    pub status: Status,
    pub created_at: Option<DateTimeUtc>,
    pub updated_at: Option<DateTimeUtc>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
