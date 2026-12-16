//! Compile consumers independently against exact libraries emitted by the selected Cargo build.
use super::{
    abi::digest,
    contracts::{self, Consumer, SortDiagnostic},
    evidence::{decode, read_json, records},
    execution::{CommandSpec, RunContext},
    receipts,
    release::capture::ReleaseSet,
    terminal::TerminalState,
};
use crate::architecture::fixture_inputs::Fixtures;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    env::consts,
    fs, iter,
    path::{Path, PathBuf},
    time::Duration,
};

pub(crate) const OPCUA_DIR: &str = "ng-gateway-southward/opcua/tests/macro_contract_compile";
pub(crate) const OPCUA: [(&str, i32); 2] = [
    ("ignored_metadata_and_thirty_two.rs", 0),
    ("thirty_three_optional.rs", 1),
];
const SORT: &str = "ng-gateway-xtask/tests/fixtures/policy/AR002/sort_ownership";

/// A Cargo artifact basename identifies the compiler context, even if two
/// different contexts happen to emit identical bytes.
pub(super) fn library_name(file: &str, name: &str, extension: &str) -> bool {
    file.strip_prefix(&format!("lib{name}-"))
        .and_then(|s| s.strip_suffix(&format!(".{extension}")))
        .is_some_and(|suffix| {
            suffix.len() == 16
                && suffix
                    .bytes()
                    .all(|n| n.is_ascii_hexdigit() && !n.is_ascii_uppercase())
        })
}

/// Select every legitimate compiler context. Never search for a library by filename in target.
pub(super) fn libraries(
    root: &Path,
    events: &[Value],
    deps: &Path,
    package: &str,
    name: &str,
    proc_macro: bool,
) -> AnyhowResult<BTreeMap<PathBuf, String>> {
    let kind = if proc_macro { "proc-macro" } else { "lib" };
    let extension = if proc_macro {
        consts::DLL_EXTENSION
    } else {
        "rlib"
    };
    let mut paths = BTreeMap::new();
    let mut owner = None;
    for row in events.iter().filter(|row| {
        row["reason"] == "compiler-artifact"
            && row["profile"]["test"] == false
            && row["target"]["name"] == name
            && row["target"]["kind"] == json!([kind])
    }) {
        let manifest = root.join(package).join("Cargo.toml");
        let id = row["package_id"].as_str().context("Missing Cargo owner")?;
        ensure!(
            row["manifest_path"] == json!(manifest)
                && row["target"]["src_path"] == json!(root.join(package).join("src/lib.rs"))
                && owner.is_none_or(|other| other == id)
                && !id.is_empty()
                && row["profile"]["opt_level"] == if proc_macro { "3" } else { "s" }
                && row["profile"]["debug_assertions"] == false,
            "Wrong Cargo owner or profile for {name}"
        );
        owner = Some(id);
        let files: Vec<PathBuf> = serde_json::from_value(row["filenames"].clone())?;
        let mut selected = files
            .iter()
            .filter(|p| p.extension().is_some_and(|ext| ext == extension));
        let library = selected
            .next()
            .with_context(|| format!("Missing {name} library"))?;
        ensure!(
            selected.next().is_none()
                && library.parent() == Some(deps)
                && library.is_file()
                && library.canonicalize()? == *library
                && library
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|file| library_name(file, name, extension))
                && paths.insert(library.clone(), digest(library)?).is_none(),
            "Ambiguous or redirected {name} library"
        );
    }
    ensure!(!paths.is_empty(), "No compiled Release role for {name}");
    Ok(paths)
}

pub(super) fn unchanged(hashes: &BTreeMap<PathBuf, String>) -> AnyhowResult<()> {
    for (file, sha) in hashes {
        ensure!(
            file.canonicalize()? == *file && digest(file)? == *sha,
            "Consumer input changed: {}",
            file.display()
        );
    }
    Ok(())
}

/// The compiler can extend its JSON diagnostics. Keep its null error code
/// distinct from a missing field, and verify primary spans against the input.
#[derive(Deserialize)]
struct RustcDiagnostic {
    level: String,
    message: String,
    #[serde(deserialize_with = "Option::deserialize")]
    code: Option<RustcCode>,
    spans: Vec<RustcSpan>,
}

#[derive(Deserialize)]
struct RustcCode {
    code: String,
}

#[derive(Deserialize)]
struct RustcSpan {
    is_primary: bool,
    file_name: PathBuf,
    line_start: usize,
    byte_start: usize,
    byte_end: usize,
    text: Vec<SourceLine>,
}

#[derive(Deserialize)]
struct SourceLine {
    text: String,
}

pub(super) struct Rejection {
    pub(super) message: String,
    pub(super) code: Option<String>,
    pub(super) line: usize,
    pub(super) text: String,
    pub(super) highlight: String,
}

pub(super) fn rejections(source: &Path, raw: &Path) -> AnyhowResult<Vec<Rejection>> {
    let input = fs::read_to_string(source)?;
    let mut errors = Vec::new();
    let mut aborted = false;
    records(raw, |index, row| {
        let fact: RustcDiagnostic = decode(row.as_bytes()).with_context(|| {
            format!("Invalid compiler diagnostic {} row {index}", raw.display())
        })?;
        if fact.level != "error" {
            ensure!(
                matches!(fact.level.as_str(), "note" | "help" | "failure-note"),
                "Unexpected rustc level {}",
                fact.level
            );
            return Ok(());
        }
        if fact.message.starts_with("aborting due to ") {
            let count = errors.len();
            let suffix = if count == 1 { "error" } else { "errors" };
            ensure!(
                !aborted
                    && count != 0
                    && fact.code.is_none()
                    && fact.spans.is_empty()
                    && fact.message == format!("aborting due to {count} previous {suffix}"),
                "Contradictory compiler error summary"
            );
            aborted = true;
            return Ok(());
        }
        ensure!(!aborted, "Compiler errors after final summary");
        let mut primary = fact.spans.into_iter().filter(|span| span.is_primary);
        let span = primary
            .next()
            .context("Compiler rejection has no primary span")?;
        ensure!(
            primary.next().is_none() && span.file_name == source && span.byte_start < span.byte_end,
            "Ambiguous or foreign primary compiler span"
        );
        let highlight = input
            .get(span.byte_start..span.byte_end)
            .context("Compiler byte range outside source")?;
        let prefix = &input[..span.byte_start];
        let line = prefix.bytes().filter(|&byte| byte == b'\n').count() + 1;
        let text = input
            .lines()
            .nth(line - 1)
            .context("Compiler line outside source")?;
        ensure!(
            span.line_start == line
                && span
                    .text
                    .first()
                    .is_some_and(|reported| reported.text == text),
            "Primary compiler line differs from source"
        );
        errors.push(Rejection {
            message: fact.message,
            code: fact.code.map(|code| code.code),
            line,
            text: text.to_owned(),
            highlight: highlight.to_owned(),
        });
        Ok(())
    })?;
    Ok(errors)
}

/// The same checked invocation is reconstructed during replay without invoking another compiler.
#[derive(Clone, Copy)]
pub(crate) enum Stage<'a> {
    Compile(&'a RunContext),
    Replay,
}

pub(super) struct Probe<'a> {
    pub(super) root: &'a Path,
    pub(super) deps: &'a Path,
    pub(super) source: &'a Path,
    pub(super) libraries: BTreeMap<&'a str, &'a Path>,
    pub(super) stem: &'a Path,
}

impl Probe<'_> {
    pub(super) fn run(&self, stage: Stage<'_>, exit: i32, retired: bool) -> AnyhowResult<i32> {
        let label = self.stem.file_name().context("No compiler label")?;
        let meta = self.stem.with_extension("rmeta");
        let mut spec = CommandSpec::tool(
            "rustc",
            self.root,
            Duration::from_secs(if retired { 40 } else { 60 }),
        )?;
        spec.inherit(&[
            "HOME",
            "RUSTUP_HOME",
            "RUSTUP_TOOLCHAIN",
            "CARGO_HOME",
            "SDKROOT",
        ]);
        let compiler = spec.command();
        compiler.args(["--crate-name"]).arg(label).args([
            "--crate-type=lib",
            "--emit=metadata",
            "--error-format=json",
        ]);
        if retired {
            compiler.args(["--edition=2024", "-C", "panic=abort", "-C", "lto=fat"]);
        } else {
            compiler.args(["--edition=2021", "-D", "warnings"]);
        }
        compiler
            .arg("-L")
            .arg(format!("dependency={}", self.deps.display()));
        for (name, library) in &self.libraries {
            compiler
                .arg("--extern")
                .arg(format!("{name}={}", library.display()));
        }
        compiler.arg(self.source).arg("-o").arg(&meta);
        let argv = iter::once(compiler.get_program())
            .chain(compiler.get_args())
            .map(|arg| {
                arg.to_str()
                    .map(str::to_owned)
                    .context("Invalid rustc argument")
            })
            .collect::<AnyhowResult<Vec<_>>>()?;
        let terminal_path = self.stem.with_extension("json");
        if let Stage::Compile(run) = stage {
            ensure!(
                !meta.try_exists()? && !meta.is_symlink(),
                "Preexisting consumer output"
            );
            let answer = spec.run(run, self.stem, &[])?;
            receipts::terminal(&terminal_path, &serde_json::to_value(&answer)?)?;
            run.check_active()?;
            if exit == 0 {
                answer.require_success()?;
            }
        }
        let record: Value = read_json(&terminal_path)?;
        let observed = i32::deserialize(&record["exit_code"])?;
        ensure!(
            record["argv"] == json!(argv)
                && record["cwd"] == json!(self.root)
                && observed == exit
                && TerminalState::read_command(&record)?
                    == if exit == 0 {
                        TerminalState::Passed
                    } else {
                        TerminalState::Failed
                    },
            "Unexpected compiler process for {}",
            self.source.display()
        );
        for (stream, key) in [("stdout", "log"), ("stderr", "stderr")] {
            let path = self.stem.with_extension(stream);
            ensure!(
                path.canonicalize()? == path
                    && record[key]
                        == json!({"path":path,"sha256":digest(&path)?,"bytes":path.metadata()?.len()}),
                "Changed compiler diagnostics"
            );
        }
        ensure!(
            if exit == 0 {
                meta.is_file() && meta.canonicalize()? == meta && meta.metadata()?.len() > 0
            } else {
                !meta.try_exists()? && !meta.is_symlink()
            },
            "Metadata does not match compiler exit"
        );
        Ok(observed)
    }
}

/// The two OPC UA fixtures run against exactly one current macro image and one type library.
pub(crate) fn opcua(
    root: &Path,
    release: &ReleaseSet,
    dir: &Path,
    stage: Stage<'_>,
) -> AnyhowResult<Value> {
    let deps = release.roots.intermediates.join("release/deps");
    let macros = libraries(
        root,
        &release.events,
        &deps,
        "third-party/async-opcua-macros",
        "opcua_macros",
        true,
    )?;
    let types = libraries(
        root,
        &release.events,
        &deps,
        "third-party/async-opcua-types",
        "opcua_types",
        false,
    )?;
    ensure!(
        macros.len() == 1 && types.len() == 1,
        "Ambiguous OPC UA macro dependency context"
    );
    let products = BTreeMap::from([
        (
            "opcua_macros",
            macros.keys().next().context("Missing macro")?.as_path(),
        ),
        (
            "opcua_types",
            types.keys().next().context("Missing types")?.as_path(),
        ),
    ]);
    let mut cases = Vec::new();
    for (file, status) in OPCUA {
        let path = Path::new(OPCUA_DIR).join(file);
        let source = root.join(&path);
        let stem = dir.join(path.file_stem().context("Invalid role")?);
        let source_hash =
            &release.manifest["inputs_sha256"][path.to_str().context("Non-UTF8 fixture")?];
        ensure!(
            *source_hash == digest(&source)?,
            "Unbound OPC UA compiler input"
        );
        let probe = Probe {
            root,
            deps: &deps,
            source: &source,
            libraries: products.clone(),
            stem: &stem,
        };
        let observed = probe.run(stage, status, false)?;
        let case = contracts::compiler(
            &source,
            &stem.with_extension("stderr"),
            observed,
            Consumer::Opcua,
        )?;
        ensure!(
            case["source_sha256"] == *source_hash,
            "OPC UA source changed"
        );
        cases.push(case);
    }
    unchanged(&macros)?;
    unchanged(&types)?;
    let mut hashes = macros;
    hashes.extend(types);
    let report = json!({"state":"PASSED","cargo_events_sha256":release.identity["cargo_events_sha256"],
        "cases":cases,"artifacts_sha256":hashes});
    exchange(dir, release, stage, &report)?;
    Ok(report)
}

pub(crate) fn sort(
    root: &Path,
    release: &ReleaseSet,
    dir: &Path,
    stage: Stage<'_>,
) -> AnyhowResult<Value> {
    let fixture = root.join(SORT);
    let consumer = dir.join("consumer");
    let expected = fixture.join("expected.json");
    let plan: BTreeMap<String, Option<SortDiagnostic>> = read_json(&expected)?;
    let names = BTreeSet::from(["legacy.rs", "orphan.rs", "pure.rs"]);
    ensure!(
        plan.keys().map(String::as_str).eq(names.iter().copied())
            && plan["pure.rs"].is_none()
            && plan["orphan.rs"]
                .as_ref()
                .is_some_and(|d| d.code == "E0117")
            && plan["legacy.rs"]
                .as_ref()
                .is_some_and(|d| d.code == "E0599"),
        "Wrong sorting fixture obligations"
    );
    if matches!(stage, Stage::Compile(_)) {
        fs::create_dir(&consumer)?;
        Fixtures::read(root)?.materialize(&fixture, &consumer)?;
    }
    let files = consumer
        .read_dir()?
        .map(|entry| entry.map(|e| e.file_name()))
        .collect::<Result<BTreeSet<_>, _>>()?;
    ensure!(
        files.len() == names.len()
            && files
                .iter()
                .all(|file| file.to_str().is_some_and(|s| names.contains(s))),
        "Incomplete sorting cases"
    );
    let deps = release.roots.intermediates.join("release/deps");
    let domain = libraries(
        root,
        &release.events,
        &deps,
        "ng-gateway-domain",
        "ng_gateway_domain",
        false,
    )?;
    let orm = libraries(
        root,
        &release.events,
        &deps,
        "third-party/sea-orm",
        "sea_orm",
        false,
    )?;
    let mut cases = Vec::new();
    for name in ["pure.rs", "legacy.rs", "orphan.rs"] {
        let source = consumer.join(name);
        let expected_hash = &release.manifest["inputs_sha256"][format!("{SORT}/{name}")];
        ensure!(
            source.canonicalize()? == source
                && *expected_hash == digest(&source)?
                && *expected_hash == digest(&fixture.join(name))?,
            "Unbound independent sort input {name}"
        );
        let kind = source
            .file_stem()
            .and_then(|s| s.to_str())
            .context("No sort case name")?;
        let mut index = 0;
        let copies: Vec<Option<&PathBuf>> = if plan[name].is_none() {
            vec![None]
        } else {
            orm.keys().map(Some).collect()
        };
        for owner in domain.keys() {
            for other in &copies {
                let mut libraries = BTreeMap::from([("ng_gateway_domain", owner.as_path())]);
                if let Some(path) = other {
                    libraries.insert("sea_orm", path.as_path());
                }
                index += 1;
                let stem = dir.join(format!("sort_{kind}_{index}"));
                let probe = Probe {
                    root,
                    deps: &deps,
                    source: &source,
                    libraries,
                    stem: &stem,
                };
                let observed = probe.run(stage, i32::from(other.is_some()), false)?;
                let result = contracts::compiler(
                    &source,
                    &stem.with_extension("stderr"),
                    observed,
                    Consumer::Sort {
                        expected: plan[name].as_ref(),
                        libraries: &probe.libraries,
                    },
                )?;
                ensure!(
                    result["source_sha256"] == *expected_hash,
                    "Changed sort source"
                );
                cases.push(result);
            }
        }
    }
    unchanged(&domain)?;
    unchanged(&orm)?;
    let mut hashes = domain;
    hashes.extend(orm);
    let expected_hash = digest(&expected)?;
    ensure!(
        release.manifest["inputs_sha256"][format!("{SORT}/expected.json")] == expected_hash,
        "Changed sort expectations"
    );
    let report = json!({"cases":cases,"expectation_sha256":expected_hash,"libraries_sha256":hashes,
        "cargo_events_sha256":release.identity["cargo_events_sha256"],"toolchain":release.manifest["toolchain"]});
    exchange(dir, release, stage, &report)?;
    Ok(report)
}

fn exchange(
    dir: &Path,
    release: &ReleaseSet,
    stage: Stage<'_>,
    report: &Value,
) -> AnyhowResult<()> {
    release.verify(&BTreeMap::new())?;
    let path = dir.join("report.json");
    match stage {
        Stage::Compile(_) => receipts::terminal(&path, report)?,
        Stage::Replay => ensure!(
            read_json::<Value>(&path)? == *report,
            "Replayed compiler observations changed"
        ),
    }
    Ok(())
}
