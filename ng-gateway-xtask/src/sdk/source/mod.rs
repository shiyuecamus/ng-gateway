//! Bind an exact public release checkout without opening the operator's local deployment file.
use crate::verify::checkout::git;
use anyhow::{ensure, Context, Result as AnyhowResult};
use std::{collections::BTreeSet, path::Path};

const CONFIG: &str = "deploy/env/.env";
const CHANGE:&str=":100644 100644 8e7729f3f15c77ec6aebe288a1b14678d5ae294b 5b82f9c40abd46a9d31d9e5d1a01c5910f5af9b3 M\0deploy/env/.env\0";

fn oid(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn names(root: &Path, query: &[&str]) -> AnyhowResult<BTreeSet<String>> {
    let response = git(root, query)?;
    ensure!(
        response.is_empty() || response.ends_with('\0'),
        "Incomplete Git input listing"
    );
    Ok(response.split_terminator('\0').map(str::to_owned).collect())
}

/// Only the historical comment edit between these two regular blob IDs is equivalent.
/// Current publishing separately requires the exact release commit and an entirely clean tree.
fn changes(root: &Path, original: &str, head: &str) -> AnyhowResult<()> {
    ensure!(
        oid(original) && oid(head),
        "Missing original release revision"
    );
    let mut delta = names(
        root,
        &[
            "diff",
            "--no-renames",
            "--name-only",
            "-z",
            original,
            head,
            "--",
        ],
    )?;
    if delta.contains(CONFIG) {
        let raw = git(
            root,
            &[
                "diff-tree",
                "-r",
                "--no-renames",
                "--raw",
                "--no-abbrev",
                "-z",
                original,
                head,
                "--",
                CONFIG,
            ],
        )?;
        ensure!(raw == CHANGE, "Unapproved change to {CONFIG}");
        delta.remove(CONFIG);
    }
    let except = format!(":(top,exclude,literal){CONFIG}");
    for command in [
        &[
            "diff",
            "--no-renames",
            "--name-only",
            "-z",
            original,
            "--",
            ".",
            &except,
        ][..],
        &[
            "diff",
            "--cached",
            "--no-renames",
            "--name-only",
            "-z",
            original,
            "--",
            ".",
            &except,
        ],
        &[
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            ".",
            &except,
        ],
    ] {
        delta.extend(names(root, command)?);
    }
    ensure!(
        delta.is_empty(),
        "Inputs outside the reviewed change differ: {delta:?}"
    );
    Ok(())
}

pub(super) fn frozen(root: &Path, commit: &str, ui: &str) -> AnyhowResult<()> {
    ensure!(
        root.canonicalize()? == root && oid(commit) && oid(ui),
        "Invalid SDK input identities"
    );
    let child = root.join("ng-gateway-ui");
    let head = git(root, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let head = head.trim_end();
    let gitlink = git(root, &["rev-parse", "--verify", "HEAD:ng-gateway-ui"])?;
    ensure!(
        head == commit && gitlink.trim_end() == ui,
        "SDK requires the same main and UI revisions"
    );
    changes(root, commit, head)?;
    for (work, expected) in [(root, commit), (child.as_path(), ui)] {
        ensure!(
            work.canonicalize()? == work
                && git(work, &["rev-parse", "--show-toplevel"])?.trim()
                    == work.to_str().context("Invalid checkout path")?
                && git(work, &["rev-parse", "--verify", "HEAD^{commit}"])?.trim() == expected
                && git(
                    work,
                    &[
                        "status",
                        "--porcelain=v1",
                        "--untracked-files=all",
                        "--ignore-submodules=none"
                    ]
                )?
                .is_empty(),
            "SDK qualification requires a clean frozen checkout at {}",
            work.display()
        );
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../../tests/unit/sdk_frozen_inputs.rs"]
mod tests;
