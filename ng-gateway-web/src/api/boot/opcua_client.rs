//! Public OPC UA client identity for a configured southward channel.

use super::{
    certificate::preview::CertificatePreview,
    channel::{receiver, ROUTER_PREFIX as CHANNEL_PREFIX},
    topology::TopologyReads,
};
use crate::{
    capability::{
        certificate::{Der, Owned},
        ObservationBody,
    },
    extractors::ValidatedPath,
    ingress::RequestArrival,
    middleware::RequestContext,
    rbac::{has_any_role, has_resource_operation, has_scope},
    response::{error::WebError, WebResponse, WebResult},
    ManagementServices,
};
use actix_web::{
    http::{header, Method},
    web, HttpResponse,
};
use bytes::Bytes;
use header::HeaderName;
use ng_gateway_domain::{
    domain::{
        capability::{CapabilityInstallation, CapabilityTarget},
        common::PathId,
    },
    enums::common::{EntityType, Operation},
    error::{rbac::RBACError, NGError},
    ports::{
        capability::{Capabilities, Observation, ObservationResponse},
        channel_read::ChannelRead,
    },
    rbac::{PermRule, SYSTEM_ADMIN_ROLE_CODE},
    web::input::RequestInput,
    PermChecker,
};
use ng_gateway_models::identity::ConfigurationRevision;
use ng_gateway_sdk::southward::opcua_client::{ClientIdentity, CAPABILITY_PUBLIC_CERTIFICATE_BOOT};
use serde::{Serialize, Serializer};
use std::sync::Arc;
use web::{Data, ServiceConfig};

pub(crate) fn configure_routes(cfg: &mut ServiceConfig) {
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
    public: Option<Der>,
    identity: Owned<ClientIdentity>,
    configuration_revision: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CertificateInfo<'a> {
    mode: &'static str,
    configuration_revision: RevisionDisplay,
    certificate: Option<CertificatePreview<'a>>,
}

/// Keep the decimal wire string without allocating an intermediate revision String.
struct RevisionDisplay(u64);
impl Serialize for RevisionDisplay {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0)
    }
}

pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &dyn PermChecker,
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
    params: ValidatedPath<PathId>,
    state: Data<ManagementServices>,
    context: RequestContext,
    arrival: RequestArrival,
) -> WebResult<HttpResponse> {
    let certificate = load_public_certificate(
        params.id,
        &state.topology,
        state.capabilities.as_ref(),
        Observation {
            principal: context.principal.ok_or(WebError::Unauthorized)?,
            received_at: context.received_at,
        },
        arrival.fixed(())?,
    )
    .await?;
    let (mode, public) = match &certificate.public {
        Some(der) => ("secure", Some(CertificatePreview::parse(der.as_ref())?)),
        None => ("none", None),
    };
    let publication = Arc::clone(certificate.identity.publication());
    publication.verify().await.map_err(WebError::from)?;
    let reply = publication
        .context()
        .respond(&WebResponse::ok(CertificateInfo {
            mode,
            configuration_revision: RevisionDisplay(certificate.configuration_revision),
            certificate: public,
        }))
        .map_err(|error| WebError::from(NGError::from(error)))?;
    let result = ObservationResponse::new(reply, publication).map_err(WebError::from)?;
    ObservationBody::from(result).into_response(
        HttpResponse::Ok()
            .insert_header((header::CACHE_CONTROL, "no-store"))
            .insert_header((HeaderName::from_static("x-content-type-options"), "nosniff")),
    )
}

async fn download_public_certificate(
    params: ValidatedPath<PathId>,
    state: Data<ManagementServices>,
    context: RequestContext,
    arrival: RequestArrival,
) -> WebResult<HttpResponse> {
    let certificate = load_public_certificate(
        params.id,
        &state.topology,
        state.capabilities.as_ref(),
        Observation {
            principal: context.principal.ok_or(WebError::Unauthorized)?,
            received_at: context.received_at,
        },
        arrival.fixed(())?,
    )
    .await?;
    certificate
        .identity
        .publication()
        .verify()
        .await
        .map_err(WebError::from)?;
    let der = certificate.public.ok_or_else(|| {
        WebError::BadRequest("SecurityMode=None has no client application certificate".into())
    })?;
    ObservationBody::from(der).into_response(
        HttpResponse::Ok()
            .insert_header((header::CONTENT_TYPE, "application/pkix-cert"))
            .insert_header((header::CACHE_CONTROL, "no-store"))
            .insert_header((HeaderName::from_static("x-content-type-options"), "nosniff"))
            .insert_header((
                header::CONTENT_DISPOSITION,
                format!(
                    "attachment; filename=\"ng-gateway-opcua-client-channel-{}.der\"",
                    params.id
                ),
            )),
    )
}

async fn load_public_certificate(
    channel_id: i32,
    topology: &TopologyReads,
    authority: &dyn Capabilities,
    observation: Observation,
    receiving: RequestInput<()>,
) -> WebResult<CertificateMaterial> {
    let receiving = receiving.into_parts().retention;
    let reader = topology.reader()?;
    let snapshot = receiver::load(reader, ChannelRead::Detail(channel_id), &receiving).await?;
    // Preserve the persisted-data gate before inventory admission without reading runtime fields.
    let validated = receiver::receive_metadata(snapshot)?;
    drop(receiving);
    let revision: ConfigurationRevision = validated
        .configuration
        .as_ref()
        .ok_or(WebError::ServiceUnavailable)?
        .desired_revision
        .parse::<ConfigurationRevision>()
        .map_err(|reason| WebError::from(NGError::ConfigurationError(reason.into())))?;
    drop(validated);
    let selected = channel_id
        .try_into()
        .map_err(|_| WebError::BadRequest("invalid channel".into()))?;
    let inventory = authority
        .inventory(CapabilityTarget::Channel(selected), observation.clone())
        .await
        .map_err(WebError::from)?;
    if inventory.configuration_revision != u64::from(revision) {
        return Err(WebError::Conflict(
            "channel certificate revision changed".into(),
        ));
    }
    drop(inventory);
    let invocation = authority
        .admit(
            CapabilityInstallation::Channel(selected, revision),
            CAPABILITY_PUBLIC_CERTIFICATE_BOOT.into(),
            observation,
        )
        .await
        .map_err(WebError::from)?;
    let capability = invocation
        .execute(Bytes::from_static(b"null"))
        .await
        .map_err(WebError::from)?;
    let configuration_revision = capability.configuration_revision;
    let identity = Owned::<ClientIdentity>::decode(capability)
        .await
        .map_err(WebError::from)?;
    let Some(der) = identity.der().map_err(WebError::from)? else {
        return Ok(CertificateMaterial {
            public: None,
            configuration_revision,
            identity,
        });
    };
    let _preview = CertificatePreview::parse(der.as_ref()).map_err(|error| {
        WebError::InternalError(format!("OPC UA client certificate DER is invalid: {error}"))
    })?;
    Ok(CertificateMaterial {
        public: Some(der),
        configuration_revision,
        identity,
    })
}
