//! Independently read the stored point columns and query order from SQLite.
use super::fixture::TestResult;
use ng_gateway_contracts::management::{point::PointPageRequest, query::SortDirection};
use ng_gateway_domain::enums::common::{AccessMode, DataPointType};
use ng_gateway_models::value::data_type::DataType;
use ng_gateway_test_support::sqlite_rows::{
    page_observation, statement, SqliteBound, SqliteInteger,
};
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, FromQueryResult, Statement,
};
use serde::Serialize;
use serde_json::{json, Value};

#[derive(Debug, Serialize, FromQueryResult)]
pub(super) struct OriginalPointInfo {
    pub(super) id: i32,
    pub(super) device_id: i32,
    pub(super) name: String,
    pub(super) key: String,
    pub(super) r#type: SqliteInteger<DataPointType>,
    pub(super) data_type: SqliteInteger<DataType>,
    pub(super) access_mode: SqliteInteger<AccessMode>,
    pub(super) unit: Option<String>,
    pub(super) min_value: Option<SqliteBound>,
    pub(super) max_value: Option<SqliteBound>,
    pub(super) transform_data_type: Option<SqliteInteger<DataType>>,
    pub(super) transform_scale: Option<f64>,
    pub(super) transform_offset: Option<f64>,
    pub(super) transform_negate: bool,
    pub(super) driver_config: Value,
}
pub(super) async fn detail(
    db: &DatabaseConnection,
    id: i32,
) -> TestResult<Result<OriginalPointInfo, DbErr>> {
    let row=db.query_one_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,"SELECT id,device_id,name,key,type,data_type,access_mode,unit,min_value,max_value,transform_data_type,transform_scale,transform_offset,transform_negate,driver_config FROM point WHERE id=?",vec![id.into()])).await?.ok_or("original point fixture missing")?;
    Ok(OriginalPointInfo::from_query_result(&row, ""))
}
pub(super) async fn list(db: &DatabaseConnection) -> TestResult<Vec<OriginalPointInfo>> {
    Ok(
        OriginalPointInfo::find_by_statement(statement("SELECT * FROM point ORDER BY id", []))
            .all(db)
            .await?,
    )
}

/// Only valid nonzero paging reaches this SQLite comparison.
pub(super) async fn page(db: &DatabaseConnection, params: &PointPageRequest) -> TestResult<Value> {
    let mut filter = Vec::new();
    if let Some(name) = &params.name {
        filter.push(("name LIKE ?", format!("%{name}%").into()));
    }
    if let Some(key) = &params.key {
        filter.push(("key = ?", key.clone().into()));
    }
    if let Some(id) = params.device_id {
        filter.push(("device_id = ?", id.into()));
    }
    if let Some(kind) = params.r#type {
        filter.push(("type = ?", (kind as i16).into()));
    }
    if let Some(data_type) = params.data_type {
        filter.push(("data_type = ?", (data_type as i16).into()));
    }
    if let Some(access_mode) = params.access_mode {
        filter.push(("access_mode = ?", (access_mode as i16).into()));
    }
    let ordered = match (params.sort_by.as_deref(), params.sort_order) {
        (Some("name"), Some(SortDirection::Desc)) => "name DESC,id ASC",
        (Some("name"), _) => "name ASC,id ASC",
        (Some("id"), Some(SortDirection::Desc)) => "id DESC",
        (Some("id"), _) => "id ASC",
        _ => "id DESC",
    };
    let page: u32 = params.page.as_deref().unwrap_or("1").parse()?;
    let page_size: u32 = params.page_size.as_deref().unwrap_or("50").parse()?;
    if page == 0 || page_size == 0 {
        return Err("invalid paging must not execute the SQLite comparison".into());
    }
    let (total, rows) =
        page_observation::<OriginalPointInfo, _>(db, "point", filter, ordered, page, page_size)
            .await?;
    let records: Vec<_> = rows
        .into_iter()
        .map(|row| {
            json!({
                "id": row.id,
                "device_id": row.device_id,
                "name": row.name,
                "key": row.key,
                "type": row.r#type,
                "data_type": row.data_type,
                "access_mode": row.access_mode,
                "unit": row.unit,
                "min_value": row.min_value,
                "max_value": row.max_value,
                "transform_data_type": row.transform_data_type,
                "transform_scale": row.transform_scale,
                "transform_offset": row.transform_offset,
                "transform_negate": row.transform_negate,
                "driver_config": row.driver_config,
            })
        })
        .collect();
    Ok(
        json!({"records":records,"total":total.to_string(),"pages":total.div_ceil(u64::from(page_size)),
              "page":page,"page_size":page_size}),
    )
}
