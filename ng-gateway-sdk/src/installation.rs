//! Native instance paths tied to the installation that owns its factory.

use crate::{
    admission::{ByteBudget, ByteLease},
    allocation::Shared,
};
use std::{
    fmt::{Debug, Formatter, Result as FmtResult},
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    path::{Path, PathBuf},
};

struct OwnedRoot {
    path: PathBuf,
    _credit: ByteLease,
}

/// Absolute installation root shared by an instance and its factory.
#[derive(Clone)]
pub struct InstallationRoot(Shared<OwnedRoot>);

impl Debug for InstallationRoot {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        self.path().fmt(output)
    }
}

impl InstallationRoot {
    /// Maximum encoded path size accepted by the public ABI, excluding any terminator.
    pub const MAX_BYTES: usize = 4096;

    /// Retain one checked original-domain copy for all users of this factory.
    pub fn new(path: &Path, original: &ByteBudget) -> StdResult<Self> {
        let encoded = path.as_os_str().as_encoded_bytes();
        if !path.is_absolute() || encoded.len() > Self::MAX_BYTES || encoded.contains(&0) {
            return Err(StdErrorKind::InvalidInput.into());
        }
        let credit = original
            .reserve(encoded.len())
            .ok_or(StdErrorKind::OutOfMemory)?;
        let mut retained = PathBuf::new();
        retained
            .try_reserve_exact(encoded.len())
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if retained.capacity() != encoded.len() {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        retained.push(path);
        Ok(Self(Shared::try_new(original, || OwnedRoot {
            path: retained,
            _credit: credit,
        })?))
    }

    /// Factory allocation domain retained through local material verification.
    pub fn allocation_budget(&self) -> &ByteBudget {
        self.0._credit.budget()
    }

    /// Borrow the actual installation root without observing a process-global directory.
    pub fn path(&self) -> &Path {
        &self.0.path
    }

    /// Explicit external paths remain absolute. Configured relative names belong to this installation.
    pub fn resolve(&self, path: impl AsRef<Path>) -> PathBuf {
        self.path().join(path)
    }
}
