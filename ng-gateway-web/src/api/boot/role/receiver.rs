//! Admitted complete RoleInfo receiving; native SQL diagnostics stay in Repository.
use crate::ingress::{
    decode::{Failure, Scope},
    input_error,
};
use ng_gateway_error::{web::WebError, WebResult};
use ng_gateway_models::json_bound::value_bound_from_slice;
use ng_gateway_models::{
    domain::{common::PageResult, role::RoleInfo},
    web::{input::RequestInput, WebResponse},
};
use ng_gateway_repository::role::read::{ReadError, RoleRow, RoleSnapshot};
use serde_json::Value;
use std::io;
/// Separate capacity/paging from the unchanged storage error category.
pub(in crate::api::boot) fn failure(error: ReadError) -> WebError {
    match error {
        ReadError::Storage(error) => error.into(),
        ReadError::Capacity => WebError::TooManyRequests,
        ReadError::InvalidPage => WebError::BadRequest(error.to_string()),
    }
}
fn capacity(_: Failure) -> WebError {
    WebError::TooManyRequests
}
fn decode(
    snapshot: &RoleSnapshot,
    input: &RequestInput<()>,
) -> WebResult<RequestInput<Vec<RoleInfo>>> {
    let original = input.origin().allocation_budget();
    let mut domain_error = None;
    let result = input.derive(|| {
        let mut scope = Scope::new(original);
        let decoded = (|| -> WebResult<Vec<RoleInfo>> {
            let mut records = Vec::new();
            for row in snapshot.rows() {
                let prefix = row.prefix().map_err(failure)?;
                let additional_info = match row.additional_json().map_err(failure)? {
                    None => None,
                    Some(bytes) => {
                        let work = bytes
                            .len()
                            .checked_mul(10)
                            .and_then(|n| n.checked_add(4096))
                            .ok_or(WebError::TooManyRequests)?;
                        let _working = original.reserve(work).ok_or(WebError::TooManyRequests)?;
                        let bound =
                            value_bound_from_slice(bytes, 0).map_err(RoleRow::json_error)?;
                        scope.reserve::<Failure>(bound.peak).map_err(capacity)?;
                        let value: Value =
                            serde_json::from_slice(bytes).map_err(RoleRow::json_error)?;
                        scope
                            .release::<Failure>(bound.peak - bound.retained)
                            .map_err(capacity)?;
                        Some(value)
                    }
                };
                let dates = row.dates().map_err(failure)?;
                let fields = prefix.finish(additional_info, dates).map_err(failure)?;
                let value = RoleInfo {
                    id: fields.id,
                    name: scope.string::<Failure>(fields.name).map_err(capacity)?,
                    code: scope.string::<Failure>(fields.code).map_err(capacity)?,
                    sort: fields.sort,
                    r#type: fields.role_type,
                    status: fields.status,
                    additional_info: fields.additional_info,
                    created_at: fields.created_at,
                    updated_at: fields.updated_at,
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
/// Fully decode every selected field before any role/user projection.
pub(in crate::api::boot) fn receive_records(
    snapshot: RoleSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<Vec<RoleInfo>>> {
    match decode(&snapshot, &input) {
        Ok(value) => value.map(Ok),
        Err(error) => input.map(|()| Err(error)),
    }
}
/// Retain the original list shape without adding ordering.
pub(in crate::api::boot) fn receive_list(
    snapshot: RoleSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<Vec<RoleInfo>>>> {
    receive_records(snapshot, input).map(|result| result.map(WebResponse::ok))
}
/// Preserve original page metadata for valid paging.
pub(in crate::api::boot) fn receive_page(
    snapshot: RoleSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<PageResult<RoleInfo>>>> {
    let Some(page) = snapshot.pagination() else {
        return input.map(|()| {
            Err(WebError::InternalError(
                "role page omitted pagination".into(),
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
/// Finish the original singular detail result after complete decoding.
pub(in crate::api::boot) fn receive_detail(
    snapshot: RoleSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<RoleInfo>>> {
    receive_role(snapshot, input).map(|result| result.map(WebResponse::ok))
}
/// Retain a singular typed value for the actual profile/role consumer.
pub(in crate::api::boot) fn receive_role(
    snapshot: RoleSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<RoleInfo>> {
    receive_records(snapshot, input).map(|result| {
        let mut rows = result?;
        if rows.len() != 1 {
            return Err(WebError::InternalError(
                "role detail is not singular".into(),
            ));
        }
        rows.pop()
            .ok_or_else(|| WebError::InternalError("role detail lost its row".into()))
    })
}

/// Move full decoded roles into a newly admitted SimpleRole vector; code is not cloned.
pub(in crate::api::boot) fn simple_roles(
    input: RequestInput<Vec<RoleInfo>>,
) -> RequestInput<WebResult<Vec<ng_gateway_models::domain::role::SimpleRole>>> {
    let parts = input.into_parts();
    let original = parts.retention.origin().allocation_budget().clone();
    let mut scope = Scope::new(&original);
    let result = (|| -> WebResult<Vec<ng_gateway_models::domain::role::SimpleRole>> {
        let mut values = Vec::new();
        for role in parts.value {
            scope.push(&mut values, role.into()).map_err(capacity)?;
        }
        Ok(values)
    })();
    match result {
        Err(error) => parts.retention.wrap(Err(error)),
        Ok(values) => {
            let mut credit = scope.into_credit();
            if let Err(error) = parts.retention.storage_credit().merge(&mut credit) {
                drop(values);
                return parts.retention.wrap(Err(input_error(error)));
            }
            parts.retention.wrap(Ok(values))
        }
    }
}
/// Project ids only after complete RoleInfo decoding, admitting actual vector backing first.
pub(in crate::api::boot) fn role_ids(
    input: RequestInput<Vec<RoleInfo>>,
) -> RequestInput<WebResult<Vec<i32>>> {
    let parts = input.into_parts();
    let original = parts.retention.origin().allocation_budget().clone();
    let mut scope = Scope::new(&original);
    let result = (|| -> WebResult<Vec<i32>> {
        let mut values = Vec::new();
        for role in parts.value {
            scope.push(&mut values, role.id).map_err(capacity)?;
        }
        Ok(values)
    })();
    match result {
        Err(error) => parts.retention.wrap(Err(error)),
        Ok(values) => {
            let mut credit = scope.into_credit();
            if let Err(error) = parts.retention.storage_credit().merge(&mut credit) {
                drop(values);
                return parts.retention.wrap(Err(input_error(error)));
            }
            parts.retention.wrap(Ok(values))
        }
    }
}
