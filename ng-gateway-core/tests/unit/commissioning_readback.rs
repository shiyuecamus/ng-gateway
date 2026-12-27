//! Independent readings exercise stored positions, field identity and corrupt history.
use super::{
    compare, compare_telemetry, evidence, Finding, Locator, Observation, PointSample, Readback,
    Receipt, Row,
};
use ng_gateway_domain::{
    domain::commissioning::{comparison::SourceRow, verification::Destination},
    error::{engineering::EngineeringError, NGError},
};
use ng_gateway_models::commissioning::EvidenceKind;
use ng_gateway_sdk::delivery::readback::Sink;
use serde_json::{json, value::to_raw_value, Value};
use sha2::{Digest, Sha256};
use std::error::Error;
use uuid::Uuid;

fn telemetry() -> (Value, Value) {
    let actual = json!({"pointId":1,"pointKey":"setpoint","value":29,"valueType":5,
        "sourceQuality":{"validity":"good","raw":{"protocol":"opcua-status-code","bytes":[0,0,0,0],"bitLen":32}},
        "freshness":"current","sourceTimeStatus":"notProvided",
        "protocolTime":{"kind":"upstreamServer","time":"2026-12-26T04:50:55.783648Z"},
        "receivedTime":"2026-12-26T04:50:58.987153Z","stateChangedAt":"2026-12-26T04:50:55.988140Z",
        "dataTime":{"time":"2026-12-26T04:50:58.987153Z","origin":"gatewayReceived","fallback":{"kind":"unavailable","status":"notProvided"}},
        "origin":{"configEpoch":"1","sessionEpoch":"1"},"updateKind":"observation"});
    let mut expected = actual.clone();
    for field in ["sourceTime", "timeQuality"] {
        expected[field] = Value::Null;
    }
    for field in ["sourceId", "sourceEpoch"] {
        expected["origin"][field] = Value::Null;
    }
    expected["sourceQuality"]["test"] = Value::Null;
    (actual, expected)
}

#[test]
fn telemetry_omissions_are_typed_and_never_drop_non_null_evidence() -> Result<(), Box<dyn Error>> {
    let (actual, expected) = telemetry();
    let original: PointSample = serde_json::from_value(expected)?;
    let check = |value: Value| compare_telemetry(&original, "setpoint", 1798260658987, value);
    assert_eq!(check(actual.clone()), Finding::Matched);
    for (path, value) in [
        ("/value", json!(30)),
        ("/origin/configEpoch", json!("2")),
        ("/sourceQuality/raw/bytes", json!([0, 0, 0, 1])),
        ("/pointId", json!(2)),
        ("/protocolTime", Value::Null),
        ("/sourceQuality", Value::Null),
        ("/pointKey", json!("other")),
    ] {
        let mut altered = actual.clone();
        *altered.pointer_mut(path).ok_or("missing field")? = value;
        assert_eq!(check(altered), Finding::Conflict);
    }
    assert_eq!(
        compare_telemetry(&original, "other", 1798260658987, actual.clone()),
        Finding::Conflict
    );
    assert_eq!(
        compare_telemetry(&original, "setpoint", 1798260658988, actual.clone()),
        Finding::NotFound
    );
    let mut extra = actual;
    extra["origin"]["invented"] = json!(true);
    assert_eq!(check(extra), Finding::Conflict);
    Ok(())
}

fn production(output: Value) -> Value {
    let (_, sample) = telemetry();
    json!({
        "application_revision":"91","boundary":"broker_acknowledged","delivery_id":Uuid::from_u128(12),
        "app_instance":"8192","session":"14","route":"5","repair":"2",
        "observation":"87","version":"41","semantic":"40","sample_key":"7/3/11/41/87",
        "sample":sample,"output":output,"customer":"unverified",
    })
}

fn broker(transport: &str, position: Value) -> Value {
    production(
        json!({"state":"encoded_sample","transport":transport,"format":"rows","topic":"samples",
        "key_sha256":"12".repeat(32),"payload_sha256":"34".repeat(32),"mapped_sha256":null,
        "position":position,"message_index":0,"field":"/0","sample_sha256":"56".repeat(32)}),
    )
}

fn observation(location: Locator) -> Observation {
    Observation::Record {
        location,
        payload: "34".repeat(32),
        key: "12".repeat(32),
        properties: "78".repeat(32),
        event_ms: 9912,
    }
}

#[test]
fn kafka_position_is_required_and_wrong_offsets_never_match_identical_bytes(
) -> Result<(), Box<dyn Error>> {
    let input = broker(
        "kafka",
        json!({"partition":2,"offset":"50","event_ms":"9912","properties_sha256":"78".repeat(32)}),
    );
    let record: Receipt = serde_json::from_value(input.clone())?;
    record.validate()?;
    let real = record.locator(Sink::Kafka).ok_or("missing kafka locator")?;
    assert_eq!(
        real,
        Locator::Kafka {
            topic: "samples".into(),
            partition: 2,
            offset: 50
        }
    );
    assert!(record.locator(Sink::Pulsar).is_none());
    assert_eq!(
        compare(&record, &real, observation(real.clone()))?,
        Finding::Matched
    );
    for (topic, partition, offset) in [("other", 2, 50), ("samples", 1, 50), ("samples", 2, 51)] {
        assert_eq!(
            compare(
                &record,
                &real,
                observation(Locator::Kafka {
                    topic: topic.into(),
                    partition,
                    offset
                })
            )?,
            Finding::Conflict
        );
    }
    let mut no_offset = input.clone();
    no_offset["output"]["position"]
        .as_object_mut()
        .ok_or("no position")?
        .remove("offset");
    let no_offset: Receipt = serde_json::from_value(no_offset)?;
    no_offset.validate()?;
    assert!(no_offset.locator(Sink::Kafka).is_none());
    for (name, bad) in [
        ("partition", json!(-1)),
        ("offset", json!("-1001")),
        ("offset", json!(50)),
        ("partition", json!("2")),
    ] {
        let mut malformed = input.clone();
        malformed["output"]["position"][name] = bad;
        assert!(!serde_json::from_value::<Receipt>(malformed).is_ok_and(|v| v.validate().is_ok()));
    }
    Ok(())
}

#[test]
fn pulsar_default_and_zero_positions_are_distinct_and_bad_values_cannot_be_absent(
) -> Result<(), Box<dyn Error>> {
    let input = broker(
        "pulsar",
        json!({
            "physical_topic":"persistent://public/default/samples","event_ms":"9912","properties_sha256":"78".repeat(32),
            "message_id":{"ledger":"123","entry":"0"}
        }),
    );
    let base: Receipt = serde_json::from_value(input.clone())?;
    let default = base.locator(Sink::Pulsar).ok_or("missing pulsar locator")?;
    for field in ["partition", "batch"] {
        for (value, valid, equal) in [
            (Value::Null, true, true),
            (json!(-1), true, true),
            (json!(0), true, false),
            (json!(-2), false, false),
            (json!(2147483648_i64), false, false),
            (json!("0"), false, false),
            (json!(false), false, false),
        ] {
            let mut next = input.clone();
            next["output"]["position"]["message_id"][field] = value;
            let receipt = serde_json::from_value::<Receipt>(next);
            if !valid {
                assert!(!receipt.is_ok_and(|r| r.validate().is_ok()));
                continue;
            }
            let receipt = receipt?;
            receipt.validate()?;
            let observed = receipt.locator(Sink::Pulsar).ok_or("missing position")?;
            assert_eq!(default.same_position(&observed), equal);
            assert_eq!(
                compare(&base, &default, observation(observed))?,
                if equal {
                    Finding::Matched
                } else {
                    Finding::Conflict
                }
            );
        }
    }
    Ok(())
}

fn ua() -> Value {
    let mut raw =
        production(json!({"state":"local_node","namespace":"urn:test","node":"Setpoint"}));
    raw["boundary"] = json!("applied_locally");
    raw
}

#[test]
fn ua_wrong_node_and_old_generation_cannot_prove_the_current_same_value(
) -> Result<(), Box<dyn Error>> {
    let input = ua();
    let record: Receipt = serde_json::from_value(input.clone())?;
    record.validate()?;
    let target = record.locator(Sink::Opcua).ok_or("missing UA locator")?;
    let mut properties = input["sample"].clone();
    for name in ["pointId", "pointKey", "value"] {
        properties.as_object_mut().ok_or("sample")?.remove(name);
    }
    let observe = |node: &str, metadata: Value| Observation::Node {
        namespace: "urn:test".into(),
        node: node.into(),
        value: json!(29),
        status: 0,
        source: None,
        server: Some(1798260658987),
        metadata,
    };
    assert_eq!(
        compare(&record, &target, observe("Setpoint", properties.clone()))?,
        Finding::Matched
    );
    assert_eq!(
        compare(&record, &target, observe("SameValue", properties.clone()))?,
        Finding::Conflict
    );
    let mut old = properties.clone();
    old["origin"]["sessionEpoch"] = json!("2");
    assert_eq!(
        compare(&record, &target, observe("Setpoint", old))?,
        Finding::Superseded
    );
    properties["sourceQuality"]["raw"]["bytes"] = json!([1, 0, 0, 0]);
    assert_eq!(
        compare(&record, &target, observe("Setpoint", properties))?,
        Finding::Conflict
    );
    Ok(())
}

#[test]
fn valid_prior_result_does_not_hide_a_corrupt_or_misbound_history_row() -> Result<(), Box<dyn Error>>
{
    let target = Readback {
        run_id: Uuid::from_u128(9).try_into()?,
        delivery_id: Uuid::from_u128(12),
        point_id: 1,
        app_id: 42,
        check_id: Uuid::from_u128(5).try_into()?,
    };
    let original = to_raw_value(&ua())?;
    let receipt = hex::encode(Sha256::digest(original.get().as_bytes()));
    let mut row = Row {
        point_id: 1,
        device_id: 5,
        key: "setpoint".into(),
        source: Some(SourceRow {
            source_id: Uuid::from_u128(7),
            ordinal: 2,
        }),
        first: None,
        first_qualified: false,
        subsequent_qualified: None,
        more_outputs: false,
        outputs: vec![
            Destination {
                app_id: 42,
                kind: EvidenceKind::Delivery,
                field: "Setpoint".into(),
                observed_ms: 155,
                sample_key: "7/3/11/41/87".into(),
                original,
            },
            Destination {
                app_id: 42,
                kind: EvidenceKind::Gap,
                field: "Setpoint".into(),
                observed_ms: 188,
                sample_key: target.check_id.to_string(),
                original: to_raw_value(&json!({"target":target,
                    "reader":null,"finding":"unconfigured","observed_sha256":null,"receipt_sha256":receipt,"finished_ms":"188"}))?,
            },
        ],
    };
    assert_eq!(
        evidence(&row, target)?
            .2
            .ok_or("missing prior result")?
            .finding,
        Finding::Unconfigured
    );
    row.outputs[1].field = "Elsewhere".into();
    assert!(matches!(
        evidence(&row, target),
        Err(NGError::Engineering(EngineeringError::Integrity(_)))
    ));
    row.outputs[1].field = "Setpoint".into();
    row.outputs.push(Destination {
        app_id: 42,
        kind: EvidenceKind::Conflict,
        field: "Setpoint".into(),
        observed_ms: 197,
        sample_key: Uuid::from_u128(6).to_string(),
        original: to_raw_value(&json!({"invalid":true}))?,
    });
    assert!(matches!(
        evidence(&row, target),
        Err(NGError::Engineering(EngineeringError::Integrity(_)))
    ));
    Ok(())
}
