//! Admitted complete RoleInfo receiving; native SQL diagnostics stay in Repository.
use crate::{
    ingress::{
        decode::{Failure, Scope},
        input_error,
    },
    response::{error::WebError, WebResponse, WebResult},
};
use ng_gateway_contracts::management::{
    identity::AuthProfileRole,
    role::{RolePageRecord, RolePageView},
};
use ng_gateway_domain::{
    domain::role::RoleInfo,
    json_bound::value_bound_from_slice,
    ports::role::{RoleJsonError, RoleReadError, RoleRows},
    web::input::RequestInput,
};
use std::{convert, io::ErrorKind as StdErrorKind};
/// Separate capacity/paging from the unchanged storage error category.
pub(in crate::api::boot) fn failure(error: RoleReadError) -> WebError {
    match error {
        RoleReadError::Storage(error) => error.into(),
        RoleReadError::Capacity => WebError::TooManyRequests,
        RoleReadError::PageCount(error) => WebError::InternalError(error.message().into()),
    }
}
fn capacity(_: Failure) -> WebError {
    WebError::TooManyRequests
}
fn decode<T>(
    snapshot: &dyn RoleRows,
    input: &RequestInput<()>,
    project: impl Fn(RoleInfo) -> T,
) -> WebResult<RequestInput<Vec<T>>> {
    let original = input.origin().allocation_budget();
    let mut domain_error = None;
    let result = input.derive(|| {
        let mut scope = Scope::new(original);
        let decoded = (|| -> WebResult<Vec<T>> {
            let mut records = Vec::new();
            for index in 0.. {
                let Some(fields) = snapshot.fields_at(index, &mut |bytes| {
                    let work = bytes
                        .len()
                        .checked_mul(10)
                        .and_then(|n| n.checked_add(4096))
                        .ok_or(RoleJsonError::Capacity)?;
                    let _working = original.reserve(work).ok_or(RoleJsonError::Capacity)?;
                    let bound = value_bound_from_slice(bytes, 0).map_err(RoleJsonError::Decode)?;
                    scope
                        .reserve::<Failure>(bound.peak)
                        .map_err(|_| RoleJsonError::Capacity)?;
                    let value = serde_json::from_slice(bytes).map_err(RoleJsonError::Decode)?;
                    scope
                        .release::<Failure>(bound.peak - bound.retained)
                        .map_err(|_| RoleJsonError::Capacity)?;
                    Ok(value)
                }) else {
                    break;
                };
                let fields = fields.map_err(failure)?;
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
                scope.push(&mut records, project(value)).map_err(capacity)?;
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
/// Fully decode every selected field before any role/user projection.
pub(in crate::api::boot) fn receive_records(
    snapshot: &dyn RoleRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<Vec<RoleInfo>>> {
    match decode(snapshot, &input, convert::identity) {
        Ok(value) => value.map(Ok),
        Err(error) => input.map(|()| Err(error)),
    }
}
/// Build the role page wire payload inside the original receiving lease.
pub(in crate::api::boot) fn receive_page(
    snapshot: &dyn RoleRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<RolePageView>>> {
    let Some(page) = snapshot.pagination() else {
        return input.map(|()| {
            Err(WebError::InternalError(
                "role page omitted pagination".into(),
            ))
        });
    };
    let records = decode(snapshot, &input, |role| RolePageRecord {
        id: role.id,
        name: role.name,
        code: role.code,
        sort: role.sort,
        r#type: role.r#type as i16,
        status: role.status as i16,
        additional_info: role.additional_info,
        created_at: role.created_at,
        updated_at: role.updated_at,
    });
    match records {
        Ok(records) => records.map(|records| {
            Ok(WebResponse::ok(RolePageView {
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
/// Retain a singular typed value for the actual profile/role consumer.
pub(in crate::api::boot) fn receive_role(
    snapshot: &dyn RoleRows,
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

/// Move full decoded roles into a newly admitted profile role vector; code is not cloned.
pub(in crate::api::boot) fn simple_roles(
    input: RequestInput<Vec<RoleInfo>>,
) -> RequestInput<WebResult<Vec<AuthProfileRole>>> {
    let parts = input.into_parts();
    let original = parts.retention.origin().allocation_budget().clone();
    let mut scope = Scope::new(&original);
    let result = (|| -> WebResult<Vec<AuthProfileRole>> {
        let mut values = Vec::new();
        for role in parts.value {
            scope
                .push(
                    &mut values,
                    AuthProfileRole {
                        id: role.id,
                        code: role.code,
                    },
                )
                .map_err(capacity)?;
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
