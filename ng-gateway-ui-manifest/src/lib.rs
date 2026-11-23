//! The canonical bounded JSONL public-UI manifest and content identity contract.
#![forbid(unsafe_code)]

use serde::{
    de::{self, Visitor},
    Deserialize, Deserializer, Serialize, Serializer,
};
use sha2::{Digest, Sha256};
use std::{fmt, str::FromStr};
use thiserror::Error;

/// Exact ownership marker for the manifest-aware artifact store.
pub const STORE_OWNER: &[u8] = b"NG_GATEWAY_PUBLIC_UI_STORE_V2\n";
/// Maximum portable public key bytes supported by this format.
pub const MAX_PUBLIC_PATH_BYTES: usize = 4096;
/// Maximum complete header line, including its terminating LF.
pub const HEADER_LINE_BYTES: usize = 256;
const DOMAIN: &[u8] = b"ng-gateway-public-ui-tree-v1\0";

/// Bounded diagnostics never retain an untrusted parser value or error string.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum UiManifestError {
    #[error("invalid UI manifest policy")]
    Policy,
    #[error("UI identity must be lowercase 64-hex")]
    Identity,
    #[error("invalid public UI path")]
    Path,
    #[error("UI manifest {0} limit exceeded")]
    Limit(&'static str),
    #[error("UI manifest requires one nonempty LF-terminated JSON record per line")]
    Line,
    #[error("invalid UI manifest JSON ({category:?}) at line {line}, column {column}")]
    Json {
        category: UiJsonCategory,
        line: usize,
        column: usize,
    },
    #[error("unsupported UI manifest schema")]
    Schema,
    #[error("UI manifest paths must be unique and sorted")]
    Order,
    #[error("UI manifest file count differs")]
    Count,
    #[error("UI manifest total content bytes differ")]
    Content,
    #[error("UI manifest has no index.html")]
    MissingIndex,
    #[error("UI manifest content identity differs")]
    IdentityMismatch,
    #[error("UI manifest arithmetic overflow")]
    Overflow,
}

/// Parser error class without its potentially large attacker-controlled message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiJsonCategory {
    Io,
    Syntax,
    Data,
    Eof,
}

impl From<serde_json::Error> for UiManifestError {
    fn from(error: serde_json::Error) -> Self {
        let category = match error.classify() {
            serde_json::error::Category::Io => UiJsonCategory::Io,
            serde_json::error::Category::Syntax => UiJsonCategory::Syntax,
            serde_json::error::Category::Data => UiJsonCategory::Data,
            serde_json::error::Category::Eof => UiJsonCategory::Eof,
        };
        Self::Json {
            category,
            line: error.line(),
            column: error.column(),
        }
    }
}

macro_rules! sha256_identity {
    ($name:ident, $description:literal) => {
        #[doc = $description]
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub struct $name([u8; 32]);

        impl From<[u8; 32]> for $name {
            fn from(bytes: [u8; 32]) -> Self {
                Self(bytes)
            }
        }
        impl AsRef<[u8]> for $name {
            fn as_ref(&self) -> &[u8] {
                &self.0
            }
        }
        impl FromStr for $name {
            type Err = UiManifestError;
            fn from_str(text: &str) -> Result<Self, Self::Err> {
                if text.len() != 64
                    || !text
                        .bytes()
                        .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
                {
                    return Err(UiManifestError::Identity);
                }
                let mut bytes = [0; 32];
                hex::decode_to_slice(text, &mut bytes).map_err(|_| UiManifestError::Identity)?;
                Ok(Self(bytes))
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
                let mut text = [0; 64];
                hex::encode_to_slice(self.0, &mut text).map_err(|_| fmt::Error)?;
                output.write_str(std::str::from_utf8(&text).map_err(|_| fmt::Error)?)
            }
        }
        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut text = [0; 64];
                hex::encode_to_slice(self.0, &mut text).map_err(serde::ser::Error::custom)?;
                serializer
                    .serialize_str(std::str::from_utf8(&text).map_err(serde::ser::Error::custom)?)
            }
        }
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct DigestVisitor;
                impl<'de> Visitor<'de> for DigestVisitor {
                    type Value = $name;
                    fn expecting(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
                        output.write_str("a lowercase 64-hex SHA256 identity")
                    }
                    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                        value.parse().map_err(E::custom)
                    }
                }
                deserializer.deserialize_str(DigestVisitor)
            }
        }
    };
}
sha256_identity!(
    UiTreeId,
    "Version-one framed SHA256 identity of a sorted complete public file set."
);
sha256_identity!(
    UiContentHash,
    "SHA256 digest of the exact original content of one public file."
);

/// Shared file and decoding bounds; runtime callers admit workspace before decode.
#[derive(Clone, Copy, Debug)]
pub struct UiManifestLimits {
    pub max_files: usize,
    pub max_asset_bytes: u64,
    pub max_content_bytes: u64,
    pub max_path_bytes: usize,
    pub max_depth: usize,
    pub max_manifest_bytes: usize,
}

impl Default for UiManifestLimits {
    fn default() -> Self {
        Self {
            max_files: 20_000,
            max_asset_bytes: 32 * 1024 * 1024,
            max_content_bytes: 256 * 1024 * 1024,
            max_path_bytes: 1024,
            max_depth: 32,
            max_manifest_bytes: 32 * 1024 * 1024,
        }
    }
}

impl UiManifestLimits {
    /// Reject contradictory or overflowing resource policy before any decoding.
    pub fn validate(self) -> Result<(), UiManifestError> {
        if self.max_files == 0
            || self.max_asset_bytes == 0
            || self.max_asset_bytes > self.max_content_bytes
            || self.max_path_bytes == 0
            || self.max_path_bytes > MAX_PUBLIC_PATH_BYTES
            || self.max_depth == 0
            || self.max_manifest_bytes == 0
        {
            return Err(UiManifestError::Policy);
        }
        self.entry_line_bytes()?;
        self.decode_workspace_bytes()?;
        Ok(())
    }

    /// Maximum entry line, including worst-case JSON escaping and LF.
    pub fn entry_line_bytes(self) -> Result<usize, UiManifestError> {
        self.max_path_bytes
            .checked_mul(6)
            .and_then(|n| n.checked_add(256))
            .ok_or(UiManifestError::Overflow)
    }

    /// Conservative transient workspace bound for the pinned standard JSON decoder.
    ///
    /// Admit this before calling either decoder. The caller separately owns the
    /// complete line buffer. No record collection is allocated by this codec.
    /// Parser strings/errors are destroyed before a bounded diagnostic escapes.
    /// The envelope includes up to sixfold Debug escaping of a rejected string,
    /// old-plus-new String/Vec growth and conversion to a boxed error message.
    pub fn decode_workspace_bytes(self) -> Result<usize, UiManifestError> {
        self.entry_line_bytes()?
            .max(HEADER_LINE_BYTES)
            .checked_mul(32)
            .and_then(|n| n.checked_add(16384))
            .ok_or(UiManifestError::Overflow)
    }

    /// Validate a canonical portable relative path without allocating.
    pub fn validate_path(self, path: &str) -> Result<(), UiManifestError> {
        if path.is_empty()
            || path.len() > self.max_path_bytes
            || path.len() > MAX_PUBLIC_PATH_BYTES
            || path.starts_with('/')
            || path.ends_with('/')
            || path.chars().any(|c| c.is_control())
            || path.contains(['\\', ':', '"', '<', '>', '|', '?', '*'])
        {
            return Err(UiManifestError::Path);
        }
        let mut depth = 0usize;
        for component in path.split('/') {
            if component.is_empty() || component.starts_with('.') {
                return Err(UiManifestError::Path);
            }
            depth = depth.checked_add(1).ok_or(UiManifestError::Overflow)?;
        }
        if depth.saturating_sub(1) > self.max_depth {
            return Err(UiManifestError::Limit("directory depth"));
        }
        Ok(())
    }
}

/// The first complete JSONL record declares the exact selected generation.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct UiManifestHeader {
    pub schema: u8,
    pub tree_id: UiTreeId,
    pub files: u64,
    pub bytes: u64,
}

/// A decoded entry borrows its path from one caller-owned bounded input line.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct UiManifestEntry<'a> {
    #[serde(borrow)]
    pub path: &'a str,
    pub bytes: u64,
    pub sha256: UiContentHash,
}

/// Complete framing result, usable by both publication and runtime verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiTreeSummary {
    pub id: UiTreeId,
    pub files: u64,
    pub bytes: u64,
}

impl From<UiTreeSummary> for UiManifestHeader {
    fn from(value: UiTreeSummary) -> Self {
        Self {
            schema: 2,
            tree_id: value.id,
            files: value.files,
            bytes: value.bytes,
        }
    }
}

/// Ordered, allocation-free accumulation of the existing content-tree framing.
pub struct UiTreeAccumulator {
    hash: Sha256,
    previous: [u8; MAX_PUBLIC_PATH_BYTES],
    previous_len: usize,
    files: u64,
    bytes: u64,
}

impl Default for UiTreeAccumulator {
    fn default() -> Self {
        let mut hash = Sha256::new();
        hash.update(DOMAIN);
        Self {
            hash,
            previous: [0; MAX_PUBLIC_PATH_BYTES],
            previous_len: 0,
            files: 0,
            bytes: 0,
        }
    }
}

impl UiTreeAccumulator {
    /// Validate ordering and checked totals before mutating the hash state.
    pub fn push(&mut self, entry: UiManifestEntry<'_>) -> Result<(), UiManifestError> {
        let path = entry.path.as_bytes();
        UiManifestLimits {
            max_path_bytes: MAX_PUBLIC_PATH_BYTES,
            max_depth: MAX_PUBLIC_PATH_BYTES,
            ..UiManifestLimits::default()
        }
        .validate_path(entry.path)?;
        if self.files > 0
            && self.previous[..self.previous_len].cmp(path) != std::cmp::Ordering::Less
        {
            return Err(UiManifestError::Order);
        }
        let files = self.files.checked_add(1).ok_or(UiManifestError::Overflow)?;
        let bytes = self
            .bytes
            .checked_add(entry.bytes)
            .ok_or(UiManifestError::Overflow)?;
        let length = u64::try_from(path.len()).map_err(|_| UiManifestError::Overflow)?;
        self.hash.update(length.to_le_bytes());
        self.hash.update(path);
        self.hash.update(entry.bytes.to_le_bytes());
        self.hash.update(entry.sha256.as_ref());
        self.previous[..path.len()].copy_from_slice(path);
        self.previous_len = path.len();
        self.files = files;
        self.bytes = bytes;
        Ok(())
    }

    /// Finalize the original framing without retaining any caller-owned path.
    pub fn finish(mut self) -> UiTreeSummary {
        self.hash.update(self.files.to_le_bytes());
        UiTreeSummary {
            id: UiTreeId::from(<[u8; 32]>::from(self.hash.finalize())),
            files: self.files,
            bytes: self.bytes,
        }
    }
}

/// One stream keeps its original identity and bounds; failed entries do not advance it.
pub struct UiManifestDecoder {
    header: UiManifestHeader,
    limits: UiManifestLimits,
    identity: UiTreeAccumulator,
    seen: u64,
    content_bytes: u64,
    manifest_bytes: usize,
    has_index: bool,
}

impl UiManifestDecoder {
    /// Decode one bounded header; callers admit the declared decoder workspace first.
    pub fn new(
        line: &[u8],
        expected: UiTreeId,
        limits: UiManifestLimits,
    ) -> Result<Self, UiManifestError> {
        limits.validate()?;
        let body = Self::line(line, HEADER_LINE_BYTES)?;
        if line.len() > limits.max_manifest_bytes {
            return Err(UiManifestError::Limit("encoded bytes"));
        }
        let header: UiManifestHeader =
            serde_json::from_slice(body).map_err(UiManifestError::from)?;
        if header.schema != 2 {
            return Err(UiManifestError::Schema);
        }
        if header.tree_id != expected {
            return Err(UiManifestError::IdentityMismatch);
        }
        if header.files == 0
            || header.files
                > u64::try_from(limits.max_files).map_err(|_| UiManifestError::Overflow)?
        {
            return Err(UiManifestError::Limit("file count"));
        }
        if header.bytes > limits.max_content_bytes {
            return Err(UiManifestError::Limit("content bytes"));
        }
        Ok(Self {
            header,
            limits,
            identity: UiTreeAccumulator::default(),
            seen: 0,
            content_bytes: 0,
            manifest_bytes: line.len(),
            has_index: false,
        })
    }

    /// Original declared header, suitable for pre-admitting the final resource index.
    pub const fn header(&self) -> UiManifestHeader {
        self.header
    }

    /// Decode one entry without allocating a file vector or retaining the input line.
    pub fn entry<'a>(&mut self, line: &'a [u8]) -> Result<UiManifestEntry<'a>, UiManifestError> {
        if self.seen >= self.header.files {
            return Err(UiManifestError::Limit("file count"));
        }
        let encoded = self
            .manifest_bytes
            .checked_add(line.len())
            .ok_or(UiManifestError::Overflow)?;
        if encoded > self.limits.max_manifest_bytes {
            return Err(UiManifestError::Limit("encoded bytes"));
        }
        let body = Self::line(line, self.limits.entry_line_bytes()?)?;
        let entry: UiManifestEntry<'a> =
            serde_json::from_slice(body).map_err(UiManifestError::from)?;
        self.limits.validate_path(entry.path)?;
        if entry.bytes > self.limits.max_asset_bytes {
            return Err(UiManifestError::Limit("asset bytes"));
        }
        let total = self
            .content_bytes
            .checked_add(entry.bytes)
            .ok_or(UiManifestError::Overflow)?;
        if total > self.header.bytes || total > self.limits.max_content_bytes {
            return Err(UiManifestError::Limit("content bytes"));
        }
        self.identity.push(entry)?;
        self.seen += 1;
        self.content_bytes = total;
        self.manifest_bytes = encoded;
        self.has_index |= entry.path == "index.html";
        Ok(entry)
    }

    /// Reject truncation, mismatched identities and incomplete UI trees at EOF.
    pub fn finish(self) -> Result<UiTreeSummary, UiManifestError> {
        if self.seen != self.header.files {
            return Err(UiManifestError::Count);
        }
        if self.content_bytes != self.header.bytes {
            return Err(UiManifestError::Content);
        }
        if !self.has_index {
            return Err(UiManifestError::MissingIndex);
        }
        let summary = self.identity.finish();
        if summary.id != self.header.tree_id {
            return Err(UiManifestError::IdentityMismatch);
        }
        Ok(summary)
    }

    fn line(line: &[u8], maximum: usize) -> Result<&[u8], UiManifestError> {
        if line.len() > maximum {
            return Err(UiManifestError::Limit("record bytes"));
        }
        let body = line.strip_suffix(b"\n").ok_or(UiManifestError::Line)?;
        if body.is_empty() || body.contains(&b'\n') || body.contains(&b'\r') {
            return Err(UiManifestError::Line);
        }
        Ok(body)
    }
}

#[cfg(test)]
#[path = "../tests/unit/manifest.rs"]
mod manifest_tests;
