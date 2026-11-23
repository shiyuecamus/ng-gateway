//! Original typed Ids derive and ORM selection, never an intermediate Value decoder.
use super::fixture::TestResult;
use ng_gateway_models::{
    domain::{app_sub::AppSubPageParams, common::PageResult},
    entities::app_sub::{Column as AppSubColumn, Entity as AppSub, Ids as AppSubIds},
};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, EntityTrait,
    FromQueryResult, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, QueryTrait, Statement,
};
use serde::Serialize;
#[derive(Debug, Serialize, FromQueryResult)]
#[serde(rename_all = "camelCase")]
pub(super) struct OriginalAppSubInfo {
    pub(super) id: i32,
    pub(super) app_id: i32,
    pub(super) all_devices: bool,
    pub(super) device_ids: Option<AppSubIds>,
    pub(super) priority: i16,
}
fn query() -> sea_orm::Select<AppSub> {
    AppSub::find().select_only().columns([
        AppSubColumn::Id,
        AppSubColumn::AppId,
        AppSubColumn::AllDevices,
        AppSubColumn::DeviceIds,
        AppSubColumn::Priority,
    ])
}
pub(super) async fn one(db: &DatabaseConnection) -> TestResult<Result<OriginalAppSubInfo, DbErr>> {
    let row = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT id,app_id,all_devices,device_ids,priority FROM app_sub",
        ))
        .await?
        .ok_or("original subscription row absent")?;
    Ok(OriginalAppSubInfo::from_query_result(&row, ""))
}
pub(super) async fn list(db: &DatabaseConnection) -> TestResult<Vec<OriginalAppSubInfo>> {
    Ok(query()
        .order_by_asc(AppSubColumn::Id)
        .into_model::<OriginalAppSubInfo>()
        .all(db)
        .await?)
}
/// The old pager is invoked only for valid positive finite fixture windows.
pub(super) async fn page(
    db: &DatabaseConnection,
    params: AppSubPageParams,
) -> TestResult<PageResult<OriginalAppSubInfo>> {
    let query = query()
        .apply_if(params.app_id, |q, id| q.filter(AppSubColumn::AppId.eq(id)))
        .order_by_asc(AppSubColumn::Id);
    let page = params.page.page.ok_or("original page absent")?;
    let page_size = params.page.page_size.ok_or("original pageSize absent")?;
    if page == 0 || page_size == 0 {
        return Err("invalid paging must not run the old oracle".into());
    }
    let total = query.clone().count(db).await?;
    let records = query
        .into_model::<OriginalAppSubInfo>()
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
