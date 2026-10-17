//! Role management API endpoints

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
    authentication::{IdentityMutation, RolePermission},
    constants::SYSTEM_ADMIN_ROLE_CODE,
    domain::prelude::{
        ChangeRoleStatus, NewRole, PageResult, PathId, RoleInfo, RolePageParams, UpdateRole,
    },
    enums::common::{EntityType, Operation},
    rbac::PermRule,
    web::WebResponse,
    PermChecker,
};
use ng_gateway_repository::role::RoleRepository;
use sea_orm::IntoActiveModel;
use std::sync::Arc;
use tracing::{info, instrument};

pub(super) const ROUTER_PREFIX: &str = "/role";

/// Configure role routes
///
/// # Description
/// Registers all role management endpoints with the Actix web service
///
/// # Routes
/// - GET `/list`: Retrieve a list of all roles
/// - GET `/page`: Retrieve paginated list of roles
/// - GET `/detail/{id}`: Retrieve role details by ID
/// - POST `/create`: Create a new role
/// - PUT `/update`: Update role information
/// - DELETE `/delete/{id}`: Delete role
/// - POST `/change-status`: Change role status
pub(crate) fn configure_routes(cfg: &mut web::ServiceConfig) {
    cfg.route("", web::post().to(create))
        .route("", web::put().to(update))
        .route("/list", web::get().to(list))
        .route("/page", web::get().to(page))
        .route("/detail/{id}", web::get().to(get_by_id))
        .route("/change-status", web::put().to(change_status))
        .route("/{id}/permissions", web::put().to(set_permissions))
        .route("/{id}", web::delete().to(delete));
}

/// Initialize RBAC rules for role module
///
/// # Description
/// Sets up role-based access control rules for the role management endpoints
///
/// # Parameters
/// - `router_prefix`: Base URL prefix for all routes
/// - `perm_checker`: Permission checker instance for registering rules
///
/// # Returns
/// - `WebResult<()>`: Success or error result
#[inline]
#[instrument(name = "init-role-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &NGPermChecker,
) -> WebResult<(), RBACError> {
    info!("Initializing role module RBAC rules...");

    let rules: Vec<(Method, String, Box<dyn PermRule>)> = vec![
        (
            Method::PUT,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}/permissions"),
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
                .or(has_resource_operation(EntityType::Role, Operation::Read)?)
                .or(has_scope("role:read")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/detail/{{id}}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::Role, Operation::Read)?)
                .or(has_scope("role:read")?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
        (
            Method::PUT,
            format!("{router_prefix}{ROUTER_PREFIX}"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
        (
            Method::DELETE,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
        (
            Method::PUT,
            format!("{router_prefix}{ROUTER_PREFIX}/change-status"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
    ];

    for (method, path, rule) in rules {
        perm_checker.register(method, path, rule).await?;
    }

    info!("Role module RBAC rules initialized successfully");
    Ok(())
}

/// Retrieve a list of all roles
///
/// # Endpoint
/// `GET /api/role/list`
///
/// # Authorization
/// Requires either `system_admin` or `tenant_admin` role
///
/// # Returns
/// - `WebResult<WebResponse<Vec<RoleInfo>>>`: List of all roles on success
///   or appropriate error response
async fn list() -> WebResult<WebResponse<Vec<RoleInfo>>> {
    Ok(WebResponse::ok(RoleRepository::find_all().await?))
}

/// Retrieve paginated list of roles
///
/// # Endpoint
/// `GET /api/role/page`
///
/// # Parameters
/// - Query parameters matching `RolePageParams` structure:
///   - page: page number
///   - pageSize: page size
///   - name: optional name filter
///   - code: optional code filter
///   - status: optional status filter
///
/// # Authorization
/// Requires either:
/// - `system_admin` role, OR
/// - Role read permission on the Role resource type
///
/// # Returns
/// - `WebResult<WebResponse<PageResult<RoleInfo>>>`: Paginated role list on success
///   or appropriate error response
async fn page(params: Query<RolePageParams>) -> WebResult<WebResponse<PageResult<RoleInfo>>> {
    Ok(WebResponse::ok(
        RoleRepository::page(params.into_inner()).await?,
    ))
}

/// Retrieve role details by ID
///
/// # Endpoint
/// `GET /api/role/detail/{id}`
///
/// # Authorization
/// Requires `system_admin` role
/// Role read permission on the Role resource type
///
/// # Returns
/// - `WebResult<WebResponse<RoleModel>>`: Role details on success
///
/// # Errors
/// - Not Found (404): When role is not found
async fn get_by_id(params: Path<PathId>) -> WebResult<WebResponse<RoleInfo>> {
    Ok(WebResponse::ok(
        RoleRepository::find_role_info(params.id)
            .await?
            .ok_or(WebError::NotFound(EntityType::Role.to_string()))?,
    ))
}

/// Create a new role
///
/// # Endpoint
/// `POST /api/role/create`
///
/// # Authorization
/// Requires `system_admin` role
/// Role create permission on the Role resource type
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: `true` on success, `false` on failure
///
/// # Errors
/// - Bad Request (400): When role data is invalid
async fn create(
    role: Json<NewRole>,
    state: web::Data<Arc<AppState>>,
    ctx: RequestContext,
) -> WebResult<WebResponse<bool>> {
    let role = role.into_inner();
    state
        .validator
        .validate(&role.clone().into_active_model(), Operation::Create)
        .await?;
    state
        .gateway
        .authentication()
        .mutate(
            &ctx.principal.ok_or(WebError::Unauthorized)?,
            IdentityMutation::CreateRole(role),
        )
        .await?;
    Ok(WebResponse::ok(true))
}

/// Update role information
///
/// # Endpoint
/// `PUT /api/role/update`
///
/// # Authorization
/// Requires `system_admin` role
/// Role write permission on the Role resource type
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: `true` on success, `false` on failure
///
/// # Errors
/// - Bad Request (400): When role data is invalid
/// - Not Found (404): When role is not found
async fn update(
    role: Json<UpdateRole>,
    state: web::Data<Arc<AppState>>,
    ctx: RequestContext,
) -> WebResult<WebResponse<bool>> {
    let role = role.into_inner();
    state
        .validator
        .validate(&role.clone().into_active_model(), Operation::Write)
        .await?;
    state
        .gateway
        .authentication()
        .mutate(
            &ctx.principal.ok_or(WebError::Unauthorized)?,
            IdentityMutation::UpdateRole(role),
        )
        .await?;
    Ok(WebResponse::ok(true))
}

/// Delete role
///
/// # Endpoint
/// `DELETE /api/role/delete/{id}`
///
/// # Authorization
/// Requires `system_admin` role
/// Role write permission on the Role resource type
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: `true` on success, `false` on failure
///
/// # Errors
/// - Not Found (404): When role is not found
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
            IdentityMutation::DeleteRole(params.id),
        )
        .await?;
    Ok(WebResponse::ok(true))
}

/// Change role status
///
/// # Endpoint
/// `POST /api/role/change-status`
///
/// # Authorization
/// Requires `system_admin` role or `tenant_admin` role
/// Role write permission on the Role resource type
///
/// # Returns
/// - `WebResult<WebResponse<bool>>`: `true` on success, `false` on failure
///
/// # Errors
/// - Not Found (404): When role is not found
async fn change_status(
    req: Json<ChangeRoleStatus>,
    state: web::Data<Arc<AppState>>,
    ctx: RequestContext,
) -> WebResult<WebResponse<bool>> {
    state
        .gateway
        .authentication()
        .mutate(
            &ctx.principal.ok_or(WebError::Unauthorized)?,
            IdentityMutation::SetRoleStatus(req.into_inner()),
        )
        .await?;
    Ok(WebResponse::ok(true))
}

/// Replace declared permissions; all affected live consumers re-evaluate the committed revision.
async fn set_permissions(
    params: Path<PathId>,
    permissions: web::Json<Vec<RolePermission>>,
    state: web::Data<Arc<AppState>>,
    ctx: RequestContext,
) -> WebResult<WebResponse<bool>> {
    state
        .gateway
        .authentication()
        .mutate(
            &ctx.principal.ok_or(WebError::Unauthorized)?,
            IdentityMutation::SetRolePermissions {
                role_id: params.id,
                permissions: permissions.into_inner(),
            },
        )
        .await?;
    Ok(WebResponse::ok(true))
}
