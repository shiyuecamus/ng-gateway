//! User management API endpoints
pub(super) mod receiver;

use super::role::RoleReads;

use crate::{
    extractors::{query::page_window, ValidatedJson, ValidatedPath, ValidatedQuery},
    ingress::{decode::copy_for_validation, ApiJsonLimits, RequestArrival, RequestJson},
    middleware::RequestContext,
    rbac::{has_any_role, has_resource_operation, has_scope},
    response::{error::WebError, WebResponse, WebResult},
    ManagementServices,
};
use actix_web::{
    http::Method,
    web::{self},
};
use ng_gateway_contracts::management::user::{UserPageRequest, UserPageView};
use ng_gateway_domain::{
    authentication::IdentityMutation,
    domain::{
        common::PathId,
        user::{
            ChangeUserStatus, NewUser, ResetUserPassword, UpdateUser, UserInfo, UserInfoWithRoles,
            UserPageQuery,
        },
    },
    enums::common::{EntityType, Operation},
    error::{rbac::RBACError, storage::StorageError},
    lifecycle::ApplicationReadiness,
    ports::user_profile::{UserIdentityCheck, UserProfileRead, UserProfileReader, UserProfileRows},
    rbac::{PermRule, SYSTEM_ADMIN_ROLE_CODE},
    web::input::{InputRetention, RequestInput},
    PermChecker,
};
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use std::sync::Arc;
use tracing::{info, instrument};

pub(super) const ROUTER_PREFIX: &str = "/user";

/// Read user facts under the same readiness as the already installed HTTP service.
pub(crate) struct UserProfileReads {
    repository: Arc<dyn UserProfileReader>,
    readiness: Shared<dyn ApplicationReadiness>,
}

impl UserProfileReads {
    pub(crate) fn new(
        repository: Arc<dyn UserProfileReader>,
        readiness: Shared<dyn ApplicationReadiness>,
    ) -> Self {
        Self {
            repository,
            readiness,
        }
    }

    fn repository(&self) -> Result<&dyn UserProfileReader, StorageError> {
        if self.readiness.is_ready() {
            Ok(self.repository.as_ref())
        } else {
            Err(StorageError::StorageUnavailable)
        }
    }

    async fn require_unique(&self, selection: UserIdentityCheck<'_>) -> WebResult<()> {
        if self.repository()?.identity_conflicts(selection).await? {
            return Err(WebError::BadRequest(
                "duplicate entity for username, email, or phone".into(),
            ));
        }
        Ok(())
    }

    async fn receive<T>(
        &self,
        request: RequestInput<UserProfileRead>,
        render: impl Fn(&dyn UserProfileRows, RequestInput<()>) -> RequestInput<WebResult<T>>,
    ) -> RequestInput<WebResult<T>> {
        let repository = match self.repository() {
            Ok(repository) => repository,
            Err(error) => return request.map(|_| Err(error.into())),
        };
        let parts = request.into_parts();
        let retention = parts.retention;
        let selection = parts.value;
        let detail = matches!(&selection, UserProfileRead::Detail(_));
        let mut result = None;
        let found = repository
            .read(selection, &retention, &mut |rows| {
                let receiving = retention.clone().wrap(());
                result = Some(match rows {
                    Some(rows) => render(rows, receiving),
                    None if detail => {
                        receiving.map(|()| Err(WebError::NotFound(EntityType::User.to_string())))
                    }
                    None => receiving.map(|()| Err(StorageError::StorageUnavailable.into())),
                });
            })
            .await;
        match found {
            Err(error) => retention.wrap(Err(receiver::failure(error))),
            Ok(()) => result
                .unwrap_or_else(|| retention.wrap(Err(StorageError::StorageUnavailable.into()))),
        }
    }

    async fn exists(&self, id: i32, retention: &InputRetention) -> WebResult<bool> {
        self.repository()?
            .exists(id, retention)
            .await
            .map_err(receiver::failure)
    }
}

/// Configure user routes
///
/// # Description
/// Registers all user management endpoints with the Actix web service
///
/// # Routes
/// - GET `/list`: Retrieve a list of all users
/// - GET `/page`: Retrieve paginated list of users
/// - GET `/detail/{id}`: Retrieve user details by ID
/// - POST `/create`: Create a new user
/// - PUT `/update`: Update user information
/// - DELETE `/delete/{id}`: Delete user
/// - GET `/userinfo`: Retrieve user information
/// - PUT `/change-status`: Change user status
pub(crate) fn configure_routes(cfg: &mut web::ServiceConfig, limits: ApiJsonLimits) {
    cfg.route(
        "",
        web::post().to(crate::response::handler::RetainedHandler(create)),
    )
    .route(
        "",
        web::put().to(crate::response::handler::RetainedHandler(update)),
    )
    .route(
        "/list",
        web::get().to(crate::response::handler::RetainedHandler(list)),
    )
    .route(
        "/page",
        web::get().to(crate::response::handler::RetainedHandler(page)),
    )
    .route(
        "/detail/{id}",
        web::get().to(crate::response::handler::RetainedHandler(get_by_id)),
    )
    .route(
        "/userinfo",
        web::get().to(crate::response::handler::RetainedHandler(user_info)),
    )
    .route(
        "/reset-password",
        web::put().to(crate::response::handler::RetainedHandler(reset_password)),
    )
    .route(
        "/change-status",
        web::put().to(crate::response::handler::RetainedHandler(change_status)),
    )
    .service(
        web::resource("/{id}/roles")
            .app_data(limits.user_roles)
            .route(web::put().to(crate::response::handler::RetainedHandler(set_roles)))
            .route(web::get().to(crate::response::handler::RetainedHandler(user_roles))),
    )
    .route(
        "/{id}",
        web::delete().to(crate::response::handler::RetainedHandler(delete)),
    );
}

/// Initialize RBAC rules for user module
///
/// # Description
/// Sets up role-based access control rules for the user management endpoints
///
/// # Parameters
/// - `router_prefix`: Base URL prefix for all routes
/// - `perm_checker`: Permission checker instance for registering rules
///
/// # Returns
/// - `WebResult<()>`: Success or error result
#[instrument(name = "init-user-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &dyn PermChecker,
) -> WebResult<(), RBACError> {
    info!("Initializing user module RBAC rules...");
    perm_checker
        .register(
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/userinfo"),
            Box::new(crate::rbac::authenticated()),
        )
        .await?;

    let rules: Vec<(Method, String, Box<dyn PermRule>)> = vec![
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}/roles"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
        (
            Method::PUT,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}/roles"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/list"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/page"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::User, Operation::Read)?)
                .or(has_scope("user:read")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/detail/{{id}}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::User, Operation::Read)?)
                .or(has_scope("user:read")?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::User, Operation::Create)?)
                .or(has_scope("user:create")?),
        ),
        (
            Method::PUT,
            format!("{router_prefix}{ROUTER_PREFIX}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::User, Operation::Write)?)
                .or(has_scope("user:write")?),
        ),
        (
            Method::DELETE,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::User, Operation::Delete)?)
                .or(has_scope("user:delete")?),
        ),
        (
            Method::PUT,
            format!("{router_prefix}{ROUTER_PREFIX}/reset-password"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(
                    EntityType::User,
                    Operation::ResetPassword,
                )?)
                .or(has_scope("user:reset-password")?),
        ),
        (
            Method::PUT,
            format!("{router_prefix}{ROUTER_PREFIX}/change-status"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::User, Operation::Write)?)
                .or(has_scope("user:write")?),
        ),
    ];

    for (method, path, rule) in rules {
        perm_checker.register(method, path, rule).await?;
    }

    info!("User module RBAC rules initialized successfully");
    Ok(())
}

/// Retrieve user information
///
/// # Endpoint
/// `GET /api/user/userinfo`
///
/// # Authorization
/// Requires authenticated user
///
/// # Returns
/// - `WebResult<WebResponse<UserInfo>>`: User information on success
///
/// # Errors
/// - Bad Request (400): When user ID is missing
/// - Not Found (404): When user is not found
async fn user_info(
    ctx: RequestContext,
    arrival: RequestArrival,
    roles: web::Data<RoleReads>,
    state: web::Data<ManagementServices>,
) -> WebResult<RequestInput<WebResult<WebResponse<UserInfoWithRoles>>>> {
    let principal = ctx.principal.ok_or(WebError::Unauthorized)?;
    let input = arrival.fixed(())?;
    Ok(receiver::current_user(
        &state.user_profiles,
        &roles,
        principal.user_id,
        principal.bootstrap_required,
        input,
    )
    .await
    .map(|result| result.map(WebResponse::ok)))
}

/// Retrieve a list of all users
///
/// # Endpoint
/// `GET /api/user/list`
///
/// # Authorization
/// Requires either `system_admin` role
///
/// # Returns
/// - `WebResult<WebResponse<Vec<UserInfo>>>`: List of all users on success
///   or appropriate error response
async fn list(
    arrival: RequestArrival,
    state: web::Data<ManagementServices>,
) -> WebResult<RequestInput<WebResult<WebResponse<Vec<UserInfo>>>>> {
    let input = arrival.fixed(())?.map(|()| UserProfileRead::List);
    Ok(state
        .user_profiles
        .receive(input, receiver::receive_list)
        .await)
}

/// Retrieve paginated list of users
///
/// # Endpoint
/// `GET /api/user/page`
///
/// # Parameters
/// Accepts `page` and `page_size`, which default to 1 and 50. The maximum page
/// size is 500. Optional filters are `username`, `email`, `status`, `start_time`,
/// and `end_time`. Invalid syntax returns 400 and values outside the window return 422.
///
/// # Authorization
/// Requires either:
/// - `system_admin` role, OR
/// - User read permission on the User resource type
///
/// # Returns
/// A `UserPageView` payload with the total encoded as an unsigned decimal string.
async fn page(
    params: ValidatedQuery<UserPageRequest>,
    state: web::Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<UserPageView>>> {
    let parts = params.into_inner().into_parts();
    let input = parts.retention.wrap(());
    match page_query(parts.value, input.storage_credit()) {
        Ok(query) => {
            state
                .user_profiles
                .receive(
                    input.map(|()| UserProfileRead::Page(query)),
                    receiver::receive_page,
                )
                .await
        }
        Err(error) => input.map(|()| Err(error)),
    }
}

/// Validate the window while keeping the request's original receiving lease.
fn page_query(params: UserPageRequest, receiving: &DataLease) -> WebResult<UserPageQuery> {
    Ok(UserPageQuery {
        window: page_window(params.window(), receiving)?,
        username: params.username,
        email: params.email,
        status: params.status,
        start_time: params.start_time,
        end_time: params.end_time,
    })
}

/// Retrieve user details by ID
///
/// # Endpoint
/// `GET /api/user/detail/{id}`
///
/// # Authorization
/// Requires `system_admin` role
/// User read permission on the User resource type
///
/// # Returns
/// - `WebResult<WebResponse<UserModel>>`: User details on success
///
/// # Errors
/// - Not Found (404): When user is not found
async fn get_by_id(
    params: ValidatedPath<PathId>,
    arrival: RequestArrival,
    state: web::Data<ManagementServices>,
) -> WebResult<RequestInput<WebResult<WebResponse<UserInfo>>>> {
    let input = arrival
        .fixed(())?
        .map(|()| UserProfileRead::Detail(params.id));
    Ok(state
        .user_profiles
        .receive(input, receiver::receive_detail)
        .await)
}

/// Create a new user
///
/// # Endpoint
/// `POST /api/user/create`
///
/// # Authorization
/// Requires `system_admin` role
/// User create permission on the User resource type
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: `true` on success, `false` on failure
///
/// # Errors
/// - Bad Request (400): When user data is invalid
async fn create(
    user: ValidatedJson<NewUser>,
    state: web::Data<ManagementServices>,
    ctx: RequestContext,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = user.into_inner();
    let validation = async {
        let checked = copy_for_validation(&input)?;
        state
            .user_profiles
            .require_unique(UserIdentityCheck {
                username: Some(checked.username.as_str()),
                phone: checked.phone.as_deref(),
                email: checked.email.as_deref(),
                excluded: None,
            })
            .await
    }
    .await;
    if let Err(error) = validation {
        return input.map(|_| Err(error));
    }
    let principal = match ctx.principal {
        Some(principal) => principal,
        None => return input.map(|_| Err(WebError::Unauthorized)),
    };
    state
        .authentication
        .mutate(&principal, input.map(IdentityMutation::CreateUser))
        .await
        .map(|result| {
            result
                .map(|()| WebResponse::ok(true))
                .map_err(WebError::from)
        })
}

/// Update user information
///
/// # Endpoint
/// `PUT /api/user/update`
///
/// # Authorization
/// Requires `system_admin` role
/// User write permission on the User resource type
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: `true` on success, `false` on failure
///
/// # Errors
/// - Bad Request (400): When user data is invalid
/// - Not Found (404): When user is not found
async fn update(
    user: ValidatedJson<UpdateUser>,
    state: web::Data<ManagementServices>,
    ctx: RequestContext,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = user.into_inner();
    let validation = async {
        let checked = copy_for_validation(&input)?;
        state
            .user_profiles
            .require_unique(UserIdentityCheck {
                username: None,
                phone: checked.phone.as_ref().and_then(Option::as_deref),
                email: checked.email.as_ref().and_then(Option::as_deref),
                excluded: Some(checked.id),
            })
            .await
    }
    .await;
    if let Err(error) = validation {
        return input.map(|_| Err(error));
    }
    let principal = match ctx.principal {
        Some(principal) => principal,
        None => return input.map(|_| Err(WebError::Unauthorized)),
    };
    state
        .authentication
        .mutate(&principal, input.map(IdentityMutation::UpdateUser))
        .await
        .map(|result| {
            result
                .map(|()| WebResponse::ok(true))
                .map_err(WebError::from)
        })
}

/// Delete user
///
/// # Endpoint
/// `DELETE /api/user/delete/{id}`
///
/// # Authorization
/// Requires `system_admin` role
/// User write permission on the User resource type
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: `true` on success, `false` on failure
///
/// # Errors
/// - Not Found (404): When user is not found
async fn delete(
    params: ValidatedPath<PathId>,
    state: web::Data<ManagementServices>,
    ctx: RequestContext,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<bool>>>> {
    let principal = ctx.principal.ok_or(WebError::Unauthorized)?;
    let input = arrival.fixed(params.id)?.map(IdentityMutation::DeleteUser);
    Ok(state
        .authentication
        .mutate(&principal, input)
        .await
        .map(|result| {
            result
                .map(|()| WebResponse::ok(true))
                .map_err(WebError::from)
        }))
}

/// Reset user password
///
/// # Endpoint
/// `PUT /api/user/reset-password`
///
/// # Authorization
/// Requires `system_admin` role
/// User write permission on the User resource type
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: `true` on success, `false` on failure
///
/// # Errors
/// - Not Found (404): When user is not found
async fn reset_password(
    req: ValidatedJson<ResetUserPassword>,
    state: web::Data<ManagementServices>,
    ctx: RequestContext,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = req.into_inner();
    let principal = match ctx.principal {
        Some(principal) => principal,
        None => return input.map(|_| Err(WebError::Unauthorized)),
    };
    let input = match input
        .map(|req| {
            req.new_password
                .map(|password| IdentityMutation::ResetPassword {
                    user_id: req.id,
                    password,
                })
                .ok_or_else(|| WebError::BadRequest("New password is required".into()))
        })
        .transpose()
    {
        Ok(input) => input,
        Err(error) => return error.map(Err),
    };
    state
        .authentication
        .mutate(&principal, input)
        .await
        .map(|result| {
            result
                .map(|()| WebResponse::ok(true))
                .map_err(WebError::from)
        })
}

/// Change user status
///
/// # Endpoint
/// `PUT /api/user/change-status`
///
/// # Authorization
/// Requires `system_admin` role
/// User write permission on the User resource type
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: `true` on success, `false` on failure
///
/// # Errors
/// - Not Found (404): When user is not found
async fn change_status(
    req: ValidatedJson<ChangeUserStatus>,
    state: web::Data<ManagementServices>,
    ctx: RequestContext,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = req.into_inner();
    let principal = match ctx.principal {
        Some(principal) => principal,
        None => return input.map(|_| Err(WebError::Unauthorized)),
    };
    state
        .authentication
        .mutate(&principal, input.map(IdentityMutation::SetUserStatus))
        .await
        .map(|result| {
            result
                .map(|()| WebResponse::ok(true))
                .map_err(WebError::from)
        })
}

/// Replace the complete explicit role membership, atomically with revocation.
async fn set_roles(
    params: ValidatedPath<PathId>,
    ids: RequestJson<Vec<i32>>,
    state: web::Data<ManagementServices>,
    ctx: RequestContext,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = ids.into_inner();
    let principal = match ctx.principal {
        Some(principal) => principal,
        None => return input.map(|_| Err(WebError::Unauthorized)),
    };
    state
        .authentication
        .mutate(
            &principal,
            input.map(|values| IdentityMutation::SetUserRoles {
                user_id: params.id,
                role_ids: values,
            }),
        )
        .await
        .map(|result| {
            result
                .map(|()| WebResponse::ok(true))
                .map_err(WebError::from)
        })
}

/// Retrieve the enabled canonical assignments shown by the role selection dialog.
async fn user_roles(
    params: ValidatedPath<PathId>,
    arrival: RequestArrival,
    roles: web::Data<RoleReads>,
    state: web::Data<ManagementServices>,
) -> WebResult<RequestInput<WebResult<WebResponse<Vec<i32>>>>> {
    let input = arrival.fixed(())?;
    Ok(
        receiver::assigned_ids(&state.user_profiles, &roles, params.id, input)
            .await
            .map(|result| result.map(WebResponse::ok)),
    )
}

#[cfg(test)]
#[path = "../../../../tests/unit/api/boot/user/user_role/mod.rs"]
mod receiving_tests;
