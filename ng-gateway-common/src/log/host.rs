//! Host-side logging subscriber installation (console + rolling file).
//!
//! This module is the single source of truth for the host process logging setup.
//! It installs a `tracing_subscriber` with:
//! - Console output
//! - Rolling file output

use super::{
    control::LogControlRuntime,
    files::FileWorker,
    span_ext::{AppIdExt, AppIdLayer, ChannelIdExt, ChannelIdLayer},
    split_file::{LogRouteExtractorLayer, SplitFileLayer},
};
use arc_swap::ArcSwapOption;
use ng_gateway_domain::{
    domain::system_settings::LogLevel,
    error::{NGError, NGResult},
    lifecycle::installation::RuntimePaths,
    ports::logging::HostLogging,
    settings::{FileLogLimits, LoggingOutput},
};
use ng_gateway_runtime::admission::ByteBudget;
use oneshot::Receiver;
use parking_lot::Mutex;
use std::{
    io::{self, Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Arc, OnceLock,
    },
};
use tokio::sync::{oneshot, OnceCell};
use tracing::{
    subscriber::{set_global_default, Interest},
    Event, Level, Metadata, Subscriber,
};
use tracing_subscriber::{
    fmt,
    layer::{Context as FilterContext, Filter, SubscriberExt},
    registry::LookupSpan,
    Layer,
};

struct ActiveRun {
    control: Arc<LogControlRuntime>,
    file: ArcSwapOption<SplitFileLayer>,
}

/// Retain the unpublished layer until the file worker validates its policy.
struct PreparedFileOutput {
    layer: Arc<SplitFileLayer>,
    verified: Receiver<StdResult<()>>,
}
static ACTIVE: ArcSwapOption<ActiveRun> = ArcSwapOption::const_empty();
static PROCESS_SUBSCRIBER: Mutex<bool> = Mutex::new(false);

pub(super) fn current_control() -> Option<Arc<LogControlRuntime>> {
    ACTIVE.load().as_ref().map(|run| Arc::clone(&run.control))
}

struct FileDispatch;
impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for FileDispatch {
    fn on_event(&self, event: &Event<'_>, ctx: FilterContext<'_, S>) {
        if let Some(run) = ACTIVE.load().as_ref() {
            if let Some(file) = run.file.load().as_ref() {
                file.on_event(event, ctx);
            }
        }
    }
}
#[derive(Clone, Copy)]
struct LogFilter;
impl<S> Filter<S> for LogFilter
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn enabled(&self, metadata: &Metadata<'_>, ctx: &FilterContext<'_, S>) -> bool {
        // Baseline (used when log control runtime isn't available).
        let run = ACTIVE.load();
        let Some(run) = run.as_ref() else {
            return false;
        };
        let mut effective: Level;

        // Semantics:
        // - Global effective level comes from the override manager (baseline + global overrides).
        // - If a per-channel override exists, it **overrides** the global level for that channel
        //   (it can both raise and lower verbosity).
        {
            let overrides = run.control.overrides();
            effective = overrides.effective_global_level().into();

            if let Some(span) = ctx.lookup_current() {
                // Scope `Extensions` borrow to avoid holding it across this block.
                let channel_id = {
                    let exts = span.extensions();
                    exts.get::<ChannelIdExt>().and_then(|e| e.0)
                };
                if let Some(channel_id) = channel_id {
                    effective = overrides.effective_channel_level(channel_id).into();
                } else {
                    // If no channel scope applies, fall back to app scope.
                    let app_id = {
                        let exts = span.extensions();
                        exts.get::<AppIdExt>().and_then(|e| e.0)
                    };
                    if let Some(app_id) = app_id {
                        effective = overrides.effective_app_level(app_id).into();
                    }
                }
            }
        }

        metadata.level() <= &effective
    }

    fn callsite_enabled(&self, _metadata: &'static Metadata<'static>) -> Interest {
        // Always allow dynamic decision at runtime.
        Interest::sometimes()
    }
}

/// Own one installed logging generation. The process dispatcher holds only the currently admitted run.
pub struct Logger {
    paths: RuntimePaths,
    level: Arc<AtomicU8>,
    limits: FileLogLimits,
    original: ByteBudget,
    run: OnceLock<Arc<ActiveRun>>,
    worker: Mutex<Option<Arc<FileWorker>>>,
    sealed: AtomicBool,
    retirement: OnceCell<Result<bool, Arc<IoError>>>,
}
impl Logger {
    pub fn new(
        level: Option<Level>,
        paths: RuntimePaths,
        limits: FileLogLimits,
        original: &ByteBudget,
    ) -> Self {
        Self {
            paths,
            level: Arc::new(AtomicU8::new(
                LogLevel::from(level.unwrap_or(Level::INFO)).into(),
            )),
            limits,
            original: original.clone(),
            run: OnceLock::new(),
            worker: Mutex::new(None),
            sealed: AtomicBool::new(false),
            retirement: OnceCell::new(),
        }
    }

    /// True while this generation has an installed file-output policy.
    pub fn file_enabled(&self) -> bool {
        self.run.get().is_some_and(|r| r.file.load().is_some())
    }

    fn prepare_files(&self, output: &LoggingOutput) -> NGResult<Option<PreparedFileOutput>> {
        if !output.file.enabled {
            return Ok(None);
        }
        if output.file.rotation.max_files == 0 || output.file.rotation.max_files > 1024 {
            return Err(NGError::ConfigurationError(
                "logging rotation max_files must be between 1 and 1024".into(),
            ));
        }
        let mut slot = self.worker.lock();
        if self.sealed.load(Ordering::Acquire) {
            return Err(IoError::from(StdErrorKind::BrokenPipe).into());
        }
        if slot.is_none() {
            *slot = Some(FileWorker::new(self.limits, &self.original)?);
        }
        let writer = slot
            .as_ref()
            .ok_or_else(|| IoError::from(StdErrorKind::BrokenPipe))?;
        let (policy, verified) = writer.verify(
            self.paths.resolve(&output.file.dir),
            output.file.rotation.clone(),
        )?;
        Ok(Some(PreparedFileOutput {
            layer: Arc::new(SplitFileLayer::new(
                Arc::clone(writer),
                policy,
                output.format.clone(),
                output.include_span_fields,
            )),
            verified,
        }))
    }

    /// Install the permanent tracing dispatch once and attach this run only after actual file verification.
    pub async fn initialize(
        &self,
        output: &LoggingOutput,
        control: Arc<LogControlRuntime>,
    ) -> NGResult<()> {
        let file = match self.prepare_files(output)? {
            None => None,
            Some(PreparedFileOutput { layer, verified }) => {
                verified.await.map_err(IoError::other)??;
                Some(layer)
            }
        };
        let mut installed = PROCESS_SUBSCRIBER.lock();
        if ACTIVE.load().is_some() {
            return Err(NGError::InvalidStateError(
                "another logging run is active".into(),
            ));
        }
        if !*installed {
            #[cfg(debug_assertions)]
            let console = fmt::layer()
                .pretty()
                .with_writer(io::stdout)
                .with_file(true)
                .with_line_number(true);
            #[cfg(not(debug_assertions))]
            let console = fmt::layer()
                .with_writer(io::stdout)
                .with_file(false)
                .with_line_number(false);
            let subscriber = tracing_subscriber::registry()
                .with(ChannelIdLayer)
                .with(AppIdLayer)
                .with(LogRouteExtractorLayer)
                .with(console.with_filter(LogFilter))
                .with(FileDispatch.with_filter(LogFilter));
            set_global_default(subscriber).map_err(|_| {
                NGError::InvalidStateError(
                    "the process tracing subscriber belongs to another owner".into(),
                )
            })?;
            *installed = true;
        }
        control
            .overrides()
            .set_base_level(LogLevel::from(self.level.load(Ordering::Relaxed)));
        let run = Arc::new(ActiveRun {
            control,
            file: ArcSwapOption::new(file),
        });
        self.run.set(Arc::clone(&run)).map_err(|_| {
            NGError::InvalidStateError("logging generation already initialized".into())
        })?;
        ACTIVE.store(Some(run));
        Ok(())
    }
    /// Close file admission and release this generation's registration. Return true if a file
    /// worker had to be joined, including after a configuration change disabled its output.
    pub async fn retire(&self) -> NGResult<bool> {
        let result = self
            .retirement
            .get_or_init(|| async {
                self.sealed.store(true, Ordering::Release);
                if let Some(run) = self.run.get() {
                    run.file.store(None);
                }
                let worker = self.worker.lock().clone();
                let result = if let Some(worker) = worker {
                    worker.close();
                    let result = worker.join().await.map_err(Arc::new);
                    let refused = worker.refused();
                    if refused != 0 {
                        tracing::warn!(refused, "Host file records refused by output admission");
                    }
                    self.worker.lock().take();
                    result.map(|()| true)
                } else {
                    Ok(false)
                };
                let _guard = PROCESS_SUBSCRIBER.lock();
                if self.run.get().is_some_and(|run| {
                    ACTIVE
                        .load()
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, run))
                }) {
                    ACTIVE.store(None);
                }
                result
            })
            .await;
        result
            .as_ref()
            .copied()
            .map_err(|error| IoError::new(error.kind(), Arc::clone(error)).into())
    }
}
impl HostLogging for Logger {
    fn baseline(&self) -> LogLevel {
        LogLevel::from(self.level.load(Ordering::Relaxed))
    }
    fn set_level(&self, level: LogLevel) {
        self.level.store(level.into(), Ordering::Relaxed);
        if let Some(run) = self.run.get() {
            run.control.overrides().set_base_level(level);
        }
    }
    fn reload_output(&self, output: &LoggingOutput) -> NGResult<()> {
        let run = self
            .run
            .get()
            .ok_or_else(|| NGError::InvalidStateError("logging output is uninstalled".into()))?;
        let next = match self.prepare_files(output)? {
            None => None,
            Some(PreparedFileOutput { layer, verified }) => {
                verified.blocking_recv().map_err(IoError::other)??;
                Some(layer)
            }
        };
        let guard = self.worker.lock();
        if self.sealed.load(Ordering::Acquire) {
            return Err(IoError::from(StdErrorKind::BrokenPipe).into());
        }
        run.file.store(next);
        let worker = guard.clone();
        drop(guard);
        if let Some(worker) = worker {
            worker.flush()?;
        }
        Ok(())
    }
}
