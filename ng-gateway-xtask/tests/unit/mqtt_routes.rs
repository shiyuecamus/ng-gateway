//! The per-lane body must survive comparison to the original, independently delivered stream.
use super::{routing, Lane, Subject};
use anyhow::Result as AnyhowResult;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;

#[test]
fn replacing_the_relay_log_and_its_hash_cannot_replace_the_subscriber_payload() -> AnyhowResult<()>
{
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let logs = concat!(
        "1: New client connected from 127.0.0.1:31001 as ng-audit (p2, c1, k60).\n",
        "2: New client connected from 127.0.0.1:31002 as app-0 (p2, c1, k60).\n",
        "3: Received PUBLISH from app-0 (d0, q1, r0, m23, 'v1/gateway/telemetry', ... (2 bytes))\n",
        "4: Sending PUBLISH to ng-audit (d0, q1, r0, m1, 'v1/gateway/telemetry', ... (2 bytes))\n",
        "5: Sending PUBACK to app-0 (m23, rc0)\n",
        "6: Received PUBACK from ng-audit (Mid: 1, RC:0)\n"
    );
    let independent = json!({"topic":"v1/gateway/telemetry","qos":1,"retain":0,"mid":1,"tst":"2026-12-15T14:00:00Z","payloadlen":2,"payload":"vv"});
    let actual = routing::link(
        Subject::Telemetry,
        logs,
        vec![serde_json::from_value(independent)?],
    )?;
    routing::check_order(&actual)?;
    let route = &actual[0];
    let row = json!({"connection":1,"packet":23,"lane":0,"sent_ns":11,"broker_ack_ns":12,
        "ack_ns":13,"prefix":"321a001476312f676174657761792f74656c656d657472790017",
        "puback":"40020017","payload":"vv"});
    let check = |row: &Value, repeat: bool, delay: u64| -> AnyhowResult<()> {
        let mut bytes = serde_json::to_vec(row)?;
        bytes.push(b'\n');
        if repeat {
            bytes.extend_from_within(..);
        }
        fs::write(base.join("lane-0.jsonl"), &bytes)?;
        let mut wire = Sha256::new();
        let mut routes = vec![route];
        if repeat {
            routes.push(route);
        }
        for _ in &routes {
            let publish = Sha256::new()
                .chain_update(hex::decode(row["prefix"].as_str().unwrap_or_default())?)
                .chain_update(row["payload"].as_str().unwrap_or_default())
                .finalize();
            wire.update(publish);
            wire.update(hex::decode(row["puback"].as_str().unwrap_or_default())?);
        }
        let trace = Lane {
            client: "app-0".into(),
            connections: 2,
            records: routes.len(),
            bytes: bytes.len() as u64,
            sha256: hex::encode(Sha256::digest(&bytes)),
            wire_sha256: hex::encode(wire.finalize()),
        };
        trace.review(&base, 0, &(10..600_000_000), delay, &routes)
    };
    check(&row, false, 0)?;
    for (field, change) in [
        ("connection", json!(2)),
        ("packet", json!(1)),
        ("lane", json!(1)),
        ("sent_ns", json!(9)),
        ("broker_ack_ns", json!(14)),
        ("ack_ns", json!(600_000_000)),
        ("payload", json!("vx")),
        ("puback", json!("40020001")),
        ("prefix", json!("32ff0001")),
    ] {
        let mut altered = row.clone();
        altered[field] = change;
        assert!(check(&altered, false, 0).is_err(), "{field}");
    }
    assert!(check(&row, true, 0).is_err());
    assert!(check(&row, false, 500).is_err());
    let mut delayed = row;
    delayed["ack_ns"] = json!(500_000_012);
    check(&delayed, false, 500)?;
    Ok(())
}
