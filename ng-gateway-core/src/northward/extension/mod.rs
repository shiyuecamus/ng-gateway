//! Bounded plugin storage bridge. Only the host actor touches the database or timers.
//! Accepted work keeps its count/byte permits through execution and reply handover.
//! Deadline expiry answers the waiter but never abandons an already-started SQL future.
use mpsc::{error::TrySendError, Receiver, Sender};
use oneshot::Sender as OneshotSender;
use serde_json::Value;
mod capacity;

use async_trait::async_trait;
use capacity::{Admission, Capacity};
use futures::channel::oneshot;
use ng_gateway_domain::{
    domain::resource_quota::{ExtensionStoreQuotaSnapshot, ExtensionStoreRefusalReason as Reason},
    error::{
        storage::{StorageError, WriterError},
        NGError, NGResult,
    },
    lifecycle::StartupContext,
    settings::ExtensionStoreSettings,
};
use ng_gateway_native::extension::{ScopedStore, StoredReply};
use ng_gateway_plugin_wire::extension::{ExtensionReply, ExtensionRequest};
use ng_gateway_repository::app_ext::{AppExtensionStore, ExtensionStoreError};
use ng_gateway_sdk::{
    error::{NorthwardError, NorthwardResult},
    ffi::operation::Acknowledgement,
    northward::extension::ExtensionStore,
};
use parking_lot::Mutex as PolicyLock;
use serde::Serialize;
use std::{
    collections::{HashMap, VecDeque},
    fmt::Display,
    future::{pending, Future},
    io::{Error as IoError, Result as StdResult, Write},
    mem,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, OnceLock,
    },
    time::Instant,
};
use tokio::{
    runtime::Handle,
    sync::{mpsc, Mutex, Notify},
    task::JoinHandle,
    time,
};
use tokio_util::sync::CancellationToken;
use tracing::{info_span, Instrument};
use uuid::Uuid;

#[cfg(test)]
#[path = "../../../tests/unit/northward/extension/mod.rs"]
mod tests;

struct State {
    capacity: PolicyLock<Capacity>,
    closing: AtomicBool,
    ready: AtomicBool,
    cancel: CancellationToken,
    observation: OnceLock<Arc<ActorObservation>>,
}

impl State {
    fn accepting(&self) -> bool {
        self.ready.load(Ordering::Acquire) && !self.closing.load(Ordering::Acquire)
    }

    fn close(&self) {
        {
            let _policy = self.capacity.lock();
            self.ready.store(false, Ordering::Release);
            self.closing.store(true, Ordering::Release);
        }
        self.cancel.cancel();
    }
}

/// Observe the actor's SQL start and completed reply at their ownership boundaries.
#[derive(Default)]
struct ActorObservation {
    started: Notify,
    reply_publication_pause: Mutex<Option<Arc<ReplyPublicationPause>>>,
}

/// Hold the producer after publication while its observer reads the live admission state.
#[derive(Default)]
struct ReplyPublicationPause {
    published: Notify,
    resume: Notify,
}
/// Retain every constructor input without starting a task or accepting requests.
struct PreparedActor {
    store: AppExtensionStore,
    runtime: Handle,
    receiver: Receiver<Message>,
}
struct Completion {
    prepared: Option<PreparedActor>,
    join: Option<JoinHandle<()>>,
    failure: Option<Arc<NGError>>,
}
struct Owner {
    state: Arc<State>,
    completion: Mutex<Completion>,
}
impl Drop for Owner {
    fn drop(&mut self) {
        self.state.close();
    }
}

/// One database actor, retained until the northward manager observes its actual exit.
#[derive(Clone)]
pub(crate) struct HostExtensionStoreHub {
    tx: Sender<Message>,
    owner: Arc<Owner>,
}
impl HostExtensionStoreHub {
    pub(crate) fn new(
        store: AppExtensionStore,
        runtime: Handle,
        limits: ExtensionStoreSettings,
    ) -> NGResult<Self> {
        limits.validate()?;
        // Every sender must hold the logical count lease first, so only the
        // configured live limit can be queued. Tokio allocates blocks on send.
        // Keeping the physical ceiling permits a later increase on this actor.
        let (tx, rx) = mpsc::channel(ExtensionStoreSettings::MAX_PERMITS);
        let state = Arc::new(State {
            capacity: PolicyLock::new(Capacity::new(limits)),
            closing: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            cancel: CancellationToken::new(),
            observation: OnceLock::new(),
        });
        Ok(Self {
            tx,
            owner: Arc::new(Owner {
                state,
                completion: Mutex::new(Completion {
                    prepared: Some(PreparedActor {
                        store,
                        runtime,
                        receiver: rx,
                    }),
                    join: None,
                    failure: None,
                }),
            }),
        })
    }

    /// Sample the same live budget used by all currently installed app clients.
    pub(crate) fn quota_snapshot(&self) -> ExtensionStoreQuotaSnapshot {
        let state = &self.owner.state;
        state
            .capacity
            .lock()
            .snapshot(state.accepting() && !self.tx.is_closed())
    }

    /// Compare and publish on the original admission owner after durable settings commit.
    pub(crate) fn publish_quota(
        &self,
        expected_owner: Uuid,
        expected_revision: u64,
        limits: ExtensionStoreSettings,
    ) -> NGResult<u64> {
        limits.validate()?;
        let state = &self.owner.state;
        let mut owner = state.capacity.lock();
        if !state.accepting() || self.tx.is_closed() {
            return Err(NGError::ServiceUnavailable);
        }
        owner.publish(expected_owner, expected_revision, limits)
    }

    /// Start only after the enclosing gateway owner is retained by the process.
    pub(crate) async fn start(&self, context: &StartupContext) -> NGResult<()> {
        let mut completion = self.owner.completion.lock().await;
        let _policy = self.owner.state.capacity.lock();
        context.check()?;
        if self.owner.state.closing.load(Ordering::Acquire) {
            return Err(NGError::InvalidStateError(
                "extension actor is already closed".into(),
            ));
        }
        let prepared = completion.prepared.take().ok_or_else(|| {
            NGError::InvalidStateError("extension actor has already been activated".into())
        })?;
        // There is no suspension between spawning and retention of the real task.
        completion.join = Some(
            prepared.runtime.spawn(
                run(
                    prepared.store,
                    Arc::clone(&self.owner.state),
                    prepared.receiver,
                )
                .instrument(info_span!("extension-store-actor")),
            ),
        );
        self.owner.state.ready.store(true, Ordering::Release);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn client(&self, app_id: i32) -> Arc<dyn ExtensionStore> {
        Arc::new(self.scoped(app_id))
    }

    pub(super) fn scoped(&self, app_id: i32) -> HostExtensionStore {
        HostExtensionStore {
            app_id,
            tx: self.tx.clone(),
            state: Arc::clone(&self.owner.state),
        }
    }

    /// Reject queued/new work, settle started work and then join. A cancelled waiter
    /// leaves the same handle in place; a failed join can never become a successful retry.
    pub(crate) async fn shutdown(&self) -> NGResult<()> {
        self.owner.state.close();
        let mut completion = self.owner.completion.lock().await;
        if let Some(error) = &completion.failure {
            return Err(NGError::StdError(Box::new(Arc::clone(error))));
        }
        // A never-started actor has no database future or task to abandon.
        completion.prepared = None;
        if let Some(join) = completion.join.as_mut() {
            let result = join.await;
            completion.join = None;
            if let Err(error) = result {
                let error = Arc::new(NGError::JoinError(error));
                completion.failure = Some(Arc::clone(&error));
                return Err(NGError::StdError(Box::new(error)));
            }
        }
        Ok(())
    }
}

/// The proxy uses no database, spawned task, blocking pool or runtime timer.
pub(super) struct HostExtensionStore {
    app_id: i32,
    tx: Sender<Message>,
    state: Arc<State>,
}

#[async_trait]
impl ExtensionStore for HostExtensionStore {
    async fn delete(&self, key: &str) -> NorthwardResult<bool> {
        match self
            .request(|admission| {
                Ok(ExtensionRequest::Delete {
                    key: Self::key(admission, key)?,
                })
            })
            .await?
        {
            ExtensionStoreResp::Bool(v) => Ok(v),
            _ => Err(protocol_violation("delete")),
        }
    }

    async fn delete_many(&self, keys: &[&str]) -> NorthwardResult<u64> {
        match self
            .request(|admission| {
                Self::validate_keys(admission, keys.iter().copied())?;
                Ok(ExtensionRequest::DeleteMany {
                    keys: keys.iter().map(|key| (*key).to_owned()).collect(),
                })
            })
            .await?
        {
            ExtensionStoreResp::Deleted(count) => Ok(count),
            _ => Err(protocol_violation("delete_many")),
        }
    }

    async fn exists(&self, key: &str) -> NorthwardResult<bool> {
        match self
            .request(|admission| {
                Ok(ExtensionRequest::Exists {
                    key: Self::key(admission, key)?,
                })
            })
            .await?
        {
            ExtensionStoreResp::Bool(v) => Ok(v),
            _ => Err(protocol_violation("exists")),
        }
    }

    async fn keys(&self) -> NorthwardResult<Vec<String>> {
        match self.request(|_| Ok(ExtensionRequest::Keys)).await? {
            ExtensionStoreResp::Keys(v) => Ok(v),
            _ => Err(protocol_violation("keys")),
        }
    }

    async fn clear(&self) -> NorthwardResult<u64> {
        match self.request(|_| Ok(ExtensionRequest::Clear)).await? {
            ExtensionStoreResp::U64(v) => Ok(v),
            _ => Err(protocol_violation("clear")),
        }
    }

    async fn len(&self) -> NorthwardResult<usize> {
        match self.request(|_| Ok(ExtensionRequest::Len)).await? {
            ExtensionStoreResp::Usize(v) => Ok(v),
            _ => Err(protocol_violation("len")),
        }
    }

    async fn get_raw(&self, key: &str) -> NorthwardResult<Option<Value>> {
        match self
            .request(|admission| {
                Ok(ExtensionRequest::GetRaw {
                    key: Self::key(admission, key)?,
                })
            })
            .await?
        {
            ExtensionStoreResp::OptValue(v) => Ok(v),
            _ => Err(protocol_violation("get_raw")),
        }
    }

    async fn set_raw(&self, key: &str, value: Value) -> NorthwardResult<()> {
        match self
            .request(|admission| {
                Ok(ExtensionRequest::SetRaw {
                    key: Self::key(admission, key)?,
                    value,
                })
            })
            .await?
        {
            ExtensionStoreResp::Unit => Ok(()),
            _ => Err(protocol_violation("set_raw")),
        }
    }

    async fn get_many_raw(&self, keys: &[&str]) -> NorthwardResult<HashMap<String, Value>> {
        match self
            .request(|admission| {
                Self::validate_keys(admission, keys.iter().copied())?;
                Ok(ExtensionRequest::GetManyRaw {
                    keys: keys.iter().map(|key| (*key).to_owned()).collect(),
                })
            })
            .await?
        {
            ExtensionStoreResp::Map(v) => Ok(v),
            _ => Err(protocol_violation("get_many_raw")),
        }
    }
}

impl HostExtensionStore {
    fn key(admission: &Admission, key: &str) -> NorthwardResult<String> {
        Self::validate_key(admission, key)?;
        Ok(key.to_owned())
    }

    fn validate_key(admission: &Admission, key: &str) -> NorthwardResult<()> {
        if key.is_empty() {
            return Err(empty_key());
        }
        let limit = admission.limits.max_request_bytes;
        if key.len() > limit {
            return Err(admission.refuse(Reason::RequestBytes, Some(key.len()), Some(limit)));
        }
        Ok(())
    }

    fn validate_keys<'a>(
        admission: &Admission,
        mut keys: impl ExactSizeIterator<Item = &'a str> + Clone,
    ) -> NorthwardResult<()> {
        let limits = admission.limits;
        if keys.len() > limits.max_keys {
            return Err(admission.refuse(
                Reason::KeyCount,
                Some(keys.len()),
                Some(limits.max_keys),
            ));
        }
        if keys.clone().any(str::is_empty) {
            return Err(empty_key());
        }
        let bytes = keys.try_fold(0_usize, |sum, key| sum.checked_add(key.len()));
        if bytes.is_none_or(|bytes| bytes > limits.max_request_bytes) {
            return Err(admission.refuse(
                Reason::RequestBytes,
                bytes,
                Some(limits.max_request_bytes),
            ));
        }
        Ok(())
    }

    async fn request(
        &self,
        build: impl FnOnce(&Admission) -> NorthwardResult<ExtensionRequest>,
    ) -> NorthwardResult<ExtensionStoreResp> {
        let Reply { result, admission } = self.request_receipt(Instant::now(), build).await?;
        if result.is_ok() {
            admission.confirm_handoff();
        }
        result
    }

    async fn request_receipt(
        &self,
        received: Instant,
        build: impl FnOnce(&Admission) -> NorthwardResult<ExtensionRequest>,
    ) -> NorthwardResult<Reply> {
        // The actor can exit before the manager observes its join. Check the real
        // mailbox before charging or validating work that can no longer be sent.
        if self.tx.is_closed() {
            return Err(NorthwardError::NotConnected);
        }
        let admission = Admission::acquire(&self.state, received)?;
        let limits = admission.limits;
        let deadline = admission.deadline();
        let req = build(&admission)?;
        if let ExtensionRequest::SetRaw { value, .. } = &req {
            let mut remaining_nodes = limits.max_request_bytes;
            if !validate_json(value, limits.max_json_depth, &mut remaining_nodes) {
                return Err(admission.refuse(Reason::JsonWork, None, None));
            }
        }
        let mut buffer = BoundedBuffer {
            bytes: Vec::new(),
            limit: limits.max_request_bytes,
            attempted: None,
        };
        serde_json::to_writer(&mut buffer, &req).map_err(|error| {
            if buffer.attempted.is_some() {
                admission.refuse(
                    Reason::RequestBytes,
                    buffer.attempted,
                    Some(limits.max_request_bytes),
                )
            } else {
                NorthwardError::SerializationError {
                    reason: error.to_string(),
                }
            }
        })?;
        // Retain only compact encoded input, not the plugin's spare allocation capacity.
        drop(req);
        if Instant::now() >= deadline {
            return Err(expired(limits.request_timeout_ms, false));
        }
        let (reply, receive) = oneshot::channel();
        self.tx
            .try_send(Message {
                app_id: self.app_id,
                deadline,
                bytes: buffer.bytes,
                reply: Some(reply),
                admission: Arc::new(admission),
            })
            .map_err(|error| match error {
                TrySendError::Full(message) => message.admission.refuse(
                    Reason::QueueFull,
                    Some(1),
                    Some(ExtensionStoreSettings::MAX_PERMITS),
                ),
                TrySendError::Closed(_) => NorthwardError::NotConnected,
            })?;
        receive.await.map_err(|_| NorthwardError::RuntimeError {
            reason: "Extension store owner exited without a response".into(),
        })
    }
}

#[async_trait]
impl ScopedStore for HostExtensionStore {
    async fn request(&self, input: &[u8], received: Instant) -> NorthwardResult<StoredReply> {
        let receipt = self
            .request_receipt(received, |admission| {
                let limit = admission.limits.max_request_bytes;
                if input.len() > limit {
                    return Err(admission.refuse(
                        Reason::RequestBytes,
                        Some(input.len()),
                        Some(limit),
                    ));
                }
                let request: ExtensionRequest = serde_json::from_slice(input).map_err(|_| {
                    NorthwardError::ConfigurationError {
                        message: "Invalid extension storage request".into(),
                    }
                })?;
                match &request {
                    ExtensionRequest::Delete { key }
                    | ExtensionRequest::Exists { key }
                    | ExtensionRequest::GetRaw { key }
                    | ExtensionRequest::SetRaw { key, .. } => {
                        Self::validate_key(admission, key)?;
                    }
                    ExtensionRequest::DeleteMany { keys }
                    | ExtensionRequest::GetManyRaw { keys } => {
                        Self::validate_keys(admission, keys.iter().map(String::as_str))?;
                    }
                    ExtensionRequest::Keys | ExtensionRequest::Clear | ExtensionRequest::Len => {}
                }
                Ok(request)
            })
            .await?;
        let value = match receipt.result? {
            ExtensionStoreResp::Unit => ExtensionReply::Unit,
            ExtensionStoreResp::Bool(value) => ExtensionReply::Bool(value),
            ExtensionStoreResp::Deleted(count) => ExtensionReply::Deleted(count),
            ExtensionStoreResp::U64(count) => ExtensionReply::Cleared(count),
            ExtensionStoreResp::Usize(count) => ExtensionReply::Length(count as u64),
            ExtensionStoreResp::Keys(keys) => ExtensionReply::Keys(keys),
            ExtensionStoreResp::OptValue(Some(value)) => ExtensionReply::Value(value),
            ExtensionStoreResp::OptValue(None) => ExtensionReply::Missing,
            ExtensionStoreResp::Map(values) => ExtensionReply::Map(values),
        };
        Ok(StoredReply {
            value,
            acknowledgement: receipt.admission,
        })
    }
}

impl Acknowledgement for Admission {
    fn accept(&self) {
        self.confirm_handoff();
    }
}

struct Reply {
    result: NorthwardResult<ExtensionStoreResp>,
    admission: Arc<Admission>,
}
struct Message {
    app_id: i32,
    deadline: Instant,
    bytes: Vec<u8>,
    reply: Option<OneshotSender<Reply>>,
    admission: Arc<Admission>,
}
impl Message {
    /// An early timeout receipt shares admission with SQL that is still running.
    fn answer_while_running(&mut self, result: NorthwardResult<ExtensionStoreResp>) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(Reply {
                result,
                admission: Arc::clone(&self.admission),
            });
        }
    }

    /// Transfer the final admission owner only after request storage is released.
    fn finish(self, result: NorthwardResult<ExtensionStoreResp>) {
        let Self {
            bytes,
            reply,
            admission,
            ..
        } = self;
        drop(bytes);
        if let Some(reply) = reply {
            let _ = reply.send(Reply { result, admission });
        } else {
            // A timed-out observer has already received its receipt. Discard the
            // unused final payload before relinquishing the running-work owner.
            drop(result);
            drop(admission);
        }
    }
    fn abandoned(&self) -> bool {
        self.reply.as_ref().is_none_or(OneshotSender::is_canceled)
    }
}
struct Active {
    message: Message,
    work: Pin<Box<dyn Future<Output = NorthwardResult<ExtensionStoreResp>> + Send>>,
}

async fn run(store: AppExtensionStore, state: Arc<State>, mut receiver: Receiver<Message>) {
    let mut queue = VecDeque::<Message>::new();
    let mut active: Option<Active> = None;
    let mut input_done = false;
    let mut stopping = false;
    loop {
        if state.closing.load(Ordering::Acquire) {
            stopping = true;
            receiver.close();
        }
        let now = Instant::now();
        // Move terminal queued work out before waking its observer. A borrowed
        // retain callback would keep a producer quota owner alive after delivery.
        for _ in 0..queue.len() {
            let Some(message) = queue.pop_front() else {
                break;
            };
            if stopping {
                message.finish(Err(NorthwardError::NotConnected));
            } else if message.deadline <= now {
                let timeout = message.admission.limits.request_timeout_ms;
                message.finish(Err(expired(timeout, false)));
            } else if !message.abandoned() {
                queue.push_back(message);
            }
        }
        if let Some(active) = &mut active {
            if active.message.deadline <= now {
                active.message.answer_while_running(Err(expired(
                    active.message.admission.limits.request_timeout_ms,
                    true,
                )));
            }
        } else if let Some(mut message) = queue.pop_front() {
            let input = mem::take(&mut message.bytes);
            let store = store.clone();
            let admission = Arc::clone(&message.admission);
            let app_id = message.app_id;
            let deadline = message.deadline;
            let observation = state.observation.get().map(Arc::clone);
            active = Some(Active {
                message,
                work: Box::pin(
                    async move {
                        if let Some(observation) = observation {
                            observation.started.notify_one();
                        }
                        handle_msg(&store, app_id, input, deadline, &admission).await
                    }
                    .instrument(info_span!("extension-store-request", app_id)),
                ),
            });
        }
        if input_done && active.is_none() && queue.is_empty() {
            break;
        }
        let deadline = queue
            .iter()
            .map(|message| message.deadline)
            .chain(
                active
                    .as_ref()
                    .filter(|active| active.message.reply.is_some())
                    .map(|active| active.message.deadline),
            )
            .min();
        tokio::select! {
            biased;
            _ = state.cancel.cancelled(), if !stopping => { stopping = true; receiver.close(); },
            result = async { match active.as_mut() { Some(active) => active.work.as_mut().await, None => pending().await } }, if active.is_some() => {
                if let Some(completed) = active.take() {
                    let result = if Instant::now() >= completed.message.deadline
                        && !matches!(&result, Err(NorthwardError::Timeout { .. })) {
                        drop(result);
                        Err(expired(completed.message.admission.limits.request_timeout_ms, true))
                    } else { result };
                    let Active { message, work } = completed;
                    // A ready future can still own its decoded input and SQL
                    // completion state. Drop it before publishing the final lease.
                    drop(work);
                    message.finish(result);
                    if let Some(observation) = state.observation.get() {
                        let pause = observation.reply_publication_pause.lock().await.take();
                        if let Some(pause) = pause {
                            pause.published.notify_one();
                            pause.resume.notified().await;
                        }
                    }
                }
            },
            _ = async { match deadline { Some(deadline) => time::sleep_until(deadline.into()).await, None => pending().await } } => {},
            message = receiver.recv(), if !input_done => {
                match message { Some(message) => queue.push_back(message), None => input_done = true }
            },
        }
    }
}

#[derive(Debug, Serialize)]
enum ExtensionStoreResp {
    Unit,
    Bool(bool),
    Deleted(u64),
    U64(u64),
    Usize(usize),
    Keys(Vec<String>),
    OptValue(Option<Value>),
    Map(HashMap<String, Value>),
}

fn protocol_violation(op: &'static str) -> NorthwardError {
    NorthwardError::RuntimeError {
        reason: format!("ExtensionStore returned an invalid response kind for {op}"),
    }
}
fn capacity() -> NorthwardError {
    NorthwardError::ResourceExhausted {
        resource: "extension store request or response budget".into(),
    }
}
fn empty_key() -> NorthwardError {
    NorthwardError::ConfigurationError {
        message: "Extension store keys must not be empty".into(),
    }
}
fn expired(timeout_ms: u64, started: bool) -> NorthwardError {
    NorthwardError::Timeout {
        timeout_ms,
        operation: if started {
            "extension storage result; submitted writes may already have committed"
        } else {
            "extension storage admission; no database operation started"
        }
        .into(),
    }
}
fn database_error(error: impl Display) -> NorthwardError {
    NorthwardError::StorageError {
        reason: error.to_string(),
    }
}
fn read_error(error: ExtensionStoreError, admission: &Admission) -> NorthwardError {
    match error {
        ExtensionStoreError::Capacity => admission.refuse(Reason::ResultBounds, None, None),
        ExtensionStoreError::Database(error) => database_error(error),
    }
}

async fn handle_msg(
    store: &AppExtensionStore,
    app_id: i32,
    input: Vec<u8>,
    deadline: Instant,
    admission: &Admission,
) -> NorthwardResult<ExtensionStoreResp> {
    let limits = admission.limits;
    let write_error = |error| match error {
        StorageError::Writer(WriterError::Expired) => expired(limits.request_timeout_ms, false),
        other => database_error(other),
    };
    let request: ExtensionRequest =
        serde_json::from_slice(&input).map_err(|_| protocol_violation("decode"))?;
    let result = match request {
        ExtensionRequest::Delete { key } => ExtensionStoreResp::Bool(
            store
                .delete(app_id, key, deadline)
                .await
                .map_err(write_error)?,
        ),
        ExtensionRequest::DeleteMany { keys } => ExtensionStoreResp::Deleted(
            store
                .delete_many(app_id, keys, deadline)
                .await
                .map_err(write_error)?,
        ),
        ExtensionRequest::Exists { key } => {
            ExtensionStoreResp::Bool(store.exists(app_id, &key).await.map_err(database_error)?)
        }
        ExtensionRequest::Keys => ExtensionStoreResp::Keys(
            store
                .keys(app_id, limits.max_keys, limits.max_result_bytes)
                .await
                .map_err(|error| read_error(error, admission))?,
        ),
        ExtensionRequest::Clear => {
            ExtensionStoreResp::U64(store.clear(app_id, deadline).await.map_err(write_error)?)
        }
        ExtensionRequest::Len => ExtensionStoreResp::Usize(
            usize::try_from(store.count(app_id).await.map_err(database_error)?)
                .map_err(|_| capacity())?,
        ),
        ExtensionRequest::GetRaw { key } => ExtensionStoreResp::OptValue(
            store
                .get_many(app_id, &[&key], limits.max_keys, limits.max_result_bytes)
                .await
                .map_err(|error| read_error(error, admission))?
                .remove(&key),
        ),
        ExtensionRequest::SetRaw { key, value } => {
            store
                .upsert(app_id, key, value, deadline)
                .await
                .map_err(write_error)?;
            ExtensionStoreResp::Unit
        }
        ExtensionRequest::GetManyRaw { keys } => {
            let refs: Vec<_> = keys.iter().map(String::as_str).collect();
            ExtensionStoreResp::Map(
                store
                    .get_many(app_id, &refs, limits.max_keys, limits.max_result_bytes)
                    .await
                    .map_err(|error| read_error(error, admission))?,
            )
        }
    };
    let mut size = ResultSize {
        used: 0,
        limit: limits.max_result_bytes,
        attempted: None,
    };
    serde_json::to_writer(&mut size, &result).map_err(|error| {
        if size.attempted.is_some() {
            admission.refuse(
                Reason::ResultBytes,
                size.attempted,
                Some(limits.max_result_bytes),
            )
        } else {
            NorthwardError::SerializationError {
                reason: error.to_string(),
            }
        }
    })?;
    Ok(result)
}

struct ResultSize {
    used: usize,
    limit: usize,
    attempted: Option<usize>,
}
impl Write for ResultSize {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        let next = self.used.saturating_add(bytes.len());
        if next > self.limit {
            self.attempted = Some(next);
            return Err(IoError::other("extension result exceeds byte budget"));
        }
        self.used = next;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

struct BoundedBuffer {
    bytes: Vec<u8>,
    limit: usize,
    attempted: Option<usize>,
}
impl Write for BoundedBuffer {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        let next = self.bytes.len().saturating_add(bytes.len());
        if next > self.limit {
            self.attempted = Some(next);
            return Err(IoError::other("extension JSON exceeds byte budget"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}
fn validate_json(value: &Value, depth: usize, remaining: &mut usize) -> bool {
    if depth == 0 || *remaining == 0 {
        return false;
    }
    *remaining -= 1;
    match value {
        Value::Array(values) => values
            .iter()
            .all(|value| validate_json(value, depth - 1, remaining)),
        Value::Object(values) => values
            .values()
            .all(|value| validate_json(value, depth - 1, remaining)),
        _ => true,
    }
}
