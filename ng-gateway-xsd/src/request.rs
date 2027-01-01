//! Exact one-document framing, with no path or schema text in the request.
use crate::{
    dialect::Dialect,
    engine::{Assessment, Schema},
    wire,
};
use std::{
    ffi::OsString,
    io::{Read, Result as StdResult, Write},
};

/// Validated before reading the instance or compiling the closed schema graph.
pub(super) struct Request {
    dialect: Dialect,
    length: usize,
    maximum: usize,
    pub(super) heap: usize,
    diagnostics: usize,
}

impl Request {
    /// The host passes its SDK build stamp. The independent installation
    /// probe verifies the actual host digest outside the process instead.
    pub(super) fn parse(mut args: impl Iterator<Item = OsString>, build: &str) -> Option<Self> {
        let dialect = args.next()?.to_str()?.parse().ok()?;
        let length = number(args.next()?)?;
        let maximum = number(args.next()?)?;
        let heap = number(args.next()?)?;
        let diagnostics = number(args.next()?)?;
        if length > maximum
            || maximum > wire::MAX_INPUT_BYTES
            || heap as u64 > wire::MAX_HEAP_BYTES
            || diagnostics > wire::MAX_DIAGNOSTIC_BYTES
            || args.next().is_some_and(|id| id != build)
            || args.next().is_some()
        {
            return None;
        }
        Some(Self {
            dialect,
            length,
            maximum,
            heap,
            diagnostics,
        })
    }

    /// The output is committed last, after all input, validation and bounded
    /// diagnostics. A truncated body or trailing byte has no schema verdict.
    pub(super) fn execute(
        self,
        mut input: impl Read,
        mut output: impl Write,
        mut diagnostic: impl Write,
    ) -> StdResult<i32> {
        let mut xml = Vec::new();
        if xml.try_reserve_exact(self.length).is_err() {
            return Ok(wire::NATIVE_MEMORY);
        }
        xml.resize(self.length, 0);
        input.read_exact(&mut xml)?;
        if input.read(&mut [0])? != 0 {
            return Ok(wire::UNAVAILABLE);
        }
        let Ok(schema) = Schema::try_from(self.dialect) else {
            return Ok(wire::UNAVAILABLE);
        };
        let (marker, code) = match schema.assess(&xml, self.maximum) {
            Assessment::Valid => (wire::VALID, 0),
            Assessment::Rejected(reason) => {
                if reason.len() + wire::REJECTED.len() > self.diagnostics {
                    return Ok(wire::DIAGNOSTICS);
                }
                diagnostic.write_all(reason.as_bytes())?;
                diagnostic.flush()?;
                (wire::REJECTED, wire::INVALID)
            }
            Assessment::Unavailable => return Ok(wire::UNAVAILABLE),
        };
        output.write_all(marker)?;
        output.flush()?;
        Ok(code)
    }
}

/// Reject signs, zeroes, leading padding, non-ASCII and overflow.
fn number(value: OsString) -> Option<usize> {
    let digits = value.to_str()?;
    if digits.starts_with('0') || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}
