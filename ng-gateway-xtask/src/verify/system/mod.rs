//! Join registration, executable ownership, real peer readbacks and process retirement.
use super::{
    abi::digest,
    broker,
    browser::{catalog::Case as BrowserCase, namespaces, Selection},
    cases::{self, Suite},
    evidence::{read_json, valid_hash},
    execution::ProcessOutcome,
    foundation,
    gateway::mapping::round,
    lifecycle::{
        abort, installation as lifecycle_installation,
        manager::{self, Installation, Manager},
    },
    peers::{prepare::inspect_report, runtime::observed, Audience},
    terminal::{ExitPolicy, ProcessFacts, TerminalState},
};
use crate::sdk::qualification::Delivery;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

pub(super) mod acquisition;
pub(super) mod cohort;
pub(super) mod compiler;
pub(super) mod delivery;
pub(super) mod inputs;
pub(super) mod live;

pub(crate) const DRIVERS: [&str; 10] = [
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
pub(crate) const PLUGINS: [&str; 4] = ["kafka", "opcua_server", "pulsar", "thingsboard"];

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

pub(super) const BROWSER_CASES: u64 = 90;
pub(super) const BROWSER_FILES: usize = 37;

/// Compare the actual Playwright result stream with independent live discovery.
pub(super) fn browser(path: &Path, expected: u64, declared: &Path) -> AnyhowResult<Value> {
    ensure!(expected > 0, "Missing expected journeys");
    let original = digest(path)?;
    let report: Value = read_json(path)?;
    let stats = &report["stats"];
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
                    let mut proof = serde_json::to_value(BrowserCase::observed(spec, test)?)?;
                    proof["status"] = outcomes[0]["status"].clone();
                    proof["retry"] = outcomes[0]["retry"].clone();
                    ensure!(
                        !id.is_empty()
                            && outcomes[0]["retry"] == 0
                            && executed.insert(id, proof).is_none(),
                        "Repeated or retried Playwright journey {id}"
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

    ensure!(
        digest(path)? == original,
        "Playwright output changed during review"
    );
    {
        ensure!(
            declared != path
                && declared.canonicalize()? == declared
                && path.canonicalize()? == path,
            "Substituted Playwright discovery"
        );
        let listing_sha = digest(declared)?;
        let listing: Value = read_json(declared)?;
        ensure!(
            listing["errors"] == json!([]),
            "Failed Playwright discovery"
        );
        let mut pending = vec![&listing];
        let mut seen = BTreeMap::new();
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
                    let [test] = spec["tests"]
                        .as_array()
                        .context("Missing discovered test")?
                        .as_slice()
                    else {
                        anyhow::bail!("Multiple projects for {id}")
                    };
                    let selected = BrowserCase::observed(spec, test)?;
                    ensure!(
                        test["expectedStatus"] == "passed"
                            && test["results"] == json!([])
                            && row["project_id"] == test["projectId"]
                            && row["project_name"] == test["projectName"]
                            && seen.insert(id, selected).is_none()
                            && ["file", "line", "column", "title"]
                                .iter()
                                .all(|&k| row[k] == spec[k]),
                        "Repeated or substituted journey: {id}"
                    );
                }
            }
        }
        ensure!(
            seen.len() == executed.len() && digest(declared)? == listing_sha,
            "Extra journeys not in the current checkout"
        );
        Ok(
            json!({"executed":actual,"stats":stats,"report_sha256":original,"journeys":executed,"inventory_sha256":listing_sha,"discovery":{"cases":seen,"report_sha256":listing_sha}}),
        )
    }
}

fn collection(root: &Path, verified: &Value, files: &Value) -> AnyhowResult<()> {
    Selection::Installation.review(root, &verified["native_host_installation"])?;
    Selection::OpcuaWindow.review(root, &verified["opcua_read_window"])?;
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
    let counts = [
        &samples["initial"],
        &samples["after_write"],
        &samples["after_restart"],
    ];
    let [a, b, c] = counts.map(|n| n.as_u64().context("Missing SDK telemetry count"));
    Delivery::verify(
        &serde_json::from_value(samples["deliveries"].clone())?,
        [a?, b?, c?],
    )?;
    ensure!(
        files["ng-gateway-bin"] == external["host_sha256"]
            && external["physical_writes"] == 1
            && external["same_sqlite_file"] == true
            && external["same_operation_on_replay"] == true
            && external["broker_acknowledged"] == true
            && external["broker_confirmations"]
                .as_u64()
                .is_some_and(|n| n >= 3 * broker::SDK_SAMPLE)
            && samples["attribute_scopes"] == json!({"client":12,"shared":13,"server":14}),
        "Unconfirmed attribute, replay or installed driver readback"
    );
    Ok(())
}

fn delivery(root: &Path, verified: &Value) -> AnyhowResult<()> {
    Selection::Monitor.review(root, &verified["monitor_browser_server_cursor"])?;
    let brokers = &verified["kafka_pulsar_opcua_peer_readbacks"];
    Selection::BrokerTime.review(root, brokers)?;
    hashes(brokers, &["modbus_peer_sha256"])?;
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
            route["final_points"] == round::RECOVERY_POINTS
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
    lifecycle_installation::verify(native)?;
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
    abort::verify(
        recovery,
        native["products"]["host"]
            .as_str()
            .context("Missing normal host")?,
    )?;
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
    Ok(())
}

pub(super) fn external(
    root: &Path,
    suite: Suite,
    report: &Value,
    manager: Option<Manager<'_>>,
) -> AnyhowResult<()> {
    let (name, roles) = live::owner(suite)?;
    ensure!(
        manager.is_some() == matches!(suite, Suite::Lifecycle),
        "Wrong service manager scope"
    );
    ensure!(report["suite"] == name, "Mismatched external suite");
    if let Some(audience) = roles {
        inspect_report(
            root,
            audience,
            &report["references"],
            report["verifier_sha256"]
                .as_str()
                .context("Missing current system verifier")?,
        )?;
        if matches!(suite, Suite::Collection) {
            ensure!(
                report["references"]
                    == report["external"]["verified"]["acquisition_protocol_peers"]["references"],
                "Different collection programs"
            );
        } else {
            delivery::bind(report)?;
        }
    }
    let raw = &report["external"];
    let verified = &raw["verified"];
    cohort::review(
        root,
        raw,
        &report["build_id"],
        Some(report["ui_tree"].as_str().context("Missing UI tree")?),
    )?;
    match suite {
        Suite::Collection => {
            collection(root, verified, &raw["cohort"])?;
            acquisition::review(
                root,
                verified,
                &raw["cohort"],
                &report["compiler_receipt"],
                report["verification_peer_sha256"]
                    .as_str()
                    .context("No collection verifier")?,
                false,
            )?;
            observed::verify(
                root,
                Audience::Collection,
                &verified["opcua_read_window"],
                false,
            )?;
        }
        Suite::Delivery => {
            delivery(root, verified)?;
            delivery::review(verified, &raw["cohort"])?;
            observed::verify(
                root,
                Audience::Delivery,
                &verified["kafka_pulsar_opcua_peer_readbacks"],
                false,
            )?;
        }
        Suite::Lifecycle => {
            lifecycle(verified)?;
            let products = &verified["native_installation"]["products"];
            let members = &raw["cohort"];
            ensure!(
                products["host"] == members["ng-gateway-bin"]
                    && [
                        ("image", "libng_driver_modbus."),
                        ("thingsboard", "libng_plugin_thingsboard.")
                    ]
                    .into_iter()
                    .all(
                        |(key, prefix)| members.as_object().is_some_and(|files| files
                            .iter()
                            .any(|(name, sha)| name.starts_with(prefix) && *sha == products[key]))
                    ),
                "Native recovery belongs to an unrelated release"
            );
            let installation = Installation {
                owner: manager.context("Missing selected service manager")?,
                host: members["ng-gateway-bin"]
                    .as_str()
                    .context("Missing lifecycle host")?,
                validator: report["xsd_validator_sha256"]
                    .as_str()
                    .context("Missing lifecycle validator")?,
                runner: report["verification_peer_sha256"]
                    .as_str()
                    .filter(|_| valid_hash(&report["verification_peer_sha256"]))
                    .context("Missing lifecycle peer")?,
            };
            ensure!(
                verified["abort_recovery"]["validator_sha256"] == installation.validator,
                "Abort recovery used a different validator"
            );
            manager::verify(root, &verified["systemd"], installation)?;
        }
        Suite::Contracts | Suite::Schema | Suite::Foundation => {
            anyhow::bail!("Expected external system suite")
        }
    }
    Ok(())
}

pub(super) fn registered(suite: Suite, report: &Value) -> AnyhowResult<()> {
    let (name, _) = live::owner(suite)?;
    ensure!(report["suite"] == name, "Wrong system report for {name}");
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
        let process = ProcessOutcome::deserialize(&row["process"])
            .with_context(|| format!("Unrecorded process for {}", case.id))?;
        let program = row["artifact"].as_str().context("Missing system program")?;
        process.successful_case(program, &case.id, case.name)?;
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
    Selection::Full.review(root, data)?;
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
            && receipts.len() as u64 == BROWSER_CASES
            && data["executed"] == receipts.len()
            && data["stats"]["expected"] == receipts.len()
            && files.len() == BROWSER_FILES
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
    inspect_report(
        root,
        Audience::Browser,
        &data["references"],
        data["verifier_sha256"]
            .as_str()
            .context("Missing browser verifier")?,
    )?;
    ensure!(
        data["namespaces"] == json!(namespaces::expected())
            && valid_hash(&data["workbook_peer_sha256"])
            && valid_hash(&data["collection_sha256"])
            && valid_hash(&data["logix"]["manifest_sha256"])
            && valid_hash(&data["iec_tls"]["openssl_sha256"])
            && TerminalState::deserialize(&data["state"])? == TerminalState::Passed
            && ProcessFacts::deserialize(&data["process"])?.verdict(ExitPolicy::Command)?
                == TerminalState::Passed,
        "Missing browser, namespace or independent programme evidence"
    );
    observed::verify(root, Audience::Browser, data, false)
}

pub(super) fn evaluate(
    suite: Suite,
    report: &Value,
    manager: Option<Manager<'_>>,
) -> AnyhowResult<Value> {
    let expected = cases::checked(suite)?;
    let observed = report["cases"].as_array().context("No measured cases")?;
    let mut remaining = match report.get("remaining") {
        Some(items) => items
            .as_array()
            .context("Malformed remaining case inventory")?
            .clone(),
        None => Vec::new(),
    };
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
            if report["invariants_outside_registry"] != json!([])
                || report["cargo_events_sha256"] != report["build"]["cargo_events_sha256"]
            {
                remaining.push(json!(
                    "Missing foundation invariants or mismatched compiler evidence"
                ));
            }
            if let Err(error) = foundation::inspect(
                &crate::workspace_root()?,
                report,
                &report["build"]["cargo_events_sha256"],
                &report["consumer_libraries"],
                &report["build"]["toolchain"],
            ) {
                remaining.push(json!(format!("Foundation evidence: {error:#}")));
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
        Suite::Lifecycle | Suite::Collection | Suite::Delivery => {
            if let Err(error) = external(&crate::workspace_root()?, suite, report, manager) {
                remaining.push(json!(error.to_string()));
            }
        }
    }
    Ok(
        json!({"remaining":remaining,"coverage":if remaining.is_empty(){"complete"}else{"incomplete"}}),
    )
}
