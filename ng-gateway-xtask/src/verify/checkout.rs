//! Bind each qualification job to the materialized source bytes, including embedded data.
use super::{
    evidence::regular_digest,
    execution::{CommandSpec, RunContext},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::ErrorKind as StdErrorKind,
    path::{Component, Path},
    time::Duration,
};

pub(crate) fn git(root: &Path, args: &[&str]) -> AnyhowResult<String> {
    let scratch = tempfile::tempdir()?;
    let run = RunContext::install()?;
    let mut query = CommandSpec::tool("git", root, Duration::from_secs(30))?;
    query
        .command()
        .args(["--no-replace-objects", "--no-optional-locks"])
        .args(args);
    let output = query.run(&run, &scratch.path().join("git"), &[])?;
    output
        .require_success()
        .with_context(|| format!("Could not inspect Git at {}", root.display()))?;
    let text = fs::read_to_string(output.log.context("Missing Git capture")?.path)?;
    scratch.close()?;
    Ok(text)
}

fn private(name: &str, ui: bool) -> bool {
    let mut parts = name.split('/');
    let first = parts.next().unwrap_or_default();
    let leaf = name.rsplit('/').next().unwrap_or_default();
    matches!(
        first,
        ".git"
            | ".hermes"
            | ".idea"
            | "target"
            | "roadmap"
            | "data"
            | "logs"
            | "certs"
            | "pki"
            | "plugins"
            | "drivers"
    ) || (!ui && first == "ng-gateway-ui")
        || name
            .split('/')
            .any(|part| matches!(part, "node_modules" | ".turbo" | ".cache" | ".pnpm-store"))
        || leaf == ".env"
        || (leaf.starts_with(".env.") && !matches!(leaf, ".env.example" | ".env.template"))
        || matches!(
            Path::new(leaf).extension().and_then(|ext| ext.to_str()),
            Some("keystore" | "p12" | "key")
        )
}

/// Release evidence requires every tracked input. Local measurement may explicitly
/// record a deletion in an editable checkout, but it must never lose the tombstone.
pub(super) fn inputs(root: &Path, ui: bool) -> AnyhowResult<BTreeMap<String, Value>> {
    inventory(root, ui, &BTreeSet::new())
}

pub(crate) fn working_manifest(root: &Path, ui: bool) -> AnyhowResult<String> {
    let files = working_files(root, ui)?;
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(&files)?)))
}

/// Includes explicit tombstones. Never used by the qualification checkout.
pub(super) fn working_files(root: &Path, ui: bool) -> AnyhowResult<BTreeMap<String, Value>> {
    let listing = git(root, &["ls-files", "--deleted", "--deduplicate", "-z"])?;
    let deleted = listing.split_terminator('\0').collect::<BTreeSet<_>>();
    inventory(root, ui, &deleted)
}

fn inventory(
    root: &Path,
    ui: bool,
    deleted: &BTreeSet<&str>,
) -> AnyhowResult<BTreeMap<String, Value>> {
    ensure!(
        git(root, &["rev-parse", "--show-toplevel"])?.trim()
            == root.to_str().context("Invalid checkout path")?,
        "Uninitialized checkout {}",
        root.display()
    );
    let listing = git(
        root,
        &[
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ],
    )?;
    ensure!(listing.ends_with('\0'), "Incomplete Git input inventory");
    let mut entries = BTreeMap::new();
    let mut names = BTreeSet::new();
    for name in listing.split_terminator('\0').filter(|n| !private(n, ui)) {
        ensure!(
            !name.is_empty()
                && !name.contains(['\r', '\n', '\\'])
                && Path::new(name)
                    .components()
                    .all(|c| matches!(c, Component::Normal(_)))
                && names.insert(name.to_lowercase()),
            "Ambiguous checkout input: {name}"
        );
        let path = root.join(name);
        if deleted.contains(name) {
            ensure!(
                path.symlink_metadata()
                    .is_err_and(|error| error.kind() == StdErrorKind::NotFound),
                "Deleted source input was replaced: {name}"
            );
            entries.insert(name.to_owned(), json!({"deleted":true}));
            continue;
        }
        let metadata = path
            .symlink_metadata()
            .with_context(|| format!("Missing selected source input: {name}"))?;
        let entry = if metadata.is_symlink() {
            let link = fs::read_link(&path)?;
            ensure!(
                !link.is_absolute() && path.canonicalize()?.starts_with(root),
                "Source link escapes the checkout: {name}"
            );
            json!({"link":link})
        } else {
            ensure!(
                metadata.is_file() && path.canonicalize()? == path && path.starts_with(root),
                "Source input is not an owned file: {name}"
            );
            #[cfg(unix)]
            let executable = metadata.permissions().mode() & 0o111 != 0;
            #[cfg(not(unix))]
            let executable = false;
            json!({"executable":executable,"sha256":regular_digest(&path, metadata.len())?})
        };
        ensure!(
            entries.insert(name.to_owned(), entry).is_none(),
            "Repeated source input {name}"
        );
    }
    ensure!(!entries.is_empty(), "Empty deliverable tree");
    Ok(entries)
}

pub(super) fn materialized(root: &Path, ui: bool) -> AnyhowResult<Value> {
    let head = git(root, &["rev-parse", "--verify", "HEAD"])?;
    let bytes = serde_json::to_vec(&inputs(root, ui)?)?;
    Ok(json!({"head":head.trim(),"source_sha256":hex::encode(Sha256::digest(bytes))}))
}

pub(crate) fn current(root: &Path) -> AnyhowResult<Value> {
    Ok(
        json!({"host":materialized(root,false)?,"ui":materialized(&root.join("ng-gateway-ui"),true)?}),
    )
}

#[cfg(test)]
mod tests {
    use super::{inputs, private, working_files, working_manifest};
    use anyhow::Result as AnyhowResult;
    use std::{fs, process::Command};

    /// A deleted tracked input differs from an input never selected for delivery.
    #[test]
    fn tracked_input_cannot_disappear_from_the_source_manifest() -> AnyhowResult<()> {
        let store = tempfile::tempdir()?;
        let root = store.path().canonicalize()?;
        let git = |args: &[&str]| Command::new("git").current_dir(&root).args(args).status();
        assert!(git(&["init", "--quiet"])?.success());
        let file = root.join("case data");
        fs::write(&file, "input")?;
        fs::write(root.join("other"), "retained")?;
        assert!(git(&["add", "--", "case data", "other"])?.success());
        assert_eq!(inputs(&root, false)?.len(), 2);
        let original = working_manifest(&root, false)?;
        fs::write(&file, "other")?;
        assert_ne!(original, working_manifest(&root, false)?);
        fs::remove_file(&file)?;
        let removed = working_manifest(&root, false)?;
        assert_ne!(original, removed);
        assert!(inputs(&root, false).is_err());
        let working = working_files(&root, false)?;
        assert_eq!(working["case data"], serde_json::json!({"deleted":true}));
        assert!(working["other"]["sha256"].is_string());
        fs::write(&file, "input")?;
        assert_eq!(original, working_manifest(&root, false)?);
        fs::write(root.join("new"), "input")?;
        assert_ne!(original, working_manifest(&root, false)?);
        Ok(())
    }
    #[test]
    fn separate_gitlink_and_private_data_from_product_inputs() {
        for hidden in [
            ".env",
            "config/.env.local",
            "ui/node_modules/tool.js",
            "target/exe",
            "ng-gateway-ui/Cargo.lock",
            "tokens/signer.key",
        ] {
            assert!(private(hidden, false));
        }
        for input in [
            ".env.example",
            "ng-gateway-protocols/iec61850/assets/scl/2003/SCL.xsd",
            "ng-gateway-xtask/verification/system/requirements.txt",
        ] {
            assert!(!private(input, false));
        }
    }
}
