//! Commissioning results must be recoverable independently of a mutable status table.
use super::{journey::Journey, trace::History};
use crate::verify::{abi::digest, isolation::hash};
use anyhow::{Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs};

/// A small independent recorder fixture. Counts follow the calls in the fixture,
/// including two outstanding publishers and an existing destination afterwards.
fn original(left: u8, right: u8, reverse_wait: bool) -> AnyhowResult<(Value, History)> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path().join("traces");
    fs::create_dir(&dir)?;
    let mut parent = String::new();
    let mut results = String::new();
    let mut links = BTreeMap::from([(2_u32, 1_u32)]);
    let mut files = BTreeMap::new();
    let mut record = |pid: u32, body: &str| -> AnyhowResult<()> {
        let path = dir.join(format!("exec.{pid}"));
        fs::write(&path, body)?;
        files.insert(pid, digest(&path)?);
        Ok(())
    };
    record(1,concat!(
        "execve(\"/tool/commissioning\", [\"/tool/commissioning\", \"--ignored\", \"--exact\", \"private_station_cli\", \"--test-threads=1\"], [\"CARGO_BIN_EXE_ng-gateway-device-label=/tool/ng-gateway-device-label\"]) = 0\n",
        "clone(flags=CLONE_THREAD) = 2\nexit_group(0) = ?\n+++ exited with 0 +++\n"
    ))?;
    let cases = [
        ("before_boot", "", 1),
        ("pending_file", "", 1),
        ("pending_link", "", 1),
        ("unprivileged", "", 1),
        ("zero_port", ", \"--url-port\", \"0\"", 2),
        ("port_overflow", ", \"--url-port\", \"65536\"", 2),
        ("invalid_port", ", \"--url-port\", \"invalid\"", 2),
        ("redirected_root", ", \"--root\", \"/tmp\"", 2),
        ("installation_mismatch", "", 1),
        ("public_credentials", "", 1),
        ("foreign_credentials", "", 1),
        ("radio_symlink", "", 1),
        ("radio_hardlink", "", 1),
        ("radio_directory", "", 1),
        ("public_destination", "", 1),
        ("publish_left", "", left),
        ("publish_right", "", right),
        ("already_published", "", 1),
        ("maximum_port", ", \"--url-port\", \"65535\"", 0),
    ];
    let mut pending = Vec::new();
    for (index, (scenario, tail, status)) in cases.iter().enumerate() {
        let pid = 70 + u32::try_from(index)? * 3;
        links.insert(pid, 2);
        record(pid,&format!("execve(\"/tool/ng-gateway-device-label\", [\"/tool/ng-gateway-device-label\", \"--serial\", \"fixture-1\", \"--output\", \"/qa/label.json\"{tail}], []) = 0\nexit_group({status}) = ?\n+++ exited with {status} +++\n"))?;
        parent.push_str(&format!(
            "clone(flags=CLONE_VM|CLONE_VFORK|SIGCHLD) = {pid}\n"
        ));
        pending.push((*scenario, pid, *status));
        if *scenario == "publish_left" {
            continue;
        }
        if reverse_wait {
            pending.reverse();
        }
        for (role, id, code) in pending.drain(..) {
            parent.push_str(&format!(
                "wait4({id}, [{{WIFEXITED(s) && WEXITSTATUS(s) == {code}}}], 0, NULL) = {id}\n"
            ));
            results.push_str(&format!(
                "{}\n",
                json!({"scenario":role,"pid":id,"code":code})
            ));
        }
    }
    parent.push_str("exit(0) = ?\n+++ exited with 0 +++\n");
    record(2, &parent)?;
    let count = u64::try_from(cases.len())?;
    let proof = History {
        traces: files.len(),
        processes: cases.len() + 1,
        attempts: count + 1,
        completed: count + 1,
        interpreter_attempts: 0,
        interpreter_execs: 0,
        inspected: 2,
        iec_worker: None,
        programs: BTreeMap::from([
            ("commissioning".to_owned(), 1),
            ("ng-gateway-device-label".to_owned(), count),
        ]),
        original_sha256: hash(serde_json::to_vec(&files)?),
        links_sha256: hash(serde_json::to_vec(&links)?),
        images_sha256: hash("approved test programs"),
    };
    let observed = temp.path().join("observations");
    fs::write(&observed, results)?;
    let body = Journey::capture(&dir, &observed, &proof)?;
    temp.close()?;
    Ok((serde_json::to_value(body)?, proof))
}

#[test]
fn either_competitor_can_win_but_the_wait_and_original_exit_must_agree() -> AnyhowResult<()> {
    for reversed in [false, true] {
        for (left, right) in [(0, 1), (1, 0)] {
            let (body, proof) = original(left, right, reversed)?;
            let roundtrip: Journey = serde_json::from_value(body.clone())?;
            roundtrip.verify(&proof)?;
            let mut rewired = body;
            for item in rewired["observed"]
                .as_array()
                .context("Missing outcomes")?
                .clone()
            {
                if matches!(
                    item["scenario"].as_str(),
                    Some("publish_left" | "publish_right")
                ) {
                    let pid = item["pid"].to_string();
                    let win = 1 - item["code"].as_u64().context("No wait status")?;
                    rewired["children"][&pid]["exit"] = json!(win);
                    let row = rewired["observed"]
                        .as_array_mut()
                        .context("No child")?
                        .iter_mut()
                        .find(|entry| entry["pid"] == item["pid"])
                        .context("Unknown publisher")?;
                    row["code"] = json!(win);
                    let old = format!(
                        "wait4({pid}, [{{WIFEXITED(s) && WEXITSTATUS(s) == {}",
                        item["code"]
                    );
                    let new = format!("wait4({pid}, [{{WIFEXITED(s) && WEXITSTATUS(s) == {win}");
                    rewired["worker_bytes"] = json!(rewired["worker_bytes"]
                        .as_str()
                        .context("No worker")?
                        .replace(&old, &new));
                }
            }
            let altered: Journey = serde_json::from_value(rewired)?;
            let refusal = altered
                .verify(&proof)
                .expect_err("Exchanged the winner without changing the originals");
            assert!(refusal.to_string().contains("original trace"));
        }
    }
    for code in [0, 1] {
        let failure = original(code, code, false)
            .err()
            .context("Wrong number of publishers accepted")?;
        assert!(failure
            .to_string()
            .contains("Exactly one concurrent label publisher"));
    }
    Ok(())
}

#[test]
fn identical_rejections_cannot_hide_missing_foreign_or_reordered_children() -> AnyhowResult<()> {
    let (fixture, proof) = original(0, 1, false)?;
    for change in [
        "missing",
        "extra",
        "duplicate",
        "foreign",
        "wrong guard",
        "no wait",
        "retry",
        "event table",
        "reorder",
        "mismatched process",
        "repeated receipt",
    ] {
        let mut data = fixture.clone();
        let before = data["observed"][0]["pid"].to_string();
        let after = data["observed"][1]["pid"].to_string();
        match change {
            "missing" => {
                data["observed"]
                    .as_array_mut()
                    .context("Missing sequence")?
                    .pop();
            }
            "extra" => {
                let other = data["observed"][0].clone();
                data["observed"]
                    .as_array_mut()
                    .context("Missing sequence")?
                    .push(other);
            }
            "duplicate" => data["observed"][1] = data["observed"][0].clone(),
            "foreign" => data["children"][&before]["argv"][0] = json!("/tmp/other-label"),
            "wrong guard" => data["observed"][0]["scenario"] = json!("pending_link"),
            "no wait" => data["worker_bytes"] = json!("+++ exited with 0 +++\n"),
            "retry" => data["observed"][0]["pid"] = json!(13371337),
            "event table" => data["events"] = json!([]),
            "reorder" => {
                data["observed"][0]["pid"] = fixture["observed"][1]["pid"].clone();
                data["observed"][1]["pid"] = fixture["observed"][0]["pid"].clone();
                let exchange = data["worker_bytes"]
                    .as_str()
                    .context("No events")?
                    .replace(&format!(" = {before}\n"), " = @first\n")
                    .replace(&format!(" = {after}\n"), &format!(" = {before}\n"))
                    .replace(" = @first\n", &format!(" = {after}\n"));
                data["worker_bytes"] = json!(exchange);
            }
            "mismatched process" => data["worker"] = json!(1337),
            "repeated receipt" => {
                data["observed"][1]["pid"] = fixture["observed"][0]["pid"].clone()
            }
            _ => anyhow::bail!("Unknown mutation"),
        }
        assert!(
            serde_json::from_value::<Journey>(data).map_or(true, |r| r.verify(&proof).is_err()),
            "{change}"
        );
    }
    let mut short = proof;
    short
        .programs
        .insert("ng-gateway-device-label".to_owned(), 2);
    short.attempts = 3;
    short.completed = 3;
    short.processes = 3;
    let sample: Journey = serde_json::from_value(fixture)?;
    assert!(sample.verify(&short).is_err());
    Ok(())
}
