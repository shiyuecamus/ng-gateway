//! Independently read typed action parameters and query order from SQLite.
use super::fixture::TestResult;
use ng_gateway_contracts::management::{action::ActionPageRequest, query::SortDirection};
use ng_gateway_domain::domain::{
    action::Parameter,
    common::{SortOrder, SortParams},
};
use ng_gateway_test_support::sqlite_rows::{page_observation, statement};
use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, FromJsonQueryResult,
    FromQueryResult, Statement,
};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{json, Value};
#[derive(Debug, Deserialize, Serialize, FromJsonQueryResult)]
pub(super) struct Parameters(pub(super) Vec<Parameter>);

#[derive(Debug, Serialize, FromQueryResult)]
pub(super) struct OriginalActionInfo {
    pub(super) id: i32,
    pub(super) device_id: i32,
    pub(super) name: String,
    pub(super) command: String,
    #[serde(serialize_with = "parameters_wire")]
    pub(super) inputs: Parameters,
    pub(super) target: Value,
}
/// SQLite consumes the installed parameter grammar; responses expose management field names.
fn parameters_wire<S: Serializer>(inputs: &Parameters, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(inputs.0.iter().map(|p| json!({
        "name":p.name,"key":p.key,"data_type":p.data_type,"required":p.required,
        "default_value":p.default_value,"max_value":p.max_value,"min_value":p.min_value,
        "transform_data_type":p.transform_data_type,"transform_scale":p.transform_scale,
        "transform_offset":p.transform_offset,"transform_negate":p.transform_negate,"driver_config":p.driver_config,
    })))
}
pub(super) async fn one(db: &DatabaseConnection) -> TestResult<Result<OriginalActionInfo, DbErr>> {
    let row = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT id,device_id,name,command,inputs,target FROM action",
        ))
        .await?
        .ok_or("original action fixture absent")?;
    Ok(OriginalActionInfo::from_query_result(&row, ""))
}
pub(super) async fn list(db: &DatabaseConnection) -> TestResult<Vec<OriginalActionInfo>> {
    Ok(
        OriginalActionInfo::find_by_statement(statement("SELECT * FROM action ORDER BY id", []))
            .all(db)
            .await?,
    )
}

fn ordering(sort_by: Option<&str>, sort_order: Option<SortOrder>, by_device: bool) -> &'static str {
    match (sort_by, sort_order, by_device) {
        (Some("name"), Some(SortOrder::Desc), _) => "name DESC,id ASC",
        (Some("name"), _, _) => "name ASC,id ASC",
        (Some("id"), Some(SortOrder::Desc), _) => "id DESC",
        (Some("id"), _, _) => "id ASC",
        (_, _, true) => "name ASC,id ASC",
        _ => "id DESC",
    }
}

pub(super) async fn by_device(
    db: &DatabaseConnection,
    id: i32,
    sort: &SortParams,
) -> TestResult<Vec<OriginalActionInfo>> {
    let order = ordering(sort.sort_by.as_deref(), sort.sort_order, true);
    Ok(OriginalActionInfo::find_by_statement(statement(
        &format!("SELECT * FROM action WHERE device_id=? ORDER BY {order}"),
        [id.into()],
    ))
    .all(db)
    .await?)
}

/// Only valid nonzero paging reaches this SQLite comparison.
pub(super) async fn page(db: &DatabaseConnection, params: &ActionPageRequest) -> TestResult<Value> {
    let mut filter = Vec::new();
    if let Some(name) = &params.name {
        filter.push(("name LIKE ?", format!("%{name}%").into()));
    }
    if let Some(command) = &params.command {
        filter.push(("command = ?", command.clone().into()));
    }
    if let Some(id) = params.device_id {
        filter.push(("device_id = ?", id.into()));
    }
    let sort_order = params.sort_order.map(|order| match order {
        SortDirection::Asc => SortOrder::Asc,
        SortDirection::Desc => SortOrder::Desc,
    });
    let ordered = ordering(params.sort_by.as_deref(), sort_order, false);
    let page: u32 = params.page.as_deref().unwrap_or("1").parse()?;
    let page_size: u32 = params.page_size.as_deref().unwrap_or("50").parse()?;
    if page == 0 || page_size == 0 {
        return Err("invalid paging must not run the SQLite comparison".into());
    }
    let (total, rows) =
        page_observation::<OriginalActionInfo, _>(db, "action", filter, ordered, page, page_size)
            .await?;
    let records: Vec<_> = rows
        .into_iter()
        .map(|action| {
            let inputs: Vec<_> = action
                .inputs
                .0
                .into_iter()
                .map(|p| {
                    json!({
                        "name": p.name,
                        "key": p.key,
                        "data_type": p.data_type,
                        "required": p.required,
                        "default_value": p.default_value,
                        "max_value": p.max_value,
                        "min_value": p.min_value,
                        "transform_data_type": p.transform_data_type,
                        "transform_scale": p.transform_scale,
                        "transform_offset": p.transform_offset,
                        "transform_negate": p.transform_negate,
                        "driver_config": p.driver_config,
                    })
                })
                .collect();
            json!({"id": action.id, "device_id": action.device_id, "name": action.name,
                   "command": action.command, "inputs": inputs,"target":action.target})
        })
        .collect();
    Ok(
        json!({"records":records,"total":total.to_string(),"pages":total.div_ceil(u64::from(page_size)),
              "page":page,"page_size":page_size}),
    )
}
