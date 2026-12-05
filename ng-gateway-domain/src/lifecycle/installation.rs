//! The caller's explicit authority to open an installed SQLite database.

use super::host_build::HostBuildFingerprint;
use ng_gateway_sdk::installation::InstallationRoot;
use std::{
    fs,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    path::{self as std_path, Component, Path, PathBuf},
    sync::Arc,
};

/// Files belonging to one installation, independent of the process working directory.
#[derive(Clone, Debug)]
pub struct RuntimePaths(Arc<Path>);

impl RuntimePaths {
    /// Resolve the configured installation directory once in the launch directory.
    /// Opening the settings document does not create files or follow symlinks.
    pub fn capture(configured: &str) -> StdResult<Self> {
        let configured = configured.trim();
        let root = std_path::absolute(if configured.is_empty() {
            Path::new(".")
        } else {
            Path::new(configured)
        })?;
        let bytes = root.as_os_str().as_encoded_bytes();
        if bytes.contains(&0) || bytes.len() > InstallationRoot::MAX_BYTES {
            return Err(IoError::new(
                StdErrorKind::InvalidInput,
                "invalid installation root length or terminator",
            ));
        }
        // Resolve existing symlinks and parent traversals exactly as entering the configured directory
        // would. Initialization may still need to create the missing, installation-owned suffix.
        let mut ancestor = root.as_path();
        let mut missing = Vec::new();
        let mut installed = loop {
            match fs::canonicalize(ancestor) {
                Ok(existing) => break existing,
                Err(error) if error.kind() == StdErrorKind::NotFound => {
                    let component = ancestor
                        .components()
                        .next_back()
                        .ok_or_else(|| IoError::from(StdErrorKind::NotFound))?;
                    missing.push(component);
                    ancestor = ancestor
                        .parent()
                        .ok_or_else(|| IoError::from(StdErrorKind::NotFound))?;
                }
                Err(error) => return Err(error),
            }
        };
        for component in missing.into_iter().rev() {
            match component {
                Component::ParentDir => {
                    installed.pop();
                }
                Component::Normal(name) => installed.push(name),
                _ => {}
            }
        }
        if installed.as_os_str().len() > InstallationRoot::MAX_BYTES {
            return Err(IoError::new(
                StdErrorKind::InvalidInput,
                "resolved installation root is too long",
            ));
        }
        Ok(Self(installed.into()))
    }

    /// Borrow the absolute installation root carried by this process assembly.
    pub fn root(&self) -> &Path {
        &self.0
    }

    /// Relative names belong to the installation. Explicit external paths retain their identity.
    pub fn resolve(&self, path: impl AsRef<Path>) -> PathBuf {
        self.0.join(path)
    }
}

/// Normal execution and installation each require exclusive Gateway ownership.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DatabaseOpen {
    /// Run this host against an already verified installation.
    Run(HostBuildFingerprint),
    /// Initialize an empty database and record its creating build as provenance.
    InitializeEmpty(HostBuildFingerprint),
    /// Open verified repository ports independently of the process lifecycle.
    Client,
}
