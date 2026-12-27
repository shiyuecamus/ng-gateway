//! Display evidence has no client-side deserializer or authority to produce a sample.

use crate::management::{
    connection::DecimalU64,
    sample::{OriginView, SourceQualityView},
};
use ng_gateway_models::commissioning::{Acquisition, ObservedValue};
use serde::{Serialize, Serializer};
use serde_json::Value;

/// The remote derive checks every variant against the driver's actual wire model.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
#[serde(remote = "Acquisition", tag = "kind", rename_all = "snake_case")]
enum AcquisitionView {
    OpcuaRead,
    OpcuaSubscription {
        requested_sampling_ms: u32,
        #[cfg_attr(test, schemars(range(min = 1)))]
        requested_publishing_ms: u32,
        #[cfg_attr(test, schemars(range(min = 1)))]
        requested_queue_size: u32,
        #[cfg_attr(test, schemars(range(min = 0)))]
        revised_sampling_ms: f64,
        revised_publishing_ms: f64,
        #[cfg_attr(test, schemars(range(min = 1)))]
        revised_queue_size: u32,
        discard_oldest: bool,
    },
    Iec104 {
        #[cfg_attr(test, schemars(range(min = 1, max = 63)))]
        cause: u8,
        originator: u8,
        negative: bool,
    },
    MmsRead,
    MmsReport,
    Goose,
}

/// The last observation at this address. Missing report fields are never filled from cache.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub(super) struct SampleView<'a> {
    /// How the driver obtained this particular observation.
    #[serde(with = "AcquisitionView")]
    #[cfg_attr(test, schemars(with = "AcquisitionView"))]
    acquisition: Acquisition,
    value_present: bool,
    #[cfg_attr(test, schemars(with = "crate::management::schema::JsonValue"))]
    value: &'a Value,
    quality: Option<SourceQualityView<'a>>,
    origin: Option<OriginView<'a>>,
    source_time: Option<&'a str>,
    received_ms: DecimalU64,
}

impl<'a> From<&'a ObservedValue> for SampleView<'a> {
    fn from(value: &'a ObservedValue) -> Self {
        Self {
            acquisition: value.acquisition,
            value_present: value.value_present,
            value: &value.value,
            quality: value.quality.as_ref().map(SourceQualityView::from),
            origin: value.origin.as_ref().map(OriginView::from),
            source_time: value.source_time.as_deref(),
            received_ms: DecimalU64(value.received_ms),
        }
    }
}

pub(super) fn serialize<S: Serializer>(
    sample: &Option<ObservedValue>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    sample.as_ref().map(SampleView::from).serialize(serializer)
}
