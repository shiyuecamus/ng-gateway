//! Preserve the admitted source's exact schema and namespace role.

use ng_gateway_sdk::{
    engineering::{
        model_input::{ModelBounds, ModelInput},
        NsdIdentity, NsdRole, Provenance,
    },
    error::{DriverError, DriverResult},
};
use ng_proto_iec61850::nsd;

/// The real protocol-to-SDK adapter borrows one complete original identity owner.
pub struct NamespaceFacts<'a>(pub &'a nsd::Identity);

/// Select the exact protocol role declared by the committed SDK identity.
pub fn role(role: NsdRole) -> nsd::Role {
    match role {
        NsdRole::Data => nsd::Role::Data,
        NsdRole::Service => nsd::Role::Service,
        NsdRole::Applicability => nsd::Role::Applicability,
    }
}

/// Build the original namespace graph under its exact installed limits and cancellation.
pub fn compile(
    input: &ModelInput,
    checkpoint: &mut dyn FnMut() -> Result<(), nsd::Error>,
) -> DriverResult<nsd::Document> {
    let (ModelBounds::Nsd(raw), Provenance::Nsd { schema, identity }) =
        (input.bounds, input.source.provenance())
    else {
        return Err(DriverError::ValidationError(
            "source is not a committed NSD input".into(),
        ));
    };
    let limits = nsd::Limits {
        max_input_bytes: size(raw.max_input_bytes)?,
        max_work: size(raw.max_work)?,
        max_nodes: size(raw.max_nodes)?,
        max_depth: size(raw.max_depth)?,
        max_bytes: size(raw.max_bytes)?,
    };
    let namespace = nsd::Document::parse(
        &input.source.bytes,
        role(identity.role()),
        limits,
        checkpoint,
    )
    .map_err(|error| match error {
        nsd::Error::Capacity { resource, .. } => DriverError::ResourceExhausted {
            resource: resource.into(),
        },
        nsd::Error::Cancelled => DriverError::ServiceUnavailable,
        error => DriverError::ValidationError(error.to_string()),
    })?;
    if namespace.format().identifier() != schema.as_str()
        || NsdIdentity::from(NamespaceFacts(namespace.identity())) != *identity
    {
        return Err(DriverError::ValidationError(
            "NSD role or schema differs from the committed source".into(),
        ));
    }
    Ok(namespace)
}

fn size(value: u64) -> DriverResult<usize> {
    usize::try_from(value).map_err(|_| DriverError::DataAdmission)
}

impl From<NamespaceFacts<'_>> for NsdIdentity {
    /// Convert exact original facts without assigning a namespace to applicability files.
    fn from(value: NamespaceFacts<'_>) -> Self {
        match value.0 {
            nsd::Identity::Data(data) => {
                let component = &data.component;
                Self::Data {
                    namespace: component.namespace.id.to_string(),
                    namespace_type: data.purpose.map(|purpose| purpose.to_string()),
                    version: component.namespace.version,
                    revision: component.namespace.revision,
                    release: component.release,
                    publication_stage: component.publication_stage.to_string(),
                }
            }
            nsd::Identity::Service(component) => Self::Service {
                namespace: component.namespace.id.to_string(),
                version: component.namespace.version,
                revision: component.namespace.revision,
                release: component.release,
                publication_stage: component.publication_stage.to_string(),
            },
            nsd::Identity::Applicability(application) => Self::Applicability {
                version: application.version,
                date: application.date.to_string(),
            },
        }
    }
}
