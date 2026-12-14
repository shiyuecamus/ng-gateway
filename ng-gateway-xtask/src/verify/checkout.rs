//! Bind each qualification job to the materialized source bytes, including embedded data.
use super::abi::digest;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{collections::BTreeMap, fs, path::Path, process::Command};

fn git(root: &Path, args: &[&str]) -> AnyhowResult<String> {
    let output = Command::new("git")
        .current_dir(root)
        .arg("--no-replace-objects")
        .args(args)
        .output()?;
    ensure!(
        output.status.success(),
        "Could not inspect Git at {}",
        root.display()
    );
    Ok(String::from_utf8(output.stdout)?)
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

pub(super) fn inputs(root: &Path, ui: bool) -> AnyhowResult<BTreeMap<String, Value>> {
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
    let mut entries = BTreeMap::new();
    for name in listing.split_terminator('\0').filter(|n| !private(n, ui)) {
        let path = root.join(name);
        if !path.try_exists()? && !path.is_symlink() {
            continue;
        }
        let metadata = path.symlink_metadata()?;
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
            json!({"executable":executable,"sha256":digest(&path)?})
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

pub(super) fn current(root: &Path) -> AnyhowResult<Value> {
    Ok(
        json!({"host":materialized(root,false)?,"ui":materialized(&root.join("ng-gateway-ui"),true)?}),
    )
}

#[cfg(test)]
mod tests {
    use super::private;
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
