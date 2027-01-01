//! Run the Web export in its own process and compare both generated contracts.
use crate::{execute, ToolError};
use anyhow::{ensure, Context};
use clap::Subcommand;
use std::{
    fs,
    io::{ErrorKind, Write},
    path::Path,
    process::Command,
};
use tempfile::NamedTempFile;

const SCHEMA: &str = "docs/api/openapi.v1.json";
const TYPES: &str = "ng-gateway-ui/packages/types/src/generated/openapi.d.ts";

#[derive(Subcommand, Clone, Copy)]
pub(super) enum Action {
    /// Generate both contracts before replacing any existing output.
    Export,
    /// Fail on missing or changed outputs without changing either checkout.
    Check,
}

impl Action {
    pub(super) fn run(self, root: &Path) -> anyhow::Result<()> {
        let work = tempfile::tempdir()?;
        let json = work.path().join("openapi.v1.json");
        let types = work.path().join("openapi.d.ts");
        execute(
            Command::new("cargo")
                .current_dir(root)
                .args([
                    "run",
                    "--locked",
                    "-j",
                    "2",
                    "-p",
                    "ng-gateway-web",
                    "--bin",
                    "ng-openapi-export",
                    "--",
                    "--out",
                ])
                .arg(&json),
        )
        .context("The Web exporter ng-openapi-export is required for OpenAPI generation")?;
        let schema = fs::read(&json)?;
        let document: serde_json::Value = serde_json::from_slice(&schema)?;
        ensure!(
            document["openapi"]
                .as_str()
                .is_some_and(|v| v.starts_with("3.1."))
                && document["paths"].is_object(),
            "Expected an OpenAPI 3.1 document"
        );
        execute(
            Command::new("pnpm")
                .current_dir(root)
                .args(["--dir", "ng-gateway-ui", "exec", "openapi-typescript"])
                .arg(&json)
                .arg("-o")
                .arg(&types),
        )?;
        let declarations = fs::read(types)?;
        ensure!(!declarations.is_empty(), "Empty TypeScript contract");
        self.apply(&root.join(SCHEMA), &schema)?;
        self.apply(&root.join(TYPES), &declarations)
    }

    fn apply(self, path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
        match fs::read(path) {
            Ok(previous) if previous == bytes => return Ok(()),
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        if matches!(self, Self::Check) {
            return Err(ToolError::Drift(path.to_owned()).into());
        }
        let parent = path.parent().context("Missing output directory")?;
        fs::create_dir_all(parent)?;
        let mut file = NamedTempFile::new_in(parent)?;
        file.write_all(bytes)?;
        file.persist(path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn check_detects_absence_and_drift_without_repair() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("schema.json");
        assert!(Action::Check.apply(&path, b"v1").is_err());
        assert!(!path.exists());
        Action::Export.apply(&path, b"v1")?;
        Action::Check.apply(&path, b"v1")?;
        assert!(Action::Check.apply(&path, b"v2").is_err());
        assert_eq!(fs::read(path)?, b"v1");
        Ok(())
    }
}
