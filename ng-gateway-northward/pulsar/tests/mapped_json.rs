use chrono::Utc;
use ng_gateway_models::{
    sample::PointSample,
    value::{data_type::DataType, NGValue},
};
use ng_gateway_northward_codec::{
    downlink::{
        AckPolicy, DownlinkKind, DownlinkMessageMeta, DownlinkPayloadConfig, DownlinkRouteTable,
        EventDownlink, FailurePolicy, MappedDownlinkFilterConfig,
    },
    mapping::control::MappingControl,
    payload::{
        compiled::CompiledUplinkPayload, ExprDialect, MappedJsonConfig, PayloadBuffer,
        RenderContext, UplinkPayloadConfig,
    },
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    delivery_view::DeliveryView,
    northward::{
        model::{PointMeta, TelemetryData},
        NorthwardData, NorthwardEvent,
    },
    southward::types::{AccessMode, DataPointType},
    transform::Transform,
};
use serde_json::{json, Value};
use std::{error::Error as StdError, sync::Arc};

#[path = "support/common.rs"]
mod common;
use common::MockRuntime;

#[test]
fn test_uplink_mapped_json() {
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
        vec![
            PointSample::observed(101, "temp".into(), NGValue::Float64(23.5), Utc::now())
                .with_source_time(None),
        ],
    ));

    let mapping = MappedJsonConfig::from([
        ("device.id".into(), ".device.name".into()),
        (
            "readings.temperature".into(),
            r#"[.data.Telemetry.values[] | select(.pointKey == "temp") | .value][0]"#.into(),
        ),
        ("meta.type".into(), ".event_kind".into()),
    ]);

    let config = UplinkPayloadConfig::MappedJson {
        expr_dialect: ExprDialect::JqV1,
        config: mapping,
        limits: Default::default(),
    };

    let view = DeliveryView::from_data(&data);
    let compiled = CompiledUplinkPayload::compile(&config, &MappingControl::default())
        .expect("compile mapped_json");

    let ctx = RenderContext::new(
        1,
        &Arc::from("test-app"),
        &Arc::from("pulsar"),
        view,
        MappingControl::default(),
    )
    .expect("failed to build context");

    let mut encoded = PayloadBuffer::new(16384);
    compiled
        .encode(&ctx, view, runtime.as_ref(), &mut encoded)
        .expect("encoding failed");

    let output: Value = serde_json::from_slice(encoded.as_ref()).expect("invalid json");

    assert_eq!(output["mapped"]["device"]["id"], "dev1");
    assert_eq!(output["mapped"]["readings"]["temperature"], 23.5);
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
    let mapping = MappedJsonConfig::from([
        ("requestId".into(), ".header.req_id".into()),
        ("idempotencyKey".into(), ".header.intent_id".into()),
        ("pointId".into(), ".body.params.pid".into()),
        ("value".into(), ".body.params.val".into()),
        ("valueType".into(), ".body.params.valueType".into()),
        ("timestamp".into(), ".header.ts".into()),
    ]);

    let route = EventDownlink {
        enabled: true,
        topic: "cmd".to_string(),
        payload: DownlinkPayloadConfig::MappedJson {
            expr_dialect: ExprDialect::JqV1,
            limits: Default::default(),
            config: mapping,
            filter: MappedDownlinkFilterConfig::None,
        },
        ack_policy: AckPolicy::OnSuccess,
        failure_policy: FailurePolicy::Error,
    };
    let budget = ByteBudget::try_new(1024 * 1024).expect("test downlink budget");
    let table = DownlinkRouteTable::compile(true, &[(DownlinkKind::WritePoint, &route)], &budget)
        .expect("compile configured route")
        .expect("enabled configured route");
    let route = table.topic("cmd").expect("configured topic");

    let now_str = Utc::now().to_rfc3339();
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

    let event = route
        .decode(&meta, &input_bytes, &MappingControl::default())
        .expect("decode failed")
        .expect("filter should match");

    if let NorthwardEvent::WritePoint(wp) = event {
        assert_eq!(wp.request_id, "req-nested-123");
        assert_eq!(wp.idempotency_key.as_ref(), "intent-nested-456");
        assert_eq!(wp.point_id, 101);
        assert_eq!(wp.value, NGValue::Float64(55.5));
    } else {
        panic!("unexpected event type");
    }
}

#[test]
fn filtered_mapped_downlink() {
    let mapping = MappedJsonConfig::from([
        ("requestId".into(), ".rid".into()),
        ("idempotencyKey".into(), ".intent".into()),
        ("pointId".into(), ".pid".into()),
        ("value".into(), ".v".into()),
        ("valueType".into(), ".valueType".into()),
        ("timestamp".into(), ".ts".into()),
    ]);

    let route = EventDownlink {
        enabled: true,
        topic: "cmd".to_string(),
        payload: DownlinkPayloadConfig::MappedJson {
            expr_dialect: ExprDialect::JqV1,
            limits: Default::default(),
            config: mapping,
            filter: MappedDownlinkFilterConfig::JsonPointer {
                pointer: "/type".to_string(),
                equals: "write".to_string(),
            },
        },
        ack_policy: AckPolicy::OnSuccess,
        failure_policy: FailurePolicy::Error,
    };
    let budget = ByteBudget::try_new(1024 * 1024).expect("test downlink budget");
    let table = DownlinkRouteTable::compile(true, &[(DownlinkKind::WritePoint, &route)], &budget)
        .expect("compile configured route")
        .expect("enabled configured route");
    let route = table.topic("cmd").expect("configured topic");

    let meta = DownlinkMessageMeta {
        key: None,
        has_property: |_: &str, _: &str| false,
    };

    let now_str = Utc::now().to_rfc3339();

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
        .decode(&meta, &match_bytes, &MappingControl::default())
        .expect("decode failed")
        .expect("should match");

    if let NorthwardEvent::WritePoint(wp) = event {
        assert_eq!(wp.request_id, "r1");
        assert_eq!(wp.idempotency_key.as_ref(), "i1");
        assert_eq!(wp.point_id, 200);
        // Declared Int64 plus canonical decimal string reconstructs the exact type.
        assert_eq!(wp.value, NGValue::Int64(10));
    } else {
        panic!("unexpected event");
    }

    let mismatch_json = json!({ "type": "read", "rid": "r1", "pid": 200, "v": 10, "ts": now_str });
    let mismatch_bytes = serde_json::to_vec(&mismatch_json).unwrap();

    let result = route
        .decode(&meta, &mismatch_bytes, &MappingControl::default())
        .expect("decode shouldn't fail");
    assert!(result.is_none(), "should be ignored due to filter");
}

#[test]
fn mapped_downlink_wide_values_require_declared_type_and_decimal_strings(
) -> Result<(), Box<dyn StdError>> {
    let mut mapping = MappedJsonConfig::new();
    for field in [
        "requestId",
        "idempotencyKey",
        "pointId",
        "valueType",
        "value",
        "timestamp",
    ] {
        mapping.insert(field.into(), format!(".{field}"));
    }
    let route = EventDownlink {
        enabled: true,
        topic: "cmd".into(),
        payload: DownlinkPayloadConfig::MappedJson {
            expr_dialect: ExprDialect::JqV1,
            limits: Default::default(),
            config: mapping,
            filter: MappedDownlinkFilterConfig::None,
        },
        ack_policy: AckPolicy::OnSuccess,
        failure_policy: FailurePolicy::Error,
    };
    let budget = ByteBudget::try_new(1024 * 1024).expect("test downlink budget");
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
        let wire = json!({"requestId":"correlation-1","idempotencyKey":"intent-1","pointId":7,"valueType":value.data_type(),"value":value,"timestamp":Utc::now()});
        let Some(NorthwardEvent::WritePoint(decoded)) = route.decode(
            &meta,
            &serde_json::to_vec(&wire)?,
            &MappingControl::default(),
        )?
        else {
            return Err("missing declared typed write event".into());
        };
        assert_eq!(decoded.value, value);
    }
    let old_number = json!({"requestId":"correlation-2","idempotencyKey":"intent-2","pointId":7,"valueType":DataType::UInt64,"value":9007199254740993_u64,"timestamp":Utc::now()});
    assert!(route
        .decode(
            &meta,
            &serde_json::to_vec(&old_number)?,
            &MappingControl::default()
        )
        .is_err());
    let untyped = json!({"requestId":"correlation-3","idempotencyKey":"intent-3","pointId":7,"value":"18446744073709551615","timestamp":Utc::now()});
    assert!(route
        .decode(
            &meta,
            &serde_json::to_vec(&untyped)?,
            &MappingControl::default()
        )
        .is_err());
    Ok(())
}
