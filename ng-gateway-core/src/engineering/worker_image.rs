//! macOS has no Linux-style live process image path. Retain the boot file and
//! check its name before each launch and again before trusting any verdict.

use ng_gateway_domain::error::engineering::EngineeringError;
use std::{
    env,
    fs::{File, Metadata},
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    os::unix::fs::MetadataExt,
    path::PathBuf,
    sync::{Arc, OnceLock},
};
use tokio::fs;

static IMAGE: OnceLock<StdResult<Arc<Image>>> = OnceLock::new();

/// Capture the selected host exactly once, before the normal gateway starts.
/// An unavailable image is reported by engineering without disabling other services.
pub fn bind() {
    IMAGE.get_or_init(|| Image::open(env::current_exe()?.canonicalize()?).map(Arc::new));
}

pub(super) fn bound() -> Result<Arc<Image>, EngineeringError> {
    IMAGE
        .get()
        .and_then(|image| image.as_ref().ok())
        .map(Arc::clone)
        .ok_or_else(|| EngineeringError::ValidatorUnavailable("no bound XSD worker image".into()))
}

pub(super) struct Image {
    pub(super) path: PathBuf,
    // Prevent inode reuse for the lifetime of this process.
    _file: File,
    identity: Metadata,
}

impl Image {
    pub(super) fn open(path: PathBuf) -> StdResult<Self> {
        let file = File::open(&path)?;
        let identity = file.metadata()?;
        if !path.is_absolute() || !identity.is_file() {
            return Err(IoError::other("invalid XSD worker image"));
        }
        Ok(Self {
            path,
            _file: file,
            identity,
        })
    }

    pub(super) async fn check(&self) -> Result<(), EngineeringError> {
        let current =
            fs::symlink_metadata(&self.path)
                .await
                .map_err(|error| match error.kind() {
                    StdErrorKind::NotFound | StdErrorKind::NotADirectory => {
                        EngineeringError::ValidatorUnavailable(
                            "bound XSD worker image disappeared".into(),
                        )
                    }
                    _ => EngineeringError::io("inspect XSD worker image", error),
                })?;
        let original = &self.identity;
        if !current.is_file()
            || current.dev() != original.dev()
            || current.ino() != original.ino()
            || current.len() != original.len()
            || current.ctime() != original.ctime()
            || current.ctime_nsec() != original.ctime_nsec()
        {
            return Err(EngineeringError::ValidatorUnavailable(
                "XSD worker image changed since boot".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{error::Error, os::unix::fs::symlink};

    #[tokio::test]
    async fn replaced_or_redirected_executable_cannot_prove_a_verdict() -> Result<(), Box<dyn Error>>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("gateway");
        let alternate = dir.path().join("replacement");
        fs::write(&path, b"host").await?;
        fs::write(&alternate, b"host").await?;
        let original = Image::open(path.clone())?;
        original.check().await?;
        fs::rename(&alternate, &path).await?;
        assert!(matches!(
            original.check().await,
            Err(EngineeringError::ValidatorUnavailable(_))
        ));
        let moved = Image::open(path.clone())?;
        fs::rename(&path, &alternate).await?;
        symlink(&alternate, &path)?;
        assert!(matches!(
            moved.check().await,
            Err(EngineeringError::ValidatorUnavailable(_))
        ));
        Ok(())
    }
}
