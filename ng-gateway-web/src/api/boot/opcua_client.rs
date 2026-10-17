//! Public OPC UA client identity for a configured southward channel.

use super::{
    certificate::{parse_preview, CertificatePreview},
    channel::ROUTER_PREFIX as CHANNEL_PREFIX,
};
use crate::{
    middleware::RequestContext,
    rbac::{has_any_role, has_resource_operation, has_scope},
    AppState,
};
use actix_web::{
    http::{header, Method},
    web, HttpResponse,
};
use actix_web_validator::Path;
use base64::Engine as _;
use ng_gateway_common::permission::NGPermChecker;
use ng_gateway_error::{rbac::RBACError, web::WebError, WebResult};
use ng_gateway_models::{
    authentication::AuthenticatedPrincipal,
    constants::SYSTEM_ADMIN_ROLE_CODE,
    domain::prelude::PathId,
    enums::common::{EntityType, Operation},
    rbac::PermRule,
    web::WebResponse,
    Gateway, PermChecker,
};
use ng_gateway_repository::ChannelRepository;
use ng_gateway_sdk::southward::opcua_client::{ClientIdentity, CAPABILITY_PUBLIC_CERTIFICATE_BOOT};
use serde::Serialize;
use std::sync::Arc;

pub(crate) fn configure_routes(cfg: &mut web::ServiceConfig) {
    cfg.route(
        "/{id}/opcua-client/certificate",
        web::get().to(public_certificate_info),
    )
    .route(
        "/{id}/opcua-client/certificate.der",
        web::get().to(download_public_certificate),
    );
}

struct CertificateMaterial {
    public: Option<(Vec<u8>, CertificatePreview)>,
    configuration_revision: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CertificateInfo {
    mode: &'static str,
    configuration_revision: String,
    certificate: Option<CertificatePreview>,
}

pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &NGPermChecker,
) -> WebResult<(), RBACError> {
    for suffix in ["certificate", "certificate.der"] {
        perm_checker
            .register(
                Method::GET,
                format!("{router_prefix}{CHANNEL_PREFIX}/{{id}}/opcua-client/{suffix}"),
                has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                    .or(has_resource_operation(
                        EntityType::Channel,
                        Operation::Read,
                    )?)
                    .or(has_scope("channel:read")?),
            )
            .await?;
    }
    Ok(())
}

async fn public_certificate_info(
    params: Path<PathId>,
    state: web::Data<Arc<AppState>>,
    context: RequestContext,
) -> WebResult<HttpResponse> {
    let certificate = load_public_certificate(
        params.id,
        Arc::clone(&state.gateway),
        context.principal.ok_or(WebError::Unauthorized)?,
    )
    .await?;
    let (mode, public) = match certificate.public {
        Some((_, preview)) => ("secure", Some(preview)),
        None => ("none", None),
    };
    Ok(HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .insert_header((
            header::HeaderName::from_static("x-content-type-options"),
            "nosniff",
        ))
        .json(WebResponse::ok(CertificateInfo {
            mode,
            configuration_revision: certificate.configuration_revision.to_string(),
            certificate: public,
        })))
}

async fn download_public_certificate(
    params: Path<PathId>,
    state: web::Data<Arc<AppState>>,
    context: RequestContext,
) -> WebResult<HttpResponse> {
    let certificate = load_public_certificate(
        params.id,
        Arc::clone(&state.gateway),
        context.principal.ok_or(WebError::Unauthorized)?,
    )
    .await?;
    let (der, _) = certificate.public.ok_or_else(|| {
        WebError::BadRequest("SecurityMode=None has no client application certificate".into())
    })?;
    Ok(HttpResponse::Ok()
        .insert_header((header::CONTENT_TYPE, "application/pkix-cert"))
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .insert_header((
            header::HeaderName::from_static("x-content-type-options"),
            "nosniff",
        ))
        .insert_header((
            header::CONTENT_DISPOSITION,
            format!(
                "attachment; filename=\"ng-gateway-opcua-client-channel-{}.der\"",
                params.id
            ),
        ))
        .body(der))
}

async fn load_public_certificate(
    channel_id: i32,
    gateway: Arc<dyn Gateway>,
    principal: AuthenticatedPrincipal,
) -> WebResult<CertificateMaterial> {
    ChannelRepository::find_info_by_id(channel_id)
        .await?
        .ok_or(WebError::NotFound(EntityType::Channel.to_string()))?;
    let authority = gateway.southward_capabilities();
    let inventory = authority
        .inventory(channel_id, principal.clone())
        .await
        .map_err(WebError::from)?;
    let revision = inventory.configuration_revision;
    drop(inventory);
    let invocation = authority
        .admit(
            channel_id,
            CAPABILITY_PUBLIC_CERTIFICATE_BOOT.into(),
            revision.to_string().parse().map_err(WebError::from)?,
            principal,
        )
        .await
        .map_err(WebError::from)?;
    let capability = invocation
        .execute(bytes::Bytes::from_static(b"null"))
        .await
        .map_err(WebError::from)?;
    let identity: ClientIdentity =
        serde_json::from_slice(&capability.payload).map_err(|error| {
            WebError::InternalError(format!(
                "Invalid OPC UA client certificate response: {error}"
            ))
        })?;
    let (der_base64, sha256_hex) = match identity {
        ClientIdentity::None => {
            return Ok(CertificateMaterial {
                public: None,
                configuration_revision: capability.configuration_revision,
            });
        }
        ClientIdentity::Secure {
            der_base64,
            sha256_hex,
        } => (der_base64, sha256_hex),
    };
    if der_base64.len() > 90_000 {
        return Err(WebError::InternalError(
            "OPC UA client certificate response exceeds its budget".into(),
        ));
    }
    let der = base64::engine::general_purpose::STANDARD
        .decode(&der_base64)
        .map_err(|_| WebError::InternalError("Invalid certificate base64".into()))?;
    if der.is_empty() || der.len() > 64 * 1024 {
        return Err(WebError::InternalError(
            "OPC UA client certificate DER size is invalid".into(),
        ));
    }
    let preview = parse_preview(&der).map_err(|error| {
        WebError::InternalError(format!("OPC UA client certificate DER is invalid: {error}"))
    })?;
    if preview.sha256_hex() != sha256_hex {
        return Err(WebError::InternalError(
            "OPC UA client certificate digest differs from its DER".into(),
        ));
    }
    Ok(CertificateMaterial {
        public: Some((der, preview)),
        configuration_revision: capability.configuration_revision,
    })
}
