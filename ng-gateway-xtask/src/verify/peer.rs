//! Select the independent verification program by its actual Cargo identity.
use super::{
    cargo,
    evidence::{read_json, regular_digest},
    execution::{CommandSpec, RunContext},
};
use crate::package::native::{ImageKind, Target};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::Value;
use std::{
    fs::{self, File, Permissions},
    io::{self, Seek},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

const NAME: &str = "ng-gateway-verification-peer";

/// Cargo IDs are opaque. Resolve the selected package from metadata before
/// consuming a compiler event, for both a new build and a retained worker.
struct Declaration {
    package: String,
    manifest: PathBuf,
    source: PathBuf,
    executable: PathBuf,
}

#[derive(Deserialize)]
struct Binary {
    name: String,
    src_path: PathBuf,
    kind: [String; 1],
    crate_types: [String; 1],
}

impl Declaration {
    fn read(root: &Path, path: &Path) -> AnyhowResult<Self> {
        let data: Value = read_json(path)?;
        let manifest = root.join("ng-gateway-xtask/peers/Cargo.toml");
        let source = manifest.with_file_name("src").join("main.rs");
        let mut owners = data["packages"]
            .as_array()
            .context("No Cargo packages")?
            .iter()
            .filter(|row| row["name"] == NAME);
        let owner = owners.next().context("No verification peer")?;
        let id = owner["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .context("Missing peer package ID")?;
        let mut targets = owner["targets"]
            .as_array()
            .context("Missing peer targets")?
            .iter()
            .filter(|row| row["name"] == NAME);
        let bin = Binary::deserialize(targets.next().context("Missing Cargo peer target")?)?;
        let directory = PathBuf::deserialize(&data["target_directory"])?;
        ensure!(
            owners.next().is_none()
                && targets.next().is_none()
                && data["version"] == 1
                && PathBuf::deserialize(&data["workspace_root"])? == root
                && owner.get("source") == Some(&Value::Null)
                && PathBuf::deserialize(&owner["manifest_path"])? == manifest
                && manifest.canonicalize()? == manifest
                && source.canonicalize()? == source
                && bin.src_path == source
                && bin.kind == ["bin"]
                && bin.crate_types == ["bin"]
                && directory.is_absolute()
                && data["workspace_members"].as_array().is_some_and(|ids| ids
                    .iter()
                    .filter(|v| **v == id)
                    .count()
                    == 1),
            "Invalid peer package ownership"
        );
        Ok(Self {
            package: id.to_owned(),
            manifest,
            source,
            executable: directory.join("debug").join(NAME),
        })
    }

    fn select(self, log: &Path) -> AnyhowResult<PathBuf> {
        let events = cargo::events(log)?;
        let mut matching = events.iter().filter(|event| {
            event["reason"] == "compiler-artifact" && event["target"]["name"] == NAME
        });
        let row = matching.next().context("No verification program built")?;
        let bin = Binary::deserialize(&row["target"])?;
        ensure!(
            matching.next().is_none()
                && row["package_id"] == self.package
                && PathBuf::deserialize(&row["manifest_path"])? == self.manifest
                && bin.name == NAME
                && bin.src_path == self.source
                && bin.kind == ["bin"]
                && bin.crate_types == ["bin"]
                && row["profile"]["test"] == false
                && row["profile"]["debug_assertions"] == true
                && row["profile"]["opt_level"] == "0"
                && row["features"].as_array().is_some_and(Vec::is_empty)
                && PathBuf::deserialize(&row["executable"])? == self.executable
                && <[PathBuf; 1]>::deserialize(&row["filenames"])?[0] == self.executable
                && self.executable.canonicalize()? == self.executable
                && self.executable.is_file(),
            "Unrelated verification program in Cargo output"
        );
        Ok(self.executable)
    }
}

/// The peer is a binary product of this exact workspace. Never use a PATH fallback.
pub(crate) struct Peer {
    path: PathBuf,
    pub(crate) sha256: String,
}

impl Peer {
    /// Resolve the declared native target before reading any build output.
    pub(crate) fn build(root: &Path, capture: &Path, run: &RunContext) -> AnyhowResult<Self> {
        let mut metadata = CommandSpec::cargo(root, Duration::from_secs(60))?;
        metadata
            .command()
            .args(["metadata", "--locked", "--no-deps", "--format-version=1"]);
        let result = metadata.run(run, &capture.join("peer-metadata"), &[])?;
        result.require_success()?;
        let declaration =
            Declaration::read(root, &result.log.context("Missing peer metadata")?.path)?;
        let mut build = CommandSpec::cargo(root, Duration::from_secs(600))?;
        build.command().args([
            "build",
            "--locked",
            "-j",
            "1",
            "-p",
            NAME,
            "--bin",
            NAME,
            "--message-format=json-render-diagnostics",
        ]);
        let output = build.run(run, &capture.join("peer-build"), &[])?;
        output.require_success()?;
        let executable = declaration.select(&output.log.context("No peer events")?.path)?;
        let sha256 = regular_digest(&executable, u64::MAX)?;
        let path = capture.join(NAME);
        let mut file = File::create_new(&path)?;
        let mut built = File::open(&executable)?;
        Target::host()?.verify(&mut built, ImageKind::Program)?;
        built.rewind()?;
        io::copy(&mut built, &mut file)?;
        file.set_permissions(Permissions::from_mode(0o500))?;
        file.sync_all()?;
        ensure!(
            regular_digest(&executable, u64::MAX)? == sha256
                && regular_digest(&path, u64::MAX)? == sha256,
            "Peer changed during capture"
        );
        Ok(Self { path, sha256 })
    }

    /// Cross-check the peer's kernel-selected loopback port against its exclusive local marker.
    pub(crate) fn select_port(&self, work: &Path, run: &RunContext) -> AnyhowResult<u16> {
        let mut command = self.command(work, Duration::from_secs(5))?;
        command.command().arg("gateway-port");
        let status = command.run(run, &work.join("port"), &[])?;
        status.require_success()?;
        let selected: u16 = read_json(&status.log.context("Missing peer port")?.path)?;
        let marker = work.join(".gateway-port");
        ensure!(
            selected != 0
                && marker.canonicalize()? == marker
                && marker.is_file()
                && marker.metadata()?.len() <= 5
                && fs::read_to_string(marker)? == selected.to_string(),
            "Inconsistent local peer port"
        );
        Ok(selected)
    }

    /// Only an owned worker's exact registered peer may be opened for a retained comparison.
    pub(super) fn retained(root: &Path, capture: &Path, expected: &str) -> AnyhowResult<Self> {
        let peer = Self {
            path: capture.join(NAME),
            sha256: expected.into(),
        };
        let program = peer.verified()?;
        Target::host()?.verify(&mut File::open(program)?, ImageKind::Program)?;
        let product = Declaration::read(root, &capture.join("peer-metadata.stdout"))?
            .select(&capture.join("peer-build.stdout"))?;
        ensure!(
            product == root.join("target/debug").join(NAME)
                && regular_digest(&product, u64::MAX)? == expected,
            "Different retained verification peer compiler product"
        );
        Ok(peer)
    }

    /// Recheck the private snapshot immediately before spawning each role.
    pub(crate) fn verified(&self) -> AnyhowResult<&Path> {
        ensure!(
            self.path.canonicalize()? == self.path
                && regular_digest(&self.path, u64::MAX)? == self.sha256,
            "Changed peer image"
        );
        Ok(&self.path)
    }

    /// Test processes receive only this invocation's verified executable and its content digest.
    pub(crate) fn bind(&self, command: &mut Command) -> AnyhowResult<()> {
        command
            .env("NG_GATEWAY_VERIFICATION_PEER", self.verified()?)
            .env("NG_GATEWAY_VERIFICATION_PEER_SHA256", &self.sha256);
        Ok(())
    }

    pub(crate) fn command(&self, work: &Path, timeout: Duration) -> AnyhowResult<CommandSpec> {
        CommandSpec::new(self.verified()?, work, timeout)
    }
}
