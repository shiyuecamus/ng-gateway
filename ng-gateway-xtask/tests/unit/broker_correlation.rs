//! The two real Mosquitto directions use independent packet identifier spaces.
use super::{check_order, correlate, link, Event, Purpose};
use crate::verify::broker::routing::GATEWAY;
use anyhow::Result as AnyhowResult;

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
    let run = |s: &str| crate::verify::broker::routing::sdk_acknowledgements(s, topic);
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
