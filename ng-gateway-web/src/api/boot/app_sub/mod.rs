mod ids;
mod receiver;

use crate::{
    extractors::{query::page_window, ValidatedJson, ValidatedPath, ValidatedQuery},
    ingress::RequestArrival,
    rbac::{has_any_role, has_resource_operation, has_scope},
    response::{WebResponse, WebResult},
    ManagementServices,
};
use actix_web::{http::Method, web};
use ng_gateway_contracts::management::app_sub::{
    AppSubPageRequest, AppSubPageView, AppSubUpdateRequest, AppSubUpdateView,
};
use ng_gateway_domain::{
    domain::{
        app_sub::{AppSubInfo, AppSubPageQuery, AppSubUpdate, ChannelDeviceTree, NewAppSub},
        common::PathId,
    },
    enums::common::{EntityType, Operation},
    error::{rbac::RBACError, storage::StorageError},
    lifecycle::ApplicationReadiness,
    ports::app_sub::{AppSubRead, AppSubReader, AppSubRows},
    rbac::{PermRule, SYSTEM_ADMIN_ROLE_CODE},
    web::input::RequestInput,
    PermChecker,
};
use ng_gateway_runtime::{admission::DataLease, allocation::Shared};
use std::{sync::Arc, time::Instant};
use tracing::{info, instrument};

pub(super) const ROUTER_PREFIX: &str = "/northward-sub";

/// Subscription reads sharing the installed repository and application readiness.
pub(crate) struct AppSubReads {
    repository: Arc<dyn AppSubReader>,
    readiness: Shared<dyn ApplicationReadiness>,
}

impl AppSubReads {
    /// Bind reads to the same installation and readiness as the HTTP server.
    pub(crate) fn new(
        repository: Arc<dyn AppSubReader>,
        readiness: Shared<dyn ApplicationReadiness>,
    ) -> Self {
        Self {
            repository,
            readiness,
        }
    }

    async fn receive<T>(
        &self,
        request: RequestInput<AppSubRead>,
        render: impl Fn(&dyn AppSubRows, RequestInput<()>) -> RequestInput<WebResult<T>>,
    ) -> RequestInput<WebResult<T>> {
        if !self.readiness.is_ready() {
            return request.map(|_| Err(StorageError::StorageUnavailable.into()));
        }
        let parts = request.into_parts();
        let input = parts.retention.wrap(());
        let mut response = None;
        let outcome = self
            .repository
            .read(parts.value, input.storage_credit(), &mut |rows| {
                response = Some(render(rows, input.context()));
            })
            .await;
        match outcome {
            Err(error) => input.map(|()| Err(receiver::failure(error))),
            Ok(()) => response
                .unwrap_or_else(|| input.map(|()| Err(StorageError::StorageUnavailable.into()))),
        }
    }
}

/// Configure northward subscription routes
pub(crate) fn configure_routes(cfg: &mut web::ServiceConfig) {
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
    .route("/device-tree", web::get().to(device_tree))
    .route(
        "/{id}",
        web::delete().to(crate::response::handler::RetainedHandler(delete)),
    );
}

/// Initialize RBAC rules for northward subscription module
#[instrument(name = "init-northward-sub-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &dyn PermChecker,
) -> WebResult<(), RBACError> {
    info!("Initializing northward subscription module RBAC rules...");

    let rules: Vec<(Method, String, Box<dyn PermRule>)> = vec![
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/list"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/page"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::App, Operation::Read)?)
                .or(has_scope("northward-sub:read")?),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/device-tree"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::App, Operation::Read)?)
                .or(has_scope("northward-sub:read")?),
        ),
        (
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::App, Operation::Create)?)
                .or(has_scope("northward-sub:create")?),
        ),
        (
            Method::PUT,
            format!("{router_prefix}{ROUTER_PREFIX}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::App, Operation::Write)?)
                .or(has_scope("northward-sub:write")?),
        ),
        (
            Method::DELETE,
            format!("{router_prefix}{ROUTER_PREFIX}/{{id}}"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::App, Operation::Delete)?)
                .or(has_scope("northward-sub:delete")?),
        ),
    ];

    for (method, path, rule) in rules {
        perm_checker.register(method, path, rule).await?;
    }

    info!("Northward subscription module RBAC rules initialized successfully");
    Ok(())
}
/// Retrieve all northward subscriptions.
async fn list(
    arrival: RequestArrival,
    reads: web::Data<AppSubReads>,
) -> WebResult<RequestInput<WebResult<WebResponse<Vec<AppSubInfo>>>>> {
    let input = arrival.fixed(())?.map(|()| AppSubRead::List);
    Ok(reads.receive(input, receiver::receive_list).await)
}

/// Retrieve a subscription page with an optional exact app_id filter.
async fn page(
    params: ValidatedQuery<AppSubPageRequest>,
    reads: web::Data<AppSubReads>,
) -> RequestInput<WebResult<WebResponse<AppSubPageView>>> {
    let parts = params.into_inner().into_parts();
    match page_query(parts.value, parts.retention.storage_credit()) {
        Ok(query) => {
            reads
                .receive(
                    parts.retention.wrap(AppSubRead::Page(query)),
                    receiver::receive_page,
                )
                .await
        }
        Err(error) => parts.retention.wrap(Err(error)),
    }
}

/// Validate the window before opening a database connection.
fn page_query(params: AppSubPageRequest, receiving: &DataLease) -> WebResult<AppSubPageQuery> {
    Ok(AppSubPageQuery {
        window: page_window(params.window(), receiving)?,
        app_id: params.app_id,
    })
}

/// Retrieve channel-device tree for subscription scope selection
async fn device_tree(
    reads: web::Data<AppSubReads>,
) -> WebResult<WebResponse<Vec<ChannelDeviceTree>>> {
    let start = Instant::now();
    if !reads.readiness.is_ready() {
        return Err(StorageError::StorageUnavailable.into());
    }
    let tree = reads.repository.device_tree().await?;
    let elapsed = start.elapsed();
    tracing::info!(?elapsed, "device_tree built");
    Ok(WebResponse::ok(tree))
}

/// Create northward subscriptions (batch)
pub async fn create(
    sub: ValidatedJson<NewAppSub>,
    state: web::Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    state
        .app_subscriptions
        .create_sub(sub.into_inner())
        .await
        .map(|result| {
            Ok(match result {
                Ok(()) => WebResponse::ok(true),
                Err(error) => WebResponse::error(&error.to_string()),
            })
        })
}

/// Apply the supplied changes to one northward subscription.
pub async fn update(
    sub: ValidatedJson<AppSubUpdateRequest>,
    state: web::Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<AppSubUpdateView>>> {
    let sub = sub.into_inner().map(|request| AppSubUpdate {
        id: request.id,
        all_devices: request.all_devices,
        device_ids: request.device_ids,
        priority: request.priority,
    });
    state.app_subscriptions.update_sub(sub).await.map(|result| {
        Ok(match result {
            Ok(()) => WebResponse::ok(AppSubUpdateView(true)),
            Err(error) => WebResponse::error(&error.to_string()),
        })
    })
}

/// Delete northward subscription
pub async fn delete(
    params: ValidatedPath<PathId>,
    state: web::Data<ManagementServices>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<bool>>>> {
    let input = arrival.fixed(params.id)?;
    Ok(state
        .app_subscriptions
        .delete_sub(input)
        .await
        .map(|result| {
            Ok(match result {
                Ok(()) => WebResponse::ok(true),
                Err(error) => WebResponse::error(&error.to_string()),
            })
        }))
}

#[cfg(test)]
#[path = "../../../../tests/unit/api/boot/app_sub/app_sub/mod.rs"]
mod receiving_tests;
