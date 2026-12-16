//! Select IEC test binaries from the precise Cargo invocation and real libtest inventories.
use super::matrix::{self, CAPTURE_TEST, CORE_GI, CORE_OVERFLOW, MMS_TEST};
use crate::verify::{
    abi::digest,
    cargo, cases,
    evidence::read_json,
    execution::{build_jobs, storage::CargoRoots, CommandSpec, ProcessOutcome, RunContext},
    native_build,
    native_cases::SIGNED,
    receipts,
    release::capture::build_command,
    system::cohort::Native,
    terminal::{self, ExitPolicy},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

pub(super) const PROTOCOL: &str = "ng-proto-iec61850";
pub(super) const DRIVER: &str = "ng-driver-iec61850";
pub(super) const CORE: &str = "ng-gateway-core";
pub(super) const SUITES: [&str; 6] = [
    "rcb",
    "report",
    "report_segments",
    "control",
    "control_operation",
    "mms_peer",
];

pub(super) struct Binary {
    pub(super) path: PathBuf,
    pub(super) sha256: String,
    pub(super) names: BTreeSet<String>,
    pub(super) ignored: BTreeSet<String>,
}

impl Binary {
    pub(super) fn check(&self) -> AnyhowResult<()> {
        ensure!(
            self.path.canonicalize()? == self.path && digest(&self.path)? == self.sha256,
            "IEC test executable was replaced"
        );
        Ok(())
    }

    fn list(
        &self,
        root: &Path,
        dir: &Path,
        run: &RunContext,
        ignored: bool,
    ) -> AnyhowResult<BTreeSet<String>> {
        let mut spec = CommandSpec::new(&self.path, root, Duration::from_secs(20))?;
        spec.command().args(["--list", "--format", "terse"]);
        let name = if ignored {
            spec.command().arg("--ignored");
            "ignored"
        } else {
            "members"
        };
        let report = spec.run(run, &dir.join(name), &[])?;
        report.require_success()?;
        let text = terminal::log(&report.log.context("No IEC libtest names")?.path)?;
        let mut names = BTreeSet::new();
        for line in text.lines().filter(|line| !line.is_empty()) {
            let id = line
                .strip_suffix(": test")
                .context("Unexpected IEC libtest inventory line")?;
            ensure!(
                !id.is_empty() && names.insert(id.to_owned()),
                "Duplicate IEC test name"
            );
        }
        Ok(names)
    }

    pub(super) fn command(
        &self,
        root: &Path,
        name: &str,
        budget: Duration,
    ) -> AnyhowResult<CommandSpec> {
        self.check()?;
        ensure!(
            self.ignored.contains(name),
            "Missing ignored IEC case {name}"
        );
        let mut command = CommandSpec::new(&self.path, root, budget)?;
        command.command().args([
            name,
            "--exact",
            "--ignored",
            "--show-output",
            "--test-threads=1",
        ]);
        Ok(command)
    }

    pub(super) fn observed(
        &self,
        dir: &Path,
        name: &str,
        terminal: ProcessOutcome,
    ) -> AnyhowResult<Value> {
        let output = dir.join("case.json");
        receipts::terminal(&output, &serde_json::to_value(&terminal)?)?;
        terminal
            .require_success()
            .with_context(|| format!("IEC case {name}"))?;
        let stem = match name {
            CAPTURE_TEST => "classification",
            SIGNED => "command",
            _ => "libtest",
        };
        terminal.confirmed_exit(Path::new(stem), ExitPolicy::Command)?;
        let (stream, _) = terminal.original_logs(&dir.join(stem))?;
        ensure!(
            terminal
                .argv
                .first()
                .is_some_and(|p| Path::new(p) == self.path)
                && terminal.argv.iter().skip(1).map(String::as_str).eq([
                    name,
                    "--exact",
                    "--ignored",
                    "--show-output",
                    "--test-threads=1"
                ]),
            "Unbound IEC test command {name}"
        );
        ensure!(
            cases::passed(&terminal::log(&stream.path)?, name),
            "Missing exact IEC case result {name}"
        );
        self.check()?;
        Ok(
            json!({"test":name,"artifact_sha256":self.sha256,"terminal_sha256":digest(&output)?,
            "monotonic_ns":terminal.monotonic_ns,"stdout_sha256":stream.sha256,"state":terminal.state,"exit_code":terminal.facts.exit_code}),
        )
    }
}

pub(super) struct Compiled {
    pub(super) driver: Binary,
    pub(super) protocol: BTreeMap<String, Binary>,
    pub(super) proof: Value,
}

/// Share compiler intermediates only. Final products belong to this invocation.
fn compile(
    root: &Path,
    dir: &Path,
    cache: &Path,
    package: &str,
    host: Option<&Native>,
    run: &RunContext,
) -> AnyhowResult<(BTreeMap<String, Binary>, Value)> {
    fs::create_dir(dir)?;
    fs::create_dir(dir.join("products"))?;
    let roots = CargoRoots::select(dir.join("products"), cache.to_owned())?;
    let mut meta = CommandSpec::cargo(root, Duration::from_secs(90))?;
    meta.command()
        .args(["metadata", "--locked", "--no-deps", "--format-version=1"]);
    let metadata = meta.run(run, &dir.join("metadata"), &[])?;
    metadata.require_success()?;
    let path = metadata.log.context("Missing IEC metadata")?.path;
    let names = if package == PROTOCOL {
        SUITES.as_slice()
    } else {
        &["lib"]
    };
    let targets = cargo::targets(
        root,
        &path,
        names
            .iter()
            .map(|&name| (package.to_owned(), name.to_owned()))
            .collect(),
    )?;
    let mut command = build_command(root, Duration::from_secs(1800))?;
    roots.configure(&mut command);
    command.command().args([
        "test",
        "--release",
        "--locked",
        "--offline",
        "-j",
        build_jobs(),
        "-p",
        package,
    ]);
    if package == PROTOCOL {
        for suite in SUITES {
            command.command().args(["--test", suite]);
        }
    } else {
        command.command().arg("--lib");
    }
    if let Some(host) = host {
        command
            .command()
            .env("NG_GATEWAY_BUILD_CONTEXT", &host.context);
    }
    command
        .command()
        .args(["--no-run", "--message-format=json-render-diagnostics"]);
    let result = command.run(run, &dir.join("compiler"), &[])?;
    receipts::terminal(&dir.join("compiler.json"), &serde_json::to_value(&result)?)?;
    result.require_success()?;
    let output = result.log.context("Missing Cargo events")?;
    let events = cargo::events(&output.path)?;
    let sdk_build_id = if let Some(host) = host {
        let metadata: Value = read_json(&path)?;
        let mut packages = metadata["packages"]
            .as_array()
            .context("Missing SDK package")?
            .iter()
            .filter(|p| p["manifest_path"] == json!(root.join("ng-gateway-sdk/Cargo.toml")));
        let sdk = packages
            .next()
            .and_then(|p| p["id"].as_str())
            .context("No selected SDK")?;
        ensure!(packages.next().is_none(), "Ambiguous SDK package");
        let identity = native_build::sdk_identity(&events, sdk)?;
        ensure!(
            identity == host.build_id,
            "Native SDK {} differs from Core SDK {identity}. Check build context and source changes between Cargo invocations",
            host.build_id
        );
        Some(identity)
    } else {
        None
    };
    let outputs = cargo::artifacts(&events, &targets, &cache.join("release/deps"), false)?;
    let mut products = BTreeMap::new();
    let mut selected = BTreeMap::new();
    for ((owner, name), file) in outputs {
        ensure!(
            owner == package && names.contains(&name.as_str()),
            "Unexpected IEC test owner"
        );
        let folder = dir.join(&name);
        fs::create_dir(&folder)?;
        let mut binary = Binary {
            sha256: digest(&file)?,
            path: file,
            names: BTreeSet::new(),
            ignored: BTreeSet::new(),
        };
        binary.names = binary.list(root, &folder, run, false)?;
        binary.ignored = binary.list(root, &folder, run, true)?;
        ensure!(
            !binary.names.is_empty() && binary.ignored.is_subset(&binary.names),
            "Inconsistent IEC test discovery"
        );
        match package {
            DRIVER => matrix::verify_drivers(&binary.ignored)?,
            CORE => ensure!(
                [CORE_GI, CORE_OVERFLOW, SIGNED]
                    .iter()
                    .all(|&n| binary.ignored.contains(n)),
                "Missing Core IEC coverage"
            ),
            PROTOCOL => {
                let planned = match name.as_str() {
                    "mms_peer" => Some(MMS_TEST),
                    "control" => Some(CAPTURE_TEST),
                    _ => None,
                };
                ensure!(
                    binary.ignored.iter().map(String::as_str).eq(planned),
                    "Unexpected ignored IEC protocol tests for {name}"
                );
            }
            _ => anyhow::bail!("Unexpected IEC package"),
        }
        binary.check()?;
        selected.insert(
            name.clone(),
            json!({"sha256":binary.sha256,"members":binary.names,"ignored":binary.ignored}),
        );
        products.insert(name, binary);
    }
    Ok((
        products,
        json!({"package":package,"cargo_events_sha256":output.sha256,"sdk_build_id":sdk_build_id,
        "terminal_sha256":digest(&dir.join("compiler.json"))?,"members":selected}),
    ))
}

impl Compiled {
    pub(super) fn acquire(
        root: &Path,
        dir: &Path,
        cache: &Path,
        run: &RunContext,
    ) -> AnyhowResult<Self> {
        let (mut drivers, driver) = compile(root, &dir.join("drivers"), cache, DRIVER, None, run)?;
        let (protocol, applications) =
            compile(root, &dir.join("protocol"), cache, PROTOCOL, None, run)?;
        Ok(Self {
            driver: drivers.remove("lib").context("No IEC driver binary")?,
            protocol,
            proof: json!({"driver":driver,"protocol":applications}),
        })
    }

    pub(super) fn core(
        root: &Path,
        dir: &Path,
        cache: &Path,
        host: &Native,
        run: &RunContext,
    ) -> AnyhowResult<(Binary, Value)> {
        let (mut binaries, receipt) =
            compile(root, &dir.join("core"), cache, CORE, Some(host), run)?;
        Ok((
            binaries
                .remove("lib")
                .context("No native Core test binary")?,
            receipt,
        ))
    }

    pub(super) fn protocol_tests(
        &self,
        root: &Path,
        dir: &Path,
        run: &RunContext,
    ) -> AnyhowResult<Value> {
        let mut reviewed = BTreeMap::new();
        for (target, suite) in &self.protocol {
            if target == "mms_peer" {
                continue;
            }
            let names = suite.names.difference(&suite.ignored).collect::<Vec<_>>();
            ensure!(!names.is_empty(), "No pure protocol tests registered");
            let mut command = CommandSpec::new(&suite.path, root, Duration::from_secs(120))?;
            command
                .command()
                .args(["--test-threads=1", "--exact"])
                .args(&names);
            let result = command.run(run, &dir.join(target), &[])?;
            result.require_success()?;
            let log = result.log.context("Missing protocol observations")?;
            let (counts, _) = terminal::read_tests(&log.path, 0)?;
            let raw = terminal::log(&log.path)?;
            ensure!(
                counts["passed"] == names.len()
                    && counts["failed"] == 0
                    && counts["ignored"] == 0
                    && counts["suites"] == 1
                    && names.iter().all(|name| raw
                        .lines()
                        .any(|line| line == format!("test {name} ... ok"))),
                "Incomplete protocol suite {target}"
            );
            suite.check()?;
            reviewed.insert(target, json!({"tests":names,"sha256":log.sha256}));
        }
        Ok(serde_json::to_value(reviewed)?)
    }
}
