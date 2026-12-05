//! Public probes expose only liveness and readiness. Diagnostics use the authorized system route.

use actix_web::{web, HttpRequest, HttpResponse};
use ng_gateway_domain::lifecycle::{ApplicationReadiness, ProcessInspectionSource};
use ng_gateway_runtime::allocation::Shared;
use web::ServiceConfig;

pub(crate) fn configure(cfg: &mut ServiceConfig) {
    cfg.route("/health/live", web::get().to(live))
        .route("/health/ready", web::get().to(ready));
}

async fn live(request: HttpRequest) -> HttpResponse {
    response(
        request
            .app_data::<Shared<dyn ProcessInspectionSource>>()
            .is_some_and(|owner| owner.is_live()),
    )
}

async fn ready(request: HttpRequest) -> HttpResponse {
    response(
        request
            .app_data::<Shared<dyn ApplicationReadiness>>()
            .is_some_and(|owner| owner.is_ready()),
    )
}

fn response(available: bool) -> HttpResponse {
    if available {
        HttpResponse::Ok().body("OK")
    } else {
        HttpResponse::ServiceUnavailable().finish()
    }
}
