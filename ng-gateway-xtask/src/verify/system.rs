//! Join registration, executable ownership, real peer readbacks and process retirement.
use super::{
    abi::digest,
    cases::{self, Suite},
    evidence::{read_json, valid_hash},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

const DRIVERS: [&str; 10] = [
    "cjt188",
    "dlt645",
    "dnp3",
    "ethernet-ip",
    "iec104",
    "iec61850",
    "mc",
    "modbus",
    "opcua",
    "s7",
];
const PLUGINS: [&str; 4] = ["kafka", "opcua_server", "pulsar", "thingsboard"];
const SERVICES: [&str; 4] = [
    "lifecycle",
    "watchdog",
    "startup-deadline",
    "shutdown-deadline",
];

fn count(value: &Value) -> AnyhowResult<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str()?.parse::<u64>().ok())
        .context("Missing runtime counter")
}

fn hashes(value: &Value, keys: &[&str]) -> AnyhowResult<()> {
    for &name in keys {
        ensure!(valid_hash(&value[name]), "Missing identity for {name}");
    }
    Ok(())
}

pub(super) fn cohort(files: &Value) -> AnyhowResult<Value> {
    let files = files
        .as_object()
        .context("No installed product inventory")?;
    for name in ["ng-gateway-bin", "ng-plugin-build-manifest.json"] {
        ensure!(files.get(name).is_some_and(valid_hash), "Missing {name}");
    }
    for (prefix, members) in [
        ("libng_driver_", DRIVERS.as_slice()),
        ("libng_plugin_", PLUGINS.as_slice()),
    ] {
        let mut expected: BTreeSet<_> = members.iter().map(|s| s.replace('-', "_")).collect();
        for (file, hash) in files {
            if let Some(stem) = file.strip_prefix(prefix) {
                let (member, suffix) = stem.rsplit_once('.').context("Missing native file type")?;
                ensure!(
                    matches!(suffix, "so" | "dylib") && expected.remove(member) && valid_hash(hash),
                    "Unexpected or repeated native product {file}"
                );
            }
        }
        ensure!(
            expected.is_empty(),
            "Missing native products {prefix}: {expected:?}"
        );
    }
    Ok(Value::Null)
}

pub(super) fn browser(request: &Value) -> AnyhowResult<Value> {
    let path = Path::new(request["path"].as_str().context("No Playwright output")?);
    let report: Value = read_json(path)?;
    let stats = &report["stats"];
    let expected = request["expected"]
        .as_u64()
        .filter(|n| *n > 0)
        .context("Missing expected journeys")?;
    let mut pending = vec![&report];
    let mut actual = 0;
    let mut executed = BTreeMap::new();
    while let Some(suite) = pending.pop() {
        if let Some(groups) = suite.get("suites") {
            pending.extend(groups.as_array().context("Invalid Playwright group")?);
        }
        if let Some(specs) = suite.get("specs") {
            for spec in specs.as_array().context("Invalid Playwright spec")? {
                ensure!(spec["ok"] == true, "Failed browser spec: {}", spec["title"]);
                for test in spec["tests"].as_array().context("Missing browser tests")? {
                    let outcomes = test["results"]
                        .as_array()
                        .context("Missing browser outcomes")?;
                    ensure!(
                        test["status"] == "expected"
                            && test["expectedStatus"] == "passed"
                            && outcomes.len() == 1
                            && outcomes[0]["status"] == "passed"
                            && outcomes[0]["errors"] == json!([]),
                        "Skipped, failed or retried journey: {}",
                        spec["title"]
                    );
                    let id = spec["id"].as_str().context("No Playwright test ID")?;
                    let proof = json!({"file":spec["file"],"line":spec["line"],"title":spec["title"],"status":outcomes[0]["status"],"retry":outcomes[0]["retry"]});
                    ensure!(
                        !id.is_empty()
                            && outcomes[0]["retry"] == 0
                            && executed.insert(id, proof).is_none(),
                        "Repeated Playwright journey {id}"
                    );
                    actual += 1;
                }
            }
        }
    }
    ensure!(
        actual == expected
            && stats["expected"] == actual
            && ["unexpected", "skipped", "flaky"]
                .iter()
                .all(|&k| stats[k] == 0)
            && report["errors"] == json!([]),
        "Incomplete browser journey inventory"
    );

    if expected == 90 {
        let declared = Path::new(
            request["inventory"]
                .as_str()
                .context("Missing independent Playwright discovery")?,
        );
        let listing: Value = read_json(declared)?;
        ensure!(
            listing["errors"] == json!([]),
            "Failed Playwright discovery"
        );
        let mut pending = vec![&listing];
        let mut seen = BTreeSet::new();
        while let Some(suite) = pending.pop() {
            if let Some(groups) = suite.get("suites") {
                pending.extend(groups.as_array().context("Invalid discovered group")?);
            }
            if let Some(specs) = suite.get("specs") {
                for spec in specs.as_array().context("Invalid discovered tests")? {
                    let id = spec["id"].as_str().context("Missing discovered ID")?;
                    let row = executed
                        .get(id)
                        .with_context(|| format!("Missing Playwright journey {id}"))?;
                    ensure!(
                        seen.insert(id)
                            && spec["tests"]
                                .as_array()
                                .is_some_and(|tests| tests.len() == 1)
                            && ["file", "line", "title"].iter().all(|&k| row[k] == spec[k]),
                        "Repeated or substituted journey: {id}"
                    );
                }
            }
        }
        ensure!(
            seen.len() == executed.len(),
            "Extra journeys not in the current checkout"
        );
        return Ok(
            json!({"executed":actual,"report_sha256":digest(path)?,"journeys":executed,"inventory_sha256":digest(declared)?}),
        );
    }
    Ok(json!({"executed":actual,"report_sha256":digest(path)?}))
}

fn journeys(observed: &Value, expected: &[(&str, u64)]) -> AnyhowResult<()> {
    for &(name, tests) in expected {
        let result = &observed[name];
        ensure!(result["executed"] == tests, "Incomplete {name}");
        hashes(result, &["report_sha256", "fixture_sha256"])?;
    }
    Ok(())
}

fn collection(verified: &Value, files: &Value) -> AnyhowResult<()> {
    journeys(
        verified,
        &[("native_host_installation", 1), ("opcua_read_window", 2)],
    )?;
    let peers = &verified["acquisition_protocol_peers"];
    ensure!(
        peers["remaining"] == json!([])
            && peers["cases"]
                .as_object()
                .is_some_and(|cases| cases.len() == 9),
        "Missing independent peer proofs"
    );
    for driver in DRIVERS.into_iter().filter(|name| *name != "opcua") {
        let peer = &peers["cases"][driver];
        ensure!(
            peer["case"].as_str().is_some_and(|name| !name.is_empty()),
            "Missing {driver} peer"
        );
        hashes(peer, &["test_sha256", "output_sha256", "peer_sha256"])?;
    }
    let external = &verified["external_driver_attribute_scopes"];
    hashes(
        external,
        &[
            "host_sha256",
            "southward_sha256",
            "northward_sha256",
            "peer_sha256",
        ],
    )?;
    let samples = &external["readback_samples"];
    ensure!(
        files["ng-gateway-bin"] == external["host_sha256"]
            && external["physical_writes"] == 1
            && external["same_sqlite_file"] == true
            && external["same_operation_on_replay"] == true
            && external["broker_acknowledged"] == true
            && ["initial", "after_write", "after_restart"]
                .iter()
                .all(|&k| samples[k].as_u64().is_some_and(|n| n > 0))
            && samples["attribute_scopes"] == json!({"client":12,"shared":13,"server":14}),
        "Unconfirmed attribute, replay or installed driver readback"
    );
    Ok(())
}

fn delivery(verified: &Value) -> AnyhowResult<()> {
    journeys(
        verified,
        &[
            ("monitor_browser_server_cursor", 3),
            ("kafka_pulsar_opcua_peer_readbacks", 1),
        ],
    )?;
    let brokers = &verified["kafka_pulsar_opcua_peer_readbacks"];
    hashes(brokers, &["modbus_peer_sha256"])?;
    for name in ["kafka_image", "pulsar_image"] {
        ensure!(
            brokers[name]
                .as_str()
                .and_then(|s| s.rsplit_once("sha256:"))
                .is_some_and(|(_, tail)| valid_hash(&json!(tail))),
            "Unbound peer image {name}"
        );
    }
    let mqtt = &verified["thingsboard_mosquitto"];
    ensure!(
        mqtt["executed"] == 2,
        "Missing ThingsBoard broker readbacks"
    );
    hashes(mqtt, &["core_sha256", "image_sha256"])?;
    let mapped = &verified["mapped_latest_recovery"];
    hashes(mapped, &["source_sha256"])?;
    hashes(&mapped["products"], &["kafka", "image", "host"])?;
    let pause = &mapped["pause"];
    ensure!(
        count(&pause["initial_broker_offset"])? > 0
            && count(&pause["physical_scan_boundaries"])? >= 12
            && count(&pause["last_read"])? > count(&pause["first_read"])?
            && count(&pause["pause_ns"])? > 0,
        "No physical scan progress during Kafka pause"
    );
    let routes = &mapped["delivery_coverage"]["routes"];
    for key in ["a", "b"] {
        let route = &routes[key];
        let replaced = u128::from(count(&route["superseded_at_source"])?)
            + u128::from(count(&route["superseded_in_ledger"])?);
        let confirmed = u128::from(count(&route["broker_physical_points"])?)
            + u128::from(count(&route["broker_retained_points"])?);
        ensure!(
            route["final_points"] == 1000
                && count(&route["complete_publications"])? > 0
                && (key != "a" || replaced > 0)
                && confirmed > 0
                && replaced + confirmed == u128::from(count(&route["published_points"])?),
            "Incomplete mapped broker recovery on {key}"
        );
    }
    Ok(())
}

pub(super) fn installation(row: &Value) -> AnyhowResult<Value> {
    let auth = &row["authorization_storage"];
    ensure!(
        auth["case"] == "installed-authorization-storage-recovers"
            && ["before_http", "identity_during_fault_http", "restored_http"]
                .iter()
                .all(|&k| auth[k] == 200)
            && auth["failure_http"] == 503
            && auth["sqlite_error"] == "invalid_policy_text"
            && auth["same_catalogue"] == true
            && count(&auth["restored_policy_revision"])? > count(&auth["policy_revision"])?
            && count(&auth["policy_revision"])? > 0
            && count(&auth["database_inode"])? > 0,
        "Missing authorization recovery"
    );
    let registrations = &row["registrations"];
    ensure!(
        registrations.as_object().is_some_and(|o| o.len() == 2)
            && ["driver", "plugin"]
                .iter()
                .all(|&k| registrations[k]["duplicate_http"] == 409
                    && registrations[k]["reopened_and_removed"] == true),
        "Unretired native installation"
    );
    let fault = &registrations["driver"]["interrupted_submission"];
    ensure!(
        fault["phase"] == "submitting"
            && fault["exit_signal"] == "SIGKILL"
            && fault["retained_after_restart"] == true
            && fault["reissued"] == false,
        "Unconfirmed operation was replayed or lost"
    );
    Ok(auth.clone())
}

fn lifecycle(verified: &Value) -> AnyhowResult<()> {
    let native = &verified["native_installation"];
    hashes(native, &["sha256"])?;
    hashes(&native["products"], &["host", "image", "thingsboard"])?;
    let profiles = native["profiles"]
        .as_array()
        .context("Missing memory profiles")?;
    ensure!(
        profiles.len() == 2
            && profiles
                .iter()
                .zip([64, 512])
                .all(|(p, mib)| p["managed_mib"] == mib && valid_hash(&p["sha256"])),
        "Missing memory profile"
    );
    let recovery = &verified["abort_recovery"];
    hashes(recovery, &["validator_sha256"])?;
    let runs = &recovery["processes"];
    ensure!(
        count(&recovery["db_inode"])? > 0
            && runs["original"]["exit"] == 0
            && runs["recovered"]["exit"] == 0
            && runs["aborted"]["exit"] == -6
            && runs["original"]["executable_sha256"] == native["products"]["host"]
            && runs["recovered"]["executable_sha256"] == native["products"]["host"]
            && valid_hash(&runs["aborted"]["executable_sha256"])
            && runs["aborted"]["executable_sha256"] != native["products"]["host"],
        "Invalid SIGABRT or SQLite recovery"
    );
    let manager = &verified["systemd"];
    hashes(manager, &["host_sha256", "validator_sha256", "unit_sha256"])?;
    ensure!(
        manager["cases"]
            .as_object()
            .is_some_and(|v| v.len() == SERVICES.len()),
        "Missing Linux service scenarios"
    );
    for service in SERVICES {
        let proof = &manager["cases"][service];
        ensure!(
            proof["manager"]
                .as_str()
                .is_some_and(|s| s.starts_with("systemd "))
                && valid_hash(&proof["sha256"]),
            "No Linux manager proof for {service}"
        );
    }
    Ok(())
}

pub(super) fn service(row: &Value) -> AnyhowResult<Value> {
    let case = row["case"].as_str().context("Missing service case")?;
    ensure!(
        SERVICES.contains(&case) && count(&row["database_inode"])? > 0,
        "Invalid service or database"
    );
    if case.ends_with("-deadline") {
        let deadline = &row["deadline"];
        ensure!(
            deadline["TimeoutStartUSec"] == "1min 30s"
                && deadline["TimeoutStopUSec"] == "1min 30s"
                && deadline["WatchdogUSec"] == "30s"
                && deadline["Result"] == "timeout"
                && row["seconds"]
                    .as_f64()
                    .is_some_and(|s| (89.0..=105.0).contains(&s)),
            "Systemd deadline was not enforced"
        );
        if case == "shutdown-deadline" {
            ensure!(
                count(&deadline["ExecMainStatus"])? == 9
                    && row["retirement"]["outcome"] == "clean"
                    && row["retirement"]["run_id"] == row["rows"][0][1],
                "No shutdown recovery"
            );
        }
    } else {
        ensure!(
            row["exit_receipt"]["outcome"] == "clean"
                && row["restarted"]["ActiveState"] == "active"
                && count(&row["restarted"]["NRestarts"])? == 1
                && count(&row["subsequent_pulse"]["WatchdogTimestampMonotonic"])?
                    > count(&row["first"]["WatchdogTimestampMonotonic"])?,
            "Missing watchdog pulse or clean restart"
        );
        ensure!(
            if case == "watchdog" {
                row["interruption"] == "SIGSTOP" && row["watchdog_failure"]["Result"] == "watchdog"
            } else {
                row["interruption"] == "SIGKILL"
            },
            "Unexpected service interruption"
        );
    }
    Ok(Value::Null)
}

pub(super) fn external(suite: &str, raw: &Value) -> AnyhowResult<Value> {
    let verified = &raw["verified"];
    if suite != "lifecycle" {
        cohort(&raw["cohort"])?;
    }
    match suite {
        "collection" => collection(verified, &raw["cohort"])?,
        "delivery" => delivery(verified)?,
        "lifecycle" => lifecycle(verified)?,
        _ => anyhow::bail!("Unknown external suite {suite}"),
    }
    Ok(Value::Null)
}

pub(super) fn registered(name: &str, report: &Value) -> AnyhowResult<()> {
    let suite = match name {
        "collection" => Suite::Collection,
        "delivery" => Suite::Delivery,
        "lifecycle" => Suite::Lifecycle,
        _ => anyhow::bail!("Unknown system scope {name}"),
    };
    let expected = cases::checked(suite)?;
    let actual = report["component_cases"]
        .as_object()
        .context("Missing system coordinates")?;
    ensure!(
        actual.len() == expected.len()
            && !actual.is_empty()
            && report["passed"] == actual.len()
            && report["component_passed"] == actual.len()
            && report["failed_cases"] == json!({})
            && report["missing_source_scenarios"] == json!([]),
        "Incomplete {name} cases"
    );
    let mut images = BTreeMap::new();
    for case in expected {
        let row = actual
            .get(&case.id)
            .with_context(|| format!("Missing {name} case {}", case.id))?;
        let image = &row["artifact_sha256"];
        ensure!(
            row["state"] == "PASSED"
                && valid_hash(image)
                && row["package"] == case.package
                && row["target"] == case.target
                && row["name"] == case.name
                && row["source"] == case.source
                && images
                    .insert((case.package, case.target), image)
                    .is_none_or(|previous| previous == image),
            "Wrong or unsuccessful {name} coordinate or product: {}",
            case.id
        );
    }
    Ok(())
}

pub(super) fn journeys_receipt(root: &Path, data: &Value) -> AnyhowResult<()> {
    let path = root.join("ng-gateway-ui/apps/web-antd/tests/e2e");
    let mut files = BTreeSet::new();
    for item in fs::read_dir(path)? {
        let item = item?;
        let name = item
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("Invalid spec name"))?;
        if name.ends_with(".spec.ts") {
            ensure!(item.file_type()?.is_file(), "Invalid browser input {name}");
            files.insert(name);
        }
    }
    let receipts = data["journeys"]
        .as_object()
        .context("Missing browser journey identities")?;
    ensure!(
        valid_hash(&data["inventory_sha256"])
            && receipts.len() == 90
            && data["executed"] == receipts.len()
            && data["stats"]["expected"] == receipts.len()
            && files.len() == 37
            && data["files"] == json!(files)
            && data["stats"]["flaky"] == 0
            && data["stats"]["skipped"] == 0
            && data["stats"]["unexpected"] == 0,
        "Incomplete Playwright inventory"
    );
    let mut seen = BTreeSet::new();
    for (id, row) in receipts {
        let file = row["file"].as_str().context("No journey owner")?;
        ensure!(
            !id.is_empty()
                && files.contains(file)
                && row["status"] == "passed"
                && row["retry"] == 0
                && row["line"].as_u64().is_some_and(|n| n > 0)
                && row["title"].as_str().is_some_and(|t| !t.is_empty()),
            "Unbound, skipped or retried Playwright journey {id}"
        );
        seen.insert(file.to_owned());
    }
    ensure!(files == seen, "Missing browser spec");
    let runtime = &data["protocol_runtime"];
    let required = root.join("ng-gateway-xtask/verification/system/requirements.txt");
    let pins = fs::read_to_string(&required)?;
    ensure!(
        valid_hash(&runtime["interpreter_sha256"])
            && runtime["requirements_sha256"] == digest(&required)?
            && runtime["proxy_sha256"]
                == digest(
                    &root.join(
                        "ng-gateway-protocols/iec61850/tests/fixtures/run_named_type_proxy.py"
                    )
                )?,
        "Unbound OPC UA or MMS interpreter"
    );
    for name in ["asyncua", "pyasn1"] {
        let version = runtime["versions"][name]
            .as_str()
            .context("Missing peer dependency")?;
        ensure!(
            pins.lines()
                .any(|line| line == format!("{name}=={version}")),
            "Unpinned peer dependency: {name}"
        );
    }
    Ok(())
}

pub(super) fn evaluate(name: &str, report: &Value) -> AnyhowResult<Value> {
    let suite = match name {
        "foundation" => Suite::Foundation,
        "collection" => Suite::Collection,
        "delivery" => Suite::Delivery,
        "lifecycle" => Suite::Lifecycle,
        "schema" => Suite::Schema,
        "contracts" => Suite::Contracts,
        _ => anyhow::bail!("Unknown verification suite {name}"),
    };
    let expected = cases::checked(suite)?;
    let observed = report["cases"].as_array().context("No measured cases")?;
    let mut remaining = report["remaining"].as_array().cloned().unwrap_or_default();
    let mut identity = BTreeMap::new();
    ensure!(
        observed.len() == expected.len() && !observed.is_empty(),
        "Unexpected case count"
    );
    for (case, row) in expected.iter().zip(observed) {
        ensure!(
            row["id"] == case.id
                && row["name"] == case.name
                && row["package"] == case.package
                && row["target"] == case.target
                && row["source"] == case.source,
            "Different libtest coordinate {}",
            case.id
        );
        let path = row["artifact"]
            .as_str()
            .context("Missing libtest artifact")?;
        if !identity.contains_key(path) {
            identity.insert(path, digest(Path::new(path))?);
        }
        ensure!(
            identity
                .get(path)
                .is_some_and(|hash| &row["artifact_sha256"] == hash),
            "Replaced libtest executable {}",
            case.id
        );
        if row["state"] != "PASSED" {
            remaining.push(json!(case.id));
        }
    }
    if report["missing_source_scenarios"] != json!([]) {
        remaining.push(json!("Missing source obligations"));
    }
    match suite {
        Suite::Foundation => {
            if report["native_abi_layout"]["callback_fields"]
                .as_u64()
                .is_none_or(|n| n < 114)
                || report["native_abi_layout"]["cargo_events_sha256"]
                    != report["cargo_events_sha256"]
                || report["retired_paths"]["cargo_events_sha256"] != report["cargo_events_sha256"]
                || report["invariants_outside_registry"] != json!([])
                || report["retired_paths"]["cases"]
                    .as_array()
                    .is_none_or(Vec::is_empty)
            {
                remaining.push(json!(
                    "Missing current C/Rust ABI, public paths or invariants"
                ));
            }
        }
        Suite::Contracts => {
            if report["schema_codegen"]["state"] != "PASSED"
                || report["opcua_macro_compile"]["state"] != "PASSED"
                || report["sort_ownership"]["cargo_events_sha256"] != report["cargo_events_sha256"]
            {
                remaining.push(json!("Missing directional, sorting or OPC UA evidence"));
            }
        }
        Suite::Schema => {}
        _ => {
            if let Err(error) = external(name, &report["external"]) {
                remaining.push(json!(error.to_string()));
            }
        }
    }
    Ok(
        json!({"remaining":remaining,"coverage":if remaining.is_empty(){"complete"}else{"incomplete"}}),
    )
}
