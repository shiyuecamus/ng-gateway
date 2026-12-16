//! The encoder must join one original broker record for every completed operation.
use super::inspect;
use anyhow::Result as AnyhowResult;
use serde_json::json;
use std::{fmt::Write, fs};

/// R037. Final freshness can observe a later value only with a corresponding independent scan.
#[test]
fn an_encoder_without_its_original_broker_message_is_incomplete() -> AnyhowResult<()> {
    let scope = tempfile::tempdir()?;
    let dir = scope.path().canonicalize()?;
    let (timing, allocation, a, b) = (
        dir.join("codec.tsv"),
        dir.join("allocations.tsv"),
        dir.join("a.jsonl"),
        dir.join("b.jsonl"),
    );
    let mut codec = String::new();
    let mut counters = String::new();
    let mut routes = [Vec::new(), Vec::new()];
    let coordinates = [
        ("a", 0u64, 1),
        ("a", 200, 1),
        ("a", 6_000_000_000, 2),
        ("a", 25_100_000_000, 3),
        ("b", 26_000_000_000, 4),
    ];
    for (sequence, (route, start, ms)) in coordinates.into_iter().enumerate() {
        let retiring = sequence == 3;
        let source = if retiring { 2 } else { sequence };
        let sample = json!({"pointId":1,"pointKey":"p1-0-0","value":0,
            "receivedTime":format!("2026-12-01T00:00:00.{source:06}Z"),"origin":{"configEpoch":3},
            "updateKind":if retiring{"freshness"}else{"observation"},
            "freshness":if retiring{"recovering"}else{"current"},
            "dataTime":{"origin":if retiring{"gatewayStateChanged"}else{"gatewayReceived"},
            "time":format!("2026-12-01T00:00:00.{:06}Z",ms*1000)}});
        let stamp = 1_796_083_200_000u64 + ms;
        let body=json!({"sampleContract":"boot","mapped":{"batchTime":stamp,"points":1,"registers":[0],"revision":route},
            "samples":{"kind":"telemetry","values":[sample]}}).to_string();
        writeln!(codec, "1\t{sequence}\t1\t1\t1\t8\t20\t{}", body.len())?;
        writeln!(
            counters,
            "1\t{sequence}\t1\t{start}\t30\t2\t18\t1\t{route}\t{stamp}"
        )?;
        routes[usize::from(route == "b")].push(body);
    }
    fs::write(&timing, codec)?;
    fs::write(&allocation, counters)?;
    let [original, final_route] = routes;
    fs::write(&a, original.join("\n") + "\n")?;
    fs::write(&b, final_route.join("\n") + "\n")?;
    let mut data = json!({"kind":"measure","timing":timing,"allocations":allocation,
        "broker":{"a":a,"b":b},"points":1,"pid":1,"app":1});
    let result = inspect(&data)?;
    assert_eq!(result["accepted_points"], 1);
    assert_eq!(result["physical_records"], json!({"a":3,"b":1}));
    let mut changed = original.clone();
    changed[3] = changed[3].replace(".000002Z", ".000003Z");
    fs::write(&a, changed.join("\n") + "\n")?;
    data["complete_peer_scans"] = json!(4);
    assert!(inspect(&data).is_err_and(|e| e
        .to_string()
        .contains("does not preserve its latest physical observation")));
    data["complete_peer_scans"] = json!(5);
    assert_eq!(inspect(&data)?["newer_retained_observations"], 1);
    fs::write(&a, original[1..].join("\n") + "\n")?;
    let error = inspect(&data).expect_err("The first selected delivery was removed");
    assert_eq!(
        error.root_cause().to_string(),
        "A mapped delivery lost its encoder identity"
    );
    assert!(
        error.to_string().ends_with("allocations.tsv:2"),
        "{error:#}"
    );
    Ok(())
}

/// R064. Fragments can arrive out of register order. They still cover the whole original batch once.
#[test]
fn fragmented_kafka_payloads_are_complete_and_non_overlapping() -> AnyhowResult<()> {
    let owner = tempfile::tempdir()?;
    let file = owner.path().canonicalize()?.join("broker.jsonl");
    let record = |value: u32| {
        format!(
            "{}\n",
            json!({"mapped":{"batchTime":42,"points":1,"revision":"a","registers":[value]},
        "samples":{"kind":"telemetry","values":[{"pointId":value+1,"pointKey":format!("p1-0-{value}"),"value":value,
        "receivedTime":"2026-12-09T00:00:00Z","origin":{},"freshness":"current","updateKind":"observation"}]},"sampleContract":"boot"})
        )
    };
    let input = json!({"kind":"broker","points":2,"broker":{"a":file}});
    fs::write(&file, record(1) + &record(0))?;
    assert_eq!(inspect(&input)?["a"], json!([2, 0, 1]));
    for invalid in [record(1), record(1) + &record(1)] {
        fs::write(&file, invalid)?;
        assert!(inspect(&input).is_err());
    }
    Ok(())
}

/// R065. A successful encoding needs exactly one prior, measured compilation.
#[test]
fn encoder_cannot_claim_an_absent_or_repeated_compile() -> AnyhowResult<()> {
    let owner = tempfile::tempdir()?;
    let file = owner.path().canonicalize()?.join("mapping.tsv");
    let compile = "compile\t9\t1\t0\t5\t1\t2\t256\n";
    let encoded = "encode\t9\t0\t7\t1\t1\t8\t3\t42\t91\t4\n";
    let input = json!({"kind":"codec","timing":file,"points":2,"pid":9,"app":7});
    fs::write(&file, format!("{compile}{encoded}"))?;
    let result = inspect(&input)?;
    assert_eq!(result["records"]["0"]["first_point"], 4);
    assert_eq!(result["plans"]["1"]["allocations"], 2);
    for invalid in [
        encoded.into(),
        format!("{compile}{compile}{encoded}"),
        compile.replace("\t2\t256", "\t0\t0") + encoded,
    ] {
        fs::write(&file, invalid)?;
        assert!(inspect(&input).is_err());
    }
    Ok(())
}
