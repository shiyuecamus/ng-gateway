//! Enforce original Rust definition paths across first-party workspace packages.

use crate::protocol_boundary::Metadata;
use anyhow::{ensure, Context, Result};
use std::{fs, path::Path};
use syn::{visit::Visit, ItemUse, Visibility};

/// Reject public and restricted re-exports in any authored production Rust module.
pub(super) fn check(root: &Path) -> Result<()> {
    let metadata = Metadata::workspace(root)?;
    let mut inspected = 0;
    for source in metadata.owned_rust_sources() {
        visit(&source, &mut inspected)?;
    }
    ensure!(inspected > 0, "No first-party Rust sources were inspected");
    println!("First-party public paths verified: {inspected} Rust files");
    Ok(())
}

/// Record a public forwarding import from the Rust syntax tree.
#[derive(Default)]
struct PublicImports {
    found: bool,
}
impl<'ast> Visit<'ast> for PublicImports {
    fn visit_item_use(&mut self, item: &'ast ItemUse) {
        self.found |= !matches!(item.vis, Visibility::Inherited);
    }
}

/// Inspect the real module and existing macro path restrictions with file context.
fn check_source(source: &str, path: &Path) -> Result<()> {
    let file =
        syn::parse_file(source).with_context(|| format!("Invalid Rust in {}", path.display()))?;
    let mut imports = PublicImports::default();
    imports.visit_file(&file);
    ensure!(
        !imports.found,
        "Public forwarding import in {}",
        path.display()
    );
    if !path
        .components()
        .any(|part| part.as_os_str() == "ng-gateway-sdk")
    {
        return Ok(());
    }
    for (line, source) in source.lines().enumerate() {
        let source = source.trim_start();
        if source.starts_with("//") || source.starts_with("/*") || source.starts_with('*') {
            continue;
        }
        ensure!(
            !source.starts_with("pub mod export")
                && !source.contains("$crate::export::")
                && !source.contains("crate::export::")
                && !source.contains("ng_gateway_sdk::export::"),
            "Synthetic export path in {}:{}",
            path.display(),
            line + 1
        );
    }
    Ok(())
}

/// Walk only the package's real source directory.
fn visit(directory: &Path, inspected: &mut usize) -> Result<()> {
    for entry in fs::read_dir(directory)
        .with_context(|| format!("Failed to list {}", directory.display()))?
    {
        let entry = entry?;
        let kind = entry.file_type()?;
        let path = entry.path();
        if kind.is_dir() {
            visit(&path, inspected)?;
        } else if kind.is_file() && path.extension().is_some_and(|extension| extension == "rs") {
            let source = fs::read_to_string(&path)
                .with_context(|| format!("Failed to read {}", path.display()))?;
            check_source(&source, &path)?;
            *inspected += 1;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_forwarding_imports_are_rejected() -> Result<()> {
        let path = Path::new("fixture.rs");
        check_source(
            "pub mod owner { pub struct Thing; } use owner::Thing;",
            path,
        )?;
        for bad in [
            "pub use owner::Thing;",
            "pub(crate)\\nuse owner::Thing;",
            "mod x { pub(super) use owner::Thing; }",
        ] {
            assert!(check_source(&bad.replace("\\n", "\n"), path).is_err());
        }
        Ok(())
    }
}
