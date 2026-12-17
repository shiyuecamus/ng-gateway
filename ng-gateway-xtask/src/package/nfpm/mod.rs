//! Select the nFPM executable by build host, including when packaging for a different CPU.
use super::{
    directory,
    native::{ImageKind, Target},
    regular, retired,
};
use crate::verify::execution::{CommandSpec, RunContext};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, Permissions},
    io::{self, Read},
    os::unix::fs::PermissionsExt,
    path::Path,
    time::Duration,
};
use tar::Archive;
use tempfile::NamedTempFile;

// Release checksums and the corresponding GitHub asset digests are reviewed together.
const VERSION: &str = "2.49.2";
const ARCHIVE_LIMIT: u64 = 16 * 1024 * 1024;
const EXPANDED_LIMIT: u64 = 32 * 1024 * 1024;

struct Distribution {
    host: Target,
    url: String,
    sha256: &'static str,
}

impl TryFrom<Target> for Distribution {
    type Error = AnyhowError;

    fn try_from(host: Target) -> AnyhowResult<Self> {
        let (arch, sha256) = match host {
            Target::LinuxArm => (
                "arm64",
                "c8fbda66464c76d0dff238ac6edbca5d818c14b333a10611f7dd9a492b7cefde",
            ),
            Target::LinuxIntel => (
                "x86_64",
                "494554fc9105c0bcea5c5e8e6cb9b4ac155ff5b22f27501c9e9e8d8803ca1c15",
            ),
            Target::MacArm | Target::MacIntel => anyhow::bail!("nFPM requires a Linux build host"),
        };
        let url = format!("https://github.com/goreleaser/nfpm/releases/download/v{VERSION}/nfpm_{VERSION}_Linux_{arch}.tar.gz");
        Ok(Self { host, url, sha256 })
    }
}

impl Distribution {
    /// Authenticate the same bounded bytes that the gzip reader consumes.
    fn archive(&self, path: &Path) -> AnyhowResult<Vec<u8>> {
        let file = regular(path)?;
        let size = file.metadata()?.len();
        ensure!(
            (1..=ARCHIVE_LIMIT).contains(&size),
            "Invalid nFPM archive size"
        );
        let mut bytes = Vec::with_capacity(usize::try_from(size)?);
        file.take(size + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 == size && hex::encode(Sha256::digest(&bytes)) == self.sha256,
            "Incorrect nFPM {VERSION} archive for {} at {}",
            self.host.triple(),
            path.display()
        );
        Ok(bytes)
    }

    fn download(&self, run: &RunContext, work: &Path) -> AnyhowResult<Vec<u8>> {
        let mut curl = CommandSpec::tool("curl", work, Duration::from_secs(95))?;
        curl.limit_output(ARCHIVE_LIMIT)?;
        curl.command().args([
            "--disable",
            "--fail",
            "--silent",
            "--show-error",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--location",
            "--max-redirs",
            "3",
            "--connect-timeout",
            "10",
            "--max-time",
            "90",
            "--max-filesize",
            &ARCHIVE_LIMIT.to_string(),
            &self.url,
        ]);
        let result = curl.run(run, &work.join("download"), &[])?;
        result
            .require_success()
            .with_context(|| format!("Download {}", self.url))?;
        self.archive(&result.log.context("Missing nFPM download")?.path)
    }

    fn stage(&self, bytes: &[u8], output: &Path) -> AnyhowResult<()> {
        let mut package = Archive::new(GzDecoder::new(bytes).take(EXPANDED_LIMIT));
        let mut tool = NamedTempFile::new_in(output)?;
        let mut found = false;
        for entry in package.entries()?.raw(true) {
            let mut entry = entry?;
            if entry.path_bytes() != b"nfpm".as_slice() {
                continue;
            }
            ensure!(
                !found
                    && entry.header().entry_type().is_file()
                    && entry.link_name_bytes().is_none(),
                "Duplicate or redirected nFPM executable"
            );
            ensure!(
                io::copy(&mut entry, &mut tool)? == entry.size(),
                "Truncated nFPM executable"
            );
            found = true;
        }
        ensure!(found, "No nFPM executable in {}", self.url);
        self.host.verify(tool.as_file_mut(), ImageKind::Program)?;
        tool.as_file()
            .set_permissions(Permissions::from_mode(0o500))?;
        tool.as_file().sync_all()?;
        tool.persist_noclobber(output.join("nfpm"))?;
        File::open(output)?.sync_all()?;
        Ok(())
    }
}

pub(super) fn install(run: &RunContext, output: &Path, source: Option<&Path>) -> AnyhowResult<()> {
    let release = Distribution::try_from(Target::host()?)?;
    let output = directory(output)?;
    ensure!(
        fs::read_dir(&output)?.next().is_none(),
        "Expected an empty nFPM directory"
    );
    let work = tempfile::tempdir_in(&output)?;
    let result = (|| -> AnyhowResult<()> {
        let data = match source {
            Some(path) => release.archive(path)?,
            None => release.download(run, work.path())?,
        };
        run.check_active()?;
        release.stage(&data, &output)
    })();
    retired(result, work.close())
}

#[cfg(test)]
#[path = "../../../tests/unit/packager_selection.rs"]
mod tests;
