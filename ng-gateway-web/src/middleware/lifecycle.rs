//! Gate product requests with readiness from the original application process.

use actix_web::{
    body::{EitherBody, MessageBody},
    dev::{ServiceRequest, ServiceResponse},
    middleware::Next,
    Error, HttpResponse,
};
use ng_gateway_domain::lifecycle::ApplicationReadiness;
use ng_gateway_runtime::allocation::Shared;

/// Deny every business entry while startup is partial or retirement has begun.
pub(crate) async fn require_ready<B: MessageBody + 'static>(
    request: ServiceRequest,
    next: Next<B>,
) -> Result<ServiceResponse<EitherBody<B>>, Error> {
    if !request
        .app_data::<Shared<dyn ApplicationReadiness>>()
        .is_some_and(|readiness| readiness.is_ready())
    {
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
    use ::actix_web::middleware;
    use actix_web::{http::StatusCode, test, web, App};
    use ng_gateway_runtime::admission::ByteBudget;
    use std::{
        io::Result as StdResult,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
    };
    use test::TestRequest;

    #[actix_web::test]
    async fn partial_process_never_reaches_business_handler() {
        let invoked = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&invoked);
        let service = test::init_service(
            App::new()
                .wrap(middleware::from_fn(require_ready))
                .default_service(web::to(move || {
                    observed.store(true, Ordering::Release);
                    async { HttpResponse::Ok().finish() }
                })),
        )
        .await;
        let response = test::call_service(
            &service,
            TestRequest::post().uri("/api/auth/login").to_request(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!invoked.load(Ordering::Acquire));
    }

    struct TestReadiness(AtomicBool);

    impl ApplicationReadiness for TestReadiness {
        fn is_ready(&self) -> bool {
            self.0.load(Ordering::Acquire)
        }
    }

    #[actix_web::test]
    async fn installed_readiness_controls_each_request() -> StdResult<()> {
        let original = ByteBudget::try_new(4096)?;
        let owner = Shared::try_new(&original, || TestReadiness(AtomicBool::new(false)))?;
        let readiness = owner
            .clone()
            .map(|state| state as &dyn ApplicationReadiness);
        let service = test::init_service(
            App::new()
                .app_data(readiness)
                .wrap(middleware::from_fn(require_ready))
                .default_service(web::to(|| async { HttpResponse::Ok().finish() })),
        )
        .await;
        for (ready, status) in [
            (false, StatusCode::SERVICE_UNAVAILABLE),
            (true, StatusCode::OK),
            (false, StatusCode::SERVICE_UNAVAILABLE),
        ] {
            owner.0.store(ready, Ordering::Release);
            let request = TestRequest::post().uri("/api/auth/login");
            let response = test::call_service(&service, request.to_request()).await;
            assert_eq!(response.status(), status);
        }
        Ok(())
    }
}
