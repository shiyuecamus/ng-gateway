//! Exact bounded send/receive windows with caller-supplied monotonic time and real-write receipts.

use crate::frame::{Sequence, MAX_FRAME_BYTES, MIN_INFORMATION_BYTES};
use std::{collections::VecDeque, time::Duration};

/// Rejected transitions never change sequence, queue ownership or retained byte charges.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    /// Count/byte/threshold or acknowledgement timing cannot form a valid protocol window.
    #[error("invalid IEC104 window configuration")]
    Configuration,
    /// No new complete transmission fits the retained count/byte allowance.
    #[error("IEC104 send window capacity exhausted")]
    Capacity,
    /// A completed write does not match this association's next sequence.
    #[error("IEC104 completed write has a foreign sequence")]
    WriteSequence,
    /// Remote acknowledgement is beyond this association's actually completed writes.
    #[error("invalid IEC104 acknowledgement")]
    Acknowledgement,
    /// Remote transmission is not the next expected sequence.
    #[error("invalid IEC104 received sequence")]
    ReceiveSequence,
    /// Monotonic input moved backward; the kernel does not read or repair a clock.
    #[error("IEC104 monotonic input moved backward")]
    Time,
}

/// Validated count, bytes and t1/t2/w obligations belong to the same association state.
#[derive(Clone, Copy)]
pub struct Limits {
    /// Maximum complete I-frames retained awaiting a peer acknowledgement.
    pub maximum_pending: u16,
    /// Maximum exact wire bytes retained by those complete transmissions.
    pub maximum_bytes: usize,
    /// Number of unacknowledged peer frames that requires a local acknowledgement.
    pub receive_threshold: u16,
    /// t1 bound for the oldest completed local transmission.
    pub acknowledgement_timeout: Duration,
    /// t2 aggregation delay measured from the first unacknowledged peer frame.
    pub receive_delay: Duration,
}

/// The association must wake no later than its first outstanding receive deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiveAck {
    /// There are no incoming I-frames awaiting an acknowledgement.
    Idle,
    /// A relative-to-association timestamp, unaffected by subsequent arrivals.
    At(Duration),
    /// Acknowledge before consuming another I-frame.
    Due,
}

struct Pending {
    sequence: Sequence,
    sent: Duration,
    bytes: usize,
}

/// Only completed local writes enter this window; expiry never manufactures a peer acknowledgement.
pub struct Window {
    limits: Limits,
    send: Sequence,
    acknowledged_send: Sequence,
    receive: Sequence,
    acknowledged_receive: Sequence,
    last_time: Duration,
    first_unacknowledged_receive: Option<Duration>,
    pending: VecDeque<Pending>,
    bytes: usize,
    written_count: u64,
    acknowledged_count: u64,
}

impl Window {
    /// Reserve the exact pending ring before runtime IO begins, with explicit initial sequence.
    pub fn new(
        limits: Limits,
        send: Sequence,
        receive: Sequence,
        now: Duration,
    ) -> Result<Self, Error> {
        if limits.maximum_pending == 0
            || limits.maximum_pending >= 32768
            || limits.receive_threshold == 0
            || limits.receive_threshold > limits.maximum_pending
            || limits.maximum_bytes < MIN_INFORMATION_BYTES
            || limits.receive_delay.is_zero()
            || limits.acknowledgement_timeout <= limits.receive_delay
        {
            return Err(Error::Configuration);
        }
        let mut pending = VecDeque::new();
        pending
            .try_reserve_exact(usize::from(limits.maximum_pending))
            .map_err(|_| Error::Capacity)?;
        Ok(Self {
            limits,
            send,
            acknowledged_send: send,
            receive,
            acknowledged_receive: receive,
            last_time: now,
            first_unacknowledged_receive: None,
            pending,
            bytes: 0,
            written_count: 0,
            acknowledged_count: 0,
        })
    }
    /// Cumulative complete local writes on this association, independent of sequence wrap.
    pub fn written_count(&self) -> u64 {
        self.written_count
    }
    /// Validated cumulative peer acknowledgement, without 15-bit wrap ambiguity.
    pub fn acknowledged_count(&self) -> u64 {
        self.acknowledged_count
    }
    /// Exact next sequence for a prospective write; this is not a transmission receipt.
    pub fn send_sequence(&self) -> Sequence {
        self.send
    }
    /// Exact next expected peer sequence.
    pub fn receive_sequence(&self) -> Sequence {
        self.receive
    }
    /// Count of complete local writes still awaiting valid peer acknowledgement.
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }
    /// Exact retained byte charge for unacknowledged complete writes.
    pub fn pending_bytes(&self) -> usize {
        self.bytes
    }
    /// Available count slots do not grant a byte reservation or claim a completed write.
    pub fn available_slots(&self) -> usize {
        usize::from(self.limits.maximum_pending) - self.pending.len()
    }
    /// Record only a completed local write; no queue admission, timeout or partial write qualifies.
    pub fn written(
        &mut self,
        sequence: Sequence,
        bytes: usize,
        now: Duration,
    ) -> Result<(), Error> {
        if now < self.last_time {
            return Err(Error::Time);
        }
        if sequence != self.send {
            return Err(Error::WriteSequence);
        }
        let total = self.bytes.checked_add(bytes).ok_or(Error::Capacity)?;
        let written_count = self.written_count.checked_add(1).ok_or(Error::Capacity)?;
        if !(MIN_INFORMATION_BYTES..=MAX_FRAME_BYTES).contains(&bytes)
            || self.available_slots() == 0
            || total > self.limits.maximum_bytes
        {
            return Err(Error::Capacity);
        }
        self.pending.push_back(Pending {
            sequence,
            sent: now,
            bytes,
        });
        self.bytes = total;
        self.written_count = written_count;
        self.send = self.send.next();
        self.last_time = now;
        self.acknowledged_receive = self.receive;
        self.first_unacknowledged_receive = None;
        Ok(())
    }
    /// Validate the complete prefix before releasing any count/byte ownership.
    pub fn acknowledge(&mut self, receive: Sequence) -> Result<(), Error> {
        let count = usize::from(self.acknowledged_send.distance(receive));
        let acknowledged_count = self
            .acknowledged_count
            .checked_add(count as u64)
            .ok_or(Error::Acknowledgement)?;
        if count > self.pending.len() {
            return Err(Error::Acknowledgement);
        }
        let mut expected = self.acknowledged_send;
        let mut released = 0usize;
        for item in self.pending.iter().take(count) {
            if item.sequence != expected {
                return Err(Error::Acknowledgement);
            }
            expected = expected.next();
            released = released
                .checked_add(item.bytes)
                .ok_or(Error::Acknowledgement)?;
        }
        let bytes = self
            .bytes
            .checked_sub(released)
            .ok_or(Error::Acknowledgement)?;
        for _ in 0..count {
            self.pending.pop_front();
        }
        self.bytes = bytes;
        self.acknowledged_send = receive;
        self.acknowledged_count = acknowledged_count;
        Ok(())
    }
    /// Accept one complete peer I-frame using explicit monotonic reception time.
    pub fn received(
        &mut self,
        send: Sequence,
        receive: Sequence,
        now: Duration,
    ) -> Result<(), Error> {
        if now < self.last_time {
            return Err(Error::Time);
        }
        if send != self.receive {
            return Err(Error::ReceiveSequence);
        }
        self.acknowledge(receive)?;
        if self.first_unacknowledged_receive.is_none() {
            self.first_unacknowledged_receive = Some(now);
        }
        self.receive = self.receive.next();
        self.last_time = now;
        Ok(())
    }
    /// A real local S/I acknowledgement write releases only the receive aggregation obligation.
    pub fn receive_acknowledgement_written(&mut self) {
        self.acknowledged_receive = self.receive;
        self.first_unacknowledged_receive = None;
    }
    /// A due acknowledgement is a send obligation, never a write receipt.
    pub fn receive_acknowledgement(&self, now: Duration) -> Result<ReceiveAck, Error> {
        if now < self.last_time {
            return Err(Error::Time);
        }
        let Some(first) = self.first_unacknowledged_receive else {
            return Ok(ReceiveAck::Idle);
        };
        if self.acknowledged_receive.distance(self.receive) >= self.limits.receive_threshold {
            return Ok(ReceiveAck::Due);
        }
        let deadline = first
            .checked_add(self.limits.receive_delay)
            .ok_or(Error::Time)?;
        Ok(if now >= deadline {
            ReceiveAck::Due
        } else {
            ReceiveAck::At(deadline)
        })
    }
    /// The oldest t1 expiry requires association termination; retained writes remain unacknowledged.
    pub fn expired(&self, now: Duration) -> Result<Option<Sequence>, Error> {
        if now < self.last_time {
            return Err(Error::Time);
        }
        Ok(self
            .pending
            .front()
            .filter(|item| now.saturating_sub(item.sent) >= self.limits.acknowledgement_timeout)
            .map(|item| item.sequence))
    }
}
