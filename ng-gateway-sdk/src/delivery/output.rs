//! Borrowed output observations travel only on the private operation callback.
//! They never change the business message or authorize a resend.

use crate::{
    admission::ByteBudget,
    allocation::{mutable::Mutable, Buffer, Shared},
    ffi::wire,
};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::{
    borrow::Cow,
    collections::HashMap,
    fmt::{Debug, Formatter, Result as FmtResult},
    io::Result as StdResult,
    mem,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
};

/// Maximum synchronous evidence transfer including the original encoded message.
pub const MAX_FRAME: usize = 1024 * 1024;

/// Output transports with independent confirmation semantics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    /// Gateway MQTT publication.
    ThingsBoard,
    /// Kafka producer record.
    Kafka,
    /// Pulsar producer message.
    Pulsar,
}

/// Encoding selected by the actual route.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    /// Original envelope.
    Envelope,
    /// Samples by business key.
    KeyValue,
    /// One row per point.
    Rows,
    /// Customer expression plus original sample envelope.
    Mapped,
    /// Native ThingsBoard payload.
    Gateway,
}

/// The scope is derived from the original delivery handle. A producer cannot supply
/// an application ID, run ID, confirmation level or a claimed verification verdict.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Output<'a> {
    /// Actual encoded payload from the same owned message handed to the transport.
    Message {
        transport: Transport,
        format: Format,
        index: u32,
        #[serde(borrow)]
        topic: Cow<'a, str>,
        #[serde(borrow)]
        key: Option<Cow<'a, str>>,
        #[serde(borrow)]
        payload: &'a RawValue,
    },
    /// Original producer headers or properties on the same record.
    Properties {
        event_ms: i64,
        properties: Cow<'a, HashMap<String, String>>,
    },
    /// Exact physical topic chosen by the pulsar producer cache.
    PulsarTopic {
        #[serde(borrow)]
        topic: Cow<'a, str>,
    },
    /// Coordinates returned by the real producer callback.
    Kafka { partition: i32, offset: Option<i64> },
    /// Coordinates returned by the current broker.
    Pulsar {
        ledger: u64,
        entry: u64,
        partition: Option<i32>,
        batch: Option<i32>,
    },
    /// A single acknowledged native MQTT publication.
    Mqtt {
        index: u32,
        packet_id: Option<u16>,
        qos: u8,
    },
    /// The exact bound local node after the server applied it.
    AddressSpace {
        point_id: i32,
        #[serde(borrow)]
        namespace: Cow<'a, str>,
        #[serde(borrow)]
        node: Cow<'a, str>,
    },
}

/// The terminal, one-shot drain is distinct from the actual delivery receipt.
pub struct Originals {
    /// Sequence of original plugin events. Encoded backing remains charged until consumed.
    pub frames: Buffer<Bytes>,
    /// Any loss, including a final output too large to retain.
    pub gap: bool,
}

#[derive(Default)]
struct State {
    bytes: usize,
    frames: Buffer<Bytes>,
    closed: bool,
}

struct Log {
    budget: ByteBudget,
    gap: AtomicBool,
    state: Mutex<State>,
}

/// An optional per-attempt buffer. There is no state allocation on ordinary unobserved attempts.
#[derive(Clone)]
pub struct Recorder(Shared<Log>);

impl Debug for Recorder {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("Recorder").finish_non_exhaustive()
    }
}

impl Recorder {
    /// Admission always uses the original runtime or plugin domain.
    pub fn new(budget: &ByteBudget) -> StdResult<Self> {
        Shared::try_new(budget, || Log {
            budget: budget.clone(),
            gap: AtomicBool::new(false),
            state: Mutex::new(State::default()),
        })
        .map(Self)
    }

    /// Called only after confirmation or irreversible retirement of the original attempt.
    pub fn drain(&self) -> Originals {
        let Ok(mut state) = self.0.state.try_lock() else {
            self.0.gap.store(true, Ordering::Release);
            return Originals {
                frames: Buffer::default(),
                gap: true,
            };
        };
        let gap = state.closed || self.0.gap.load(Ordering::Acquire);
        state.closed = true;
        Originals {
            frames: mem::take(&mut state.frames),
            gap,
        }
    }

    /// The producer cannot prove this disposition, even though delivery might succeed.
    pub fn mark_gap(&self) {
        self.0.gap.store(true, Ordering::Release);
    }

    fn push(&self, raw: Bytes) -> bool {
        let Ok(mut state) = self.0.state.try_lock() else {
            self.mark_gap();
            return false;
        };
        let used = state.bytes.saturating_add(raw.len());
        if state.closed || used > MAX_FRAME || raw.is_empty() || state.frames.len() >= 4096 {
            self.mark_gap();
            return false;
        }
        if state.frames.len() == state.frames.capacity() {
            let capacity = state.frames.len().saturating_mul(2).max(4);
            if state
                .frames
                .try_grow_capacity(&self.0.budget, capacity)
                .is_err()
            {
                self.mark_gap();
                return false;
            }
        }
        if state.frames.try_push_with(|| raw).is_err() {
            self.mark_gap();
            return false;
        }
        state.bytes = used;
        true
    }

    /// Transfer the original from a different native image into the waiting host.
    pub fn offer(&self, raw: &[u8]) -> bool {
        if raw.is_empty() || raw.len() > MAX_FRAME {
            self.mark_gap();
            return false;
        }
        let Ok(mut bytes) = Mutable::with_capacity(&self.0.budget, raw.len()) else {
            self.mark_gap();
            return false;
        };
        if bytes.extend(raw).is_err() {
            self.mark_gap();
            return false;
        }
        self.push(bytes.freeze())
    }

    /// A lost witness is not a data-plane failure.
    pub fn retain(&self, record: Output<'_>) {
        if let Ok(encoded) = wire::bounded_json(&self.0.budget, MAX_FRAME, &record) {
            self.push(encoded);
        } else {
            self.mark_gap();
        }
    }

    /// Preserve the exact raw JSON representation instead of reserializing the customer payload.
    pub fn message(
        &self,
        transport: Transport,
        format: Format,
        index: u32,
        topic: &str,
        key: Option<&str>,
        payload: &[u8],
    ) {
        if payload.len() <= MAX_FRAME {
            if let Ok(body) = serde_json::from_slice::<&RawValue>(payload) {
                self.retain(Output::Message {
                    transport,
                    format,
                    index,
                    topic: Cow::Borrowed(topic),
                    key: key.map(Cow::Borrowed),
                    payload: body,
                });
                return;
            }
        }
        self.mark_gap();
    }
}
