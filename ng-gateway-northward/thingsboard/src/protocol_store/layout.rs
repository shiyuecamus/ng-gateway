//! Allocation-only preflight for the pinned official v4 checkpoint codec version one.

use rumqttc::{PersistedFilter, PersistedIncomingQos2, PersistedRequest, PersistedSession};
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    mem::size_of,
};

/// Checked public data allocation required by canonical decode, before it can reserve vectors.
pub(super) struct DecodeLayout {
    pub bytes: usize,
}

struct Cursor<'a> {
    bytes: &'a [u8],
    position: usize,
    allocation: usize,
}

impl DecodeLayout {
    pub(super) fn inspect(bytes: &[u8]) -> StdResult<Self> {
        let mut cursor = Cursor {
            bytes,
            position: 0,
            allocation: size_of::<PersistedSession>(),
        };
        if cursor.take(7)? != b"RMQSESS" || cursor.take(3)? != [4, 0, 1] {
            return Err(invalid());
        }
        cursor.take(2)?; // Native model version is validated by the canonical restore path.
        cursor.binary()?; // Client identifier.
        cursor.take(8)?; // clean, inflight, ack mode, last packet id, last PUBACK.
        let requests = cursor.count(3, size_of::<PersistedRequest>())?;
        for _ in 0..requests {
            match cursor.take(1)?[0] {
                1 => {
                    cursor.take(3)?;
                    cursor.binary()?;
                    cursor.take(2)?;
                    cursor.binary()?;
                }
                2 => {
                    cursor.take(2)?;
                }
                3 => {
                    cursor.take(2)?;
                    let filters = cursor.count(5, size_of::<PersistedFilter>())?;
                    for _ in 0..filters {
                        cursor.binary()?;
                        cursor.take(1)?;
                    }
                }
                4 => {
                    cursor.take(2)?;
                    let topics = cursor.count(4, size_of::<String>())?;
                    for _ in 0..topics {
                        cursor.binary()?;
                    }
                }
                _ => return Err(invalid()),
            }
        }
        let incoming = cursor.count(2, size_of::<PersistedIncomingQos2>())?;
        cursor.take(incoming.checked_mul(2).ok_or_else(invalid)?)?;
        if cursor.position != bytes.len() {
            return Err(invalid());
        }
        Ok(Self {
            bytes: cursor.allocation,
        })
    }
}

impl<'a> Cursor<'a> {
    fn take(&mut self, count: usize) -> StdResult<&'a [u8]> {
        let end = self.position.checked_add(count).ok_or_else(invalid)?;
        let value = self.bytes.get(self.position..end).ok_or_else(invalid)?;
        self.position = end;
        Ok(value)
    }

    fn length(&mut self) -> StdResult<usize> {
        let bytes = self.take(4)?;
        Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize)
    }

    fn charge(&mut self, bytes: usize) -> StdResult<()> {
        self.allocation = self.allocation.checked_add(bytes).ok_or_else(invalid)?;
        Ok(())
    }

    fn binary(&mut self) -> StdResult<()> {
        let length = self.length()?;
        if length > 268_435_455 {
            return Err(invalid());
        }
        self.take(length)?;
        self.charge(length)
    }

    fn count(&mut self, minimum_wire: usize, item_bytes: usize) -> StdResult<usize> {
        let count = self.length()?;
        if count > 1_000_000 || count > (self.bytes.len() - self.position) / minimum_wire {
            return Err(invalid());
        }
        self.charge(count.checked_mul(item_bytes).ok_or_else(invalid)?)?;
        Ok(count)
    }
}

fn invalid() -> IoError {
    IoError::new(
        StdErrorKind::InvalidData,
        "invalid native MQTT checkpoint allocation layout",
    )
}
