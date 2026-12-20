//! Cold command inventory used only by the two disconnected CI containers.
use self::programs::Runs;
use super::{
    hash, observer,
    origin::{Captured, Origin, Phase},
    station::{self, Selection},
    trace::Scope,
};
use crate::{
    architecture::{
        compiler_audit::{qualification::Report as CompilerAuditReport, EXECUTABLE_NAME},
        semantic_fixtures::contexts,
    },
    build_artifacts::is_sha256,
    package::{
        native::Target,
        xsd::{self, Manifest},
    },
    sdk::contract::Contract,
    verify::{
        abi::digest,
        bindings::{self, Registration},
        cases::{self, Suite},
        checkout, config,
        evidence::{decode, read_json, read_sealed_summary, valid_hash, UiManifest},
        execution::{build_jobs, CommandSpec, RunContext},
        gateway::{
            sdk_mapping,
            workbook::{self, Batch},
        },
        receipts,
        terminal::{self, ExitPolicy, ProcessFacts, TerminalState},
        wire_fixtures::Report,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use clap::ValueEnum;
use rustix::process as unix_process;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    env, fs,
    path::Path,
    time::{Duration, Instant},
};

mod programs;

const DATA: &str = "/data";
const FORWARDING: &str = "FD005: verified exact libtest, receiver binding, shared reborrows, overloaded deref and unsizing";
/// The UI's existing unbuild scripts provide the exact modules loaded by the generator.
const FORMATTER_MODULES: [&str; 2] = [
    "ng-gateway-ui/internal/lint-configs/eslint-config/dist/index.mjs",
    "ng-gateway-ui/internal/tailwind-config/dist/index.cjs",
];
const RUNTIME: &str = "/data/ng-gateway-xtask";
const SCHEMA: &str = "/data/validator/xmllint";
const SEMANTIC: &str = "ng-gateway-xtask/semantic/Cargo.toml";
pub(super) const RUN: &str = "NG_GATEWAY_QUALIFICATION_RUN";
pub(super) const ATTEMPT: &str = "GITHUB_RUN_ATTEMPT";

#[derive(Debug, Clone, Copy, ValueEnum, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Environment {
    Plain,
    Control,
}

impl Environment {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Control => "control",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Task {
    VerifyUi,
    Validator,
    ContractTools,
    Sources,
    Sdk,
    Regressions,
    LabelTests,
    StationBuild,
    Observer,
    Semantic,
    BenchModbus,
    BenchOpcua,
    CompilerAudit,
    Compiler,
    Wire,
    Schema,
    Config,
    Contracts,
}

impl Task {
    const ALL: [Self; 18] = [
        Self::VerifyUi,
        Self::Validator,
        Self::ContractTools,
        Self::Sources,
        Self::Sdk,
        Self::Regressions,
        Self::LabelTests,
        Self::StationBuild,
        Self::Observer,
        Self::Semantic,
        Self::BenchModbus,
        Self::BenchOpcua,
        Self::CompilerAudit,
        Self::Compiler,
        Self::Wire,
        Self::Schema,
        Self::Config,
        Self::Contracts,
    ];
    fn args(self, target: Target, jobs: &str) -> Vec<String> {
        let raw = match self {
            Self::VerifyUi => vec![RUNTIME, "verify-ui", "--dir", "/data/ui"],
            Self::Validator => vec![
                RUNTIME,
                "package",
                "xsd",
                "--target",
                target.triple(),
                "--source-archive",
                "/data/libxml2.tar.xz",
                "--output",
                "/data/validator",
                "--jobs",
                jobs,
            ],
            Self::ContractTools => vec![
                "pnpm",
                "--dir",
                "ng-gateway-ui",
                "--filter",
                "@vben/eslint-config",
                "--filter",
                "@vben/tailwind-config",
                "--workspace-concurrency=1",
                "run",
                "stub",
            ],
            Self::Sources => vec![RUNTIME, "verify", "bindings"],
            Self::Sdk => vec![RUNTIME, "sdk", "check"],
            Self::Regressions => vec![
                "cargo",
                "test",
                "--offline",
                "--locked",
                "-j",
                jobs,
                "-p",
                "ng-gateway-xtask",
                "-p",
                "ng-gateway-verification-peer",
                "--message-format=json-render-diagnostics",
                "--",
                "--test-threads=1",
            ],
            Self::LabelTests => vec![
                "cargo",
                "test",
                "--offline",
                "--locked",
                "-j",
                jobs,
                "-p",
                station::PROGRAM,
                "--bin",
                station::PROGRAM,
                "--message-format=json-render-diagnostics",
                "--",
                "--test-threads=1",
            ],
            Self::StationBuild => vec![
                "cargo",
                "test",
                "--offline",
                "--locked",
                "-j",
                jobs,
                "-p",
                station::PROGRAM,
                "--test",
                "commissioning",
                "--no-run",
                "--message-format=json-render-diagnostics",
            ],
            Self::Observer => ["node", "--test", "--test-reporter=tap"]
                .into_iter()
                .chain(observer::SCRIPTS)
                .collect(),
            Self::Semantic => vec![
                "cargo",
                "test",
                "--offline",
                "--locked",
                "-j",
                jobs,
                "--manifest-path",
                SEMANTIC,
                "--target-dir",
                "/work/target",
                "--message-format=json-render-diagnostics",
                "--",
                "--test-threads=1",
            ],
            Self::BenchModbus | Self::BenchOpcua => vec![
                "cargo",
                "test",
                "--offline",
                "--locked",
                "-j",
                jobs,
                "-p",
                "ng-gateway-bench",
                "--no-default-features",
                "--features",
                if self == Self::BenchModbus {
                    "modbus"
                } else {
                    "opcua"
                },
                "--bin",
                "gateway_workload",
                "--message-format=json-render-diagnostics",
                "--",
                "--test-threads=1",
            ],
            Self::CompilerAudit => vec![RUNTIME, "verify", "fixtures", "--suite", "compiler-audit"],
            Self::Compiler => vec![
                RUNTIME,
                "verify",
                "fixtures",
                "--suite",
                "compiler",
                "--cross-target",
                "aarch64-unknown-linux-gnu",
            ],
            Self::Wire => vec![RUNTIME, "verify", "fixtures", "--suite", "wire"],
            Self::Schema => vec![RUNTIME, "verify", "schema"],
            Self::Config => vec![RUNTIME, "verify", "config"],
            Self::Contracts => vec![RUNTIME, "verify", "contracts"],
        };
        raw.into_iter().map(str::to_owned).collect()
    }

    fn tests(self) -> bool {
        matches!(
            self,
            Self::Regressions
                | Self::BenchModbus
                | Self::BenchOpcua
                | Self::LabelTests
                | Self::Semantic
        )
    }

    /// Close each command against its own expected work before recording a comparison.
    fn outcome(
        self,
        root: &Path,
        dir: &Path,
        run: &RunContext,
        platform: Target,
        tree: &str,
    ) -> AnyhowResult<Behavior> {
        let observed = self.collect(root, dir, run, tree)?;
        self.review(root, platform, tree, &observed)?;
        Ok(observed)
    }

    fn collect(
        self,
        root: &Path,
        dir: &Path,
        run: &RunContext,
        tree: &str,
    ) -> AnyhowResult<Behavior> {
        if self.tests() {
            return Ok(Behavior::Tests(Runs::capture(root, self, dir, run)?));
        }
        let stdout = terminal::log(&dir.join("command.stdout"))?;
        let stderr = terminal::log(&dir.join("command.stderr"))?;
        let lines = match self {
            Self::Observer => observer::capture(root, &stdout)?,
            Self::Wire => return Ok(Behavior::Wire(decode(stdout.as_bytes())?)),
            Self::StationBuild => vec![station::PROGRAM.to_owned()],
            Self::ContractTools => {
                let mut modules = Vec::new();
                for output in FORMATTER_MODULES {
                    let path = root.join(output);
                    let meta = path.symlink_metadata()?;
                    ensure!(
                        meta.is_file() && meta.len() > 0 && path.canonicalize()? == path,
                        "Missing contract formatter {output}"
                    );
                    modules.push(digest(&path)?);
                }
                modules
            }
            Self::Sdk => {
                ensure!(stdout.is_empty(), "Unexpected SDK stdout");
                stderr.lines().map(str::to_owned).collect()
            }
            Self::Compiler => {
                ensure!(
                    stderr.trim() == FORWARDING,
                    "No complete forwarding and receiver check"
                );
                stdout.lines().map(str::to_owned).collect()
            }
            Self::VerifyUi => {
                ensure!(stderr.is_empty(), "Unexpected UI verification diagnostic");
                return Ok(Behavior::Ui {
                    manifest: UiManifest::read(&Path::new(DATA).join("ui"), tree.parse()?)?,
                    stdout,
                });
            }
            Self::Validator => {
                let directory = Path::new(SCHEMA)
                    .parent()
                    .context("Missing validator directory")?;
                return Ok(Behavior::Validator {
                    manifest: Box::new(xsd::validate(directory, Target::host()?)?),
                    stdout,
                });
            }
            Self::CompilerAudit => {
                ensure!(stderr.is_empty(), "Unexpected RS006 diagnostic");
                return Ok(Behavior::CompilerAudit(decode(stdout.as_bytes())?));
            }
            Self::Sources => {
                ensure!(
                    stderr.is_empty(),
                    "Unexpected source registration diagnostic"
                );
                return Ok(Behavior::Sources(decode(stdout.as_bytes())?));
            }
            Self::Config | Self::Schema | Self::Contracts => {
                ensure!(
                    stderr.trim().is_empty(),
                    "Unexpected diagnostic from {self:?}"
                );
                stdout.lines().map(str::to_owned).collect()
            }
            Self::Regressions
            | Self::BenchModbus
            | Self::BenchOpcua
            | Self::LabelTests
            | Self::Semantic => anyhow::bail!("Rust target selected twice"),
        };
        Ok(Behavior::Facts(lines))
    }

    /// Evaluate each lane separately against the selected input declarations. Only
    /// normalized behavior, independent of timing and filesystem paths, crosses lanes.
    fn review(
        self,
        root: &Path,
        platform: Target,
        tree: &str,
        proof: &Behavior,
    ) -> AnyhowResult<String> {
        let facts = match proof {
            Behavior::Tests(runs) if self.tests() => {
                return Ok(hash(serde_json::to_vec(&runs.review(root, self)?)?))
            }
            Behavior::Wire(wire) if self == Self::Wire => {
                wire.verify(root)?;
                return Ok(hash(serde_json::to_vec(wire)?));
            }
            Behavior::Ui { manifest, stdout } if self == Self::VerifyUi => {
                let ui = manifest.verify(tree.parse()?)?;
                ensure!(
                    *stdout == UiManifest::transcript(ui),
                    "Isolated UI output differs from the selected original manifest"
                );
                return Ok(hash(stdout));
            }
            Behavior::Validator { manifest, stdout } if self == Self::Validator => {
                let binary = manifest.executed(platform)?;
                let expected = json!({"target":platform.triple(),"binary":SCHEMA,"sha256":binary});
                ensure!(
                    *stdout == format!("{expected}\n"),
                    "Isolated XSD output differs from the executed validator"
                );
                return Ok(hash(stdout));
            }
            Behavior::CompilerAudit(report) if self == Self::CompilerAudit => {
                return report.review(root);
            }
            Behavior::Sources(registry) if self == Self::Sources => {
                ensure!(
                    *registry == bindings::verify(root)?,
                    "Incomplete source registration"
                );
                let mut transcript = Vec::new();
                registry.write(&mut transcript)?;
                return Ok(hash(transcript));
            }
            Behavior::Facts(entries) => entries,
            _ => anyhow::bail!("Wrong result kind for {self:?}"),
        };
        ensure!(!facts.is_empty(), "No behavioral proof for {self:?}");
        let exact = |line: String| -> AnyhowResult<()> {
            ensure!(
                facts.as_slice() == [line],
                "Incomplete or contradictory {self:?} terminal"
            );
            Ok(())
        };
        match self {
            Self::Schema | Self::Contracts => {
                let (suite, label) = if self == Self::Schema {
                    (Suite::Schema, "schema")
                } else {
                    (Suite::Contracts, "contracts")
                };
                let n = cases::registered(suite).len();
                exact(format!("Verified {n} of {n} registered {label} cases"))?;
            }
            Self::Sdk => {
                let contract = Contract::read(root)?;
                let version = contract.version;
                let abi = contract.major;
                exact(format!("SDK {version} / ABI v{abi}: four packages, three consumers and release documentation verified"))?;
            }
            Self::ContractTools => ensure!(
                facts.len() == FORMATTER_MODULES.len() && facts.iter().all(|d| is_sha256(d)),
                "Incomplete UI formatter build"
            ),
            Self::Compiler => {
                let total = contexts::expected_queries(root)?;
                exact(format!("Verified {total} semantic results, two shared source contexts, one feature activation and eight refusals"))?;
            }
            Self::Config => exact(format!(
                "Verified {} configuration tests and {} Compose / {} Helm deployments",
                config::TESTS.len(),
                config::COMPOSE.len(),
                config::HELM_OVERRIDES.len()
            ))?,
            Self::StationBuild => exact(station::PROGRAM.to_owned())?,
            Self::Observer => ensure!(
                facts == &observer::declarations(root)?,
                "Different Node observer inventory"
            ),
            Self::Regressions
            | Self::CompilerAudit
            | Self::Sources
            | Self::BenchModbus
            | Self::BenchOpcua
            | Self::LabelTests
            | Self::Semantic
            | Self::VerifyUi
            | Self::Validator
            | Self::Wire => anyhow::bail!("Missing typed {self:?} evidence"),
        }
        Ok(hash(serde_json::to_vec(facts)?))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(
    rename_all = "snake_case",
    tag = "source",
    content = "observations",
    deny_unknown_fields
)]
enum Behavior {
    Sources(Registration),
    CompilerAudit(CompilerAuditReport),
    Tests(Runs),
    Wire(Report),
    Ui {
        manifest: UiManifest,
        stdout: String,
    },
    Validator {
        manifest: Box<Manifest>,
        stdout: String,
    },
    Facts(Vec<String>),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    command: Vec<String>,
    process: ProcessFacts,
    stdout: String,
    stderr: String,
    behavior: Behavior,
    elapsed_ms: u64,
}

fn guard(root: &Path) -> AnyhowResult<()> {
    ensure!(
        cfg!(target_os = "linux")
            && root == Path::new("/work")
            && env::current_exe()?.canonicalize()? == Path::new(RUNTIME)
            && Path::new(DATA).canonicalize()? == Path::new(DATA)
            && env::var("HOME").as_deref() == Ok("/home/verifier")
            && env::var("CARGO_HOME").as_deref() == Ok("/cargo")
            && env::var("CARGO_NET_OFFLINE").as_deref() == Ok("true")
            && !Path::new("/var/run/docker.sock").try_exists()?
            && fs::read_dir("/sys/class/net")?
                .all(|item| item.is_ok_and(|e| e.file_name() == "lo"))
            && env::var_os("VIRTUAL_ENV").is_none()
            && !unix_process::geteuid().is_root(),
        "Isolation execution requires the non-root, disconnected verification image"
    );
    Ok(())
}

pub(super) fn exercise(root: &Path) -> AnyhowResult<()> {
    guard(root)?;
    let run = RunContext::install()?;
    let target = Target::host()?;
    let data = Path::new(DATA);
    let scratch = tempfile::tempdir_in(data)?;
    let dir = scratch.path();
    let tree = fs::read_to_string(data.join("ui/CURRENT"))?
        .trim()
        .to_owned();
    ensure!(is_sha256(&tree), "Invalid isolation UI");
    let before = checkout::current(root)?;
    let tool = digest(Path::new(RUNTIME))?;
    let jobs = build_jobs();
    let mut commands = BTreeMap::new();
    let mut station_programs = None;
    for task in Task::ALL {
        eprintln!("Isolated verification: {task:?}");
        let argv = task.args(target, jobs);
        let mut spec = CommandSpec::tool(&argv[0], root, Duration::from_secs(5400))?;
        spec.inherit(&[
            "HOME",
            "CARGO_HOME",
            "RUSTUP_HOME",
            "CARGO_NET_OFFLINE",
            "COREPACK_HOME",
            "COREPACK_ENABLE_NETWORK",
            "CI",
        ]);
        spec.command()
            .args(&argv[1..])
            .env("CARGO_BUILD_JOBS", jobs)
            .env("CARGO_TARGET_DIR", root.join("target"))
            .env("NG_UI_ARTIFACT_STORE", "/data/ui")
            .env("NG_UI_ARTIFACT_TREE", &tree);
        if task > Task::Validator {
            spec.command()
                .env("NG__GENERAL__ENGINEERING__VALIDATOR_PATH", SCHEMA);
        }
        if task == Task::ContractTools {
            for output in FORMATTER_MODULES {
                ensure!(
                    !root.join(output).try_exists()?,
                    "Pre-existing UI formatter output {output}"
                );
            }
        }
        let started = Instant::now();
        let task_dir = dir.join(format!("{task:?}"));
        fs::create_dir(&task_dir)?;
        let stem = task_dir.join(if task.tests() {
            "cargo-test"
        } else {
            "command"
        });
        let step = spec.run(&run, &stem, &[])?;
        step.require_success()
            .with_context(|| format!("Core task {task:?}"))?;
        let stdout = step.log.context("No core output")?;
        let stderr = step.stderr.context("No core diagnostics")?;
        if task == Task::StationBuild {
            station_programs = Some(Selection::stage(
                root,
                &stdout.path,
                Path::new(RUNTIME),
                &data.join("station"),
            )?);
        }
        let behavior = task
            .outcome(root, &task_dir, &run, target, &tree)
            .with_context(|| format!("Read {task:?} evidence"))?;
        ensure!(
            digest(&stdout.path)? == stdout.sha256
                && digest(&stderr.path)? == stderr.sha256
                && digest(Path::new(RUNTIME))? == tool,
            "Core test output or verifier changed"
        );
        let elapsed_ms = u64::try_from(started.elapsed().as_millis())?;
        commands.insert(
            task,
            Observation {
                command: argv,
                process: step.facts,
                stdout: stdout.sha256,
                stderr: stderr.sha256,
                behavior,
                elapsed_ms,
            },
        );
    }
    let mut version = CommandSpec::tool("rustc", root, Duration::from_secs(30))?;
    version.inherit(&["HOME", "RUSTUP_HOME"]);
    version.command().arg("-vV");
    let result = version.run(&run, &dir.join("compiler"), &[])?;
    result.require_success()?;
    let compiler = fs::read_to_string(result.log.context("Missing rustc version")?.path)?;
    let requested = workbook::complete_set();
    let batch = Batch::generate(
        root,
        &root.join("target"),
        &dir.join("physical"),
        &requested,
        compiler.trim(),
        &run,
    )?;
    for input in requested {
        batch.channels(input)?;
    }
    let mapping = sdk_mapping::capture(root, &root.join("target"), &dir.join("mapping"), &run)?;
    let selected = commands
        .get(&Task::Validator)
        .context("No original validator build")?;
    let Behavior::Validator { manifest, .. } = &selected.behavior else {
        anyhow::bail!("No executed validator manifest")
    };
    ensure!(
        xsd::validate(&data.join("validator"), target)? == **manifest,
        "Validator changed during isolated tests"
    );
    ensure!(
        checkout::current(root)? == before && digest(Path::new(RUNTIME))? == tool,
        "Isolation inputs changed"
    );
    let station = station_programs.context("Missing commissioning build")?;
    let row = json!({"station":station,"checkout":before,"toolchain":compiler.trim(),"platform":target.triple(),"verifier_sha256":tool,"jobs":jobs,
        "ui_tree":tree,"commands":commands,"workbooks":batch.proof,"mapping":mapping,
        "run":env::var(RUN)?,"attempt":env::var(ATTEMPT)?});
    scratch.close()?;
    receipts::terminal(&data.join("core.json"), &row)
}

/// GNU time's %e truncates to hundredths of a second. Each sequential
/// command reports whole milliseconds, rounded down by its own stopwatch.
fn measured_time(resources: &Value, durations: impl Iterator<Item = u64>) -> AnyhowResult<()> {
    let [user, system, elapsed, rss, reads, writes] = <[f64; 6]>::deserialize(resources)?;
    ensure!(
        user > 0.0
            && elapsed > 0.0
            && rss > 0.0
            && [rss, reads, writes]
                .into_iter()
                .all(|n| n >= 0.0 && n.fract() == 0.0 && n < (1u64 << f64::MANTISSA_DIGITS) as f64),
        "Missing or invalid isolated resource measurements"
    );
    let tick = Duration::from_millis(10);
    let measured = |seconds: f64| -> AnyhowResult<Duration> {
        let value = Duration::try_from_secs_f64(seconds)?;
        ensure!(
            value.as_secs_f64() == seconds && value.as_nanos() % tick.as_nanos() == 0,
            "Invalid GNU time measurement precision"
        );
        Ok(value)
    };
    measured(user)?;
    measured(system)?;
    let upper = measured(elapsed)?
        .checked_add(tick)
        .context("Wall clock overflow")?;
    let mut sequential = 0u64;
    for duration in durations {
        ensure!(duration > 0, "Missing measured command time");
        sequential = sequential
            .checked_add(duration)
            .context("Accumulated command duration overflow")?;
    }
    ensure!(
        sequential > 0 && Duration::from_millis(sequential) < upper,
        "Isolated wall time {elapsed}s cannot contain {sequential}ms of sequential tasks"
    );
    Ok(())
}

impl Task {
    /// Verify the commands with fully recoverable output. Variable diagnostics,
    /// executable transcripts and build streams are checked before retirement.
    fn streams(self, observation: &Observation, behavior: &str) -> AnyhowResult<()> {
        let (stdout, stderr) = match self {
            Self::VerifyUi | Self::Validator | Self::Sources => (behavior.to_owned(), hash([])),
            Self::CompilerAudit => {
                let Behavior::CompilerAudit(report) = &observation.behavior else {
                    anyhow::bail!("Missing RS006 command evidence");
                };
                let mut transcript = serde_json::to_vec(report)?;
                transcript.push(b'\n');
                (hash(transcript), hash([]))
            }
            Self::Config | Self::Compiler | Self::Contracts | Self::Schema | Self::Sdk => {
                let Behavior::Facts(lines) = &observation.behavior else {
                    anyhow::bail!("Missing {self:?} output")
                };
                ensure!(
                    lines.iter().all(|s| !s.contains(['\r', '\n'])),
                    "Nested lines in {self:?} output"
                );
                let transcript = hash(format!("{}\n", lines.join("\n")));
                match self {
                    Self::Sdk => (hash([]), transcript),
                    Self::Compiler => (transcript, hash(format!("{FORWARDING}\n"))),
                    _ => (transcript, hash([])),
                }
            }
            Self::Regressions
            | Self::BenchModbus
            | Self::BenchOpcua
            | Self::LabelTests
            | Self::Semantic
            | Self::StationBuild
            | Self::Wire
            | Self::Observer
            | Self::ContractTools => return Ok(()),
        };
        ensure!(
            observation.stdout == stdout && observation.stderr == stderr,
            "Changed original {self:?} stdout or diagnostics"
        );
        Ok(())
    }
}

fn confirm(
    root: &Path,
    row: &Value,
    environment: Environment,
    checkout: &Value,
    run: &str,
    attempt: &str,
) -> AnyhowResult<BTreeMap<Task, String>> {
    let original = &row["core"];
    let platform = Target::ALL
        .iter()
        .copied()
        .find(|t| t.linux() && original["platform"] == t.triple())
        .context("Invalid Linux platform")?;
    let toolchain = original["toolchain"]
        .as_str()
        .context("Missing isolation compiler")?;
    let jobs = original["jobs"]
        .as_str()
        .filter(|s| matches!(*s, "1" | "2"))
        .context("Unexpected build budget")?;
    ensure!(
        original["run"] == run
            && original["attempt"] == attempt
            && original["checkout"] == *checkout
            && row["environment"] == environment.name()
            && valid_hash(&original["ui_tree"])
            && valid_hash(&original["verifier_sha256"])
            && toolchain
                .lines()
                .any(|s| s == format!("host: {}", platform.triple()))
            && toolchain
                .lines()
                .any(|s| s == format!("release: {}", env!("CARGO_PKG_RUST_VERSION"))),
        "Different source, release or run in the isolated environment"
    );
    let positive = environment == Environment::Control;
    let verifier = original["verifier_sha256"]
        .as_str()
        .context("No isolated verifier")?;
    let probe = Captured::deserialize(&row["probe"])?;
    probe.verify(Phase::Probe, environment, probe.instance(), verifier)?;
    probe.history.verify(Scope::Probe(environment))?;
    ensure!(
        if positive {
            row["probe_exit"] == 0 && row["version"] == "Python 3.13.13"
        } else {
            row["probe_exit"] == 127 && row.get("version") == Some(&Value::Null)
        },
        "Mismatched negative interpreter control"
    );
    let build = Captured::deserialize(&row["bootstrap"])?;
    let actual = Captured::deserialize(&row["execution"])?;
    build.verify(Phase::Bootstrap, environment, probe.instance(), verifier)?;
    actual.verify(Phase::Execution, environment, probe.instance(), verifier)?;
    let build = build.history;
    let actual = actual.history;
    build.verify(Scope::Core)?;
    actual.verify(Scope::Core)?;
    ensure!(
        build.original_sha256 != actual.original_sha256
            && build.programs.contains_key("cargo")
            && build.programs.contains_key("rustc")
            && [
                "ng-gateway-xtask",
                "cargo",
                "rustc",
                EXECUTABLE_NAME,
                "clippy-driver",
                "node",
                "xmllint",
                "cmake",
                "gateway_workload",
                "sdk_mapping_profile"
            ]
            .iter()
            .all(|&p| actual.programs.contains_key(p)),
        "Missing required cold compiler or verification process"
    );
    let commands = BTreeMap::<Task, Observation>::deserialize(&original["commands"])?;
    ensure!(
        commands.len() == Task::ALL.len(),
        "Incomplete isolation command set"
    );
    let mut behavior = BTreeMap::new();
    for task in Task::ALL {
        let observation = commands.get(&task).context("Unobserved core command")?;
        ensure!(
            observation.command == task.args(platform, jobs)
                && observation.process.verdict(ExitPolicy::Command)? == TerminalState::Passed
                && observation.elapsed_ms > 0
                && [&observation.stdout, &observation.stderr]
                    .iter()
                    .all(|s| is_sha256(s)),
            "Unconfirmed isolated task {task:?}"
        );
        let normalized = task.review(
            root,
            platform,
            original["ui_tree"]
                .as_str()
                .context("Missing UI identity")?,
            &observation.behavior,
        )?;
        task.streams(observation, &normalized)?;
        behavior.insert(task, normalized);
    }
    workbook::verify_record(&original["workbooks"], &workbook::complete_set(), toolchain)?;
    sdk_mapping::verify(&original["mapping"])?;
    measured_time(&row["resources"], commands.values().map(|o| o.elapsed_ms))?;
    Ok(behavior)
}

pub(super) fn observe(root: &Path, mode: Environment) -> AnyhowResult<Value> {
    guard(root)?;
    let run = RunContext::install()?;
    let data = Path::new(DATA);
    let probe = Captured::read(&data.join("probe"), Phase::Probe, mode, &run)?;
    let exit = fs::read_to_string(data.join("probe/status"))?
        .trim()
        .parse::<u8>()?;
    let version = if exit == 0 {
        Some(
            fs::read_to_string(data.join("probe/version"))?
                .trim()
                .to_owned(),
        )
    } else {
        None
    };
    let build = Captured::read(&data.join("build"), Phase::Bootstrap, mode, &run)?;
    let core = Captured::read(&data.join("core"), Phase::Execution, mode, &run)?;
    let resources = fs::read_to_string(data.join("usage"))?
        .split_whitespace()
        .map(str::parse::<f64>)
        .collect::<Result<Vec<_>, _>>()
        .context("Isolated command did not produce a successful timed terminal")?;
    let results: Value = read_json(&data.join("core.json"))?;
    let row = json!({"environment":mode,"probe":probe,"probe_exit":exit,"version":version,"bootstrap":build,"execution":core,
        "resources":resources,"core":results});
    confirm(
        root,
        &row,
        mode,
        &checkout::current(root)?,
        &env::var(RUN)?,
        &env::var(ATTEMPT)?,
    )?;
    Ok(row)
}

/// Each side is authenticated before comparison. A valid but differently built
/// executable is still a different observation, even when its probe succeeds.
fn compare_tasks(
    plain: &BTreeMap<Task, String>,
    control: &BTreeMap<Task, String>,
) -> AnyhowResult<()> {
    for task in Task::ALL {
        let left = plain
            .get(&task)
            .with_context(|| format!("Missing plain result for {task:?}"))?;
        let right = control
            .get(&task)
            .with_context(|| format!("Missing control result for {task:?}"))?;
        ensure!(
            left == right,
            "Isolation task {task:?} differs: plain {left}, control {right}"
        );
    }
    Ok(())
}

pub(in crate::verify) fn review(root: &Path, row: &Value, identity: &Value) -> AnyhowResult<()> {
    let run = identity["run"].as_str().context("No isolation batch")?;
    let attempt = identity["attempt"]
        .as_str()
        .context("No isolation attempt")?;
    ensure!(
        row.as_object().is_some_and(|map| map.len() == 2),
        "Missing isolation environment"
    );
    let read = |lane: Environment| -> AnyhowResult<_> {
        let data = &row[lane.name()];
        let origin = Origin::deserialize(&data["origin"])?;
        origin.verify(data, lane, run, attempt)?;
        let observed = confirm(root, data, lane, &identity["checkout"], run, attempt)?;
        station::verify(data, lane)?;
        Ok((origin, observed, &data["core"]))
    };
    let (plain, before, left) = read(Environment::Plain)?;
    let (control, after, right) = read(Environment::Control)?;
    plain.independent(&control)?;
    for field in ["platform", "toolchain", "ui_tree", "jobs", "station"] {
        ensure!(
            left.get(field)
                .zip(right.get(field))
                .is_some_and(|(a, b)| a == b),
            "Different isolated {field} inputs"
        );
    }
    let workbook = left["workbooks"]["manifest_sha256"]
        .as_str()
        .context("No plain workbook manifest")?;
    ensure!(
        right["workbooks"]["manifest_sha256"] == workbook,
        "Different isolated workbook manifests"
    );
    compare_tasks(&before, &after)
}

pub(super) fn pair(root: &Path, path: &Path) -> AnyhowResult<Value> {
    let mut pair = json!({});
    ensure!(
        path.canonicalize()? == path && path.read_dir()?.count() == 6,
        "Expected one private isolation pair"
    );
    for lane in [Environment::Plain, Environment::Control] {
        let label = lane.name();
        let observation = path.join(format!("{label}.json"));
        let path_origin = path.join(format!("{label}.origin"));
        ensure!(
            path_origin.canonicalize()? == path_origin
                && path_origin.metadata()?.is_file()
                && path_origin.metadata()?.len() <= 16 * 1024,
            "Missing, redirected or oversized host identity"
        );
        let metadata: Value = read_json(&path_origin)?;
        let origin = Origin::deserialize(&metadata)?;
        let mut item = read_sealed_summary(&observation, &origin.observed_sha256)?;
        ensure!(
            item.is_object() && item.get("origin").is_none() && item.get("station").is_none(),
            "Unexpected in-guest identity"
        );
        let station = path.join(format!("{label}.station"));
        item["station"] = read_sealed_summary(&station, &origin.station_sha256)?;
        item["origin"] = metadata;
        pair[label] = item;
    }
    let run = env::var("GITHUB_RUN_ID").or_else(|_| env::var(RUN))?;
    review(
        root,
        &pair,
        &json!({"run":run,"attempt":env::var(ATTEMPT)?,"checkout":checkout::current(root)?}),
    )?;
    Ok(pair)
}

#[cfg(test)]
#[path = "../../../../tests/unit/isolation_behavior.rs"]
mod tests;
