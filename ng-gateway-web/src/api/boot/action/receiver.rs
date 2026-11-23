//! Complete typed ActionInfo receiving without changing native Parameters grammar.
use crate::ingress::{
    decode::{Failure, Scope},
    input_error,
};
use ng_gateway_error::{web::WebError, WebResult};
use ng_gateway_models::{
    domain::{action::ActionInfo, common::PageResult},
    web::{input::RequestInput, WebResponse},
};
use ng_gateway_repository::action::read::{ActionSnapshot, ReadError};
use std::io;

/// Keep native database failures distinct from receiving capacity and invalid paging.
pub(super) fn failure(error: ReadError) -> WebError {
    match error {
        ReadError::Storage(error) => error.into(),
        ReadError::Capacity => WebError::TooManyRequests,
        ReadError::InvalidPage => WebError::BadRequest(error.to_string()),
    }
}
/// Map actual Scope allocation refusal to the existing capacity response.
fn capacity(_: Failure) -> WebError {
    WebError::TooManyRequests
}
/// Complete all native fields and typed inputs before publishing a received collection.
fn records(
    snapshot: &ActionSnapshot,
    input: &RequestInput<()>,
) -> WebResult<RequestInput<Vec<ActionInfo>>> {
    let original = input.origin().allocation_budget();
    let mut domain_error = None;
    let result = input.derive(|| {
        let mut scope = Scope::new(original);
        let decoded = (|| -> WebResult<Vec<ActionInfo>> {
            let mut records = Vec::new();
            for row in snapshot.rows() {
                let model = row.receive(input.storage_credit()).map_err(failure)?;
                let value = model
                    .map(|model| ActionInfo {
                        id: model.id,
                        device_id: model.device_id,
                        name: model.name,
                        command: model.command,
                        inputs: model.inputs,
                    })
                    .transfer(input.storage_credit())
                    .map_err(|_| WebError::TooManyRequests)?;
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
/// Retain original receiving admission for complete DTOs and native decode errors.
pub(super) fn receive_records(
    snapshot: ActionSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<Vec<ActionInfo>>> {
    match records(&snapshot, &input) {
        Ok(rows) => rows.map(Ok),
        Err(error) => input.map(|()| Err(error)),
    }
}
/// Preserve both list and by-device wire shapes using their selected SQL order.
pub(super) fn receive_list(
    snapshot: ActionSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<Vec<ActionInfo>>>> {
    receive_records(snapshot, input).map(|result| result.map(WebResponse::ok))
}
/// Publish one fully decoded record without conflating it with an absent lookup.
pub(super) fn receive_detail(
    snapshot: ActionSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<ActionInfo>>> {
    receive_records(snapshot, input).map(|result| {
        let mut rows = result?;
        if rows.len() != 1 {
            return Err(WebError::InternalError(
                "action detail snapshot is not singular".into(),
            ));
        }
        rows.pop()
            .map(WebResponse::ok)
            .ok_or_else(|| WebError::InternalError("action detail snapshot lost its row".into()))
    })
}
/// Preserve count-before-rows page metadata without requested-size preallocation.
pub(super) fn receive_page(
    snapshot: ActionSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<PageResult<ActionInfo>>>> {
    let Some(page) = snapshot.pagination() else {
        return input.map(|()| {
            Err(WebError::InternalError(
                "action page snapshot omitted pagination".into(),
            ))
        });
    };
    receive_records(snapshot, input).map(|result| {
        result.map(|records| {
            WebResponse::ok(PageResult {
                records,
                total: page.total,
                pages: page.pages,
                page: page.page,
                page_size: page.page_size,
            })
        })
    })
}
