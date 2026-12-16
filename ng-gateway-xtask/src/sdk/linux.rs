//! Independent Cargo consumers run inside the exact compiler images selected by the Dockerfile.
use super::{
    archive::Archives,
    consumers::{Consumer, Role, ADMISSION, EXTERNAL},
    contract::Contract,
    oci::{
        self,
        descriptor::{Index, Manifest},
    },
    qualification::Trace,
    registry::Client,
};
use crate::{
    build_artifacts::is_sha256,
    package::native::{ImageKind, Target},
    verify::{
        abi::digest,
        cargo, cases,
        docker::Engine,
        evidence::{decode, read_json},
        execution::{build_jobs, RunContext},
        peer::Peer,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use rustix::process as unix_process;
use semver::Version;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    time::Duration,
};
use toml_edit::{DocumentMut, Item};
use uuid::Uuid;

pub(super) const RUST: &str = "docker.io/library/rust";

pub(super) fn toolchain(root: &Path) -> AnyhowResult<(String, String)> {
    let dockerfile = fs::read_to_string(root.join("deploy/docker/gateway.Dockerfile"))?;
    let mut pins = dockerfile
        .lines()
        .filter_map(|s| s.strip_prefix("ARG RUST_VERSION="));
    let (version, digest) = pins
        .next()
        .and_then(|v| v.split_once('@'))
        .context("No immutable Rust compiler index")?;
    let toolchain = fs::read_to_string(root.join("rust-toolchain.toml"))?.parse::<DocumentMut>()?;
    let channel = toolchain
        .get("toolchain")
        .and_then(|t| t.get("channel"))
        .and_then(Item::as_str)
        .context("Missing Rust channel")?;
    ensure!(
        pins.next().is_none()
            && version == format!("{channel}-bookworm")
            && digest.strip_prefix("sha256:").is_some_and(is_sha256),
        "Wrong Rust compiler source or toolchain"
    );
    Ok((channel.to_owned(), digest.to_owned()))
}

pub(super) struct Compiler {
    pub(super) target: Target,
    pub(super) evidence: Value,
    image: String,
    pub(super) raw_index: String,
    pub(super) raw_manifest: String,
}

fn raw(engine: &Engine, run: &RunContext, expected: &str) -> AnyhowResult<String> {
    let output = engine.execute(
        run,
        &[
            "buildx",
            "imagetools",
            "inspect",
            "--raw",
            &format!("{RUST}@{expected}"),
        ],
        45,
    )?;
    let stream = output.log.context("No original Rust image manifest")?;
    ensure!(
        stream.bytes <= oci::DESCRIPTOR
            && format!("sha256:{}", stream.sha256) == expected
            && digest(&stream.path)? == stream.sha256,
        "Compiler manifest byte identity changed"
    );
    let raw = fs::read_to_string(&stream.path)?;
    Ok(raw)
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct InstalledCompiler {
    id: String,
    architecture: String,
    os: String,
}

impl Compiler {
    pub(super) fn resolve(
        root: &Path,
        engine: &Engine,
        run: &RunContext,
    ) -> AnyhowResult<Vec<Self>> {
        let (version, index) = toolchain(root)?;
        let buildx = engine.buildx(run)?;
        let raw_index = raw(engine, run, &index)?;
        let list = Index::read(&raw_index, &index)?;
        let machine = engine.read(run, &["info", "--format", "{{.Architecture}}"], 20)?;
        ensure!(
            matches!(machine.as_str(), "aarch64" | "x86_64"),
            "Unexpected Docker architecture"
        );
        let mut selections = Vec::new();
        for target in Target::LINUX {
            let arch = target.architecture()?;
            let desc = list.compiler(target)?;
            let child = &desc.digest;
            let raw_manifest = raw(engine, run, child)?;
            desc.check(oci::MANIFEST, raw_manifest.len() as u64)?;
            let manifest = Manifest::read(&raw_manifest, child)?;
            let config = &manifest.config.digest;
            let image = format!("{RUST}@{child}");
            let installed = engine.read(
                run,
                &[
                    "image",
                    "ls",
                    "--no-trunc",
                    "--quiet",
                    "--filter",
                    &format!("reference={image}"),
                ],
                15,
            )?;
            if installed.is_empty() {
                let (mut probe, path) = engine.command(15)?;
                probe.command().args(["image", "inspect", &image]);
                let check = probe.run(run, &path, &[])?;
                if check.require_success().is_err() {
                    ensure!(
                        check.facts.exit_code == Some(1)
                            && check.stderr.as_ref().is_some_and(|file| fs::read_to_string(
                                &file.path
                            )
                            .is_ok_and(|error| error.contains("No such image")
                                || error.contains("No such object"))),
                        "Could not resolve local compiler image"
                    );
                    engine.execute(
                        run,
                        &["pull", "--platform", target.platform()?, &image],
                        600,
                    )?;
                }
            }
            let [local]: [InstalledCompiler; 1] = decode(
                engine
                    .read(run, &["image", "inspect", &image], 15)?
                    .as_bytes(),
            )?;
            ensure!(
                local.id == *config && local.architecture == arch && local.os == "linux",
                "Docker compiler differs from the selected Rust descriptor"
            );
            selections.push(Self{target,evidence:json!({"reference":image,"index":index,"manifest":child,
                "config":config,"rust":version,"engine":machine,"execution":if machine==target.machine(){"native"}else{"emulated"},
                "buildx_sha256":buildx}),image,raw_index:raw_index.clone(),raw_manifest});
        }
        Ok(selections)
    }
}

struct Detached<'a> {
    engine: &'a Engine,
    compiler: &'a Compiler,
    source: &'a Path,
    owner: Option<&'a Path>,
    scope: &'a RunContext,
    commands: Vec<Value>,
}

impl Detached<'_> {
    /// Resolution alone needs a network. Each build, test, compiler probe and native
    /// callback runs in a new, offline process namespace with just the selected fixture.
    fn execute(&mut self, args: &[&str]) -> AnyhowResult<PathBuf> {
        self.scope.check_active()?;
        let connected = matches!(
            args,
            ["cargo", "generate-lockfile"] | ["cargo", "fetch", "--locked", "--target", _]
        );
        let network = if !connected {
            "none"
        } else if cfg!(target_os = "linux") && self.source.join(".cargo/config.toml").is_file() {
            "host"
        } else {
            "bridge"
        };
        let name = format!("ng-consumer-{}", Uuid::new_v4().simple());
        let mut owned = None;
        let result = (|| {
            let root = self
                .source
                .to_str()
                .filter(|s| !s.contains(','))
                .context("Unsupported consumer path")?;
            let (mut create, dir) = self.engine.command(60)?;
            let command = create.command();
            command.args([
                "create",
                "--pull",
                "never",
                "--platform",
                self.compiler.target.platform()?,
                "--name",
                &name,
                "--label",
                &format!("ng-gateway.owner={name}"),
                "--user",
                &format!(
                    "{}:{}",
                    unix_process::geteuid().as_raw(),
                    unix_process::getegid().as_raw()
                ),
                "--mount",
                &format!("type=bind,src={root},dst=/source"),
                "--workdir",
                "/source",
                "--env",
                "HOME=/source/home",
                "--env",
                "CARGO_HOME=/source/cargo-home",
                "--env",
                "CARGO_TARGET_DIR=/source/target",
                // Keep Cargo's fetch-time compiler probes out of the cold output directory.
                "--env",
                "CARGO_CACHE_RUSTC_INFO=0",
                "--env",
                &format!("CARGO_BUILD_JOBS={}", build_jobs()),
                "--env",
                "CARGO_REGISTRIES_CRATES_IO_PROTOCOL=sparse",
                "--network",
                network,
                "--cap-drop=ALL",
                "--security-opt=no-new-privileges",
            ]);
            if let Some(src) = self.owner {
                command.args([
                    "--mount",
                    &format!("type=bind,src={},dst=/witness,readonly", src.display()),
                ]);
            }
            command.arg(&self.compiler.image).args(args);
            let created = create.run(self.scope, &dir, &[])?;
            created.require_success()?;
            let id = fs::read_to_string(created.log.context("No compiler container reply")?.path)?
                .trim()
                .to_owned();
            ensure!(is_sha256(&id), "Invalid compiler container");
            owned = Some(id.clone());
            let verify = |current: &Value| -> AnyhowResult<()> {
                ensure!(
                    current["Id"] == id
                        && current["Image"] == self.compiler.evidence["config"]
                        && current["Config"]["Cmd"] == json!(args)
                        && current["HostConfig"]["NetworkMode"] == network
                        && current["HostConfig"]["Privileged"] == false
                        && current["Mounts"].as_array().is_some_and(|m| m.len()
                            == 1 + usize::from(self.owner.is_some())
                            && m.iter().all(|v| v["Type"] == "bind"
                                && ((v["Destination"] == "/source" && v["RW"] == true)
                                    || (v["Destination"] == "/witness" && v["RW"] == false)))),
                    "Unexpected SDK compiler identity or input mount"
                );
                Ok(())
            };
            verify(
                &self
                    .engine
                    .owned(self.scope, &name)?
                    .context("Lost SDK compilation")?,
            )?;
            let output = self
                .engine
                .execute(self.scope, &["start", "--attach", &id], 1500)?;
            let after = self
                .engine
                .owned(self.scope, &name)?
                .context("Compiler disappeared")?;
            verify(&after)?;
            ensure!(
                after["State"]["Status"] == "exited"
                    && after["State"]["ExitCode"] == 0
                    && after["State"]["OOMKilled"] == false
                    && after["State"]["Error"] == "",
                "Compiler did not retire cleanly"
            );
            let log = output.log.context("Missing Linux compilation output")?;
            ensure!(log.sha256 == digest(&log.path)?, "Compiler output changed");
            self.commands.push(json!({"argv":args,"container":id,"network":network,"image":after["Image"],"process":output.facts,
                "exit_code":after["State"]["ExitCode"],"stdout_sha256":log.sha256,
                "stderr_sha256":output.stderr.context("Missing compiler diagnostics")?.sha256}));
            Ok(log.path)
        })();
        match (result, self.engine.retire(&name, owned.as_deref())) {
            (value, Ok(())) => value,
            (Err(error), Err(clean)) => {
                Err(error).context(format!("Compiler retirement failed: {clean:#}"))
            }
            (_, Err(error)) => Err(error),
        }
    }

    fn report(&mut self, args: &[&str]) -> AnyhowResult<String> {
        let path = self.execute(args)?;
        ensure!(
            path.metadata()?.len() <= 8192,
            "Unexpected compiler report size"
        );
        Ok(fs::read_to_string(path)?.trim().to_owned())
    }
}

fn cold(source: &Consumer) -> AnyhowResult<()> {
    let dir = &source.work;
    ensure!(
        !dir.join("Cargo.lock").try_exists()?
            && !dir.join("build.rs").try_exists()?
            && ["target", "cargo-home", "home"].iter().all(|sub| dir
                .join(sub)
                .read_dir()
                .is_ok_and(|mut entries| entries.next().is_none())),
        "The Linux consumer inherited its dependency lock, cache or target"
    );
    Ok(())
}

#[derive(Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct SerdePin {
    version: String,
    source: String,
    checksum: String,
}

pub(super) fn serde_pin(lock: &str) -> AnyhowResult<SerdePin> {
    let document = lock.parse::<DocumentMut>()?;
    let mut packages = document
        .get("package")
        .and_then(Item::as_array_of_tables)
        .context("No consumer lock packages")?
        .iter()
        .filter(|p| p.get("name").and_then(Item::as_str) == Some("serde"));
    let package = packages
        .next()
        .context("Missing independent serde resolution")?;
    let field = |k: &str| {
        package
            .get(k)
            .and_then(Item::as_str)
            .context("No serde lock identity")
    };
    let value = SerdePin {
        version: field("version")?.to_owned(),
        source: field("source")?.to_owned(),
        checksum: field("checksum")?.to_owned(),
    };
    ensure!(
        packages.next().is_none()
            && value.source == EXTERNAL
            && Version::parse(&value.version).is_ok()
            && is_sha256(&value.checksum),
        "Missing or ambiguous external serde source"
    );
    Ok(value)
}

pub(super) struct Site<'a> {
    pub(super) root: &'a Path,
    pub(super) engine: &'a Engine,
    pub(super) archives: &'a Archives,
    pub(super) contract: &'a Contract,
    pub(super) peer: &'a Peer,
    pub(super) run: &'a RunContext,
}

impl Site<'_> {
    fn owner(&self, base: &Path) -> AnyhowResult<PathBuf> {
        let path = base.join("owner");
        fs::create_dir(&path)?;
        for (source, name) in [
            (
                self.root.join("ng-gateway-sdk").join(&self.contract.header),
                "sdk.h",
            ),
            (
                self.root
                    .join("ng-gateway-xtask/tests/fixtures/peers/budget_host.c"),
                "budget_host.c",
            ),
        ] {
            let copy = path.join(name);
            ensure!(
                source.canonicalize()? == source && source.is_file(),
                "Unregistered SDK budget input"
            );
            fs::copy(&source, &copy)?;
            ensure!(
                digest(&copy)? == digest(&source)?,
                "Budget source changed during copy"
            );
        }
        Ok(path)
    }

    pub(super) fn build(
        &self,
        base: &Path,
        compiler: &Compiler,
        role: Role,
        index: Option<&str>,
        run: &RunContext,
    ) -> AnyhowResult<Value> {
        let scope = run.bounded(Duration::from_secs(1500))?;
        let mut source = Consumer::prepare(self.root, base, role, index, self.archives, &scope)?;
        let owner = (role == Role::Budget)
            .then(|| self.owner(base))
            .transpose()?;
        let mut guest = Detached {
            engine: self.engine,
            compiler,
            source: &source.work,
            owner: owner.as_deref(),
            scope: &scope,
            commands: Vec::new(),
        };
        let machine = guest.report(&["uname", "-m"])?;
        let info = guest.report(&["rustc", "-vV"])?;
        let version = compiler.evidence["rust"]
            .as_str()
            .context("Missing pinned compiler version")?;
        ensure!(
            machine == compiler.target.machine()
                && info.starts_with(&format!("rustc {version} "))
                && info
                    .lines()
                    .filter(|s| s.starts_with("host: "))
                    .eq([format!("host: {}", compiler.target.triple())]),
            "Wrong SDK compiler architecture or version"
        );
        cold(&source)?;
        guest.execute(&["cargo", "generate-lockfile"])?;
        let lock = source.work.join("Cargo.lock");
        source.lock_sha256 = digest(&lock)?;
        let lock_bytes = fs::read_to_string(&lock)?;
        role.verify_lock(
            self.archives.version.as_str(),
            &self.archives.checksums,
            index.unwrap_or(EXTERNAL),
            &lock_bytes,
        )?;
        let serde = serde_pin(&lock_bytes)?;
        guest.execute(&[
            "cargo",
            "fetch",
            "--locked",
            "--target",
            compiler.target.triple(),
        ])?;
        source.recheck()?;
        ensure!(
            source.work.join("target").read_dir()?.next().is_none(),
            "Consumer compiler cache was prepopulated"
        );
        let meta: Value = read_json(&guest.execute(&[
            "cargo",
            "metadata",
            "--locked",
            "--offline",
            "--no-deps",
            "--format-version",
            "1",
        ])?)?;
        let package = &meta["packages"][0];
        ensure!(
            meta["workspace_root"] == "/source"
                && meta["target_directory"] == "/source/target"
                && meta["workspace_members"] == json!([package["id"]])
                && meta["packages"].as_array().is_some_and(|v| v.len() == 1)
                && package["name"] == role.package()
                && package["source"].is_null()
                && package["manifest_path"] == "/source/Cargo.toml",
            "Foreign SDK consumer Cargo workspace"
        );
        let cargo = guest.execute(&[
            "cargo",
            "build",
            "--release",
            "--offline",
            "--locked",
            "--message-format=json-render-diagnostics",
        ])?;
        let events = cargo::events(&cargo)?;
        let mut artifacts = events
            .iter()
            .filter(|e| e["reason"] == "compiler-artifact" && e["package_id"] == package["id"]);
        let event = artifacts.next().context("No SDK consumer library event")?;
        let stem = role.package().replace('-', "_");
        let name = format!("lib{stem}.so");
        ensure!(
            artifacts.next().is_none()
                && event["target"]["name"] == stem
                && event["manifest_path"] == "/source/Cargo.toml"
                && event["target"]["src_path"] == "/source/src/lib.rs"
                && event["target"]["kind"] == json!(["cdylib"])
                && event["target"]["crate_types"] == json!(["cdylib"])
                && event["profile"]["test"] == false
                && event["profile"]["debug_assertions"] == false
                && event["fresh"] == false
                && event["filenames"] == json!([format!("/source/target/release/{name}")]),
            "Wrong or reused external SDK product"
        );
        let image = source.work.join("target/release").join(&name);
        ensure!(
            image.canonicalize()? == image && image.is_file(),
            "Foreign SDK module path"
        );
        compiler
            .target
            .verify(&mut File::open(&image)?, ImageKind::Library)?;
        let hash = digest(&image)?;
        let mut proof = json!({"inputs":source.binding(),"staged":index.is_some(),"serde":serde,
            "lock_sha256":source.lock_sha256,"module_sha256":hash,"compiler":compiler.evidence,
            "cargo_lock":lock_bytes,"artifact":event,"cargo_events_sha256":digest(&cargo)?,"machine":machine,"toolchain":info,"empty_cache":true});
        match role {
            Role::Southward => {
                let path = guest.execute(&[
                    "cargo",
                    "test",
                    "--locked",
                    "--offline",
                    "--release",
                    "--lib",
                    ADMISSION,
                    "--",
                    "--exact",
                    "--test-threads=1",
                ])?;
                ensure!(
                    cases::passed(&fs::read_to_string(&path)?, ADMISSION),
                    "No exact SDK charge admission"
                );
                proof["admission_sha256"] = json!(digest(&path)?);
                proof["admission"] = json!(fs::read_to_string(&path)?);
            }
            Role::Budget => {
                let dir = owner.as_ref().context("No independent C owner")?;
                guest.execute(&[
                    "cc",
                    "-std=c11",
                    "-O2",
                    "-Wall",
                    "-Wextra",
                    "-Werror",
                    "/witness/budget_host.c",
                    &format!("target/release/{name}"),
                    "-Wl,-rpath,/source/target/release",
                    "-o",
                    "target/budget-host",
                ])?;
                let program = source.work.join("target/budget-host");
                compiler
                    .target
                    .verify(&mut File::open(&program)?, ImageKind::Program)?;
                let sha = digest(&program)?;
                let result = guest.execute(&["./target/budget-host"])?;
                let trace: Value = read_json(&result)?;
                proof["callback"] = json!(fs::read_to_string(&result)?);
                let header = dir.join("sdk.h");
                Trace::deserialize(&trace)?.verify(&fs::read_to_string(&header)?)?;
                ensure!(
                    sha == digest(&program)?
                        && digest(&header)?
                            == digest(
                                &self.root.join("ng-gateway-sdk").join(&self.contract.header)
                            )?
                        && digest(&dir.join("budget_host.c"))?
                            == digest(
                                &self
                                    .root
                                    .join("ng-gateway-xtask/tests/fixtures/peers/budget_host.c")
                            )?,
                    "Replaced independent budget owner"
                );
                proof["budget"] = json!({"trace":trace,"host_sha256":sha,"source_sha256":digest(&dir.join("budget_host.c"))?,
                    "header_sha256":digest(&header)?});
            }
            Role::Northward => {}
        }
        proof["commands"] = json!(guest.commands);
        source.recheck()?;
        let copy = base.join(&name);
        fs::copy(&image, &copy)?;
        ensure!(
            digest(&image)? == hash && digest(&copy)? == hash,
            "Compiled SDK module changed"
        );
        Ok(proof)
    }
}

impl Site<'_> {
    /// Use a new registry and three independent Cargo homes on each staged platform.
    pub(super) fn consume(
        &self,
        base: &Path,
        compiler: &Compiler,
        staged: bool,
    ) -> AnyhowResult<(Value, Option<Value>)> {
        fs::create_dir(base)?;
        let builds = |run: &RunContext, source: Option<&str>| -> AnyhowResult<Value> {
            let mut records = json!({});
            for role in Role::ALL {
                let built = self
                    .build(base, compiler, role, source, run)
                    .with_context(|| {
                        format!("Cold {:?} consumer on {:?}", role, compiler.target)
                    })?;
                records[role.name()] = built;
            }
            Ok(records)
        };
        if staged {
            let (built, receipt) = self.archives.serve(
                self.run,
                self.peer,
                &base.join("registry"),
                3,
                Client::Docker,
                |scope, index| builds(scope, Some(index)),
            )?;
            Ok((built, Some(receipt)))
        } else {
            Ok((builds(self.run, None)?, None))
        }
    }
}
