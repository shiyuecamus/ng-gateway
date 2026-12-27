//! Bind actual Playwright worker children to the selected role, loaded wheel and journey.
use super::{melsec::Proof, site, Audience, Inputs, Reference, Selection, Stack, PYTHON};
use crate::{
    build_artifacts::is_sha256,
    package::native::Target,
    verify::{
        abi::digest,
        broker::browser,
        evidence::{decode, read_json, valid_hash},
        kafka::time::{self, Freshness, Reading},
        terminal::TerminalState,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{de::value::StrDeserializer, Deserialize, Serialize};
use serde_json::{json, Error as JsonError, Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

mod mc;
mod meters;
mod mms;
mod opcua;

const MAX_SESSION_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Child {
    args: Vec<String>,
    bytes: u64,
    code: i32,
    journey: String,
    reports: [String; 1],
    pid: u32,
    role: Reference,
    signal: (),
    stdout_sha256: String,
    stdout_bytes: u64,
}

impl Child {
    fn check_output(&self) -> AnyhowResult<()> {
        let limit = match self.role {
            Reference::OpcuaControl | Reference::OpcuaTime => 256 * 1024,
            Reference::Kafka | Reference::Pulsar => 4 * 1024 * 1024,
            Reference::Cjt188
            | Reference::Dlt645
            | Reference::Mc
            | Reference::Mms
            | Reference::OpcuaServer => MAX_SESSION_BYTES,
        };
        ensure!(
            (1..=limit).contains(&self.stdout_bytes)
                && self.stdout_bytes < self.bytes
                && self.bytes <= MAX_SESSION_BYTES
                && is_sha256(&self.stdout_sha256),
            "Missing, unbound or oversized {:?} response",
            self.role
        );
        Ok(())
    }

    fn capture(&self, path: &Path) -> AnyhowResult<Value> {
        self.check_output()?;
        let meta = path.symlink_metadata()?;
        ensure!(
            meta.is_file()
                && path.canonicalize()? == path
                && meta.len() == self.stdout_bytes
                && digest(path)? == self.stdout_sha256,
            "Missing or changed independent response"
        );
        let proof = match self.role {
            Reference::Cjt188 => meters::water(path)?,
            Reference::Dlt645 => meters::electric(path)?,
            Reference::Mc => mc::capture(path)?,
            Reference::Mms => mms::capture(path)?,
            Reference::OpcuaServer => opcua::capture(path)?,
            Reference::OpcuaTime | Reference::OpcuaControl => read_json(path)?,
            Reference::Kafka | Reference::Pulsar => time::compact(read_json(path)?, &self.args)?,
        };
        ensure!(
            digest(path)? == self.stdout_sha256,
            "Reference output changed during capture"
        );
        Ok(proof)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Loaded {
    entry: PathBuf,
    prefix: PathBuf,
    version: String,
    cache_tag: String,
    isolated: bool,
    no_bytecode: bool,
    library: Value,
    modules: Vec<PathBuf>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    process: Child,
    payload: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::verify) struct Provisioned {
    audience: Audience,
    inputs: Inputs,
    base_sha256: String,
    entries: BTreeMap<Stack, PathBuf>,
    provisioning: Vec<Value>,
    melsec: Option<Proof>,
}

impl Provisioned {
    fn verify(&self, root: &Path, expected: Audience) -> AnyhowResult<()> {
        let target = Target::ALL
            .into_iter()
            .find(|t| t.triple() == self.inputs.target)
            .context("Unknown peer platform")?;
        Inputs::verify_programs(expected, &self.inputs.files)?;
        ensure!(
            expected == self.audience
                && self.inputs == Selection::load(root, expected, target)?.inputs
                && is_sha256(&self.base_sha256)
                && self.entries.keys().eq(self.inputs.packages.keys()),
            "Wrong job or reference inputs"
        );
        let mut commands = self.provisioning.iter();
        let mut next = |name: &str| -> AnyhowResult<Vec<String>> {
            let step = commands
                .next()
                .context("Missing interpreter preparation terminal")?;
            let argv = Vec::<String>::deserialize(&step["argv"])?;
            ensure!(
                step["name"] == name
                    && TerminalState::read_command(step)? == TerminalState::Passed
                    && valid_hash(&step["log"]["sha256"])
                    && valid_hash(&step["stderr"]["sha256"])
                    && argv.len() >= 4
                    && argv[1] == "-I"
                    && argv[2] == "-B"
                    && Path::new(&argv[0]).is_absolute(),
                "Incomplete peer preparation step {name}"
            );
            Ok(argv)
        };
        let version = next("python-version")?;
        ensure!(version[3..] == ["--version"], "Wrong interpreter probe");
        let bootstrap = next("venv")?;
        ensure!(
            bootstrap[0] == version[0] && bootstrap.len() == 6 && bootstrap[3..5] == ["-m", "venv"],
            "Wrong pip bootstrap"
        );
        let installer = Path::new(&bootstrap[5]);
        let work = installer.parent().context("Missing reference root")?;
        ensure!(
            work.is_absolute() && installer == work.join("bootstrap"),
            "Unbound installer"
        );
        for (&stack, entry) in &self.entries {
            let active = next("venv")?;
            let location = work.join(stack.name());
            ensure!(
                active.len() == 7
                    && active[0] == version[0]
                    && active[3..6] == ["-m", "venv", "--without-pip"]
                    && Path::new(&active[6]) == location
                    && *entry == location.join("bin/python"),
                "Reused or substituted venv"
            );
            if matches!(stack, Stack::Manual | Stack::Melsec) {
                continue;
            }
            for (label, args) in [
                (
                    "install",
                    &[
                        "install",
                        "--no-compile",
                        "--no-index",
                        "--no-deps",
                        "--require-hashes",
                        "--only-binary=:all:",
                    ][..],
                ),
                ("check", &["check"][..]),
                ("list", &["list", "--format=json", "--local"][..]),
            ] {
                let step = next(label)?;
                let prefix = 10 + args.len();
                ensure!(
                    step.len() >= prefix
                        && Path::new(&step[0]) == installer.join("bin/python")
                        && step[3..8]
                            == [
                                "-m",
                                "pip",
                                "--isolated",
                                "--disable-pip-version-check",
                                "--no-cache-dir"
                            ]
                        && step[8] == "--python"
                        && step.get(9).is_some_and(|s| Path::new(s) == entry)
                        && &step[10..10 + args.len()] == args,
                    "Foreign reference installation command"
                );
                let tail = &step[10 + args.len()..];
                if label == "install" {
                    let wheels = work.join("wheels");
                    ensure!(
                        tail.len() == 4
                            && tail[0] == "--find-links"
                            && Path::new(&tail[1]) == wheels
                            && tail[2] == "--requirement"
                            && Path::new(&tail[3]) == wheels.join(format!("{}.txt", stack.name())),
                        "Unregistered local wheelhouse"
                    );
                } else {
                    ensure!(tail.is_empty(), "Extra peer installer arguments");
                }
            }
        }
        match (&self.melsec, self.entries.get(&Stack::Melsec)) {
            (Some(plc), Some(entry)) => {
                plc.verify(root, target, entry, Path::new(&version[0]), false)?
            }
            (None, None) => {}
            _ => anyhow::bail!("Wrong scope for MC stack"),
        }
        ensure!(
            commands.next().is_none(),
            "Unexpected interpreter invocation"
        );
        Ok(())
    }

    pub(in crate::verify) fn loaded(
        &self,
        role: Reference,
        reported: &str,
        local: bool,
    ) -> AnyhowResult<Value> {
        let active: Loaded = decode(reported.as_bytes())?;
        let stack = Stack::from(role);
        let entry = self
            .entries
            .get(&stack)
            .context("Unexpected protocol interpreter")?;
        ensure!(
            self.audience.roles().contains(&role)
                && active.isolated
                && active.no_bytecode
                && active.version == PYTHON
                && active.cache_tag == "cpython-313"
                && &active.entry == entry
                && active.prefix.join("bin/python") == *entry,
            "Wrong venv or Python execution policy"
        );
        let library = active.prefix.join("lib/python3.13/site-packages");
        if local {
            ensure!(
                site(entry)? == library && digest(&entry.canonicalize()?)? == self.base_sha256,
                "Foreign live interpreter"
            );
        }
        if role == Reference::Mc {
            self.melsec
                .as_ref()
                .context("Unregistered MC interpreter")?
                .loaded(&library, &active.library, &active.modules, local)?;
        } else if let Some(name) = role.distribution() {
            let package = self
                .inputs
                .packages
                .get(&stack)
                .and_then(|p| p.get(name))
                .context("Missing live wheel")?;
            let mut remaining = package.modules.keys().collect::<BTreeSet<_>>();
            ensure!(
                active.library == package.version,
                "Wrong loaded {name} version"
            );
            for module in &active.modules {
                let relative = module
                    .strip_prefix(&library)?
                    .to_str()
                    .context("Invalid loaded module")?;
                let (member, hash) = package
                    .modules
                    .get_key_value(relative)
                    .context("Unknown loaded peer module")?;
                ensure!(
                    remaining.remove(member)
                        && (!local
                            || (module.canonicalize()? == *module && digest(module)? == *hash)),
                    "Duplicate or changed loaded module"
                );
            }
            ensure!(
                remaining.is_empty(),
                "An expected peer implementation was not loaded"
            );
        } else {
            ensure!(
                active.library.is_null() && active.modules.is_empty(),
                "Third-party manual observer"
            );
        }
        Ok(active.library)
    }
}

/// Consume only the private process streams, before the surrounding temporary directory closes.
pub(in crate::verify) fn capture(dir: &Path) -> AnyhowResult<Value> {
    let mut sessions = Vec::new();
    let observed = dir.join("observations");
    let mut files = fs::read_dir(&observed)?
        .map(|e| Ok(e?.path()))
        .collect::<AnyhowResult<BTreeSet<_>>>()?;
    let records = files
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .cloned()
        .collect::<Vec<_>>();
    for path in records {
        ensure!(
            files.remove(&path)
                && path.canonicalize()? == path
                && path.metadata()?.len() <= 64 * 1024,
            "Invalid peer child record"
        );
        let process: Child = read_json(&path)?;
        let body = path.with_extension("stdout");
        ensure!(files.remove(&body), "Missing private peer output");
        let payload = process.capture(&body)?;
        sessions.push(Observation { process, payload });
    }
    ensure!(files.is_empty(), "Unrelated child output");
    let mut restarts = BTreeMap::new();
    for entry in fs::read_dir(dir.join("recovery"))? {
        let file = entry?.path();
        let id = file
            .file_stem()
            .and_then(|s| s.to_str())
            .context("Missing recovery identity")?;
        ensure!(
            file.extension().is_some_and(|x| x == "json")
                && file.canonicalize()? == file
                && file.metadata()?.len() <= 64 * 1024
                && restarts
                    .insert(id.to_owned(), read_json::<Value>(&file)?)
                    .is_none(),
            "Repeated broker recovery phase"
        );
    }
    Ok(json!({"sessions":sessions,"restarts":restarts}))
}

fn port(input: &str) -> bool {
    input
        .parse::<u16>()
        .is_ok_and(|n| n > 0 && n.to_string() == input)
}

fn check_service(
    child: &Child,
    file: &str,
    title: &str,
    evidence: &Value,
    library: &Value,
) -> AnyhowResult<()> {
    let args = child.args.iter().map(String::as_str).collect::<Vec<_>>();
    let valid = match (child.role, file, args.as_slice()) {
        (Reference::Cjt188, "cjt188-kernel.spec.ts", ["--profile", profile]) => {
            title.starts_with(&format!("CJ/T188 {profile} "))
        }
        (
            Reference::Dlt645,
            "dlt645-kernel.spec.ts",
            ["--version", edition, "--port", value, "--control-fault", fault],
        ) => port(value) && title.starts_with(&format!("DL/T645 {edition}/{fault} ")),
        (Reference::Mc, "mc-kernel.spec.ts", ["--frame", frame, "--port", value]) => {
            port(value)
                && title
                    .split_whitespace()
                    .nth(1)
                    .and_then(|label| label.split_once('/'))
                    .is_some_and(|(_, mode)| mode == *frame)
        }
        (
            Reference::OpcuaServer,
            "opcua-read-window.spec.ts" | "opcua-subscription.spec.ts",
            [value, mode],
        ) => port(value) && title.starts_with(&format!("OPC UA {mode} ")),
        (Reference::OpcuaServer, "opcua-commissioning.spec.ts", [value, stage, path])
            if matches!(*stage, "commissioningSecure" | "commissioningCA") =>
        {
            port(value)
                && Path::new(path).is_absolute()
                && Path::new(path).ends_with("opcua-enrollment")
                && title.starts_with(if *stage == "commissioningSecure" {
                    "OPC UA protected sign-in "
                } else {
                    "OPC UA protected discovery "
                })
        }
        (Reference::OpcuaServer, "opcua-commissioning.spec.ts", [value, "commissioningTyped"]) => {
            port(value) && title.starts_with("OPC UA typed Method validates ")
        }
        (Reference::OpcuaServer, "opcua-commissioning.spec.ts", [value, "commissioningUi"]) => {
            port(value) && title.starts_with("OPC UA browser browses an isolated server, ")
        }
        (
            Reference::OpcuaServer,
            "opcua-commissioning.spec.ts",
            [value, "commissioningChannel"],
        ) => {
            port(value) && title.starts_with("OPC UA adds the first device to an existing channel ")
        }
        (Reference::OpcuaServer, "opcua-commissioning.spec.ts", [value, "commissioning"]) => {
            port(value) && title.starts_with("OPC UA commissioning from an empty gateway ")
        }
        (
            Reference::Mms,
            "iec61850-publication.spec.ts",
            ["--peer-bin", binary, "--edition", "ed21", "--port", value, "--no-data-reference", rest @ ..],
        ) => {
            Path::new(binary).is_absolute()
                && Path::new(binary).ends_with("engineering_peer_driver")
                && port(value)
                && if title.starts_with("Chromium selects both anonymous array axes,") {
                    rest == ["--nested-arrays"]
                } else {
                    (title.starts_with("Chromium publishes explicit native report bindings")
                        || title.starts_with("Chromium commissions a captured report and checks GOOSE source evidence")) && rest.is_empty()
                }
        }
        _ => false,
    };
    ensure!(valid, "Misdirected child {:?} for {file}", child.role);
    match child.role {
        Reference::Cjt188 => meters::read_water(&args, evidence),
        Reference::Dlt645 => meters::read_electric(&args, evidence),
        Reference::Mc => mc::verify(&args, title, evidence),
        Reference::Mms => mms::verify(evidence),
        Reference::OpcuaServer => opcua::verify(&args, library, evidence),
        Reference::OpcuaControl | Reference::OpcuaTime | Reference::Kafka | Reference::Pulsar => {
            anyhow::bail!("Unexpected service role")
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(variant_identifier, rename_all = "lowercase")]
enum Access {
    Write,
    Absent,
    Ungranted,
    Present,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum Probe {
    Service,
    Control(Access),
    Commission(opcua::Stage),
    Time(Freshness),
}

/// Expand the independently registered scenarios before consuming any child rows.
fn required(
    audience: Audience,
    journeys: &Map<String, Value>,
) -> AnyhowResult<BTreeSet<(String, Reference, Probe)>> {
    let mut required = BTreeSet::new();
    let mut select = |file: &str, prefix: &str, roles: &[Reference]| -> AnyhowResult<()> {
        let mut matches = journeys.iter().filter(|(_, row)| {
            row["file"] == file
                && row["title"]
                    .as_str()
                    .is_some_and(|title| title.starts_with(prefix))
        });
        let (id, _) = matches
            .next()
            .with_context(|| format!("Missing registered journey {file} {prefix}"))?;
        ensure!(
            matches.next().is_none() && !id.is_empty(),
            "Repeated registered journey {file} {prefix}"
        );
        for &role in roles {
            let modes: &[Probe] = match role {
                Reference::OpcuaControl if file == "opcua-commissioning.spec.ts" => &[
                    Probe::Commission(opcua::Stage::Restricted),
                    Probe::Commission(opcua::Stage::Granted),
                    Probe::Commission(opcua::Stage::Resubscribed),
                    Probe::Commission(opcua::Stage::Regranted),
                    Probe::Commission(opcua::Stage::Revoked),
                    Probe::Commission(opcua::Stage::Applied),
                    Probe::Commission(opcua::Stage::Cleared),
                ],
                Reference::OpcuaControl if file == "iec104-interrogation.spec.ts" => &[
                    Probe::Commission(opcua::Stage::Station101),
                    Probe::Commission(opcua::Stage::Station110),
                ],
                Reference::OpcuaControl => &[
                    Probe::Control(Access::Write),
                    Probe::Control(Access::Absent),
                    Probe::Control(Access::Ungranted),
                    Probe::Control(Access::Present),
                ],
                Reference::Kafka | Reference::Pulsar | Reference::OpcuaTime => &[
                    Probe::Time(Freshness::Current),
                    Probe::Time(Freshness::Stale),
                ],
                _ => &[Probe::Service],
            };
            for &mode in modes {
                ensure!(
                    required.insert((id.clone(), role, mode)),
                    "Repeated reference obligation"
                );
            }
        }
        Ok(())
    };
    if audience != Audience::Delivery {
        for mode in ["readWindow", "tooManyOperations"] {
            select(
                "opcua-read-window.spec.ts",
                &format!("OPC UA {mode} "),
                &[Reference::OpcuaServer],
            )?;
        }
    }
    if audience == Audience::Browser {
        select(
            "iec104-interrogation.spec.ts",
            "IEC104 supplement with existing GI ",
            &[Reference::OpcuaControl],
        )?;
        for journey in [
            "OPC UA protected sign-in ",
            "OPC UA protected discovery ",
            "OPC UA typed Method validates ",
            "OPC UA adds the first device to an existing channel ",
        ] {
            select(
                "opcua-commissioning.spec.ts",
                journey,
                &[Reference::OpcuaServer],
            )?;
        }
        select(
            "opcua-commissioning.spec.ts",
            "OPC UA commissioning from an empty gateway ",
            &[Reference::OpcuaServer, Reference::OpcuaControl],
        )?;
        select(
            "opcua-commissioning.spec.ts",
            "OPC UA browser browses an isolated server, ",
            &[Reference::OpcuaServer],
        )?;
        for profile in ["standard2004", "standard2018", "yiduWaterV12"] {
            select(
                "cjt188-kernel.spec.ts",
                &format!("CJ/T188 {profile} "),
                &[Reference::Cjt188],
            )?;
        }
        for edition in ["1997/normal", "2007/normal", "2007/silent"] {
            select(
                "dlt645-kernel.spec.ts",
                &format!("DL/T645 {edition} "),
                &[Reference::Dlt645],
            )?;
        }
        for series in ["a/1e", "qL/3e", "qL/4e", "iQR/4e"] {
            select(
                "mc-kernel.spec.ts",
                &format!("MC {series} "),
                &[Reference::Mc],
            )?;
        }
        for mode in [
            "capacity",
            "rejected",
            "delayed",
            "uncorrelated",
            "malformedAckResults",
            "healthy",
            "polling",
        ] {
            select(
                "opcua-subscription.spec.ts",
                &format!("OPC UA {mode} "),
                &[Reference::OpcuaServer],
            )?;
        }
        for name in [
            "Chromium selects both anonymous array axes,",
            "Chromium publishes explicit native report bindings",
            "Chromium commissions a captured report and checks GOOSE source evidence",
        ] {
            select("iec61850-publication.spec.ts", name, &[Reference::Mms])?;
        }
        select(
            "iec61850-thingsboard.spec.ts",
            "ThingsBoard point RPC reaches IEC CO once per business intent",
            &[Reference::OpcuaControl],
        )?;
    }
    let clocks: &[&str] = match audience {
        Audience::Browser => &["modbus", "iec104"],
        Audience::Delivery => &["modbus"],
        Audience::Collection => &[],
    };
    for protocol in clocks {
        select(
            "time-semantics.spec.ts",
            &format!("native {protocol} "),
            &[Reference::OpcuaTime, Reference::Kafka, Reference::Pulsar],
        )?;
    }
    Ok(required)
}

#[cfg(test)]
#[path = "../../../../../tests/unit/reference_journeys.rs"]
mod tests;

pub(in crate::verify) fn verify(
    root: &Path,
    audience: Audience,
    report: &Value,
    local: bool,
) -> AnyhowResult<()> {
    browser::verify(report, audience)?;
    let runtime = Provisioned::deserialize(&report["protocol_runtime"])?;
    runtime.verify(root, audience)?;
    let journeys = report["journeys"]
        .as_object()
        .context("Missing reference journeys")?;
    let mut required = required(audience, journeys)?;
    let observations = &report["reference_readbacks"];
    let mut owners = BTreeSet::new();
    let mut times = Vec::new();
    let mut control_endpoint = None;
    let mut commissioned = opcua::Readbacks::default();
    let mut station = opcua::Readbacks::default();
    for item in observations["sessions"]
        .as_array()
        .context("Missing reference children")?
    {
        let row = Observation::deserialize(item)?;
        let child = row.process;
        let id = child.journey.as_str();
        let journey = journeys.get(id).context("Foreign reference journey")?;
        let file = journey["file"].as_str().context("Missing reference spec")?;
        let title = journey["title"]
            .as_str()
            .context("Missing reference scenario")?;
        child.check_output()?;
        ensure!(
            child.code == 0
                && child.pid != 0
                && owners.insert((id.to_owned(), child.pid))
                && journey["status"] == "passed"
                && journey["retry"] == 0,
            "Failed or duplicate reference child"
        );
        let version = runtime.loaded(child.role, &child.reports[0], local)?;
        let probe = match child.role {
            Reference::OpcuaTime => Probe::Time(Freshness::try_from(
                child.args.last().context("Missing UA freshness")?.as_str(),
            )?),
            Reference::Kafka | Reference::Pulsar => Probe::Time(Freshness::try_from(
                child
                    .args
                    .get(2)
                    .context("Missing broker freshness")?
                    .as_str(),
            )?),
            Reference::OpcuaControl if file == "iec104-interrogation.spec.ts" => {
                Probe::Commission(station.record(&child.args, &row.payload)?)
            }
            Reference::OpcuaControl if file == "opcua-commissioning.spec.ts" => {
                Probe::Commission(commissioned.record(&child.args, &row.payload)?)
            }
            Reference::OpcuaControl => {
                let mode = child.args.last().context("Missing UA control mode")?;
                Probe::Control(Access::deserialize(StrDeserializer::<JsonError>::new(
                    mode,
                ))?)
            }
            _ => {
                check_service(&child, file, title, &row.payload, &version)?;
                Probe::Service
            }
        };
        ensure!(
            required.remove(&(id.to_owned(), child.role, probe)),
            "Repeated or undeclared peer scenario"
        );
        if let Probe::Control(access) = probe {
            const BAD_NODE_ID_UNKNOWN: u64 = 0x8034_0000;
            const BAD_USER_ACCESS_DENIED: u64 = 0x801f_0000;
            let [endpoint, namespace, path, _] = child.args.as_slice() else {
                anyhow::bail!("Unexpected OPC UA arguments")
            };
            let result = &row.payload;
            ensure!(
                endpoint
                    .strip_prefix("opc.tcp://127.0.0.1:")
                    .and_then(|s| s.strip_suffix('/'))
                    .is_some_and(port)
                    && namespace == "urn:ng:iec:points"
                    && path == "tb-iec-loopback/TB IEC IED/trip"
                    && result["node"] == *path
                    && Access::deserialize(&result["mode"])? == access
                    && result["namespace"] == *namespace
                    && result["index"]
                        .as_u64()
                        .is_some_and(|n| n > 0 && n <= u64::from(u16::MAX))
                    && control_endpoint.get_or_insert_with(|| endpoint.clone()) == endpoint,
                "Misdirected OPC UA control or visibility check"
            );
            let (code, steps) = if matches!(access, Access::Absent | Access::Ungranted) {
                (BAD_NODE_ID_UNKNOWN, 3)
            } else {
                (BAD_USER_ACCESS_DENIED, 4)
            };
            let browse = ["NG-Gateway", "tb-iec-loopback", "TB IEC IED", "trip"];
            ensure!(
                <[u64; 4]>::deserialize(&result["statuses"])? == [code; 4]
                    && Vec::<&str>::deserialize(&result["browse"])? == browse[..steps],
                "Control visibility or Read rejection changed"
            );
            ensure!(
                result
                    .get("valueMask")
                    .is_some_and(|mask| if access == Access::Write {
                        mask == 1
                    } else {
                        mask.is_null()
                    })
                    && Vec::<u32>::deserialize(&result["writeResults"])?.as_slice()
                        == if access == Access::Write {
                            &[0][..]
                        } else {
                            &[][..]
                        },
                "Repeated, rejected or missing control write"
            );
        } else if let Probe::Time(freshness) = probe {
            ensure!(
                file == "time-semantics.spec.ts",
                "Time probe outside selected spec"
            );
            times.push(Reading {
                freshness,
                journey: child.journey,
                role: child.role,
                args: child.args,
                version,
                payload: row.payload,
            });
        }
    }
    ensure!(required.is_empty(), "Missing live reference child");
    if audience == Audience::Collection {
        ensure!(
            times.is_empty()
                && observations["restarts"] == json!({})
                && report.get("time_brokers").is_none(),
            "Collection reported an unrelated broker"
        );
    } else {
        time::review(report, audience, times)?;
    }
    Ok(())
}
