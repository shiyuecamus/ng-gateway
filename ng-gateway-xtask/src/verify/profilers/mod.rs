//! Pin the four original libtest profilers, their process usage and the native allocation witness.
use super::{
    abi::digest,
    cargo, cases,
    evidence::{decode, valid_hash},
    execution::{self, storage::CargoRoots, CommandSpec, RunContext},
    gateway::preparation,
    native_build, native_cases,
    performance::{self, runner, Domain, Input, TRIALS},
    receipts,
    release::capture::{self as release_capture, build_command},
    terminal::{self, ExitPolicy, ProcessFacts, TerminalState},
};
use crate::{
    package::native::{ImageKind, Target},
    workspace_root,
};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env::{self, consts},
    fs::{self, File},
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Profiler {
    State,
    Northward,
    Codec,
    Ws,
}

const ALL: [Profiler; 4] = [
    Profiler::State,
    Profiler::Northward,
    Profiler::Codec,
    Profiler::Ws,
];

impl Domain {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Collection => "collection",
            Self::Delivery => "delivery",
        }
    }

    fn profiles(self) -> &'static [Profiler] {
        match self {
            Self::Collection => &[Profiler::State],
            Self::Delivery => &[Profiler::Northward, Profiler::Codec, Profiler::Ws],
        }
    }

    fn variable(self) -> &'static str {
        match self {
            Self::Collection => "NG_COLLECTION_PERF_RUN",
            Self::Delivery => "NG_DELIVERY_PERF_RUN",
        }
    }
}

impl Profiler {
    fn domain(self) -> Domain {
        match self {
            Self::State => Domain::Collection,
            Self::Northward | Self::Codec | Self::Ws => Domain::Delivery,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::State => "state",
            Self::Northward => "northward",
            Self::Codec => "codec",
            Self::Ws => "ws",
        }
    }

    fn package(self) -> &'static str {
        match self {
            Self::State | Self::Northward => "ng-gateway-core",
            Self::Codec => "ng-gateway-northward-codec",
            Self::Ws => "ng-gateway-web",
        }
    }

    fn source(self) -> &'static str {
        match self {
            Self::State => "ng-gateway-core/tests/unit/southward/state_and_dirty_profile.rs",
            Self::Northward => "ng-gateway-core/tests/unit/northward/delivery_profile.rs",
            Self::Codec => "ng-gateway-northward-codec/tests/unit/encoding_profile.rs",
            Self::Ws => "ng-gateway-web/tests/unit/api/boot/ws/monitor_profile.rs",
        }
    }

    fn case(self) -> &'static str {
        match self{
            Self::State=>"southward::state::performance_profile::collection_state_and_dirty_performance_matrix",
            Self::Northward=>"northward::performance_profile::delivery_northward_fanout_and_isolation_matrix",
            Self::Codec=>"payload::performance_profile::delivery_codec_and_d2_performance_matrix",
            Self::Ws=>"api::boot::ws::performance_profile::delivery_ws_subscriber_matrix",
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            Self::State => "COLLECTION_PERF_JSON:",
            Self::Northward => "DELIVERY_NORTHWARD_JSON:",
            Self::Codec => "DELIVERY_CODEC_JSON:",
            Self::Ws => "DELIVERY_WS_JSON:",
        }
    }

    fn coordinates(self) -> usize {
        match self {
            Self::State => 14,
            Self::Northward => 8,
            Self::Codec => 6,
            Self::Ws => 9,
        }
    }

    fn identity(self, root: &Path) -> AnyhowResult<Value> {
        let path = root.join(self.source());
        ensure!(
            path.canonicalize()? == path && path.is_file(),
            "Missing original profiler source"
        );
        Ok(
            json!({"case":self.case(),"package":self.package(),"source":self.source(),"sha256":digest(&path)?}),
        )
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Timer {
    Darwin,
    Linux,
}

impl Timer {
    fn current() -> AnyhowResult<Self> {
        match consts::OS {
            "macos" => Ok(Self::Darwin),
            "linux" => Ok(Self::Linux),
            _ => anyhow::bail!("Unsupported component process timer"),
        }
    }

    fn args(self) -> &'static [&'static str] {
        match self {
            Self::Darwin => &["-l"],
            Self::Linux => &["-f", "NG_PROFILE_USAGE %e %U %S %M"],
        }
    }
}

fn seconds(text: &str) -> AnyhowResult<f64> {
    let value = text.parse::<f64>()?;
    ensure!(
        value.is_finite() && value >= 0.0 && text.bytes().all(|b| b.is_ascii_digit() || b == b'.'),
        "Invalid elapsed or CPU time"
    );
    Ok(value)
}

fn measure_usage(timer: Timer, trial: usize, raw: &str) -> AnyhowResult<Value> {
    ensure!(
        (1..=TRIALS).contains(&trial) && raw.ends_with('\n') && raw.len() <= 4096,
        "Invalid timing record or trial"
    );
    let mut clock = None;
    let mut rss = None;
    for line in raw.lines() {
        let fields = line.split_ascii_whitespace().collect::<Vec<_>>();
        match (timer, fields.as_slice()) {
            (Timer::Darwin, [elapsed, "real", user, "user", system, "sys"]) => {
                ensure!(
                    clock
                        .replace([seconds(elapsed)?, seconds(user)?, seconds(system)?])
                        .is_none(),
                    "Duplicate elapsed time"
                );
            }
            (Timer::Darwin, [peak, "maximum", "resident", "set", "size"]) => {
                ensure!(
                    rss.replace(peak.parse::<u64>()?).is_none(),
                    "Duplicate Darwin RSS"
                );
            }
            (Timer::Darwin, [n, _, ..])
                if n.parse::<u64>().is_ok()
                    && !line.contains("maximum resident")
                    && !line.contains(" real ") => {}
            (Timer::Linux, ["NG_PROFILE_USAGE", elapsed, user, system, peak]) => {
                ensure!(
                    clock
                        .replace([seconds(elapsed)?, seconds(user)?, seconds(system)?])
                        .is_none(),
                    "Duplicate process measurement"
                );
                rss = Some(
                    peak.parse::<u64>()?
                        .checked_mul(1024)
                        .context("Peak resident size overflow")?,
                );
            }
            _ => anyhow::bail!("Unrecognized process measurement"),
        }
    }
    let [real, user, system] = clock.context("No timing observation")?;
    let bytes = rss.filter(|v| *v > 0).context("No peak resident bytes")?;
    Ok(
        json!({"run":trial,"real_s":real,"user_cpu_s":user,"sys_cpu_s":system,"peak_rss_bytes":bytes}),
    )
}

fn profile_rows(log: &str, owner: Profiler, trial: usize) -> AnyhowResult<Vec<Value>> {
    ensure!(
        (1..=TRIALS).contains(&trial) && cases::passed(log, owner.case()),
        "Profiler {} did not run exactly once",
        owner.case()
    );
    let label = format!("test {} ... ", owner.case());
    let mut observed = Vec::new();
    let mut keys = BTreeSet::new();
    let mut active = false;
    for original in log.lines() {
        let line = if let Some(tail) = original.strip_prefix(&label) {
            active = true;
            tail
        } else {
            original
        };
        if line == "ok" {
            active = false;
        }
        let Some(payload) = line.strip_prefix(owner.prefix()) else {
            ensure!(
                !ALL.iter().any(|profile| line.starts_with(profile.prefix())),
                "Profiler emitted a sibling observation"
            );
            continue;
        };
        let mut row: Value = decode(payload.as_bytes())?;
        let workload = row["workload"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("No component workload")?;
        let axes = if owner == Profiler::State {
            [
                row["devices"].as_u64(),
                row["points_per_device"].as_u64(),
                row["dirty_points"].as_u64(),
                row["payload_bytes"].as_u64(),
            ]
        } else {
            [None; 4]
        };
        ensure!(
            active
                && row["run"] == trial
                && row.get("_suite").is_none()
                && keys.insert((workload.to_owned(), axes))
                && observed.len() < owner.coordinates(),
            "Invalid or repeated component coordinate"
        );
        if owner.domain() == Domain::Delivery {
            row["_suite"] = json!(owner.name());
        }
        observed.push(row);
    }
    ensure!(
        observed.len() == owner.coordinates(),
        "Missing {} trial observations",
        owner.name()
    );
    Ok(observed)
}

struct Program {
    file: PathBuf,
    sha256: String,
}

impl Program {
    fn verify(&self) -> AnyhowResult<()> {
        ensure!(
            self.file.canonicalize()? == self.file
                && self.file.is_file()
                && digest(&self.file)? == self.sha256,
            "Profiling unit changed after Cargo selection"
        );
        Ok(())
    }

    fn name(&self) -> AnyhowResult<&str> {
        self.file
            .file_name()
            .and_then(|n| n.to_str())
            .context("No profiling executable")
    }
}

struct Build {
    cache: PathBuf,
    sdk: String,
    programs: BTreeMap<&'static str, Program>,
    metadata: String,
    events: String,
    terminal: Value,
}

fn packages() -> Vec<&'static str> {
    let mut result = Vec::new();
    for profile in ALL {
        if !result.contains(&profile.package()) {
            result.push(profile.package());
        }
    }
    result
}

fn build_args(jobs: &str) -> Vec<&str> {
    let mut args = vec![
        "test",
        "--locked",
        "--offline",
        "--profile",
        "measurement",
        "-j",
        jobs,
    ];
    for package in packages() {
        args.extend(["-p", package]);
    }
    args.extend([
        "--lib",
        "--no-run",
        "--message-format=json-render-diagnostics",
    ]);
    args
}

impl Build {
    fn compile(root: &Path, cache: &Path, work: &Path, run: &RunContext) -> AnyhowResult<Self> {
        ensure!(
            env::var_os("CARGO_ENCODED_RUSTFLAGS").is_none() && env::var_os("RUSTFLAGS").is_none(),
            "Unexpected flags for measurement profilers"
        );
        let outputs = work.join("products");
        fs::create_dir(&outputs)?;
        let roots = CargoRoots::select(outputs, cache.into())?;
        let mut metadata = CommandSpec::cargo(root, Duration::from_secs(90))?;
        roots.configure(&mut metadata);
        metadata
            .command()
            .args([
                "metadata",
                "--locked",
                "--offline",
                "--no-deps",
                "--format-version",
                "1",
            ])
            .env("RUSTFLAGS", "--cfg ng_measurement");
        let selected = metadata.run(run, &work.join("metadata"), &[])?;
        selected.require_success()?;
        let meta = selected.log.context("Missing profiler metadata")?;
        let mut build = build_command(root, Duration::from_secs(1800))?;
        roots.configure(&mut build);
        let jobs = execution::build_jobs();
        build
            .command()
            .args(build_args(jobs))
            .env("RUSTFLAGS", "--cfg ng_measurement");
        let outcome = build.run(run, &work.join("profiles"), &[])?;
        let record = release_capture::terminal_record(&outcome, &roots)?;
        receipts::terminal(&work.join("compiler.json"), &record)?;
        outcome.require_success()?;
        let events = outcome.log.context("Missing profiler Cargo events")?;
        let items = cargo::events(&events.path)?;
        let sdk = native_build::measurement_identity(root, &items)?;
        let programs = Self::select(root, cache, &meta.path, &items)?;
        ensure!(
            digest(&events.path)? == events.sha256 && digest(&meta.path)? == meta.sha256,
            "Selected profiler metadata or build transcript changed"
        );
        Ok(Self {
            programs,
            cache: cache.into(),
            sdk,
            metadata: meta.sha256,
            events: events.sha256,
            terminal: json!({"jobs":jobs,"argv":record["argv"],"process":outcome.facts,"rustflags":"--cfg ng_measurement",
                "sha256":digest(&work.join("compiler.json"))?}),
        })
    }

    fn select(
        root: &Path,
        cache: &Path,
        metadata: &Path,
        events: &[Value],
    ) -> AnyhowResult<BTreeMap<&'static str, Program>> {
        let units = cargo::targets(
            root,
            metadata,
            packages()
                .iter()
                .map(|p| (p.to_string(), "lib".to_owned()))
                .collect(),
        )?;
        let deps = cache.join("measurement/deps");
        let mut units = cargo::artifacts(events, &units, &deps, false)?;
        let mut programs = BTreeMap::new();
        for name in packages() {
            let file = units
                .remove(&(name.to_owned(), "lib".to_owned()))
                .context("Missing measured libtest program")?;
            let selected = events
                .iter()
                .filter(|e| {
                    e["reason"] == "compiler-artifact" && e["executable"].as_str() == file.to_str()
                })
                .collect::<Vec<_>>();
            let [event] = selected.as_slice() else {
                anyhow::bail!("Ambiguous measurement artifact")
            };
            ensure!(
                event["filenames"] == json!([file])
                    && event["features"] == json!([])
                    && event["profile"]["overflow_checks"] == false
                    && event["profile"]["debuginfo"] == 0,
                "Unregistered feature, optimization or artifact selection for {name}"
            );
            Target::host()?.verify(&mut File::open(&file)?, ImageKind::Program)?;
            let sha256 = digest(&file)?;
            programs.insert(name, Program { file, sha256 });
        }
        ensure!(units.is_empty(), "Unrelated Cargo profile selection");
        Ok(programs)
    }

    fn program(&self, key: Profiler) -> AnyhowResult<&Program> {
        let program = self
            .programs
            .get(key.package())
            .context("Unbound measurement target")?;
        program.verify()?;
        Ok(program)
    }
}

fn hash(value: &impl Serialize) -> AnyhowResult<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(value)?)))
}

struct Trial {
    rows: Vec<Value>,
    usage: Value,
    receipt: Value,
}

fn trial(
    root: &Path,
    work: &Path,
    profiler: Profiler,
    program: &Program,
    number: usize,
    run: &RunContext,
) -> AnyhowResult<Trial> {
    let timer = Timer::current()?;
    let name = format!("{}-run-{number}", profiler.name());
    let usage = work.join(&name).with_extension("usage");
    ensure!(
        !usage.try_exists()? && !usage.is_symlink(),
        "Existing usage output"
    );
    let mut command = CommandSpec::new(Path::new("/usr/bin/time"), root, Duration::from_secs(300))?;
    command
        .command()
        .args(timer.args())
        .arg("-o")
        .arg(&usage)
        .arg(&program.file)
        .args([
            "--exact",
            profiler.case(),
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("LC_ALL", "C")
        .env(profiler.domain().variable(), number.to_string());
    program.verify()?;
    let process = command.run(run, &work.join(&name), &[])?;
    let path = work.join(&name).with_extension("json");
    receipts::terminal(&path, &json!(process))?;
    process.require_success()?;
    program.verify()?;
    ensure!(
        usage.canonicalize()? == usage && usage.metadata()?.len() <= 4096,
        "Unbound usage file"
    );
    let raw = fs::read_to_string(&usage)?;
    let usage = measure_usage(timer, number, &raw)?;
    let stream = process.log.context("Missing profiling stdout")?;
    let rows = profile_rows(&terminal::log(&stream.path)?, profiler, number)?;
    ensure!(
        digest(&stream.path)? == stream.sha256,
        "Replaced profiler log"
    );
    let receipt = json!({"profiler":profiler,"run":number,"timer":timer,"time_output":raw,
        "case":profiler.case(),"executable_sha256":program.sha256,"rows_sha256":hash(&rows)?,
        "stdout_sha256":stream.sha256,"terminal_sha256":digest(&path)?,"process":process.facts});
    Ok(Trial {
        rows,
        usage,
        receipt,
    })
}

fn capture(
    root: &Path,
    work: &Path,
    build: &Build,
    domain: Domain,
    run: &RunContext,
) -> AnyhowResult<Value> {
    let mut profiles = json!({});
    let mut trials = Input {
        domain,
        rows: Vec::new(),
        processes: BTreeMap::new(),
    };
    let mut records = Vec::new();
    let mut witness = None;
    for &owner in domain.profiles() {
        let program = build.program(owner)?;
        if owner == Profiler::State {
            witness = Some(preparation::allocator_witness(
                root,
                work,
                &program.file,
                &build.cache,
                &build.sdk,
                run,
            )?);
        }
        let mut processes = Vec::new();
        for number in 1..=TRIALS {
            let observed = trial(root, work, owner, program, number, run)
                .with_context(|| format!("{} profiler, trial {number}", owner.name()))?;
            trials.rows.extend(observed.rows);
            processes.push(observed.usage);
            records.push(observed.receipt);
        }
        program.verify()?;
        profiles[owner.name()] = json!({"unit":owner.identity(root)?,"executable":program.name()?,"sha256":program.sha256});
        trials.processes.insert(owner.name().to_owned(), processes);
    }
    let result = performance::summarize(&trials)?;
    let mut record = json!({"schema_version":2,"suite":"components","domain":domain,"profile":"measurement",
        "runs_per_coordinate":TRIALS,"cargo_events_sha256":build.events,"metadata_sha256":build.metadata,
        "sdk_build_id":build.sdk,"compiler":build.terminal,"profilers":profiles,"executions":records,
        "measurements":result["summary"],"process_cpu_and_rss":result["usage"],
        "remaining":result["failures"],"trials":trials});
    if let Some(witness) = witness {
        record["allocator_witness"] = witness;
    }
    ensure!(
        result["failures"] == json!([]),
        "{} profiler failures: {}",
        domain.name(),
        result["failures"]
    );
    record["state"] = json!("PASSED");
    record["coverage"] = json!("complete");
    Ok(record)
}

fn successful(row: &Value) -> AnyhowResult<()> {
    ensure!(
        ProcessFacts::deserialize(row)?.verdict(ExitPolicy::Command)? == TerminalState::Passed,
        "Profiler did not terminate normally"
    );
    Ok(())
}

fn program(record: &Value, owner: Profiler, root: &Path) -> AnyhowResult<()> {
    let program = &record["profilers"][owner.name()];
    let name = program["executable"]
        .as_str()
        .context("No profiler file name")?;
    let stem = owner.package().replace('-', "_") + "-";
    ensure!(
        name.strip_prefix(&stem)
            .is_some_and(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            && program["unit"] == owner.identity(root)?
            && valid_hash(&program["sha256"]),
        "Wrong profiling program"
    );
    Ok(())
}

fn check_allocator(data: &Value) -> AnyhowResult<()> {
    let proof = &data["allocator_witness"];
    let build = &proof["build"];
    let counts = proof["callbacks"]
        .as_u64()
        .zip(proof["allocations"].as_u64())
        .zip(proof["allocated_bytes"].as_u64());
    ensure!(
        proof["case"] == native_cases::COLLECTOR
            && valid_hash(&proof["sdk_build_id"])
            && proof["sdk_build_id"] == data["sdk_build_id"]
            && ["image_sha256", "output_sha256", "trace_sha256"]
                .iter()
                .all(|&k| valid_hash(&proof[k]))
            && counts.is_some_and(|((n, charges), bytes)| n > 0
                && n <= preparation::MAX as u64
                && charges >= n
                && bytes >= charges)
            && build["role"] == "candidate"
            && build["products"]["image"] == proof["image_sha256"]
            && valid_hash(&build["products"]["host"])
            && build["products"]["host"] != proof["image_sha256"]
            && ["events_sha256", "terminal_sha256", "metadata_sha256"]
                .iter()
                .all(|&k| valid_hash(&build[k])),
        "Invalid instrumented Modbus allocator witness"
    );
    successful(&proof["process"])
}

/// Each execution must have its own terminal and original child output. Workload rows
/// are grouped by the registered source and run, never by their reported totals.
fn inspect_domain(
    root: &Path,
    record: &Value,
    domain: Domain,
    seen: &mut BTreeSet<String>,
) -> AnyhowResult<()> {
    let compile = &record["compiler"];
    let jobs = compile["jobs"]
        .as_str()
        .filter(|j| matches!(*j, "1" | "2"))
        .context("Invalid profiler build parallelism")?;
    ensure!(
        record["state"] == "PASSED"
            && record["coverage"] == "complete"
            && record["remaining"] == json!([])
            && record["schema_version"] == 2
            && record["suite"] == "components"
            && record["domain"] == domain.name()
            && record["profile"] == "measurement"
            && record["runs_per_coordinate"] == TRIALS
            && valid_hash(&record["cargo_events_sha256"])
            && valid_hash(&record["metadata_sha256"])
            && compile["argv"] == json!([&["cargo"][..], build_args(jobs).as_slice()].concat())
            && compile["rustflags"] == "--cfg ng_measurement"
            && valid_hash(&compile["sha256"]),
        "Missing or substituted component build"
    );
    successful(&compile["process"])?;
    if domain == Domain::Collection {
        check_allocator(record)?;
    } else {
        ensure!(
            record.get("allocator_witness").is_none(),
            "Foreign allocation witness"
        );
    }
    let roles = domain.profiles();
    let entries = record["executions"]
        .as_array()
        .context("Missing original profiling processes")?;
    let input = Input::deserialize(&record["trials"])?;
    ensure!(
        record["profilers"]
            .as_object()
            .is_some_and(|p| p.len() == roles.len())
            && entries.len() == TRIALS * roles.len()
            && input.domain == domain,
        "Wrong profiler roster"
    );
    let mut pending = entries.iter();
    let mut remaining = input.rows.as_slice();
    let target = record["toolchain"]
        .as_str()
        .and_then(|s| s.lines().find_map(|line| line.strip_prefix("host: ")))
        .context("No profiler target")?;
    let expected_timer = if target.ends_with("-apple-darwin") {
        Timer::Darwin
    } else if target.ends_with("-unknown-linux-gnu") {
        Timer::Linux
    } else {
        anyhow::bail!("Unregistered profiler target")
    };
    for &owner in roles {
        program(record, owner, root)?;
        let usage = input
            .processes
            .get(owner.name())
            .context("Missing profiling usage")?;
        ensure!(
            usage.len() == TRIALS,
            "Incomplete measurement process trials"
        );
        for (i, process) in usage.iter().enumerate() {
            let n = i + 1;
            let proof = pending.next().context("Missing profiling process")?;
            let (rows, rest) = remaining
                .split_at_checked(owner.coordinates())
                .context("Incomplete component messages")?;
            remaining = rest;
            let timer = Timer::deserialize(&proof["timer"])?;
            let raw = proof["time_output"]
                .as_str()
                .context("No raw process measurement")?;
            ensure!(
                timer == expected_timer
                    && proof["profiler"] == owner.name()
                    && proof["run"] == n
                    && proof["case"] == owner.case()
                    && proof["executable_sha256"] == record["profilers"][owner.name()]["sha256"]
                    && measure_usage(timer, n, raw)? == *process
                    && proof["rows_sha256"] == hash(&rows)?
                    && rows.iter().all(|r| r["run"] == n
                        && match domain {
                            Domain::Collection => r.get("_suite").is_none(),
                            Domain::Delivery => r["_suite"] == owner.name(),
                        }),
                "Substituted profiler case, timing or sample coordinate"
            );
            for key in ["terminal_sha256", "stdout_sha256"] {
                ensure!(
                    valid_hash(&proof[key])
                        && seen.insert(
                            proof[key]
                                .as_str()
                                .context("Missing execution digest")?
                                .to_owned()
                        ),
                    "Repeated or unbound profiler execution"
                );
            }
            successful(&proof["process"])?;
        }
    }
    ensure!(
        remaining.is_empty() && pending.next().is_none(),
        "Additional component evidence"
    );
    let result = performance::summarize(&input)?;
    ensure!(
        result["failures"] == json!([])
            && record["measurements"] == result["summary"]
            && record["process_cpu_and_rss"] == result["usage"],
        "Recomputed component metrics differ"
    );
    Ok(())
}

pub(super) fn inspect(root: &Path, data: &Value) -> AnyhowResult<()> {
    ensure!(
        data.as_object().is_some_and(|v| v.len() == 2),
        "Changed component report set"
    );
    let mut unique = BTreeSet::new();
    for domain in [Domain::Collection, Domain::Delivery] {
        inspect_domain(root, &data[domain.name()], domain, &mut unique)?;
    }
    let collection = &data["collection"];
    let delivery = &data["delivery"];
    ensure!(
        [
            "compiler",
            "sdk_build_id",
            "cargo_events_sha256",
            "metadata_sha256",
            "verifier_sha256",
            "checkout",
            "toolchain",
            "cargo_lock_sha256"
        ]
        .iter()
        .all(|&k| collection[k] == delivery[k])
            && ["executable", "sha256"]
                .iter()
                .all(|&k| collection["profilers"]["state"][k]
                    == delivery["profilers"]["northward"][k]),
        "Component trials did not use the same Core program and compilation"
    );
    Ok(())
}

pub(super) fn run() -> AnyhowResult<()> {
    let root = workspace_root()?.canonicalize()?;
    let paths = [Domain::Collection, Domain::Delivery].map(|domain| {
        let path = runner::output(&root, domain.name(), "components")?;
        Ok::<_, AnyhowError>((domain, path))
    });
    let paths = paths.into_iter().collect::<AnyhowResult<Vec<_>>>()?;
    let result = runner::capture(|job| {
        let work = job.scratch.capture("components")?;
        let build = Build::compile(job.root, &job.root.join("target"), &work, job.run)?;
        let mut result = json!({});
        for (domain, _) in &paths {
            let mut record = capture(job.root, &work, &build, *domain, job.run)?;
            job.identify(&mut record)?;
            result[domain.name()] = record;
        }
        inspect(job.root, &result)?;
        Ok(result)
    });
    let data = match result {
        Ok(data) => data,
        Err(error) => {
            let mut failed = Vec::new();
            for (domain, path) in &paths {
                if let Err(secondary) = runner::failure(path, domain.name(), "components", &error) {
                    failed.push(format!("{secondary:#}"));
                }
            }
            return if failed.is_empty() {
                Err(error)
            } else {
                Err(error).context(failed.join(", "))
            };
        }
    };
    for (domain, path) in paths {
        runner::publish(&path, &data[domain.name()])?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../../tests/unit/profiler_provenance.rs"]
mod tests;
