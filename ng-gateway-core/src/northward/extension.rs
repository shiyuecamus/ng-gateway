//! Bounded plugin storage bridge. Only the host actor touches the database or timers.
//! Accepted work keeps its count/byte permits through execution and reply handover.
//! Deadline expiry answers the waiter but never abandons an already-started SQL future.
use async_trait::async_trait;
use futures::channel::oneshot;
use ng_gateway_error::{NGError, NGResult};
use ng_gateway_models::settings::ExtensionStoreSettings;
use ng_gateway_repository::app_ext::{AppExtRepository, ExtensionStoreError};
use ng_gateway_sdk::{
    error::{NorthwardError, NorthwardResult},
    northward::extension::ExtensionStore,
};
use sea_orm::DatabaseConnection;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    future::{pending, Future},
    io::{self, Write},
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, Mutex, OwnedSemaphorePermit, Semaphore},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::{info_span, Instrument};

#[cfg(test)]
#[path = "extension_tests.rs"]
mod tests;

struct Admission {
    count: Option<OwnedSemaphorePermit>,
    bytes: Option<OwnedSemaphorePermit>,
}
impl Drop for Admission {
    fn drop(&mut self) {
        drop(self.bytes.take());
        drop(self.count.take());
    }
}
struct State {
    limits: ExtensionStoreSettings,
    pending: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
    closing: AtomicBool,
    cancel: CancellationToken,
    #[cfg(test)]
    started: tokio::sync::Notify,
    #[cfg(test)]
    reply_publication_pause: Mutex<Option<Arc<ReplyPublicationPause>>>,
}

/// Deterministically hold the producer after publication while its observer runs.
#[cfg(test)]
#[derive(Default)]
struct ReplyPublicationPause {
    published: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}
struct Completion {
    join: Option<JoinHandle<()>>,
    failure: Option<String>,
}
struct Owner {
    state: Arc<State>,
    completion: Mutex<Completion>,
}
impl Drop for Owner {
    fn drop(&mut self) {
        self.state.closing.store(true, Ordering::Release);
        self.state.cancel.cancel();
    }
}

/// One database actor, retained until the northward manager observes its actual exit.
#[derive(Clone)]
pub(crate) struct HostExtensionStoreHub {
    tx: mpsc::Sender<Message>,
    owner: Arc<Owner>,
}
impl HostExtensionStoreHub {
    pub(crate) fn new(
        db: DatabaseConnection,
        runtime: tokio::runtime::Handle,
        limits: ExtensionStoreSettings,
    ) -> NGResult<Self> {
        limits.validate()?;
        let (tx, rx) = mpsc::channel(limits.max_pending);
        let state = Arc::new(State {
            pending: Arc::new(Semaphore::new(limits.max_pending)),
            bytes: Arc::new(Semaphore::new(limits.max_bytes)),
            limits,
            closing: AtomicBool::new(false),
            cancel: CancellationToken::new(),
            #[cfg(test)]
            started: tokio::sync::Notify::new(),
            #[cfg(test)]
            reply_publication_pause: Mutex::new(None),
        });
        let join = runtime
            .spawn(run(db, Arc::clone(&state), rx).instrument(info_span!("extension-store-actor")));
        Ok(Self {
            tx,
            owner: Arc::new(Owner {
                state,
                completion: Mutex::new(Completion {
                    join: Some(join),
                    failure: None,
                }),
            }),
        })
    }

    pub(crate) fn client(&self, app_id: i32) -> Arc<dyn ExtensionStore> {
        Arc::new(HostExtensionStore {
            app_id,
            tx: self.tx.clone(),
            state: Arc::clone(&self.owner.state),
        })
    }

    /// Reject queued/new work, settle started work and then join. A cancelled waiter
    /// leaves the same handle in place; a failed join can never become a successful retry.
    pub(crate) async fn shutdown(&self) -> NGResult<()> {
        self.owner.state.closing.store(true, Ordering::Release);
        self.owner.state.cancel.cancel();
        let mut completion = self.owner.completion.lock().await;
        if let Some(reason) = &completion.failure {
            return Err(NGError::ShutdownError(reason.clone()));
        }
        if let Some(join) = completion.join.as_mut() {
            let result = join.await;
            completion.join = None;
            if let Err(error) = result {
                let reason = format!("extension store shutdown is unconfirmed: {error}");
                completion.failure = Some(reason.clone());
                return Err(NGError::ShutdownError(reason));
            }
        }
        Ok(())
    }
}

/// The proxy uses no database, spawned task, blocking pool or runtime timer.
struct HostExtensionStore {
    app_id: i32,
    tx: mpsc::Sender<Message>,
    state: Arc<State>,
}

#[async_trait]
impl ExtensionStore for HostExtensionStore {
    async fn delete(&self, key: &str) -> NorthwardResult<bool> {
        match self
            .request(ExtensionStoreReq::Delete {
                key: self.key(key)?,
            })
            .await?
        {
            ExtensionStoreResp::Bool(v) => Ok(v),
            _ => Err(protocol_violation("delete")),
        }
    }

    async fn exists(&self, key: &str) -> NorthwardResult<bool> {
        match self
            .request(ExtensionStoreReq::Exists {
                key: self.key(key)?,
            })
            .await?
        {
            ExtensionStoreResp::Bool(v) => Ok(v),
            _ => Err(protocol_violation("exists")),
        }
    }

    async fn keys(&self) -> NorthwardResult<Vec<String>> {
        match self.request(ExtensionStoreReq::Keys).await? {
            ExtensionStoreResp::Keys(v) => Ok(v),
            _ => Err(protocol_violation("keys")),
        }
    }

    async fn clear(&self) -> NorthwardResult<u64> {
        match self.request(ExtensionStoreReq::Clear).await? {
            ExtensionStoreResp::U64(v) => Ok(v),
            _ => Err(protocol_violation("clear")),
        }
    }

    async fn len(&self) -> NorthwardResult<usize> {
        match self.request(ExtensionStoreReq::Len).await? {
            ExtensionStoreResp::Usize(v) => Ok(v),
            _ => Err(protocol_violation("len")),
        }
    }

    async fn get_raw(&self, key: &str) -> NorthwardResult<Option<serde_json::Value>> {
        match self
            .request(ExtensionStoreReq::GetRaw {
                key: self.key(key)?,
            })
            .await?
        {
            ExtensionStoreResp::OptValue(v) => Ok(v),
            _ => Err(protocol_violation("get_raw")),
        }
    }

    async fn set_raw(&self, key: &str, value: serde_json::Value) -> NorthwardResult<()> {
        match self
            .request(ExtensionStoreReq::SetRaw {
                key: self.key(key)?,
                value,
            })
            .await?
        {
            ExtensionStoreResp::Unit => Ok(()),
            _ => Err(protocol_violation("set_raw")),
        }
    }

    async fn get_many_raw(
        &self,
        keys: &[&str],
    ) -> NorthwardResult<HashMap<String, serde_json::Value>> {
        if keys.len() > self.state.limits.max_keys
            || keys.iter().any(|key| key.is_empty())
            || keys
                .iter()
                .try_fold(0usize, |sum, key| sum.checked_add(key.len()))
                .is_none_or(|bytes| bytes > self.state.limits.max_request_bytes)
        {
            return Err(capacity());
        }
        let keys: Vec<String> = keys.iter().map(|key| (*key).to_string()).collect();
        match self.request(ExtensionStoreReq::GetManyRaw { keys }).await? {
            ExtensionStoreResp::Map(v) => Ok(v),
            _ => Err(protocol_violation("get_many_raw")),
        }
    }
}

impl HostExtensionStore {
    fn key(&self, key: &str) -> NorthwardResult<String> {
        if key.is_empty() || key.len() > self.state.limits.max_request_bytes {
            return Err(capacity());
        }
        Ok(key.to_owned())
    }

    async fn request(&self, req: ExtensionStoreReq) -> NorthwardResult<ExtensionStoreResp> {
        let deadline = Instant::now() + Duration::from_millis(self.state.limits.request_timeout_ms);
        if self.state.closing.load(Ordering::Acquire) {
            return Err(NorthwardError::NotConnected);
        }
        let count = Arc::clone(&self.state.pending)
            .try_acquire_owned()
            .map_err(|_| capacity())?;
        let reserve = self.state.limits.max_request_bytes + self.state.limits.max_result_bytes;
        let bytes = Arc::clone(&self.state.bytes)
            .try_acquire_many_owned(u32::try_from(reserve).map_err(|_| capacity())?)
            .map_err(|_| capacity())?;
        if let ExtensionStoreReq::SetRaw { value, .. } = &req {
            let mut remaining_nodes = self.state.limits.max_request_bytes;
            validate_json(
                value,
                self.state.limits.max_json_depth,
                &mut remaining_nodes,
            )?;
        }
        let mut buffer = BoundedBuffer {
            bytes: Vec::new(),
            limit: self.state.limits.max_request_bytes,
        };
        serde_json::to_writer(&mut buffer, &req).map_err(|_| capacity())?;
        // Retain only compact encoded input, not the plugin's spare allocation capacity.
        drop(req);
        if Instant::now() >= deadline {
            return Err(expired(self.state.limits.request_timeout_ms, false));
        }
        let (reply, receive) = oneshot::channel();
        self.tx
            .try_send(Message {
                app_id: self.app_id,
                deadline,
                bytes: buffer.bytes,
                reply: Some(reply),
                admission: Arc::new(Admission {
                    count: Some(count),
                    bytes: Some(bytes),
                }),
            })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => capacity(),
                mpsc::error::TrySendError::Closed(_) => NorthwardError::NotConnected,
            })?;
        let reply = receive.await.map_err(|_| NorthwardError::RuntimeError {
            reason: "Extension store owner exited without a response".into(),
        })?;
        let Reply { result, admission } = reply;
        drop(admission);
        result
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
    reply: Option<oneshot::Sender<Reply>>,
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
        self.reply.as_ref().is_none_or(oneshot::Sender::is_canceled)
    }
}
struct Active {
    message: Message,
    work: Pin<Box<dyn Future<Output = NorthwardResult<ExtensionStoreResp>> + Send>>,
}

async fn run(db: DatabaseConnection, state: Arc<State>, mut receiver: mpsc::Receiver<Message>) {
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
                message.finish(Err(expired(state.limits.request_timeout_ms, false)));
            } else if !message.abandoned() {
                queue.push_back(message);
            }
        }
        if let Some(active) = &mut active {
            if active.message.deadline <= now {
                active
                    .message
                    .answer_while_running(Err(expired(state.limits.request_timeout_ms, true)));
            }
        } else if let Some(mut message) = queue.pop_front() {
            let input = std::mem::take(&mut message.bytes);
            let db = db.clone();
            let limits = state.limits.clone();
            let app_id = message.app_id;
            #[cfg(test)]
            let execution_state = Arc::clone(&state);
            active = Some(Active {
                message,
                work: Box::pin(
                    async move {
                        #[cfg(test)]
                        execution_state.started.notify_one();
                        handle_msg(&db, app_id, input, &limits).await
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
                    let result = if Instant::now() >= completed.message.deadline {
                        drop(result);
                        Err(expired(state.limits.request_timeout_ms, true))
                    } else { result };
                    let Active { message, work } = completed;
                    // A ready future can still own its decoded input and SQL
                    // completion state. Drop it before publishing the final lease.
                    drop(work);
                    message.finish(result);
                    #[cfg(test)]
                    if let Some(pause) = state.reply_publication_pause.lock().await.take() {
                        pause.published.notify_one();
                        pause.resume.notified().await;
                    }
                }
            },
            _ = async { match deadline { Some(deadline) => tokio::time::sleep_until(deadline.into()).await, None => pending().await } } => {},
            message = receiver.recv(), if !input_done => {
                match message { Some(message) => queue.push_back(message), None => input_done = true }
            },
        }
    }
}

#[derive(Serialize, Deserialize)]
enum ExtensionStoreReq {
    Delete {
        key: String,
    },
    Exists {
        key: String,
    },
    Keys,
    Clear,
    Len,
    GetRaw {
        key: String,
    },
    SetRaw {
        key: String,
        value: serde_json::Value,
    },
    GetManyRaw {
        keys: Vec<String>,
    },
}
#[derive(Debug, Serialize)]
enum ExtensionStoreResp {
    Unit,
    Bool(bool),
    U64(u64),
    Usize(usize),
    Keys(Vec<String>),
    OptValue(Option<serde_json::Value>),
    Map(HashMap<String, serde_json::Value>),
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
fn database_error(error: impl std::fmt::Display) -> NorthwardError {
    NorthwardError::StorageError {
        reason: error.to_string(),
    }
}
fn read_error(error: ExtensionStoreError) -> NorthwardError {
    match error {
        ExtensionStoreError::Capacity => capacity(),
        ExtensionStoreError::Database(error) => database_error(error),
    }
}

async fn handle_msg(
    db: &DatabaseConnection,
    app_id: i32,
    input: Vec<u8>,
    limits: &ExtensionStoreSettings,
) -> NorthwardResult<ExtensionStoreResp> {
    let request: ExtensionStoreReq =
        serde_json::from_slice(&input).map_err(|_| protocol_violation("decode"))?;
    let result = match request {
        ExtensionStoreReq::Delete { key } => ExtensionStoreResp::Bool(
            AppExtRepository::delete(db, app_id, &key)
                .await
                .map_err(database_error)?,
        ),
        ExtensionStoreReq::Exists { key } => ExtensionStoreResp::Bool(
            AppExtRepository::exists(db, app_id, &key)
                .await
                .map_err(database_error)?,
        ),
        ExtensionStoreReq::Keys => ExtensionStoreResp::Keys(
            AppExtRepository::keys(db, app_id, limits.max_keys, limits.max_result_bytes)
                .await
                .map_err(read_error)?,
        ),
        ExtensionStoreReq::Clear => ExtensionStoreResp::U64(
            AppExtRepository::clear(db, app_id)
                .await
                .map_err(database_error)?,
        ),
        ExtensionStoreReq::Len => ExtensionStoreResp::Usize(
            usize::try_from(
                AppExtRepository::count(db, app_id)
                    .await
                    .map_err(database_error)?,
            )
            .map_err(|_| capacity())?,
        ),
        ExtensionStoreReq::GetRaw { key } => ExtensionStoreResp::OptValue(
            AppExtRepository::get_many(
                db,
                app_id,
                &[&key],
                limits.max_keys,
                limits.max_result_bytes,
            )
            .await
            .map_err(read_error)?
            .remove(&key),
        ),
        ExtensionStoreReq::SetRaw { key, value } => {
            AppExtRepository::upsert(db, app_id, key, value)
                .await
                .map_err(database_error)?;
            ExtensionStoreResp::Unit
        }
        ExtensionStoreReq::GetManyRaw { keys } => {
            let refs: Vec<_> = keys.iter().map(String::as_str).collect();
            ExtensionStoreResp::Map(
                AppExtRepository::get_many(
                    db,
                    app_id,
                    &refs,
                    limits.max_keys,
                    limits.max_result_bytes,
                )
                .await
                .map_err(read_error)?,
            )
        }
    };
    let mut size = ResultSize(limits.max_result_bytes);
    serde_json::to_writer(&mut size, &result).map_err(|_| capacity())?;
    Ok(result)
}

struct ResultSize(usize);
impl Write for ResultSize {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(bytes.len())
            .ok_or_else(|| io::Error::other("extension result exceeds byte budget"))?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct BoundedBuffer {
    bytes: Vec<u8>,
    limit: usize,
}
impl Write for BoundedBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
            return Err(io::Error::other("extension JSON exceeds byte budget"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
fn validate_json(
    value: &serde_json::Value,
    depth: usize,
    remaining: &mut usize,
) -> NorthwardResult<()> {
    if depth == 0 || *remaining == 0 {
        return Err(capacity());
    }
    *remaining -= 1;
    match value {
        serde_json::Value::Array(values) => {
            for value in values {
                validate_json(value, depth - 1, remaining)?;
            }
        }
        serde_json::Value::Object(values) => {
            for value in values.values() {
                validate_json(value, depth - 1, remaining)?;
            }
        }
        _ => {}
    }
    Ok(())
}
