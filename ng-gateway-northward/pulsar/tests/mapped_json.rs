use ng_gateway_models::{
    sample::PointSample,
    value::{data_type::DataType, NGValue},
};
use ng_gateway_northward_codec::{
    downlink::{
        AckPolicy, DownlinkKind, DownlinkMessageMeta, DownlinkPayloadConfig, DownlinkRouteTable,
        EventDownlink, FailurePolicy, MappedDownlinkFilterConfig,
    },
    payload::{
        build_context, encode_uplink_payload, MappedJsonConfig, PayloadBuffer, UplinkEventKind,
        UplinkPayloadConfig,
    },
};
use ng_gateway_sdk::{
    northward::{
        model::{PointMeta, TelemetryData},
        runtime_api::NorthwardRuntimeApi,
        NorthwardData, NorthwardEvent,
    },
    southward::types::{AccessMode, DataPointType},
    transform::Transform,
};
use serde_json::{json, Value};
use std::sync::Arc;

#[path = "support/common.rs"]
mod common;
use common::MockRuntime;

#[test]
fn test_uplink_mapped_json() {
    // 1. Setup Runtime & Data
    let runtime = Arc::new(MockRuntime::new().with_point(PointMeta {
        point_id: 101,
        channel_id: 1,
        channel_name: "ch1".into(),
        device_id: 1,
        device_name: "dev1".into(),
        point_name: "Temperature".into(),
        point_key: "temp".into(),
        data_type: DataType::Float64,
        point_type: DataPointType::Telemetry,
        access_mode: AccessMode::Read,
        unit: None,
        min_value: None,
        max_value: None,
        transform: Transform::default(),
        description: None,
    }));

    let data = NorthwardData::Telemetry(TelemetryData::new(
        1,
        "dev1",
        vec![PointSample::observed(
            101,
            "temp".into(),
            NGValue::Float64(23.5),
            chrono::Utc::now(),
        )
        .with_source_time(None)],
    ));

    // 2. Configure MappedJson
    let mut mapping = MappedJsonConfig::new();
    // Map device name from "device.name" in input
    mapping.insert("device.id".to_string(), "device.name".to_string());
    // Map value (using JMESPath filter on values array)
    // Input has `data.Telemetry.values`. Find item with point_key='temp' and take value.
    mapping.insert(
        "readings.temperature".to_string(),
        "data.Telemetry.values[?pointKey=='temp'].value | [0]".to_string(),
    );
    // Static value or event kind (event_kind is at root)
    mapping.insert("meta.type".to_string(), "event_kind".to_string());

    let config = UplinkPayloadConfig::MappedJson {
        config: mapping,
        limits: Default::default(),
    };

    // 3. Build Context
    let ctx = build_context(
        1,
        &Arc::from("test-app"),
        &Arc::from("pulsar"),
        UplinkEventKind::Telemetry,
        &data,
        &(Arc::clone(&runtime) as Arc<dyn NorthwardRuntimeApi>),
        ng_gateway_northward_codec::mapping::control::MappingControl::default(),
    )
    .expect("failed to build context");

    // 4. Encode
    let mut encoded = PayloadBuffer::new(16384);
    encode_uplink_payload(
        &config,
        &ctx,
        &data,
        &(runtime as Arc<dyn NorthwardRuntimeApi>),
        &mut encoded,
    )
    .expect("encoding failed");

    // 5. Verify
    let output: Value = serde_json::from_slice(encoded.as_ref()).expect("invalid json");

    // Use to_string() for "telemetry" because event_kind might be serialized as string.
    // EnvelopeKind serializes to string (snake_case usually).
    // Let's check output.

    assert_eq!(output["mapped"]["device"]["id"], "dev1");
    assert_eq!(output["mapped"]["readings"]["temperature"], 23.5);
    // event_kind for Telemetry is "telemetry"
    assert_eq!(output["mapped"]["meta"]["type"], "telemetry");
    assert_eq!(output["sampleContract"], "boot");
    assert_eq!(output["samples"]["kind"], "telemetry");
    assert_eq!(output["samples"]["values"][0]["value"], 23.5);
    assert_eq!(
        output["samples"]["values"][0]["sourceQuality"]["validity"],
        "unknown"
    );
    assert!(output["samples"]["values"][0].get("receivedTime").is_some());
}

#[test]
fn test_downlink_mapped_json() {
    // 1. Setup Downlink Route with nested JMESPath expressions
    let mut mapping = MappedJsonConfig::new();
    mapping.insert("requestId".to_string(), "header.req_id".to_string());
    mapping.insert("idempotencyKey".to_string(), "header.intent_id".to_string());
    mapping.insert("pointId".to_string(), "body.params.pid".to_string());
    mapping.insert("value".to_string(), "body.params.val".to_string());
    mapping.insert("valueType".to_string(), "body.params.valueType".to_string());
    mapping.insert("timestamp".to_string(), "header.ts".to_string());

    let route = EventDownlink {
        enabled: true,
        topic: "cmd".to_string(),
        payload: DownlinkPayloadConfig::MappedJson {
            limits: Default::default(),
            config: mapping,
            filter: MappedDownlinkFilterConfig::None,
        },
        ack_policy: AckPolicy::OnSuccess,
        failure_policy: FailurePolicy::Drop,
    };
    let budget =
        ng_gateway_sdk::admission::ByteBudget::try_new(1024 * 1024).expect("test downlink budget");
    let table = DownlinkRouteTable::compile(true, &[(DownlinkKind::WritePoint, &route)], &budget)
        .expect("compile configured route")
        .expect("enabled configured route");
    let route = table.topic("cmd").expect("configured topic");

    // 2. Input Message with nested structure
    let now_str = chrono::Utc::now().to_rfc3339();
    let input_json = json!({
        "header": {
            "req_id": "req-nested-123",
            "intent_id": "intent-nested-456",
            "ts": now_str
        },
        "body": {
            "cmd": "write",
            "params": {
                "pid": 101,
                "val": 55.5,
                "valueType": DataType::Float64
            }
        }
    });
    let input_bytes = serde_json::to_vec(&input_json).unwrap();

    let meta = DownlinkMessageMeta {
        key: None,
        has_property: |_: &str, _: &str| false,
    };

    // 3. Decode
    let event = route
        .decode(
            &meta,
            &input_bytes,
            &ng_gateway_northward_codec::mapping::control::MappingControl::default(),
        )
        .expect("decode failed")
        .expect("filter should match");

    // 4. Verify
    if let NorthwardEvent::WritePoint(wp) = event {
        assert_eq!(wp.request_id, "req-nested-123");
        assert_eq!(wp.idempotency_key, "intent-nested-456");
        assert_eq!(wp.point_id, 101);
        assert_eq!(wp.value, NGValue::Float64(55.5));
    } else {
        panic!("unexpected event type");
    }
}

#[test]
fn filtered_mapped_downlink() {
    // 1. Setup Filtered Route
    let mut mapping = MappedJsonConfig::new();
    mapping.insert("requestId".to_string(), "rid".to_string());
    mapping.insert("idempotencyKey".to_string(), "intent".to_string());
    mapping.insert("pointId".to_string(), "pid".to_string());
    mapping.insert("value".to_string(), "v".to_string());
    mapping.insert("valueType".to_string(), "valueType".to_string());
    mapping.insert("timestamp".to_string(), "ts".to_string());

    let route = EventDownlink {
        enabled: true,
        topic: "cmd".to_string(),
        payload: DownlinkPayloadConfig::MappedJson {
            limits: Default::default(),
            config: mapping,
            filter: MappedDownlinkFilterConfig::JsonPointer {
                pointer: "/type".to_string(),
                equals: "write".to_string(),
            },
        },
        ack_policy: AckPolicy::OnSuccess,
        failure_policy: FailurePolicy::Drop,
    };
    let budget =
        ng_gateway_sdk::admission::ByteBudget::try_new(1024 * 1024).expect("test downlink budget");
    let table = DownlinkRouteTable::compile(true, &[(DownlinkKind::WritePoint, &route)], &budget)
        .expect("compile configured route")
        .expect("enabled configured route");
    let route = table.topic("cmd").expect("configured topic");

    let meta = DownlinkMessageMeta {
        key: None,
        has_property: |_: &str, _: &str| false,
    };

    let now_str = chrono::Utc::now().to_rfc3339();

    // 2. Test Match
    let match_json = json!({
      "type": "write",
      "rid": "r1",
      "intent": "i1",
      "pid": 200,
      "v": "10",
      "valueType": DataType::Int64,
      "ts": now_str
    });
    let match_bytes = serde_json::to_vec(&match_json).unwrap();

    let event = route
        .decode(
            &meta,
            &match_bytes,
            &ng_gateway_northward_codec::mapping::control::MappingControl::default(),
        )
        .expect("decode failed")
        .expect("should match");

    if let NorthwardEvent::WritePoint(wp) = event {
        assert_eq!(wp.request_id, "r1");
        assert_eq!(wp.idempotency_key, "i1");
        assert_eq!(wp.point_id, 200);
        // Declared Int64 plus canonical decimal string reconstructs the exact type.
        assert_eq!(wp.value, NGValue::Int64(10));
    } else {
        panic!("unexpected event");
    }

    // 3. Test Mismatch
    let mismatch_json = json!({ "type": "read", "rid": "r1", "pid": 200, "v": 10, "ts": now_str });
    let mismatch_bytes = serde_json::to_vec(&mismatch_json).unwrap();

    let result = route
        .decode(
            &meta,
            &mismatch_bytes,
            &ng_gateway_northward_codec::mapping::control::MappingControl::default(),
        )
        .expect("decode shouldn't fail");
    assert!(result.is_none(), "should be ignored due to filter");
}

#[test]
fn mapped_downlink_wide_values_require_declared_type_and_decimal_strings(
) -> Result<(), Box<dyn std::error::Error>> {
    let mut mapping = MappedJsonConfig::new();
    for field in [
        "requestId",
        "idempotencyKey",
        "pointId",
        "valueType",
        "value",
        "timestamp",
    ] {
        mapping.insert(field.into(), field.into());
    }
    let route = EventDownlink {
        enabled: true,
        topic: "cmd".into(),
        payload: DownlinkPayloadConfig::MappedJson {
            limits: Default::default(),
            config: mapping,
            filter: MappedDownlinkFilterConfig::None,
        },
        ack_policy: AckPolicy::OnSuccess,
        failure_policy: FailurePolicy::Drop,
    };
    let budget =
        ng_gateway_sdk::admission::ByteBudget::try_new(1024 * 1024).expect("test downlink budget");
    let table = DownlinkRouteTable::compile(true, &[(DownlinkKind::WritePoint, &route)], &budget)
        .expect("compile configured route")
        .expect("enabled configured route");
    let route = table.topic("cmd").expect("configured topic");
    let meta = DownlinkMessageMeta {
        key: None,
        has_property: |_: &str, _: &str| false,
    };
    for value in [
        NGValue::Int64(i64::MIN),
        NGValue::UInt64(u64::MAX),
        NGValue::Int128(i128::MAX),
        NGValue::String(Arc::from("18446744073709551615")),
    ] {
        let wire = json!({"requestId":"correlation-1","idempotencyKey":"intent-1","pointId":7,"valueType":value.data_type(),"value":value,"timestamp":chrono::Utc::now()});
        let Some(NorthwardEvent::WritePoint(decoded)) = route.decode(
            &meta,
            &serde_json::to_vec(&wire)?,
            &ng_gateway_northward_codec::mapping::control::MappingControl::default(),
        )?
        else {
            return Err("missing declared typed write event".into());
        };
        assert_eq!(decoded.value, value);
    }
    let old_number = json!({"requestId":"correlation-2","idempotencyKey":"intent-2","pointId":7,"valueType":DataType::UInt64,"value":9007199254740993_u64,"timestamp":chrono::Utc::now()});
    assert!(route
        .decode(
            &meta,
            &serde_json::to_vec(&old_number)?,
            &ng_gateway_northward_codec::mapping::control::MappingControl::default()
        )
        .is_err());
    let untyped = json!({"requestId":"correlation-3","idempotencyKey":"intent-3","pointId":7,"value":"18446744073709551615","timestamp":chrono::Utc::now()});
    assert!(route
        .decode(
            &meta,
            &serde_json::to_vec(&untyped)?,
            &ng_gateway_northward_codec::mapping::control::MappingControl::default()
        )
        .is_err());
    Ok(())
}
