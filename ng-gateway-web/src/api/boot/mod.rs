//! Boot API routes
use ng_gateway_sdk::sdk;
use web::{Data, ServiceConfig};
pub(crate) mod action;
pub(crate) mod app;
pub(crate) mod app_sub;
mod auth;
pub(crate) mod branding;
mod certificate;
mod channel;
mod channel_capability;
mod commissioning;
mod control;
mod device;
mod driver;
mod engineering;
pub(crate) mod import;
pub(crate) mod menu;
mod native_upload;
mod net_debug;
mod network;
mod opcua_client;
mod opcua_server;
mod page_projection;
pub(crate) mod plugin;
mod point;
pub(crate) mod role;
pub(crate) mod system;
pub(crate) mod topology;
pub(crate) mod user;
pub(crate) mod ws;

use crate::{
    api::boot::{
        branding::BrandingWrites,
        system::{LoggingAccess, SettingsRead},
    },
    ingress::{self, owner::Owner, ApiJsonLimits, JsonPolicy},
    middleware::{auth::Authentication, authorization::Authorization},
    response::handler,
};
use actix_web::{
    dev::HttpServiceFactory,
    guard::{Guard, GuardContext},
    middleware::{from_fn, Compress},
    web,
};
use ng_gateway_domain::{
    error::{rbac::RBACError, NGResult},
    PermChecker,
};
use ng_gateway_runtime::allocation::Shared;

/// Require the sole product API contract.
pub struct ApiBootGuard;

impl Guard for ApiBootGuard {
    fn check(&self, ctx: &GuardContext<'_>) -> bool {
        ctx.head()
            .headers()
            .get("X-Gateway-Contract")
            .is_some_and(|value| value.as_bytes() == sdk::SDK_BOOT_CONTRACT.as_bytes())
    }
}

/// Mount the original quota namespace on its own bounded request owner.
pub(crate) fn quota_management_scope(
    router_prefix: &str,
    owner: Shared<Owner>,
    policy: JsonPolicy,
    settings: Data<SettingsRead>,
) -> impl HttpServiceFactory {
    web::scope(&system::quota_mount_path(router_prefix))
        .guard(ApiBootGuard)
        .app_data(owner)
        .app_data(policy)
        .app_data(settings)
        .wrap(Authorization)
        .wrap(Authentication)
        .wrap(from_fn(ingress::bind_output))
        .wrap(Compress::default())
        .wrap(from_fn(ingress::capture_arrival))
        .configure(system::configure_quota_routes)
}

/// Configure all boot routes
pub(crate) fn configure_routes(
    cfg: &mut ServiceConfig,
    limits: ApiJsonLimits,
    settings_read: Data<SettingsRead>,
    branding: Data<BrandingWrites>,
    logging: Data<LoggingAccess>,
) {
    cfg.configure(configure_public_routes)
        .configure(move |cfg| {
            configure_protected_routes(cfg, limits, settings_read, branding, logging)
        });
}

/// Configure public routes that don't require authentication
fn configure_public_routes(cfg: &mut ServiceConfig) {
    cfg.route(
        format!("{}/login", auth::ROUTER_PREFIX).as_str(),
        web::post()
            .guard(ApiBootGuard)
            .to(handler::RetainedHandler(auth::login)),
    )
    // Upgrade endpoints consume an authenticated one-time ticket before producing 101.
    .service(web::scope(ws::ROUTER_PREFIX).configure(ws::configure_routes));
}

/// Protected endpoints use the persistent session and shared permission authority.
fn configure_protected_routes(
    cfg: &mut ServiceConfig,
    limits: ApiJsonLimits,
    settings_read: Data<SettingsRead>,
    branding: Data<BrandingWrites>,
    logging: Data<LoggingAccess>,
) {
    cfg.service(
        web::scope("")
            .guard(ApiBootGuard)
            .wrap(Authorization)
            .wrap(Authentication)
            .service(web::scope(auth::ROUTER_PREFIX).configure(auth::configure_routes))
            .service(web::scope(menu::ROUTER_PREFIX).configure(menu::configure_routes))
            .service(
                web::scope(role::ROUTER_PREFIX)
                    .configure(move |cfg| role::configure_routes(cfg, limits)),
            )
            .service(
                web::scope(user::ROUTER_PREFIX)
                    .configure(move |cfg| user::configure_routes(cfg, limits)),
            )
            .service(
                web::scope(branding::ROUTER_PREFIX)
                    .app_data(branding)
                    .configure(branding::configure_routes),
            )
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
                web::scope(commissioning::ROUTER_PREFIX)
                    .configure(move |cfg| commissioning::configure_routes(cfg, limits)),
            )
            .service(
                web::scope(engineering::ROUTER_PREFIX)
                    .configure(move |cfg| engineering::configure_routes(cfg, limits)),
            )
            .service(web::scope(device::ROUTER_PREFIX).configure(device::configure_routes))
            .service(
                web::scope(control::ROUTER_PREFIX)
                    .configure(move |cfg| control::configure_routes(cfg, limits)),
            )
            .service(web::scope(point::ROUTER_PREFIX).configure(point::configure_routes))
            .service(web::scope(action::ROUTER_PREFIX).configure(action::configure_routes))
            .service(web::scope(plugin::ROUTER_PREFIX).configure(plugin::configure_routes))
            .service(
                web::scope(app::ROUTER_PREFIX)
                    .configure(move |cfg| app::configure_routes(cfg, limits))
                    .configure(opcua_server::configure_routes),
            )
            .service(web::scope(app_sub::ROUTER_PREFIX).configure(app_sub::configure_routes))
            .service(web::scope(net_debug::ROUTER_PREFIX).configure(net_debug::configure_routes))
            .service(web::scope(network::ROUTER_PREFIX).configure(network::configure_routes))
            .service(
                web::scope(system::ROUTER_PREFIX)
                    .app_data(settings_read)
                    .app_data(logging)
                    .configure(system::configure_routes),
            ),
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
    perm_checker: &dyn PermChecker,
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
    commissioning::init_rbac_rules(router_prefix, perm_checker).await?;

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
