//! Boot API routes
mod action;
mod app;
mod app_sub;
mod auth;
mod branding;
mod certificate;
mod channel;
mod channel_capability;
mod control;
mod device;
mod driver;
mod engineering;
mod menu;
mod net_debug;
mod network;
mod opcua_client;
mod opcua_server;
mod plugin;
mod point;
mod role;
mod system;
mod user;
mod ws;

use crate::{
    middleware::{auth::Authentication, authorization::Authorization},
    validation::EntityValidator,
};
use actix_web::{
    guard::{Guard, GuardContext},
    web,
};
use ng_gateway_common::permission::NGPermChecker;
use ng_gateway_error::{rbac::RBACError, NGResult};
use std::sync::Arc;
use tracing::instrument;

/// Require the sole product API contract.
pub struct ApiBootGuard;

impl Guard for ApiBootGuard {
    fn check(&self, ctx: &GuardContext<'_>) -> bool {
        ctx.head()
            .headers()
            .get("X-Gateway-Contract")
            .is_some_and(|value| {
                value.as_bytes() == ng_gateway_sdk::sdk::SDK_BOOT_CONTRACT.as_bytes()
            })
    }
}

/// Configure all boot routes
pub fn configure_boot_routes(cfg: &mut web::ServiceConfig) {
    cfg.configure(configure_public_routes)
        .configure(configure_protected_routes);
}

/// Configure public routes that don't require authentication
fn configure_public_routes(cfg: &mut web::ServiceConfig) {
    cfg.route(
        format!("{}/login", auth::ROUTER_PREFIX).as_str(),
        web::post().guard(ApiBootGuard).to(auth::login),
    )
    // Upgrade endpoints consume an authenticated one-time ticket before producing 101.
    .service(web::scope(ws::ROUTER_PREFIX).configure(ws::configure_routes));
}

/// Protected endpoints use the persistent session and shared permission authority.
fn configure_protected_routes(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::scope("")
            .guard(ApiBootGuard)
            .wrap(Authorization)
            .wrap(Authentication)
            .service(web::scope(auth::ROUTER_PREFIX).configure(auth::configure_routes))
            .service(web::scope(menu::ROUTER_PREFIX).configure(menu::configure_routes))
            .service(web::scope(role::ROUTER_PREFIX).configure(role::configure_routes))
            .service(web::scope(user::ROUTER_PREFIX).configure(user::configure_routes))
            .service(web::scope(branding::ROUTER_PREFIX).configure(branding::configure_routes))
            .service(
                web::scope(channel::ROUTER_PREFIX)
                    .configure(channel::configure_routes)
                    .configure(channel_capability::configure_routes)
                    .configure(opcua_client::configure_routes),
            )
            .service(
                web::scope(certificate::ROUTER_PREFIX).configure(certificate::configure_routes),
            )
            .service(web::scope(driver::ROUTER_PREFIX).configure(driver::configure_routes))
            .service(
                web::scope(engineering::ROUTER_PREFIX).configure(engineering::configure_routes),
            )
            .service(web::scope(device::ROUTER_PREFIX).configure(device::configure_routes))
            .service(web::scope(control::ROUTER_PREFIX).configure(control::configure_routes))
            .service(web::scope(point::ROUTER_PREFIX).configure(point::configure_routes))
            .service(web::scope(action::ROUTER_PREFIX).configure(action::configure_routes))
            .service(web::scope(plugin::ROUTER_PREFIX).configure(plugin::configure_routes))
            .service(
                web::scope(app::ROUTER_PREFIX)
                    .configure(app::configure_routes)
                    .configure(opcua_server::configure_routes),
            )
            .service(web::scope(app_sub::ROUTER_PREFIX).configure(app_sub::configure_routes))
            .service(web::scope(net_debug::ROUTER_PREFIX).configure(net_debug::configure_routes))
            .service(web::scope(network::ROUTER_PREFIX).configure(network::configure_routes))
            .service(web::scope(system::ROUTER_PREFIX).configure(system::configure_routes)),
    );
}

/// Initialize RBAC rules for all boot API modules
///
/// # Arguments
/// * `router_prefix` - Base URL prefix for all routes
/// * `perm_checker` - Permission checker instance for registering rules
///
/// # Returns
/// * `NGResult<()>` - Success or error result
pub async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &NGPermChecker,
) -> NGResult<(), RBACError> {
    auth::init_rbac_rules(router_prefix, perm_checker).await?;

    // User module rules
    user::init_rbac_rules(router_prefix, perm_checker).await?;

    // Role module rules
    role::init_rbac_rules(router_prefix, perm_checker).await?;

    // Menu module rules
    menu::init_rbac_rules(router_prefix, perm_checker).await?;

    // Branding module rules
    branding::init_rbac_rules(router_prefix, perm_checker).await?;

    // Channel module rules
    channel::init_rbac_rules(router_prefix, perm_checker).await?;
    channel_capability::init_rbac_rules(router_prefix, perm_checker).await?;
    opcua_client::init_rbac_rules(router_prefix, perm_checker).await?;
    certificate::init_rbac_rules(router_prefix, perm_checker).await?;

    // Driver module rules
    driver::init_rbac_rules(router_prefix, perm_checker).await?;
    engineering::init_rbac_rules(router_prefix, perm_checker).await?;

    // Device module rules
    device::init_rbac_rules(router_prefix, perm_checker).await?;

    // Point module rules
    point::init_rbac_rules(router_prefix, perm_checker).await?;
    control::init_rbac_rules(router_prefix, perm_checker).await?;

    // Action module rules
    action::init_rbac_rules(router_prefix, perm_checker).await?;

    // Northward plugin module rules
    plugin::init_rbac_rules(router_prefix, perm_checker).await?;

    // Northward app module rules
    app::init_rbac_rules(router_prefix, perm_checker).await?;

    // OPC UA Server app module rules
    opcua_server::init_rbac_rules(router_prefix, perm_checker).await?;

    // Northward subscription module rules
    app_sub::init_rbac_rules(router_prefix, perm_checker).await?;

    // Maintenance net-debug module rules
    net_debug::init_rbac_rules(router_prefix, perm_checker).await?;

    // Network configuration module rules
    network::init_rbac_rules(router_prefix, perm_checker).await?;

    // System settings module rules
    system::init_rbac_rules(router_prefix, perm_checker).await?;

    Ok(())
}

/// Collects additional entity validators from all boot API modules.
///
/// # Returns
/// * `Vec<Arc<dyn EntityValidator>>` - A vector of validators to be registered.
#[inline]
#[allow(clippy::let_and_return)]
#[instrument(name = "collect-boot-validators", skip_all)]
pub fn collect_additional_validators() -> Vec<Arc<dyn EntityValidator>> {
    let validators = Vec::new();
    // TODO: Add validators
    validators
}
