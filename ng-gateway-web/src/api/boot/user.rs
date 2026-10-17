//! User management API endpoints

use crate::{
    middleware::RequestContext,
    rbac::{has_any_role, has_resource_operation, has_scope},
    AppState,
};
use actix_web::{
    http::Method,
    web::{self},
};
use actix_web_validator::{Json, Path, Query};
use ng_gateway_common::permission::NGPermChecker;
use ng_gateway_error::{rbac::RBACError, web::WebError, WebResult};
use ng_gateway_models::{
    authentication::IdentityMutation,
    constants::SYSTEM_ADMIN_ROLE_CODE,
    domain::prelude::{
        ChangeUserStatus, NewUser, PageResult, PathId, ResetUserPassword, UpdateUser, UserInfo,
        UserInfoWithRoles, UserPageParams,
    },
    enums::common::{EntityType, Operation},
    rbac::PermRule,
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
pub(crate) fn configure_routes(cfg: &mut web::ServiceConfig) {
    cfg.route("", web::post().to(create))
        .route("", web::put().to(update))
        .route("/list", web::get().to(list))
        .route("/page", web::get().to(page))
        .route("/detail/{id}", web::get().to(get_by_id))
        .route("/userinfo", web::get().to(user_info))
        .route("/reset-password", web::put().to(reset_password))
        .route("/change-status", web::put().to(change_status))
        .route("/{id}/roles", web::put().to(set_roles))
        .route("/{id}/roles", web::get().to(user_roles))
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
async fn user_info(ctx: RequestContext) -> WebResult<WebResponse<UserInfoWithRoles>> {
    let principal = ctx.principal.ok_or(WebError::Unauthorized)?;
    let user_id = principal.user_id;
    let userinfo = UserRepository::find_user_info(user_id)
        .await?
        .ok_or(WebError::NotFound(EntityType::User.to_string()))?;
    let mut user_with_roles: UserInfoWithRoles = userinfo.into();
    user_with_roles.must_change_password = principal.bootstrap_required;
    user_with_roles.roles =
        ng_gateway_repository::role::RoleRepository::find_user_role_infos(user_id)
            .await?
            .map(|roles| roles.into_iter().map(Into::into).collect());
    Ok(WebResponse::ok(user_with_roles))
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
async fn list() -> WebResult<WebResponse<Vec<UserInfo>>> {
    Ok(WebResponse::ok(
        UserRepository::find_all().await.map_err(WebError::from)?,
    ))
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
async fn page(params: Query<UserPageParams>) -> WebResult<WebResponse<PageResult<UserInfo>>> {
    Ok(WebResponse::ok(
        UserRepository::page(params.into_inner()).await?,
    ))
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
async fn get_by_id(params: Path<PathId>) -> WebResult<WebResponse<UserInfo>> {
    Ok(WebResponse::ok(
        UserRepository::find_user_info(params.id)
            .await?
            .ok_or(WebError::NotFound(EntityType::User.to_string()))?,
    ))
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
    user: Json<NewUser>,
    state: web::Data<Arc<AppState>>,
    ctx: RequestContext,
) -> WebResult<WebResponse<bool>> {
    let user = user.into_inner();
    state
        .validator
        .validate(&user.clone().into_active_model(), Operation::Create)
        .await?;
    state
        .gateway
        .authentication()
        .mutate(
            &ctx.principal.ok_or(WebError::Unauthorized)?,
            IdentityMutation::CreateUser(user),
        )
        .await?;
    Ok(WebResponse::ok(true))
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
    user: Json<UpdateUser>,
    state: web::Data<Arc<AppState>>,
    ctx: RequestContext,
) -> WebResult<WebResponse<bool>> {
    let user = user.into_inner();
    state
        .validator
        .validate(&user.clone().into_active_model(), Operation::Write)
        .await?;
    state
        .gateway
        .authentication()
        .mutate(
            &ctx.principal.ok_or(WebError::Unauthorized)?,
            IdentityMutation::UpdateUser(user),
        )
        .await?;
    Ok(WebResponse::ok(true))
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
    params: Path<PathId>,
    state: web::Data<Arc<AppState>>,
    ctx: RequestContext,
) -> WebResult<WebResponse<bool>> {
    state
        .gateway
        .authentication()
        .mutate(
            &ctx.principal.ok_or(WebError::Unauthorized)?,
            IdentityMutation::DeleteUser(params.id),
        )
        .await?;
    Ok(WebResponse::ok(true))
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
    req: Json<ResetUserPassword>,
    state: web::Data<Arc<AppState>>,
    ctx: RequestContext,
) -> WebResult<WebResponse<bool>> {
    let req = req.into_inner();
    state
        .gateway
        .authentication()
        .mutate(
            &ctx.principal.ok_or(WebError::Unauthorized)?,
            IdentityMutation::ResetPassword {
                user_id: req.id,
                password: req
                    .new_password
                    .ok_or(WebError::BadRequest("New password is required".into()))?,
            },
        )
        .await?;
    Ok(WebResponse::ok(true))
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
    req: Json<ChangeUserStatus>,
    state: web::Data<Arc<AppState>>,
    ctx: RequestContext,
) -> WebResult<WebResponse<bool>> {
    state
        .gateway
        .authentication()
        .mutate(
            &ctx.principal.ok_or(WebError::Unauthorized)?,
            IdentityMutation::SetUserStatus(req.into_inner()),
        )
        .await?;
    Ok(WebResponse::ok(true))
}

/// Replace the complete explicit role membership, atomically with revocation.
async fn set_roles(
    params: Path<PathId>,
    ids: web::Json<Vec<i32>>,
    state: web::Data<Arc<AppState>>,
    ctx: RequestContext,
) -> WebResult<WebResponse<bool>> {
    state
        .gateway
        .authentication()
        .mutate(
            &ctx.principal.ok_or(WebError::Unauthorized)?,
            IdentityMutation::SetUserRoles {
                user_id: params.id,
                role_ids: ids.into_inner(),
            },
        )
        .await?;
    Ok(WebResponse::ok(true))
}

/// Retrieve the enabled canonical assignments shown by the role selection dialog.
async fn user_roles(params: Path<PathId>) -> WebResult<WebResponse<Vec<i32>>> {
    if !UserRepository::exists_by_id(params.id).await? {
        return Err(WebError::NotFound("User".into()));
    }
    let roles = ng_gateway_repository::role::RoleRepository::find_user_role_infos(params.id)
        .await?
        .unwrap_or_default();
    Ok(WebResponse::ok(
        roles.into_iter().map(|role| role.id).collect(),
    ))
}
