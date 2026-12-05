//! Router module for handling all API routes

use web::ServiceConfig;
pub mod boot;
pub mod public;

use actix_web::web;
use ng_gateway_domain::{
    error::{rbac::RBACError, NGResult},
    PermChecker,
};
use tracing::{info, instrument};

/// Configure public root routes (mounted outside `/api` router prefix).
///
/// # Notes
/// These routes must be registered at the root scope (e.g. `/favicon.ico`) and
/// therefore cannot live under `boot` which is mounted under the API router prefix.
pub fn configure_public_routes(cfg: &mut ServiceConfig) {
    cfg.configure(public::configure_public_routes);
}

/// Initialize all RBAC rules for the application
/// This should be called once during application startup
#[instrument(name = "init-rbac-rules", skip(router_prefix, perm_checker))]
pub async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &dyn PermChecker,
) -> NGResult<(), RBACError> {
    info!("Initializing all RBAC rules for protected routes...");
    boot::init_rbac_rules(router_prefix, perm_checker).await?;

    info!("All RBAC rules initialized successfully");
    Ok(())
}
