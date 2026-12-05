//! Image-local original-budget queues, in-flight captures and synchronous host log callbacks.

use super::{
    capture::{Fields, EVENT_BYTES},
    producer::Producer,
    InstalledLogSink,
};
use crate::{
    admission::ByteBudget,
    allocation::Buffer,
    ffi::abi::{self, NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE, NG_STATUS_RESOURCE_RETIRED},
};
use chrono::Utc;
use serde::Serialize;
use std::{
    io::{Cursor, Error as IoError, ErrorKind as StdErrorKind, Result as StdResult, Write},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};
use tokio::{runtime::Handle, sync::Notify, task};

const QUEUE_EVENTS: usize = 10_000;
const BATCH_EVENTS: usize = 256;
const BATCH_BYTES: usize = 256 * 1024;

#[derive(Default)]
struct Queue {
    original: Option<ByteBudget>,
    slots: Buffer<Option<Buffer<u8>>>,
    head: usize,
    len: usize,
    captures: usize,
}

impl Queue {
    fn pop(&mut self) -> Option<Buffer<u8>> {
        if self.len == 0 {
            return None;
        }
        let entry = self.slots[self.head].take();
        self.len -= 1;
        self.head = (self.head + 1) % self.slots.len();
        entry
    }

    fn push(&mut self, origin: &ByteBudget, record: Buffer<u8>) -> StdResult<bool> {
        let mut evicted = false;
        if self.len == QUEUE_EVENTS {
            self.pop();
            evicted = true;
        }
        if self.len == self.slots.len() {
            let capacity = self.len.saturating_mul(2).clamp(4, QUEUE_EVENTS);
            let mut next = Buffer::try_new(origin, capacity, |_| None)?;
            let count = self.len;
            for target in &mut next[..count] {
                *target = self.pop();
            }
            self.slots = next;
            self.head = 0;
            self.len = count;
        }
        let tail = (self.head + self.len) % self.slots.len();
        self.slots[tail] = Some(record);
        self.len += 1;
        Ok(evicted)
    }

    fn next(&mut self, batch: bool) -> Option<(Buffer<u8>, bool)> {
        if self.len < 2 || !batch {
            return self.pop().map(|item| (item, false));
        }
        let mut bytes = 0;
        let mut count = 0;
        for index in 0..self.len.min(BATCH_EVENTS) {
            let entry = self.slots[(self.head + index) % self.slots.len()].as_ref()?;
            if bytes + entry.len() + 1 > BATCH_BYTES {
                break;
            }
            bytes += entry.len() + 1;
            count += 1;
        }
        let Some(mut packet) = self
            .original
            .as_ref()
            .and_then(|origin| Buffer::try_new(origin, bytes, |_| 0u8).ok())
        else {
            // The already accepted event retains its storage through the single-event callback.
            return self.pop().map(|item| (item, false));
        };
        let mut offset = 0;
        for _ in 0..count {
            let entry = self.pop()?;
            packet[offset..offset + entry.len()].copy_from_slice(&entry);
            offset += entry.len();
            packet[offset] = b'\n';
            offset += 1;
        }
        Some((packet, true))
    }
}

pub(crate) struct Output {
    producer: Producer,
    queue: Mutex<Queue>,
    sink: Mutex<Option<InstalledLogSink>>,
    wake: Notify,
    dropped: AtomicU64,
}

impl Default for Output {
    fn default() -> Self {
        Self {
            producer: Producer::new(),
            queue: Mutex::new(Queue::default()),
            sink: Mutex::new(None),
            wake: Notify::new(),
            dropped: AtomicU64::new(0),
        }
    }
}

impl Output {
    pub(crate) fn install(&self, sink: InstalledLogSink) -> u32 {
        let Ok(mut current) = self.sink.lock() else {
            return NG_STATUS_PLUGIN_FAILURE;
        };
        if !self.producer.accepting() || current.is_some() {
            return NG_STATUS_RESOURCE_RETIRED;
        }
        *current = Some(sink);
        self.wake.notify_one();
        NG_STATUS_OK
    }

    pub(crate) fn start(self: &Arc<Self>, runtime: &Handle, budget: ByteBudget) -> StdResult<()> {
        {
            let mut queue = self
                .queue
                .lock()
                .map_err(|_| IoError::other("native log queue poisoned"))?;
            if !self.producer.accepting() {
                return Err(IoError::other("native log producer is retiring"));
            }
            if queue
                .original
                .as_ref()
                .is_some_and(|old| !old.is_same_domain(&budget))
            {
                return Err(StdErrorKind::InvalidInput.into());
            }
            queue.original.get_or_insert(budget);
        }
        let owner = Arc::clone(self);
        self.producer
            .start(runtime, async move { owner.flush().await })
    }

    pub(crate) fn accepting(&self) -> bool {
        self.producer.accepting()
    }

    pub(crate) fn capture(&self, declared: usize) -> Option<Capture<'_>> {
        let mut queue = self.queue.lock().ok()?;
        if !self.producer.accepting() {
            return None;
        }
        let original = queue.original.as_ref()?.clone();
        let Some(fields) = Fields::new(&original, declared) else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        queue.captures += 1;
        Some(Capture {
            fields,
            original,
            output: self,
        })
    }

    async fn flush(&self) -> StdResult<()> {
        loop {
            let changed = self.wake.notified();
            let sink = *self
                .sink
                .lock()
                .map_err(|_| IoError::other("native log sink poisoned"))?;
            let (item, finished) = {
                let mut queue = self
                    .queue
                    .lock()
                    .map_err(|_| IoError::other("native log queue poisoned"))?;
                let finished = !self.producer.accepting() && queue.captures == 0 && queue.len == 0;
                if !self.producer.accepting()
                    && queue.captures == 0
                    && queue.len != 0
                    && sink.is_none()
                {
                    return Err(IoError::other("native log sink missing during drain"));
                }
                (
                    sink.and_then(|sink| queue.next(sink.batches()).map(|packet| (sink, packet))),
                    finished,
                )
            };
            if finished {
                let dropped = self.dropped.load(Ordering::Relaxed);
                if dropped != 0 {
                    let sink = sink.ok_or_else(|| {
                        IoError::other("refused native logs could not be reported")
                    })?;
                    let mut scratch = [0_u8; 256];
                    let mut row = Cursor::new(&mut scratch[..]);
                    write!(row, "{{\"ts\":{},\"levelU8\":1,\"target\":\"ng_gateway_sdk::log\",\"message\":\"Native log capacity exceeded\",\"fields\":{{\"dropped\":{dropped}}}}}", Utc::now().timestamp_millis())?;
                    let len = row.position() as usize;
                    sink.emit_event(&scratch[..len]);
                }
                return Ok(());
            }
            match item {
                Some((sink, (bytes, batch))) => {
                    if batch {
                        sink.emit_batch(&bytes);
                    } else {
                        sink.emit_event(&bytes);
                    }
                    task::yield_now().await;
                }
                None => changed.await,
            }
        }
    }

    pub(crate) fn poll(&self) -> u32 {
        let status = self.producer.poll(&self.wake, || {
            self.queue
                .try_lock()
                .ok()
                .map(|q| q.len == 0 && q.captures == 0)
        });
        if matches!(status, NG_STATUS_OK | NG_STATUS_PLUGIN_FAILURE) {
            let Ok(mut q) = self.queue.try_lock() else {
                return abi::NG_STATUS_SHUTDOWN_INCOMPLETE;
            };
            if q.captures != 0 {
                return abi::NG_STATUS_SHUTDOWN_INCOMPLETE;
            }
            *q = Queue::default();
        }
        status
    }
}

pub(crate) struct Capture<'a> {
    pub fields: Fields,
    original: ByteBudget,
    output: &'a Output,
}

impl Capture<'_> {
    pub(crate) fn publish(&self, event: &impl Serialize) {
        let mut scratch = [0_u8; EVENT_BYTES];
        let mut writer = Cursor::new(&mut scratch[..]);
        if serde_json::to_writer(&mut writer, event).is_err() {
            self.output.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let len = writer.position() as usize;
        let Ok(record) = Buffer::try_new(&self.original, len, |index| scratch[index]) else {
            self.output.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let Ok(mut queue) = self.output.queue.lock() else {
            return;
        };
        if !matches!(queue.push(&self.original, record), Ok(false)) {
            self.output.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Drop for Capture<'_> {
    fn drop(&mut self) {
        if let Ok(mut queue) = self.output.queue.lock() {
            queue.captures -= 1;
        }
        self.output.wake.notify_one();
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/log_output.rs"]
mod tests;
