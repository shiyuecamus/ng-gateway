//! Reconstruct the pinned Vitest listing from independently observed test titles and locations.
use super::{abi::digest, checkout, evidence::read_json};
use crate::build_artifacts::is_sha256;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

/// Match the pinned Vitest source patterns after applying the workspace exclusion list.
fn selected(file: &str) -> bool {
    if file.split('/').any(|part| {
        matches!(
            part,
            "e2e" | "dist" | "node_modules" | ".idea" | ".git" | ".cache" | ".output" | ".temp"
        )
    }) {
        return false;
    }
    let Some((base, ext)) = file.rsplit_once('.') else {
        return false;
    };
    (base.ends_with(".test") || base.ends_with(".spec"))
        && matches!(
            ext,
            "js" | "jsx"
                | "ts"
                | "tsx"
                | "cjs"
                | "cjsx"
                | "cts"
                | "ctsx"
                | "mjs"
                | "mjsx"
                | "mts"
                | "mtsx"
        )
}

pub(super) fn inventory(root: &Path) -> AnyhowResult<BTreeMap<PathBuf, String>> {
    let ui = root.join("ng-gateway-ui");
    let files = checkout::git(
        &ui,
        &[
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ],
    )?;
    ensure!(files.ends_with('\0'), "Incomplete UI source listing");
    let mut sources = BTreeMap::new();
    for name in files.split_terminator('\0').filter(|name| selected(name)) {
        let path = ui.join(name);
        ensure!(
            path.starts_with(&ui)
                && path.canonicalize()? == path
                && path.is_file()
                && sources
                    .insert(PathBuf::from(name), digest(&path)?)
                    .is_none(),
            "Missing or repeated UI test file {name}"
        );
    }
    ensure!(
        !sources.is_empty(),
        "No unit test programs in the UI checkout"
    );
    Ok(sources)
}

fn fingerprint(value: &(impl Serialize + ?Sized)) -> AnyhowResult<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(value)?)))
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Position {
    line: usize,
    column: usize,
}

// Field order follows the list reporter. It is part of the original stdout bytes.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Declaration {
    name: String,
    file: PathBuf,
    location: Position,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Assertion {
    title: String,
    name_sha256: String,
    location: Position,
    ancestors: Vec<String>,
    status: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    source_sha256: String,
    assertions: Vec<Assertion>,
}

type Listing = BTreeMap<PathBuf, Vec<String>>;

pub(super) struct Discovery {
    pub(super) root: PathBuf,
    pub(super) order: Vec<PathBuf>,
    pub(super) selected: Listing,
}

/// Discovery has its own stdout. Use Vitest's rendered name verbatim, including
/// literal delimiters. Never infer the hierarchy by splitting a display name.
pub(super) fn discover(root: &Path, out: &Path) -> AnyhowResult<Discovery> {
    let ui = root.join("ng-gateway-ui");
    let sources = inventory(root)?;
    let mut selected = Listing::new();
    let mut order = Vec::new();
    for declaration in read_json::<Vec<Declaration>>(out)? {
        let relative = declaration.file.strip_prefix(&ui)?;
        let source = sources.get(relative).context("Undeclared Vitest file")?;
        ensure!(
            declaration.file.canonicalize()? == declaration.file && !declaration.name.is_empty(),
            "Invalid collected UI test"
        );
        if order.last().map(PathBuf::as_path) != Some(relative) {
            ensure!(
                !selected.contains_key(relative),
                "Noncontiguous Vitest file in single-worker discovery"
            );
            order.push(relative.to_owned());
        }
        let invocations = selected.entry(relative.into()).or_default();
        let ordinal = invocations.len();
        invocations.push(fingerprint(&(
            relative,
            source,
            ordinal,
            (declaration.location.line, declaration.location.column),
            fingerprint(&declaration.name)?,
        ))?);
    }
    ensure!(
        selected.keys().eq(sources.keys()),
        "Vitest did not discover the complete UI inventory"
    );
    Ok(Discovery {
        root: ui,
        order,
        selected,
    })
}

pub(super) fn evidence(root: &Path, unit: &Value) -> AnyhowResult<Value> {
    let ui = root.join("ng-gateway-ui");
    let mut files = BTreeMap::new();
    for file in unit["testResults"]
        .as_array()
        .context("Missing UI results")?
    {
        let physical = Path::new(file["name"].as_str().context("Missing Vitest file")?);
        let relative = physical.strip_prefix(&ui)?;
        ensure!(
            physical.canonicalize()? == physical
                && physical.is_file()
                && file["status"] == "passed",
            "Foreign UI test owner"
        );
        let mut tests = Vec::new();
        for test in file["assertionResults"]
            .as_array()
            .context("Missing file observations")?
        {
            let ancestors = Vec::<String>::deserialize(&test["ancestorTitles"])?;
            let mut path = ancestors.iter().map(String::as_str).collect::<Vec<_>>();
            let name = test["title"].as_str().context("Missing test title")?;
            if !name.is_empty() {
                path.push(name);
            }
            ensure!(
                test["fullName"] == path.join(" ")
                    && test["status"] == "passed"
                    && test["failureMessages"] == json!([]),
                "Mismatched Vitest invocation"
            );
            tests.push(Assertion {
                title: name.to_owned(),
                name_sha256: fingerprint(&path.join(" > "))?,
                location: Position::deserialize(&test["location"])?,
                ancestors,
                status: "passed".to_owned(),
            });
        }
        ensure!(
            files
                .insert(
                    relative,
                    File {
                        source_sha256: digest(physical)?,
                        assertions: tests
                    }
                )
                .is_none(),
            "Repeated UI file"
        );
    }
    Ok(serde_json::to_value(files)?)
}

/// Repeated names and parameter rows can even share a location. Their ordinal
/// in the independently collected file distinguishes each expected invocation.
pub(super) fn verify(root: &Path, checks: &Value) -> AnyhowResult<()> {
    let measurement = &checks["ui_unit"];
    let discovered = &checks["ui_discovery"];
    let listing = Listing::deserialize(&discovered["selected"])?;
    let sources = inventory(root)?;
    let files = BTreeMap::<PathBuf, File>::deserialize(&measurement["files"])?;
    ensure!(
        listing.keys().eq(sources.keys())
            && files.keys().eq(sources.keys())
            && measurement["stdout_sha256"] != discovered["stdout_sha256"]
            && measurement["terminal_sha256"] != discovered["terminal_sha256"],
        "Incomplete UI inventory or reused discovery command"
    );
    // This prefix only reconstructs a producer byte string. Never resolve or open
    // a path supplied by another machine.
    let origin = Path::new(
        discovered["ui_root"]
            .as_str()
            .context("Missing Vitest root")?,
    );
    let order = Vec::<PathBuf>::deserialize(&discovered["order"])?;
    let bytes = discovered["stdout_bytes"]
        .as_u64()
        .filter(|n| (1..=super::execution::LOG_BYTES).contains(n))
        .context("Invalid discovery size")?;
    ensure!(
        origin.is_absolute()
            && origin.file_name().is_some_and(|p| p == "ng-gateway-ui")
            && !origin
                .components()
                .any(|p| p == std::path::Component::ParentDir)
            && order.len() == sources.len()
            && order
                .iter()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .eq(sources.keys()),
        "Invalid Vitest discovery order or origin"
    );
    let mut remaining = bytes;
    let mut declarations = Vec::new();
    let mut suites = files.len();
    let mut tests = 0usize;
    for name in order {
        let sha = &sources[&name];
        let file = &files[&name];
        let identities = &listing[&name];
        ensure!(
            &file.source_sha256 == sha
                && !identities.is_empty()
                && file.assertions.len() == identities.len(),
            "Changed UI test or missing assertions in {}",
            name.display()
        );
        let source = fs::read_to_string(root.join("ng-gateway-ui").join(&name))?;
        let lines = source.lines().collect::<Vec<_>>();
        let mut ancestors = BTreeSet::new();
        for (ordinal, (invocation, selected)) in file.assertions.iter().zip(identities).enumerate()
        {
            let location = &invocation.location;
            let mut labels = invocation
                .ancestors
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>();
            if !invocation.title.is_empty() {
                labels.push(&invocation.title);
            }
            let display = labels.join(" > ");
            ensure!(
                invocation.status == "passed"
                    && !display.is_empty()
                    && fingerprint(&display)? == invocation.name_sha256
                    && is_sha256(&invocation.name_sha256)
                    && location.line > 0
                    && lines.get(location.line - 1).is_some_and(|line| (1..=line
                        .encode_utf16()
                        .count()
                        + 1)
                        .contains(&location.column))
                    && *selected
                        == fingerprint(&(
                            &name,
                            &sha,
                            ordinal,
                            (location.line, location.column),
                            &invocation.name_sha256
                        ))?,
                "Unregistered, reordered or incomplete UI assertion {} #{ordinal}",
                name.display()
            );
            for depth in 1..=invocation.ancestors.len() {
                ancestors.insert(&invocation.ancestors[..depth]);
            }
            let length = origin.as_os_str().len() + name.as_os_str().len() + display.len();
            remaining = remaining
                .checked_sub(length as u64)
                .context("Registration exceeds the discovery output")?;
            declarations.push(Declaration {
                name: display,
                file: origin.join(&name),
                location: *location,
            });
        }
        suites = suites
            .checked_add(ancestors.len())
            .context("Suite count overflow")?;
        tests = tests
            .checked_add(identities.len())
            .context("Assertion count overflow")?;
    }
    let mut original = serde_json::to_vec_pretty(&declarations)?;
    original.push(b'\n');
    ensure!(
        original.len() as u64 == bytes
            && discovered["stdout_sha256"] == hex::encode(Sha256::digest(&original)),
        "Invocations differ from the original Vitest discovery output"
    );
    ensure!(
        measurement["suites"] == suites && measurement["tests"] == tests,
        "Vitest totals differ from actual invocations ({suites} suites, {tests} tests)"
    );
    Ok(())
}
