//! Private original derives and original ORM queries, independent of the new readers.
use super::fixture::TestResult;
use chrono::{DateTime, Utc};
use ng_gateway_models::{
    domain::{role::RolePageParams, user::UserPageParams},
    entities::{
        relation::{Column as RelationColumn, Entity as Relation},
        role::{Column as RoleColumn, Entity as Role},
        user::{Column as UserColumn, Entity as User},
    },
    enums::{
        common::{EntityType, Status},
        relation::RelationType,
        role::RoleType,
    },
};
use sea_orm::{
    sea_query::{Expr, ExprTrait, Query},
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, EntityTrait,
    FromQueryResult, Order, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, QueryTrait,
    Statement,
};
use serde::Serialize;
use serde_json::{json, Value};

#[derive(Debug, Serialize, FromQueryResult)]
#[serde(rename_all = "camelCase")]
pub(super) struct OriginalUserInfo {
    pub(super) id: i32,
    pub(super) username: String,
    pub(super) nickname: String,
    pub(super) avatar: Option<String>,
    pub(super) phone: Option<String>,
    pub(super) email: Option<String>,
    pub(super) status: Status,
    pub(super) additional_info: Option<Value>,
    pub(super) created_at: Option<DateTime<Utc>>,
    pub(super) updated_at: Option<DateTime<Utc>>,
}
#[derive(Debug, Serialize, FromQueryResult)]
#[serde(rename_all = "camelCase")]
pub(super) struct OriginalRoleInfo {
    pub(super) id: i32,
    pub(super) name: String,
    pub(super) code: String,
    pub(super) sort: Option<i32>,
    pub(super) r#type: RoleType,
    pub(super) status: Status,
    pub(super) additional_info: Option<Value>,
    pub(super) created_at: Option<DateTime<Utc>>,
    pub(super) updated_at: Option<DateTime<Utc>>,
}

pub(super) async fn user_detail(
    db: &DatabaseConnection,
    id: i32,
) -> TestResult<Result<OriginalUserInfo, DbErr>> {
    let row=db.query_one_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
        "SELECT id,username,nickname,avatar,phone,email,status,additional_info,created_at,updated_at FROM user WHERE id=?",vec![id.into()]))
        .await?.ok_or("baseline user absent")?;
    Ok(OriginalUserInfo::from_query_result(&row, ""))
}
pub(super) async fn role_detail(
    db: &DatabaseConnection,
    id: i32,
) -> TestResult<Result<OriginalRoleInfo, DbErr>> {
    let row=db.query_one_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
        "SELECT id,name,code,sort,type,status,additional_info,created_at,updated_at FROM role WHERE id=?",vec![id.into()]))
        .await?.ok_or("baseline role absent")?;
    Ok(OriginalRoleInfo::from_query_result(&row, ""))
}
fn users() -> sea_orm::Select<User> {
    User::find().select_only().columns([
        UserColumn::Id,
        UserColumn::Username,
        UserColumn::Nickname,
        UserColumn::Avatar,
        UserColumn::Phone,
        UserColumn::Email,
        UserColumn::Status,
        UserColumn::AdditionalInfo,
        UserColumn::CreatedAt,
        UserColumn::UpdatedAt,
    ])
}
fn roles() -> sea_orm::Select<Role> {
    Role::find().select_only().columns([
        RoleColumn::Id,
        RoleColumn::Name,
        RoleColumn::Code,
        RoleColumn::Sort,
        RoleColumn::Type,
        RoleColumn::Status,
        RoleColumn::AdditionalInfo,
        RoleColumn::CreatedAt,
        RoleColumn::UpdatedAt,
    ])
}
pub(super) async fn user_list(db: &DatabaseConnection) -> TestResult<Value> {
    Ok(serde_json::to_value(
        users().into_model::<OriginalUserInfo>().all(db).await?,
    )?)
}
pub(super) async fn role_list(db: &DatabaseConnection) -> TestResult<Value> {
    Ok(serde_json::to_value(
        roles().into_model::<OriginalRoleInfo>().all(db).await?,
    )?)
}
pub(super) async fn user_page(
    db: &DatabaseConnection,
    params: &UserPageParams,
) -> TestResult<Value> {
    let query = users()
        .apply_if(params.username.as_ref(), |q, v| {
            q.filter(UserColumn::Username.like(format!("%{v}%")))
        })
        .apply_if(params.status, |q, v| q.filter(UserColumn::Status.eq(v)))
        .apply_if(params.email.as_ref(), |q, v| {
            q.filter(UserColumn::Email.like(format!("%{v}%")))
        })
        .apply_if(params.time_range.start_time, |q, v| {
            q.filter(UserColumn::CreatedAt.gte(v.naive_utc()))
        })
        .apply_if(params.time_range.end_time, |q, v| {
            q.filter(UserColumn::CreatedAt.lte(v.naive_utc()))
        })
        .order_by(UserColumn::CreatedAt, Order::Desc);
    let page = params.page.page.ok_or("missing fixture page")?;
    let size = params.page.page_size.ok_or("missing fixture page size")?;
    let total = query.clone().count(db).await?;
    let records = query
        .into_model::<OriginalUserInfo>()
        .paginate(db, u64::from(size))
        .fetch_page(u64::from(page - 1))
        .await?;
    Ok(
        json!({"records":records,"total":total,"pages":((total as f64)/(size as f64)).ceil() as u32,"page":page,"page_size":size}),
    )
}
pub(super) async fn role_page(
    db: &DatabaseConnection,
    params: &RolePageParams,
) -> TestResult<Value> {
    let query = roles()
        .apply_if(params.name.as_ref(), |q, v| {
            q.filter(RoleColumn::Name.like(format!("%{v}%")))
        })
        .apply_if(params.status, |q, v| q.filter(RoleColumn::Status.eq(v)))
        .apply_if(params.code.as_ref(), |q, v| {
            q.filter(RoleColumn::Code.like(format!("%{v}%")))
        })
        .apply_if(params.time_range.start_time, |q, v| {
            q.filter(RoleColumn::CreatedAt.gte(v.naive_utc()))
        })
        .apply_if(params.time_range.end_time, |q, v| {
            q.filter(RoleColumn::CreatedAt.lte(v.naive_utc()))
        })
        .order_by(RoleColumn::CreatedAt, Order::Desc);
    let page = params.page.page.ok_or("missing fixture page")?;
    let size = params.page.page_size.ok_or("missing fixture page size")?;
    let total = query.clone().count(db).await?;
    let records = query
        .into_model::<OriginalRoleInfo>()
        .paginate(db, u64::from(size))
        .fetch_page(u64::from(page - 1))
        .await?;
    Ok(
        json!({"records":records,"total":total,"pages":((total as f64)/(size as f64)).ceil() as u32,"page":page,"page_size":size}),
    )
}
pub(super) async fn assigned(
    db: &DatabaseConnection,
    user: i32,
) -> TestResult<Vec<OriginalRoleInfo>> {
    Ok(roles()
        .filter(RoleColumn::Status.eq(Status::Enabled))
        .filter(
            RoleColumn::Id.in_subquery(
                Query::select()
                    .column(RelationColumn::ToId)
                    .and_where(Expr::column(RelationColumn::FromId).eq(user))
                    .and_where(Expr::column(RelationColumn::FromType).eq(EntityType::User))
                    .and_where(Expr::column(RelationColumn::ToType).eq(EntityType::Role))
                    .and_where(Expr::column(RelationColumn::Type).eq(RelationType::Contains))
                    .from(Relation)
                    .to_owned(),
            ),
        )
        .into_model::<OriginalRoleInfo>()
        .all(db)
        .await?)
}
