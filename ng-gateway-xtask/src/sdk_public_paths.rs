//! Enforce one defining module for every public SDK type and generated macro dependency.

use anyhow::{ensure, Context, Result};
use std::{fs, path::Path};

pub(super) fn check(root: &Path) -> Result<()> {
    let source = root.join("ng-gateway-sdk/src");
    let mut inspected = 0;
    visit(&source, &mut inspected)?;
    ensure!(inspected > 0, "No SDK source files were inspected");
    println!("SDK public paths verified: {inspected} Rust files");
    Ok(())
}

fn visit(directory: &Path, inspected: &mut usize) -> Result<()> {
    for entry in fs::read_dir(directory)
        .with_context(|| format!("Failed to list {}", directory.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            visit(&path, inspected)?;
            continue;
        }
        if path.extension().is_none_or(|extension| extension != "rs") {
            continue;
        }
        *inspected += 1;
        let source = fs::read_to_string(&path)
            .with_context(|| format!("Failed to read {}", path.display()))?;
        for (line_number, line) in source.lines().enumerate() {
            let code = line.trim_start();
            if code.starts_with("//") || code.starts_with("/*") || code.starts_with('*') {
                continue;
            }
            ensure!(
                !code.starts_with("pub use ")
                    && !code.starts_with("pub(crate) use ")
                    && !code.starts_with("pub(super) use ")
                    && !code.starts_with("pub mod export")
                    && !code.contains("$crate::export::")
                    && !code.contains("crate::export::")
                    && !code.contains("ng_gateway_sdk::export::"),
                "SDK public path alias or macro export in {}:{}",
                path.display(),
                line_number + 1
            );
        }
    }
    Ok(())
}
