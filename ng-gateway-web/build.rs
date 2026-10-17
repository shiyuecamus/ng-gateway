//! Build script for `ng-gateway-web`.
//!
//! This crate supports an optional `ui-embedded` feature which embeds a pre-built
//! `ui-dist.zip` into the binary.
//!
//! In normal development workflows, `ui-dist.zip` may not exist until you run
//! `cargo xtask build` (UI build is ON by default; use `--without-ui` to skip).
//!
//! To keep `cargo check/clippy --all-features` working in all environments,
//! embedded builds retain `${OUT_DIR}/ui-dist.zip`:
//! - Complete source bytes replace the output only when content changes.
//! - A missing source uses the existing empty-placeholder contract.
//! - Non-embedded builds neither watch nor copy the optional archive.
//!
//! Runtime behavior:
//! - If the placeholder is embedded (feature enabled without a real zip),
//!   the server will return a clear error when trying to load embedded assets.

use std::{
    env, fs,
    io::{self, Read, Seek, SeekFrom},
    path::Path,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=build.rs");
    if env::var_os("CARGO_FEATURE_UI_EMBEDDED").is_none() {
        return Ok(());
    }
    let manifest_dir = env::var("CARGO_MANIFEST_DIR")?;
    let out_dir = env::var("OUT_DIR")?;

    let src_zip = Path::new(&manifest_dir).join("ui-dist.zip");
    let out_zip = Path::new(&out_dir).join("ui-dist.zip");

    let input_root = fs::canonicalize(&manifest_dir)?;
    if fs::canonicalize(&out_dir)?.starts_with(&input_root) {
        return Err("embedded UI Cargo output must be outside its watched package".into());
    }
    // The existing parent detects creation/deletion, including when no archive
    // exists. An absent rerun-if-changed path would rebuild on every no-op.
    println!("cargo:rerun-if-changed={}", input_root.display());
    update_archive(&src_zip, &out_zip)?;
    Ok(())
}

/// Retain identical embedded bytes; failures never erase the last complete output.
fn update_archive(source: &Path, output: &Path) -> io::Result<()> {
    let mut input = match fs::symlink_metadata(source) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "UI archive source must be a regular file",
            ));
        }
        Ok(_) => Some(fs::File::open(source)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let length = match &input {
        Some(file) => file.metadata()?.len(),
        None => 0,
    };
    let existing = match fs::File::open(output) {
        Ok(file) => Some(file),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    if let Some(mut existing) = existing {
        if existing.metadata()?.len() == length {
            if let Some(input) = input.as_mut() {
                let mut left = [0_u8; 64 * 1024];
                let mut right = [0_u8; 64 * 1024];
                let mut same = true;
                loop {
                    let count = input.read(&mut left)?;
                    if count == 0 {
                        break;
                    }
                    existing.read_exact(&mut right[..count])?;
                    if left[..count] != right[..count] {
                        same = false;
                        break;
                    }
                }
                if same {
                    return Ok(());
                }
            } else {
                return Ok(());
            }
        }
    }
    // OUT_DIR is not a watched source parent. A same-directory rename preserves
    // the prior complete output until the new copy is flushed and closed.
    let pending = output.with_extension("zip.pending");
    let result = (|| {
        let mut replacement = fs::File::create(&pending)?;
        if let Some(input) = input.as_mut() {
            input.seek(SeekFrom::Start(0))?;
            io::copy(input, &mut replacement)?;
        }
        replacement.sync_all()?;
        drop(replacement);
        fs::rename(&pending, output)
    })();
    if result.is_err() {
        match fs::remove_file(&pending) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!(
                    "embedded UI update failed: {result:?}; pending-file cleanup failed: {error}"
                ),
                ))
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::{AtomicU64, Ordering},
        time::{Duration, UNIX_EPOCH},
    };

    static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

    struct Directory(std::path::PathBuf);

    impl Directory {
        fn new() -> io::Result<Self> {
            let path = env::temp_dir().join(format!(
                "ng-ui-embed-{}-{}",
                std::process::id(),
                NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path)?;
            Ok(Self(path))
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            if let Err(error) = fs::remove_dir_all(&self.0) {
                eprintln!("Failed to clean embedded UI test directory: {error}");
            }
        }
    }

    #[test]
    fn absent_created_changed_deleted_archives_keep_exact_bytes_and_noop_timestamp(
    ) -> io::Result<()> {
        let directory = Directory::new()?;
        let source = directory.0.join("source.zip");
        let output = directory.0.join("embedded.zip");
        update_archive(&source, &output)?;
        assert_eq!(fs::metadata(&output)?.len(), 0);
        let timestamp = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        fs::File::open(&output)?.set_times(fs::FileTimes::new().set_modified(timestamp))?;
        let before = fs::metadata(&output)?.modified()?;
        update_archive(&source, &output)?;
        assert_eq!(fs::metadata(&output)?.modified()?, before);
        fs::write(&source, b"source-v1")?;
        update_archive(&source, &output)?;
        assert_eq!(fs::read(&output)?, b"source-v1");
        fs::File::open(&output)?.set_times(fs::FileTimes::new().set_modified(timestamp))?;
        let before = fs::metadata(&output)?.modified()?;
        update_archive(&source, &output)?;
        assert_eq!(fs::metadata(&output)?.modified()?, before);
        fs::write(&source, b"source-v2")?;
        update_archive(&source, &output)?;
        assert_eq!(fs::read(&output)?, b"source-v2");
        fs::remove_file(&source)?;
        update_archive(&source, &output)?;
        assert_eq!(fs::metadata(&output)?.len(), 0);
        assert!(!output.with_extension("zip.pending").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn invalid_source_preserves_complete_embedded_output() -> io::Result<()> {
        let directory = Directory::new()?;
        let source = directory.0.join("source.zip");
        let output = directory.0.join("embedded.zip");
        fs::write(&source, b"valid-source")?;
        update_archive(&source, &output)?;
        let before = fs::metadata(&output)?.modified()?;
        fs::remove_file(&source)?;
        std::os::unix::fs::symlink(&output, &source)?;
        assert_eq!(
            update_archive(&source, &output)
                .err()
                .ok_or_else(|| io::Error::other("symlink accepted"))?
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(fs::read(&output)?, b"valid-source");
        assert_eq!(fs::metadata(&output)?.modified()?, before);
        assert!(!output.with_extension("zip.pending").exists());
        Ok(())
    }

    #[test]
    fn same_length_change_after_multiple_buffers_updates_the_full_output() -> io::Result<()> {
        let directory = Directory::new()?;
        let source = directory.0.join("source.zip");
        let output = directory.0.join("embedded.zip");
        let mut data = vec![b'a'; 150_000];
        fs::write(&source, &data)?;
        update_archive(&source, &output)?;
        data[140_000] = b'b';
        fs::write(&source, &data)?;
        update_archive(&source, &output)?;
        assert_eq!(fs::read(output)?, data);
        Ok(())
    }
}
