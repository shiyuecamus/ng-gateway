//! Bind live acquisition tests to the actual Cargo units and their selected external peers.
use super::{compiler::CompiledUnit, live::SystemRun};
use crate::{
    architecture::workspace::Workspace,
    build_artifacts::is_sha256,
    sdk::staging::{self, Published},
    verify::{
        abi::digest,
        browser::{Browser, Selection},
        cargo, cases,
        execution::{build_jobs, storage::CargoRoots, CommandSpec, ProcessOutcome, RunContext},
        iec61850::{
            self,
            review::{self as iec61850_review, Collection},
            Basis,
        },
        peers::{
            modbus,
            prepare::{Prepared, Protocol, References},
            runtime::{
                observed::{self, Provisioned},
                Runtime,
            },
            Audience, Reference,
        },
        release::capture::{build_command, ReleaseSet},
        terminal::{self, ExitPolicy},
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    time::Duration,
};

#[cfg(test)]
#[path = "../../../../tests/unit/acquisition_receipts.rs"]
mod tests;

const TEST: &str = "reference_peer";

#[derive(Clone, Copy)]
enum Server {
    Native(Protocol, &'static str),
    Manual(Reference, usize),
}

struct Requirement {
    driver: &'static str,
    target: &'static str,
    tests: &'static [(&'static str, Server)],
}

const REQUIRED:&[Requirement]=&[
    Requirement{driver:"modbus",target:TEST,tests:&[("native_tcp_rtu_all_read_write_services_orders_aliases_complete_fields_and_stop",Server::Native(Protocol::Modbus,modbus::DRIVER))]},
    Requirement{driver:"iec104",target:TEST,tests:&[
        ("independent_lib60870_starts_transfers_and_closes_owned_runtime",Server::Native(Protocol::Iec104,"iec104-reference_peer")),
        ("independent_interrogation_preserves_monitoring_and_control_progress",Server::Native(Protocol::Iec104,"iec104-interrogation_peer")),
        ("independent_sbo_execute_and_cancel_preserve_distinct_native_services",Server::Native(Protocol::Iec104,"iec104-interrogation_peer")),
        ("it_connects_and_subscribes_asdu_and_sends_single_cmd",Server::Native(Protocol::Iec104,"iec104-reference_peer")),
        ("independent_extension_objects_preserve_complete_wire_fields",Server::Native(Protocol::Iec104,"iec104-reference_peer")),
    ]},
    Requirement{driver:"dnp3",target:TEST,tests:&[("independent_cpp_reports_aliases_sbo_direct_control_and_real_stop",Server::Native(Protocol::Dnp3,"opendnp3-peer"))]},
    Requirement{driver:"ethernet-ip",target:TEST,tests:&[
        ("independent_native_scalar_formats_and_direct_refusal_without_replay",Server::Native(Protocol::EthernetIp,"cip-counted-peer")),
        ("independent_direct_tag_unsigned_extremes_and_explicit_utf8",Server::Native(Protocol::EthernetIp,"cip-direct-peer")),
        ("independent_packed_bool_read_indices_and_wrong_storage_rejection",Server::Native(Protocol::EthernetIp,"cip-packed-peer")),
    ]},
    Requirement{driver:"cjt188",target:TEST,tests:&[("profiles_collect_aliases_or_fail_complete_record_without_false_quality_and_stop_joins_tcp",Server::Manual(Reference::Cjt188,9))]},
    Requirement{driver:"dlt645",target:TEST,tests:&[
        ("all_control_families_preserve_edition_reply_and_uncertainty_on_real_tcp",Server::Manual(Reference::Dlt645,7)),
        ("both_native_editions_keep_alias_collection_writes_actions_and_stop_on_real_tcp",Server::Manual(Reference::Dlt645,2)),
    ]},
    Requirement{driver:"s7",target:"lib",tests:&[("connection::reference_tests::snap7_real_collection_and_actions_preserve_native_memory_and_rejection",Server::Native(Protocol::S7,"snap7-peer"))]},
    Requirement{driver:"mc",target:"lib",tests:&[("connection::reference_tests::vendor_peer_actual_collection_writes_long_services_rejection_and_joined_shutdown",Server::Manual(Reference::Mc,5))]},
];

impl Requirement {
    fn unit(&self) -> (String, String) {
        (format!("ng-driver-{}", self.driver), self.target.to_owned())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Compilation {
    terminal: ProcessOutcome,
    units: BTreeMap<String, CompiledUnit>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    terminal: ProcessOutcome,
    peer_sha256: String,
    stdout_sha256: String,
    runtime: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Inventory {
    test_sha256: String,
    listing: ProcessOutcome,
    names: Vec<String>,
    tests: BTreeMap<String, Observation>,
}

fn compile(
    root: &Path,
    work: &Path,
    release: &ReleaseSet,
    run: &RunContext,
) -> AnyhowResult<Compilation> {
    let meta = release.directory.join("cargo-metadata.stdout");
    let keys = |integration: bool| {
        REQUIRED
            .iter()
            .filter(|r| (r.target == TEST) == integration)
            .map(Requirement::unit)
            .collect()
    };
    let linked = cargo::targets(root, &meta, keys(false))?;
    let deps = release.roots.intermediates.join("release/deps");
    let mut artifacts = cargo::artifacts(&release.events, &linked, &deps, false)?;
    let selected = cargo::targets(root, &meta, keys(true))?;
    ensure!(
        selected
            .iter()
            .all(|t| t.declaration["kind"] == json!(["test"])),
        "Different acquisition targets"
    );
    let products = work.join("driver-products");
    fs::create_dir(&products)?;
    let roots = CargoRoots::select(products, release.roots.intermediates.clone())?;
    let mut command = build_command(root, Duration::from_secs(7200))?;
    roots.configure(&mut command);
    command.command().args([
        "test",
        "--release",
        "--offline",
        "--locked",
        "-j",
        build_jobs(),
        "--test",
        TEST,
        "--no-run",
        "--message-format=json-render-diagnostics",
    ]);
    for unit in &selected {
        command.command().arg("-p").arg(&unit.package);
    }
    let process = command.run(run, &work.join("reference-compiler"), &[])?;
    process.require_success()?;
    let log = process
        .log
        .as_ref()
        .context("No acquisition compiler receipt")?;
    let raw = cargo::events(&log.path)?;
    artifacts.extend(cargo::artifacts(&raw, &selected, &deps, false)?);
    ensure!(
        artifacts.len() == REQUIRED.len() && digest(&log.path)? == log.sha256,
        "Changed acquisition tests"
    );
    let mut units = BTreeMap::new();
    for (targets, events) in [(&linked, &release.events), (&selected, &raw)] {
        for target in targets {
            let program = artifacts
                .get(&(target.package.clone(), target.target.clone()))
                .context("Missing selected reference test")?;
            let unit = CompiledUnit::capture(root, target, events, program)?;
            ensure!(
                units.insert(target.package.clone(), unit).is_none(),
                "Duplicate driver compiler role"
            );
        }
    }
    Ok(Compilation {
        terminal: process,
        units,
    })
}

struct DriverRun<'a> {
    root: &'a Path,
    work: &'a Path,
    refs: &'a References,
    runtime: &'a Runtime,
    scope: &'a RunContext,
}

impl DriverRun<'_> {
    fn observe(&self, requirement: &Requirement, unit: &CompiledUnit) -> AnyhowResult<Inventory> {
        let artifact = unit.program.as_path();
        let sha = digest(artifact)?;
        ensure!(sha == unit.sha256, "Different selected acquisition program");
        let dir = self.work.join(requirement.driver);
        fs::create_dir(&dir)?;
        let owner = self
            .root
            .join("ng-gateway-southward")
            .join(requirement.driver);
        let mut listing = CommandSpec::new(artifact, &owner, Duration::from_secs(10))?;
        listing
            .command()
            .args(["--list", "--ignored", "--format", "terse"]);
        let listed = listing.run(self.scope, &dir.join("inventory"), &[])?;
        listed.require_success()?;
        let listing = listed.log.as_ref().context("No protocol test inventory")?;
        let text = terminal::log(&listing.path)?;
        let names = text
            .lines()
            .map(|line| {
                line.strip_suffix(": test")
                    .map(str::to_owned)
                    .context("Invalid acquisition discovery row")
            })
            .collect::<AnyhowResult<Vec<_>>>()?;
        ensure!(
            digest(&listing.path)? == listing.sha256,
            "Acquisition discovery output changed"
        );
        let mut tests = BTreeMap::new();
        for &(name, server) in requirement.tests {
            ensure!(
                names.iter().any(|item| item == name),
                "Absent independent acquisition test {name}"
            );
            let mut test = CommandSpec::new(artifact, &owner, Duration::from_secs(360))?;
            test.command()
                .args([name, "--exact", "--ignored", "--test-threads=1"]);
            let source = match server {
                Server::Native(protocol, member) => {
                    self.refs.bind(test.command(), protocol)?;
                    self.refs.file(protocol, member)?
                }
                Server::Manual(role, _) => {
                    self.runtime.bind(test.command(), &[role])?;
                    self.root.join(role.script())
                }
            };
            let input = digest(&source)?;
            let process = test.run(self.scope, &dir.join(format!("live-{}", tests.len())), &[])?;
            process
                .require_success()
                .with_context(|| format!("Independent acquisition case {name}"))?;
            let raw = process
                .log
                .as_ref()
                .context("No independent test outcome")?;
            ensure!(
                cases::passed(&terminal::log(&raw.path)?, name)
                    && digest(&source)? == input
                    && digest(artifact)? == sha,
                "Changed inputs or missing test {name}"
            );
            let reports = match server {
                Server::Manual(role, expected) => {
                    let path = &process
                        .stderr
                        .as_ref()
                        .context("Missing independent launches")?
                        .path;
                    let reports = terminal::log(path)?
                        .lines()
                        .filter_map(|line| line.strip_prefix("NG_REFERENCE "))
                        .map(str::to_owned)
                        .collect::<Vec<_>>();
                    ensure!(reports.len() == expected, "Missing {role:?} activations");
                    reports
                }
                _ => Vec::new(),
            };
            ensure!(
                tests
                    .insert(
                        name.to_owned(),
                        Observation {
                            stdout_sha256: raw.sha256.clone(),
                            terminal: process,
                            peer_sha256: input,
                            runtime: reports
                        }
                    )
                    .is_none(),
                "Duplicate reference test"
            );
        }
        Ok(Inventory {
            test_sha256: sha,
            listing: listed,
            names,
            tests,
        })
    }
}

pub(in crate::verify) fn exercise(job: &SystemRun<'_>) -> AnyhowResult<Value> {
    let refs = job
        .references
        .as_ref()
        .context("Missing independent programs")?;
    let dir = job.work.join("runtime");
    fs::create_dir(&dir)?;
    let runtime = Runtime::prepare(job.root, &dir, job.scope, Audience::Collection)?;
    let browser = Browser::open(job.root, &job.work, job.scope)?;
    let init = browser.execute(job.scope, Selection::Installation, |cmd| {
        job.inputs.bind(cmd, &job.host)
    })?;
    let mut window = browser.execute(job.scope, Selection::OpcuaWindow, |cmd| {
        job.inputs.bind(cmd, &job.host)?;
        runtime.bind(cmd, &[Reference::OpcuaServer])
    })?;
    window["protocol_runtime"] = runtime.proof()?;
    observed::verify(job.root, Audience::Collection, &window, true)?;
    let compiler = compile(job.root, &job.work, &job.release, job.scope)?;
    let mut live = BTreeMap::new();
    let selection = DriverRun {
        root: job.root,
        work: &job.work,
        refs,
        runtime: &runtime,
        scope: job.scope,
    };
    for required in REQUIRED {
        refs.verify()?;
        let unit = compiler
            .units
            .get(&required.unit().0)
            .context("Missing driver test")?;
        live.insert(
            required.driver,
            serde_json::to_value(selection.observe(required, unit)?)?,
        );
    }
    let iec = job.work.join("iec61850");
    fs::create_dir(&iec)?;
    let report = iec61850::qualify(
        job.root,
        Basis::Collection {
            refs,
            host: &job.host,
            peer: &job.peer,
        },
        &iec,
        &job.root.join("target"),
        job.scope,
    )?;
    live.insert("iec61850", report);
    let sdk = Published::prepare(job.root, &job.work.join("sdk"), job.scope)?;
    let attributes = sdk.collection(
        &job.host.directory.join("ng-gateway-bin"),
        &job.inputs.modbus,
        &job.inputs.validator,
        job.scope,
    )?;
    let events = &compiler
        .terminal
        .log
        .as_ref()
        .context("Missing acquisition event stream")?
        .sha256;
    let checked = json!({"native_host_installation":init,"opcua_read_window":window,
        "acquisition_protocol_peers":{"cases":live,"cargo_events_sha256":events,"compiler":compiler,"references":refs.report()?,"remaining":[]},
        "external_driver_attribute_scopes":attributes});
    runtime.verify()?;
    review(
        job.root,
        &checked,
        &json!(job.host.files),
        &job.release.manifest,
        &job.peer.sha256,
        true,
    )?;
    Ok(checked)
}

#[derive(Deserialize)]
struct Linked<'a> {
    #[serde(borrow)]
    root: &'a Path,
    #[serde(borrow)]
    target: &'a Path,
    system_programs: BTreeMap<String, CompiledUnit>,
}

impl Compilation {
    fn verify(&self, root: &Path, release: &Linked<'_>, events: &str) -> AnyhowResult<()> {
        let process = &self.terminal;
        process.confirmed_exit(Path::new("reference-compiler"), ExitPolicy::Command)?;
        let [program, args @ ..] = process.argv.as_slice() else {
            anyhow::bail!("Missing acquisition compiler command")
        };
        let jobs = args
            .get(5)
            .map(String::as_str)
            .filter(|n| matches!(*n, "1" | "2"))
            .context("Invalid acquisition compiler budget")?;
        let mut names = REQUIRED
            .iter()
            .filter(|owner| owner.target == TEST)
            .map(|owner| owner.unit().0)
            .collect::<Vec<_>>();
        names.sort();
        let mut expected = vec![
            "test",
            "--release",
            "--offline",
            "--locked",
            "-j",
            jobs,
            "--test",
            TEST,
            "--no-run",
            "--message-format=json-render-diagnostics",
        ];
        for name in &names {
            expected.extend(["-p", name]);
        }
        ensure!(
            Path::new(program).is_absolute()
                && Path::new(program).ends_with("cargo")
                && process.cwd == release.root
                && args == expected
                && process
                    .log
                    .as_ref()
                    .is_some_and(|log| log.bytes > 0 && log.sha256 == events)
                && self.units.len() == REQUIRED.len(),
            "Wrong acquisition command, event stream or driver set"
        );
        let workspace = Workspace::load(root)?;
        let deps = release.target.join("release/deps");
        let mut programs = BTreeSet::new();
        for owner in REQUIRED {
            let (package, target) = owner.unit();
            let unit = self
                .units
                .get(&package)
                .with_context(|| format!("No compiler record for {package}"))?;
            unit.registered(root, &workspace, &package, &target, &deps)?;
            ensure!(
                programs.insert(&unit.program),
                "Repeated acquisition executable for {package}"
            );
            if target == "lib" {
                ensure!(
                    release.system_programs.get(&format!("{package}/{target}")) == Some(unit),
                    "Wrong shared Release program for {package}"
                );
            }
        }
        Ok(())
    }
}

impl Inventory {
    fn verify(&self, owner: &Requirement, host: &Path, unit: &CompiledUnit) -> AnyhowResult<()> {
        self.listing
            .confirmed_exit(Path::new("inventory"), ExitPolicy::Command)?;
        let executable = unit.program.to_str().context("Invalid libtest path")?;
        let cwd = host.join("ng-gateway-southward").join(owner.driver);
        let mut hash = Sha256::new();
        let mut bytes = 0u64;
        let mut listed = BTreeSet::new();
        for name in &self.names {
            ensure!(
                !name.is_empty() && !name.contains(['\r', '\n']) && listed.insert(name.as_str()),
                "Ambiguous acquisition discovery for {}",
                owner.driver
            );
            hash.update(name.as_bytes());
            hash.update(b": test\n");
            bytes += name.len() as u64 + 7;
        }
        let inventory = hex::encode(hash.finalize());
        ensure!(
            self.listing.argv == [executable, "--list", "--ignored", "--format", "terse"]
                && self.listing.cwd == cwd
                && self.test_sha256 == unit.sha256
                && self
                    .listing
                    .log
                    .as_ref()
                    .is_some_and(|log| log.sha256 == inventory && log.bytes == bytes)
                && self.tests.len() == owner.tests.len(),
            "Changed acquisition discovery or executable for {}",
            owner.driver
        );
        for (ordinal, &(name, _)) in owner.tests.iter().enumerate() {
            let record = self
                .tests
                .get(name)
                .with_context(|| format!("Missing acquisition test {name}"))?;
            let command = &record.terminal;
            command.confirmed_exit(Path::new(&format!("live-{ordinal}")), ExitPolicy::Command)?;
            ensure!(
                listed.contains(name)
                    && command.cwd == cwd
                    && command.argv
                        == [executable, name, "--exact", "--ignored", "--test-threads=1"]
                    && command
                        .log
                        .as_ref()
                        .is_some_and(|log| log.sha256 == record.stdout_sha256 && log.bytes > 0)
                    && is_sha256(&record.peer_sha256),
                "Invalid release protocol test {name}"
            );
        }
        Ok(())
    }
}

pub(super) fn review(
    root: &Path,
    verified: &Value,
    cohort: &Value,
    manifest: &Value,
    peer: &str,
    local: bool,
) -> AnyhowResult<()> {
    let acquisition = &verified["acquisition_protocol_peers"];
    let actual = acquisition["cases"]
        .as_object()
        .context("No live protocol cases")?;
    let refs = BTreeMap::<Protocol, Prepared>::deserialize(&acquisition["references"]["prepared"])?;
    let runtime = Provisioned::deserialize(&verified["opcua_read_window"]["protocol_runtime"])?;
    let release = Linked::deserialize(manifest)?;
    let compiler = Compilation::deserialize(&acquisition["compiler"])?;
    compiler.verify(
        root,
        &release,
        acquisition["cargo_events_sha256"]
            .as_str()
            .context("Missing acquisition compiler hash")?,
    )?;
    ensure!(
        acquisition["remaining"]
            .as_array()
            .is_some_and(Vec::is_empty)
            && actual.len() == REQUIRED.len() + 1
            && actual
                .keys()
                .map(String::as_str)
                .eq(super::DRIVERS.into_iter().filter(|name| *name != "opcua")),
        "Incomplete acquisition owner set"
    );
    for owner in REQUIRED {
        let summary = Inventory::deserialize(
            actual
                .get(owner.driver)
                .with_context(|| format!("Missing {} acquisition reference", owner.driver))?,
        )
        .with_context(|| format!("Invalid {} acquisition receipt", owner.driver))?;
        let unit = compiler
            .units
            .get(&owner.unit().0)
            .context("Missing acquisition program")?;
        summary.verify(owner, release.root, unit)?;
        for &(name, server) in owner.tests {
            let row = summary
                .tests
                .get(name)
                .context("Missing checked protocol test")?;
            match server {
                Server::Native(protocol, member) => ensure!(
                    row.runtime.is_empty()
                        && refs
                            .get(&protocol)
                            .and_then(|prepared| prepared.files.get(member))
                            == Some(&row.peer_sha256),
                    "Changed native observer for {name}"
                ),
                Server::Manual(role, expected) => {
                    ensure!(
                        row.peer_sha256 == digest(&root.join(role.script()))?
                            && row.runtime.len() == expected,
                        "Missing manual program for {name}"
                    );
                    for report in &row.runtime {
                        runtime.loaded(role, report, local)?;
                    }
                }
            }
        }
    }
    let iec = actual
        .get("iec61850")
        .context("Missing IEC qualification")?;
    let programs = &refs
        .get(&Protocol::Iec61850)
        .context("Missing prepared IEC applications")?
        .files;
    let selected = Collection {
        programs,
        cohort: BTreeMap::deserialize(cohort)?,
    };
    iec61850_review::verify(root, iec, peer, Some(selected))?;
    staging::verify_collection(root, &verified["external_driver_attribute_scopes"], peer)
}
