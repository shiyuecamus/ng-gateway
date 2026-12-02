//! Private original derives and original ORM queries, independent of the new readers.
use super::fixture::TestResult;
use chrono::{DateTime, Utc};
use ng_gateway_contracts::management::{role::RolePageRequest, user::UserPageRequest};
use ng_gateway_domain::enums::{common::Status, role::RoleType};
use ng_gateway_test_support::sqlite_rows::SqliteInteger;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, EntityTrait,
    FromQueryResult, Order, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, QueryTrait,
    Statement, Value as SqlValue,
};
use serde::Serialize;
use serde_json::{json, Value};

use original_user::{Column as UserColumn, Entity as User};

/// Preserve the old catalogue query independently of production persistence.
mod original_user {
    use sea_orm::entity::prelude::{
        ActiveModelBehavior, DateTimeUtc, DeriveEntityModel, DerivePrimaryKey, DeriveRelation,
        EntityTrait, EnumIter, Json, PrimaryKeyTrait,
    };
    #[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq)]
    #[sea_orm(table_name = "user")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub username: String,
        pub password: String,
        pub nickname: String,
        pub avatar: Option<String>,
        pub phone: Option<String>,
        pub email: Option<String>,
        pub status: i16,
        pub additional_info: Option<Json>,
        pub created_at: Option<DateTimeUtc>,
        pub updated_at: Option<DateTimeUtc>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

#[derive(Debug, Serialize, FromQueryResult)]
#[serde(rename_all = "camelCase")]
pub(super) struct OriginalUserInfo {
    pub(super) id: i32,
    pub(super) username: String,
    pub(super) nickname: String,
    pub(super) avatar: Option<String>,
    pub(super) phone: Option<String>,
    pub(super) email: Option<String>,
    pub(super) status: SqliteInteger<Status>,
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
    pub(super) r#type: SqliteInteger<RoleType>,
    pub(super) status: SqliteInteger<Status>,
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
const ROLE_ROWS: &str =
    "SELECT id,name,code,sort,type,status,additional_info,created_at,updated_at FROM role";

async fn role_rows(
    db: &DatabaseConnection,
    sql: &str,
    values: Vec<SqlValue>,
) -> Result<Vec<OriginalRoleInfo>, DbErr> {
    db.query_all_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        sql,
        values,
    ))
    .await?
    .iter()
    .map(|row| OriginalRoleInfo::from_query_result(row, ""))
    .collect()
}

pub(super) async fn user_list(db: &DatabaseConnection) -> TestResult<Value> {
    Ok(serde_json::to_value(
        users().into_model::<OriginalUserInfo>().all(db).await?,
    )?)
}
pub(super) async fn role_list(db: &DatabaseConnection) -> TestResult<Value> {
    Ok(serde_json::to_value(
        role_rows(db, ROLE_ROWS, Vec::new()).await?,
    )?)
}
pub(super) async fn user_page(
    db: &DatabaseConnection,
    params: &UserPageRequest,
) -> TestResult<Value> {
    let query = users()
        .apply_if(params.username.as_ref(), |q, v| {
            q.filter(UserColumn::Username.like(format!("%{v}%")))
        })
        .apply_if(params.status, |q, v| q.filter(UserColumn::Status.eq(v)))
        .apply_if(params.email.as_ref(), |q, v| {
            q.filter(UserColumn::Email.like(format!("%{v}%")))
        })
        .apply_if(params.start_time, |q, v| {
            q.filter(UserColumn::CreatedAt.gte(v.naive_utc()))
        })
        .apply_if(params.end_time, |q, v| {
            q.filter(UserColumn::CreatedAt.lte(v.naive_utc()))
        })
        .order_by(UserColumn::CreatedAt, Order::Desc);
    let page: u32 = params.page.as_deref().unwrap_or("1").parse()?;
    let size: u32 = params.page_size.as_deref().unwrap_or("50").parse()?;
    let total = query.clone().count(db).await?;
    let records: Vec<_> = query
        .into_model::<OriginalUserInfo>()
        .paginate(db, u64::from(size))
        .fetch_page(u64::from(page - 1))
        .await?
        .into_iter()
        .map(|user| {
            json!({
                "id": user.id,
                "username": user.username,
                "nickname": user.nickname,
                "avatar": user.avatar,
                "phone": user.phone,
                "email": user.email,
                "status": user.status,
                "additional_info": user.additional_info,
                "created_at": user.created_at,
                "updated_at": user.updated_at,
            })
        })
        .collect();
    Ok(
        json!({"records":records,"total":total.to_string(),"pages":total.div_ceil(u64::from(size)),"page":page,"page_size":size}),
    )
}
pub(super) async fn role_page(
    db: &DatabaseConnection,
    params: &RolePageRequest,
) -> TestResult<Value> {
    let fields: [(&str, Option<SqlValue>); 5] = [
        (
            "name LIKE ?",
            params
                .name
                .as_ref()
                .map(|value| format!("%{value}%").into()),
        ),
        ("status = ?", params.status.map(Into::into)),
        (
            "code LIKE ?",
            params
                .code
                .as_ref()
                .map(|value| format!("%{value}%").into()),
        ),
        (
            "created_at >= ?",
            params.start_time.map(|value| value.naive_utc().into()),
        ),
        (
            "created_at <= ?",
            params.end_time.map(|value| value.naive_utc().into()),
        ),
    ];
    let (clauses, mut values): (Vec<_>, Vec<_>) = fields
        .into_iter()
        .filter_map(|(column, value)| value.map(|value| (column, value)))
        .unzip();
    let condition = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };
    let page: u32 = params.page.as_deref().unwrap_or("1").parse()?;
    let size: u32 = params.page_size.as_deref().unwrap_or("50").parse()?;
    let count = db
        .query_one_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            format!("SELECT COUNT(*) AS total FROM role{condition}"),
            values.clone(),
        ))
        .await?
        .ok_or("baseline role count absent")?;
    let total = u64::try_from(count.try_get::<i64>("", "total")?)?;
    values.push(u64::from(size).into());
    values.push((u64::from(page - 1) * u64::from(size)).into());
    let sql = format!("{ROLE_ROWS}{condition} ORDER BY created_at DESC LIMIT ? OFFSET ?");
    let records: Vec<_> = role_rows(db, &sql, values)
        .await?
        .into_iter()
        .map(|role| {
            json!({
                "id": role.id,
                "name": role.name,
                "code": role.code,
                "sort": role.sort,
                "type": role.r#type,
                "status": role.status,
                "additional_info": role.additional_info,
                "created_at": role.created_at,
                "updated_at": role.updated_at,
            })
        })
        .collect();
    Ok(
        json!({"records":records,"total":total.to_string(),"pages":total.div_ceil(u64::from(size)),"page":page,"page_size":size}),
    )
}
pub(super) async fn assigned(
    db: &DatabaseConnection,
    user: i32,
) -> TestResult<Vec<OriginalRoleInfo>> {
    let sql = format!(
        "{ROLE_ROWS} WHERE status = ? AND id IN (
            SELECT to_id FROM relation WHERE from_id = ? AND from_type = ?
                AND to_type = ? AND type = ?)"
    );
    Ok(role_rows(
        db,
        &sql,
        vec![
            (Status::Enabled as i16).into(),
            user.into(),
            "USER".into(),
            "ROLE".into(),
            "contains".into(),
        ],
    )
    .await?)
}
