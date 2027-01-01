//! Shared management projection for the original protocol quality and generations.

use super::connection::DecimalU64;
use ng_gateway_models::{
    generation::{ConfigEpoch, SessionEpoch},
    sample::{QualityValidity, RawQuality, SampleOrigin, SourceQuality},
};
#[cfg(test)]
use schemars::{Schema, SchemaGenerator};
use serde::Serialize;

#[cfg(test)]
fn validity_schema(_: &mut SchemaGenerator) -> Schema {
    schemars::json_schema!({"type":"string","enum":["unknown","good","questionable","invalid"]})
}

#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub(super) struct RawQualityView<'a> {
    protocol: &'a str,
    bytes: &'a [u8],
    bit_len: u16,
}

impl<'a> From<&'a RawQuality> for RawQualityView<'a> {
    fn from(quality: &'a RawQuality) -> Self {
        Self {
            protocol: &quality.protocol,
            bytes: &quality.bytes,
            bit_len: quality.bit_len,
        }
    }
}

#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub(super) struct SourceQualityView<'a> {
    #[cfg_attr(test, schemars(schema_with = "validity_schema"))]
    validity: QualityValidity,
    raw: Option<RawQualityView<'a>>,
    test: Option<bool>,
}

impl<'a> From<&'a SourceQuality> for SourceQualityView<'a> {
    fn from(quality: &'a SourceQuality) -> Self {
        Self {
            validity: quality.validity,
            raw: quality.raw.as_ref().map(RawQualityView::from),
            test: quality.test,
        }
    }
}

#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub(super) struct OriginView<'a> {
    source_id: Option<&'a str>,
    #[cfg_attr(test, schemars(with = "Option<DecimalU64>"))]
    config_epoch: Option<ConfigEpoch>,
    #[cfg_attr(test, schemars(with = "Option<DecimalU64>"))]
    session_epoch: Option<SessionEpoch>,
    source_epoch: Option<DecimalU64>,
}

impl<'a> From<&'a SampleOrigin> for OriginView<'a> {
    fn from(origin: &'a SampleOrigin) -> Self {
        Self {
            source_id: origin.source_id.as_deref(),
            config_epoch: origin.config_epoch,
            session_epoch: origin.session_epoch,
            source_epoch: origin.source_epoch.map(DecimalU64),
        }
    }
}
