//! Authentication middleware for handling bearer token authentication.
//! This module provides middleware that validates bearer tokens and attaches grant information to requests.

use actix_service::{Service, Transform};
use actix_web::{
    body::{EitherBody, MessageBody},
    dev::{ServiceRequest, ServiceResponse},
    http::{
        header::{HeaderValue, AUTHORIZATION, CACHE_CONTROL},
        Method,
    },
    Error, HttpMessage, HttpResponse, ResponseError,
};
use futures::{
    future::{ok, LocalBoxFuture, Ready},
    FutureExt,
};
use std::{
    cell::RefCell,
    rc::Rc,
    sync::Arc,
    task::{Context, Poll},
};

/// Authentication middleware factory.
///
/// This struct is used to create new instances of the authentication middleware.
/// It implements the `Transform` trait to transform services into authenticated services.
pub struct Authentication;

impl<S, B> Transform<S, ServiceRequest> for Authentication
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: MessageBody,
{
    type Response = ServiceResponse<EitherBody<B>>;
    type Error = Error;
    type InitError = ();
    type Transform = AuthenticationMiddleware<S>;
    type Future = Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        ok(AuthenticationMiddleware {
            service: Rc::new(RefCell::new(service)),
        })
    }
}

/// Authentication middleware implementation.
///
/// This middleware handles bearer token authentication by:
/// 1. Extracting the bearer token from the Authorization header
/// 2. Validating the token against the access token cache
/// 3. Retrieving and attaching the associated grant information
/// 4. Allowing or denying the request based on authentication status
pub struct AuthenticationMiddleware<S> {
    service: Rc<RefCell<S>>,
}

impl<S, B> Service<ServiceRequest> for AuthenticationMiddleware<S>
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
            if Method::OPTIONS == req.method() { return srv.call(req).await.map(|response| response.map_into_left_body()); }
            let Some(state) = req.app_data::<actix_web::web::Data<Arc<crate::AppState>>>().cloned() else {
                return Ok(req.into_response(HttpResponse::ServiceUnavailable().finish()).map_into_right_body());
            };
            let Some(token) = extract_bearer_token(&req) else {
                return Ok(req.into_response(HttpResponse::Unauthorized().finish()).map_into_right_body());
            };
            let principal = match state.gateway.authentication().authenticate(token).await {
                Ok(principal) => principal,
                Err(error) => {
                    let response = ng_gateway_error::web::WebError::from(error).error_response();
                    return Ok(req.into_response(response).map_into_right_body());
                }
            };
            if principal.bootstrap_required && !["/auth/password", "/auth/logout", "/user/userinfo"].iter()
                .any(|path| req.path() == format!("{}{}", state.router_prefix, path)) {
                return Ok(req.into_response(HttpResponse::Forbidden().json(serde_json::json!({"error":"PasswordChangeRequired","message":"Complete the initial password change before using the gateway"}))).map_into_right_body());
            }
            req.extensions_mut().insert(principal);
            let mut response = srv.call(req).await?;
            response.headers_mut().insert(CACHE_CONTROL,HeaderValue::from_static("no-store"));
            Ok(response.map_into_left_body())
        }.boxed_local()
    }
}

/// Extracts the bearer token from the request headers.
///
/// # Arguments
/// * `req` - The service request containing the headers
///
/// # Returns
/// * `Option<&str>` - The bearer token if present and valid, None otherwise
#[inline]
fn extract_bearer_token(req: &ServiceRequest) -> Option<&str> {
    let (scheme, token) = req
        .headers()
        .get(AUTHORIZATION)?
        .to_str()
        .ok()?
        .split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("Bearer") && !token.is_empty()).then_some(token)
}
