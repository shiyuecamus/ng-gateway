//! Cargo-declared workspace inputs shared by repository architecture checks.

use crate::verify::{
    evidence::decode,
    execution::{CommandSpec, RunContext},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Component, Path, PathBuf},
    process::Command,
    time::Duration,
};

/// List tracked and nonignored paths selected by Git from this workspace.
pub(super) fn git_paths(root: &Path, pathspecs: &[&str]) -> AnyhowResult<BTreeSet<PathBuf>> {
    let output = Command::new("git")
        .args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
        ])
        .args(pathspecs)
        .current_dir(root)
        .output()
        .context("List the actual Git source paths")?;
    ensure!(
        output.status.success(),
        "Git source discovery failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    ensure!(
        output.stdout.is_empty() || output.stdout.ends_with(&[0]),
        "Git source inventory lacks its final delimiter"
    );
    let paths = String::from_utf8(output.stdout).context("Git paths must be UTF-8")?;
    paths
        .split_terminator('\0')
        .map(|value| {
            let path = Path::new(value);
            ensure!(
                !value.is_empty()
                    && path
                        .components()
                        .all(|part| matches!(part, Component::Normal(_))),
                "Invalid path in Git inventory: {value}"
            );
            Ok(path.to_path_buf())
        })
        .collect()
}

/// A concrete Cargo workspace and only its declared members.
pub(crate) struct Workspace {
    root: PathBuf,
    members: Vec<Member>,
}

#[derive(Deserialize)]
struct Declared {
    workspace_root: PathBuf,
    workspace_members: Vec<String>,
    packages: Vec<Member>,
}

/// One package identified by Cargo independently of its name prefix.
#[derive(Deserialize)]
pub(crate) struct Member {
    /// Cargo package identity for the actual declared targets.
    pub(crate) id: String,
    /// Package name before dependency aliases.
    pub(crate) name: String,
    /// Effective version after Cargo resolves workspace inheritance.
    pub(crate) version: String,
    /// Cargo's absolute manifest path, verified to lie inside the checkout.
    pub(crate) manifest_path: PathBuf,
    /// Declared dependency edges, including dev and build declarations.
    pub(crate) dependencies: Vec<Dependency>,
    /// Cargo's own feature names, including implicit optional dependency features.
    pub(crate) features: BTreeMap<String, Vec<String>>,
    /// All declared compilation entrypoints for this package.
    pub(crate) targets: Vec<Target>,
}

/// One dependency declaration with its original package identity and requested features.
#[derive(Deserialize)]
pub(crate) struct Dependency {
    /// Published or workspace package name, irrespective of Cargo rename.
    pub(crate) name: String,
    /// Registry or Git source identity of this declaration, absent for local paths.
    pub(crate) source: Option<String>,
    /// Explicit Cargo dependency alias, if one was requested.
    pub(crate) rename: Option<String>,
    /// Declared Cargo version requirement.
    pub(crate) req: String,
    /// Cargo dependency kind. The normal kind is represented by null.
    pub(crate) kind: Option<String>,
    /// Absolute directory for a local dependency, absent for external sources.
    pub(crate) path: Option<PathBuf>,
    /// Target condition on a platform-specific declaration.
    pub(crate) target: Option<String>,
    /// Whether a feature must enable this dependency.
    pub(crate) optional: bool,
    /// Requested dependency features on this declaration.
    pub(crate) features: Vec<String>,
    /// Whether this declaration enables the dependency's default features.
    pub(crate) uses_default_features: bool,
}

/// One Cargo-declared library, binary, test, example, benchmark, or build script.
#[derive(Deserialize)]
pub(crate) struct Target {
    /// Exact name of the target in the Cargo declaration.
    pub(crate) name: String,
    /// Edition of this Cargo compilation entrypoint.
    pub(crate) edition: String,
    /// Target kinds as declared by Cargo.
    pub(crate) kind: Vec<String>,
    /// Compiler crate types for the target.
    pub(crate) crate_types: Vec<String>,
    /// Whether Cargo includes the target in an ordinary workspace test command.
    pub(crate) test: bool,
    /// Whether the workspace also runs a documentation test suite for this target.
    pub(crate) doctest: bool,
    /// Source file that Cargo compiles as the entrypoint.
    pub(crate) src_path: PathBuf,
}

impl Workspace {
    /// Load declarations without permitting Cargo to alter the selected lock file.
    pub(crate) fn load(root: &Path) -> AnyhowResult<Self> {
        let root = root
            .canonicalize()
            .context("Resolve the workspace directory")?;
        let output = Command::new("cargo")
            .args(["metadata", "--format-version=1", "--no-deps", "--locked"])
            .current_dir(&root)
            .output()
            .context("Inspect Cargo workspace declarations")?;
        ensure!(
            output.status.success(),
            "Cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Self::decode(root, &output.stdout)
    }

    /// Load locked declarations through the same bounded process owner as compiler analysis.
    pub(crate) fn capture(root: &Path, run: &RunContext, stem: &Path) -> AnyhowResult<Self> {
        let mut command = CommandSpec::cargo(root, Duration::from_secs(45))?;
        command.command().args([
            "metadata",
            "--locked",
            "--offline",
            "--no-deps",
            "--format-version",
            "1",
        ]);
        let outcome = command.run(run, stem, &[])?;
        outcome.require_success()?;
        let bytes = fs::read(outcome.log.context("Missing workspace metadata")?.path)?;
        let data: Declared = decode(bytes.as_slice())?;
        ensure!(
            data.packages.len() == data.workspace_members.len(),
            "Additional Cargo packages in declaration-only graph"
        );
        Self::declared(root.to_owned(), data)
    }

    /// Resolve metadata only when it proves complete membership in the requested workspace.
    fn decode(root: PathBuf, bytes: &[u8]) -> AnyhowResult<Self> {
        let report: Declared = decode(bytes).context("Invalid Cargo declarations")?;
        Self::declared(root, report)
    }

    fn declared(root: PathBuf, report: Declared) -> AnyhowResult<Self> {
        ensure!(
            report.workspace_root == root && !report.workspace_members.is_empty(),
            "Cargo returned a different or empty workspace: {}",
            report.workspace_root.display()
        );
        let expected: BTreeSet<_> = report
            .workspace_members
            .iter()
            .map(String::as_str)
            .collect();
        ensure!(
            expected.len() == report.workspace_members.len(),
            "Duplicate Cargo workspace member"
        );
        let mut found = BTreeSet::new();
        let mut members = Vec::new();
        for member in report.packages {
            if !expected.contains(member.id.as_str()) {
                continue;
            }
            ensure!(
                member.manifest_path.starts_with(&root)
                    && member
                        .manifest_path
                        .file_name()
                        .is_some_and(|name| name == "Cargo.toml")
                    && !member.targets.is_empty(),
                "Workspace member {} has no local manifest or declared target",
                member.name
            );
            ensure!(
                found.insert(member.id.clone()),
                "Duplicate Cargo package {}",
                member.id
            );
            members.push(member);
        }
        ensure!(
            found
                .iter()
                .map(String::as_str)
                .eq(expected.iter().copied()),
            "Cargo metadata omitted declared workspace members"
        );
        members.sort_by(|left, right| left.manifest_path.cmp(&right.manifest_path));
        Ok(Self { root, members })
    }

    /// Iterate members proven to belong to this workspace.
    pub(crate) fn members(&self) -> impl Iterator<Item = &Member> {
        self.members.iter()
    }

    /// Identify authored package roots from layout and membership, independent of crate names.
    pub(crate) fn first_party(&self) -> impl Iterator<Item = &Member> {
        self.members.iter().filter(|member| {
            member
                .manifest_path
                .strip_prefix(&self.root)
                .ok()
                .and_then(|path| path.components().next())
                .is_some_and(|part| part != Component::Normal("third-party".as_ref()))
        })
    }

    /// Find the most specific first-party package containing an absolute source path.
    pub(crate) fn source_owner(&self, path: &Path) -> Option<&Member> {
        self.first_party()
            .filter(|member| path.starts_with(member.root()))
            .max_by_key(|member| member.root().components().count())
    }

    /// Pair tests with the exact package directory that owns the target.
    pub(crate) fn test_targets(&self) -> impl Iterator<Item = (PathBuf, &Path)> + '_ {
        self.first_party().flat_map(|member| {
            member
                .targets
                .iter()
                .filter(|target| target.kind.iter().any(|kind| kind == "test"))
                .map(move |target| (member.root().join("tests"), target.src_path.as_path()))
        })
    }

    /// Find runtime or build dependencies on the test-only support package.
    pub(crate) fn test_support_consumers(&self) -> impl Iterator<Item = &str> {
        self.members()
            .filter(|package| {
                package.dependencies.iter().any(|edge| {
                    edge.name == "ng-gateway-test-support" && edge.kind.as_deref() != Some("dev")
                })
            })
            .map(|package| package.name.as_str())
    }
}

impl Member {
    /// Return the package's validated local manifest directory.
    pub(crate) fn root(&self) -> &Path {
        self.manifest_path.parent().unwrap_or(&self.manifest_path)
    }
}

#[cfg(test)]
mod tests {
    use super::Workspace;
    use anyhow::Result as AnyhowResult;
    use serde_json::{json, Value};
    use std::path::Path;

    fn package(root: &Path, directory: &str, id: &str, name: &str) -> Value {
        let folder = root.join(directory);
        json!({
            "id": id,
            "name": name,
            "version": "1.0.0",
            "manifest_path": folder.join("Cargo.toml"),
            "dependencies": [],
            "features":{},
            "targets": [{"name":name,"edition":"2021","test":true,"doctest":false,
                "kind": ["lib"], "crate_types": ["lib"], "src_path": folder.join("lib.rs")}]
        })
    }

    #[test]
    fn ownership_uses_membership_and_path() -> AnyhowResult<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().canonicalize()?;
        let source = serde_json::to_vec(&json!({
            "workspace_root": path,
            "workspace_members": ["internal", "vendor"],
            "packages": [
                package(&path, "engine", "internal", "renamed-engine"),
                package(&path, "third-party/sdk", "vendor", "ng-vendor-library"),
                package(&path, "detached", "non-member", "ng-non-member"),
            ]
        }))?;
        let workspace = Workspace::decode(path, &source)?;
        assert_eq!(workspace.members().count(), 2);
        assert_eq!(
            workspace
                .first_party()
                .map(|item| item.name.as_str())
                .collect::<Vec<_>>(),
            ["renamed-engine"]
        );
        Ok(())
    }

    #[test]
    fn omitted_target_switches_cannot_remove_a_compilation_unit() -> AnyhowResult<()> {
        let scratch = tempfile::tempdir()?;
        let root = scratch.path().canonicalize()?;
        let complete = package(&root, "internal", "member", "engine");
        let inspect = |member: &Value| -> AnyhowResult<Workspace> {
            let bytes = serde_json::to_vec(
                &json!({"workspace_root":root,"workspace_members":["member"],"packages":[member]}),
            )?;
            Workspace::decode(root.clone(), &bytes)
        };
        inspect(&complete)?;
        for (pointer, key) in [
            ("/targets/0", "test"),
            ("/targets/0", "doctest"),
            ("/targets/0", "name"),
            ("/targets/0", "edition"),
            ("", "version"),
            ("", "features"),
        ] {
            let mut missing = complete.clone();
            missing
                .pointer_mut(pointer)
                .and_then(Value::as_object_mut)
                .expect("registered field")
                .remove(key);
            assert!(inspect(&missing).is_err(), "Missing Cargo field {key}");
        }
        Ok(())
    }

    #[test]
    fn missing_member_is_rejected() -> AnyhowResult<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().canonicalize()?;
        let source = serde_json::to_vec(&json!({
            "workspace_root": path,
            "workspace_members": ["unreported"],
            "packages": []
        }))?;
        let failure = Workspace::decode(path, &source)
            .err()
            .ok_or_else(|| anyhow::anyhow!("An incomplete workspace was accepted"))?;
        assert!(failure
            .to_string()
            .contains("omitted declared workspace members"));
        Ok(())
    }
}
