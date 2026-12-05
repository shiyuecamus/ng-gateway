//! Verify the vendored Rust inventory against its resolved Cargo packages.

use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Result as StdResult, Write},
    path::{Component, Path, PathBuf},
};

const REGISTRY: &str = "ng-gateway-xtask/verification/architecture/vendor-provenance.json";
const LEDGER: &str = "ng-gateway-xtask/verification/ledger.json";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registry {
    schema_version: u8,
    phase: String,
    baseline_commit: String,
    packages: Vec<Package>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Package {
    root: PathBuf,
    package: String,
    version: String,
    archive_sha256: String,
    source_sha256: String,
    manifest_sha256: String,
    upstream_rust: usize,
    modified: Vec<PathBuf>,
    added: Vec<PathBuf>,
    current_changes: Vec<Change>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Change {
    path: PathBuf,
    baseline_blob: String,
    sha256: String,
    kind: ChangeKind,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum ChangeKind {
    LineEndings,
    LocalDelta,
}

#[derive(Serialize)]
pub(super) struct Report {
    baseline_commit: String,
    packages: Vec<VerifiedPackage>,
    pending: BTreeMap<PathBuf, String>,
    pub(super) unverified_sources: usize,
}

#[derive(Serialize)]
struct VerifiedPackage {
    root: PathBuf,
    package: String,
    version: String,
    archive_sha256: String,
    rust_source_sha256: String,
    upstream_rust_files: usize,
    modified_rust_files: usize,
    added_rust_files: usize,
    current_changes: Vec<Change>,
}

/// Reconcile all vendored Rust paths with the exact archives and Git baseline in the registry.
pub(super) fn inspect(
    root: &Path,
    paths: &BTreeSet<PathBuf>,
    resolved: &BTreeMap<PathBuf, (String, String)>,
) -> AnyhowResult<Report> {
    let raw = fs::read(root.join(REGISTRY)).context("Read the Phase-01 vendor provenance")?;
    let Registry {
        schema_version,
        phase,
        baseline_commit,
        packages,
    } = serde_json::from_slice(&raw)?;
    let ledger: Value = serde_json::from_slice(&fs::read(root.join(LEDGER))?)?;
    ensure!(
        schema_version == 1
            && phase == "P01"
            && ledger.pointer("/base/root").and_then(Value::as_str)
                == Some(baseline_commit.as_str())
            && hash_text(&baseline_commit, 40)
            && !packages.is_empty(),
        "Vendor provenance differs from the Phase-01 Git baseline"
    );
    let mut authored = BTreeMap::<PathBuf, BTreeSet<PathBuf>>::new();
    for original in paths {
        let Ok(relative) = original.strip_prefix("third-party") else {
            continue;
        };
        let Some(Component::Normal(package)) = relative.components().next() else {
            anyhow::bail!("Invalid vendor Rust path: {}", original.display());
        };
        let package = Path::new(package);
        let member = relative.strip_prefix(package)?;
        ensure!(
            !member.as_os_str().is_empty(),
            "Vendor Rust file has no Cargo package"
        );
        authored
            .entry(package.into())
            .or_default()
            .insert(member.into());
    }
    let mut report = Report {
        baseline_commit,
        packages: Vec::new(),
        pending: BTreeMap::new(),
        unverified_sources: 0,
    };
    let mut described = BTreeSet::new();
    for package in packages {
        ensure!(
            package.root.components().count() == 1
                && matches!(package.root.components().next(), Some(Component::Normal(_)))
                && described.insert(package.root.clone()),
            "Invalid or repeated vendor package root: {}",
            package.root.display()
        );
        let files = authored.remove(&package.root).unwrap_or_default();
        let verification = package.verify(root, &files, resolved.get(&package.root));
        if let Err(error) = verification {
            report.unverified_sources += files.len().max(1);
            report.pending.insert(package.root, format!("{error:#}"));
        } else {
            report.packages.push(VerifiedPackage {
                root: package.root,
                package: package.package,
                version: package.version,
                archive_sha256: package.archive_sha256,
                rust_source_sha256: package.source_sha256,
                upstream_rust_files: package.upstream_rust,
                modified_rust_files: package.modified.len(),
                added_rust_files: package.added.len(),
                current_changes: package.current_changes,
            });
        }
    }
    for (package, files) in authored {
        report.unverified_sources += files.len();
        report.pending.insert(
            package,
            "Vendored Rust paths have no archive provenance".into(),
        );
    }
    for package in resolved
        .keys()
        .filter(|package| !described.contains(*package))
    {
        if !report.pending.contains_key(package) {
            report.unverified_sources += 1;
            report.pending.insert(
                package.clone(),
                "A resolved vendor package has no archive provenance".into(),
            );
        }
    }
    Ok(report)
}

impl Report {
    pub(super) fn write_text(&self, mut output: impl Write) -> StdResult<()> {
        writeln!(
            output,
            "Vendor provenance {}: {} packages verified, {} Rust sources pending",
            self.baseline_commit,
            self.packages.len(),
            self.unverified_sources
        )?;
        for (path, reason) in &self.pending {
            writeln!(output, "third-party/{}: {reason}", path.display())?;
        }
        Ok(())
    }
}

impl Package {
    fn verify(
        &self,
        root: &Path,
        files: &BTreeSet<PathBuf>,
        resolved: Option<&(String, String)>,
    ) -> AnyhowResult<()> {
        ensure!(
            resolved
                .is_some_and(|(name, version)| name == &self.package && version == &self.version),
            "Archive coordinate {} {} differs from the resolved Cargo package",
            self.package,
            self.version,
        );
        ensure!(
            hash_text(&self.archive_sha256, 64),
            "Missing official archive checksum"
        );
        let patches: BTreeSet<_> = self.modified.iter().chain(&self.added).collect();
        ensure!(
            patches.len() == self.modified.len() + self.added.len()
                && patches.iter().all(|path| files.contains(*path))
                && self.upstream_rust + patches.len() == files.len()
                && !files.is_empty(),
            "Upstream, modified and added Rust paths do not reconcile"
        );
        let directory = root.join("third-party").join(&self.root);
        ensure!(
            hex::encode(digest(&directory.join("Cargo.toml"))?) == self.manifest_sha256,
            "Vendor Cargo.toml changed"
        );
        let actual = tree_identity(&directory, files)?;
        ensure!(
            actual == self.source_sha256,
            "Vendor Rust source changed: {actual}"
        );
        let mut changes = BTreeSet::new();
        for change in &self.current_changes {
            ensure!(
                files.contains(&change.path)
                    && changes.insert(&change.path)
                    && hash_text(&change.baseline_blob, 40)
                    && hash_text(&change.sha256, 64),
                "Invalid baseline delta for {}",
                change.path.display()
            );
            if matches!(change.kind, ChangeKind::LocalDelta) {
                ensure!(
                    hex::encode(digest(&directory.join(&change.path))?) == change.sha256,
                    "The reviewed delta changed: {}",
                    change.path.display()
                );
            }
        }
        Ok(())
    }
}

fn tree_identity(directory: &Path, files: &BTreeSet<PathBuf>) -> AnyhowResult<String> {
    let mut hash = Sha256::new();
    for relative in files {
        hash.update(
            relative
                .to_str()
                .context("Vendor source path must be UTF-8")?,
        );
        hash.update([0]);
        hash.update(digest(&directory.join(relative))?);
    }
    Ok(hex::encode(hash.finalize()))
}

fn digest(path: &Path) -> AnyhowResult<[u8; 32]> {
    ensure!(
        path.canonicalize()? == path,
        "Aliased vendor source: {}",
        path.display()
    );
    let contents = fs::read_to_string(path).with_context(|| format!("Read {}", path.display()))?;
    Ok(Sha256::digest(contents.replace("\r\n", "\n")).into())
}

fn hash_text(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::tree_identity;
    use anyhow::Result as AnyhowResult;
    use std::{collections::BTreeSet, fs, path::PathBuf};

    #[test]
    fn tracks_vendor_edits() -> AnyhowResult<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let path = root.join("input.rs");
        let files = BTreeSet::from([PathBuf::from("input.rs")]);
        fs::write(&path, "const EXPECTED: u8 = 1;\n")?;
        let original = tree_identity(&root, &files)?;
        fs::write(&path, "const EXPECTED: u8 = 1;\r\n")?;
        assert_eq!(tree_identity(&root, &files)?, original);
        fs::write(&path, "const EXPECTED: u8 = 2;\r\n")?;
        assert_ne!(tree_identity(&root, &files)?, original);
        Ok(())
    }
}
