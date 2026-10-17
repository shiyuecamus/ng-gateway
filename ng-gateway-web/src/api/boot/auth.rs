//! Authentication endpoints delegate to the single host-owned session authority.
use crate::{middleware::RequestContext, rbac::authenticated, streams::Endpoint, AppState};
use actix_web::{
    http::{header, Method},
    web, HttpRequest, HttpResponse,
};
use ng_gateway_common::permission::NGPermChecker;
use ng_gateway_error::{rbac::RBACError, web::WebError, WebResult};
use ng_gateway_models::{domain::auth::LoginRequest, web::WebResponse, PermChecker};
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
    req: web::Json<LoginRequest>,
    state: web::Data<Arc<AppState>>,
) -> WebResult<HttpResponse> {
    let response = state
        .gateway
        .authentication()
        .login(req.into_inner())
        .await?;
    Ok(HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(WebResponse::ok(response)))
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
    req: web::Json<PasswordChange>,
    state: web::Data<Arc<AppState>>,
) -> WebResult<WebResponse<bool>> {
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let req = req.into_inner();
    state
        .gateway
        .authentication()
        .change_password(&principal, req.old_password, req.new_password)
        .await?;
    Ok(WebResponse::ok(true))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TicketRequest {
    endpoint: Endpoint,
}

async fn ws_ticket(
    request: HttpRequest,
    context: RequestContext,
    payload: web::Json<TicketRequest>,
    state: web::Data<Arc<AppState>>,
) -> WebResult<HttpResponse> {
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
    Ok(HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .json(WebResponse::ok(ticket)))
}
