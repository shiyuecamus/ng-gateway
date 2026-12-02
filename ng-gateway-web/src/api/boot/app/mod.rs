mod policy;
pub(super) mod receiver;

use crate::{
    extractors::{query::page_window, ValidatedJson, ValidatedPath, ValidatedQuery},
    ingress::{decode::copy_for_validation, ApiJsonLimits, RequestArrival, RequestJson},
    middleware::RequestContext,
    rbac::{has_any_role, has_permission, has_resource_operation, has_scope},
    response::{error::WebError, WebResponse, WebResult},
    ManagementServices, ScopedLogService,
};
use actix_web::{http::Method, web};
use ng_gateway_contracts::management::app::{
    AppDeleteRequest, AppDeleteView, AppPageRequest, AppPageView,
};
use ng_gateway_domain::{
    authentication::Permission,
    domain::{
        app::{AppInfo, AppPageQuery, ChangeAppStatus, NewApp, UpdateApp},
        common::PathId,
        system_settings::{AppLogLevelView, AppLogOverrideView, SetAppLogLevelRequest},
    },
    enums::common::{EntityType, Operation},
    error::{rbac::RBACError, storage::StorageError, StorageResult},
    lifecycle::ApplicationReadiness,
    ports::{
        app::AppReferenceReader,
        app_read::{AppRead, AppReader},
        logging::LogOverrideScope,
    },
    rbac::{PermRule, SYSTEM_ADMIN_ROLE_CODE},
    web::input::RequestInput,
    PermChecker,
};
use ng_gateway_runtime::allocation::Shared;
use ng_gateway_sdk::northward::model::QueuePolicy;
use std::sync::Arc;
use tracing::{info, instrument};

pub(super) const ROUTER_PREFIX: &str = "/northward-app";

/// Original application readiness and the installed application read port.
pub(crate) struct AppReads {
    repository: Arc<dyn AppReader>,
    references: Arc<dyn AppReferenceReader>,
    readiness: Shared<dyn ApplicationReadiness>,
}

impl AppReads {
    /// Bind the installed read port to the HTTP server's application readiness.
    pub(crate) fn new(
        repository: Arc<dyn AppReader>,
        references: Arc<dyn AppReferenceReader>,
        readiness: Shared<dyn ApplicationReadiness>,
    ) -> Self {
        Self {
            repository,
            references,
            readiness,
        }
    }

    /// Query application references subject to the original HTTP readiness.
    pub(super) async fn references_plugin(&self, plugin_id: i32) -> StorageResult<bool> {
        if !self.readiness.is_ready() {
            return Err(StorageError::StorageUnavailable);
        }
        self.references.references_plugin(plugin_id).await
    }

    /// Decode the installed snapshot while the physical row receipts are still retained.
    pub(super) async fn read(
        &self,
        selection: AppRead,
        input: RequestInput<()>,
    ) -> receiver::Received {
        if !self.readiness.is_ready() {
            return receiver::Received::failed(input, StorageError::StorageUnavailable.into());
        }
        let page = matches!(&selection, AppRead::Page(_));
        let mut result = None;
        let verdict = self
            .repository
            .read(selection, &input, &mut |rows| {
                result = Some(receiver::Received::from_snapshot(
                    rows,
                    input.context(),
                    page,
                ));
            })
            .await;
        match verdict {
            Ok(true) => result.unwrap_or_else(|| {
                receiver::Received::failed(input, StorageError::StorageUnavailable.into())
            }),
            Ok(false) => {
                receiver::Received::failed(input, WebError::NotFound(EntityType::App.to_string()))
            }
            Err(error) => receiver::Received::failed(input, receiver::failure(error)),
        }
    }
}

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
            .route(web::post().to(crate::response::handler::RetainedHandler(create)))
            .route(web::put().to(crate::response::handler::RetainedHandler(update))),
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
    .route(
        "/{id}",
        web::delete().to(crate::response::handler::RetainedHandler(delete)),
    )
    .route("/{id}/log-level", web::get().to(get_app_log_level))
    .route("/{id}/log-level", web::put().to(set_app_log_level))
    .route("/{id}/log-level", web::delete().to(clear_app_log_level));
}

/// Initialize RBAC rules for northward app module
#[instrument(name = "init-northward-app-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &dyn PermChecker,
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
    state: web::Data<ManagementServices>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<Vec<AppInfo>>>>> {
    let input = arrival.fixed(())?;
    let selected = state.app_reads.read(AppRead::List, input).await;
    let manager = &state.northward;
    Ok(receiver::receive_list(selected, manager.as_ref()))
}

/// Receive joined page rows before preserving the original runtime enrichment order.
pub async fn page(
    params: ValidatedQuery<AppPageRequest>,
    state: web::Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<AppPageView>>> {
    let input = params.into_inner();
    let window = match page_window(input.window(), input.storage_credit()) {
        Ok(window) => window,
        Err(error) => return input.map(|_| Err(error)),
    };
    let params = input
        .map(|params| AppPageQuery {
            window,
            name: params.name,
            plugin_id: params.plugin_id,
            status: params.status,
            start_time: params.start_time,
            end_time: params.end_time,
        })
        .into_parts();
    let selected = state
        .app_reads
        .read(AppRead::Page(params.value), params.retention.wrap(()))
        .await;
    let manager = &state.northward;
    receiver::receive_page(selected, manager.as_ref())
}

/// Preserve NORTHWARD_APP absence while retaining all native receiving errors.
pub async fn get_by_id(
    req: ValidatedPath<PathId>,
    state: web::Data<ManagementServices>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<AppInfo>>>> {
    let input = arrival.fixed(())?;
    let selected = state.app_reads.read(AppRead::Detail(req.id), input).await;
    let manager = &state.northward;
    Ok(receiver::receive_detail(selected, manager.as_ref()))
}

/// Create a new northward app
pub async fn create(
    app: ValidatedJson<NewApp>,
    context: RequestContext,
    state: web::Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = app.into_inner();
    if let Err(error) = copy_for_validation(&input).and_then(|checked| {
        checked
            .encoded_policies()
            .map(|_| ())
            .map_err(|error| WebError::BadRequest(error.to_string()))
    }) {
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
    state
        .app_commands
        .create_app(input, grant)
        .await
        .map(|result| {
            result
                .map(|()| WebResponse::ok(true))
                .map_err(WebError::from)
        })
}

/// Update northward app information
pub async fn update(
    app: ValidatedJson<UpdateApp>,
    state: web::Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = app.into_inner();
    if let Err(error) = copy_for_validation(&input).and_then(|checked| {
        checked
            .encoded_retry_policy()
            .map(|_| ())
            .map_err(|error| WebError::BadRequest(error.to_string()))
    }) {
        return input.map(|_| Err(error));
    }
    state.app_commands.update_app(input).await.map(|result| {
        result
            .map(|()| WebResponse::ok(true))
            .map_err(WebError::from)
    })
}

/// Delete northward app
pub async fn delete(
    params: ValidatedPath<PathId>,
    request: ValidatedQuery<AppDeleteRequest>,
    state: web::Data<ManagementServices>,
) -> WebResult<RequestInput<WebResult<WebResponse<AppDeleteView>>>> {
    let input = request
        .into_inner()
        .map(|request| (params.id, request.expected_revision));
    Ok(state.app_commands.delete_app(input).await.map(|result| {
        result
            .map(|()| WebResponse::ok(AppDeleteView(true)))
            .map_err(WebError::from)
    }))
}

/// Change northward app status
pub async fn change_status(
    payload: ValidatedJson<ChangeAppStatus>,
    state: web::Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    state
        .app_commands
        .change_app_status(payload.into_inner())
        .await
        .map(|result| {
            result
                .map(|()| WebResponse::ok(true))
                .map_err(WebError::from)
        })
}

async fn build_log_level_view(
    id: i32,
    logging: &ScopedLogService,
) -> Result<AppLogLevelView, WebError> {
    let target = LogOverrideScope::App(id);
    logging.require_target(target).await?;
    let scope = logging.control.scope_state(target);
    Ok(AppLogLevelView {
        app_id: id,
        effective: scope.effective,
        r#override: scope.active_override.map(|lease| AppLogOverrideView {
            level: lease.level,
            ttl_ms: lease.ttl_ms,
            expires_at_ms: lease.expires_at_ms,
        }),
        ttl: scope.ttl,
    })
}

#[instrument(name = "get-app-log-level", skip_all)]
pub async fn get_app_log_level(
    params: ValidatedPath<PathId>,
    state: web::Data<ManagementServices>,
) -> WebResult<WebResponse<AppLogLevelView>> {
    let id = params.id;
    Ok(WebResponse::ok(
        build_log_level_view(id, &state.scoped_logging).await?,
    ))
}

#[instrument(name = "set-app-log-level", skip_all)]
pub async fn set_app_log_level(
    params: ValidatedPath<PathId>,
    req: RequestJson<SetAppLogLevelRequest>,
    state: web::Data<ManagementServices>,
) -> WebResult<WebResponse<AppLogLevelView>> {
    let id = params.id;
    let req = req.into_inner();

    let logging = &state.scoped_logging;
    let target = LogOverrideScope::App(id);
    logging.require_target(target).await?;
    logging
        .control
        .set_override(target, req.level, req.ttl_ms)
        .map_err(|e| WebError::BadRequest(e.to_string()))?;

    Ok(WebResponse::ok(build_log_level_view(id, logging).await?))
}

#[instrument(name = "clear-app-log-level", skip_all)]
pub async fn clear_app_log_level(
    params: ValidatedPath<PathId>,
    state: web::Data<ManagementServices>,
) -> WebResult<WebResponse<AppLogLevelView>> {
    let id = params.id;

    let logging = &state.scoped_logging;
    let target = LogOverrideScope::App(id);
    logging.require_target(target).await?;
    logging.control.clear_override(target);

    Ok(WebResponse::ok(build_log_level_view(id, logging).await?))
}

#[cfg(test)]
#[path = "../../../../tests/unit/api/boot/app/app/mod.rs"]
mod receiving_tests;
