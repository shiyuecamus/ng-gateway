//! Serialize cross-library messages into admitted backing.

use crate::{admission::ByteBudget, allocation::mutable::Mutable};
use bytes::Bytes;
use serde::Serialize;
use std::io::{sink, Error as IoError, ErrorKind as StdErrorKind, Result as StdResult, Write};

struct Writer<W> {
    output: W,
    remaining: usize,
}

impl<W: Write> Write for Writer<W> {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        if bytes.len() > self.remaining {
            return Err(StdErrorKind::InvalidData.into());
        }
        let written = self.output.write(bytes)?;
        self.remaining = self
            .remaining
            .checked_sub(written)
            .ok_or(StdErrorKind::InvalidData)?;
        Ok(written)
    }

    fn flush(&mut self) -> StdResult<()> {
        self.output.flush()
    }
}

/// Write one JSON value through the caller's admitted storage and wire limit.
pub fn encode_into(output: impl Write, limit: usize, value: &impl Serialize) -> StdResult<()> {
    serde_json::to_writer(
        Writer {
            output,
            remaining: limit,
        },
        value,
    )
    .map_err(IoError::from)
}

/// Count exactly the same JSON bytes without retaining a second encoded object.
pub fn encoded_len(limit: usize, value: &impl Serialize) -> StdResult<usize> {
    let mut writer = Writer {
        output: sink(),
        remaining: limit,
    };
    serde_json::to_writer(&mut writer, value).map_err(IoError::from)?;
    Ok(limit - writer.remaining)
}

/// Charge every actual encoder buffer before growing it.
pub fn json(budget: &ByteBudget, value: &impl Serialize) -> StdResult<Bytes> {
    bounded_json(budget, budget.limit(), value)
}

/// Encode at most the operation's own wire limit, charging actual storage before growth.
pub fn bounded_json(budget: &ByteBudget, limit: usize, value: &impl Serialize) -> StdResult<Bytes> {
    let mut bytes = Mutable::with_capacity(budget, 0)?;
    encode_into(&mut bytes, limit, value)?;
    Ok(bytes.freeze())
}
