//! Identity of the host selected by the application at startup.
#![forbid(unsafe_code)]

use std::{
    fmt::{self, Display, Formatter, Result as FmtResult},
    str::{self, FromStr},
};
use thiserror::Error;

/// SHA-256 fingerprint of the build inputs selected by the running host.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HostBuildFingerprint([u8; 32]);

/// The persisted or embedded build fingerprint is not canonical lowercase hex.
#[derive(Debug, Error)]
#[error("host build fingerprint must contain 64 lowercase hexadecimal digits")]
pub struct InvalidHostBuildFingerprint;

impl From<[u8; 32]> for HostBuildFingerprint {
    fn from(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
}

impl FromStr for HostBuildFingerprint {
    type Err = InvalidHostBuildFingerprint;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.len() != 64
            || !text
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(InvalidHostBuildFingerprint);
        }
        let mut bytes = [0; 32];
        hex::decode_to_slice(text, &mut bytes).map_err(|_| InvalidHostBuildFingerprint)?;
        Ok(Self(bytes))
    }
}

impl Display for HostBuildFingerprint {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        let mut text = [0; 64];
        hex::encode_to_slice(self.0, &mut text).map_err(|_| fmt::Error)?;
        output.write_str(str::from_utf8(&text).map_err(|_| fmt::Error)?)
    }
}
