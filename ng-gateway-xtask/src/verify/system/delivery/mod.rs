//! Correlate real system delivery with the same installed plugin and compiled Core as the case suite.
use super::live::SystemRun;
use crate::verify::{
    abi::digest,
    broker::Broker,
    browser::{Browser, Selection},
    cargo, cases,
    evidence::valid_hash,
    execution::{CommandSpec, RunContext},
    gateway::{
        mapping::round,
        workbook::{self, Input},
    },
    native_cases::ACK_CORE,
    peer::Peer,
    peers::{self, modbus, prepare::Protocol, runtime::Runtime, Audience, NATIVE_BROKER},
    terminal::{self, TerminalState},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    env::consts,
    fs,
    path::Path,
    time::Duration,
};

const GENERATION_MARKER: &str = "OBSERVED_STEP3_GEN_SWITCH_E2E";
const ACK_MARKER: &str = "OBSERVED_CORE_THINGSBOARD_C_ABI";
const CORE: &str = "ng-gateway-core";

#[derive(Clone, Copy)]
enum Probe {
    Generation,
    Puback,
}

impl Probe {
    const ALL: [Self; 2] = [Self::Generation, Self::Puback];

    fn name(self) -> &'static str {
        match self {
            Self::Generation=>"northward::extension::tests::native_instance::actual_step3_generation_switch_ingress_forwarder_native_peer_readback",
            Self::Puback=>ACK_CORE,
        }
    }

    fn review<'a>(self, body: &'a str, image: &str) -> AnyhowResult<&'a str> {
        let mut observations = body.lines().filter(|line| line.starts_with("OBSERVED_"));
        let row = observations.next().context("Missing native MQTT witness")?;
        ensure!(
            observations.next().is_none(),
            "Repeated native MQTT witness"
        );
        let fields = row.split('\t').collect::<Vec<_>>();
        match self {
            Self::Puback => {
                let [ACK_MARKER, sha, application, "1", "registered-persisted-image-and-app", "zero-before-puback", "one-after-puback", "joined-stop-and-repeated-stop"] =
                    fields.as_slice()
                else {
                    anyhow::bail!("Incomplete native confirmation or shutdown")
                };
                ensure!(
                    *sha == image && application.parse::<i32>()? > 0,
                    "Wrong PUBACK image or application"
                );
            }
            Self::Generation => {
                let [GENERATION_MARKER, sha, before, after, old, new, first, second] =
                    fields.as_slice()
                else {
                    anyhow::bail!("No generation switch")
                };
                let key = |field: &str, prefix: &str| -> AnyhowResult<(u64, u64)> {
                    let (index, generation) = field
                        .strip_prefix(prefix)
                        .and_then(|v| v.split_once(':'))
                        .context("Missing generation key")?;
                    Ok((index.parse()?, generation.parse()?))
                };
                let count = |field: &str, prefix: &str| -> AnyhowResult<u64> {
                    Ok(field
                        .strip_prefix(prefix)
                        .context("Unexpected generation field")?
                        .parse()?)
                };
                let (slot, generation) = key(before, "old_key=")?;
                let (next, advanced) = key(after, "new_key=")?;
                let original = count(first, "acks_v1=")?;
                ensure!(
                    sha.strip_prefix("checksum=") == Some(image)
                        && slot == next
                        && advanced > generation
                        && count(new, "new_cfg_epoch=")? > count(old, "old_cfg_epoch=")?
                        && original >= 2
                        && count(second, "acks_v2=")?
                            .checked_sub(original)
                            .is_some_and(|additional| additional >= 2),
                    "Wrong generation, application image or acknowledgement count"
                );
            }
        }
        Ok(row)
    }
}

fn native(
    root: &Path,
    base: &Path,
    program: &Path,
    image: &Path,
    peer: &Peer,
    scope: &RunContext,
) -> AnyhowResult<Value> {
    let core = digest(program)?;
    let hash = digest(image)?;
    let mut executions = BTreeMap::new();
    for probe in Probe::ALL {
        let name = probe.name();
        let dir = base.join(match probe {
            Probe::Generation => "generation",
            Probe::Puback => "puback",
        });
        fs::create_dir(&dir)?;
        let mut spec = CommandSpec::new(program, &root.join(CORE), Duration::from_secs(180))?;
        spec.command()
            .env("NG_TEST_THINGSBOARD_IMAGE", image)
            .args([
                name,
                "--exact",
                "--ignored",
                "--test-threads=1",
                "--show-output",
            ]);
        let observed = match probe {
            Probe::Generation => Broker::inspect(&dir.join("broker"), NATIVE_BROKER, scope)?
                .serve(scope, |session| {
                    session.ready(scope)?;
                    spec.command().env(
                        "NG_TEST_THINGSBOARD_MQTT_PORT",
                        session.address.port().to_string(),
                    );
                    spec.run(scope, &dir.join("command"), &[])
                })?,
            Probe::Puback => peers::held_puback(peer, &dir, scope, spec)?,
        };
        observed
            .require_success()
            .with_context(|| format!("Failed real MQTT case {name}"))?;
        let log = observed
            .log
            .as_ref()
            .context("Missing native delivery output")?;
        let text = terminal::log(&log.path)?;
        ensure!(
            cases::passed(&text, name)
                && digest(&log.path)? == log.sha256
                && digest(image)? == hash
                && digest(program)? == core,
            "Changed native delivery inputs or missing test {name}"
        );
        let row = probe.review(&text, &hash)?;
        executions.insert(name, json!({"observation":row,"process":observed}));
    }
    Ok(
        json!({"executed":executions.len(),"cases":executions,"core_sha256":core,"image_sha256":hash,"broker":NATIVE_BROKER}),
    )
}

pub(super) fn review(verified: &Value, cohort: &Value) -> AnyhowResult<()> {
    let mqtt = &verified["thingsboard_mosquitto"];
    let image = mqtt["image_sha256"]
        .as_str()
        .context("No native application image")?;
    let tests = mqtt["cases"]
        .as_object()
        .context("No actual native delivery tests")?;
    ensure!(
        mqtt["broker"] == NATIVE_BROKER
            && valid_hash(&mqtt["core_sha256"])
            && valid_hash(&mqtt["image_sha256"])
            && ["dylib", "so"]
                .iter()
                .any(|suffix| cohort[format!("libng_plugin_thingsboard.{suffix}")] == image)
            && tests.len() == Probe::ALL.len()
            && mqtt["executed"] == tests.len(),
        "Wrong delivery release, broker or case selection"
    );
    let mut program = None;
    for probe in Probe::ALL {
        let item = tests
            .get(probe.name())
            .context("Missing native delivery case")?;
        let marker = item["observation"]
            .as_str()
            .context("No native observation")?;
        ensure!(probe.review(marker, image)? == marker, "Extra MQTT output");
        let process = &item["process"];
        let args = Vec::<String>::deserialize(&process["argv"])?;
        ensure!(
            args.len() == 6
                && !args[0].is_empty()
                && args[1..]
                    == [
                        probe.name(),
                        "--exact",
                        "--ignored",
                        "--test-threads=1",
                        "--show-output"
                    ]
                && program
                    .replace(args[0].clone())
                    .is_none_or(|prior| prior == args[0])
                && TerminalState::read_command(process)? == TerminalState::Passed
                && valid_hash(&process["log"]["sha256"])
                && valid_hash(&process["stderr"]["sha256"]),
            "Unrelated or unsuccessful native delivery invocation"
        );
    }
    Ok(())
}

pub(super) fn bind(report: &Value) -> AnyhowResult<()> {
    let verified = &report["external"]["verified"];
    let mapped = &verified["mapped_latest_recovery"];
    let toolchain = report["toolchain"].as_str().context("No system compiler")?;
    workbook::verify_record(
        &mapped["workbooks"],
        &BTreeSet::from([Input::Dense {
            points: round::RECOVERY_POINTS,
        }]),
        toolchain,
    )?;
    ensure!(
        mapped["source_sha256"] == report["build"]["source_sha256"]
            && report["build"]["toolchain"] == toolchain,
        "Wrong system mapping source"
    );
    let core = &verified["thingsboard_mosquitto"]["core_sha256"];
    let binaries = report["component_cases"]
        .as_object()
        .context("No system delivery components")?;
    let mut selected = binaries
        .values()
        .filter(|case| case["package"] == CORE && case["target"] == "lib")
        .peekable();
    ensure!(
        selected.peek().is_some()
            && selected.all(|case| case["artifact_sha256"] == *core)
            && verified["kafka_pulsar_opcua_peer_readbacks"]["modbus_peer_sha256"]
                == report["references"]["prepared"][Protocol::Modbus.name()]["files"]
                    [modbus::DRIVER],
        "Mismatched delivery Core or Modbus peer"
    );
    Ok(())
}

pub(in crate::verify) fn exercise(job: &SystemRun<'_>) -> AnyhowResult<Value> {
    let refs = job
        .references
        .as_ref()
        .context("Missing delivery programs")?;
    let client = Browser::open(job.root, &job.work, job.scope)?;
    let monitor = client.execute(job.scope, Selection::Monitor, |cmd| {
        job.inputs.bind(cmd, &job.host)?;
        refs.bind(cmd, Protocol::Iec104)
    })?;
    let directory = job.work.join("runtime");
    fs::create_dir(&directory)?;
    let runtime = Runtime::prepare(job.root, &directory, job.scope, Audience::Delivery)?;
    let mut time = client.live(
        job.scope,
        &job.work,
        &job.peer,
        &runtime,
        Selection::BrokerTime,
        |cmd| {
            job.inputs.bind(cmd, &job.host)?;
            refs.bind(cmd, Protocol::Modbus)
        },
    )?;
    time["modbus_peer_sha256"] = json!(digest(&refs.file(Protocol::Modbus, modbus::DRIVER)?)?);
    runtime.verify()?;
    let owner = (CORE.into(), "lib".into());
    let targets = cargo::targets(
        job.root,
        &job.release.directory.join("cargo-metadata.stdout"),
        BTreeSet::from([owner.clone()]),
    )?;
    let units = cargo::artifacts(
        &job.release.events,
        &targets,
        &job.release.roots.intermediates.join("release/deps"),
        false,
    )?;
    let binary = units.get(&owner).context("No selected Core executable")?;
    let programs = BTreeMap::from([(binary.clone(), digest(binary)?)]);
    job.release.verify(&programs)?;
    let image = job.host.directory.join(format!(
        "libng_plugin_thingsboard.{}",
        consts::DLL_EXTENSION
    ));
    let mqtt = native(job.root, &job.work, binary, &image, &job.peer, job.scope)?;
    job.release.verify(&programs)?;
    let mapped = round::recover(job)?;
    let verified = json!({"mapped_latest_recovery":mapped,"monitor_browser_server_cursor":monitor,"kafka_pulsar_opcua_peer_readbacks":time,"thingsboard_mosquitto":mqtt});
    review(&verified, &json!(job.host.files))?;
    Ok(verified)
}

#[cfg(test)]
#[path = "../../../../tests/unit/core_delivery.rs"]
mod tests;
