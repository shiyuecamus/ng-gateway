//! Select the independent verification program by its actual Cargo identity.
use super::{
    abi::digest,
    cargo,
    evidence::read_json,
    execution::{CommandSpec, RunContext},
};
use crate::package::native::{ImageKind, Target};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    fs::{self, File, Permissions},
    io::{self, Seek},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

const NAME: &str = "ng-gateway-verification-peer";

/// The peer is a binary product of this exact workspace. Never use a PATH fallback.
pub(crate) struct Peer {
    path: PathBuf,
    pub(crate) sha256: String,
}

impl Peer {
    /// Resolve the declared native target before reading any build output.
    pub(crate) fn build(root: &Path, capture: &Path, run: &RunContext) -> AnyhowResult<Self> {
        let manifest = root.join("ng-gateway-xtask/peers/Cargo.toml");
        let source = manifest.with_file_name("src").join("main.rs");
        let mut metadata = CommandSpec::cargo(root, Duration::from_secs(60))?;
        metadata
            .command()
            .args(["metadata", "--locked", "--no-deps", "--format-version=1"]);
        let result = metadata.run(run, &capture.join("peer-metadata"), &[])?;
        result.require_success()?;
        let data: Value = read_json(&result.log.context("Missing peer metadata")?.path)?;
        let mut matching = data["packages"]
            .as_array()
            .context("No Cargo packages")?
            .iter()
            .filter(|row| row["name"] == NAME);
        let package = matching
            .next()
            .context("The selected peer package does not exist")?;
        ensure!(
            matching.next().is_none()
                && data["workspace_root"] == json!(root)
                && package["manifest_path"] == json!(manifest)
                && package["source"].is_null()
                && package["id"].is_string()
                && data["workspace_members"]
                    .as_array()
                    .is_some_and(|ids| ids.contains(&package["id"])),
            "Invalid peer package ownership"
        );
        let target = Path::new(
            data["target_directory"]
                .as_str()
                .context("No Cargo target directory")?,
        );
        let executable = target.join("debug").join(NAME);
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
        let records = cargo::events(&output.log.context("No peer events")?.path)?;
        let mut selected = records.iter().filter(|event| {
            event["reason"] == "compiler-artifact" && event["target"]["name"] == NAME
        });
        let row = selected.next().context("No verification program built")?;
        ensure!(
            selected.next().is_none()
                && row["package_id"] == package["id"]
                && row["manifest_path"] == json!(manifest)
                && row["target"]["src_path"] == json!(source)
                && row["target"]["kind"] == json!(["bin"])
                && row["target"]["crate_types"] == json!(["bin"])
                && row["profile"]["test"] == false
                && row["executable"] == json!(executable)
                && row["filenames"] == json!([executable])
                && executable.canonicalize()? == executable,
            "Unrelated verification program in Cargo output"
        );
        let sha256 = digest(&executable)?;
        let path = capture.join(NAME);
        let mut file = File::create_new(&path)?;
        let mut built = File::open(&executable)?;
        Target::host()?.verify(&mut built, ImageKind::Program)?;
        built.rewind()?;
        io::copy(&mut built, &mut file)?;
        file.set_permissions(Permissions::from_mode(0o500))?;
        file.sync_all()?;
        ensure!(
            digest(&executable)? == sha256 && digest(&path)? == sha256,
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
    pub(super) fn retained(capture: &Path, expected: &str) -> AnyhowResult<Self> {
        let peer = Self {
            path: capture.join(NAME),
            sha256: expected.into(),
        };
        let program = peer.verified()?;
        Target::host()?.verify(&mut File::open(program)?, ImageKind::Program)?;
        let records = cargo::events(&capture.join("peer-build.stdout"))?;
        ensure!(
            records
                .iter()
                .filter(|event| event["reason"] == "compiler-artifact"
                    && event["target"]["name"] == NAME
                    && event["profile"]["test"] == false
                    && event["executable"].is_string())
                .count()
                == 1,
            "Missing retained verification peer compiler event"
        );
        Ok(peer)
    }

    /// Recheck the private snapshot immediately before spawning each role.
    pub(crate) fn verified(&self) -> AnyhowResult<&Path> {
        ensure!(
            self.path.canonicalize()? == self.path && digest(&self.path)? == self.sha256,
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
