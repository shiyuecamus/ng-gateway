//! Authentication endpoints delegate to the single host-owned session authority.
use crate::{
    ingress::RequestJson,
    middleware::RequestContext,
    rbac::authenticated,
    response::{
        error::{json_response, output_failure, WebError},
        WebResponse, WebResult,
    },
    ManagementServices,
};
use actix_web::{
    http::{header, Method},
    web, HttpRequest, HttpResponse,
};
use ng_gateway_contracts::management::identity::{
    AuthLoginRequest, AuthLoginView, AuthPasswordRequest, AuthPasswordView, AuthTicketRequest,
};
use ng_gateway_domain::{
    domain::auth::LoginAttempt, error::rbac::RBACError, web::input::RequestInput, PermChecker,
};
use ng_gateway_runtime::admission::output::Output;

pub(super) const ROUTER_PREFIX: &str = "/auth";

pub fn configure_routes(cfg: &mut web::ServiceConfig) {
    cfg.route(
        "/ws-ticket",
        web::post().to(crate::response::handler::RetainedHandler(ws_ticket)),
    )
    .route("/logout", web::post().to(logout))
    .route(
        "/password",
        web::put().to(crate::response::handler::RetainedHandler(change_password)),
    );
}

pub(crate) async fn init_rbac_rules(
    prefix: &str,
    checker: &dyn PermChecker,
) -> WebResult<(), RBACError> {
    checker
        .register(
            Method::POST,
            format!("{prefix}/auth/ws-ticket"),
            Box::new(authenticated()),
        )
        .await?;
    checker
        .register(
            Method::POST,
            format!("{prefix}/auth/logout"),
            Box::new(authenticated()),
        )
        .await?;
    checker
        .register(
            Method::PUT,
            format!("{prefix}/auth/password"),
            Box::new(authenticated()),
        )
        .await?;
    Ok(())
}

pub async fn login(
    req: RequestJson<AuthLoginRequest>,
    state: web::Data<ManagementServices>,
) -> RequestInput<WebResult<HttpResponse>> {
    state
        .authentication
        .login(req.into_inner().map(|request| LoginAttempt {
            request_id: request.request_id,
            username: request.username,
            password: request.password,
        }))
        .await
        .map(|result| {
            result
                .map(|value| {
                    private_json(WebResponse::ok(AuthLoginView {
                        must_change_password: value.must_change_password,
                        jti: value.jti,
                        sub: value.sub,
                        iss: value.iss,
                        aud: value.aud,
                        exp: value.exp,
                        nbf: value.nbf,
                        iat: value.iat,
                        user_id: value.user_id,
                        username: value.username,
                        token: value.token,
                        access_token_expire: value.access_token_expire,
                    }))
                })
                .map_err(WebError::from)
        })
}

async fn logout(
    context: RequestContext,
    state: web::Data<ManagementServices>,
) -> WebResult<WebResponse<bool>> {
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    state.authentication.logout(&principal).await?;
    Ok(WebResponse::ok(true))
}

async fn change_password(
    context: RequestContext,
    req: RequestJson<AuthPasswordRequest>,
    state: web::Data<ManagementServices>,
) -> RequestInput<WebResult<WebResponse<AuthPasswordView>>> {
    let input = req
        .into_inner()
        .map(|value| (value.old_password, value.new_password));
    let principal = match context.principal {
        Some(principal) => principal,
        None => return input.map(|_| Err(WebError::Unauthorized)),
    };
    state
        .authentication
        .change_password(&principal, input)
        .await
        .map(|result| {
            result
                .map(|()| WebResponse::ok(AuthPasswordView(true)))
                .map_err(WebError::from)
        })
}

async fn ws_ticket(
    request: HttpRequest,
    context: RequestContext,
    payload: RequestJson<AuthTicketRequest>,
    state: web::Data<ManagementServices>,
) -> RequestInput<WebResult<HttpResponse>> {
    payload
        .into_inner()
        .then(|payload| async move {
            let origin = state.streams.origin(&request)?;
            let principal = context.principal.ok_or(WebError::Unauthorized)?;
            let ticket = state
                .streams
                .issue(
                    &principal,
                    &state.authentication,
                    payload.endpoint.into(),
                    origin,
                )
                .await?;
            Ok(private_json(WebResponse::ok(ticket)))
        })
        .await
}

/// Private authentication output shares original admission and always disables caching.
fn private_json<T: serde::Serialize>(value: T) -> HttpResponse {
    let mut response = HttpResponse::Ok();
    response.insert_header((header::CACHE_CONTROL, "no-store"));
    match Output::current().and_then(|owner| json_response(owner, &mut response, &value)) {
        Ok(response) => response,
        Err(error) => output_failure(error),
    }
}
