//! Verification scratch is owned for exactly one invocation.
use super::CommandSpec;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    fs::{self, OpenOptions, Permissions},
    io::ErrorKind as StdErrorKind,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};
use tempfile::{Builder, TempDir};

/// Couple immutable final outputs with the compiler cache selected by the owner.
pub(crate) struct CargoRoots {
    pub(crate) products: PathBuf,
    pub(crate) intermediates: PathBuf,
}

impl CargoRoots {
    /// A case may borrow its own suite's compiler cache but not another case's output.
    pub(crate) fn select(products: PathBuf, intermediates: PathBuf) -> AnyhowResult<Self> {
        for path in [&products, &intermediates] {
            ensure!(
                path.is_absolute() && path.canonicalize()? == *path && path.is_dir(),
                "Redirected Cargo build root"
            );
        }
        ensure!(
            products != intermediates,
            "Cargo final and intermediate directories must be distinct"
        );
        Ok(Self {
            products,
            intermediates,
        })
    }

    /// Both environment variables matter. CLI output selection alone does not isolate rustc.
    pub(crate) fn configure(&self, command: &mut CommandSpec) {
        command
            .command()
            .env("CARGO_TARGET_DIR", &self.products)
            .env("CARGO_BUILD_BUILD_DIR", &self.intermediates);
    }

    pub(crate) fn verify(&self, terminal: &Value) -> AnyhowResult<()> {
        ensure!(
            terminal["target"] == json!(self.products)
                && terminal["cargo_build_dir"] == json!(self.intermediates)
                && self.products.canonicalize()? == self.products
                && self.intermediates.canonicalize()? == self.intermediates,
            "Different Cargo output or baseline intermediate directory"
        );
        Ok(())
    }
}

/// Check Cargo's original coordination files without creating new locks or
/// holding one across the Cargo command that needs it.
fn available(target: &Path) -> AnyhowResult<()> {
    for profile in ["debug", "release"] {
        let dir = target.join(profile);
        if dir.is_symlink() {
            anyhow::bail!("Redirected Cargo profile: {}", dir.display());
        }
        for name in [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"] {
            let path = dir.join(name);
            let lock = match OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&path)
            {
                Ok(file) => file,
                Err(e) if e.kind() == StdErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(e).with_context(|| format!("Inspect Cargo lock {}", path.display()))
                }
            };
            ensure!(
                lock.metadata()?.is_file(),
                "Unexpected Cargo lock: {}",
                path.display()
            );
            lock.try_lock()
                .with_context(|| format!("Cargo target is busy: {}", path.display()))?;
        }
    }
    Ok(())
}

/// A capture can only be lent to a job below the validated target root.
pub(crate) struct Scratch {
    directory: TempDir,
    target: PathBuf,
}

impl Scratch {
    /// Create a fresh job root after refusing an active compiler.
    pub(crate) fn new(target: &Path) -> AnyhowResult<Self> {
        fs::create_dir_all(target)?;
        ensure!(
            target.is_absolute() && target.canonicalize()? == target,
            "Invalid verification target"
        );
        available(target)?;
        let directory = Builder::new()
            .prefix("verification-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(target)?;
        Ok(Self {
            directory,
            target: target.to_owned(),
        })
    }

    /// Distinct commands must never share log files, even when names repeat.
    pub(crate) fn capture(&self, role: &str) -> AnyhowResult<PathBuf> {
        ensure!(
            !role.is_empty()
                && role.starts_with(|c: char| c.is_ascii_lowercase())
                && role
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'),
            "Invalid verification role"
        );
        let parent = self.directory.path();
        ensure!(
            parent.parent() == Some(&self.target) && parent.canonicalize()? == parent,
            "Current verification output escaped the build target"
        );
        let root = Builder::new()
            .prefix(&format!("{role}-"))
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(parent)?;
        // The outer TempDir now owns this capture until the final replay finishes.
        Ok(root.keep())
    }

    /// The caller must record failures, including those that follow a command error.
    pub(crate) fn close(self) -> AnyhowResult<()> {
        self.directory
            .close()
            .context("Retire verification scratch")
    }
}

#[cfg(test)]
mod tests {
    use super::{CargoRoots, Scratch};
    use anyhow::Result as AnyhowResult;
    use serde_json::json;
    use std::{
        fs::{self, File},
        os::unix::fs::symlink,
    };

    /// R067. The comparator borrows the suite cache across all workloads.
    #[test]
    fn compiler_cache_stays_with_the_measurement_owner() -> AnyhowResult<()> {
        let owner = tempfile::tempdir()?;
        let root = owner.path().canonicalize()?;
        let scope = root.join("zero");
        let products = scope.join("zero-rules/baseline-target");
        let cache = root.join("baseline-build-cache");
        fs::create_dir_all(&products)?;
        fs::create_dir(&cache)?;
        let chosen = CargoRoots::select(products.clone(), cache.clone())?;
        chosen.verify(&json!({"target":products,"cargo_build_dir":cache}))?;
        for invalid in [
            json!({"target":products}),
            json!({"target":products,"cargo_build_dir":scope.join("baseline-build-cache")}),
        ] {
            assert!(chosen.verify(&invalid).is_err());
        }
        Ok(())
    }

    /// R005, R051. Cold, warm and shared runs retain independent captures until release.
    #[test]
    fn captures_are_isolated_and_owned_until_replay_finishes() -> AnyhowResult<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let target = root.join("cargo");
        for mode in ["cold", "warm", "shared"] {
            if mode == "warm" {
                fs::create_dir_all(target.join("release/deps"))?;
            }
            let run = Scratch::new(&target)?;
            let first = run.capture(mode)?;
            let raw = first.join("case.log");
            fs::write(&raw, "completed case\n")?;
            let second = run.capture(mode)?;
            assert_ne!(first, second);
            assert_eq!(fs::read_to_string(&raw)?, "completed case\n");
            assert!(run.capture("../outside").is_err());
            run.close()?;
            assert!(!first.exists() && !second.exists());
        }
        let alias = root.join("alias");
        symlink(&target, &alias)?;
        assert!(Scratch::new(&alias).is_err());
        Ok(())
    }

    /// R056. Refuse the original busy target before creating any worker.
    #[test]
    fn every_cargo_coordination_lock_prevents_worker_admission() -> AnyhowResult<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().canonicalize()?;
        for profile in ["debug", "release"] {
            fs::create_dir(target.join(profile))?;
            for name in [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"] {
                let file = File::create_new(target.join(profile).join(name))?;
                file.try_lock()?;
                let failure = Scratch::new(&target)
                    .err()
                    .ok_or_else(|| anyhow::anyhow!("Expected contention"))?;
                assert!(failure.to_string().contains("target is busy"), "{failure}");
                file.unlock()?;
                Scratch::new(&target)?.close()?;
            }
        }
        Ok(())
    }
}
