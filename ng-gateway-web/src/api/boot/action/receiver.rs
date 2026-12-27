//! Complete typed ActionInfo receiving without changing native Parameters grammar.
use crate::{
    ingress::{
        decode::{Failure, Scope},
        input_error,
    },
    response::{error::WebError, WebResponse, WebResult},
};
use ng_gateway_contracts::management::action::{
    ActionDetailView, ActionListView, ActionPageView, ActionParameter,
};
use ng_gateway_domain::{
    domain::action::ActionInfo,
    ports::action::{ActionReadError, ActionRows},
    web::input::RequestInput,
};
use std::io::ErrorKind as StdErrorKind;

/// Keep native database failures distinct from receiving capacity and invalid paging.
pub(super) fn failure(error: ActionReadError) -> WebError {
    match error {
        ActionReadError::Storage(error) => error.into(),
        ActionReadError::Capacity => WebError::TooManyRequests,
        ActionReadError::PageCount(error) => WebError::InternalError(error.message().into()),
    }
}
/// Map actual Scope allocation refusal to the existing capacity response.
fn capacity(_: Failure) -> WebError {
    WebError::TooManyRequests
}
/// Complete all native fields and typed inputs before publishing a received collection.
fn records<T>(
    snapshot: &dyn ActionRows,
    input: &RequestInput<()>,
    project: impl Fn(ActionInfo, &mut Scope) -> WebResult<T>,
) -> WebResult<RequestInput<Vec<T>>> {
    let original = input.origin().allocation_budget();
    let mut domain_error = None;
    let result = input.derive(|| {
        let mut scope = Scope::new(original);
        let decoded = (|| -> WebResult<Vec<T>> {
            let mut records = Vec::new();
            for row in (0..).map_while(|index| snapshot.fields_at(index)) {
                let value = project(row.map_err(failure)?, &mut scope)?;
                scope.push(&mut records, value).map_err(capacity)?;
            }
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
fn detail_view(action: ActionInfo, scope: &mut Scope) -> WebResult<ActionDetailView> {
    let mut inputs = Vec::new();
    for parameter in action.inputs.0 {
        let value = ActionParameter {
            name: parameter.name,
            key: parameter.key,
            data_type: parameter.data_type,
            required: parameter.required,
            default_value: parameter.default_value,
            max_value: parameter.max_value,
            min_value: parameter.min_value,
            transform_data_type: parameter.transform_data_type,
            transform_scale: parameter.transform_scale,
            transform_offset: parameter.transform_offset,
            transform_negate: parameter.transform_negate,
            driver_config: parameter.driver_config,
        };
        scope.push(&mut inputs, value).map_err(capacity)?;
    }
    Ok(ActionDetailView {
        id: action.id,
        device_id: action.device_id,
        name: action.name,
        command: action.command,
        inputs,
        target: action.target,
    })
}

/// Retain original receiving admission for complete DTOs and native decode errors.
pub(super) fn receive_records(
    snapshot: &dyn ActionRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<Vec<ActionDetailView>>> {
    match records(snapshot, &input, detail_view) {
        Ok(rows) => rows.map(Ok),
        Err(error) => input.map(|()| Err(error)),
    }
}
/// Preserve both list and by-device wire shapes using their selected SQL order.
pub(super) fn receive_list(
    snapshot: &dyn ActionRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<ActionListView>>> {
    receive_records(snapshot, input)
        .map(|result| result.map(|rows| WebResponse::ok(ActionListView(rows))))
}
/// Publish one fully decoded record without conflating it with an absent lookup.
pub(super) fn receive_detail(
    snapshot: &dyn ActionRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<ActionDetailView>>> {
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
/// Publish the page after checking the native inputs and admitting their wire backing.
pub(super) fn receive_page(
    snapshot: &dyn ActionRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<ActionPageView>>> {
    let Some(page) = snapshot.pagination() else {
        return input.map(|()| {
            Err(WebError::InternalError(
                "action page snapshot omitted pagination".into(),
            ))
        });
    };
    let records = records(snapshot, &input, detail_view);
    match records {
        Ok(records) => records.map(|records| {
            Ok(WebResponse::ok(ActionPageView {
                records,
                total: page.total,
                pages: page.pages,
                page: page.page,
                page_size: page.page_size,
            }))
        }),
        Err(error) => input.map(|()| Err(error)),
    }
}
