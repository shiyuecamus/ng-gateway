//! Reserve count, bytes and work across both queued and executing mutations.

use super::{Job, WriteAdmission, WriteClass};
use futures_util::FutureExt;
use ng_gateway_domain::{error::storage::WriterError, settings::SqliteWriterSettings};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    pulse::OwnerPulse,
};
use sea_orm::DatabaseConnection;
use std::{
    array,
    collections::VecDeque,
    mem::size_of,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
    time::Instant,
};
use tokio::sync::Notify;

#[derive(Default)]
struct Usage {
    commands: usize,
    bytes: usize,
    work: usize,
}

impl Usage {
    fn fits(&self, admission: WriteAdmission, count: usize, bytes: usize, work: usize) -> bool {
        self.commands < count
            && self.bytes <= bytes - admission.bytes
            && self.work <= work - admission.work
    }
    fn charge(&mut self, admission: WriteAdmission) {
        self.commands += 1;
        self.bytes += admission.bytes;
        self.work += admission.work;
    }
    fn release(&mut self, admission: WriteAdmission) {
        self.commands -= 1;
        self.bytes -= admission.bytes;
        self.work -= admission.work;
    }
}

struct Queue {
    lanes: [VecDeque<Job>; 4],
    used: Usage,
    ordinary: Usage,
    next: usize,
    closed: bool,
}

pub(super) struct Dispatch {
    queue: Mutex<Queue>,
    changed: Notify,
    pub(super) pulse: OwnerPulse,
    failed: AtomicBool,
    limits: SqliteWriterSettings,
    _backing: ByteLease,
}

/// The actual job retains admission even after its waiter leaves the service.
pub(super) struct Grant {
    dispatch: Weak<Dispatch>,
    admission: WriteAdmission,
}

impl Drop for Grant {
    fn drop(&mut self) {
        if let Some(dispatch) = self.dispatch.upgrade() {
            if let Ok(mut queue) = dispatch.queue.lock() {
                queue.used.release(self.admission);
                if self.admission.class != WriteClass::Completion {
                    queue.ordinary.release(self.admission);
                }
            }
            dispatch.changed.notify_one();
        }
    }
}

impl Dispatch {
    pub(super) fn recovery_batch(&self) -> usize {
        self.limits.recovery_batch
    }

    pub(super) fn application_byte_limit(&self) -> usize {
        self.limits.max_bytes - self.limits.completion_bytes
    }
    pub(super) fn application_work_limit(&self) -> usize {
        self.limits.max_work - self.limits.completion_work
    }
    pub(super) fn new(
        limits: SqliteWriterSettings,
        original: &ByteBudget,
    ) -> Result<Self, WriterError> {
        let backing = original
            .reserve(4 * limits.max_commands * size_of::<Job>())
            .ok_or(WriterError::Capacity)?;
        let mut lanes: [VecDeque<Job>; 4] = array::from_fn(|_| VecDeque::new());
        for lane in &mut lanes {
            lane.try_reserve_exact(limits.max_commands)
                .map_err(|_| WriterError::Capacity)?;
        }
        Ok(Self {
            queue: Mutex::new(Queue {
                lanes,
                used: Usage::default(),
                ordinary: Usage::default(),
                next: 0,
                closed: false,
            }),
            limits,
            _backing: backing,
            changed: Notify::new(),
            pulse: OwnerPulse::default(),
            failed: AtomicBool::new(false),
        })
    }

    pub(super) fn reserve(
        self: &Arc<Self>,
        admission: WriteAdmission,
    ) -> Result<Grant, WriterError> {
        let limits = self.limits;
        let (count, bytes, work) = match admission.class {
            WriteClass::Completion => (limits.max_commands, limits.max_bytes, limits.max_work),
            _ => (
                limits.max_commands - limits.completion_commands,
                limits.max_bytes - limits.completion_bytes,
                limits.max_work - limits.completion_work,
            ),
        };
        if admission.bytes > bytes || admission.work == 0 || admission.work > work {
            return Err(WriterError::TooLarge);
        }
        let mut queue = self.queue.lock().map_err(|_| WriterError::Unavailable)?;
        if queue.closed || self.failed() {
            return Err(WriterError::Unavailable);
        }
        if admission.deadline.is_some_and(|end| Instant::now() >= end) {
            return Err(WriterError::Expired);
        }
        if !queue.used.fits(
            admission,
            limits.max_commands,
            limits.max_bytes,
            limits.max_work,
        ) || (admission.class != WriteClass::Completion
            && !queue.ordinary.fits(admission, count, bytes, work))
        {
            return Err(WriterError::Capacity);
        }
        queue.used.charge(admission);
        if admission.class != WriteClass::Completion {
            queue.ordinary.charge(admission);
        }
        Ok(Grant {
            dispatch: Arc::downgrade(self),
            admission,
        })
    }

    pub(super) fn enqueue(&self, class: WriteClass, job: Job) -> Result<(), WriterError> {
        self.queue
            .lock()
            .map_err(|_| WriterError::Unavailable)?
            .lanes[class as usize]
            .push_back(job);
        self.changed.notify_one();
        Ok(())
    }

    pub(super) fn accepting(&self) -> bool {
        !self.failed() && self.queue.lock().is_ok_and(|queue| !queue.closed)
    }

    pub(super) fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    pub(super) fn fail(&self) {
        self.failed.store(true, Ordering::Release);
        self.close();
    }

    pub(super) async fn drive(&self, database: DatabaseConnection) -> Result<(), WriterError> {
        // FIFO per class. Every queued class receives service in a bounded cycle.
        const CYCLE: [WriteClass; 15] = [
            WriteClass::Completion,
            WriteClass::Control,
            WriteClass::Completion,
            WriteClass::Application,
            WriteClass::Completion,
            WriteClass::Control,
            WriteClass::Completion,
            WriteClass::Maintenance,
            WriteClass::Completion,
            WriteClass::Control,
            WriteClass::Completion,
            WriteClass::Application,
            WriteClass::Completion,
            WriteClass::Control,
            WriteClass::Completion,
        ];
        loop {
            let changed = self.changed.notified();
            let job = {
                let mut queue = self.queue.lock().map_err(|_| WriterError::Unavailable)?;
                if queue.closed && queue.used.commands == 0 {
                    break;
                }
                let mut selected = None;
                for _ in 0..CYCLE.len() {
                    let lane = CYCLE[queue.next] as usize;
                    queue.next = (queue.next + 1) % CYCLE.len();
                    if let Some(job) = queue.lanes[lane].pop_front() {
                        selected = Some(job);
                        break;
                    }
                }
                selected
            };
            if let Some(job) = job {
                // One challenge per quantum. A blocked SQL transaction cannot answer.
                if let Some(generation) = self.pulse.requested().now_or_never() {
                    self.pulse.confirm(generation);
                }
                if job.await.is_err() {
                    self.fail();
                }
            } else {
                tokio::select! {
                    _ = changed => {},
                    generation = self.pulse.requested() => self.pulse.confirm(generation),
                }
            }
        }
        database
            .close()
            .await
            .map_err(|_| WriterError::Unavailable)?;
        if self.failed() {
            Err(WriterError::Unavailable)
        } else {
            Ok(())
        }
    }

    pub(super) fn close(&self) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.closed = true;
        }
        self.changed.notify_one();
    }
}
