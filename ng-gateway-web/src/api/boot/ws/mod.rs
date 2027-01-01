//! WebSocket endpoints for boot APIs.
//!
//! This module groups all WebSocket-based endpoints under a dedicated `/ws`
//! scope to keep them separate from standard REST APIs while still sharing
//! the same authentication and versioning scheme.

use web::ServiceConfig;
mod common;
mod metrics;
mod monitor;
#[cfg(test)]
#[path = "../../../../tests/unit/api/boot/ws/monitor_profile.rs"]
mod performance_profile;
pub(crate) mod shared_cache;
mod transfer;

use actix_web::web;

pub(super) const ROUTER_PREFIX: &str = "/ws";

/// Configure all WebSocket routes under `/api/ws`.
pub(crate) fn configure_routes(cfg: &mut ServiceConfig) {
    cfg.route("/monitor", web::get().to(monitor::monitor_ws));
    cfg.route("/metrics", web::get().to(metrics::metrics_ws));
}
