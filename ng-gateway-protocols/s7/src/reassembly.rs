//! One bounded class0 TSDU owner, driven by caller-supplied monotonic instants.

use crate::{error::Error, pdu::Pdu};
use bytes::Bytes;
use std::{
    mem,
    time::{Duration, Instant},
};

/// A negotiated application PDU can span multiple complete RFC1006 packets.
/// Only EOT ends it; additional fragments cannot extend the original deadline.
pub struct Assembly {
    maximum_bytes: usize,
    maximum_fragments: usize,
    maximum_age: Duration,
    fragments: usize,
    deadline: Option<Instant>,
    pending: Vec<u8>,
    failed: bool,
}

impl Assembly {
    /// Reject unusable budgets before any payload is retained.
    pub fn new(
        maximum_bytes: usize,
        maximum_fragments: usize,
        maximum_age: Duration,
    ) -> Result<Self, Error> {
        if !(12..=usize::from(u16::MAX)).contains(&maximum_bytes)
            || maximum_fragments == 0
            || maximum_age.is_zero()
        {
            return Err(Error::Capacity {
                resource: "TSDU configuration",
                limit: maximum_bytes,
            });
        }
        Ok(Self {
            maximum_bytes,
            maximum_fragments,
            maximum_age,
            fragments: 0,
            deadline: None,
            pending: Vec::new(),
            failed: false,
        })
    }

    /// Accept one original DT fragment. Invalid complete PDUs fail rather than
    /// becoming incomplete work. Failure poisons this exact transport owner.
    pub fn receive(
        &mut self,
        payload: &[u8],
        end: bool,
        received_at: Instant,
    ) -> Result<Option<Bytes>, Error> {
        if self.failed {
            return Err(Error::Failed { owner: "TSDU" });
        }
        let result = self.accept(payload, end, received_at);
        if result.is_err() {
            self.failed = true;
            self.pending = Vec::new();
            self.deadline = None;
            self.fragments = 0;
        }
        result
    }

    fn accept(
        &mut self,
        payload: &[u8],
        end: bool,
        received_at: Instant,
    ) -> Result<Option<Bytes>, Error> {
        if payload.is_empty() {
            return Err(Error::Field {
                field: "empty S7 fragment",
                value: 0,
            });
        }
        let deadline = match self.deadline {
            Some(deadline) => deadline,
            None => received_at
                .checked_add(self.maximum_age)
                .ok_or(Error::Deadline { operation: "TSDU" })?,
        };
        if received_at >= deadline {
            return Err(Error::Deadline { operation: "TSDU" });
        }
        let fragments = self.fragments.checked_add(1).ok_or(Error::Capacity {
            resource: "TSDU fragments",
            limit: self.maximum_fragments,
        })?;
        if fragments > self.maximum_fragments {
            return Err(Error::Capacity {
                resource: "TSDU fragments",
                limit: self.maximum_fragments,
            });
        }
        let bytes = self
            .pending
            .len()
            .checked_add(payload.len())
            .filter(|bytes| *bytes <= self.maximum_bytes)
            .ok_or(Error::Capacity {
                resource: "TSDU bytes",
                limit: self.maximum_bytes,
            })?;
        if self.fragments == 0 && end {
            Pdu::try_from(payload)?;
            return Ok(Some(Bytes::copy_from_slice(payload)));
        }
        if self.pending.capacity() < bytes {
            let capacity = self
                .pending
                .capacity()
                .max(32)
                .saturating_mul(2)
                .min(self.maximum_bytes)
                .max(bytes);
            self.pending
                .try_reserve_exact(capacity - self.pending.len())
                .map_err(|_| Error::Capacity {
                    resource: "TSDU allocation",
                    limit: self.maximum_bytes,
                })?;
        }
        self.pending.extend_from_slice(payload);
        self.fragments = fragments;
        self.deadline = Some(deadline);
        if !end {
            return Ok(None);
        }
        Pdu::try_from(self.pending.as_slice())?;
        self.fragments = 0;
        self.deadline = None;
        Ok(Some(Bytes::from(mem::take(&mut self.pending))))
    }

    /// The caller schedules this exact original assembly deadline.
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// A quiet incomplete TSDU still expires without waiting for another fragment.
    pub fn expire(&mut self, now: Instant) -> Result<(), Error> {
        if self.failed {
            return Err(Error::Failed { owner: "TSDU" });
        }
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.failed = true;
            self.pending = Vec::new();
            self.fragments = 0;
            self.deadline = None;
            return Err(Error::Deadline { operation: "TSDU" });
        }
        Ok(())
    }
}
