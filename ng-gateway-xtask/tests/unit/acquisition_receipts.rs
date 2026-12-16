//! The discovery output, the compiled program and each ignored invocation have different owners.
use super::{CompiledUnit, Inventory, REQUIRED};
use anyhow::{Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;

fn terminal(command: Value, stem: &str, text: &str) -> Value {
    json!({
        "argv":command,"state":"PASSED","cwd":"/repo/ng-gateway-southward/iec104",
        "exit_code":0,"termination_signal":null,"external_signal":null,"environment_stop":null,
        "runner_error":null,"cleanup_error":null,"term_sent":false,"kill_sent":false,
        "unretired_group_members_after_leader_exit":[],
        "at_utc":"2026-01-01T00:00:00Z","elapsed_seconds":1.0,"monotonic_ns":{"start":1,"end":1000000001},
        "free_bytes_at_start":null,"minimum_free_bytes":null,
        "log":{"path":format!("/logs/{stem}.stdout"),"bytes":text.len(),"sha256":hex::encode(Sha256::digest(text.as_bytes()))},
        "stderr":{"path":format!("/logs/{stem}.stderr"),"bytes":0,"sha256":hex::encode(Sha256::digest([]))}
    })
}

#[test]
fn independent_acquisition_cannot_replace_the_discovery_or_run_another_program() -> AnyhowResult<()>
{
    let owner = REQUIRED
        .iter()
        .find(|item| item.driver == "iec104")
        .context("IEC104 registration")?;
    let program = "/repo/target/release/deps/reference_peer-d54298e1c674ab08";
    let hash = "d".repeat(64);
    let unit = CompiledUnit::deserialize(&json!({
        "name":"reference_peer","source":"ng-gateway-southward/iec104/tests/reference_peer.rs",
        "manifest":"ng-gateway-southward/iec104/Cargo.toml","kind":["test"],"features":[],
        "program":program,"sha256":hash
    }))?;
    let mut names = Vec::new();
    let mut tests = json!({});
    for (idx, &(name, _)) in owner.tests.iter().enumerate() {
        names.push(name);
        let process = terminal(
            json!([program, name, "--exact", "--ignored", "--test-threads=1"]),
            &format!("live-{idx}"),
            &format!("test {name} ... ok\n"),
        );
        tests[name] = json!({"stdout_sha256":process["log"]["sha256"],"terminal":process,
            "peer_sha256":"1".repeat(64),"runtime":[]});
    }
    names.sort();
    let first = names[0];
    let listed = names
        .iter()
        .map(|name| format!("{name}: test\n"))
        .collect::<String>();
    let command = terminal(
        json!([program, "--list", "--ignored", "--format", "terse"]),
        "inventory",
        &listed,
    );
    let original = json!({"test_sha256":hash,"listing":command,"names":names,"tests":tests});
    let review =
        |value: &Value| Inventory::deserialize(value)?.verify(owner, Path::new("/repo"), &unit);
    review(&original)?;
    for (path, replaced) in [
        ("/test_sha256".into(), json!("a".repeat(64))),
        ("/names/0".into(), json!(names[1])),
        (
            "/listing/argv/0".into(),
            json!("/other/reference_peer-d54298e1c674ab08"),
        ),
        ("/listing/log/bytes".into(), json!(0)),
        (
            format!("/tests/{first}/terminal/argv/0"),
            json!("/other/foreign"),
        ),
        (format!("/tests/{first}/terminal/argv/1"), json!(names[1])),
        (
            format!("/tests/{first}/terminal/cwd"),
            json!("/repo/ng-gateway-southward/iec61850"),
        ),
        (format!("/tests/{first}/terminal/state"), json!("FAILED")),
        (format!("/tests/{first}/terminal/exit_code"), json!(1)),
        (
            format!("/tests/{first}/terminal/external_signal"),
            json!(15),
        ),
    ] {
        let mut changed = original.clone();
        *changed.pointer_mut(&path).context("Missing mutation")? = replaced;
        assert!(review(&changed).is_err(), "{path}");
    }
    let mut duplicated = original.clone();
    duplicated["tests"][first] = original["tests"][names[1]].clone();
    assert!(review(&duplicated).is_err());
    Ok(())
}
