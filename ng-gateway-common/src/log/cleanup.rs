//! Log file cleanup worker (retention + max_files guard).
//!
//! This module provides:
//! - A reusable "run once" cleanup function (supports dry-run preview)
//! - A background worker that periodically enforces retention policies
//!
//! # Safety
//! We must **never** delete active log files that are currently being written, because on Unix
//! deleting an open file will keep the inode alive and the process will keep writing to a
//! now-unlinked file (operators lose the file path).
//!
//! We protect active files by:
//! - never deleting files whose `mtime` is unknown (`modified_at_ms == 0`)
//! - never deleting files modified within a recent grace window

use chrono::Utc;
use ng_gateway_domain::{
    error::{lifecycle::ProcessFailure, NGError, NGResult},
    settings::Settings,
};
use ng_gateway_runtime::{
    admission::{future::AdmittedFuture, ByteBudget, ByteLease},
    allocation::Buffer,
    cancellation::Cancellation,
    execution::RuntimeContext,
};
use ng_gateway_utils::log_files::{self, LogDirScan, LogFileMeta};
use std::{
    fs,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{sync::Mutex, task::JoinHandle, time};
use tracing::Instrument;

/// Existing grace period protects recently modified files from retention cleanup.
const ACTIVE_GRACE_MS: i64 = 5 * 60 * 1000;

/// Actual result storage retires before the original retained-name receipt.
#[derive(Debug)]
pub struct CleanupReport {
    /// Successful deletions, or the complete deletion plan for dry-run.
    pub deleted: Buffer<LogFileMeta>,
    /// Existing saturating count of deleted or planned file bytes.
    pub freed_bytes: u64,
    /// Unique display names skipped because the existing active-file policy protects them.
    pub protected_active: Buffer<String>,
    /// Name backing follows its actual consumers into an HTTP input receipt or task retirement.
    pub names: ByteLease,
}

/// Each phase moves a record once without cloning its names or using a second catalog.
struct PlannedLog {
    file: LogFileMeta,
    active: bool,
    state: Disposition,
    protected_hit: bool,
}

/// A protected file can leave policy consideration while remaining physically untouched.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Disposition {
    Remaining,
    ProtectedOutsidePolicy,
    Delete,
}

/// The ordered, admitted plan preserves the original retention phase precedence.
struct CleanupPlan {
    files: Buffer<PlannedLog>,
}

impl CleanupPlan {
    /// Preserve conservative active-file handling in time, count, then size policy order.
    fn new(
        mut files: Buffer<LogFileMeta>,
        original: &ByteBudget,
        now_ms: i64,
        max_days: u32,
        max_total_size_mb: u64,
        max_files: usize,
    ) -> StdResult<Self> {
        files.sort_unstable_by(|a, b| {
            a.modified_at_ms
                .cmp(&b.modified_at_ms)
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.discovery_index.cmp(&b.discovery_index))
        });
        let mut entries = Buffer::try_with_capacity(original, files.len())?;
        let cutoff = now_ms.saturating_sub(i64::from(max_days) * 24 * 60 * 60 * 1000);
        for file in files {
            let active = file.modified_at_ms == 0
                || file.modified_at_ms >= now_ms.saturating_sub(ACTIVE_GRACE_MS);
            let expired = max_days > 0 && file.modified_at_ms != 0 && file.modified_at_ms < cutoff;
            entries.try_push_with(|| PlannedLog {
                file,
                active,
                state: if expired && !active {
                    Disposition::Delete
                } else {
                    Disposition::Remaining
                },
                protected_hit: expired && active,
            })?;
        }
        let mut remaining = entries
            .iter()
            .filter(|entry| entry.state == Disposition::Remaining)
            .count();
        if max_files > 0 {
            for entry in entries.iter_mut() {
                if remaining <= max_files {
                    break;
                }
                if entry.state != Disposition::Remaining {
                    continue;
                }
                remaining -= 1;
                if entry.active {
                    entry.protected_hit = true;
                    entry.state = Disposition::ProtectedOutsidePolicy;
                } else {
                    entry.state = Disposition::Delete;
                }
            }
        }
        if max_total_size_mb > 0 {
            let limit = u128::from(max_total_size_mb.saturating_mul(1024 * 1024));
            let mut total: u128 = entries
                .iter()
                .filter(|entry| entry.state == Disposition::Remaining)
                .map(|entry| u128::from(entry.file.size))
                .sum();
            for entry in entries.iter_mut() {
                if total <= limit {
                    break;
                }
                if entry.state != Disposition::Remaining {
                    continue;
                }
                if entry.active {
                    entry.protected_hit = true;
                    entry.state = Disposition::ProtectedOutsidePolicy;
                } else {
                    total -= u128::from(entry.file.size);
                    entry.state = Disposition::Delete;
                }
            }
        }
        Ok(Self { files: entries })
    }
}

/// Every deletion path is admitted before any filesystem effect can occur.
struct CleanupPaths {
    values: Buffer<PathBuf>,
    /// Path backing outlives each individual native removal attempt.
    _names: ByteLease,
}

impl CleanupPaths {
    /// Copy actual native basenames without using their potentially lossy display key.
    fn new(plan: &CleanupPlan, directory: &Path, original: &ByteBudget) -> StdResult<Self> {
        let count = plan
            .files
            .iter()
            .filter(|entry| entry.state == Disposition::Delete)
            .count();
        let mut paths = Self {
            values: Buffer::try_with_capacity(original, count)?,
            _names: ByteLease::new(original.clone()),
        };
        for entry in plan
            .files
            .iter()
            .filter(|entry| entry.state == Disposition::Delete)
        {
            if !log_files::is_safe_file_name(&entry.file.name) {
                return Err(StdErrorKind::InvalidInput.into());
            }
            let native = entry.file.native_name();
            let bytes = directory
                .as_os_str()
                .as_encoded_bytes()
                .len()
                .checked_add(1)
                .and_then(|value| value.checked_add(native.as_encoded_bytes().len()))
                .ok_or(IoError::from(StdErrorKind::OutOfMemory))?;
            let mut credit = original
                .reserve(bytes)
                .ok_or(IoError::from(StdErrorKind::OutOfMemory))?;
            let mut path = PathBuf::new();
            path.try_reserve_exact(bytes)
                .map_err(|_| StdErrorKind::OutOfMemory)?;
            if path.capacity() != bytes {
                return Err(StdErrorKind::OutOfMemory.into());
            }
            path.push(directory);
            path.push(native);
            if !paths._names.merge(&mut credit) {
                drop(path);
                return Err(StdErrorKind::InvalidInput.into());
            }
            paths.values.try_push_with(|| path)?;
        }
        Ok(paths)
    }
}

/// Run the existing retention policy with original-domain storage and no quota-failure deletion prefix.
pub fn cleanup_logs_once<T>(
    settings: &Settings,
    dry_run: bool,
    original: &ByteBudget,
    receive: impl FnOnce(usize, usize) -> StdResult<T>,
) -> NGResult<(CleanupReport, T)> {
    let output = settings.logging.output.get();
    let dir = output.file.dir.trim();
    if dir.is_empty() {
        return Err(NGError::from("logging.output.file.dir cannot be empty"));
    }
    let resolved = settings.paths().resolve(dir);
    let directory = resolved.as_path();
    let LogDirScan { files, mut names } = LogDirScan::read(directory, original)?;
    let plan = CleanupPlan::new(
        files,
        original,
        Utc::now().timestamp_millis(),
        output.file.retention.max_days,
        output.file.retention.max_total_size_mb,
        output.file.rotation.max_files,
    )?;
    let delete_count = plan
        .files
        .iter()
        .filter(|entry| entry.state == Disposition::Delete)
        .count();
    let protected_count = plan
        .files
        .iter()
        .filter(|entry| entry.protected_hit)
        .count();
    let mut deleted = Buffer::try_with_capacity(original, delete_count)?;
    let mut protected_active = Buffer::try_with_capacity(original, protected_count)?;
    let paths = if dry_run {
        None
    } else {
        Some(CleanupPaths::new(&plan, directory, original)?)
    };
    let receiving = receive(delete_count, protected_count)?;
    // All fallible receiving factories, including the caller adapter, precede the first removal.
    let mut path_values = paths.as_ref().map(|paths| paths.values.iter());
    let mut freed_bytes: u64 = 0;
    for entry in plan.files {
        if entry.state == Disposition::Delete {
            let removed = if dry_run {
                true
            } else {
                let path = path_values
                    .as_mut()
                    .and_then(Iterator::next)
                    .ok_or(IoError::from(StdErrorKind::InvalidInput))?;
                match fs::remove_file(path) {
                    Ok(()) => true,
                    Err(error) => {
                        tracing::warn!(%error, file=%path.display(), "Failed to delete log file");
                        false
                    }
                }
            };
            if removed {
                freed_bytes = freed_bytes.saturating_add(entry.file.size);
                deleted.try_push_with(|| entry.file)?;
            }
        } else if entry.protected_hit {
            protected_active.try_push_with(|| entry.file.name)?;
        }
    }
    drop(paths);
    protected_active.sort_unstable();
    protected_active.dedup();
    let retained = deleted
        .iter()
        .map(LogFileMeta::retained_name_bytes)
        .sum::<usize>()
        + protected_active.iter().map(String::capacity).sum::<usize>();
    if !names.shrink_to(retained) {
        return Err(NGError::IoError(StdErrorKind::InvalidInput.into()));
    }
    Ok((
        CleanupReport {
            deleted,
            freed_bytes,
            protected_active,
            names,
        },
        receiving,
    ))
}

/// The process retains the actual cleanup task across cancelled shutdown waits.
pub struct CleanupWorker {
    completion: Mutex<CleanupCompletion>,
    /// Terminal join evidence is admitted before the cleanup task can start.
    failure: ProcessFailure,
}
struct CleanupCompletion {
    task: Option<JoinHandle<()>>,
    failed: bool,
}
impl CleanupWorker {
    /// Admit actual future storage and terminal evidence in the original entered domain.
    /// Refusal returns before the future factory; cancellation remains process-owned.
    pub fn start(
        settings: Settings,
        shutdown: Cancellation,
        execution: &RuntimeContext,
    ) -> NGResult<Self> {
        execution.ensure_current()?;
        let original = execution.allocation_budget();
        let failure = ProcessFailure::new(original)?;
        let allocation = original.clone();
        let future = AdmittedFuture::new(original, || async move {
            loop {
                if shutdown.is_cancelled() { break; }
                let cleanup = settings.logging.cleanup.get();
                let interval_ms = cleanup.interval_ms.max(200);
                if cleanup.enabled {
                    if let Err(error) = cleanup_logs_once(&settings, false, &allocation, |_, _| Ok(())) {
                        tracing::warn!(%error, "Periodic log cleanup failed; next scheduled attempt remains available");
                    }
                }
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => break,
                    _ = time::sleep(Duration::from_millis(interval_ms)) => {},
                }
            }
        }.in_current_span()).ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
        let task = execution.handle().spawn(future);
        Ok(Self {
            completion: Mutex::new(CleanupCompletion {
                task: Some(task),
                failed: false,
            }),
            failure,
        })
    }
    /// Original cancellation is signalled by the process before this real join.
    pub async fn stop(&self) -> NGResult<()> {
        let mut completion = self.completion.lock().await;
        if let Some(task) = completion.task.as_mut() {
            let result = task.await;
            completion.task = None;
            if let Err(error) = result {
                let _published = self.failure.record_retirement(NGError::JoinError(error));
                completion.failed = true;
            }
        }
        if completion.failed {
            Err(self.failure.clone().into())
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::uuid::Uuid;
    use ng_gateway_runtime::execution::RuntimeOwner;
    use std::{
        env,
        error::Error as StdError,
        fs::{File, FileTimes},
        io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
        ptr,
        time::SystemTime,
    };
    use tokio::{
        runtime::{Builder, Runtime},
        task as tokio_task, time,
    };

    /// Pure policy fixtures do not claim filesystem or allocation qualification.
    fn meta(name: &str, size: u64, modified_at_ms: i64) -> LogFileMeta {
        LogFileMeta {
            name: name.to_owned(),
            size,
            modified_at_ms,
            discovery_index: 0,
            native_name: None,
        }
    }

    /// Place policy fixtures in the same checked array used by actual directory consumers.
    fn policy(
        files: Vec<LogFileMeta>,
        now: i64,
        days: u32,
        size: u64,
        count: usize,
    ) -> StdResult<CleanupPlan> {
        let original = ByteBudget::try_new(1024 * 1024)?;
        let mut input = Buffer::try_with_capacity(&original, files.len())?;
        for file in files {
            input.try_push_with(|| file)?;
        }
        CleanupPlan::new(input, &original, now, days, size, count)
    }

    #[test]
    fn cleanup_preserves_active_files() -> StdResult<()> {
        let now = 1_700_000_000_000;
        let plan = policy(
            vec![
                meta("old.log.1", 10, now - 10 * 24 * 60 * 60 * 1000),
                meta("active.log", 999, now - 30_000),
                meta("unknown.log", 123, 0),
            ],
            now,
            7,
            0,
            0,
        )?;
        assert!(plan
            .files
            .iter()
            .any(|entry| entry.file.name == "old.log.1" && entry.state == Disposition::Delete));
        assert!(plan
            .files
            .iter()
            .filter(|entry| entry.file.name != "old.log.1")
            .all(|entry| entry.active && entry.state != Disposition::Delete));
        Ok(())
    }

    #[test]
    fn cleanup_enforces_max_files_and_size() -> StdResult<()> {
        let now = 1_700_000_000_000;
        let files = || {
            vec![
                meta("a.log", 10 * 1024 * 1024, now - 900_000),
                meta("b.log", 10 * 1024 * 1024, now - 800_000),
                meta("c.log", 10 * 1024 * 1024, now - 700_000),
            ]
        };
        let plan = policy(files(), now, 0, 0, 2)?;
        let deleted: Vec<_> = plan
            .files
            .iter()
            .filter(|entry| entry.state == Disposition::Delete)
            .map(|entry| entry.file.name.as_str())
            .collect();
        assert_eq!(deleted, ["a.log"]);
        let plan = policy(files(), now, 0, 15, 0)?;
        let deleted: Vec<_> = plan
            .files
            .iter()
            .filter(|entry| entry.state == Disposition::Delete)
            .map(|entry| entry.file.name.as_str())
            .collect();
        assert_eq!(deleted, ["a.log", "b.log"]);
        Ok(())
    }

    #[test]
    fn active_oldest_preserves_original_conservative_count_policy() -> StdResult<()> {
        let now = 1_700_000_000_000;
        let plan = policy(
            vec![
                meta("unknown.log", 10, 0),
                meta("old.log", 10, now - 900_000),
                meta("active.log", 10, now - 10_000),
            ],
            now,
            0,
            0,
            2,
        )?;
        assert!(plan
            .files
            .iter()
            .all(|entry| entry.state != Disposition::Delete));
        assert!(plan
            .files
            .iter()
            .any(|entry| entry.file.name == "unknown.log" && entry.protected_hit));
        Ok(())
    }

    #[test]
    fn cleanup_receiver_refusal_precedes_every_deletion_then_recovers(
    ) -> Result<(), Box<dyn StdError>> {
        let directory = env::temp_dir().join(format!("ng-owned-cleanup-{}", Uuid::new_v4()));
        fs::create_dir(&directory)?;
        for (index, name) in ["a.log", "b.log"].into_iter().enumerate() {
            let file = File::create(directory.join(name))?;
            file.set_len(5)?;
            file.set_times(
                FileTimes::new()
                    .set_modified(SystemTime::now() - Duration::from_secs(900 - index as u64)),
            )?;
        }
        let settings = worker_settings()?;
        let mut output = settings.logging.output.get();
        output.file.dir = directory.to_string_lossy().into_owned();
        output.file.rotation.max_files = 1;
        output.file.retention.max_days = 0;
        output.file.retention.max_total_size_mb = 0;
        settings.logging.output.set(output);
        let original = ByteBudget::try_new(1024 * 1024)?;
        let held = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or(IoError::from(StdErrorKind::OutOfMemory))?;
        assert!(
            matches!(cleanup_logs_once(&settings, false, &original, |_, _| Ok(())), Err(NGError::IoError(error)) if error.kind() == StdErrorKind::OutOfMemory)
        );
        drop(held);
        assert!(
            matches!(cleanup_logs_once(&settings, false, &original, |_, _| Err::<(), _>(StdErrorKind::OutOfMemory.into())), Err(NGError::IoError(error)) if error.kind() == StdErrorKind::OutOfMemory)
        );
        assert!(directory.join("a.log").is_file() && directory.join("b.log").is_file());
        assert_eq!(original.used_bytes(), 24);
        let (preview, ()) = cleanup_logs_once(&settings, true, &original, |_, _| Ok(()))?;
        assert_eq!(preview.deleted.len(), 1);
        assert_eq!(preview.freed_bytes, 5);
        assert!(directory.join("a.log").is_file());
        drop(preview);
        let (report, ()) = cleanup_logs_once(&settings, false, &original, |_, _| Ok(()))?;
        assert_eq!(report.deleted.len(), 1);
        assert_eq!(report.deleted[0].name, "a.log");
        assert!(!directory.join("a.log").exists() && directory.join("b.log").is_file());
        assert!(original.used_bytes() > 24);
        drop(report);
        assert_eq!(original.used_bytes(), 24);
        fs::remove_dir_all(directory)?;
        Ok(())
    }

    /// Test input disables real file deletion while keeping the actual loop owner.
    fn worker_settings() -> NGResult<Settings> {
        let settings = Settings::new(
            env::temp_dir()
                .join(format!("ng-cleanup-worker-{}.toml", Uuid::new_v4()))
                .to_string_lossy()
                .into_owned(),
        )?;
        let mut policy = settings.logging.cleanup.get();
        policy.enabled = false;
        settings.logging.cleanup.set(policy);
        Ok(settings)
    }

    /// Domain refusal precedes task creation and the original quota can recover.
    #[test]
    fn cleanup_start_refuses_wrong_runtime_and_full_quota_then_recovers() -> NGResult<()> {
        let budget = ByteBudget::try_new(1024 * 1024)?;
        let owner =
            RuntimeOwner::build(Builder::new_current_thread().enable_all(), budget.clone())?;
        let execution = owner.context();
        let settings = worker_settings()?;
        let shutdown = Cancellation::scope(None, budget.clone())?;
        shutdown.cancel();
        assert!(
            matches!(CleanupWorker::start(settings.clone(), shutdown.clone(), execution), Err(NGError::IoError(error)) if error.kind()==StdErrorKind::NotConnected)
        );
        let ordinary = Builder::new_current_thread().enable_all().build()?;
        {
            let _entered = ordinary.enter();
            assert!(
                matches!(CleanupWorker::start(settings.clone(), shutdown.clone(), execution), Err(NGError::IoError(error)) if error.kind()==StdErrorKind::InvalidInput)
            );
        }
        drop(ordinary);
        owner.runtime().block_on(async {
            let held = budget.reserve(budget.limit()-budget.used_bytes()).ok_or(NGError::ServiceUnavailable)?;
            assert!(matches!(CleanupWorker::start(settings.clone(), shutdown.clone(), execution), Err(NGError::IoError(error)) if error.kind()==StdErrorKind::OutOfMemory));
            drop(held);
            let worker = CleanupWorker::start(settings, shutdown.clone(), execution)?;
            worker.stop().await?;
            worker.stop().await?;
            assert!(worker.completion.lock().await.task.is_none());
            Ok::<(), NGError>(())
        })?;
        drop(shutdown);
        drop(owner);
        assert_eq!(budget.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }

    /// Removing a stop waiter retains the actual join and cancellation drains it once.
    #[test]
    fn abandoned_cleanup_stop_keeps_task_until_original_cancellation() -> NGResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let (runtime, execution): (Runtime, RuntimeContext) =
            RuntimeOwner::build(Builder::new_current_thread().enable_all(), budget.clone())?.into();
        let shutdown = Cancellation::scope(None, budget.clone())?;
        runtime.block_on(async {
            let worker = CleanupWorker::start(worker_settings()?, shutdown.clone(), &execution)?;
            assert!(time::timeout(Duration::from_millis(5), worker.stop())
                .await
                .is_err());
            assert!(worker
                .completion
                .lock()
                .await
                .task
                .as_ref()
                .is_some_and(|task| !task.is_finished()));
            shutdown.cancel();
            worker.stop().await?;
            worker.stop().await?;
            assert!(worker.completion.lock().await.task.is_none());
            Ok::<(), NGError>(())
        })?;
        drop(shutdown);
        drop(runtime);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// Real join panic evidence survives full quota, repeated wait and last alias.
    #[test]
    fn cleanup_join_failure_uses_preadmitted_evidence_through_last_alias(
    ) -> Result<(), Box<dyn StdError>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let runtime = Builder::new_current_thread().enable_all().build()?;
        runtime.block_on(async {
            let failure = ProcessFailure::new(&budget)?;
            let future = AdmittedFuture::new(&budget, || async { panic!("controlled cleanup join failure"); })
                .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
            let task = runtime.handle().spawn(future);
            while !task.is_finished() { tokio_task::yield_now().await; }
            let worker = CleanupWorker { completion: Mutex::new(CleanupCompletion { task: Some(task), failed: false }), failure };
            let held = budget.reserve(budget.limit() - budget.used_bytes()).ok_or("cannot fill original quota")?;
            let first = match worker.stop().await { Err(NGError::Process(failure)) => failure, other => return Err(format!("typed cleanup join failure missing: {other:?}").into()) };
            let again = match worker.stop().await { Err(NGError::Process(failure)) => failure, other => return Err(format!("repeated cleanup failure missing: {other:?}").into()) };
            assert!(ptr::eq(StdError::source(&first).ok_or("first source missing")?, StdError::source(&again).ok_or("repeated source missing")?));
            assert!(matches!(StdError::source(&first).and_then(|cause| cause.downcast_ref::<NGError>()), Some(NGError::JoinError(error)) if error.is_panic()));
            drop(held);
            drop(worker);
            let retained = budget.used_bytes();
            drop(first);
            assert_eq!(budget.used_bytes(), retained);
            drop(again);
            assert!(budget.used_bytes() < retained);
            Ok::<(), Box<dyn StdError>>(())
        })?;
        drop(runtime);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
