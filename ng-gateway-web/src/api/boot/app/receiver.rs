//! Hand-written AppInfo receiving, preserving policy-first and immediate-NULL order.
use super::{super::page_projection, policy};
use crate::{
    ingress::{
        decode::{Failure, Scope},
        input_error,
    },
    response::{error::WebError, WebResponse, WebResult},
};
use ng_gateway_contracts::management::{
    app::{AppPageRecord, AppPageView, AppQueuePolicyView},
    connection::DecimalU64,
};
use ng_gateway_domain::{
    domain::app::AppInfo,
    json_bound::value_bound_from_slice,
    ports::app_read::{AppJson, AppReadError, AppRowView, AppRows, PageBounds},
    web::input::{InputParts, RequestInput},
    NorthwardManager,
};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{northward::model::QueuePolicy, retry::RetryPolicy};
use serde_json::Value;
use std::{io::ErrorKind as StdErrorKind, ops::ControlFlow, slice};

/// Preserve original storage categories while separating receiving and paging failures.
pub(super) fn failure(error: AppReadError) -> WebError {
    match error {
        AppReadError::Storage(error) => error.into(),
        AppReadError::Capacity => WebError::TooManyRequests,
        AppReadError::PageCount(error) => WebError::InternalError(error.message().into()),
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
    row: &dyn AppRowView,
    bytes: &[u8],
    column: AppJson,
) -> WebResult<Value> {
    let work = bytes
        .len()
        .checked_mul(10)
        .and_then(|n| n.checked_add(4096))
        .ok_or(WebError::TooManyRequests)?;
    let _working = original.reserve(work).ok_or(WebError::TooManyRequests)?;
    let bound = value_bound_from_slice(bytes, 0).map_err(|error| row.json_error(column, error))?;
    scope.reserve::<Failure>(bound.peak).map_err(capacity)?;
    let value = serde_json::from_slice(bytes).map_err(|error| row.json_error(column, error))?;
    scope
        .release::<Failure>(bound.peak - bound.retained)
        .map_err(capacity)?;
    Ok(value)
}
/// Decode every persisted row before any runtime lookup can run.
fn records(
    snapshot: &dyn AppRows,
    input: &RequestInput<()>,
) -> WebResult<RequestInput<Vec<AppInfo>>> {
    let original = input.origin().allocation_budget();
    let mut domain_error = None;
    let result = input.derive(|| {
        let mut scope = Scope::new(original);
        let decoded = (|| -> WebResult<Vec<AppInfo>> {
            let mut records = Vec::new();
            let mut closed = Ok(());
            snapshot.visit(&mut |row| {
                closed = (|| -> WebResult<()> {
                    // Queue parsing precedes retry validation, but retry typed errors
                    // precede even the queue column's SQL/JSON decoding attempt.
                    let retry_policy = {
                        let bytes = row.json(AppJson::RetryPolicy).map_err(failure)?;
                        let mut temporary = Scope::new(original);
                        let value =
                            json(&mut temporary, original, row, bytes, AppJson::RetryPolicy)?;
                        policy::decode::<RetryPolicy>(
                            row,
                            value,
                            bytes.len(),
                            input.storage_credit(),
                        )?
                    };
                    let queue_policy = {
                        let bytes = row.json(AppJson::QueuePolicy).map_err(failure)?;
                        let mut temporary = Scope::new(original);
                        let value =
                            json(&mut temporary, original, row, bytes, AppJson::QueuePolicy)?;
                        policy::decode::<QueuePolicy>(
                            row,
                            value,
                            bytes.len(),
                            input.storage_credit(),
                        )?
                    };
                    policy::validate(row, &retry_policy, &queue_policy, input.storage_credit())?;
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
                        row,
                        row.json(AppJson::Config).map_err(failure)?,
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
                    scope.push(&mut records, value).map_err(capacity)
                })();
                if closed.is_ok() {
                    ControlFlow::Continue(())
                } else {
                    ControlFlow::Break(())
                }
            });
            closed?;
            Ok(records)
        })();
        match decoded {
            Ok(value) => Ok((value, scope.into_credit())),
            Err(error) => {
                domain_error = Some(error);
                Err(StdErrorKind::InvalidData.into())
            }
        }
    });
    result.map_err(|error| domain_error.unwrap_or_else(|| input_error(error)))
}
/// Complete decoded rows and page metadata, independent of the released native snapshot.
pub(in crate::api::boot) struct Received {
    records: RequestInput<WebResult<Vec<AppInfo>>>,
    page: Option<PageBounds>,
}

impl Received {
    /// Preserve the received request's exact credit when the installed read fails.
    pub(super) fn failed(input: RequestInput<()>, error: WebError) -> Self {
        Self {
            records: input.map(|()| Err(error)),
            page: None,
        }
    }

    /// Decode a borrowed snapshot while keeping its original request credit and pagination.
    pub(super) fn from_snapshot(
        snapshot: &dyn AppRows,
        input: RequestInput<()>,
        needs_page: bool,
    ) -> Self {
        let page = snapshot.pagination();
        let records = if needs_page && page.is_none() {
            input.map(|()| {
                Err(WebError::InternalError(
                    "app page snapshot omitted pagination".into(),
                ))
            })
        } else {
            match records(snapshot, &input) {
                Ok(rows) => rows.map(Ok),
                Err(error) => input.map(|()| Err(error)),
            }
        };
        Self { records, page }
    }
}

/// Preserve the complete DB validation for certificate/export metadata consumers.
pub(in crate::api::boot) fn receive_metadata(
    received: Received,
) -> RequestInput<WebResult<AppInfo>> {
    received.records.map(|result| {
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
    received: Received,
    manager: &dyn NorthwardManager,
) -> RequestInput<WebResult<WebResponse<Vec<AppInfo>>>> {
    received.records.map(|result| {
        let mut rows = result?;
        enrich(&mut rows, manager);
        Ok(WebResponse::ok(rows))
    })
}
/// Preserve singular detail lookup and its one runtime enrichment call.
pub(super) fn receive_detail(
    received: Received,
    manager: &dyn NorthwardManager,
) -> RequestInput<WebResult<WebResponse<AppInfo>>> {
    receive_metadata(received).map(|result| {
        let mut app = result?;
        enrich(slice::from_mut(&mut app), manager);
        Ok(WebResponse::ok(app))
    })
}
/// Move validated persisted and observed application fields into the numbered wire row.
fn page_record(app: AppInfo) -> AppPageRecord {
    let queue = app.queue_policy;
    AppPageRecord {
        id: app.id,
        plugin_id: app.plugin_id,
        plugin_type: app.plugin_type,
        name: app.name,
        description: app.description,
        config: app.config,
        retry_policy: page_projection::retry_policy(app.retry_policy),
        queue_policy: AppQueuePolicyView {
            capacity: queue.capacity,
            drop_policy: queue.drop_policy as i16,
            block_duration: DecimalU64(queue.block_duration),
            buffer_enabled: queue.buffer_enabled,
            buffer_capacity: queue.buffer_capacity,
            buffer_expire_ms: DecimalU64(queue.buffer_expire_ms),
            latest_capacity: queue.latest_capacity,
            latest_max_bytes: DecimalU64(queue.latest_max_bytes),
            delivery_max_in_flight: queue.delivery_max_in_flight,
            delivery_max_payload_bytes: DecimalU64(queue.delivery_max_payload_bytes),
            delivery_timeout_ms: DecimalU64(queue.delivery_timeout_ms),
            delivery_retry_ms: DecimalU64(queue.delivery_retry_ms),
            reply_capacity: queue.reply_capacity,
            reply_max_bytes: DecimalU64(queue.reply_max_bytes),
            reply_max_in_flight: queue.reply_max_in_flight,
        },
        status: app.status as i16,
        created_at: app.created_at,
        updated_at: app.updated_at,
        desired_revision: app.desired_revision,
        applied_revision: app.applied_revision,
        configuration_state: page_projection::configuration_state(app.configuration_state),
        activation_error: app.activation_error,
        configuration_updated_at: app.configuration_updated_at,
        connection_state: app.connection_state.map(page_projection::connection_state),
    }
}

/// Preserve page metadata and original enrichment order after complete DB validation.
pub(super) fn receive_page(
    received: Received,
    manager: &dyn NorthwardManager,
) -> RequestInput<WebResult<WebResponse<AppPageView>>> {
    let Received { records, page } = received;
    let rows = match records.transpose() {
        Ok(rows) => rows,
        Err(error) => return error.map(Err),
    };
    let Some(page) = page else {
        return rows.map(|_| {
            Err(WebError::InternalError(
                "app page snapshot omitted pagination".into(),
            ))
        });
    };
    let InputParts {
        mut value,
        retention,
    } = rows.into_parts();
    enrich(&mut value, manager);
    let result = page_projection::rows(value, &retention, page_record).map(|records| {
        WebResponse::ok(AppPageView {
            records,
            total: page.total,
            pages: page.pages,
            page_size: page.page_size,
            page: page.page,
        })
    });
    retention.wrap(result)
}
