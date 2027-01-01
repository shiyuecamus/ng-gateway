//! A single association's bounded monitor stream. Loss is ordered with its data prefix.
//! A loss marker owns neither a frame nor a second queue reservation.

use super::ReceivedAsdu;
use chrono::{DateTime, Utc};
use ng_proto_iec104::{asdu::Address, monitoring::Message};
use parking_lot::Mutex;
use std::{collections::VecDeque, sync::Arc, time::Instant};
use tokio::sync::Notify;

/// Each admitted payload has already been detached and is at most one IEC 104 frame.
const CAPACITY: usize = 1024;

/// The smallest safe scope of a contiguous run of unadmitted frames.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Scope {
    /// Every lost object maps to this single monitoring coordinate.
    Point {
        station: u16,
        address: Address,
        type_id: u8,
    },
    /// Multiple or undecodable objects on a known station.
    Station(u16),
    /// No single station owns the missing range.
    Association,
}

impl Scope {
    fn received(data: &ReceivedAsdu) -> Self {
        let id = data.asdu.identifier;
        let station = id.common_address;
        if station == 0 || station == u16::MAX {
            return Self::Association;
        }
        let Ok(message) = Message::try_from((id, data.asdu.raw.as_ref())) else {
            return Self::Station(station);
        };
        let mut objects = message.into_iter();
        let Some(first) = objects.next() else {
            return Self::Station(station);
        };
        if objects.any(|next| next.address != first.address) {
            return Self::Station(station);
        }
        Self::Point {
            station,
            address: first.address,
            type_id: u8::from(id.type_id),
        }
    }

    /// The common address remains known only while all missed frames agree.
    pub fn station(self) -> Option<u16> {
        match self {
            Self::Point { station, .. } | Self::Station(station) => Some(station),
            Self::Association => None,
        }
    }

    fn merge(self, other: Self) -> Self {
        if self == other {
            return self;
        }
        match (self.station(), other.station()) {
            (Some(left), Some(right)) if left == right => Self::Station(left),
            _ => Self::Association,
        }
    }
}

/// One or more missing monitoring ASDUs. Source ordinals do not wrap with N(S).
#[derive(Debug, Clone, Copy)]
pub struct Gap {
    /// First missing association-local application ordinal, starting at 1.
    pub first: u64,
    /// Last missing ordinal, inclusive.
    pub last: u64,
    /// Original 15-bit sender sequence at the beginning of this range.
    pub first_send: u16,
    /// Last original sender sequence. Control responses may occur in between.
    pub last_send: u16,
    /// Latest known affected coordinates.
    pub scope: Scope,
    /// A later read-only mapping must not inherit an earlier lost observation.
    pub received_at: Instant,
    /// Host timestamp of the last missing frame.
    pub received_time: DateTime<Utc>,
}

impl Gap {
    /// Count dropped monitoring frames only, excluding correlated command responses.
    pub fn count(self) -> u64 {
        self.last - self.first + 1
    }
}

/// A stale marker must be observed before any subsequent frame can restore current state.
#[derive(Debug)]
pub enum Event {
    /// A complete, admitted ASDU.
    Frame(ReceivedAsdu),
    /// A missing suffix of an earlier prefix.
    Gap(Gap),
}

#[derive(Debug)]
struct Entry {
    before: Option<Gap>,
    data: ReceivedAsdu,
}

#[derive(Debug)]
struct State {
    data: VecDeque<Entry>,
    tail: Option<Gap>,
    closed: bool,
}

#[derive(Debug)]
struct Queue {
    state: Mutex<State>,
    ready: Notify,
}

/// Exclusive I/O task owner. Its critical section never invokes the host or awaits.
#[derive(Debug)]
pub(super) struct Sender(Arc<Queue>);

/// The only application consumer for this association.
#[derive(Debug)]
pub struct Receiver(Arc<Queue>);

pub(super) fn channel() -> (Sender, Receiver) {
    let queue = Arc::new(Queue {
        state: Mutex::new(State {
            data: VecDeque::with_capacity(CAPACITY),
            tail: None,
            closed: false,
        }),
        ready: Notify::new(),
    });
    (Sender(Arc::clone(&queue)), Receiver(queue))
}

impl Sender {
    /// A single inline suffix is always available even when every data slot is occupied.
    pub(super) fn offer(&self, data: ReceivedAsdu, ordinal: u64, send: u16) -> Option<bool> {
        let mut state = self.0.state.lock();
        if state.closed {
            return None;
        }
        let admitted = state.data.len() < CAPACITY;
        if admitted {
            let before = state.tail.take();
            state.data.push_back(Entry { before, data });
        } else {
            let scope = Scope::received(&data);
            if let Some(existing) = state.tail.as_mut() {
                existing.scope = existing.scope.merge(scope);
                existing.last = ordinal;
                existing.last_send = send;
                existing.received_at = data.received_at;
                existing.received_time = data.received_time;
            } else {
                state.tail = Some(Gap {
                    first: ordinal,
                    last: ordinal,
                    first_send: send,
                    last_send: send,
                    scope,
                    received_at: data.received_at,
                    received_time: data.received_time,
                });
            }
        }
        drop(state);
        self.0.ready.notify_one();
        Some(admitted)
    }
}

impl State {
    fn take(&mut self) -> Option<Event> {
        if let Some(head) = self.data.front_mut() {
            if let Some(gap) = head.before.take() {
                return Some(Event::Gap(gap));
            }
            return self.data.pop_front().map(|entry| Event::Frame(entry.data));
        }
        self.tail.take().map(Event::Gap)
    }
}
impl Receiver {
    /// Cancel-safe. No element is removed until this call can return it.
    pub async fn recv(&mut self) -> Option<Event> {
        loop {
            let notified = self.0.ready.notified();
            {
                let mut state = self.0.state.lock();
                if let Some(value) = state.take() {
                    return Some(value);
                }
                if state.closed {
                    return None;
                }
            }
            notified.await;
        }
    }
    /// Drain an already witnessed interrogation boundary without waiting for another frame.
    pub fn try_recv(&mut self) -> Option<Event> {
        self.0.state.lock().take()
    }

    /// Count only retained payloads, independent of the number of missing frames.
    #[cfg(test)]
    pub(super) fn queued_frames(&self) -> usize {
        self.0.state.lock().data.len()
    }
}
impl Drop for Receiver {
    fn drop(&mut self) {
        let mut state = self.0.state.lock();
        state.closed = true;
        state.data.clear();
        state.tail = None;
    }
}
impl Drop for Sender {
    fn drop(&mut self) {
        self.0.state.lock().closed = true;
        self.0.ready.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result as AnyhowResult;
    use bytes::Bytes;
    use ng_proto_iec104::asdu::Asdu;

    fn sample(ca: u8, ioa: u8) -> AnyhowResult<ReceivedAsdu> {
        Ok(ReceivedAsdu {
            asdu: Asdu::try_from(Bytes::from(vec![1, 1, 3, 0, ca, 0, ioa, 0, 0, 1]))?,
            received_time: Utc::now(),
            received_at: Instant::now(),
        })
    }

    #[tokio::test]
    async fn full_queue_preserves_a_trailing_gap_and_orders_each_resumed_frame() -> AnyhowResult<()>
    {
        let (sender, mut receiver) = channel();
        for index in 0..CAPACITY {
            assert_eq!(
                sender.offer(sample(1, 7)?, index as u64 + 1, index as u16),
                Some(true)
            );
        }
        assert_eq!(sender.offer(sample(1, 7)?, 1025, 32767), Some(false));
        assert_eq!(sender.offer(sample(1, 8)?, 1026, 0), Some(false));
        assert!(matches!(receiver.recv().await, Some(Event::Frame(_))));
        assert_eq!(sender.offer(sample(2, 9)?, 1027, 1), Some(true));
        assert_eq!(sender.offer(sample(2, 10)?, 1028, 2), Some(false));
        assert_eq!(sender.offer(sample(3, 11)?, 1029, 3), Some(false));
        for _ in 1..CAPACITY {
            assert!(matches!(receiver.try_recv(), Some(Event::Frame(_))));
        }
        let Some(Event::Gap(earlier)) = receiver.recv().await else {
            anyhow::bail!("missing station gap")
        };
        assert_eq!(
            (
                earlier.scope,
                earlier.count(),
                earlier.first_send,
                earlier.last_send
            ),
            (Scope::Station(1), 2, 32767, 0)
        );
        assert!(
            matches!(receiver.recv().await,Some(Event::Frame(frame)) if frame.asdu.identifier.common_address==2)
        );
        let Some(Event::Gap(final_gap)) = receiver.recv().await else {
            anyhow::bail!("missing association gap")
        };
        assert_eq!(
            (final_gap.scope, final_gap.first, final_gap.last),
            (Scope::Association, 1028, 1029)
        );
        assert!(receiver.try_recv().is_none());
        drop(sender);
        assert!(receiver.recv().await.is_none());
        Ok(())
    }
}
