//! Admitted complete UserInfo receiving; native SQL diagnostics stay in Repository.
use super::{
    super::role::{receiver as role_receiver, RoleReads},
    UserProfileReads,
};
use crate::{
    ingress::{
        decode::{Failure, Scope},
        input_error,
    },
    response::{error::WebError, WebResponse, WebResult},
};
use ng_gateway_contracts::management::user::{UserPageRecord, UserPageView};
use ng_gateway_domain::{
    domain::user::UserInfo,
    json_bound::value_bound_from_slice,
    ports::{
        role::RoleSelection,
        user_profile::{
            UserProfileJsonError, UserProfileRead, UserProfileReadError, UserProfileRows,
        },
    },
    web::input::RequestInput,
};
use serde_json::Value;
use std::io;
/// Separate capacity/paging from the unchanged storage error category.
pub(in crate::api::boot) fn failure(error: UserProfileReadError) -> WebError {
    match error {
        UserProfileReadError::Storage(error) => error.into(),
        UserProfileReadError::Capacity => WebError::TooManyRequests,
        UserProfileReadError::PageCount(error) => WebError::InternalError(error.message().into()),
    }
}
fn capacity(_: Failure) -> WebError {
    WebError::TooManyRequests
}
fn decode<T>(
    snapshot: &dyn UserProfileRows,
    input: &RequestInput<()>,
    project: impl Fn(UserInfo) -> T,
) -> WebResult<RequestInput<Vec<T>>> {
    let original = input.origin().allocation_budget();
    let mut domain_error = None;
    let result = input.derive(|| {
        let mut scope = Scope::new(original);
        let decoded = (|| -> WebResult<Vec<T>> {
            let mut records = Vec::new();
            let mut index = 0;
            while let Some(fields) = snapshot.fields_at(index, &mut |bytes| {
                let work = bytes
                    .len()
                    .checked_mul(10)
                    .and_then(|n| n.checked_add(4096))
                    .ok_or(UserProfileJsonError::Capacity)?;
                let _working = original
                    .reserve(work)
                    .ok_or(UserProfileJsonError::Capacity)?;
                let bound = value_bound_from_slice(bytes, 0)?;
                scope
                    .reserve::<Failure>(bound.peak)
                    .map_err(|_| UserProfileJsonError::Capacity)?;
                let value: Value = serde_json::from_slice(bytes)?;
                scope
                    .release::<Failure>(bound.peak - bound.retained)
                    .map_err(|_| UserProfileJsonError::Capacity)?;
                Ok(value)
            }) {
                let fields = fields.map_err(failure)?;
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
                scope.push(&mut records, project(value)).map_err(capacity)?;
                index += 1;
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
    snapshot: &dyn UserProfileRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<Vec<UserInfo>>> {
    match decode(snapshot, &input, std::convert::identity) {
        Ok(value) => value.map(Ok),
        Err(error) => input.map(|()| Err(error)),
    }
}
/// Retain the original list shape without adding ordering.
pub(in crate::api::boot) fn receive_list(
    snapshot: &dyn UserProfileRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<Vec<UserInfo>>>> {
    receive_records(snapshot, input).map(|result| result.map(WebResponse::ok))
}
/// Build the user page wire payload inside the original receiving lease.
pub(in crate::api::boot) fn receive_page(
    snapshot: &dyn UserProfileRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<UserPageView>>> {
    let Some(page) = snapshot.pagination() else {
        return input.map(|()| {
            Err(WebError::InternalError(
                "user page omitted pagination".into(),
            ))
        });
    };
    let records = decode(snapshot, &input, |user| UserPageRecord {
        id: user.id,
        username: user.username,
        nickname: user.nickname,
        avatar: user.avatar,
        phone: user.phone,
        email: user.email,
        status: user.status as i16,
        additional_info: user.additional_info,
        created_at: user.created_at,
        updated_at: user.updated_at,
    });
    match records {
        Ok(records) => records.map(|records| {
            Ok(WebResponse::ok(UserPageView {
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
/// Finish the original singular detail result after complete decoding.
pub(in crate::api::boot) fn receive_detail(
    snapshot: &dyn UserProfileRows,
    input: RequestInput<()>,
) -> RequestInput<WebResult<WebResponse<UserInfo>>> {
    receive_user(snapshot, input).map(|result| result.map(WebResponse::ok))
}
/// Retain a singular typed value for the actual profile/role consumer.
pub(in crate::api::boot) fn receive_user(
    snapshot: &dyn UserProfileRows,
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
    user: RequestInput<ng_gateway_domain::domain::user::UserInfoWithRoles>,
    roles: RequestInput<Vec<ng_gateway_domain::domain::role::SimpleRole>>,
) -> RequestInput<WebResult<ng_gateway_domain::domain::user::UserInfoWithRoles>> {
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
    profiles: &UserProfileReads,
    role_reads: &RoleReads,
    user_id: i32,
    bootstrap_required: bool,
    input: RequestInput<()>,
) -> RequestInput<WebResult<ng_gateway_domain::domain::user::UserInfoWithRoles>> {
    let user = match profiles
        .receive(
            input.map(|()| UserProfileRead::Detail(user_id)),
            receive_user,
        )
        .await
        .transpose()
    {
        Ok(user) => user,
        Err(error) => return error.map(Err),
    };
    let user = user.map(|user| {
        let mut user: ng_gateway_domain::domain::user::UserInfoWithRoles = user.into();
        user.must_change_password = bootstrap_required;
        user
    });
    let roles = role_reads
        .receive(
            user.context().map(|()| RoleSelection::Assigned(user_id)),
            role_receiver::receive_records,
        )
        .await;
    let roles = match roles.transpose() {
        Ok(value) => value,
        Err(error) => return error.map(Err),
    };
    let roles = match role_receiver::simple_roles(roles).transpose() {
        Ok(value) => value,
        Err(error) => return error.map(Err),
    };
    with_roles(user, roles)
}
/// Keep the role dialog's existence-only check and literal User-404 before role decoding.
pub(in crate::api::boot) async fn assigned_ids(
    profiles: &UserProfileReads,
    role_reads: &RoleReads,
    user_id: i32,
    input: RequestInput<()>,
) -> RequestInput<WebResult<Vec<i32>>> {
    let retention = input.into_parts().retention;
    match profiles.exists(user_id, &retention).await {
        Ok(true) => {}
        Ok(false) => return retention.wrap(Err(WebError::NotFound("User".into()))),
        Err(error) => return retention.wrap(Err(error)),
    }
    let roles = role_reads
        .receive(
            retention.wrap(RoleSelection::Assigned(user_id)),
            role_receiver::receive_records,
        )
        .await;
    match roles.transpose() {
        Ok(roles) => role_receiver::role_ids(roles),
        Err(error) => error.map(Err),
    }
}
