//! Admitted complete UserInfo receiving; native SQL diagnostics stay in Repository.
use crate::ingress::{
    decode::{Failure, Scope},
    input_error,
};
use ng_gateway_error::{web::WebError, WebResult};
use ng_gateway_models::json_bound::value_bound_from_slice;
use ng_gateway_models::{
    domain::{common::PageResult, user::UserInfo},
    web::{input::RequestInput, WebResponse},
};
use ng_gateway_repository::user::read::{ReadError, UserRow, UserSnapshot};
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
    snapshot: &UserSnapshot,
    input: &RequestInput<()>,
) -> WebResult<RequestInput<Vec<UserInfo>>> {
    let original = input.origin().allocation_budget();
    let mut domain_error = None;
    let result = input.derive(|| {
        let mut scope = Scope::new(original);
        let decoded = (|| -> WebResult<Vec<UserInfo>> {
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
                            value_bound_from_slice(bytes, 0).map_err(UserRow::json_error)?;
                        scope.reserve::<Failure>(bound.peak).map_err(capacity)?;
                        let value: Value =
                            serde_json::from_slice(bytes).map_err(UserRow::json_error)?;
                        scope
                            .release::<Failure>(bound.peak - bound.retained)
                            .map_err(capacity)?;
                        Some(value)
                    }
                };
                let dates = row.dates().map_err(failure)?;
                let fields = prefix.finish(additional_info, dates).map_err(failure)?;
                let value = UserInfo {
                    id: fields.id,
                    username: scope.string::<Failure>(fields.username).map_err(capacity)?,
                    nickname: scope.string::<Failure>(fields.nickname).map_err(capacity)?,
                    avatar: fields
                        .avatar
                        .map(|value| scope.string::<Failure>(value).map_err(capacity))
                        .transpose()?,
                    phone: fields
                        .phone
                        .map(|value| scope.string::<Failure>(value).map_err(capacity))
                        .transpose()?,
                    email: fields
                        .email
                        .map(|value| scope.string::<Failure>(value).map_err(capacity))
                        .transpose()?,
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
    snapshot: UserSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<Vec<UserInfo>>> {
    match decode(&snapshot, &input) {
        Ok(value) => value.map(Ok),
        Err(error) => input.map(|()| Err(error)),
    }
}
/// Retain the original list shape without adding ordering.
pub(in crate::api::boot) fn receive_list(
    snapshot: UserSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<Vec<UserInfo>>>> {
    receive_records(snapshot, input).map(|result| result.map(WebResponse::ok))
}
/// Preserve original page metadata for valid paging.
pub(in crate::api::boot) fn receive_page(
    snapshot: UserSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<PageResult<UserInfo>>>> {
    let Some(page) = snapshot.pagination() else {
        return input.map(|()| {
            Err(WebError::InternalError(
                "user page omitted pagination".into(),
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
    snapshot: UserSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<UserInfo>>> {
    receive_user(snapshot, input).map(|result| result.map(WebResponse::ok))
}
/// Retain a singular typed value for the actual profile/role consumer.
pub(in crate::api::boot) fn receive_user(
    snapshot: UserSnapshot,
    input: RequestInput<()>,
) -> RequestInput<WebResult<UserInfo>> {
    receive_records(snapshot, input).map(|result| {
        let mut rows = result?;
        if rows.len() != 1 {
            return Err(WebError::InternalError(
                "user detail is not singular".into(),
            ));
        }
        rows.pop()
            .ok_or_else(|| WebError::InternalError("user detail lost its row".into()))
    })
}

/// Combine two already admitted values sharing this exact request storage receipt.
pub(in crate::api::boot) fn with_roles(
    user: RequestInput<ng_gateway_models::domain::user::UserInfoWithRoles>,
    roles: RequestInput<Vec<ng_gateway_models::domain::role::SimpleRole>>,
) -> RequestInput<WebResult<ng_gateway_models::domain::user::UserInfoWithRoles>> {
    if !ng_gateway_runtime::allocation::Shared::ptr_eq(
        user.storage_credit(),
        roles.storage_credit(),
    ) {
        drop(roles);
        return user.map(|_| Err(WebError::ServiceUnavailable));
    }
    let role_parts = roles.into_parts();
    let result = user.map(|mut user| {
        user.roles = Some(role_parts.value);
        Ok(user)
    });
    drop(role_parts.retention);
    result
}
/// Preserve UserInfo/USER-404, bootstrap flag, then complete RoleInfo ordering.
pub(in crate::api::boot) async fn current_user(
    db: sea_orm::DatabaseConnection,
    user_id: i32,
    bootstrap_required: bool,
    input: RequestInput<()>,
) -> RequestInput<WebResult<ng_gateway_models::domain::user::UserInfoWithRoles>> {
    let snapshot = match UserSnapshot::detail(db.clone(), user_id, input.storage_credit()).await {
        Ok(Some(value)) => value,
        Ok(None) => {
            return input.map(|()| {
                Err(WebError::NotFound(
                    ng_gateway_models::enums::common::EntityType::User.to_string(),
                ))
            })
        }
        Err(error) => return input.map(|()| Err(failure(error))),
    };
    let user = match receive_user(snapshot, input).transpose() {
        Ok(user) => user,
        Err(error) => return error.map(Err),
    };
    let user = user.map(|user| {
        let mut user: ng_gateway_models::domain::user::UserInfoWithRoles = user.into();
        user.must_change_password = bootstrap_required;
        user
    });
    let roles = match ng_gateway_repository::role::read::RoleSnapshot::assigned(
        db,
        user_id,
        user.storage_credit(),
    )
    .await
    {
        Ok(snapshot) => snapshot,
        Err(error) => return user.map(|_| Err(super::super::role::receiver::failure(error))),
    };
    let roles =
        match super::super::role::receiver::receive_records(roles, user.context()).transpose() {
            Ok(value) => value,
            Err(error) => return error.map(Err),
        };
    let roles = match super::super::role::receiver::simple_roles(roles).transpose() {
        Ok(value) => value,
        Err(error) => return error.map(Err),
    };
    with_roles(user, roles)
}
/// Keep the role dialog's existence-only check and literal User-404 before role decoding.
pub(in crate::api::boot) async fn assigned_ids(
    db: sea_orm::DatabaseConnection,
    user_id: i32,
    input: RequestInput<()>,
) -> RequestInput<WebResult<Vec<i32>>> {
    match UserSnapshot::exists(db.clone(), user_id, input.storage_credit()).await {
        Ok(true) => {}
        Ok(false) => return input.map(|()| Err(WebError::NotFound("User".into()))),
        Err(error) => return input.map(|()| Err(failure(error))),
    }
    let snapshot = match ng_gateway_repository::role::read::RoleSnapshot::assigned(
        db,
        user_id,
        input.storage_credit(),
    )
    .await
    {
        Ok(snapshot) => snapshot,
        Err(error) => return input.map(|()| Err(super::super::role::receiver::failure(error))),
    };
    match super::super::role::receiver::receive_records(snapshot, input).transpose() {
        Ok(roles) => super::super::role::receiver::role_ids(roles),
        Err(error) => error.map(Err),
    }
}
