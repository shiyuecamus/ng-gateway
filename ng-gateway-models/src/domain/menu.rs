use crate::{
    entities::menu::{ActiveModel, Entity as MenuEntity},
    enums::{common::Status, menu::MenuType},
    initializer::SeedableTrait,
};
use sea_orm::{DeriveIntoActiveModel, IntoActiveModel};
use serde::{Deserialize, Serialize};
use validator::Validate;

#[derive(Clone, Debug, PartialEq, DeriveIntoActiveModel, Validate, Deserialize)]
pub struct NewMenu {
    pub name: String,
    pub parent_id: i32,
    pub r#type: MenuType,
    pub path: String,
    pub component: String,
    pub sort: Option<i32>,
    pub title: String,
    pub icon: Option<String>,
    pub affix_tab: bool,
    pub keep_alive: bool,
    pub hide_in_menu: bool,
    pub hide_children_in_menu: bool,
}

#[derive(Clone, Debug, Default, PartialEq, DeriveIntoActiveModel, Validate, Deserialize)]
pub struct NewMenuWithId {
    pub id: i32,
    pub name: String,
    pub parent_id: i32,
    pub r#type: MenuType,
    pub path: Option<String>,
    pub component: String,
    pub sort: Option<i32>,
    pub title: String,
    pub icon: Option<String>,
    pub affix_tab: bool,
    pub keep_alive: bool,
    pub hide_in_menu: bool,
    pub hide_children_in_menu: bool,
}

impl SeedableTrait for NewMenuWithId {
    type ActiveModel = ActiveModel;
    type Entity = MenuEntity;

    fn get_active_model(&self) -> Result<Self::ActiveModel, sea_orm::DbErr> {
        Ok(self.clone().into_active_model())
    }
}

#[derive(Clone, Debug, PartialEq, DeriveIntoActiveModel, Validate, Deserialize)]
pub struct UpdateMenu {
    pub id: i32,
    pub name: String,
    pub parent_id: i32,
    pub r#type: MenuType,
    pub path: String,
    pub component: String,
    pub sort: Option<Option<i32>>,
    pub title: String,
    pub icon: Option<Option<String>>,
    pub affix_tab: bool,
    pub keep_alive: bool,
    pub hide_in_menu: bool,
    pub hide_children_in_menu: bool,
}

#[derive(Clone, Debug, PartialEq, DeriveIntoActiveModel, Validate, Deserialize)]
pub struct ChangeMenuStatus {
    pub id: i32,
    pub status: Status,
}

/// Menu metadata structure
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MenuMeta {
    /// Sorting order value
    #[serde(rename = "order")]
    pub sort: Option<i32>,
    /// Menu title
    pub title: String,
    /// Whether to keep as a fixed tab
    #[serde(skip_serializing_if = "Option::is_none")]
    pub affix_tab: Option<bool>,
    /// Whether to keep the component alive
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_alive: Option<bool>,
    /// Menu icon
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Whether to skip using the basic layout
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no_basic_layout: Option<bool>,
    /// Whether to hide this item in menu
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hide_in_menu: Option<bool>,
    /// Whether to hide children in menu
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hide_children_in_menu: Option<bool>,
}

/// Complete stored menu projection received before endpoint filtering.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MenuInfo {
    /// Menu ID
    pub id: i32,
    /// Parent menu ID
    pub parent_id: i32,
    /// Menu name
    pub name: String,
    /// Menu type
    pub r#type: MenuType,
    /// Menu path
    pub path: Option<String>,
    /// Component path
    pub component: Option<String>,
    /// Sort value
    pub sort: Option<i32>,
    /// Menu title
    pub title: Option<String>,
    /// Menu icon
    pub icon: Option<String>,
    /// Whether to keep as a fixed tab
    pub affix_tab: bool,
    /// Whether to keep component alive
    pub keep_alive: bool,
    /// Whether to hide in menu
    pub hide_in_menu: bool,
    /// Whether to hide children in menu
    pub hide_children_in_menu: bool,
}
