//! Independent subscription-row and paging expectations from typed SQLite reads.
use super::fixture::TestResult;
use ng_gateway_contracts::management::app_sub::AppSubPageRequest;
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, FromJsonQueryResult,
    FromQueryResult, Statement,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const SELECT: &str = "SELECT id,app_id,all_devices,device_ids,priority FROM app_sub";

#[derive(Debug, Serialize, Deserialize, FromJsonQueryResult)]
pub(super) struct OriginalIds(Vec<i32>);

#[derive(Debug, Serialize, FromQueryResult)]
#[serde(rename_all = "camelCase")]
pub(super) struct OriginalAppSubInfo {
    pub(super) id: i32,
    pub(super) app_id: i32,
    pub(super) all_devices: bool,
    pub(super) device_ids: Option<OriginalIds>,
    pub(super) priority: i16,
}
pub(super) async fn one(db: &DatabaseConnection) -> TestResult<Result<OriginalAppSubInfo, DbErr>> {
    let row = db
        .query_one_raw(Statement::from_string(DatabaseBackend::Sqlite, SELECT))
        .await?
        .ok_or("original subscription row absent")?;
    Ok(OriginalAppSubInfo::from_query_result(&row, ""))
}
pub(super) async fn list(db: &DatabaseConnection) -> TestResult<Vec<OriginalAppSubInfo>> {
    let rows = db
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            format!("{SELECT} ORDER BY id ASC"),
        ))
        .await?;
    Ok(rows
        .iter()
        .map(|row| OriginalAppSubInfo::from_query_result(row, ""))
        .collect::<Result<_, _>>()?)
}
/// Compare numbered windows against a separate count and an ordered SQLite slice.
pub(super) async fn page(db: &DatabaseConnection, params: &AppSubPageRequest) -> TestResult<Value> {
    let page: u32 = params.page.as_deref().unwrap_or("1").parse()?;
    let page_size: u32 = params.page_size.as_deref().unwrap_or("50").parse()?;
    if page == 0 || page_size == 0 {
        return Err("invalid paging must not run the old oracle".into());
    }
    let (filter, mut values) = match params.app_id {
        Some(id) => (" WHERE app_id=?", vec![id.into()]),
        None => ("", Vec::new()),
    };
    let count = db
        .query_one_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            format!("SELECT count(*) AS total FROM app_sub{filter}"),
            values.clone(),
        ))
        .await?
        .ok_or("SQLite subscription count is absent")?;
    let total = u64::try_from(count.try_get::<i64>("", "total")?)?;
    let offset = i64::try_from(u64::from(page - 1) * u64::from(page_size))?;
    values.extend([i64::from(page_size).into(), offset.into()]);
    let rows = db
        .query_all_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            format!("{SELECT}{filter} ORDER BY id ASC LIMIT ? OFFSET ?"),
            values,
        ))
        .await?;
    let records: Vec<_> = rows
        .into_iter()
        .map(|row| {
            let row = OriginalAppSubInfo::from_query_result(&row, "")?;
            Ok::<_, DbErr>(json!({
                "id": row.id,
                "app_id": row.app_id,
                "all_devices": row.all_devices,
                "device_ids": row.device_ids,
                "priority": row.priority,
            }))
        })
        .collect::<Result<_, _>>()?;
    Ok(
        json!({"records": records, "total": total.to_string(), "pages": total.div_ceil(u64::from(page_size)),
              "page": page, "page_size": page_size}),
    )
}
