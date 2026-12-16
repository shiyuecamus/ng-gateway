//! Select only the installed Playwright headless shell and retire every invocation's state.
use super::{
    abi::digest,
    broker::browser::{self as mqtt, Purpose},
    checkout,
    ethernet_ip::logix,
    evidence::{read_json, valid_hash},
    execution::storage::Scratch,
    execution::{CommandSpec, ProcessOutcome, RunContext},
    iec61850::BrowserReference,
    kafka,
    peer::Peer,
    peers::prepare::References,
    peers::{
        runtime::{observed, Runtime},
        Audience,
    },
    receipts,
    system::{self, BROWSER_CASES},
    system::{cohort::Native, inputs::ContextInputs},
    terminal::{ExitPolicy, ProcessFacts, TerminalState},
};
use crate::{package::native::Target, workspace_root};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    env, fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

pub(super) mod catalog;
pub(super) mod namespaces;

const APP: &str = "ng-gateway-ui/apps/web-antd";
const SHELL: &str = "chromium-headless-shell";
const EXCLUDED: [&str; 7] = [
    "NG_PLAYWRIGHT_CHANNEL",
    "PWDEBUG",
    "PW_TEST_CONNECT_WS_ENDPOINT",
    "PW_TEST_REUSE_CONTEXT",
    "PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH",
    "PW_TEST_HTML_REPORT_OPEN",
    "PLAYWRIGHT_HTML_OPEN",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Selection {
    Full,
    Installation,
    OpcuaWindow,
    Monitor,
    BrokerTime,
}

impl Selection {
    fn file(self) -> Option<&'static str> {
        Some(match self {
            Self::Full => return None,
            Self::Installation => "native-cohort-installation.spec.ts",
            Self::OpcuaWindow => "opcua-read-window.spec.ts",
            Self::Monitor => "monitor-delta-recovery.spec.ts",
            Self::BrokerTime => "time-semantics.spec.ts",
        })
    }
    pub(super) fn review(self, root: &Path, report: &Value) -> AnyhowResult<()> {
        self.confirm(root, report)?;
        let args = report["command"]
            .as_array()
            .context("Missing Playwright invocation")?;
        let test = report["journeys"]
            .as_object()
            .context("Missing Playwright selections")?;
        let shell = &report["shell"];
        let stats = &report["stats"];
        let wanted = self.expected();
        let selected = match self.file() {
            Some(file) => {
                args.get(7) == Some(&json!(format!("tests/e2e/{file}")))
                    && report["fixture_sha256"]
                        == digest(&root.join(APP).join("tests/e2e").join(file))?
                    && test.values().all(|row| row["file"] == file)
                    && if self == Self::BrokerTime {
                        args.len() == 10 && args[8..] == ["--grep", "native modbus"]
                    } else {
                        args.len() == 8
                    }
            }
            None => args.len() == 7,
        };
        ensure!(
            selected
                && args
                    .first()
                    .and_then(Value::as_str)
                    .is_some_and(|name| Path::new(name).is_absolute()
                        && Path::new(name).file_name().is_some_and(|p| p == "pnpm"))
                && args[1..6]
                    == [
                        "exec",
                        "playwright",
                        "test",
                        "--reporter=list,json",
                        "--output"
                    ]
                && args[6]
                    .as_str()
                    .is_some_and(|name| Path::new(name).is_absolute()
                        && Path::new(name).ends_with("results"))
                && report["executed"] == wanted
                && test.len() as u64 == wanted
                && stats["expected"] == wanted
                && ["unexpected", "skipped", "flaky"]
                    .iter()
                    .all(|&key| stats[key] == 0)
                && test.iter().all(|(id, row)| !id.is_empty()
                    && row["retry"] == 0
                    && row["status"] == "passed"
                    && row["line"].as_u64().is_some_and(|n| n > 0)
                    && row["title"].as_str().is_some_and(|name| !name.is_empty()))
                && [
                    "report_sha256",
                    "inventory_sha256",
                    "stdout_sha256",
                    "stderr_sha256"
                ]
                .iter()
                .all(|&key| valid_hash(&report[key]))
                && TerminalState::deserialize(&report["state"])? == TerminalState::Passed
                && report["exit_code"] == 0
                && ProcessFacts::deserialize(&report["process"])?.verdict(ExitPolicy::Command)?
                    == TerminalState::Passed
                && shell["browser"] == SHELL
                && shell["config_sha256"] == digest(&root.join(APP).join("playwright.config.ts"))?
                && shell["lock_sha256"] == digest(&root.join("ng-gateway-ui/pnpm-lock.yaml"))?
                && [
                    "executable_sha256",
                    "registry_sha256",
                    "launcher_sha256",
                    "cli_sha256",
                    "node_sha256",
                    "pnpm_sha256"
                ]
                .iter()
                .all(|&key| valid_hash(&shell[key])),
            "Unbound Playwright program, discovery or execution for {self:?}"
        );
        Ok(())
    }

    fn expected(self) -> u64 {
        match self {
            Self::Full => BROWSER_CASES,
            Self::Installation | Self::BrokerTime => 1,
            Self::OpcuaWindow => 2,
            Self::Monitor => 3,
        }
    }
}

pub(super) struct Browser {
    app: PathBuf,
    pnpm: PathBuf,
    launcher: PathBuf,
    launcher_sha256: String,
    cli: PathBuf,
    cli_sha256: String,
    cache: PathBuf,
    shell: PathBuf,
    shell_sha256: String,
    pub(super) identity: Value,
}

fn cache_dir() -> AnyhowResult<PathBuf> {
    if let Some(value) = env::var_os("PLAYWRIGHT_BROWSERS_PATH") {
        let path = PathBuf::from(value);
        ensure!(
            path.is_absolute() && path.is_dir(),
            "Expected a private Playwright installation cache"
        );
        return Ok(path.canonicalize()?);
    }
    let home = PathBuf::from(env::var_os("HOME").context("Missing Playwright cache location")?);
    let parent = if cfg!(target_os = "macos") {
        home.join("Library/Caches")
    } else {
        env::var_os("XDG_CACHE_HOME").map_or_else(|| home.join(".cache"), PathBuf::from)
    };
    Ok(parent.join("ms-playwright").canonicalize()?)
}

impl Browser {
    pub(super) fn open(root: &Path, work: &Path, run: &RunContext) -> AnyhowResult<Self> {
        let app = root.join(APP);
        let installed = root.join("ng-gateway-ui/node_modules");
        let name = installed.join("playwright/package.json").canonicalize()?;
        let test: Value = read_json(
            &installed
                .join("@playwright/test/package.json")
                .canonicalize()?,
        )?;
        let package: Value = read_json(&name)?;
        let core = name
            .parent()
            .and_then(Path::parent)
            .context("Missing Playwright modules")?
            .join("playwright-core")
            .canonicalize()?;
        ensure!(
            name.starts_with(&installed) && core.starts_with(&installed),
            "Redirected browser installation"
        );
        let metadata: Value = read_json(&core.join("package.json"))?;
        let version = metadata["version"]
            .as_str()
            .context("Missing installed Playwright version")?;
        let lock = root.join("ng-gateway-ui/pnpm-lock.yaml");
        let locked = fs::read_to_string(&lock)?;
        ensure!(
            package["version"] == version
                && test["version"] == version
                && package["dependencies"]["playwright-core"] == version
                && test["dependencies"]["playwright"] == version
                && locked
                    .lines()
                    .any(|line| line.trim() == format!("playwright-core@{version}:")),
            "Playwright packages disagree with the UI lock"
        );
        let registry = core.join("browsers.json");
        let browsers: Value = read_json(&registry)?;
        let mut choices = browsers["browsers"]
            .as_array()
            .context("Missing browser registry")?
            .iter()
            .filter(|row| row["name"] == SHELL);
        let declared = choices.next().context("No registered headless shell")?;
        let revision = declared["revision"]
            .as_str()
            .context("Missing shell revision")?;
        let release = declared["browserVersion"]
            .as_str()
            .context("Missing shell version")?;
        ensure!(
            choices.next().is_none() && revision.parse::<u32>().is_ok_and(|n| n > 0),
            "Ambiguous shell selection"
        );
        let member = match Target::host()? {
            Target::MacArm => "chrome-headless-shell-mac-arm64/chrome-headless-shell",
            Target::MacIntel => "chrome-headless-shell-mac-x64/chrome-headless-shell",
            Target::LinuxArm => "chrome-linux/headless_shell",
            Target::LinuxIntel => "chrome-headless-shell-linux64/chrome-headless-shell",
        };
        let cache = cache_dir()?;
        let shell = cache
            .join(format!("chromium_headless_shell-{revision}"))
            .join(member);
        ensure!(
            shell.canonicalize()? == shell
                && shell.is_file()
                && shell.metadata()?.permissions().mode() & 0o111 != 0,
            "Missing or redirected Playwright headless shell"
        );
        let hash = digest(&shell)?;
        let mut command = CommandSpec::new(&shell, work, Duration::from_secs(15))?;
        command
            .command()
            .arg("--version")
            .env("HOME", work)
            .env("TMPDIR", work);
        let observed = command.run(run, &work.join("headless-version"), &[])?;
        observed.require_success()?;
        let raw = fs::read_to_string(observed.log.context("No headless shell response")?.path)?;
        ensure!(
            raw.split_whitespace().last() == Some(release) && digest(&shell)? == hash,
            "Playwright shell version drift"
        );
        let node: PathBuf = CommandSpec::tool("node", &app, Duration::from_secs(15))?
            .command()
            .get_program()
            .to_owned()
            .into();
        let pnpm: PathBuf = CommandSpec::tool("pnpm", &app, Duration::from_secs(10))?
            .command()
            .get_program()
            .into();
        let workspace: Value = read_json(&root.join("ng-gateway-ui/package.json"))?;
        let mut check = CommandSpec::new(&pnpm, &app, Duration::from_secs(15))?;
        check
            .command()
            .env("HOME", work)
            .env("TMPDIR", work)
            .env("npm_config_offline", "true")
            .env("npm_config_manage_package_manager_versions", "false")
            .arg("--version");
        let result = check.run(run, &work.join("pnpm-version"), &[])?;
        result.require_success()?;
        let manager = fs::read_to_string(result.log.context("No pnpm version")?.path)?;
        ensure!(
            workspace["packageManager"] == format!("pnpm@{}", manager.trim()),
            "Use the pnpm version selected by ng-gateway-ui/package.json"
        );
        let launcher = installed.join(".bin/playwright");
        let launcher_sha256 = digest(&launcher)?;
        let cli = installed.join("playwright/cli.js").canonicalize()?;
        ensure!(
            cli.starts_with(&installed)
                && package["bin"]["playwright"] == "cli.js"
                && cli.is_file()
                && launcher.canonicalize()?.starts_with(&installed)
                && !app.join("node_modules/.bin/playwright").try_exists()?,
            "Foreign browser test launcher"
        );
        let cli_sha256 = digest(&cli)?;
        let identity = json!({"manager":workspace["packageManager"],"pnpm_sha256":digest(&pnpm)?,"launcher_sha256":launcher_sha256,"cli_sha256":cli_sha256,"node_sha256":digest(&node)?,"package":version,"browser":SHELL,"version":release,"revision":revision,"executable_sha256":hash,
            "registry_sha256":digest(&registry)?,"lock_sha256":digest(&lock)?,"config_sha256":digest(&app.join("playwright.config.ts"))?});
        Ok(Self {
            app,
            pnpm,
            launcher,
            launcher_sha256,
            cli,
            cli_sha256,
            cache,
            shell,
            shell_sha256: hash,
            identity,
        })
    }

    fn invoke(
        &self,
        run: &RunContext,
        dir: &Path,
        selection: Selection,
        listing: bool,
        bind: &impl Fn(&mut Command) -> AnyhowResult<()>,
    ) -> AnyhowResult<ProcessOutcome> {
        let timeout = match (listing, selection) {
            (true, _) => 90,
            (false, Selection::Full) => 3000,
            _ => 1200,
        };
        let mut spec = CommandSpec::new(&self.pnpm, &self.app, Duration::from_secs(timeout))?;
        let command = spec.command();
        bind(command)?;
        command
            .env("npm_config_offline", "true")
            .env("npm_config_manage_package_manager_versions", "false")
            .args([
                "exec",
                "playwright",
                "test",
                "--reporter=list,json",
                "--output",
            ])
            .arg(dir.join("results"));
        if let Some(file) = selection.file() {
            command.arg(format!("tests/e2e/{file}"));
        }
        if selection == Selection::BrokerTime {
            command.args(["--grep", "native modbus"]);
        }
        if listing {
            command.arg("--list");
        }
        for key in EXCLUDED {
            command.env_remove(key);
        }
        for key in [
            "TMPDIR",
            "TMP",
            "TEMP",
            "HOME",
            "XDG_CONFIG_HOME",
            "XDG_CACHE_HOME",
            "XDG_DATA_HOME",
        ] {
            command.env(key, dir);
        }
        for (key, name) in [
            ("NG_GATEWAY_REFERENCE_OBSERVATIONS", "observations"),
            ("NG_GATEWAY_TIME_RECOVERY", "recovery"),
        ] {
            let destination = dir.join(name);
            fs::create_dir(&destination)?;
            command.env(key, destination);
        }
        command
            .env("CI", "1")
            .env("PLAYWRIGHT_BROWSERS_PATH", &self.cache)
            .env("PLAYWRIGHT_JSON_OUTPUT_FILE", dir.join("report.json"));
        ensure!(
            digest(&self.shell)? == self.shell_sha256
                && digest(&self.cli)? == self.cli_sha256
                && digest(&self.launcher)? == self.launcher_sha256,
            "Changed headless shell before launch"
        );
        let outcome = spec.run(run, &dir.join("command"), &[])?;
        run.check_active()?;
        ensure!(
            digest(&self.shell)? == self.shell_sha256
                && digest(&self.cli)? == self.cli_sha256
                && digest(&self.launcher)? == self.launcher_sha256,
            "Replaced headless shell during browser invocation"
        );
        if outcome.state != TerminalState::Passed {
            // Browser stderr can contain credentials and test URLs. Preserve status and file positions only.
            let path = dir.join("report.json");
            let diagnostics = if path.is_file() {
                match read_json::<Value>(&path) {
                    Ok(report) => failed_specs(&report),
                    Err(error) => format!("Report unavailable: {error:#}"),
                }
            } else {
                "no report".into()
            };
            let code = outcome
                .facts
                .exit_code
                .map_or_else(|| "unavailable".to_owned(), |n| n.to_string());
            anyhow::bail!("Playwright {} (exit {code}) stop {:?} cleanup {:?} signal {:?} remaining {:?}, {diagnostics}",
                outcome.state,outcome.facts.environment_stop,outcome.facts.cleanup_error,outcome.facts.termination_signal,
                outcome.facts.unretired_group_members_after_leader_exit);
        }
        Ok(outcome)
    }

    /// Both consumers, the real services and the independent logs must belong to this run.
    pub(super) fn live(
        &self,
        run: &RunContext,
        work: &Path,
        peer: &Peer,
        runtime: &Runtime,
        selection: Selection,
        bind: impl Fn(&mut Command) -> AnyhowResult<()>,
    ) -> AnyhowResult<Value> {
        let (audience, roles): (_, &[Purpose]) = match selection {
            Selection::Full => (
                Audience::Browser,
                &[
                    Purpose::DeviceRpc,
                    Purpose::GatewayRpc,
                    Purpose::Modbus,
                    Purpose::Iec104,
                ],
            ),
            Selection::BrokerTime => (Audience::Delivery, &[Purpose::Modbus]),
            _ => anyhow::bail!("Unexpected broker journey"),
        };
        let ((mut data, mqtt), brokers) =
            kafka::time_peers(work, peer, run, selection == Selection::Full, |time| {
                mqtt::serve(work, run, roles, |services, engine| {
                    self.execute(run, selection, |command| {
                        bind(command)?;
                        time.bind(command);
                        ensure!(
                            command.get_envs().any(|(name, path)| name == "DOCKER_HOST"
                                && path.is_some_and(|p| p == engine)),
                            "Mixed browser engines"
                        );
                        mqtt::bind(command, services, work)?;
                        runtime.bind(command, audience.roles())
                    })
                })
            })?;
        data["time_brokers"] = brokers;
        data["mqtt"] = serde_json::to_value(mqtt)?;
        data["protocol_runtime"] = runtime.proof()?;
        let root = self
            .app
            .ancestors()
            .nth(Path::new(APP).components().count())
            .context("Missing UI root")?;
        observed::verify(root, audience, &data, true)?;
        Ok(data)
    }

    /// Close the process group first, then remove both discovery and test outputs on every path.
    pub(super) fn execute(
        &self,
        run: &RunContext,
        selection: Selection,
        bind: impl Fn(&mut Command) -> AnyhowResult<()>,
    ) -> AnyhowResult<Value> {
        let scratch = tempfile::Builder::new().prefix("ng-pw-").tempdir()?;
        let dir = scratch.path().canonicalize()?;
        let result = (|| -> AnyhowResult<Value> {
            let discovery = dir.join("discovery");
            fs::create_dir(&discovery)?;
            let listing = self.invoke(run, &discovery, selection, true, &bind)?;
            let terminal = self.invoke(run, &dir, selection, false, &bind)?;
            let mut record = system::browser(
                &dir.join("report.json"),
                selection.expected(),
                &discovery.join("report.json"),
            )?;
            record["discovery"]["argv"] = json!(listing.argv);
            record["discovery"]["process"] = json!(listing.facts);
            record["discovery"]["stdout_sha256"] =
                json!(listing.log.context("Missing discovery output")?.sha256);
            record["discovery"]["stderr_sha256"] = json!(
                listing
                    .stderr
                    .context("Missing discovery diagnostics")?
                    .sha256
            );
            if let Some(file) = selection.file() {
                record["fixture_sha256"] = json!(digest(&self.app.join("tests/e2e").join(file))?);
            }
            record["reference_readbacks"] = observed::capture(&dir)?;
            record["shell"] = self.identity.clone();
            record["command"] = json!(terminal.argv);
            record["state"] = json!(terminal.state);
            record["exit_code"] = json!(terminal.facts.exit_code);
            record["process"] = json!(terminal.facts);
            record["stdout_sha256"] = json!(terminal.log.context("Missing browser stdout")?.sha256);
            record["stderr_sha256"] =
                json!(terminal.stderr.context("Missing browser stderr")?.sha256);
            let root = self
                .app
                .ancestors()
                .nth(Path::new(APP).components().count())
                .context("Missing UI parent")?;
            selection.review(root, &record)?;
            Ok(record)
        })();
        match (result, scratch.close()) {
            (Ok(value), Ok(())) => {
                run.check_active()?;
                Ok(value)
            }
            (Err(error), Ok(())) => Err(error),
            (Ok(_), Err(cleanup)) => Err(cleanup).context("Retire Playwright outputs"),
            (Err(error), Err(cleanup)) => {
                Err(error).context(format!("Playwright output cleanup: {cleanup}"))
            }
        }
    }
}

fn failed_specs(report: &Value) -> String {
    let mut pending = vec![report];
    let mut failed = Vec::new();
    while let Some(node) = pending.pop() {
        if let Some(children) = node["suites"].as_array() {
            pending.extend(children);
        }
        if let Some(specs) = node["specs"].as_array() {
            for spec in specs.iter().filter(|s| s["ok"] != true) {
                if failed.len() == 16 {
                    break;
                }
                let file = spec["file"]
                    .as_str()
                    .filter(|name| {
                        name.ends_with(".spec.ts")
                            && name
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                    })
                    .unwrap_or("unidentified");
                failed.push(format!(
                    "{file}:{}",
                    spec["line"].as_u64().unwrap_or_default()
                ));
            }
        }
    }
    format!("{} failed positions: {}", failed.len(), failed.join(", "))
}

#[cfg(test)]
#[path = "../../../tests/unit/browser_owner.rs"]
mod tests;

fn exercise(root: &Path, work: &Path, run: &RunContext) -> AnyhowResult<Value> {
    let inputs = ContextInputs::capture(root, run)?;
    let native = Native::current(root, &inputs.ui_tree)?;
    let references = References::open(root, Audience::Browser)?;
    let programs = references.report()?;
    let mut proof = json!({"scope":"gateway_browser","cohort":native.files,"native_manifest":native.proof,
        "build_id":native.build_id,"references":programs});
    inputs.identify(&mut proof)?;
    let collection =
        root.join("ng-gateway-xtask/verification/results/collection-system/current-results.json");
    let sha = digest(&collection)?;
    let parent: Value = read_json(&collection)?;
    ensure!(
        parent["suite"] == "collection"
            && parent["state"] == "PASSED"
            && parent["coverage"] == "complete"
            && parent["remaining"] == json!([])
            && parent["checkout"] == proof["checkout"]
            && parent["ui_tree"] == inputs.ui_tree
            && parent["external"]["cohort"] == proof["cohort"]
            && parent["external"]["native_manifest"] == proof["native_manifest"]
            && parent["references"] == proof["references"]
            && parent["verifier_sha256"] == proof["verifier_sha256"]
            && parent["build_id"] == native.build_id
            && parent["schema_version"] == 2
            && parent["cargo_lock_sha256"] == proof["cargo_lock_sha256"]
            && parent["toolchain"] == proof["toolchain"],
        "Browser requires this collection's successful installed cohort"
    );
    system::compiler::compilation(
        root,
        super::cases::Suite::Collection,
        &parent,
        &inputs.source.identity,
    )?;
    system::registered(super::cases::Suite::Collection, &parent)?;
    system::external(root, super::cases::Suite::Collection, &parent, None)?;
    proof["collection_sha256"] = json!(sha);
    let client = Browser::open(root, work, run)?;
    let peer = Peer::build(root, work, run)?;
    let stack = work.join("clients");
    fs::create_dir(&stack)?;
    let runtime = Runtime::prepare(root, &stack, run, Audience::Browser)?;
    let nsd = work.join("namespaces");
    namespaces::prepare(root, &nsd, run)?;
    let tls = BrowserReference::prepare(root, &work.join("tls"), run)?;
    let project = work.join("logix");
    fs::create_dir(&project)?;
    let logix = logix::prepare(root, &project, run)?;
    let started = chrono::Utc::now();
    let results = client.live(run, work, &peer, &runtime, Selection::Full, |command| {
        inputs.bind(command, &native)?;
        references.bind_browser(command)?;
        peer.bind(command)?;
        logix.bind(command)?;
        tls.bind(command)?;
        command.env("NG_IEC61850_NSD_COMPONENT_DIR", &nsd);
        Ok(())
    })?;
    proof["started"] = json!(started.to_rfc3339());
    proof["workbook_peer_sha256"] = json!(peer.sha256);
    proof["logix"] = logix.receipt()?;
    proof["iec_tls"] = tls.confirm(&work.join("final-tls"), run)?;
    namespaces::verify(&nsd)?;
    proof["namespaces"] = json!(namespaces::expected());
    let files = results["journeys"]
        .as_object()
        .context("No journeys")?
        .values()
        .map(|row| row["file"].as_str().context("Missing file coordinate"))
        .collect::<AnyhowResult<std::collections::BTreeSet<_>>>()?;
    proof["files"] = json!(files);
    let Value::Object(fields) = results else {
        anyhow::bail!("Invalid Playwright receipt")
    };
    let output = proof.as_object_mut().context("Invalid browser output")?;
    for (field, value) in fields {
        ensure!(
            output.insert(field, value).is_none(),
            "Duplicate browser evidence field"
        );
    }
    native.verify()?;
    peer.verified()?;
    references.verify()?;
    inputs.verify(root, run)?;
    ensure!(
        digest(&collection)? == sha && checkout::current(root)? == proof["checkout"],
        "Changed browser or collection inputs"
    );
    system::journeys_receipt(root, &proof)?;
    Ok(proof)
}

pub(super) fn run() -> AnyhowResult<()> {
    let root = workspace_root()?.canonicalize()?;
    let run = RunContext::install()?;
    let scratch = Scratch::new(&root.join("target"))?;
    let file = system::live::publication(&root, "browser")?;
    let work = scratch.capture("browser")?;
    let result = exercise(&root, &work, &run);
    let report = match (result, scratch.close()) {
        (Ok(value), Ok(())) => value,
        (Err(error), Err(cleanup)) => {
            return Err(error).context(format!("Browser cleanup failed: {cleanup:#}"))
        }
        (Err(error), _) | (_, Err(error)) => return Err(error),
    };
    run.check_active()?;
    receipts::terminal(&file, &report)?;
    let actual = read_json(&file)?;
    ensure!(report == actual, "Changed browser terminal");
    system::journeys_receipt(&root, &actual)?;
    run.check_active()
}
