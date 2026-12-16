//! CT007 exercises Serde, JSON Schema and independent TypeScript consumers in one private workspace.
use super::{
    abi::digest,
    cases,
    evidence::read_json,
    execution::{CommandSpec, RunContext},
    receipts,
    terminal::{self, TerminalState},
};
use crate::{architecture::fixture_inputs::Fixtures, build_artifacts, workspace_root};
use anyhow::{ensure, Context, Result as AnyhowResult};
use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::Builder as TempBuilder;

pub(super) const FIXTURE: &str = "ng-gateway-xtask/tests/fixtures/policy/CT007/directional_schema";
const CONTRACT: &str = "tests::emits_directional_wire_and_runs_real_serde";

pub(super) fn clean(stdout: &str, stderr: &str) -> AnyhowResult<()> {
    for line in stdout.lines().chain(stderr.lines()) {
        ensure!(
            !line.contains("error TS")
                && !line.trim_start().starts_with("Error:")
                && !line.contains("TypeError:")
                && !line.contains("SyntaxError:"),
            "Unexpected TypeScript diagnostic: {line}"
        );
    }
    Ok(())
}

const REJECTIONS: [(u32, u32, &str); 4] = [
    (5, 2353, "'committed'"),
    (8, 2322, "number"),
    (11, 2561, "'expectedRevision'"),
    (14, 2353, "'reason'"),
];

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Diagnostic {
    file: String,
    line: u32,
    column: u32,
    code: u32,
    message: String,
}

fn check_rejections(records: &[Diagnostic]) -> AnyhowResult<()> {
    ensure!(
        records.len() == REJECTIONS.len(),
        "Missing or additional TypeScript negative cases"
    );
    for (row, (line, code, symbol)) in records.iter().zip(REJECTIONS) {
        ensure!(
            row.file == "negative.ts"
                && row.line == line
                && row.column > 0
                && row.code == code
                && row.message.contains(symbol),
            "Unexpected TypeScript source or message at {}:{}",
            row.file,
            row.line
        );
    }
    Ok(())
}

fn negative(stdout: &str, stderr: &str) -> AnyhowResult<Vec<Diagnostic>> {
    ensure!(
        stderr.trim().is_empty(),
        "Unexpected compiler failure on stderr"
    );
    let mut observed = Vec::new();
    for line in stdout.lines().filter(|line| !line.trim().is_empty()) {
        let (location, diagnostic) = line
            .strip_prefix("negative.ts(")
            .and_then(|s| s.split_once("): error TS"))
            .context("Unrelated TypeScript error")?;
        let (row, column) = location
            .split_once(',')
            .context("Missing source coordinates")?;
        let (code, message) = diagnostic
            .split_once(": ")
            .context("Missing TS diagnostic")?;
        observed.push(Diagnostic {
            file: "negative.ts".into(),
            line: row.parse()?,
            column: column.parse()?,
            code: code.parse()?,
            message: message.into(),
        });
    }
    check_rejections(&observed)?;
    Ok(observed)
}

struct Fixture<'a> {
    root: PathBuf,
    output: &'a Path,
    run: &'a RunContext,
    pnpm: String,
}

impl Fixture<'_> {
    fn step(
        &self,
        name: &str,
        tool: &str,
        args: &[&str],
        schema: Option<&str>,
    ) -> AnyhowResult<String> {
        let mut spec = CommandSpec::tool(tool, &self.root, Duration::from_secs(180))?;
        spec.inherit(&[
            "HOME",
            "CARGO_HOME",
            "RUSTUP_HOME",
            "CARGO_NET_OFFLINE",
            "COREPACK_HOME",
            "PNPM_HOME",
            "SDKROOT",
        ]);
        spec.command()
            .env("CI", "true")
            .env("RUSTUP_TOOLCHAIN", env!("CARGO_PKG_RUST_VERSION"))
            .env("CARGO_TARGET_DIR", self.root.join("target"))
            .env("CARGO_BUILD_JOBS", "1")
            .env("CARGO_INCREMENTAL", "0");
        if let Some(path) = schema {
            spec.command()
                .env("NG_FOUNDATION_CT007_SCHEMA_OUTPUT", self.root.join(path));
        }
        if tool == "corepack" {
            spec.command().arg(&self.pnpm);
        }
        spec.command().args(args);
        let raw = spec.run(self.run, &self.output.join(name), &[])?;
        receipts::terminal(
            &self.output.join(format!("{name}.json")),
            &serde_json::to_value(&raw)?,
        )?;
        if name == "typescript-negative" {
            ensure!(
                raw.state == TerminalState::Failed && raw.facts.exit_code == Some(2),
                "TypeScript did not reject the independent negative fixture"
            );
        } else {
            raw.require_success()?;
        }
        let stdout = terminal::log(&raw.log.context("Missing fixture output")?.path)?;
        let stderr = terminal::log(&raw.stderr.context("Missing fixture diagnostics")?.path)?;
        if name == "typescript-negative" {
            negative(&stdout, &stderr)?;
        } else {
            clean(&stdout, &stderr)?;
        }
        Ok(stdout)
    }

    fn generate(&self, schema: &str, types: &str) -> AnyhowResult<()> {
        let log = self.step(
            schema,
            "cargo",
            &[
                "test",
                "--locked",
                "--offline",
                "--lib",
                "-j",
                "1",
                "--",
                "--exact",
                CONTRACT,
            ],
            Some(schema),
        )?;
        ensure!(
            cases::passed(&log, CONTRACT),
            "Missing exact independent Serde behavior"
        );
        self.step(types, "node", &["generate.mjs", schema, types], None)?;
        Ok(())
    }
}

const PRODUCTS: [(&str, &[&str]); 2] = [
    (
        "schema",
        &["input.schema.json", "output.schema.json", "response.json"],
    ),
    ("types", &["input.d.ts", "output.d.ts"]),
];

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Report {
    scope: String,
    rule: String,
    tool_versions: BTreeMap<String, String>,
    sources_sha256: BTreeMap<PathBuf, String>,
    outputs_sha256: BTreeMap<PathBuf, String>,
    typescript_rejections: Vec<Diagnostic>,
}

impl Report {
    pub(super) fn verify(&self, root: &Path) -> AnyhowResult<()> {
        let source = root.join(FIXTURE);
        let manifest: Value = read_json(&source.join("package.json"))?;
        let versions = &self.tool_versions;
        ensure!(
            self.scope == "independent_directional_wire_fixture"
                && self.rule == "CT007"
                && versions.len() == 4
                && versions
                    .get("typescript")
                    .and_then(|s| s.strip_prefix("Version "))
                    .is_some_and(|v| manifest["devDependencies"]["typescript"] == v)
                && versions
                    .get("pnpm")
                    .is_some_and(|s| manifest["packageManager"] == format!("pnpm@{s}"))
                && versions
                    .get("rustc")
                    .and_then(|s| s.strip_prefix("rustc "))
                    .and_then(|s| s.split_once(' '))
                    .is_some_and(|(ver, details)| ver == env!("CARGO_PKG_RUST_VERSION")
                        && !details.is_empty())
                && versions
                    .get("node")
                    .and_then(|s| s.strip_prefix('v'))
                    .is_some_and(|ver| Version::parse(ver).is_ok()),
            "Unregistered wire fixture identity or tools"
        );
        check_rejections(&self.typescript_rejections)?;
        ensure!(
            self.sources_sha256 == Fixtures::read(root)?.source_hashes(&source)?,
            "The directional wire inputs differ from the selected fixture"
        );
        let outputs = PRODUCTS
            .into_iter()
            .flat_map(|(name, files)| files.iter().map(move |file| Path::new(name).join(file)))
            .collect::<BTreeSet<_>>();
        ensure!(
            self.outputs_sha256.keys().eq(outputs.iter())
                && self
                    .outputs_sha256
                    .values()
                    .all(|s| build_artifacts::is_sha256(s)),
            "Incomplete directional wire products"
        );
        Ok(())
    }
}

fn outputs(workspace: &Path) -> AnyhowResult<BTreeMap<PathBuf, String>> {
    let mut observed = BTreeMap::new();
    for (kind, files) in PRODUCTS {
        let mut hashes = BTreeMap::new();
        for dir in [kind.to_owned(), format!("{kind}-repeat")] {
            let path = workspace.join(&dir);
            let entries = path
                .read_dir()?
                .map(|f| f.map(|entry| entry.file_name()))
                .collect::<Result<BTreeSet<_>, _>>()?;
            ensure!(
                path.canonicalize()? == path
                    && entries.len() == files.len()
                    && files.iter().all(|n| entries.contains(OsStr::new(n))),
                "Missing or extra generated output in {dir}"
            );
            for &name in files {
                let file = path.join(name);
                ensure!(
                    file.canonicalize()? == file && file.is_file() && file.metadata()?.len() > 0,
                    "Invalid generated wire file"
                );
                let sha = digest(&file)?;
                if dir == kind {
                    hashes.insert(name, sha.clone());
                    observed.insert(Path::new(kind).join(name), sha);
                } else {
                    ensure!(
                        hashes.get(name) == Some(&sha),
                        "Different directional outputs for {name}"
                    );
                }
            }
        }
    }
    Ok(observed)
}

pub(super) fn run() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let run = RunContext::install()?;
    let temp = TempBuilder::new().prefix("ng-wire-").tempdir()?;
    let base = temp.path().canonicalize()?;
    let source = root.join(FIXTURE);
    let work = base.join("fixture");
    fs::create_dir(&work)?;
    let originals = Fixtures::read(&root)?.materialize(&source, &work)?;
    let package: Value = read_json(&work.join("package.json"))?;
    let pnpm = package["packageManager"]
        .as_str()
        .context("Missing pinned pnpm")?;
    ensure!(pnpm == "pnpm@10.28.2", "Unregistered schema toolchain");
    let check = Fixture {
        root: work.clone(),
        output: &base,
        run: &run,
        pnpm: pnpm.to_owned(),
    };
    let mut versions = BTreeMap::new();
    for (key, tool) in [("rustc", "rustc"), ("node", "node"), ("pnpm", "corepack")] {
        let version = check.step(key, tool, &["--version"], None)?;
        ensure!(!version.trim().is_empty(), "No wire tool version");
        versions.insert(key.to_owned(), version.trim().to_owned());
    }
    ensure!(
        pnpm.strip_prefix("pnpm@") == versions.get("pnpm").map(String::as_str),
        "Wrong package manager version"
    );
    check.step("fetch", "cargo", &["fetch", "--locked"], None)?;
    check.step(
        "install",
        "corepack",
        &["install", "--frozen-lockfile", "--ignore-scripts"],
        None,
    )?;
    check.step("format", "cargo", &["fmt", "--", "--check"], None)?;
    check.step(
        "clippy",
        "cargo",
        &[
            "clippy",
            "--locked",
            "--offline",
            "--all-targets",
            "-j",
            "1",
            "--",
            "-D",
            "warnings",
        ],
        None,
    )?;
    let normal = check.step(
        "production-tree",
        "cargo",
        &[
            "tree",
            "--locked",
            "--offline",
            "-e",
            "normal",
            "--prefix",
            "none",
            "--format",
            "{p}",
        ],
        None,
    )?;
    ensure!(
        !normal.is_empty() && !normal.contains("schemars"),
        "Product graph contains schema tools"
    );
    check.generate("schema", "types")?;
    check.generate("schema-repeat", "types-repeat")?;
    let generated = outputs(&work)?;
    let typescript = check.step(
        "typescript",
        "corepack",
        &["exec", "tsc", "--version"],
        None,
    )?;
    let expected = package["devDependencies"]["typescript"]
        .as_str()
        .context("Missing TypeScript pin")?;
    ensure!(
        typescript.trim() == format!("Version {expected}"),
        "Unexpected TypeScript compiler"
    );
    versions.insert("typescript".into(), typescript.trim().to_owned());
    for (label, file) in [
        ("typescript-positive", "positive.ts"),
        ("typescript-negative", "negative.ts"),
    ] {
        check.step(
            label,
            "corepack",
            &[
                "exec",
                "tsc",
                "--noEmit",
                "--strict",
                "--exactOptionalPropertyTypes",
                "--pretty",
                "false",
                "--target",
                "ES2022",
                "--module",
                "NodeNext",
                file,
            ],
            None,
        )?;
    }
    for (name, sha) in &originals {
        ensure!(
            digest(&source.join(name))? == *sha && digest(&work.join(name))? == *sha,
            "Changed independent wire consumer"
        );
    }
    ensure!(
        outputs(&work)? == generated,
        "Wire outputs changed during consumption"
    );
    let rejections = negative(
        &terminal::log(&base.join("typescript-negative.stdout"))?,
        &terminal::log(&base.join("typescript-negative.stderr"))?,
    )?;
    let report = Report {
        scope: "independent_directional_wire_fixture".to_owned(),
        rule: "CT007".to_owned(),
        tool_versions: versions,
        sources_sha256: originals,
        outputs_sha256: generated,
        typescript_rejections: rejections,
    };
    report.verify(&root)?;
    run.check_active()?;
    temp.close()?;
    println!("{}", serde_json::to_string(&report)?);
    Ok(())
}

#[cfg(test)]
#[path = "../../../tests/unit/typescript_diagnostics.rs"]
mod tests;
