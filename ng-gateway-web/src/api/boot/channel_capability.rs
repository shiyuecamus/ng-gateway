//! Observational registry and count/byte admission before native JSON allocation.

use crate::{
    capability::ObservationBody,
    middleware::RequestContext,
    rbac::{has_any_role, has_resource_operation, has_scope},
    response::{error::WebError, WebResult},
    ManagementServices,
};
use actix_web::{
    http::{header, Method},
    web, HttpRequest, HttpResponse,
};
use bytes::Bytes;
use futures_util::StreamExt;
use ng_gateway_domain::{
    domain::capability::{CapabilityInstallation, CapabilityTarget},
    enums::common::{EntityType, Operation},
    error::{rbac::RBACError, NGError},
    ports::capability::Observation,
    rbac::{PermRule, SYSTEM_ADMIN_ROLE_CODE},
    PermChecker,
};
use ng_gateway_models::identity::ConfigurationRevision;
use serde::Deserialize;
use tokio::time::timeout_at;
use web::{Data, Path, Payload, ServiceConfig};

/// This is the sole registered namespace under the installed channel owner.
pub(crate) fn configure_routes(config: &mut ServiceConfig) {
    config
        .route("/{id}/capabilities", web::get().to(inventory))
        .route("/{id}/capabilities/{capability_id}", web::post().to(invoke));
}
/// Entry permission never substitutes for the exact operation's declared permission.
pub(crate) async fn init_rbac_rules(
    prefix: &str,
    permissions: &dyn PermChecker,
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
    path: Path<ChannelPath>,
    context: RequestContext,
    state: Data<ManagementServices>,
) -> WebResult<HttpResponse> {
    let principal = context.principal.ok_or(WebError::Unauthorized)?;
    let result = state
        .capabilities
        .inventory(
            CapabilityTarget::Channel(
                path.id
                    .try_into()
                    .map_err(|_| WebError::BadRequest("invalid channel".into()))?,
            ),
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
    ObservationBody::from(result).into_response(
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
    path: Path<CapabilityPath>,
    request: HttpRequest,
    mut payload: Payload,
    context: RequestContext,
    state: Data<ManagementServices>,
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
        .map_err(|reason| capability_error(NGError::ConfigurationError(reason.into())))?;
    let invocation = state
        .capabilities
        .admit(
            CapabilityInstallation::Channel(
                path.id
                    .try_into()
                    .map_err(|_| WebError::BadRequest("invalid channel".into()))?,
                expected,
            ),
            path.capability_id.clone(),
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
        .execute(Bytes::from(bytes.into_boxed_slice()))
        .await
        .map_err(capability_error)?;
    result
        .publication()
        .verify()
        .await
        .map_err(capability_error)?;
    let configuration_revision = result.configuration_revision;
    ObservationBody::from(result).into_response(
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
