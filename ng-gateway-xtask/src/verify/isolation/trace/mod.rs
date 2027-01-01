//! Decode raw strace process trees before discarding the private per-PID logs.
use super::{experiment::Environment, hash, source};
use crate::{
    build_artifacts,
    verify::{
        abi::digest,
        execution::{CommandSpec, RunContext},
        schema_probe::{SchemaProbe, SAMPLES},
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    str,
    time::Duration,
};

const LINE: u64 = 4 * 1024 * 1024;
const HOST: &str = "/work/target/debug/ng-gateway-bin";
const RETIRED_PROGRAM: &str = "xmllint";

/// Keep only the arguments of the fixed, isolated worker probes. XML stays on stdin.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkerTrace {
    host_sha256: String,
    arguments: Vec<[String; 7]>,
}

impl WorkerTrace {
    fn arguments(line: &str) -> AnyhowResult<[String; 7]> {
        let (_, tail) = line.split_once("\", [").context("Missing worker argv")?;
        let (argv, _) = tail.split_once("], ").context("Truncated worker argv")?;
        serde_json::from_str(&format!("[{argv}]")).context("Invalid worker argument vector")
    }

    pub(super) fn verify(&self, host: &str) -> AnyhowResult<()> {
        ensure!(
            build_artifacts::is_sha256(host) && self.host_sha256 == host,
            "The traced schema worker was not the selected host"
        );
        let mut expected = Vec::new();
        for sample in SAMPLES {
            for bytes in [sample.valid, sample.invalid] {
                expected.push([
                    HOST.into(),
                    "--iec-xsd-v1".into(),
                    sample.profile.into(),
                    bytes.len().to_string(),
                    "16777216".into(),
                    "134217728".into(),
                    "16384".into(),
                ]);
            }
        }
        expected.sort_unstable();
        ensure!(
            self.arguments == expected,
            "Changed, missing or repeated schema worker invocation"
        );
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct History {
    pub(super) traces: usize,
    pub(super) processes: usize,
    pub(super) attempts: u64,
    pub(super) completed: u64,
    pub(super) interpreter_attempts: u64,
    pub(super) interpreter_execs: u64,
    pub(super) inspected: u64,
    pub(super) programs: BTreeMap<String, u64>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) iec_worker: Option<WorkerTrace>,
    pub(super) original_sha256: String,
    pub(super) links_sha256: String,
    pub(super) images_sha256: String,
}

const MAX_TRACES: usize = 250_000;

/// Only the explicit availability check may attempt the interpreter.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Scope {
    Core,
    Probe(Environment),
}

impl History {
    pub(super) fn verify(&self, scope: Scope) -> AnyhowResult<()> {
        ensure!(
            self.traces <= MAX_TRACES
                && self.traces >= self.processes
                && self.processes > 0
                && self.processes as u64 <= self.attempts
                && self.attempts >= self.completed
                && self.completed > 0
                && self.inspected <= self.completed
                && self
                    .programs
                    .values()
                    .try_fold(0u64, |sum, n| sum.checked_add(*n))
                    == Some(self.completed)
                && self.interpreter_attempts >= self.interpreter_execs
                && self.interpreter_attempts - self.interpreter_execs
                    <= self.attempts - self.completed
                && [
                    &self.original_sha256,
                    &self.links_sha256,
                    &self.images_sha256
                ]
                .into_iter()
                .all(|s| build_artifacts::is_sha256(s)),
            "Inconsistent process, trace or executable counts"
        );
        if let Some(trace) = &self.iec_worker {
            ensure!(
                scope == Scope::Core
                    && self
                        .programs
                        .get("ng-gateway-bin")
                        .is_some_and(|n| *n >= SchemaProbe::EXECUTIONS),
                "Missing isolated gateway executions"
            );
            trace.verify(&trace.host_sha256)?;
        }
        let mut executions = 0;
        for (name, count) in &self.programs {
            let path = Path::new(name);
            ensure!(
                *count > 0
                    && path.file_name().and_then(|s| s.to_str()) == Some(name.as_str())
                    && !name.eq_ignore_ascii_case(RETIRED_PROGRAM)
                    && !name.chars().any(char::is_whitespace),
                "Invalid process name or count"
            );
            if interpreter(path) {
                executions += count;
            }
        }
        ensure!(
            executions == self.interpreter_execs,
            "Interpreter executions contradict the observed programs"
        );
        match scope {
            Scope::Core => ensure!(
                self.interpreter_attempts == 0 && self.inspected > 0,
                "Undeclared interpreter attempt or missing image inspection"
            ),
            Scope::Probe(mode) => {
                let expected = u64::from(mode == Environment::Control);
                ensure!(
                    self.processes == 1
                        && self.inspected == 0
                        && self.programs.get("env") == Some(&1)
                        && self.interpreter_attempts > 0
                        && self.attempts - 1 == self.interpreter_attempts
                        && self.completed == 1 + expected
                        && self.interpreter_execs == expected
                        && self.programs.get("python3").copied().unwrap_or(0) == expected,
                    "Different interpreter availability probe"
                );
            }
        }
        Ok(())
    }
}

/// A failed clone attempt does not create a traceable process.
pub(super) fn child(line: &str) -> Option<u32> {
    if ["clone(", "clone3(", "fork(", "vfork("]
        .iter()
        .any(|s| line.starts_with(s))
    {
        line.rsplit_once(" = ")
            .and_then(|(_, n)| n.parse::<u32>().ok())
            .filter(|&n| n > 0)
    } else {
        None
    }
}

fn interpreter(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|p| p.to_str()) else {
        return true;
    };
    let name = name.to_ascii_lowercase();
    name.starts_with("python")
        || name.starts_with("pypy")
        || matches!(name.as_str(), "py" | "jython" | "ipython" | "pip" | "pip3")
        || source::script_name(path)
}

/// A failed exec is a real probe. A malformed or abbreviated call is not an observation.
pub(super) fn invocation(line: &str) -> AnyhowResult<Option<(&str, bool)>> {
    let body = if let Some(args) = line.strip_prefix("execve(") {
        args
    } else if let Some(args) = line.strip_prefix("execveat(") {
        args.split_once(", ")
            .context("Missing execveat directory descriptor")?
            .1
    } else {
        return Ok(None);
    };
    let (entry, tail) = body
        .strip_prefix('"')
        .and_then(|s| s.split_once("\", "))
        .context("Missing full executable path")?;
    ensure!(
        !entry.is_empty()
            && !entry.contains(['\\', '"'])
            && !entry.chars().any(char::is_whitespace)
            && !tail.contains("\"...")
            && !tail.contains(", ...]")
            && !tail.contains("<unfinished ...>"),
        "Truncated or ambiguous execve event"
    );
    ensure!(
        !Path::new(entry)
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(RETIRED_PROGRAM)),
        "A retired XML executable was attempted: {entry}"
    );
    let (_, status) = tail.rsplit_once(" = ").context("Missing exec result")?;
    ensure!(
        status == "0" || status.starts_with("-1 "),
        "Incomplete exec result"
    );
    Ok(Some((entry, status == "0")))
}

/// System build tools can have unrelated native dependencies. The two project
/// executables must have no direct dynamic dependency on the retired backend.
fn project_links(path: &Path, info: &str) -> AnyhowResult<()> {
    if matches!(
        path.file_name().and_then(|name| name.to_str()),
        Some("ng-gateway-bin" | "ng-gateway-xtask")
    ) {
        ensure!(
            !info
                .lines()
                .any(|line| line.contains("(NEEDED)")
                    && line.to_ascii_lowercase().contains("libxml2")),
            "A project executable links the retired XML library: {}",
            path.display()
        );
    }
    Ok(())
}

fn image(path: &Path, run: &RunContext, work: &Path, ordinal: usize) -> AnyhowResult<String> {
    let actual = path.canonicalize()?;
    ensure!(
        !interpreter(&actual)
            && actual.is_file()
            && !actual
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(RETIRED_PROGRAM)),
        "Interpreter alias selected by {}",
        path.display()
    );
    let mut prefix = Vec::new();
    File::open(&actual)?.take(512).read_to_end(&mut prefix)?;
    if prefix.starts_with(b"\x7fELF") {
        let mut inspect = CommandSpec::tool("readelf", work, Duration::from_secs(20))?;
        inspect.command().args(["-d", "--wide"]).arg(&actual);
        let output = inspect.run(run, &work.join(format!("deps-{ordinal}")), &[])?;
        output.require_success()?;
        let info = fs::read_to_string(output.log.context("No loader evidence")?.path)?;
        ensure!(
            !info.to_lowercase().contains("libpython"),
            "Native executable linked a Python runtime"
        );
        project_links(path, &info)?;
        Ok(hash(info))
    } else {
        ensure!(
            prefix.starts_with(b"#!") && !source::shebang(&prefix),
            "Unknown or interpreter executable: {}",
            path.display()
        );
        Ok(hash(prefix))
    }
}

pub(super) fn read(dir: &Path, scope: Scope, run: &RunContext) -> AnyhowResult<History> {
    let probe = matches!(scope, Scope::Probe(_));
    let mut files = BTreeMap::new();
    let mut parents = BTreeMap::new();
    let mut programs = BTreeMap::<String, u64>::new();
    let mut worker_calls = Vec::new();
    let mut attempted = 0u64;
    let mut completed = 0u64;
    let mut interpreter_attempts = 0;
    let mut interpreter_execs = 0;
    let mut images = BTreeMap::new();
    let mut traced = BTreeSet::new();
    let temp = tempfile::tempdir()?;
    let work = temp.path().canonicalize()?;
    for entry in fs::read_dir(dir)? {
        run.check_active()?;
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_str().context("Bad trace name")?;
        if probe && matches!(name, "status" | "version") {
            continue;
        }
        let pid = name
            .strip_prefix("exec.")
            .context("Unknown trace member")?
            .parse::<u32>()?;
        let path = entry.path();
        ensure!(
            pid > 0
                && entry.file_type()?.is_file()
                && path.canonicalize()? == path
                && files.len() < MAX_TRACES,
            "Unbound or excessive process traces"
        );
        let mut reader = BufReader::new(File::open(&path)?);
        let mut bytes = Vec::new();
        let mut sha = Sha256::new();
        let mut terminal = false;
        loop {
            bytes.clear();
            if (&mut reader).take(LINE + 1).read_until(b'\n', &mut bytes)? == 0 {
                break;
            }
            ensure!(
                bytes.len() as u64 <= LINE && bytes.ends_with(b"\n"),
                "Oversized or incomplete process observation"
            );
            sha.update(&bytes);
            let line = str::from_utf8(&bytes)?.trim_end();
            terminal = line.starts_with("+++ exited with ")
                || line.starts_with("+++ killed by ")
                || line.contains("superseded by execve");
            if let Some((file, ok)) = invocation(line)? {
                attempted += 1;
                traced.insert(pid);
                let original = PathBuf::from(file);
                if file == HOST && line.contains("\"--iec-xsd-v1\"") {
                    ensure!(
                        ok && u64::try_from(worker_calls.len())? < SchemaProbe::EXECUTIONS,
                        "Unexpected worker attempt"
                    );
                    worker_calls.push(WorkerTrace::arguments(line)?);
                }
                if interpreter(&original) {
                    interpreter_attempts += 1;
                    interpreter_execs += u64::from(ok);
                    ensure!(
                        probe && original.file_name().is_some_and(|n| n == "python3"),
                        "Interpreter attempt in isolated command tree: {file}"
                    );
                }
                if ok {
                    completed += 1;
                    let name = original
                        .file_name()
                        .and_then(|v| v.to_str())
                        .context("Executable name")?;
                    *programs.entry(name.to_owned()).or_default() += 1;
                    if !probe
                        && original.is_absolute()
                        && original.is_file()
                        && !images.contains_key(&original)
                    {
                        let inspected = image(&original, run, &work, images.len())?;
                        images.insert(original, inspected);
                    }
                }
            } else if let Some(child) = child(line) {
                ensure!(
                    child != pid && parents.insert(child, pid).is_none(),
                    "Duplicate child in process evidence"
                );
            }
        }
        let hash = hex::encode(sha.finalize());
        ensure!(
            terminal && digest(&path)? == hash && files.insert(pid, hash).is_none(),
            "Missing terminal or replaced process trace {pid}"
        );
    }
    ensure!(
        completed > 0 && !traced.is_empty() && (!probe || interpreter_attempts > 0),
        "No process root or negative interpreter probe"
    );
    // Threads may never call exec, but each still belongs to one observed root.
    let mut roots = files.keys().filter(|pid| !parents.contains_key(*pid));
    let root = roots.next().copied().context("No process tree root")?;
    ensure!(
        roots.next().is_none() && traced.contains(&root),
        "Unmatched or inactive process root"
    );
    let mut descendants: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for (&child, &parent) in &parents {
        ensure!(
            files.contains_key(&child) && files.contains_key(&parent),
            "Unrecorded process in lineage"
        );
        descendants.entry(parent).or_default().push(child);
    }
    let mut pending = vec![root];
    let mut visited = 0;
    while let Some(pid) = pending.pop() {
        visited += 1;
        if let Some(children) = descendants.remove(&pid) {
            pending.extend(children);
        }
    }
    ensure!(
        visited == files.len() && descendants.is_empty(),
        "Disconnected process lineage"
    );
    temp.close()?;
    let iec_worker = if worker_calls.is_empty() {
        None
    } else {
        let host = Path::new(HOST);
        ensure!(
            host.canonicalize()? == host && images.contains_key(host),
            "Uninspected worker program"
        );
        worker_calls.sort_unstable();
        Some(WorkerTrace {
            host_sha256: digest(host)?,
            arguments: worker_calls,
        })
    };
    let result = History {
        traces: files.len(),
        processes: traced.len(),
        attempts: attempted,
        completed,
        interpreter_attempts,
        interpreter_execs,
        inspected: images.len() as u64,
        programs,
        iec_worker,
        original_sha256: hash(serde_json::to_vec(&files)?),
        links_sha256: hash(serde_json::to_vec(&parents)?),
        images_sha256: hash(serde_json::to_vec(&images)?),
    };
    result.verify(scope)?;
    Ok(result)
}

#[cfg(test)]
#[path = "../../../../tests/unit/isolation_traces.rs"]
mod tests;
