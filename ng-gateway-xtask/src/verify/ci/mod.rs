//! Reconcile terminal CI results from one immutable checkout and one workflow attempt.
use self::{
    inputs::{Artifact, RunIdentity, Selected},
    upstream::{Original, Outputs, Producer},
};
use super::{
    abi::digest,
    cargo,
    cases::Suite,
    checkout,
    evidence::{self, read_json, read_sealed_summary, valid_hash, Fingerprint, Transcript},
    execution::{
        now_ns, storage::Scratch, CommandSpec, Interrupted, Interval, ProcessOutcome, RunContext,
    },
    gateway::{driver, resume},
    isolation::experiment,
    lifecycle::manager::Manager,
    packaging,
    peers::runtime,
    profilers,
    qualification::{self, Coverage, Scope},
    receipts,
    release::inputs::Inputs,
    system::{self, cohort},
    terminal::TerminalState,
    Comparison,
};
use crate::{
    package::native::Target,
    sdk::{arguments::Verification, record},
    workspace_root,
};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use chrono::NaiveDate;
use clap::ValueEnum;
use semver::Version;
use serde::{de::IgnoredAny, ser::Error as SerdeError, Deserialize, Serialize, Serializer};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    env::{self, VarError},
    fs,
    path::{self, Path, PathBuf},
    process::Command,
    time::Duration,
};

mod batch;
mod inputs;
mod upstream;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(variant_identifier, rename_all = "snake_case")]
enum VerifierSource {
    Engineering,
    Local,
}

const DISTRIBUTED_VERIFIER: &str = "target/qualification-tool/ng-gateway-xtask";

/// Only the declared top-level jobs are admitted. Their child commands are exhaustive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, ValueEnum, Deserialize)]
#[serde(variant_identifier, rename_all = "kebab-case")]
pub(crate) enum Job {
    Engineering,
    SystemLifecycle,
    SystemCollection,
    Browser,
    SystemDelivery,
    Components,
    GatewayFoundation,
    GatewayLifecycle,
    GatewayCollection,
    GatewayDelivery,
    Sdk,
    Packaging,
}

impl Serialize for Job {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let selected = self
            .to_possible_value()
            .ok_or_else(|| S::Error::custom("Unregistered qualification job"))?;
        serializer.serialize_str(selected.get_name())
    }
}

enum Workload {
    System(Suite),
    Gateway(Comparison),
}

impl Job {
    fn workload(self) -> AnyhowResult<Workload> {
        Ok(match self {
            Self::SystemCollection => Workload::System(Suite::Collection),
            Self::SystemLifecycle => Workload::System(Suite::Lifecycle),
            Self::SystemDelivery => Workload::System(Suite::Delivery),
            Self::GatewayCollection => Workload::Gateway(Comparison::Collection),
            Self::GatewayLifecycle => Workload::Gateway(Comparison::Lifecycle),
            Self::GatewayDelivery => Workload::Gateway(Comparison::Delivery),
            Self::GatewayFoundation => Workload::Gateway(Comparison::Foundation),
            Self::Components | Self::Engineering | Self::Browser | Self::Sdk | Self::Packaging => {
                anyhow::bail!("No workload on {self:?}")
            }
        })
    }

    /// Only the engineering worker emits compiler diagnostics for this channel.
    /// Keep its bounded tail while the streams are still owned, before scratch retirement.
    fn diagnostic(self, process: &ProcessOutcome) -> Option<String> {
        if process.state == TerminalState::Passed {
            return None;
        }
        if self == Job::Engineering {
            if let Err(cause) = process.require_success() {
                let message = format!("{cause:#}");
                return Some(format!("Engineering worker: {message:?}"));
            }
        }
        let facts = &process.facts;
        Some(format!("Job {self:?} {} (exit {:?}, external signal {:?}, runner {:?}, cleanup {:?}, remaining {:?})",
            process.state,facts.exit_code,facts.external_signal,facts.runner_error,facts.cleanup_error,
            facts.unretired_group_members_after_leader_exit))
    }

    /// Command-level coverage is authoritative even when Engineering exits during final readback.
    fn owns_failure(self, selected: &Value, data: &Value) -> bool {
        match self {
            Self::Engineering => {
                matches!(Scope::deserialize(&data["suite"]), Ok(Scope::Engineering))
                    && data["schema_version"] == Scope::Engineering.version()
                    && selected["engineering"].as_object().is_some_and(|inputs| {
                        !inputs.is_empty()
                            && inputs
                                .iter()
                                .all(|(key, value)| data.get(key) == Some(value))
                    })
            }
            Self::Components => ["collection", "delivery"].iter().any(|domain| {
                matches!(
                    Coverage::deserialize(&data[*domain]["coverage"]),
                    Ok(Coverage::Incomplete)
                )
            }),
            Self::Sdk | Self::Packaging => false,
            _ => matches!(
                Coverage::deserialize(&data["coverage"]),
                Ok(Coverage::Incomplete)
            ),
        }
    }

    fn budget(self) -> Duration {
        let minutes = match self {
            Self::Engineering => 300,
            Self::Components => 180,
            Self::Browser
            | Self::Sdk
            | Self::SystemLifecycle
            | Self::SystemCollection
            | Self::SystemDelivery
            | Self::GatewayFoundation
            | Self::GatewayLifecycle
            | Self::GatewayCollection
            | Self::GatewayDelivery => 360,
            Self::Packaging => 30,
        };
        Duration::from_secs(minutes * 60)
    }

    /// A qualification can launch only the corresponding business command.
    pub(super) fn invocation(self) -> &'static [&'static str] {
        match self {
            Self::Engineering => &["verify", "engineering"],
            Self::Browser => &["verify", "browser"],
            Self::Sdk => &["sdk", "verify"],
            Self::Packaging => &["verify", "job", "packaging", "--"],
            Self::Components => &["verify", "performance", "--suite", "components"],
            Self::SystemLifecycle => &["verify", "system", "--suite", "lifecycle"],
            Self::SystemCollection => &["verify", "system", "--suite", "collection"],
            Self::SystemDelivery => &["verify", "system", "--suite", "delivery"],
            Self::GatewayFoundation => &[
                "verify",
                "performance",
                "--suite",
                "gateway",
                "--comparison",
                "foundation",
            ],
            Self::GatewayLifecycle => &[
                "verify",
                "performance",
                "--suite",
                "gateway",
                "--comparison",
                "lifecycle",
            ],
            Self::GatewayCollection => &[
                "verify",
                "performance",
                "--suite",
                "gateway",
                "--comparison",
                "collection",
            ],
            Self::GatewayDelivery => &[
                "verify",
                "performance",
                "--suite",
                "gateway",
                "--comparison",
                "delivery",
            ],
        }
    }
}

fn output(root: &Path, command: &str, args: &[&str]) -> AnyhowResult<String> {
    let result = Command::new(command)
        .current_dir(root)
        .args(args)
        .output()?;
    ensure!(
        result.status.success(),
        "{} failed: {}",
        command,
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(String::from_utf8(result.stdout)?.trim().to_owned())
}

/// Host triples may differ across package workers. Every other build field comes
/// from the trusted coordinator's installed, workspace-pinned toolchain.
#[derive(PartialEq, Eq)]
pub(super) struct Toolchain<'a> {
    commit: &'a str,
    date: &'a str,
    llvm: &'a str,
    cargo: &'a str,
}

impl<'a> Toolchain<'a> {
    pub(super) fn read(record: &'a Value) -> AnyhowResult<(Target, Self)> {
        let raw = record["rustc"].as_str().context("Missing rustc identity")?;
        let cargo = record["cargo"].as_str().context("Missing Cargo identity")?;
        let target = Target::compiler_host(raw)?;
        let mut lines = raw.lines();
        let banner = lines.next().context("Missing compiler banner")?;
        let mut field = |prefix: &str| {
            lines
                .next()
                .and_then(|s| s.strip_prefix(prefix))
                .context("Incomplete compiler identity")
        };
        ensure!(field("binary: ")? == "rustc", "Wrong compiler binary");
        let commit = field("commit-hash: ")?;
        let date = field("commit-date: ")?;
        let host = field("host: ")?;
        let release = field("release: ")?;
        let llvm = field("LLVM version: ")?;
        let cargo_id = cargo
            .strip_prefix(&format!("cargo {release} ("))
            .and_then(|v| v.strip_suffix(')'))
            .and_then(|v| v.split_once(' '))
            .context("Unpinned Cargo release")?;
        let hex_id = |id: &str, len| {
            id.len() == len
                && id
                    .bytes()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        };
        let date_ok =
            |date: &str| date.len() == 10 && NaiveDate::parse_from_str(date, "%Y-%m-%d").is_ok();
        ensure!(
            lines.next().is_none()
                && hex_id(commit, 40)
                && date_ok(date)
                && host == target.triple()
                && release == env!("CARGO_PKG_RUST_VERSION")
                && banner == format!("rustc {release} ({} {date})", &commit[..9])
                && Version::parse(llvm).is_ok()
                && hex_id(cargo_id.0, 9)
                && date_ok(cargo_id.1),
            "Inconsistent compiler revision, target, LLVM or Cargo build"
        );
        Ok((
            target,
            Self {
                commit,
                date,
                llvm,
                cargo,
            },
        ))
    }
}

pub(super) fn identity(root: &Path) -> AnyhowResult<Value> {
    let ui = root.join("ng-gateway-ui");
    let rev =
        |dir: &Path, reference: &str| output(dir, "git", &["rev-parse", "--verify", reference]);
    let head = rev(root, "HEAD")?;
    let link = rev(root, "HEAD:ng-gateway-ui")?;
    ensure!(rev(&ui, "HEAD")? == link, "Different UI gitlink");
    for dir in [root, ui.as_path()] {
        ensure!(
            output(
                dir,
                "git",
                &[
                    "status",
                    "--porcelain=v1",
                    "--untracked-files=all",
                    "--ignore-submodules=none"
                ]
            )?
            .is_empty(),
            "Qualification requires an unchanged checkout at {}",
            dir.display()
        );
    }
    let hosted = env::var_os("GITHUB_ACTIONS").is_some();
    let run = match env::var("GITHUB_RUN_ID") {
        Err(VarError::NotPresent) if !hosted => env::var("NG_GATEWAY_QUALIFICATION_RUN")?,
        value => value.context("Missing or invalid qualification run identity")?,
    };
    let attempt = match env::var("GITHUB_RUN_ATTEMPT") {
        Err(VarError::NotPresent) if !hosted => "local".to_owned(),
        value => value.context("Missing or invalid qualification attempt")?,
    };
    ensure!(
        !run.trim().is_empty() && !attempt.trim().is_empty(),
        "Missing qualification batch"
    );
    if let Some(sha) = env::var_os("GITHUB_SHA") {
        ensure!(sha.to_str() == Some(&head), "Wrong checkout for this job");
    }
    let mut selected = json!({"head":head,"gitlink":link,"checkout":checkout::current(root)?,"tree":rev(root,"HEAD^{tree}")?,"ui_tree":rev(&ui,"HEAD^{tree}")?,
        "rustc":output(root,"rustc",&["-vV"])?,"cargo":output(root,"cargo",&["-V"])?,"run":run,"attempt":attempt});
    if hosted {
        RunIdentity::hosted(&selected)?;
    }
    for (key, path) in inputs::FILES {
        selected[key] = json!(digest(&root.join(path))?);
    }
    ensure!(
        Toolchain::read(&selected)?.0 == Target::host()?,
        "Compiler does not match the execution host"
    );
    Ok(selected)
}

/// Bind this actual executable to the engineering job's original Cargo output.
/// Downloaded tools must also match both digests carried by independent workflow outputs.
fn qualification_identity(root: &Path, producer: bool) -> AnyhowResult<Value> {
    let mut current = identity(root)?;
    let (expected, files) = Inputs::provenance(root, &RunContext::install()?)?;
    for (key, path) in inputs::FILES {
        ensure!(
            current[key] == files[path] && valid_hash(&files[path]),
            "Changed qualification input {path}"
        );
    }
    current["engineering"] = expected;
    let executable = env::current_exe()?.canonicalize()?;
    let hash = digest(&executable)?;
    current["verifier_sha256"] = json!(hash);
    Selected::try_from(&current)?;
    current["verification_sha256"] = Value::String(batch::verification(&current)?);
    if env::var_os("GITHUB_ACTIONS").is_none() {
        ensure!(
            current["attempt"] == "local",
            "Remote attempt without a distributed verifier"
        );
        current["verifier_source"] = json!("local");
        return Ok(current);
    }
    ensure!(
        Target::LinuxIntel.native(),
        "Top-level CI receipts require the shared Linux x86_64 verifier"
    );
    let tool = root.join(DISTRIBUTED_VERIFIER);
    let directory = tool.parent().context("Missing verifier directory")?;
    let manifest = directory.join("manifest.json");
    let name = env!("CARGO_PKG_NAME");
    ensure!(
        executable == tool && hash == env::var("NG_GATEWAY_QUALIFICATION_TOOL_SHA256")?,
        "This verifier differs from the engineering output"
    );
    let (target, toolchain) = Toolchain::read(&current)?;
    let commit = toolchain.commit;
    let authority = RunIdentity::hosted(&current)?;
    let expected = json!({"schema_version":2,"producer":"engineering","run":authority.run.to_string(),"attempt":authority.attempt.to_string(),
        "verification_sha256":current["verification_sha256"],
        "head":current["head"],"tree":current["tree"],"checkout":current["checkout"],"gitlink":current["gitlink"],
        "cargo_lock":current["cargo_lock"],"semantic_lock":current["semantic_lock"],"ui_lock":current["ui_lock"],
        "workflow":current["workflow"],"release_workflow":current["release_workflow"],"rustc_commit":commit,
        "cargo":current["cargo"],"target":target.triple(),
        "command":["cargo","build","--locked","-p",name,"--message-format=json-render-diagnostics"],
        "sha256":hash});
    let emitted = if producer {
        ensure!(
            env::var("GITHUB_JOB").as_deref() == Ok("engineering"),
            "Wrong verifier producer"
        );
        let path = root.join("target/qualification-compiler.stdout");
        let observed = digest(&path)?;
        let messages = cargo::events(&path)?;
        let mut candidates = messages
            .iter()
            .filter(|item| item["reason"] == "compiler-artifact" && item["target"]["name"] == name);
        let row = candidates.next().context("No engineering verifier build")?;
        let binary = root.join("target/debug").join(name);
        ensure!(
            candidates.next().is_none()
                && row["profile"]["test"] == false
                && row["target"]["kind"] == json!(["bin"])
                && row["manifest_path"] == json!(root.join("ng-gateway-xtask/Cargo.toml"))
                && row["target"]["src_path"] == json!(root.join("ng-gateway-xtask/src/main.rs"))
                && row["executable"] == json!(binary)
                && row["filenames"] == json!([binary])
                && binary.canonicalize()? == binary
                && digest(&binary)? == hash
                && digest(&path)? == observed,
            "Wrong verifier compiler output"
        );
        Some(observed)
    } else {
        None
    };
    let supplied = match env::var("NG_GATEWAY_QUALIFICATION_MANIFEST_SHA256") {
        Err(VarError::NotPresent) if env::var("GITHUB_JOB").as_deref() == Ok("engineering") => None,
        value => Some(value.context("Missing distributed tool manifest authority")?),
    };
    let fingerprint = verifier_manifest(&manifest, expected, emitted, supplied)?;
    ensure!(
        directory.read_dir()?.count() == 2,
        "Additional files in verifier directory"
    );
    current["verifier_source"] = json!("engineering");
    current["verifier_manifest_sha256"] = json!(fingerprint);
    Ok(current)
}

/// The producer owns the original Cargo stream. Consumers receive its sealed manifest.
fn verifier_manifest(
    path: &Path,
    mut expected: Value,
    emitted: Option<String>,
    supplied: Option<String>,
) -> AnyhowResult<String> {
    let authority = if let Some(events) = emitted {
        expected["events_sha256"] = json!(events);
        let seal = fingerprint(&expected)?;
        if let Some(distributed) = supplied {
            ensure!(
                distributed == seal,
                "Conflicting verifier manifest authority"
            );
        }
        receipts::terminal(path, &expected)?;
        seal
    } else if let Some(distributed) = supplied {
        distributed
    } else {
        // Only the post-run check in the publishing job has no external output yet.
        // Its full identity, including this digest, must equal the pre-run selection.
        digest(path)?
    };
    let mut actual = read_sealed_summary(path, &authority)?;
    Fingerprint::try_from(&actual["events_sha256"])?;
    if expected.get("events_sha256").is_none() {
        actual
            .as_object_mut()
            .context("Expected a tool manifest")?
            .remove("events_sha256");
    }
    ensure!(actual == expected, "Changed qualification tool inputs");
    Ok(authority)
}

impl TryFrom<&str> for Job {
    type Error = AnyhowError;

    fn try_from(name: &str) -> AnyhowResult<Self> {
        Self::from_str(name, false).map_err(|_| anyhow::anyhow!("Unknown qualification job {name}"))
    }
}

fn completed(value: &Value) -> AnyhowResult<()> {
    ensure!(
        value["coverage"] == "complete" && value["remaining"] == json!([]),
        "Missing or incomplete coverage: {}",
        value["remaining"]
    );
    Ok(())
}

fn inspect(
    root: &Path,
    identity: &Value,
    job: Job,
    data: &Value,
    args: &[String],
) -> AnyhowResult<()> {
    let selected = Selected::try_from(identity)?;
    match job {
        Job::Packaging => packaging::verify(root, identity, data),
        Job::Engineering => {
            qualification::verify(root, data, selected.engineering, Scope::Engineering)
        }
        Job::Sdk => {
            let request = Verification::local(args)?;
            ensure!(
                request.commit == selected.head && request.ui_commit == selected.gitlink,
                "SDK release checkout mismatch"
            );
            record::review(root, selected.checkout, &request, data)
        }
        Job::Browser => {
            selected.product(data)?;
            ensure!(
                data["scope"] == "gateway_browser" && valid_hash(&data["ui_tree"]),
                "Incomplete Playwright suite"
            );
            system::journeys_receipt(root, data)?;
            cohort::review(
                root,
                data,
                &data["build_id"],
                Some(data["ui_tree"].as_str().context("No browser UI")?),
            )?;

            Ok(())
        }
        Job::Components => {
            for domain in ["collection", "delivery"] {
                let record = &data[domain];
                completed(record)?;
                selected.measurement(record)?;
                ensure!(
                    record["suite"] == "components"
                        && record["domain"] == domain
                        && valid_hash(&record["cargo_events_sha256"]),
                    "Missing {domain} benchmark coordinates"
                );
            }
            profilers::inspect(root, data)
        }
        Job::SystemLifecycle
        | Job::SystemCollection
        | Job::SystemDelivery
        | Job::GatewayFoundation
        | Job::GatewayCollection
        | Job::GatewayLifecycle
        | Job::GatewayDelivery => {
            match job.workload()? {
                Workload::System(suite) => {
                    selected.product(data)?;
                    let manager = matches!(suite, Suite::Lifecycle)
                        .then(|| Manager::for_job(args))
                        .transpose()?;
                    system::review(root, suite, data, selected.engineering, manager)?;
                }
                Workload::Gateway(suite) => {
                    completed(data)?;
                    selected.measurement(data)?;
                    ensure!(data["git_head"] == selected.head, "Wrong gateway commit");
                    driver::inspect(root, suite, data)?;
                }
            }
            Ok(())
        }
    }
}

fn fingerprint(value: &Value) -> AnyhowResult<String> {
    let mut transcript = Transcript::default();
    serde_json::to_writer(&mut transcript, value)?;
    Ok(transcript.finish())
}

fn accepted_args(job: Job, args: &[String]) -> bool {
    match job {
        Job::Sdk => Verification::local(args).is_ok(),
        Job::Packaging => matches!(args,[flag,input] if flag=="--inputs" && !input.is_empty() &&
            !input.starts_with('-') && !input.contains(['\r','\n','\0'])),
        Job::SystemLifecycle => Manager::argument(args).is_ok(),
        Job::Browser
        | Job::Engineering
        | Job::Components
        | Job::SystemCollection
        | Job::SystemDelivery
        | Job::GatewayFoundation
        | Job::GatewayCollection
        | Job::GatewayLifecycle
        | Job::GatewayDelivery => args.is_empty(),
    }
}

/// The four native executions have already finished. Aggregate in the current
/// process and identify it explicitly instead of inventing a child or its logs.
fn record_platforms(
    root: &Path,
    path: &Path,
    identity_before: &Value,
    args: &[String],
) -> AnyhowResult<()> {
    let run = RunContext::install()?;
    let tool = env::current_exe()?;
    let verifier = digest(&tool)?;
    let start = now_ns()?;
    let attempt = (|| {
        ensure!(
            Target::LinuxIntel.native(),
            "Packaging aggregation must use the Linux x86_64 verifier"
        );
        run.check_active()?;
        let directory = path::absolute(&args[1])?;
        let report = packaging::aggregate(root, identity_before, &directory)?;
        if VerifierSource::deserialize(&identity_before["verifier_source"])?
            == VerifierSource::Engineering
        {
            let text = env::var("NG_GATEWAY_PLATFORM_OUTPUTS")
                .context("Missing package matrix outputs")?;
            let outputs = evidence::decode(text.as_bytes())?;
            let expected = upstream::platforms(&outputs, identity_before)?;
            upstream::check_platforms(&expected, &report)?;
        }
        ensure!(
            qualification_identity(root, false)? == *identity_before && digest(&tool)? == verifier,
            "Qualification inputs changed while reading platform reports"
        );
        run.check_active()?;
        Ok(report)
    })();
    let end = now_ns()?;
    let elapsed = end
        .checked_sub(start)
        .context("Reversed platform interval")?;
    let (data, error, exit, state) = match &attempt {
        Ok(report) => (report, None, 0, TerminalState::Passed),
        Err(error) => (
            &Value::Null,
            Some(format!("{error:#}")),
            1,
            TerminalState::Failed,
        ),
    };
    let sha = fingerprint(data)?;
    let row = json!({"schema_version":3,"job":Job::Packaging,"command":Job::Packaging.invocation(),
        "arguments":args,"elapsed_ms":elapsed.div_ceil(1_000_000),"verifier_sha256":verifier,
        "identity":identity_before,"report":data,"report_sha256":sha,"error":error,"exit_code":exit,
        "aggregation":{"state":state,"argv":args,"report_sha256":sha,"pid":std::process::id(),"exit_code":exit,
            "monotonic_ns":{"start":start,"end":end},"elapsed_seconds":elapsed as f64/1e9}});
    let publication = receipts::terminal(path, &row);
    match (attempt, publication) {
        (Err(failure), Err(storage)) => {
            Err(failure).context(format!("Cannot record package result: {storage:#}"))
        }
        (Err(error), _) | (_, Err(error)) => Err(error),
        (Ok(_), Ok(())) => Ok(()),
    }
}

pub(super) fn run(selected: Job, args: &[String]) -> AnyhowResult<()> {
    resume::formal()?;
    let root = workspace_root()?;
    let command = selected.invocation();
    let key = selected.to_possible_value().context("Missing job name")?;
    let job = key.get_name();
    ensure!(
        accepted_args(selected, args),
        "Unexpected qualification arguments for {job}"
    );
    if selected == Job::SystemLifecycle {
        Manager::for_job(args)?;
    }
    let directory = root.join("target/qualification");
    fs::create_dir_all(&directory)?;
    let path = directory.join(format!("{job}.json"));
    ensure!(
        !path.try_exists()?,
        "A terminal already exists for {job} in this output directory"
    );
    let before = qualification_identity(&root, selected == Job::Engineering)?;
    if selected == Job::Packaging {
        return record_platforms(&root, &path, &before, args);
    }
    let request = (selected == Job::Sdk)
        .then(|| Verification::local(args))
        .transpose()?;
    let artifact = Artifact::select(&root, selected, request.as_ref())?;
    let normalized;
    let args = if let Some(request) = &request {
        ensure!(
            before["head"] == request.commit && before["gitlink"] == request.ui_commit,
            "Mismatched SDK checkout"
        );
        normalized = request.arguments()?;
        &normalized[..]
    } else {
        args
    };
    let start = now_ns()?;
    let exe = env::current_exe()?;
    let tool = digest(&exe)?;
    let run = RunContext::install()?;
    let scratch = Scratch::new(&root.join("target"))?;
    let capture = scratch.capture(job)?;
    let mut spec = CommandSpec::new(&exe, &root, selected.budget())?;
    spec.inherit(&[
        "HOME",
        "USER",
        "CARGO_HOME",
        "RUSTUP_HOME",
        "RUSTUP_TOOLCHAIN",
        "CARGO_BUILD_JOBS",
        "CARGO_TARGET_DIR",
        "CARGO_TERM_COLOR",
        "RUSTC_WRAPPER",
        "NG_GATEWAY_RUSTC_AUDIT_ROOT",
        "NG_GATEWAY_RUSTC_AUDIT_RECEIPTS",
        "NG_GATEWAY_RUSTC_AUDIT_LINTS",
        "NG_GATEWAY_MODBUS_REFERENCE_PEER",
        "NG_UI_ARTIFACT_STORE",
        "NG_UI_ARTIFACT_TREE",
        "GITHUB_ACTIONS",
        "RUNNER_ENVIRONMENT",
        "RUNNER_TEMP",
        "GITHUB_RUN_ID",
        "GITHUB_RUN_ATTEMPT",
        "GITHUB_SHA",
        "NG_GATEWAY_QUALIFICATION_RUN",
        "PKG_CONFIG_PATH",
        "PROTOC",
        "SDKROOT",
        "CI",
    ]);
    if matches!(
        selected,
        Job::SystemDelivery | Job::SystemCollection | Job::Browser
    ) {
        spec.inherit(&[
            "NG_GATEWAY_REFERENCE_BUILD_SHA256",
            runtime::INTERPRETER,
            "NG_GATEWAY_REFERENCE_WHEELS",
            "NG_IEC61850_OPENSSL",
            "PLAYWRIGHT_BROWSERS_PATH",
            "DOCKER_CONTEXT",
        ]);
    }
    spec.command().args(command).args(args);
    let attempted = spec.run(&run, &capture.join("command"), &[]);
    let elapsed = now_ns()?
        .checked_sub(start)
        .context("Reversed job clock")?
        .div_ceil(1_000_000);
    let mut problems = Vec::new();
    let process = match attempted {
        Ok(outcome) => {
            if let Some(error) = selected.diagnostic(&outcome) {
                problems.push(error);
            }
            Some(outcome)
        }
        Err(e) => {
            problems.push(format!("Start or observe job {job}: {e:#}"));
            None
        }
    };
    let after = qualification_identity(&root, false).and_then(|after| {
        ensure!(
            before == after && digest(&exe)? == tool,
            "Qualification inputs changed in {job}"
        );
        Ok(())
    });
    if let Err(e) = after {
        problems.push(format!("{e:#}"));
    }
    let data = match artifact.read() {
        Ok(data) if problems.is_empty() => {
            if let Err(e) = inspect(&root, &before, selected, &data, args) {
                problems.push(format!("{e:#}"));
            }
            data
        }
        Ok(data) if selected.owns_failure(&before, &data) => {
            if let Some(reason) = data.get("diagnostic").and_then(Value::as_str) {
                problems.push(format!("Incomplete {job} report: {reason}"));
            }
            data
        }
        Ok(_) => {
            problems.push(format!("No matching failure record for {job}"));
            Value::Null
        }
        Err(e) => {
            problems.push(format!("Read {job} terminal report: {e:#}"));
            Value::Null
        }
    };
    if let Err(error) = scratch.close() {
        problems.push(format!("Cleanup: {error:#}"));
    }
    let signal = process.as_ref().and_then(|p| p.facts.external_signal);
    let exit = process.as_ref().and_then(|p| p.facts.exit_code);
    let mut row = json!({"schema_version":3,"job":selected,"command":command,"arguments":args,"exit_code":exit,
        "process":process, "elapsed_ms":elapsed,"verifier_sha256":tool,"identity":before,
        "report_sha256":fingerprint(&data)?,
        "error":(!problems.is_empty()).then(||problems.join("; "))});
    row["report"] = data;
    let result = receipts::terminal(&path, &row).and_then(|()| {
        ensure!(problems.is_empty(), "{}", problems.join("; "));
        Ok(())
    });
    if let Some(number) = signal {
        return result.context(Interrupted(number));
    }
    result
}

/// Recompute success from process facts. A recomputed report digest cannot
/// turn an interruption, a leaked process or a different argv into success.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Aggregation {
    argv: Vec<String>,
    exit_code: i32,
    report_sha256: String,
    pid: u32,
    state: TerminalState,
    monotonic_ns: Interval,
    elapsed_seconds: f64,
}

/// The outer envelope is closed, while the job-specific report is reviewed
/// separately from its borrowed original. Neither payload needs to be cloned.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope<'a> {
    schema_version: u8,
    job: Job,
    #[serde(borrow)]
    command: Vec<&'a str>,
    arguments: Vec<String>,
    exit_code: i32,
    #[serde(rename = "error")]
    _successful: (),
    elapsed_ms: u64,
    #[serde(borrow)]
    verifier_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    report_sha256: Fingerprint<'a>,
    #[serde(rename = "identity")]
    _identity: IgnoredAny,
    #[serde(rename = "report")]
    _report: IgnoredAny,
    aggregation: Option<Aggregation>,
    process: Option<ProcessOutcome>,
}

impl Envelope<'_> {
    fn check_process(&self, raw: &Value, source: VerifierSource) -> AnyhowResult<()> {
        let job = self.job;
        ensure!(
            self.schema_version == 3 && self.elapsed_ms > 0,
            "Obsolete schema or missing {job:?} duration"
        );
        let duration = match job {
            Job::Packaging => {
                ensure!(
                    raw.get("process").is_none(),
                    "Packaging cannot borrow a child terminal"
                );
                let result = self
                    .aggregation
                    .as_ref()
                    .context("Missing platform aggregation")?;
                let duration = result.monotonic_ns.duration(result.elapsed_seconds)?;
                ensure!(
                    result.argv == self.arguments
                        && result.state == TerminalState::Passed
                        && result.pid > 0
                        && result.exit_code == 0
                        && result.report_sha256 == <&str>::from(self.report_sha256)
                        && duration.as_nanos().div_ceil(1_000_000) == u128::from(self.elapsed_ms),
                    "No successful platform aggregation"
                );
                duration
            }
            _ => {
                ensure!(
                    raw.get("aggregation").is_none(),
                    "Conflicting terminal owner for {job:?}"
                );
                let process = self.process.as_ref().context("Missing original process")?;
                if source == VerifierSource::Engineering {
                    let verifier = process.cwd.join(DISTRIBUTED_VERIFIER);
                    ensure!(
                        process
                            .argv
                            .first()
                            .is_some_and(|arg| verifier.as_os_str() == arg.as_str()),
                        "Unbound distributed verifier executable"
                    );
                }
                process.successful_command(job.invocation(), &self.arguments)?
            }
        };
        let elapsed = Duration::from_millis(self.elapsed_ms);
        ensure!(
            duration <= elapsed && elapsed <= job.budget(),
            "Worker duration does not fit the {job:?} terminal and budget"
        );
        Ok(())
    }
}

#[derive(Debug)]
struct Sealed<'a> {
    job: Job,
    selection: &'a Value,
    arguments: Vec<String>,
    report: &'a Value,
    report_sha256: Fingerprint<'a>,
    terminal_sha256: String,
}

impl Sealed<'_> {
    /// The browser consumes the installed collection's original compact JSON on the same runner.
    fn collection_parent(&self, collection: &Self) -> AnyhowResult<()> {
        let browser = self.report;
        let parent = collection.report;
        ensure!(
            self.job == Job::Browser
                && collection.job == Job::SystemCollection
                && Fingerprint::try_from(&browser["collection_sha256"])?
                    == collection.report_sha256
                && browser["cohort"] == parent["external"]["cohort"]
                && browser["native_manifest"] == parent["external"]["native_manifest"]
                && browser["references"] == parent["references"]
                && browser["build_id"] == parent["build_id"],
            "Browser and collection used different originals or native products"
        );
        Ok(())
    }
}

/// Inspect exactly the bytes selected by the terminal. This consumes no independent records.
fn sealed<'a>(row: &'a Value, current: &Value) -> AnyhowResult<Sealed<'a>> {
    let original = Envelope::deserialize(row).context("Malformed qualification terminal")?;
    let job = original.job;
    ensure!(
        accepted_args(job, &original.arguments),
        "Unbound job inputs: {job:?}"
    );
    original.check_process(
        row,
        VerifierSource::deserialize(&current["verifier_source"])?,
    )?;
    let report = row.get("report").context("Missing original report")?;
    ensure!(
        row.get("identity") == Some(current)
            && original.command == job.invocation()
            && original.exit_code == 0
            && original.verifier_sha256 == Fingerprint::try_from(&current["verifier_sha256"])?
            && <&str>::from(original.report_sha256) == fingerprint(report)?,
        "Incomplete, substituted or mismatched job {job:?}"
    );
    Ok(Sealed {
        job,
        selection: &row["identity"],
        arguments: original.arguments,
        report,
        report_sha256: original.report_sha256,
        terminal_sha256: fingerprint(row)?,
    })
}

/// An intact outer digest alone does not qualify the underlying producer.
fn received<'a>(root: &Path, current: &Value, row: &'a Value) -> AnyhowResult<Sealed<'a>> {
    let item = sealed(row, current)?;
    inspect(root, current, item.job, item.report, &item.arguments)?;
    Ok(item)
}

fn inventory<'a>(
    entries: impl IntoIterator<Item = AnyhowResult<Sealed<'a>>>,
) -> AnyhowResult<BTreeMap<Job, Sealed<'a>>> {
    let mut reports = BTreeMap::new();
    for entry in entries {
        let entry = entry?;
        let job = entry.job;
        ensure!(reports.insert(job, entry).is_none(), "Repeated job {job:?}");
    }
    for required in Job::value_variants() {
        ensure!(
            reports.contains_key(required),
            "Missing qualification job {required:?}"
        );
    }
    Ok(reports)
}

/// Actions restores one directory per original artifact. Never merge files before checking identity.
fn terminals(
    directory: &Path,
    current: &Value,
    seals: Option<&BTreeMap<Job, Original>>,
) -> AnyhowResult<Vec<Value>> {
    ensure!(
        directory.is_dir() && directory.canonicalize()? == directory,
        "Redirected qualification root"
    );
    let run = match VerifierSource::deserialize(&current["verifier_source"])? {
        VerifierSource::Engineering => Some(RunIdentity::hosted(current)?),
        VerifierSource::Local => None,
    };
    let hosted = run.is_some();
    ensure!(hosted == seals.is_some(), "Wrong qualification source");
    let prefix = run.map(RunIdentity::artifact_prefix).unwrap_or_default();
    let mut rows = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = if hosted {
            let path = entry.path();
            ensure!(
                entry.file_type()?.is_dir()
                    && path.canonicalize()? == path
                    && path.read_dir()?.count() == 1,
                "An uploaded qualification must contain one file"
            );
            let filename = entry
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("Invalid artifact name"))?;
            let job = filename
                .strip_prefix(&format!("{prefix}-"))
                .context("Different qualification attempt")?;
            Job::try_from(job)?;
            path.join(format!("{job}.json"))
        } else {
            entry.path()
        };
        ensure!(
            path.extension().is_some_and(|ext| ext == "json")
                && path.is_file()
                && !path.is_symlink()
                && path.metadata()?.len() <= receipts::SUMMARY_LIMIT,
            "Invalid qualification file"
        );
        let job = Job::try_from(
            path.file_stem()
                .and_then(|n| n.to_str())
                .context("No job file")?,
        )?;
        let row = if hosted {
            let expected = seals
                .and_then(|items| items.get(&job))
                .context("Missing independently sealed terminal")?
                .for_role(run.context("Missing workflow run")?, Producer::Job(job))?;
            read_sealed_summary(&path, expected)?
        } else {
            read_json(&path)?
        };
        ensure!(
            Job::deserialize(&row["job"])? == job,
            "Mislabeled qualification result"
        );
        rows.push(row);
    }
    Ok(rows)
}

pub(super) fn signoff(directory: PathBuf) -> AnyhowResult<()> {
    resume::formal()?;
    let root = workspace_root()?;
    let current = qualification_identity(&root, false)?;
    let (authority, prerequisites) = if VerifierSource::deserialize(&current["verifier_source"])?
        == VerifierSource::Engineering
    {
        let data =
            env::var("NG_GATEWAY_QUALIFICATION_NEEDS").context("Missing workflow prerequisites")?;
        let needs = evidence::decode(data.as_bytes())?;
        (
            Some(Outputs::review(&needs, &current)?),
            Some(fingerprint(&needs)?),
        )
    } else {
        (None, None)
    };
    let rows = terminals(
        &path::absolute(directory)?,
        &current,
        authority.as_ref().map(|outputs| &outputs.jobs),
    )?;
    let reports = inventory(rows.iter().map(|row| received(&root, &current, row)))?;
    let report = |job: Job| {
        reports
            .get(&job)
            .map(|row| row.report)
            .with_context(|| format!("Missing qualified job {job:?}"))
    };
    reports[&Job::Browser].collection_parent(&reports[&Job::SystemCollection])?;
    let ui = &report(Job::Engineering)?["release"]["ui_tree"];
    for job in Job::value_variants() {
        match job {
            Job::Browser
            | Job::SystemCollection
            | Job::SystemDelivery
            | Job::SystemLifecycle
            | Job::GatewayFoundation
            | Job::GatewayLifecycle
            | Job::GatewayCollection
            | Job::GatewayDelivery => {
                ensure!(
                    report(*job)?["ui_tree"] == *ui,
                    "{job:?} used a different UI artifact from Release"
                );
            }
            Job::Engineering | Job::Components | Job::Packaging | Job::Sdk => {}
        }
    }
    if let Some(approved) = &authority {
        upstream::check_platforms(&approved.packages, report(Job::Packaging)?)?;
        ensure!(
            *ui == approved.ui,
            "Different independently sealed engineering UI"
        );
        let check = root.join("target/verification-isolation/receipt.json");
        let isolation = approved
            .isolation
            .for_role(RunIdentity::hosted(&current)?, Producer::Isolation)?;
        let isolated = read_sealed_summary(&check, isolation)
            .context("Missing or altered isolation receipts")?;
        experiment::review(&root, &isolated, &current)?;
        ensure!(
            isolated["plain"]["core"]["ui_tree"] == approved.ui && digest(&check)? == isolation,
            "Unbound or replaced isolation UI or receipt"
        );
    }
    let ship = report(Job::Packaging)?["targets"]
        .as_object()
        .context("Missing packaged UI identities")?;
    ensure!(
        ship.values().all(|entry| entry["report"]["ui_tree"] == *ui),
        "Packages used a different UI tree"
    );
    ensure!(
        current == qualification_identity(&root, false)?,
        "Checkout changed during signoff"
    );
    let batch = batch::signoff(&current, &reports, prerequisites.as_deref())?;
    println!(
        "{} jobs verified on {} and UI {} (production {}, verification {}, batch {})",
        rows.len(),
        current["head"],
        current["gitlink"],
        batch.production,
        batch.verification,
        batch.identity
    );
    Ok(())
}

#[cfg(test)]
#[path = "../../../tests/unit/engineering_readback.rs"]
mod engineering;

#[cfg(test)]
#[path = "../../../tests/unit/gateway_delivery_inventory.rs"]
mod delivery_inventory;

#[cfg(test)]
mod tests {
    use super::{
        accepted_args, delivery_inventory, fingerprint,
        inputs::Artifact,
        inspect, inventory, sealed,
        upstream::{Original, Producer},
        Job, RunIdentity,
    };
    use crate::{
        verify::{
            execution::{CommandSpec, RunContext},
            gateway::{driver, windows::binding},
            qualification::Scope,
            receipts, Comparison,
        },
        workspace_root,
    };
    use anyhow::{Context, Result as AnyhowResult};
    use serde_json::{json, Value};
    use std::{collections::BTreeMap, fs, path::Path, time::Duration};

    const JOBS: [&str; 12] = [
        "engineering",
        "system-lifecycle",
        "system-collection",
        "browser",
        "system-delivery",
        "components",
        "gateway-foundation",
        "gateway-lifecycle",
        "gateway-collection",
        "gateway-delivery",
        "sdk",
        "packaging",
    ];

    #[test]
    fn download_folders_cannot_merge_attempts_or_overwrite_a_terminal() -> AnyhowResult<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let bundle = root.join("qualification-77-2-packaging");
        let current = json!({"run":"77","attempt":"2","verifier_source":"engineering"});
        fs::create_dir(&bundle)?;
        let record = bundle.join("packaging.json");
        fs::write(&record, r#"{"job":"packaging"}"#)?;
        let run = RunIdentity::hosted(&current)?;
        let digest = super::digest(&record)?;
        let exports = BTreeMap::from([("packaging-terminal", format!("77/2/packaging/{digest}"))]);
        let wire = BTreeMap::from([("packaging-terminal", exports["packaging-terminal"].as_str())]);
        let origin = Original::read(&wire, run, Producer::Job(Job::Packaging))?;
        let seals = BTreeMap::from([(Job::Packaging, origin)]);
        assert_eq!(super::terminals(&root, &current, Some(&seals))?.len(), 1);
        fs::write(bundle.join("other.json"), "{}")?;
        assert!(super::terminals(&root, &current, Some(&seals)).is_err());
        fs::remove_file(bundle.join("other.json"))?;
        fs::rename(&bundle, root.join("qualification-77-1-packaging"))?;
        assert!(super::terminals(&root, &current, Some(&seals)).is_err());
        Ok(())
    }

    #[test]
    fn a_previous_engineering_generation_cannot_supply_a_failed_worker() -> AnyhowResult<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let output = root.join("target/engineering");
        fs::create_dir_all(&output)?;
        let file = output.join("current-results.json");
        let previous =
            json!({"suite":"engineering","commands":[{"state":"PASSED","coverage":"complete"}]});
        receipts::terminal(&file, &previous)?;
        let select = || Artifact::select(&root, Job::Engineering, None);
        assert!(
            select()?.read().is_err(),
            "A stale result was selected without a new publication"
        );
        let replaced = select()?;
        receipts::terminal(&file, &previous)?;
        assert_eq!(replaced.read()?, previous);
        let new = select()?;
        let failed = json!({"schema_version":Scope::Engineering.version(),"suite":"engineering","source_sha256":"a".repeat(64),
            "commands":[{"coverage":"incomplete","state":"UNVERIFIED","exit_code":null,"detail":"diagnostic"}]});
        receipts::terminal(&file, &failed)?;
        let retained = new.read()?;
        assert_eq!(retained, failed);
        let owner = json!({"engineering":{"source_sha256":"a".repeat(64)}});
        assert!(Job::Engineering.owns_failure(&owner, &retained));
        assert!(!Job::Engineering.owns_failure(
            &json!({"engineering":{"source_sha256":"b".repeat(64)}}),
            &retained
        ));
        let scratch = tempfile::tempdir_in(&root)?;
        let mut worker =
            CommandSpec::new(&fs::canonicalize("/bin/sh")?, &root, Duration::from_secs(5))?;
        worker.command().args([
            "-c",
            "echo release-failed >&2; echo ::test-control:: >&2; exit 1",
        ]);
        let outcome = worker.run(
            &RunContext::install()?,
            &scratch.path().join("command"),
            &[],
        )?;
        let reason = Job::Engineering
            .diagnostic(&outcome)
            .context("Missing worker failure")?;
        scratch.close()?;
        assert!(
            reason.contains("release-failed")
                && reason.contains("Some(1)")
                && !reason.contains('\n')
        );
        assert!(!Job::Browser
            .diagnostic(&outcome)
            .context("No terminal")?
            .contains("release-failed"));
        Ok(())
    }

    #[test]
    fn a_distributed_manifest_requires_the_original_cargo_stream_and_independent_seal(
    ) -> AnyhowResult<()> {
        let temp = tempfile::tempdir()?;
        let file = temp.path().canonicalize()?.join("manifest.json");
        let expected = json!({"producer":"engineering","run":"18","attempt":"2"});
        let seal = super::verifier_manifest(&file, expected.clone(), Some("a".repeat(64)), None)?;
        assert_eq!(
            super::verifier_manifest(&file, expected.clone(), None, Some(seal.clone()))?,
            seal
        );
        let mut changed = expected.clone();
        changed["events_sha256"] = json!("b".repeat(64));
        fs::write(&file, serde_json::to_vec(&changed)?)?;
        assert!(super::verifier_manifest(&file, expected.clone(), None, Some(seal)).is_err());
        for (field, value) in [
            ("events_sha256", json!("")),
            ("attempt", json!("3")),
            ("producer", json!("packaging")),
        ] {
            let mut wrong = changed.clone();
            wrong[field] = value;
            fs::write(&file, serde_json::to_vec(&wrong)?)?;
            assert!(super::verifier_manifest(
                &file,
                expected.clone(),
                None,
                Some(fingerprint(&wrong)?)
            )
            .is_err());
        }
        Ok(())
    }

    #[test]
    fn a_matching_cohort_cannot_replace_the_browser_parent() -> AnyhowResult<()> {
        let identity = json!({"verifier_sha256":"b".repeat(64),"verifier_source":"engineering","run":"7","attempt":"3"});
        let command = |job: Job, report: Value| -> AnyhowResult<Value> {
            let mut row = json!({"job":job,"identity":identity,"command":job.invocation(),
                "verifier_sha256":identity["verifier_sha256"],"exit_code":0,"error":null,"arguments":[],
                "elapsed_ms":10,"report":report,"report_sha256":fingerprint(&report)?});
            bind_process(&mut row)?;
            Ok(row)
        };
        let mut parent = command(
            Job::SystemCollection,
            json!({"build_id":"abc","references":{},"external":{"cohort":[],"native_manifest":{}},"generation":1}),
        )?;
        let browser = command(
            Job::Browser,
            json!({"build_id":"abc","references":{},"cohort":[],"native_manifest":{},"collection_sha256":parent["report_sha256"]}),
        )?;
        let child = sealed(&browser, &identity)?;
        child.collection_parent(&sealed(&parent, &identity)?)?;
        parent["report"]["generation"] = json!(2);
        parent["report_sha256"] = json!(fingerprint(&parent["report"])?);
        assert!(child
            .collection_parent(&sealed(&parent, &identity)?)
            .is_err());
        Ok(())
    }

    /// The exact invocation must be available to replay, including all four archive identities.
    #[test]
    fn malformed_sdk_or_guest_arguments_are_rejected_before_any_worker_starts() {
        for fields in [
            &["--local-archive", "stage.tar"][..],
            &[
                "--local-archive",
                "stage.tar",
                "--local-archive",
                "other.tar",
            ],
            &["--local-archive", "--help"],
            &["--local-archive", "stage.tar", "--unknown", "arg"],
            &["--local-archive", "stage.tar", "--verify-only"],
        ] {
            let args = fields.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            assert!(!accepted_args(Job::Sdk, &args), "{args:?}");
        }
        for name in ["", "-m", "a b", "../guest", "host;next", &"x".repeat(64)] {
            assert!(
                !accepted_args(
                    Job::SystemLifecycle,
                    &["--systemd-machine".into(), name.into()]
                ),
                "{name:?}"
            );
        }
    }

    /// Supply a complete raw command terminal, independent of the business report.
    pub(super) fn bind_process(row: &mut Value) -> AnyhowResult<()> {
        row["schema_version"] = json!(3);
        if row["job"] == "packaging" {
            row["elapsed_ms"] = json!(1);
            row["arguments"] = json!(["--inputs", "package-inputs"]);
            row["aggregation"] = json!({"state":"PASSED","pid":42,"exit_code":0,
                "argv":row["arguments"],"report_sha256":row["report_sha256"],
                "monotonic_ns":{"start":1,"end":1000001},"elapsed_seconds":0.001});
            return Ok(());
        }
        if row["job"] == "sdk" {
            row["arguments"] = json!(sdk_arguments());
        }
        let mut argv = vec![json!("/worker/target/qualification-tool/ng-gateway-xtask")];
        for key in ["command", "arguments"] {
            argv.extend(
                row[key]
                    .as_array()
                    .ok_or_else(|| anyhow::anyhow!("Missing arguments"))?
                    .iter()
                    .cloned(),
            );
        }
        let stream = |name: &str| json!({"sha256":"f".repeat(64),"bytes":10,"path":format!("/worker/scratch/command.{name}")});
        row["process"] = json!({"state":"PASSED","argv":argv,"cwd":"/worker","exit_code":0,
            "term_sent":false,"kill_sent":false,"termination_signal":null,"external_signal":null,
            "environment_stop":null,"runner_error":null,"cleanup_error":null,
            "unretired_group_members_after_leader_exit":[],"log":stream("stdout"),"stderr":stream("stderr"),
            "at_utc":"2026-12-15T00:00:00Z","free_bytes_at_start":null,"minimum_free_bytes":null,
            "monotonic_ns":{"start":1,"end":1000001},"elapsed_seconds":0.001});
        Ok(())
    }

    #[test]
    fn job_owner_rejects_a_second_terminal_and_mismatched_observation_intervals() -> AnyhowResult<()>
    {
        let identity = json!({"verifier_sha256":"b".repeat(64),"verifier_source":"engineering","run":"7","attempt":"3"});
        let mut job = json!({"job":"engineering","identity":identity,"command":Job::Engineering.invocation(),
            "verifier_sha256":identity["verifier_sha256"],"exit_code":0,"error":null,"arguments":[],
            "elapsed_ms":10,"report":{},"report_sha256":fingerprint(&json!({}))?});
        bind_process(&mut job)?;
        super::sealed(&job, &identity)?;
        let mut accepted = Vec::new();
        for case in [
            "competing terminal",
            "top-level failure",
            "process error",
            "foreign executable",
            "different verifier directory",
            "absent error",
            "empty error",
            "null aggregation",
            "too long",
            "short outer",
            "same stream",
            "unknown process key",
        ] {
            let mut invalid = job.clone();
            match case {
                "competing terminal" => invalid["aggregation"] = json!({"state":"FAILED"}),
                "top-level failure" => invalid["state"] = json!("FAILED"),
                "process error" => invalid["process"]["error"] = json!("unobserved worker"),
                "foreign executable" => invalid["process"]["argv"][0] = json!("/worker/unrelated"),
                "different verifier directory" => {
                    invalid["process"]["argv"][0] = json!("/worker/debug/ng-gateway-xtask")
                }
                "absent error" => {
                    invalid.as_object_mut().context("terminal")?.remove("error");
                }
                "empty error" => invalid["error"] = json!(""),
                "null aggregation" => invalid["aggregation"] = Value::Null,
                "too long" => {
                    invalid["process"]["monotonic_ns"]["end"] = json!(19_000_000_000_001u64);
                    invalid["process"]["elapsed_seconds"] = json!(19_000.0);
                    invalid["elapsed_ms"] = json!(19_000_000);
                }
                "short outer" => {
                    invalid["process"]["monotonic_ns"]["end"] = json!(1_000_000_001u64);
                    invalid["process"]["elapsed_seconds"] = json!(1.0);
                }
                "same stream" => invalid["process"]["stderr"] = invalid["process"]["log"].clone(),
                "unknown process key" => invalid["process"]["failed"] = json!(true),
                _ => anyhow::bail!("Unknown terminal change"),
            }
            if super::sealed(&invalid, &identity).is_ok() {
                accepted.push(case);
            }
        }
        assert!(accepted.is_empty(), "unbound CI terminal: {accepted:?}");
        Ok(())
    }

    fn sdk_arguments() -> Vec<String> {
        let mut args = vec![
            "--commit".into(),
            "1".repeat(40),
            "--ui-commit".into(),
            "2".repeat(40),
            "--index".into(),
            format!("sha256:{}", "0".repeat(64)),
            "--amd64".into(),
            format!("sha256:{}", "1".repeat(64)),
            "--arm64".into(),
            format!("sha256:{}", "2".repeat(64)),
        ];
        for (id, name) in [
            "ng-gateway-error",
            "ng-gateway-models",
            "ng-gateway-plugin-wire",
            "ng-gateway-sdk",
        ]
        .iter()
        .enumerate()
        {
            args.extend(["--crate".into(), format!("{name}={id:064x}")]);
        }
        args.extend(
            [
                "--packages",
                "packages",
                "--modbus-peer",
                "modbus",
                "--output",
                "/stage with spaces",
                "--local-archive",
                "stage.tar",
            ]
            .map(str::to_owned),
        );
        args
    }

    #[test]
    fn sdk_requires_every_archive_a_staged_image_and_distinct_platforms() {
        let input = sdk_arguments();
        assert!(accepted_args(Job::Sdk, &input));
        for (id, other) in [(9, 7), (5, 7), (11, 13)] {
            let mut changed = input.clone();
            changed[id] = changed[other].clone();
            assert!(!accepted_args(Job::Sdk, &changed));
        }
        assert!(!accepted_args(Job::Sdk, &input[..input.len() - 2]));
        for field in [
            "--local-archive",
            "--commit",
            "--unknown",
            "--output",
            "--oras",
        ] {
            let mut changed = input.clone();
            changed.extend([field.into(), "other".into()]);
            assert!(!accepted_args(Job::Sdk, &changed));
        }
    }
    #[test]
    fn incomplete_attempt_or_other_version_cannot_qualify() -> AnyhowResult<()> {
        let identity = json!({"attempt":"1","run":"8","verifier_source":"engineering","head":"candidate","verifier_sha256":"c".repeat(64)});
        let report = json!({"fact":123});
        let hash = fingerprint(&report)?;
        let mut rows = Vec::new();
        for job in JOBS {
            rows.push(json!({"job":job,"exit_code":0,"error":null,"elapsed_ms":10,"identity":identity,
                "command":Job::try_from(job)?.invocation(),"arguments":[],"report":report,"report_sha256":hash,"verifier_sha256":"c".repeat(64)}));
        }
        for row in &mut rows {
            bind_process(row)?;
        }
        inventory(rows.iter().map(|row| sealed(row, &identity)))?;
        let previous: Vec<_> = rows
            .iter()
            .filter(|r| r["job"] != "packaging")
            .cloned()
            .collect();
        assert_eq!(previous.len(), 11);
        assert!(
            inventory(previous.iter().map(|row| sealed(row, &identity))).is_err(),
            "Eleven jobs cannot cover packaging"
        );
        assert!(inventory(rows[1..].iter().map(|row| sealed(row, &identity))).is_err());
        for (name, value) in [
            ("exit_code", json!(1)),
            ("exit_code", Value::Null),
            ("identity", json!({"attempt":"2"})),
            ("verifier_sha256", json!("f".repeat(64))),
            ("report", json!({})),
            ("job", rows[1]["job"].clone()),
            (
                "process",
                json!({"state":"PASSED","exit_code":0,"unretired_group_members_after_leader_exit":[],"external_signal":15}),
            ),
            (
                "process",
                json!({"state":"INTERRUPTED","exit_code":-9,"external_signal":15,"unretired_group_members_after_leader_exit":[]}),
            ),
            (
                "process",
                json!({"state":"PASSED","exit_code":0,"cleanup_error":"worker still alive","unretired_group_members_after_leader_exit":[17]}),
            ),
        ] {
            let mut invalid = rows.clone();
            invalid[0][name] = value;
            assert!(inventory(invalid.iter().map(|row| sealed(row, &identity))).is_err());
        }
        Ok(())
    }

    fn sample(metric: &str, size: usize, role: &str, start: u64) -> AnyhowResult<Value> {
        let raw = |value: u64| format!("{value:064x}");
        let resource = |at: u64| json!({"monotonic_ns":at.to_string(),"thermal_state":delivery_inventory::THERMAL,"rss_bytes":64,"threads":2,"open_file_descriptors":7});
        let resources = json!({"start":resource(start),"end":resource(start+20_000_000_000)});
        if metric == "ingress" {
            return Ok(
                json!({"state":"OBSERVED","process":resources,"ingress":{"accepted":200,"duration_ns":20_000_000_000u64,"p99_ns":100}}),
            );
        }
        let mut row = json!({"state":"PASSED","exit_code":0,"accepted_points":200,"window_ns":20_000_000_000u64,"resources":resources});
        if metric == "slow" || metric == "fanout" {
            row["destinations"] = json!([{"accepted":200},{"accepted":90}]);
            return Ok(row);
        }
        let source = raw(if role == "baseline" { 21 } else { 22 });
        let mut products = json!({"host":raw(1),"image":raw(2)});
        if metric == "websocket" {
            let clients=(0..size).map(|n|json!({"client":n,"generation":n+1,"accepted":100,"distinct_values":100,"disconnects":0,
                "encoded_body_bytes":500,"encoded_body_capacity":900,"ack_ns":{"p50_ns":1,"p95_ns":2,"p99_ns":2,"p100_ns":3},
                "final_sequence":135,"received_batches":135,"acked_batches":135,"measured_received":100,"measured_acks":100,
                "subscribed":true,"unsubscribed":true,"transport_retired":true,"close_code":1000})).collect::<Vec<_>>();
            row["clients"] = json!(clients);
            row["accepted_points"] = json!(if size == 0 { 200 } else { size * 100 });
            row["published_points"] = json!(200);
            row["ingress"] = json!({"accepted":200,"failed":0,"duration_ns":20_000_000_000u64});
        } else {
            products["kafka"] = json!(raw(3));
            row["compilation_source"] = json!(if role == "candidate" {
                "activation"
            } else {
                "encoder"
            });
            row["delivery_coverage"] =
                json!({"routes":{"a":{"final_points":size},"b":{"final_points":size}}});
        }
        row["source_sha256"] = json!(source);
        row["observations_sha256"] = json!({});
        let mut files = vec![
            "channel-1-peer.jsonl",
            "gateway.toml",
            "process-resources.json",
            "process-retirement.json",
            "report.json",
            "sqlite-readback.json",
            "resident-owners.json",
        ];
        if metric == "websocket" {
            files.extend([
                "ingress.tsv",
                "monitor-transport.tsv",
                "monitor-clients.json",
            ]);
        } else {
            files.extend([
                "mapping-codec.tsv",
                "mapping-allocations.tsv",
                "mapping-revisions.json",
                "mapping-drain.json",
                "mapping-fences.json",
                "broker-a.jsonl",
                "broker-b.jsonl",
            ]);
            if role == "candidate" {
                files.push("mapping-delivery.tsv");
            }
        }
        for (index, file) in files.iter().enumerate() {
            row["observations_sha256"][file] = json!(raw(start + index as u64));
        }
        row["window_proof"] = json!({"coordinate":size,"workload":metric,"role":role,"source_sha256":source,
            "products":products,"start_ns":start-1,"end_ns":start+20_000_000_001,"elapsed_seconds":20.000000002,
            "terminal_sha256":raw(start+100),"schedule_sha256":raw(102),"exit_code":0});
        row["window_sha256"] = json!(binding(&row["window_proof"], &row)?);
        Ok(row)
    }

    pub(super) fn delivery(root: &Path) -> AnyhowResult<Value> {
        let mut data = json!({});
        let mut clock = 1_000_000_000u64;
        for (workload, field, values) in [
            ("zero_rules", "points", &[1000, 10000, 100000][..]),
            ("mapped_json", "points", &[1, 100, 1000][..]),
            ("websocket", "subscribers", &[0, 1, 32, 128][..]),
            ("delivery", "destinations", &[1, 4, 16, 2][..]),
        ] {
            let mut rows = Vec::new();
            for &size in values {
                let metric = match workload {
                    "zero_rules" => "ingress",
                    "delivery" if size == 2 => "slow",
                    "delivery" => "fanout",
                    other => other,
                };
                let mut pairs = Vec::new();
                for i in 1..=5 {
                    let order = if i % 2 == 1 {
                        ["baseline", "candidate"]
                    } else {
                        ["candidate", "baseline"]
                    };
                    let mut results = json!({});
                    for role in order {
                        results[role] = sample(metric, size, role, clock)?;
                        clock += 30_000_000_000;
                    }
                    let mut pair = json!({"pair":i,"order":order});
                    pair[if metric == "ingress" {
                        "measured"
                    } else {
                        "results"
                    }] = results;
                    pairs.push(pair);
                }
                // This expectation is independent of the paired comparison implementation.
                for pair in &mut pairs {
                    pair[if metric == "ingress" {
                        "matching_thermal_observations"
                    } else {
                        "thermal_match"
                    }] = json!(true);
                }
                let mut row = if metric == "ingress" {
                    let center =
                        json!({"median_points_per_second":10.0,"median_ingress_p99_ns":100.0});
                    json!({"pairs":pairs,"complete":true,"thermally_matched_pairs":5,"observed_pairs":5,
                        "pair_medians":{"baseline":center,"candidate":center},
                        "comparison":{"throughput_ratio":1.0,"ingress_p99_ratio":1.0,"ingress_p99_delta_ns":0.0,"meets_minimum_throughput":true,"meets_ingress_p99_target":true},
                        "zero_rules":{"state":"pair_evidence_verified","throughput_ratio":1.0,
                            "ingress_p99":{"baseline_ns":100.0,"candidate_ns":100.0,"absolute_delta_ns":0.0,"ratio":1.0,
                            "optimization_target_percent":110,"target_status":"target_met","tracking_status":"not_required"}}})
                } else {
                    json!({"pairs":pairs,"complete":true,"thermally_matched_pairs":5,"throughput_ratio":1.0,"meets_minimum_throughput":true})
                };
                if metric == "slow" {
                    row["slow_throughput_ratio"] = json!(1.0);
                }
                row[field] = json!(size);
                if workload == "zero_rules" {
                    row["baseline_role"] = json!(if size == 100000 {
                        "baseline-repaired"
                    } else {
                        "baseline"
                    });
                    row["baseline_observed_source_sha256"] = json!(if size == 100000 {
                        "265f3cbe1fb37f0abfd5fde90c1e51fa13106e1661894ca9a2d2c224053daf74"
                    } else {
                        "e42848416ac95520b09db4c67a8bf3900eb5a9b7086ec5a0562fdb4ba877464d"
                    });
                }
                if field == "destinations" {
                    row["scope"] = json!(if size == 2 { "slow_sink" } else { "fan_out" });
                    row["slow_ack_delay_ms"] = json!(if size == 2 { 500 } else { 0 });
                }
                rows.push(row);
            }
            let mut group = json!({"complete":true,"suite":"foundation","source_sha256":format!("{:064x}",22),"baseline_source_sha256":format!("{:064x}",21)});
            if workload == "zero_rules" {
                group["schema_version"] = json!(3);
            }
            group["products"] = json!({});
            for role in ["baseline", "candidate"] {
                group["products"][role] =
                    rows[0]["pairs"][0]["results"][role]["window_proof"]["products"].clone();
            }
            group[if workload == "delivery" {
                "observations"
            } else {
                "scales"
            }] = json!(rows);
            data[workload] = group;
        }
        let mut report = json!({"coverage":"complete","remaining":[],"profile":"release","domain":"delivery","suite":"gateway",
            "workloads":["fan_out","mapped_json","slow_sink","websocket","zero_rules"],"host_measurements":data});
        delivery_inventory::bind(root, &mut report)?;
        Ok(report)
    }

    #[test]
    fn identical_metrics_require_independent_windows_and_retired_readers() -> AnyhowResult<()> {
        let root = workspace_root()?;
        let identity = delivery_inventory::identity();
        let source = delivery(&root)?;
        inspect(&root, &identity, Job::GatewayDelivery, &source, &[])?;
        let mut rows = Vec::new();
        for name in JOBS {
            rows.push(json!({"job":name,"command":Job::try_from(name)?.invocation(),"arguments":[],
                "elapsed_ms":1,"exit_code":0,"error":null,"identity":identity,"verifier_sha256":identity["verifier_sha256"],"report":null,"report_sha256":fingerprint(&Value::Null)?}));
        }
        for row in &mut rows {
            bind_process(row)?;
        }
        let accepted = rows
            .iter_mut()
            .find(|r| r["job"] == "gateway-delivery")
            .expect("delivery row");
        accepted["report"] = source.clone();
        accepted["report_sha256"] = json!(fingerprint(&source)?);
        super::received(&root, &identity, accepted)?;
        for problem in [
            "all copies",
            "one side",
            "swap roles",
            "missing",
            "empty clients",
            "duplicate client",
            "wrong generation",
            "ACK",
            "close",
            "inflation",
            "reorder",
            "cross scale",
            "reuse traces",
            "wrong zero",
        ] {
            let mut changed = source.clone();
            let samples = &mut changed["host_measurements"];
            let mapping = &mut samples["mapped_json"]["scales"];
            let mut pairs = mapping[0]["pairs"].take();
            match problem {
                "all copies" => {
                    for i in 1..5 {
                        pairs[i]["results"] = pairs[0]["results"].clone();
                    }
                }
                "one side" => {
                    pairs[1]["results"]["candidate"] = pairs[0]["results"]["candidate"].clone()
                }
                "swap roles" => {
                    pairs[0]["results"]["candidate"] = pairs[0]["results"]["baseline"].clone()
                }
                "missing" => {
                    pairs[1]["results"]["baseline"].take();
                }
                "reorder" => pairs[1]["order"] = pairs[0]["order"].clone(),
                "cross scale" => pairs[2]["results"] = mapping[1]["pairs"][2]["results"].clone(),
                "reuse traces" => {
                    let traces = pairs[0]["results"]["candidate"]["observations_sha256"].clone();
                    let candidate = &mut pairs[2]["results"]["candidate"];
                    candidate["observations_sha256"] = traces;
                    candidate["window_sha256"] =
                        json!(binding(&candidate["window_proof"], candidate)?);
                }
                _ => {}
            }
            mapping[0]["pairs"] = pairs;
            let websocket = &mut samples["websocket"]["scales"];
            let first = &mut websocket[1]["pairs"][0]["results"]["candidate"];
            match problem {
                "ACK" => first["clients"][0]["measured_acks"] = json!(99),
                "close" => first["clients"][0]["unsubscribed"] = json!(false),
                "wrong generation" => first["clients"][0]["generation"] = json!(2),
                "inflation" => first["accepted_points"] = json!(101),
                "wrong zero" => {
                    websocket[0]["pairs"][1]["results"]["baseline"]["accepted_points"] = json!(1)
                }
                "duplicate client" => {
                    websocket[2]["pairs"][1]["results"]["baseline"]["clients"][1]["client"] =
                        json!(0)
                }
                "empty clients" => {
                    for i in 0..5 {
                        for side in ["baseline", "candidate"] {
                            websocket[1]["pairs"][i]["results"][side]["clients"] = json!([]);
                        }
                    }
                }
                _ => {}
            }
            let job = rows
                .iter_mut()
                .find(|r| r["job"] == "gateway-delivery")
                .expect("delivery job");
            job["report_sha256"] = json!(fingerprint(&changed)?);
            job["report"] = changed;
            inventory(rows.iter().map(|row| sealed(row, &identity)))?;
            let report = &rows
                .iter()
                .find(|r| r["job"] == "gateway-delivery")
                .expect("delivery job")["report"];
            let item = rows
                .iter()
                .find(|row| row["job"] == "gateway-delivery")
                .expect("delivery row");
            let local = driver::inspect(&root, Comparison::Delivery, report).expect_err(problem);
            let signed = super::received(&root, &identity, item).expect_err(problem);
            let error =
                inspect(&root, &identity, Job::GatewayDelivery, report, &[]).expect_err(problem);
            assert_eq!(
                format!("{error:#}"),
                format!("{local:#}"),
                "Local and CI differ on {problem}"
            );
            assert_eq!(
                format!("{error:#}"),
                format!("{signed:#}"),
                "CI and signoff differ on {problem}"
            );
            let text = format!("{error:#}");
            assert!(
                text.contains("pair ")
                    && (text.contains("mapped_json points=")
                        || text.contains("websocket subscribers=")),
                "{problem}: {text}"
            );
        }
        Ok(())
    }
}
