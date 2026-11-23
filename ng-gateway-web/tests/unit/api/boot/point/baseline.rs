//! The original pinned derive and original ORM query, independent of the receiver.
use super::fixture::TestResult;
use ng_gateway_models::{
    domain::{common::PageResult, point::PointPageParams},
    entities::point::{Column as PointColumn, Entity as Point},
    enums::common::{AccessMode, DataPointType, DataType},
};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, EntityTrait,
    FromQueryResult, Order, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, QueryTrait,
    Statement,
};
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Serialize, FromQueryResult)]
#[serde(rename_all = "camelCase")]
pub(super) struct OriginalPointInfo {
    pub(super) id: i32,
    pub(super) device_id: i32,
    pub(super) name: String,
    pub(super) key: String,
    pub(super) r#type: DataPointType,
    pub(super) data_type: DataType,
    pub(super) access_mode: AccessMode,
    pub(super) unit: Option<String>,
    pub(super) min_value: Option<f64>,
    pub(super) max_value: Option<f64>,
    pub(super) transform_data_type: Option<DataType>,
    pub(super) transform_scale: Option<f64>,
    pub(super) transform_offset: Option<f64>,
    pub(super) transform_negate: bool,
    pub(super) driver_config: Value,
}
fn query() -> sea_orm::Select<Point> {
    Point::find().select_only().columns([
        PointColumn::Id,
        PointColumn::DeviceId,
        PointColumn::Name,
        PointColumn::Key,
        PointColumn::Type,
        PointColumn::DataType,
        PointColumn::AccessMode,
        PointColumn::Unit,
        PointColumn::MinValue,
        PointColumn::MaxValue,
        PointColumn::TransformDataType,
        PointColumn::TransformScale,
        PointColumn::TransformOffset,
        PointColumn::TransformNegate,
        PointColumn::DriverConfig,
    ])
}
pub(super) async fn detail(
    db: &DatabaseConnection,
    id: i32,
) -> TestResult<Result<OriginalPointInfo, DbErr>> {
    let row=db.query_one_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,"SELECT id,device_id,name,key,type,data_type,access_mode,unit,min_value,max_value,transform_data_type,transform_scale,transform_offset,transform_negate,driver_config FROM point WHERE id=?",vec![id.into()])).await?.ok_or("original point fixture missing")?;
    Ok(OriginalPointInfo::from_query_result(&row, ""))
}
pub(super) async fn list(db: &DatabaseConnection) -> TestResult<Vec<OriginalPointInfo>> {
    Ok(query()
        .order_by_asc(PointColumn::Id)
        .into_model::<OriginalPointInfo>()
        .all(db)
        .await?)
}
/// Only valid nonzero paging reaches the legacy oracle; named invalid paging is tested separately.
pub(super) async fn page(
    db: &DatabaseConnection,
    params: PointPageParams,
) -> TestResult<PageResult<OriginalPointInfo>> {
    let filtered = query()
        .apply_if(params.name.as_ref(), |q, name| {
            q.filter(PointColumn::Name.like(format!("%{name}%")))
        })
        .apply_if(params.key.as_ref(), |q, key| {
            q.filter(PointColumn::Key.eq(key))
        })
        .apply_if(params.device_id, |q, id| {
            q.filter(PointColumn::DeviceId.eq(id))
        })
        .apply_if(params.r#type, |q, value| {
            q.filter(PointColumn::Type.eq(value))
        })
        .apply_if(params.data_type, |q, value| {
            q.filter(PointColumn::DataType.eq(value))
        })
        .apply_if(params.access_mode, |q, value| {
            q.filter(PointColumn::AccessMode.eq(value))
        });
    let column = match params.sort.sort_by.as_deref() {
        Some("name") => Some(PointColumn::Name),
        Some("id") => Some(PointColumn::Id),
        _ => None,
    };
    let query = if let Some(column) = column {
        let order = params
            .sort
            .sort_order
            .map(|value| value.into_sea_order())
            .unwrap_or(Order::Asc);
        filtered
            .order_by(column, order)
            .order_by_asc(PointColumn::Id)
    } else {
        filtered.order_by_desc(PointColumn::Id)
    };
    let page = params.page.page.ok_or("baseline page absent")?;
    let page_size = params.page.page_size.ok_or("baseline pageSize absent")?;
    if page == 0 || page_size == 0 {
        return Err("invalid paging must not execute the legacy oracle".into());
    }
    let total = query.clone().count(db).await?;
    let records = query
        .into_model::<OriginalPointInfo>()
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
