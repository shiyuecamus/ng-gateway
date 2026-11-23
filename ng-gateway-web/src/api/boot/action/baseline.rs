//! Original partial-model macro and typed Parameters: no Value normalization.
use super::fixture::TestResult;
use ng_gateway_models::{
    domain::{
        action::ActionPageParams,
        common::{PageResult, SortParams},
    },
    entities::action::{Column as ActionColumn, Entity as Action, Parameters},
};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, EntityTrait,
    FromQueryResult, Order, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, QueryTrait,
    Statement,
};
use serde::Serialize;
#[derive(Debug, Serialize, FromQueryResult)]
#[serde(rename_all = "camelCase")]
pub(super) struct OriginalActionInfo {
    pub(super) id: i32,
    pub(super) device_id: i32,
    pub(super) name: String,
    pub(super) command: String,
    pub(super) inputs: Parameters,
}
fn query() -> sea_orm::Select<Action> {
    Action::find().select_only().columns([
        ActionColumn::Id,
        ActionColumn::DeviceId,
        ActionColumn::Name,
        ActionColumn::Command,
        ActionColumn::Inputs,
    ])
}
pub(super) async fn one(db: &DatabaseConnection) -> TestResult<Result<OriginalActionInfo, DbErr>> {
    let row = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT id,device_id,name,command,inputs FROM action",
        ))
        .await?
        .ok_or("original action fixture absent")?;
    Ok(OriginalActionInfo::from_query_result(&row, ""))
}
pub(super) async fn list(db: &DatabaseConnection) -> TestResult<Vec<OriginalActionInfo>> {
    Ok(query()
        .order_by_asc(ActionColumn::Id)
        .into_model::<OriginalActionInfo>()
        .all(db)
        .await?)
}
fn sorted(
    base: sea_orm::Select<Action>,
    sort: &SortParams,
    by_device: bool,
) -> sea_orm::Select<Action> {
    let column = match sort.sort_by.as_deref() {
        Some("name") => Some(ActionColumn::Name),
        Some("id") => Some(ActionColumn::Id),
        _ => None,
    };
    if let Some(column) = column {
        base.order_by(
            column,
            sort.sort_order
                .map(|value| value.into_sea_order())
                .unwrap_or(Order::Asc),
        )
        .order_by_asc(ActionColumn::Id)
    } else if by_device {
        base.order_by_asc(ActionColumn::Name)
            .order_by_asc(ActionColumn::Id)
    } else {
        base.order_by_desc(ActionColumn::Id)
    }
}
pub(super) async fn by_device(
    db: &DatabaseConnection,
    id: i32,
    sort: &SortParams,
) -> TestResult<Vec<OriginalActionInfo>> {
    Ok(
        sorted(query().filter(ActionColumn::DeviceId.eq(id)), sort, true)
            .into_model::<OriginalActionInfo>()
            .all(db)
            .await?,
    )
}
/// The legacy pager is only used for valid positive fixture windows.
pub(super) async fn page(
    db: &DatabaseConnection,
    params: ActionPageParams,
) -> TestResult<PageResult<OriginalActionInfo>> {
    let base = query()
        .apply_if(params.name.as_ref(), |q, name| {
            q.filter(ActionColumn::Name.like(format!("%{name}%")))
        })
        .apply_if(params.command.as_ref(), |q, command| {
            q.filter(ActionColumn::Command.eq(command))
        })
        .apply_if(params.device_id, |q, id| {
            q.filter(ActionColumn::DeviceId.eq(id))
        });
    let query = sorted(base, &params.sort, false);
    let page = params.page.page.ok_or("page missing in baseline")?;
    let page_size = params
        .page
        .page_size
        .ok_or("pageSize missing in baseline")?;
    if page == 0 || page_size == 0 {
        return Err("invalid paging must not run original oracle".into());
    }
    let total = query.clone().count(db).await?;
    let records = query
        .into_model::<OriginalActionInfo>()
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
