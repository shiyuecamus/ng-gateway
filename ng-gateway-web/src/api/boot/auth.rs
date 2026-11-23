//! Authentication endpoints delegate to the single host-owned session authority.
use crate::ingress::RequestJson;
use crate::{middleware::RequestContext, rbac::authenticated, streams::Endpoint, AppState};
use actix_web::{
    http::{header, Method},
    web, HttpRequest, HttpResponse,
};
use ng_gateway_common::permission::NGPermChecker;
use ng_gateway_error::web::{json_response, output_failure};
use ng_gateway_error::{rbac::RBACError, web::WebError, WebResult};
use ng_gateway_models::web::input::RequestInput;
use ng_gateway_models::{domain::auth::LoginRequest, web::WebResponse, PermChecker};
use ng_gateway_runtime::admission::output::Output;
use serde::Deserialize;
use std::sync::Arc;

pub(super) const ROUTER_PREFIX: &str = "/auth";

pub fn configure_routes(cfg: &mut web::ServiceConfig) {
    cfg.route("/ws-ticket", web::post().to(ws_ticket))
        .route("/logout", web::post().to(logout))
        .route("/password", web::put().to(change_password));
}

pub(crate) async fn init_rbac_rules(
    prefix: &str,
    checker: &NGPermChecker,
) -> WebResult<(), RBACError> {
    checker
        .register(
            Method::POST,
            format!("{prefix}/auth/ws-ticket"),
            authenticated(),
        )
        .await?;
    checker
        .register(
            Method::POST,
            format!("{prefix}/auth/logout"),
            authenticated(),
        )
        .await?;
    checker
        .register(
            Method::PUT,
            format!("{prefix}/auth/password"),
            authenticated(),
        )
        .await?;
    Ok(())
}

pub async fn login(
    req: RequestJson<LoginRequest>,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<HttpResponse>> {
    state
        .gateway
        .authentication()
        .login(req.into_inner())
        .await
        .map(|result| {
            result
                .map(|value| private_json(WebResponse::ok(value)))
                .map_err(WebError::from)
        })
}

async fn logout(
    context: RequestContext,
    state: web::Data<Arc<AppState>>,
) -> WebResult<WebResponse<bool>> {
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    state.gateway.authentication().logout(&principal).await?;
    Ok(WebResponse::ok(true))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PasswordChange {
    old_password: String,
    new_password: String,
}

async fn change_password(
    context: RequestContext,
    req: RequestJson<PasswordChange>,
    state: web::Data<Arc<AppState>>,
) -> RequestInput<WebResult<WebResponse<bool>>> {
    let input = req
        .into_inner()
        .map(|value| (value.old_password, value.new_password));
    let principal = match context.principal {
        Some(principal) => principal,
        None => return input.map(|_| Err(WebError::Unauthorized)),
    };
    state
        .gateway
        .authentication()
        .change_password(&principal, input)
        .await
        .map(|result| {
            result
                .map(|()| WebResponse::ok(true))
                .map_err(WebError::from)
        })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TicketRequest {
    endpoint: Endpoint,
}

async fn ws_ticket(
    request: HttpRequest,
    context: RequestContext,
    payload: RequestJson<TicketRequest>,
    state: web::Data<Arc<AppState>>,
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
                    &state.gateway.authentication(),
                    payload.endpoint,
                    origin,
                )
                .await?;
            Ok(private_json(WebResponse::ok(ticket)))
        })
        .await
}

decode_json_object!(PasswordChange, true, {
    F0 / old_password: String => "oldPassword", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
    F1 / new_password: String => "newPassword", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});
decode_json_object!(TicketRequest, true, {
    F0 / endpoint: crate::streams::Endpoint => "endpoint", plain, { return Err(serde::de::Error::custom("missing JSON field")); }, { return Err(serde::de::Error::custom("missing JSON field")); };
});

/// Private authentication output shares original admission and always disables caching.
fn private_json<T: serde::Serialize>(value: T) -> HttpResponse {
    let mut response = HttpResponse::Ok();
    response.insert_header((header::CACHE_CONTROL, "no-store"));
    match Output::current().and_then(|owner| json_response(owner, &mut response, &value)) {
        Ok(response) => response,
        Err(error) => output_failure(error),
    }
}
