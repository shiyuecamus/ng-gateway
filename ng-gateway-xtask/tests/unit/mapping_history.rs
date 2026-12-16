//! Independent fragments and exact revisions for a three-register, two-destination trace.
use super::{inspect, History};
use crate::verify::evidence;
use anyhow::{Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{collections::BTreeSet, fs, path::Path};

fn span(index: u32, n: u32, version: u32, epoch: u32, previous: u32) -> String {
    let origin = epoch * 1000;
    format!("points\t{}\t{index}\t1\t{index}\t{n}\t1\t{version}\t{}\t{origin}\t{epoch}\t1\t{previous}\t0",index+1,origin+version)
}

fn retained(
    index: u32,
    version: u32,
    semantic: u32,
    changed: u32,
    prior: u32,
    state: u32,
) -> String {
    format!("points\t{}\t{index}\t1\t{index}\t1\t{semantic}\t{version}\t{}\t{changed}\t1\t1\t{prior}\t{state}",index+1,1000+version)
}

fn time(ns: u32) -> String {
    format!("1970-01-01T00:00:00.{ns:09}Z")
}

fn register(index: u32, version: u32, epoch: u32) -> Value {
    let stamp = time(1000 * epoch + version);
    json!({"pointId":index+1,"pointKey":format!("p1-0-{index}"),"value":index,"valueType":4,
        "origin":{"configEpoch":epoch.to_string(),"sessionEpoch":"1","sourceEpoch":null,"sourceId":null},
        "receivedTime":stamp,"stateChangedAt":time(1000*epoch),"freshness":"current","updateKind":"observation",
        "sourceTime":null,"sourceTimeStatus":"notProvided","sourceQuality":{"validity":"unknown","test":null,"raw":null},
        "protocolTime":null,"timeQuality":null,"dataTime":{"time":stamp,"origin":"gatewayReceived",
           "fallback":{"kind":"unavailable","status":"notProvided"}}})
}

fn batch(n: u32, revision: u32, epoch: u32) -> Vec<Value> {
    (0..n)
        .map(|index| register(index, revision, epoch))
        .collect()
}

fn transition(index: u32, version: u32, changed: u32, kind: &str) -> Value {
    let mut row = register(index, version, 1);
    row["freshness"] = json!(kind);
    row["updateKind"] = json!("freshness");
    row["stateChangedAt"] = json!(time(changed));
    row["dataTime"] = json!({"time":time(changed),"origin":"gatewayStateChanged","fallback":null});
    row
}

fn second(points: u32) -> Vec<String> {
    let row = span(0, points, 1, 2, 0);
    vec![
        "publish\t2\t1\t21".into(),
        row.clone(),
        "admit\t2\t2".into(),
        row.clone(),
        "select\t2\t2\t21".into(),
        row,
    ]
}

fn first(count: u32) -> Vec<String> {
    vec![
        "publish\t1\t1\t11".into(),
        span(0, 3, 1, 1, 0),
        "admit\t1\t1".into(),
        span(0, 2, 1, 1, 0),
        "select\t1\t1\t11".into(),
        span(0, 1, 1, 1, 0),
        "publish\t1\t2\t12".into(),
        span(0, 3, 2, 1, 1),
        "admit\t1\t1".into(),
        span(0, 2, 2, 1, 1),
        span(2, 1, 2, 1, 0),
        "select\t1\t1\t12".into(),
        span(0, count, 2, 1, 0),
    ]
}

fn write(file: &Path, rows: &[String]) -> AnyhowResult<()> {
    Ok(fs::write(
        file,
        format!(
            "mapped-delivery-v1\t{}\t65536\t96\n{}\n",
            rows.len(),
            rows.join("\n")
        ),
    )?)
}

fn origin(file: &Path, count: u32) -> AnyhowResult<History> {
    write(file, &[first(count), second(3)].concat())?;
    History::read(file, 3)
}

/// R073. The two independent replacements require the original source, sink and selected values.
#[test]
fn immutable_selections_survive_actual_source_and_sink_replacement() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let mut graph = origin(&dir.path().join("owner"), 3)?;
    graph.broker("a", 12, &batch(3, 2, 1))?;
    graph.broker("a", 11, &batch(1, 1, 1))?;
    graph.broker("b", 21, &batch(3, 1, 2))?;
    let result = graph.finish()?;
    let a = &result["routes"]["a"];
    for (field, expected) in [
        ("published_points", 6),
        ("broker_physical_points", 4),
        ("broker_retained_points", 0),
        ("superseded_at_source", 1),
        ("superseded_in_ledger", 1),
        ("final_points", 3),
        ("complete_publications", 1),
        ("physical_publications", 2),
    ] {
        assert_eq!(a[field], expected, "{field}");
    }
    let examples = a["replacement_examples"]
        .as_object()
        .context("No replacement witnesses")?
        .values()
        .map(|v| v["owner"].as_str().context("Missing replacement owner"))
        .collect::<AnyhowResult<BTreeSet<_>>>()?;
    assert_eq!(examples, BTreeSet::from(["source", "sink"]));
    assert!(evidence::valid_hash(&a["final_readback_sha256"]));
    Ok(())
}

/// R074. Even complete later values cannot replace a missing selected fragment.
#[test]
fn holes_wrong_times_and_missing_terminal_registers_are_rejected() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("owner");
    let mut graph = origin(&file, 3)?;
    for wrong in [vec![register(0, 2, 1), register(2, 2, 1)], batch(3, 1, 1)] {
        let e = graph
            .broker("a", 12, &wrong)
            .expect_err("Wrong selection was accepted");
        assert!(e.to_string().contains("exact host selection"), "{e:#}");
    }
    graph.broker("a", 12, &batch(3, 2, 1))?;
    graph.broker("b", 21, &batch(3, 1, 2))?;
    assert!(graph
        .finish()
        .is_err_and(|e| e.to_string().contains("never reached Kafka")));
    let mut graph = origin(&file, 2)?;
    graph.broker("a", 11, &batch(1, 1, 1))?;
    graph.broker("a", 12, &batch(2, 2, 1))?;
    graph.broker("b", 21, &batch(3, 1, 2))?;
    assert!(graph
        .finish()
        .is_err_and(|e| e.to_string().contains("lost the final revision")));
    Ok(())
}

/// R075. The final value can be delivered with a later lifecycle status only for that exact receipt.
#[test]
fn latest_physical_observation_survives_only_its_own_freshness_update() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("owner");
    let mut rows = first(3);
    rows.extend([
        "publish\t1\t3\t13".into(),
        span(0, 3, 3, 1, 2),
        "admit\t1\t1".into(),
        span(0, 3, 3, 1, 2),
        "select\t1\t1\t13".into(),
        span(0, 2, 3, 1, 0),
        "admit\t1\t1".into(),
        retained(2, 3, 2, 4000, 3, 2),
        "select\t1\t1\t14".into(),
        retained(2, 3, 2, 4000, 0, 2),
    ]);
    rows.extend(second(3));
    write(&file, &rows)?;
    let mut graph = History::read(&file, 3)?;
    for (stamp, n, revision) in [(11, 1, 1), (12, 3, 2), (13, 2, 3)] {
        graph.broker("a", stamp, &batch(n, revision, 1))?;
    }
    assert!(graph
        .broker("a", 14, &[transition(2, 2, 4000, "recovering")])
        .is_err_and(|e| e.to_string().contains("exact host selection")));
    graph.broker("a", 14, &[transition(2, 3, 4000, "recovering")])?;
    graph.broker("b", 21, &batch(3, 1, 2))?;
    assert_eq!(graph.finish()?["routes"]["a"]["broker_retained_points"], 1);
    Ok(())
}

/// R077. A second retirement may neither repeat the state nor move its timestamp backwards.
#[test]
fn independent_consumer_requires_distinct_increasing_lifecycle_states() -> AnyhowResult<()> {
    let owner = tempfile::tempdir()?;
    let dir = owner.path().canonicalize()?;
    let path = dir.join("owner");
    let a = dir.join("a");
    let b = dir.join("b");
    let record = |route: &str, stamp: u32, sample: Value| {
        format!(
            "{}\n",
            json!({"sampleContract":"boot",
        "samples":{"kind":"telemetry","values":[sample]},"mapped":{"batchTime":stamp,"revision":route,"points":1,"registers":[sample["value"]]}})
        )
    };
    for (state, changed, accepted) in [(2, 11000, true), (1, 11000, false), (2, 9000, false)] {
        let mut rows = vec![
            "publish\t1\t1\t11".into(),
            span(0, 1, 1, 1, 0),
            "admit\t1\t1".into(),
            span(0, 1, 1, 1, 0),
            "select\t1\t1\t11".into(),
            span(0, 1, 1, 1, 0),
        ];
        let mut messages = record("a", 11, register(0, 1, 1));
        for (code, ns, semantic, stamp) in [(1, 10000, 2, 12), (state, changed, 3, 13)] {
            rows.extend([
                "admit\t1\t1".into(),
                retained(0, 1, semantic, ns, 1, code),
                format!("select\t1\t1\t{stamp}"),
                retained(0, 1, semantic, ns, 0, code),
            ]);
            messages += &record(
                "a",
                stamp,
                transition(0, 1, ns, if code == 1 { "stale" } else { "recovering" }),
            );
        }
        rows.extend(second(1));
        write(&path, &rows)?;
        fs::write(&a, messages)?;
        fs::write(&b, record("b", 21, register(0, 1, 2)))?;
        let result =
            inspect(&json!({"kind":"broker","points":1,"lineage":path,"broker":{"a":a,"b":b}}));
        if accepted {
            assert_eq!(result?["broker_fragments"], 4);
        } else {
            let error = result.expect_err("Invalid freshness transition accepted");
            assert!(
                error
                    .root_cause()
                    .to_string()
                    .contains("regressing mapped freshness"),
                "{state} {changed}: {error:#}"
            );
        }
    }
    Ok(())
}

/// R078. A missing final event or invented source-quality fact cannot close a selected route.
#[test]
fn full_arena_rows_and_original_physical_quality_are_required() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("owner");
    let mut graph = origin(&file, 3)?;
    assert_eq!(graph.observer["arena_layout_bytes"], 65536 * 96);
    let raw = fs::read_to_string(&file)?;
    let missing = raw
        .lines()
        .take(raw.lines().count() - 2)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(&file, missing)?;
    assert!(History::read(&file, 3).is_err_and(|e| e.to_string().contains("Truncated")));
    fs::write(&file, raw)?;
    let mut wrong = register(0, 1, 1);
    wrong["sourceQuality"]["validity"] = json!("good");
    assert!(graph
        .broker("a", 11, &[wrong])
        .is_err_and(|e| e.to_string().contains("physical quality")));
    Ok(())
}

/// R079. Recompute the row count for every negative so framing cannot mask a bad revision.
#[test]
fn source_and_sink_cannot_invent_or_substitute_revisions() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("owner");
    let valid = [first(3), second(3)].concat().join("\n");
    for (before, after, expected) in [
        (
            span(0, 3, 1, 1, 0),
            span(0, 2, 1, 1, 0),
            "commit the registered device",
        ),
        (
            format!("admit\t1\t1\n{}", span(0, 2, 1, 1, 0)),
            "admit\t1\t1".into(),
            "bypassed",
        ),
        (
            format!("publish\t1\t2\t12\n{}", span(0, 3, 2, 1, 1)),
            format!("publish\t1\t2\t12\n{}", span(0, 3, 3, 1, 0)),
            "authoritative point revision",
        ),
        (
            format!("admit\t1\t1\n{}", span(0, 2, 2, 1, 1)),
            format!("admit\t1\t1\n{}", span(0, 2, 2, 1, 0)),
            "actual destination predecessor",
        ),
        (
            format!("select\t1\t1\t11\n{}", span(0, 1, 1, 1, 0)),
            format!("select\t1\t1\t11\n{}", span(0, 1, 1, 2, 0)),
            "never published",
        ),
    ] {
        let malformed = valid.replacen(&before, &after, 1);
        assert_ne!(malformed, valid);
        write(
            &path,
            &malformed.lines().map(str::to_owned).collect::<Vec<_>>(),
        )?;
        let error = History::read(&path, 3)
            .err()
            .context("Unregistered destination accepted")?;
        assert!(
            error.root_cause().to_string().contains(expected),
            "{expected}: {error:#}"
        );
    }
    Ok(())
}
