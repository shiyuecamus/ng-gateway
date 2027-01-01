//! Authenticate the four Cargo archives before registry startup or consumer compilation.
use super::{
    arguments::Stage,
    contract::{Contract, Graph, SdkVersion, PACKAGES},
};
use crate::verify::{
    abi::digest,
    checkout,
    evidence::{decode, regular_digest},
    execution::{CommandSpec, RunContext},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use flate2::bufread::GzDecoder;
use graph::Edge;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    str::from_utf8,
    time::Duration,
};
use tar::{Archive, EntryType};

pub(super) mod graph;
#[cfg(test)]
#[path = "../../../tests/unit/public_archives.rs"]
mod tests;

pub(super) const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_MEMBERS: usize = 16_000;
const MAX_METADATA: u64 = 2 * 1024 * 1024;

/// An editable SDK can only be consumed from the temporary packages produced
/// by this very invocation. No worktree receipt can become a published archive.
#[derive(PartialEq)]
pub(super) struct Worktree {
    head: String,
    source: String,
    changed: BTreeSet<&'static str>,
}

impl Worktree {
    pub(super) fn capture(root: &Path) -> AnyhowResult<Self> {
        let mut changed = BTreeSet::new();
        for package in PACKAGES {
            let rows = checkout::git(
                root,
                &[
                    "--literal-pathspecs",
                    "status",
                    "--porcelain=v1",
                    "--untracked-files=all",
                    "--",
                    package,
                ],
            )?;
            if !rows.is_empty() {
                changed.insert(package);
            }
        }
        Ok(Self {
            head: checkout::git(root, &["rev-parse", "--verify", "HEAD"])?
                .trim()
                .to_owned(),
            source: checkout::working_manifest(root, false)?,
            changed,
        })
    }

    /// Keep the package VCS marks and the actual source selection together.
    pub(super) fn package(
        &self,
        root: &Path,
        work: &Path,
        contract: &Contract,
        graph: &Graph,
        run: &RunContext,
    ) -> AnyhowResult<(Archives, Value)> {
        let packages = work.join("working");
        fs::create_dir(&packages)?;
        let origin = Origin::Working(&self.changed);
        let invocation = origin.package(root, &packages, run)?;
        ensure!(
            Self::capture(root)? == *self,
            "SDK source changed during package verification"
        );
        let actual = Archives::inspect(
            root,
            &packages.join("package"),
            &self.head,
            contract,
            graph,
            origin,
        )?;
        Ok((actual, invocation))
    }

    /// Bind the worktree supplied to the compiler to its freshly captured SDK subset.
    pub(super) fn verify_source(&self, head: &str, materialized: &str) -> AnyhowResult<()> {
        ensure!(
            self.head == head && self.source == materialized,
            "SDK and engineering inputs differ"
        );
        Ok(())
    }

    pub(super) fn exercise(
        self,
        root: &Path,
        work: &Path,
        contract: &Contract,
        graph: &Graph,
        run: &RunContext,
        stage: &Stage,
    ) -> AnyhowResult<Value> {
        let (actual, invocation) = self.package(root, work, contract, graph, run)?;
        let staged = actual.stage()?;
        let mut observations = stage.exercise(root, &staged, contract, run)?;
        ensure!(
            Self::capture(root)? == self,
            "SDK source changed during consumer installation"
        );
        observations["scope"] = json!("local_worktree_installation");
        observations["release_eligible"] = json!(false);
        observations["checkout"] =
            json!({"head":self.head,"materialized":self.source,"dirty_packages":self.changed});
        observations["packaging"] = invocation;
        Ok(observations)
    }
}

#[derive(Clone, Copy)]
enum Origin<'a> {
    Committed,
    Working(&'a BTreeSet<&'static str>),
}

impl Origin<'_> {
    fn package(self, root: &Path, directory: &Path, run: &RunContext) -> AnyhowResult<Value> {
        let mut cargo = CommandSpec::cargo(root, Duration::from_secs(1800))?;
        cargo
            .command()
            .env_remove("CARGO_BUILD_BUILD_DIR")
            .env("CARGO_TARGET_DIR", directory)
            .args([
                "package",
                "--locked",
                "--offline",
                "--registry",
                "crates-io",
                "-j",
                "2",
            ]);
        if matches!(self, Self::Working(_)) {
            // Cargo still builds and verifies each package. Preserve its
            // actual VCS marker. This option is never used for releases.
            cargo.command().arg("--allow-dirty");
        }
        for name in PACKAGES {
            cargo.command().args(["-p", name]);
        }
        let packaging = cargo
            .run(run, &directory.join("packaging"), &[])
            .context("Start offline SDK packaging")?;
        packaging
            .require_success()
            .with_context(|| format!("SDK packaging {:?}", packaging.argv))?;

        Ok(json!({"command":packaging.argv,"facts":packaging.facts}))
    }

    fn check(
        &self,
        data: &Contents,
        name: &str,
        head: &str,
        expected: &BTreeMap<String, String>,
    ) -> AnyhowResult<()> {
        match self {
            Self::Committed => data.verify_sources(name, head, expected),
            Self::Working(changed) => {
                ensure!(
                    data.vcs.git.sha1 == head
                        && data.vcs.path_in_vcs == name
                        && data.vcs.git.dirty == changed.contains(name),
                    "Worktree marker or package identity differs for {name}"
                );
                data.verify_members(name, expected)
            }
        }
    }
}

/// The pinned paths and hashes are the only files eligible for the read-only registry.
pub(super) struct Archives {
    pub(super) directory: PathBuf,
    pub(super) version: SdkVersion,
    pub(super) checksums: BTreeMap<String, String>,
    pub(super) dependencies: BTreeMap<String, BTreeSet<Edge>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VcsInfo {
    git: Revision,
    path_in_vcs: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Revision {
    sha1: String,
    #[serde(default)]
    dirty: bool,
}

/// A member may be read as metadata or verified as opaque source bytes, never extracted.
struct Contents {
    sha256: String,
    manifest: String,
    lock: String,
    vcs: VcsInfo,
    files: BTreeMap<String, String>,
}

impl Contents {
    fn read(path: &Path, stem: &str) -> AnyhowResult<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .with_context(|| format!("Open SDK archive {}", path.display()))?;
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && (1..=MAX_BYTES).contains(&meta.len()),
            "Invalid SDK archive size"
        );
        let mut compressed = Vec::with_capacity(meta.len() as usize);
        file.take(MAX_BYTES + 1).read_to_end(&mut compressed)?;
        ensure!(
            compressed.len() as u64 == meta.len(),
            "SDK archive changed during read"
        );
        let sha256 = hex::encode(Sha256::digest(&compressed));
        let mut reader = GzDecoder::new(compressed.as_slice());
        let mut package = Archive::new(&mut reader);
        let prefix = format!("{stem}/");
        let mut total = 0u64;
        let mut members = BTreeSet::new();
        let mut files = BTreeMap::new();
        let mut metadata = BTreeMap::new();
        for item in package.entries()?.raw(true) {
            let mut item = item?;
            ensure!(
                item.header().entry_type() == EntryType::Regular
                    && item.link_name_bytes().is_none(),
                "Unsupported archive member in {stem}"
            );
            let raw = item.path_bytes();
            let name = from_utf8(&raw)?
                .strip_prefix(&prefix)
                .context("Wrong package path prefix")?
                .to_owned();
            ensure!(
                !name.contains('\\')
                    && name.split('/').all(|s| !matches!(s, "" | "." | ".."))
                    && members.len() < MAX_MEMBERS
                    && members.insert(name.to_lowercase()),
                "Duplicate, aliased or invalid archive member: {name}"
            );
            let size = item.size();
            total = total.checked_add(size).context("Archive size overflow")?;
            ensure!(
                total <= MAX_BYTES,
                "Expanded SDK archive exceeds limit: {stem}"
            );
            if matches!(
                name.as_str(),
                "Cargo.toml" | "Cargo.lock" | ".cargo_vcs_info.json"
            ) {
                ensure!(size <= MAX_METADATA, "Oversized package metadata: {name}");
                let mut data = String::new();
                ensure!(
                    item.read_to_string(&mut data)? as u64 == size,
                    "Truncated package metadata"
                );
                metadata.insert(name, data);
            } else {
                let mut hash = Sha256::new();
                let mut block = [0; 65536];
                let mut consumed = 0;
                loop {
                    let n = item.read(&mut block)?;
                    if n == 0 {
                        break;
                    }
                    hash.update(&block[..n]);
                    consumed += n as u64;
                }
                ensure!(consumed == size, "Truncated package source: {name}");
                files.insert(name, hex::encode(hash.finalize()));
            }
        }
        let mut trailer = Vec::new();
        package
            .into_inner()
            .take(1024 * 1024 + 1)
            .read_to_end(&mut trailer)?;
        ensure!(
            (512..=1024 * 1024).contains(&trailer.len())
                && trailer.len().is_multiple_of(512)
                && trailer.iter().all(|&v| v == 0)
                && reader.into_inner().is_empty(),
            "Invalid SDK archive trailer: {stem}"
        );
        let vcs = decode(
            metadata
                .remove(".cargo_vcs_info.json")
                .context("Missing Cargo VCS identity")?
                .as_bytes(),
        )?;
        Ok(Self {
            sha256,
            manifest: metadata
                .remove("Cargo.toml")
                .context("Missing normalized manifest")?,
            lock: metadata
                .remove("Cargo.lock")
                .context("Missing packaged lock")?,
            vcs,
            files,
        })
    }

    /// A matching Git marker does not excuse a missing, extra or altered source member.
    fn verify_sources(
        &self,
        name: &str,
        head: &str,
        expected: &BTreeMap<String, String>,
    ) -> AnyhowResult<()> {
        ensure!(
            self.vcs.git.sha1 == head && !self.vcs.git.dirty && self.vcs.path_in_vcs == name,
            "The {name} archive belongs to different or uncommitted release sources"
        );
        self.verify_members(name, expected)
    }

    fn verify_members(&self, name: &str, expected: &BTreeMap<String, String>) -> AnyhowResult<()> {
        for (file, sha) in expected {
            let actual = self
                .files
                .get(file)
                .with_context(|| format!("Missing packaged source {name}/{file}"))?;
            ensure!(
                actual == sha,
                "Staged SDK source differs from current {name}/{file}"
            );
        }
        if let Some(extra) = self.files.keys().find(|file| !expected.contains_key(*file)) {
            anyhow::bail!("Unregistered packaged source {name}/{extra}");
        }
        Ok(())
    }
}

/// Enumerate all authored public files before considering the claimed package inventory.
fn sources(root: &Path, name: &str, contract: &Contract) -> AnyhowResult<BTreeMap<String, String>> {
    let package = root.join(name);
    ensure!(
        package.canonicalize()? == package,
        "Redirected public package: {name}"
    );
    let mut expected = BTreeMap::new();
    let mut pending = vec![package.join("src")];
    if name == "ng-gateway-plugin-wire" {
        pending.push(package.join("tests"));
    }
    while let Some(directory) = pending.pop() {
        ensure!(
            directory.symlink_metadata()?.is_dir(),
            "Invalid package source directory"
        );
        for item in fs::read_dir(directory)? {
            let item = item?;
            let file = item.path();
            let kind = item.file_type()?;
            if kind.is_dir() {
                pending.push(file);
                continue;
            }
            ensure!(
                kind.is_file(),
                "Unsupported package source: {}",
                file.display()
            );
            let relative = file
                .strip_prefix(&package)?
                .to_str()
                .context("Invalid archive member")?;
            ensure!(
                expected.len() < MAX_MEMBERS
                    && expected
                        .insert(relative.to_owned(), digest(&file)?)
                        .is_none(),
                "Excessive or duplicate authored files"
            );
        }
    }
    ensure!(
        expected.contains_key("src/lib.rs"),
        "Missing library entry for {name}"
    );
    let mut required = vec!["Cargo.toml"];
    if name == "ng-gateway-sdk" {
        required.extend([
            "build.rs",
            "build_environment.rs",
            "build_identity/mod.rs",
            "build_identity/selection.rs",
            "build_identity/source_roles.rs",
            "README.md",
            "boot-contract",
            &contract.header,
        ]);
    }
    for path in required {
        let original = package.join(path);
        ensure!(
            original.canonicalize()? == original && original.is_file(),
            "Redirected SDK metadata: {path}"
        );
        expected.insert(
            if path == "Cargo.toml" {
                "Cargo.toml.orig"
            } else {
                path
            }
            .to_owned(),
            digest(&original)?,
        );
    }
    Ok(expected)
}

impl Archives {
    /// Build and authenticate a clean release with all original VCS checks intact.
    pub(super) fn package(
        root: &Path,
        directory: &Path,
        commit: &str,
        contract: &Contract,
        graph: &Graph,
        run: &RunContext,
    ) -> AnyhowResult<Self> {
        Origin::Committed.package(root, directory, run)?;
        Self::open(root, &directory.join("package"), commit, contract, graph)
            .context("Verify offline SDK packages against the selected checkout")
    }

    /// Verify manifest, archive contents and lock edges in publication order.
    pub(super) fn open(
        root: &Path,
        directory: &Path,
        head: &str,
        contract: &Contract,
        graph: &Graph,
    ) -> AnyhowResult<Self> {
        Self::inspect(root, directory, head, contract, graph, Origin::Committed)
    }

    fn inspect(
        root: &Path,
        directory: &Path,
        head: &str,
        contract: &Contract,
        graph: &Graph,
        origin: Origin<'_>,
    ) -> AnyhowResult<Self> {
        ensure!(
            head.len() == 40
                && head
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "Invalid release commit"
        );
        let directory = directory.canonicalize()?;
        ensure!(directory.is_dir(), "Missing SDK package directory");
        let mut checksums = BTreeMap::new();
        let mut dependencies = BTreeMap::new();
        for name in PACKAGES {
            let expected = sources(root, name, contract)?;
            let stem = format!("{name}-{}", contract.version);
            let file = directory.join(format!("{stem}.crate"));
            let data = Contents::read(&file, &stem)?;
            origin.check(&data, name, head, &expected)?;
            let package = graph
                .packages
                .iter()
                .find(|package| package.name == name)
                .context("Unresolved public crate")?;
            let edges = graph::normalized(&data.manifest, package, contract.version.as_str())?;
            graph::lock(&data.lock, name, contract.version.as_str(), &checksums)?;
            ensure!(
                regular_digest(&file, MAX_BYTES)? == data.sha256
                    && sources(root, name, contract)? == expected,
                "Package input changed: {name}"
            );
            checksums.insert(name.to_owned(), data.sha256);
            dependencies.insert(name.to_owned(), edges);
        }
        Ok(Self {
            directory,
            version: contract.version.clone(),
            checksums,
            dependencies,
        })
    }

    /// Recheck every byte at the actual handoff point, including packages used only transitively.
    pub(super) fn recheck(&self) -> AnyhowResult<()> {
        for name in PACKAGES {
            let file = self
                .directory
                .join(format!("{name}-{}.crate", self.version));
            ensure!(
                file.canonicalize()? == file
                    && self.checksums.get(name) == Some(&regular_digest(&file, MAX_BYTES)?)
                    && self.dependencies.contains_key(name),
                "Staged archive changed: {name}"
            );
        }
        Ok(())
    }
}
