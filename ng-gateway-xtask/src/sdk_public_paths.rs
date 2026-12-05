//! Enforce original Rust definition paths across first-party workspace packages.

use crate::architecture::{authored, workspace::Workspace};
use anyhow::{ensure, Context, Result as AnyhowResult};
use std::{fs, path::Path};

/// Read the legacy physical source and SDK export checks from the selected Cargo workspace.
pub(crate) fn inspect(metadata: &Workspace) -> AnyhowResult<usize> {
    let mut inspected = 0;
    for member in metadata.first_party() {
        let source = member.root().join("src");
        if source.is_dir() {
            visit(&source, &mut inspected)?;
        }
    }
    ensure!(inspected > 0, "No first-party Rust sources were inspected");
    Ok(inspected)
}

/// Inspect the real module and existing macro path restrictions with file context.
fn check_source(source: &str, path: &Path) -> AnyhowResult<()> {
    let findings =
        authored::inspect_imports(source).with_context(|| format!("Inspect {}", path.display()))?;
    ensure!(
        findings
            .iter()
            .all(|finding| finding.rule_id != authored::FORWARDING_IMPORT),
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
fn visit(directory: &Path, inspected: &mut usize) -> AnyhowResult<()> {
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
    use anyhow::Result as AnyhowResult;

    #[test]
    fn only_forwarding_imports_are_rejected() -> AnyhowResult<()> {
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
