//! Real Cargo compilations for the authored module-layout classification.

use super::inspect;
use anyhow::{ensure, Context, Result as AnyhowResult};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use tempfile::TempDir;

const PACKAGE: &str = "foundation-module-layout-fixture";
const MANIFEST: &str = r#"
[workspace]

[package]
name = "foundation-module-layout-fixture"
version = "0.0.0"
edition = "2021"
"#;

/// Materialize an independent package without copying any live workspace sources.
fn fixture(targets: &str, files: &[(&str, &str)]) -> AnyhowResult<TempDir> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fs::write(root.join("Cargo.toml"), format!("{MANIFEST}\n{targets}"))?;
    for &(name, contents) in files {
        let source = root.join(name);
        fs::create_dir_all(source.parent().context("fixture source lacks a parent")?)?;
        fs::write(source, contents)?;
    }
    Ok(directory)
}

/// Execute the real toolchain with an artifact directory owned by the fixture.
fn cargo(root: &Path, args: &[&str]) -> AnyhowResult<Output> {
    let executable = env::var_os("CARGO")
        .or_else(|| option_env!("CARGO").map(Into::into))
        .unwrap_or_else(|| "cargo".into());
    Command::new(executable)
        .args(args)
        .current_dir(root)
        .env("CARGO_TARGET_DIR", root.join("target"))
        .env("CARGO_TERM_COLOR", "never")
        .env_remove("CARGO_BUILD_TARGET")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS")
        .output()
        .context("run Cargo for the module-layout fixture")
}

/// Compile both ordinary and test configurations against the generated lockfile.
fn check_fixture(root: &Path) -> AnyhowResult<Output> {
    let lock = cargo(root, &["generate-lockfile", "--offline"])?;
    ensure!(
        lock.status.success() && root.join("Cargo.lock").is_file(),
        "fixture lockfile generation failed: {}",
        String::from_utf8_lossy(&lock.stderr)
    );
    cargo(root, &["check", "--locked", "--offline", "--all-targets"])
}

/// Require compiler acceptance independently of the project layout result.
fn check_accepted(root: &Path) -> AnyhowResult<()> {
    let output = check_fixture(root)?;
    ensure!(
        output.status.success(),
        "valid Cargo module tree did not compile: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// Compare the complete set of source-relative findings for the actual roots.
fn assert_layout(root: &Path, entries: &[&str], expected: &[(&str, &str)]) {
    let roots: Vec<_> = entries
        .iter()
        .map(|entry| (root.join(entry), PACKAGE.to_owned()))
        .collect();
    let mut findings: Vec<_> = inspect(root, &roots)
        .findings
        .into_iter()
        .map(|finding| (finding.kind, finding.source))
        .collect();
    findings.sort();
    let mut expected: Vec<_> = expected
        .iter()
        .map(|&(kind, path)| (kind, PathBuf::from(path)))
        .collect();
    expected.sort();
    assert_eq!(findings, expected);
}

#[test]
fn canonical_layout_compiles() -> AnyhowResult<()> {
    let directory = fixture(
        "",
        &[
            (
                "src/lib.rs",
                r#"
pub mod branch;
pub mod inline_only;
pub mod named_leaf;

#[cfg(test)]
#[path = "../cases/literal_test.rs"]
mod literal_test;
"#,
            ),
            ("src/branch/mod.rs", "pub mod child;\n"),
            ("src/branch/child.rs", "pub const VALUE: u8 = 1;\n"),
            ("src/named_leaf.rs", "pub const VALUE: u8 = 2;\n"),
            (
                "src/inline_only.rs",
                "pub mod inner { pub mod nested { pub const VALUE: u8 = 3; } }\n",
            ),
            (
                "cases/literal_test.rs",
                "const _: u8 = super::branch::child::VALUE;\n",
            ),
        ],
    )?;
    let root = directory.path().canonicalize()?;
    check_accepted(&root)?;
    assert_layout(&root, &["src/lib.rs"], &[]);
    Ok(())
}

#[test]
fn rust_accepts_layout_violations() -> AnyhowResult<()> {
    let directory = fixture(
        "",
        &[
            (
                "src/lib.rs",
                "pub mod old_parent; pub mod directory_leaf;\n",
            ),
            ("src/old_parent.rs", "pub mod child;\n"),
            ("src/old_parent/child.rs", "pub const VALUE: u8 = 1;\n"),
            ("src/directory_leaf/mod.rs", "pub const VALUE: u8 = 2;\n"),
        ],
    )?;
    let root = directory.path().canonicalize()?;
    check_accepted(&root)?;
    assert_layout(
        &root,
        &["src/lib.rs"],
        &[
            ("parent_requires_mod_rs", "src/old_parent.rs"),
            ("leaf_requires_named_file", "src/directory_leaf/mod.rs"),
        ],
    );
    Ok(())
}

#[test]
fn cargo_root_is_exempt() -> AnyhowResult<()> {
    let directory = fixture(
        r#"[lib]
path = "entries/bootstrap.rs"
"#,
        &[
            ("entries/bootstrap.rs", "pub mod child;\n"),
            ("entries/child.rs", "pub const VALUE: u8 = 1;\n"),
        ],
    )?;
    let root = directory.path().canonicalize()?;
    check_accepted(&root)?;
    assert_layout(&root, &["entries/bootstrap.rs"], &[]);
    Ok(())
}

#[test]
fn shared_source_preserves_roles() -> AnyhowResult<()> {
    let directory = fixture(
        r#"[lib]
path = "src/host.rs"

[[bin]]
name = "shared-entry"
path = "src/shared.rs"
"#,
        &[
            ("src/host.rs", "pub mod shared;\n"),
            (
                "src/shared.rs",
                "pub mod child;\npub fn main() { let _: u8 = child::VALUE; }\n",
            ),
            ("src/child/mod.rs", "pub const VALUE: u8 = 1;\n"),
            ("src/shared/child.rs", "pub const VALUE: u8 = 2;\n"),
        ],
    )?;
    let root = directory.path().canonicalize()?;
    check_accepted(&root)?;
    let expected = [
        ("leaf_requires_named_file", "src/child/mod.rs"),
        ("parent_requires_mod_rs", "src/shared.rs"),
    ];
    assert_layout(&root, &["src/shared.rs", "src/host.rs"], &expected);
    assert_layout(&root, &["src/host.rs", "src/shared.rs"], &expected);
    Ok(())
}

#[test]
fn duplicate_module_files_fail() -> AnyhowResult<()> {
    let directory = fixture(
        "",
        &[
            ("src/lib.rs", "pub mod ambiguous;\n"),
            ("src/ambiguous.rs", "pub const VALUE: u8 = 1;\n"),
            ("src/ambiguous/mod.rs", "pub const VALUE: u8 = 2;\n"),
        ],
    )?;
    let root = directory.path().canonicalize()?;
    let output = check_fixture(&root)?;
    let error = String::from_utf8_lossy(&output.stderr).replace('\\', "/");
    ensure!(
        !output.status.success()
            && error.contains("error[E0761]")
            && error.contains("src/ambiguous.rs")
            && error.contains("src/ambiguous/mod.rs"),
        "duplicate module candidates did not produce rustc E0761: {error}"
    );
    assert_layout(
        &root,
        &["src/lib.rs"],
        &[("ambiguous_module_files", "src/lib.rs")],
    );
    Ok(())
}

#[test]
fn literal_includes_resolve() -> AnyhowResult<()> {
    let directory = fixture(
        "",
        &[
            ("src/lib.rs", "pub mod owner;\n"),
            (
                "src/owner/mod.rs",
                "include!(\"fragment.rs\");\npub mod inline { #[path = \"field.rs\"] pub mod alias; }\n",
            ),
            ("src/owner/fragment.rs", "pub mod child;\n"),
            ("src/owner/child.rs", "pub const VALUE: u8 = 1;\n"),
            ("src/owner/inline/field.rs", "pub const VALUE: u8 = 2;\n"),
        ],
    )?;
    let root = directory.path().canonicalize()?;
    check_accepted(&root)?;
    assert_layout(&root, &["src/lib.rs"], &[]);
    Ok(())
}

#[test]
fn conditional_paths_are_checked() -> AnyhowResult<()> {
    let directory = fixture(
        "[features]\nalternate = []\n",
        &[
            (
                "src/lib.rs",
                "#[cfg_attr(feature = \"alternate\", path = \"alternate.rs\")] pub mod selected;\n",
            ),
            ("src/selected.rs", "pub const VALUE: u8 = 1;\n"),
            ("src/alternate.rs", "pub mod child;\n"),
            ("src/child.rs", "pub const VALUE: u8 = 2;\n"),
        ],
    )?;
    let root = directory.path().canonicalize()?;
    check_accepted(&root)?;
    let actual = cargo(
        &root,
        &["check", "--locked", "--offline", "--features", "alternate"],
    )?;
    ensure!(
        actual.status.success(),
        "alternate layout did not compile: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_layout(
        &root,
        &["src/lib.rs"],
        &[("parent_requires_mod_rs", "src/alternate.rs")],
    );
    Ok(())
}
