//! Requests and responses for the management monitor stream.

use super::connection::DecimalU64;
use chrono::{DateTime, Utc};
use ng_gateway_models::{
    generation::{ConfigEpoch, SessionEpoch},
    key::SnapshotScope,
    sample::{
        time::{DataTimestamp, ProtocolTimestamp, SourceTimeStatus},
        Freshness, PointSample, QualityValidity, RawQuality, SampleUpdateKind, SampleValue,
        TimeQuality,
    },
    value::data_type::DataType,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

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
        /// A topology-stable selection, evaluated by the server before observation.
        selection: MonitorSelection,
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

/// A page uses the configured point order, independent of live values.
#[derive(Deserialize, Serialize, Debug, Clone)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MonitorSelection {
    /// Observe every point in the device.
    All,
    /// A filtered window over the stable device directory.
    Page {
        offset: u32,
        limit: u16,
        query: String,
        scope: Option<MonitorScope>,
    },
    /// Select persistent point identities. Unknown or duplicate points fail closed.
    Points { point_ids: Vec<i32> },
}

/// Stable wire namespaces.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum MonitorScope {
    Telemetry,
    Client,
    Shared,
    Server,
}

impl From<SnapshotScope> for MonitorScope {
    fn from(value: SnapshotScope) -> Self {
        match value {
            SnapshotScope::Telemetry => Self::Telemetry,
            SnapshotScope::ClientAttribute => Self::Client,
            SnapshotScope::SharedAttribute => Self::Shared,
            SnapshotScope::ServerAttribute => Self::Server,
        }
    }
}
impl From<MonitorScope> for SnapshotScope {
    fn from(value: MonitorScope) -> Self {
        match value {
            MonitorScope::Telemetry => Self::Telemetry,
            MonitorScope::Client => Self::ClientAttribute,
            MonitorScope::Shared => Self::SharedAttribute,
            MonitorScope::Server => Self::ServerAttribute,
        }
    }
}

/// The server resolves and authorizes each device before accepting the selection.
#[derive(Serialize, Debug, Clone, Copy)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct MonitorWindow {
    pub device_id: i32,
    pub channel_id: i32,
    pub activation_generation: DecimalU64,
    /// Configured matches before taking the page.
    pub matched: u32,
    /// Bound slots, including those still waiting for their first observation.
    pub selected: u32,
}

/// One frozen version is used for the entire transfer, including a full fallback.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TransferKind {
    Snapshot,
    Delta { base_version: DecimalU64 },
}

/// Every upsert and removal counts towards its own namespace.
#[derive(Serialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct MonitorCounts {
    pub telemetry: u32,
    pub client: u32,
    pub shared: u32,
    pub server: u32,
}

/// Stable transfer context. Sequence and fragment number are independent.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct FragmentHeader<'a> {
    pub request_id: &'a str,
    #[cfg_attr(test, schemars(with = "String"))]
    pub subscription_id: Uuid,
    #[cfg_attr(test, schemars(with = "String"))]
    pub transfer_id: Uuid,
    pub part: u32,
    /// Number of accepted entries preceding this fragment.
    pub offset: u32,
    pub transfer: TransferKind,
    pub activation_generation: DecimalU64,
    pub version: DecimalU64,
    pub meta: MonitorDeviceView<'a>,
    pub totals: MonitorCounts,
    #[cfg_attr(test, schemars(with = "Option<String>"))]
    pub last_update: Option<DateTime<Utc>>,
}

/// Stable relative slot order permits continuation without revisiting a prefix.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum MonitorChange<'a> {
    Upsert {
        slot: u32,
        scope: MonitorScope,
        sample: &'a MonitorSample<'a>,
    },
    Remove {
        slot: u32,
        scope: MonitorScope,
        point_id: i32,
        point_key: &'a str,
    },
}

/// Equal-length tags make the exact final byte count independent of the next sample.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum FragmentBoundary {
    More,
    Last,
}

/// A coverage gap withdraws only this device until its next complete snapshot. Other failures require a new selection.
#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum MonitorFailure {
    CoverageGap,
    ItemTooLarge,
    TransferLimit,
    TransferExpired,
}

/// The published monitor contract. No whole-device side channel exists.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MonitorResponse<'a> {
    DeviceError {
        request_id: &'a str,
        #[cfg_attr(test, schemars(with = "String"))]
        subscription_id: Uuid,
        device_id: i32,
        activation_generation: DecimalU64,
        code: MonitorFailure,
    },
    Subscribed {
        request_id: &'a str,
        #[cfg_attr(test, schemars(with = "String"))]
        subscription_id: Uuid,
        devices: &'a [MonitorWindow],
    },
    Fragment {
        header: FragmentHeader<'a>,
        changes: &'a [MonitorChange<'a>],
        boundary: FragmentBoundary,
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
                config_epoch: sample.origin.config_epoch,
                session_epoch: sample.origin.session_epoch,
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
    config_epoch: Option<ConfigEpoch>,
    session_epoch: Option<SessionEpoch>,
    source_epoch: Option<DecimalU64>,
}

#[cfg(test)]
mod tests {
    use super::{
        DecimalU64, FragmentBoundary, FragmentHeader, MonitorChange, MonitorCounts,
        MonitorDeviceView, MonitorRequest, MonitorResponse, MonitorSample, MonitorScope,
        MonitorSelection, MonitorWindow, TransferKind, Uuid,
    };
    use crate::management::{connection::StreamRequest, schema};
    use chrono::DateTime;
    use ng_gateway_models::{
        generation::{ConfigEpoch, SessionEpoch},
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
                (
                    "update_kind",
                    names(&["observation", "freshness", "sourceGap"]),
                ),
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
            "type": "subscribe", "request_id": "selection", "device_ids": [7, 9],"selection":{"kind":"all"}
        }))?;
        assert!(matches!(request, MonitorRequest::Subscribe {
            request_id, channel_id: None, device_ids,selection:MonitorSelection::All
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
            config_epoch: ConfigEpoch::from_raw(u64::MAX),
            session_epoch: SessionEpoch::from_raw(9_007_199_254_740_993),
            ..SampleOrigin::default()
        };
        let mut historical = serde_json::to_value(&sample)?;
        assert_eq!(historical["value"], i64::MAX.to_string());
        assert_eq!(historical["origin"]["configEpoch"], u64::MAX.to_string());
        assert_eq!(
            serde_json::from_value::<PointSample>(historical.clone())?,
            sample
        );
        historical["origin"]["configEpoch"] = json!(u64::MAX);
        assert!(serde_json::from_value::<PointSample>(historical.clone()).is_err());
        historical["origin"]["configEpoch"] = json!(u64::MAX.to_string());
        historical["value"] = json!(i64::MAX);
        assert!(serde_json::from_value::<PointSample>(historical).is_err());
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
        let subscription_id = Uuid::from_u128(7);
        let header = |transfer, version| FragmentHeader {
            request_id: "selection",
            subscription_id,
            transfer_id: Uuid::from_u128(u128::from(version)),
            part: 0,
            offset: 0,
            activation_generation: DecimalU64(1),
            version: DecimalU64(version),
            transfer,
            meta: MonitorDeviceView {
                id: 7,
                channel_id: 3,
                device_name: "meter",
            },
            totals: MonitorCounts {
                telemetry: if transfer == TransferKind::Snapshot {
                    2
                } else {
                    1
                },
                ..Default::default()
            },
            last_update: Some(now),
        };
        let changes = [
            MonitorChange::Upsert {
                slot: 0,
                scope: MonitorScope::Telemetry,
                sample: &MonitorSample::try_from(&sample)?,
            },
            MonitorChange::Upsert {
                slot: 1,
                scope: MonitorScope::Telemetry,
                sample: &MonitorSample::try_from(&floating)?,
            },
        ];
        let view = serde_json::to_value(MonitorResponse::Fragment {
            header: header(TransferKind::Snapshot, 10),
            changes: &changes,
            boundary: FragmentBoundary::Last,
        })?;
        assert_eq!(view["header"]["request_id"], "selection");
        assert_eq!(view["header"]["activation_generation"], "1");
        assert_eq!(view["header"]["version"], "10");
        assert_eq!(view["header"]["meta"]["channel_id"], 3);
        let delta_view = serde_json::to_value(MonitorResponse::Fragment {
            header: header(
                TransferKind::Delta {
                    base_version: DecimalU64(10),
                },
                12,
            ),
            changes: &changes[..1],
            boundary: FragmentBoundary::Last,
        })?;
        assert_eq!(delta_view["type"], "fragment");
        assert_eq!(delta_view["header"]["transfer"]["kind"], "delta");
        assert_eq!(delta_view["header"]["transfer"]["base_version"], "10");
        assert_eq!(delta_view["header"]["version"], "12");
        let clock = &view["changes"][0]["sample"];
        assert_eq!(clock["origin"]["session_epoch"], "9007199254740993");
        assert_eq!(clock["source_quality"]["raw"]["bit_len"], 4);
        assert_eq!(clock["time_quality"]["clock_failure"], true);
        assert_eq!(
            view["changes"][1]["sample"]["value"]["ieee754_bits"],
            "7fc00001"
        );
        let windows = [MonitorWindow {
            device_id: 7,
            channel_id: 3,
            activation_generation: DecimalU64(1),
            matched: 2,
            selected: 2,
        }];
        let ack = serde_json::to_value(MonitorResponse::Subscribed {
            request_id: "selection",
            subscription_id,
            devices: &windows,
        })?;
        assert_eq!(
            ack,
            json!({"type":"subscribed","request_id":"selection","subscription_id":subscription_id,"devices":windows})
        );
        let (mut input, mut output) =
            schema::roots::<StreamRequest<MonitorRequest>, MonitorResponse<'_>>()?;
        input["title"] = json!("WsMonitorRequest");
        output["title"] = json!("WsMonitorView");
        if let Some(path) = env::var_os("NG_GATEWAY_MONITOR_STREAM_SCHEMA_OUTPUT") {
            schema::write(Path::new(&path), &input, &output, &view)?;
        }
        Ok(())
    }
}
