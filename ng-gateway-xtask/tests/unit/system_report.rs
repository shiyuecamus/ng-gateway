//! A clean job has no previous result path and no fictitious aggregate process.
use super::{compilation, publication};
use crate::{
    architecture::workspace::Workspace,
    verify::{
        cases::{self, Suite},
        receipts,
        release::source_hash,
        system::Completion,
    },
    workspace_root,
};
use anyhow::{Context, Result as AnyhowResult};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, fs, os::unix::fs::symlink};

#[test]
fn first_system_publication_is_private_and_does_not_follow_parent_links() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let base = root.join("ng-gateway-xtask/verification");
    fs::create_dir_all(&base)?;
    let file = publication(&root, "collection-system")?;
    receipts::terminal(&file, &json!({"state":"FAILED"}))?;
    let retry = publication(&root, "collection-system")?;
    assert_eq!(file, retry);
    receipts::terminal(&retry, &json!({"state":"PASSED"}))?;
    assert_eq!(
        fs::read_to_string(file.with_file_name("previous-results.json"))?,
        r#"{"state":"FAILED"}"#
    );
    assert!(publication(&root, "../../foreign").is_err());
    let retired = file.with_file_name("previous-results.json");
    fs::remove_file(&retired)?;
    symlink(&file, &retired)?;
    assert!(publication(&root, "collection-system").is_err());
    fs::remove_file(&retired)?;
    fs::create_dir(&retired)?;
    assert!(publication(&root, "collection-system").is_err());
    let foreign = root.join("foreign");
    fs::create_dir(&foreign)?;
    symlink(&foreign, base.join("results/browser"))?;
    assert!(publication(&root, "browser").is_err());
    fs::rename(base.join("results"), base.join("saved"))?;
    symlink(&foreign, base.join("results"))?;
    assert!(publication(&root, "delivery-system").is_err());
    assert_eq!(foreign.read_dir()?.count(), 0);
    Ok(())
}

#[test]
fn system_aggregate_replays_its_actual_compiler_and_source_facts() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let workspace = Workspace::load(&root)?;
    let suite = Suite::Lifecycle;
    let hash = "a".repeat(64);
    let mut programs = json!({});
    let mut products = json!({});
    let mut observed = json!({});
    let mut packages = BTreeSet::new();
    let mut selectors = BTreeSet::new();
    for case in cases::registered(suite) {
        let unit = format!("{}/{}", case.package, case.target);
        let program = format!("/target/release/deps/{}-{}", case.target, case.package);
        let sha = hex::encode(Sha256::digest(unit.as_bytes()));
        packages.insert(case.package);
        let member = workspace
            .members()
            .find(|m| m.name == case.package)
            .context("Missing test package")?;
        let target = member
            .targets
            .iter()
            .find(|target| {
                target.test
                    && if case.target == "lib" {
                        !target
                            .kind
                            .iter()
                            .any(|k| matches!(k.as_str(), "test" | "bin" | "example" | "bench"))
                    } else {
                        target.name == case.target
                    }
            })
            .context("Missing declared test")?;
        let selector = if case.target == "lib" {
            "--lib".to_owned()
        } else {
            format!("--{} {}", target.kind[0], case.target)
        };
        selectors.insert(selector);
        let features = member
            .features
            .contains_key("default")
            .then_some("default")
            .into_iter()
            .collect::<Vec<_>>();
        programs[&unit] = json!({"program":program,"sha256":sha,"kind":target.kind,"name":target.name,
            "features":features,"source":target.src_path.strip_prefix(&root)?,"manifest":member.manifest_path.strip_prefix(&root)?});
        products[&program] = json!(sha);
        let stem = format!("/run/case-{}", case.id);
        let process = json!({"argv":[program, case.name, "--exact","--test-threads=1"],
            "cwd":"/run","at_utc":"2026-12-17T00:00:00Z",
            "monotonic_ns":{"start":100,"end":1000000100},"elapsed_seconds":1.0,
            "state":"PASSED","exit_code":0,"termination_signal":null,"external_signal":null,
            "environment_stop":null,"runner_error":null,"cleanup_error":null,
            "unretired_group_members_after_leader_exit":[],"term_sent":false,"kill_sent":false,
            "free_bytes_at_start":null,"minimum_free_bytes":null,
            "log":{"path":format!("{stem}.stdout"),"sha256":hash,"bytes":400},
            "stderr":{"path":format!("{stem}.stderr"),"sha256":hash,"bytes":0}});
        observed[&case.id] = json!({"artifact":program,"artifact_sha256":sha,"id":case.id,
            "package":case.package,"target":case.target,"name":case.name,"source":case.source,
            "state":"PASSED","process":process});
    }
    let mut argv =
        "cargo test --locked --release -j 2 --no-run --message-format=json-render-diagnostics"
            .to_owned();
    for package in packages {
        argv.push_str(&format!(" -p {package}"));
    }
    for selector in selectors {
        argv.push(' ');
        argv.push_str(&selector);
    }
    let argv = argv.split_whitespace().collect::<Vec<_>>();
    let inputs_sha256 = json!({"Cargo.lock":hash});
    let inputs = json!({"toolchain":"compiler","source_sha256":source_hash(&inputs_sha256)?,
        "verification_inputs_sha256":"1".repeat(64),"source_bindings_sha256":"2".repeat(64)});
    let external = json!({"ui_tree":hash,"ui_store":"/ui",
        "modbus_peer":{"path":"/tools/modbus","sha256":hash}});
    let terminal = json!({"program":"/toolchain/cargo","cwd":"/root","target":"/products","cargo_build_dir":"/target",
        "state":"PASSED","argv":argv,"runner_error":null,"cleanup_error":null,"environment_stop":null,
        "exit_code":0,"external_signal":null,"termination_signal":null,"term_sent":false,"kill_sent":false,
        "monotonic_ns":{"start":100,"end":1000000100},"elapsed_seconds":1.0,
        "unretired_group_members_after_leader_exit":[],
        "log":{"path":"/build/cargo-artifacts.stdout","sha256":hash,"bytes":4096},
        "stderr":{"path":"/build/cargo-artifacts.stderr","sha256":hash,"bytes":0}});
    let mut build = inputs.clone();
    build["cargo_events_sha256"] = json!(hash);
    build["cargo_lock_sha256"] = json!(hash);
    build["profile"] = json!("release");
    build["feature_selection"] = json!("default");
    build["artifact_target"] = json!("/products");
    build["external_inputs"] = external;
    let mut receipt = build.clone();
    for (k, value) in [
        ("root", json!("/root")),
        ("target", json!("/target")),
        ("command", json!(argv)),
        ("source_scope", json!("workspace_rust_and_cargo")),
        ("suite", json!("foundation")),
        ("schema_version", json!(1)),
        ("system_suite", json!("lifecycle")),
        ("inputs_sha256", inputs_sha256),
        ("executables_sha256", products),
        ("native_images_sha256", json!({})),
        ("system_programs", programs),
    ] {
        receipt[k] = value;
    }
    let fingerprint = |row: &Value| -> AnyhowResult<Value> {
        Ok(json!(hex::encode(Sha256::digest(serde_json::to_vec(row)?))))
    };
    build["scope"] = json!("gate_release_build");
    build["receipt_sha256"] = fingerprint(&receipt)?;
    let mut positive = json!({"build":build,"compiler_receipt":receipt,"cargo_lock_sha256":hash,"cargo_events_sha256":hash,"compilation":terminal,
        "toolchain":"compiler","selected_profile":"release","feature_selection":"default","suite":"lifecycle","source_scope":"workspace_rust_and_cargo",
        "component_cases":observed,"ui_tree":hash,"modbus_peer_sha256":hash});
    let n = observed.as_object().context("Missing observations")?.len();
    positive["passed"] = json!(n);
    positive["component_passed"] = json!(n);
    positive["failed_cases"] = json!({});
    positive["missing_source_scenarios"] = json!([]);
    positive["state"] = json!("PASSED");
    positive["schema_version"] = json!(3);
    positive["coverage"] = json!("complete");
    positive["remaining"] = json!([]);
    positive["build_id"] = json!(hash);
    let check = |row: &Value| -> AnyhowResult<()> {
        Completion::verify(row)?;
        compilation(&root, suite, row, &inputs)
    };
    check(&positive)?;
    let mut substituted = positive.clone();
    for owner in ["build", "compiler_receipt"] {
        substituted[owner]["external_inputs"]["validator"] =
            json!({"path":"/foreign/tool","sha256":hash});
    }
    substituted["build"]["receipt_sha256"] = fingerprint(&substituted["compiler_receipt"])?;
    assert!(
        check(&substituted).is_err(),
        "Stale external program accepted after resealing"
    );
    let mut serial = positive.clone();
    serial["compilation"]["argv"][5] = json!("1");
    serial["compiler_receipt"]["command"][5] = json!("1");
    serial["build"]["receipt_sha256"] = fingerprint(&serial["compiler_receipt"])?;
    check(&serial)?;
    for value in [Value::Null, json!(""), json!("stale")] {
        let mut outer = positive.clone();
        outer["error"] = value.clone();
        assert!(check(&outer).is_err(), "Successful aggregate with error");
        let mut inner = positive.clone();
        inner["compilation"]["error"] = value;
        assert!(check(&inner).is_err(), "Successful compiler with error");
    }
    for (path, value) in [
        ("/process/argv/1", json!("other")),
        ("/process/cleanup_error", json!("unreaped")),
        ("/source", json!("wrong.rs")),
        ("/artifact_sha256", json!("f".repeat(64))),
        ("/state", json!("SKIPPED")),
    ] {
        let mut bad = positive.clone();
        let case = bad["component_cases"]
            .as_object_mut()
            .and_then(|o| o.values_mut().next())
            .context("Missing case")?;
        *case.pointer_mut(path).context("Bad fixture pointer")? = value;
        assert!(check(&bad).is_err(), "{path}");
    }
    for (field, replacement) in [
        ("schema_version", json!(1)),
        ("schema_version", json!(2)),
        ("state", json!("UNVERIFIED")),
        ("remaining", Value::Null),
        ("remaining", json!(["not run"])),
        ("coverage", json!("incomplete")),
        ("component_passed", json!(0)),
        ("failed_cases", json!({"case":"FAILED"})),
        ("missing_source_scenarios", json!(["missing"])),
        ("build_id", json!("not a fingerprint")),
        ("external_signal", json!(15)),
        ("diagnostic", json!("failure")),
    ] {
        let mut bad = positive.clone();
        bad[field] = replacement;
        assert!(check(&bad).is_err(), "{field}");
    }
    let mut unregistered = positive.clone();
    unregistered["component_cases"]["unknown_owner"] =
        json!({"artifact":"/foreign","artifact_sha256":hash});
    assert!(
        check(&unregistered).is_err(),
        "Additional system observation"
    );
    let mut unbound = positive.clone();
    unbound["compiler_receipt"]["native_images_sha256"] = json!({"wrong-module": hash});
    unbound["build"]["receipt_sha256"] = fingerprint(&unbound["compiler_receipt"])?;
    assert!(check(&unbound).is_err(), "Unregistered system product");
    let mut swapped = positive.clone();
    let original = swapped["component_cases"]
        .as_object_mut()
        .context("No system rows")?
        .values_mut()
        .next()
        .context("No selected case")?;
    original["target"] = json!("unselected");
    assert!(
        check(&swapped).is_err(),
        "Wrong equal-count system selector"
    );
    assert!(compilation(&root, Suite::Delivery, &positive, &inputs).is_err());
    for (field, value) in [
        ("/compilation/kill_sent", json!(true)),
        ("/compilation/elapsed_seconds", json!(0.01)),
        (
            "/compilation/stderr/path",
            json!("/other/cargo-artifacts.stderr"),
        ),
        ("/compilation/monotonic_ns/end", json!(100)),
        ("/compilation/state", json!("FAILED")),
        ("/compilation/termination_signal", json!(15)),
        ("/compilation/argv/6", json!("--no-fail-fast")),
        ("/compilation/argv/9", json!("absent-package")),
        ("/compilation/argv/10", json!("--no-default-features")),
        ("/compilation/log/sha256", json!("f".repeat(64))),
        ("/build/receipt_sha256", json!("f".repeat(64))),
        ("/build/source_sha256", json!("2".repeat(64))),
        ("/build/verification_inputs_sha256", json!("2".repeat(64))),
        ("/build/source_bindings_sha256", json!("3".repeat(64))),
        ("/ui_tree", json!("b".repeat(64))),
        ("/modbus_peer_sha256", json!("c".repeat(64))),
    ] {
        let mut bad = positive.clone();
        *bad.pointer_mut(field).context("Missing test coordinate")? = value;
        assert!(check(&bad).is_err(), "{field}");
    }
    for position in [9, 10, argv.len()] {
        let mut bad = positive.clone();
        let command = bad["compilation"]["argv"]
            .as_array_mut()
            .context("No command")?;
        if position == argv.len() {
            command.push(json!("--features=unregistered"));
        } else {
            command[position] = json!("wrong");
        }
        bad["compiler_receipt"]["command"] = bad["compilation"]["argv"].clone();
        bad["build"]["receipt_sha256"] = fingerprint(&bad["compiler_receipt"])?;
        assert!(check(&bad).is_err_and(|e| e.to_string().contains("full system Cargo invocation")));
    }
    let mut altered = positive.clone();
    altered["compiler_receipt"]["system_programs"]
        .as_object_mut()
        .context("No units")?
        .values_mut()
        .next()
        .context("Missing unit")?["features"] = json!(["unavailable-feature"]);
    altered["build"]["receipt_sha256"] = fingerprint(&altered["compiler_receipt"])?;
    assert!(check(&altered).is_err());
    positive["compilation"]
        .as_object_mut()
        .context("No process")?
        .remove("runner_error");
    assert!(check(&positive).is_err());
    Ok(())
}
