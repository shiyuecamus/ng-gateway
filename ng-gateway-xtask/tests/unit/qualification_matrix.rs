//! Regression matrix for command boundaries, complete coverage and the actual UI compiler output.
use super::{
    architecture, bindings, quality, structure, verify, Coverage, Gate, Scope, SELECTIONS,
};
use crate::{
    build_artifacts::is_sha256,
    verify::{
        abi,
        bindings::Observation,
        cases::{self, CaseState, Suite},
        ci::Job,
        engineering, evidence,
        gateway::Role,
        quality_checks::{self, tests as quality_tests},
        receipts,
        terminal::TerminalState,
    },
    workspace_root,
};
use anyhow::{Context, Result as AnyhowResult};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Debug,
    fs,
    mem::replace,
    path::Path,
};

/// A successful unit variant has one JSON representation in these receipts.
#[test]
fn wire_identifiers_cannot_be_replaced_by_objects_or_numeric_discriminants() -> AnyhowResult<()> {
    fn check<T: DeserializeOwned + Serialize + Debug + Eq>(
        value: T,
        label: &str,
    ) -> AnyhowResult<()> {
        let encoded = json!(label);
        assert_eq!(serde_json::to_value(&value)?, encoded);
        assert_eq!(T::deserialize(&encoded)?, value);
        assert_eq!(serde_json::from_value::<T>(encoded)?, value);
        for bad in [
            json!({(label):null}),
            json!([label]),
            json!(0),
            json!(true),
            Value::Null,
        ] {
            assert!(T::deserialize(&bad).is_err(), "{label} from {bad}");
            assert!(serde_json::from_value::<T>(bad).is_err());
        }
        Ok(())
    }
    check(CaseState::Passed, "PASSED")?;
    check(CaseState::NoPass, "NO_PASS")?;
    check(TerminalState::EnvironmentStop, "ENVIRONMENT_STOP")?;
    check(Gate::Architecture, "architecture")?;
    check(Coverage::Complete, "complete")?;
    check(Scope::Architecture, "architecture")?;
    check(Job::SystemLifecycle, "system-lifecycle")?;
    check(Role::Candidate, "candidate")?;
    Ok(())
}

#[test]
fn a_scenario_must_refer_to_the_selected_libtest_and_owner() -> AnyhowResult<()> {
    let cases = cases::registered(Suite::Contracts);
    let selected = cases
        .iter()
        .map(|case| (case.id.as_str(), case))
        .collect::<BTreeMap<_, _>>();
    let program = Path::new("/original/test");
    let digest = "a".repeat(64);
    let observations = bindings::observations(Gate::Contracts, |name| {
        selected.get(name).map(|case| Observation {
            state: CaseState::Passed,
            artifact: program,
            sha256: &digest,
            case: Some(case),
        })
    })?;
    assert!(observations.missing.is_empty());
    let actual = cases
        .iter()
        .map(|case| {
            let mut row = json!(case);
            row["state"] = json!("PASSED");
            row["artifact"] = json!(program);
            row["artifact_sha256"] = json!(digest);
            row
        })
        .collect::<Vec<_>>();
    let mut report =
        json!({"source_items":observations.items,"cases":actual,"missing_source_scenarios":[]});
    super::claims(Gate::Contracts, &report)?;
    let mut accepted = Vec::new();
    for (field, replacement) in [
        ("owner", json!("other")),
        ("target", json!("other-target")),
        ("name", json!("wrong::name")),
        ("package", json!("other-package")),
        ("artifact", json!("/other/test")),
        ("artifact_sha256", json!("b".repeat(64))),
        ("state", json!("FAILED")),
    ] {
        let source = &mut report["source_items"][0];
        let entry = if field == "owner" {
            &mut source[field]
        } else {
            &mut source["scenarios"][0][field]
        };
        let original = replace(entry, replacement);
        if super::claims(Gate::Contracts, &report).is_ok() {
            accepted.push(field);
        }
        let source = &mut report["source_items"][0];
        if field == "owner" {
            source[field] = original;
        } else {
            source["scenarios"][0][field] = original;
        }
    }
    assert!(accepted.is_empty(), "Unbound claims: {accepted:?}");
    Ok(())
}

/// R016/R017. An internal worker, the wrong gate, a failed step and an unrelated snapshot are distinct failures.
#[test]
fn every_public_result_needs_the_original_invocation_and_its_own_snapshot() -> AnyhowResult<()> {
    let data = result(true);
    let current = identity();
    let gate = Gate::Contracts;
    let verified = data["commands"]
        .as_array()
        .context("No current commands")?
        .iter()
        .find(|row| row["command"] == gate.command())
        .context("No contracts gate")?;
    gate.inspect(verified, &current, &data["release"])?;
    for (args, code, reason) in [
        (
            &[
                "verification-worker",
                "-B",
                "contracts_check",
                "--worker",
                "run",
            ][..],
            0,
            "not the normal CLI",
        ),
        (
            &["cargo", "xtask", "verify", "schema"][..],
            0,
            "not the normal CLI",
        ),
        (
            &["cargo", "xtask", "verify", "contracts"][..],
            1,
            "did not finish successfully",
        ),
    ] {
        let mut row = verified.clone();
        row["command"] = json!(args.join(" "));
        row["exit_code"] = json!(code);
        let error = gate
            .inspect(&row, &current, &data["release"])
            .expect_err("Wrong command or nonzero terminal");
        assert!(error.to_string().contains(reason), "{error}");
        let mut report = data.clone();
        let commands = report["commands"]
            .as_array_mut()
            .context("Missing commands")?;
        *commands
            .iter_mut()
            .find(|v| v["command"] == gate.command())
            .context("Contracts not found")? = row;
        assert!(structure(&report, &current, Scope::Foundation).is_err());
    }
    let config = data["commands"]
        .as_array()
        .context("No commands")?
        .iter()
        .find(|row| row["command"] == Gate::Config.command())
        .context("No config gate")?;
    for field in ["source_sha256", "release_sha256", "verifier_sha256"] {
        let mut row = config.clone();
        row[field] = json!("8".repeat(64));
        let error = Gate::Config
            .inspect(&row, &current, &data["release"])
            .expect_err("Borrowed snapshot");
        assert!(
            error.to_string().contains("same-run source snapshot"),
            "{error}"
        );
    }
    Ok(())
}

fn identity() -> Value {
    json!({"verifier_sha256":"3".repeat(64),"source_sha256":"a".repeat(64),"toolchain":"fixture","source_bindings_sha256":"b".repeat(64),"verification_inputs_sha256":"7".repeat(64),"materialized_sha256":"8".repeat(64)})
}

fn result(complete: bool) -> Value {
    let mut report = identity();
    report["suite"] = json!("foundation");
    report["schema_version"] = json!(super::VERSION);
    report["release"] = json!({"receipt_sha256":"4".repeat(64),"state":"PASSED","exit_code":0,"source_sha256":report["source_sha256"],"cargo_events_sha256":"d".repeat(64)});
    report["commands"]=Value::Array(Gate::ALL.iter().map(|selected|{
        let gate=selected.name();let command=selected.command();
        if !complete{return json!({"command":command,"state":"FAILED","exit_code":1,"coverage":"incomplete"});}
        let rules=if gate=="audit"{json!(bindings::rules())}else{json!([])};
        let invariants=if gate=="system"{json!(bindings::invariants())}else{json!([])};
        json!({"command":command,"state":"PASSED","exit_code":0,"owner":gate,"scope":selected.scope(),"verifier_sha256":"3".repeat(64),"release_sha256":"4".repeat(64),"source_sha256":"a".repeat(64),"coverage":"complete",
            "report_sha256":"c".repeat(64),"claims":{"sources":bindings::claims(*selected).keys().collect::<Vec<_>>(),"rules":rules,"invariants":invariants}})
    }).collect());
    report
}

/// R019/R021/R022. A command label does not prove its report or its performance windows.
#[test]
fn incomplete_commands_and_partial_results_cannot_supply_the_full_suite() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let current = identity();
    let mut partial = result(false);
    structure(&partial, &current, Scope::Foundation)?;
    let mut short = partial.clone();
    short["commands"]
        .as_array_mut()
        .context("No commands")?
        .pop();
    assert!(structure(&short, &current, Scope::Foundation)
        .unwrap_err()
        .to_string()
        .contains("current command result set"));
    let first = &mut partial["commands"][0];
    first["state"] = json!("PASSED");
    first["exit_code"] = json!(0);
    first["coverage"] = json!("complete");
    assert!(structure(&partial, &current, Scope::Foundation)
        .unwrap_err()
        .to_string()
        .contains("verified successful result"));
    assert!(verify(
        &root,
        &json!({"suite":"architecture"}),
        &identity(),
        Scope::Foundation
    )
    .unwrap_err()
    .to_string()
    .contains("Scoped results"));
    let mut report = result(true);
    report["semantic_scopes"] = json!({"state":"PASSED","fixture_qualification_exit":0});
    let failure = verify(&root, &report, &identity(), Scope::Foundation).unwrap_err();
    assert!(
        failure
            .to_string()
            .contains("lacks actual fixed-change outcomes"),
        "{failure}"
    );
    report["commands"]
        .as_array_mut()
        .context("No commands")?
        .truncate(3);
    assert!(verify(&root, &report, &identity(), Scope::Foundation)
        .unwrap_err()
        .to_string()
        .contains("command inventory"));
    Ok(())
}

/// A missing Release launch, an incomplete assembly, and a completed command have different records.
#[test]
fn gate_positions_and_nullable_exits_keep_their_original_roles() -> AnyhowResult<()> {
    let current = identity();
    let check = |report: &Value| structure(report, &current, Scope::Foundation).map(drop);
    let mut success = result(true);
    check(&success)?;
    success["error"] = Value::Null;
    check(&success)?;
    let mut swapped = success.clone();
    swapped["commands"]
        .as_array_mut()
        .context("No gate rows")?
        .swap(0, 1);
    assert!(check(&swapped).is_err(), "A gate changed position");
    for field in ["cleanup_error", "failure", "interruption"] {
        let mut mixed = success.clone();
        mixed[field] = Value::Null;
        assert!(check(&mixed).is_err(), "{field}");
    }
    let mut wrong = success.clone();
    wrong["input_changes"] = json!(["changed executable"]);
    assert!(check(&wrong).is_err());
    let mut absent = success.clone();
    absent["release"] = json!({"state":"UNVERIFIED","source_sha256":current["source_sha256"],
        "cargo_events_sha256":null,"detail":"compiler did not launch"});
    for row in absent["commands"].as_array_mut().context("No gates")? {
        *row = json!({"command":row["command"],"state":"NOT_RUN","coverage":"incomplete","exit_code":null});
    }
    check(&absent)?;
    for exit in [Value::Null, json!(0), json!(1)] {
        let mut fabricated = absent.clone();
        fabricated["release"]["exit_code"] = exit;
        assert!(check(&fabricated).is_err(), "No Release process");
    }
    let mut missing = absent.clone();
    missing["commands"][0]
        .as_object_mut()
        .context("No gate")?
        .remove("exit_code");
    assert!(check(&missing).is_err());
    let mut assembled = absent;
    assembled["release"]["exit_code"] = json!(0);
    assembled["release"]["producer"] = json!({"state":"PASSED","exit_code":0,"termination_signal":null,
        "external_signal":null,"runner_error":null,"cleanup_error":null,"environment_stop":null,
        "term_sent":false,"kill_sent":false,"unretired_group_members_after_leader_exit":[]});
    check(&assembled)?;
    assembled["release"]["producer"]["cleanup_error"] = json!("unreaped");
    assert!(check(&assembled).is_err());
    let mut forged = success.clone();
    forged["release"]["producer"] = assembled["release"]["producer"].clone();
    assert!(
        check(&forged).is_err(),
        "Success retained a contradictory producer"
    );
    for (state, coverage, exit) in [
        ("NOT_RUN", "incomplete", json!(0)),
        ("UNVERIFIED", "incomplete", json!(1)),
        ("PASSED", "incomplete", json!(0)),
        ("FAILED", "incomplete", json!(0)),
        ("PASSED", "complete", Value::Null),
    ] {
        let mut bad = success.clone();
        let call = &mut bad["commands"][0];
        call["state"] = json!(state);
        call["coverage"] = json!(coverage);
        call["exit_code"] = exit;
        assert!(check(&bad).is_err(), "{state} {coverage}");
    }
    Ok(())
}

/// Losing compiler evidence must not replace the actual termination reason with a decoder error.
#[test]
fn an_unverified_compiler_retains_its_diagnostic_without_becoming_a_success() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let mut report = result(true);
    let timeout = "ENVIRONMENT_DECLARED_OPERATION_TIMEOUT";
    let interrupted = "Interrupted by signal 15";
    for (state, message) in [("UNVERIFIED", timeout), ("INTERRUPTED", interrupted)] {
        report["semantic_scopes"] = json!({"state":state,"detail":message});
        let cause =
            verify(&root, &report, &identity(), Scope::Foundation).expect_err("Unavailable HIR");
        assert!(cause.to_string().contains(message), "{cause:#}");
    }
    for bad in [
        json!({"state":"PASSED"}),
        json!({"state":"PASSED","fixture_qualification_exit":null}),
        json!({"state":"PASSED","fixture_qualification_exit":0,"detail":timeout}),
        json!({"state":"UNVERIFIED","fixture_qualification_exit":0}),
    ] {
        report["semantic_scopes"] = bad;
        let cause = verify(&root, &report, &identity(), Scope::Foundation)
            .expect_err("Contradictory HIR result");
        assert!(
            cause
                .to_string()
                .contains("Compiler evidence is incomplete"),
            "{cause:#}"
        );
    }
    Ok(())
}

/// R020. Every strict profile and the declaration and unit test artifacts must be current.
#[test]
fn compiler_profiles_and_embedded_ui_are_independent_obligations() -> AnyhowResult<()> {
    let sha = "b".repeat(64);
    let mut report = result(true);
    report["release"]["tests"] = json!({"suites":2,"passed":3,"failed":0});
    report["release"]["ui_tree"] = json!(sha);
    report["semantic_scopes"] = json!({"state":"PASSED","fixture_qualification_exit":0});
    report["ui_checkout"] = json!({"gitlink":"a".repeat(40),"head":"a".repeat(40),"clean":true});
    report["cargo_profiles"] = json!({"state":"PASSED","profiles":{}});
    for profile in SELECTIONS {
        let label = profile.name();
        report["cargo_profiles"]["profiles"][label] =
            json!({"roots":1,"units":1,"events_sha256":sha});
    }
    for (check, argv) in quality_checks::COMMANDS {
        let name = check.name();
        report["quality_checks"][name] = json!({"state":"PASSED","exit_code":0,"stdout_sha256":sha,
            "stderr_sha256":sha,"terminal_sha256":sha,"command_sha256":quality_checks::signature(argv)?});
    }
    report["quality_checks"]["ui_declarations"]["artifact_sha256"] = json!(sha);
    quality_tests::select_artifact(&mut report)?;
    report["quality_checks"]["ui_unit"]["suites"] = json!(1);
    report["quality_checks"]["ui_unit"]["tests"] = json!(1);
    quality(&report)?;
    let mut incomplete = report.clone();
    incomplete["quality_checks"]["ui_declarations"]
        .as_object_mut()
        .context("No declaration")?
        .remove("artifact_sha256");
    assert!(quality(&incomplete)
        .unwrap_err()
        .to_string()
        .contains("Missing compiled UI declaration"));
    incomplete = report.clone();
    incomplete["semantic_scopes"]["fixture_qualification_exit"] = json!(1);
    assert!(verify(
        &workspace_root()?,
        &incomplete,
        &identity(),
        Scope::Foundation
    )
    .unwrap_err()
    .to_string()
    .contains("Compiler evidence is incomplete"));
    report["quality_checks"]["ui_artifact"]["tree"] = json!("c".repeat(64));
    assert!(quality(&report)
        .unwrap_err()
        .to_string()
        .contains("verified embedded UI tree"));
    report["cargo_profiles"]["profiles"]
        .as_object_mut()
        .context("No profiles")?
        .remove("bench_opcua");
    assert!(quality(&report)
        .unwrap_err()
        .to_string()
        .contains("four strict Clippy"));
    Ok(())
}

/// R025/R027. Coverage must reproduce the exact assignment in all three dimensions.
#[test]
fn each_required_source_rule_and_invariant_has_one_owner() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let actual = bindings::verify(&root)?;
    let assignments = Gate::ALL
        .iter()
        .flat_map(|gate| bindings::claims(*gate).into_keys())
        .collect::<BTreeSet<_>>();
    assert!(is_sha256(&actual.source_bindings_sha256));
    assert_eq!(assignments, bindings::source_ids());
    assert!(Gate::try_from("unassigned").is_err());
    let Err(error) = bindings::observations(Gate::Audit, |_| None) else {
        anyhow::bail!("An unassigned scenario gate was accepted");
    };
    assert!(error.to_string().contains("No source items"));
    let report = result(true);
    structure(&report, &identity(), Scope::Foundation)?;
    for (gate, field) in [
        ("contracts", "sources"),
        ("audit", "rules"),
        ("system", "invariants"),
    ] {
        let idx = Gate::ALL
            .iter()
            .position(|item| item.name() == gate)
            .context("Missing gate")?;
        let mut invalid = report.clone();
        let missing = invalid["commands"][idx]["claims"][field]
            .as_array_mut()
            .context("No claims")?
            .pop()
            .context("No observation")?;
        let error = structure(&invalid, &identity(), Scope::Foundation).unwrap_err();
        assert!(
            error
                .to_string()
                .contains(missing.as_str().context("No label")?),
            "{error}"
        );
    }
    Ok(())
}

/// R028. Each corruption has a specific, independently observable diagnostic.
#[test]
fn strict_audit_rejects_each_incomplete_family_or_pending_review() -> AnyhowResult<()> {
    let counts = json!({"hard":0,"review":0});
    let mut report = json!({"suite":"foundation","scope":"function_review_audit","coverage":"complete",
        "authored_source_sha256":"a".repeat(64),"protocol_boundaries":{"status":"checked","overview":{}},
        "public_paths":{"status":"checked","count":12},"test_layout":{"status":"checked","count":3},
        "source_failures":[],"missing_semantic_scopes":[],"missing_full_coverage_proofs":[],
        "qualified_rule_ids":bindings::rules(),"unqualified_rule_ids":[],"rule_qualification_failures":{},
        "require_reviewed":true,"authored_reviews":[],"findings":[],
        "module_layout":{"coverage":"complete","target_roots":2,"source_files":3,"named_contexts":2,
            "declarations_resolved":2,"findings":[],"deferred":[],"unreached_sources":[]},"family_reports":{}});
    for family in ["AR", "RS", "FD", "CT"] {
        report["family_reports"][family] = json!({"coverage":"complete","authored_rows":counts,"other_producer_rows":counts,
            "rules_inspected":bindings::rules().into_iter().filter(|s|s.starts_with(family)).collect::<Vec<_>>()});
    }
    let use_sites = json!({"receipt_sha256":"1".repeat(64),"target_roots":2,
        "physical_modules":3,"inspected_paths":12,"findings":[]});
    report["compiled_use_sites"] = use_sites.clone();
    report["module_layout"]["compiled_test_use_sites"] = use_sites;
    report["module_layout"]["compiled_test_use_sites"]["receipt_sha256"] = json!("2".repeat(64));
    report["module_layout"]["source_bindings"] = json!({"inference_sha256":"3".repeat(64),
        "receipt_sha256":"4".repeat(64),"resolved":{"lib.rs":[]}});
    report["module_layout"]["test_source_bindings"] = json!({"inference_sha256":"5".repeat(64),
        "receipt_sha256":"6".repeat(64),"resolved":{"lib.rs":[]}});
    let assertion = |start: usize| {
        json!({"file":"tests/native.rs","item":{"start":1,"end":250},
        "callee":{"start":start,"end":start+9},"test_selector":"native_bytes",
        "exact_behavior_terminal_sha256":"3".repeat(64)})
    };
    report["compiled_native_macros"] = json!({"pending":[],"test":{"unresolved":[],
        "behavior_bound_items":1,"confirmed":[assertion(50),assertion(100)]}});
    architecture(&report, true)?;
    let mut strict_ct = report["family_reports"]["CT"]["rules_inspected"].clone();
    strict_ct.as_array_mut().context("CT inventory")?.pop();
    let missing = bindings::rules()
        .into_iter()
        .filter(|s| s != "RS001")
        .collect::<Vec<_>>();
    let mut accepted = Vec::new();
    for (path, replacement, reason) in [
        (
            "/coverage",
            Some(json!("incomplete")),
            "Incomplete command report",
        ),
        ("/module_layout", None, "module layout report"),
        (
            "/module_layout/source_bindings",
            None,
            "compiled source context",
        ),
        (
            "/module_layout/test_source_bindings",
            Some(report["module_layout"]["source_bindings"].clone()),
            "compiled source context",
        ),
        (
            "/compiled_use_sites/findings",
            Some(json!([{"rule":"qualified_type"}])),
            "use-site evidence",
        ),
        (
            "/module_layout/compiled_test_use_sites",
            None,
            "use-site evidence",
        ),
        (
            "/module_layout/compiled_test_use_sites/findings",
            Some(json!([null])),
            "use-site evidence",
        ),
        (
            "/module_layout/compiled_test_use_sites/receipt_sha256",
            Some(json!("1".repeat(64))),
            "use-site evidence",
        ),
        (
            "/compiled_native_macros/pending",
            Some(json!([{"reason":"missing expansion"}])),
            "native macro evidence",
        ),
        (
            "/compiled_native_macros/test",
            None,
            "native macro evidence",
        ),
        (
            "/compiled_native_macros/test/confirmed/1",
            Some(assertion(50)),
            "native macro evidence",
        ),
        (
            "/compiled_native_macros/test/confirmed/1",
            Some(assertion(248)),
            "native macro evidence",
        ),
        (
            "/compiled_native_macros/test/confirmed/1/exact_behavior_terminal_sha256",
            Some(json!("4".repeat(64))),
            "native macro evidence",
        ),
        (
            "/compiled_native_macros/test/behavior_bound_items",
            Some(json!(2)),
            "native macro evidence",
        ),
        (
            "/compiled_native_macros/test/unresolved",
            None,
            "native macro evidence",
        ),
        (
            "/compiled_native_macros/test/unresolved",
            Some(Value::Null),
            "native macro evidence",
        ),
        (
            "/compiled_native_macros/test/unresolved",
            Some(json!([{
                "file":"ng-gateway-core/tests/unit/southward/native_transport_meter.rs",
                "definition":"macros::pin::pin","reason":"generated_vendor_or_unlowered_test_boundary"
            }])),
            "native macro evidence",
        ),
        (
            "/compiled_native_macros/test/confirmed/0/exact_behavior_terminal_sha256",
            Some(Value::Null),
            "native macro evidence",
        ),
        ("/protocol_boundaries", None, "protocol boundary check"),
        ("/public_paths", None, "public_paths check"),
        ("/public_paths/count", Some(json!(0)), "public_paths check"),
        (
            "/test_layout",
            Some(json!({"status":"violation","reason":"wrong target"})),
            "test_layout check",
        ),
        ("/test_layout", None, "test_layout check"),
        (
            "/module_layout/findings",
            Some(json!([{"kind":"parent_requires_mod_rs"}])),
            "module layout report",
        ),
        (
            "/module_layout/deferred",
            Some(json!([{"kind":"include_requires_expansion"}])),
            "module layout report",
        ),
        (
            "/module_layout/unreached_sources",
            Some(json!(["src/unbound.rs"])),
            "module layout report",
        ),
        (
            "/module_layout/coverage",
            Some(json!("authored_cargo_module_graph")),
            "module layout report",
        ),
        (
            "/family_reports/CT",
            None,
            "function_review_audit family reports",
        ),
        (
            "/missing_full_coverage_proofs",
            Some(json!(["complete_cargo_unit_and_cfg_inventory"])),
            "missing checks",
        ),
        ("/qualified_rule_ids", Some(json!(missing)), "RS001"),
        (
            "/rule_qualification_failures",
            Some(json!({"case":"missing"})),
            "missing checks",
        ),
        (
            "/family_reports/CT/other_producer_rows/hard",
            Some(json!(1)),
            "complete CT report",
        ),
        (
            "/family_reports/CT/rules_inspected",
            Some(strict_ct),
            "strict audit CT rules",
        ),
        (
            "/authored_reviews",
            Some(json!([{}])),
            "pending or expired reviews",
        ),
    ] {
        let mut changed = report.clone();
        if let Some(value) = replacement {
            *changed.pointer_mut(path).context("Unknown audit field")? = value;
        } else {
            let (parent, key) = path.rsplit_once('/').context("No field")?;
            changed
                .pointer_mut(parent)
                .and_then(Value::as_object_mut)
                .context("Missing parent")?
                .remove(key)
                .context("No field to remove")?;
        }
        match architecture(&changed, true) {
            Ok(()) => accepted.push(path),
            Err(error) => assert!(error.to_string().contains(reason), "{path}: {error}"),
        }
    }
    assert!(
        accepted.is_empty(),
        "Accepted corrupt audit fields: {accepted:?}"
    );
    Ok(())
}

/// R023. Actual raw test offsets and an unsuccessful terminal survive all later commands.
#[test]
fn failure_still_records_every_command_in_inventory_order() -> AnyhowResult<()> {
    let scratch = tempfile::tempdir()?;
    let work = scratch.path().canonicalize()?;
    let release = work.join("release");
    fs::create_dir(&release)?;
    let prefix = "{\"reason\":\"build-finished\",\"success\":true}\n";
    fs::write(
        release.join("cargo-test.stdout"),
        format!("{prefix}\nrunning 6 tests\ntest one ... ok\ntest two ... ok\ntest broken ... FAILED\ntest doc1 ... ignored\ntest doc2 ... ignored\ntest doc3 ... ignored\n\ntest result: FAILED. 2 passed; 1 failed; 3 ignored; 0 measured; 0 filtered out; finished in 0.00s\n"),
    )?;
    let mut executed = Vec::new();
    let mut report = result(false);
    let log = release.join("cargo-test.stdout");
    let file = release.join("cargo-terminal.json");
    let producer = json!({"state":"FAILED","exit_code":101,"external_signal":null,"termination_signal":null,"term_sent":false,"kill_sent":false,
        "runner_error":null,"cleanup_error":null,"environment_stop":null,"unretired_group_members_after_leader_exit":[],
        "error":"test broken ... FAILED","log":{"sha256":crate::verify::abi::digest(&log)?,"bytes":log.metadata()?.len()}});
    receipts::terminal(&file, &producer)?;
    let identity = json!({"source_sha256":"b".repeat(64),"cargo_events_sha256":"2".repeat(64),"receipt_sha256":"3".repeat(64)});
    receipts::terminal(
        &release.join("workspace-tests.json"),
        &json!({"schema_version":1,"source_sha256":identity["source_sha256"],"cargo_terminal_sha256":abi::digest(&file)?,
        "test_stdout_start_bytes":prefix.len(),"command_exit_code":101,"command_state":"FAILED","build_finished_success":true}),
    )?;
    let read =
        || engineering::workspace_result(&release, &identity, &json!("1".repeat(64)), &Value::Null);
    let (status, original) = read()?;
    assert_eq!(status, TerminalState::Failed);
    let unavailable = || {
        let mut row = Value::Null;
        let error = engineering::assembly_failure(
            &release,
            &identity["source_sha256"],
            anyhow::anyhow!("archive rejected"),
            &mut row,
        );
        (row, error)
    };
    let (partial, error) = unavailable();
    assert_eq!(partial["tests"], original["tests"]);
    assert_eq!(partial["producer"], producer);
    assert_eq!(partial["state"], "FAILED");
    assert_eq!(partial["assembly_failure"]["detail"], "archive rejected");
    assert!(
        error.to_string().contains("broken") && format!("{error:#}").contains("archive rejected")
    );
    assert!(partial.get("receipt_sha256").is_none());
    report["release"] = original;
    fs::write(&log, b"another stream")?;
    let (_, changed) = read()?;
    assert_eq!(changed["producer"], producer);
    assert_eq!(changed["tests"]["state"], "UNVERIFIED");
    let (damaged, _) = unavailable();
    assert_eq!(damaged["tests"]["state"], "UNVERIFIED");
    assert_eq!(damaged["producer"], producer);
    let passed = work.join("compiled");
    fs::create_dir(&passed)?;
    let mut success = producer.clone();
    success["exit_code"] = json!(0);
    success["state"] = json!("PASSED");
    success
        .as_object_mut()
        .context("No command")?
        .remove("error");
    receipts::terminal(&passed.join("cargo-terminal.json"), &success)?;
    let mut partial = Value::Null;
    let reason = engineering::assembly_failure(
        &passed,
        &identity["source_sha256"],
        anyhow::anyhow!("archive rejected"),
        &mut partial,
    );
    assert_eq!(partial["state"], "UNVERIFIED");
    assert_eq!(partial["producer"], success);
    assert!(partial.get("tests").is_none() && partial.get("receipt_sha256").is_none());
    assert_eq!(reason.to_string(), "archive rejected");
    report["commands"] = super::collect(Scope::Foundation, |gate| {
        let name = gate.name();
        let command = gate.command();
        executed.push(name.to_owned());
        Ok(json!({"command":command,"state":"FAILED","coverage":"incomplete","exit_code":1}))
    })?;
    let dir = work.join("foundation");
    fs::create_dir(&dir)?;
    let path = dir.join("current-results.json");
    receipts::terminal(&path, &report)?;
    let observed: Value = evidence::read_json(&path)?;
    assert_eq!(observed, report);
    assert_eq!(executed.first().context("No first command")?, "contracts");
    assert_eq!(executed.len(), Gate::ALL.len());
    assert_eq!(observed["release"]["exit_code"], 101);
    assert_eq!(observed["release"]["producer"], producer);
    assert_eq!(
        observed["release"]["tests"],
        json!({"suites":1,"passed":2,"failed":1,"ignored":3,"failed_cases":["broken"]})
    );
    for (index, gate) in Gate::ALL.iter().enumerate() {
        assert_eq!(observed["commands"][index]["command"], gate.command());
    }
    assert_eq!(fs::read_dir(dir)?.count(), 1);
    Ok(())
}

/// R026. Keep enough diagnostic context for the reviewer without serializing raw source code.
#[test]
fn diagnostics_separate_default_and_test_contexts() {
    let mut site = json!({"file":"example.rs","line":9,"column":3,"rule_id":"RS001","rule":"qualified_type",
        "expected_name":"Thing","raw":"not part of the summary"});
    let mut report = json!({"compiled_use_sites":{"findings":[site]}});
    site["line"] = json!(30);
    report["module_layout"]["compiled_test_use_sites"]["findings"] = json!([site]);
    let summary = super::unresolved(&report);
    let details = &summary["rust_use_sites"];
    assert_eq!(details["default"]["count"], 1);
    assert_eq!(details["default"]["locations"][0]["line"], 9);
    assert_eq!(details["test"]["locations"][0]["line"], 30);
    assert!(details["default"]["locations"][0].get("raw").is_none());
}
