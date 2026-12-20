//! A complete second cohort is legal only after the exact original shutdown failure.
use super::{authenticate, review, FAILURE};
use crate::verify::{
    abi::digest,
    gateway::{attempts::PAIRS, Role},
    Comparison,
};
use anyhow::{Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{fs, path::Path};

fn hash(n: u64) -> String {
    format!("{n:064x}")
}

fn outcome(i: u64, successful: bool) -> Value {
    let mut data =
        json!({"execution":{"start_ns":i*100,"end_ns":i*100+80,"terminal_sha256":hash(200+i)}});
    if successful {
        data["state"] = json!("OBSERVED");
        data["exit_code"] = json!(0);
        data["ingress_sha256"] = json!(hash(500 + i));
    } else {
        data["state"] = json!("FAILED");
        data["exit_code"] = json!(1);
        data["detail"] = json!(FAILURE);
        data["real_modbus_reads"] = json!(10);
        data["collectors"] = json!({"success":1,"failed":0,"timeout":0,"scrapes_sha256":{"start":hash(31),"end":hash(32)}});
        data["observations_sha256"] = json!({"terminal.json":hash(200+i),"actor.stderr":hash(33),"schedule.json":hash(34),
            "process-retirement.json":hash(35),"channel-1-applied.json":hash(36),"channel-1-peer.jsonl":hash(37)});
    }
    data
}

fn pair(n: usize, start: u64, success: bool) -> Value {
    let order = Role::order(n);
    let mut row = json!({"pair":n,"order":order,"measured":{}});
    for (offset, role) in order.into_iter().enumerate() {
        row["measured"][role.name()] =
            outcome(start + offset as u64, success || role == Role::Candidate);
    }
    row
}

/// R059. Re-read both cohorts. Reject omitted, replaced, overlapping, extra and unrelated originals.
#[test]
fn original_and_replacement_are_disjoint_complete_ordered_cohorts() -> AnyhowResult<()> {
    let workbooks = [hash(88)];
    let reject = json!({"points":10000,"workbook_sha256":workbooks,"pairs":[pair(1,1,false)],"observed_pairs":0,"pair_medians":{}});
    let mut actual = json!({"points":10000,"workbook_sha256":workbooks,
        "pairs":(1..=PAIRS).map(|n|pair(n,3+2*n as u64,true)).collect::<Vec<_>>()});
    let origin = review(Comparison::Collection, &reject, &actual)?;
    let mut failed_candidate = reject.clone();
    failed_candidate["pairs"][0]["measured"]["candidate"]["exit_code"] = json!(7);
    assert!(
        !super::eligible(Comparison::Collection, &failed_candidate),
        "Candidate failure released a new shutdown cohort"
    );
    let mut prior = reject.clone();
    prior["pairs"] = json!([pair(1, 1, false), pair(2, 4, false)]);
    assert!(
        !super::eligible(Comparison::Collection, &prior),
        "Multiple faults released a new shutdown cohort"
    );
    assert_eq!(origin["failed_pair"], 1);
    assert_eq!(
        origin["pairs"][0]["measured"]["baseline"],
        reject["pairs"][0]["measured"]["baseline"]
    );
    actual["rejected_reference_shutdown"] = origin.clone();
    assert_eq!(review(Comparison::Collection, &reject, &actual)?, origin);
    for (key, value) in [
        ("/points", json!(1000)),
        ("/rejected_reference_shutdown/failed_pair", json!(true)),
        ("/rejected_reference_shutdown/failed_pair", json!(6)),
        ("/rejected_reference_shutdown/schema_version", json!(2)),
        ("/workbook_sha256/0", json!(hash(12))),
        ("/pairs/0/measured/baseline/execution/start_ns", json!(2)),
        (
            "/pairs/0/measured/baseline/ingress_sha256",
            json!(hash(502)),
        ),
        ("/pairs/1/order", json!(["baseline", "candidate"])),
        ("/pairs/1/measured/baseline/state", json!("FAILED")),
    ] {
        let mut wrong = actual.clone();
        *wrong.pointer_mut(key).context("Missing negative sample")? = value;
        assert!(
            review(Comparison::Collection, &reject, &wrong).is_err(),
            "{key}"
        );
    }
    assert!(review(Comparison::Lifecycle, &reject, &actual).is_err());
    actual["pairs"].as_array_mut().context("No pairs")?.pop();
    assert!(review(Comparison::Collection, &reject, &actual).is_err());
    Ok(())
}

fn artifact(path: &Path) -> AnyhowResult<Value> {
    Ok(json!({"path":path,"sha256":digest(path)?,"bytes":path.metadata()?.len()}))
}

/// R060. A real signal or silence, missing terminal field and different topology must not trigger remeasurement.
#[test]
fn exact_shutdown_requires_a_successful_measured_collector_and_bound_original_terminal(
) -> AnyhowResult<()> {
    let owner = tempfile::tempdir()?;
    let root = crate::workspace_root()?.canonicalize()?;
    let work = owner.path().canonicalize()?;
    let output = work.join("output");
    fs::create_dir(&output)?;
    let schedule = json!({"role":"baseline","points":10000,"channels":[{"sha256":hash(99)}]});
    let plan = work.join("schedule.json");
    fs::write(&plan, serde_json::to_vec(&schedule)?)?;
    let stderr = work.join("actor.stderr");
    let stdout = work.join("actor.stdout");
    fs::write(&stderr, format!("{FAILURE}\n"))?;
    fs::write(&stdout, b"")?;
    let terminal = json!({"state":"FAILED","exit_code":1,"cwd":root,"target":root.join("target"),
        "argv":["/usr/bin/node",root.join("ng-gateway-xtask/verification/performance/admit-workbooks.mjs"),plan,output],
        "monotonic_ns":{"start":9,"end":29},"elapsed_seconds":0.000000020,
        "environment_stop":null,"external_signal":null,"runner_error":null,"termination_signal":null,
        "term_sent":false,"kill_sent":false,"cleanup_error":null,"unretired_group_members_after_leader_exit":[],
        "log":artifact(&stdout)?,"stderr":artifact(&stderr)?});
    let path = work.join("terminal.json");
    fs::write(&path, serde_json::to_vec(&terminal)?)?;
    fs::write(
        output.join("process-retirement.json"),
        serde_json::to_vec(&json!({"gateway":{"code":null,"signal":"SIGKILL"},
        "peers":[{"peer":"channel-1-peer","code":null,"signal":"SIGTERM","drain":null}]}))?,
    )?;
    fs::write(
        output.join("channel-1-applied.json"),
        serde_json::to_vec(
            &json!({"id":1,"actual_devices":(1..=10).collect::<Vec<_>>(),
        "workbook_sha256":hash(99),"current":{"state":"active","appliedRevision":"1","desiredRevision":"1"}}),
        )?,
    )?;
    fs::write(output.join("channel-1-peer.jsonl"),"{\"mode\":\"tcp\",\"library\":\"3.2.0\",\"port\":17000}\n{\"function\":3,\"unit\":1,\"address\":0,\"quantityOrValue\":125,\"reads\":1,\"writes\":0}\n")?;
    for (name, success) in [("start", 4), ("end", 5)] {
        let text=[("success",success),("failed",0),("timeout",0)].map(|(result,count)|format!(
            "ng_gateway_southward_collect_cycle_seconds_count{{channel_id=\"1\",result=\"{result}\"}} {count}\n")).concat();
        fs::write(output.join(format!("{name}.prom")), text)?;
    }
    let read = || authenticate(&root, &work, &schedule);
    assert_eq!(read()?["collectors"]["success"], 1);
    let trace = output.join("channel-1-peer.jsonl");
    let original = fs::read_to_string(&trace)?;
    for (unit, address, allowed) in [
        (10, 875, true),
        (0, 0, false),
        (11, 0, false),
        (1, 876, false),
    ] {
        let next=format!("{original}{{\"function\":3,\"unit\":{unit},\"address\":{address},\"quantityOrValue\":125,\"reads\":2,\"writes\":0}}\n");
        fs::write(&trace, next)?;
        assert_eq!(read().is_ok(), allowed, "unit {unit} register {address}");
    }
    fs::write(&trace, original)?;
    for key in ["external_signal", "termination_signal", "cleanup_error"] {
        let mut wrong = terminal.clone();
        wrong[key] = json!(9);
        fs::write(&path, serde_json::to_vec(&wrong)?)?;
        let e = read().expect_err("Different process");
        assert!(format!("{e:#}").contains("did not run the pinned"), "{e:#}");
    }
    fs::write(&path, serde_json::to_vec(&terminal)?)?;
    fs::copy(output.join("start.prom"), output.join("end.prom"))?;
    assert!(read().is_err_and(|e| e.to_string().contains("collectors failed")));
    Ok(())
}
