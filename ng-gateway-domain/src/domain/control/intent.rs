//! Canonical client intent bytes. The execution owner keeps the original typed request.
//! This separate, immutable document is used only for replay, audit and transport.

use crate::json_bound::value_bound_from_slice;
use serde::{de::Error, Deserialize, Deserializer, Serialize};
use serde_json::{value::RawValue, Error as JsonError};
use std::sync::Arc;

/// JSON structural work for compact native serialization, including raw Method tokens.
/// Quoted punctuation is data. Object keys are not additional value nodes.
#[derive(Default)]
pub struct Structure {
    arrays: u64,
    depth: usize,
    nodes: usize,
    quoted: bool,
    escaped: bool,
    expecting: bool,
}

impl Structure {
    /// Number of value nodes, excluding field names.
    pub fn nodes(&self) -> usize {
        self.nodes
    }
    /// A complete, nonempty native JSON document has no open frames.
    pub fn complete(&self) -> bool {
        self.depth == 0 && !self.quoted && self.nodes > 0
    }

    /// Observe a validated JSON fragment while enforcing the configured work limits.
    pub fn observe(&mut self, bytes: &[u8], depth: usize, nodes: usize) -> bool {
        for &byte in bytes {
            if self.quoted {
                if self.escaped {
                    self.escaped = false;
                } else if byte == b'\\' {
                    self.escaped = true;
                } else if byte == b'"' {
                    self.quoted = false;
                }
                continue;
            }
            if byte.is_ascii_whitespace() {
                continue;
            }
            if (self.expecting || self.nodes == 0) && !matches!(byte, b']' | b'}') {
                if self.depth >= depth || self.nodes >= nodes {
                    return false;
                }
                self.nodes += 1;
                self.expecting = false;
            }
            match byte {
                b'"' => self.quoted = true,
                b'[' | b'{' => {
                    if self.depth >= 64 {
                        return false;
                    }
                    self.depth += 1;
                    self.arrays = (self.arrays << 1) | u64::from(byte == b'[');
                    self.expecting = byte == b'[';
                }
                b']' | b'}' => {
                    if self.depth == 0 {
                        return false;
                    }
                    self.arrays >>= 1;
                    self.depth -= 1;
                    self.expecting = false;
                }
                b',' => self.expecting = self.arrays & 1 == 1,
                b':' => self.expecting = true,
                _ => {}
            }
        }
        true
    }
}

/// A validated JSON original with one shared allocation owner. It exposes no field lookup.
#[derive(Clone, Debug, Serialize)]
#[serde(transparent)]
pub struct OriginalIntent(Arc<RawValue>);

impl TryFrom<String> for OriginalIntent {
    type Error = JsonError;

    fn try_from(encoded: String) -> Result<Self, Self::Error> {
        // RawValue checks syntax without constructing any maps, strings or scalar projections.
        RawValue::from_string(encoded).map(|raw| Self(Arc::from(raw)))
    }
}

impl<'de> Deserialize<'de> for OriginalIntent {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        let raw = <&RawValue>::deserialize(input)?;
        // RawValue alone accepts unpaired UTF-16 surrogates. Validate native text
        // and depth once on restoration without constructing a second object graph.
        value_bound_from_slice(raw.get().as_bytes(), 0).map_err(D::Error::custom)?;
        if !raw.get().starts_with('{') {
            return Err(D::Error::custom("control intent must be a JSON object"));
        }
        Ok(Self(Arc::from(raw.to_owned())))
    }
}

impl PartialEq for OriginalIntent {
    fn eq(&self, other: &Self) -> bool {
        self.text() == other.text()
    }
}
impl Eq for OriginalIntent {}

impl AsRef<RawValue> for OriginalIntent {
    fn as_ref(&self) -> &RawValue {
        &self.0
    }
}

impl OriginalIntent {
    /// The exact admitted text shared by SQL, fingerprinting and response consumers.
    pub fn text(&self) -> &str {
        self.0.get()
    }

    /// Cost of the raw UTF-8, reference counts and alignment, independent of the incoming byte buffer.
    pub fn backing(&self) -> usize {
        self.text().len().saturating_add(4 * size_of::<usize>())
    }
}
