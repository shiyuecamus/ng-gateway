//! Canonical bounded content evidence for staged database projections.
use ng_gateway_domain::error::{storage::WriterError, NGError, NGResult};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult, Write};

struct Meter {
    hash: Sha256,
    remaining: usize,
}
impl Write for Meter {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        self.remaining = self
            .remaining
            .checked_sub(bytes.len())
            .ok_or(StdErrorKind::FileTooLarge)?;
        self.hash.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}
impl Meter {
    fn encode(&mut self, value: &impl Serialize) -> NGResult<()> {
        serde_json::to_writer(self, value).map_err(|error| {
            if error.io_error_kind() == Some(StdErrorKind::FileTooLarge) {
                NGError::from(WriterError::TooLarge)
            } else {
                NGError::from(error)
            }
        })
    }
}

/// Preserve serde's original encoding and hash its bytes without a temporary JSON buffer.
pub(crate) fn bounded_json(value: &impl Serialize, maximum: usize) -> NGResult<([u8; 32], usize)> {
    let mut meter = Meter {
        hash: Sha256::new(),
        remaining: maximum,
    };
    meter.encode(value)?;
    Ok((meter.hash.finalize().into(), maximum - meter.remaining))
}

/// Row-tagged, self-delimiting JSON records from one canonical SQLite projection.
pub(crate) struct Transcript {
    meter: Meter,
    maximum: usize,
    rows: usize,
}
impl Transcript {
    pub(crate) fn new(maximum: usize) -> Self {
        Self {
            meter: Meter {
                hash: Sha256::new(),
                remaining: maximum,
            },
            maximum,
            rows: 0,
        }
    }
    pub(crate) fn row(&mut self, kind: u8, row: &impl Serialize) -> NGResult<()> {
        self.meter.encode(&(kind, row))?;
        self.rows = self.rows.checked_add(1).ok_or(WriterError::TooLarge)?;
        Ok(())
    }
    pub(crate) fn finish(self) -> ([u8; 32], usize, usize) {
        (
            self.meter.hash.finalize().into(),
            self.maximum - self.meter.remaining,
            self.rows,
        )
    }
}

/// Single-pass JSON for an actual storage boundary. While a vector is growing,
/// both the previous backing and the complete replacement are admitted.
pub(crate) struct Encoded {
    pub bytes: Vec<u8>,
    pub credit: ByteLease,
}

struct Encoder {
    result: Encoded,
    maximum: usize,
    capacity_refused: bool,
}

impl Write for Encoder {
    fn write(&mut self, data: &[u8]) -> StdResult<usize> {
        let next = self
            .result
            .bytes
            .len()
            .checked_add(data.len())
            .filter(|n| *n <= self.maximum)
            .ok_or_else(|| IoError::other("encoded command exceeds its byte limit"))?;
        if next > self.result.bytes.capacity() {
            let capacity = self
                .result
                .bytes
                .capacity()
                .saturating_mul(2)
                .max(256)
                .max(next)
                .min(self.maximum);
            self.capacity_refused = true;
            let mut charge = self
                .result
                .credit
                .budget()
                .reserve(capacity)
                .ok_or_else(|| IoError::other("command allocation refused"))?;
            self.result
                .bytes
                .try_reserve_exact(capacity - self.result.bytes.len())
                .map_err(IoError::other)?;
            if !charge.grow(self.result.bytes.capacity().saturating_sub(capacity)) {
                return Err(IoError::other(
                    "command allocation exceeded its reservation",
                ));
            }
            self.result.credit = charge;
            self.capacity_refused = false;
        }
        self.result.bytes.extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

impl Encoded {
    pub(crate) fn json(
        value: &impl Serialize,
        maximum: usize,
        budget: &ByteBudget,
    ) -> NGResult<Self> {
        let mut out = Encoder {
            maximum,
            result: Self {
                bytes: Vec::new(),
                credit: ByteLease::new(budget.clone()),
            },
            capacity_refused: false,
        };
        serde_json::to_writer(&mut out, value).map_err(|error| {
            if out.capacity_refused {
                NGError::from(WriterError::Capacity)
            } else if error.is_io() {
                NGError::from(WriterError::TooLarge)
            } else {
                NGError::from(error)
            }
        })?;
        Ok(out.result)
    }

    pub(crate) fn digest(&self) -> [u8; 32] {
        Sha256::digest(&self.bytes).into()
    }
}

#[cfg(test)]
mod tests {
    use super::{bounded_json, Transcript};
    use ng_gateway_domain::error::{
        storage::{StorageError, WriterError},
        NGError, NGResult,
    };

    #[test]
    fn evidence_byte_limits_reject_before_publication_with_typed_capacity() -> NGResult<()> {
        assert_eq!(bounded_json(&"温", 5)?.1, 5);
        assert!(matches!(
            bounded_json(&"温", 4),
            Err(NGError::StorageError(StorageError::Writer(
                WriterError::TooLarge
            )))
        ));
        let mut exact = Transcript::new(9);
        exact.row(1, &"温")?;
        assert_eq!(exact.finish().1, 9);
        let mut short = Transcript::new(8);
        assert!(matches!(
            short.row(1, &"温"),
            Err(NGError::StorageError(StorageError::Writer(
                WriterError::TooLarge
            )))
        ));
        Ok(())
    }
}
