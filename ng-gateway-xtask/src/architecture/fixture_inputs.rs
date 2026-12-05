//! Keep explicitly registered Rust inputs outside workspace compilation.

use anyhow::{ensure, Context, Result as AnyhowResult};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Component, Path, PathBuf},
    process::Command,
};
use syn::{
    parse::Parser,
    punctuated::Punctuated,
    visit::{self, Visit},
    Expr, File, ItemMod, Lit, LitStr, Macro, Meta, Token,
};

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
        let output = Command::new("python3.13")
            .args(["-B", "ng-gateway-xtask/verification/fixture_inputs.py"])
            .current_dir(root)
            .output()
            .context("List actual Git-deliverable fixture inputs")?;
        ensure!(
            output.status.success(),
            "Fixture discovery failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let paths: Vec<PathBuf> = serde_json::from_slice(&output.stdout)?;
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
    use anyhow::Result as AnyhowResult;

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
