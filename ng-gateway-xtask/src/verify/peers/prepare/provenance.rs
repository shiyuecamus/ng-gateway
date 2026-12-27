//! Review the original protocol builds while their outputs are present and again off-host.
use super::{
    iec61850::{self, review as iec61850_review},
    modbus, native, Protocol, Record, Target,
};
use crate::{
    build_artifacts::is_sha256,
    verify::{
        abi::digest,
        evidence::valid_hash,
        execution::ProcessOutcome,
        peers::source::{Pin, Step},
        terminal::ExitPolicy,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::BTreeMap, path::Path};

/// The Git worktree is checked on both sides of each build. Only the original
/// archive stream may identify the source used for compilation.
fn from_git(build: &Value, pin: Pin, middle: &[&str]) -> AnyhowResult<Vec<Step>> {
    const ACQUIRE: &[&str] = &[
        "init",
        "fetch",
        "checkout",
        "rev-parse",
        "rev-parse",
        "status",
        "archive",
    ];
    const RECHECK: &[&str] = &["rev-parse", "rev-parse", "status"];
    let steps = commands(build, &[ACQUIRE, middle, RECHECK].concat())?;
    ensure!(
        build["source"] == json!(pin),
        "Different reference repository or revision"
    );
    for step in &steps {
        let command = &step.terminal;
        let args = &command.argv;
        match step.name.as_str() {
            "fetch" => ensure!(
                args.iter()
                    .rev()
                    .take(2)
                    .map(String::as_str)
                    .eq([pin.commit, pin.repository]),
                "Unregistered Git fetch"
            ),
            "archive" => ensure!(
                args.iter()
                    .rev()
                    .take(2)
                    .map(String::as_str)
                    .eq([pin.commit, "--format=tar"])
                    && command
                        .log
                        .as_ref()
                        .is_some_and(|s| s.bytes > 0 && build["archive_sha256"] == s.sha256),
                "Unbound reference archive"
            ),
            "status" => ensure!(
                command.log.as_ref().is_some_and(|s| s.bytes == 0),
                "Dirty reference checkout"
            ),
            _ => {}
        }
    }
    Ok(steps)
}

fn commands(build: &Value, expected: &[&str]) -> AnyhowResult<Vec<Step>> {
    let steps = Vec::<Step>::deserialize(&build["steps"])?;
    Step::verify(&steps, expected)?;
    Ok(steps)
}

fn archive(build: &Value, url: &str, sha: &str, expected: &[&str]) -> AnyhowResult<Vec<Step>> {
    let steps = commands(build, expected)?;
    let download = steps.first().context("Missing reference download")?;
    ensure!(
        build["source"] == url
            && build["archive_sha256"] == sha
            && download.terminal.argv.last().is_some_and(|s| s == url),
        "Unregistered reference download or archive"
    );
    Ok(steps)
}

fn library(build: &Value, version: &str, license: &str) -> AnyhowResult<()> {
    ensure!(
        build["version"] == version
            && build["license_sha256"] == license
            && valid_hash(&build["library_sha256"])
            && build["compiler"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty()),
        "Different reference release, compiler, library or license"
    );
    Ok(())
}

fn startup(role: Protocol, app: &str, item: &Value, output: &Path) -> AnyhowResult<()> {
    let startup = &item["startup"];
    let (terminal, stem, policy) = match role {
        Protocol::Modbus => {
            ensure!(
                startup["library"] == modbus::VERSION && u16::deserialize(&startup["port"])? != 0,
                "Unexpected libmodbus readiness"
            );
            (&startup["termination"], "ready", ExitPolicy::Reference)
        }
        Protocol::Iec104 => (startup, "startup", ExitPolicy::Service),
        Protocol::Dnp3 | Protocol::S7 => (startup, "preflight", ExitPolicy::Command),
        Protocol::Iec61850 | Protocol::EthernetIp => {
            anyhow::bail!("Startup belongs to a separate protocol scope")
        }
    };
    let process = ProcessOutcome::deserialize(terminal)?;
    process.confirmed_exit(Path::new(stem), policy)?;
    let [program, arguments @ ..] = process.argv.as_slice() else {
        anyhow::bail!("Missing startup executable")
    };
    let valid = match (role, arguments) {
        (Protocol::Modbus, []) => true,
        (Protocol::Iec104, [port, mode]) if mode == "1" => port.parse::<u16>()? != 0,
        (Protocol::S7 | Protocol::Dnp3, [port]) => port.parse::<u16>()? != 0,
        _ => false,
    };
    ensure!(
        Path::new(program) == output && valid && process.log.as_ref().is_some_and(|s| s.bytes > 0),
        "Unbound or empty reference startup for {app}"
    );
    Ok(())
}

impl Record {
    /// Reconstruct the program-to-fixture assignment without consulting the submitted file names.
    pub(super) fn provenance(&self, root: &Path, target: Target) -> AnyhowResult<()> {
        let build = &self.build;
        let (steps, fixtures, link) = match self.protocol {
            Protocol::Modbus => {
                library(build, modbus::VERSION, modbus::LICENSE)?;
                let steps = archive(
                    build,
                    &modbus::release_url(),
                    modbus::ARCHIVE,
                    &[
                        "download",
                        "configure",
                        "compile-library",
                        "cc-version",
                        "compile-application",
                        "compile-application",
                    ],
                )?;
                let apps = BTreeMap::from([
                    (modbus::gateway(), modbus::HOST_SOURCE.to_owned()),
                    (modbus::DRIVER.to_owned(), modbus::DRIVER_SOURCE.to_owned()),
                ]);
                (steps, apps, "compile-application")
            }
            Protocol::Iec104 => {
                library(build, "2.4.1", native::IEC104_LICENSE)?;
                let steps = from_git(
                    build,
                    native::IEC104,
                    &[
                        "version",
                        "configure",
                        "compile-lib60870",
                        "compile-iec104",
                        "compile-iec104",
                        "compile-iec104",
                    ],
                )?;
                let apps = ["reference_peer", "interrogation_peer", "cadence_peer"]
                    .into_iter()
                    .map(|name| {
                        (
                            format!("iec104-{name}"),
                            format!("ng-gateway-protocols/iec104/tests/fixtures/{name}.c"),
                        )
                    })
                    .collect();
                (steps, apps, "compile-iec104")
            }
            Protocol::Dnp3 => {
                library(build, "3.1.2", native::DNP3_LICENSE)?;
                native::check_headers(&build["headers"])?;
                let steps = from_git(
                    build,
                    native::DNP3,
                    &[
                        "version",
                        "download",
                        "download",
                        "download",
                        "configure",
                        "compile-opendnp3",
                        "link-peer",
                    ],
                )?;
                (
                    steps,
                    BTreeMap::from([("opendnp3-peer".to_owned(), native::DNP3_FIXTURE.to_owned())]),
                    "link-peer",
                )
            }
            Protocol::S7 => {
                library(build, "1.4.2", native::S7_LICENSE)?;
                let steps = archive(
                    build,
                    native::S7_URL,
                    native::S7_HASH,
                    &[
                        "download",
                        "version",
                        "extract-snap7",
                        "version",
                        "compile-snap7",
                        "link-snap7",
                    ],
                )?;
                let library = native::s7_library(target);
                ensure!(
                    self.files
                        .get(library)
                        .is_some_and(|sha| build["library_sha256"] == *sha
                            && build["programs"]["snap7-peer"]["loaded_sha256"] == *sha),
                    "Snap7 loaded a different library"
                );
                (
                    steps,
                    BTreeMap::from([("snap7-peer".to_owned(), native::S7_FIXTURE.to_owned())]),
                    "link-snap7",
                )
            }
            Protocol::Iec61850 => {
                from_git(build, iec61850::UPSTREAM, &[])?;
                let fixtures = iec61850_review::prepared(root, build, &self.files)?;
                let steps = commands(
                    &build["build"],
                    &[
                        "configure",
                        "compile-library",
                        "compile-peer",
                        "compile-peer",
                        "compile-peer",
                        "compile-peer",
                    ],
                )?;
                (steps, fixtures, "compile-peer")
            }
            Protocol::EthernetIp => {
                let sha = self
                    .files
                    .get("cip-reference.json")
                    .context("Missing scalar manifest")?;
                ensure!(
                    is_sha256(sha) && build["manifest_sha256"] == *sha,
                    "Changed scalar manifest"
                );
                return Ok(());
            }
        };
        let programs = build["programs"]
            .as_object()
            .context("Missing compiled programs")?;
        ensure!(
            programs.keys().eq(fixtures.keys()),
            "Missing or additional protocol evidence"
        );
        let mut remaining = fixtures;
        for step in steps.iter().filter(|step| step.name == link) {
            let [args @ .., flag, output] = step.terminal.argv.as_slice() else {
                anyhow::bail!("Missing reference link arguments")
            };
            let output = Path::new(output);
            let app = output
                .file_name()
                .and_then(|s| s.to_str())
                .context("Missing reference filename")?;
            let fixture = remaining
                .remove(app)
                .with_context(|| format!("Unexpected reference link {app}"))?;
            let path = root.join(&fixture);
            let item = &programs[app];
            ensure!(
                flag == "-o"
                    && output.is_absolute()
                    && args
                        .iter()
                        .filter(|p| Path::new(p).ends_with(&fixture))
                        .count()
                        == 1
                    && item["fixture"] == fixture
                    && path.canonicalize()? == path
                    && item["fixture_sha256"] == digest(&path)?
                    && self
                        .files
                        .get(app)
                        .is_some_and(|sha| item["sha256"] == *sha),
                "Unregistered or substituted reference fixture for {app}"
            );
            if self.protocol != Protocol::Iec61850 {
                startup(self.protocol, app, item, output)?;
            }
        }
        ensure!(
            remaining.is_empty(),
            "Unlinked peer applications: {:?}",
            remaining.keys()
        );
        Ok(())
    }
}
