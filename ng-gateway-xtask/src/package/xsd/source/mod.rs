//! Acquire only the locked GNOME source and unpack it inside fresh scratch.
use super::{Options, RELEASE};
use crate::{
    package::{directory, regular},
    verify::execution::{CommandSpec, RunContext},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use lzma_rust2::XzReader;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, ErrorKind as StdErrorKind, Read, Seek, Write},
    path::{Path, PathBuf},
    str,
    time::Duration,
};
use tar::{Archive, EntryType};
use tempfile::NamedTempFile;

pub(super) const SOURCE_SHA256: &str =
    "98087fd181d9070724f3fbc65c7377db03038eb92bd882374daff44940138821";
const COMPRESSED_LIMIT: u64 = 8 * 1024 * 1024;
const UNPACKED_LIMIT: u64 = 256 * 1024 * 1024;
const MAX_ENTRIES: usize = 16_000;
const XZ_MEMORY_KIB: u32 = 128 * 1024;

/// Verify before admitting the same bytes to the decoder or the shared cache.
fn checked_bytes(path: &Path) -> AnyhowResult<Vec<u8>> {
    let file = regular(path)?;
    let expected = file.metadata()?.len();
    ensure!(
        expected <= COMPRESSED_LIMIT,
        "XSD source archive exceeds size limit"
    );
    let mut bytes = Vec::with_capacity(expected as usize);
    file.take(COMPRESSED_LIMIT + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == expected,
        "Archive size changed while reading"
    );
    ensure!(
        hex::encode(Sha256::digest(&bytes)) == SOURCE_SHA256,
        "XSD backend source digest mismatch"
    );
    Ok(bytes)
}

/// A replaceable source path is never reopened for extraction.
fn snapshot(path: &Path, destination: &Path) -> AnyhowResult<File> {
    let bytes = checked_bytes(path)?;
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(destination)?;
    file.write_all(&bytes)?;
    file.rewind()?;
    Ok(file)
}

/// Only the two member kinds in the pinned distribution are accepted. Inspect
/// raw headers so extended metadata cannot allocate before the entry limit.
fn extract(input: impl Read, root: &Path) -> AnyhowResult<()> {
    let mut archive = Archive::new(input);
    let selected = RELEASE.folder();
    let mut names = BTreeSet::new();
    let mut total = 0u64;
    for item in archive.entries()?.raw(true) {
        let mut entry = item?;
        let kind = entry.header().entry_type();
        ensure!(
            matches!(kind, EntryType::Directory | EntryType::Regular)
                && entry.link_name_bytes().is_none(),
            "Unsupported libxml2 archive entry"
        );
        let raw = entry.path_bytes();
        let name = str::from_utf8(&raw)?;
        let name = if kind == EntryType::Directory {
            name.strip_suffix('/').unwrap_or(name)
        } else {
            name
        };
        ensure!(
            !name.contains('\\')
                && name.split('/').next() == Some(selected.as_str())
                && name
                    .split('/')
                    .all(|component| !matches!(component, "" | "." | ".."))
                && names.len() < MAX_ENTRIES
                && names.insert(name.to_owned()),
            "Invalid, duplicate or excessive archive path: {name}"
        );
        let size = entry.size();
        total = total.checked_add(size).context("Archive size overflow")?;
        ensure!(
            total <= UNPACKED_LIMIT,
            "Expanded libxml2 archive exceeds byte limit"
        );
        let path = root.join(name);
        if kind == EntryType::Directory {
            ensure!(size == 0, "Nonempty directory entry");
            fs::create_dir_all(path)?;
        } else {
            fs::create_dir_all(path.parent().context("Missing archive parent")?)?;
            let mut file = File::create_new(path)?;
            ensure!(
                io::copy(&mut entry, &mut file)? == size,
                "Truncated libxml2 source member"
            );
        }
    }
    ensure!(!names.is_empty() && total > 0, "Empty source archive");
    // The tar iterator consumed the first zero header. Finish the second one
    // and the XZ checksum; reject appended data or excessive padding.
    let mut rest = archive.into_inner().take(1024 * 1024 + 1);
    let mut padding = Vec::new();
    rest.read_to_end(&mut padding)?;
    ensure!(
        (512..=1024 * 1024).contains(&padding.len())
            && padding.len().is_multiple_of(512)
            && padding.iter().all(|&value| value == 0),
        "Missing tar terminator or trailing data"
    );
    Ok(())
}

impl Options {
    /// A corrupt explicit archive or cache entry stops the build before a download.
    pub(super) fn source(
        &self,
        run: &RunContext,
        work: &Path,
        cache: &Path,
    ) -> AnyhowResult<PathBuf> {
        let private = work.join(RELEASE.archive());
        let selected = if let Some(explicit) = &self.source_archive {
            snapshot(explicit, &private)?
        } else {
            let cache = directory(self.cache_dir.as_deref().unwrap_or(cache))?;
            let file = cache.join(RELEASE.archive());
            match file.symlink_metadata() {
                Ok(_) => snapshot(&file, &private)?,
                Err(e) if e.kind() == StdErrorKind::NotFound => {
                    let mut spec = CommandSpec::tool("curl", work, Duration::from_secs(35))?;
                    spec.limit_output(COMPRESSED_LIMIT)?;
                    spec.command().args([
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
                        "30",
                        "--max-filesize",
                        "8388608",
                        &RELEASE.url(),
                    ]);
                    let outcome = spec.run(run, &work.join("download"), &[])?;
                    outcome.require_success()?;
                    let mut source = snapshot(
                        &outcome.log.context("Missing GNOME archive")?.path,
                        &private,
                    )?;
                    let mut staged = NamedTempFile::new_in(&cache)?;
                    io::copy(&mut source, &mut staged)?;
                    staged.as_file().sync_all()?;
                    match staged.persist_noclobber(&file) {
                        Ok(_) => File::open(&cache)?.sync_all()?,
                        Err(err) if err.error.kind() == StdErrorKind::AlreadyExists => {
                            checked_bytes(&file)?;
                        }
                        Err(err) => return Err(err.into()),
                    }
                    source.rewind()?;
                    source
                }
                Err(e) => return Err(e.into()),
            }
        };
        let reader = XzReader::new_mem_limit(BufReader::new(selected), false, XZ_MEMORY_KIB);
        extract(reader, work)?;
        Ok(work.join(RELEASE.folder()))
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/validator_source.rs"]
mod tests;
