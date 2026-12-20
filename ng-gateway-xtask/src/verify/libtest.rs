//! Portable libtest records. Resolve Cargo's launch stream against selected
//! compiler artifacts before removing the original stdout and stderr.
use super::{
    abi::digest,
    execution::{CommandSpec, RunContext, LOG_BYTES},
    terminal,
};
use crate::{build_artifacts::is_sha256, package::native::Target};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    str,
    time::Duration,
};

fn hash(bytes: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(variant_identifier, rename_all = "snake_case")]
enum ResultKind {
    Passed,
    Ignored,
}

impl serde::Serialize for ResultKind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(match self {
            Self::Passed => "passed",
            Self::Ignored => "ignored",
        })
    }
}

/// Keep case identities and dispositions. Do not retain test output, messages or paths.
type Cases = BTreeMap<String, ResultKind>;

#[derive(Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
enum Owner {
    Executable {
        unit: String,
        artifact_sha256: String,
        inventory_sha256: String,
        declarations: Box<Declarations>,
    },
    Doctest {
        target: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Suite {
    tests: u64,
    passed: u64,
    failed: u64,
    ignored: u64,
    start: u64,
    end: u64,
    stdout_sha256: String,
    owner: Owner,
    events: Cases,
    result: String,
    bytes: u64,
    receipt_sha256: String,
}

/// Keep the actual names in discovery order. The terse reporter has exactly
/// one line per declaration, so the original listing digest can be replayed.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Listing {
    names: Vec<String>,
    stdout_sha256: String,
}

impl Listing {
    fn ids(&self) -> AnyhowResult<BTreeSet<String>> {
        let mut transcript = Sha256::new();
        let mut ids = BTreeSet::new();
        for name in &self.names {
            ensure!(
                !name.is_empty() && !name.contains(['\r', '\n']) && ids.insert(hash(name)),
                "Repeated or malformed original test name"
            );
            transcript.update(name);
            transcript.update(b": test\n");
        }
        ensure!(
            hex::encode(transcript.finalize()) == self.stdout_sha256,
            "Changed libtest listing"
        );
        Ok(ids)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Declarations {
    all: Listing,
    ignored: Listing,
}

impl Declarations {
    fn cases(&self) -> AnyhowResult<Cases> {
        let mut all = self.all.ids()?;
        let mut bindings = Cases::new();
        for id in self.ignored.ids()? {
            ensure!(
                all.remove(&id),
                "Ignore not present in the actual executable"
            );
            bindings.insert(id, ResultKind::Ignored);
        }
        bindings.extend(all.into_iter().map(|key| (key, ResultKind::Passed)));
        Ok(bindings)
    }
}

/// Procedural macro test executables link the compiler's shared standard
/// library. Recover only the selected toolchain directory; never import a
/// shell's search path or fall back to a different executable.
fn compiler_library(root: &Path, work: &Path, run: &RunContext) -> AnyhowResult<PathBuf> {
    let mut rustc = CommandSpec::tool("rustc", root, Duration::from_secs(15))?;
    rustc.inherit(&["HOME", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN"]);
    rustc
        .command()
        .args(["--print", "sysroot", "--print", "target-libdir"]);
    let stem = work.join("rustc-library");
    let child = rustc.run(run, &stem, &[])?;
    child.require_success()?;
    let (out, _) = child.original_logs(&stem)?;
    library_path(&terminal::log(&out.path)?)
}

fn library_path(report: &str) -> AnyhowResult<PathBuf> {
    let mut lines = report.lines();
    let sysroot = Path::new(lines.next().context("Missing compiler sysroot")?);
    let library = Path::new(lines.next().context("Missing compiler library directory")?);
    let selected = sysroot
        .join("lib/rustlib")
        .join(Target::host()?.triple())
        .join("lib");
    ensure!(
        lines.next().is_none()
            && sysroot.is_absolute()
            && library == selected
            && library.is_dir()
            && library.canonicalize()? == library,
        "Unbound compiler runtime for procedural macro tests"
    );
    Ok(selected)
}

fn listing(
    program: &Path,
    root: &Path,
    run: &RunContext,
    out: &Path,
    library: Option<&Path>,
    ignored: bool,
) -> AnyhowResult<Listing> {
    let mut list = CommandSpec::libtest(program, root)?;
    if let Some(library) = library {
        let variable = if cfg!(target_os = "macos") {
            "DYLD_FALLBACK_LIBRARY_PATH"
        } else {
            "LD_LIBRARY_PATH"
        };
        list.command().env(variable, env::join_paths([library])?);
    }
    list.command().args(["--list", "--format", "terse"]);
    if ignored {
        list.command().arg("--ignored");
    }
    let child = list.run(run, out, &[])?;
    child.require_success()?;
    let (stdout, _) = child.original_logs(out)?;
    let raw = terminal::log(&stdout.path)?;
    let names = raw
        .lines()
        .map(|line| {
            line.strip_suffix(": test")
                .map(str::to_owned)
                .context("Unexpected declaration in test harness")
        })
        .collect::<AnyhowResult<_>>()?;
    Ok(Listing {
        names,
        stdout_sha256: stdout.sha256.clone(),
    })
}

pub(super) struct Binary {
    pub(super) unit: String,
    pub(super) sha256: String,
    pub(super) proc_macro: bool,
}

const RUNNING: &str = "Running ";
const DOCTEST: &str = "Doc-tests ";

struct Launches<'a> {
    root: &'a Path,
    work: &'a Path,
    programs: &'a BTreeMap<PathBuf, Binary>,
    run: &'a RunContext,
    compiler_library: Option<PathBuf>,
}

impl<'a> Launches<'a> {
    fn new(
        root: &'a Path,
        work: &'a Path,
        programs: &'a BTreeMap<PathBuf, Binary>,
        run: &'a RunContext,
    ) -> AnyhowResult<Self> {
        let compiler_library = programs
            .values()
            .any(|program| program.proc_macro)
            .then(|| compiler_library(root, work, run))
            .transpose()?;
        Ok(Self {
            root,
            work,
            programs,
            run,
            compiler_library,
        })
    }

    fn select(&self, invocation: &str, ordinal: usize, events: &Cases) -> AnyhowResult<Owner> {
        if let Some(target) = invocation.strip_prefix(DOCTEST) {
            ensure!(
                !target.is_empty() && !target.contains(char::is_whitespace),
                "Wrong rustdoc invocation"
            );
            return Ok(Owner::Doctest {
                target: target.to_owned(),
            });
        }
        let path = invocation
            .strip_prefix(RUNNING)
            .and_then(|s| s.strip_suffix(')'))
            .and_then(|s| s.rsplit_once(" ("))
            .map(|(_, path)| self.root.join(path))
            .context("Invalid Cargo test launch")?;
        let binary = self
            .programs
            .get(&path)
            .context("Test binary was not selected by Cargo")?;
        ensure!(
            path.canonicalize()? == path && digest(&path)? == binary.sha256,
            "Test executable changed before discovery"
        );
        let library = if binary.proc_macro {
            Some(
                self.compiler_library
                    .as_deref()
                    .context("No compiler runtime for procedural macro test")?,
            )
        } else {
            None
        };
        let all = listing(
            &path,
            self.root,
            self.run,
            &self.work.join(format!("all-{ordinal}")),
            library,
            false,
        )?;
        let skipped = listing(
            &path,
            self.root,
            self.run,
            &self.work.join(format!("ignored-{ordinal}")),
            library,
            true,
        )?;
        let declarations = Box::new(Declarations {
            all,
            ignored: skipped,
        });
        let bindings = declarations.cases()?;
        ensure!(
            &bindings == events && digest(&path)? == binary.sha256,
            "Output differs from the original libtest inventory for {}",
            binary.unit
        );
        Ok(Owner::Executable {
            unit: binary.unit.clone(),
            artifact_sha256: binary.sha256.clone(),
            inventory_sha256: hash(serde_json::to_vec(&bindings)?),
            declarations,
        })
    }
}

fn start_line(tests: u64) -> String {
    format!(
        "running {tests} test{}\n",
        if tests == 1 { "" } else { "s" }
    )
}

fn result_line(result: &str, passed: u64, ignored: u64) -> AnyhowResult<()> {
    let prefix=format!("test result: ok. {passed} passed; 0 failed; {ignored} ignored; 0 measured; 0 filtered out; finished in ");
    let elapsed = result
        .strip_prefix(&prefix)
        .and_then(|s| s.strip_suffix('s'))
        .context("Wrong libtest result, filtered or failed cases")?;
    ensure!(
        elapsed.split_once('.').is_some_and(|(s, ms)| !s.is_empty()
            && ms.len() == 2
            && s.bytes().chain(ms.bytes()).all(|n| n.is_ascii_digit())),
        "Invalid libtest finish time"
    );
    Ok(())
}

fn observations(raw: &str) -> AnyhowResult<(Cases, String)> {
    let mut lines = raw.lines();
    let first = lines.next().context("Empty test output")?;
    let end = lines.next_back().context("Missing test result")?;
    let mut events = Cases::new();
    for line in lines {
        let Some(body) = line.strip_prefix("test ") else {
            continue;
        };
        if body.ends_with(" seconds") && body.contains(" has been running for over ") {
            continue;
        }
        let (name, disposition) = body
            .rsplit_once(" ... ")
            .context("Unrecognized test outcome")?;
        let name = name.strip_suffix(" - should panic").unwrap_or(name);
        let result = match disposition {
            "ok" => ResultKind::Passed,
            "ignored" => ResultKind::Ignored,
            s if s.starts_with("ignored, ") => ResultKind::Ignored,
            _ => anyhow::bail!("Nonpassing test in a successful suite"),
        };
        ensure!(
            !name.is_empty() && events.insert(hash(name), result).is_none(),
            "Repeated or missing test name"
        );
    }
    ensure!(
        start_line(events.len() as u64).trim_end() == first && raw.ends_with('\n'),
        "Incomplete test body"
    );
    Ok((events, end.to_owned()))
}

/// Cargo and the test process share stderr. A final diagnostic can end on the
/// same physical line as Cargo's next status. Keep the exact suffix and reject
/// ambiguous launches before looking up the program in the compiler inventory.
fn invocations(stderr: &str) -> impl Iterator<Item = AnyhowResult<&str>> {
    stderr.lines().filter_map(|line| {
        let mut matches = [RUNNING, DOCTEST]
            .into_iter()
            .flat_map(|status| line.match_indices(status))
            .filter(|(start, status)| {
                let before = &line[..*start];
                if before.trim().is_empty() {
                    return true;
                }
                let body = &line[start + status.len()..];
                before.ends_with(char::is_whitespace)
                    && match *status {
                        RUNNING => body.ends_with(')') && body.contains(" ("),
                        DOCTEST => !body.is_empty() && !body.contains(char::is_whitespace),
                        _ => false,
                    }
            });
        let (start, _) = matches.next()?;
        Some(if matches.next().is_some() {
            Err(anyhow::anyhow!("Ambiguous Cargo test launch"))
        } else {
            Ok(&line[start..])
        })
    })
}

/// Re-read each measured stdout region and the independent Cargo launch order.
pub(super) fn capture(
    root: &Path,
    dir: &Path,
    run: &RunContext,
    programs: &BTreeMap<PathBuf, Binary>,
    offset: u64,
) -> AnyhowResult<(Value, Vec<Value>)> {
    let out = dir.join("cargo-test.stdout");
    let err = dir.join("cargo-test.stderr");
    let stderr = terminal::log(&err)?;
    let mut launches = invocations(&stderr);
    let (summary, mut suites) = terminal::read_tests(&out, offset)?;
    let mut reader = File::open(&out)?;
    let work = dir.join("test-inventory");
    fs::create_dir(&work)?;
    let selection = Launches::new(root, &work, programs, run)?;
    for (ordinal, row) in suites.iter_mut().enumerate() {
        let launch = launches
            .next()
            .transpose()?
            .context("No independent Cargo launch for test suite")?;
        let start = row["start"].as_u64().context("Missing libtest start")?;
        let end = row["end"].as_u64().context("Missing libtest end")?;
        let bytes = end
            .checked_sub(start)
            .filter(|n| (1..=LOG_BYTES).contains(n))
            .context("Invalid libtest span")?;
        reader.seek(SeekFrom::Start(start))?;
        let mut raw = Vec::new();
        (&mut reader).take(bytes).read_to_end(&mut raw)?;
        ensure!(
            raw.len() as u64 == bytes && row["stdout_sha256"] == hash(&raw),
            "Replaced libtest output"
        );
        let (events, last) = observations(str::from_utf8(&raw)?)?;
        let owner = selection.select(launch, ordinal, &events)?;
        row["owner"] = serde_json::to_value(owner)?;
        row["events"] = serde_json::to_value(events)?;
        row["result"] = json!(last);
        row["bytes"] = json!(bytes);
        row["receipt_sha256"] = json!(hash(serde_json::to_vec(&(ordinal, &*row))?));
    }
    ensure!(launches.next().is_none(), "Unobserved Cargo launch");
    Ok((summary, suites))
}

/// A zero-case member can have the same raw bytes as a different executable.
/// The selected unit, observed ordinal and original byte region must still be unique.
pub(super) fn verify(
    totals: &Value,
    suites: &Value,
    offset: u64,
    stdout_bytes: u64,
    mut units: BTreeMap<String, String>,
    mut docs: BTreeSet<String>,
) -> AnyhowResult<()> {
    let batches = suites.as_array().context("No test suite inventory")?;
    ensure!(
        offset > 0
            && stdout_bytes <= LOG_BYTES
            && !batches.is_empty()
            && batches.len() == units.len() + docs.len(),
        "Incomplete libtest inventory"
    );
    let (mut passed, mut ignored, mut previous) = (0u64, 0u64, offset);
    for (ordinal, raw) in batches.iter().enumerate() {
        let suite = Suite::deserialize(raw)?;
        let body = raw
            .as_object()
            .context("Wrong suite evidence")?
            .iter()
            .filter(|(k, _)| *k != "receipt_sha256")
            .collect::<BTreeMap<_, _>>();
        ensure!(
            suite.receipt_sha256 == hash(serde_json::to_vec(&(ordinal, body))?),
            "Different command, test outcomes or original interval"
        );
        // Each event includes a nonempty name, a disposition and a line terminator.
        // Account for those bytes even when the producer has recomputed its receipt.
        let framing = start_line(suite.tests).len() as u64 + suite.result.len() as u64 + 1;
        let minimum = suite.events.values().try_fold(framing, |size, status| {
            let line = match status {
                ResultKind::Passed => "test x ... ok\n",
                ResultKind::Ignored => "test x ... ignored\n",
            };
            size.checked_add(line.len() as u64)
                .context("Test stream length overflow")
        })?;
        let skip = suite
            .events
            .values()
            .filter(|&&s| s == ResultKind::Ignored)
            .count() as u64;
        ensure!(
            suite.start >= previous
                && suite.end <= stdout_bytes
                && suite.end.checked_sub(suite.start) == Some(suite.bytes)
                && suite.bytes >= minimum
                && is_sha256(&suite.stdout_sha256)
                && suite.failed == 0
                && suite.events.keys().all(|id| is_sha256(id))
                && suite.events.len() as u64 == suite.tests
                && skip == suite.ignored
                && suite.passed == suite.tests - skip,
            "Short, failed or contradictory libtest observations"
        );
        result_line(&suite.result, suite.passed, suite.ignored)?;
        match suite.owner {
            Owner::Executable {
                unit,
                artifact_sha256,
                inventory_sha256,
                declarations,
            } => {
                let discovered = declarations.cases()?;
                ensure!(
                    units.remove(&unit) == Some(artifact_sha256)
                        && discovered == suite.events
                        && inventory_sha256 == hash(serde_json::to_vec(&discovered)?),
                    "Missing or substituted test binary or ignored case"
                );
            }
            Owner::Doctest { target } => {
                ensure!(docs.remove(&target), "Unregistered or repeated doctest")
            }
        }
        previous = suite.end;
        passed = passed
            .checked_add(suite.passed)
            .context("Passed test overflow")?;
        ignored = ignored
            .checked_add(suite.ignored)
            .context("Ignored test overflow")?;
    }
    ensure!(
        units.is_empty()
            && docs.is_empty()
            && passed > 0
            && *totals
                == json!({
        "suites":batches.len(),"passed":passed,"failed":0,"ignored":ignored}),
        "Incomplete executable, doctest or test totals"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{compiler_library, invocations, library_path, RunContext};
    use anyhow::Result as AnyhowResult;
    use std::fs;

    #[test]
    fn a_proc_macro_listing_cannot_select_an_unrelated_library_directory() -> AnyhowResult<()> {
        let root = crate::workspace_root()?;
        let scope = tempfile::tempdir()?;
        let dir = scope.path().canonicalize()?;
        let run = RunContext::install()?;
        let runtime = compiler_library(&root, &dir, &run)?;
        let report = fs::read_to_string(dir.join("rustc-library.stdout"))?;
        let sysroot = report
            .lines()
            .next()
            .ok_or_else(|| anyhow::anyhow!("No compiler root"))?;
        assert!(runtime.is_dir());
        assert!(library_path(&format!("{sysroot}\n{}\n", dir.display())).is_err());
        assert!(library_path(&format!("{report}{}\n", dir.display())).is_err());
        scope.close()?;
        Ok(())
    }

    #[test]
    fn a_diagnostic_without_a_newline_cannot_hide_the_next_cargo_launch() -> AnyhowResult<()> {
        let stderr = concat!(
            "     Running unittests src/lib.rs (/build/web)\n",
            "ZipWriter::drop: failed to finalize archive: Io(Custom { kind: FileTooLarge, error: \"template output bytes\" })",
            "     Running tests/embedded_ui_build.rs (/build/embedded_ui_build)\n",
            "     Running unittests src/main.rs (/build/xtask)\n",
            "   Doc-tests ng_gateway_web\n",
        );
        assert_eq!(
            invocations(stderr).collect::<AnyhowResult<Vec<_>>>()?,
            [
                "Running unittests src/lib.rs (/build/web)",
                "Running tests/embedded_ui_build.rs (/build/embedded_ui_build)",
                "Running unittests src/main.rs (/build/xtask)",
                "Doc-tests ng_gateway_web"
            ]
        );
        let ambiguous = "Running src/a.rs (/build/a)     Running src/b.rs (/build/b)";
        assert!(invocations(ambiguous)
            .collect::<AnyhowResult<Vec<_>>>()
            .is_err());
        assert!(invocations("notRunning src/a.rs (/build/a)")
            .next()
            .is_none());
        Ok(())
    }
}
