//! A passive OPC UA source is limited to already authorized Values. No Session,
//! discovery service or MonitoredItem can be constructed by this module.

use crate::types::OpcUaPoint;
use ng_gateway_models::{
    commissioning::{Acquisition, Entry, EntryKind, ObservedValue},
    sample::{PointSample, SampleValue},
};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::commissioning::observation::{Fact, Tap},
};
use serde_json::json;
use std::sync::Arc;

/// Retain an immutable projection only after the local observer accepted its memory.
pub(crate) struct Signal {
    point: Arc<OpcUaPoint>,
    sample: PointSample,
    acquisition: Acquisition,
}

/// Borrow only for the synchronous admission pass. An out-of-scope alias
/// cannot charge the observer or cause another subscription to be created.
#[derive(Clone, Copy)]
pub(crate) struct SignalView<'a> {
    pub point: &'a Arc<OpcUaPoint>,
    pub sample: &'a PointSample,
    pub acquisition: Acquisition,
}

impl Signal {
    pub(crate) fn offer_batch<'a>(
        tap: &Tap<Self>,
        views: impl IntoIterator<Item = SignalView<'a>>,
    ) {
        tap.offer_batch(
            views,
            |scope, view| {
                let point = view.point;
                if scope
                    .device
                    .as_ref()
                    .is_some_and(|s| s.parse().ok() != Some(point.device_id))
                {
                    return Ok(None);
                }
                if view.sample.point_id != point.id || view.sample.received_time.is_none() {
                    return Err(DriverError::ServiceUnavailable);
                }
                let heap = view
                    .sample
                    .retained_heap_bytes()
                    .ok_or(DriverError::DataAdmission)?;
                let retained = point
                    .node_id
                    .retained_bytes()
                    .saturating_mul(6)
                    .saturating_add(point.name.capacity())
                    .saturating_add(point.key.capacity())
                    .saturating_add(point.unit.as_ref().map_or(0, String::capacity))
                    .saturating_add(heap.saturating_mul(7))
                    .saturating_add(4096);
                Ok(Some((retained, view)))
            },
            |view| Self {
                point: Arc::clone(view.point),
                sample: view.sample.clone(),
                acquisition: view.acquisition,
            },
        );
    }
}

impl Fact for Signal {
    fn entry(self) -> DriverResult<Entry> {
        let point = &self.point;
        let node = point.node_id.to_string();
        let received = self
            .sample
            .received_time
            .ok_or(DriverError::ServiceUnavailable)?;
        let value = serde_json::to_value(SampleValue::new(&self.sample.value, "ieee754Bits"))
            .map_err(|_| DriverError::DataAdmission)?;
        Ok(Entry {
            native_id: node.clone(),
            parent: point.device_id.to_string(),
            label: point.name.clone(),
            purpose: EntryKind::Point,
            key: Some(point.key.clone()),
            data_type: Some(point.data_type),
            unit: point.unit.clone(),
            readable: true,
            writable: false,
            configuration: json!({"nodeId":node,"installedDeviceId":point.device_id,"installedPointId":point.id,
                "logicalType":self.sample.value_type}),
            sample: Some(ObservedValue {
                value,
                value_present: self.sample.value.is_some(),
                origin: Some(self.sample.origin),
                acquisition: self.acquisition,
                quality: Some(self.sample.source_quality),
                source_time: self.sample.source_time.map(|t| t.to_rfc3339()),
                received_ms: u64::try_from(received.timestamp_millis())
                    .map_err(|_| DriverError::DataAdmission)?,
            }),
            unavailable: None,
        })
    }
}
