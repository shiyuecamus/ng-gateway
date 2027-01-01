//! The two real Mosquitto directions use independent packet identifier spaces.
use super::{super::review_logs, application, check_order, correlate, link, Event, Purpose, Route};
use crate::{
    package::version::GatewayVersion,
    verify::broker::routing::{self, GATEWAY},
    workspace_root,
};
use anyhow::Result as AnyhowResult;
use serde_json::{json, Value};
use std::fmt::Write;
use uuid::Uuid;

const CONNECT:&str="1: New client connected from 127.0.0.1:31001 as ng-audit (p2, c1, k60).\n2: New client connected from 127.0.0.1:31002 as tb-iec-e2e (p2, c1, k60).\n";
const FIRST:&str="3: Received PUBLISH from tb-iec-e2e (d0, q1, r0, m23, 'v1/gateway/rpc', ... (21 bytes))\n4: Sending PUBLISH to ng-audit (d0, q1, r0, m1, 'v1/gateway/rpc', ... (21 bytes))\n5: Sending PUBACK to tb-iec-e2e (m23, rc0)\n6: Received PUBACK from ng-audit (Mid: 1, RC:0)\n";

fn publication(mid: u16, key: u16) -> Event {
    Event {
        mid,
        payload: format!(r#"{{"device":"a","id":{key}}}"#),
        payloadlen: 21,
        qos: 1,
        retain: 0,
        topic: GATEWAY.into(),
        tst: "2026-12-15T14:00:00.000000+0000".into(),
    }
}

#[test]
fn equal_lengths_and_reused_numbers_do_not_select_a_previous_response() -> AnyhowResult<()> {
    let second = FIRST.replace("m1, '", "m2, '").replace("Mid: 1", "Mid: 2");
    let log = format!("{CONNECT}{FIRST}{second}");
    let mut route = link(
        Purpose::GatewayRpc.into(),
        &log,
        vec![publication(1, 1), publication(2, 2)],
    )?;
    check_order(&route)?;
    correlate(
        Purpose::GatewayRpc,
        &mut route,
        &[publication(31, 1), publication(32, 2)],
    )?;
    assert_ne!(route[0].readback_sha256, route[1].readback_sha256);
    let mismatch = correlate(
        Purpose::GatewayRpc,
        &mut route,
        &[publication(31, 2), publication(32, 1)],
    )
    .expect_err("Reversed equal-size payloads cannot corroborate each other");
    assert!(mismatch.to_string().contains("Subscriber payload"));
    let missing = link(
        Purpose::GatewayRpc.into(),
        &format!("{CONNECT}{FIRST}"),
        vec![publication(1, 1), publication(2, 2)],
    );
    assert!(missing.is_err_and(|e| e.to_string().contains("Incomplete MQTT trace")));
    Ok(())
}

#[test]
fn reused_ack_wrong_connection_and_duplicate_delivery_are_independently_rejected() {
    for (trace, reason) in [
        (
            format!("{FIRST}7: Sending PUBACK to tb-iec-e2e (m23, rc0)\n"),
            "Reused MQTT publisher",
        ),
        (
            format!("{FIRST}7: Received PUBACK from ng-audit (Mid: 1, RC:0)\n"),
            "reused subscriber",
        ),
        (
            FIRST.replace("5: Sending", &format!("{CONNECT}5: Sending")),
            "Repeated MQTT connection",
        ),
        (FIRST.replace("m23, rc0", "m24, rc0"), "Wrong publisher"),
        (
            FIRST.replace("Mid: 1", "Mid: 2"),
            "subscriber acknowledgement",
        ),
        (FIRST.replace("d0, q1", "d1, q1"), "Unexpected QoS"),
        (
            FIRST.replace("ng-audit (d0", "foreign (d0"),
            "Missing independent route",
        ),
    ] {
        let record = link(
            Purpose::GatewayRpc.into(),
            &format!("{CONNECT}{trace}"),
            vec![publication(1, 1)],
        );
        assert!(
            record.is_err_and(|error| error.to_string().contains(reason)),
            "{reason}"
        );
    }
}

#[test]
fn acknowledged_telemetry_may_lend_its_old_number_to_a_later_disconnect() -> AnyhowResult<()> {
    let earlier = FIRST
        .replace("tb-iec-e2e", "time-output")
        .replace(GATEWAY, "v1/gateway/telemetry");
    let start = CONNECT.replace("tb-iec-e2e", "time-output");
    let auxiliary="7: Received PUBLISH from time-output (d0, q1, r0, m23, 'v1/gateway/disconnect', ... (36 bytes))\n8: Sending PUBACK to time-output (m23, rc0)\n";
    let run = |tail: &str| {
        link(
            Purpose::Modbus.into(),
            &format!("{start}{earlier}{tail}"),
            vec![Event {
                topic: "v1/gateway/telemetry".into(),
                ..publication(1, 1)
            }],
        )
    };
    assert_eq!(run(auxiliary)?.len(), 1);
    assert!(run(&auxiliary.replace("m23, rc0", "m12, rc0")).is_err());
    assert!(run("8: Sending PUBACK to time-output (m23, rc0)\n").is_err());
    Ok(())
}

#[test]
fn external_sdk_confirmations_cannot_be_reused_across_clients() -> AnyhowResult<()> {
    let id = "foundation-9cefb587-8c61-4870-9d0b-b1c1bc099292";
    let topic = "foundation/sdk/test";
    let open = format!("1: New client connected from 127.0.0.1:31001 as {id} (p2, c1, k60).\n");
    let data =
        format!("2: Received PUBLISH from {id} (d0, q1, r0, m8, '{topic}', ... (36 bytes))\n");
    let ack = format!("3: Sending PUBACK to {id} (m8, rc0)\n");
    let run = |s: &str| routing::sdk_acknowledgements(s, topic);
    let good = format!("{open}{data}{ack}");
    assert_eq!(run(&good)?, 1);
    let probe = open.replace(id, "foundation-probe-1");
    let close="3: Client foundation-probe-1 [127.0.0.1:31002] disconnected: connection closed by client.\n";
    assert_eq!(run(&format!("{probe}{close}{good}{probe}{close}"))?, 1);
    assert!(run(&good.replace(id, "foundation-probe-1")).is_err());
    assert!(run(&format!("{good}{}", ack.replace(id, "foundation-probe-1"))).is_err());
    assert!(run(&format!(
        "{good}{}",
        probe.replace("probe-1", "probe-invalid")
    ))
    .is_err());
    for bad in [
        format!("{open}{ack}"),
        format!("{open}{data}"),
        format!("{open}{data}{open}{ack}"),
        format!("{good}{ack}"),
        good.replace("m8, rc0", "m9, rc0"),
        good.replace("m8, rc0", "m8, rc128"),
        good.replace(topic, "other"),
        format!("{open}{data}{}", ack.replace("9292", "9293")),
        format!("{open}{data}3: Client {id} disconnected.\n{ack}"),
    ] {
        assert!(run(&bad).is_err(), "{bad}");
    }
    Ok(())
}

fn observation(n: usize, client: String, topic: String, body: &Value) -> AnyhowResult<Route> {
    let mut event = publication(n as u16, 0);
    event.topic = topic;
    event.payload = serde_json::to_string(body)?;
    event.payloadlen = event.payload.len();
    Ok(Route {
        client,
        generation: 1,
        publisher_mid: n as u16,
        start: n * 10,
        routed: n * 10 + 1,
        broker_ack: n * 10 + 2,
        subscriber_ack: n * 10 + 3,
        readback_sha256: Some(event.hash()),
        event,
    })
}

#[test]
fn mqtt_current_and_stale_clocks_belong_to_one_ordered_observation() -> AnyhowResult<()> {
    let first = "2026-06-05T03:18:02.100Z";
    let next = "2026-06-05T03:18:02.600Z";
    let commit = "2026-06-05T03:18:02.100001Z";
    let make = |n, received: &str, changed: &str, stale, ts: i64| {
        let mut value = json!({
            "pointId":1,"pointKey":"steady-value","value":10,"freshness":"current",
            "updateKind":"observation","sourceTime":null,"sourceTimeStatus":"notProvided",
            "sourceQuality":{"validity":"unknown","test":null,"raw":null},
            "stateChangedAt":changed,"receivedTime":received,
            "dataTime":{"origin":"gatewayReceived","time":received,
                        "fallback":{"kind":"unavailable","status":"notProvided"}}
        });
        if stale {
            value["updateKind"] = json!("freshness");
            value["freshness"] = json!("stale");
            value["dataTime"] =
                json!({"origin":"gatewayStateChanged","time":changed,"fallback":null});
        }
        observation(
            n,
            "time-output".into(),
            routing::TELEMETRY.into(),
            &json!({"device":[{"ts":ts,"values":{"steady-value":value}}]}),
        )
    };
    let mut rows = vec![
        make(1, first, commit, false, 1_780_629_482_100)?,
        make(2, next, commit, false, 1_780_629_482_600)?,
        make(3, next, "2026-06-05T03:19:05Z", true, 1_780_629_545_000)?,
    ];
    application(Purpose::Modbus, &rows, &Value::Null)?;
    rows[2] = make(
        3,
        first,
        "2026-06-05T03:18:02.200Z",
        true,
        1_780_629_482_200,
    )?;
    assert!(application(Purpose::Modbus, &rows, &Value::Null).is_err());
    Ok(())
}

#[test]
fn device_status_is_bound_to_the_selected_gateway_version() -> AnyhowResult<()> {
    let version = GatewayVersion::declared(&workspace_root()?)?;
    let changed = if version == "2.7.0".parse::<GatewayVersion>()? {
        "2.7.1"
    } else {
        "2.7.0"
    };
    let check = |reply: Value| -> AnyhowResult<()> {
        let mut rows = Vec::new();
        for (id, method, result) in [
            (61, "get_status", reply),
            (
                62,
                "status_not_registered",
                json!({"success":false,"error":"Command not found"}),
            ),
        ] {
            rows.push(observation(
                rows.len() + 1,
                format!("ng-request-{id}"),
                format!("{}{id}", routing::DEVICE_REQUEST),
                &json!({"method":method,"params":{}}),
            )?);
            rows.push(observation(
                rows.len() + 1,
                "app-trust".into(),
                format!("{}{id}", routing::DEVICE_RESPONSE),
                &result,
            )?);
        }
        application(Purpose::DeviceRpc, &rows, &Value::Null)
    };
    let status = json!({"version":version,"metrics":{"totalChannels":0},"state":"Running"});
    check(status.clone())?;
    let mut wrong = status;
    wrong["version"] = json!(changed);
    assert!(check(wrong).is_err_and(|e| e.to_string().contains("Wrong status response")));
    Ok(())
}

#[test]
fn gateway_acceptance_cannot_replace_completion_or_smuggle_a_second_operation() -> AnyhowResult<()>
{
    let op = Uuid::from_u128(301);
    let rejected = Uuid::from_u128(302);
    let opc = Uuid::from_u128(303);
    let control = json!({"rpcOperation":op,"replayOperation":op,"rejectedOperation":rejected,"opcuaOperation":opc,
        "effects":["SPCSO4 applied 1 1","SPCSO4 rejected 0 1","SPCSO4 applied 1 1"],
        "operations":[{"id":opc,"state":"protocolSucceeded"},{"id":op,"state":"protocolSucceeded"},
        {"id":rejected,"state":"protocolRejected"}]});
    let build = |change: &str| -> AnyhowResult<Vec<Route>> {
        let mut rows = Vec::new();
        // Keep the independently authored application transcript separate
        // from the verifier's expected request order.
        for id in [10u32, 16, 17, 18, 11, 12, 13, 14, 15] {
            let device = if id == 15 {
                "Unknown IED"
            } else {
                "TB IEC IED"
            };
            let key = Uuid::from_u128(match (id, change) {
                (10 | 16, "pre-grant key reused") => 11,
                (16, "different denied key") => 160,
                (16, _) => 10,
                (11..=13, _) => 11,
                _ => id.into(),
            });
            let issued = match (id, change) {
                (16, "changed denial time") | (12, "changed replay time") => "2026-12-01T00:00:01Z",
                _ => "2026-12-01T00:00:00Z",
            };
            let value = match (id, change) {
                (17, "coerced text") | (18, "coerced number") => json!(true),
                (17, _) => json!("true"),
                (18, _) => json!(1),
                _ => json!(matches!(id, 10 | 11 | 12 | 15 | 16)),
            };
            let request = json!({"device":device,"data":{"method":"ng.point.write","id":id,
                "params":{"pointKey":"trip","value":value,"idempotencyKey":key,"issuedAt":issued}}});
            let mut data = match id {
                10 => json!({"accepted":false,"error":"permission denied"}),
                11 | 12 | 14 => {
                    json!({"accepted":true,"operation":{"operationId":if id==14 {rejected} else {op},
                    "state":if id==12{"protocolSucceeded"}else{"registered"}}})
                }
                _ => json!({"accepted":false,"error":"rejected"}),
            };
            match (id, change) {
                (10, "pre-grant acceptance") => {
                    data =
                        json!({"accepted":true,"operation":{"operationId":op,"state":"registered"}})
                }
                (10, "pre-grant operation") => {
                    data["operation"] = json!({"operationId":op,"state":"registered"})
                }
                (10, "unrelated denial") => data["error"] = json!("unknown device"),
                (11, "wrong initial") => data["operation"]["state"] = json!("failedBeforeDispatch"),
                (11, "missing state") => data["operation"]["state"] = Value::Null,
                (12, "error on success") => data["error"] = json!("conflicting outcome"),
                (13, "rejection has operation") => {
                    data["operation"] = json!({"operationId":op,"state":"registered"})
                }
                (14, "repeated identity") => data["operation"]["operationId"] = json!(op),
                (15, "missing reason") => data = json!({"accepted":false}),
                _ => {}
            }
            let reply = json!({"id":id,"device":device,"data":data});
            for (client, body) in [
                (format!("ng-request-{id}"), request),
                ("tb-iec-e2e".into(), reply),
            ] {
                rows.push(observation(rows.len() + 1, client, GATEWAY.into(), &body)?);
            }
        }
        Ok(rows)
    };
    let verify = |rows: &[Route], trace: &Value| -> AnyhowResult<()> {
        application(Purpose::GatewayRpc, rows, trace)
    };
    let original = build("")?;
    verify(&original, &control)?;
    assert!(verify(&original[2..], &control).is_err());
    let mut reordered = build("")?;
    reordered[2..6].rotate_left(2);
    assert!(verify(&reordered, &control).is_err());
    let mut accepted = Vec::new();
    for issue in [
        "pre-grant key reused",
        "different denied key",
        "changed denial time",
        "changed replay time",
        "coerced text",
        "coerced number",
        "pre-grant acceptance",
        "pre-grant operation",
        "unrelated denial",
        "wrong initial",
        "missing state",
        "error on success",
        "rejection has operation",
        "repeated identity",
        "missing reason",
    ] {
        if verify(&build(issue)?, &control).is_ok() {
            accepted.push(issue);
        }
    }
    let mut wrong = control.clone();
    wrong["operations"][0]["state"] = json!("protocolRejected");
    assert!(verify(&original, &wrong).is_err());
    assert!(
        accepted.is_empty(),
        "Contradictory RPC decisions: {accepted:?}"
    );
    Ok(())
}

#[test]
fn broker_schedule_requires_the_denial_and_both_directions_of_all_nine_exchanges(
) -> AnyhowResult<()> {
    let mut logs = String::from("mosquitto version 2.0.22 running\n");
    logs.push_str(CONNECT);
    logs.push_str("tb-iec-e2e 1 v1/gateway/rpc\ntb-iec-e2e 1 v1/devices/me/rpc/request/+\n");
    let header = logs.len();
    let mut after_denial = 0;
    for number in [10, 16, 17, 18, 11, 12, 13, 14, 15] {
        if number == 16 {
            after_denial = logs.len();
        }
        for direction in [0, 1] {
            let from = if direction == 0 {
                format!("ng-request-{number}")
            } else {
                "tb-iec-e2e".into()
            };
            let packet = 100 + 2 * number + direction;
            let bytes = 70 + number * 10 + direction;
            writeln!(logs,"Received PUBLISH from {from} (d0, q1, r0, m{packet}, 'v1/gateway/rpc', ... ({bytes} bytes))")?;
            for (client, mid) in [("tb-iec-e2e", packet + 100), ("ng-observer", packet + 200)] {
                writeln!(logs,"Sending PUBLISH to {client} (d0, q1, r0, m{mid}, 'v1/gateway/rpc', ... ({bytes} bytes))")?;
                writeln!(logs, "Received PUBACK from {client} (Mid: {mid}, RC:0)")?;
            }
            writeln!(logs, "Sending PUBACK to {from} (m{packet}, rc0)")?;
        }
    }
    let check = |text: &str| review_logs(Purpose::GatewayRpc, text);
    let valid = check(&logs)?;
    assert_eq!(valid["published"].as_array().map(Vec::len), Some(9));
    assert_eq!(
        valid["application_received"].as_array().map(Vec::len),
        Some(18)
    );
    assert_eq!(
        valid["observer_received"].as_array().map(Vec::len),
        Some(18)
    );
    let missing = format!("{}{}", &logs[..header], &logs[after_denial..]);
    assert!(check(&missing).is_err_and(|e| e.to_string().contains("pre-grant denial")));
    for change in [
        logs.replace("ng-request-10", "ng-request-9"),
        logs.replace("Received PUBACK from tb-iec-e2e (Mid: 221, RC:0)", ""),
        logs.replace("Received PUBACK from ng-observer (Mid: 320, RC:0)", ""),
        logs.replace("Sending PUBACK to ng-request-10 (m120, rc0)", ""),
    ] {
        assert_ne!(change, logs);
        assert!(check(&change).is_err());
    }
    Ok(())
}
