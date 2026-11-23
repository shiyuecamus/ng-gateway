mod policy;
pub(super) mod receiver;

use crate::extractors::{ValidatedJson, ValidatedPath, ValidatedQuery};
use crate::ingress::{ApiJsonLimits, RequestArrival, RequestJson};
use crate::{
    middleware::RequestContext,
    rbac::{has_any_role, has_permission, has_resource_operation, has_scope},
    AppState,
};
use actix_web::{http::Method, web};
use ng_gateway_common::{
    log::control::{self as log_control, LogOverrideScope},
    permission::NGPermChecker,
};
use ng_gateway_error::{rbac::RBACError, web::WebError, WebResult};
use ng_gateway_models::web::input::RequestInput;
use ng_gateway_models::{
    authentication::Permission,
    domain::{
        app::{AppInfo, AppPageParams, ChangeAppStatus, DeleteAppRequest, NewApp, UpdateApp},
        common::{PageResult, PathId},
        system_settings::{AppLogLevelView, AppLogOverrideView, SetAppLogLevelRequest, TtlRange},
    },
    entities::app::ActiveModel,
    enums::common::{EntityType, Operation},
    rbac::PermRule,
    rbac::SYSTEM_ADMIN_ROLE_CODE,
    web::WebResponse,
    PermChecker,
};
use ng_gateway_repository::app::AppRepository;
use ng_gateway_sdk::northward::model::QueuePolicy;
use std::sync::Arc;
use tracing::{info, instrument};

pub(super) const ROUTER_PREFIX: &str = "/northward-app";

/// The original app list, detail, and scoped observation authority.
pub(super) fn read_permission() -> Permission {
    Permission::Any(vec![
        Permission::AnyRole(vec![SYSTEM_ADMIN_ROLE_CODE.into()]),
        Permission::Resource {
            resource: EntityType::App.to_string(),
            operation: Operation::Read.to_string(),
        },
        Permission::Scope("northward-app:read".into()),
    ])
}

/// The original app update and activation authority, also used by scoped queue edits.
pub(super) fn write_permission() -> Permission {
    Permission::Any(vec![
        Permission::AnyRole(vec![SYSTEM_ADMIN_ROLE_CODE.into()]),
        Permission::Resource {
            resource: EntityType::App.to_string(),
            operation: Operation::Write.to_string(),
        },
        Permission::Scope("northward-app:write".into()),
    ])
}

/// Original authority for adding a new application.
pub(super) fn create_permission() -> Permission {
    Permission::Any(vec![
        Permission::AnyRole(vec![SYSTEM_ADMIN_ROLE_CODE.into()]),
        Permission::Resource {
            resource: EntityType::App.to_string(),
            operation: Operation::Create.to_string(),
        },
        Permission::Scope("northward-app:create".into()),
    ])
}

/// Configure northward app routes
pub(crate) fn configure_routes(cfg: &mut web::ServiceConfig, limits: ApiJsonLimits) {
    cfg.service(
        web::resource("")
            .app_data(limits.app_configuration)
            .route(web::post().to(create))
            .route(web::put().to(update)),
    )
    .route("/list", web::get().to(list))
    .route("/page", web::get().to(page))
    .route("/detail/{id}", web::get().to(get_by_id))
    .route("/change-status", web::put().to(change_status))
    .route("/{id}", web::delete().to(delete))
    .route("/{id}/log-level", web::get().to(get_app_log_level))
    .route("/{id}/log-level", web::put().to(set_app_log_level))
    .route("/{id}/log-level", web::delete().to(clear_app_log_level));
}

/// Initialize RBAC rules for northward app module
#[inline]
#[instrument(name = "init-northward-app-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &NGPermChecker,
) -> WebResult<(), RBACError> {
    info!("Initializing northward app module RBAC rules...");

    let rules: Vec<(Method, String, Box<dyn PermRule>)> = vec![
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/list"),
            Box::new(has_permission(read_permission())),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/page"),
            Box::new(has_permission(read_permission())),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/detail/{{id}}"),
            Box::new(has_permission(read_permission())),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}"),
            Box::new(has_permission(create_permission())),
        ),
        (
            Method::PUT,
            format!("{router_prefix}{ROUTER_PREFIX}"),
            Box::new(has_permission(write_permission())),
        ),
        (
            Method::DELETE,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::App, Operation::Delete)?)
                .or(has_scope("northward-app:delete")?),
        ),
        (
            Method::PUT,
            format!("{router_prefix}{ROUTER_PREFIX}/change-status"),
            Box::new(has_permission(write_permission())),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}/log-level"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::App, Operation::Read)?)
                .or(has_scope("northward-app:read")?),
        ),
        (
            Method::PUT,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}/log-level"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::App, Operation::Write)?)
                .or(has_scope("northward-app:write")?),
        ),
        (
            Method::DELETE,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}/log-level"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::App, Operation::Write)?)
                .or(has_scope("northward-app:write")?),
        ),
    ];

    for (method, path, rule) in rules {
        perm_checker.register(method, path, rule).await?;
    }

    info!("Northward app module RBAC rules initialized successfully");
    Ok(())
}

/// Receive the complete list before querying any runtime connection state.
pub async fn list(
    state: web::Data<Arc<AppState>>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<Vec<AppInfo>>>>> {
    let input = arrival.fixed(())?;
    let selected = match AppRepository::list(input.storage_credit()).await {
        Ok(value) => value,
        Err(error) => return Ok(input.map(|()| Err(receiver::failure(error)))),
    };
    let manager = state.gateway.northward_manager();
    Ok(receiver::receive_list(selected, input, manager.as_ref()))
}

/// Receive joined page rows before preserving the original runtime enrichment order.
pub async fn page(
    params: ValidatedQuery<AppPageParams>,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<PageResult<AppInfo>>>> {
    let input = params.into_inner();
    let receiving = input.context();
    let selected = input
        .then(|params| async { AppRepository::page(params, receiving.storage_credit()).await })
        .await;
    match selected.transpose() {
        Ok(selected) => {
            let parts = selected.into_parts();
            let manager = state.gateway.northward_manager();
            receiver::receive_page(parts.value, parts.retention.wrap(()), manager.as_ref())
        }
        Err(error) => error.map(|error| Err(receiver::failure(error))),
    }
}

/// Preserve NORTHWARD_APP absence while retaining all native receiving errors.
pub async fn get_by_id(
    req: ValidatedPath<PathId>,
    state: web::Data<Arc<AppState>>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<AppInfo>>>> {
    let input = arrival.fixed(())?;
    let selected = match AppRepository::detail(req.id, input.storage_credit()).await {
        Ok(Some(value)) => value,
        Ok(None) => return Ok(input.map(|()| Err(WebError::NotFound(EntityType::App.to_string())))),
        Err(error) => return Ok(input.map(|()| Err(receiver::failure(error)))),
    };
    let manager = state.gateway.northward_manager();
    Ok(receiver::receive_detail(selected, input, manager.as_ref()))
}

/// Create a new northward app
pub async fn create(
    app: ValidatedJson<NewApp>,
    context: RequestContext,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = app.into_inner();
    if let Err(error) = state
        .validator
        .validate_input(&input, Operation::Create, |value| {
            ActiveModel::try_from(value).map_err(|error| WebError::BadRequest(error.to_string()))
        })
        .await
    {
        return input.map(|_| Err(error));
    }
    let Some(principal) = context.principal else {
        return input.map(|_| Err(WebError::Unauthorized));
    };
    let grant = if input.queue_policy == QueuePolicy::default() {
        None
    } else {
        match crate::api::boot::system::resource_quotas::app_queue::initial_policy_grant(
            &state, &principal,
        )
        .await
        {
            Ok(grant) => Some(grant),
            Err(error) => return input.map(|_| Err(error)),
        }
    };
    state.gateway.create_app(input, grant).await.map(|result| {
        result
            .map(|()| WebResponse::ok(true))
            .map_err(WebError::from)
    })
}

/// Update northward app information
pub async fn update(
    app: ValidatedJson<UpdateApp>,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = app.into_inner();
    if let Err(error) = state
        .validator
        .validate_input(&input, Operation::Write, |value| {
            ActiveModel::try_from(value).map_err(|error| WebError::BadRequest(error.to_string()))
        })
        .await
    {
        return input.map(|_| Err(error));
    }
    state.gateway.update_app(input).await.map(|result| {
        result
            .map(|()| WebResponse::ok(true))
            .map_err(WebError::from)
    })
}

/// Delete northward app
pub async fn delete(
    params: ValidatedPath<PathId>,
    request: ValidatedQuery<DeleteAppRequest>,
    state: web::Data<Arc<AppState>>,
) -> WebResult<RequestInput<WebResult<WebResponse<bool>>>> {
    let input = request
        .into_inner()
        .map(|request| (params.id, request.expected_revision));
    Ok(state.gateway.delete_app(input).await.map(|result| {
        result
            .map(|()| WebResponse::ok(true))
            .map_err(WebError::from)
    }))
}

/// Change northward app status
pub async fn change_status(
    payload: ValidatedJson<ChangeAppStatus>,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    state
        .gateway
        .change_app_status(payload.into_inner())
        .await
        .map(|result| {
            result
                .map(|()| WebResponse::ok(true))
                .map_err(WebError::from)
        })
}

#[inline]
async fn build_app_log_level_view(id: i32) -> Result<AppLogLevelView, WebError> {
    // Validate app exists.
    AppRepository::find_by_id(id)
        .await?
        .ok_or(WebError::NotFound(EntityType::App.to_string()))?;

    let rt = log_control::global().ok_or(WebError::InternalError(
        "Log control runtime is not initialized".to_string(),
    ))?;
    let overrides = rt.overrides();
    let effective = overrides.effective_app_level(id);
    let lease = overrides.active_scope_lease(LogOverrideScope::App(id));
    let s = rt.settings();

    Ok(AppLogLevelView {
        app_id: id,
        effective,
        r#override: lease.map(|l| AppLogOverrideView {
            level: l.level,
            ttl_ms: l.ttl_ms,
            expires_at_ms: l.expires_at_ms,
        }),
        ttl: TtlRange {
            min_ms: s.override_min_ttl_ms,
            max_ms: s.override_max_ttl_ms,
            default_ms: s.override_default_ttl_ms,
        },
    })
}

#[instrument(name = "get-app-log-level", skip_all)]
pub async fn get_app_log_level(
    params: ValidatedPath<PathId>,
) -> WebResult<WebResponse<AppLogLevelView>> {
    let id = params.id;
    Ok(WebResponse::ok(build_app_log_level_view(id).await?))
}

#[instrument(name = "set-app-log-level", skip_all)]
pub async fn set_app_log_level(
    params: ValidatedPath<PathId>,
    req: RequestJson<SetAppLogLevelRequest>,
) -> WebResult<WebResponse<AppLogLevelView>> {
    let id = params.id;
    let req = req.into_inner();

    // Validate app exists (avoid leaking overrides for invalid ids).
    AppRepository::find_by_id(id)
        .await?
        .ok_or(WebError::NotFound(EntityType::App.to_string()))?;

    let rt = log_control::global().ok_or(WebError::InternalError(
        "Log control runtime is not initialized".to_string(),
    ))?;
    let s = rt.settings();
    let ttl = req.ttl_ms.unwrap_or(s.override_default_ttl_ms);
    s.validate_override_ttl_ms(ttl)
        .map_err(|e| WebError::BadRequest(e.to_string()))?;

    rt.overrides()
        .set_temporary_override(LogOverrideScope::App(id), req.level, ttl);

    Ok(WebResponse::ok(build_app_log_level_view(id).await?))
}

#[instrument(name = "clear-app-log-level", skip_all)]
pub async fn clear_app_log_level(
    params: ValidatedPath<PathId>,
) -> WebResult<WebResponse<AppLogLevelView>> {
    let id = params.id;

    AppRepository::find_by_id(id)
        .await?
        .ok_or(WebError::NotFound(EntityType::App.to_string()))?;

    let rt = log_control::global().ok_or(WebError::InternalError(
        "Log control runtime is not initialized".to_string(),
    ))?;
    rt.overrides().clear_scope(LogOverrideScope::App(id));

    Ok(WebResponse::ok(build_app_log_level_view(id).await?))
}

#[cfg(test)]
#[path = "../../../tests/unit/api/boot/app/app.rs"]
mod receiving_tests;
