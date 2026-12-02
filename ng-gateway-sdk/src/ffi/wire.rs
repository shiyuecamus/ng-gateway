//! Serialize cross-library messages into admitted backing.

use crate::{admission::ByteBudget, allocation::mutable::Mutable};
use bytes::Bytes;
use serde::Serialize;
use std::io;

struct Writer<W> {
    output: W,
    remaining: usize,
}

impl<W: io::Write> io::Write for Writer<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.remaining {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let written = self.output.write(bytes)?;
        self.remaining = self
            .remaining
            .checked_sub(written)
            .ok_or(io::ErrorKind::InvalidData)?;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

/// Write one JSON value through the caller's admitted storage and wire limit.
pub fn encode_into(output: impl io::Write, limit: usize, value: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(
        Writer {
            output,
            remaining: limit,
        },
        value,
    )
    .map_err(io::Error::from)
}

/// Charge every actual encoder buffer before growing it.
pub fn json(budget: &ByteBudget, value: &impl Serialize) -> io::Result<Bytes> {
    bounded_json(budget, budget.limit(), value)
}

/// Encode at most the operation's own wire limit, charging actual storage before growth.
pub fn bounded_json(
    budget: &ByteBudget,
    limit: usize,
    value: &impl Serialize,
) -> io::Result<Bytes> {
    let mut bytes = Mutable::with_capacity(budget, 0)?;
    encode_into(&mut bytes, limit, value)?;
    Ok(bytes.freeze())
}
