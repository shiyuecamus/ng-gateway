//! Prometheus metrics endpoint.
//!
//! This module exposes the gateway's Prometheus metrics at the root `/metrics` path.
//! The endpoint is intentionally mounted outside the `/api` router prefix to make
//! Kubernetes `ServiceMonitor` / `PodMonitor` configuration straightforward.

use crate::{ingress, ManagementServices};
use actix_web::{
    middleware::{self, Compress},
    web, HttpResponse,
};
use tracing::warn;
use web::{Data, ServiceConfig};

/// Configure Prometheus metrics routes.
pub fn configure_metrics_routes(cfg: &mut ServiceConfig) {
    cfg.service(
        web::resource("/metrics")
            .wrap(middleware::from_fn(ingress::bind_output))
            .wrap(Compress::default())
            .wrap(middleware::from_fn(ingress::capture_arrival))
            .route(web::get().to(metrics_handler)),
    );
}

/// Prometheus scrape handler.
///
/// # Notes
/// - For Phase 0, system metrics are updated right before encoding.
/// - All other metrics registered into the global registry will be included automatically.
async fn metrics_handler(state: Data<ManagementServices>) -> HttpResponse {
    match state.metrics.export_prometheus_metrics().await {
        Ok(payload) => HttpResponse::Ok()
            .content_type(payload.content_type)
            .body(payload.body),
        Err(e) => {
            warn!(error=%e, "Failed to gather Prometheus metrics");
            HttpResponse::InternalServerError().body("metrics scrape failed")
        }
    }
}
