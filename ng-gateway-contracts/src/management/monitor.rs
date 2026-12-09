//! Requests and responses for the management monitor stream.

use super::connection::DecimalU64;
use chrono::{DateTime, Utc};
use ng_gateway_models::{
    sample::{
        time::{DataTimestamp, ProtocolTimestamp, SourceTimeStatus},
        Freshness, PointSample, QualityValidity, RawQuality, SampleUpdateKind, SampleValue,
        TimeQuality,
    },
    value::data_type::DataType,
};
use serde::{Deserialize, Serialize};

/// Change the selected devices on an authenticated monitor connection.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum MonitorRequest {
    /// Replace the selection with these devices.
    Subscribe {
        /// Request identity used to fence late snapshots.
        request_id: String,
        /// Restrict the device selection to this channel when present.
        channel_id: Option<i32>,
        /// Devices requested by the authenticated caller.
        device_ids: Vec<i32>,
    },
    /// Clear the current selection.
    Unsubscribe {
        /// Request identity used to fence late snapshots.
        request_id: String,
    },
}

/// Device identity at the observed revision.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct MonitorDeviceView<'a> {
    /// Stable device identity.
    pub id: i32,
    /// Channel that owns the device.
    pub channel_id: i32,
    /// Name borrowed from the current snapshot.
    pub device_name: &'a str,
}

/// The published groups of device attributes.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct MonitorAttributes<Points> {
    /// Device-owned client attributes.
    pub client: Points,
    /// Shared attributes.
    pub shared: Points,
    /// Server-owned attributes.
    pub server: Points,
}

/// Removed attribute point keys grouped by attribute scope inside one delta frame.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct MonitorRemovedAttributes<'a> {
    /// Removed client attribute point keys.
    pub client: &'a [&'a str],
    /// Removed shared attribute point keys.
    pub shared: &'a [&'a str],
    /// Removed server attribute point keys.
    pub server: &'a [&'a str],
}

/// Typed monitor messages while their original point backing remains live.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum MonitorResponse<'a, Points> {
    /// Acknowledge the authorized selection in identifier order.
    Subscribed {
        /// Request identity of the accepted selection.
        request_id: &'a str,
        /// Device identities authorized for this connection.
        device_ids: &'a [i32],
    },
    /// Publish one complete device state at `(activation_generation, version)`.
    Snapshot {
        /// Selection identity owning this snapshot.
        request_id: &'a str,
        /// Monotonic channel activation generation owning this topology.
        #[cfg_attr(test, schemars(schema_with = "super::schema::count_schema"))]
        activation_generation: DecimalU64,
        /// Monotonic device state version represented by this snapshot.
        #[cfg_attr(test, schemars(schema_with = "super::schema::count_schema"))]
        version: DecimalU64,
        /// Current device metadata.
        meta: MonitorDeviceView<'a>,
        /// Current telemetry keyed by its stable point key.
        telemetry: Points,
        /// Current attribute maps for all three scopes.
        attributes: MonitorAttributes<Points>,
        /// Last gateway update, absent for an empty baseline.
        #[cfg_attr(test, schemars(with = "Option<String>"))]
        last_update: Option<DateTime<Utc>>,
    },
    /// Publish an exact multi-version delta from `base_version` to `version` within the same
    /// `activation_generation`.
    Delta {
        /// Selection identity owning this delta.
        request_id: &'a str,
        /// Monotonic channel activation generation matching the client's accepted baseline.
        #[cfg_attr(test, schemars(schema_with = "super::schema::count_schema"))]
        activation_generation: DecimalU64,
        /// Last client-acknowledged version from which this delta applies cleanly.
        #[cfg_attr(test, schemars(schema_with = "super::schema::count_schema"))]
        base_version: DecimalU64,
        /// Resulting device state version after applying this delta atomically.
        #[cfg_attr(test, schemars(schema_with = "super::schema::count_schema"))]
        version: DecimalU64,
        /// Current device metadata.
        meta: MonitorDeviceView<'a>,
        /// Telemetry points created or updated strictly after `base_version`.
        telemetry_upserts: Points,
        /// Attribute points created or updated strictly after `base_version`.
        attributes_upserts: MonitorAttributes<Points>,
        /// Telemetry keys removed within the same activation generation.
        removed_telemetry: &'a [&'a str],
        /// Attribute keys removed within the same activation generation.
        removed_attributes: MonitorRemovedAttributes<'a>,
        /// Last gateway update timestamp for this delta.
        #[cfg_attr(test, schemars(with = "Option<String>"))]
        last_update: Option<DateTime<Utc>>,
    },
}

/// A management point snapshot borrowed from the canonical sample backing.
#[derive(Serialize)]
pub struct MonitorSample<'a> {
    point_id: i32,
    point_key: &'a str,
    value: SampleValue<'a>,
    value_type: Option<DataType>,
    source_quality: SourceQualityView<'a>,
    freshness: Freshness,
    source_time: Option<DateTime<Utc>>,
    source_time_status: SourceTimeStatus,
    time_quality: Option<TimeQualityView<'a>>,
    protocol_time: Option<ProtocolTimestamp>,
    received_time: Option<DateTime<Utc>>,
    state_changed_at: DateTime<Utc>,
    data_time: Option<DataTimestamp>,
    origin: SampleOriginView<'a>,
    update_kind: SampleUpdateKind,
}

impl<'a> TryFrom<&'a PointSample> for MonitorSample<'a> {
    type Error = &'static str;

    fn try_from(sample: &'a PointSample) -> Result<Self, Self::Error> {
        sample.validate_time()?;
        Ok(Self {
            point_id: sample.point_id,
            point_key: &sample.point_key,
            value: SampleValue::new(&sample.value, "ieee754_bits"),
            value_type: sample.value_type,
            source_quality: SourceQualityView {
                validity: sample.source_quality.validity,
                raw: sample.source_quality.raw.as_ref().map(QualityBits::from),
                test: sample.source_quality.test,
            },
            freshness: sample.freshness,
            source_time: sample.source_time,
            source_time_status: sample.source_time_status,
            time_quality: sample.time_quality.as_ref().map(TimeQualityView::from),
            protocol_time: sample.protocol_time,
            received_time: sample.received_time,
            state_changed_at: sample.state_changed_at,
            data_time: sample.data_time(),
            origin: SampleOriginView {
                source_id: sample.origin.source_id.as_deref(),
                config_epoch: sample.origin.config_epoch.map(DecimalU64),
                session_epoch: sample.origin.session_epoch.map(DecimalU64),
                source_epoch: sample.origin.source_epoch.map(DecimalU64),
            },
            update_kind: sample.update_kind,
        })
    }
}

/// Original quality bits and their protocol namespace.
#[derive(Serialize)]
struct QualityBits<'a> {
    protocol: &'a str,
    bytes: &'a [u8],
    bit_len: u16,
}

impl<'a> From<&'a RawQuality> for QualityBits<'a> {
    fn from(raw: &'a RawQuality) -> Self {
        Self {
            protocol: &raw.protocol,
            bytes: &raw.bytes,
            bit_len: raw.bit_len,
        }
    }
}

/// Validity and test state reported by the source.
#[derive(Serialize)]
struct SourceQualityView<'a> {
    validity: QualityValidity,
    raw: Option<QualityBits<'a>>,
    test: Option<bool>,
}

/// Clock state keeps the original timestamp and raw quality independent.
#[derive(Serialize)]
struct TimeQualityView<'a> {
    validity: QualityValidity,
    clock_failure: Option<bool>,
    clock_not_synchronized: Option<bool>,
    leap_seconds_known: Option<bool>,
    summer_time: Option<bool>,
    substituted: Option<bool>,
    accuracy: Option<u8>,
    raw: Option<QualityBits<'a>>,
}

impl<'a> From<&'a TimeQuality> for TimeQualityView<'a> {
    fn from(quality: &'a TimeQuality) -> Self {
        Self {
            validity: quality.validity,
            clock_failure: quality.clock_failure,
            clock_not_synchronized: quality.clock_not_synchronized,
            leap_seconds_known: quality.leap_seconds_known,
            summer_time: quality.summer_time,
            substituted: quality.substituted,
            accuracy: quality.accuracy,
            raw: quality.raw.as_ref().map(QualityBits::from),
        }
    }
}

/// Binding and generations of the retained point observation.
#[derive(Serialize)]
struct SampleOriginView<'a> {
    source_id: Option<&'a str>,
    config_epoch: Option<DecimalU64>,
    session_epoch: Option<DecimalU64>,
    source_epoch: Option<DecimalU64>,
}

#[cfg(test)]
mod tests {
    use super::{
        DecimalU64, MonitorAttributes, MonitorDeviceView, MonitorRemovedAttributes, MonitorRequest,
        MonitorResponse, MonitorSample,
    };
    use crate::management::schema;
    use chrono::DateTime;
    use ng_gateway_models::{
        sample::{PointSample, QualityValidity, RawQuality, SampleOrigin, TimeQuality},
        value::{data_type::DataType, NGValue},
    };
    use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
    use serde_json::{json, Error as JsonError, Value};
    use std::{borrow::Cow, collections::BTreeMap, env, error::Error, iter, path::Path, sync::Arc};

    fn nullable(value: Value) -> Value {
        json!({"anyOf": [{"type": "null"}, value]})
    }

    fn names(values: &[&str]) -> Value {
        json!({"type": "string", "enum": values})
    }

    fn object<const N: usize>(fields: [(&str, Value); N]) -> Value {
        let required: Vec<_> = fields.iter().map(|(name, _)| *name).collect();
        let properties: BTreeMap<_, _> = fields.into_iter().collect();
        json!({
            "type": "object", "required": required, "additionalProperties": false,
            "properties": properties,
        })
    }

    impl JsonSchema for MonitorSample<'_> {
        fn schema_name() -> Cow<'static, str> {
            "MonitorSample".into()
        }

        fn json_schema(generator: &mut SchemaGenerator) -> Schema {
            let text = json!({"type": "string"});
            let number = json!({"type": "number"});
            let flag = nullable(json!({"type": "boolean"}));
            let validity = names(&["good", "questionable", "invalid", "unknown"]);
            let time_status = names(&[
                "notObserved",
                "notProvided",
                "notBound",
                "partial",
                "uninterpreted",
                "invalid",
                "provided",
            ]);
            let bits = |width| {
                object([(
                    "ieee754_bits",
                    json!({
                        "type":"string","pattern":format!("^[0-9a-f]{{{width}}}$")
                    }),
                )])
            };
            let quality_bits = nullable(object([
                ("protocol", text.clone()),
                (
                    "bytes",
                    json!({"type": "array", "items": {
                        "type": "integer", "minimum": 0, "maximum": u8::MAX
                    }}),
                ),
                (
                    "bit_len",
                    json!({"type": "integer", "minimum": 0, "maximum": u16::MAX}),
                ),
            ]));
            let epoch = nullable(json!(schema::count_schema(generator)));
            let signed = json!(schema::size_schema(generator));
            let data_types = [
                (DataType::Boolean, json!({"type": "boolean"})),
                (
                    DataType::Int8,
                    json!({"type": "integer", "minimum": i8::MIN, "maximum": i8::MAX}),
                ),
                (
                    DataType::UInt8,
                    json!({"type": "integer", "minimum": 0, "maximum": u8::MAX}),
                ),
                (
                    DataType::Int16,
                    json!({"type": "integer", "minimum": i16::MIN, "maximum": i16::MAX}),
                ),
                (
                    DataType::UInt16,
                    json!({"type": "integer", "minimum": 0, "maximum": u16::MAX}),
                ),
                (
                    DataType::Int32,
                    json!({"type": "integer", "minimum": i32::MIN, "maximum": i32::MAX}),
                ),
                (
                    DataType::UInt32,
                    json!({"type": "integer", "minimum": 0, "maximum": u32::MAX}),
                ),
                (DataType::Int64, signed.clone()),
                (DataType::UInt64, json!(schema::count_schema(generator))),
                (DataType::Float32, json!({"anyOf": [number, bits(8)]})),
                (DataType::Float64, json!({"anyOf": [number, bits(16)]})),
                (DataType::String, text.clone()),
                (
                    DataType::Binary,
                    json!({"type": "string", "pattern": "^(?:[0-9a-f]{2})*$"}),
                ),
                (DataType::Timestamp, signed),
                (
                    DataType::Int128,
                    json!({
                        "type": "string", "format": "gateway-int128-decimal",
                        "pattern": "^(0|-?[1-9][0-9]{0,38})$"
                    }),
                ),
            ];
            let variants = data_types
                .iter()
                .map(|(value, _)| *value as i16)
                .collect::<Vec<_>>();
            let typed_values = data_types.into_iter().map(|(value, encoding)| (json!(value as i16), encoding))
                .chain(iter::once((Value::Null, json!({"type": "null"}))))
                .map(|(kind, value)| json!({
                    "if": {"type": "object", "properties": {"value_type": {"const": kind}}, "required": ["value_type"]},
                    "then": {"type": "object", "properties": {"value": value}},
                })).collect::<Vec<_>>();
            let fields = [
                ("point_id", json!({"type": "integer", "format": "int32"})),
                ("point_key", text.clone()),
                (
                    "value",
                    nullable(
                        json!({"anyOf": [text, number, {"type": "boolean"}, bits(8), bits(16)]}),
                    ),
                ),
                (
                    "value_type",
                    nullable(json!({"type": "integer", "enum": variants})),
                ),
                (
                    "source_quality",
                    object([
                        ("validity", validity.clone()),
                        ("raw", quality_bits.clone()),
                        ("test", flag.clone()),
                    ]),
                ),
                (
                    "freshness",
                    names(&["unknown", "current", "recovering", "stale"]),
                ),
                ("source_time", nullable(text.clone())),
                ("source_time_status", time_status.clone()),
                (
                    "time_quality",
                    nullable(object([
                        ("validity", validity),
                        ("clock_failure", flag.clone()),
                        ("clock_not_synchronized", flag.clone()),
                        ("leap_seconds_known", flag.clone()),
                        ("summer_time", flag.clone()),
                        ("substituted", flag),
                        (
                            "accuracy",
                            nullable(json!({"type":"integer","minimum":0,"maximum":u8::MAX})),
                        ),
                        ("raw", quality_bits),
                    ])),
                ),
                (
                    "protocol_time",
                    nullable(object([
                        (
                            "kind",
                            names(&["upstreamServer", "reportCreated", "datasetStateChanged"]),
                        ),
                        ("time", text.clone()),
                    ])),
                ),
                ("received_time", nullable(text.clone())),
                ("state_changed_at", text.clone()),
                (
                    "data_time",
                    nullable(object([
                        ("time", text.clone()),
                        (
                            "origin",
                            names(&["source", "gatewayReceived", "gatewayStateChanged"]),
                        ),
                        (
                            "fallback",
                            nullable(json!({"oneOf": [
                                object([("kind", json!({"const":"unavailable"})), ("status", time_status)]),
                                object([("kind", names(&["invalid", "clockFailure", "unsynchronized"]))])
                            ]})),
                        ),
                    ])),
                ),
                (
                    "origin",
                    object([
                        ("source_id", nullable(text)),
                        ("config_epoch", epoch.clone()),
                        ("session_epoch", epoch.clone()),
                        ("source_epoch", epoch),
                    ]),
                ),
                ("update_kind", names(&["observation", "freshness"])),
            ];
            let required = fields.iter().map(|(name, _)| *name).collect::<Vec<_>>();
            let properties = fields.into_iter().collect::<BTreeMap<_, _>>();
            json_schema!({
                "type": "object", "required": required, "properties": properties,
                "additionalProperties": false, "allOf": typed_values,
            })
        }
    }

    #[test]
    fn selection_uses_named_fields() -> Result<(), JsonError> {
        let request = serde_json::from_value::<MonitorRequest>(json!({
            "type": "subscribe", "request_id": "selection", "device_ids": [7, 9]
        }))?;
        assert!(matches!(request, MonitorRequest::Subscribe {
            request_id, channel_id: None, device_ids
        } if request_id == "selection" && device_ids == [7, 9]));
        for invalid in [
            json!({"type": "subscribe", "requestId": "legacy", "deviceIds": [7]}),
            json!({"type": "subscribe", "request_id": "unknown", "device_ids": [7], "principal": 1}),
            json!({"type": "unsubscribe", "requestId": "legacy"}),
        ] {
            assert!(serde_json::from_value::<MonitorRequest>(invalid).is_err());
        }
        Ok(())
    }

    #[test]
    fn monitor_matches_wire() -> Result<(), Box<dyn Error>> {
        selection_uses_named_fields()?;
        let now = DateTime::UNIX_EPOCH;
        let mut sample =
            PointSample::observed(9, Arc::from("clock"), NGValue::Timestamp(i64::MAX), now);
        sample.origin = SampleOrigin {
            config_epoch: Some(u64::MAX),
            session_epoch: Some(9_007_199_254_740_993),
            ..SampleOrigin::default()
        };
        let mut historical = serde_json::to_value(&sample)?;
        assert_eq!(historical["value"], i64::MAX.to_string());
        assert_eq!(historical["origin"]["configEpoch"], u64::MAX.to_string());
        historical["origin"]["configEpoch"] = json!(u64::MAX);
        historical["value"] = json!(i64::MAX);
        assert_eq!(serde_json::from_value::<PointSample>(historical)?, sample);
        sample.source_quality.raw = Some(RawQuality {
            protocol: Arc::from("fixture"),
            bytes: Arc::from([0b1010_0000]),
            bit_len: 4,
        });
        sample.time_quality = Some(TimeQuality {
            validity: QualityValidity::Invalid,
            clock_failure: Some(true),
            clock_not_synchronized: None,
            leap_seconds_known: None,
            summer_time: None,
            substituted: Some(false),
            accuracy: None,
            raw: None,
        });
        let floating = PointSample::observed(
            10,
            Arc::from("floating"),
            NGValue::Float32(f32::from_bits(0x7fc0_0001)),
            now,
        );
        let snapshot = MonitorResponse::Snapshot {
            request_id: "selection",
            activation_generation: DecimalU64(1),
            version: DecimalU64(10),
            meta: MonitorDeviceView {
                id: 7,
                channel_id: 3,
                device_name: "meter",
            },
            telemetry: BTreeMap::from([
                ("clock", MonitorSample::try_from(&sample)?),
                ("floating", MonitorSample::try_from(&floating)?),
            ]),
            attributes: MonitorAttributes {
                client: BTreeMap::new(),
                shared: BTreeMap::new(),
                server: BTreeMap::new(),
            },
            last_update: Some(now),
        };
        let view = serde_json::to_value(&snapshot)?;
        assert_eq!(view["request_id"], "selection");
        assert_eq!(view["activation_generation"], "1");
        assert_eq!(view["version"], "10");
        assert_eq!(view["meta"]["channel_id"], 3);
        let delta = MonitorResponse::Delta {
            request_id: "selection",
            activation_generation: DecimalU64(1),
            base_version: DecimalU64(10),
            version: DecimalU64(12),
            meta: MonitorDeviceView {
                id: 7,
                channel_id: 3,
                device_name: "meter",
            },
            telemetry_upserts: BTreeMap::from([("clock", MonitorSample::try_from(&sample)?)]),
            attributes_upserts: MonitorAttributes {
                client: BTreeMap::new(),
                shared: BTreeMap::new(),
                server: BTreeMap::new(),
            },
            removed_telemetry: &[],
            removed_attributes: MonitorRemovedAttributes {
                client: &[],
                shared: &[],
                server: &[],
            },
            last_update: Some(now),
        };
        let delta_view = serde_json::to_value(&delta)?;
        assert_eq!(delta_view["type"], "delta");
        assert_eq!(delta_view["base_version"], "10");
        assert_eq!(delta_view["version"], "12");
        let clock = &view["telemetry"]["clock"];
        assert_eq!(clock["origin"]["session_epoch"], "9007199254740993");
        assert_eq!(clock["source_quality"]["raw"]["bit_len"], 4);
        assert_eq!(clock["time_quality"]["clock_failure"], true);
        assert_eq!(
            view["telemetry"]["floating"]["value"]["ieee754_bits"],
            "7fc00001"
        );
        let ack = serde_json::to_value(MonitorResponse::<()>::Subscribed {
            request_id: "selection",
            device_ids: &[7],
        })?;
        assert_eq!(
            ack,
            json!({"type":"subscribed","request_id":"selection","device_ids":[7]})
        );
        let (mut input, mut output) =
            schema::roots::<MonitorRequest, MonitorResponse<'_, BTreeMap<String, MonitorSample>>>(
            )?;
        input["title"] = json!("WsMonitorRequest");
        output["title"] = json!("WsMonitorView");
        if let Some(path) = env::var_os("NG_GATEWAY_MONITOR_STREAM_SCHEMA_OUTPUT") {
            schema::write(Path::new(&path), &input, &output, &view)?;
        }
        Ok(())
    }
}
