//! Role management API endpoints
pub(super) mod receiver;

use crate::{
    extractors::{query::page_window, ValidatedJson, ValidatedPath, ValidatedQuery},
    ingress::{
        decode::{copy_for_validation, Decode},
        ApiJsonLimits, RequestArrival, RequestJson,
    },
    middleware::RequestContext,
    rbac::{has_any_role, has_resource_operation, has_scope},
    response::{error::WebError, WebResponse, WebResult},
    ManagementServices,
};
use actix_web::{
    http::Method,
    web::{self},
};
use ng_gateway_contracts::management::role::{RolePageRequest, RolePageView};
use ng_gateway_domain::{
    authentication::{IdentityMutation, RolePermission},
    domain::{
        common::PathId,
        role::{ChangeRoleStatus, NewRole, RoleInfo, RolePageQuery, UpdateRole},
    },
    enums::common::{EntityType, Operation},
    error::{rbac::RBACError, storage::StorageError},
    lifecycle::ApplicationReadiness,
    ports::role::{RoleCodeConflicts, RoleCodeProbe, RoleReader, RoleRows, RoleSelection},
    rbac::{PermRule, SYSTEM_ADMIN_ROLE_CODE},
    web::input::RequestInput,
    PermChecker,
};
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use std::sync::Arc;
use tracing::{info, instrument};

pub(super) const ROUTER_PREFIX: &str = "/role";

/// Role reads from the same repository and readiness as the installed Web server.
pub(crate) struct RoleReads {
    repository: Arc<dyn RoleReader>,
    readiness: Shared<dyn ApplicationReadiness>,
}

impl RoleReads {
    /// Share the original installed repository across workers.
    pub(crate) fn new(
        repository: Arc<dyn RoleReader>,
        readiness: Shared<dyn ApplicationReadiness>,
    ) -> Self {
        Self {
            repository,
            readiness,
        }
    }

    /// Consume the borrowed projection within the request's original domain.
    pub(super) async fn receive<T>(
        &self,
        request: RequestInput<RoleSelection>,
        render: impl Fn(&dyn RoleRows, RequestInput<()>) -> RequestInput<WebResult<T>>,
    ) -> RequestInput<WebResult<T>> {
        if !self.readiness.is_ready() {
            return request.map(|_| Err(StorageError::StorageUnavailable.into()));
        }
        let parts = request.into_parts();
        let input = parts.retention.wrap(());
        let selection = parts.value;
        let detail = matches!(&selection, RoleSelection::Detail(_));
        let mut response = None;
        let result = self
            .repository
            .read(selection, input.storage_credit(), &mut |snapshot| {
                response = Some(match snapshot {
                    Some(rows) => render(rows, input.context()),
                    None if detail => input
                        .context()
                        .map(|()| Err(WebError::NotFound(EntityType::Role.to_string()))),
                    None => input
                        .context()
                        .map(|()| Err(StorageError::StorageUnavailable.into())),
                });
            })
            .await;
        match result {
            Err(error) => input.map(|()| Err(receiver::failure(error))),
            Ok(()) => response
                .unwrap_or_else(|| input.map(|()| Err(StorageError::StorageUnavailable.into()))),
        }
    }
}

/// Check role codes through the installed identity store.
pub(crate) struct RoleCodePreflight {
    codes: Arc<dyn RoleCodeConflicts>,
    readiness: Shared<dyn ApplicationReadiness>,
}

impl RoleCodePreflight {
    /// Retain the installed conflict reader and the process that admits the request.
    pub(crate) fn new(
        codes: Arc<dyn RoleCodeConflicts>,
        readiness: Shared<dyn ApplicationReadiness>,
    ) -> Self {
        Self { codes, readiness }
    }

    /// Retain the admitted full input while checking its exact role code.
    async fn validate<T: Decode>(
        &self,
        input: &RequestInput<T>,
        select: impl for<'role> FnOnce(&'role T) -> RoleCodeProbe<'role>,
    ) -> WebResult<()> {
        let copied = copy_for_validation(input)?;
        if !self.readiness.is_ready() {
            return Err(StorageError::StorageUnavailable.into());
        }
        if self.codes.conflicts(select(&copied)).await? {
            return Err(WebError::BadRequest(
                "duplicate entity for code".to_string(),
            ));
        }
        Ok(())
    }
}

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
        "/change-status",
        web::put().to(crate::response::handler::RetainedHandler(change_status)),
    )
    .service(
        web::resource("/{id}/permissions")
            .app_data(limits.permissions)
            .route(web::put().to(crate::response::handler::RetainedHandler(set_permissions))),
    )
    .route(
        "/{id}",
        web::delete().to(crate::response::handler::RetainedHandler(delete)),
    );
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
#[instrument(name = "init-role-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &dyn PermChecker,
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
    reads: web::Data<RoleReads>,
) -> WebResult<RequestInput<WebResult<WebResponse<Vec<RoleInfo>>>>> {
    let input = arrival.fixed(())?.map(|()| RoleSelection::List);
    Ok(reads
        .receive(input, receiver::receive_records)
        .await
        .map(|rows| rows.map(WebResponse::ok)))
}

/// Retrieve paginated list of roles
///
/// # Endpoint
/// `GET /api/role/page`
///
/// # Parameters
/// Accepts `page` and `page_size`, which default to 1 and 50. The maximum page
/// size is 500. Optional filters are `name`, `code`, `status`, `start_time`, and
/// `end_time`. Invalid syntax returns 400 and values outside the window return 422.
///
/// # Authorization
/// Requires either:
/// - `system_admin` role, OR
/// - Role read permission on the Role resource type
///
/// # Returns
/// A `RolePageView` payload with the total encoded as an unsigned decimal string.
async fn page(
    params: ValidatedQuery<RolePageRequest>,
    reads: web::Data<RoleReads>,
) -> RequestInput<WebResult<WebResponse<RolePageView>>> {
    let parts = params.into_inner().into_parts();
    match page_query(parts.value, parts.retention.storage_credit()) {
        Ok(query) => {
            reads
                .receive(
                    parts.retention.wrap(RoleSelection::Page(query)),
                    receiver::receive_page,
                )
                .await
        }
        Err(error) => parts.retention.wrap(Err(error)),
    }
}

/// Validate the window while keeping the request's original receiving lease.
pub(super) fn page_query(
    params: RolePageRequest,
    receiving: &DataLease,
) -> WebResult<RolePageQuery> {
    Ok(RolePageQuery {
        window: page_window(params.window(), receiving)?,
        name: params.name,
        code: params.code,
        status: params.status,
        start_time: params.start_time,
        end_time: params.end_time,
    })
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
/// - `WebResult<WebResponse<RoleInfo>>`: Role details on success
///
/// # Errors
/// - Not Found (404): When role is not found
async fn get_by_id(
    params: ValidatedPath<PathId>,
    arrival: RequestArrival,
    reads: web::Data<RoleReads>,
) -> WebResult<RequestInput<WebResult<WebResponse<RoleInfo>>>> {
    let input = arrival
        .fixed(())?
        .map(|()| RoleSelection::Detail(params.id));
    Ok(reads
        .receive(input, receiver::receive_role)
        .await
        .map(|role| role.map(WebResponse::ok)))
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
    state: web::Data<ManagementServices>,
    codes: web::Data<RoleCodePreflight>,
    ctx: RequestContext,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = role.into_inner();
    if let Err(error) = codes
        .validate(&input, |value| RoleCodeProbe::Create(&value.code))
        .await
    {
        return input.map(|_| Err(error));
    }
    let principal = match ctx.principal {
        Some(principal) => principal,
        None => return input.map(|_| Err(WebError::Unauthorized)),
    };
    state
        .authentication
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
    state: web::Data<ManagementServices>,
    codes: web::Data<RoleCodePreflight>,
    ctx: RequestContext,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = role.into_inner();
    if let Err(error) = codes
        .validate(&input, |value| RoleCodeProbe::Update {
            id: value.id,
            code: &value.code,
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
        .authentication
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
    state: web::Data<ManagementServices>,
    ctx: RequestContext,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<bool>>>> {
    let principal = ctx.principal.ok_or(WebError::Unauthorized)?;
    let input = arrival.fixed(params.id)?.map(IdentityMutation::DeleteRole);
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
    state: web::Data<ManagementServices>,
    ctx: RequestContext,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = permissions.into_inner();
    let principal = match ctx.principal {
        Some(principal) => principal,
        None => return input.map(|_| Err(WebError::Unauthorized)),
    };
    state
        .authentication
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
