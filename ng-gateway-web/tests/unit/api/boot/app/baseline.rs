//! Original hand-written AppInfo oracle: policy Value conversion and each immediate `?`.
use super::fixture::TestResult;
use chrono::{DateTime, Utc};
use ng_gateway_models::{
    domain::{app::AppPageParams, common::PageResult},
    entities::{
        app::{Column as AppColumn, Entity as App},
        plugin::{Column as PluginColumn, Entity as Plugin},
    },
    enums::common::Status,
};
use ng_gateway_sdk::{
    northward::model::QueuePolicy, retry::RetryPolicy, supervision::state::ConnectionState,
};
use sea_orm::{
    prelude::Expr, ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr,
    EntityTrait, FromQueryResult, PaginatorTrait, QueryFilter, QueryOrder, QueryResult,
    QuerySelect, QueryTrait, Statement,
};
use serde::{Deserialize, Serialize};
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct OriginalAppInfo {
    /// App id
    pub(super) id: i32,
    /// Plugin id
    pub(super) plugin_id: i32,
    /// Exact plugin type identifier.
    pub(super) plugin_type: String,
    /// App name
    pub(super) name: String,
    /// App description
    pub(super) description: Option<String>,
    /// App config
    pub(super) config: serde_json::Value,
    /// App retry policy
    pub(super) retry_policy: RetryPolicy,
    /// App queue policy
    pub(super) queue_policy: QueuePolicy,
    /// App status
    pub(super) status: Status,
    /// App created at
    pub(super) created_at: DateTime<Utc>,
    /// App updated at
    pub(super) updated_at: DateTime<Utc>,
    /// Persisted desired revision as a lossless decimal string.
    pub(super) desired_revision: String,
    pub(super) applied_revision: Option<String>,
    pub(super) configuration_state: ng_gateway_models::domain::configuration::ConfigurationState,
    pub(super) activation_error: Option<String>,
    pub(super) configuration_updated_at: DateTime<Utc>,
    /// Connection state from runtime manager (optional, not from database)
    #[serde(skip_deserializing, default)]
    pub(super) connection_state: Option<ConnectionState>,
}

impl FromQueryResult for OriginalAppInfo {
    fn from_query_result(row: &QueryResult, pre: &str) -> Result<Self, DbErr> {
        let retry_policy: RetryPolicy = serde_json::from_value(row.try_get(pre, "retry_policy")?)
            .map_err(|error| DbErr::Json(error.to_string()))?;
        let queue_policy: QueuePolicy = serde_json::from_value(row.try_get(pre, "queue_policy")?)
            .map_err(|error| DbErr::Json(error.to_string()))?;
        retry_policy
            .validate()
            .map_err(|error| DbErr::Type(error.to_string()))?;
        queue_policy
            .validate()
            .map_err(|error| DbErr::Type(error.to_string()))?;
        Ok(Self {
            id: row.try_get(pre, "id")?,
            plugin_id: row.try_get(pre, "plugin_id")?,
            plugin_type: row.try_get(pre, "plugin_type")?,
            name: row.try_get(pre, "name")?,
            description: row.try_get(pre, "description")?,
            config: row.try_get(pre, "config")?,
            retry_policy,
            queue_policy,
            status: row.try_get(pre, "status")?,
            created_at: row.try_get(pre, "created_at")?,
            updated_at: row.try_get(pre, "updated_at")?,
            desired_revision: row.try_get(pre, "desired_revision")?,
            applied_revision: row.try_get(pre, "applied_revision")?,
            configuration_state: row.try_get(pre, "configuration_state")?,
            activation_error: row.try_get(pre, "activation_error")?,
            configuration_updated_at: row.try_get(pre, "configuration_updated_at")?,
            connection_state: None,
        })
    }
}

const SELECT:&str="SELECT app.id AS id,app.plugin_id AS plugin_id,plugin.plugin_type AS plugin_type,app.name AS name,app.description AS description,app.config AS config,app.retry_policy AS retry_policy,app.queue_policy AS queue_policy,app.status AS status,app.created_at AS created_at,app.updated_at AS updated_at,CAST(app.desired_revision AS TEXT) AS desired_revision,CAST(app.applied_revision AS TEXT) AS applied_revision,app.configuration_state AS configuration_state,app.activation_error AS activation_error,app.configuration_updated_at AS configuration_updated_at FROM app LEFT JOIN plugin ON app.plugin_id=plugin.id";
pub(super) async fn one(db: &DatabaseConnection) -> TestResult<Result<OriginalAppInfo, DbErr>> {
    let row = db
        .query_one_raw(Statement::from_string(DatabaseBackend::Sqlite, SELECT))
        .await?
        .ok_or("original app fixture absent")?;
    Ok(OriginalAppInfo::from_query_result(&row, ""))
}
fn selected(base: sea_orm::Select<App>) -> sea_orm::Select<App> {
    base.left_join(Plugin)
        .select_only()
        .column_as(AppColumn::Id, "id")
        .column_as(AppColumn::PluginId, "plugin_id")
        .column_as(PluginColumn::PluginType, "plugin_type")
        .column_as(AppColumn::Name, "name")
        .column_as(AppColumn::Description, "description")
        .column_as(AppColumn::Config, "config")
        .column_as(AppColumn::RetryPolicy, "retry_policy")
        .column_as(AppColumn::QueuePolicy, "queue_policy")
        .column_as(AppColumn::Status, "status")
        .column_as(AppColumn::CreatedAt, "created_at")
        .column_as(AppColumn::UpdatedAt, "updated_at")
        .expr_as(
            Expr::cust("CAST(app.desired_revision AS TEXT)"),
            "desired_revision",
        )
        .expr_as(
            Expr::cust("CAST(app.applied_revision AS TEXT)"),
            "applied_revision",
        )
        .column_as(AppColumn::ConfigurationState, "configuration_state")
        .column_as(AppColumn::ActivationError, "activation_error")
        .column_as(
            AppColumn::ConfigurationUpdatedAt,
            "configuration_updated_at",
        )
}
pub(super) async fn list(db: &DatabaseConnection) -> TestResult<Vec<OriginalAppInfo>> {
    Ok(selected(App::find())
        .into_model::<OriginalAppInfo>()
        .all(db)
        .await?)
}
/// Only valid positive paging reaches this exact old count/filter/ORM selection.
pub(super) async fn page(
    db: &DatabaseConnection,
    params: AppPageParams,
) -> TestResult<PageResult<OriginalAppInfo>> {
    let base = App::find()
        .apply_if(params.name.as_ref(), |q, name| {
            q.filter(AppColumn::Name.like(format!("%{name}%")))
        })
        .apply_if(params.plugin_id, |q, id| {
            q.filter(AppColumn::PluginId.eq(id))
        })
        .apply_if(params.status, |q, status| {
            q.filter(AppColumn::Status.eq(status))
        })
        .apply_if(params.time_range.start_time, |q, time| {
            q.filter(AppColumn::CreatedAt.gte(time.naive_utc()))
        })
        .apply_if(params.time_range.end_time, |q, time| {
            q.filter(AppColumn::CreatedAt.lte(time.naive_utc()))
        })
        .order_by_asc(AppColumn::Id);
    let page = params.page.page.ok_or("original page absent")?;
    let page_size = params.page.page_size.ok_or("original pageSize absent")?;
    if page == 0 || page_size == 0 {
        return Err("invalid page cannot run old oracle".into());
    }
    let total = base.clone().count(db).await?;
    let records = selected(base)
        .into_model::<OriginalAppInfo>()
        .paginate(db, u64::from(page_size))
        .fetch_page(u64::from(page - 1))
        .await?;
    Ok(PageResult {
        records,
        total,
        pages: ((total as f64) / (page_size as f64)).ceil() as u32,
        page,
        page_size,
    })
}
