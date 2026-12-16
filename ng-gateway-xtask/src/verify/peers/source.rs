//! Acquire immutable upstream sources and execute their builds in disposable directories.
use crate::verify::{
    abi::digest,
    execution::{CommandSpec, ProcessOutcome, RunContext},
    receipts,
    terminal::ExitPolicy,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::{self, File, Permissions},
    io::{self, Read},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    str,
    time::Duration,
};
use tar::{Archive, EntryType};

/// The exact upstream object is selected by the compiled protocol owner.
#[derive(Clone, Copy, Serialize)]
pub(in crate::verify) struct Pin {
    pub(in crate::verify) repository: &'static str,
    pub(in crate::verify) commit: &'static str,
}

#[derive(Deserialize, Serialize)]
pub(in crate::verify) struct Step {
    pub(super) name: String,
    #[serde(flatten)]
    pub(super) terminal: ProcessOutcome,
}

impl Step {
    /// Verify the recorded programs in order, including the actual wait facts and streams.
    pub(in crate::verify) fn verify(steps: &[Self], expected: &[&str]) -> AnyhowResult<()> {
        ensure!(
            steps
                .iter()
                .map(|s| s.name.as_str())
                .eq(expected.iter().copied()),
            "Missing, reordered or extra reference build steps"
        );
        for (index, step) in steps.iter().enumerate() {
            let stem = format!("{index}-{}", step.name);
            step.terminal
                .confirmed_exit(Path::new(&stem), ExitPolicy::Command)
                .with_context(|| format!("Invalid reference build step {stem}"))?;
            ensure!(
                step.terminal
                    .argv
                    .first()
                    .is_some_and(|s| Path::new(s).is_absolute()),
                "Missing or relative build tool at {stem}"
            );
        }
        Ok(())
    }
}

/// All raw streams stay under the caller's temporary owner.
pub(in crate::verify) struct Build<'a> {
    pub(in crate::verify) work: &'a Path,
    pub(in crate::verify) run: &'a RunContext,
    pub(in crate::verify) steps: Vec<Step>,
}

impl<'a> Build<'a> {
    pub(in crate::verify) fn new(work: &'a Path, run: &'a RunContext) -> AnyhowResult<Self> {
        ensure!(
            work.is_absolute() && work.canonicalize()? == work && work.is_dir(),
            "Unowned peer build directory"
        );
        fs::create_dir(work.join("steps"))?;
        Ok(Self {
            work,
            run,
            steps: Vec::new(),
        })
    }

    /// A failed command keeps its own signal, diagnostics and cleanup result.
    pub(in crate::verify) fn execute(
        &mut self,
        label: &str,
        spec: CommandSpec,
    ) -> AnyhowResult<PathBuf> {
        self.run.check_active()?;
        ensure!(
            !label.is_empty()
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "Invalid peer command identity"
        );
        let stem = self
            .work
            .join("steps")
            .join(format!("{}-{label}", self.steps.len()));
        let terminal = spec.run(self.run, &stem, &[])?;
        let step = Step {
            name: label.into(),
            terminal,
        };
        let saved = receipts::terminal(&stem.with_extension("json"), &serde_json::to_value(&step)?);
        if let Err(primary) = step.terminal.require_success() {
            return match saved {
                Ok(()) => Err(primary).context(format!("Reference operation {label}")),
                Err(secondary) => Err(primary).context(format!(
                    "Reference operation {label} could not save a terminal: {secondary:#}"
                )),
            };
        }
        saved?;
        let (output, _) = step.terminal.original_logs(&stem)?;
        let path = output.path.clone();
        self.steps.push(step);
        self.run.check_active()?;
        Ok(path)
    }

    pub(in crate::verify) fn tool(
        &mut self,
        dir: &Path,
        label: &str,
        tool: &str,
        args: &[&str],
        timeout: Duration,
    ) -> AnyhowResult<PathBuf> {
        let mut spec = CommandSpec::tool(tool, dir, timeout)?;
        spec.command().args(args);
        self.execute(label, spec)
    }

    /// Do not import filters, alternate objects, credentials or hooks from a developer's checkout.
    pub(in crate::verify) fn git(
        &mut self,
        root: &Path,
        verb: &str,
        args: &[&str],
    ) -> AnyhowResult<PathBuf> {
        let timeout = if verb == "fetch" {
            Duration::from_secs(240)
        } else {
            Duration::from_secs(60)
        };
        let mut command = CommandSpec::tool("git", root, timeout)?;
        command
            .command()
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ALLOW_PROTOCOL", "https")
            .env(
                "GIT_CEILING_DIRECTORIES",
                root.parent().context("No parent for source")?,
            )
            .args(["--no-replace-objects", "--no-optional-locks", verb])
            .args(args);
        self.execute(verb, command)
    }

    pub(in crate::verify) fn fetch(&mut self, pin: Pin) -> AnyhowResult<GitArchive> {
        let root = self.work.join("upstream");
        fs::create_dir(&root)?;
        self.git(&root, "init", &["--quiet"])?;
        self.git(
            &root,
            "fetch",
            &[
                "--quiet",
                "--no-tags",
                "--depth=1",
                pin.repository,
                pin.commit,
            ],
        )?;
        self.git(&root, "checkout", &["--quiet", "--detach", "FETCH_HEAD"])?;
        self.archive(&root, pin)
    }

    pub(in crate::verify) fn archive(&mut self, root: &Path, pin: Pin) -> AnyhowResult<GitArchive> {
        self.verify_checkout(root, pin)?;
        let path = self.git(root, "archive", &["--format=tar", pin.commit])?;
        let sha256 = digest(&path)?;
        Ok(GitArchive {
            root: root.to_owned(),
            pin,
            path,
            sha256,
        })
    }

    fn verify_checkout(&mut self, root: &Path, pin: Pin) -> AnyhowResult<()> {
        ensure!(
            root.canonicalize()? == root && root.is_dir(),
            "Redirected reference checkout"
        );
        let directory = fs::read_to_string(self.git(root, "rev-parse", &["--show-toplevel"])?)?;
        let commit =
            fs::read_to_string(self.git(root, "rev-parse", &["--verify", "HEAD^{commit}"])?)?;
        let status = self.git(
            root,
            "status",
            &[
                "--porcelain=v1",
                "--untracked-files=all",
                "--ignore-submodules=none",
            ],
        )?;
        ensure!(
            Path::new(directory.trim_end()) == root
                && commit.trim_end() == pin.commit
                && status.metadata()?.len() == 0,
            "Wrong or dirty reference source at {}",
            root.display()
        );
        Ok(())
    }

    pub(in crate::verify) fn apply(
        &mut self,
        copy: &Path,
        patch: &Path,
        expected: &str,
    ) -> AnyhowResult<()> {
        ensure!(
            copy.starts_with(self.work)
                && copy.canonicalize()? == copy
                && !copy.starts_with(self.work.join("upstream"))
                && !copy.join(".git").try_exists()?,
            "Cannot patch an upstream checkout"
        );
        let sealed = patch.to_str().context("Non-Unicode qualification patch")?;
        for verify in [true, false] {
            ensure!(
                patch.is_file() && patch.canonicalize()? == patch && digest(patch)? == expected,
                "Qualification patch replaced"
            );
            let mut flags = vec!["--no-index"];
            if verify {
                flags.push("--check");
            }
            flags.extend(["--", sealed]);
            self.git(copy, "apply", &flags)?;
        }
        ensure!(
            digest(patch)? == expected,
            "Qualification patch changed during application"
        );
        Ok(())
    }

    /// Stream large archives into an exclusive workspace path. Never trust user curl configuration.
    pub(in crate::verify) fn download(
        &mut self,
        url: &str,
        name: &str,
        limit: u64,
    ) -> AnyhowResult<PathBuf> {
        let path = self.work.join(name);
        ensure!(
            url.starts_with("https://")
                && !url.split('/').nth(2).unwrap_or_default().contains('@')
                && path.parent() == Some(self.work)
                && !path.try_exists()?
                && !path.is_symlink(),
            "Invalid peer download"
        );
        let mut command = CommandSpec::tool("curl", self.work, Duration::from_secs(770))?;
        command
            .command()
            .args([
                "--disable",
                "--proto",
                "=https",
                "--proto-redir",
                "=https",
                "--retry",
                "2",
                "--silent",
                "--show-error",
                "--fail",
                "--location",
                "--max-time",
                "240",
                "--max-filesize",
            ])
            .arg(limit.to_string())
            .arg("--output")
            .arg(&path)
            .arg(url);
        self.execute("download", command)?;
        let info = path.symlink_metadata()?;
        ensure!(
            info.is_file() && (1..=limit).contains(&info.len()) && path.canonicalize()? == path,
            "Invalid downloaded archive"
        );
        Ok(path)
    }
}

pub(in crate::verify) struct GitArchive {
    root: PathBuf,
    pub(in crate::verify) pin: Pin,
    path: PathBuf,
    pub(in crate::verify) sha256: String,
}

impl GitArchive {
    pub(in crate::verify) fn stage(&self, dest: &Path) -> AnyhowResult<()> {
        ensure!(
            !dest.starts_with(&self.root) && digest(&self.path)? == self.sha256,
            "Changed peer archive or unsafe stage"
        );
        extract(File::open(&self.path)?, dest, Some(self.pin.commit))?;
        ensure!(
            digest(&self.path)? == self.sha256,
            "Peer archive changed during unpack"
        );
        Ok(())
    }
    pub(in crate::verify) fn original(&self) -> &Path {
        &self.root
    }
    pub(in crate::verify) fn recheck(&self, build: &mut Build<'_>) -> AnyhowResult<()> {
        build.verify_checkout(&self.root, self.pin)?;
        ensure!(
            digest(&self.path)? == self.sha256,
            "Changed upstream archive"
        );
        Ok(())
    }
}

/// Upstream tarballs allow only relative, unique files and directories. A Git pax comment must
/// name the exact commit. Byte limits apply to expanded metadata as well as extracted content.
pub(in crate::verify) fn extract(
    reader: impl Read,
    dest: &Path,
    commit: Option<&str>,
) -> AnyhowResult<()> {
    const MAX_ENTRIES: usize = 32_768;
    const PADDING: usize = 1024 * 1024;
    const TAR_BLOCK: usize = 512;
    let max_bytes = if commit.is_some() {
        64 * 1024 * 1024
    } else {
        1024 * 1024 * 1024
    };
    ensure!(
        dest.parent()
            .is_some_and(|parent| parent.canonicalize().ok().as_deref() == Some(parent)),
        "Redirected reference destination"
    );
    fs::create_dir(dest)?;
    let mut archive = Archive::new(reader.take(max_bytes + 1));
    let mut names = BTreeSet::new();
    let mut content = 0_u64;
    let mut comment = false;
    for (i, item) in archive.entries()?.enumerate() {
        ensure!(i < MAX_ENTRIES, "Excessive reference archive entries");
        let mut entry = item?;
        let kind = entry.header().entry_type();
        if kind == EntryType::XGlobalHeader && i == 0 {
            let sha = commit.context("Unexpected global archive header")?;
            ensure!(entry.size() == 52, "Unexpected Git comment length");
            let mut text = String::new();
            entry.read_to_string(&mut text)?;
            ensure!(
                text == format!("52 comment={sha}\n"),
                "Mismatched archive commit"
            );
            comment = true;
            continue;
        }
        ensure!(
            matches!(kind, EntryType::Directory | EntryType::Regular)
                && entry.link_name_bytes().is_none(),
            "No linked, sparse or special members in a reference"
        );
        let raw = entry.path_bytes();
        let relative = str::from_utf8(&raw)?;
        if matches!(relative, "." | "./") && kind.is_dir() && i == 0 && entry.size() == 0 {
            continue;
        }
        let name = relative.strip_prefix("./").unwrap_or(relative);
        let name = if kind.is_dir() {
            name.strip_suffix('/').unwrap_or(name)
        } else {
            name
        };
        ensure!(
            !name.contains('\\')
                && !name.chars().any(char::is_control)
                && name
                    .split('/')
                    .all(|part| !matches!(part, "" | "." | "..")
                        && !part.eq_ignore_ascii_case(".git"))
                && names.insert(name.to_lowercase()),
            "Unsafe or repeated archive path {name}"
        );
        let path = dest.join(name);
        let size = entry.size();
        content = content.checked_add(size).context("Archive byte overflow")?;
        ensure!(
            content <= max_bytes,
            "Excessive decompressed reference input"
        );
        if kind.is_dir() {
            ensure!(size == 0, "Unexpected directory payload");
            fs::create_dir_all(path)?;
        } else {
            fs::create_dir_all(path.parent().context("Missing archive parent")?)?;
            let mut output = File::create_new(&path)?;
            let mode = if entry.header().mode()? & 0o111 != 0 {
                0o700
            } else {
                0o600
            };
            ensure!(
                io::copy(&mut entry, &mut output)? == size,
                "Truncated peer file"
            );
            output.set_permissions(Permissions::from_mode(mode))?;
        }
    }
    let mut input = archive.into_inner();
    let mut padding = Vec::new();
    (&mut input)
        .take((PADDING + 1) as u64)
        .read_to_end(&mut padding)?;
    ensure!(
        input.limit() > 0
            && content > 0
            && comment == commit.is_some()
            && (TAR_BLOCK..=PADDING).contains(&padding.len())
            && padding.len().is_multiple_of(TAR_BLOCK)
            && padding.iter().all(|&b| b == 0),
        "Missing commit, truncated archive or trailing records"
    );
    Ok(())
}

/// Bind a regular file to a pinned digest before use and after the private build.
pub(in crate::verify) fn verify_file(path: &Path, expected: &str) -> AnyhowResult<()> {
    ensure!(
        path.is_file() && path.canonicalize()? == path && digest(path)? == expected,
        "Mismatched reference member {}",
        path.display()
    );
    Ok(())
}
