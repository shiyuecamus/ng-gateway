//! An optional, bounded observer on one already established production connection.
//! Decoders only try to enqueue an immutable fact. They never wait for a reader.

use super::{Command, Context, ObservationScope, Page, Session};
use crate::{
    admission::{ByteBudget, ByteLease},
    error::{DriverError, DriverResult},
    ffi::wire,
};
use async_trait::async_trait;
use fallible_collections::FallibleBox;
use ng_gateway_models::commissioning::{Coverage, Entry};
use std::{
    iter,
    mem::size_of,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Arc, Mutex, Weak,
    },
    time::{Duration, Instant},
};
use tokio::sync::{
    mpsc::{self, Permit, Receiver, Sender},
    OwnedSemaphorePermit, Semaphore,
};

/// A driver may queue a compact native fact and convert it outside the live decoder.
pub trait Fact: Send + 'static {
    /// Materialize the offline descriptor under the reader's budget.
    fn entry(self) -> DriverResult<Entry>;
}

impl Fact for Entry {
    fn entry(self) -> DriverResult<Entry> {
        Ok(self)
    }
}

/// The last retained reference to a variable-width event owns this reservation.
struct Event<T> {
    fact: T,
    credit: Credit,
}

/// A record must fit both the host's aggregate allowance and this window's own limit.
struct Credit {
    host: ByteLease,
    window: OwnedSemaphorePermit,
}

impl Credit {
    fn split(&mut self, bytes: usize) -> Option<Self> {
        Some(Self {
            host: self.host.split(bytes)?,
            window: self.window.split(bytes)?,
        })
    }
}

/// Only installed while an operator-owned observation window is open.
struct Active<T> {
    scope: ObservationScope,
    opened: Instant,
    end: Instant,
    sender: Sender<Event<T>>,
    budget: ByteBudget,
    bytes: Arc<Semaphore>,
    sequence: AtomicU64,
    gaps: AtomicU32,
}

impl<T> Active<T> {
    /// Acquire host and window ownership before copying any native value.
    fn reserve(&self, bytes: usize) -> Option<Credit> {
        let window = Arc::clone(&self.bytes)
            .try_acquire_many_owned(u32::try_from(bytes).ok()?)
            .ok()?;
        let host = self.budget.reserve(bytes)?;
        Some(Credit { host, window })
    }

    fn publish(&self, permit: Permit<'_, Event<T>>, fact: T, credit: Credit) {
        self.sequence.fetch_add(1, Ordering::Relaxed);
        permit.send(Event { fact, credit });
    }

    fn publish_one<S>(&self, bytes: usize, item: S, build: impl FnOnce(S) -> T) {
        let Some((slot, credit)) = self
            .sender
            .try_reserve()
            .ok()
            .and_then(|slot| self.reserve(bytes).map(|credit| (slot, credit)))
        else {
            self.lost();
            return;
        };
        self.publish(slot, build(item), credit);
    }

    fn publish_batch<S: Copy>(&self, selected: &[Option<(usize, S)>], build: &impl Fn(S) -> T) {
        if selected.is_empty() {
            return;
        }
        let total = selected
            .iter()
            .flatten()
            .fold(0_usize, |sum, (size, _)| sum.saturating_add(*size));
        if let Ok(slots) = self.sender.try_reserve_many(selected.len()) {
            if let Some(mut full) = self.reserve(total) {
                for (slot, &(bytes, item)) in slots.zip(selected.iter().flatten()) {
                    match full.split(bytes) {
                        Some(credit) => self.publish(slot, build(item), credit),
                        None => self.lost(),
                    }
                }
                return;
            }
        }
        // A full page may not fit near a byte or slot limit. Only lose
        // individual rows that actually fail admission, in wire order.
        for &(bytes, item) in selected.iter().flatten() {
            self.publish_one(bytes, item, build);
        }
    }

    /// Count loss independently of the next successful enqueue, including terminal loss.
    fn lost(&self) {
        let _updated = self
            .gaps
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                Some(n.saturating_add(1))
            });
    }
}

/// Per-association attachment. Dropping the owner disconnects all old windows.
/// When disabled, offer performs one atomic read and does not invoke the callback.
pub struct Tap<T> {
    enabled: AtomicBool,
    attached: Mutex<Option<Arc<Active<T>>>>,
    missed: AtomicU32,
}

impl<T> Default for Tap<T> {
    fn default() -> Self {
        Self {
            enabled: AtomicBool::new(false),
            attached: Mutex::new(None),
            missed: AtomicU32::new(0),
        }
    }
}

impl<T: Fact> Tap<T> {
    /// Reflect independent loss of an original source frame, even without a subsequent frame.
    pub fn mark_gap(&self) {
        if self.enabled() {
            let _updated = self
                .missed
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    Some(n.saturating_add(1))
                });
        }
    }

    /// Test before doing protocol-specific work such as expanding an ASDU.
    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    /// One lock acquisition establishes the identity and cutoff for the
    /// entire received notification. There is no waiting on the data path.
    fn capture(&self, publish: impl FnOnce(&Active<T>)) {
        if !self.enabled() {
            return;
        }
        let Ok(guard) = self.attached.try_lock() else {
            self.mark_gap();
            return;
        };
        let Some(active) = guard.as_ref() else {
            return;
        };
        if Instant::now() >= active.end {
            self.enabled.store(false, Ordering::Release);
            return;
        }
        publish(active);
    }

    /// Select a borrowed descriptor and its heap cost before reserving a slot or
    /// any bytes. Build only selected rows that have acquired both budgets.
    pub fn offer<S: Copy>(
        &self,
        select: impl FnOnce(&ObservationScope) -> DriverResult<Option<(usize, S)>>,
        build: impl FnOnce(S) -> T,
    ) {
        self.capture(|active| match select(&active.scope) {
            Ok(Some((heap, item))) => {
                active.publish_one(heap.saturating_add(size_of::<Event<T>>()), item, build);
            }
            Ok(None) => {}
            Err(_) => active.lost(),
        });
    }

    /// Admit bounded groups from a single decoded, already accepted input.
    /// Select borrows a small descriptor and returns its retained heap cost,
    /// without copying dynamic data. Only build may take ownership. Descriptors
    /// outside the scope consume no bytes, sequence or loss. No staging survives
    /// this synchronous call. Each queued row independently returns its credit.
    pub fn offer_batch<I: IntoIterator, S: Copy>(
        &self,
        input: I,
        select: impl FnMut(&ObservationScope, I::Item) -> DriverResult<Option<(usize, S)>>,
        build: impl Fn(S) -> T,
    ) {
        self.capture(|active| self.admit_batch(active, input, select, build));
    }

    /// Select one source frame before expanding its fixed-size observations.
    /// An unrelated frame yields `Ok(None)`. A matching but lost frame yields
    /// one error and no facts, irrespective of the original object count.
    /// Frames received before the active window cannot be credited to it.
    pub fn offer_frame<I: IntoIterator>(
        &self,
        received: Instant,
        select: impl FnOnce(&ObservationScope) -> DriverResult<Option<I>>,
        build: impl Fn(I::Item) -> T,
    ) where
        I::Item: Copy,
        T: Copy,
    {
        self.capture(|active| {
            if received < active.opened || received >= active.end {
                return;
            }
            match select(&active.scope) {
                Ok(Some(input)) => {
                    self.admit_batch(active, input, |_, item| Ok(Some((0, item))), build)
                }
                Ok(None) => {}
                Err(_) => active.lost(),
            }
        });
    }

    fn admit_batch<I: IntoIterator, S: Copy>(
        &self,
        active: &Active<T>,
        input: I,
        mut select: impl FnMut(&ObservationScope, I::Item) -> DriverResult<Option<(usize, S)>>,
        build: impl Fn(S) -> T,
    ) {
        const GROUP: usize = 32;
        const {
            assert!(
                size_of::<S>() <= 128,
                "Only small borrowed descriptors may be batched"
            );
        }
        let mut source = input.into_iter();
        let mut input = source.by_ref().take(active.scope.limits.work as usize);
        let mut rows = [None; GROUP];
        while let Some(first) = input.next() {
            let mut len = 0;
            for item in iter::once(first).chain(input.by_ref().take(GROUP - 1)) {
                match select(&active.scope, item) {
                    Ok(Some((heap, view))) => {
                        rows[len] = Some((heap.saturating_add(size_of::<Event<T>>()), view));
                        len += 1;
                    }
                    Ok(None) => {}
                    Err(_) => active.lost(),
                }
            }
            active.publish_batch(&rows[..len], &build);
            if Instant::now() >= active.end {
                self.enabled.store(false, Ordering::Release);
                break;
            }
        }
        if source.next().is_some() {
            active.lost();
        }
    }

    /// Create a dormant observer. The host must accept its handle before Open installs it.
    pub fn prepare(self: &Arc<Self>, scope: ObservationScope) -> DriverResult<Arc<dyn Session>> {
        scope.limits.validate()?;
        if scope.channel_id <= 0
            || scope.revision == 0
            || !(1..=86_400_000).contains(&scope.duration_ms)
        {
            return Err(DriverError::ValidationError(
                "invalid observation scope".into(),
            ));
        }
        Ok(Arc::new(Window {
            tap: Arc::downgrade(self),
            state: Mutex::new(State::Dormant(scope)),
        }))
    }
}

/// A receiver holds a weak link to the original association, never to a replacement.
struct Window<T> {
    tap: Weak<Tap<T>>,
    state: Mutex<State<T>>,
}

enum State<T> {
    Dormant(ObservationScope),
    Reading(Reader<T>),
    Closed,
}

struct Reader<T> {
    active: Arc<Active<T>>,
    receiver: Receiver<Event<T>>,
    detached: bool,
    missed: u32,
    retained: Vec<Credit>,
    /// The last record of a full page still belongs to this window until sent.
    pending: Option<Box<(Entry, Credit)>>,
}

impl<T> Window<T> {
    /// Only the original observer may withdraw its own producer.
    fn detach(&self, reader: &mut Reader<T>) -> DriverResult<()> {
        if reader.detached {
            return Ok(());
        }
        if let Some(tap) = self.tap.upgrade() {
            let mut slot = tap
                .attached
                .lock()
                .map_err(|_| DriverError::ServiceUnavailable)?;
            if slot
                .as_ref()
                .is_some_and(|original| Arc::ptr_eq(original, &reader.active))
            {
                tap.enabled.store(false, Ordering::Release);
                reader.missed = tap.missed.load(Ordering::Acquire);
                *slot = None;
            } else {
                reader.active.lost();
            }
        } else {
            reader.active.lost();
        }
        reader.receiver.close();
        reader.detached = true;
        Ok(())
    }
}

impl<T: Fact> Window<T> {
    /// Install exactly one observer, without any new connection or production callback.
    fn attach(&self, scope: &ObservationScope, context: &Context) -> DriverResult<Reader<T>> {
        context.remaining()?;
        let tap = self.tap.upgrade().ok_or(DriverError::ServiceUnavailable)?;
        let mut slot = tap
            .attached
            .lock()
            .map_err(|_| DriverError::ServiceUnavailable)?;
        if slot.is_some() {
            return Err(DriverError::InvalidStateError(
                "this association already has an observation window".into(),
            ));
        }
        let budget = context.budget.clone();
        let (sender, receiver) = mpsc::channel((scope.limits.items as usize).min(8192));
        let opened = Instant::now();
        let active = Arc::new(Active {
            scope: scope.clone(),
            opened,
            end: opened + Duration::from_millis(u64::from(scope.duration_ms)),
            sender,
            budget,
            bytes: Arc::new(Semaphore::new(scope.limits.bytes as usize)),
            sequence: AtomicU64::new(0),
            gaps: AtomicU32::new(0),
        });
        tap.missed.store(0, Ordering::Release);
        *slot = Some(Arc::clone(&active));
        tap.enabled.store(true, Ordering::Release);
        Ok(Reader {
            active,
            receiver,
            detached: false,
            missed: 0,
            retained: Vec::new(),
            pending: None,
        })
    }

    /// Convert only a page on the management path. The last page reports all gaps.
    fn drain(&self, reader: &mut Reader<T>, capacity: usize) -> DriverResult<Page> {
        if Instant::now() >= reader.active.end || self.tap.strong_count() == 0 {
            self.detach(reader)?;
        }
        reader.retained.clear();
        let mut entries = Vec::new();
        // Reserve the maximum terminal envelope first, including a possible
        // gap on this very call. Never consume a record and silently drop it.
        let envelope = Page {
            stage: "observing".into(),
            coverage: Coverage {
                complete: false,
                gaps: u32::MAX,
                reason: Some("observation_gap".into()),
                generation: Some(reader.active.scope.revision.to_string()),
                first: None,
                last: Some(u64::MAX.to_string()),
                interrogation: None,
                endpoint: None,
            },
            ..Page::default()
        };
        let mut remaining = capacity
            .checked_sub(
                wire::encoded_len(capacity, &envelope).map_err(|_| DriverError::DataAdmission)?,
            )
            .ok_or(DriverError::DataAdmission)?;
        for _ in 0..reader.active.scope.limits.page {
            let (entry, credit) = match reader.pending.take() {
                Some(item) => *item,
                None => {
                    let Ok(event) = reader.receiver.try_recv() else {
                        break;
                    };
                    match event.fact.entry() {
                        Ok(entry) => (entry, event.credit),
                        Err(_) => {
                            reader.active.lost();
                            continue;
                        }
                    }
                }
            };
            let size = wire::encoded_len(remaining, &entry)
                .ok()
                .and_then(|bytes| bytes.checked_add(usize::from(!entries.is_empty())));
            if let Some(bytes) = size.filter(|&n| n <= remaining) {
                remaining -= bytes;
                entries.push(entry);
                reader.retained.push(credit);
            } else if entries.is_empty() {
                // No following page of the same size could ever hold this item.
                reader.active.lost();
            } else {
                match <Box<(Entry, Credit)> as FallibleBox<_>>::try_new((entry, credit)) {
                    Ok(pending) => reader.pending = Some(pending),
                    Err(_) => reader.active.lost(),
                }
                break;
            }
        }

        let more = reader.pending.is_some() || !reader.receiver.is_empty();
        let sequence = reader.active.sequence.load(Ordering::Acquire);
        let gaps = reader
            .active
            .gaps
            .load(Ordering::Acquire)
            .saturating_add(reader.missed);
        let done = reader.detached && !more;
        Ok(Page {
            mms: None,
            entries,
            more,
            coverage: Coverage {
                complete: done && gaps == 0,
                gaps,
                reason: (gaps > 0).then(|| "observation_gap".into()),
                generation: Some(reader.active.scope.revision.to_string()),
                first: (sequence > 0).then(|| "1".into()),
                last: (sequence > 0).then(|| sequence.to_string()),
                interrogation: None,
                endpoint: None,
            },
            stage: if done {
                "frozen"
            } else if reader.detached {
                "draining"
            } else {
                "observing"
            }
            .into(),
        })
    }
}

#[async_trait]
impl<T: Fact> Session for Window<T> {
    async fn execute(&self, command: Command, context: Context) -> DriverResult<Page> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| DriverError::ServiceUnavailable)?;
        match (&mut *state, command) {
            (State::Dormant(scope), Command::Open) => {
                let reader = self.attach(scope, &context)?;
                *state = State::Reading(reader);
                Ok(Page {
                    stage: "observing".into(),
                    ..Page::default()
                })
            }
            (State::Reading(reader), Command::Stop) => {
                self.detach(reader)?;
                self.drain(reader, context.response_bytes)
            }
            (State::Reading(reader), Command::Next) => self.drain(reader, context.response_bytes),
            (state, Command::Close) => {
                if let State::Reading(reader) = state {
                    self.detach(reader)?;
                }
                *state = State::Closed;
                Ok(Page {
                    stage: "closed".into(),
                    ..Page::default()
                })
            }
            _ => Err(DriverError::InvalidStateError(
                "operation forbidden on a passive observation".into(),
            )),
        }
    }
}

impl<T> Drop for Window<T> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            if let State::Reading(reader) = &mut *state {
                if let Err(error) = self.detach(reader) {
                    tracing::error!(%error,"observation cleanup failed");
                }
            }
        }
    }
}
