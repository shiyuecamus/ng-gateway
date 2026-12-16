//! Match newly compiled first-party Cargo units to unique compiler invocations.
use super::{Artifact, EXECUTABLE_NAME, RECEIPTS_ENV, REGISTRY_ENV, ROOT_ENV};
use crate::verify::{
    abi::digest,
    cargo,
    evidence::read_json,
    execution::{CommandSpec, RunContext},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};
use toml_edit::{DocumentMut, Item};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    opt_level: Option<String>,
    debuginfo: Option<String>,
    debug_assertions: Option<String>,
    overflow_checks: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    schema_version: u32,
    suite: String,
    pub(super) package: String,
    package_version: String,
    pub(super) package_directory: PathBuf,
    pub(super) compiler: PathBuf,
    pub(super) crate_name: String,
    crate_root: PathBuf,
    crate_root_sha256: String,
    edition: String,
    crate_types: Vec<String>,
    target: Option<String>,
    pub(super) test: bool,
    test_harness: bool,
    cfg: Vec<String>,
    build_script_out_dir: Option<PathBuf>,
    out_dir: PathBuf,
    extra_filename: Option<String>,
    profile: Profile,
    pub(super) completed: bool,
    artifacts: Vec<Artifact>,
    lint_registry_sha256: String,
    pub(super) argument_file_sha256: Vec<String>,
    pub(super) suppressions: Vec<Value>,
    pub(super) clippy_suppressions: Vec<Value>,
    pub(super) findings: Vec<String>,
}

pub(super) fn records(
    directory: &Path,
    registry: &str,
) -> AnyhowResult<BTreeMap<PathBuf, (String, Receipt)>> {
    ensure!(
        directory.canonicalize()? == directory && directory.is_dir(),
        "Redirected compiler receipts"
    );
    let mut rows = BTreeMap::new();
    for item in fs::read_dir(directory)? {
        let item = item?;
        let path = item.path();
        ensure!(
            item.file_type()?.is_file()
                && item
                    .file_name()
                    .to_str()
                    .is_some_and(|s| s.starts_with("rustc-") && s.ends_with(".json"))
                && item.metadata()?.len() <= 1024 * 1024,
            "Unexpected compiler receipt: {}",
            path.display()
        );
        let hash = digest(&path)?;
        let row: Receipt = read_json(&path)?;
        ensure!(
            row.schema_version == 2
                && row.suite == "foundation"
                && row.lint_registry_sha256 == registry
                && row.test == (row.test_harness || row.cfg.iter().any(|v| v == "test"))
                && digest(&path)? == hash,
            "Compiler receipt provenance or test role mismatch"
        );
        rows.insert(path, (hash, row));
    }
    Ok(rows)
}

fn boolean(value: &Option<String>, fallback: bool) -> AnyhowResult<bool> {
    match value.as_deref() {
        None => Ok(fallback),
        Some("yes" | "on" | "true" | "1" | "y") => Ok(true),
        Some("no" | "off" | "false" | "0" | "n") => Ok(false),
        _ => anyhow::bail!("Unsupported compiler profile flag"),
    }
}

fn debug(level: Option<&str>) -> &str {
    match level {
        None | Some("none") => "0",
        Some("limited") => "1",
        Some("full") => "2",
        Some(v) => v,
    }
}

impl Profile {
    fn matches(&self, profile: &Value, test: bool) -> AnyhowResult<bool> {
        let opt = self.opt_level.as_deref().unwrap_or("0");
        let assertions = boolean(&self.debug_assertions, opt == "0")?;
        let info = profile["debuginfo"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| profile["debuginfo"].as_u64().map(|v| v.to_string()));
        Ok(profile["opt_level"] == opt
            && profile["test"] == test
            && debug(info.as_deref()) == debug(self.debuginfo.as_deref())
            && profile["debug_assertions"] == assertions
            && profile["overflow_checks"] == boolean(&self.overflow_checks, assertions)?)
    }
}

/// Each Cargo build may publish into a different directory while retaining its original dep-info.
pub(crate) struct Audit<'a> {
    pub(crate) workspace: &'a Path,
    pub(crate) products: &'a Path,
    pub(crate) intermediates: &'a Path,
    pub(crate) compiler: &'a str,
}

type Scripts = BTreeMap<(String, PathBuf), BTreeSet<String>>;

fn same_output(from: &Path, to: &Path) -> AnyhowResult<bool> {
    let a = from.metadata()?;
    let b = to.metadata()?;
    Ok((a.dev(), a.ino()) == (b.dev(), b.ino()))
}

fn context<'a>(path: &'a Path, root: &Path, target: Option<&str>) -> AnyhowResult<&'a str> {
    let mut relative = path.strip_prefix(root)?.components();
    if let Some(name) = target {
        ensure!(
            name.split('-').count() >= 3 && relative.next().is_some_and(|p| p.as_os_str() == name),
            "Wrong explicit compiler target"
        );
    }
    relative
        .next()
        .and_then(|p| p.as_os_str().to_str())
        .filter(|p| matches!(*p, "debug" | "release"))
        .context("Wrong compiler profile directory")
}

fn harnessless(data: &DocumentMut, manifest: &Path, target: &Value, source: &Path) -> bool {
    let Some(role @ ("bench" | "test")) = target["kind"][0].as_str() else {
        return false;
    };
    let Some(tables) = data.get(role).and_then(Item::as_array_of_tables) else {
        return false;
    };
    let mut entries = tables
        .iter()
        .filter(|entry| entry.get("name").and_then(Item::as_str) == target["name"].as_str());
    let Some(named) = entries.next() else {
        return false;
    };
    entries.next().is_none()
        && named.get("harness").and_then(Item::as_bool) == Some(false)
        && target["crate_types"] == json!(["bin"])
        && named.get("path").is_none_or(|p| {
            p.as_str().is_some_and(|name| {
                manifest
                    .parent()
                    .is_some_and(|base| base.join(name) == source)
            })
        })
}

impl Receipt {
    fn copied(
        &self,
        event: &Value,
        artifact: &Artifact,
        dest: &Path,
        root: &Path,
        profile: &str,
    ) -> AnyhowResult<bool> {
        if artifact.emit != "link" || self.test_harness {
            return Ok(false);
        }
        let Some(published) = dest.file_name().and_then(|n| n.to_str()) else {
            return Ok(false);
        };
        let Some(file) = artifact.artifact.file_name().and_then(|n| n.to_str()) else {
            return Ok(false);
        };
        let target = &event["target"];
        let extra = self.extra_filename.as_deref().unwrap_or_default();
        let name = &self.crate_name;
        let selected = if target["kind"] == json!(["custom-build"]) {
            !extra.is_empty()
                && self
                    .out_dir
                    .parent()
                    .and_then(Path::file_name)
                    .is_some_and(|s| s == "build")
                && dest.parent() == Some(&self.out_dir)
                && published == "build-script-build"
                && target["name"] == published
                && file == format!("{name}{extra}")
        } else {
            let base = self
                .target
                .as_ref()
                .map_or_else(|| root.to_owned(), |explicit| root.join(explicit))
                .join(profile);
            if self.out_dir.file_name().is_none_or(|p| p != "deps") || dest.parent() != Some(&base)
            {
                return Ok(false);
            }
            if target["kind"] == json!(["bin"]) {
                target["name"] == published && file == format!("{name}{extra}")
            } else {
                let ext = dest
                    .extension()
                    .and_then(|p| p.to_str())
                    .unwrap_or_default();
                let allowed = self.crate_types.iter().any(|t| {
                    matches!(
                        (t.as_str(), ext),
                        ("lib" | "rlib", "rlib")
                            | ("staticlib", "a")
                            | ("cdylib" | "dylib", "dylib" | "so")
                    )
                });
                allowed
                    && published == format!("lib{name}.{ext}")
                    && file == format!("lib{name}{extra}.{ext}")
            }
        };
        Ok(selected && digest(&artifact.artifact)? == digest(dest)?)
    }

    fn matches(&self, event: &Value, builds: &Scripts, audit: &Audit<'_>) -> AnyhowResult<bool> {
        let target = &event["target"];
        let file = Path::new(
            event["manifest_path"]
                .as_str()
                .context("Missing Cargo manifest")?,
        );
        let package = event["package_id"].as_str().context("No package ID")?;
        let version = package
            .rsplit(['#', '@'])
            .next()
            .context("No package version")?;
        let src = Path::new(target["src_path"].as_str().context("Missing root")?);
        let manifest = fs::read_to_string(file)?.parse::<DocumentMut>()?;
        if !self.completed
            || self
                .compiler
                .file_stem()
                .is_none_or(|name| name != audit.compiler)
            || self.compiler.canonicalize()? != self.compiler
            || self.crate_root != src
            || src.canonicalize()? != src
            || self.crate_root_sha256 != digest(src)?
            || target["edition"] != self.edition
            || self.package_version != version
            || manifest
                .get("package")
                .and_then(|p| p.get("name"))
                .and_then(Item::as_str)
                != Some(&self.package)
            || !self.profile.matches(&event["profile"], self.test)?
        {
            return Ok(false);
        }
        let mut features = self
            .cfg
            .iter()
            .filter_map(|c| c.strip_prefix("feature="))
            .map(serde_json::from_str::<String>)
            .collect::<Result<Vec<_>, _>>()?;
        let mut selected: Vec<String> = serde_json::from_value(event["features"].clone())?;
        features.sort();
        features.dedup();
        selected.sort();
        if features != selected {
            return Ok(false);
        }
        let mut types = self.crate_types.clone();
        let mut kinds: Vec<String> = serde_json::from_value(target["crate_types"].clone())?;
        types.sort();
        kinds.sort();
        if self.test {
            if self.test_harness == harnessless(&manifest, file, target, src)
                || (!types.is_empty() && types != ["bin"])
            {
                return Ok(false);
            }
        } else if types != kinds {
            return Ok(false);
        }
        if target["kind"] == json!(["custom-build"]) || !builds.keys().any(|(p, _)| p == package) {
            if self.build_script_out_dir.is_some() {
                return Ok(false);
            }
        } else {
            let Some(out) = self.build_script_out_dir.as_ref() else {
                return Ok(false);
            };
            let Some(cfg) = builds.get(&(package.to_owned(), out.canonicalize()?)) else {
                return Ok(false);
            };
            if !cfg.iter().all(|item| self.cfg.contains(item)) {
                return Ok(false);
            }
        }
        let profile = context(&self.out_dir, audit.intermediates, self.target.as_deref())?;
        ensure!(
            self.out_dir.canonicalize()? == self.out_dir,
            "Redirected compiler output directory"
        );
        for item in &self.artifacts {
            ensure!(
                item.artifact.parent() == Some(&self.out_dir)
                    && item.artifact.canonicalize()? == item.artifact
                    && item.artifact.is_file()
                    && matches!(item.emit.as_str(), "link" | "metadata"),
                "Invalid compiler artifact notification"
            );
        }
        let paths: Vec<PathBuf> = serde_json::from_value(event["filenames"].clone())?;
        for path in &paths {
            let root = if path.starts_with(audit.products) {
                audit.products
            } else {
                audit.intermediates
            };
            if !path.is_file()
                || path.canonicalize()? != *path
                || context(path, root, self.target.as_deref())? != profile
            {
                return Ok(false);
            }
            let mut matched = false;
            for emitted in &self.artifacts {
                if same_output(&emitted.artifact, path)?
                    || self.copied(event, emitted, path, root, profile)?
                {
                    matched = true;
                    break;
                }
            }
            if !matched {
                return Ok(false);
            }
        }
        Ok(!paths.is_empty())
    }
}

/// The same immutable compiler wrapper is shared by the host, native libraries and Clippy.
pub(crate) struct Driver {
    executable: PathBuf,
    wrapper_hash: String,
    registry: PathBuf,
    registry_hash: String,
}

impl Driver {
    pub(crate) fn prepare(root: &Path, dir: &Path, run: &RunContext) -> AnyhowResult<Self> {
        let source = env::current_exe()?;
        let executable = dir.join(EXECUTABLE_NAME);
        ensure!(!executable.try_exists()?, "Compiler witness already exists");
        fs::copy(&source, &executable)?;
        let mut lint = CommandSpec::tool("rustc", root, Duration::from_secs(30))?;
        lint.inherit(&["HOME", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN"]);
        lint.command().args(["-W", "help", "--color=never"]);
        let result = lint.run(run, &dir.join("lint-registry"), &[])?;
        result.require_success()?;
        let log = result.log.context("Missing rustc lint registry")?;
        let driver = Self {
            executable,
            wrapper_hash: digest(&source)?,
            registry: log.path,
            registry_hash: log.sha256,
        };
        driver.verify()?;
        Ok(driver)
    }

    pub(crate) fn attach(
        &self,
        root: &Path,
        dir: &Path,
        spec: &mut CommandSpec,
    ) -> AnyhowResult<()> {
        self.verify()?;
        fs::create_dir(dir)?;
        spec.command()
            .env("RUSTC_WRAPPER", &self.executable)
            .env(ROOT_ENV, root)
            .env(RECEIPTS_ENV, dir)
            .env(REGISTRY_ENV, &self.registry);
        Ok(())
    }

    fn verify(&self) -> AnyhowResult<()> {
        ensure!(
            digest(&self.executable)? == self.wrapper_hash
                && digest(&self.registry)? == self.registry_hash,
            "Compiler witness or lint table changed"
        );
        Ok(())
    }

    pub(crate) fn reconcile(
        &self,
        audit: Audit<'_>,
        events: &Path,
        receipts: &Path,
    ) -> AnyhowResult<Value> {
        self.verify()?;
        let report = audit.verify(events, receipts, &self.registry)?;
        self.verify()?;
        Ok(report)
    }
}

impl Audit<'_> {
    /// A fresh Cargo artifact has no new invocation. It may not consume a retained compiler proof.
    pub(crate) fn verify(
        &self,
        events: &Path,
        directory: &Path,
        registry: &Path,
    ) -> AnyhowResult<Value> {
        let raw_digest = digest(events)?;
        let lint_digest = digest(registry)?;
        let receipts = records(directory, &lint_digest)?;
        let rows = cargo::events(events)?;
        let mut scripts = Scripts::new();
        for item in rows
            .iter()
            .filter(|e| e["reason"] == "build-script-executed")
        {
            let package = item["package_id"]
                .as_str()
                .context("Missing build script package")?
                .to_owned();
            let path = Path::new(
                item["out_dir"]
                    .as_str()
                    .context("No build script output directory")?,
            )
            .canonicalize()?;
            let cfg: BTreeSet<String> = serde_json::from_value(item["cfgs"].clone())?;
            ensure!(
                scripts
                    .insert((package, path), cfg.clone())
                    .is_none_or(|old| old == cfg),
                "Ambiguous build script configuration"
            );
        }
        let mut fresh = 0u64;
        let mut matched = BTreeSet::new();
        let mut facts = BTreeMap::new();
        for (index, event) in rows
            .iter()
            .enumerate()
            .filter(|(_, e)| e["reason"] == "compiler-artifact")
        {
            let manifest = Path::new(
                event["manifest_path"]
                    .as_str()
                    .context("No package manifest")?,
            );
            let Some(owner) = manifest
                .parent()
                .and_then(|p| p.strip_prefix(self.workspace).ok())
            else {
                continue;
            };
            if owner.starts_with("third-party") {
                continue;
            }
            ensure!(
                manifest.canonicalize()? == manifest,
                "Redirected first-party compiler manifest"
            );
            if event["fresh"]
                .as_bool()
                .context("Missing Cargo freshness")?
            {
                fresh += 1;
                continue;
            }
            let name = event["target"]["name"]
                .as_str()
                .context("Missing target name")?
                .replace('-', "_");
            let test = event["profile"]["test"]
                .as_bool()
                .context("Invalid test mode")?;
            let mut selected = None;
            for (path, (hash, record)) in &receipts {
                ensure!(
                    record.findings.is_empty()
                        && record.suppressions.is_empty()
                        && record.clippy_suppressions.is_empty(),
                    "Prohibited lint setting in {}",
                    path.display()
                );
                if record.package_directory == owner
                    && record.crate_name == name
                    && record.test == test
                    && record.matches(event, &scripts, self)?
                {
                    ensure!(
                        selected.replace((path, hash)).is_none(),
                        "Ambiguous compiler receipt for {name}"
                    );
                }
            }
            let (path, hash) = selected
                .with_context(|| format!("Missing compiler receipt for {name} (test={test})"))?;
            ensure!(
                matched.insert(path),
                "Reused compiler invocation for {name}"
            );
            facts.insert(index, hash);
        }
        ensure!(
            !matched.is_empty() && receipts.len() == matched.len(),
            "Missing or unused compiler receipts"
        );
        ensure!(
            digest(events)? == raw_digest
                && digest(registry)? == lint_digest
                && directory.read_dir()?.count() == receipts.len(),
            "Compiler inputs changed during verification"
        );
        for (path, (hash, _)) in &receipts {
            ensure!(digest(path)? == *hash, "Compiler receipt changed");
        }
        Ok(
            json!({"compiler":self.compiler,"events_sha256":raw_digest,"lint_registry_sha256":lint_digest,
            "matched":matched.len(),"fresh_without_current_invocation":fresh,
            "matches_sha256":hex::encode(Sha256::digest(serde_json::to_vec(&facts)?))}),
        )
    }
}
