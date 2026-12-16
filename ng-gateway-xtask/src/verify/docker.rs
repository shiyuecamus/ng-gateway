//! Local Docker engine operations with per-command captures and bounded resource ownership.
use super::{
    abi::digest,
    evidence::decode,
    execution::{CommandSpec, ProcessOutcome, RunContext},
};
use crate::{
    build_artifacts::is_sha256,
    sdk::oci::{Image, Layout},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    cell::Cell,
    fs,
    os::unix::fs::{self as unix_fs, FileTypeExt},
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};
use uuid::Uuid;

/// Only the read-only context lookup uses Docker's normal context directory.
pub(crate) struct Engine {
    work: PathBuf,
    endpoint: String,
    next: Cell<u32>,
}

/// Only fields returned by image inspect are retained. The selected OCI config
/// remains an independent expectation, including ordered uncompressed layer IDs.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct LoadedImage {
    pub(crate) id: String,
    architecture: String,
    os: String,
    #[serde(rename = "RootFS")]
    root: RootFs,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
struct RootFs {
    #[serde(rename = "Type")]
    kind: String,
    layers: Vec<String>,
}

impl LoadedImage {
    pub(super) fn check(&self, image: &Image) -> AnyhowResult<()> {
        let diffs = &image.configuration.rootfs.diff_ids;
        ensure!(
            self.id == image.config
                && self.architecture == image.configuration.architecture
                && self.os == "linux"
                && self.root.kind == "layers"
                && self.root.layers == *diffs,
            "The loaded platform or ordered root filesystem differs from the selected OCI identity"
        );
        Ok(())
    }
}

impl Engine {
    /// Use the exact selected dist bytes under the Dockerfile's UI builder name.
    pub(super) fn ui_context(work: &Path, store: &Path, tree: &str) -> AnyhowResult<String> {
        let context = work.join("frontend");
        let input = store.join("objects").join(tree);
        let destination = context.join("app/ng-gateway-ui/apps/web-antd/dist");
        fs::create_dir_all(&destination)?;
        let mut pending = vec![input.clone()];
        while let Some(dir) = pending.pop() {
            for item in fs::read_dir(dir)? {
                let item = item?;
                let path = item.path();
                let out = destination.join(path.strip_prefix(&input)?);
                if item.file_type()?.is_dir() {
                    fs::create_dir(&out)?;
                    pending.push(path);
                } else {
                    ensure!(
                        item.file_type()?.is_file() && path.canonicalize()? == path,
                        "Unexpected UI asset"
                    );
                    fs::copy(&path, &out)?;
                    ensure!(
                        digest(&path)? == digest(&out)?,
                        "UI changed during image build"
                    );
                }
            }
        }
        Ok(format!("ui-builder={}", context.display()))
    }

    pub(super) fn buildx_program(&self) -> AnyhowResult<PathBuf> {
        Ok(self
            .work
            .join(".docker/cli-plugins/docker-buildx")
            .canonicalize()?)
    }

    /// Preserve an installed plugin without copying the user's client configuration or credentials.
    pub(crate) fn buildx(&self, run: &RunContext) -> AnyhowResult<String> {
        let mut query = CommandSpec::tool("docker", &self.work, Duration::from_secs(20))?;
        query.inherit(&["HOME", "DOCKER_CONFIG"]);
        query.command().args([
            "--host",
            &self.endpoint,
            "info",
            "--format",
            r#"{{range .ClientInfo.Plugins}}{{if eq .Name "buildx"}}{{.Path}}{{end}}{{end}}"#,
        ]);
        let result = query.run(run, &self.work.join("plugin-location"), &[])?;
        result.require_success()?;
        let text = fs::read_to_string(result.log.context("Missing plugin location")?.path)?;
        let reported = Path::new(text.trim());
        ensure!(
            reported.is_absolute()
                && reported
                    .file_name()
                    .is_some_and(|name| name == "docker-buildx"),
            "Missing Buildx executable"
        );
        let plugin = reported.canonicalize()?;
        ensure!(plugin.is_file(), "Invalid Buildx executable");
        let hash = digest(&plugin)?;
        let plugins = self.work.join(".docker/cli-plugins");
        fs::create_dir_all(&plugins)?;
        unix_fs::symlink(&plugin, plugins.join("docker-buildx"))?;
        let version = self.read(run, &["buildx", "version"], 10)?;
        ensure!(
            version.contains("github.com/docker/buildx") && digest(&plugin)? == hash,
            "Different Buildx plugin"
        );
        Ok(hash)
    }

    pub(crate) fn local(work: &Path, run: &RunContext) -> AnyhowResult<Self> {
        fs::create_dir(work)?;
        let mut lookup = CommandSpec::tool("docker", work, Duration::from_secs(10))?;
        lookup.inherit(&["HOME", "DOCKER_CONFIG", "DOCKER_CONTEXT"]);
        lookup.command().args([
            "context",
            "inspect",
            "--format",
            "{{.Endpoints.docker.Host}}",
        ]);
        let response = lookup.run(run, &work.join("engine"), &[])?;
        response.require_success()?;
        let endpoint = fs::read_to_string(response.log.context("Missing engine context")?.path)?
            .trim()
            .to_owned();
        let socket = Path::new(
            endpoint
                .strip_prefix("unix://")
                .context("Expected a local engine")?,
        );
        ensure!(
            socket.is_absolute() && socket.metadata()?.file_type().is_socket(),
            "Invalid Docker endpoint"
        );
        Ok(Self {
            work: work.to_owned(),
            endpoint,
            next: Cell::new(0),
        })
    }

    pub(crate) fn command(&self, seconds: u64) -> AnyhowResult<(CommandSpec, PathBuf)> {
        let index = self
            .next
            .get()
            .checked_add(1)
            .context("Container request overflow")?;
        self.next.set(index);
        let mut spec = CommandSpec::tool("docker", &self.work, Duration::from_secs(seconds))?;
        spec.command()
            .env("HOME", &self.work)
            .args(["--host", &self.endpoint]);
        Ok((spec, self.work.join(format!("docker-{index}"))))
    }

    pub(crate) fn execute(
        &self,
        run: &RunContext,
        args: &[&str],
        seconds: u64,
    ) -> AnyhowResult<ProcessOutcome> {
        let (mut spec, capture) = self.command(seconds)?;
        spec.command().args(args);
        let outcome = spec.run(run, &capture, &[])?;
        outcome.require_success()?;
        Ok(outcome)
    }

    pub(crate) fn read(
        &self,
        run: &RunContext,
        args: &[&str],
        seconds: u64,
    ) -> AnyhowResult<String> {
        let outcome = self.execute(run, args, seconds)?;
        let log = outcome.log.context("Missing engine response")?;
        ensure!(
            log.bytes <= 4 * 1024 * 1024 && digest(&log.path)? == log.sha256,
            "Changed or oversized engine output"
        );
        Ok(fs::read_to_string(log.path)?.trim().to_owned())
    }

    /// Load exactly one verified image under a fresh private tag and retire only that binding.
    pub(crate) fn with_image<T>(
        &self,
        run: &RunContext,
        layout: &mut Layout,
        image: &Image,
        staging: &Path,
        use_image: impl FnOnce(&str, &LoadedImage) -> AnyhowResult<T>,
    ) -> AnyhowResult<T> {
        let local = staging.join("load.tar");
        let tag = format!("ng-qualification-{}:private", Uuid::new_v4().simple());
        layout.docker_archive(image, &tag, &local)?;
        let filter = format!("reference={tag}");
        let lookup = |ctx: &RunContext| {
            self.read(
                ctx,
                &["image", "ls", "--no-trunc", "--quiet", "--filter", &filter],
                10,
            )
        };
        ensure!(lookup(run)?.is_empty(), "Temporary image already exists");
        let result = (|| {
            self.execute(
                run,
                &[
                    "image",
                    "load",
                    "--input",
                    local.to_str().context("Invalid archive path")?,
                ],
                300,
            )?;
            ensure!(
                lookup(run)? == image.config,
                "Docker loaded a different image"
            );
            let [loaded]: [LoadedImage; 1] =
                decode(self.read(run, &["image", "inspect", &tag], 20)?.as_bytes())?;
            loaded.check(image)?;
            use_image(&tag, &loaded)
        })();
        let cleanup = (|| {
            let ctx = RunContext::teardown();
            let selected = lookup(&ctx)?;
            if !selected.is_empty() {
                ensure!(
                    selected == image.config,
                    "Refusing to remove a replacement image"
                );
                self.execute(&ctx, &["image", "rm", &tag], 60)?;
            }
            ensure!(lookup(&ctx)?.is_empty(), "Temporary runtime image remains");
            fs::remove_file(local)?;
            Ok(())
        })();
        match (result, cleanup) {
            (result, Ok(())) => result,
            (Err(error), Err(cleanup)) => {
                Err(error).context(format!("Image cleanup also failed: {cleanup:#}"))
            }
            (_, Err(error)) => Err(error),
        }
    }

    pub(crate) fn owned(&self, run: &RunContext, name: &str) -> AnyhowResult<Option<Value>> {
        let filter = format!("label=ng-gateway.owner={name}");
        let id = self.read(
            run,
            &[
                "container",
                "ls",
                "--all",
                "--quiet",
                "--no-trunc",
                "--filter",
                &filter,
            ],
            15,
        )?;
        if id.is_empty() {
            return Ok(None);
        }
        ensure!(is_sha256(&id), "Ambiguous container owner");
        let raw = self.read(run, &["container", "inspect", &id], 15)?;
        let [container]: [Value; 1] = decode(raw.as_bytes())?;
        ensure!(
            container["Id"] == id
                && container["Name"] == format!("/{name}")
                && container["Config"]["Labels"]["ng-gateway.owner"] == name,
            "Refusing foreign container"
        );
        Ok(Some(container))
    }

    /// Give a child the same local socket, independent of the user's context and Docker home.
    pub(super) fn bind(&self, command: &mut Command) {
        command
            .env_remove("DOCKER_CONTEXT")
            .env("DOCKER_HOST", &self.endpoint);
    }

    /// An anonymous volume must be removed by the owning container's retirement.
    pub(crate) fn volume_retired(&self, id: &str) -> AnyhowResult<()> {
        ensure!(is_sha256(id), "Invalid Docker volume identity");
        let remaining = self.read(
            &RunContext::teardown(),
            &[
                "volume",
                "ls",
                "--quiet",
                "--filter",
                &format!("name=^{id}$"),
            ],
            15,
        )?;
        ensure!(
            remaining.is_empty(),
            "A private Docker volume survived retirement: {id}"
        );
        Ok(())
    }

    pub(crate) fn retire(&self, name: &str, expected: Option<&str>) -> AnyhowResult<()> {
        let run = RunContext::teardown();
        if let Some(container) = self.owned(&run, name)? {
            let id = container["Id"]
                .as_str()
                .context("Missing created container ID")?;
            ensure!(
                expected.is_none_or(|actual| id == actual),
                "Refusing a replacement container"
            );
            let stopped = if container["State"]["Running"] == true {
                self.execute(&run, &["stop", "--timeout", "10", id], 25)
                    .map(|_| ())
            } else {
                Ok(())
            };
            let removed = self.execute(&run, &["rm", "--force", "--volumes", id], 20);
            ensure!(
                self.owned(&run, name)?.is_none(),
                "Verification container did not retire"
            );
            removed?;
            stopped?;
        }
        Ok(())
    }

    /// Distribution preparation may use the package repositories. Application bytes may enter
    /// the guest only after its sole external interface has been disconnected.
    pub(super) fn isolated<T>(
        &self,
        run: &RunContext,
        platform: &str,
        image: &str,
        dependencies: &[&[&str]],
        client: impl FnOnce(&Guest<'_>) -> AnyhowResult<T>,
    ) -> AnyhowResult<T> {
        let name = format!("ng-qualification-{}", Uuid::new_v4().simple());
        let label = format!("ng-gateway.owner={name}");
        let result = (|| {
            ensure!(
                matches!(platform, "linux/arm64" | "linux/amd64"),
                "Unregistered Linux platform"
            );
            let offline = dependencies.is_empty();
            let network = if offline { "none" } else { "bridge" };
            let pull = if offline { "never" } else { "missing" };
            let id = self.read(
                run,
                &[
                    "container",
                    "create",
                    "--name",
                    &name,
                    "--label",
                    &label,
                    "--init",
                    "--platform",
                    platform,
                    "--pull",
                    pull,
                    "--network",
                    network,
                    "--entrypoint",
                    "/bin/sleep",
                    image,
                    "3600",
                ],
                300,
            )?;
            ensure!(is_sha256(&id), "Docker omitted its container ID");
            let guest = Guest {
                engine: self,
                id: &id,
                run,
            };
            let original = self
                .owned(run, &name)?
                .context("Missing created container")?;
            let actual = self.read(
                run,
                &[
                    "image",
                    "inspect",
                    "--format",
                    "{{.Os}}/{{.Architecture}} {{.Id}}",
                    image,
                ],
                15,
            )?;
            ensure!(
                actual
                    == format!(
                        "{platform} {}",
                        original["Image"].as_str().context("Missing image")?
                    )
                    && original["Id"] == id
                    && original["HostConfig"]["Privileged"] == false
                    && original["Mounts"].as_array().is_some_and(|a| a.is_empty())
                    && original["HostConfig"]["PidMode"] != "host",
                "Guest does not own a private filesystem and process namespace"
            );
            self.execute(run, &["start", &id], 30)?;
            for args in dependencies {
                guest.exec(args, 300)?;
            }
            if !offline {
                self.execute(run, &["network", "disconnect", "bridge", &id], 25)?;
            }
            let active = self
                .owned(run, &name)?
                .context("Guest lost during initial setup")?;
            ensure!(
                active["Id"] == id
                    && active["State"]["Running"] == true
                    && active["NetworkSettings"]["Networks"]
                        .as_object()
                        .is_some_and(|nets| nets.keys().all(|key| key == "none")),
                "Packaging guest is still connected to a network"
            );
            client(&guest)
        })();
        match (result, self.retire(&name, None)) {
            (result, Ok(())) => result,
            (Err(error), Err(cleanup)) => {
                Err(error).context(format!("Guest retirement failed: {cleanup:#}"))
            }
            (_, Err(error)) => Err(error),
        }
    }
}

/// All operations borrow an immutable container ID. No shell evaluates paths or commands.
pub(super) struct Guest<'a> {
    pub(super) engine: &'a Engine,
    pub(super) id: &'a str,
    pub(super) run: &'a RunContext,
}

impl Guest<'_> {
    pub(super) fn exec(&self, args: &[&str], seconds: u64) -> AnyhowResult<String> {
        let mut command = vec!["exec", self.id];
        command.extend_from_slice(args);
        self.engine.read(self.run, &command, seconds)
    }

    pub(crate) fn read(&self, source: &str, destination: &Path) -> AnyhowResult<()> {
        let remote = format!("{}:{source}", self.id);
        ensure!(
            !destination.try_exists()?,
            "Refusing overwritten Docker output"
        );
        self.engine.execute(
            self.run,
            &[
                "cp",
                &remote,
                destination.to_str().context("Non-UTF-8 output")?,
            ],
            120,
        )?;
        Ok(())
    }

    pub(super) fn write(&self, source: &Path, destination: &str) -> AnyhowResult<()> {
        ensure!(
            source.is_file() && source.canonicalize()? == source,
            "Redirected Docker input"
        );
        let remote = format!("{}:{destination}", self.id);
        self.engine.execute(
            self.run,
            &["cp", source.to_str().context("Non-UTF-8 input")?, &remote],
            120,
        )?;
        Ok(())
    }
}
