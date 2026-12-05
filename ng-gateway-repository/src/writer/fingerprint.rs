//! Canonical bounded content evidence for staged database projections.
use ng_gateway_domain::error::{storage::WriterError, NGResult};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::io::{Error as IoError, Result as StdResult, Write};

struct Meter {
    hash: Sha256,
    remaining: usize,
}
impl Write for Meter {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        self.remaining = self
            .remaining
            .checked_sub(bytes.len())
            .ok_or_else(|| IoError::other("database validation evidence exceeds its budget"))?;
        self.hash.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}
/// Preserve serde's original encoding and hash its bytes without a temporary JSON buffer.
pub(crate) fn bounded_json(value: &impl Serialize, maximum: usize) -> NGResult<([u8; 32], usize)> {
    let mut meter = Meter {
        hash: Sha256::new(),
        remaining: maximum,
    };
    serde_json::to_writer(&mut meter, value)?;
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
        serde_json::to_writer(&mut self.meter, &(kind, row))?;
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
