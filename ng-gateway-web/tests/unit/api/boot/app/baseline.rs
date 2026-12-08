//! Original hand-written AppInfo oracle: policy Value conversion and each immediate `?`.
use super::fixture::TestResult;
use chrono::{DateTime, Utc};
use ng_gateway_domain::{
    domain::{
        app::{AppInfo, AppPageQuery},
        configuration::ConfigurationState,
    },
    enums::common::Status,
};
use ng_gateway_sdk::{
    northward::model::QueuePolicy, retry::RetryPolicy, supervision::state::ConnectionState,
};
use ng_gateway_test_support::sqlite_rows::{configuration_state, integer};
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, FromQueryResult, QueryResult,
    Statement, Value,
};
use serde::{Deserialize, Serialize};
use serde_json::Value as SerdeJsonValue;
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
    pub(super) config: SerdeJsonValue,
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
    pub(super) configuration_state: ConfigurationState,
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
            status: integer(row, pre, "status")?,
            created_at: row.try_get(pre, "created_at")?,
            updated_at: row.try_get(pre, "updated_at")?,
            desired_revision: row.try_get(pre, "desired_revision")?,
            applied_revision: row.try_get(pre, "applied_revision")?,
            configuration_state: configuration_state(row, pre, "configuration_state")?,
            activation_error: row.try_get(pre, "activation_error")?,
            configuration_updated_at: row.try_get(pre, "configuration_updated_at")?,
            connection_state: None,
        })
    }
}

const SELECT: &str = "SELECT app.id AS id,app.plugin_id AS plugin_id,plugin.plugin_type AS plugin_type,app.name AS name,app.description AS description,app.config AS config,app.retry_policy AS retry_policy,app.queue_policy AS queue_policy,app.status AS status,app.created_at AS created_at,app.updated_at AS updated_at,CAST(app.desired_revision AS TEXT) AS desired_revision,CAST(app.applied_revision AS TEXT) AS applied_revision,app.configuration_state AS configuration_state,app.activation_error AS activation_error,app.configuration_updated_at AS configuration_updated_at FROM app LEFT JOIN plugin ON app.plugin_id=plugin.id";
pub(super) async fn one(db: &DatabaseConnection) -> TestResult<Result<OriginalAppInfo, DbErr>> {
    let row = db
        .query_one_raw(Statement::from_string(DatabaseBackend::Sqlite, SELECT))
        .await?
        .ok_or("original app fixture absent")?;
    Ok(OriginalAppInfo::from_query_result(&row, ""))
}
pub(super) async fn list(db: &DatabaseConnection) -> TestResult<Vec<OriginalAppInfo>> {
    let rows = db
        .query_all_raw(Statement::from_string(DatabaseBackend::Sqlite, SELECT))
        .await?;
    Ok(rows
        .iter()
        .map(|row| OriginalAppInfo::from_query_result(row, ""))
        .collect::<Result<_, _>>()?)
}

/// Compare decoded metadata while the fixture retains its independent database projection.
pub(super) fn assert_metadata(actual: &AppInfo, expected: &OriginalAppInfo) -> TestResult {
    assert_eq!(
        (actual.id, actual.plugin_id, actual.status),
        (expected.id, expected.plugin_id, expected.status)
    );
    assert_eq!(
        (&actual.plugin_type, &actual.name, &actual.description),
        (&expected.plugin_type, &expected.name, &expected.description)
    );
    assert_eq!(actual.config, expected.config);
    assert_eq!(
        serde_json::to_value(actual.retry_policy)?,
        serde_json::to_value(expected.retry_policy)?
    );
    assert_eq!(
        serde_json::to_value(actual.queue_policy)?,
        serde_json::to_value(expected.queue_policy)?
    );
    assert_eq!(
        (
            actual.created_at,
            actual.updated_at,
            actual.configuration_updated_at
        ),
        (
            expected.created_at,
            expected.updated_at,
            expected.configuration_updated_at
        )
    );
    assert_eq!(
        (
            &actual.desired_revision,
            &actual.applied_revision,
            &actual.activation_error
        ),
        (
            &expected.desired_revision,
            &expected.applied_revision,
            &expected.activation_error
        )
    );
    assert_eq!(actual.configuration_state, expected.configuration_state);
    Ok(())
}

/// Count and row identities from the previous SeaORM pagination path.
pub(super) struct OriginalAppPage {
    pub(super) records: Vec<OriginalAppInfo>,
    pub(super) total: u64,
    pub(super) pages: u32,
    pub(super) page: u32,
    pub(super) page_size: u32,
}

/// Compare the original count, filter, and ordering independently against SQLite.
pub(super) async fn page(
    db: &DatabaseConnection,
    params: AppPageQuery,
) -> TestResult<OriginalAppPage> {
    let mut filters = Vec::new();
    let mut values: Vec<Value> = Vec::new();
    if let Some(name) = params.name {
        filters.push("app.name LIKE ?");
        values.push(format!("%{name}%").into());
    }
    if let Some(id) = params.plugin_id {
        filters.push("app.plugin_id = ?");
        values.push(id.into());
    }
    if let Some(status) = params.status {
        filters.push("app.status = ?");
        values.push(status.into());
    }
    if let Some(time) = params.start_time {
        filters.push("app.created_at >= ?");
        values.push(time.naive_utc().into());
    }
    if let Some(time) = params.end_time {
        filters.push("app.created_at <= ?");
        values.push(time.naive_utc().into());
    }
    let condition = if filters.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", filters.join(" AND "))
    };
    let page = params.window.page();
    let page_size = params.window.page_size();
    let count = db
        .query_one_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            format!("SELECT COUNT(*) AS total FROM app{condition}"),
            values.clone(),
        ))
        .await?
        .ok_or("original App count missing")?;
    let total = u64::try_from(count.try_get::<i64>("", "total")?)?;
    values.push(page_size.into());
    values.push(params.window.offset().into());
    let rows = db
        .query_all_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            format!("{SELECT}{condition} ORDER BY app.id LIMIT ? OFFSET ?"),
            values,
        ))
        .await?;
    let records = rows
        .iter()
        .map(|row| OriginalAppInfo::from_query_result(row, ""))
        .collect::<Result<_, _>>()?;
    Ok(OriginalAppPage {
        records,
        total,
        pages: ((total as f64) / (page_size as f64)).ceil() as u32,
        page,
        page_size,
    })
}
