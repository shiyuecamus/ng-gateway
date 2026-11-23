//! Explicit source identities; no filename or directory inference is accepted.

use crate::error::{CodeGenError, CodeGenErrorKind};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use std::{fmt, path::PathBuf, str::FromStr};

/// SHA-256 of the exact original source bytes, passed by value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceDigest([u8; 32]);

impl SourceDigest {
    /// Hash the bytes actually captured, without a second file read.
    pub(crate) fn of(bytes: &[u8]) -> Self {
        Self(Sha256::digest(bytes).into())
    }
}
impl FromStr for SourceDigest {
    type Err = CodeGenError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let mut digest = [0; 32];
        if value.len() != 64 || hex::decode_to_slice(value, &mut digest).is_err() {
            return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                "expected a 64-hex-digit source SHA256",
            )));
        }
        Ok(Self(digest))
    }
}
impl fmt::Display for SourceDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}
impl Serialize for SourceDigest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}
impl<'de> Deserialize<'de> for SourceDigest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// Declared source format; the extension does not select parsing behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SourceFormat {
    /// NodeSet2 XML describing one or more models.
    NodeSet,
    /// Legacy OPC UA binary schema XML.
    BinarySchema,
    /// XML schema used to decode typed values.
    XmlSchema,
    /// OPC Foundation two- or three-column NodeIds CSV.
    NodeIds,
}

/// One mandatory, explicit source identity in the generation recipe.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceDeclaration {
    /// Bounded ASCII input ID referenced by targets; never an inferred filename.
    pub id: String,
    /// The exact parser to use for this source.
    pub format: SourceFormat,
    /// Normal relative path below the original configuration directory.
    pub path: PathBuf,
    /// Expected digest fixing this source to the selected generation cohort.
    pub sha256: SourceDigest,
}

impl SourceDeclaration {
    /// Reject ambiguous or unbounded source identifiers before loading any source.
    pub(crate) fn validate(&self) -> Result<(), CodeGenError> {
        if self.id.is_empty()
            || self.id.len() > 64
            || !self
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                "source ID must contain 1..64 ASCII letters, digits, underscores or hyphens",
            )));
        }
        Ok(())
    }
}
