//! Log directory utilities (server-side).
//!
//! This module provides small, reusable helpers for:
//! - scanning the runtime `logs/` directory
//! - validating log file names to prevent path traversal / ZipSlip
//!
//! # Design goals
//! - **Zero business logic**: only filesystem + validation helpers.
//! - **Safe defaults**: deny suspicious file names.
//! - **Portable**: no Actix/Web types; return `std::io` errors.

use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::Buffer,
};
use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    path::Path,
    time,
};

/// One discovered native log and its existing API display metadata.
#[derive(Debug)]
pub struct LogFileMeta {
    /// Existing lossy display basename used by the API.
    pub name: String,
    /// Physical file length from its directory metadata.
    pub size: u64,
    /// Modification milliseconds; zero keeps the existing unknown-time protection.
    pub modified_at_ms: i64,
    /// Original discovery order preserves stable ordering for equal display keys.
    pub discovery_index: usize,
    /// The exact basename is retained only when the display string cannot round-trip.
    pub native_name: Option<OsString>,
}

impl LogFileMeta {
    /// Borrow the actual filesystem identity rather than reconstructing a lossy display name.
    pub fn native_name(&self) -> &OsStr {
        self.native_name
            .as_deref()
            .unwrap_or_else(|| OsStr::new(&self.name))
    }

    /// Actual retained name backing covered by the catalog's original receipt.
    pub fn retained_name_bytes(&self) -> usize {
        self.name.capacity() + self.native_name.as_ref().map_or(0, OsString::capacity)
    }
}

/// A directory snapshot owns its metadata backing before its retained name receipt.
#[derive(Debug)]
pub struct LogDirScan {
    /// Canonical storage admits complete old-plus-new replacement peaks.
    pub files: Buffer<LogFileMeta>,
    /// Transfers name storage through cleanup or the original receiving Input DataLease.
    pub names: ByteLease,
}

impl LogDirScan {
    /// Read eligible regular files once, admitting every retained receiving allocation.
    /// Missing directories and entries disappearing during rotation retain cold-start behavior.
    pub fn read(log_dir: &Path, original: &ByteBudget) -> StdResult<Self> {
        let mut out = Self {
            files: Buffer::default(),
            names: ByteLease::new(original.clone()),
        };
        let entries = match fs::read_dir(log_dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == StdErrorKind::NotFound => return Ok(out),
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) if error.kind() == StdErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(error) if error.kind() == StdErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if !kind.is_file() {
                continue;
            }
            let native = entry.file_name();
            let display = native.to_string_lossy();
            if !looks_like_log_name(&display) || !is_safe_file_name(&display) {
                continue;
            }
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == StdErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if !metadata.is_file() {
                continue;
            }
            let modified_at_ms = metadata
                .modified()
                .ok()
                .and_then(|stamp| stamp.duration_since(time::UNIX_EPOCH).ok())
                .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
                .unwrap_or(0);
            out.push(original, &native, &display, metadata.len(), modified_at_ms)?;
        }
        Ok(out)
    }

    /// Admit the catalog slot and complete retained name storage before their factories.
    fn push(
        &mut self,
        original: &ByteBudget,
        native: &OsStr,
        display: &str,
        size: u64,
        modified_at_ms: i64,
    ) -> StdResult<()> {
        if self.files.len() == self.files.capacity() {
            let next = self
                .files
                .capacity()
                .checked_mul(2)
                .ok_or(StdErrorKind::OutOfMemory)?
                .max(4);
            self.files.try_grow_capacity(original, next)?;
        }
        let raw_bytes = if native.to_str().is_none() {
            native.as_encoded_bytes().len()
        } else {
            0
        };
        let bytes = display
            .len()
            .checked_add(raw_bytes)
            .ok_or(StdErrorKind::OutOfMemory)?;
        let mut credit = original.reserve(bytes).ok_or(StdErrorKind::OutOfMemory)?;
        let mut name = String::new();
        name.try_reserve_exact(display.len())
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if name.capacity() != display.len() {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        name.push_str(display);
        let native_name = if raw_bytes != 0 {
            let mut value = OsString::new();
            value
                .try_reserve_exact(raw_bytes)
                .map_err(|_| StdErrorKind::OutOfMemory)?;
            if value.capacity() != raw_bytes {
                return Err(StdErrorKind::OutOfMemory.into());
            }
            value.push(native);
            Some(value)
        } else {
            None
        };
        if !self.names.merge(&mut credit) {
            drop(native_name);
            drop(name);
            return Err(StdErrorKind::InvalidInput.into());
        }
        let discovery_index = self.files.len();
        self.files.try_push_with(|| LogFileMeta {
            name,
            size,
            modified_at_ms,
            discovery_index,
            native_name,
        })
    }
}

/// Visit eligible native directory entries without retaining an unrequested catalog.
/// Names use the existing lossy display key; the actual native name builds the path.
/// Rotation NotFound races may depart; other iteration/type failures propagate.
pub fn visit_allowed_logs(
    log_dir: &Path,
    mut receive: impl FnMut(&str, &OsStr) -> StdResult<()>,
) -> StdResult<usize> {
    let entries = match fs::read_dir(log_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == StdErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut count = 0usize;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == StdErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(error) if error.kind() == StdErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if !kind.is_file() {
            continue;
        }
        let native = entry.file_name();
        let display = native.to_string_lossy();
        if looks_like_log_name(&display) && is_safe_file_name(&display) {
            count = count.checked_add(1).ok_or(StdErrorKind::OutOfMemory)?;
            receive(&display, &native)?;
        }
    }
    Ok(count)
}

/// Check the existing safe-basename contract without allocating an error message.
pub fn is_safe_file_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['\0', '/', '\\'])
        && !name.contains("..")
        && !name.starts_with('.')
}

/// Whether a file name looks like our log file naming convention.
pub fn looks_like_log_name(name: &str) -> bool {
    name.contains(".log")
}

/// Whether a file name is a host log (daily or non-daily).
pub fn is_host_log_name(name: &str) -> bool {
    name == "host.log" || name.starts_with("host.log.")
}

#[cfg(test)]
mod visitor_tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use std::os::unix::ffi::OsStringExt;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    use std::{error::Error, ffi::OsString};

    #[test]
    fn scoped_visitor_preserves_safe_regular_native_names_and_missing_directory(
    ) -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        for name in [
            "host.log",
            "other.log.2026-10-28",
            ".hidden.log",
            "plain.txt",
            "bad..log",
        ] {
            fs::write(root.path().join(name), b"")?;
        }
        fs::create_dir(root.path().join("directory.log"))?;
        #[cfg(unix)]
        symlink(root.path().join("host.log"), root.path().join("link.log"))?;
        let mut names = Vec::new();
        let count = visit_allowed_logs(root.path(), |display, native| {
            assert_eq!(native.to_string_lossy(), display);
            names.push(display.to_owned());
            Ok(())
        })?;
        names.sort();
        assert_eq!(count, 2);
        assert_eq!(names, ["host.log", "other.log.2026-10-28"]);
        assert_eq!(
            visit_allowed_logs(&root.path().join("missing"), |_, _| panic!(
                "missing directory invoked receiver"
            ))?,
            0
        );
        Ok(())
    }

    fn check_native_name(native: OsString) -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        fs::write(root.path().join(&native), b"")?;
        let mut seen = false;
        assert_eq!(
            visit_allowed_logs(root.path(), |display, actual| {
                assert_eq!(display, native.to_string_lossy());
                assert_eq!(actual, native);
                seen = true;
                Ok(())
            })?,
            1
        );
        assert!(seen);
        Ok(())
    }

    #[test]
    fn preserve_unicode_log_names() -> Result<(), Box<dyn Error>> {
        check_native_name(OsString::from("native-日志.log"))
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn visitor_keeps_lossy_display_key_and_invalid_utf8_native_name() -> Result<(), Box<dyn Error>>
    {
        check_native_name(OsString::from_vec(b"native-\xff.log".to_vec()))
    }
}
