//! Authentication middleware for handling bearer token authentication.
//! This module provides middleware that validates bearer tokens and attaches grant information to requests.

use crate::{response::error::WebError, ManagementServices};
use actix_service::{Service, Transform};
use actix_web::{
    body::{EitherBody, MessageBody},
    dev::{ServiceRequest, ServiceResponse},
    http::{
        header::{HeaderValue, AUTHORIZATION, CACHE_CONTROL},
        Method,
    },
    web::Data,
    Error, HttpMessage, HttpResponse, ResponseError,
};
use futures_util::{future::LocalBoxFuture, FutureExt};
use std::{
    cell::RefCell,
    future::{ready, Ready},
    rc::Rc,
    task::{Context, Poll},
};

/// Authentication middleware factory.
///
/// This struct is used to create new instances of the authentication middleware.
/// It implements the `Transform` trait to transform services into authenticated services.
pub struct Authentication;

impl Authentication {
    /// Forbid caching and preserve a route's prohibition on transforming the admitted payload.
    fn protect_response<B: MessageBody>(
        mut response: ServiceResponse<B>,
    ) -> ServiceResponse<EitherBody<B>> {
        let no_transform = response
            .headers()
            .get_all(CACHE_CONTROL)
            .any(has_no_transform);
        let policy = if no_transform {
            "no-store, no-transform"
        } else {
            "no-store"
        };
        response
            .headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static(policy));
        response.map_into_left_body()
    }
}

/// Match bare directives without allocating or splitting quoted extension arguments.
fn has_no_transform(value: &HeaderValue) -> bool {
    let mut quoted = false;
    let mut escaped = false;
    value
        .as_bytes()
        .split(|&byte| {
            if escaped {
                escaped = false;
                return false;
            }
            match byte {
                b',' => !quoted,
                b'"' => {
                    quoted = !quoted;
                    false
                }
                b'\\' if quoted => {
                    escaped = true;
                    false
                }
                _ => false,
            }
        })
        .any(|directive| directive.trim_ascii().eq_ignore_ascii_case(b"no-transform"))
}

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
        ready(Ok(AuthenticationMiddleware {
            service: Rc::new(RefCell::new(service)),
        }))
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
            let Some(state) = req.app_data::<Data<ManagementServices>>().cloned() else {
                return Ok(req.into_response(HttpResponse::ServiceUnavailable().finish()).map_into_right_body());
            };
            let Some(token) = extract_bearer_token(&req) else {
                return Ok(req.into_response(HttpResponse::Unauthorized().finish()).map_into_right_body());
            };
            let principal = match state.authentication.authenticate(token).await {
                Ok(principal) => principal,
                Err(error) => {
                    let response = WebError::from(error).error_response();
                    return Ok(req.into_response(response).map_into_right_body());
                }
            };
            if principal.bootstrap_required && !["/auth/password", "/auth/logout", "/user/userinfo"].iter()
                .any(|path| req.path() == format!("{}{}", state.router_prefix, path)) {
                return Ok(req.into_response(HttpResponse::Forbidden().json(serde_json::json!({"error":"PasswordChangeRequired","message":"Complete the initial password change before using the gateway"}))).map_into_right_body());
            }
            req.extensions_mut().insert(principal);
            let response = srv.call(req).await?;
            Ok(Authentication::protect_response(response))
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

#[cfg(test)]
mod tests {
    use std::io::{ErrorKind as StdErrorKind, Result as StdResult};

    use actix_web::{
        body::MessageBody as _,
        dev::ServiceResponse,
        http::{header::CACHE_CONTROL, StatusCode},
        test::TestRequest,
        HttpResponse,
    };
    use ng_gateway_runtime::{admission::ByteBudget, allocation::mutable::Mutable};

    use super::Authentication;

    /// Keep a real no-transform directive while enforcing the same private cache policy.
    #[test]
    fn privacy_policy_preserves_only_the_bare_no_transform_directive() {
        let cases: &[(&[&str], &str)] = &[
            (&["no-transform"], "no-store, no-transform"),
            (
                &["public, max-age=60", "private, No-Transform"],
                "no-store, no-transform",
            ),
            (
                &[r#"extension="escaped\", no-transform, still quoted""#],
                "no-store",
            ),
            (&["public, max-age=60"], "no-store"),
        ];
        for &(fields, expected) in cases {
            let mut response = HttpResponse::Ok();
            for &field in fields {
                response.append_header((CACHE_CONTROL, field));
            }
            let request = TestRequest::default().to_http_request();
            let protected =
                Authentication::protect_response(ServiceResponse::new(request, response.finish()));
            let mut values = protected.headers().get_all(CACHE_CONTROL);
            assert_eq!(
                values.next().map(|value| value.as_bytes()),
                Some(expected.as_bytes()),
                "{fields:?}"
            );
            assert!(values.next().is_none());
        }
    }

    /// Static privacy metadata must remain present on the original admitted data.
    #[test]
    fn privacy_header_and_payload_survive_full_original_budget_until_actual_drop() -> StdResult<()>
    {
        let original = ByteBudget::try_new(65536)?;
        let baseline = original.used_bytes();
        let mut payload = Mutable::with_capacity(&original, 64)?;
        payload.extend(b"private authenticated response")?;
        let response = HttpResponse::with_body(StatusCode::OK, payload.freeze());
        let request = TestRequest::default().to_http_request();
        let pressure = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or(StdErrorKind::OutOfMemory)?;
        let protected = Authentication::protect_response(ServiceResponse::new(request, response));
        assert_eq!(protected.status(), StatusCode::OK);
        assert_eq!(
            protected
                .headers()
                .get("cache-control")
                .and_then(|value| value.to_str().ok()),
            Some("no-store")
        );
        let (_, response) = protected.into_parts();
        let body = response
            .into_body()
            .try_into_bytes()
            .map_err(|_| StdErrorKind::InvalidData)?;
        assert_eq!(body.as_ref(), b"private authenticated response");
        assert_eq!(original.used_bytes(), original.limit());
        drop(body);
        assert_eq!(original.used_bytes(), baseline + pressure.bytes());
        drop(pressure);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }
}
