//! One stable OS lock for the lifetime of all owners of a SQLite installation.

use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// Gateway processes lock a separate, never unlinked inode. Opening and closing
/// another descriptor on the database itself can discard SQLite's process locks.
pub(super) struct InstallationLock {
    pub(super) path: PathBuf,
    database_owner: Mutex<Option<InstallationLease>>,
}

/// A clone keeps the original OS lock until the last run or native owner retires.
#[derive(Clone, Debug)]
pub struct InstallationLease {
    _file: Arc<LockedFile>,
}

/// The original open file description, released by the last Gateway lease.
#[derive(Debug)]
struct LockedFile {
    file: File,
}

impl Drop for LockedFile {
    /// Release the lock even while a concurrent child launch still holds an inherited descriptor.
    fn drop(&mut self) {
        if let Err(cause) = self.file.unlock() {
            tracing::warn!(%cause, "Failed to explicitly release the SQLite installation lock");
        }
    }
}

impl InstallationLock {
    pub(super) fn acquire(database: &Path) -> StdResult<Self> {
        let name = database.file_name().ok_or(StdErrorKind::InvalidInput)?;
        let parent = fs::canonicalize(database.parent().ok_or(StdErrorKind::InvalidInput)?)?;
        let path = parent.join(name);
        let mut lock_name = name.to_owned();
        lock_name.push(".gateway-lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(parent.join(lock_name))?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.nlink() != 1 {
            return Err(IoError::other("invalid Gateway installation lock file"));
        }
        file.try_lock().map_err(|failure| match failure {
            TryLockError::WouldBlock => IoError::new(
                StdErrorKind::WouldBlock,
                "another Gateway owns this SQLite installation",
            ),
            TryLockError::Error(error) => error,
        })?;
        let file = LockedFile { file };
        match fs::symlink_metadata(&path) {
            Ok(metadata) if !metadata.is_file() || metadata.nlink() != 1 => {
                return Err(IoError::other(
                    "the installation requires a single regular database file",
                ));
            }
            Ok(metadata) if metadata.mode() & 0o077 != 0 => {
                return Err(IoError::new(
                    StdErrorKind::PermissionDenied,
                    "the installation database must be private to its owner",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == StdErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(Self {
            path,
            database_owner: Mutex::new(Some(InstallationLease {
                _file: Arc::new(file),
            })),
        })
    }

    pub(super) fn retain(&self) -> StdResult<InstallationLease> {
        self.database_owner
            .lock()
            .map_err(|_| IoError::other("database lock owner is poisoned"))?
            .clone()
            .ok_or_else(|| IoError::new(StdErrorKind::NotConnected, "database lock was retired"))
    }

    /// Release only after the physical pool and its native workers have retired.
    pub(super) fn release(&self) -> StdResult<()> {
        let _retired = self
            .database_owner
            .lock()
            .map_err(|_| IoError::other("database lock owner is poisoned"))?
            .take();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        env,
        io::{ErrorKind as StdErrorKind, Result as StdResult},
        os::unix::fs::symlink,
        process::Command,
    };
    use tempfile::tempdir;

    /// A second process addresses the database through an alternative path to the parent.
    #[test]
    fn a_competing_process_cannot_acquire_an_owned_installation() -> StdResult<()> {
        const TARGET: &str = "NG_GATEWAY_TEST_LOCK_TARGET";
        const EXPECT_BUSY: &str = "NG_GATEWAY_TEST_LOCK_BUSY";
        if let Some(path) = env::var_os(TARGET) {
            let opened = InstallationLock::acquire(Path::new(&path));
            if env::var_os(EXPECT_BUSY).is_some() {
                assert!(matches!(opened, Err(error) if error.kind() == StdErrorKind::WouldBlock));
            } else {
                opened?.release()?;
            }
            return Ok(());
        }
        let directory = tempdir()?;
        let original = directory.path().join("private");
        let alias = directory.path().join("alias");
        fs::create_dir(&original)?;
        symlink(&original, &alias)?;
        let database = original.join("controls.db");
        let lock = InstallationLock::acquire(&database)?;
        let mut child = Command::new(env::current_exe()?);
        child
            .arg("--exact")
            .arg("installation::tests::a_competing_process_cannot_acquire_an_owned_installation")
            .env(TARGET, alias.join("controls.db"))
            .env(EXPECT_BUSY, "1");
        let run_child = |child: &mut Command| -> StdResult<()> {
            let result = child.output()?;
            let stdout = String::from_utf8_lossy(&result.stdout);
            assert!(
                result.status.success() && stdout.contains("test result: ok. 1 passed;"),
                "Installation claimant did not execute successfully: {stdout}{}",
                String::from_utf8_lossy(&result.stderr),
            );
            Ok(())
        };
        run_child(&mut child)?;
        assert!(!database.exists());
        let terminal = lock.retain()?;
        // A duplicated descriptor shares the OS lock with the original, as a child
        // being launched does until it closes its inherited descriptors.
        let duplicated = terminal._file.file.try_clone()?;
        lock.release()?;
        run_child(&mut child)?;
        drop(terminal);
        run_child(child.env_remove(EXPECT_BUSY))?;
        drop(duplicated);
        Ok(())
    }

    #[test]
    fn linked_database_and_lock_paths_cannot_redirect_instance_ownership() -> StdResult<()> {
        let directory = tempdir()?;
        let target = directory.path().join("target.db");
        fs::write(&target, b"existing contents")?;
        let alias = directory.path().join("alias.db");
        symlink(&target, &alias)?;
        assert!(InstallationLock::acquire(&alias).is_err());
        fs::remove_file(&alias)?;
        fs::hard_link(&target, &alias)?;
        assert!(InstallationLock::acquire(&alias).is_err());
        assert!(InstallationLock::acquire(&target).is_err());
        let other = directory.path().join("other.db");
        symlink(&target, directory.path().join("other.db.gateway-lock"))?;
        assert!(InstallationLock::acquire(&other).is_err());
        assert_eq!(fs::read(target)?, b"existing contents");
        Ok(())
    }
}
