//! Publish only verified, role-specific applications. Never expose a source or compiler tree.
use super::{modbus, native, Audience};
use crate::{
    build_artifacts,
    package::native::{ImageKind, Target},
    verify::{
        abi::digest,
        ethernet_ip::{self, Format, Scalars},
        evidence::read_json,
        execution::RunContext,
        iec61850,
        peer::Peer,
        receipts,
    },
    workspace_root,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{self, Path, PathBuf},
    process::Command,
};
use tempfile::Builder;

mod provenance;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Deserialize, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Protocol {
    Modbus,
    Iec104,
    Dnp3,
    EthernetIp,
    S7,
    Iec61850,
}

impl Protocol {
    pub(in crate::verify) fn name(self) -> &'static str {
        match self {
            Self::Modbus => "modbus",
            Self::Iec104 => "iec104",
            Self::Dnp3 => "dnp3",
            Self::EthernetIp => "ethernet-ip",
            Self::S7 => "s7",
            Self::Iec61850 => "iec61850",
        }
    }

    fn members(self, target: Target) -> BTreeSet<String> {
        let files: &[&str] = match self {
            Self::Modbus => return BTreeSet::from([modbus::DRIVER.into(), modbus::gateway()]),
            Self::Iec104 => &[
                "iec104-reference_peer",
                "iec104-interrogation_peer",
                "iec104-cadence_peer",
            ],
            Self::Dnp3 => &["opendnp3-peer"],
            Self::EthernetIp => {
                return Format::ALL
                    .into_iter()
                    .map(Format::filename)
                    .chain(["cip-reference.json".into()])
                    .collect()
            }
            Self::S7 => {
                return BTreeSet::from(["snap7-peer".into(), native::s7_library(target).into()])
            }
            Self::Iec61850 => &[
                "mms-peer",
                "control_peer_driver",
                "engineering_peer_driver",
                "goose_engineering_peer",
            ],
        };
        files.iter().map(|name| (*name).to_owned()).collect()
    }

    fn build(
        self,
        root: &Path,
        work: &Path,
        out: &Path,
        peer: Option<&Peer>,
        run: &RunContext,
    ) -> AnyhowResult<Value> {
        let owner = || peer.context("Missing reference port owner");
        match self {
            Self::Modbus => modbus::prepare(root, work, out, run),
            Self::Iec104 => native::iec104(root, work, out, owner()?, run),
            Self::Dnp3 => native::dnp3(root, work, out, owner()?, run),
            Self::S7 => native::s7(root, work, out, owner()?, run),
            Self::EthernetIp => {
                let scalar = ethernet_ip::scalars(root, work, out, owner()?, run)?;
                Ok(json!({"manifest_sha256":scalar.manifest_sha256}))
            }
            Self::Iec61850 => iec61850::prepare(root, work, out, owner()?, run),
        }
    }

    fn index(self) -> String {
        format!("{}-build.json", self.name())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    schema_version: u8,
    protocol: Protocol,
    target: String,
    verifier_sha256: String,
    files: BTreeMap<String, String>,
    build: Value,
}

impl Record {
    fn review(
        &self,
        protocol: Protocol,
        root: &Path,
        target: Target,
        verifier: &str,
    ) -> AnyhowResult<()> {
        ensure!(
            self.schema_version == 1
                && self.protocol == protocol
                && self.target == target.triple()
                && self.verifier_sha256 == verifier
                && self.files.keys().cloned().collect::<BTreeSet<_>>() == protocol.members(target),
            "Mismatched reference build selection"
        );
        self.provenance(root, target)
            .with_context(|| format!("Invalid {protocol:?} build"))
    }

    fn inspect(
        &self,
        protocol: Protocol,
        root: &Path,
        out: &Path,
        verifier: &str,
    ) -> AnyhowResult<()> {
        let target = Target::host()?;
        self.review(protocol, root, target, verifier)?;
        for (name, sha) in &self.files {
            let path = out.join(name);
            ensure!(
                path.is_file() && path.canonicalize()? == path && digest(&path)? == *sha,
                "Changed {} reference {name}",
                protocol.name()
            );
            if name == "cip-reference.json" {
                continue;
            }
            let kind = if name == native::s7_library(target) {
                ImageKind::Library
            } else {
                ImageKind::Program
            };
            target.verify(&mut File::open(&path)?, kind)?;
            if kind != ImageKind::Library {
                ensure!(
                    path.metadata()?.permissions().mode() & 0o111 != 0,
                    "Reference lost its executable mode"
                );
            }
        }
        if protocol == Protocol::EthernetIp {
            let sha = self
                .files
                .get("cip-reference.json")
                .context("Missing CIP receipt")?;
            Scalars::open(out.to_owned(), sha.to_owned())?;
        }
        Ok(())
    }
}

fn selected(requested: Vec<Protocol>) -> AnyhowResult<BTreeSet<Protocol>> {
    let roles = if requested.is_empty() {
        Protocol::value_variants().to_vec()
    } else {
        requested
    };
    let count = roles.len();
    let selected = roles.into_iter().collect::<BTreeSet<_>>();
    ensure!(
        !selected.is_empty() && selected.len() == count,
        "Duplicate reference selection"
    );
    Ok(selected)
}

/// Hard-linking a new file never replaces a caller's file. Keep the source link until readback
/// so rollback can distinguish our files from a later, unrelated publication.
pub(super) fn publish(
    stage: &Path,
    out: &Path,
    files: &BTreeMap<String, String>,
    run: &RunContext,
) -> AnyhowResult<()> {
    let mut published = Vec::new();
    let result = (|| -> AnyhowResult<()> {
        for (name, sha) in files {
            run.check_active()?;
            let source = stage.join(name);
            let target = out.join(name);
            ensure!(
                out.canonicalize()? == out
                    && source.canonicalize()? == source
                    && digest(&source)? == *sha,
                "Changed publication root or reference"
            );
            fs::hard_link(&source, &target)?;
            published.push((source, target));
        }
        for (name, sha) in files {
            ensure!(
                digest(&out.join(name))? == *sha,
                "Reference changed during publication"
            );
        }
        File::open(out)?.sync_all()?;
        run.check_active()
    })();
    if let Err(error) = result {
        let mut failed = Vec::new();
        for (source, target) in published.iter().rev() {
            let remove = (|| -> AnyhowResult<()> {
                let source = source.symlink_metadata()?;
                let current = target.symlink_metadata()?;
                ensure!(
                    out.canonicalize()? == out
                        && source.is_file()
                        && current.is_file()
                        && (source.dev(), source.ino()) == (current.dev(), current.ino()),
                    "Replaced published file"
                );
                fs::remove_file(target)?;
                Ok(())
            })();
            if let Err(e) = remove {
                failed.push(format!("{}: {e}", target.display()));
            }
        }
        return if failed.is_empty() {
            Err(error)
        } else {
            Err(error).context(format!("Peer rollback failures: {}", failed.join(", ")))
        };
    }
    Ok(())
}

pub(in crate::verify) fn run(output: PathBuf, requested: Vec<Protocol>) -> AnyhowResult<()> {
    let roles = selected(requested)?;
    let root = workspace_root()?;
    let selected = path::absolute(output)?;
    let parent = selected.parent().context("Output has no parent")?;
    fs::create_dir_all(parent)?;
    let parent = parent.canonicalize()?;
    let out = parent.join(selected.file_name().context("No reference output name")?);
    ensure!(
        !out.is_symlink() && (!out.try_exists()? || out.is_dir()),
        "Invalid peer destination"
    );
    for &protocol in &roles {
        for member in protocol
            .members(Target::host()?)
            .into_iter()
            .chain([protocol.index()])
        {
            let file = out.join(member);
            ensure!(
                !file.try_exists()? && !file.is_symlink(),
                "Refusing to overwrite peer input {}",
                file.display()
            );
        }
    }
    let run = RunContext::install()?;
    let source = Builder::new().prefix("ng-protocols-").tempdir()?;
    let base = source.path().canonicalize()?;
    let staging = Builder::new().prefix(".reference-").tempdir_in(&parent)?;
    let result = (|| -> AnyhowResult<Value> {
        let peer = roles
            .iter()
            .any(|&r| r != Protocol::Modbus)
            .then(|| Peer::build(&root, &base, &run))
            .transpose()?;
        let verifier = digest(&env::current_exe()?.canonicalize()?)?;
        let mut inventory = BTreeMap::new();
        let mut references = BTreeMap::new();
        for &protocol in &roles {
            let work = base.join(protocol.name());
            fs::create_dir(&work)?;
            let build = protocol
                .build(&root, &work, staging.path(), peer.as_ref(), &run)
                .with_context(|| format!("Prepare {} references", protocol.name()))?;
            let files = protocol
                .members(Target::host()?)
                .into_iter()
                .map(|name| -> AnyhowResult<_> {
                    let sha = digest(&staging.path().join(&name))?;
                    ensure!(
                        inventory.insert(name.clone(), sha.clone()).is_none(),
                        "Duplicate peer path"
                    );
                    Ok((name, sha))
                })
                .collect::<AnyhowResult<_>>()?;
            let record = Record {
                schema_version: 1,
                protocol,
                target: Target::host()?.triple().to_owned(),
                verifier_sha256: verifier.clone(),
                files,
                build,
            };
            let receipt = staging.path().join(protocol.index());
            receipts::terminal(&receipt, &serde_json::to_value(&record)?)?;
            let checked: Record = read_json(&receipt)?;
            checked.inspect(protocol, &root, staging.path(), &verifier)?;
            let hash = digest(&receipt)?;
            inventory.insert(protocol.index(), hash.clone());
            references.insert(
                protocol,
                json!({"receipt_sha256":hash,"files":checked.files}),
            );
        }
        ensure!(
            staging.path().read_dir()?.count() == inventory.len(),
            "Unexpected reference staging file"
        );
        if let Some(peer) = peer {
            peer.verified()?;
        }
        ensure!(
            digest(&env::current_exe()?.canonicalize()?)? == verifier,
            "Verification program changed"
        );
        source
            .close()
            .context("Retire private protocol build trees")?;
        run.check_active()?;
        let created = if out.try_exists()? {
            None
        } else {
            fs::create_dir(&out)?;
            Some(out.symlink_metadata()?)
        };
        if let Err(error) = publish(staging.path(), &out, &inventory, &run) {
            if let Some(ours) = created {
                let actual = out.symlink_metadata()?;
                if ours.dev() == actual.dev() && ours.ino() == actual.ino() && actual.is_dir() {
                    if let Err(cleanup) = fs::remove_dir(&out) {
                        return Err(error)
                            .context(format!("Incomplete peer directory cleanup: {cleanup}"));
                    }
                }
            }
            return Err(error);
        }
        Ok(preparation(
            Target::host()?.triple(),
            &verifier,
            &references,
        ))
    })();
    let closed = staging.close();
    match (result, closed) {
        (Ok(report), Ok(())) => {
            println!("{report}");
            Ok(())
        }
        (Err(error), Err(cleanup)) => {
            Err(error).context(format!("Peer staging cleanup: {cleanup}"))
        }
        (Err(error), _) => Err(error),
        (_, Err(cleanup)) => Err(cleanup.into()),
    }
}

/// An authenticated preparation command supplies its digest independently of the output folder.
pub(in crate::verify) struct References {
    audience: Audience,
    root: PathBuf,
    directory: PathBuf,
    expected: String,
    verifier: String,
    evidence: BTreeMap<Protocol, Value>,
}

impl Protocol {
    fn environment(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Modbus => &[("NG_MODBUS_REFERENCE_PEER", modbus::DRIVER)],
            Self::Iec104 => &[
                ("NG_IEC104_REFERENCE_PEER_BIN", "iec104-reference_peer"),
                (
                    "NG_IEC104_INTERROGATION_PEER_BIN",
                    "iec104-interrogation_peer",
                ),
            ],
            Self::Dnp3 => &[("NG_DNP3_REFERENCE_PEER", "opendnp3-peer")],
            Self::EthernetIp => &[],
            Self::S7 => &[("NG_S7_REFERENCE_PEER", "snap7-peer")],
            Self::Iec61850 => &[
                ("NG_IEC61850_PEER_BIN", "mms-peer"),
                ("NG_IEC61850_CONTROL_PEER_BIN", "control_peer_driver"),
                (
                    "NG_IEC61850_ENGINEERING_PEER_BIN",
                    "engineering_peer_driver",
                ),
                (
                    "NG_IEC61850_GOOSE_ENGINEERING_PEER",
                    "goose_engineering_peer",
                ),
            ],
        }
    }

    fn for_audience(audience: Audience) -> &'static [Self] {
        match audience {
            Audience::Browser | Audience::Collection => Self::value_variants(),
            Audience::Delivery => &[Self::Modbus, Self::Iec104],
        }
    }
}

fn preparation(target: &str, verifier: &str, evidence: &BTreeMap<Protocol, Value>) -> Value {
    json!({"target":target,"prepared":evidence,"verifier_sha256":verifier})
}

fn fingerprint(input: &Value) -> AnyhowResult<String> {
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(input)?);
    hash.update(b"\n");
    Ok(hex::encode(hash.finalize()))
}

impl References {
    pub(in crate::verify) fn open(root: &Path, audience: Audience) -> AnyhowResult<Self> {
        let gateway = PathBuf::from(
            env::var_os("NG_GATEWAY_MODBUS_REFERENCE_PEER")
                .context("Missing original preparation directory")?,
        );
        let directory = gateway.parent().context("Missing peer parent")?.to_owned();
        ensure!(
            gateway == directory.join(modbus::gateway()) && gateway.canonicalize()? == gateway,
            "Wrong Modbus reference identity"
        );
        let expected = env::var("NG_GATEWAY_REFERENCE_BUILD_SHA256")
            .context("No independent peer build receipt")?;
        let verifier = digest(&env::current_exe()?.canonicalize()?)?;
        let mut evidence = BTreeMap::new();
        for &role in Protocol::value_variants() {
            let path = directory.join(role.index());
            if !path.try_exists()? && !path.is_symlink() {
                continue;
            }
            let sha = digest(&path)?;
            let record: Record = read_json(&path)?;
            record.inspect(role, root, &directory, &verifier)?;
            ensure!(
                path.canonicalize()? == path && digest(&path)? == sha,
                "Changed peer build receipt"
            );
            evidence.insert(role, json!({"receipt_sha256":sha,"files":record.files}));
        }
        let registered = Self {
            audience,
            root: root.to_owned(),
            directory,
            verifier,
            expected,
            evidence,
        };
        registered.verify()?;
        Ok(registered)
    }

    pub(in crate::verify) fn verify(&self) -> AnyhowResult<()> {
        ensure!(
            digest(&env::current_exe()?.canonicalize()?)? == self.verifier,
            "Substituted reference preparation result"
        );
        self.projection()?;
        for (&role, claim) in &self.evidence {
            let receipt = self.directory.join(role.index());
            ensure!(
                receipt.canonicalize()? == receipt && digest(&receipt)? == claim["receipt_sha256"],
                "Replaced reference application"
            );
            let record: Record = read_json(&receipt)?;
            record.inspect(role, &self.root, &self.directory, &self.verifier)?;
            ensure!(
                claim["files"] == json!(record.files),
                "Different reference products"
            );
        }
        Ok(())
    }

    /// Retain the original command receipts. The compact publication is separately
    /// authenticated by its producing invocation before projecting an audience.
    pub(in crate::verify) fn report(&self) -> AnyhowResult<Value> {
        let mut data = self.projection()?;
        let mut builds = BTreeMap::new();
        for &role in Protocol::for_audience(self.audience) {
            let path = self.directory.join(role.index());
            let raw: Value = read_json(&path)?;
            ensure!(
                digest(&path)? == self.claim(role)?["receipt_sha256"],
                "Replaced {role:?} preparation record"
            );
            builds.insert(role, raw);
            if role == Protocol::EthernetIp {
                data["scalars"] = read_json(&self.directory.join("cip-reference.json"))?;
            }
        }
        data["builds"] = serde_json::to_value(builds)?;
        inspect_report(&self.root, self.audience, &data, &self.verifier)?;
        Ok(data)
    }

    fn projection(&self) -> AnyhowResult<Value> {
        let target = Target::host()?.triple();
        let selected = Protocol::for_audience(self.audience);
        ensure!(
            (self.evidence.keys().eq(selected)
                || self.evidence.keys().eq(Protocol::value_variants()))
                && fingerprint(&preparation(target, &self.verifier, &self.evidence))?
                    == self.expected,
            "Incomplete or substituted reference preparation result"
        );
        let requested = self
            .evidence
            .iter()
            .filter(|(role, _)| selected.contains(role))
            .collect::<BTreeMap<_, _>>();
        let report = json!({"target":target,"prepared":requested,"verifier_sha256":self.verifier});
        inspect_index(self.audience, &report, &self.verifier)?;
        Ok(report)
    }

    fn claim(&self, role: Protocol) -> AnyhowResult<&Value> {
        ensure!(
            Protocol::for_audience(self.audience).contains(&role),
            "Reference belongs to another job"
        );
        self.evidence
            .get(&role)
            .context("Unselected reference protocol")
    }

    pub(in crate::verify) fn bind(
        &self,
        command: &mut Command,
        role: Protocol,
    ) -> AnyhowResult<()> {
        let claim = self.claim(role)?;
        if role == Protocol::EthernetIp {
            let manifest = claim["files"]["cip-reference.json"]
                .as_str()
                .context("Missing scalar application")?;
            return Scalars::open(self.directory.clone(), manifest.into())?.bind(command);
        }
        for &(key, name) in role.environment() {
            let path = self.directory.join(name);
            let sha = digest(&path)?;
            ensure!(
                claim["files"][name] == sha && path.canonicalize()? == path,
                "Different selected reference"
            );
            command.env(key, &path);
            if role == Protocol::Modbus {
                command.env("NG_MODBUS_REFERENCE_PEER_SHA256", sha);
            }
        }
        Ok(())
    }

    pub(in crate::verify) fn bind_browser(&self, command: &mut Command) -> AnyhowResult<()> {
        self.verify()?;
        for &role in Protocol::value_variants() {
            self.bind(command, role)?;
        }
        Ok(())
    }

    pub(in crate::verify) fn file(&self, role: Protocol, name: &str) -> AnyhowResult<PathBuf> {
        let product = self.claim(role)?["files"]
            .get(name)
            .and_then(Value::as_str)
            .context("Unregistered reference artifact")?;
        let path = self.directory.join(name);
        ensure!(
            path.canonicalize()? == path && digest(&path)? == product,
            "Reference application replaced"
        );
        Ok(path)
    }

    pub(in crate::verify) fn receipt(&self, role: Protocol) -> AnyhowResult<Value> {
        let claim = self.claim(role)?;
        let receipt = self.directory.join(role.index());
        let record: Record = read_json(&receipt)?;
        ensure!(
            digest(&receipt)? == claim["receipt_sha256"],
            "Different reference selection"
        );
        Ok(record.build)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::verify) struct Prepared {
    receipt_sha256: String,
    pub(in crate::verify) files: BTreeMap<String, String>,
}

fn inspect_index(
    audience: Audience,
    data: &Value,
    verifier: &str,
) -> AnyhowResult<BTreeMap<Protocol, Prepared>> {
    let catalog = &data["prepared"];
    let target = data["target"]
        .as_str()
        .context("Missing reference platform")?;
    let platform = Target::ALL
        .into_iter()
        .find(|t| t.triple() == target)
        .context("Unknown peer platform")?;
    ensure!(
        data["verifier_sha256"] == verifier,
        "Unknown external reference build"
    );
    let observed = BTreeMap::<Protocol, Prepared>::deserialize(catalog)?;
    let selected = Protocol::for_audience(audience);
    ensure!(
        observed.len() == selected.len(),
        "Different number of registered references"
    );
    for role in selected {
        let receipt = observed.get(role).context("Missing reference role")?;
        let files = &receipt.files;
        let expected = role.members(platform);
        ensure!(
            files.keys().eq(&expected)
                && files.values().all(|v| build_artifacts::is_sha256(v))
                && files.values().collect::<BTreeSet<_>>().len() == files.len()
                && build_artifacts::is_sha256(&receipt.receipt_sha256),
            "Different or duplicate reference products"
        );
    }
    Ok(observed)
}

/// The remote reader checks the original serialized bytes against the prepared
/// inventory. No producer-local path from a process receipt is opened here.
pub(in crate::verify) fn inspect_report(
    root: &Path,
    audience: Audience,
    data: &Value,
    verifier: &str,
) -> AnyhowResult<()> {
    let selected = inspect_index(audience, data, verifier)?;
    let target = Target::host()?;
    let originals = data["builds"]
        .as_object()
        .context("Missing original reference builds")?;
    ensure!(
        data["target"] == target.triple()
            && originals.len() == selected.len()
            && data.get("scalars").is_some() == selected.contains_key(&Protocol::EthernetIp),
        "Unexpected reference target, count or scalar scope"
    );
    for (role, claim) in selected {
        let raw = originals
            .get(role.name())
            .with_context(|| format!("Missing {role:?} build"))?;
        let sha = hex::encode(Sha256::digest(serde_json::to_vec(raw)?));
        ensure!(
            sha == claim.receipt_sha256,
            "Different {role:?} build receipt"
        );
        let receipt = Record::deserialize(raw)?;
        ensure!(receipt.files == claim.files, "Changed {role:?} binaries");
        receipt.review(role, root, target, verifier)?;
        if role == Protocol::EthernetIp {
            let manifest = &data["scalars"];
            let mut programs = Scalars::programs(manifest)?;
            let sha = hex::encode(Sha256::digest(serde_json::to_vec(manifest)?));
            programs.insert("cip-reference.json".to_owned(), sha);
            ensure!(programs == claim.files, "Unbound scalar references");
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../../../tests/unit/reference_selection.rs"]
mod tests;

/// Load only the controlled-station application for a commissioning workload.
/// The preparation authority, pinned upstream, licence, fixture, and executable
/// remain subject to the same independent inspection as the protocol suite.
pub(in crate::verify) fn cadence(root: &Path, directory: &Path) -> AnyhowResult<(PathBuf, String)> {
    resolve_station(root, directory, Protocol::Iec104, "iec104-cadence_peer")
}

/// A native reference tree may contain just the spontaneous station. A
/// scheduled or mixed campaign must additionally authenticate the TCP peer.
pub(in crate::verify) fn polling(
    root: &Path,
    directory: &Path,
) -> AnyhowResult<Option<(PathBuf, String)>> {
    let index = directory.join(Protocol::Modbus.index());
    if !index.try_exists()? && !index.is_symlink() {
        return Ok(None);
    }
    resolve_station(root, directory, Protocol::Modbus, &modbus::gateway()).map(Some)
}

fn resolve_station(
    root: &Path,
    directory: &Path,
    protocol: Protocol,
    member: &str,
) -> AnyhowResult<(PathBuf, String)> {
    let index = directory.join(protocol.index());
    let verifier = digest(&env::current_exe()?.canonicalize()?)?;
    let original = digest(&index)?;
    let record: Record = read_json(&index)?;
    record.inspect(protocol, root, directory, &verifier)?;
    ensure!(
        index.canonicalize()? == index && digest(&index)? == original,
        "Changed station build index"
    );
    ensure!(
        record.files.contains_key(member),
        "Missing registered cadence station"
    );
    Ok((directory.join(member), original))
}
