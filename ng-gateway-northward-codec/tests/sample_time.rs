//! Clock provenance must survive every northward state encoding.

use chrono::{DateTime, Duration};
use ng_gateway_models::{
    sample::{Freshness, PointSample},
    value::NGValue,
};
use ng_gateway_northward_codec::{
    codec::{encode_uplink, NorthwardUplinkFormat},
    mapping::control::MappingControl,
    payload::{build_context, PayloadBuffer, UplinkEventKind},
};
use ng_gateway_sdk::{
    delivery_view::DeliveryView,
    error::{NorthwardError, NorthwardResult},
    northward::{
        model::{PointSnapshot, TelemetryData},
        runtime_api::{NorthwardRuntimeApi, PointChanges, PointList, ScopeChanges},
        NorthwardData,
    },
};

use serde_json::Value;
use std::{error::Error, sync::Arc};

/// Metadata-free runtime isolates the output contract from optional point enrichment.
struct Runtime;
impl NorthwardRuntimeApi for Runtime {
    fn get_point_meta(&self, _: i32) -> NorthwardResult<Option<PointSnapshot>> {
        Ok(None)
    }
    fn get_point_meta_by_path(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> NorthwardResult<Option<PointSnapshot>> {
        Ok(None)
    }
    fn subscribe_point_changes(&self) -> NorthwardResult<PointChanges> {
        Err(NorthwardError::NotConnected)
    }
    fn list_point_meta(&self) -> NorthwardResult<PointList> {
        Ok(PointList::Local(Vec::new()))
    }
    fn subscribe_scope_changes(&self) -> NorthwardResult<ScopeChanges> {
        Err(NorthwardError::NotConnected)
    }
}

/// Find a canonical sample regardless of envelope, key-indexed or row-oriented framing.
fn samples<'a>(value: &'a Value, output: &mut Vec<&'a Value>) {
    match value {
        Value::Object(object) if object.contains_key("pointId") => output.push(value),
        Value::Object(object) => object.values().for_each(|value| samples(value, output)),
        Value::Array(values) => values.iter().for_each(|value| samples(value, output)),
        _ => {}
    }
}

#[test]
fn kafka_and_pulsar_encodings_preserve_per_point_time_and_label_batch_clock(
) -> Result<(), Box<dyn Error>> {
    let received = DateTime::UNIX_EPOCH + Duration::days(20_000);
    let source = received - Duration::days(10);
    let supplied = PointSample::observed(1, Arc::from("supplied"), NGValue::Int32(51), received)
        .with_source_time(Some(source));
    let polled = PointSample::observed(2, Arc::from("polled"), NGValue::Int32(51), received);
    let mut stale = polled.with_freshness(Freshness::Stale, received + Duration::seconds(30));
    stale.point_id = 3;
    stale.point_key = Arc::from("stale");
    let envelope_time = received + Duration::days(1);
    let data = NorthwardData::Telemetry(TelemetryData::new_with_ts(
        1,
        "device",
        envelope_time,
        vec![supplied, polled, stale],
    ));
    for format in [
        NorthwardUplinkFormat::EnvelopeJson,
        NorthwardUplinkFormat::Kv { include_meta: true },
        NorthwardUplinkFormat::TimeseriesRows { include_meta: true },
    ] {
        let mut bytes = PayloadBuffer::new(16384);
        encode_uplink(
            format,
            "kafka",
            1,
            "app",
            DeliveryView::from_data(&data),
            &Runtime,
            &mut bytes,
        )?;
        let json: Value = serde_json::from_slice(bytes.as_ref())?;
        let mut entries = Vec::new();
        samples(&json, &mut entries);
        assert_eq!(entries.len(), 3);
        for entry in entries {
            let role = entry["dataTime"]["origin"]
                .as_str()
                .ok_or("missing timestamp provenance")?;
            let expected = match role {
                "source" => source,
                "gatewayReceived" => received,
                "gatewayStateChanged" => received + Duration::seconds(30),
                _ => return Err("unknown timestamp provenance".into()),
            };
            assert_eq!(entry["dataTime"]["time"], serde_json::to_value(expected)?);
            assert_ne!(
                entry["dataTime"]["time"],
                serde_json::to_value(envelope_time)?
            );
            if let Some(timestamp) = entry.get("ts_ms") {
                assert_eq!(timestamp, &serde_json::json!(expected.timestamp_millis()));
            }
            if role != "source" {
                assert!(entry["sourceTime"].is_null());
            }
        }
    }
    let runtime: Arc<dyn NorthwardRuntimeApi> = Arc::new(Runtime);
    let context = build_context(
        1,
        &Arc::from("app"),
        &Arc::from("pulsar"),
        UplinkEventKind::Telemetry,
        DeliveryView::from_data(&data),
        &runtime,
        MappingControl::default(),
    )
    .ok_or("missing context")?;
    assert_eq!(
        context
            .message_properties(16384)?
            .get("ts_origin")
            .map(String::as_str),
        Some("batch")
    );
    Ok(())
}
