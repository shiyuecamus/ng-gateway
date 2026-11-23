//! Exact registered route rules backed by current persisted user authority.

use actix_service::{Service, Transform};
use actix_web::{
    body::{EitherBody, MessageBody},
    dev::{ServiceRequest, ServiceResponse},
    Error, HttpMessage, HttpResponse,
};
use futures_util::{future::LocalBoxFuture, FutureExt};
use ng_gateway_models::{
    authentication::AuthenticatedPrincipal, rbac::AuthorizationContext, web::WebResponse,
};
use std::{
    cell::RefCell,
    future::{ready, Ready},
    rc::Rc,
    sync::Arc,
    task::{Context, Poll},
};

/// Authorization middleware factory.
///
/// This struct is used to create new instances of the Authorization middleware.
/// It implements the `Transform` trait to transform services into authorized services.
#[derive(Clone)]
pub struct Authorization;

impl<S, B> Transform<S, ServiceRequest> for Authorization
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: MessageBody,
{
    type Response = ServiceResponse<EitherBody<B>>;
    type Error = Error;
    type InitError = ();
    type Transform = AuthorizationMiddleware<S>;
    type Future = Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        ready(Ok(AuthorizationMiddleware {
            service: Rc::new(RefCell::new(service)),
        }))
    }
}

/// Authorization middleware implementation.
///
/// This middleware handles authorization by:
/// 1. Extracting the grant information from the request
/// 2. Checking the registered rule against the current authorization snapshot
/// 3. Allowing or denying the request based on authorization status
#[derive(Clone)]
pub struct AuthorizationMiddleware<S> {
    service: Rc<RefCell<S>>,
}

impl<S, B> Service<ServiceRequest> for AuthorizationMiddleware<S>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: MessageBody,
{
    type Response = ServiceResponse<EitherBody<B>>;
    type Error = S::Error;
    type Future = LocalBoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.service.poll_ready(cx)
    }

    fn call(&self, req: ServiceRequest) -> Self::Future {
        let srv = self.service.clone();

        async move {
            let path = req.match_pattern().unwrap_or_default();
            let action = req.method().as_str();
            let principal = req.extensions().get::<AuthenticatedPrincipal>().cloned();
            let principal = match principal {
                Some(principal) => Arc::new(principal),
                None => {
                    return Ok(req
                        .into_response(HttpResponse::Unauthorized().finish())
                        .map_into_right_body())
                }
            };
            let Some(state) = req
                .app_data::<actix_web::web::Data<Arc<crate::AppState>>>()
                .cloned()
            else {
                return Ok(req
                    .into_response(HttpResponse::ServiceUnavailable().finish())
                    .map_into_right_body());
            };
            let context = AuthorizationContext {
                principal,
                authority: state.gateway.authentication(),
            };
            let perm_checker = Arc::clone(&state.permissions);
            match perm_checker.check(action, &path, context).await {
                Ok(checked) => match checked {
                    true => srv.call(req).await.map(|res| res.map_into_left_body()),
                    false => Ok(req.into_response(
                        HttpResponse::Forbidden()
                            .json(WebResponse::<()>::error("Permission denied"))
                            .map_into_right_body(),
                    )),
                },
                Err(e) => {
                    let res = HttpResponse::InternalServerError()
                        .json(WebResponse::<()>::error(&e.to_string()))
                        .map_into_right_body();
                    Ok(req.into_response(res))
                }
            }
        }
        .boxed_local()
    }
}
