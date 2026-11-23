//! Actual process readiness is an admission witness, not listener availability.

use actix_web::{
    body::{EitherBody, MessageBody},
    dev::{ServiceRequest, ServiceResponse},
    middleware::Next,
    Error, HttpResponse,
};
use ng_gateway_common::NGAppContext;

/// Deny every business entry while startup is partial or retirement has begun.
pub(crate) async fn require_ready<B: MessageBody + 'static>(
    request: ServiceRequest,
    next: Next<B>,
) -> Result<ServiceResponse<EitherBody<B>>, Error> {
    if !NGAppContext::is_ready() {
        return Ok(request
            .into_response(HttpResponse::ServiceUnavailable().finish())
            .map_into_right_body());
    }
    next.call(request)
        .await
        .map(ServiceResponse::map_into_left_body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{http::StatusCode, test, web, App};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    #[actix_web::test]
    async fn partial_process_never_reaches_business_handler() {
        let invoked = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&invoked);
        let service = test::init_service(
            App::new()
                .wrap(actix_web::middleware::from_fn(require_ready))
                .default_service(web::to(move || {
                    observed.store(true, Ordering::Release);
                    async { HttpResponse::Ok().finish() }
                })),
        )
        .await;
        let response = test::call_service(
            &service,
            test::TestRequest::post()
                .uri("/api/auth/login")
                .to_request(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!invoked.load(Ordering::Acquire));
    }
}
