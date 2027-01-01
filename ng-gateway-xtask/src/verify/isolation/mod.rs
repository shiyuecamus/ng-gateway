//! Keep reference protocols separate from the executable verification and package graphs.
use self::{
    experiment::Environment,
    forwarding::Review,
    invocation::Invocation,
    source::{check, reference, script_name},
};
use super::{
    checkout::git,
    execution::{CommandSpec, RunContext},
    peers::{runtime, Audience, ENCODERS},
    receipts,
};
use crate::{package::native::Target, workspace_root};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, BufRead, BufReader, Read},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    str,
    time::Duration,
};
use uuid::Uuid;

pub(super) mod experiment;
mod forwarding;
mod invocation;
mod observer;
mod origin;
mod source;
mod station;
#[cfg(test)]
#[path = "../../../tests/unit/verification_isolation.rs"]
mod tests;
mod trace;

/// The last unmodified implementation is evidence of what was retired. It is never executed.
const BEFORE: &str = "a2cb588a127d3a40dcc070d56d888501bbf737cc";
const UI: &str = "ng-gateway-ui";
const TOOL: &str = "ng-gateway-xtask/";
const THIRD_PARTY: [&str; 2] = [
    "third-party/h2/fixtures/hpack/genratiotbl.py",
    "third-party/h2/fixtures/hpack/util/gen_ratio.py",
];

struct Retired {
    objects: BTreeMap<String, String>,
    hashes: BTreeSet<String>,
    sources: String,
}

fn hash(data: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(data))
}

impl Retired {
    fn original(root: &Path, known: &BTreeMap<&str, &str>) -> AnyhowResult<Self> {
        let listing = git(root, &["ls-tree", "-r", "-z", BEFORE])?;
        let mut objects = BTreeMap::new();
        let mut ids = String::new();
        for raw in listing.split_terminator('\0') {
            let (item, file) = raw
                .split_once('\t')
                .context("Invalid original tree entry")?;
            if !file.ends_with(".py") || known.contains_key(file) || THIRD_PARTY.contains(&file) {
                continue;
            }
            let object = item
                .split_whitespace()
                .nth(2)
                .context("Missing source blob")?;
            ensure!(
                object.len() == 40
                    && item.contains(" blob ")
                    && objects.insert(file.to_owned(), object.to_owned()).is_none(),
                "Invalid historical verification source"
            );
        }
        ensure!(
            objects.len() == 75
                && objects.keys().filter(|name| name.starts_with(TOOL)).count() == 65,
            "Missing historical script inventory"
        );
        for id in objects.values() {
            ids.push_str(id);
            ids.push('\n');
        }
        let run = RunContext::install()?;
        let temp = tempfile::tempdir()?;
        let mut git = CommandSpec::tool("git", root, Duration::from_secs(30))?;
        git.command().args([
            "--no-replace-objects",
            "--no-optional-locks",
            "cat-file",
            "--batch",
        ]);
        let result = git.run(&run, &temp.path().join("original"), ids.as_bytes())?;
        result.require_success()?;
        let mut reader = BufReader::new(File::open(
            result.log.context("Missing original sources")?.path,
        )?);
        let mut hashes = BTreeSet::new();
        let mut inventory = BTreeMap::new();
        for (name, id) in &objects {
            let mut line = String::new();
            reader.read_line(&mut line)?;
            let length = line
                .strip_prefix(&format!("{id} blob "))
                .context("Different source object")?
                .trim_end()
                .parse::<usize>()?;
            ensure!(
                (1..=1024 * 1024).contains(&length),
                "Oversized original verifier"
            );
            let mut raw = vec![0; length];
            reader.read_exact(&mut raw)?;
            let mut delimiter = [0];
            reader.read_exact(&mut delimiter)?;
            ensure!(delimiter == *b"\n", "Original blob delimiter");
            let sha = hash(&raw);
            let callers = str::from_utf8(&raw)?
                .lines()
                .map(str::trim)
                .filter(|s| {
                    s.starts_with("import ") || s.starts_with("from ") || s.contains("evaluate(")
                })
                .collect::<Vec<_>>();
            inventory.insert(
                name,
                json!({"blob":id,"sha256":sha,"imports_and_calls":callers}),
            );
            hashes.insert(sha);
        }
        ensure!(
            reader.fill_buf()?.is_empty(),
            "Extra historical implementation"
        );
        drop(reader);
        temp.close()?;
        let sources = hash(serde_json::to_vec(&inventory)?);
        Ok(Self {
            objects,
            hashes,
            sources,
        })
    }
}

fn declared() -> AnyhowResult<BTreeMap<&'static str, &'static str>> {
    let mut names = BTreeMap::from(ENCODERS);
    for audience in [Audience::Browser, Audience::Collection, Audience::Delivery] {
        for &role in audience.roles() {
            ensure!(
                names
                    .insert(role.script(), role.source())
                    .is_none_or(|s| s == role.source()),
                "Conflicting reference script authority"
            );
        }
    }
    ensure!(
        names.len() == 9
            && names
                .keys()
                .filter(|p| p.starts_with("ng-gateway-ui/"))
                .count()
                == 3,
        "Incomplete protocol role inventory"
    );
    Ok(names)
}

/// Generated outputs and private device state are never product inputs. Only the
/// explicitly named archives can retain inactive historical tooling on disk.
fn excluded(relative: &Path, ui: bool) -> bool {
    if relative.file_name().is_some_and(|n| {
        matches!(
            n.to_str(),
            Some(".git" | "node_modules" | ".turbo" | ".pnpm-store")
        )
    }) {
        return true;
    }
    if ui {
        return relative.file_name().is_some_and(|name| {
            matches!(
                name.to_str(),
                Some(
                    ".idea"
                        | ".output"
                        | ".nitro"
                        | ".cache"
                        | "dist"
                        | "dist.zip"
                        | "test-results"
                        | ".vitepress-cache"
                )
            )
        });
    }
    matches!(
        relative.to_str(),
        Some(
            "target"
                | "roadmap"
                | "docs/archive"
                | ".hermes"
                | ".idea"
                | ".ruff_cache"
                | "data"
                | "logs"
                | "certs"
                | "drivers"
                | "plugins"
                | "pki"
                | "ng-gateway-ui"
                | "tmp"
                | "ng-gateway-xtask/verification/results"
                | "deploy/linux/dist"
                | "deploy/homebrew/dist"
                | "ng-gateway-web/ui-dist"
        )
    )
}

fn scan_file(
    path: &Path,
    relative: &str,
    exec: bool,
    retired: &Retired,
    review: &Review,
) -> AnyhowResult<()> {
    let leaf = path
        .file_name()
        .and_then(|v| v.to_str())
        .context("Invalid filename")?;
    let lower = leaf.to_ascii_lowercase();
    ensure!(
        !script_name(path) && !retired.objects.contains_key(relative),
        "Retired or undeclared program {relative}"
    );
    if lower == ".env"
        || lower.starts_with(".env.")
        || matches!(
            path.extension().and_then(|v| v.to_str()),
            Some("p12" | "key" | "keystore")
        )
    {
        ensure!(!exec, "Executable private configuration");
        return Ok(());
    }
    let data = reference(path)?;
    ensure!(
        !retired.hashes.contains(&hash(&data)),
        "Retired implementation moved to {relative}"
    );
    if relative.starts_with("third-party/") && relative.ends_with(".rs") {
        return source::checked_upstream(relative, &data, exec, review);
    }
    check(relative, &data, exec)
}

fn inspect_tree(
    root: &Path,
    ui: bool,
    expected: &BTreeMap<&str, &str>,
    retired: &Retired,
) -> AnyhowResult<Value> {
    let listing = git(root, &["ls-files", "--stage", "-z"])?;
    let mut tracked = BTreeMap::new();
    let mut vendor = BTreeSet::new();
    // Names alone grant no vendor exception. Re-scan any tracked delta and
    // every untracked item, including a new program under an upstream root.
    let changes = if ui {
        String::new()
    } else {
        git(
            root,
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                "--name-only",
                "-z",
                BEFORE,
                "--",
                "third-party/",
            ],
        )?
    };
    let changed = changes.split_terminator('\0').collect::<BTreeSet<_>>();
    let review = Review::capture(root, &changed)?;
    for row in listing.split_terminator('\0') {
        let (entry, file) = row.split_once('\t').context("Missing Git index path")?;
        let mut facts = entry.split_ascii_whitespace();
        let mode = facts.next().context("Missing index mode")?;
        let blob = facts.next().context("Missing index blob")?;
        ensure!(
            facts.next() == Some("0") && facts.next().is_none(),
            "Unmerged executable input {file}"
        );
        if !ui && file == UI {
            ensure!(mode == "160000", "UI is not a gitlink");
            continue;
        }
        if !ui && THIRD_PARTY.contains(&file) {
            ensure!(
                mode == "100644" && !changed.contains(file),
                "Replaced upstream reference {file}"
            );
            vendor.insert(file);
            continue;
        }
        if script_name(Path::new(file))
            && !expected.contains_key(
                if ui {
                    format!("{UI}/{file}")
                } else {
                    file.to_owned()
                }
                .as_str(),
            )
        {
            ensure!(
                !ui && retired.objects.get(file).is_some_and(|s| s == blob)
                    && !root.join(file).try_exists()?,
                "Unapproved interpreter in the index: {file}"
            );
        }
        ensure!(
            tracked.insert(file, (mode, blob)).is_none(),
            "Repeated index member {file}"
        );
    }
    ensure!(
        ui || vendor == BTreeSet::from(THIRD_PARTY),
        "Changed third-party fixture membership"
    );
    let mut pending = vec![root.to_path_buf()];
    let mut visited = BTreeSet::new();
    let mut rejected = Vec::new();
    let mut scripts = BTreeMap::new();
    let mut disk_only = BTreeSet::new();
    let mut sources = 0u64;
    let mut files = 0u64;
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let key = path.strip_prefix(root)?;
            let name = key.to_str().context("Non-UTF-8 executable input")?;
            let kind = entry.file_type()?;
            if excluded(key, ui) && !tracked.contains_key(name) {
                continue;
            }
            if !ui && THIRD_PARTY.contains(&name) {
                let original = git(root, &["cat-file", "blob", &format!("{BEFORE}:{name}")])?;
                ensure!(
                    kind.is_file()
                        && vendor.remove(name)
                        && entry.metadata()?.permissions().mode() & 0o111 == 0
                        && reference(&path)? == original.as_bytes(),
                    "Substituted upstream fixture"
                );
                continue;
            }
            ensure!(
                visited.insert(name.to_lowercase()) && !kind.is_symlink(),
                "Linked or aliased source {name}"
            );
            if kind.is_dir() {
                pending.push(path);
                continue;
            }
            ensure!(kind.is_file(), "Special file in execution tree {name}");
            let executable = entry.metadata()?.permissions().mode() & 0o111 != 0;
            if let Some((mode, _)) = tracked.remove(name) {
                ensure!(
                    mode == if executable { "100755" } else { "100644" },
                    "Input executable mode changed: {name}"
                );
                if !ui && name.starts_with("third-party/") && !changed.contains(name) {
                    files += 1;
                    sources += u64::from(name.ends_with(".rs"));
                    continue;
                }
            } else {
                disk_only.insert(name.to_owned());
            }
            files += 1;
            let qualified = if ui {
                format!("{UI}/{name}")
            } else {
                name.to_owned()
            };
            if let Some(pin) = expected.get(qualified.as_str()) {
                let bytes = reference(&path)?;
                ensure!(
                    !executable
                        && entry.metadata()?.nlink() == 1
                        && hash(&bytes) == **pin
                        && !disk_only.contains(name),
                    "Different reference file {qualified}"
                );
                scripts.insert(qualified, *pin);
            } else {
                if qualified.ends_with(".rs") {
                    sources += 1;
                }
                ensure!(
                    ui || !name.starts_with("third-party/")
                        || !name.ends_with(".rs")
                        || !disk_only.contains(name),
                    "Unregistered upstream Rust entry {name}"
                );
                if let Err(error) = scan_file(&path, &qualified, executable, retired, &review) {
                    rejected.push(format!("{qualified}: {error:#}"));
                    ensure!(
                        rejected.len() < 32,
                        "Multiple isolation errors: {}",
                        rejected.join("\n")
                    );
                }
            }
        }
    }
    ensure!(vendor.is_empty(), "Missing an original third-party fixture");
    ensure!(
        review
            .edges
            .keys()
            .all(|k| visited.contains(&k.to_lowercase())),
        "Missing a reviewed upstream forwarding owner"
    );
    ensure!(
        rejected.is_empty(),
        "Isolation violations: {}",
        rejected.join("\n")
    );
    let absent = git(root, &["ls-files", "--deleted", "-z"])?;
    let removed_from_worktree = absent.split_terminator('\0').collect::<BTreeSet<_>>();
    let mut removed = 0;
    for (file, (_, id)) in tracked {
        if !ui
            && retired.objects.get(file).is_some_and(|s| s == id)
            && !root.join(file).try_exists()?
        {
            removed += 1;
            continue;
        }
        ensure!(
            (root.join(file).is_file() || removed_from_worktree.contains(file))
                && !script_name(Path::new(file)),
            "Absent registered input {file}"
        );
    }
    ensure!(
        scripts.len() == if ui { 3 } else { 6 } && files > 0,
        "Wrong retained role count"
    );
    Ok(
        json!({"files":files,"rust_sources":sources,"references":scripts,"unstaged_retirements":removed,"deleted_worktree_files":removed_from_worktree.len(),
        "disk_only":disk_only.len(),"disk_only_sha256":hash(serde_json::to_vec(&disk_only)?),"index_sha256":hash(&listing)}),
    )
}

pub(super) fn inspect(root: &Path) -> AnyhowResult<Value> {
    let registered = declared()?;
    let retired = Retired::original(root, &registered)?;
    source::projections(root)?;
    let main = inspect_tree(root, false, &registered, &retired)?;
    let ui = inspect_tree(&root.join(UI), true, &registered, &retired)?;
    let mut protocols = Vec::new();
    for selected in [Audience::Collection, Audience::Delivery, Audience::Browser] {
        protocols.push(runtime::registered(root, selected, Target::LinuxIntel)?);
    }
    Ok(
        json!({"retired":retired.objects.len(),"retired_source_sha256":retired.sources,
        "main":main,"ui":ui,"roles":protocols,"historical":ENCODERS}),
    )
}

/// Without a phase, inspect the complete source trees without executing them.
#[derive(clap::Args)]
pub(crate) struct Options {
    /// Local comparison UUID. All phases must use the same non-release selection.
    #[arg(long, requires = "Phase")]
    worktree: Option<Uuid>,
    #[command(flatten)]
    phase: Phase,
}

#[derive(clap::Args)]
#[group(multiple = false)]
struct Phase {
    #[arg(long)]
    exercise: bool,
    #[arg(long, value_enum)]
    station: Option<Environment>,
    #[arg(long, value_enum)]
    observe: Option<Environment>,
    #[arg(long)]
    pair: Option<PathBuf>,
}

impl Options {
    pub(super) fn run(self) -> AnyhowResult<()> {
        let phase = self.phase;
        if !phase.exercise
            && phase.station.is_none()
            && phase.observe.is_none()
            && phase.pair.is_none()
        {
            ensure!(
                self.worktree.is_none(),
                "A local isolation ID requires an execution phase"
            );
            return receipts::line(
                &inspect(&workspace_root()?.canonicalize()?)?,
                io::stdout().lock(),
            );
        }
        let batch = Invocation::select(self.worktree, phase.pair.is_some())?;
        if let Some(mode) = phase.station {
            return receipts::line(&station::execute(mode, &batch)?, io::stdout().lock());
        }
        let root = workspace_root()?.canonicalize()?;
        if phase.exercise {
            return experiment::exercise(&root, &batch);
        }
        let result = if let Some(mode) = phase.observe {
            experiment::observe(&root, mode, &batch)?
        } else if let Some(path) = phase.pair {
            experiment::pair(&root, &path, &batch)?
        } else {
            anyhow::bail!("Missing isolation phase")
        };
        receipts::line(&result, io::stdout().lock())
    }
}
