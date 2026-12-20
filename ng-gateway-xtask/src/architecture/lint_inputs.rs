//! Inspect project-owned Cargo lint declarations and compiler flag settings.

use super::{workspace::Workspace, Severity};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    ops::Range,
    path::{Path, PathBuf},
};
use toml_edit::{Document, Item};

const RULE: &str = "RS006";

#[derive(Serialize)]
pub(super) struct Report {
    files_sha256: BTreeMap<PathBuf, String>,
    workspace_lint_inheritors: BTreeMap<PathBuf, Vec<String>>,
    findings: Vec<Finding>,
}

#[derive(Debug, Eq, PartialEq, Serialize)]
struct Finding {
    file: PathBuf,
    rule_id: &'static str,
    severity: Severity,
    scope: String,
    line: usize,
    column: usize,
    byte_start: usize,
    byte_end: usize,
    setting: String,
    reason: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    argument: Option<usize>,
}

struct Input {
    path: PathBuf,
    contents: Document<String>,
}

struct Argument<'a> {
    value: &'a str,
    span: Range<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Level {
    Allow,
    ForceWarn,
    Cap,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Suppression {
    pub(super) index: usize,
    pub(super) setting: String,
}

impl Report {
    /// Only active diagnostics contribute to the independent family inventory.
    pub(super) fn diagnostics(&self) -> impl Iterator<Item = (&'static str, Severity)> + '_ {
        self.findings.iter().map(|row| (row.rule_id, row.severity))
    }

    /// Read each project workspace's authored manifests and applicable local Cargo config files.
    pub(super) fn inspect(
        root: &Path,
        product: &Workspace,
        tool: &Workspace,
        protected_lints: &BTreeSet<String>,
    ) -> AnyhowResult<Self> {
        let mut report = Self {
            files_sha256: BTreeMap::new(),
            workspace_lint_inheritors: BTreeMap::new(),
            findings: Vec::new(),
        };
        for (workspace_root, workspace) in [
            (root.to_path_buf(), product),
            (root.join("ng-gateway-xtask/semantic"), tool),
        ] {
            report.inspect_workspace(root, &workspace_root, workspace, protected_lints)?;
        }
        report.findings.sort_unstable_by(|left, right| {
            (&left.file, left.byte_start, &left.scope, left.argument).cmp(&(
                &right.file,
                right.byte_start,
                &right.scope,
                right.argument,
            ))
        });
        Ok(report)
    }

    pub(super) fn write_text(&self, mut output: impl Write) -> AnyhowResult<()> {
        writeln!(
            output,
            "Cargo lint declarations: {} inputs, {} findings",
            self.files_sha256.len(),
            self.findings.len()
        )?;
        for finding in &self.findings {
            writeln!(
                output,
                "{}:{}:{} {} {} {} {}",
                finding.file.display(),
                finding.line,
                finding.column,
                finding.rule_id,
                finding.severity,
                finding.scope,
                finding.setting
            )?;
        }
        Ok(())
    }

    fn inspect_workspace(
        &mut self,
        root: &Path,
        workspace_root: &Path,
        workspace: &Workspace,
        protected_lints: &BTreeSet<String>,
    ) -> AnyhowResult<()> {
        let manifest_path = workspace_root.join("Cargo.toml");
        let manifest = self.read(root, &manifest_path)?;
        if let Some(lints) = manifest
            .contents
            .get("workspace")
            .and_then(|item| item.get("lints"))
        {
            manifest.inspect_lints(
                lints,
                "workspace.lints",
                protected_lints,
                &mut self.findings,
            )?;
        }
        let mut inheritors = Vec::new();
        for member in workspace.first_party() {
            let local = if member.manifest_path == manifest_path {
                None
            } else {
                Some(self.read(root, &member.manifest_path)?)
            };
            let owner = local.as_ref().unwrap_or(&manifest);
            let Some(lints) = owner.contents.get("lints") else {
                continue;
            };
            if lints.get("workspace").and_then(Item::as_bool) == Some(true) {
                inheritors.push(member.name.clone());
            } else {
                owner.inspect_lints(lints, &member.name, protected_lints, &mut self.findings)?;
            }
        }
        if !inheritors.is_empty() {
            self.workspace_lint_inheritors
                .insert(manifest.path, inheritors);
        }
        let cargo = workspace_root.join(".cargo");
        // Cargo prefers the extensionless config when both names exist.
        let legacy = cargo.join("config");
        let config = if legacy.try_exists()? {
            legacy
        } else {
            cargo.join("config.toml")
        };
        if config.try_exists()? {
            self.read(root, &config)?
                .inspect_config(protected_lints, &mut self.findings)?;
        }
        Ok(())
    }

    fn read(&mut self, root: &Path, path: &Path) -> AnyhowResult<Input> {
        ensure!(
            path.canonicalize()? == path,
            "Aliased Cargo input: {}",
            path.display()
        );
        let relative = path.strip_prefix(root)?.to_path_buf();
        let source =
            fs::read_to_string(path).with_context(|| format!("Read {}", path.display()))?;
        self.files_sha256.insert(
            relative.clone(),
            hex::encode(Sha256::digest(source.as_bytes())),
        );
        let contents = Document::parse(source)
            .with_context(|| format!("Parse project Cargo input {}", path.display()))?;
        Ok(Input {
            path: relative,
            contents,
        })
    }
}

impl Input {
    fn inspect_lints(
        &self,
        lints: &Item,
        package: &str,
        protected_lints: &BTreeSet<String>,
        findings: &mut Vec<Finding>,
    ) -> AnyhowResult<()> {
        for tool in ["rust", "clippy"] {
            let Some(table) = lints.get(tool) else {
                continue;
            };
            let table = table
                .as_table_like()
                .context("Cargo lint target must be a table")?;
            for (name, definition) in table.iter() {
                let level = definition.get("level").unwrap_or(definition);
                let name = if tool == "clippy" {
                    format!("clippy::{name}")
                } else {
                    name.to_owned()
                };
                if level.as_str() == Some("allow") && protected(&name, protected_lints) {
                    findings.push(self.finding(
                        package,
                        format!("--allow={name}"),
                        level.span(),
                        None,
                    )?);
                }
            }
        }
        Ok(())
    }

    fn inspect_config(
        &self,
        protected_lints: &BTreeSet<String>,
        findings: &mut Vec<Finding>,
    ) -> AnyhowResult<()> {
        if let Some(build) = self.contents.get("build") {
            if let Some(warnings) = build
                .get("warnings")
                .filter(|setting| setting.as_str() == Some("allow"))
            {
                findings.push(self.finding(
                    "build",
                    "warnings=allow".to_owned(),
                    warnings.span(),
                    None,
                )?);
            }
            self.inspect_flags("build", build, protected_lints, findings)?;
        }
        if let Some(targets) = self.contents.get("target") {
            let targets = targets
                .as_table_like()
                .context("Cargo target settings must be a table")?;
            for (name, entry) in targets.iter() {
                self.inspect_flags(&format!("target.{name}"), entry, protected_lints, findings)?;
            }
        }
        Ok(())
    }

    fn inspect_flags(
        &self,
        scope: &str,
        table: &Item,
        protected_lints: &BTreeSet<String>,
        findings: &mut Vec<Finding>,
    ) -> AnyhowResult<()> {
        for key in ["rustflags", "rustdocflags"] {
            let Some(setting) = table.get(key) else {
                continue;
            };
            let scope = format!("{scope}.{key}");
            let arguments = arguments(setting)?;
            for suppression in suppressions(arguments.iter().map(|arg| arg.value), protected_lints)?
            {
                findings.push(self.finding(
                    &scope,
                    suppression.setting,
                    Some(arguments[suppression.index].span.clone()),
                    Some(suppression.index),
                )?);
            }
        }
        Ok(())
    }

    fn finding(
        &self,
        scope: &str,
        setting: String,
        range: Option<Range<usize>>,
        argument: Option<usize>,
    ) -> AnyhowResult<Finding> {
        let range = range.context("Cargo lint setting lacks source offsets")?;
        let prefix = self
            .contents
            .raw()
            .get(..range.start)
            .context("Invalid Cargo lint span")?;
        let line = 1 + prefix.bytes().filter(|byte| *byte == b'\n').count();
        let column = prefix
            .rsplit_once('\n')
            .map_or(prefix, |(_, line)| line)
            .chars()
            .count();
        Ok(Finding {
            file: self.path.clone(),
            rule_id: RULE,
            severity: Severity::Hard,
            scope: scope.to_owned(),
            line,
            column,
            byte_start: range.start,
            byte_end: range.end,
            setting,
            reason: "Configured level can suppress a required Rust or Clippy diagnostic",
            argument,
        })
    }
}

pub(super) fn suppressions<'a>(
    arguments: impl Iterator<Item = &'a str>,
    protected_lints: &BTreeSet<String>,
) -> AnyhowResult<Vec<Suppression>> {
    let mut result = Vec::new();
    let mut remaining = arguments.enumerate();
    while let Some((index, value)) = remaining.next() {
        if value == "--" {
            break;
        }
        let Some((level, attached)) = lint_option(value) else {
            continue;
        };
        let name = match attached {
            Some(value) => value,
            None => {
                remaining
                    .next()
                    .context("Compiler lint flag is missing its value")?
                    .1
            }
        };
        let option = match level {
            Level::Allow if protected(name, protected_lints) => "allow",
            Level::ForceWarn if protected(name, protected_lints) => "force-warn",
            Level::Cap if matches!(name, "allow" | "warn") => "cap-lints",
            _ => continue,
        };
        result.push(Suppression {
            index,
            setting: format!("--{option}={name}"),
        });
    }
    Ok(result)
}

fn protected(name: &str, protected_lints: &BTreeSet<String>) -> bool {
    name.starts_with("clippy::") || protected_lints.contains(&name.replace('-', "_"))
}

fn arguments(setting: &Item) -> AnyhowResult<Vec<Argument<'_>>> {
    if let Some(value) = setting.as_str() {
        let span = setting
            .span()
            .context("Cargo compiler flags lack source offsets")?;
        return Ok(value
            .split_whitespace()
            .map(|value| Argument {
                value,
                span: span.clone(),
            })
            .collect());
    }
    let array = setting
        .as_array()
        .context("Cargo flags must be a string or string array")?;
    array
        .iter()
        .map(|item| {
            let value = item
                .as_str()
                .context("Cargo compiler flag must be a string")?;
            let span = item
                .span()
                .context("Cargo compiler flag lacks source offsets")?;
            Ok(Argument { value, span })
        })
        .collect()
}

fn lint_option(argument: &str) -> Option<(Level, Option<&str>)> {
    for (name, level) in [
        ("--allow", Level::Allow),
        ("--force-warn", Level::ForceWarn),
        ("--cap-lints", Level::Cap),
    ] {
        if let Some(suffix) = argument.strip_prefix(name) {
            if suffix.is_empty() {
                return Some((level, None));
            }
            if let Some(value) = suffix.strip_prefix('=') {
                return Some((level, Some(value)));
            }
        }
    }
    // These rustc short switches take no value and can precede A in a cluster.
    let value = argument
        .strip_prefix('-')?
        .trim_start_matches(['v', 'g', 'O'])
        .strip_prefix('A')?;
    Some((Level::Allow, (!value.is_empty()).then_some(value)))
}

#[cfg(test)]
mod tests {

    use super::*;
    use anyhow::Result as AnyhowResult;
    use std::process::Command;

    #[test]
    fn compiled_cargo_lint_settings_match_exact_source_coordinates() -> AnyhowResult<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/policy/RS006/declared");
        for path in [
            "Cargo.toml",
            "inherited/Cargo.toml",
            "local/Cargo.toml",
            "inherited/src/lib.rs",
            "local/src/lib.rs",
            ".cargo/config.toml",
        ] {
            let destination = root.join(path);
            fs::create_dir_all(destination.parent().context("fixture parent is missing")?)?;
            fs::write(destination, fs::read(fixture.join(path))?)?;
        }
        cargo(&root, &["generate-lockfile", "--offline"])?;
        let invoked = cargo(
            &root,
            &[
                "clippy",
                "--workspace",
                "--locked",
                "--offline",
                "-v",
                "--",
                "-D",
                "warnings",
            ],
        )?;
        if cfg!(unix) {
            assert!(
                invoked.contains("-vAunused-variables") && invoked.contains("--cap-lints=warn")
            );
        }

        let unused = BTreeSet::from_iter(
            [
                "dead_code",
                "unused",
                "unused_imports",
                "unused_variables",
                "warnings",
            ]
            .map(str::to_owned),
        );
        let workspace = Workspace::load(&root)?;
        let mut report = Report {
            files_sha256: BTreeMap::new(),
            workspace_lint_inheritors: BTreeMap::new(),
            findings: Vec::new(),
        };
        report.inspect_workspace(&root, &root, &workspace, &unused)?;
        assert_eq!(
            report
                .workspace_lint_inheritors
                .get(Path::new("Cargo.toml")),
            Some(&vec!["lint-inherited".to_owned()])
        );
        let mut actual = Vec::new();
        for finding in &report.findings {
            assert_eq!(finding.rule_id, RULE);
            assert_eq!(finding.severity, Severity::Hard);
            let source = fs::read_to_string(root.join(&finding.file))?;
            let excerpt = &source[finding.byte_start..finding.byte_end];
            actual.push((
                finding.file.clone(),
                finding.scope.clone(),
                finding.setting.clone(),
                excerpt.to_owned(),
                finding.argument,
            ));
        }
        actual.sort_unstable();
        let mut expected: Vec<_> =
            serde_json::from_slice(&fs::read(fixture.join("expected.json"))?)?;
        expected.sort_unstable();
        assert_eq!(actual, expected);

        for path in [root.join("Cargo.toml"), root.join("local/Cargo.toml")] {
            fs::write(
                &path,
                fs::read_to_string(&path)?.replace("\"allow\"", "\"deny\""),
            )?;
        }
        fs::write(
            root.join("inherited/src/lib.rs"),
            "pub fn count() -> usize { 3 }\n",
        )?;
        fs::write(
            root.join("local/src/lib.rs"),
            "pub fn enabled() -> bool { true }\n",
        )?;
        // The extensionless file supersedes the rejected file for the next real Cargo invocation.
        fs::write(
            root.join(".cargo/config"),
            "[build]\nwarnings = \"deny\"\nrustflags = [\"-C\", \"opt-level=1\", \"--cap-lints=forbid\"]\n",
        )?;
        cargo(
            &root,
            &[
                "clippy",
                "--workspace",
                "--locked",
                "--offline",
                "--",
                "-D",
                "warnings",
            ],
        )?;
        let mut accepted = Report {
            files_sha256: BTreeMap::new(),
            workspace_lint_inheritors: BTreeMap::new(),
            findings: Vec::new(),
        };
        let workspace = Workspace::load(&root)?;
        accepted.inspect_workspace(&root, &root, &workspace, &unused)?;
        assert!(accepted.findings.is_empty(), "{:?}", accepted.findings);
        assert!(accepted
            .files_sha256
            .contains_key(Path::new(".cargo/config")));
        assert!(!accepted
            .files_sha256
            .contains_key(Path::new(".cargo/config.toml")));
        Ok(())
    }

    fn cargo(root: &Path, arguments: &[&str]) -> AnyhowResult<String> {
        let output = Command::new("cargo")
            .args(arguments)
            .current_dir(root)
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("CARGO_BUILD_WARNINGS")
            .env("CARGO_TARGET_DIR", root.join("target"))
            .output()?;
        let stderr = String::from_utf8(output.stderr)?;
        ensure!(output.status.success(), "{stderr}");
        Ok(stderr)
    }
}
