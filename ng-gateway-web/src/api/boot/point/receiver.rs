//! PointInfo receiving preserves native field order and the original request domain.
use crate::ingress::{
    decode::{Failure, Scope},
    input_error,
};
use ng_gateway_error::{web::WebError, WebResult};
use ng_gateway_models::json_bound::value_bound_from_slice;
use ng_gateway_models::{
    domain::{common::PageResult, point::PointInfo},
    web::{input::RequestInput, WebResponse},
};
use ng_gateway_repository::point::read::{PointRow, PointSnapshot, ReadError};
use serde_json::Value;
use std::io;

/// Keep native storage failures distinct from receiving capacity and invalid paging.
pub(super) fn failure(error: ReadError) -> WebError {
    match error {
        ReadError::Storage(error) => error.into(),
        ReadError::Capacity => WebError::TooManyRequests,
        ReadError::InvalidPage => WebError::BadRequest(error.to_string()),
    }
}

/// Map receiving allocation refusal to the existing HTTP capacity outcome.
fn capacity(_: Failure) -> WebError {
    WebError::TooManyRequests
}

/// Decode complete selected rows before publishing any admitted DTO collection.
fn records(
    snapshot: &PointSnapshot,
    input: &RequestInput<()>,
) -> WebResult<RequestInput<Vec<PointInfo>>> {
    let original = input.origin().allocation_budget();
    let mut domain_error = None;
    let result = input.derive(|| {
        let mut scope = Scope::new(original);
        let decoded = (|| -> WebResult<Vec<PointInfo>> {
            let mut records = Vec::new();
            for row in snapshot.rows() {
                // DbErr is immediate; required NULL remains deferred until JSON,
                // the final original field, has completed its native decode.
                let prefix = row.prefix().map_err(failure)?;
                let driver_config = match row.driver_json().map_err(failure)? {
                    None => None,
                    Some(bytes) => {
                        let work = bytes
                            .len()
                            .checked_mul(10)
                            .and_then(|value| value.checked_add(4096))
                            .ok_or(WebError::TooManyRequests)?;
                        let _working = original.reserve(work).ok_or(WebError::TooManyRequests)?;
                        let bound =
                            value_bound_from_slice(bytes, 0).map_err(PointRow::json_error)?;
                        scope.reserve::<Failure>(bound.peak).map_err(capacity)?;
                        let value: Value =
                            serde_json::from_slice(bytes).map_err(PointRow::json_error)?;
                        scope
                            .release::<Failure>(bound.peak - bound.retained)
                            .map_err(capacity)?;
                        Some(value)
                    }
                };
                let fields = prefix.finish(driver_config).map_err(failure)?;
                let value = PointInfo {
                    id: fields.id,
                    device_id: fields.device_id,
                    name: scope.string::<Failure>(fields.name).map_err(capacity)?,
                    key: scope.string::<Failure>(fields.key).map_err(capacity)?,
                    r#type: fields.r#type,
                    data_type: fields.data_type,
                    access_mode: fields.access_mode,
                    unit: fields
                        .unit
                        .map(|value| scope.string::<Failure>(value).map_err(capacity))
                        .transpose()?,
                    min_value: fields.min_value,
                    max_value: fields.max_value,
                    transform_data_type: fields.transform_data_type,
                    transform_scale: fields.transform_scale,
                    transform_offset: fields.transform_offset,
                    transform_negate: fields.transform_negate,
                    driver_config: fields.driver_config,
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

/// Retain the original receipt for both complete DTOs and decode failures.
pub(super) fn receive_records(
    snapshot: PointSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<Vec<PointInfo>>> {
    match records(&snapshot, &input) {
        Ok(records) => records.map(Ok),
        Err(error) => input.map(|()| Err(error)),
    }
}

/// Preserve the list wire shape and selected SQL order through response publication.
pub(super) fn receive_list(
    snapshot: PointSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<Vec<PointInfo>>>> {
    receive_records(snapshot, input).map(|result| result.map(WebResponse::ok))
}

/// Publish exactly one complete DTO from an existing detail snapshot.
pub(super) fn receive_detail(
    snapshot: PointSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<PointInfo>>> {
    receive_records(snapshot, input).map(|result| {
        let mut rows = result?;
        if rows.len() != 1 {
            return Err(WebError::InternalError(
                "point detail snapshot is not singular".into(),
            ));
        }
        let row = rows
            .pop()
            .ok_or_else(|| WebError::InternalError("point detail snapshot lost its row".into()))?;
        Ok(WebResponse::ok(row))
    })
}

/// Preserve count-before-rows page metadata without preallocating from pageSize.
pub(super) fn receive_page(
    snapshot: PointSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<PageResult<PointInfo>>>> {
    let Some(page) = snapshot.pagination() else {
        return input.map(|()| {
            Err(WebError::InternalError(
                "point page snapshot omitted pagination".into(),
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
