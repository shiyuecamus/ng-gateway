//! Compile the admitted model in the receiving native image from its exact original.

use ng_gateway_sdk::{
    engineering::{
        model_input::{ModelBounds, ModelInput},
        Provenance,
    },
    error::{DriverError, DriverResult},
};
use ng_proto_iec61850::{
    engineering::Model,
    scl::{encoding::NormalizedXml, Document, Limits},
};

/// Use the canonical SCL parser under the original host's exact configuration.
pub fn compile(input: &ModelInput) -> DriverResult<Model> {
    let (
        ModelBounds::Scl {
            normalization_limit,
            limits: raw,
        },
        Provenance::Scl { profile },
    ) = (input.bounds, input.source.provenance())
    else {
        return Err(DriverError::ValidationError(
            "source is not a committed SCL input".into(),
        ));
    };
    let original = NormalizedXml::new(&input.source.bytes, normalization_limit)
        .map_err(|error| DriverError::ValidationError(error.to_string()))?;
    let limits = Limits {
        max_input_bytes: size(raw.max_input_bytes)?,
        max_events: size(raw.max_events)?,
        max_xml_nodes: size(raw.max_xml_nodes)?,
        max_xml_depth: size(raw.max_xml_depth)?,
        max_token_bytes: size(raw.max_token_bytes)?,
        max_attributes_per_node: size(raw.max_attributes_per_node)?,
        max_decoded_bytes: size(raw.max_decoded_bytes)?,
        max_namespace_work: size(raw.max_namespace_work)?,
        max_reference_work: size(raw.max_reference_work)?,
        max_model_nodes: size(raw.max_model_nodes)?,
        max_model_bytes: size(raw.max_model_bytes)?,
        max_type_depth: size(raw.max_type_depth)?,
        max_expanded_elements: size(raw.max_expanded_elements)?,
    };
    if original.bytes().len() != limits.max_input_bytes {
        return Err(DriverError::ValidationError(
            "SCL normalization differs from the verified input".into(),
        ));
    }
    let document = Document::parse(original.bytes(), limits)
        .map_err(|error| DriverError::ValidationError(error.to_string()))?;
    if document.profile().identifier() != profile.as_str() {
        return Err(DriverError::ValidationError(
            "SCL profile differs from its committed source".into(),
        ));
    }
    document
        .compile()
        .map_err(|error| DriverError::ValidationError(error.to_string()))
}

fn size(value: u64) -> DriverResult<usize> {
    usize::try_from(value).map_err(|_| DriverError::DataAdmission)
}
