use serde::{Deserialize, Serialize};
use wire::{Error, Value};

mod codec;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reading {
    pub value: u64,
}

pub fn direct(reading: Reading) -> Result<Reading, Error> {
    wire::from_value(wire::to_value(reading)?)
}

pub fn local_bytes(reading: Reading) -> Result<Reading, Error> {
    let payload = wire::to_vec(&reading)?;
    wire::from_slice(&payload)
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Projection {
    pub value: u64,
}

pub fn across_helpers(reading: Reading) -> Result<Projection, Error> {
    codec::decode(codec::encode(reading)?)
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Narrowed {
    pub value: u32,
}

pub fn different_scalars(reading: Reading) -> Result<Narrowed, Error> {
    let message = wire::to_string(&reading)?;
    wire::from_str(&message)
}

pub fn unrelated(reading: Reading, external: Value) -> Result<Reading, Error> {
    let measured = wire::to_value(reading)?;
    assert!(measured.is_object());
    wire::from_value(external)
}

pub fn shadowed(reading: Reading, external: Value) -> Result<Reading, Error> {
    let payload = wire::to_value(reading)?;
    assert!(payload.is_object());
    let payload = external;
    wire::from_value(payload)
}

pub fn escapes(reading: Reading, send: impl FnOnce(&[u8])) -> Result<Reading, Error> {
    let payload = wire::to_vec(&reading)?;
    send(&payload);
    wire::from_slice(&payload)
}

macro_rules! send_payload {
    ($send:ident, $payload:ident) => { $send(&$payload) };
}

pub fn macro_escape(reading: Reading, send: impl FnOnce(&[u8])) -> Result<Reading, Error> {
    let payload = wire::to_vec(&reading)?;
    send_payload!(send, payload);
    wire::from_slice(&payload)
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Normalized {
    pub value: u64,
    #[serde(skip)]
    pub transient: u64,
}

pub fn normalize(reading: Normalized) -> Result<Normalized, Error> {
    wire::from_value(wire::to_value(reading)?)
}

pub fn wire_output(reading: &Reading) -> Result<Vec<u8>, Error> {
    wire::to_vec(reading)
}

pub fn wire_input(message: &[u8]) -> Result<Reading, Error> {
    wire::from_slice(message)
}

mod value {
    pub fn to_value(value: &str) -> &str {
        value.trim()
    }

    pub fn from_value(value: &str) -> usize {
        value.len()
    }
}

pub fn text_length(value: &str) -> usize {
    self::value::from_value(self::value::to_value(value))
}

#[cfg(test)]
mod tests {
    use super::{
        across_helpers, different_scalars, direct, escapes, local_bytes, macro_escape, normalize,
        shadowed, text_length, unrelated, wire_input, wire_output, Normalized, Projection, Reading,
    };
    use wire::{json, Error};

    #[test]
    fn flows_have_distinct_results() -> Result<(), Error> {
        assert_eq!(direct(Reading { value: 7 })?, Reading { value: 7 });
        assert_eq!(local_bytes(Reading { value: 7 })?, Reading { value: 7 });
        assert_eq!(
            across_helpers(Reading { value: u64::MAX })?,
            Projection { value: u64::MAX }
        );
        assert!(different_scalars(Reading { value: u64::MAX }).is_err());
        assert_eq!(
            unrelated(Reading { value: 7 }, json!({"value":11}))?,
            Reading { value: 11 }
        );
        assert_eq!(
            shadowed(Reading { value: 7 }, json!({"value":13}))?,
            Reading { value: 13 }
        );
        assert_eq!(wire_input(&wire_output(&Reading { value: 17 })?)?, Reading { value: 17 });
        let mut sent = Vec::new();
        assert_eq!(
            escapes(Reading { value: 19 }, |payload| sent.extend_from_slice(payload))?,
            Reading { value: 19 }
        );
        assert_eq!(wire_input(&sent)?, Reading { value: 19 });
        let mut captured = Vec::new();
        assert_eq!(
            macro_escape(Reading { value: 23 }, |payload| captured.extend_from_slice(payload))?,
            Reading { value: 23 }
        );
        assert_eq!(wire_input(&captured)?, Reading { value: 23 });
        assert_eq!(normalize(Normalized { value: 21, transient: 99 })?,
                   Normalized { value: 21, transient: 0 });
        assert_eq!(text_length(" a "), 1);
        Ok(())
    }
}
