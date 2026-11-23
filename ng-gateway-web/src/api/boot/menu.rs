mod forest;
pub(super) mod receiver;

use super::role::receiver as role_receiver;
use crate::ingress::RequestArrival;
use forest::MenuResponse;
use ng_gateway_error::web::WebError;
use ng_gateway_models::web::input::RequestInput;

use actix_web::{http::Method, web};
use ng_gateway_common::permission::NGPermChecker;
use ng_gateway_error::{rbac::RBACError, WebResult};
use ng_gateway_models::{
    enums::common::Status, rbac::PermRule, rbac::SYSTEM_ADMIN_ROLE_CODE, PermChecker,
};
use ng_gateway_repository::{menu::MenuRepository, role::RoleRepository};
use tracing::{info, instrument};

use crate::{
    middleware::RequestContext,
    rbac::{authenticated, has_any_role},
};

pub(super) const ROUTER_PREFIX: &str = "/menu";

/// Configure menu routes
///
/// # Description
/// Registers all menu management endpoints with the Actix web service
///
/// # Routes
/// - GET `/all`: Retrieve all enabled menu trees
/// - GET `/accessable`: Retrieve authorized menu trees for the current user
pub(crate) fn configure_routes(cfg: &mut web::ServiceConfig) {
    cfg.route("/all", web::get().to(all_tree))
        .route("/accessable", web::get().to(accessable_tree));
}

/// Initialize RBAC rules for menu module
///
/// # Description
/// Sets up role-based access control rules for the menu management endpoints
///
/// # Parameters
/// - `router_prefix`: Base URL prefix for all routes
/// - `perm_checker`: Permission checker instance for registering rules
///
/// # Returns
/// - `WebResult<()>`: Success or error result
#[inline]
#[instrument(name = "init-menu-rbac", skip(router_prefix, perm_checker))]
pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &NGPermChecker,
) -> WebResult<(), RBACError> {
    info!("Initializing menu module RBAC rules...");

    let rules: Vec<(Method, String, Box<dyn PermRule>)> = vec![
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/accessable"),
            Box::new(authenticated()),
        ),
        (
            Method::GET,
            format!("{router_prefix}{ROUTER_PREFIX}/all"),
            Box::new(has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?),
        ),
    ];

    for (method, path, rule) in rules {
        perm_checker.register(method, path, rule).await?;
    }

    info!("Menu module RBAC rules initialized successfully");
    Ok(())
}

/// Retrieve all menu tree excluding specific paths
///
/// # Description
/// Decodes every enabled row, then excludes missing paths and paths containing `tenant-package`.
async fn all_tree(arrival: RequestArrival) -> WebResult<RequestInput<WebResult<MenuResponse>>> {
    let input = arrival.fixed(())?;
    let snapshot = match MenuRepository::with_status(Status::Enabled, input.storage_credit()).await
    {
        Ok(snapshot) => snapshot,
        Err(error) => return Ok(input.map(|()| Err(receiver::failure(error)))),
    };
    Ok(receiver::receive_all(snapshot, input))
}

/// Retrieve authorized menu tree for current user
///
/// # Description
/// Returns menu tree based on user's permissions and roles
async fn accessable_tree(
    ctx: RequestContext,
    arrival: RequestArrival,
) -> WebResult<RequestInput<WebResult<MenuResponse>>> {
    let principal = ctx.principal.ok_or(WebError::Unauthorized)?;
    let input = arrival.fixed(())?;
    let snapshot = match RoleRepository::assigned(principal.user_id, input.storage_credit()).await {
        Ok(snapshot) => snapshot,
        Err(error) => return Ok(input.map(|()| Err(role_receiver::failure(error)))),
    };
    let roles = match role_receiver::receive_records(snapshot, input).transpose() {
        Ok(value) => value,
        Err(error) => return Ok(error.map(Err)),
    };
    let ids = match role_receiver::role_ids(roles).transpose() {
        Ok(value) => value,
        Err(error) => return Ok(error.map(Err)),
    };
    let parts = ids.into_parts();
    // Even empty IDs execute the original Menu query; native argument copies have
    // their own original-domain receipt rather than borrowing this waiter's life.
    let snapshot = match MenuRepository::assigned(
        &parts.value,
        Status::Enabled,
        parts.retention.storage_credit(),
    )
    .await
    {
        Ok(snapshot) => snapshot,
        Err(error) => return Ok(parts.retention.wrap(Err(receiver::failure(error)))),
    };
    drop(parts.value);
    Ok(receiver::receive_accessible(
        snapshot,
        parts.retention.wrap(()),
    ))
}

#[cfg(test)]
#[path = "../../../tests/unit/api/boot/menu/menu.rs"]
mod receiving_tests;
