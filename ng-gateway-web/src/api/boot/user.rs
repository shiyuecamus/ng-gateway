//! User management API endpoints
pub(super) mod receiver;

use crate::ingress::RequestArrival;
use ng_gateway_models::web::input::RequestInput;

use crate::extractors::{ValidatedJson, ValidatedPath, ValidatedQuery};
use crate::ingress::{ApiJsonLimits, RequestJson};
use crate::{
    middleware::RequestContext,
    rbac::{has_any_role, has_resource_operation, has_scope},
    AppState,
};
use actix_web::{
    http::Method,
    web::{self},
};
use ng_gateway_common::permission::NGPermChecker;
use ng_gateway_error::{rbac::RBACError, web::WebError, WebResult};
use ng_gateway_models::{
    authentication::IdentityMutation,
    domain::{
        common::{PageResult, PathId},
        user::{
            ChangeUserStatus, NewUser, ResetUserPassword, UpdateUser, UserInfo, UserInfoWithRoles,
            UserPageParams,
        },
    },
    enums::common::{EntityType, Operation},
    rbac::PermRule,
    rbac::SYSTEM_ADMIN_ROLE_CODE,
    web::WebResponse,
    PermChecker,
};
use ng_gateway_repository::user::UserRepository;
use sea_orm::IntoActiveModel;
use std::sync::Arc;
use tracing::{info, instrument};

pub(super) const ROUTER_PREFIX: &str = "/user";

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
    cfg.route("", web::post().to(create))
        .route("", web::put().to(update))
        .route("/list", web::get().to(list))
        .route("/page", web::get().to(page))
        .route("/detail/{id}", web::get().to(get_by_id))
        .route("/userinfo", web::get().to(user_info))
        .route("/reset-password", web::put().to(reset_password))
        .route("/change-status", web::put().to(change_status))
        .service(
            web::resource("/{id}/roles")
                .app_data(limits.user_roles)
                .route(web::put().to(set_roles))
                .route(web::get().to(user_roles)),
        )
        .route("/{id}", web::delete().to(delete));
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
#[inline]
#[instrument(name = "init-user-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &NGPermChecker,
) -> WebResult<(), RBACError> {
    info!("Initializing user module RBAC rules...");
    perm_checker
        .register(
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/userinfo"),
            crate::rbac::authenticated(),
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
) -> WebResult<RequestInput<WebResult<WebResponse<UserInfoWithRoles>>>> {
    let principal = ctx.principal.ok_or(WebError::Unauthorized)?;
    let input = arrival.fixed(())?;
    let db = match ng_gateway_repository::get_db_connection().await {
        Ok(db) => db,
        Err(error) => return Ok(input.map(|()| Err(error.into()))),
    };
    Ok(
        receiver::current_user(db, principal.user_id, principal.bootstrap_required, input)
            .await
            .map(|result| result.map(WebResponse::ok)),
    )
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
) -> WebResult<RequestInput<WebResult<WebResponse<Vec<UserInfo>>>>> {
    let input = arrival.fixed(())?;
    let snapshot = match UserRepository::list(input.storage_credit()).await {
        Ok(value) => value,
        Err(error) => return Ok(input.map(|()| Err(receiver::failure(error)))),
    };
    Ok(receiver::receive_list(snapshot, input))
}

/// Retrieve paginated list of users
///
/// # Endpoint
/// `GET /api/user/page`
///
/// # Parameters
/// - Query parameters matching `UserPageParams` structure:
///   - page: page number
///   - pageSize: page size
///   - username: optional username filter
///   - email: optional email filter
///   - status: optional status filter
///
/// # Authorization
/// Requires either:
/// - `system_admin` role, OR
/// - User read permission on the User resource type
///
/// # Returns
/// - `WebResult<WebResponse<PageResult<UserInfo>>>`: Paginated user list on success
///   or appropriate error response
async fn page(
    params: ValidatedQuery<UserPageParams>,
) -> RequestInput<WebResult<WebResponse<PageResult<UserInfo>>>> {
    let input = params.into_inner();
    let receiving = input.context();
    let result = input
        .then(|params| async { UserRepository::page(params, receiving.storage_credit()).await })
        .await;
    match result.transpose() {
        Ok(snapshot) => {
            let parts = snapshot.into_parts();
            receiver::receive_page(parts.value, parts.retention.wrap(()))
        }
        Err(error) => error.map(|error| Err(receiver::failure(error))),
    }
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
) -> WebResult<RequestInput<WebResult<WebResponse<UserInfo>>>> {
    let input = arrival.fixed(())?;
    let snapshot = match UserRepository::detail(params.id, input.storage_credit()).await {
        Ok(Some(value)) => value,
        Ok(None) => {
            return Ok(input.map(|()| Err(WebError::NotFound(EntityType::User.to_string()))))
        }
        Err(error) => return Ok(input.map(|()| Err(receiver::failure(error)))),
    };
    Ok(receiver::receive_detail(snapshot, input))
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
    state: web::Data<Arc<AppState>>,
    ctx: RequestContext,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = user.into_inner();
    if let Err(error) = state
        .validator
        .validate_input(&input, Operation::Create, |value| {
            Ok(value.into_active_model())
        })
        .await
    {
        return input.map(|_| Err(error));
    }
    let principal = match ctx.principal {
        Some(principal) => principal,
        None => return input.map(|_| Err(WebError::Unauthorized)),
    };
    state
        .gateway
        .authentication()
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
    state: web::Data<Arc<AppState>>,
    ctx: RequestContext,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = user.into_inner();
    if let Err(error) = state
        .validator
        .validate_input(&input, Operation::Write, |value| {
            Ok(value.into_active_model())
        })
        .await
    {
        return input.map(|_| Err(error));
    }
    let principal = match ctx.principal {
        Some(principal) => principal,
        None => return input.map(|_| Err(WebError::Unauthorized)),
    };
    state
        .gateway
        .authentication()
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
    state: web::Data<Arc<AppState>>,
    ctx: RequestContext,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<bool>>>> {
    let principal = ctx.principal.ok_or(WebError::Unauthorized)?;
    let input = arrival.fixed(params.id)?.map(IdentityMutation::DeleteUser);
    Ok(state
        .gateway
        .authentication()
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
    state: web::Data<Arc<AppState>>,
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
        .gateway
        .authentication()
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
    state: web::Data<Arc<AppState>>,
    ctx: RequestContext,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = req.into_inner();
    let principal = match ctx.principal {
        Some(principal) => principal,
        None => return input.map(|_| Err(WebError::Unauthorized)),
    };
    state
        .gateway
        .authentication()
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
    state: web::Data<Arc<AppState>>,
    ctx: RequestContext,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = ids.into_inner();
    let principal = match ctx.principal {
        Some(principal) => principal,
        None => return input.map(|_| Err(WebError::Unauthorized)),
    };
    state
        .gateway
        .authentication()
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
) -> WebResult<RequestInput<WebResult<WebResponse<Vec<i32>>>>> {
    let input = arrival.fixed(())?;
    let db = match ng_gateway_repository::get_db_connection().await {
        Ok(db) => db,
        Err(error) => return Ok(input.map(|()| Err(error.into()))),
    };
    Ok(receiver::assigned_ids(db, params.id, input)
        .await
        .map(|result| result.map(WebResponse::ok)))
}

#[cfg(test)]
#[path = "../../../tests/unit/api/boot/user/user_role.rs"]
mod receiving_tests;
