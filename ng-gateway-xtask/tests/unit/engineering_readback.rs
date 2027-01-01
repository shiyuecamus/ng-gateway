//! Recompute the outer digest after independent changes to the portable engineering record.
use super::{
    fingerprint, inspect,
    tests::bind_process,
    upstream::{Original, Producer},
    Job, RunIdentity,
};
use crate::{
    architecture::{
        authored::{coverage, native_macro_test::capture, native_review},
        source_bindings::tests::resolved_sites,
        workspace::Workspace,
    },
    package::native::Target,
    verify::{
        abi::public_abi,
        benchmarks,
        bindings::{self, Gate},
        cases::{self, Suite},
        evidence::read_json,
        gateway::workbook::tests as workbook_tests,
        profiles,
        qualification::{self, Scope},
        quality_checks::{self, tests as quality_tests},
        retired::tests::consumer_records,
        ui_assertions,
    },
    workspace_root,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, path::Path};

fn original_output(current: &Value, name: &str, file: &Path) -> AnyhowResult<Original> {
    let run = RunIdentity::hosted(current)?;
    let export = format!("{name}-terminal");
    let seal = format!(
        "{}/{}/{name}/{}",
        run.run,
        run.attempt,
        super::digest(file)?
    );
    Original::read(
        &BTreeMap::from([(export.as_str(), seal.as_str())]),
        run,
        Producer::Job(Job::try_from(name)?),
    )
}

fn observation(declaration: Value, units: &mut Value, counter: &mut usize) -> AnyhowResult<Value> {
    let package = declaration["package"].as_str().context("Test package")?;
    let target = declaration["target"].as_str().context("Test target")?;
    let key = format!("{package}/{target}");
    let artifact = fingerprint(&json!([package, target]))?;
    units[&key] = json!(artifact);
    *counter += 1;
    Ok(
        json!({"state":"PASSED","declaration":declaration,"artifact_sha256":artifact,"terminal_sha256":format!("{counter:064x}")}),
    )
}

fn batch(index: usize, mut owner: Value) -> AnyhowResult<Value> {
    let events = json!({(hex::encode(Sha256::digest(b"observed"))):"passed",(hex::encode(Sha256::digest(b"registered_ignore"))):"ignored"});
    if owner["mode"] == "executable" {
        owner["inventory_sha256"] = json!(fingerprint(&events)?);
        owner["declarations"] = json!({
            "all":{"names":["observed","registered_ignore"],"stdout_sha256":hex::encode(Sha256::digest(b"observed: test\nregistered_ignore: test\n"))},
            "ignored":{"names":["registered_ignore"],"stdout_sha256":hex::encode(Sha256::digest(b"registered_ignore: test\n"))}
        });
    }
    let start = index * 256 + 16;
    let mut entry = json!({"tests":2,"passed":1,"failed":0,"ignored":1,"start":start,"end":start+178,"bytes":178,
        "stdout_sha256":fingerprint(&json!(["stream",index]))?,"owner":owner,"events":events,
        "result":"test result: ok. 1 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s"});
    entry["receipt_sha256"] = json!(fingerprint(&json!([index, entry]))?);
    Ok(entry)
}

fn sample(root: &Path) -> AnyhowResult<(Value, Value)> {
    let target = Target::host()?.triple();
    let compiler = format!("pinned compiler\nhost: {target}");
    let sha = "c".repeat(64);
    let head = "1".repeat(40);
    let link = "2".repeat(40);
    let expected = json!({"verifier_sha256":sha,"workspace_head":head,"source_sha256":"4".repeat(64),"source_bindings_sha256":"5".repeat(64),
        "verification_inputs_sha256":"6".repeat(64),"materialized_sha256":"7".repeat(64),"toolchain":compiler,
        "ui_checkout":{"clean":true,"gitlink":link,"head":link,"source_sha256":"8".repeat(64)}});
    let identity = json!({"verifier_source":"engineering","run":"8","attempt":"1","verifier_sha256":sha,"head":head,"gitlink":link,"rustc":compiler,"engineering":expected,
        "cargo_lock":"b".repeat(64),"checkout":{"host":{"head":head,"source_sha256":expected["materialized_sha256"]},"ui":{"head":link,"source_sha256":expected["ui_checkout"]["source_sha256"]}}});
    let mut report = expected.clone();
    report["suite"] = json!("engineering");
    report["schema_version"] = json!(Scope::Engineering.version());
    let mut units = json!({});
    let mut count = 0usize;
    let mut commands = Vec::new();
    let (libraries, consumers) = consumer_records(&sha);
    let sdk_hash = hex::encode(Sha256::digest(b"ng_gateway_sdk"));
    for (gate, suite) in [
        (Gate::Architecture, None),
        (Gate::Audit, None),
        (Gate::Contracts, Some(Suite::Contracts)),
        (Gate::Config, None),
        (Gate::Schema, Some(Suite::Schema)),
        (Gate::System, Some(Suite::Foundation)),
    ] {
        let mut row = json!({"command":gate.command(),"state":"PASSED","exit_code":0,"owner":gate.name(),"scope":gate.scope(),"source_sha256":expected["source_sha256"],"release_sha256":"9".repeat(64),"verifier_sha256":sha,"coverage":"complete",
            "report_sha256":fingerprint(&json!(gate.command()))?,"claims":{"sources":bindings::claims(gate.owner()).keys().collect::<Vec<_>>(),
            "rules":if gate==Gate::Audit {json!(bindings::RULES)}else{json!([])},
            "invariants":if gate==Gate::System{json!(bindings::invariants())}else{json!([])}}});
        if matches!(gate, Gate::Architecture | Gate::Audit) {
            for id in ["FD004", "FD005", "RS007"] {
                row["rule_reviews"][id] = json!({"selected_inspection":true,"cases_qualified":true,
                    "authored_rows":{"hard":0,"review":0},"other_producer_rows":{"hard":0,"review":0},
                    "verified_native_sites":if id=="RS007"{7}else{0}});
            }
        }
        if let Some(suite) = suite {
            let mut observations = Vec::new();
            for case in cases::registered(suite) {
                observations.push(observation(json!(case), &mut units, &mut count)?);
            }
            row["cases"] = json!({"passed":observations.len(),"registered":observations.len(),"observations":observations});
        }
        if gate == Gate::System {
            row["native_abi_layout"] =
                public_abi::reviewed_receipt(root, &sha, vec![sdk_hash.clone(), sdk_hash.clone()])?;
            row["retired_paths"] = consumers.clone();
        }
        if matches!(gate, Gate::Architecture | Gate::Audit) {
            row["measurement_layout"] = json!({"inference_sha256":"6".repeat(64),
                "receipt_sha256":"8".repeat(64), "macro_sites":1});
        }
        if gate == Gate::Architecture {
            let sites = resolved_sites(root)?;
            row["source_bindings"] = json!({
                "default":{"receipt_sha256":"a".repeat(64),"inference_sha256":sha,"resolved":sites},
                "tests":{"receipt_sha256":"b".repeat(64),"inference_sha256":"d".repeat(64),"resolved":sites}
            });
        } else if gate == Gate::Audit {
            row["source_bindings"] = json!({"default":"a".repeat(64),"tests":"b".repeat(64)});
        }
        commands.push(row);
    }
    for row in &commands {
        let projection = fingerprint(row)?;
        let owner = row["owner"].as_str().context("Gate owner")?;
        report["gate_originals"][owner] = json!({"report_bytes":256,
            "commitment":fingerprint(&json!([owner,256,row["report_sha256"],projection]))?});
    }
    report["commands"] = json!(commands);
    for (group, registry) in [
        ("native", native_review::declarations(root)?),
        ("rule", coverage::declarations(root)?),
    ] {
        let mut entries = Vec::new();
        for case in registry {
            entries.push(observation(json!(case), &mut units, &mut count)?);
        }
        let scope = if group == "native" {
            &mut report["native_tests"]
        } else {
            &mut report["native_tests"]["rule_qualification"]
        };
        *scope = json!({"passed":entries.len(),"registered":entries.len(),"pending":[],"observations":entries});
    }
    let selection = capture::select(root)?;
    report["native_tests"]["test_macros"] = json!({"state":"PASSED","evidence_sha256":sha,
        "macro_calls":selection.calls,"files":selection.inputs.len(),"behavior_cases":selection.required.len(),
        "source_queries":selection.inputs,"behavior":selection.required,"request_sha256":sha,"output_sha256":sha,"cargo_events_sha256":sha});
    let workspace = Workspace::load(root)?;
    let mut compiled = json!({});
    let mut batches = Vec::new();
    for package in workspace.members().filter(|p| p.name != "ng-gateway-bench") {
        for target in &package.targets {
            if target.test {
                let path = target
                    .src_path
                    .strip_prefix(root)?
                    .to_str()
                    .context("Bad root")?;
                let role = if matches!(
                    target.kind[0].as_str(),
                    "test" | "bin" | "example" | "bench"
                ) {
                    target.name.as_str()
                } else {
                    "lib"
                };
                let hash = fingerprint(&json!([package.name, role]))?;
                compiled[path] = json!({"name":target.name,"kind":target.kind,"package":package.name,"artifact_sha256":hash,"features":package.features.keys().collect::<Vec<_>>()});
                if !path.starts_with("third-party/") {
                    units[format!("{}/{role}", package.name)] = json!(hash);
                }
                batches.push(batch(
                    batches.len(),
                    json!({"mode":"executable","unit":path,"artifact_sha256":hash}),
                )?);
            }
            if target.doctest {
                batches.push(batch(
                    batches.len(),
                    json!({"mode":"doctest","target":target.name.replace('-',"_")}),
                )?);
            }
        }
    }
    report["release"] = json!({"receipt_sha256":"9".repeat(64),"exit_code":0,"state":"PASSED","source_sha256":expected["source_sha256"],"cargo_events_sha256":sha,
        "tests":{"suites":batches.len(),"passed":batches.len(),"failed":0,"ignored":batches.len()},"ui_tree":sha,"units":units,
        "compiled":{"terminal_sha256":sha,"workspace_tests_sha256":sha,"cargo_events_sha256":sha,"test_stdout_start_bytes":16,
            "stdout_bytes":batches.len()*256+16,"stdout_sha256":sha,"stderr_sha256":sha,
            "units_sha256":fingerprint(&compiled)?,"units":compiled,"suites":batches}});
    let release = &mut report["release"];
    release["compiled"]["consumer_libraries"] = libraries;
    release["compiled"]["workspace_tests_sha256"] = json!(fingerprint(&json!({
         "schema_version":1,"source_sha256":release["source_sha256"],"cargo_terminal_sha256":sha,
         "build_finished_success":true, "test_stdout_start_bytes":16,"command_state":"PASSED","command_exit_code":0
    }))?);
    report["semantic_scopes"] = json!({"state":"PASSED","exit_code":0,"fixture_qualification_exit":0,"inference_sha256":sha,"cargo_events_sha256":sha,
        "measurement_layout":{"state":"PASSED","exit_code":0,"rustflags":"--cfg ng_measurement",
            "files":1,"macro_sites":1,"inference_sha256":"6".repeat(64),"receipt_sha256":"8".repeat(64)},
        "test_layout":{"state":"PASSED","exit_code":0,"inference_sha256":"d".repeat(64)}});
    report["cargo_profiles"] = json!({"state":"PASSED","profiles":{}});
    let selected = report["release"]["units"]
        .as_object()
        .context("No Release units")?
        .len();
    report["release"]["compiler_audit"] = json!({"compiler":"rustc","events_sha256":sha,
        "matched":selected,"fresh_without_current_invocation":0,"matches_sha256":"4".repeat(64),"lint_registry_sha256":"7".repeat(64)});
    for selection in profiles::SELECTIONS {
        let label = selection.name();
        let command = selection.command();
        let mut contexts = json!({});
        let mut count = 0usize;
        let mut roots = 0usize;
        for package in workspace.first_party() {
            let selected = match label {
                "workspace_default" => true,
                "workspace_all_features" => package.name != "ng-gateway-bench",
                "bench_modbus" | "bench_opcua" => package.name == "ng-gateway-bench",
                _ => anyhow::bail!("Unregistered compiler profile"),
            };
            if !selected {
                continue;
            }
            for target in &package.targets {
                let features = match label {
                    "bench_modbus" => vec!["modbus"],
                    "bench_opcua" => vec!["opcua"],
                    "workspace_default" => package
                        .features
                        .contains_key("default")
                        .then_some("default")
                        .into_iter()
                        .collect(),
                    _ => package.features.keys().map(String::as_str).collect(),
                };
                roots += 1;
                let plain = !target
                    .kind
                    .iter()
                    .any(|s| matches!(s.as_str(), "test" | "bench"));
                for test in [false, true] {
                    if (test && !target.test && !target.kind.iter().any(|k| k == "bench"))
                        || (!test && !plain)
                    {
                        continue;
                    }
                    let path = format!("debug/deps/fixture-{count}.d");
                    let host = target.kind.iter().any(|s| s == "custom-build");
                    contexts[path] = json!({"source":target.src_path.strip_prefix(root)?,
                        "package":package.name,"name":target.name,"kind":target.kind,"test":test,"features":features,
                        "manifest":package.manifest_path.strip_prefix(root)?,"domain":if host{"host"}else{"target"},"fresh":false,"dep_info_sha256":sha});
                    count += 1;
                    if !test
                        && (target.kind.iter().any(|s| s == "proc-macro")
                            || matches!(
                                package.name.as_str(),
                                "ng-gateway-ui-artifact" | "ng-gateway-ui-manifest"
                            ))
                    {
                        let mut linked =
                            contexts[format!("debug/deps/fixture-{}.d", count - 1)].clone();
                        linked["domain"] = json!("host");
                        contexts[format!("debug/deps/fixture-{count}.d")] = linked;
                        count += 1;
                    }
                }
            }
        }
        let event = fingerprint(&json!(["clippy", label]))?;
        report["cargo_profiles"]["profiles"][label] = json!({"roots":roots,"units":count,"events_sha256":event,
            "contexts":contexts,"command_sha256":fingerprint(&json!(command))?});
        if label == "workspace_all_features" {
            report["cargo_profiles"]["compiler_audit"] = json!({"compiler":"clippy-driver","events_sha256":event,
                "matched":count,"fresh_without_current_invocation":0,"matches_sha256":"6".repeat(64),"lint_registry_sha256":"7".repeat(64)});
        }
    }
    report["cargo_profiles"]["iec_assets"] = json!({"release/deps/ng_proto_iec61850-0123456789abcdef.d":{"count":38,"depfile_sha256":sha}});
    let recorded = json!({"release_sha256":report["release"]["receipt_sha256"],"profiles":report["cargo_profiles"]["profiles"],"iec_assets":report["cargo_profiles"]["iec_assets"]});
    report["cargo_profiles"]["original_sha256"] = json!(fingerprint(&recorded)?);
    for (check, argv) in quality_checks::COMMANDS {
        let name = check.name();
        report["quality_checks"][name] = json!({"state":"PASSED","exit_code":0,"stdout_sha256":sha,
            "stderr_sha256":sha,"terminal_sha256":sha,"command_sha256":quality_checks::signature(argv)?});
    }
    let programs = ui_assertions::inventory(root)?;
    let discovery = &mut report["quality_checks"]["ui_discovery"];
    let origin = "/different-builder/checkout/ng-gateway-ui";
    discovery["ui_root"] = json!(origin);
    discovery["order"] = json!(programs.keys().collect::<Vec<_>>());
    let title = "group > same title";
    let name = fingerprint(&json!(title))?;
    // Independent pinned Vitest JSON, including the two identical parameter labels.
    let mut lines = Vec::new();
    discovery["terminal_sha256"] = json!("6".repeat(64));
    let mut selected = json!({});
    let ui = &mut report["quality_checks"]["ui_unit"];
    ui["suites"] = json!(2 * programs.len());
    ui["tests"] = json!(2 * programs.len());
    for (file, source) in programs {
        let location = json!({"line":1,"column":1});
        let assertion = json!({"title":"same title","name_sha256":name,"location":location,"ancestors":["group"],"status":"passed"});
        for _ in 0..2 {
            let path = serde_json::to_string(&Path::new(origin).join(&file))?;
            lines.push(format!("  {{\n    \"name\": \"group > same title\",\n    \"file\": {path},\n    \"location\": {{\n      \"line\": 1,\n      \"column\": 1\n    }}\n  }}"));
        }
        selected[file.to_str().context("Invalid source")?] = json!([
            fingerprint(&json!([file, source, 0, [1, 1], name]))?,
            fingerprint(&json!([file, source, 1, [1, 1], name]))?
        ]);
        ui["files"][file.to_str().context("Invalid UI program")?] =
            json!({"source_sha256":source,"assertions":[assertion,assertion]});
    }
    let transcript = format!("[\n{}\n]\n", lines.join(",\n"));
    report["quality_checks"]["ui_discovery"]["stdout_sha256"] =
        json!(hex::encode(Sha256::digest(transcript.as_bytes())));
    report["quality_checks"]["ui_discovery"]["stdout_bytes"] = json!(transcript.len());
    report["quality_checks"]["ui_discovery"]["selected"] = selected;
    report["quality_checks"]["ui_declarations"]["artifact_sha256"] = json!(sha);
    quality_tests::select_artifact(&mut report)?;
    for (name, cmd) in benchmarks::commands() {
        let mut row = json!({"command":cmd,"stdout_sha256":sha,"stderr_sha256":sha});
        if matches!(name, "modbus" | "opcua") {
            row["exit_code"] = json!(0);
            row["state"] = json!("PASSED");
            row["cargo_events_sha256"] = json!(sha);
            let mut observations = Vec::new();
            for exe in [
                "ng_gateway_bench",
                "gen_point_tables",
                "import_preview",
                "sdk_mapping_profile",
                "gateway_workload",
            ] {
                let unit = format!("{exe}-0123456789abcdef");
                row["artifacts"][&unit] = json!(sha);
                observations.push(batch(
                    observations.len(),
                    json!({"mode":"executable","unit":unit,"artifact_sha256":sha}),
                )?);
            }
            row["tests"] = json!({"suites":observations.len(),"passed":observations.len(),"failed":0,"ignored":observations.len()});
            row["test_stdout_start_bytes"] = json!(16);
            row["stdout_bytes"] = json!(16 + 256 * observations.len());
            row["test_suites"] = json!(observations);
        } else {
            row["exit_code"] = json!(101);
            row["state"] = json!("FAILED");
            row["rejection"] = json!("select exactly one driver feature: modbus or opcua");
        }
        if name == "modbus" {
            row["workload"] = workbook_tests::inventory(&compiler, true)?;
        }
        report["benchmark_profiles"][name] = row;
    }
    Ok((identity, report))
}

#[test]
fn recomputed_wrapper_cannot_certify_a_different_engineering_inventory() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let (identity, report) = sample(&root)?;
    let temp = tempfile::tempdir()?;
    let file = temp.path().join("current-results.json");
    let check = |candidate: &Value, pass: bool, case: &str| -> AnyhowResult<()> {
        fs::write(&file, serde_json::to_vec(candidate)?)?;
        let disk: Value = read_json(&file)?;
        let mut row = json!({"job":"engineering","exit_code":0,"error":null,"elapsed_ms":1,"identity":identity,"arguments":[],
            "command":Job::Engineering.invocation(),"verifier_sha256":identity["verifier_sha256"],"report":disk,"report_sha256":fingerprint(&disk)?});
        bind_process(&mut row)?;
        let local =
            qualification::verify(&root, &disk, &identity["engineering"], Scope::Engineering);
        let ci = inspect(&root, &identity, Job::Engineering, &disk, &[]);
        let signoff = super::received(&root, &identity, &row).map(drop);
        for (layer, result) in [("local", local), ("CI", ci), ("signoff", signoff)] {
            ensure!(
                result.is_ok() == pass,
                "{case} {layer} expected pass={pass}, got {result:?}"
            );
            let refusal = match case {
                "dropped both UI records" | "joint UI coordinates" => {
                    "Invocations differ from the original Vitest discovery output"
                }
                "forged UI ancestry" => "Unregistered, reordered or incomplete UI assertion",
                "swapped discovery and execution" | "swapped bench dispositions" => {
                    "Missing or substituted test binary or ignored case"
                }
                "different dep-info" => {
                    "Clippy command or dep-info differs from the original compiler record"
                }
                "engineering error" => "run reported an error",
                "missing foundation probes"
                | "missing structure count"
                | "missing measured offsets" => "Missing or malformed native ABI evidence",
                "same-count ABI substitution" | "extra callback" | "wrong entry point" => {
                    "Changed ABI v5 declarations"
                }
                "other ABI definition" | "unobserved SDK variant" => {
                    "Native ABI sources or selected SDK libraries differ"
                }
                "lost public spelling"
                | "replacement public spelling"
                | "unobserved consumer library" => "Missing external consumer",
                "duplicate public spelling" => "Duplicate external consumer",
                "wrong compiler diagnostic" | "stale consumer code" | "different library build" => {
                    "Wrong source, artifact or compiler outcome"
                }
                _ => continue,
            };
            let error = result.err().context("Expected evidence rejection")?;
            ensure!(
                format!("{error:#}").contains(refusal),
                "{case} {layer} failed for the wrong reason: {error:#}"
            );
        }
        Ok(())
    };
    check(&report, true, "Complete current engineering report")?;
    let mut admitted = Vec::new();
    for (field, replacement) in [
        ("/1/rule_reviews/RS007/authored_rows/hard", Some(json!(1))),
        ("/1/rule_reviews/RS007/cases_qualified", Some(json!(false))),
        (
            "/1/rule_reviews/FD005/selected_inspection",
            Some(json!(false)),
        ),
        (
            "/1/rule_reviews/FD005/other_producer_rows/review",
            Some(json!(1)),
        ),
        (
            "/1/rule_reviews/RS007/verified_native_sites",
            Some(json!(8)),
        ),
        (
            "/0/rule_reviews/FD004/verified_native_sites",
            Some(json!(1)),
        ),
        ("/1/rule_reviews/FD004", None),
        ("/1/rule_reviews", None),
        (
            "/0/rule_reviews/RS007/other_producer_rows",
            Some(json!([0, 0])),
        ),
        ("/0/rule_reviews/RS007/cases_qualified", None),
        (
            "/0/rule_reviews/FD005/selected_inspection",
            Some(json!(null)),
        ),
    ] {
        let mut altered = report.clone();
        let commands = &mut altered["commands"];
        if let Some(value) = replacement {
            *commands.pointer_mut(field).context("Unknown rule review")? = value;
        } else {
            let (path, name) = field.rsplit_once('/').context("Missing review field")?;
            commands
                .pointer_mut(path)
                .and_then(Value::as_object_mut)
                .and_then(|m| m.remove(name))
                .context("No review to remove")?;
        }
        for index in [0, 1] {
            let row = &altered["commands"][index];
            let owner = row["owner"]
                .as_str()
                .context("Missing review owner")?
                .to_owned();
            let commitment = fingerprint(&json!([
                owner,
                256,
                row["report_sha256"],
                fingerprint(row)?
            ]))?;
            altered["gate_originals"][owner]["commitment"] = json!(commitment);
        }
        if qualification::verify(
            &root,
            &altered,
            &identity["engineering"],
            Scope::Engineering,
        )
        .is_ok()
        {
            admitted.push(field);
        } else {
            check(&altered, false, field)?;
        }
    }
    assert!(
        admitted.is_empty(),
        "Accepted resealed rule reviews: {admitted:?}"
    );
    for (case, path, replacement) in [
        ("foreign binding", "/commands/0/source_bindings/default/resolved/ng-gateway-sdk~1src~1southward~1codec.rs/1/root",json!("other/src/lib.rs")),
        ("missing call", "/commands/0/source_bindings/tests/resolved/ng-gateway-xtask~1src~1verify~1mod.rs",json!([])),
        ("foreign system completion", "/commands/0/source_bindings/default/resolved/ng-gateway-xtask~1src~1verify~1cases~1mod.rs/3/root",json!("same-name/src/lib.rs")),
        ("reused measurement", "/commands/0/source_bindings/tests/resolved/ng-gateway-xtask~1src~1verify~1cases~1mod.rs/3",report["commands"][0]["source_bindings"]["tests"]["resolved"]["ng-gateway-xtask/src/verify/cases/mod.rs"][2].clone()),
        ("replaced check binding", "/commands/0/source_bindings/default/resolved/ng-gateway-xtask~1src~1verify~1mod.rs/4/binding/start",json!(1)),
        ("substituted System", "/commands/0/source_bindings/default/resolved/ng-gateway-xtask~1src~1verify~1cases~1mod.rs/4/symbol",json!("another::Gate::System")),
        ("replaced dispatch", "/commands/0/source_bindings/tests/resolved/ng-gateway-xtask~1src~1verify~1mod.rs/2/symbol",json!("verify::different::run")),
        ("replaced span", "/commands/0/source_bindings/default/resolved/ng-gateway-sdk~1src~1southward~1codec.rs/1/span/start",json!(1)),
        ("reused input", "/commands/0/source_bindings/tests/inference_sha256", report["semantic_scopes"]["inference_sha256"].clone()),
        ("measurement run as ordinary", "/semantic_scopes/measurement_layout/inference_sha256",report["semantic_scopes"]["inference_sha256"].clone()),
        ("missing measured site", "/semantic_scopes/measurement_layout/macro_sites",json!(0)),
        ("wrong measurement flags", "/semantic_scopes/measurement_layout/rustflags",json!("--cfg test")),
        ("replaced layout receipt", "/commands/0/measurement_layout/receipt_sha256",json!("f".repeat(64))),
        ("foreign layout audit", "/commands/1/measurement_layout/inference_sha256",json!("1".repeat(64))),
        ("wrong layout count", "/commands/1/measurement_layout/macro_sites",json!(2)),
        ("test facts used as default", "/commands/1/source_bindings/default", report["commands"][1]["source_bindings"]["tests"].clone()),
    ] {
        let mut altered = report.clone();
        *altered.pointer_mut(path).context("Missing source fixture")?=replacement;
        for index in [0,1] {
            let row=&altered["commands"][index];
            let owner=row["owner"].as_str().context("Missing test gate")?.to_owned();
            let commitment=fingerprint(&json!([owner,256,row["report_sha256"],fingerprint(row)?]))?;
            altered["gate_originals"][owner]["commitment"]=json!(commitment);
        }
        check(&altered,false,case)?;
    }
    for pointer in [
        "/release",
        "/semantic_scopes",
        "/cargo_profiles",
        "/quality_checks/ui_lint",
    ] {
        let mut inconsistent = report.clone();
        inconsistent
            .pointer_mut(pointer)
            .context("No engineering receipt")?["error"] = json!("the original process failed");
        check(&inconsistent, false, pointer)?;
    }
    // Recompute the original gate commitment as well as the outer report digest.
    // No self-consistent wrapper can replace the actual ABI and consumer evidence.
    for change in [
        "missing foundation probes",
        "missing structure count",
        "missing measured offsets",
        "same-count ABI substitution",
        "extra callback",
        "other ABI definition",
        "wrong entry point",
        "unobserved SDK variant",
        "lost public spelling",
        "duplicate public spelling",
        "replacement public spelling",
        "wrong compiler diagnostic",
        "stale consumer code",
        "different library build",
        "unobserved consumer library",
    ] {
        let mut altered = report.clone();
        let system = altered["commands"]
            .as_array_mut()
            .context("Missing commands")?
            .iter_mut()
            .find(|row| row["owner"] == Gate::System.name())
            .context("No system gate")?;
        match change {
            "missing foundation probes" => {
                let fields = system.as_object_mut().context("Missing system record")?;
                fields.remove("native_abi_layout");
                fields.remove("retired_paths");
            }
            "missing structure count" | "missing measured offsets" => {
                let key = if change == "missing structure count" {
                    "structures"
                } else {
                    "layout_sha256"
                };
                system["native_abi_layout"]
                    .as_object_mut()
                    .context("No layout")?
                    .remove(key);
            }
            "same-count ABI substitution" => {
                system["native_abi_layout"]["declarations_sha256"] = json!("0".repeat(64))
            }
            "extra callback" => {
                let total = system["native_abi_layout"]["callback_fields"]
                    .as_u64()
                    .context("Missing callback inventory")?;
                system["native_abi_layout"]["callback_fields"] = json!(total + 1);
            }
            "other ABI definition" => {
                system["native_abi_layout"]["header_sha256"] = json!("1".repeat(64))
            }
            "wrong entry point" => {
                system["native_abi_layout"]["entry_signature"] = json!("NgPluginEntryV2")
            }
            "unobserved SDK variant" => {
                system["native_abi_layout"]["libraries_sha256"]
                    .as_array_mut()
                    .context("No SDK libraries")?
                    .pop();
            }
            "unobserved consumer library" => {
                let rows = system["retired_paths"]["cases"]
                    .as_array_mut()
                    .context("No consumers")?;
                rows.retain(|row| row["library"] != "libng_gateway_common-0000000000000000.rlib");
            }
            _ => {
                let rows = system["retired_paths"]["cases"]
                    .as_array_mut()
                    .context("No consumers")?;
                let rejected = rows
                    .iter()
                    .position(|row| row["exit_code"] == 1)
                    .context("No negative consumer")?;
                match change {
                    "lost public spelling" => {
                        rows.remove(rejected);
                    }
                    "duplicate public spelling" => rows[rejected] = rows[0].clone(),
                    "replacement public spelling" => {
                        rows[rejected]["path"] = json!("unregistered::member")
                    }
                    "wrong compiler diagnostic" => rows[rejected]["diagnostics"] = json!(["E0001"]),
                    "stale consumer code" => {
                        rows[rejected]["source_sha256"] = json!("3".repeat(64))
                    }
                    "different library build" => {
                        rows[rejected]["library_sha256"] = json!("4".repeat(64))
                    }
                    _ => anyhow::bail!("Unexpected foundation test"),
                }
            }
        }
        let commitment = fingerprint(&json!([
            Gate::System.name(),
            256,
            system["report_sha256"],
            fingerprint(system)?
        ]))?;
        altered["gate_originals"][Gate::System.name()]["commitment"] = json!(commitment);
        check(&altered, false, change)?;
    }
    for (field, value) in [
        ("files", json!(1)),
        ("content_bytes", json!(1)),
        ("stdout_sha256", json!("e".repeat(64))),
        ("manifest", json!("not the original manifest")),
    ] {
        let mut changed = report.clone();
        changed["quality_checks"]["ui_artifact"][field] = value;
        check(&changed, false, &format!("UI artifact {field}"))?;
    }
    let mut accepted = Vec::new();
    for change in [
        "dropped both UI records",
        "forged UI ancestry",
        "joint UI coordinates",
        "swapped discovery and execution",
        "swapped bench dispositions",
        "different dep-info",
        "engineering error",
        "missing bench test",
        "missing bench normal",
        "repeated invocation",
        "cache only",
        "build script as test",
        "wrong package origin",
        "host swapped",
        "copied compiler invocation",
        "short compiler witness",
        "missing release audit",
        "all features omitted",
        "swapped test record",
        "substituted command terminal",
        "impossible event size",
        "ignored without declaration",
        "truncated benchmark",
        "miscount after resealing",
        "removed UI assertion",
        "different UI name",
        "Release ignored",
        "short libtest window",
        "modbus",
        "opcua",
        "unknown feature",
        "different gate report",
    ] {
        let mut altered = report.clone();
        match change {
            "dropped both UI records" | "forged UI ancestry" | "joint UI coordinates" => {
                let checks = &mut altered["quality_checks"];
                let file = checks["ui_unit"]["files"]
                    .as_object()
                    .context("Missing UI test files")?
                    .keys()
                    .next()
                    .context("No UI targets")?
                    .clone();
                let unit = &mut checks["ui_unit"];
                match change {
                    "dropped both UI records" => {
                        unit["files"][&file]["assertions"]
                            .as_array_mut()
                            .context("No assertion events")?
                            .pop();
                        unit["tests"] = json!(unit["tests"].as_u64().context("No tests")? - 1);
                        checks["ui_discovery"]["selected"][&file]
                            .as_array_mut()
                            .context("Missing discovery items")?
                            .pop();
                    }
                    "forged UI ancestry" => {
                        for assertion in unit["files"][&file]["assertions"]
                            .as_array_mut()
                            .context("No events")?
                        {
                            assertion["ancestors"] = json!([]);
                        }
                        unit["suites"] =
                            json!(unit["suites"].as_u64().context("No UI suite total")? - 1);
                    }
                    _ => {
                        let target = &mut unit["files"][&file];
                        let hash = target["source_sha256"].clone();
                        let case = &mut target["assertions"][0];
                        case["location"] = json!({"line":1,"column":2});
                        let id = fingerprint(&json!([file, hash, 0, [1, 2], case["name_sha256"]]))?;
                        checks["ui_discovery"]["selected"][&file][0] = json!(id);
                    }
                }
            }
            "swapped discovery and execution" | "swapped bench dispositions" => {
                let suites = if change == "swapped bench dispositions" {
                    &mut altered["benchmark_profiles"]["opcua"]["test_suites"]
                } else {
                    &mut altered["release"]["compiled"]["suites"]
                };
                let (index, suite) = suites
                    .as_array_mut()
                    .context("Missing original suites")?
                    .iter_mut()
                    .enumerate()
                    .find(|(_, s)| s["owner"]["mode"] == "executable")
                    .context("No executable")?;
                suite["events"][hex::encode(Sha256::digest(b"observed"))] = json!("ignored");
                suite["events"][hex::encode(Sha256::digest(b"registered_ignore"))] =
                    json!("passed");
                suite["owner"]["inventory_sha256"] = json!(fingerprint(&suite["events"])?);
                suite
                    .as_object_mut()
                    .context("No result")?
                    .remove("receipt_sha256");
                suite["receipt_sha256"] = json!(fingerprint(&json!([index, suite]))?);
            }
            "different dep-info" => {
                let entry = altered["cargo_profiles"]["profiles"]["workspace_default"]["contexts"]
                    .as_object_mut()
                    .context("No profile contexts")?
                    .values_mut()
                    .next()
                    .context("Missing first Clippy unit")?;
                entry["dep_info_sha256"] = json!("f".repeat(64));
            }
            "engineering error" => altered["error"] = json!("one command failed"),
            "missing bench test"
            | "missing bench normal"
            | "repeated invocation"
            | "cache only"
            | "build script as test"
            | "wrong package origin"
            | "host swapped" => {
                let profile = &mut altered["cargo_profiles"]["profiles"]["bench_modbus"];
                let entries = profile["contexts"]
                    .as_object_mut()
                    .context("Missing Clippy contexts")?;
                if change == "cache only" {
                    for row in entries.values_mut() {
                        row["fresh"] = json!(true);
                    }
                } else {
                    let key = entries
                        .iter()
                        .find(|(_, row)| {
                            if change == "build script as test" || change == "host swapped" {
                                return row["kind"] == json!(["custom-build"]);
                            }
                            row["name"] == "gateway_workload"
                                && row["test"] == (change != "missing bench normal")
                        })
                        .map(|(k, _)| k.clone())
                        .context("No corresponding Clippy invocation")?;
                    match change {
                        "missing bench normal" | "missing bench test" => {
                            entries.remove(&key);
                        }
                        "repeated invocation" => {
                            entries.insert("debug/deps/another.d".into(), entries[&key].clone());
                        }
                        "build script as test" => entries[&key]["test"] = json!(true),
                        "wrong package origin" => {
                            entries[&key]["manifest"] = json!("ng-gateway-core/Cargo.toml")
                        }
                        "host swapped" => entries[&key]["domain"] = json!("target"),
                        _ => anyhow::bail!("Unknown compiler mutation"),
                    }
                }
                profile["units"] = json!(entries.len());
            }
            "copied compiler invocation" => {
                altered["cargo_profiles"]["compiler_audit"] =
                    altered["release"]["compiler_audit"].clone()
            }
            "short compiler witness" => {
                altered["cargo_profiles"]["compiler_audit"]["matched"] = json!(1)
            }
            "missing release audit" => altered["release"]["compiler_audit"] = Value::Null,
            "all features omitted" => {
                let owner = altered["cargo_profiles"]["profiles"]["workspace_all_features"]
                    ["contexts"]
                    .as_object_mut()
                    .context("No all-feature discovery")?
                    .values_mut()
                    .find(|v| {
                        v["features"].as_array().is_some_and(|a| !a.is_empty()) && v["test"] == true
                    })
                    .context("No tested feature graph")?;
                owner["features"] = json!([]);
            }
            "swapped test record" => {
                altered["release"]["compiled"]["workspace_tests_sha256"] = json!("f".repeat(64))
            }
            "substituted command terminal" => {
                altered["release"]["compiled"]["terminal_sha256"] = json!("c".repeat(63) + "d")
            }
            "impossible event size"
            | "ignored without declaration"
            | "truncated benchmark"
            | "miscount after resealing" => {
                let benchmark = change == "truncated benchmark";
                let suites = if benchmark {
                    &mut altered["benchmark_profiles"]["modbus"]["test_suites"]
                } else {
                    &mut altered["release"]["compiled"]["suites"]
                };
                let (index, suite) = suites
                    .as_array_mut()
                    .context("Missing libtest batches")?
                    .iter_mut()
                    .enumerate()
                    .find(|(_, s)| s["owner"]["mode"] == "executable")
                    .context("No test binary")?;
                let start = suite["start"].as_u64().context("No suite start")?;
                match change {
                    "impossible event size" | "truncated benchmark" => {
                        let bytes = "running 2 tests\n".len()
                            + suite["result"]
                                .as_str()
                                .context("Missing test result")?
                                .len()
                            + 1;
                        suite["end"] = json!(start + bytes as u64);
                        suite["bytes"] = json!(bytes);
                    }
                    "ignored without declaration" => {
                        suite["events"][hex::encode(Sha256::digest(b"observed"))] =
                            json!("ignored");
                        suite["events"][hex::encode(Sha256::digest(b"registered_ignore"))] =
                            json!("passed");
                    }
                    "miscount after resealing" => {
                        suite["passed"] = json!(0);
                        suite["ignored"] = json!(2);
                    }
                    _ => anyhow::bail!("Unknown libtest mutation"),
                }
                suite
                    .as_object_mut()
                    .context("Missing suite")?
                    .remove("receipt_sha256");
                suite["receipt_sha256"] = json!(fingerprint(&json!([index, suite]))?);
            }
            "removed UI assertion" | "different UI name" => {
                let unit = &mut altered["quality_checks"]["ui_unit"];
                let tests = unit["tests"].as_u64().context("No UI total")?;
                let first = unit["files"]
                    .as_object_mut()
                    .context("No UI")?
                    .values_mut()
                    .next()
                    .context("Missing file")?;
                if change == "removed UI assertion" {
                    first["assertions"]
                        .as_array_mut()
                        .context("Missing UI observations")?
                        .pop();
                    unit["tests"] = json!(tests - 1);
                } else {
                    first["assertions"][0]["name_sha256"] = json!("b".repeat(64));
                }
            }
            "Release ignored" => {
                let release = &mut altered["release"];
                let batches = release["compiled"]["suites"]
                    .as_array_mut()
                    .context("Missing suites")?;
                for suite in batches.iter_mut().skip(1) {
                    suite["passed"] = json!(0);
                    suite["ignored"] = json!(2);
                }
                let count = batches.len();
                release["tests"]["passed"] = json!(1);
                release["tests"]["ignored"] = json!(count * 2 - 1);
            }
            "short libtest window" => {
                let suite = &mut altered["release"]["compiled"]["suites"][0];
                suite["end"] = json!(suite["start"].as_u64().context("Missing start")? + 1);
            }
            "modbus" | "opcua" => {
                altered["benchmark_profiles"][change]["tests"]["passed"] = json!(1)
            }
            "unknown feature" => {
                let compiled = &mut altered["release"]["compiled"];
                compiled["units"]
                    .as_object_mut()
                    .context("No release graph")?
                    .values_mut()
                    .next()
                    .context("No release unit")?["features"] = json!(["feature-does-not-exist"]);
                compiled["units_sha256"] = json!(fingerprint(&compiled["units"])?);
            }
            "different gate report" => {
                altered["commands"][2]["report_sha256"] = json!("a".repeat(64))
            }
            _ => anyhow::bail!("Unexpected mutation"),
        }
        if qualification::verify(
            &root,
            &altered,
            &identity["engineering"],
            Scope::Engineering,
        )
        .is_ok()
        {
            accepted.push(change);
        } else {
            check(&altered, false, change)?;
        }
    }
    ensure!(accepted.is_empty(), "Weak evidence admitted {accepted:?}");
    let mut short = report.clone();
    for (key, value) in [
        ("program", json!("sdk_mapping_profile")),
        ("feature", json!("opcua")),
        ("toolchain", json!("other")),
    ] {
        short["benchmark_profiles"]["modbus"]["workload"]["generator"][key] = value;
        check(&short, false, key)?;
        short = report.clone();
    }
    short["benchmark_profiles"]["modbus"]["workload"]["generator"]["terminal"]["kill_sent"] =
        json!(true);
    check(&short, false, "Killed workload producer")?;
    short = report.clone();
    short["benchmark_profiles"]["opcua"]["artifacts"]
        .as_object_mut()
        .context("Missing OPC UA graph")?
        .remove("gateway_workload-0123456789abcdef");
    check(&short, false, "Only the original benchmark binaries")?;
    short = report.clone();
    short["quality_checks"]["ui_unit"]["suites"] = json!(1);
    short["quality_checks"]["ui_unit"]["tests"] = json!(1);
    check(&short, false, "invented UI totals")?;
    short = report.clone();
    short["release"]["tests"] = json!({"suites":1,"passed":1,"failed":0,"ignored":0});
    check(&short, false, "invented workspace totals")?;
    short = report.clone();
    let mut unregistered = report.clone();
    let selected = unregistered["release"]["compiled"]["units"]
        .as_object_mut()
        .context("Missing units")?
        .values_mut()
        .next()
        .context("No unit")?;
    selected["features"] = json!(["feature-does-not-exist"]);
    unregistered["release"]["compiled"]["units_sha256"] =
        json!(fingerprint(&unregistered["release"]["compiled"]["units"])?);
    check(&unregistered, false, "invented Cargo feature")?;
    for key in ["files", "macro_calls", "behavior_cases"] {
        short["native_tests"]["test_macros"][key] = json!(1);
    }
    check(&short, false, "invented macro coverage")?;
    short = report.clone();
    for entry in short["cargo_profiles"]["profiles"]
        .as_object_mut()
        .context("No profiles")?
        .values_mut()
    {
        entry["roots"] = json!(1);
        entry["units"] = json!(1);
    }
    check(&short, false, "invented Clippy coverage")?;
    short = report.clone();
    short["release"]["units"]["unknown/Cargo"] = json!("f".repeat(64));
    check(&short, false, "unknown unit")?;
    short = report.clone();
    let owner = "ng-gateway-contracts/lib";
    let old = short["release"]["units"][owner].clone();
    ensure!(old.is_string(), "Missing registered contracts owner");
    short["release"]["units"][owner] = json!("a".repeat(64));
    let mut changed = 0;
    for gate in short["commands"]
        .as_array_mut()
        .context("Missing commands")?
    {
        if let Some(rows) = gate["cases"]["observations"].as_array_mut() {
            for row in rows {
                if row["artifact_sha256"] == old {
                    row["artifact_sha256"] = json!("a".repeat(64));
                    changed += 1;
                }
            }
        }
    }
    ensure!(changed > 0, "No contracts observations replaced");
    check(&short, false, "joint unit and observation substitution")?;
    for (path, value) in [
        ("/commands/2/cases/passed", json!(0)),
        ("/commands/2/cases/registered", json!(108)),
        ("/commands/4/cases", Value::Null),
        ("/release/state", json!("FAILED")),
        ("/verification_inputs_sha256", json!("malformed")),
        ("/verification_inputs_sha256", json!("a".repeat(64))),
        ("/source_bindings_sha256", json!("b".repeat(64))),
        ("/native_tests/passed", json!(12345678)),
        ("/native_tests/rule_qualification/passed", json!(8)),
        ("/commands/3/owner", json!("contracts")),
        ("/commands/0/release_sha256", json!("0".repeat(64))),
        ("/commands/2/verifier_sha256", json!("0".repeat(64))),
        ("/schema_version", json!(1)),
        ("/release/tests/failed", json!(1)),
        (
            "/commands/2/cases/observations/1",
            report["commands"][2]["cases"]["observations"][0].clone(),
        ),
        (
            "/native_tests/observations/2",
            report["native_tests"]["observations"][1].clone(),
        ),
        ("/commands/5/cases/observations/0/state", json!("FAILED")),
        (
            "/commands/5/cases/observations/0/artifact_sha256",
            json!("a".repeat(64)),
        ),
        (
            "/commands/4/cases/observations/1/terminal_sha256",
            report["commands"][2]["cases"]["observations"][0]["terminal_sha256"].clone(),
        ),
    ] {
        let mut copy = report.clone();
        if value.is_null() {
            let (p, k) = path.rsplit_once('/').context("Invalid test pointer")?;
            copy.pointer_mut(p)
                .and_then(Value::as_object_mut)
                .context("Missing parent")?
                .remove(k)
                .context("Missing field")?;
        } else {
            *copy
                .pointer_mut(path)
                .with_context(|| format!("Unknown test path {path}"))? = value;
        }
        check(&copy, false, path)?;
    }
    let mut other = report.clone();
    other["source_sha256"] = json!("d".repeat(64));
    other["release"]["source_sha256"] = other["source_sha256"].clone();
    check(&other, false, "same wrong source on both layers")?;
    temp.close()?;
    Ok(())
}

/// Rewriting a whole downloaded terminal cannot change the workflow's independent job output.
#[test]
fn engineering_download_requires_the_digest_emitted_before_upload() -> AnyhowResult<()> {
    let storage = tempfile::tempdir()?;
    let root = storage.path().canonicalize()?;
    let public = json!({"run":"17","attempt":"3","verifier_source":"engineering"});
    let dir = root.join("qualification-17-3-engineering");
    fs::create_dir(&dir)?;
    let path = dir.join("engineering.json");
    let mut row = json!({"job":"engineering","report":{"units":{"owner":"original"}}});
    row["report_sha256"] = json!(fingerprint(&row["report"])?);
    fs::write(&path, serde_json::to_vec(&row)?)?;
    let seal = BTreeMap::from([(
        Job::Engineering,
        original_output(&public, "engineering", &path)?,
    )]);
    assert!(super::terminals(&root, &public, None).is_err());
    assert_eq!(super::terminals(&root, &public, Some(&seal))?.len(), 1);
    row["report"]["units"]["owner"] = json!("substituted");
    row["report_sha256"] = json!(fingerprint(&row["report"])?);
    fs::write(&path, serde_json::to_vec(&row)?)?;
    assert!(super::terminals(&root, &public, Some(&seal)).is_err());
    storage.close()?;
    Ok(())
}

#[test]
fn recomputing_both_consumer_and_outer_hashes_cannot_replace_an_upstream_job() -> AnyhowResult<()> {
    let storage = tempfile::tempdir()?;
    let root = storage.path().canonicalize()?;
    let current = json!({"run":"19","attempt":"2","verifier_source":"engineering"});
    for name in [
        "system-collection",
        "system-lifecycle",
        "system-delivery",
        "browser",
        "components",
        "gateway-foundation",
        "gateway-lifecycle",
        "gateway-collection",
        "gateway-delivery",
        "sdk",
        "packaging",
    ] {
        let dir = root.join(format!("qualification-19-2-{name}"));
        fs::create_dir(&dir)?;
        let file = dir.join(format!("{name}.json"));
        let mut row = json!({"job":name,"report":{"data":{"origin":"selected"}}});
        {
            row["report"]["inner_sha256"] = json!(fingerprint(&row["report"]["data"])?);
            row["report_sha256"] = json!(fingerprint(&row["report"])?);
            fs::write(&file, serde_json::to_vec(&row)?)?;
        }
        let seals = BTreeMap::from([(
            Job::try_from(name)?,
            original_output(&current, name, &file)?,
        )]);
        assert!(super::terminals(&root, &current, None).is_err());
        assert_eq!(super::terminals(&root, &current, Some(&seals))?.len(), 1);
        row["report"]["data"]["origin"] = json!("replacement");
        row["report"]["inner_sha256"] = json!(fingerprint(&row["report"]["data"])?);
        row["report_sha256"] = json!(fingerprint(&row["report"])?);
        fs::write(&file, serde_json::to_vec(&row)?)?;
        assert!(super::terminals(&root, &current, Some(&seals))
            .is_err_and(|e| e.to_string().contains("differs from its workflow output")));
        fs::remove_file(&file)?;
        fs::remove_dir(&dir)?;
    }
    Ok(())
}
