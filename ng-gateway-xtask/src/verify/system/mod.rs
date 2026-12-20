//! Join registration, executable ownership, real peer readbacks and process retirement.
use super::{
    abi::digest,
    broker,
    browser::{namespaces, Selection},
    cases::{self, CaseState, Suite},
    evidence::valid_hash,
    foundation,
    gateway::mapping::round,
    lifecycle::{
        abort, installation as lifecycle_installation,
        manager::{self, Installation, Manager},
    },
    peers::{prepare::inspect_report, runtime::observed, Audience},
    qualification::Coverage,
    terminal::TerminalState,
};
use crate::sdk::qualification::Delivery;
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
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

/// Management revisions are positive SQLite integers transmitted as canonical decimal strings.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(try_from = "&str")]
pub(crate) struct Revision(i64);

impl TryFrom<&str> for Revision {
    type Error = AnyhowError;
    fn try_from(raw: &str) -> AnyhowResult<Self> {
        ensure!(
            !raw.starts_with('0') && raw.bytes().all(|b| b.is_ascii_digit()),
            "Noncanonical configuration revision"
        );
        Ok(Self(
            raw.parse()
                .context("Configuration revision outside SQLite range")?,
        ))
    }
}

#[derive(Deserialize, Eq, PartialEq)]
#[serde(variant_identifier, rename_all = "lowercase")]
enum ConfigurationState {
    Pending,
    Activating,
    Active,
    Disabled,
    Failed,
}

impl Revision {
    pub(crate) fn active(state: &Value, desired: &Value, applied: &Value) -> AnyhowResult<Self> {
        let requested = Self::deserialize(desired)?;
        ensure!(
            ConfigurationState::deserialize(state)? == ConfigurationState::Active
                && Self::deserialize(applied)? == requested,
            "The desired revision is not active"
        );
        Ok(requested)
    }

    /// The physical workload actor publishes the same channel projection for both host roles.
    pub(super) fn channel(record: &Value) -> AnyhowResult<Self> {
        ensure!(
            record.get("lastError").is_none_or(Value::is_null),
            "Active channel contains an activation failure"
        );
        Self::active(
            &record["state"],
            &record["desiredRevision"],
            &record["appliedRevision"],
        )
    }

    pub(super) fn immediately_precedes(self, next: Self) -> bool {
        self.0.checked_add(1) == Some(next.0)
    }
}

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

/// A system terminal is published only after the compiler and live observations have closed.
#[derive(Deserialize)]
struct Completion {
    schema_version: u8,
    state: TerminalState,
    coverage: Coverage,
    remaining: Vec<String>,
}

impl Completion {
    fn verify(report: &Value) -> AnyhowResult<()> {
        let result = Self::deserialize(report).context("Missing system terminal")?;
        ensure!(
            result.schema_version == 2
                && result.state == TerminalState::Passed
                && result.coverage == Coverage::Complete
                && result.remaining.is_empty()
                && valid_hash(&report["build_id"])
                && ["external_signal", "diagnostic", "cleanup_error", "failure"]
                    .iter()
                    .all(|key| report.get(*key).is_none()),
            "Failed or incomplete system terminal"
        );
        Ok(())
    }
}

/// The producer, CI and browser check the same on-disk contract against their own inputs.
pub(super) fn review(
    root: &Path,
    suite: Suite,
    report: &Value,
    inputs: &Value,
    manager: Option<Manager<'_>>,
) -> AnyhowResult<()> {
    Completion::verify(report)?;
    compiler::compilation(root, suite, report, inputs)?;
    external(root, suite, report, manager)
}

fn external(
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
            lifecycle_installation::verify(&verified["native_installation"])?;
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
            abort::verify(&verified["abort_recovery"], installation.host)?;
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
    ensure!(
        files.len() == BROWSER_FILES
            && Vec::<String>::deserialize(&data["files"])?
                .into_iter()
                .eq(files),
        "Incomplete Playwright inventory"
    );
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
            && valid_hash(&data["iec_tls"]["openssl_sha256"]),
        "Missing browser, namespace or independent programme evidence"
    );
    observed::verify(root, Audience::Browser, data, false)
}

pub(super) fn evaluate(
    suite: Suite,
    report: &Value,
    manager: Option<Manager<'_>>,
) -> AnyhowResult<Vec<Value>> {
    // The local producer already checked the Rust declarations before invocation.
    // Replay the registered coordinates here without parsing the same sources again.
    let expected = cases::registered(suite);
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
        if CaseState::deserialize(&row["state"])? != CaseState::Passed {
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
            if !matches!(
                TerminalState::deserialize(&report["schema_codegen"]["state"]),
                Ok(TerminalState::Passed)
            ) || !matches!(
                TerminalState::deserialize(&report["opcua_macro_compile"]["state"]),
                Ok(TerminalState::Passed)
            ) || report["sort_ownership"]["cargo_events_sha256"] != report["cargo_events_sha256"]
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
    Ok(remaining)
}
