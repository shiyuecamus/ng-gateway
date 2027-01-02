//! Bounded input conversion through Serde/serde_json, preserving public JSON variants.
use super::{MappingError, MappingLimits};
use crate::{
    mapping::control::MappingControl,
    payload::{ControlledWriter, PayloadBuffer},
};
use serde::{
    de::{DeserializeSeed, Error as _, MapAccess, SeqAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use serde_json::{
    value::RawValue, Deserializer as SerdeJsonDeserializer, Error as JsonError, Map, Number, Value,
};
use std::{
    fmt::{Formatter, Result as FmtResult},
    io::{ErrorKind as StdErrorKind, Result as StdResult, Write},
};

/// Logical shape; output-path depth admission happens before wrapping this value.
pub(super) struct Stats {
    pub nodes: usize,
    pub bytes: usize,
    pub depth: usize,
}

/// Inspect a public JSON value before native copying or mapped-output insertion.
pub(super) fn check_value(
    value: &Value,
    limits: &MappingLimits,
    control: &MappingControl,
) -> Result<Stats, MappingError> {
    fn walk(
        value: &Value,
        depth: usize,
        limits: &MappingLimits,
        control: &MappingControl,
    ) -> Result<Stats, MappingError> {
        if depth > limits.max_depth {
            return Err(MappingError::Limit("input/output value depth"));
        }
        control.check()?;
        let mut out = Stats {
            nodes: 1,
            bytes: 0,
            depth,
        };
        match value {
            Value::String(text) => {
                out.bytes = text.len();
            }
            Value::Number(number) => {
                out.bytes = number.as_str().len();
            }
            Value::Array(values) => {
                for value in values {
                    let child = walk(value, depth + 1, limits, control)?;
                    out.nodes = out.nodes.saturating_add(child.nodes);
                    out.bytes = out.bytes.saturating_add(child.bytes);
                    out.depth = out.depth.max(child.depth);
                    if out.nodes > limits.max_value_nodes || out.bytes > limits.max_value_bytes {
                        return Err(MappingError::Limit("input/output value shape"));
                    }
                }
            }
            Value::Object(values) => {
                for (key, value) in values {
                    let child = walk(value, depth + 1, limits, control)?;
                    out.nodes = out.nodes.saturating_add(child.nodes);
                    out.bytes = out
                        .bytes
                        .saturating_add(key.len())
                        .saturating_add(child.bytes);
                    out.depth = out.depth.max(child.depth);
                    if out.nodes > limits.max_value_nodes || out.bytes > limits.max_value_bytes {
                        return Err(MappingError::Limit("input/output value shape"));
                    }
                }
            }
            Value::Bool(_) | Value::Null => {}
        }
        if out.nodes > limits.max_value_nodes || out.bytes > limits.max_value_bytes {
            return Err(MappingError::Limit("input/output value shape"));
        }
        Ok(out)
    }
    walk(value, 1, limits, control)
}

/// Serialize borrowed domain data only into a fallible, byte-bounded input receiver.
pub(super) fn from_serializable(
    value: &impl Serialize,
    limits: &MappingLimits,
    control: &MappingControl,
) -> Result<Value, MappingError> {
    control.check()?;
    limits.validate()?;
    let mut output = PayloadBuffer::new(limits.max_value_bytes);
    let mut output = ControlledWriter {
        output: &mut output,
        control,
    };
    serde_json::to_writer(&mut output, value).map_err(|error| {
        if error.io_error_kind() == Some(StdErrorKind::ConnectionAborted) {
            MappingError::Cancelled
        } else if error.io_error_kind() == Some(StdErrorKind::TimedOut) {
            MappingError::DeadlineElapsed
        } else if error.io_error_kind() == Some(StdErrorKind::OutOfMemory) {
            MappingError::Allocation
        } else {
            MappingError::Limit("mapping serialized input bytes")
        }
    })?;
    decode(output.output.as_ref(), limits, control)
}

/// Decode by borrowing RawValue slices; count/depth admission precedes each owned value.
/// Raw numeric text is parsed as Number, so private-looking user objects stay objects.
pub(crate) fn decode(
    bytes: &[u8],
    limits: &MappingLimits,
    control: &MappingControl,
) -> Result<Value, MappingError> {
    control.check()?;
    limits.validate()?;
    if bytes.len() > limits.max_value_bytes {
        return Err(MappingError::Limit("mapping input bytes"));
    }
    let mut state = State {
        limits,
        nodes: 0,
        failure: None,
        control,
    };
    let result = (|| {
        let mut parser = SerdeJsonDeserializer::from_slice(bytes);
        let value = Seed {
            state: &mut state,
            depth: 1,
        }
        .deserialize(&mut parser)?;
        parser.end()?;
        Ok(value)
    })();
    control.check()?;
    result.map_err(|error| {
        state
            .failure
            .take()
            .unwrap_or(MappingError::InputJson(error))
    })
}

/// One bounded decode owner spans all borrowed child slices.
struct State<'a> {
    limits: &'a MappingLimits,
    nodes: usize,
    failure: Option<MappingError>,
    control: &'a MappingControl,
}
impl State<'_> {
    fn refuse(&mut self, resource: &'static str) -> JsonError {
        self.failure = Some(MappingError::Limit(resource));
        JsonError::io(StdErrorKind::InvalidData.into())
    }
    fn value(&mut self, raw: &str, depth: usize) -> Result<Value, JsonError> {
        if let Err(error) = self.control.check() {
            self.failure = Some(error);
            return Err(JsonError::io(StdErrorKind::ConnectionAborted.into()));
        }
        if depth > self.limits.max_depth {
            return Err(self.refuse("mapping input depth"));
        }
        self.nodes = self.nodes.saturating_add(1);
        if self.nodes > self.limits.max_value_nodes {
            return Err(self.refuse("mapping input nodes"));
        }
        match raw.as_bytes().first().copied() {
            Some(b'{') => {
                let mut parser = SerdeJsonDeserializer::from_str(raw);
                parser.deserialize_map(Container { state: self, depth })
            }
            Some(b'[') => {
                let mut parser = SerdeJsonDeserializer::from_str(raw);
                parser.deserialize_seq(Container { state: self, depth })
            }
            Some(b'"') => serde_json::from_str::<String>(raw).map(Value::String),
            Some(b'n') => Ok(Value::Null),
            Some(b't') => Ok(Value::Bool(true)),
            Some(b'f') => Ok(Value::Bool(false)),
            _ => serde_json::from_str::<Number>(raw).map(Value::Number),
        }
    }
}

/// RawValue delegates syntax handling to serde_json rather than a second JSON parser.
struct Seed<'a, 'limits> {
    state: &'a mut State<'limits>,
    depth: usize,
}
impl<'de> DeserializeSeed<'de> for Seed<'_, '_> {
    type Value = Value;
    fn deserialize<D: Deserializer<'de>>(self, parser: D) -> Result<Value, D::Error> {
        if let Err(error) = self.state.control.check() {
            self.state.failure = Some(error);
            return Err(D::Error::custom("original mapping operation stopped"));
        }
        let raw = <&'de RawValue>::deserialize(parser)?;
        self.state
            .value(raw.get(), self.depth)
            .map_err(D::Error::custom)
    }
}
struct Container<'a, 'limits> {
    state: &'a mut State<'limits>,
    depth: usize,
}
impl<'de> Visitor<'de> for Container<'_, '_> {
    type Value = Value;
    fn expecting(&self, output: &mut Formatter<'_>) -> FmtResult {
        output.write_str("bounded mapping JSON container")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut values: A) -> Result<Value, A::Error> {
        let mut output = Vec::new();
        while let Some(value) = values.next_element_seed(Seed {
            state: self.state,
            depth: self.depth + 1,
        })? {
            output.try_reserve(1).map_err(|_| {
                self.state.failure = Some(MappingError::Allocation);
                A::Error::custom("mapping input allocation failed")
            })?;
            output.push(value);
        }
        Ok(Value::Array(output))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut values: A) -> Result<Value, A::Error> {
        let mut output = Map::new();
        while let Some(key) = values.next_key::<String>()? {
            let value = values.next_value_seed(Seed {
                state: self.state,
                depth: self.depth + 1,
            })?;
            output.insert(key, value);
        }
        Ok(Value::Object(output))
    }
}

/// Count escaped JSON bytes, including punctuation, before returning a mapped object.
pub(super) fn check_encoded_size(
    value: &Value,
    limit: usize,
    control: &MappingControl,
) -> Result<(), MappingError> {
    let mut counter = Length { remaining: limit };
    let mut writer = ControlledWriter {
        output: &mut counter,
        control,
    };
    let result = serde_json::to_writer(&mut writer, value);
    control.check()?;
    result.map_err(|_| MappingError::Limit("mapped JSON bytes"))
}

struct Length {
    remaining: usize,
}
impl Write for Length {
    fn write(&mut self, value: &[u8]) -> StdResult<usize> {
        self.remaining = self
            .remaining
            .checked_sub(value.len())
            .ok_or(StdErrorKind::FileTooLarge)?;
        Ok(value.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}
