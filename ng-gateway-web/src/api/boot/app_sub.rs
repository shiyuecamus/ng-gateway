mod ids;
mod receiver;

use crate::extractors::{ValidatedJson, ValidatedPath, ValidatedQuery};
use crate::ingress::RequestArrival;
use actix_web::{http::Method, web};
use ng_gateway_common::permission::NGPermChecker;
use ng_gateway_error::{rbac::RBACError, WebResult};
use ng_gateway_models::web::input::RequestInput;
use ng_gateway_models::{
    domain::{
        app_sub::{
            AppSubInfo, AppSubPageParams, ChannelDeviceTree, DeviceTreeNode, NewAppSub,
            UpdateAppSub,
        },
        common::{PageResult, PathId},
    },
    enums::common::{EntityType, Operation},
    rbac::PermRule,
    rbac::SYSTEM_ADMIN_ROLE_CODE,
    web::WebResponse,
    PermChecker,
};
use ng_gateway_repository::{app_sub::AppSubRepository, channel::ChannelRepository};
use sea_orm::DatabaseConnection;
use std::{sync::Arc, time::Instant};
use tracing::{info, instrument};

use crate::{
    rbac::{has_any_role, has_resource_operation, has_scope},
    AppState,
};

pub(super) const ROUTER_PREFIX: &str = "/northward-sub";

/// Configure northward subscription routes
pub(crate) fn configure_routes(cfg: &mut web::ServiceConfig) {
    cfg.route("", web::post().to(create))
        .route("", web::put().to(update))
        .route("/list", web::get().to(list))
        .route("/page", web::get().to(page))
        .route("/device-tree", web::get().to(device_tree))
        .route("/{id}", web::delete().to(delete));
}

/// Initialize RBAC rules for northward subscription module
#[inline]
#[instrument(name = "init-northward-sub-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &NGPermChecker,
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
/// Retrieve all northward subscriptions
async fn list(
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<Vec<AppSubInfo>>>>> {
    let input = arrival.fixed(())?;
    let snapshot = match AppSubRepository::list(input.storage_credit()).await {
        Ok(snapshot) => snapshot,
        Err(error) => return Ok(input.map(|()| Err(receiver::failure(error)))),
    };
    Ok(receiver::receive_list(snapshot, input))
}

/// Retrieve paginated list of northward subscriptions
async fn page(
    params: ValidatedQuery<AppSubPageParams>,
) -> RequestInput<WebResult<WebResponse<PageResult<AppSubInfo>>>> {
    let input = params.into_inner();
    let receiving = input.context();
    let result = input
        .then(|params| async { AppSubRepository::page(params, receiving.storage_credit()).await })
        .await;
    match result.transpose() {
        Ok(snapshot) => {
            let parts = snapshot.into_parts();
            receiver::receive_page(parts.value, parts.retention.wrap(()))
        }
        Err(error) => error.map(|error| Err(receiver::failure(error))),
    }
}

/// Retrieve channel-device tree for subscription scope selection
async fn device_tree() -> WebResult<WebResponse<Vec<ChannelDeviceTree>>> {
    let start = Instant::now();
    let tree = ChannelRepository::find_with_devices::<DatabaseConnection>(None)
        .await?
        .into_iter()
        .map(|(channel, devices)| ChannelDeviceTree {
            id: channel.id,
            name: channel.name,
            devices: devices
                .into_iter()
                .map(|device| DeviceTreeNode {
                    id: device.id,
                    name: device.device_name,
                })
                .collect(),
        })
        .collect();
    let elapsed = start.elapsed();
    tracing::info!(?elapsed, "device_tree built");
    Ok(WebResponse::ok(tree))
}

/// Create northward subscriptions (batch)
pub async fn create(
    sub: ValidatedJson<NewAppSub>,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    state
        .gateway
        .create_sub(sub.into_inner())
        .await
        .map(|result| {
            Ok(match result {
                Ok(()) => WebResponse::ok(true),
                Err(error) => WebResponse::error(&error.to_string()),
            })
        })
}

/// Update northward subscriptions (batch)
pub async fn update(
    sub: ValidatedJson<UpdateAppSub>,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    state
        .gateway
        .update_sub(sub.into_inner())
        .await
        .map(|result| {
            Ok(match result {
                Ok(()) => WebResponse::ok(true),
                Err(error) => WebResponse::error(&error.to_string()),
            })
        })
}

/// Delete northward subscription
pub async fn delete(
    params: ValidatedPath<PathId>,
    state: web::Data<Arc<AppState>>,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<WebResponse<bool>>>> {
    let input = arrival.fixed(params.id)?;
    Ok(state.gateway.delete_sub(input).await.map(|result| {
        Ok(match result {
            Ok(()) => WebResponse::ok(true),
            Err(error) => WebResponse::error(&error.to_string()),
        })
    }))
}

#[cfg(test)]
#[path = "../../../tests/unit/api/boot/app_sub/app_sub.rs"]
mod receiving_tests;
