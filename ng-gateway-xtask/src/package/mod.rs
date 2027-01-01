//! Build target-specific artifacts without publishing them.
use self::{native::Target, stage::Stage, version::GatewayVersion};
use anyhow::{ensure, Context};
use clap::Subcommand;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions, Permissions},
    io::{self, ErrorKind, Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{self, Component, Path, PathBuf},
};

pub(crate) mod native;
mod nfpm;
pub(crate) mod stage;
pub(crate) mod version;

const HOST: &str = "ng-gateway-bin";

/// Calculate the digest of an ordinary file without following a final symlink.
pub(crate) fn digest(path: &Path) -> anyhow::Result<String> {
    let mut hash = Sha256::new();
    let mut file = regular(path)?;
    let mut block = [0u8; 65536];
    loop {
        let len = file.read(&mut block)?;
        if len == 0 {
            break;
        }
        hash.update(&block[..len]);
    }
    Ok(hex::encode(hash.finalize()))
}

/// Select the artifact operation independently of the build host.
#[derive(Subcommand)]
pub(crate) enum Action {
    /// Print the selected gateway's distribution identities without publishing them.
    Version {
        /// Require an immutable product tag at the checked-out commit.
        #[arg(long)]
        release_tag: Option<String>,
        /// Restrict names to one supported package platform.
        #[arg(long, value_enum)]
        target: Option<Target>,
    },
    /// Stage the immutable output of a single locked release build.
    Stage(Stage),
    /// Prepare the verified Linux host packager in a private directory.
    Nfpm {
        /// Empty destination for the authenticated Linux executable.
        #[arg(long)]
        output: PathBuf,
        /// Use an offline copy of the official archive for this build host.
        #[arg(long)]
        source_archive: Option<PathBuf>,
    },
}

impl Action {
    /// Resolve the selected role before staging files or executing a program.
    pub(crate) fn run(self) -> anyhow::Result<()> {
        match self {
            Self::Version {
                release_tag,
                target,
            } => {
                let root = crate::workspace_root()?.canonicalize()?;
                let selected = GatewayVersion::resolve(&root)?;
                if let Some(tag) = release_tag {
                    selected.verify_tag(&root, &tag)?;
                }
                println!("{}", serde_json::to_string(&selected.distribution(target))?);
                Ok(())
            }
            Self::Stage(stage) => stage.publish(),
            Self::Nfpm {
                output,
                source_archive,
            } => nfpm::install(&output, source_archive.as_deref()),
        }
    }
}

/// Refuse redirected ancestors before creating any missing directory.
fn directory(path: &Path) -> anyhow::Result<PathBuf> {
    let full = path::absolute(path)?;
    let mut at = PathBuf::new();
    for part in full.components() {
        ensure!(
            matches!(part, Component::RootDir | Component::Normal(_)),
            "Invalid output component"
        );
        at.push(part);
        if part == Component::RootDir {
            continue;
        }
        match at.symlink_metadata() {
            Ok(meta) => ensure!(
                meta.is_dir(),
                "Redirected or non-directory path: {}",
                at.display()
            ),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                match fs::create_dir(&at) {
                    Ok(()) => {}
                    Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
                    Err(err) => return Err(err.into()),
                }
                ensure!(
                    at.symlink_metadata()?.is_dir(),
                    "Directory changed during creation"
                );
            }
            Err(error) => return Err(error.into()),
        }
    }
    ensure!(at.canonicalize()? == at, "Noncanonical product directory");
    Ok(at)
}

/// Open one input without following a symlink or blocking on an unexpected FIFO.
fn regular(path: &Path) -> anyhow::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("Open {}", path.display()))?;
    ensure!(
        file.metadata()?.is_file(),
        "Not a regular file: {}",
        path.display()
    );
    Ok(file)
}

/// Publish only fully flushed files. Respect the payload's explicit mode under any umask.
fn write_file(path: &Path, mut source: impl Read, mode: u32) -> anyhow::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    io::copy(&mut source, &mut file)?;
    file.flush()?;
    file.set_permissions(Permissions::from_mode(mode))?;
    file.sync_all()?;
    Ok(())
}

/// A build failure and a scratch retirement failure are independent facts.
fn retired<T>(result: anyhow::Result<T>, cleanup: io::Result<()>) -> anyhow::Result<T> {
    match (result, cleanup) {
        (result, Ok(())) => result,
        (Ok(_), Err(e)) => Err(e).context("Remove temporary package inputs"),
        (Err(failure), Err(cleanup)) => {
            Err(failure).context(format!("Package cleanup also failed: {cleanup}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::Cli;
    use clap::Parser;

    #[test]
    fn staging_takes_the_host_from_the_selected_cohort_only() {
        let stage = [
            "xtask",
            "package",
            "stage",
            "--cohort",
            "/release",
            "--kind",
            "full",
            "--target",
            "aarch64-apple-darwin",
            "--output",
            "/payload",
        ];
        assert!(Cli::try_parse_from(stage).is_ok());
        for option in ["--source-archive", "--cache-dir", "--cmake-toolchain"] {
            assert!(Cli::try_parse_from(stage.into_iter().chain([option, "/other"])).is_err());
        }
    }
}
