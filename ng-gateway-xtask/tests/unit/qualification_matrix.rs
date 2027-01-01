//! Regression matrix for command boundaries, complete coverage and the actual UI compiler output.
use super::{
    architecture::review, bindings, quality, structure, verify, verify_worktree, Coverage, Gate,
    Scope, SELECTIONS,
};
use crate::{
    build_artifacts::is_sha256,
    verify::{
        abi,
        bindings::Observation,
        cases::{self, CaseState, Suite},
        ci::Job,
        command::GateReceipt,
        config, engineering,
        evidence::{self, ObservedInput},
        gateway::{coverage::tests::fixed_observations, Role},
        quality_checks::{self, tests as quality_tests},
        receipts,
        release::inputs::{Inputs, Origin},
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

#[test]
fn local_engineering_cannot_be_promoted_by_removing_one_origin_marker() -> AnyhowResult<()> {
    let root = workspace_root()?.canonicalize()?;
    let mut local = result(true);
    local["suite"] = json!(Scope::Engineering);
    local["qualification"] = json!(false);
    local["worktree_only"] = json!({"deleted":["removed.rs"]});
    local["release"]["worktree_only"] = json!({"deleted":["removed.rs"],"qualification":false});
    for key in ["worktree_only", "qualification", "release"] {
        let mut partial = local.clone();
        partial
            .as_object_mut()
            .context("Missing report")?
            .remove(key);
        assert!(verify(&root, &partial, &partial, Scope::Engineering)
            .is_err_and(|error| error.to_string().contains("cannot qualify")));
    }
    let mut input = Inputs {
        origin: Origin::Registered,
        identity: local.clone(),
        hashes: Value::Null,
        external: Value::Null,
    };
    assert!(verify_worktree(&root, &local, &input)
        .is_err_and(|e| e.to_string().contains("local source authority")));
    input.origin = Origin::Worktree {
        removed: vec!["other.rs".into()],
    };
    assert!(verify_worktree(&root, &local, &input)
        .is_err_and(|e| e.to_string().contains("Unbound local source")));
    Ok(())
}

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
    let mut report = json!({"suite":"foundation","scope":"current_wire_contracts","selected_profile":"release","passed":cases.len(),"source_items":observations.items,"cases":actual,"missing_source_scenarios":[]});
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
    for (path, replacement) in [
        ("/suite", json!("delivery")),
        ("/scope", json!("current_boot_schema")),
        ("/selected_profile", json!("debug")),
        ("/passed", json!(0)),
        ("/missing_source_scenarios", json!(["unexecuted"])),
        ("/cases/0/source", json!("another.rs")),
        ("/cases/0/artifact_sha256", Value::Null),
        ("/source_items/0/scenarios/0/state", json!("MISSING")),
        ("/source_items/0/scenarios/0/state", json!("INTERRUPTED")),
        ("/source_items/0/scenarios/0/state", json!("NO_PASS")),
        ("/source_items/0/scenarios/0/state", Value::Null),
    ] {
        let mut altered = report.clone();
        *altered
            .pointer_mut(path)
            .context("missing mutation field")? = replacement;
        if super::claims(Gate::Contracts, &altered).is_ok() {
            accepted.push(path);
        }
    }
    for field in ["id", "state", "name", "artifact", "artifact_sha256"] {
        let mut altered = report.clone();
        altered["cases"][0]
            .as_object_mut()
            .context("case")?
            .remove(field);
        if super::claims(Gate::Contracts, &altered).is_ok() {
            accepted.push(field);
        }
    }
    for path in ["/source_items/0", "/cases/0"] {
        let mut altered = report.clone();
        altered.pointer_mut(path).context("missing row")?["wrong_role"] = Value::Null;
        if super::claims(Gate::Contracts, &altered).is_ok() {
            accepted.push(path);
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
    let inspect = |selected: Gate, row: &Value| -> AnyhowResult<()> {
        let mut candidate = data.clone();
        let position = Scope::Foundation
            .gates()
            .iter()
            .position(|gate| *gate == selected)
            .context("Unregistered gate")?;
        candidate["commands"][position] = row.clone();
        structure(&candidate, &current, Scope::Foundation).map(drop)
    };
    inspect(gate, verified)?;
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
        let error = inspect(gate, &row).expect_err("Wrong command or nonzero terminal");
        assert!(error.to_string().contains(reason), "{error}");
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
        let error = inspect(Gate::Config, &row).expect_err("Borrowed snapshot");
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
    report["schema_version"] = json!(Scope::Foundation.version());
    report["release"] = json!({"receipt_sha256":"4".repeat(64),"state":"PASSED","exit_code":0,"source_sha256":report["source_sha256"],"cargo_events_sha256":"d".repeat(64)});
    report["commands"]=Value::Array(Gate::ALL.iter().map(|selected|{
        let gate=selected.name();let command=selected.command();
        if !complete{return json!({"command":command,"state":"FAILED","exit_code":1,"coverage":"incomplete"});}
        let rules=if gate=="audit"{json!(bindings::RULES)}else{json!([])};
        let invariants=if gate=="system"{json!(bindings::invariants())}else{json!([])};
        let mut row = json!({"command":command,"state":"PASSED","exit_code":0,"owner":gate,"scope":selected.scope(),"verifier_sha256":"3".repeat(64),"release_sha256":"4".repeat(64),"source_sha256":"a".repeat(64),"coverage":"complete",
            "report_sha256":"c".repeat(64),"claims":{"sources":bindings::claims(*selected).keys().collect::<Vec<_>>(),"rules":rules,"invariants":invariants}});
        if matches!(selected,Gate::Architecture | Gate::Audit) {
            for name in ["FD004","FD005","RS007"] {
                row["rule_reviews"][name] = json!({"selected_inspection":true,"cases_qualified":true,
                    "authored_rows":{"hard":0,"review":0},"other_producer_rows":{"hard":0,"review":0},
                    "verified_native_sites":if name=="RS007"{2}else{0}});
            }
        }
        row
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
    for substitution in [
        json!([
            "cargo xtask verify architecture --format json",
            "PASSED",
            "complete",
            0,
            null
        ]),
        json!({"command": Gate::Architecture.command(), "state":{"PASSED":null},"coverage":"complete","exit_code":0}),
        json!({"command": Gate::Architecture.command(), "state":0,"coverage":"complete","exit_code":0}),
    ] {
        let mut malformed = success.clone();
        malformed["commands"][0] = substitution;
        assert!(check(&malformed).is_err());
    }
    let mut pending = success.clone();
    pending["commands"][0]["rule_reviews"]["FD004"]["authored_rows"]["review"] = json!(1);
    check(&pending)?;
    pending["commands"][1]["rule_reviews"]["FD004"]["authored_rows"]["review"] = json!(1);
    assert!(check(&pending).is_err());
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
    let mut unassigned = result(true);
    unassigned["commands"][0]["command"] = json!("unassigned");
    assert!(structure(&unassigned, &identity(), Scope::Foundation).is_err());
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

/// Independent fixture for the two different architecture decisions.
fn architecture_sample() -> Value {
    let counts = json!({"hard":0,"review":0});
    let mut report = json!({"suite":"foundation","scope":"function_review_audit","coverage":"complete",
        "authored_source_sha256":"a".repeat(64),
        "selection_scope":"authored_and_selected_producer_diagnostic_rows",
        "semantic_identity":{"compiler_run_sha256":"3".repeat(64),"semantic_executable_sha256":"b".repeat(64),"source_manifest_sha256":"c".repeat(64)},
        "required_family_reports":["AR","RS","FD","CT"],"rules_inspected":bindings::RULES,
        "protocol_boundaries":{"status":"checked","overview":{
            "kernels":["ng-proto-cjt188","ng-proto-dlt645","ng-proto-iec104","ng-proto-iec61850","ng-proto-mc","ng-proto-s7"],
            "extracted_drivers":["ng-driver-cjt188","ng-driver-dlt645","ng-driver-iec104","ng-driver-iec61850","ng-driver-mc","ng-driver-s7"],
            "engineering_adapters":["engineering"],"generation_tools":["generator"]}},
        "public_paths":{"status":"checked","count":12},"test_layout":{"status":"checked","count":3},
        "source_failures":[],"missing_semantic_scopes":[],"missing_full_coverage_proofs":[],
        "qualified_rule_ids":bindings::RULES,"unqualified_rule_ids":[],"rule_qualification_failures":{},
        "require_reviewed":true,"authored_reviews":[],"findings":[],
        "module_layout":{"coverage":"complete","target_roots":2,"source_files":3,"named_contexts":2,
            "declarations_resolved":2,"findings":[],"deferred":[],"unreached_sources":[]},"family_reports":{}});
    for family in ["AR", "RS", "FD", "CT"] {
        let inspected = bindings::RULES
            .iter()
            .copied()
            .filter(|s| s.starts_with(family))
            .collect::<Vec<_>>();
        let mut rows = json!({});
        for rule in &inspected {
            rows[rule] = json!({"selected_inspection":true, "authored_rows":counts,
                "other_producer_rows":counts, "verified_native_sites":0});
        }
        report["family_reports"][family] = json!({"coverage":"complete","authored_rows":counts,"other_producer_rows":counts,
            "verified_native_sites":0,"rules":rows,"rules_inspected":inspected});
    }
    let use_sites = json!({"receipt_sha256":"1".repeat(64),"target_roots":2,
        "physical_modules":3,"inspected_paths":12,"findings":[]});
    report["compiled_use_sites"] = use_sites.clone();
    report["module_layout"]["compiled_test_use_sites"] = use_sites;
    report["module_layout"]["compiled_test_use_sites"]["receipt_sha256"] = json!("2".repeat(64));
    report["module_layout"]["source_bindings"] = json!({"inference_sha256":"3".repeat(64),
        "receipt_sha256":"4".repeat(64),"resolved":{"lib.rs":[{"root":"lib.rs","kind":"module","symbol":"","span":null}]}});
    report["module_layout"]["test_source_bindings"] = json!({"inference_sha256":"5".repeat(64),
        "receipt_sha256":"6".repeat(64),"resolved":{"lib.rs":[{"root":"lib.rs","kind":"module","symbol":"","span":null}]}});
    let assertion = |start: usize| {
        json!({"file":"tests/native.rs","item":{"start":1,"end":250},
        "callee":{"start":start,"end":start+9},"test_selector":"native_bytes",
        "exact_behavior_terminal_sha256":"3".repeat(64)})
    };
    report["compiled_native_macros"] = json!({"scope":"selected_default_production_native_macro",
        "receipt_sha256":"8".repeat(64),"pending":[],"test":{"scope":"selected_test_cfg_native_macro_coordinates",
        "evidence_sha256":"9".repeat(64),"cargo_source_sha256":"a".repeat(64),"unresolved":[],
        "behavior_bound_items":1,"confirmed":[assertion(50),assertion(100)]}});
    report
}

#[test]
fn a_review_is_legal_only_for_the_normal_architecture_gate() -> AnyhowResult<()> {
    let mut normal = architecture_sample();
    normal["scope"] = json!("first_party_architecture");
    normal["schema_version"] = json!(1);
    normal["files_scanned"] = json!(1);
    normal["required_coverage"] = json!([]);
    normal["vendor_sources_pending"] = json!(0);
    normal["findings"] =
        json!([{"rule_id":"FD004","severity":"review","file":"sample.rs","reason":"Needs review"}]);
    let family = &mut normal["family_reports"]["FD"];
    family["authored_rows"]["review"] = json!(1);
    family["rules"]["FD004"]["authored_rows"]["review"] = json!(1);
    assert!(review(&normal, Gate::Architecture)?.is_empty());
    assert!(review(&normal, Gate::Audit).is_err());
    assert!(review(&normal, Gate::System).is_err());
    let mut strict = normal.clone();
    strict["scope"] = json!("function_review_audit");
    assert!(review(&strict, Gate::Audit).is_err());

    // Ordinary inspections can omit optional CT rules. Strict family qualification cannot.
    normal["rules_inspected"]
        .as_array_mut()
        .context("rules")?
        .retain(|id| id != "CT001");
    let contracts = &mut normal["family_reports"]["CT"];
    contracts["rules_inspected"]
        .as_array_mut()
        .context("contracts")?
        .retain(|id| id != "CT001");
    contracts["rules"]["CT001"]["selected_inspection"] = json!(false);
    review(&normal, Gate::Architecture)?;
    for path in [
        "/qualified_rule_ids",
        "/rules_inspected",
        "/family_reports/CT/rules_inspected",
    ] {
        normal
            .pointer_mut(path)
            .and_then(Value::as_array_mut)
            .context("Missing rule list")?
            .reverse();
    }
    review(&normal, Gate::Architecture)?;
    // Neither a missing mandatory rule nor an extra inspection can be
    // legitimized by editing the aggregate and its family in lockstep.
    for id in ["CT004", "CT005"] {
        let mut omitted = normal.clone();
        for path in ["/rules_inspected", "/family_reports/CT/rules_inspected"] {
            omitted
                .pointer_mut(path)
                .and_then(Value::as_array_mut)
                .context("Missing inspected rules")?
                .retain(|s| s != id);
        }
        omitted["family_reports"]["CT"]["rules"][id]["selected_inspection"] = json!(false);
        assert!(review(&omitted, Gate::Architecture).is_err());
    }
    for id in ["CT002", "CT999"] {
        let mut extended = normal.clone();
        for path in ["/rules_inspected", "/family_reports/CT/rules_inspected"] {
            extended
                .pointer_mut(path)
                .and_then(Value::as_array_mut)
                .context("Missing inspected rules")?
                .push(json!(id));
        }
        assert!(review(&extended, Gate::Architecture).is_err());
    }
    let mut accepted = Vec::new();
    for (path, change) in [
        ("/findings/0", json!(["FD004", "review"])),
        ("/findings/0/severity", json!("hard")),
        ("/findings/0/severity", json!({"review":null})),
        ("/findings/0/rule_id", json!("XX001")),
        ("/family_reports/FD/rules/FD004", json!({})),
        (
            "/family_reports/FD/rules/FD004/selected_inspection",
            json!(false),
        ),
        ("/family_reports/FD/authored_rows/review", json!(0)),
        (
            "/family_reports/FD/rules/FD004/other_producer_rows/hard",
            json!(1),
        ),
        ("/family_reports/CT/rules_inspected/0", json!("AR001")),
        ("/protocol_boundaries/overview", json!({})),
        ("/public_paths", json!(["checked", 12])),
        (
            "/family_reports/FD/rules/FD004",
            json!([true,{"hard":0,"review":1},{"hard":0,"review":0},0]),
        ),
        (
            "/family_reports/FD/rules/FD004/other_producer_rows",
            json!([0, 0]),
        ),
        ("/family_reports/FD/authored_rows", json!([0, 1])),
        ("/module_layout/source_bindings/resolved/lib.rs", json!([])),
        (
            "/semantic_identity/compiler_run_sha256",
            json!("5".repeat(64)),
        ),
        (
            "/compiled_native_macros/test/scope",
            json!("selected_default_production_native_macro"),
        ),
    ] {
        let mut bad = normal.clone();
        *bad.pointer_mut(path)
            .context("Missing normal fixture member")? = change;
        if review(&bad, Gate::Architecture).is_ok() {
            accepted.push(path);
        }
    }
    assert!(
        accepted.is_empty(),
        "Admitted architecture substitutions: {accepted:?}"
    );
    Ok(())
}

/// R028. Each corruption has a specific, independently observable diagnostic.
#[test]
fn strict_audit_rejects_each_incomplete_family_or_pending_review() -> AnyhowResult<()> {
    let report = architecture_sample();
    let assertion = |start: usize| {
        let mut row = report["compiled_native_macros"]["test"]["confirmed"][0].clone();
        row["callee"] = json!({"start":start,"end":start+9});
        row
    };
    assert_eq!(review(&report, Gate::Audit)?, bindings::RULES);
    let mut strict_ct = report["family_reports"]["CT"]["rules_inspected"].clone();
    strict_ct.as_array_mut().context("CT inventory")?.pop();
    let missing = bindings::RULES
        .iter()
        .copied()
        .filter(|s| *s != "RS001")
        .collect::<Vec<_>>();
    let mut accepted = Vec::new();
    for (path, replacement, reason) in [
        (
            "/compiled_native_macros/test/confirmed/0",
            Some(
                json!(["tests/native.rs",{"start":1,"end":250},{"start":50,"end":59},"native_bytes","3".repeat(64)]),
            ),
            "native macro evidence",
        ),
        (
            "/compiled_native_macros/test/confirmed/0/item",
            Some(json!([1, 250])),
            "native macro evidence",
        ),
        (
            "/compiled_native_macros/test/confirmed/0/callee",
            Some(json!([50, 59])),
            "native macro evidence",
        ),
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
        match review(&changed, Gate::Audit) {
            Ok(_) => accepted.push(path),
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

/// A successful-looking historical projection must not overrule the candidate windows.
#[test]
fn candidate_claims_need_their_real_windows() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let policy: Value = evidence::read_json(
        &root.join("ng-gateway-xtask/verification/performance/workloads.json"),
    )?;
    let mut report = result(true);
    let mut limited = Vec::new();
    for entry in policy["fixed_dirty_baseline_limits"]["coordinates"]
        .as_array()
        .context("No approved coordinates")?
    {
        let mut row = entry.clone();
        row["scope"] = json!("fixed_dirty");
        row["baseline_status"] = json!("limited");
        row["complete"] = json!(true);
        row["thermally_matched_pairs"] = entry["original_valid_pairs"].clone();
        row["original_pair_subset"]["valid_pairs"] = entry["original_valid_pairs"].clone();
        row["confirmed_throughput_ratio"] = Value::Null;
        row["throughput_ratio"] = Value::Null;
        row["successful_candidate_rounds"] = json!(99);
        row["candidate_rounds"] = json!([]);
        row["candidate_medians"] = json!({"unrelated":1});
        limited.push(row);
    }
    let gate = report["commands"]
        .as_array_mut()
        .context("No gates")?
        .last_mut()
        .context("Missing performance gate")?;
    assert_eq!(gate["command"], Gate::Performance.command());
    gate["dirty"] = json!({"scales":limited});
    gate["host_measurements"] = json!({"dirty":{"observations":[]}});
    let inventory = structure(&report, &identity(), Scope::Foundation)?;
    assert!(
        super::limits(&root, &inventory).is_err(),
        "Disjoint empty windows and invented counts were accepted"
    );
    Ok(())
}

/// The limits check runs only on Foundation. Rebuilding the outer commitment
/// must not legitimize a forged measurement, missing null or replacement role.
#[test]
fn foundation_replays_the_authorized_windows_after_resealing() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let mut data = result(true);
    let position = Scope::Foundation
        .gates()
        .iter()
        .position(|gate| *gate == Gate::Performance)
        .context("No Performance gate")?;
    data["commands"][position]["host_measurements"] = json!({"dirty":fixed_observations(&root)?});
    assert_eq!(data["schema_version"], 4);
    assert_eq!(Scope::Architecture.version(), 3);
    assert_eq!(Scope::Engineering.version(), 3);
    let mut old = data.clone();
    old["schema_version"] = json!(3);
    assert!(structure(&old, &identity(), Scope::Foundation).is_err());
    let check = |candidate: &Value| -> AnyhowResult<()> {
        let work = tempfile::tempdir()?;
        let base = work.path().canonicalize()?;
        let mut envelope = candidate.clone();
        for (index, &gate) in Scope::Foundation.gates().iter().enumerate() {
            let directory = base.join(gate.name());
            fs::create_dir(&directory)?;
            let row = &mut envelope["commands"][index];
            let path = directory.join("report.json");
            receipts::terminal(
                &path,
                &json!({"gate":gate,"measurement":row.get("host_measurements")}),
            )?;
            row["report_sha256"] = json!(abi::digest(&path)?);
            receipts::terminal(&directory.join("gate.json"), row)?;
            let (raw, observed) = ObservedInput::json(&path, gate.report_limit())?;
            assert_eq!(raw["gate"], json!(gate));
            let original = GateReceipt::capture(&base, gate, row, &observed)?;
            envelope["gate_originals"][gate.name()] = serde_json::to_value(original)?;
        }
        let path = base.join("current-results.json");
        receipts::terminal(&path, &envelope)?;
        let observed: Value = evidence::read_json(&path)?;
        let inventory = structure(&observed, &identity(), Scope::Foundation)?;
        GateReceipt::verify(&observed, &inventory)?;
        work.close()?;
        super::limits(&root, &inventory).context("Foundation limits")
    };
    check(&data)?;
    let mut paired_admissions = Vec::new();
    for side in ["baseline", "candidate"] {
        for (path, change) in [
            ("/actor/exit_code", json!(9)),
            ("/ingress/failed", json!(7)),
            ("/ingress/accepted", json!(0)),
            ("/resources/end/monotonic_ns", json!("1")),
            ("/configured_points", json!(50)),
            ("/source_sha256", json!("f".repeat(64))),
            ("/replacement_count", json!(1000)),
            ("/exit_code", json!(1)),
        ] {
            let mut changed = data.clone();
            let sample = &mut changed["commands"][position]["host_measurements"]["dirty"]
                ["observations"][2]["pairs"][0]["results"][side];
            *sample
                .pointer_mut(path)
                .context("Missing paired measurement")? = change;
            match check(&changed) {
                Ok(()) => paired_admissions.push((side, path)),
                Err(error) => assert_eq!(
                    error.to_string(),
                    "Foundation limits",
                    "{side} {path}: {error:#}"
                ),
            }
        }
    }
    assert!(
        paired_admissions.is_empty(),
        "Uncorroborated paired dirty windows: {paired_admissions:?}"
    );
    let mut accepted = Vec::new();
    for (field, replacement) in [
        ("execution", None),
        ("execution/terminal_sha256", None),
        ("dirty_sha256", None),
        ("resources/end/monotonic_ns", Some(json!("1"))),
        ("ingress/failed", Some(json!(7))),
        ("ingress/coverage_dispositions", Some(json!(1))),
    ] {
        let mut changed = data.clone();
        let rows = &mut changed["commands"][position]["host_measurements"]["dirty"]["observations"];
        let pointer = format!("/candidate_rounds/0/results/candidate/{field}");
        let previous = rows[3]
            .pointer(&pointer)
            .context("Missing prior coordinate")?
            .clone();
        *rows[5]
            .pointer_mut(&pointer)
            .context("Missing later coordinate")? = replacement.unwrap_or(previous);
        match check(&changed) {
            Ok(()) => accepted.push(field),
            Err(error) => assert_eq!(error.to_string(), "Foundation limits", "{field}: {error:#}"),
        }
    }
    assert!(
        accepted.is_empty(),
        "Accepted repeated or incomplete candidate windows: {accepted:?}"
    );
    let mut duplicate = data.clone();
    duplicate["commands"][position]["dirty"] = json!({"scales":[]});
    assert!(check(&duplicate).is_err_and(|e| e.to_string() == "Foundation limits"));
    for (field, value) in [
        ("suite", Some(json!("collection"))),
        (
            "observations/3/successful_candidate_rounds",
            Some(json!(99)),
        ),
        ("observations/3/candidate_medians", Some(json!({"other":1}))),
        (
            "observations/3/candidate_medians/ending_threads",
            Some(json!(5)),
        ),
        ("observations/3/original_valid_pairs", Some(json!(5))),
        ("observations/3/original_failure", Some(json!("ok"))),
        (
            "observations/3/original_pair_subset/throughput_ratio",
            Some(Value::Null),
        ),
        ("observations/6/original_pair_subset/throughput_ratio", None),
        ("observations/3/confirmed_throughput_ratio", None),
        ("observations/3/throughput_ratio", None),
        ("observations/3/throughput_ratio", Some(json!(1.0))),
        ("observations/5/candidate_rounds/1/round", Some(json!(1))),
        (
            "observations/5/candidate_rounds/1/order",
            Some(json!(["baseline"])),
        ),
        (
            "observations/5/candidate_rounds/1/results/candidate/window_ns",
            Some(json!(0)),
        ),
        (
            "observations/5/candidate_rounds/1/results/candidate/exit_code",
            None,
        ),
        (
            "observations/5/candidate_rounds/1/results/candidate/state",
            Some(json!("FAILED")),
        ),
        (
            "observations/5/candidate_rounds/1/results/candidate/resources/start/thermal_state",
            Some(json!("hot")),
        ),
        (
            "observations/5/candidate_rounds/1/results/candidate/confirmed_dirty_points",
            Some(json!(1000)),
        ),
        (
            "observations/5/candidate_rounds/1/results/candidate/ingress/accepted",
            None,
        ),
        (
            "observations/5/candidate_rounds/1/results/candidate/source_sha256",
            Some(json!("f".repeat(64))),
        ),
        (
            "observations/5/candidate_rounds/1/results/candidate/actor/termination_signal",
            Some(json!(9)),
        ),
        (
            "observations/5/candidate_rounds/1/results/candidate/execution/end_ns",
            Some(json!(1)),
        ),
        ("observations/6/candidate_rounds", Some(json!([]))),
        ("observations/4/baseline_variant", Some(json!("baseline"))),
    ] {
        let mut bad = data.clone();
        let dirty = &mut bad["commands"][position]["host_measurements"]["dirty"];
        if let Some(changed) = value {
            *dirty
                .pointer_mut(&format!("/{field}"))
                .context("Missing reference field")? = changed;
        } else {
            let (parent, key) = field.rsplit_once('/').context("Missing parent")?;
            dirty
                .pointer_mut(&format!("/{parent}"))
                .and_then(Value::as_object_mut)
                .and_then(|map| map.remove(key))
                .context("Missing required field")?;
        }
        let error = check(&bad).expect_err(field);
        assert_eq!(error.to_string(), "Foundation limits", "{field}: {error:#}");
    }
    Ok(())
}

#[test]
fn configuration_receipt_checks_exclusive_executable_role_and_exact_deployed_members(
) -> AnyhowResult<()> {
    let path = Path::new("/original/config");
    let digest = "a".repeat(64);
    let original = bindings::observations(Gate::Config, |_| {
        Some(Observation {
            state: CaseState::Passed,
            artifact: path,
            sha256: &digest,
            case: None,
        })
    })?;
    let report = json!({"suite":"foundation","scope":"deployed_configuration","coverage":"complete","remaining":[],
        "tests":config::TESTS,"executables_sha256":{"/original/config":digest,"/original/server":"c".repeat(64)},"test_executable":path,
        "source_items":original.items,"missing_source_scenarios":[]});
    super::claims(Gate::Config, &report)?;
    let mut accepted = Vec::new();
    let mut positional = report.clone();
    let scenario = &report["source_items"][0]["scenarios"][0];
    positional["source_items"][0]["scenarios"][0] =
        json!([scenario["scenario"], "PASSED", path, digest]);
    if super::claims(Gate::Config, &positional).is_ok() {
        accepted.push("positional_scenario");
    }
    for role in ["package", "target", "name"] {
        let mut altered = report.clone();
        altered["source_items"][0]["scenarios"][0][role] = Value::Null;
        if super::claims(Gate::Config, &altered).is_ok() {
            accepted.push(role);
        }
    }
    let mut duplicate = report.clone();
    duplicate["tests"]
        .as_array_mut()
        .context("tests")?
        .push(report["tests"][0].clone());
    if super::claims(Gate::Config, &duplicate).is_ok() {
        accepted.push("duplicate");
    }
    let mut repeat = report.clone();
    repeat["source_items"][0] = report["source_items"][1].clone();
    assert!(super::claims(Gate::Config, &repeat).is_err());
    let missing = bindings::observations(Gate::Config, |_| None)?;
    assert!(!missing.missing.is_empty());
    let absent = json!(missing.items);
    assert_eq!(absent[0]["scenarios"][0]["state"], "MISSING");
    assert!(absent[0]["scenarios"][0].get("artifact").is_none());
    let mut unexecuted = report.clone();
    unexecuted["source_items"] = absent;
    assert!(super::claims(Gate::Config, &unexecuted).is_err());
    assert!(
        accepted.is_empty(),
        "unverified configuration claims {accepted:?}"
    );
    Ok(())
}

#[test]
fn same_size_invariant_swap_and_wrong_performance_version_do_not_certify() -> AnyhowResult<()> {
    let tests = cases::registered(Suite::Foundation);
    let path = Path::new("/original/system");
    let digest = "b".repeat(64);
    let original = bindings::observations(Gate::System, |test| {
        tests.iter().find(|c| c.id == test).map(|case| Observation {
            state: CaseState::Passed,
            artifact: path,
            sha256: &digest,
            case: Some(case),
        })
    })?;
    let outcomes = tests
        .iter()
        .map(|case| {
            let mut row = json!(case);
            row["state"] = json!("PASSED");
            row["artifact"] = json!(path);
            row["artifact_sha256"] = json!(digest);
            row
        })
        .collect::<Vec<_>>();
    let mut report = json!({"suite":"foundation","scope":"current_registered_baseline_cases","selected_profile":"release",
        "source_items":original.items,"cases":outcomes,"passed":tests.len(),"missing_source_scenarios":[]});
    super::claims(Gate::System, &report)?;
    let mut accepted = Vec::new();
    let first = tests
        .iter()
        .position(|c| c.id == "batch-rejection")
        .context("batch")?;
    let second = tests
        .iter()
        .position(|c| c.id == "retired-delivery-ack")
        .context("receipt")?;
    assert_eq!(report["cases"][first]["invariant"], "INV01");
    assert_eq!(report["cases"][second]["invariant"], "INV02");
    report["cases"][first]["invariant"] = json!("INV02");
    report["cases"][second]["invariant"] = json!("INV01");
    if super::claims(Gate::System, &report).is_ok() {
        accepted.push("swapped");
    }
    let inputs = bindings::observations(Gate::Performance, |_| None)?;
    let perf = json!({"schema_version":4,"suite":"gateway","domain":"foundation","profile":"release","scope":"paired_dynamic_host","source_items":inputs.items});
    super::claims(Gate::Performance, &perf)?;
    for (role, wrong) in [
        (
            "positional_site",
            json!([".github/workflows/check-build.yml", "workflow"]),
        ),
        (
            "wrapped_unit",
            json!({"path":".github/workflows/check-build.yml","anchor":{"workflow":null}}),
        ),
    ] {
        let mut altered = perf.clone();
        let target = altered["source_items"]
            .as_array_mut()
            .context("sources")?
            .iter_mut()
            .find(|source| source["id"] == "T59")
            .context("workflow")?;
        target["caller"] = wrong;
        if super::claims(Gate::Performance, &altered).is_ok() {
            accepted.push(role);
        }
    }
    for (key, bad) in [
        ("schema_version", json!(3)),
        ("domain", json!("lifecycle")),
        ("suite", json!("foundation")),
        ("profile", json!("debug")),
    ] {
        let mut altered = perf.clone();
        altered[key] = bad;
        if super::claims(Gate::Performance, &altered).is_ok() {
            accepted.push(key);
        }
    }
    assert!(
        accepted.is_empty(),
        "altered receipt certified {accepted:?}"
    );
    Ok(())
}
