//! Pinned native JSON Value footprint measurement shared by existing receivers.
//! This measures backing only; native Serde remains the semantic decoder.
#![forbid(unsafe_code)]

use serde::{
    de::{DeserializeSeed, Error as DeserializeError, MapAccess, SeqAccess, Visitor},
    Deserializer,
};
use serde_json::{Deserializer as SerdeJsonDeserializer, Error as JsonError, Value};
use std::{
    alloc::Layout,
    error::Error as StdError,
    fmt::{Display, Formatter, Result as FmtResult},
};

/// Checked footprint arithmetic exceeded the representable admitted capacity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BoundError {
    /// Original quota/layout arithmetic cannot represent this native graph.
    Capacity,
}
impl Display for BoundError {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        output.write_str("original JSON allocation admission refused")
    }
}
impl StdError for BoundError {}

/// Typed native Value backing and its simultaneous construction upper bound.
#[derive(Clone, Copy, Default)]
pub struct ValueBound {
    /// Upper bound retained while the constructed native Value remains owned.
    pub retained: usize,
    /// Upper bound for simultaneously live backing during native Value construction.
    pub peak: usize,
}

impl ValueBound {
    fn add(self, other: Self) -> Result<Self, BoundError> {
        Ok(Self {
            retained: self
                .retained
                .checked_add(other.retained)
                .ok_or(BoundError::Capacity)?,
            peak: self
                .peak
                .checked_add(other.peak)
                .ok_or(BoundError::Capacity)?,
        })
    }
}

/// Pinned alloc B-tree nodes have eleven KV slots, twelve edges and one parent.
/// Each field may add its maximum alignment padding, so field reordering cannot
/// make this upper bound smaller than the current internal-node layout.
fn map_node_upper() -> Result<usize, BoundError> {
    let fields = [
        Layout::new::<usize>(),
        Layout::new::<u16>(),
        Layout::new::<u16>(),
        Layout::array::<String>(11).map_err(|_| BoundError::Capacity)?,
        Layout::array::<Value>(11).map_err(|_| BoundError::Capacity)?,
        Layout::array::<usize>(12).map_err(|_| BoundError::Capacity)?,
    ];
    let alignment = fields
        .iter()
        .map(Layout::align)
        .max()
        .ok_or(BoundError::Capacity)?;
    let mut bytes = 0usize;
    for field in fields {
        bytes = bytes
            .checked_add(field.size())
            .and_then(|bytes| bytes.checked_add(alignment - 1))
            .ok_or(BoundError::Capacity)?;
    }
    Layout::from_size_align(bytes, alignment)
        .map(|layout| layout.pad_to_align().size())
        .map_err(|_| BoundError::Capacity)
}

/// Every non-root node has at least five keys. An insertion can temporarily
/// split one node per height plus the root, before publishing the new tree.
pub fn map_bound(entries: usize) -> Result<ValueBound, BoundError> {
    if entries == 0 {
        return Ok(ValueBound::default());
    }
    let nodes = entries.checked_add(4).ok_or(BoundError::Capacity)? / 5;
    let bytes = map_node_upper()?;
    Ok(ValueBound {
        retained: nodes.checked_mul(bytes).ok_or(BoundError::Capacity)?,
        peak: nodes
            .checked_mul(2)
            .and_then(|nodes| nodes.checked_add(1))
            .and_then(|nodes| nodes.checked_mul(bytes))
            .ok_or(BoundError::Capacity)?,
    })
}

/// Measure the same native Value footprint without a DOM, retaining full-slice Serde diagnostics.
pub fn value_bound_from_slice(input: &[u8], parent_depth: usize) -> Result<ValueBound, JsonError> {
    struct Bound(usize);
    impl<'de> DeserializeSeed<'de> for Bound {
        type Value = ValueBound;

        fn deserialize<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<ValueBound, D::Error> {
            deserializer.deserialize_any(self)
        }
    }
    impl<'de> Visitor<'de> for Bound {
        type Value = ValueBound;

        fn expecting(&self, output: &mut Formatter<'_>) -> FmtResult {
            output.write_str("a JSON value")
        }

        fn visit_unit<E: DeserializeError>(self) -> Result<ValueBound, E> {
            Ok(ValueBound::default())
        }
        fn visit_bool<E: DeserializeError>(self, _: bool) -> Result<ValueBound, E> {
            Ok(ValueBound::default())
        }
        fn visit_i64<E: DeserializeError>(self, value: i64) -> Result<ValueBound, E> {
            let retained = value.unsigned_abs().checked_ilog10().unwrap_or(0) as usize
                + 1
                + usize::from(value < 0);
            Ok(ValueBound {
                retained,
                peak: retained.max(32),
            })
        }
        fn visit_u64<E: DeserializeError>(self, value: u64) -> Result<ValueBound, E> {
            let retained = value.checked_ilog10().unwrap_or(0) as usize + 1;
            Ok(ValueBound {
                retained,
                peak: retained.max(32),
            })
        }
        fn visit_f64<E: DeserializeError>(self, _: f64) -> Result<ValueBound, E> {
            Ok(ValueBound {
                retained: 32,
                peak: 32,
            })
        }
        fn visit_str<E: DeserializeError>(self, text: &str) -> Result<ValueBound, E> {
            Ok(ValueBound {
                retained: text.len(),
                peak: text.len(),
            })
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<ValueBound, A::Error> {
            let depth = self
                .0
                .checked_add(1)
                .filter(|depth| *depth < 128)
                .ok_or_else(|| A::Error::custom("JSON recursion limit"))?;
            let mut result = ValueBound::default();
            let mut length = 0usize;
            while let Some(value) = sequence.next_element_seed(Bound(depth))? {
                length = length
                    .checked_add(1)
                    .ok_or_else(|| A::Error::custom("JSON node overflow"))?;
                result = result.add(value).map_err(A::Error::custom)?;
            }
            let capacity = if length == 0 {
                0
            } else {
                length
                    .max(4)
                    .checked_next_power_of_two()
                    .ok_or_else(|| A::Error::custom("JSON vector capacity overflow"))?
            };
            let bytes = Layout::array::<Value>(capacity)
                .map_err(|_| A::Error::custom("JSON vector layout overflow"))?
                .size();
            result
                .add(ValueBound {
                    retained: bytes,
                    peak: bytes
                        .checked_mul(2)
                        .ok_or_else(|| A::Error::custom("JSON vector peak overflow"))?,
                })
                .map_err(A::Error::custom)
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<ValueBound, A::Error> {
            let depth = self
                .0
                .checked_add(1)
                .filter(|depth| *depth < 128)
                .ok_or_else(|| A::Error::custom("JSON recursion limit"))?;
            let mut result = ValueBound::default();
            let mut entries = 0usize;
            while let Some(key) = map.next_key_seed(KeyLength)? {
                entries = entries
                    .checked_add(1)
                    .ok_or_else(|| A::Error::custom("JSON map overflow"))?;
                let value = map.next_value_seed(Bound(depth))?;
                result = result
                    .add(value)
                    .and_then(|result| {
                        result.add(ValueBound {
                            retained: key,
                            peak: key,
                        })
                    })
                    .map_err(A::Error::custom)?;
            }
            result
                .add(map_bound(entries).map_err(A::Error::custom)?)
                .map_err(A::Error::custom)
        }
    }
    struct KeyLength;
    impl<'de> DeserializeSeed<'de> for KeyLength {
        type Value = usize;

        fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<usize, D::Error> {
            struct Key;
            impl<'de> Visitor<'de> for Key {
                type Value = usize;
                fn expecting(&self, output: &mut Formatter<'_>) -> FmtResult {
                    output.write_str("a JSON map key")
                }
                fn visit_str<E: DeserializeError>(self, text: &str) -> Result<usize, E> {
                    Ok(text.len())
                }
            }
            deserializer.deserialize_identifier(Key)
        }
    }
    let mut parser = SerdeJsonDeserializer::from_slice(input);
    let result = Bound(parent_depth).deserialize(&mut parser)?;
    parser.end()?;
    Ok(result)
}

/// No allocation or syntax verdict: count structural source bytes outside strings.
/// Before the first native syntax error, quote/escape parity matches JSON exactly.
pub fn prefix_graph_bound(input: &[u8]) -> Option<ValueBound> {
    let (mut arrays, mut commas, mut colons) = (0usize, 0usize, 0usize);
    let (mut quoted, mut escaped) = (false, false);
    for byte in input.iter().copied() {
        if quoted {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                quoted = false;
            }
        } else {
            match byte {
                b'"' => quoted = true,
                b'[' => arrays = arrays.checked_add(1)?,
                b',' => commas = commas.checked_add(1)?,
                b':' => colons = colons.checked_add(1)?,
                _ => {}
            }
        }
    }
    // Each array's first possible element is covered by its opening bracket;
    // every later element needs a comma. Object commas only increase the bound.
    let elements = commas.checked_add(arrays)?;
    let slots = elements
        .checked_mul(2)?
        .checked_add(arrays.checked_mul(4)?)?;
    let array_bytes = Layout::array::<Value>(slots).ok()?.size();
    // Every inserted native Value-map entry has a preceding colon. Empty maps
    // allocate no node; distributing entries across one-entry maps is conservative.
    let map = map_bound(1).ok()?;
    let retained = input
        .len()
        .checked_add(array_bytes)?
        .checked_add(colons.checked_mul(map.retained)?)?;
    let peak = input
        .len()
        .checked_add(array_bytes.checked_mul(2)?)?
        .checked_add(colons.checked_mul(map.peak)?)?;
    Some(ValueBound { retained, peak })
}

/// Count backing already held by a native Value, including spare string/vector capacity.
/// Opaque arbitrary-precision number tokens use their encoded length; imported
/// values retain their original owner or normalize that private allocation before transfer.
pub fn owned_value_bound(value: &Value, maximum_work: usize) -> Result<(usize, usize), BoundError> {
    fn visit(
        value: &Value,
        work: &mut usize,
        depth: usize,
        limit: usize,
    ) -> Result<usize, BoundError> {
        if depth > 128 || *work >= limit {
            return Err(BoundError::Capacity);
        }
        *work += 1;
        match value {
            Value::String(s) => Ok(s.capacity()),
            Value::Array(values) => values.iter().try_fold(
                values
                    .capacity()
                    .checked_mul(size_of::<Value>())
                    .ok_or(BoundError::Capacity)?,
                |bytes, value| {
                    bytes
                        .checked_add(visit(value, work, depth + 1, limit)?)
                        .ok_or(BoundError::Capacity)
                },
            ),
            Value::Object(map) => {
                map.iter()
                    .try_fold(map_bound(map.len())?.retained, |bytes, (key, value)| {
                        let value_bytes = visit(value, work, depth + 1, limit)?;
                        bytes
                            .checked_add(key.capacity())
                            .and_then(|n| n.checked_add(value_bytes))
                            .ok_or(BoundError::Capacity)
                    })
            }
            Value::Number(number) => Ok(number.as_str().len()),
            Value::Null | Value::Bool(_) => Ok(0),
        }
    }
    let mut work = 0;
    let bytes = visit(value, &mut work, 0, maximum_work)?;
    Ok((bytes, work))
}
