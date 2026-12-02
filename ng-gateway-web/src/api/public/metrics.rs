//! Prometheus metrics endpoint.
//!
//! This module exposes the gateway's Prometheus metrics at the root `/metrics` path.
//! The endpoint is intentionally mounted outside the `/api` router prefix to make
//! Kubernetes `ServiceMonitor` / `PodMonitor` configuration straightforward.

use crate::ManagementServices;
use actix_web::{web, HttpResponse};
use tracing::warn;

/// Configure Prometheus metrics routes.
pub fn configure_metrics_routes(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::resource("/metrics")
            .wrap(actix_web::middleware::from_fn(crate::ingress::bind_output))
            .wrap(actix_web::middleware::Compress::default())
            .wrap(actix_web::middleware::from_fn(
                crate::ingress::capture_arrival,
            ))
            .route(web::get().to(metrics_handler)),
    );
}

/// Prometheus scrape handler.
///
/// # Notes
/// - For Phase 0, system metrics are updated right before encoding.
/// - All other metrics registered into the global registry will be included automatically.
async fn metrics_handler(state: web::Data<ManagementServices>) -> HttpResponse {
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
