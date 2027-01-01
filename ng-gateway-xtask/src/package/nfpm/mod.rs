//! Select the nFPM executable by build host, including when packaging for a different CPU.
use super::{
    directory,
    native::{ImageKind, Target},
    regular, retired,
};
use anyhow::{ensure, Context};
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, Permissions},
    io::{self, Read},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::Command,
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
    type Error = anyhow::Error;

    fn try_from(host: Target) -> anyhow::Result<Self> {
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
    fn archive(&self, path: &Path) -> anyhow::Result<Vec<u8>> {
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

    fn download(&self, work: &Path) -> anyhow::Result<Vec<u8>> {
        let file = work.join("nfpm.tar.gz");
        let status = Command::new("curl")
            .current_dir(work)
            .args([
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
                "--output",
                "nfpm.tar.gz",
                &self.url,
            ])
            .status()
            .with_context(|| format!("Download {}", self.url))?;
        ensure!(
            status.success(),
            "Download {} failed with {status}",
            self.url
        );
        self.archive(&file)
    }

    fn stage(&self, bytes: &[u8], output: &Path) -> anyhow::Result<()> {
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

/// Install the pinned tool for the current Linux build host into a fresh directory.
pub(super) fn install(output: &Path, source: Option<&Path>) -> anyhow::Result<()> {
    let release = Distribution::try_from(Target::host()?)?;
    let output = directory(output)?;
    ensure!(
        fs::read_dir(&output)?.next().is_none(),
        "Expected an empty nFPM directory"
    );
    let work = tempfile::tempdir_in(&output)?;
    let result = (|| -> anyhow::Result<()> {
        let data = match source {
            Some(path) => release.archive(path)?,
            None => release.download(work.path())?,
        };
        release.stage(&data, &output)
    })();
    retired(result, work.close())
}

#[cfg(test)]
mod tests;
