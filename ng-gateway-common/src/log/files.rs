//! Run-owned bounded file output. A single worker owns every file descriptor and rotation.

use super::split_file::{compute_active_name, rotation_has_size};
use chrono::Utc;
use mpsc::{Receiver as MpscReceiver, RecvTimeoutError, TrySendError};
use ng_gateway_domain::settings::{FileLogLimits, LoggingFileRotation};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use oneshot::{Receiver, Sender};
use parking_lot::Mutex;
use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{BufWriter, Error as IoError, ErrorKind as StdErrorKind, Result as StdResult, Write},
    mem::size_of,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, SyncSender},
        Arc,
    },
    thread::{Builder, JoinHandle},
    time::{Duration, Instant},
};
use tokio::{
    sync::{oneshot, Mutex as SyncMutex, OwnedSemaphorePermit, Semaphore},
    task::{self as tokio_task, JoinHandle as TaskJoinHandle},
};

const BUFFER_BYTES: usize = 8192;
const STACK_BYTES: usize = 256 * 1024;

/// Immutable file settings retained by records already accepted before a reload.
pub(super) struct FilePolicy {
    directory: PathBuf,
    rotation: LoggingFileRotation,
    _credit: ByteLease,
}
type Failure = Arc<IoError>;
type Outcome = Result<(), Failure>;
enum Command {
    Flush(Sender<StdResult<()>>),
    Verify(Arc<FilePolicy>, Sender<StdResult<()>>),
    Record(Record),
}

struct Record {
    policy: Arc<FilePolicy>,
    file: String,
    line: Vec<u8>,
    _permit: RecordPermit,
}

/// The producing formatter, queue and actual file write all share this admission.
pub(super) struct RecordPermit {
    _slot: OwnedSemaphorePermit,
    local: ByteLease,
    sender: SyncSender<Command>,
}

/// Bounded queue and terminal owner for all routes in one installed run.
pub(super) struct FileWorker {
    limits: FileLogLimits,
    original: ByteBudget,
    local: ByteBudget,
    slots: Arc<Semaphore>,
    sender: Mutex<Option<SyncSender<Command>>>,
    worker: Mutex<Option<JoinHandle<Outcome>>>,
    finished: SyncMutex<Option<Receiver<()>>>,
    outcome: Mutex<Option<Outcome>>,
    joining: SyncMutex<Option<TaskJoinHandle<Outcome>>>,
    refused: AtomicU64,
    _fixed: ByteLease,
}
impl FileWorker {
    pub(super) fn new(limits: FileLogLimits, original: &ByteBudget) -> StdResult<Arc<Self>> {
        let bytes = STACK_BYTES
            .checked_add(
                limits
                    .max_open_files
                    .checked_mul(BUFFER_BYTES + size_of::<Route>())
                    .ok_or(StdErrorKind::OutOfMemory)?,
            )
            .and_then(|n| n.checked_add((limits.max_events + 1).checked_mul(size_of::<Command>())?))
            .ok_or(StdErrorKind::OutOfMemory)?;
        let fixed = original.reserve(bytes).ok_or(StdErrorKind::OutOfMemory)?;
        let local = original.category(limits.max_bytes)?;
        let (sender, receiver) = mpsc::sync_channel(limits.max_events + 1);
        let (completed, finished) = oneshot::channel();
        let mut routes = VecDeque::new();
        routes
            .try_reserve_exact(limits.max_open_files)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        let worker = Builder::new()
            .name("ng-log-files".into())
            .stack_size(STACK_BYTES)
            .spawn(move || {
                let result = write_files(receiver, routes, limits.max_open_files);
                let _ = completed.send(());
                result
            })?;
        Ok(Arc::new(Self {
            limits,
            original: original.clone(),
            local,
            slots: Arc::new(Semaphore::new(limits.max_events)),
            sender: Mutex::new(Some(sender)),
            worker: Mutex::new(Some(worker)),
            finished: SyncMutex::new(Some(finished)),
            outcome: Mutex::new(None),
            joining: SyncMutex::new(None),
            refused: AtomicU64::new(0),
            _fixed: fixed,
        }))
    }
    pub(super) fn max_event_bytes(&self) -> usize {
        self.limits.max_event_bytes
    }
    pub(super) fn refusal(&self) {
        let _ = self
            .refused
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                Some(value.saturating_add(1))
            });
    }
    pub(super) fn refused(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
    }
    pub(super) fn begin(&self) -> Option<RecordPermit> {
        let sender = self.sender.lock().as_ref()?.clone();
        let ticket = Arc::clone(&self.slots).try_acquire_owned().ok()?;
        let peak = self.limits.max_event_bytes.checked_mul(4)?;
        Some(RecordPermit {
            _slot: ticket,
            local: self.local.reserve(peak)?,
            sender,
        })
    }
    pub(super) fn submit(
        &self,
        mut ticket: RecordPermit,
        policy: &Arc<FilePolicy>,
        file: String,
        line: Vec<u8>,
    ) {
        let bytes = line.capacity().saturating_add(file.capacity());
        ticket.local.shrink_to(bytes);
        let sender = ticket.sender.clone();
        if sender
            .try_send(Command::Record(Record {
                policy: Arc::clone(policy),
                file,
                line,
                _permit: ticket,
            }))
            .is_err()
        {
            self.refusal();
        }
    }
    /// Opening the host route acknowledges the actual directory and append access before cutover.
    pub(super) fn verify(
        &self,
        directory: PathBuf,
        rotation: LoggingFileRotation,
    ) -> StdResult<(Arc<FilePolicy>, Receiver<StdResult<()>>)> {
        let credit = self
            .original
            .reserve(directory.capacity() + size_of::<FilePolicy>())
            .ok_or(StdErrorKind::OutOfMemory)?;
        let policy = Arc::new(FilePolicy {
            directory,
            rotation,
            _credit: credit,
        });
        let (done, wait) = oneshot::channel();
        self.sender
            .lock()
            .as_ref()
            .ok_or(StdErrorKind::BrokenPipe)?
            .try_send(Command::Verify(Arc::clone(&policy), done))
            .map_err(|failure| match failure {
                TrySendError::Full(_) => StdErrorKind::WouldBlock,
                TrySendError::Disconnected(_) => StdErrorKind::BrokenPipe,
            })?;
        Ok((policy, wait))
    }
    pub(super) fn flush(&self) -> StdResult<()> {
        let (done, wait) = oneshot::channel();
        self.sender
            .lock()
            .as_ref()
            .ok_or(StdErrorKind::BrokenPipe)?
            .try_send(Command::Flush(done))
            .map_err(|failure| match failure {
                TrySendError::Full(_) => StdErrorKind::WouldBlock,
                TrySendError::Disconnected(_) => StdErrorKind::BrokenPipe,
            })?;
        wait.blocking_recv().map_err(IoError::other)?
    }
    pub(super) fn close(&self) {
        self.slots.close();
        self.sender.lock().take();
    }
    /// A cancelled waiter leaves both completion receiver and real thread join with the run.
    pub(super) async fn join(&self) -> StdResult<()> {
        let mut finished = self.finished.lock().await;
        if let Some(wait) = finished.as_mut() {
            let _ = wait.await;
            *finished = None;
        }
        let mut joining = self.joining.lock().await;
        if self.outcome.lock().is_none() {
            if joining.is_none() {
                let worker = self.worker.lock().take().ok_or(StdErrorKind::BrokenPipe)?;
                // Exactly one bounded terminal join job. Cancellation leaves its handle here for the next waiter.
                *joining = Some(tokio_task::spawn_blocking(move || {
                    worker
                        .join()
                        .unwrap_or_else(|_| Err(Arc::new(IoError::other("log writer panicked"))))
                }));
            }
            let task = joining.as_mut().ok_or(StdErrorKind::BrokenPipe)?;
            let result = task
                .await
                .unwrap_or_else(|error| Err(Arc::new(IoError::other(error))));
            *self.outcome.lock() = Some(result);
            *joining = None;
        }
        match self.outcome.lock().as_ref() {
            Some(Ok(())) => Ok(()),
            Some(Err(error)) => Err(IoError::new(error.kind(), Arc::clone(error))),
            None => Err(StdErrorKind::BrokenPipe.into()),
        }
    }
}

struct Route {
    policy: Arc<FilePolicy>,
    stem: String,
    active: String,
    size: u64,
    file: Option<BufWriter<File>>,
}
impl Route {
    fn open(policy: Arc<FilePolicy>, stem: String) -> StdResult<Self> {
        let active = compute_active_name(&stem, &policy.rotation, Utc::now());
        let (file, size) = append(&policy.directory.join(&active))?;
        Ok(Self {
            policy,
            stem,
            active,
            size,
            file: Some(file),
        })
    }
    fn flush(&mut self) -> StdResult<()> {
        let file = self.file.as_mut().ok_or(StdErrorKind::BrokenPipe)?;
        file.flush()?;
        file.get_ref().sync_data()
    }
    fn write(&mut self, line: &[u8]) -> StdResult<()> {
        let active = compute_active_name(&self.stem, &self.policy.rotation, Utc::now());
        if active != self.active {
            self.flush()?;
            self.file.take();
            let (file, size) = append(&self.policy.directory.join(&active))?;
            self.active = active;
            self.file = Some(file);
            self.size = size;
        }
        let policy = &self.policy.rotation;
        if rotation_has_size(&policy.mode)
            && self.size > 0
            && self.size.saturating_add(line.len() as u64)
                > policy.size_mb.max(1).saturating_mul(1024 * 1024)
        {
            self.rotate()?;
        }
        self.file
            .as_mut()
            .ok_or(StdErrorKind::BrokenPipe)?
            .write_all(line)?;
        self.size = self.size.saturating_add(line.len() as u64);
        Ok(())
    }
    fn rotate(&mut self) -> StdResult<()> {
        self.flush()?;
        self.file.take();
        let base = self.policy.directory.join(&self.active);
        let keep = self.policy.rotation.max_files.max(1) - 1;
        if keep == 0 {
            let file = OpenOptions::new().write(true).truncate(true).open(&base)?;
            self.file = Some(BufWriter::with_capacity(BUFFER_BYTES, file));
            self.size = 0;
            return Ok(());
        }
        let name = |i| self.policy.directory.join(format!("{}.{}", self.active, i));
        for index in (1..keep).rev() {
            match fs::rename(name(index), name(index + 1)) {
                Ok(()) => {}
                Err(e) if e.kind() == StdErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        fs::rename(&base, name(1))?;
        let (file, size) = append(&base)?;
        self.file = Some(file);
        self.size = size;
        Ok(())
    }
}
fn append(path: &Path) -> StdResult<(BufWriter<File>, u64)> {
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    let size = file.metadata()?.len();
    Ok((BufWriter::with_capacity(BUFFER_BYTES, file), size))
}

fn access(
    routes: &mut VecDeque<Route>,
    limit: usize,
    policy: &Arc<FilePolicy>,
    file: String,
    line: Option<&[u8]>,
) -> StdResult<()> {
    let index = routes
        .iter()
        .position(|item| Arc::ptr_eq(&item.policy, policy) && item.stem == file);
    let mut item = if let Some(index) = index {
        routes.remove(index).ok_or(StdErrorKind::InvalidData)?
    } else {
        if routes.len() == limit {
            routes
                .pop_back()
                .ok_or(StdErrorKind::InvalidData)?
                .flush()?;
        }
        Route::open(Arc::clone(policy), file)?
    };
    if let Some(line) = line {
        item.write(line)?;
    }
    routes.push_front(item);
    Ok(())
}
fn write_files(
    receiver: MpscReceiver<Command>,
    mut routes: VecDeque<Route>,
    limit: usize,
) -> Outcome {
    let mut first = None;
    let interval = Duration::from_millis(250);
    let mut last = Instant::now();
    loop {
        if last.elapsed() >= interval {
            for route in &mut routes {
                if let Some(file) = route.file.as_mut() {
                    if let Err(error) = file.flush() {
                        first.get_or_insert_with(|| Arc::new(error));
                    }
                }
            }
            last = Instant::now();
        }
        let command = match receiver.recv_timeout(interval.saturating_sub(last.elapsed())) {
            Ok(command) => command,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        match command {
            Command::Flush(done) => {
                let result = routes.iter_mut().try_for_each(Route::flush);
                if let Err(error) = result {
                    let failure = Arc::new(error);
                    first.get_or_insert_with(|| Arc::clone(&failure));
                    let _ = done.send(Err(IoError::other(failure)));
                } else {
                    let _ = done.send(Ok(()));
                }
            }
            Command::Verify(policy, done) => {
                let result = fs::create_dir_all(&policy.directory)
                    .and_then(|()| access(&mut routes, limit, &policy, "host.log".into(), None));
                let _ = done.send(result);
            }
            Command::Record(record) => {
                if let Err(error) = access(
                    &mut routes,
                    limit,
                    &record.policy,
                    record.file,
                    Some(&record.line),
                ) {
                    first.get_or_insert_with(|| Arc::new(error));
                }
            }
        }
    }
    for mut route in routes {
        if let Err(error) = route.flush() {
            first.get_or_insert_with(|| Arc::new(error));
        }
    }
    first.map_or(Ok(()), Err)
}
