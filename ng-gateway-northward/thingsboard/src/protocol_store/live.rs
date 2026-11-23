//! Native SessionStore adapter. Protocol replay never completes a new SDK ticket.

use super::{LaneRecord, ProtocolJournal, ReplayAuthority};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
};
use ng_gateway_sdk::{error::NorthwardError, northward::extension::ExtensionStore};
use rumqttc::{PersistedRequest, PersistedSession, SessionStore, SessionStoreKey};
use std::{
    collections::HashMap,
    fmt,
    future::{pending, Future},
    io,
    mem::size_of,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Instant,
};
use tokio::sync::Notify;
use uuid::Uuid;

#[derive(Clone, Copy)]
struct TrackedLane {
    record: LaneRecord,
    restored: bool,
}

struct Lanes {
    records: Vec<TrackedLane>,
    _credit: ByteLease,
}

impl Lanes {
    fn empty(original: &ByteBudget) -> Self {
        Self {
            records: Vec::new(),
            _credit: ByteLease::new(original.clone()),
        }
    }
    fn new(original: &ByteBudget, count: usize) -> io::Result<Self> {
        let credit = original
            .reserve(
                count
                    .checked_mul(size_of::<TrackedLane>())
                    .ok_or_else(super::journal::admission)?,
            )
            .ok_or_else(super::journal::admission)?;
        let mut records = Vec::new();
        records
            .try_reserve_exact(count)
            .map_err(|_| super::journal::admission())?;
        Ok(Self {
            records,
            _credit: credit,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Resume {
    Unloaded,
    Empty,
    Loaded,
}

struct State {
    resume: Resume,
    current: HashMap<Uuid, Instant>,
    fence: Option<Instant>,
    possible_outgoing: bool,
    lanes: Lanes,
    subscription: Option<u16>,
    receiving: Option<Shared<DataLease>>,
}

/// One original component owner, shared only across its sequential native attempts.
pub(crate) struct LiveStore {
    original: ByteBudget,
    journal: ProtocolJournal,
    instance: Uuid,
    state: Mutex<State>,
    changed: Notify,
}

impl fmt::Debug for LiveStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ThingsBoardSessionStore")
    }
}

impl LiveStore {
    pub(crate) fn new(original: ByteBudget, backend: Arc<dyn ExtensionStore>) -> io::Result<Self> {
        Ok(Self {
            journal: ProtocolJournal::new(original.clone(), backend, original.limit())?,
            instance: Uuid::new_v4(),
            state: Mutex::new(State {
                resume: Resume::Unloaded,
                current: HashMap::new(),
                fence: None,
                possible_outgoing: false,
                lanes: Lanes::empty(&original),
                subscription: None,
                receiving: None,
            }),
            original,
            changed: Notify::new(),
        })
    }

    /// Enter only after the previous exclusive native owner has retired.
    pub(crate) fn begin(&self) -> io::Result<()> {
        self.retire()?;
        self.lock()?.resume = Resume::Unloaded;
        Ok(())
    }

    pub(crate) fn is_admitted_by(&self, original: &ByteBudget) -> bool {
        self.original.is_same_domain(original)
    }

    fn lock(&self) -> io::Result<std::sync::MutexGuard<'_, State>> {
        self.state
            .lock()
            .map_err(|_| io::Error::other("MQTT checkpoint owner lock failed"))
    }

    /// Register immutable original delivery evidence before the native queue may accept it.
    pub(crate) fn accepted(&self, id: Uuid, deadline: Instant) -> io::Result<()> {
        let mut state = self.lock()?;
        if state.current.contains_key(&id) {
            return Err(super::journal::invalid("duplicate MQTT delivery authority"));
        }
        state
            .current
            .try_reserve(1)
            .map_err(|_| super::journal::admission())?;
        state.current.insert(id, deadline);
        drop(state);
        self.changed.notify_waiters();
        Ok(())
    }

    /// Only the actual successful native notice for the complete SDK delivery calls this.
    pub(crate) fn confirmed(&self, id: Uuid) -> io::Result<()> {
        self.lock()?.current.remove(&id);
        self.changed.notify_waiters();
        Ok(())
    }

    pub(crate) fn restored_count(&self, reply: bool) -> io::Result<usize> {
        Ok(self
            .lock()?
            .lanes
            .records
            .iter()
            .filter(|lane| lane.restored && lane.record.reply == reply)
            .count())
    }

    pub(crate) fn can_resume(&self) -> io::Result<bool> {
        Ok(self.lock()?.resume == Resume::Loaded)
    }

    pub(crate) fn subscription_pending(&self) -> io::Result<bool> {
        Ok(self.lock()?.subscription.is_some())
    }

    /// Keep an original whole-attempt fence until all replayed outgoing protocol work retires.
    fn deadline(state: &State) -> Option<Instant> {
        state.current.values().copied().chain(state.fence).min()
    }

    fn expiry_deadline(state: &State) -> Option<Instant> {
        state
            .current
            .values()
            .copied()
            .chain(if state.resume == Resume::Loaded {
                state.fence
            } else {
                None
            })
            .min()
    }

    pub(crate) async fn expired(&self) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let deadline = match self.lock() {
                Ok(state) => Self::expiry_deadline(&state),
                Err(_) => return,
            };
            tokio::select! {
                _=&mut changed=>{},
                _=async {match deadline {Some(value)=>tokio::time::sleep_until(value.into()).await,None=>pending().await}}=>{
                    if self.lock().is_ok_and(|state|Self::expiry_deadline(&state).is_some_and(|value|Instant::now()>=value)) {return;}
                }
            }
        }
    }

    /// Called after both native roots and actual callback/notice joins, before failed completions.
    pub(crate) fn retire(&self) -> io::Result<()> {
        let mut state = self.lock()?;
        state.fence = if state.possible_outgoing {
            Self::deadline(&state)
        } else {
            None
        };
        state.current = HashMap::new();
        state.lanes = Lanes::empty(&self.original);
        state.subscription = None;
        state.receiving = None;
        drop(state);
        self.changed.notify_waiters();
        Ok(())
    }

    fn authority(&self, state: &State) -> Option<ReplayAuthority> {
        Self::deadline(state).map(|deadline| ReplayAuthority {
            instance: self.instance,
            deadline,
            original: self.original.clone(),
        })
    }

    fn validate(native: &PersistedSession) -> io::Result<Option<u16>> {
        let expected = [
            crate::topics::Topics::gateway_attributes(),
            crate::topics::Topics::device_attributes(),
            crate::topics::Topics::device_rpc_request_sub(),
            crate::topics::Topics::gateway_rpc(),
        ];
        let mut subscription = None;
        for request in &native.replay {
            match request {
                PersistedRequest::Subscribe(subscribe) => {
                    if subscription.replace(subscribe.pkid).is_some()
                        || subscribe.filters.len() != 4
                        || expected.iter().any(|path| {
                            subscribe
                                .filters
                                .iter()
                                .filter(|filter| filter.path == *path)
                                .count()
                                != 1
                        })
                    {
                        return Err(super::journal::invalid(
                            "MQTT restored subscription exceeds normal-session bounds",
                        ));
                    }
                }
                PersistedRequest::Unsubscribe(_) => {
                    return Err(super::journal::invalid(
                        "unexpected normal-session MQTT unsubscribe checkpoint",
                    ))
                }
                _ => {}
            }
        }
        Ok(subscription)
    }

    async fn read(&self, key: &SessionStoreKey) -> io::Result<Option<PersistedSession>> {
        let authority = {
            let state = self.lock()?;
            self.authority(&state)
        };
        let Some(checkpoint) = self.journal.load(key, authority.as_ref()).await? else {
            let witnessed = self.journal.empty_for(key).await?;
            let mut state = self.lock()?;
            state.resume = if witnessed {
                Resume::Loaded
            } else {
                Resume::Empty
            };
            if witnessed {
                state.fence = None;
                state.possible_outgoing = false;
            }
            return Ok(None);
        };
        let subscription = Self::validate(&checkpoint.native)?;
        let receiving = checkpoint.retained().clone();
        let mut lanes = Lanes::new(&self.original, checkpoint.lanes.len())?;
        lanes
            .records
            .extend(checkpoint.lanes.iter().map(|record| TrackedLane {
                record: *record,
                restored: true,
            }));
        checkpoint
            .consume(|checkpoint| async {
                let mut state = self.lock()?;
                state.possible_outgoing = !lanes.records.is_empty();
                if !state.possible_outgoing {
                    state.fence = None;
                }
                state.lanes = lanes;
                state.subscription = subscription;
                state.receiving = Some(receiving);
                state.resume = Resume::Loaded;
                drop(state);
                self.changed.notify_waiters();
                Ok(Some(checkpoint.native))
            })
            .await
    }

    async fn write(&self, key: &SessionStoreKey, native: &PersistedSession) -> io::Result<()> {
        let subscription = Self::validate(native)?;
        let count = native
            .replay
            .iter()
            .filter(|request| {
                matches!(
                    request,
                    PersistedRequest::Publish(_) | PersistedRequest::PubRel(_)
                )
            })
            .count();
        if count > usize::from(native.max_inflight) {
            return Err(super::journal::invalid(
                "MQTT outgoing checkpoint exceeds inflight bound",
            ));
        }
        let mut lanes = Lanes::new(&self.original, count)?;
        let (authority, fence) = {
            let mut state = self.lock()?;
            for request in &native.replay {
                let (id, reply) = match request {
                    PersistedRequest::Publish(publish) => (
                        publish.pkid,
                        publish.topic == b"v1/gateway/rpc"
                            || publish.topic.starts_with(b"v1/devices/me/rpc/response/"),
                    ),
                    PersistedRequest::PubRel(rel) => {
                        let previous = state
                            .lanes
                            .records
                            .iter()
                            .find(|lane| lane.record.packet_id == rel.pkid)
                            .ok_or_else(|| {
                                super::journal::invalid("missing original MQTT PUBREL lane")
                            })?;
                        (rel.pkid, previous.record.reply)
                    }
                    _ => continue,
                };
                let restored = state
                    .lanes
                    .records
                    .iter()
                    .any(|lane| lane.record.packet_id == id && lane.restored);
                lanes.records.push(TrackedLane {
                    record: LaneRecord {
                        packet_id: id,
                        reply,
                    },
                    restored,
                });
            }
            lanes
                .records
                .sort_unstable_by_key(|lane| lane.record.packet_id);
            let fence = if lanes.records.iter().any(|lane| lane.restored) {
                state.fence
            } else {
                None
            };
            if count > 0 {
                state.possible_outgoing = true;
            }
            let authority = state
                .current
                .values()
                .copied()
                .chain(fence)
                .min()
                .map(|deadline| ReplayAuthority {
                    instance: self.instance,
                    deadline,
                    original: self.original.clone(),
                });
            (authority, fence)
        };
        let record_credit = self
            .original
            .reserve(
                count
                    .checked_mul(size_of::<LaneRecord>())
                    .ok_or_else(super::journal::admission)?,
            )
            .ok_or_else(super::journal::admission)?;
        let mut records = Vec::new();
        records
            .try_reserve_exact(count)
            .map_err(|_| super::journal::admission())?;
        records.extend(lanes.records.iter().map(|lane| lane.record));
        let records = BackingOwner::new(records, record_credit);
        self.journal
            .save(key, native, &records, authority.as_ref())
            .await?;
        let mut state = self.lock()?;
        let deadline = state.current.values().copied().chain(fence).min();
        if count > 0 && deadline.is_none() {
            return Err(super::recovery_required());
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            if count > 0 {
                return Err(super::recovery_required());
            }
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "MQTT delivery deadline elapsed before native write",
            ));
        }
        state.lanes = lanes;
        state.subscription = subscription;
        state.possible_outgoing = count > 0;
        state.fence = fence;
        if !state.lanes.records.iter().any(|lane| lane.restored) && subscription.is_none() {
            state.receiving = None;
        }
        drop(state);
        self.changed.notify_waiters();
        Ok(())
    }
}

impl SessionStore for LiveStore {
    fn load<'a>(
        &'a self,
        key: &'a SessionStoreKey,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Option<PersistedSession>, rumqttc::SessionStoreError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            self.read(key)
                .await
                .map_err(|error| Box::new(error) as rumqttc::SessionStoreError)
        })
    }
    fn save<'a>(
        &'a self,
        key: &'a SessionStoreKey,
        native: &'a PersistedSession,
    ) -> Pin<Box<dyn Future<Output = Result<(), rumqttc::SessionStoreError>> + Send + 'a>> {
        Box::pin(async move {
            self.write(key, native)
                .await
                .map_err(|error| Box::new(error) as rumqttc::SessionStoreError)
        })
    }
    fn clear<'a>(
        &'a self,
        key: &'a SessionStoreKey,
    ) -> Pin<Box<dyn Future<Output = Result<(), rumqttc::SessionStoreError>> + Send + 'a>> {
        Box::pin(async move {
            self.journal
                .clear(key)
                .await
                .map_err(|error| Box::new(error) as rumqttc::SessionStoreError)?;
            let mut state = self
                .lock()
                .map_err(|error| Box::new(error) as rumqttc::SessionStoreError)?;
            state.fence = None;
            state.possible_outgoing = false;
            state.lanes = Lanes::empty(&self.original);
            state.subscription = None;
            state.resume = Resume::Empty;
            drop(state);
            self.changed.notify_waiters();
            Ok(())
        })
    }
}

pub(crate) fn checkpoint_error(error: io::Error) -> NorthwardError {
    match error.kind() {
        io::ErrorKind::OutOfMemory => NorthwardError::MemoryAdmission { kind: error.kind() },
        io::ErrorKind::PermissionDenied | io::ErrorKind::InvalidData => {
            NorthwardError::ConfigurationError {
                message: error.to_string(),
            }
        }
        io::ErrorKind::WouldBlock => NorthwardError::QueueFull,
        _ => NorthwardError::MqttError {
            reason: error.to_string(),
        },
    }
}
