//! Original 13-field derive and concrete old builder, restricted to small safe fixtures.
//! No duplicate/cycle test ever calls this recursive baseline.
use self::original_row::{Column as MenuColumn, Entity as Menu};
use super::fixture::TestResult;
use ng_gateway_domain::enums::{common::Status, menu::MenuType};
use ng_gateway_test_support::sqlite_rows::SqliteInteger;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, EntityTrait,
    FromQueryResult, QueryFilter, QueryOrder, QuerySelect, Statement,
};
use serde::Serialize;
use std::collections::{HashMap, HashSet};

/// The original SeaORM row is local to the independent comparison query.
mod original_row {
    use sea_orm::{
        prelude::DateTimeUtc, ActiveModelBehavior, DeriveEntityModel, DerivePrimaryKey,
        DeriveRelation, EntityTrait, EnumIter, PrimaryKeyTrait,
    };

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
    #[sea_orm(table_name = "menu")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub name: String,
        pub parent_id: i32,
        pub r#type: i16,
        pub path: Option<String>,
        pub component: Option<String>,
        pub sort: Option<i32>,
        pub title: Option<String>,
        pub icon: Option<String>,
        pub affix_tab: bool,
        pub keep_alive: bool,
        pub hide_in_menu: bool,
        pub hide_children_in_menu: bool,
        pub status: i16,
        pub created_at: Option<DateTimeUtc>,
        pub updated_at: Option<DateTimeUtc>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

#[derive(Debug, Clone, Serialize, FromQueryResult)]
#[serde(rename_all = "camelCase")]
pub(super) struct OriginalMenuInfo {
    pub(super) id: i32,
    pub(super) parent_id: i32,
    pub(super) name: String,
    pub(super) r#type: SqliteInteger<MenuType>,
    pub(super) path: Option<String>,
    pub(super) component: Option<String>,
    pub(super) sort: Option<i32>,
    pub(super) title: Option<String>,
    pub(super) icon: Option<String>,
    pub(super) affix_tab: bool,
    pub(super) keep_alive: bool,
    pub(super) hide_in_menu: bool,
    pub(super) hide_children_in_menu: bool,
}
fn query() -> sea_orm::Select<Menu> {
    Menu::find().select_only().columns([
        MenuColumn::Id,
        MenuColumn::ParentId,
        MenuColumn::Name,
        MenuColumn::Type,
        MenuColumn::Path,
        MenuColumn::Component,
        MenuColumn::Sort,
        MenuColumn::Title,
        MenuColumn::Icon,
        MenuColumn::AffixTab,
        MenuColumn::KeepAlive,
        MenuColumn::HideInMenu,
        MenuColumn::HideChildrenInMenu,
    ])
}
pub(super) async fn all(db: &DatabaseConnection) -> TestResult<Vec<OriginalMenuInfo>> {
    Ok(query()
        .filter(MenuColumn::Status.eq(Status::Enabled as i16))
        .order_by_asc(MenuColumn::Sort)
        .into_model::<OriginalMenuInfo>()
        .all(db)
        .await?)
}
pub(super) async fn row(
    db: &DatabaseConnection,
    id: i32,
) -> TestResult<Result<OriginalMenuInfo, DbErr>> {
    let row=db.query_one_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,"SELECT id,parent_id,name,type,path,component,sort,title,icon,affix_tab,keep_alive,hide_in_menu,hide_children_in_menu FROM menu WHERE id=?",vec![id.into()])).await?.ok_or("baseline menu missing")?;
    Ok(OriginalMenuInfo::from_query_result(&row, ""))
}
pub(super) async fn assigned(
    db: &DatabaseConnection,
    role_id: i32,
) -> TestResult<Vec<OriginalMenuInfo>> {
    let rows=db.query_all_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,"SELECT id,parent_id,name,type,path,component,sort,title,icon,affix_tab,keep_alive,hide_in_menu,hide_children_in_menu FROM menu WHERE id IN (SELECT to_id FROM relation WHERE from_id IN (?) AND from_type='ROLE' AND to_type='MENU' AND type='contains') AND status=?",vec![role_id.into(),0_i16.into()])).await?;
    rows.iter()
        .map(|row| OriginalMenuInfo::from_query_result(row, "").map_err(Into::into))
        .collect()
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct OldMeta {
    #[serde(rename = "order")]
    sort: Option<i32>,
    title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    affix_tab: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    keep_alive: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    icon: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    no_basic_layout: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hide_in_menu: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hide_children_in_menu: Option<bool>,
}
#[derive(Clone, Serialize)]
pub(super) struct OldTree {
    id: i32,
    parent_id: i32,
    name: String,
    path: String,
    component: Option<String>,
    meta: OldMeta,
    children: Vec<OldTree>,
    has_children: bool,
}
impl From<OriginalMenuInfo> for OldTree {
    fn from(info: OriginalMenuInfo) -> Self {
        Self {
            id: info.id,
            parent_id: info.parent_id,
            name: info.name,
            path: info.path.clone().unwrap_or_default(),
            component: info.component.clone(),
            meta: OldMeta {
                sort: info.sort,
                title: info.title.clone().unwrap_or_default(),
                affix_tab: info.affix_tab.then_some(true),
                keep_alive: info.keep_alive.then_some(true),
                icon: info.icon.clone(),
                no_basic_layout: None,
                hide_in_menu: info.hide_in_menu.then_some(true),
                hide_children_in_menu: info.hide_children_in_menu.then_some(true),
            },
            children: Vec::new(),
            has_children: false,
        }
    }
}
pub(super) fn tree(mut rows: Vec<OriginalMenuInfo>, filter_all: bool) -> TestResult<Vec<OldTree>> {
    if rows.len() > 32 {
        return Err("legacy oracle is restricted to safe small fixtures".into());
    }
    if filter_all {
        rows.retain(|row| {
            row.path
                .as_ref()
                .is_some_and(|path| !path.contains("tenant-package"))
        });
    }
    let mut nodes = HashMap::new();
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    for row in rows {
        let node: OldTree = row.into();
        let id = node.id;
        let parent = node.parent_id;
        if id == 0 || nodes.insert(id, node).is_some() {
            return Err("unsafe duplicate/root fixture sent to legacy oracle".into());
        }
        children.entry(parent).or_default().push(id);
    }
    for ids in children.values_mut() {
        ids.sort_by_key(|id| {
            nodes
                .get(id)
                .expect("legacy fixture child id is present")
                .meta
                .sort
                .unwrap_or(0)
        });
    }
    fn subtree(
        id: i32,
        nodes: &HashMap<i32, OldTree>,
        children: &HashMap<i32, Vec<i32>>,
        active: &mut HashSet<i32>,
    ) -> TestResult<OldTree> {
        if !active.insert(id) {
            return Err("cycle fixture must never execute the old recursive oracle".into());
        }
        let mut node = nodes
            .get(&id)
            .ok_or("legacy fixture missing child")?
            .clone();
        if let Some(ids) = children.get(&id) {
            for child in ids {
                node.children
                    .push(subtree(*child, nodes, children, active)?);
            }
            node.has_children = !ids.is_empty();
        }
        active.remove(&id);
        Ok(node)
    }
    let mut result = Vec::new();
    if let Some(ids) = children.get(&0) {
        for id in ids {
            result.push(subtree(*id, &nodes, &children, &mut HashSet::new())?);
        }
    }
    Ok(result)
}
