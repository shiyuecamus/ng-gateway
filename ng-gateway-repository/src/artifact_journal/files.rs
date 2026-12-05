//! Verify private installation directories and bounded, identity-checked files.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{
    fs::Metadata,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    path::Path,
};
#[cfg(unix)]
use tokio::fs::DirBuilder;
use tokio::{
    fs::{self, File, OpenOptions},
    io::{AsyncReadExt, AsyncWriteExt},
};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Inode {
    pub device: u64,
    pub inode: u64,
}

pub(super) fn invalid(detail: &'static str) -> IoError {
    IoError::new(StdErrorKind::InvalidData, detail)
}

#[cfg(unix)]
fn inspect(meta: &Metadata, private: bool) -> StdResult<Inode> {
    // SAFETY: geteuid has no arguments, pointers or ownership requirements.
    if meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & if private { 0o077 } else { 0o022 } != 0
    {
        return Err(invalid(
            "native installation entry has an untrusted owner or mode",
        ));
    }
    Ok(Inode {
        device: meta.dev(),
        inode: meta.ino(),
    })
}

#[cfg(not(unix))]
fn inspect(_: &Metadata, _: bool) -> StdResult<Inode> {
    Err(IoError::new(
        StdErrorKind::Unsupported,
        "native installation inode identity is unavailable",
    ))
}

pub(super) async fn directory(path: &Path, private: bool) -> StdResult<Inode> {
    let meta = fs::symlink_metadata(path).await?;
    if !meta.is_dir() {
        return Err(invalid(
            "native installation directory is not an original directory",
        ));
    }
    inspect(&meta, private)
}

pub(super) async fn sync_dir(path: &Path) -> StdResult<()> {
    File::open(path).await?.sync_all().await
}

pub(super) async fn ensure_private(path: &Path, parent: &Path) -> StdResult<()> {
    #[cfg(unix)]
    let result = DirBuilder::new().mode(0o700).create(path).await;
    #[cfg(not(unix))]
    let result = fs::create_dir(path).await;
    match result {
        Ok(()) => sync_dir(parent).await?,
        Err(error) if error.kind() == StdErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    directory(path, true).await.map(|_| ())
}

async fn open(path: &Path) -> StdResult<(File, Metadata, Inode)> {
    let before = fs::symlink_metadata(path).await?;
    if !before.is_file() {
        return Err(invalid("native installation entry is not a regular file"));
    }
    let expected = inspect(&before, true)?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = options.open(path).await?;
    let actual = file.metadata().await?;
    if !actual.is_file() || inspect(&actual, true)? != expected {
        return Err(invalid(
            "native installation file changed during inspection",
        ));
    }
    Ok((file, actual, expected))
}

#[cfg(unix)]
fn links(meta: &Metadata) -> u64 {
    meta.nlink()
}
#[cfg(not(unix))]
fn links(_: &Metadata) -> u64 {
    0
}

pub(super) async fn artifact(path: &Path, size: u64, digest: &str) -> StdResult<(Inode, u64)> {
    let (mut file, meta, inode) = open(path).await?;
    if meta.len() != size {
        return Err(invalid("native installation file length changed"));
    }
    let mut hash = Sha256::new();
    let mut remaining = size;
    let mut buffer = [0_u8; 8192];
    while remaining > 0 {
        let limit = remaining.min(buffer.len() as u64) as usize;
        let count = file.read(&mut buffer[..limit]).await?;
        if count == 0 {
            return Err(invalid("native installation file ended early"));
        }
        hash.update(&buffer[..count]);
        remaining -= count as u64;
    }
    if file.read(&mut buffer[..1]).await? != 0 || hex::encode(hash.finalize()) != digest {
        return Err(invalid("native installation digest changed"));
    }
    Ok((inode, links(&meta)))
}

const MAX_MARKER: usize = 4096;

pub(super) async fn check_entry(path: &Path, inode: Inode) -> StdResult<()> {
    let meta = fs::symlink_metadata(path).await?;
    if !meta.is_file() || inspect(&meta, true)? != inode {
        return Err(invalid("native retirement entry changed"));
    }
    Ok(())
}

pub(super) async fn marker(path: &Path) -> StdResult<Vec<u8>> {
    let (file, meta, inode) = open(path).await?;
    if links(&meta) == 2 {
        // hard_link published the complete initial intent; a crash may precede removal of its source.
        let scratch = path.with_extension("initial");
        check_entry(&scratch, inode).await?;
        fs::remove_file(scratch).await?;
        sync_dir(
            path.parent()
                .ok_or_else(|| invalid("missing native marker directory"))?,
        )
        .await?;
    } else if links(&meta) != 1 {
        return Err(invalid("native marker has external aliases"));
    }
    if meta.len() > MAX_MARKER as u64 {
        return Err(invalid("invalid native installation marker"));
    }
    let mut output = Vec::with_capacity(meta.len() as usize);
    file.take((MAX_MARKER + 1) as u64)
        .read_to_end(&mut output)
        .await?;
    if output.len() != meta.len() as usize {
        return Err(invalid("native installation marker changed during read"));
    }
    Ok(output)
}

pub(super) async fn replace_marker(
    dir: &Path,
    target: &Path,
    bytes: &[u8],
    first: bool,
) -> StdResult<()> {
    if bytes.len() > MAX_MARKER {
        return Err(invalid("native installation marker exceeds its bound"));
    }
    let tmp = if first {
        target.with_extension("initial")
    } else {
        dir.join(format!(".{}.pending", Uuid::new_v4()))
    };
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(&tmp).await?;
    let operation = async {
        file.write_all(bytes).await?;
        file.sync_all().await?;
        drop(file);
        if first {
            // Link only into a vacant operation id; an existing intent is never replaced.
            fs::hard_link(&tmp, target).await?;
            fs::remove_file(&tmp).await?;
        } else {
            fs::rename(&tmp, target).await?;
        }
        sync_dir(dir).await
    }
    .await;
    if operation.is_err() {
        if let Err(cleanup) = fs::remove_file(&tmp).await {
            if cleanup.kind() != StdErrorKind::NotFound {
                tracing::error!(%cleanup, "Native marker staging could not be retired");
            }
        }
    }
    operation
}
