//! A zero exit is only one prerequisite for comparing cold environments.
use super::{hash, observer, Behavior, Observation, Target, Task, UiManifest, SCHEMA};
use crate::{
    package::xsd::tests::approved_validator,
    verify::{cases::REQUIRED_CONTRACTS, execution::RunContext},
};
use anyhow::{Context, Result as AnyhowResult};
use ng_gateway_ui_artifact::{UiArtifactStore, UiBuildLimits};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs};

#[test]
fn abbreviated_messages_cannot_claim_isolated_task_coverage() -> AnyhowResult<()> {
    let root = crate::workspace_root()?;
    let regressions=concat!(
        "test fake::recomputed_wrapper_cannot_certify_a_different_engineering_inventory ... ok\n",
        "test fake::rewriting_a_receipt_and_its_outer_digest_does_not_hide_an_unowned_delivery ... ok\n",
        "test fake::every_required_upstream_and_original_terminal_has_a_distinct_owner ... ok\n",
    );
    let wire = r#"{"scope":"independent_directional_wire_fixture","rule":"CT007","typescript_rejections":[null]}"#;
    let run = RunContext::install()?;
    let mut accepted = Vec::new();
    for (task, stdout, stderr) in [
        (Task::BenchModbus, "test unknown ... ok\n", ""),
        (Task::BenchOpcua, "test placeholder ... ok\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n", ""),
        (Task::Regressions, regressions, ""),
        (Task::Wire, wire, ""),
        (Task::Compiler, "Verified 0 refusals", "FD005: verified exact libtest, receiver binding, shared reborrows, overloaded deref and unsizing\n"),
        (Task::Config, "Verified 0 Helm deployments", ""),
        (
            Task::Observer,
            "ok 1 - invented\n# fail 0\n# skipped 0\n",
            "",
        ),
        (
            Task::CompilerAudit,
            "RS006 omitted matched 0 actual invocation(s)",
            "",
        ),
        (
            Task::Sdk,
            "",
            "SDK foreign: four packages, three consumers and release documentation verified",
        ),
        (
            Task::Schema,
            "Verified 9 of 9 registered schema cases\nFAILED",
            "",
        ),
    ] {
        let dir=tempfile::tempdir()?;
        let stem=dir.path().join(if task.tests(){"cargo-test"}else{"command"});
        fs::write(stem.with_extension("stdout"),stdout)?;
        fs::write(stem.with_extension("stderr"),stderr)?;
        if task.outcome(&root,dir.path(),&run,Target::host()?,"").is_ok(){
            accepted.push(task);
        }
    }
    anyhow::ensure!(
        accepted.is_empty(),
        "Coverage without a complete original: {accepted:?}"
    );
    Ok(())
}

/// Check the exact named declarations and all terminal fields even when a forged
/// TAP stream has internally consistent counters.
#[test]
fn the_observer_plan_accounts_for_every_identity_and_result() -> AnyhowResult<()> {
    let root = crate::workspace_root()?;
    let script = observer::declarations(&root)?;
    let mut stdout = String::from("TAP version 13\n");
    for (i, name) in script.iter().enumerate() {
        stdout.push_str(&format!(
            "# Subtest: {name}\nok {} - {name}\n  ---\n  duration_ms: 3.4\n  type: 'test'\n  ...\n",
            i + 1
        ));
    }
    let count = script.len();
    stdout.push_str(&format!("1..{count}\n# tests {count}\n# suites 0\n# pass {count}\n# fail 0\n# cancelled 0\n# skipped 0\n# todo 0\n# duration_ms 46.1\n"));
    assert_eq!(observer::capture(&root, &stdout)?, script);
    for change in [
        stdout.replace(&script[1], &script[0]),
        stdout.replace("ok 2 -", "not ok 2 -"),
        stdout.replace("# fail 0", "# fail 1"),
        stdout.replace("# skipped 0", "# skipped 1"),
        stdout.replace("# cancelled 0", "# cancelled 1"),
        stdout.replace(&format!("# pass {count}"), "# pass 0"),
        stdout.trim_end().to_owned(),
        format!("{stdout}ok 999 - unknown\n"),
    ] {
        assert!(observer::capture(&root, &change).is_err());
    }
    Ok(())
}

/// Construct the cold-run expectation from the reviewed delta, never the running registry.
fn contract_terminal() -> String {
    format!("Verified {REQUIRED_CONTRACTS} of {REQUIRED_CONTRACTS} registered contracts cases")
}

#[test]
fn task_facts_are_selected_independently_of_both_cold_runs() -> AnyhowResult<()> {
    let root = crate::workspace_root()?;
    let mut audit = Vec::new();
    for (scenario, count) in [
        ("direct", 2),
        ("clippy", 2),
        ("cap", 1),
        ("direct-force-warn", 1),
        ("clippy-allow", 1),
        ("response", 1),
        ("cargo-warnings", 1),
    ] {
        audit.push(format!(
            "RS006 {scenario} matched {count} actual invocation(s)"
        ));
    }
    let mut swapped = audit.clone();
    swapped.swap(0, 1);
    for lines in [swapped, audit] {
        assert!(
            Task::CompilerAudit
                .review(&root, Target::host()?, "", &Behavior::Facts(lines))
                .is_err(),
            "Counting lines cannot prove either compiler process"
        );
    }
    for (task,mut raw) in [
        (Task::Config,vec!["Verified 5 configuration tests and 3 Compose / 2 Helm deployments".into()]),
        (Task::Schema,vec!["Verified 9 of 9 registered schema cases".into()]),
        (Task::Contracts,vec![contract_terminal()]),
        (Task::Sdk,vec!["SDK 0.6.0 / ABI v4: four packages, three consumers and release documentation verified".into()]),
        (Task::Compiler,vec!["Verified 44 semantic results, two shared source contexts, one feature activation and eight refusals".into()]),
    ]{
        let replay=|lines| task.review(&root,Target::host()?,"",&Behavior::Facts(lines));
        replay(raw.clone()).with_context(||format!("Missing {task:?} facts"))?;
        raw.push("failure after success".to_owned());
        assert!(replay(raw).is_err());
        assert!(replay(Vec::new()).is_err());
    }
    Ok(())
}

/// The workload has one source target and one test inventory across driver builds.
/// A valid transcript from one driver cannot certify the other driver.
#[test]
fn workload_feature_is_part_of_the_retained_executable_identity() -> AnyhowResult<()> {
    let root = crate::workspace_root()?;
    let source = "ng-gateway-bench/src/bin/gateway_workload.rs";
    let names = [
        "tests::generated_worksheets_match_registered_original_members",
        "tests::generation_cannot_replace_or_traverse_an_existing_path",
        "tests::no_input_can_supply_a_role_an_endpoint_or_an_unregistered_size",
    ];
    let mut events = json!({});
    let mut listing = String::new();
    let mut body = String::from("running 3 tests\n");
    for name in names {
        events[hash(name)] = json!("passed");
        listing.push_str(&format!("{name}: test\n"));
        body.push_str(&format!("test {name} ... ok\n"));
    }
    let result = "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s";
    body.push_str(&format!("\n{result}\n"));
    let prefix = 400;
    for (task, feature, other) in [
        (Task::BenchModbus, "modbus", Task::BenchOpcua),
        (Task::BenchOpcua, "opcua", Task::BenchModbus),
    ] {
        let binary = hash(feature);
        let mut suite = json!({
            "tests":3,"passed":3,"failed":0,"ignored":0,
            "start":prefix,"end":prefix+body.len(),"bytes":body.len(),
            "stdout_sha256":hash(&body),"events":events,"result":result,
            "owner":{
                "mode":"executable","unit":source,"artifact_sha256":binary,
                "inventory_sha256":hash(serde_json::to_vec(&events)?),
                "declarations":{
                    "all":{"names":names,"stdout_sha256":hash(&listing)},
                    "ignored":{"names":[],"stdout_sha256":hash("")}
                }
            }
        });
        suite["receipt_sha256"] = json!(hash(serde_json::to_vec(&(0, &suite))?));
        let mut input = json!({"source":"tests","observations":{
            "artifacts":{(source):{"sha256":binary,"features":[feature]}},
            "prefix":prefix,"output_bytes":prefix+body.len(),"compiler_sha256":hash("cargo"),
            "totals":{"suites":1,"passed":3,"failed":0,"ignored":0},"suites":[suite]
        }});
        let review = |role: Task, raw: &Value| {
            role.review(
                &root,
                Target::host()?,
                "",
                &serde_json::from_value(raw.clone())?,
            )
        };
        review(task, &input)?;
        let error = review(other, &input).expect_err("Substituted driver");
        assert!(format!("{error:#}").contains("executable or feature selection"));
        input["observations"]["artifacts"][source]["features"] = json!(["modbus", "opcua"]);
        assert!(review(task, &input).is_err());
    }
    Ok(())
}

#[test]
fn tool_output_is_bound_to_selected_ui_and_executed_validator() -> AnyhowResult<()> {
    let root = crate::workspace_root()?;
    let platform = Target::host()?;
    let temp = tempfile::tempdir()?;
    let dir = temp.path().canonicalize()?;
    let dist = dir.join("dist");
    let store = dir.join("selection");
    fs::create_dir(&dist)?;
    fs::write(dist.join("index.html"), b"index")?;
    fs::write(dist.join("entry.js"), b"main")?;
    let tree = UiArtifactStore::new(store.clone(), UiBuildLimits::default())?
        .publish(&dist)?
        .id;
    for (files, bytes, valid) in [(2, 9, true), (1, 1, false), (1, 9, false), (2, 8, false)] {
        let proof = Behavior::Ui {
            manifest: UiManifest::read(&store, tree)?,
            stdout: format!("UI {tree} verified: {files} files, {bytes} content bytes\n"),
        };
        let result = Task::VerifyUi.review(&root, platform, &tree.to_string(), &proof);
        assert_eq!(result.is_ok(), valid, "{result:?}");
    }
    let selected = hash("native validator");
    for (sha, valid) in [(&selected, true), (&hash("different executable"), false)] {
        let manifest = approved_validator(platform.triple(), &selected);
        let stdout = json!({"binary":SCHEMA,"target":platform.triple(),"sha256":sha});
        let proof = Behavior::Validator {
            manifest: serde_json::from_value(manifest)?,
            stdout: format!("{stdout}\n"),
        };
        let result = Task::Validator.review(&root, platform, &tree.to_string(), &proof);
        assert_eq!(result.is_ok(), valid, "{result:?}");
    }
    temp.close()?;
    Ok(())
}

/// GNU time truncates hundredths. The sequential command lower bound may be
/// nine milliseconds above the printed interval, but never a whole tick.
#[test]
fn the_outer_clock_must_contain_the_sequential_tasks() -> AnyhowResult<()> {
    let check = |elapsed, spans: &[u64]| {
        super::measured_time(
            &json!([1.0, 0.0, elapsed, 123, 0, 1]),
            spans.iter().copied(),
        )
    };
    check(1.0, &[400, 600])?;
    check(1.0, &[400, 609])?;
    check(5060.39, &[4_898_311])?;
    assert!(check(0.001, &[4_898_311]).is_err());
    assert!(check(1.0, &[4_898_311]).is_err());
    assert!(check(1.0, &[400, 610]).is_err());
    assert!(check(0.009, &[1]).is_err());
    assert!(check(2.0, &[u64::MAX, 1]).is_err());
    assert!(check(2.0, &[1, 0]).is_err());
    Ok(())
}

#[test]
fn the_original_contract_output_includes_the_final_line_break() -> AnyhowResult<()> {
    let text = contract_terminal();
    let mut raw = json!({"command":["ng-gateway-xtask","verify","contracts"],
        "process":{"exit_code":0,"term_sent":false,"kill_sent":false,"termination_signal":null,
        "external_signal":null,"cleanup_error":null,"environment_stop":null,"runner_error":null,
        "unretired_group_members_after_leader_exit":[]},
        "stdout":hash(format!("{text}\n")),"stderr":hash(""),"elapsed_ms":100,
        "behavior":{"source":"facts","observations":[text]}});
    let check = |input: &Value| -> AnyhowResult<()> {
        let observation: Observation = serde_json::from_value(input.clone())?;
        let normalized = Task::Contracts.review(
            &crate::workspace_root()?,
            Target::host()?,
            "",
            &observation.behavior,
        )?;
        Task::Contracts.streams(&observation, &normalized)
    };
    check(&raw)?;
    let historical = "Verified 107 of 107 registered contracts cases";
    let mut stale = raw.clone();
    stale["stdout"] = json!(hash(format!("{historical}\n")));
    stale["behavior"]["observations"] = json!([historical]);
    assert!(check(&stale).is_err());
    for wrong in [
        hash(text),
        hash("unrelated"),
        hash("Verified 0 of 0 registered contracts cases\n"),
    ] {
        raw["stdout"] = json!(wrong);
        assert!(check(&raw).is_err());
    }
    Ok(())
}

#[test]
fn two_individually_valid_validators_must_match_across_environments() -> AnyhowResult<()> {
    let root = crate::workspace_root()?;
    let target = Target::LinuxArm;
    let selected = |sha: &str, private: &str| -> AnyhowResult<String> {
        let manifest = approved_validator(target.triple(), sha)
            .to_string()
            .replace("/private/owner", private);
        let output = json!({"binary":SCHEMA,"target":target.triple(),"sha256":sha});
        let proof = Behavior::Validator {
            manifest: serde_json::from_str(&manifest)?,
            stdout: format!("{output}\n"),
        };
        Task::Validator.review(&root, target, &hash("ui"), &proof)
    };
    let binary = hash("same binary");
    let mut left = Task::ALL
        .into_iter()
        .map(|task| (task, hash(format!("{task:?}"))))
        .collect::<BTreeMap<_, _>>();
    left.insert(Task::Validator, selected(&binary, "/private/first")?);
    let mut right = left.clone();
    right.insert(Task::Validator, selected(&binary, "/private/second")?);
    super::compare_tasks(&left, &right)?;
    right.insert(
        Task::Validator,
        selected(&hash("different embedded path"), "/private/second")?,
    );
    assert!(super::compare_tasks(&left, &right)
        .is_err_and(|e| e.to_string().contains("Validator differs")));
    left.remove(&Task::Validator);
    right.remove(&Task::Validator);
    assert!(
        super::compare_tasks(&left, &right).is_err_and(|e| e.to_string().contains("Missing plain"))
    );
    Ok(())
}
