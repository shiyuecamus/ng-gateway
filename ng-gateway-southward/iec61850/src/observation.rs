//! A driver-side observer can retain a normal sample or a single accepted report patch.
//! It owns no handle to a socket, scheduler, report control block or control service.

#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::model::GoosePoint;
use crate::{
    config::{config_error, PointConfig},
    model::Point,
};
use chrono::{DateTime, Utc};
use ng_gateway_models::{
    commissioning::{binding::Iec61850, Acquisition, Entry, EntryKind, ObservedValue},
    sample::{PointSample, SampleOrigin, SampleUpdateKind, SampleValue, SourceQuality},
    value::NGValue,
};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    ingress::{PointPatch, SourceTimeUpdate},
    southward::{
        commissioning::{
            observation::{Fact, Tap},
            ObservationScope,
        },
        RuntimePoint,
    },
};
use serde_json::{self, Value};
use std::sync::Arc;

pub(crate) struct Signal {
    acquisition: Acquisition,
    point: Arc<dyn RuntimePoint>,
    domain: Arc<str>,
    value: Option<NGValue>,
    quality: Option<SourceQuality>,
    origin: SampleOrigin,
    time: Option<DateTime<Utc>>,
    received: DateTime<Utc>,
}

/// Both MMS polling and GOOSE present complete samples. Only genuine source
/// observations in the requested logical device participate in loss accounting.
#[derive(Clone, Copy)]
struct Received<'a> {
    domain: &'a Arc<str>,
    sample: &'a PointSample,
    at: DateTime<Utc>,
}

impl<'a> Received<'a> {
    fn select(
        scope: &ObservationScope,
        domain: &'a Arc<str>,
        point_id: i32,
        sample: &'a PointSample,
    ) -> DriverResult<Option<Self>> {
        if scope
            .device
            .as_deref()
            .is_some_and(|d| d != domain.as_ref())
            || sample.update_kind != SampleUpdateKind::Observation
        {
            return Ok(None);
        }
        if sample.point_id != point_id {
            return Err(DriverError::ServiceUnavailable);
        }
        Ok(Some(Self {
            domain,
            sample,
            at: sample
                .received_time
                .ok_or(DriverError::ServiceUnavailable)?,
        }))
    }

    fn capture(self, point: Arc<dyn RuntimePoint>, acquisition: Acquisition) -> Signal {
        Signal {
            acquisition,
            point,
            domain: Arc::clone(self.domain),
            value: self.sample.value.clone(),
            quality: Some(self.sample.source_quality.clone()),
            origin: self.sample.origin.clone(),
            time: self.sample.source_time,
            received: self.at,
        }
    }
}

impl Signal {
    pub(crate) fn poll(tap: &Tap<Self>, point: &Arc<Point>, sample: &PointSample) {
        tap.offer(
            |scope| {
                let Some(view) = Received::select(scope, &point.root.domain, point.id, sample)?
                else {
                    return Ok(None);
                };
                let heap = sample
                    .retained_heap_bytes()
                    .ok_or(DriverError::DataAdmission)?;
                let retained = heap
                    .saturating_mul(8)
                    .saturating_add(4096 + point.source_id.len() * 6);
                Ok(Some((retained, view)))
            },
            |view| {
                view.capture(
                    Arc::clone(point) as Arc<dyn RuntimePoint>,
                    Acquisition::MmsRead,
                )
            },
        );
    }

    /// Do not invent a value, quality or timestamp from an older RCB baseline.
    pub(crate) fn reports<'a>(
        tap: &Tap<Self>,
        patches: &'a [PointPatch],
        resolve: impl Fn(i32) -> Option<&'a Arc<Point>>,
    ) {
        tap.offer_batch(
            patches,
            |scope, patch| {
                let point = resolve(patch.point_id).ok_or(DriverError::ServiceUnavailable)?;
                if scope
                    .device
                    .as_deref()
                    .is_some_and(|d| d != point.root.domain.as_ref())
                {
                    return Ok(None);
                }
                if patch.point_id != point.id || patch.device_id != point.device_id {
                    return Err(DriverError::ServiceUnavailable);
                }
                let heap = patch
                    .value
                    .as_ref()
                    .map_or(Some(0), NGValue::retained_heap_bytes)
                    .ok_or(DriverError::DataAdmission)?;
                let retained = heap
                    .saturating_add(patch.origin.source_id.as_ref().map_or(0, |s| s.len()))
                    .saturating_add(point.source_id.len())
                    .saturating_mul(8)
                    .saturating_add(4096);
                Ok(Some((retained, (point, patch))))
            },
            |(point, patch)| Self {
                acquisition: Acquisition::MmsReport,
                point: Arc::clone(point) as Arc<dyn RuntimePoint>,
                domain: Arc::clone(&point.root.domain),
                value: patch.value.clone(),
                quality: patch.source_quality.clone(),
                origin: patch.origin.clone(),
                time: match &patch.source_time {
                    Some(SourceTimeUpdate::Provided(time)) => Some(time.time),
                    _ => None,
                },
                received: patch.received_time,
            },
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn goose<'a>(
        tap: &Tap<Self>,
        domain: &'a Arc<str>,
        samples: impl Iterator<Item = (&'a Arc<dyn RuntimePoint>, &'a PointSample)>,
    ) {
        tap.offer_batch(
            samples,
            |scope, (point, sample)| {
                let Some(view) = Received::select(scope, domain, point.id(), sample)? else {
                    return Ok(None);
                };
                let binding = point
                    .downcast_ref::<GoosePoint>()
                    .ok_or(DriverError::ServiceUnavailable)?;
                let heap = sample
                    .retained_heap_bytes()
                    .ok_or(DriverError::DataAdmission)?;
                let path_bytes = std::iter::once(&binding.config.value)
                    .chain(binding.config.quality.iter())
                    .chain(binding.config.time.iter())
                    .try_fold(0usize, |sum, field| {
                        sum.checked_add(field.path.len().checked_mul(320)?)
                    })
                    .ok_or(DriverError::DataAdmission)?;
                let retained = heap
                    .saturating_add(path_bytes)
                    .saturating_mul(8)
                    .saturating_add(4096);
                Ok(Some((retained, (point, view))))
            },
            |(point, view)| view.capture(Arc::clone(point), Acquisition::Goose),
        );
    }

    fn configuration(&self) -> DriverResult<PointConfig> {
        if let Some(point) = self.point.downcast_ref::<Point>() {
            return Ok(PointConfig::Read(point.config.clone()));
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(point) = self.point.downcast_ref::<GoosePoint>() {
            return Ok(PointConfig::GooseRead(point.config.clone()));
        }
        Err(config_error("unrecognized IEC 61850 observation"))
    }
}

impl Fact for Signal {
    fn entry(self) -> DriverResult<Entry> {
        let mut configuration =
            serde_json::to_value(self.configuration()?).map_err(|_| DriverError::DataAdmission)?;
        let native_id = Iec61850::try_from(&configuration)
            .and_then(Iec61850::coordinate)
            .map_err(|_| config_error("missing IEC 61850 observed address"))?;
        configuration["installedPointId"] = Value::from(self.point.id());
        configuration["installedDeviceId"] = Value::from(self.point.device_id());
        let value = serde_json::to_value(SampleValue::new(&self.value, "ieee754Bits"))
            .map_err(|_| DriverError::DataAdmission)?;
        Ok(Entry {
            native_id,
            parent: self.domain.to_string(),
            label: self.point.name().to_owned(),
            purpose: EntryKind::Point,
            key: Some(self.point.key().to_owned()),
            data_type: Some(self.point.data_type()),
            unit: self.point.unit().map(str::to_owned),
            readable: true,
            writable: false,
            configuration,
            sample: Some(ObservedValue {
                value,
                value_present: self.value.is_some(),
                origin: Some(self.origin),
                quality: self.quality,
                acquisition: self.acquisition,
                source_time: self.time.map(|time| time.to_rfc3339()),
                received_ms: u64::try_from(self.received.timestamp_millis())
                    .map_err(|_| DriverError::DataAdmission)?,
            }),
            unavailable: None,
        })
    }
}
