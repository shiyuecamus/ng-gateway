//! Serialize immutable terminals and two-generation display summaries on the same volume.
use super::evidence::{decode_value, read_json, unchanged};
use anyhow::{ensure, Context, Result as AnyhowResult};
use rustix::{
    fs::{openat, renameat, renameat_with, unlinkat, AtFlags, Mode, OFlags, RenameFlags},
    io::Errno,
};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;
use std::{
    ffi::OsStr,
    fs::{File, OpenOptions},
    io::{self, BufReader, BufWriter, Error as IoError, Read, Result as StdResult, Seek, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};
use uuid::Uuid;

pub(crate) const SUMMARY_LIMIT: u64 = 20 * 1024 * 1024;
pub(super) const PLATFORM_RESULT: &str = "result.json";

/// Reject oversized input as it is written. The temporary file is never a terminal.
struct Staging<'a> {
    directory: &'a File,
    name: String,
    file: Summary<File>,
}

/// Both a staged original and a redirected CLI result include every framing byte.
struct Summary<W> {
    sink: W,
    remaining: u64,
}

impl<W> Summary<W> {
    fn new(sink: W) -> Self {
        Self {
            sink,
            remaining: SUMMARY_LIMIT,
        }
    }
}

impl<W: Write> Write for Summary<W> {
    fn write(&mut self, buf: &[u8]) -> StdResult<usize> {
        if buf.len() as u64 > self.remaining {
            return Err(IoError::other("Oversized qualification summary"));
        }
        let n = self.sink.write(buf)?;
        self.remaining -= n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> StdResult<()> {
        self.sink.flush()
    }
}

/// Both preflight and publication require exactly one complete document.
fn validate(file: &File, bytes: u64) -> AnyhowResult<()> {
    ensure!(
        (1..=SUMMARY_LIMIT).contains(&bytes),
        "Empty or oversized result"
    );
    let mut stream = file.take(bytes + 1);
    decode_value(BufReader::new(&mut stream))?;
    ensure!(
        stream.limit() == 1 && file.metadata()?.len() == bytes,
        "Staged record changed"
    );
    Ok(())
}

impl<'a> Staging<'a> {
    /// Retain a directory descriptor for staging, validation and publication.
    fn create(directory: &'a File) -> AnyhowResult<Self> {
        let name = format!(".pending-{}", Uuid::new_v4());
        let fd = openat(
            directory,
            name.as_str(),
            OFlags::CREATE | OFlags::EXCL | OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::RUSR | Mode::WUSR,
        )?;
        Ok(Self {
            directory,
            name,
            file: Summary::new(File::from(fd)),
        })
    }

    /// Validate the exact staged record before rotating any previously valid output.
    fn seal(&mut self) -> AnyhowResult<()> {
        self.file.flush()?;
        self.file.sink.sync_all()?;
        self.file.sink.rewind()?;
        validate(&self.file.sink, SUMMARY_LIMIT - self.file.remaining)
    }

    /// Each rename is atomic. Failure after publishing the backup leaves a
    /// complete current record, possibly identical to the previous record.
    fn publish(&self, name: &OsStr, replace: bool) -> AnyhowResult<()> {
        let source = self.name.as_str();
        if replace {
            renameat(self.directory, source, self.directory, name)?;
        } else {
            renameat_with(
                self.directory,
                source,
                self.directory,
                name,
                RenameFlags::NOREPLACE,
            )?;
        }
        self.directory.sync_all()?;
        let published = File::from(openat(
            self.directory,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let old = self.file.sink.metadata()?;
        let current = published.metadata()?;
        ensure!(
            current.is_file()
                && (old.dev(), old.ino(), old.len())
                    == (current.dev(), current.ino(), current.len()),
            "Published record replaced before readback"
        );
        Ok(())
    }

    /// Cleanup errors must accompany the originating failure.
    fn finish(self, result: AnyhowResult<()>) -> AnyhowResult<()> {
        if result.is_ok() {
            return result;
        }
        match unlinkat(self.directory, self.name.as_str(), AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => result,
            Err(error) => result.context(format!("Could not retire staging file: {error}")),
        }
    }
}

fn open_directory(parent: &Path) -> AnyhowResult<File> {
    ensure!(
        parent.canonicalize()? == parent,
        "Redirected result directory"
    );
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(parent)
        .with_context(|| format!("Open result directory {}", parent.display()))
}

/// One owner holds the directory through capture, atomic publication and any readback.
fn locked<T>(directory: File, write: impl FnOnce(&File) -> AnyhowResult<T>) -> AnyhowResult<T> {
    directory.try_lock().context("Result directory is busy")?;
    // The lock belongs to the open file description. A concurrent spawn can
    // retain a duplicate until exec, so closing this descriptor is insufficient.
    let published = write(&directory);
    match (published, directory.unlock()) {
        (result, Ok(())) => result,
        (Ok(_), Err(error)) => Err(error).context("Release result directory lock"),
        (Err(original), Err(unlock)) => {
            Err(original).context(format!("Could not release result directory lock: {unlock}"))
        }
    }
}

/// Refuse a blocked or redirected rolling destination before starting expensive work.
/// Publication still acquires its own lock and validates the actual files.
pub(super) fn check_destination(path: &Path) -> AnyhowResult<()> {
    ensure!(
        path.file_name() == Some(OsStr::new("current-results.json")),
        "Unexpected result path"
    );
    let dir = path.parent().context("No result directory")?;
    locked(open_directory(dir)?, |directory| {
        for name in ["current-results.json", "previous-results.json"] {
            match openat(
                directory,
                name,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOFOLLOW,
                Mode::empty(),
            ) {
                Ok(fd) => {
                    let file = File::from(fd);
                    let metadata = file.metadata()?;
                    ensure!(
                        metadata.is_file() && metadata.len() <= SUMMARY_LIMIT,
                        "Invalid result destination {name}"
                    );
                    if name == "current-results.json" {
                        validate(&file, metadata.len())
                            .context("The current result cannot be rotated")?;
                        unchanged(path, &metadata)?;
                    }
                }
                Err(Errno::NOENT) => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("Check result destination {name}"))
                }
            }
        }
        Ok(())
    })
}

/// Only the two existing rolling names allow replacement.
fn publish_locked(directory: &File, name: &OsStr, row: &impl Serialize) -> AnyhowResult<()> {
    let mut staging = Staging::create(directory)?;
    let result = (|| -> AnyhowResult<()> {
        {
            let mut stream = BufWriter::new(&mut staging.file);
            serde_json::to_writer(&mut stream, row)?;
            stream.flush()?;
        }
        staging.seal()?;
        let previous = match name.to_str() {
            Some("current-results.json") => Some("previous-results.json"),
            Some("current-summary.json") => Some("previous-summary.json"),
            _ => None,
        };
        if let Some(previous) = previous {
            let old = openat(
                directory,
                name,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOFOLLOW,
                Mode::empty(),
            );
            match old {
                Ok(fd) => {
                    let old = File::from(fd);
                    ensure!(
                        old.metadata()?.is_file() && old.metadata()?.len() <= SUMMARY_LIMIT,
                        "Invalid current summary"
                    );
                    let mut backup = Staging::create(directory)?;
                    let result = (|| -> AnyhowResult<()> {
                        io::copy(&mut old.take(SUMMARY_LIMIT + 1), &mut backup.file)?;
                        backup.seal()?;
                        backup.publish(OsStr::new(previous), true)
                    })();
                    backup.finish(result)?;
                }
                Err(Errno::NOENT) => {}
                Err(error) => return Err(error.into()),
            }
        }
        staging.publish(name, previous.is_some())
    })();
    staging.finish(result)
}

/// Capture one installation result in its exclusively reserved directory.
pub(super) fn single_result<T: Serialize + DeserializeOwned + PartialEq>(
    output: &Path,
    capture: impl FnOnce() -> AnyhowResult<T>,
) -> AnyhowResult<T> {
    locked(open_directory(output)?, |directory| {
        let original = directory.metadata()?;
        let check_directory = || -> AnyhowResult<()> {
            let current = output.symlink_metadata()?;
            ensure!(
                current.is_dir()
                    && output.canonicalize()? == output
                    && (current.dev(), current.ino()) == (original.dev(), original.ino()),
                "Platform result directory changed during capture"
            );
            Ok(())
        };
        let require_empty = || -> AnyhowResult<()> {
            check_directory()?;
            ensure!(
                output.read_dir()?.next().is_none(),
                "Expected an empty platform result directory"
            );
            Ok(())
        };
        require_empty()?;
        let result = capture()?;
        require_empty()?;
        let path = output.join(PLATFORM_RESULT);
        publish_locked(directory, OsStr::new(PLATFORM_RESULT), &result)
            .with_context(|| format!("Publish platform result {}", path.display()))?;
        check_directory()?;
        let readback = read_json(&path)?;
        let mut entries = output.read_dir()?;
        let only = entries
            .next()
            .transpose()?
            .context("Lost platform result")?;
        ensure!(
            only.file_name() == PLATFORM_RESULT
                && only.file_type()?.is_file()
                && entries.next().is_none()
                && result == readback,
            "Changed or unexpected platform result"
        );
        check_directory()?;
        Ok(readback)
    })
}

/// Withhold output until serialization and the trailing newline fit the receipt budget.
pub(super) fn line(value: &Value, mut sink: impl Write) -> AnyhowResult<()> {
    let mut body = Summary::new(Vec::new());
    serde_json::to_writer(&mut body, value)?;
    body.write_all(b"\n")?;
    sink.write_all(&body.sink)?;
    sink.flush()?;
    Ok(())
}

/// Include the original command failure even when the operating system refuses publication.
pub(crate) fn terminal(path: &Path, row: &Value) -> AnyhowResult<()> {
    let write = || {
        let parent = path.parent().context("Missing result directory")?;
        let name = path.file_name().context("Missing result name")?;
        locked(open_directory(parent)?, |directory| {
            publish_locked(directory, name, row)
        })
    };
    write().with_context(|| {
        format!(
            "{}; cannot publish terminal {}",
            row["error"].as_str().unwrap_or("No valid terminal"),
            path.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::{check_destination, line, locked, publish_locked, terminal};
    use crate::verify::{abi::digest, evidence::read_sealed_summary};
    use anyhow::Result as AnyhowResult;
    use serde_json::json;
    use std::{
        ffi::OsStr,
        fs::{self, File},
        os::unix::fs::{symlink, PermissionsExt},
    };

    #[test]
    fn destination_checks_only_the_generation_that_will_be_rotated() -> AnyhowResult<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let current = root.join("current-results.json");
        let previous = root.join("previous-results.json");
        fs::write(&previous, b"not a current input")?;
        check_destination(&current)?;
        let valid = b"{\"run\":17}\n";
        fs::write(&current, valid)?;
        check_destination(&current)?;
        let mut admitted = Vec::new();
        for bad in [
            "",
            "{",
            "{}{}",
            r#"{"n":{"k":1,"\u006b":2}}"#,
            r#"{"$serde_json::private::Number":"1"}"#,
        ] {
            fs::write(&current, bad)?;
            if check_destination(&current).is_ok() {
                admitted.push(bad);
            }
            assert!(terminal(&current, &json!({"run":18})).is_err());
            assert_eq!(fs::read_to_string(&current)?, bad);
            assert_eq!(fs::read(&previous)?, b"not a current input");
        }
        fs::write(&current, valid)?;
        check_destination(&current)?;
        terminal(&current, &json!({"run":18}))?;
        assert_eq!(fs::read(&previous)?, valid);
        assert_eq!(root.read_dir()?.count(), 2);
        assert!(
            admitted.is_empty(),
            "Accepted unrotatable records {admitted:?}"
        );
        Ok(())
    }

    /// Each lane fits on its own. The combined original must fit too, including the newline.
    #[test]
    fn cli_and_signed_receipts_stop_at_the_same_serialized_size() -> AnyhowResult<()> {
        const LIMIT: usize = 20 * 1024 * 1024;
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let check = root.join("isolation.json");
        let file = root.join("single.json");
        let mut pair = json!({"plain":"","control":""});
        let overhead = serde_json::to_vec(&pair)?.len();
        let payload = LIMIT - overhead - 1;
        pair["plain"] = json!("a".repeat(payload / 2));
        pair["control"] = json!("b".repeat(payload - payload / 2));
        let mut wire = Vec::new();
        line(&pair, &mut wire)?;
        assert_eq!(wire.len(), LIMIT);
        assert_eq!(wire.last(), Some(&b'\n'));
        fs::write(&check, &wire)?;
        let original = digest(&check)?;
        assert_eq!(read_sealed_summary(&check, &original)?, pair);
        wire.push(b'\n');
        fs::write(&check, &wire)?;
        let changed = digest(&check)?;
        let error =
            read_sealed_summary(&check, &changed).expect_err("A matching digest cannot waive size");
        assert!(format!("{error:#}").contains("Oversized"));
        wire.clear();
        pair["control"] = json!("b".repeat(payload - payload / 2 + 1));
        let error = line(&pair, &mut wire).expect_err("No truncated receipt");
        assert!(format!("{error:#}").contains("Oversized"));
        assert!(wire.is_empty());
        // Atomic files have no line terminator and therefore fit this exact payload.
        terminal(&file, &pair)?;
        assert_eq!(file.metadata()?.len(), LIMIT as u64);
        assert!(read_sealed_summary(&file, &original).is_err());
        pair["control"] = json!("b".repeat(payload - payload / 2 + 2));
        let extra = root.join("extra.json");
        assert!(terminal(&extra, &pair).is_err());
        assert!(!extra.exists());
        assert_eq!(root.read_dir()?.count(), 2);
        temp.close()?;
        Ok(())
    }

    /// Fail between the two publications, then resume from the complete current generation.
    #[test]
    fn rotating_results_never_exposes_a_partial_generation() -> AnyhowResult<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let path = root.join("current-results.json");
        let previous = root.join("previous-results.json");
        let old = json!({"attempt":1,"exit_code":1});
        let new = json!({"attempt":2,"exit_code":0});
        terminal(&path, &old)?;
        fs::create_dir(&previous)?;
        assert!(terminal(&path, &new).is_err());
        assert_eq!(fs::read(&path)?, serde_json::to_vec(&old)?);
        fs::remove_dir(&previous)?;
        let owner = File::open(&root)?;
        owner.try_lock()?;
        assert!(terminal(&path, &new).is_err());
        owner.unlock()?;
        terminal(&path, &new)?;
        assert_eq!(fs::read(&path)?, serde_json::to_vec(&new)?);
        assert_eq!(fs::read(&previous)?, serde_json::to_vec(&old)?);
        let oversized = json!({"payload":"a".repeat(20*1024*1024)});
        assert!(terminal(&path, &oversized).is_err());
        assert_eq!(fs::read(&path)?, serde_json::to_vec(&new)?);
        assert_eq!(fs::read(&previous)?, serde_json::to_vec(&old)?);
        assert_eq!(fs::read_dir(root)?.count(), 2);
        Ok(())
    }

    /// A non-regular current record cannot authorize replacing another owner's data.
    #[test]
    fn summary_refuses_a_link_in_place_of_the_current_generation() -> AnyhowResult<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let foreign = root.join("foreign");
        fs::write(&foreign, b"{}")?;
        let link = root.join("current-summary.json");
        symlink(&foreign, &link)?;
        assert!(terminal(&link, &json!({"attempt":4})).is_err());
        assert!(link.is_symlink());
        assert_eq!(fs::read(foreign)?, b"{}");
        assert_eq!(fs::read_dir(root)?.count(), 2);
        Ok(())
    }

    /// A process spawn can briefly retain the open file description, even with
    /// close-on-exec set. Its descriptor does not own the next publication.
    #[test]
    fn a_duplicate_description_must_not_extend_the_publication_lock() -> AnyhowResult<()> {
        let scratch = tempfile::tempdir()?;
        let root = scratch.path().canonicalize()?;
        let file = OsStr::new("worker.json");
        let receipt = json!({"exit_code":0});
        for first in [true, false] {
            let owner = File::open(&root)?;
            let inherited = owner.try_clone()?;
            let result = locked(owner, |directory| publish_locked(directory, file, &receipt));
            assert_eq!(result.is_ok(), first);
            let next = File::open(&root)?;
            next.try_lock()?;
            assert!(inherited.try_lock().is_err());
            next.unlock()?;
            assert_eq!(fs::read(root.join(file))?, serde_json::to_vec(&receipt)?);
        }
        Ok(())
    }

    /// A competitor may publish between an earlier existence check and the write.
    #[test]
    fn a_second_writer_cannot_replace_a_terminal() -> AnyhowResult<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().canonicalize()?.join("job.json");
        terminal(&path, &json!({"exit_code":7}))?;
        let original = fs::read(&path)?;
        assert!(terminal(&path, &json!({"exit_code":0})).is_err());
        assert_eq!(fs::read(&path)?, original);
        assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
        Ok(())
    }

    /// Preserve the interruption even when its terminal path cannot be published.
    #[test]
    fn publication_failure_preserves_the_command_error() -> AnyhowResult<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().canonicalize()?.join("missing").join("job.json");
        let row = json!({"exit_code":143,"error":"INTERRUPTED signal 15, child -9"});
        let error = terminal(&path, &row).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("INTERRUPTED signal 15, child -9"),
            "{message}"
        );
        assert!(message.contains("job.json"), "{message}");
        Ok(())
    }
}
