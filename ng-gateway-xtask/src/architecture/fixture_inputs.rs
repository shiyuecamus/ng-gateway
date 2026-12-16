//! Keep explicitly registered Rust inputs outside workspace compilation.

use crate::verify::{abi::digest, checkout, evidence::read_json};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File as FsFile},
    io,
    path::{Component, Path, PathBuf},
};
use syn::{
    parse::Parser,
    punctuated::Punctuated,
    visit::{self, Visit},
    Expr, File, ItemMod, Lit, LitStr, Macro, Meta, Token,
};
use toml_edit::{DocumentMut, Item};

const CASES: &str = "ng-gateway-xtask/tests/fixtures/policy";
const COMPILER: &str = "ng-gateway-xtask/semantic/tests/fixtures";
const REGISTRY: &str = "ng-gateway-xtask/verification/fixture-cases.json";

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Cargo,
    Rust,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Definition {
    kind: Kind,
    #[serde(default)]
    locked: bool,
    #[serde(default)]
    extra_inputs: BTreeSet<PathBuf>,
}

#[derive(Deserialize)]
struct Registry {
    schema_version: u32,
    policy_cases: BTreeMap<PathBuf, Definition>,
}

/// Derive the source inventory from declared cases and the actual Git-deliverable input set.
pub(crate) struct Fixtures {
    root: PathBuf,
    files: BTreeMap<PathBuf, BTreeSet<PathBuf>>,
}

fn relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path.to_str().is_some_and(|name| {
            !name.contains(['\\', '\r', '\n'])
                && name.split('/').all(|p| !matches!(p, "" | "." | ".."))
        })
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn cargo_files(
    root: &Path,
    available: &BTreeSet<PathBuf>,
    locked: bool,
) -> AnyhowResult<BTreeSet<PathBuf>> {
    let manifest = PathBuf::from("Cargo.toml");
    ensure!(available.contains(&manifest), "Missing Cargo fixture root");
    let input = fs::read_to_string(root.join(&manifest))?.parse::<DocumentMut>()?;
    let workspace = input
        .get("workspace")
        .and_then(Item::as_table_like)
        .context("Fixture needs its own workspace")?;
    let mut members = BTreeSet::new();
    if input.contains_key("package") {
        members.insert(PathBuf::new());
    }
    if let Some(paths) = workspace.get("members") {
        for token in paths.as_array().context("Invalid fixture member set")? {
            let path = PathBuf::from(token.as_str().context("Non-string workspace member")?);
            ensure!(
                relative(&path)
                    && available.contains(&path.join(&manifest))
                    && members.insert(path.clone()),
                "Missing, repeated or escaped fixture member: {}",
                path.display()
            );
        }
    }
    ensure!(!members.is_empty(), "Fixture has no own Cargo packages");
    let mut result = BTreeSet::from([manifest.clone()]);
    for member in &members {
        result.insert(member.join(&manifest));
    }
    for path in available {
        if matches!(path.to_str(), Some(".cargo/config" | ".cargo/config.toml")) {
            result.insert(path.clone());
        }
        if path.extension().is_none_or(|suffix| suffix != "rs") {
            continue;
        }
        if let Some(owner) = path
            .ancestors()
            .skip(1)
            .find(|ancestor| members.contains(*ancestor))
        {
            let name = path.strip_prefix(owner)?;
            if name == Path::new("build.rs")
                || ["src", "tests", "examples", "benches"]
                    .iter()
                    .any(|parent| name.starts_with(parent))
            {
                result.insert(path.clone());
            }
        }
    }
    if locked {
        ensure!(
            available.contains(Path::new("Cargo.lock")),
            "Missing locked fixture input"
        );
        result.insert(PathBuf::from("Cargo.lock"));
    }
    Ok(result)
}

impl Fixtures {
    pub(crate) fn read(root: &Path) -> AnyhowResult<Self> {
        let data: Registry = read_json(&root.join(REGISTRY))?;
        ensure!(
            data.schema_version == 1 && !data.policy_cases.is_empty(),
            "Unknown fixture inventory"
        );
        let listed = checkout::git(
            root,
            &[
                "ls-files",
                "--cached",
                "--others",
                "--exclude-standard",
                "-z",
                "--",
                CASES,
                COMPILER,
            ],
        )?;
        ensure!(listed.ends_with('\0'), "Incomplete fixture source set");
        let mut all = BTreeSet::new();
        for name in listed.split_terminator('\0') {
            let file = PathBuf::from(name);
            ensure!(
                relative(&file) && all.insert(file),
                "Ambiguous fixture source: {name}"
            );
        }
        let mut files = BTreeMap::new();
        let mut covered = BTreeSet::new();
        for (id, definition) in data.policy_cases.into_iter().chain([(
            PathBuf::from(COMPILER),
            Definition {
                kind: Kind::Cargo,
                locked: false,
                extra_inputs: BTreeSet::new(),
            },
        )]) {
            ensure!(relative(&id), "Invalid fixture path");
            let case = if id == Path::new(COMPILER) {
                id
            } else {
                Path::new(CASES).join(id)
            };
            let base = root.join(&case);
            let available = all
                .iter()
                .filter_map(|path| path.strip_prefix(&case).ok().map(Path::to_owned))
                .collect::<BTreeSet<_>>();
            for item in &available {
                let file = base.join(item);
                ensure!(
                    file.is_file() && file.canonicalize()? == file,
                    "Missing or redirected fixture input {}",
                    file.display()
                );
            }
            let mut selected = match definition.kind {
                Kind::Cargo => cargo_files(&base, &available, definition.locked)?,
                Kind::Rust => available
                    .iter()
                    .filter(|file| {
                        file.components().count() == 1
                            && file.extension().is_some_and(|s| s == "rs")
                    })
                    .cloned()
                    .collect(),
            };
            for extra in definition.extra_inputs {
                ensure!(
                    relative(&extra) && selected.insert(extra),
                    "Invalid extra fixture input"
                );
            }
            ensure!(
                !selected.is_empty()
                    && selected.is_subset(&available)
                    && selected.iter().all(|p| covered.insert(case.join(p)))
                    && files.insert(case.clone(), selected).is_none(),
                "Invalid fixture membership: {}",
                case.display()
            );
        }
        Ok(Self {
            root: root.to_owned(),
            files,
        })
    }

    pub(crate) fn source_hashes(&self, source: &Path) -> AnyhowResult<BTreeMap<PathBuf, String>> {
        let prefix = source.strip_prefix(&self.root)?;
        self.files
            .get(prefix)
            .context("Unregistered fixture")?
            .iter()
            .map(|item| {
                let file = source.join(item);
                ensure!(
                    file.canonicalize()? == file && file.is_file(),
                    "Redirected fixture member"
                );
                Ok((item.clone(), digest(&file)?))
            })
            .collect()
    }

    pub(crate) fn materialize(
        &self,
        source: &Path,
        dest: &Path,
    ) -> AnyhowResult<BTreeMap<PathBuf, String>> {
        let hashes = self.source_hashes(source)?;
        ensure!(
            dest.canonicalize()? == dest && dest.is_dir() && dest.read_dir()?.next().is_none(),
            "Fixture workspace must be a fresh private directory"
        );
        for (item, sha) in &hashes {
            let from = source.join(item);
            let to = dest.join(item);
            let parent = to.parent().context("Missing fixture destination")?;
            fs::create_dir_all(parent)?;
            ensure!(
                from.canonicalize()? == from && parent.canonicalize()? == parent && from.is_file(),
                "Redirected fixture input"
            );
            let mut output = FsFile::create_new(&to)?;
            io::copy(&mut FsFile::open(&from)?, &mut output)?;
            ensure!(
                digest(&to)? == *sha && digest(&from)? == *sha,
                "Fixture changed during staging"
            );
        }
        Ok(hashes)
    }
}

/// Git-deliverable Rust syntax inputs selected by an independent fixture runner.
pub(super) struct FixtureInputs {
    root: PathBuf,
    rust_sources: BTreeMap<PathBuf, String>,
}

impl FixtureInputs {
    /// Require the declared files to exist and reject an actual Cargo target among them.
    pub(super) fn load(
        root: &Path,
        git_rust_sources: &BTreeSet<PathBuf>,
        targets: &BTreeSet<PathBuf>,
    ) -> AnyhowResult<Self> {
        let registration = Fixtures::read(root)?;
        let paths = registration
            .files
            .iter()
            .flat_map(|(prefix, items)| items.iter().map(move |item| prefix.join(item)))
            .collect::<Vec<_>>();
        ensure!(!paths.is_empty(), "No fixture inputs were discovered");
        let mut seen = BTreeSet::new();
        let mut rust_sources = BTreeMap::new();
        for path in paths {
            ensure!(
                path.components()
                    .all(|part| matches!(part, Component::Normal(_)))
                    && (path.starts_with("ng-gateway-xtask/tests/fixtures/policy")
                        || path.starts_with("ng-gateway-xtask/semantic/tests/fixtures"))
                    && seen.insert(path.clone()),
                "Invalid or repeated fixture input: {}",
                path.display()
            );
            let absolute = root.join(&path);
            ensure!(
                absolute.is_file() && absolute.canonicalize()? == absolute,
                "Missing or redirected fixture input: {}",
                path.display()
            );
            if path.extension().is_some_and(|suffix| suffix == "rs") {
                ensure!(
                    git_rust_sources.contains(&path),
                    "Rust fixture input is missing from Git delivery: {}",
                    path.display()
                );
                ensure!(
                    !targets.contains(&path),
                    "Fixture is a workspace Cargo target: {}",
                    path.display()
                );
                rust_sources.insert(path, hex::encode(Sha256::digest(fs::read(absolute)?)));
            }
        }
        Ok(Self {
            root: root.into(),
            rust_sources,
        })
    }

    /// Report the registered Rust inputs and bind their bytes independently of the authored scan.
    pub(super) fn rust_sources(&self) -> &BTreeMap<PathBuf, String> {
        &self.rust_sources
    }

    /// Refuse to exclude a raw input that workspace code compiles as a module or through `include!`.
    pub(super) fn check_references(
        &self,
        file: &Path,
        package: &Path,
        crate_entry: bool,
        syntax: &File,
    ) -> AnyhowResult<()> {
        let parent = file
            .parent()
            .context("Rust input lacks a parent directory")?;
        // Rust uses the file's stem for child modules of a non-root foo.rs.
        let module_dir = if crate_entry || file.file_name().is_some_and(|name| name == "mod.rs") {
            parent.to_path_buf()
        } else {
            parent.join(file.file_stem().context("Rust input lacks a file stem")?)
        };
        let mut visitor = References {
            inputs: self,
            parent,
            package,
            module_dir,
            level: 0,
            compiled_fixture: None,
        };
        visitor.visit_file(syntax);
        if let Some(path) = visitor.compiled_fixture {
            anyhow::bail!("Workspace source compiles fixture input {}", path.display());
        }
        Ok(())
    }
}

struct References<'a> {
    inputs: &'a FixtureInputs,
    parent: &'a Path,
    package: &'a Path,
    module_dir: PathBuf,
    level: usize,
    compiled_fixture: Option<PathBuf>,
}

impl References<'_> {
    fn check(&mut self, path: PathBuf) {
        if let Ok(absolute) = path.canonicalize() {
            if let Ok(relative) = absolute.strip_prefix(&self.inputs.root) {
                if self.inputs.rust_sources.contains_key(relative) {
                    self.compiled_fixture = Some(relative.into());
                }
            }
        }
    }

    fn path_attribute(&mut self, base: &Path, meta: &Meta) {
        match meta {
            Meta::NameValue(name) if name.path.is_ident("path") => {
                if let Some(path) = file_argument(&name.value, self.package) {
                    self.check(base.join(path));
                }
            }
            Meta::List(list) if list.path.is_ident("cfg_attr") => {
                if let Ok(arguments) =
                    Punctuated::<Meta, Token![,]>::parse_terminated.parse2(list.tokens.clone())
                {
                    for argument in arguments.iter().skip(1) {
                        self.path_attribute(base, argument);
                    }
                }
            }
            _ => {}
        }
    }
}

impl<'ast> Visit<'ast> for References<'_> {
    fn visit_item_mod(&mut self, module: &'ast ItemMod) {
        let base = if self.level == 0 {
            self.parent.to_path_buf()
        } else {
            self.module_dir.clone()
        };
        for attribute in &module.attrs {
            self.path_attribute(&base, &attribute.meta);
        }
        let name = module.ident.to_string();
        let name = name.strip_prefix("r#").unwrap_or(&name);
        if module.content.is_none() {
            if !module
                .attrs
                .iter()
                .any(|attribute| attribute.path().is_ident("path"))
            {
                self.check(self.module_dir.join(format!("{name}.rs")));
                self.check(self.module_dir.join(name).join("mod.rs"));
            }
        } else {
            self.module_dir.push(name);
            self.level += 1;
            visit::visit_item_mod(self, module);
            self.level -= 1;
            self.module_dir.pop();
        }
    }

    fn visit_macro(&mut self, invocation: &'ast Macro) {
        // The string/byte forms deliver data, so only Rust's source form reaches the module tree.
        if invocation
            .path
            .segments
            .last()
            .is_some_and(|name| name.ident == "include")
        {
            if let Ok(argument) = syn::parse2::<Expr>(invocation.tokens.clone()) {
                if let Some(path) = file_argument(&argument, self.package) {
                    self.check(self.parent.join(path));
                }
            }
        }
    }
}

fn file_argument(argument: &Expr, package: &Path) -> Option<String> {
    match argument {
        Expr::Lit(value) => match &value.lit {
            Lit::Str(path) => Some(path.value()),
            _ => None,
        },
        Expr::Macro(value) if value.mac.path.is_ident("concat") => {
            let values = Punctuated::<Expr, Token![,]>::parse_terminated
                .parse2(value.mac.tokens.clone())
                .ok()?;
            values
                .iter()
                .map(|value| file_argument(value, package))
                .collect()
        }
        Expr::Macro(value) if value.mac.path.is_ident("env") => {
            let name = syn::parse2::<LitStr>(value.mac.tokens.clone()).ok()?;
            if name.value() == "CARGO_MANIFEST_DIR" {
                return package.to_str().map(str::to_owned);
            }
            None
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn declared_members_missing_from_git_cannot_disappear_from_a_fixture() -> AnyhowResult<()> {
        let dir = tempfile::tempdir()?;
        let manifest = PathBuf::from("Cargo.toml");
        fs::write(
            dir.path().join(&manifest),
            "[workspace]\nmembers=['models','store','absent']\n",
        )?;
        let files = BTreeSet::from([
            manifest,
            PathBuf::from("models/Cargo.toml"),
            PathBuf::from("store/Cargo.toml"),
        ]);
        assert!(cargo_files(dir.path(), &files, false)
            .unwrap_err()
            .to_string()
            .contains("absent"));
        Ok(())
    }

    #[test]
    fn registered_inputs_preserve_the_original_inventory_and_add_the_graph_controls(
    ) -> AnyhowResult<()> {
        let root = crate::workspace_root()?;
        let inventory = Fixtures::read(&root)?;
        let graph = Path::new(CASES).join("AR001/graph");
        let mut names = Vec::new();
        let mut added = BTreeSet::new();
        for (case, files) in &inventory.files {
            for file in files {
                if *case == graph
                    && ["tool", "product", "peer", "bench"]
                        .iter()
                        .any(|d| file.starts_with(d))
                {
                    added.insert(file.clone());
                } else {
                    names.push(format!("{}\n", case.join(file).display()));
                }
            }
        }
        names.sort();
        assert_eq!(names.len(), 153);
        assert_eq!(
            hex::encode(Sha256::digest(names.concat())),
            "4526234b7c30b6bfb5ebec6adb5f9259d2bd0aa6a3d677d3d35461bdb0b7a2a0"
        );
        assert_eq!(added.len(), 10);
        let dest = tempfile::tempdir()?;
        let copy = dest.path().canonicalize()?;
        let files = inventory.materialize(&root.join(CASES).join("RS006/compiler"), &copy)?;
        assert_eq!(files.len(), 2);
        assert!(inventory
            .materialize(&root.join(CASES).join("RS006/compiler"), &copy)
            .is_err());
        Ok(())
    }

    #[test]
    fn fixture_text_remains_data_and_compiled_imports_are_refused() -> AnyhowResult<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let fixture = PathBuf::from("sample.rs");
        fs::write(root.join(&fixture), "pub const EXAMPLE: u8 = 1;")?;
        let inputs = FixtureInputs {
            root: root.clone(),
            rust_sources: BTreeMap::from([(fixture, String::new())]),
        };
        let file = root.join("lib.rs");
        for (source, accepted) in [
            ("const TEXT: &str = include_str!(\"sample.rs\");", true),
            ("const TEXT: &[u8] = include_bytes!(\"sample.rs\");", true),
            ("include!(\"sample.rs\");", false),
            (
                "include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/sample.rs\"));",
                false,
            ),
            ("#[path=\"sample.rs\"] mod example;", false),
            ("#[cfg_attr(test, path=\"sample.rs\")] mod example;", false),
            ("mod sample;", false),
        ] {
            let syntax = syn::parse_file(source)?;
            assert_eq!(
                inputs.check_references(&file, &root, true, &syntax).is_ok(),
                accepted,
                "{source}"
            );
        }
        Ok(())
    }
}
