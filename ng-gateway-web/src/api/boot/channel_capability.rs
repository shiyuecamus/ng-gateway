//! Observational registry and count/byte admission before native JSON allocation.

use crate::{
    middleware::RequestContext,
    rbac::{has_any_role, has_resource_operation, has_scope},
    AppState,
};
use actix_web::{
    http::{header, Method},
    web, HttpRequest, HttpResponse,
};
use futures_util::StreamExt;
use ng_gateway_common::permission::NGPermChecker;
use ng_gateway_error::NGError;
use ng_gateway_error::{rbac::RBACError, web::WebError, WebResult};
use ng_gateway_models::{
    constants::SYSTEM_ADMIN_ROLE_CODE,
    domain::{
        capability::{CapabilityTarget, Observation},
        configuration::ConfigurationRevision,
    },
    enums::common::{EntityType, Operation},
    rbac::PermRule,
    PermChecker,
};
use serde::Deserialize;
use std::sync::Arc;
use tokio::time::timeout_at;

/// This is the sole registered namespace under the installed channel owner.
pub(crate) fn configure_routes(config: &mut web::ServiceConfig) {
    config
        .route("/{id}/capabilities", web::get().to(inventory))
        .route("/{id}/capabilities/{capability_id}", web::post().to(invoke));
}
/// Entry permission never substitutes for the exact operation's declared permission.
pub(crate) async fn init_rbac_rules(
    prefix: &str,
    permissions: &NGPermChecker,
) -> WebResult<(), RBACError> {
    for (method, path) in [
        (Method::GET, "/{id}/capabilities"),
        (Method::POST, "/{id}/capabilities/{capability_id}"),
    ] {
        permissions
            .register(
                method,
                format!("{prefix}/channel{path}"),
                has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                    .or(has_resource_operation(
                        EntityType::Channel,
                        Operation::Read,
                    )?)
                    .or(has_scope("channel:read")?)
                    .or(has_scope("engineering:read")?)
                    .or(has_scope("engineering:write")?),
            )
            .await?;
    }
    Ok(())
}
#[derive(Deserialize)]
struct ChannelPath {
    id: i32,
}
#[derive(Deserialize)]
struct CapabilityPath {
    id: i32,
    capability_id: String,
}
async fn inventory(
    path: web::Path<ChannelPath>,
    context: RequestContext,
    state: web::Data<Arc<AppState>>,
) -> WebResult<HttpResponse> {
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let result = state
        .gateway
        .capabilities()
        .inventory(
            CapabilityTarget::Channel(path.id),
            Observation {
                principal,
                received_at: context.received_at,
            },
        )
        .await
        .map_err(capability_error)?;
    result
        .publication()
        .verify()
        .await
        .map_err(capability_error)?;
    let configuration_revision = result.configuration_revision;
    crate::capability::ObservationBody::from(result).into_response(
        HttpResponse::Ok()
            .insert_header((header::CACHE_CONTROL, "no-store"))
            .insert_header((header::CONTENT_TYPE, "application/json"))
            .insert_header((
                "X-Gateway-Configuration-Revision",
                configuration_revision.to_string(),
            )),
    )
}
async fn invoke(
    path: web::Path<CapabilityPath>,
    request: HttpRequest,
    mut payload: web::Payload,
    context: RequestContext,
    state: web::Data<Arc<AppState>>,
) -> WebResult<HttpResponse> {
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next());
    if content_type != Some("application/json") {
        return Err(WebError::BadRequest(
            "registered capability requires application/json".into(),
        ));
    }
    let expected = request
        .headers()
        .get("X-Gateway-Configuration-Revision")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| WebError::BadRequest("X-Gateway-Configuration-Revision is required".into()))?
        .parse::<ConfigurationRevision>()
        .map_err(capability_error)?;
    let invocation = state
        .gateway
        .capabilities()
        .admit(
            CapabilityTarget::Channel(path.id),
            path.capability_id.clone(),
            expected,
            Observation {
                principal,
                received_at: context.received_at,
            },
        )
        .await
        .map_err(WebError::from)?;
    let deadline = invocation.deadline();
    let maximum = invocation.max_request_bytes();
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(maximum)
        .map_err(|_| WebError::TooManyRequests)?;
    while let Some(chunk) = timeout_at(deadline.into(), payload.next())
        .await
        .map_err(|_| WebError::RequestTimeout)?
    {
        let chunk = chunk.map_err(|error| {
            WebError::BadRequest(format!("invalid capability request bytes: {error}"))
        })?;
        bytes
            .len()
            .checked_add(chunk.len())
            .filter(|size| *size <= maximum)
            .ok_or(WebError::PayloadTooLarge)?;
        bytes.extend_from_slice(&chunk);
    }
    let result = invocation
        .execute(bytes::Bytes::from(bytes.into_boxed_slice()))
        .await
        .map_err(capability_error)?;
    result
        .publication()
        .verify()
        .await
        .map_err(capability_error)?;
    let configuration_revision = result.configuration_revision;
    crate::capability::ObservationBody::from(result).into_response(
        HttpResponse::Ok()
            .insert_header((header::CACHE_CONTROL, "no-store"))
            .insert_header((header::CONTENT_TYPE, "application/json"))
            .insert_header((
                "X-Gateway-Configuration-Revision",
                configuration_revision.to_string(),
            )),
    )
}

fn capability_error(error: NGError) -> WebError {
    match error {
        NGError::Timeout(_) => WebError::RequestTimeout,
        NGError::ResourceExhausted(_) => WebError::TooManyRequests,
        other => WebError::from(other),
    }
}
