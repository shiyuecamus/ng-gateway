//! Keep web-antd publication separate from read-only release checks.
use crate::execute;
use anyhow::Context;
use clap::Args;
use ng_gateway_ui_artifact::{UiArtifact, UiArtifactStore, UiBuildLimits};
use std::{
    path::{Path, PathBuf},
    process::Command,
};

pub(super) const STORE: &str = "ng-gateway-web/ui-dist";

#[derive(Args)]
#[command(group(clap::ArgGroup::new("action").required(true).args(["check", "build", "dist_dir"])))]
pub(super) struct Stage {
    /// Verify the selected object without building or publishing anything.
    #[arg(long)]
    check: bool,
    /// Build only @vben/web-antd from its frozen dependency graph.
    #[arg(long)]
    build: bool,
    /// Publish an existing distribution instead of invoking pnpm.
    #[arg(long)]
    dist_dir: Option<PathBuf>,
    /// UI artifact store read by both the packager and the Web runtime.
    #[arg(long, default_value = STORE)]
    out_dir: PathBuf,
}

pub(super) fn store(root: &Path, target: &Path) -> anyhow::Result<UiArtifactStore> {
    Ok(UiArtifactStore::new(
        root.join(target),
        UiBuildLimits::from_environment()?,
    )?)
}

pub(super) fn build(root: &Path, store: &UiArtifactStore) -> anyhow::Result<UiArtifact> {
    let ui = root.join("ng-gateway-ui");
    execute(
        Command::new("pnpm")
            .current_dir(&ui)
            .args(["install", "--frozen-lockfile"]),
    )?;
    execute(Command::new("pnpm").current_dir(&ui).args([
        "--filter",
        "@vben/web-antd",
        "run",
        "build",
    ]))?;
    Ok(store.publish(&ui.join("apps/web-antd/dist"))?)
}

impl Stage {
    pub(super) fn run(self, root: &Path) -> anyhow::Result<()> {
        let store = store(root, &self.out_dir)?;
        let selected = if self.check {
            store
                .current()?
                .context("UI artifact store has no selected complete tree")?
        } else if self.build {
            build(root, &store)?
        } else {
            store.publish(&root.join(self.dist_dir.context("Missing UI distribution")?))?
        };
        println!(
            "UI {}: {} files, {} content bytes",
            selected.id, selected.files, selected.content_bytes
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn check_neither_creates_nor_repairs_the_selected_store() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let check = || {
            Stage {
                check: true,
                build: false,
                dist_dir: None,
                out_dir: "store".into(),
            }
            .run(&root)
        };
        assert!(check().is_err());
        let output = root.join("store");
        assert!(!output.exists());
        let input = root.join("dist");
        fs::create_dir(&input)?;
        fs::write(input.join("index.html"), b"<html>gateway</html>")?;
        let object = store(&root, &output)?.publish(&input)?;
        let pointer = output.join("CURRENT");
        let before = fs::read(&pointer)?;
        check()?;
        fs::remove_file(object.directory.join("index.html"))?;
        assert!(check().is_err());
        assert_eq!(fs::read(pointer)?, before);
        assert!(!object.directory.join("index.html").exists());
        Ok(())
    }
}
