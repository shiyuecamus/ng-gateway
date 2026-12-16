//! Convert Cargo's staging index to an anonymous, read-only four-package source.
use super::{
    archive::{graph::Edge, Archives},
    consumers::Role,
    contract::{SdkVersion, PACKAGES},
};
use crate::{
    build_artifacts::is_sha256,
    verify::{
        abi::digest,
        evidence::{decode, read_json},
        execution::{RunContext, ServiceExit},
        peer::Peer,
        terminal::{ExitPolicy, ProcessFacts, TerminalState},
    },
};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    str, thread,
    time::{Duration, Instant},
};

const CRATES_IO: &str = "https://github.com/rust-lang/crates.io-index";
#[derive(Clone, Copy)]
pub(super) enum Client {
    Local,
    Docker,
}

impl Client {
    pub(super) fn address(self) -> &'static str {
        match self {
            Self::Docker if cfg!(target_os = "macos") => "host.docker.internal",
            Self::Docker | Self::Local => "127.0.0.1",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ready {
    pid: u32,
    port: u16,
}

/// A stopped listener, with the requests it actually completed before shutdown.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Transfers {
    pid: u32,
    port: u16,
    active: u32,
    abandoned: u32,
    accepted: u32,
    served: BTreeMap<String, u32>,
}

impl Transfers {
    fn check(&self, version: &str, count: u32) -> AnyhowResult<()> {
        let requests = self.served.values().map(|&n| u64::from(n)).sum::<u64>();
        ensure!(
            self.pid > 0
                && self.port != 0
                && self.active == 0
                && self.abandoned == 0
                && self.accepted <= 512
                && requests <= u64::from(self.accepted)
                && self.served.len() == 1 + 2 * PACKAGES.len()
                && self.served.get("/config.json").is_some_and(|&n| n >= count)
                && PACKAGES.iter().all(|name| [
                    format!("/ng/-g/{name}"),
                    format!("/download/{name}/{version}")
                ]
                .iter()
                .all(|route| self.served.get(route).is_some_and(|&n| n >= count))),
            "Missing package transfer or incomplete registry retirement"
        );
        Ok(())
    }
}

#[derive(Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct PackageEntry {
    name: String,
    index: String,
    archive: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    index: String,
    peer_sha256: String,
    packages: [PackageEntry; 4],
    transfers: Transfers,
    exit_code: i32,
    terminal_sha256: String,
    process: ProcessFacts,
}

impl Receipt {
    pub(super) fn verify(
        &self,
        version: &str,
        archives: &BTreeMap<String, String>,
        peer: &str,
        clients: &[Role],
    ) -> AnyhowResult<String> {
        ensure!(
            !clients.is_empty()
                && archives.len() == PACKAGES.len()
                && archives.values().all(|hash| is_sha256(hash)),
            "Wrong local registry package selection"
        );
        self.transfers
            .check(version, u32::try_from(clients.len())?)?;
        let mut raw = serde_json::to_vec(&json!(&self.transfers))?;
        raw.push(b'\n');
        ensure!(
            self.exit_code == 0
                && self.process.verdict(ExitPolicy::Service)? == TerminalState::Passed
                && self.peer_sha256 == peer
                && is_sha256(peer)
                && hex::encode(Sha256::digest(raw)) == self.terminal_sha256
                && ["127.0.0.1", "host.docker.internal"]
                    .iter()
                    .any(|host| self.index
                        == format!("sparse+http://{host}:{}/", self.transfers.port)),
            "Inconsistent local registry origin or terminal state"
        );
        for (package, name) in self.packages.iter().zip(PACKAGES) {
            ensure!(
                package.name == name
                    && is_sha256(&package.index)
                    && archives.get(name) == Some(&package.archive),
                "Different local registry package {name}"
            );
        }
        Ok(self.index.clone())
    }
}

fn read_member(file: &Path, limit: u64) -> AnyhowResult<Vec<u8>> {
    ensure!(
        file.canonicalize()? == file,
        "Redirected registry input {}",
        file.display()
    );
    let input = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(file)?;
    let metadata = input.metadata()?;
    ensure!(
        metadata.is_file() && (1..=limit).contains(&metadata.len()),
        "Invalid registry input"
    );
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    input.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == metadata.len(),
        "Registry member changed during read"
    );
    Ok(bytes)
}

/// Cargo emits these nullable fields explicitly in the pinned staging format.
/// Only the registry of the four local packages can change during relocation.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StagedDependency {
    name: String,
    #[serde(deserialize_with = "Option::deserialize")]
    package: Option<String>,
    req: String,
    kind: String,
    features: Vec<String>,
    optional: bool,
    default_features: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    target: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    registry: Option<String>,
    public: (),
    artifact: (),
    bindep_target: (),
    lib: bool,
}

impl TryFrom<&StagedDependency> for Edge {
    type Error = AnyhowError;
    fn try_from(input: &StagedDependency) -> AnyhowResult<Self> {
        let features = input.features.iter().cloned().collect::<BTreeSet<_>>();
        ensure!(
            features.len() == input.features.len()
                && !input.lib
                && input.registry.as_deref() == Some(CRATES_IO),
            "Unapproved dependency source or option for {}",
            input.name
        );
        Ok(Self {
            name: input.name.clone(),
            package: input.package.clone(),
            req: input.req.clone(),
            kind: input.kind.clone(),
            features,
            optional: input.optional,
            default_features: input.default_features,
            target: input.target.clone(),
        })
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StagedPackage {
    name: String,
    vers: SdkVersion,
    deps: Vec<StagedDependency>,
    features: BTreeMap<String, Vec<String>>,
    features2: (),
    cksum: String,
    #[serde(deserialize_with = "Option::deserialize")]
    yanked: Option<bool>,
    links: (),
    #[serde(deserialize_with = "Option::deserialize")]
    rust_version: Option<String>,
    pubtime: (),
    v: u8,
}

/// Check the entire declaration set before changing any registry.
fn relocate(entries: &mut [StagedDependency], expected: &BTreeSet<Edge>) -> AnyhowResult<()> {
    let selected = entries
        .iter()
        .map(Edge::try_from)
        .collect::<AnyhowResult<BTreeSet<_>>>()?;
    ensure!(
        entries.len() == selected.len() && &selected == expected,
        "Staging index differs from the packaged Cargo graph"
    );
    for entry in entries {
        let package = entry.package.as_deref().unwrap_or(&entry.name);
        if PACKAGES.contains(&package) {
            entry.registry = None;
        }
    }
    Ok(())
}

#[derive(Serialize, PartialEq, Eq)]
struct Registry<'a> {
    version: &'a SdkVersion,
    host: &'static str,
    packages: Vec<PackageEntry>,
}

impl Archives {
    /// Recreate a bounded snapshot from the original files, never a path supplied by a request.
    fn snapshot(&self, directory: Option<&Path>, client: Client) -> AnyhowResult<Registry<'_>> {
        self.recheck()?;
        let staged = self.directory.join("tmp-registry");
        let mut packages = Vec::new();
        for name in PACKAGES {
            let checksum = self
                .checksums
                .get(name)
                .context("Missing public checksum")?;
            let archive = read_member(
                &staged.join(format!("{name}-{}.crate", self.version)),
                64 * 1024 * 1024,
            )?;
            ensure!(
                hex::encode(Sha256::digest(&archive)) == *checksum,
                "The registry staged another {name} archive"
            );
            let raw = read_member(&staged.join("index/ng/-g").join(name), 1024 * 1024)?;
            let mut selected = None;
            for line in str::from_utf8(&raw)?.lines() {
                let row: StagedPackage = decode(line.as_bytes())
                    .with_context(|| format!("Decode Cargo staging index for {name}"))?;
                ensure!(row.name == name, "Invalid staged index entry");
                if row.vers == self.version {
                    ensure!(
                        selected.replace(row).is_none(),
                        "Repeated staging index for {name}"
                    );
                }
            }
            let mut row = selected.context("Missing staged version")?;
            ensure!(
                row.cksum == *checksum
                    && row.features.is_empty()
                    && row.v == 2
                    && row.yanked != Some(true)
                    && row
                        .rust_version
                        .as_deref()
                        .is_none_or(|v| v == env!("CARGO_PKG_RUST_VERSION")),
                "Invalid staged version or checksum for {name}"
            );
            relocate(
                &mut row.deps,
                self.dependencies
                    .get(name)
                    .context("Missing verified edges")?,
            )?;
            // Preserve the sorted-key sparse wire encoding, including the final newline.
            let mut index = serde_json::to_vec(&json!(&row))?;
            index.push(b'\n');
            packages.push(PackageEntry {
                name: name.to_owned(),
                index: hex::encode(Sha256::digest(&index)),
                archive: checksum.clone(),
            });
            if let Some(work) = directory {
                for (suffix, bytes) in [("index", &index), ("crate", &archive)] {
                    let mut out = File::create_new(work.join(format!("{name}.{suffix}")))?;
                    out.write_all(bytes)?;
                    out.sync_all()?;
                }
            }
        }
        Ok(Registry {
            version: &self.version,
            host: client.address(),
            packages,
        })
    }

    /// A new private service belongs to this invocation and these exact clients.
    pub(super) fn serve<T>(
        &self,
        run: &RunContext,
        peer: &Peer,
        work: &Path,
        count: u32,
        consumer: Client,
        client: impl FnOnce(&RunContext, &str) -> AnyhowResult<T>,
    ) -> AnyhowResult<(T, Value)> {
        ensure!((1..=3).contains(&count), "Unexpected SDK consumer count");
        fs::create_dir(work)?;
        let spec = self.snapshot(Some(work), consumer)?;
        let mut service = peer.command(work, Duration::from_secs(5400))?;
        service.command().arg("registry");
        service.limit_output(1024 * 1024)?;
        let attempt = service.with_service(
            run,
            &work.join("service"),
            &serde_json::to_vec(&spec)?,
            ServiceExit::Success,
            |scope, pid| {
                let started = Instant::now();
                let ready = work.join("ready.json");
                while !ready.try_exists()? {
                    scope.check_active()?;
                    ensure!(
                        started.elapsed() < Duration::from_secs(5),
                        "Registry readiness timed out"
                    );
                    thread::sleep(Duration::from_millis(10));
                }
                let endpoint: Ready = read_json(&ready)?;
                ensure!(
                    endpoint.pid == pid && endpoint.port != 0,
                    "Mismatched registry process"
                );
                let index = format!("sparse+http://{}:{}/", consumer.address(), endpoint.port);
                let value = client(scope, &index)?;
                Ok((value, endpoint, index))
            },
        );
        let recheck = self.snapshot(None, consumer).and_then(|after| {
            ensure!(after == spec, "Registry inputs changed during consumption");
            Ok(())
        });
        let ((value, ready, index), terminal) = match (attempt, recheck) {
            (Err(failure), Err(changed)) => {
                return Err(failure).context(format!("Registry recheck also failed: {changed:#}"))
            }
            (Ok(result), Ok(())) => result,
            (Err(error), _) | (_, Err(error)) => return Err(error),
        };
        terminal.confirmed_exit(Path::new("service"), ExitPolicy::Service)?;
        let (log, _) = terminal.original_logs(&work.join("service"))?;
        let report: Transfers = read_json(&log.path)?;
        report.check(self.version.as_str(), count)?;
        ensure!(
            report.pid == ready.pid
                && report.port == ready.port
                && digest(&log.path)? == log.sha256,
            "Changed registry process or transfer log"
        );
        Ok((
            value,
            json!({"index":index,"peer_sha256":peer.sha256,"packages":spec.packages,"transfers":report,
            "process":terminal.facts,"exit_code":terminal.facts.exit_code,"terminal_sha256":log.sha256}),
        ))
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/registry_source.rs"]
mod tests;
