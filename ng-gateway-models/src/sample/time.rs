//! Explicit clock provenance and deterministic timestamp selection at output boundaries.

use super::{PointSample, QualityValidity, SampleUpdateKind};
use crate::sample::Freshness;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Availability of an absolute source timestamp, independent of source-clock quality.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SourceTimeStatus {
    /// No source observation has established this point yet.
    NotObserved,
    /// The observation did not carry a source timestamp.
    NotProvided,
    /// Engineering has not bound a companion source-time field.
    NotBound,
    /// The protocol supplied only a partial calendar or relative time.
    Partial,
    /// Required timezone, century or seasonal interpretation is not configured.
    Uninterpreted,
    /// The supplied calendar fields cannot represent a valid instant.
    Invalid,
    /// An absolute timestamp was supplied; its quality remains independent.
    Provided,
}

/// Meaning of a protocol timestamp that does not belong to an individual measurement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[repr(u8)]
pub enum ProtocolTimeKind {
    /// The upstream OPC UA server received or verified the variable.
    UpstreamServer = 0,
    /// The source created a report or buffered report entry.
    ReportCreated = 1,
    /// The GOOSE publisher changed its data-set state.
    DatasetStateChanged = 2,
}

impl From<ProtocolTimeKind> for u8 {
    fn from(kind: ProtocolTimeKind) -> Self {
        kind as u8
    }
}

impl TryFrom<u8> for ProtocolTimeKind {
    type Error = u8;

    fn try_from(raw: u8) -> Result<Self, Self::Error> {
        match raw {
            n if n == Self::UpstreamServer as u8 => Ok(Self::UpstreamServer),
            n if n == Self::ReportCreated as u8 => Ok(Self::ReportCreated),
            n if n == Self::DatasetStateChanged as u8 => Ok(Self::DatasetStateChanged),
            n => Err(n),
        }
    }
}

/// Protocol-level clock evidence; never a substitute for per-point source time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProtocolTimestamp {
    /// Protocol-defined role of this timestamp.
    pub kind: ProtocolTimeKind,
    /// Absolute UTC instant after protocol-specific interpretation.
    pub time: DateTime<Utc>,
}

/// Physical clock role selected for an exported data timestamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DataTimeOrigin {
    /// Unmodified and admissible source timestamp.
    Source,
    /// Reception of this observation at the gateway.
    GatewayReceived,
    /// A gateway-owned freshness transition.
    GatewayStateChanged,
}

/// Evidence explaining why an output used the gateway reception clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum DataTimeFallback {
    /// No usable absolute source instant was supplied.
    Unavailable {
        /// Availability established by the original observation.
        status: SourceTimeStatus,
    },
    /// The source explicitly marked its time invalid.
    Invalid,
    /// The source explicitly reported a failed clock.
    ClockFailure,
    /// The source explicitly reported an unsynchronized clock.
    Unsynchronized,
}

/// Derived output time, retaining its origin and any source-time fallback evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DataTimestamp {
    /// Selected instant; re-publication and retries do not change it.
    pub time: DateTime<Utc>,
    /// Clock that actually supplied the instant.
    pub origin: DataTimeOrigin,
    /// Reason for reception-clock fallback, absent for source and freshness clocks.
    pub fallback: Option<DataTimeFallback>,
}

impl PointSample {
    /// Validate clock evidence before admitting or deserializing a complete sample.
    pub fn validate_time(&self) -> Result<(), &'static str> {
        if self.update_kind == SampleUpdateKind::SourceGap && self.freshness != Freshness::Stale {
            return Err("a source gap must be stale");
        }
        if (self.source_time_status == SourceTimeStatus::Provided) != self.source_time.is_some() {
            return Err("source timestamp and availability disagree");
        }
        if self.update_kind == SampleUpdateKind::Observation && self.received_time.is_none() {
            return Err("source observation requires reception time");
        }
        if self.received_time.is_none()
            && (self.value.is_some() || self.freshness == Freshness::Current)
        {
            return Err("initialized or current point requires reception time");
        }
        if (self.source_time_status == SourceTimeStatus::NotObserved)
            != self.received_time.is_none()
        {
            return Err("source observation and time availability disagree");
        }
        Ok(())
    }

    /// Select the output clock without modifying source evidence or synthesizing initialization.
    pub fn data_time(&self) -> Option<DataTimestamp> {
        let received = self.received_time?;
        if self.update_kind != SampleUpdateKind::Observation {
            return Some(DataTimestamp {
                time: self.state_changed_at,
                origin: DataTimeOrigin::GatewayStateChanged,
                fallback: None,
            });
        }
        let fallback = if self.source_time.is_none() {
            Some(DataTimeFallback::Unavailable {
                status: self.source_time_status,
            })
        } else if let Some(quality) = &self.time_quality {
            if quality.clock_failure == Some(true) {
                Some(DataTimeFallback::ClockFailure)
            } else if quality.clock_not_synchronized == Some(true) {
                Some(DataTimeFallback::Unsynchronized)
            } else if quality.validity == QualityValidity::Invalid {
                Some(DataTimeFallback::Invalid)
            } else {
                None
            }
        } else {
            None
        };
        Some(DataTimestamp {
            time: if fallback.is_none() {
                self.source_time?
            } else {
                received
            },
            origin: if fallback.is_none() {
                DataTimeOrigin::Source
            } else {
                DataTimeOrigin::GatewayReceived
            },
            fallback,
        })
    }

    /// Time the gateway received a value or learned its current freshness status.
    pub fn gateway_time(&self) -> Option<DateTime<Utc>> {
        self.received_time.map(|received| {
            if self.update_kind != SampleUpdateKind::Observation {
                self.state_changed_at
            } else {
                received
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        sample::{Freshness, TimeQuality},
        value::NGValue,
    };
    use chrono::Duration;
    use serde_json::Value;
    use std::{error::Error, sync::Arc};

    /// Test times are deliberately fixed so processing time cannot satisfy the assertions.
    fn received() -> DateTime<Utc> {
        DateTime::UNIX_EPOCH + Duration::days(20_000)
    }

    /// All absence reasons retain a real reception clock and survive the canonical wire.
    #[test]
    fn unavailable_source_times_never_become_source_instants() -> Result<(), Box<dyn Error>> {
        for status in [
            SourceTimeStatus::NotProvided,
            SourceTimeStatus::NotBound,
            SourceTimeStatus::Partial,
            SourceTimeStatus::Uninterpreted,
            SourceTimeStatus::Invalid,
        ] {
            let mut sample =
                PointSample::observed(1, Arc::from("value"), NGValue::UInt16(7), received());
            sample.source_time_status = status;
            let selected = sample.data_time().ok_or("missing data time")?;
            assert_eq!(selected.time, received());
            assert_eq!(selected.origin, DataTimeOrigin::GatewayReceived);
            assert_eq!(
                selected.fallback,
                Some(DataTimeFallback::Unavailable { status })
            );
            let json = serde_json::to_value(&sample)?;
            assert!(json["sourceTime"].is_null());
            assert!(json.get("reportTime").is_none());
            assert_eq!(serde_json::from_value::<PointSample>(json)?, sample);
        }
        Ok(())
    }

    /// An old source clock may correctly describe an unchanged value and is never rewritten.
    #[test]
    fn resolved_source_time_without_adverse_clock_evidence_is_preserved(
    ) -> Result<(), Box<dyn Error>> {
        let source = received() - Duration::days(30);
        let sample =
            PointSample::observed(1, Arc::from("value"), NGValue::Boolean(true), received())
                .with_source_time(Some(source));
        assert_eq!(
            sample.data_time(),
            Some(DataTimestamp {
                time: source,
                origin: DataTimeOrigin::Source,
                fallback: None
            })
        );
        assert_eq!(
            serde_json::from_value::<PointSample>(serde_json::to_value(&sample)?)?,
            sample
        );
        Ok(())
    }

    /// Known clock faults affect exported selection while retaining the exact device timestamp.
    #[test]
    fn unreliable_clock_fallback_preserves_all_source_evidence() -> Result<(), Box<dyn Error>> {
        for (failure, unsynchronized, validity, expected) in [
            (
                Some(true),
                None,
                QualityValidity::Unknown,
                DataTimeFallback::ClockFailure,
            ),
            (
                None,
                Some(true),
                QualityValidity::Unknown,
                DataTimeFallback::Unsynchronized,
            ),
            (
                None,
                None,
                QualityValidity::Invalid,
                DataTimeFallback::Invalid,
            ),
        ] {
            let source = received() - Duration::seconds(10);
            let mut sample =
                PointSample::observed(1, Arc::from("value"), NGValue::Boolean(true), received())
                    .with_source_time(Some(source));
            sample.time_quality = Some(TimeQuality {
                validity,
                clock_failure: failure,
                clock_not_synchronized: unsynchronized,
                leap_seconds_known: None,
                summer_time: None,
                substituted: None,
                accuracy: None,
                raw: None,
            });
            assert_eq!(
                sample.data_time(),
                Some(DataTimestamp {
                    time: received(),
                    origin: DataTimeOrigin::GatewayReceived,
                    fallback: Some(expected)
                })
            );
            assert_eq!(sample.source_time, Some(source));
            assert_eq!(
                serde_json::from_value::<PointSample>(serde_json::to_value(&sample)?)?,
                sample
            );
        }
        Ok(())
    }

    /// A freshness event is timestamped as a state transition without renewing the observation.
    #[test]
    fn stale_transition_and_republication_keep_distinct_clocks() {
        let source = received() - Duration::seconds(10);
        let sample =
            PointSample::observed(1, Arc::from("value"), NGValue::Boolean(true), received())
                .with_source_time(Some(source));
        let changed = received() + Duration::seconds(5);
        let stale = sample.with_freshness(Freshness::Stale, changed);
        assert_eq!(
            stale.data_time(),
            Some(DataTimestamp {
                time: changed,
                origin: DataTimeOrigin::GatewayStateChanged,
                fallback: None
            })
        );
        assert_eq!(stale.source_time, Some(source));
        assert_eq!(stale.received_time, Some(received()));
        assert_eq!(stale.gateway_time(), Some(changed));
        assert_eq!(stale.data_time(), stale.clone().data_time());
    }

    /// No initialization path may manufacture a source, reception or exported data time.
    #[test]
    fn initialization_has_no_data_or_gateway_timestamp() -> Result<(), Box<dyn Error>> {
        let sample = PointSample::uninitialized(1, Arc::from("value"), received());
        assert_eq!(sample.data_time(), None);
        assert_eq!(sample.gateway_time(), None);
        let json = serde_json::to_value(&sample)?;
        assert!(json["dataTime"].is_null());
        assert_eq!(serde_json::from_value::<PointSample>(json)?, sample);
        Ok(())
    }

    /// A freshness marker cannot manufacture an initialized value without any observation.
    #[test]
    fn freshness_requires_reception() {
        let mut sample = PointSample::uninitialized(1, Arc::from("value"), received());
        sample.value = Some(NGValue::Boolean(true));
        assert!(sample.validate_time().is_err());
        sample.value = None;
        sample.freshness = Freshness::Current;
        assert!(sample.validate_time().is_err());
    }

    /// Forged availability and derived timestamps are rejected at the wire boundary.
    #[test]
    fn conflicting_or_forged_time_evidence_is_rejected() -> Result<(), Box<dyn Error>> {
        let sample =
            PointSample::observed(1, Arc::from("value"), NGValue::Boolean(true), received());
        let json = serde_json::to_value(&sample)?;
        for (field, value) in [
            ("sourceTimeStatus", serde_json::json!("provided")),
            ("sourceTime", serde_json::json!(received())),
            ("dataTime", Value::Null),
            ("reportTime", serde_json::json!(received())),
        ] {
            let mut forged = json.clone();
            forged[field] = value;
            assert!(
                serde_json::from_value::<PointSample>(forged).is_err(),
                "accepted forged {field}"
            );
        }
        Ok(())
    }
}
