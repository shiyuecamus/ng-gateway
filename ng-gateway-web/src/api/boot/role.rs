//! Role management API endpoints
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
    authentication::{IdentityMutation, RolePermission},
    constants::SYSTEM_ADMIN_ROLE_CODE,
    domain::{
        common::{PageResult, PathId},
        role::{ChangeRoleStatus, NewRole, RoleInfo, RolePageParams, UpdateRole},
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
pub(crate) fn configure_routes(cfg: &mut web::ServiceConfig, limits: ApiJsonLimits) {
    cfg.route("", web::post().to(create))
        .route("", web::put().to(update))
        .route("/list", web::get().to(list))
        .route("/page", web::get().to(page))
        .route("/detail/{id}", web::get().to(get_by_id))
        .route("/change-status", web::put().to(change_status))
        .service(
            web::resource("/{id}/permissions")
                .app_data(limits.permissions)
                .route(web::put().to(set_permissions)),
        )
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
async fn list(
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<Vec<RoleInfo>>>>> {
    let input = arrival.fixed(())?;
    let snapshot = match RoleRepository::list(input.storage_credit()).await {
        Ok(value) => value,
        Err(error) => return Ok(input.map(|()| Err(receiver::failure(error)))),
    };
    Ok(receiver::receive_list(snapshot, input))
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
async fn page(
    params: ValidatedQuery<RolePageParams>,
) -> RequestInput<WebResult<WebResponse<PageResult<RoleInfo>>>> {
    let input = params.into_inner();
    let receiving = input.context();
    let result = input
        .then(|params| async { RoleRepository::page(params, receiving.storage_credit()).await })
        .await;
    match result.transpose() {
        Ok(snapshot) => {
            let parts = snapshot.into_parts();
            receiver::receive_page(parts.value, parts.retention.wrap(()))
        }
        Err(error) => error.map(|error| Err(receiver::failure(error))),
    }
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
async fn get_by_id(
    params: ValidatedPath<PathId>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<RoleInfo>>>> {
    let input = arrival.fixed(())?;
    let snapshot = match RoleRepository::detail(params.id, input.storage_credit()).await {
        Ok(Some(value)) => value,
        Ok(None) => {
            return Ok(input.map(|()| Err(WebError::NotFound(EntityType::Role.to_string()))))
        }
        Err(error) => return Ok(input.map(|()| Err(receiver::failure(error)))),
    };
    Ok(receiver::receive_detail(snapshot, input))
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
    role: ValidatedJson<NewRole>,
    state: web::Data<Arc<AppState>>,
    ctx: RequestContext,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = role.into_inner();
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
        .mutate(&principal, input.map(IdentityMutation::CreateRole))
        .await
        .map(|result| {
            result
                .map(|()| WebResponse::ok(true))
                .map_err(WebError::from)
        })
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
    role: ValidatedJson<UpdateRole>,
    state: web::Data<Arc<AppState>>,
    ctx: RequestContext,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = role.into_inner();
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
        .mutate(&principal, input.map(IdentityMutation::UpdateRole))
        .await
        .map(|result| {
            result
                .map(|()| WebResponse::ok(true))
                .map_err(WebError::from)
        })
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
    params: ValidatedPath<PathId>,
    state: web::Data<Arc<AppState>>,
    ctx: RequestContext,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<bool>>>> {
    let principal = ctx.principal.ok_or(WebError::Unauthorized)?;
    let input = arrival.fixed(params.id)?.map(IdentityMutation::DeleteRole);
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
    req: ValidatedJson<ChangeRoleStatus>,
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
        .mutate(&principal, input.map(IdentityMutation::SetRoleStatus))
        .await
        .map(|result| {
            result
                .map(|()| WebResponse::ok(true))
                .map_err(WebError::from)
        })
}

/// Replace declared permissions; all affected live consumers re-evaluate the committed revision.
async fn set_permissions(
    params: ValidatedPath<PathId>,
    permissions: RequestJson<Vec<RolePermission>>,
    state: web::Data<Arc<AppState>>,
    ctx: RequestContext,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = permissions.into_inner();
    let principal = match ctx.principal {
        Some(principal) => principal,
        None => return input.map(|_| Err(WebError::Unauthorized)),
    };
    state
        .gateway
        .authentication()
        .mutate(
            &principal,
            input.map(|values| IdentityMutation::SetRolePermissions {
                role_id: params.id,
                permissions: values,
            }),
        )
        .await
        .map(|result| {
            result
                .map(|()| WebResponse::ok(true))
                .map_err(WebError::from)
        })
}
