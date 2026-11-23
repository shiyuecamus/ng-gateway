//! Hand-written AppInfo receiving, preserving policy-first and immediate-NULL order.
use super::policy;
use crate::ingress::{
    decode::{Failure, Scope},
    input_error,
};
use ng_gateway_error::{web::WebError, WebResult};
use ng_gateway_models::json_bound::value_bound_from_slice;
use ng_gateway_models::{
    domain::{app::AppInfo, common::PageResult},
    web::{input::RequestInput, WebResponse},
    NorthwardManager,
};
use ng_gateway_repository::app::read::{AppJson, AppSnapshot, ReadError};
use ng_gateway_runtime::admission::ByteBudget;
use serde_json::Value;
use std::io;

/// Preserve original storage categories while separating receiving and paging failures.
pub(in crate::api::boot) fn failure(error: ReadError) -> WebError {
    match error {
        ReadError::Storage(error) => error.into(),
        ReadError::Capacity => WebError::TooManyRequests,
        ReadError::InvalidPage => WebError::BadRequest(error.to_string()),
    }
}
/// Map only real backing refusal to the existing capacity response.
fn capacity(_: Failure) -> WebError {
    WebError::TooManyRequests
}
/// Copy borrowed native text only after its actual backing is admitted.
fn text(scope: &mut Scope, value: &str) -> WebResult<String> {
    scope.string::<Failure>(value).map_err(capacity)
}
/// Admit native Value grammar without changing duplicate-key or struct-array behavior.
fn json(
    scope: &mut Scope,
    original: &ByteBudget,
    bytes: &[u8],
    column: AppJson,
) -> WebResult<Value> {
    let work = bytes
        .len()
        .checked_mul(10)
        .and_then(|n| n.checked_add(4096))
        .ok_or(WebError::TooManyRequests)?;
    let _working = original.reserve(work).ok_or(WebError::TooManyRequests)?;
    let bound = value_bound_from_slice(bytes, 0).map_err(|error| column.decode_error(error))?;
    scope.reserve::<Failure>(bound.peak).map_err(capacity)?;
    let value = serde_json::from_slice(bytes).map_err(|error| column.decode_error(error))?;
    scope
        .release::<Failure>(bound.peak - bound.retained)
        .map_err(capacity)?;
    Ok(value)
}
/// Decode every persisted row before any runtime lookup can run.
fn records(
    snapshot: &AppSnapshot,
    input: &RequestInput<()>,
) -> WebResult<RequestInput<Vec<AppInfo>>> {
    let original = input.origin().allocation_budget();
    let mut domain_error = None;
    let result = input.derive(|| {
        let mut scope = Scope::new(original);
        let decoded = (|| -> WebResult<Vec<AppInfo>> {
            let mut records = Vec::new();
            for row in snapshot.rows() {
                // Queue parsing precedes retry validation, but retry typed errors
                // precede even the queue column's SQL/JSON decoding attempt.
                let retry_policy = {
                    let bytes = row.retry_json().map_err(failure)?;
                    let mut temporary = Scope::new(original);
                    let value = json(&mut temporary, original, bytes, AppJson::RetryPolicy)?;
                    policy::retry(value, bytes.len(), input.storage_credit())?
                };
                let queue_policy = {
                    let bytes = row.queue_json().map_err(failure)?;
                    let mut temporary = Scope::new(original);
                    let value = json(&mut temporary, original, bytes, AppJson::QueuePolicy)?;
                    policy::queue(value, bytes.len(), input.storage_credit())?
                };
                policy::validate(&retry_policy, &queue_policy, input.storage_credit())?;
                let head = row.head().map_err(failure)?;
                let plugin_type = text(&mut scope, head.plugin_type)?;
                let name = text(&mut scope, head.name)?;
                let description = head
                    .description
                    .map(|value| text(&mut scope, value))
                    .transpose()?;
                let config = json(
                    &mut scope,
                    original,
                    row.config_json().map_err(failure)?,
                    AppJson::Config,
                )?;
                let tail = row.tail().map_err(failure)?;
                let value = AppInfo {
                    id: head.id,
                    plugin_id: head.plugin_id,
                    plugin_type,
                    name,
                    description,
                    config,
                    retry_policy,
                    queue_policy,
                    status: tail.status,
                    created_at: tail.created_at,
                    updated_at: tail.updated_at,
                    desired_revision: text(&mut scope, tail.desired_revision)?,
                    applied_revision: tail
                        .applied_revision
                        .map(|value| text(&mut scope, value))
                        .transpose()?,
                    configuration_state: tail.configuration_state,
                    activation_error: tail
                        .activation_error
                        .map(|value| text(&mut scope, value))
                        .transpose()?,
                    configuration_updated_at: tail.configuration_updated_at,
                    connection_state: None,
                };
                scope.push(&mut records, value).map_err(capacity)?;
            }
            Ok(records)
        })();
        match decoded {
            Ok(value) => Ok((value, scope.into_credit())),
            Err(error) => {
                domain_error = Some(error);
                Err(io::ErrorKind::InvalidData.into())
            }
        }
    });
    result.map_err(|error| domain_error.unwrap_or_else(|| input_error(error)))
}
/// Retain complete DB rows or original errors without runtime enrichment.
pub(in crate::api::boot) fn receive_records(
    snapshot: AppSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<Vec<AppInfo>>> {
    match records(&snapshot, &input) {
        Ok(rows) => rows.map(Ok),
        Err(error) => input.map(|()| Err(error)),
    }
}
/// Preserve the complete DB validation for certificate/export metadata consumers.
pub(in crate::api::boot) fn receive_metadata(
    snapshot: AppSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<AppInfo>> {
    receive_records(snapshot, input).map(|result| {
        let mut rows = result?;
        if rows.len() != 1 {
            return Err(WebError::InternalError(
                "app detail snapshot is not singular".into(),
            ));
        }
        rows.pop()
            .ok_or_else(|| WebError::InternalError("app detail snapshot lost its row".into()))
    })
}
/// Keep original runtime values and Arc aliases; absent runtime remains None.
fn enrich(apps: &mut [AppInfo], manager: &dyn NorthwardManager) {
    for app in apps {
        app.connection_state = manager
            .get_app_connection_state(app.id)
            .map(|state| state.as_ref().clone());
    }
}
/// Publish list data after every persisted row succeeds, without adding an ORDER BY.
pub(super) fn receive_list(
    snapshot: AppSnapshot,
    input: RequestInput<()>,
    manager: &dyn NorthwardManager,
) -> RequestInput<WebResult<WebResponse<Vec<AppInfo>>>> {
    receive_records(snapshot, input).map(|result| {
        let mut rows = result?;
        enrich(&mut rows, manager);
        Ok(WebResponse::ok(rows))
    })
}
/// Preserve singular detail lookup and its one runtime enrichment call.
pub(super) fn receive_detail(
    snapshot: AppSnapshot,
    input: RequestInput<()>,
    manager: &dyn NorthwardManager,
) -> RequestInput<WebResult<WebResponse<AppInfo>>> {
    receive_metadata(snapshot, input).map(|result| {
        let mut app = result?;
        enrich(std::slice::from_mut(&mut app), manager);
        Ok(WebResponse::ok(app))
    })
}
/// Preserve page metadata and original enrichment order after complete DB validation.
pub(super) fn receive_page(
    snapshot: AppSnapshot,
    input: RequestInput<()>,
    manager: &dyn NorthwardManager,
) -> RequestInput<WebResult<WebResponse<PageResult<AppInfo>>>> {
    let Some(page) = snapshot.pagination() else {
        return input.map(|()| {
            Err(WebError::InternalError(
                "app page snapshot omitted pagination".into(),
            ))
        });
    };
    receive_records(snapshot, input).map(|result| {
        let mut records = result?;
        enrich(&mut records, manager);
        Ok(WebResponse::ok(PageResult {
            records,
            total: page.total,
            pages: page.pages,
            page_size: page.page_size,
            page: page.page,
        }))
    })
}
