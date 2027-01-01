//! Resource summaries and trace ownership remain independently checkable after reduction.
use super::{
    preparation,
    sdk_mapping::{self, Matrix},
    windows, ReferenceProtocol,
};
use crate::verify::abi;
use anyhow::{Context, Result as AnyhowResult};
use serde_json::json;
use std::fs;

/// R057. Three sizes, five independent trials and 64 observations per phase with no borrowable slot.
#[test]
fn sdk_mapping_requires_every_real_stage_and_iteration() -> AnyhowResult<()> {
    let directory = tempfile::tempdir()?;
    let output = directory.path().join("measurements");
    let header = "points,trial,iteration,compile_ns,materialize_input_ns,apply_ns";
    let mut lines = Vec::new();
    for points in [1, 100, 1000] {
        for trial in 1..=5 {
            for iteration in 1..=64 {
                lines.push(format!("{points},{trial},{iteration},1,2,3"));
            }
        }
    }
    let read = |rows: &[String]| {
        fs::write(&output, format!("{header}\n{}\n", rows.join("\n")))?;
        Matrix::read(&output)?.inspect().map(|(summary, _)| summary)
    };
    let result = read(&lines)?;
    assert_eq!(result["iterations"], 960);
    let trials = result["trials"].as_array().context("No mapping results")?;
    assert_eq!(trials.len(), 45);
    for row in trials {
        let expected = match row["stage"].as_str() {
            Some("compile_ns") => 1,
            Some("materialize_input_ns") => 2,
            Some("apply_ns") => 3,
            _ => anyhow::bail!("Wrong timing role"),
        };
        assert_eq!(row["observations"], 64);
        assert_eq!(row["p99_ns"], expected);
    }
    lines.pop();
    for last in [
        "",
        &lines[0],
        "1000,5,64,0,2,3",
        "1000,5,64,1,2,3,4",
        "1000,5,65,1,2,3",
    ] {
        let mut bad = lines.clone();
        if !last.is_empty() {
            bad.push(last.into());
        }
        assert!(read(&bad).is_err(), "{last}");
    }
    Ok(())
}

/// R066. Remove only per-event series after measurement. The costs, distributions and role facts must survive.
#[test]
fn compact_observation_keeps_measured_costs_and_rejects_an_oversized_roster() -> AnyhowResult<()> {
    let mut sample = json!({"state":"OBSERVED","ingress":{"p99_ns":87,"allocated_bytes":384,"committed_batch_ids":[1,2,3]},
        "resources":{"end":{"rss_bytes":8192}},"clients":[{"accepted":8,"latency_ns":{"p95_ns":322}}],
        "superseded_ids":[1,2],"window_proof":{"role":"candidate"}});
    windows::reduce(&mut sample)?;
    assert_eq!(
        sample["ingress"],
        json!({"p99_ns":87,"allocated_bytes":384})
    );
    assert_eq!(sample["resources"]["end"]["rss_bytes"], 8192);
    assert_eq!(sample["clients"][0]["latency_ns"]["p95_ns"], 322);
    assert_eq!(sample["replacement_count"], 2);
    assert_eq!(sample["window_proof"]["role"], "candidate");
    sample["clients"] = json!(vec![json!({"accepted":0}); 129]);
    assert!(windows::reduce(&mut sample).is_err());
    Ok(())
}

const NATIVE: &str = "ng-gateway.foundation.collection-prepare.v2";
const FIELDS:&str="event\tphase\tpreparation_id\tconfig_epoch\tsession_epoch\tattempt\tstarted_ns\tfinished_ns\toutcome\thost_allocations\thost_allocated_bytes\timage_allocations\timage_allocated_bytes\tcallbacks";

fn phase(name: &str, sequence: u32, config: u32, session: u32) -> String {
    let start = sequence * 100;
    format!("host_coverage\t{name}\t{sequence}\t-\t-\t-\t{start}\t{}\tok\t1\t64\t-\t-\t-\t-\n\
        native_prepare\t{name}\t{sequence}\t{config}\t{session}\t{sequence}\t{}\t{}\tok\t1\t64\t-\t-\t1\t{sequence}\n\
        first_use\t{name}\t{sequence}\t{config}\t{session}\t{sequence}\t{}\t{}\tok\t-\t-\t-\t-\t-\t-\n",
        start+1,start+2,start+3,start+4,start+4)
}

/// R068. A persistent plan has exactly one preparation per admitted generation and none in steady state.
#[test]
fn persistent_plan_does_not_rebuild_steady_state_or_omit_a_reconnect() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("trace.tsv");
    let initial = phase("initial", 1, 1, 1);
    let steady = phase("steady", 2, 1, 1);
    let reconnect = phase("reconnect", 3, 1, 2);
    let changed = phase("reconfigured", 4, 2, 1);
    let read = |body: String| {
        fs::write(
            &file,
            format!("{NATIVE}\n{FIELDS}\tcallback_ordinal\n{body}"),
        )?;
        preparation::measure(
            &json!({"path":file,"role":"candidate","persistent":true,"full":false}),
        )
    };
    let actual = read(format!("{initial}{reconnect}{changed}"))?;
    assert_eq!(actual["phases"]["steady"]["host_coverage"]["count"], 0);
    assert!(actual["phases"]["steady"]["host_coverage"]["p99_ns"].is_null());
    for bad in [
        format!("{initial}{steady}{reconnect}{changed}"),
        format!("{initial}{changed}"),
    ] {
        let error = read(bad).expect_err("Wrong generation cycle");
        assert!(
            format!("{error:#}").contains("Persistent Modbus"),
            "{error:#}"
        );
    }
    Ok(())
}

/// A successful C crossing, the first dispatch and the allocation row must
/// all belong to one generation. Missing observations cannot act as zeros.
#[test]
fn full_preparation_requires_one_matching_callback_per_generation() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let host = dir.path().join("host.tsv");
    let image = dir.path().join("image.tsv");
    let timeline = [
        phase("initial", 1, 1, 1),
        phase("reconnect", 2, 1, 2),
        phase("reconfigured", 3, 2, 1),
    ]
    .concat();
    let samples = "1\t2\t32\n2\t3\t48\n3\t4\t64\n";
    let inspect = |events: &str, counters: &str| {
        fs::write(
            &host,
            format!("{NATIVE}\n{FIELDS}\tcallback_ordinal\n{events}"),
        )?;
        fs::write(&image, format!(
            "ng-gateway.foundation.collection-image.v1\nordinal\tallocations\tallocated_bytes\n{counters}"
        ))?;
        preparation::measure(&json!({
            "role":"candidate","path":host,"image":image,"persistent":true,"full":true
        }))
    };
    let ok = inspect(&timeline, samples)?;
    assert_eq!(ok["allocation_complete"], true);
    for (source, target) in [
        ("\t-\t-\t1\t2\n", "\t-\t-\t-\t-\n"),
        ("\t-\t-\t1\t2\n", "\t-\t-\t0\t-\n"),
        ("\t-\t-\t1\t2\n", "\t-\t-\t2\t2\n"),
        ("\t-\t-\t1\t2\n", "\t-\t-\t1\t-\n"),
        ("\t-\t-\t1\t2\n", "\t-\t-\t1\t1\n"),
        ("\t-\t-\t1\t2\n", "\t-\t-\t1\t18446744073709551616\n"),
        (
            "first_use\treconnect\t2\t1\t2",
            "first_use\treconnect\t2\t1\t1",
        ),
    ] {
        assert_eq!(timeline.matches(source).count(), 1);
        assert!(inspect(&timeline.replace(source, target), samples).is_err());
    }
    for invalid in [
        samples.replace("2\t3\t48\n", ""),
        samples.replace("3\t4", "2\t4"),
        samples.replace("3\t4", "3\t18446744073709551616"),
        format!("{samples}4\t1\t64\n"),
    ] {
        assert!(inspect(&timeline, &invalid).is_err());
    }
    Ok(())
}

/// R069. Reject the wrong role at the header before attempting to process its payload.
#[test]
fn preparation_cannot_substitute_the_other_roles_schema() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("events.tsv");
    let frozen = ReferenceProtocol::read()?.preparation_schema;
    for (role, wrong) in [
        (
            "baseline",
            format!("{NATIVE}\n{FIELDS}\tcallback_ordinal\n"),
        ),
        ("candidate", format!("{frozen}\n{FIELDS}\n")),
        ("candidate", format!("{NATIVE}\n{FIELDS}\n")),
    ] {
        fs::write(&file, wrong)?;
        let e =
            preparation::measure(&json!({"path":file,"role":role,"persistent":false,"full":false}))
                .expect_err("Substituted schema");
        assert!(format!("{e:#}").contains("trace schema"), "{e:#}");
    }
    Ok(())
}

#[test]
fn mapping_summary_recomputes_all_stages_from_the_measured_coordinates() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("profile.csv");
    let values = (1u64..=960).map(|n| [n, n + 1, n + 2]).collect::<Vec<_>>();
    let mut raw = String::from("points,trial,iteration,compile_ns,materialize_input_ns,apply_ns\n");
    for (i, [a, b, c]) in values.iter().enumerate() {
        raw.push_str(&format!(
            "{},{},{},{a},{b},{c}\n",
            [1, 100, 1000][i / 320],
            (i / 64) % 5 + 1,
            i % 64 + 1
        ));
    }
    fs::write(&path, raw)?;
    let (mut result, _) = Matrix::read(&path)?.inspect()?;
    for (key, value) in [
        ("program", json!("sdk_mapping_profile")),
        ("feature", json!("modbus")),
        ("profile", json!("release")),
        ("sha256", json!(abi::digest(&path)?)),
        ("artifact_sha256", json!("a".repeat(64))),
        ("terminal_sha256", json!("b".repeat(64))),
        ("cargo_events_sha256", json!("c".repeat(64))),
        ("stage_samples_ns", json!(values)),
        (
            "process",
            json!({"exit_code":0,"termination_signal":null,"external_signal":null,"runner_error":null,"cleanup_error":null,"environment_stop":null,"term_sent":false,"kill_sent":false,"unretired_group_members_after_leader_exit":[]}),
        ),
    ] {
        result[key] = value;
    }
    sdk_mapping::verify(&result)?;
    let mut contradictory = result.clone();
    contradictory["process"]["state"] = json!("FAILED");
    assert!(
        sdk_mapping::verify(&contradictory).is_err(),
        "A fact projection accepted a second verdict"
    );
    for (pointer, value) in [
        ("/profile", json!("measurement")),
        ("/feature", json!("opcua")),
        ("/program", json!("gateway_workload")),
        ("/process/kill_sent", json!(true)),
        ("/stage_samples_ns/958", json!([960, 961, 962])),
        ("/stage_samples_ns/959/2", json!(0)),
        ("/trials/0/p99_ns", json!(2)),
        ("/iterations", json!(959)),
        ("/sha256", json!("e".repeat(64))),
    ] {
        let mut bad = result.clone();
        *bad.pointer_mut(pointer).context("Wrong mapping mutation")? = value;
        assert!(sdk_mapping::verify(&bad).is_err(), "{pointer}");
    }
    Ok(())
}
