//! Build target-specific artifacts without publishing them.
use self::{native::Target, stage::Stage, version::GatewayVersion, xsd::Options};
use crate::verify::execution::RunContext;
use anyhow::{ensure, Context, Result as AnyhowResult};
use clap::Subcommand;
use std::{
    fs::{self, File, OpenOptions, Permissions},
    io::{self, ErrorKind as StdErrorKind, Read, Result as StdResult, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{self, Component, Path, PathBuf},
};

pub(crate) mod native;
mod nfpm;
pub(crate) mod stage;
pub(crate) mod version;
pub(crate) mod xsd;

const HOST: &str = "ng-gateway-bin";

/// Prevent a random private source directory in `__FILE__` diagnostics.
/// Clang takes one argument. CMake requires one quoted compiler word.
#[derive(Clone, Copy)]
pub(crate) struct MacroPrefix<'a>(&'a str);

impl<'a> TryFrom<&'a Path> for MacroPrefix<'a> {
    type Error = anyhow::Error;

    fn try_from(work: &'a Path) -> AnyhowResult<Self> {
        let path = work.to_str().context("Invalid native compilation path")?;
        // This argument is a quoted compiler word in both CMake and the generated
        // build files. It may contain spaces but cannot introduce expansions.
        ensure!(
            work.is_absolute()
                && work.file_name().is_some()
                && work
                    .components()
                    .all(|p| matches!(p, Component::RootDir | Component::Normal(_)))
                && !path.chars().any(char::is_control)
                && !path.contains(['"', '\\', '$', '`', '#', ';', '=']),
            "Invalid native compiler prefix"
        );

        Ok(Self(path))
    }
}

impl MacroPrefix<'_> {
    pub(crate) fn compiler(self) -> String {
        format!("-fmacro-prefix-map={}=.", self.0)
    }

    pub(crate) fn cmake(self) -> String {
        format!("-DCMAKE_C_FLAGS_INIT=\"{}\"", self.compiler())
    }
}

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
        #[arg(long)]
        output: PathBuf,
        /// Use an offline copy of the official archive for this build host.
        #[arg(long)]
        source_archive: Option<PathBuf>,
    },
    /// Build and validate the pinned libxml2 backend for one explicit target.
    Xsd {
        #[arg(long, value_enum)]
        target: Target,
        #[arg(long)]
        output: PathBuf,
        #[command(flatten)]
        options: Options,
    },
}

impl Action {
    /// Resolve the selected role before starting any compiler.
    pub(super) fn run(self) -> AnyhowResult<()> {
        let run = RunContext::install()?;
        match self {
            Self::Version {
                release_tag,
                target,
            } => {
                let root = crate::workspace_root()?.canonicalize()?;
                let selected = GatewayVersion::resolve(&root, &run)?;
                if let Some(tag) = release_tag {
                    selected.verify_tag(&root, &tag)?;
                }
                println!("{}", serde_json::to_string(&selected.distribution(target))?);
                Ok(())
            }
            Self::Stage(stage) => stage.publish(&run),
            Self::Nfpm {
                output,
                source_archive,
            } => nfpm::install(&run, &output, source_archive.as_deref()),
            Self::Xsd {
                target,
                output,
                options,
            } => options.install(&run, target, &output),
        }
    }
}

/// Refuse redirected ancestors before creating any missing directory.
fn directory(path: &Path) -> AnyhowResult<PathBuf> {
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
            Err(error) if error.kind() == StdErrorKind::NotFound => {
                match fs::create_dir(&at) {
                    Ok(()) => {}
                    Err(err) if err.kind() == StdErrorKind::AlreadyExists => {}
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
fn regular(path: &Path) -> AnyhowResult<File> {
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
fn write_file(path: &Path, mut source: impl Read, mode: u32) -> AnyhowResult<()> {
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
fn retired<T>(result: AnyhowResult<T>, cleanup: StdResult<()>) -> AnyhowResult<T> {
    match (result, cleanup) {
        (result, Ok(())) => result,
        (Ok(_), Err(e)) => Err(e).context("Remove temporary package inputs"),
        (Err(failure), Err(cleanup)) => {
            Err(failure).context(format!("Package cleanup also failed: {cleanup}"))
        }
    }
}
