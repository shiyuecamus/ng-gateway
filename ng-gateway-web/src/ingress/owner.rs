//! One Web lifecycle for original-domain HTTP arrivals and native task retirement.
#![forbid(unsafe_code)]

use chrono::Utc;
use maitake_sync::{blocking::Mutex as InlineMutex, spin::Spinlock};
use ng_gateway_models::{
    domain::resource_quota::{
        web_http_ingress::{
            HttpIngressQuotaSnapshot, HttpIngressQuotaSource, QuotaManagementSnapshot,
            QuotaManagementSource,
        },
        QuotaAmount, QuotaUsage,
    },
    lifecycle::StartupContext,
    web::input::{RequestInput, RequestOrigin},
};
use ng_gateway_runtime::{
    admission::{
        blocking::{BlockingCompletion, BlockingJob, BlockingWork, WorkOwner},
        future::AdmittedFuture,
        output::{Output, OutputOwner},
        task::TaskSet,
        ByteBudget,
    },
    allocation::Shared,
    cancellation::Cancellation,
    execution::RuntimeContext,
};
use std::{
    fmt,
    future::{poll_fn, Future},
    io,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        OnceLock,
    },
    task::Context,
    time::{Duration, Instant},
};
use tokio::{
    runtime::{Handle, PreparedBlockingTask},
    sync::{oneshot, Notify},
};
use uuid::Uuid;

#[derive(Default)]
struct Measurements {
    request_peak: AtomicUsize,
    native_peak: AtomicUsize,
    request_refused: AtomicU64,
    arrival_backing_refused: AtomicU64,
    native_refused: AtomicU64,
    json_bytes_refused: AtomicU64,
    json_deadline_refused: AtomicU64,
    json_capacity_refused: AtomicU64,
    quota_backing_peak: AtomicUsize,
    quota_source_backing_refused: AtomicU64,
    quota_source_handoffs: AtomicU64,
}

fn record_peak(peak: &AtomicUsize, value: usize) {
    if value > peak.load(Ordering::Relaxed) {
        peak.fetch_max(value, Ordering::Relaxed);
    }
}

fn record_refusal(counter: &AtomicU64) {
    let _ = counter.try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
        Some(value.saturating_add(1))
    });
}

/// Existing Web ownership retains every accepted native join before database retirement.
pub(crate) struct Owner {
    owner_id: Uuid,
    created_at: Instant,
    management_policy: OnceLock<super::JsonPolicy>,
    measured: Measurements,
    original: ByteBudget,
    runtime: Handle,
    process: Cancellation,
    maximum: usize,
    active: AtomicUsize,
    native_maximum: usize,
    native_active: AtomicUsize,
    stopping: AtomicBool,
    retired: AtomicBool,
    failed: AtomicBool,
    tasks: InlineMutex<TaskSet<()>, Spinlock>,
    stopped: Notify,
    drained: Notify,
}

/// Native startup uses the original activation witnesses, never a fabricated HTTP arrival.
enum NativeStage {
    Request {
        origin: Shared<Origin>,
        direction: Direction,
    },
    Startup(StartupContext),
}

impl NativeStage {
    fn check(&self) -> io::Result<()> {
        match self {
            Self::Request { origin, direction } => origin.check_for(*direction),
            Self::Startup(startup) => {
                if startup.cancellation.is_cancelled() {
                    return Err(io::ErrorKind::ConnectionAborted.into());
                }
                if Instant::now() >= startup.deadline {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                Ok(())
            }
        }
    }
    fn check_publication(&self) -> io::Result<()> {
        match self {
            Self::Startup(_) => self.check(),
            Self::Request { .. } => Ok(()),
        }
    }
    fn is_admitted_by(&self, original: &ByteBudget) -> bool {
        match self {
            Self::Request { origin, .. } => origin.allocation_budget().is_same_domain(original),
            Self::Startup(_) => true,
        }
    }
}

impl Owner {
    /// Borrow this HTTP owner's actual admission domain without starting a request.
    pub(crate) fn allocation_budget(&self) -> &ByteBudget {
        &self.original
    }

    /// Allocate a bounded registry in the actual process domain before activation.
    pub(crate) fn new(
        execution: RuntimeContext,
        process: Cancellation,
        maximum: usize,
        native_maximum: usize,
    ) -> io::Result<Shared<Self>> {
        execution.check_image()?;
        Self::new_in_domain(
            execution.handle().clone(),
            process,
            execution.allocation_budget().clone(),
            maximum,
            native_maximum,
        )
    }

    /// Keep quota reads and repair independent of ordinary HTTP allocation saturation.
    pub(crate) fn new_quota_management(
        execution: &RuntimeContext,
        process: Cancellation,
    ) -> io::Result<Shared<Self>> {
        execution.ensure_current()?;
        // Admit one complete original TOML operation and the actual request/reply
        // work of two management arrivals; Web JSON already has a 1 MiB per-input ceiling.
        const BACKING: usize =
            ng_gateway_common::settings::resource_quotas::SOURCE_OBSERVATION_RESERVATION_BYTES
                + 4 * 1024 * 1024;
        Self::new_in_domain(
            execution.handle().clone(),
            process,
            ByteBudget::try_new(BACKING)?,
            2,
            1,
        )
    }

    fn new_in_domain(
        runtime: Handle,
        process: Cancellation,
        original: ByteBudget,
        maximum: usize,
        native_maximum: usize,
    ) -> io::Result<Shared<Self>> {
        if maximum == 0 || native_maximum == 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let capacity = maximum
            .checked_add(native_maximum)
            .ok_or(io::ErrorKind::OutOfMemory)?;
        let tasks = TaskSet::new(&original, capacity)?;
        Shared::try_new(&original.clone(), move || Self {
            owner_id: Uuid::new_v4(),
            created_at: Instant::now(),
            management_policy: OnceLock::new(),
            measured: Measurements::default(),
            original,
            runtime,
            process,
            maximum,
            active: AtomicUsize::new(0),
            native_maximum,
            native_active: AtomicUsize::new(0),
            stopping: AtomicBool::new(false),
            retired: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            tasks: InlineMutex::new_with_raw_mutex(tasks, Spinlock::new()),
            stopped: Notify::new(),
            drained: Notify::new(),
        })
    }

    /// Bind the immutable ordinary JSON policy also installed in the listener factory.
    pub(crate) fn bind_management_policy(&self, policy: super::JsonPolicy) -> io::Result<()> {
        self.management_policy.set(policy).map_err(|_| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "HTTP management policy already installed",
            )
        })
    }

    fn stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire) || self.process.is_cancelled()
    }

    fn check(&self) -> io::Result<()> {
        if self.stopping() || self.failed.load(Ordering::Acquire) {
            Err(io::ErrorKind::BrokenPipe.into())
        } else {
            Ok(())
        }
    }

    /// Count admission precedes the actual arrival-state allocation and body factory.
    pub(crate) fn arrive(this: &Shared<Self>, received_at: Instant) -> io::Result<Shared<Origin>> {
        this.check()?;
        let previous = this
            .active
            .try_update(Ordering::AcqRel, Ordering::Acquire, |active| {
                active.checked_add(1).filter(|next| *next <= this.maximum)
            })
            .inspect_err(|_| record_refusal(&this.measured.request_refused))
            .map_err(|_| io::ErrorKind::WouldBlock)?;
        record_peak(&this.measured.request_peak, previous + 1);
        let slot = ArrivalSlot(this.clone());
        Shared::try_new(&this.original, move || Origin {
            slot,
            received_at,
            read_deadline: OnceLock::new(),
            input_cancelled: AtomicBool::new(false),
            output_cancelled: AtomicBool::new(false),
            work_active: AtomicBool::new(false),
        })
        .inspect_err(|_| record_refusal(&this.measured.arrival_backing_refused))
    }

    /// Stop admitting work and wake pending output checks without aborting real joins.
    pub(crate) fn begin_stop(&self) {
        self.stopping.store(true, Ordering::Release);
        self.stopped.notify_waiters();
    }

    /// Database retirement follows actual joins and final arrival ownership.
    pub(crate) fn is_retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
    }

    /// A cancelled waiter leaves actual task handles and all request slots owned.
    pub(crate) async fn stop(&self) -> io::Result<()> {
        self.begin_stop();
        // Every poll registers the actual stop waker, then releases the registry.
        // Accepted business work may still finish or reject its native child registration.
        while let Some(result) = poll_fn(|context| self.tasks.lock().poll_join_next(context)).await
        {
            if let Err(error) = result {
                tracing::error!(
                    panicked = error.is_panic(),
                    cancelled = error.is_cancelled(),
                    "HTTP actual work owner failed"
                );
                self.failed.store(true, Ordering::Release);
            }
        }
        self.tasks.lock().close()?;
        loop {
            let notified = self.drained.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.active.load(Ordering::Acquire) == 0
                && self.native_active.load(Ordering::Acquire) == 0
            {
                break;
            }
            notified.await;
        }
        self.retired.store(true, Ordering::Release);
        if self.failed.load(Ordering::Acquire) {
            Err(io::ErrorKind::Other.into())
        } else {
            Ok(())
        }
    }

    /// Startup shares this owner's existing native slots, runtime, registry and real join barrier.
    /// The original deadline/cancellation fence submission and publication independently of a waiter.
    pub(crate) async fn startup_native<T, F>(
        this: &Shared<Self>,
        startup: StartupContext,
        make: F,
    ) -> io::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(StartupContext, Handle) -> io::Result<T> + Send + 'static,
    {
        this.check()?;
        NativeStage::Startup(startup.clone()).check()?;
        let witness = startup.clone();
        let runtime = this.runtime.clone();
        let (work, result) = BlockingWork::new(&this.original, move || {
            move || {
                NativeStage::Startup(witness.clone()).check()?;
                make(witness, runtime)
            }
        })?;
        Self::spawn(this, NativeStage::Startup(startup), work)?.await?;
        result.await
    }

    /// Bind genuine activation data to this host without fabricating an HTTP arrival or slot.
    /// The initializer's native callback must have retired before this input starts a new read.
    pub(crate) fn startup_input(
        this: &Shared<Self>,
        startup: StartupContext,
    ) -> io::Result<RequestInput<()>> {
        this.check()?;
        NativeStage::Startup(startup.clone()).check()?;
        let deadline = startup.deadline;
        let owner = this.clone();
        let witness = startup.clone();
        let revoked = AdmittedFuture::new(&this.original, move || async move {
            tokio::select! {
                biased;
                _ = owner.process.cancelled() => {}
                _ = owner.stopped.notified() => {}
                _ = witness.cancellation.cancelled() => {}
                _ = tokio::time::sleep_until(witness.deadline.into()) => {}
            }
        })
        .ok_or(io::ErrorKind::OutOfMemory)?;
        let output = Output::new(StartupOutput {
            owner: this.clone(),
            startup,
            abandoned: AtomicBool::new(false),
            revoked: InlineMutex::new_with_raw_mutex(Some(revoked), Spinlock::new()),
        })?;
        let origin = Shared::try_new(&this.original, move || StartupInputOrigin {
            output,
            entered_at: Instant::now(),
            deadline,
        })?;
        let origin = Shared::map(origin, |origin| origin as &dyn RequestOrigin);
        RequestInput::new(origin, || {
            Ok((
                (),
                ng_gateway_runtime::admission::ByteLease::new(this.original.clone()),
            ))
        })
    }

    /// Register one bounded native stage with the same Web shutdown owner.
    fn spawn(
        this: &Shared<Self>,
        stage: NativeStage,
        work: BlockingWork,
    ) -> io::Result<AdmittedFuture<'static, io::Result<()>>> {
        stage.check()?;
        if !work.is_admitted_by(&this.original) || !stage.is_admitted_by(&this.original) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let previous = this
            .native_active
            .try_update(Ordering::AcqRel, Ordering::Acquire, |active| {
                active
                    .checked_add(1)
                    .filter(|next| *next <= this.native_maximum)
            })
            .inspect_err(|_| record_refusal(&this.measured.native_refused))
            .map_err(|_| io::ErrorKind::WouldBlock)?;
        record_peak(&this.measured.native_peak, previous + 1);
        let permit = NativeSlot(this.clone());
        let (job, completed): (BlockingJob, BlockingCompletion) = work.into();
        let work = WorkOwner::new(job, (stage, permit));
        let owner = this.clone();
        AdmittedFuture::new(&this.original, move || async move {
            work.retained().0.check()?;
            let mut tasks = owner.tasks.lock();
            owner.check()?;
            while let Some(result) = tasks.try_join_next() {
                if let Err(error) = result {
                    tracing::error!(
                        panicked = error.is_panic(),
                        cancelled = error.is_cancelled(),
                        "HTTP native join owner failed"
                    );
                    owner.failed.store(true, Ordering::Release);
                }
            }
            owner.check()?;
            let worker_owner = owner.clone();
            tasks.try_spawn_on(&owner.runtime, move || async move {
                let native = PreparedBlockingTask::new(&worker_owner.runtime, move || work.run())
                    .try_spawn();
                match native {
                    Ok(native) => match native.await {
                        Ok((stage, permit)) => {
                            drop(permit);
                            match stage.check_publication() {
                                Ok(()) => completed.finish(),
                                Err(error) => completed.reject(error),
                            }
                            drop(stage);
                        }
                        Err(error) => {
                            tracing::error!(
                                panicked = error.is_panic(),
                                cancelled = error.is_cancelled(),
                                "HTTP native callback failed"
                            );
                            worker_owner.failed.store(true, Ordering::Release);
                            completed.reject(io::ErrorKind::Other.into());
                        }
                    },
                    Err((error, refused)) => {
                        drop(refused);
                        completed.reject(error);
                    }
                }
            })?;
            Ok(())
        })
        .ok_or_else(|| io::ErrorKind::OutOfMemory.into())
    }
}

/// Only actual arrival ownership changes the original request count.
impl HttpIngressQuotaSource for Owner {
    fn sample_http_ingress(&self) -> Option<HttpIngressQuotaSnapshot> {
        let policy = self.management_policy.get()?;
        let usage = |limit: usize, active: &AtomicUsize, peak: &AtomicUsize| {
            let used = active.load(Ordering::Acquire);
            QuotaUsage {
                limit: limit.into(),
                used: used.into(),
                peak: peak.load(Ordering::Relaxed).max(used).into(),
                available: limit.saturating_sub(used).into(),
            }
        };
        let refusals = |counter: &AtomicU64| QuotaAmount(counter.load(Ordering::Relaxed));
        Some(HttpIngressQuotaSnapshot {
            owner_id: self.owner_id,
            policy_revision: QuotaAmount(1),
            sampled_at: Utc::now(),
            accepting: self.check().is_ok(),
            requests: usage(self.maximum, &self.active, &self.measured.request_peak),
            native_work: usage(
                self.native_maximum,
                &self.native_active,
                &self.measured.native_peak,
            ),
            management_json_bytes: policy.max_bytes.into(),
            json_body_timeout_ms: QuotaAmount(u64::try_from(policy.read_timeout.as_millis()).ok()?),
            refused_request_slots: refusals(&self.measured.request_refused),
            refused_arrival_backing: refusals(&self.measured.arrival_backing_refused),
            refused_native_slots: refusals(&self.measured.native_refused),
            refused_json_bytes: refusals(&self.measured.json_bytes_refused),
            refused_json_deadline: refusals(&self.measured.json_deadline_refused),
            refused_json_capacity: refusals(&self.measured.json_capacity_refused),
        })
    }
}

impl QuotaManagementSource for Owner {
    fn owns_request_origin(&self, origin: &dyn RequestOrigin) -> bool {
        self.original.is_same_domain(origin.allocation_budget()) && self.check().is_ok()
    }

    fn sample_quota_management(&self) -> Option<QuotaManagementSnapshot> {
        let ingress = self.sample_http_ingress()?;
        let used = self.original.used_bytes();
        let limit = self.original.limit();
        record_peak(&self.measured.quota_backing_peak, used);
        Some(QuotaManagementSnapshot {
            ingress,
            owner_uptime_ms: QuotaAmount(
                u64::try_from(self.created_at.elapsed().as_millis()).unwrap_or(u64::MAX),
            ),
            successful_source_handoffs: QuotaAmount(
                self.measured.quota_source_handoffs.load(Ordering::Relaxed),
            ),
            backing: QuotaUsage {
                limit: limit.into(),
                used: used.into(),
                peak: used
                    .max(self.measured.quota_backing_peak.load(Ordering::Relaxed))
                    .into(),
                available: limit.saturating_sub(used).into(),
            },
            refused_source_backing: QuotaAmount(
                self.measured
                    .quota_source_backing_refused
                    .load(Ordering::Relaxed),
            ),
        })
    }
}

struct ArrivalSlot(Shared<Owner>);

impl Drop for ArrivalSlot {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::AcqRel);
        self.0.drained.notify_waiters();
    }
}

/// The request's actual business tier retires after its accepted future and typed result.
struct WorkSlot(Shared<Origin>);
impl Drop for WorkSlot {
    fn drop(&mut self) {
        self.0.work_active.store(false, Ordering::Release);
    }
}

/// The native stage ends after the real runtime join or a proven factory refusal.
struct NativeSlot(Shared<Owner>);

impl Drop for NativeSlot {
    fn drop(&mut self) {
        self.0.native_active.fetch_sub(1, Ordering::AcqRel);
        self.0.drained.notify_waiters();
    }
}

/// Stable arrival state is shared with accepted work, independent of HTTP waiting.
pub(crate) struct Origin {
    slot: ArrivalSlot,
    received_at: Instant,
    read_deadline: OnceLock<Instant>,
    input_cancelled: AtomicBool,
    output_cancelled: AtomicBool,
    /// One actual business tier per admitted original request, not a separate quota root.
    work_active: AtomicBool,
}

impl Origin {
    /// The accepted typed business task retains input and both outcomes independently of HTTP.
    pub(crate) async fn run_input<T, U, Make, Work>(
        this: &Shared<Self>,
        input: RequestInput<T>,
        make: Make,
    ) -> RequestInput<io::Result<U>>
    where
        T: Send + 'static,
        U: Send + 'static,
        Make: FnOnce(T, RequestInput<()>) -> Work + Send + 'static,
        Work: Future<Output = U> + Send + 'static,
    {
        let failed = input.context();
        if !input
            .origin()
            .allocation_budget()
            .is_same_domain(this.allocation_budget())
            || input.check().is_err()
            || this.check_for(Direction::Output).is_err()
        {
            return input.map(|_| Err(io::ErrorKind::BrokenPipe.into()));
        }
        if this
            .work_active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return input.map(|_| Err(io::ErrorKind::WouldBlock.into()));
        }
        let slot = WorkSlot(this.clone());
        let (reply, receive) = oneshot::channel();
        {
            let owner = &this.slot.0;
            let mut tasks = owner.tasks.lock();
            while let Some(result) = tasks.try_join_next() {
                if let Err(error) = result {
                    tracing::error!(
                        panicked = error.is_panic(),
                        cancelled = error.is_cancelled(),
                        "HTTP business work failed"
                    );
                    owner.failed.store(true, Ordering::Release);
                }
            }
            if let Err(error) = owner.check() {
                return input.map(|_| Err(error));
            }
            let context = input.context();
            if let Err(error) = tasks.try_spawn_on(&owner.runtime, move || async move {
                let result = input.then(|value| make(value, context)).await.map(Ok);
                drop(reply.send(result));
                drop(slot);
            }) {
                return failed.map(|()| Err(error));
            }
        }
        match receive.await {
            Ok(result) => result,
            Err(_) => failed.map(|()| Err(io::ErrorKind::Other.into())),
        }
    }

    /// Blocking ZIP and persistence work enter this same original host runtime.
    pub(crate) fn runtime(&self) -> &Handle {
        &self.slot.0.runtime
    }

    /// A nested extractor may verify the original read deadline, never renew it.
    pub(crate) fn bind_read_deadline(&self, deadline: Instant) -> io::Result<()> {
        if self.read_deadline.set(deadline).is_err() && self.read_deadline.get() != Some(&deadline)
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.check_for(Direction::Input)
    }

    /// Preserve the same admitted allocation while exposing the business origin view.
    pub(crate) fn business(this: &Shared<Self>) -> io::Result<Shared<dyn RequestOrigin>> {
        let view = Shared::try_new(this.allocation_budget(), || BusinessOrigin(this.clone()))?;
        Ok(Shared::map(view, |origin| origin as &dyn RequestOrigin))
    }

    /// Construct a checked native output adapter before codec or serializer allocation.
    pub(crate) fn output(this: &Shared<Self>, direction: Direction) -> io::Result<Output> {
        this.check_for(direction)?;
        let origin = this.clone();
        let budget = this.allocation_budget().clone();
        let watched = this.clone();
        let owner = this.slot.0.clone();
        let revoked = AdmittedFuture::new(&budget, move || async move {
            // Only input production belongs to the captured body-reading clock.
            // Accepted business and output retain their original service clocks.
            let deadline = match direction {
                Direction::Input => watched.read_deadline(),
                Direction::Output => None,
            };
            if let Some(deadline) = deadline {
                tokio::select! {
                    biased;
                    _ = owner.process.cancelled() => {}
                    _ = owner.stopped.notified() => {}
                    _ = tokio::time::sleep_until(deadline.into()) => {}
                }
            } else {
                tokio::select! {
                    biased;
                    _ = owner.process.cancelled() => {}
                    _ = owner.stopped.notified() => {}
                }
            }
        })
        .ok_or(io::ErrorKind::OutOfMemory)?;
        Output::new(BodyOutput {
            revoked: InlineMutex::new_with_raw_mutex(Some(revoked), Spinlock::new()),
            origin,
            direction,
        })
    }

    /// A successful upgrade retains the original slot through actual transport retirement.
    pub(crate) fn upgrade_output(this: &Shared<Self>, timeout: Duration) -> io::Result<Upgrade> {
        this.check_for(Direction::Output)?;
        let original = this.allocation_budget();
        let drain = Shared::try_new(original, || UpgradeDrain {
            started: OnceLock::new(),
            timeout,
        })?;
        let watched = drain.clone();
        let owner = this.slot.0.clone();
        let process = owner.process.clone();
        let expiry = AdmittedFuture::new(original, move || async move {
            let notified = owner.stopped.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !owner.stopping() {
                tokio::select! {
                    biased;
                    _ = owner.process.cancelled() => {}
                    _ = &mut notified => {}
                }
            }
            if let Some(deadline) = watched.deadline() {
                tokio::time::sleep_until(deadline.into()).await;
            }
        })
        .ok_or(io::ErrorKind::OutOfMemory)?;
        let (retire, retired) = oneshot::channel();
        let output = Output::new(UpgradeOutput {
            expiry: InlineMutex::new_with_raw_mutex(expiry, Spinlock::new()),
            origin: this.clone(),
            drain,
            _retire: retire,
        })?;
        Ok(Upgrade {
            output,
            process,
            retired,
        })
    }
}

impl fmt::Debug for Origin {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.debug_struct("HttpOrigin").finish_non_exhaustive()
    }
}

impl Origin {
    pub(super) fn record_json_refusal(&self, failure: &super::JsonFailure) {
        let measured = &self.slot.0.measured;
        match failure {
            super::JsonFailure::TooLarge => record_refusal(&measured.json_bytes_refused),
            super::JsonFailure::Deadline => record_refusal(&measured.json_deadline_refused),
            super::JsonFailure::RequestCapacity => record_refusal(&measured.json_capacity_refused),
            _ => {}
        }
    }

    pub(crate) fn allocation_budget(&self) -> &ByteBudget {
        &self.slot.0.original
    }

    pub(crate) fn observe_quota_source_handoff(&self) {
        let _ = self.slot.0.measured.quota_source_handoffs.try_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |value| Some(value.saturating_add(1)),
        );
    }

    pub(crate) fn observe_quota_source_reservation(&self, result: &io::Result<()>) {
        let owner = &self.slot.0;
        match result {
            Ok(()) => record_peak(
                &owner.measured.quota_backing_peak,
                owner.original.used_bytes(),
            ),
            Err(error) if error.kind() == io::ErrorKind::OutOfMemory => {
                record_refusal(&owner.measured.quota_source_backing_refused);
            }
            Err(_) => {}
        }
    }
    fn read_deadline(&self) -> Option<Instant> {
        self.read_deadline.get().copied()
    }
    /// Read expiry fences input; process retirement fences every actual stage.
    pub(crate) fn check_for(&self, direction: Direction) -> io::Result<()> {
        self.slot.0.check()?;
        if matches!(direction, Direction::Input)
            && self
                .read_deadline()
                .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    }
}

/// Actual activation input carries the existing startup output, never an HTTP request slot.
struct StartupInputOrigin {
    /// The same original host handles all accepted native work and real joins.
    output: Output,
    /// Observed activation entry; no earlier HTTP reception is invented.
    entered_at: Instant,
    /// The unchanged original process startup deadline.
    deadline: Instant,
}

impl fmt::Debug for StartupInputOrigin {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output
            .debug_struct("StartupInputOrigin")
            .finish_non_exhaustive()
    }
}

impl RequestOrigin for StartupInputOrigin {
    fn allocation_budget(&self) -> &ByteBudget {
        self.output.allocation_budget()
    }
    fn received_at(&self) -> Instant {
        self.entered_at
    }
    fn deadline(&self) -> Option<Instant> {
        Some(self.deadline)
    }
    fn check(&self) -> io::Result<()> {
        self.output.check_output()
    }
    fn output_owner(&self) -> io::Result<Output> {
        self.check()?;
        Ok(self.output.clone())
    }
}

/// Original activation witnesses fence data and child work through the existing native registry.
struct StartupOutput {
    /// No replacement executor or task owner is created.
    owner: Shared<Owner>,
    /// Original startup deadline and process cancellation are retained unchanged.
    startup: StartupContext,
    /// Abandoning this observation cannot cancel the canonical process source.
    abandoned: AtomicBool,
    /// Polling registers real stop/cancellation/deadline wakeups on the original runtime.
    revoked: InlineMutex<Option<AdmittedFuture<'static, ()>>, Spinlock>,
}

impl fmt::Debug for StartupOutput {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.debug_struct("StartupOutput").finish_non_exhaustive()
    }
}

impl OutputOwner for StartupOutput {
    fn check_output(&self) -> io::Result<()> {
        self.owner.check()?;
        NativeStage::Startup(self.startup.clone()).check()?;
        if self.abandoned.load(Ordering::Acquire) {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        Ok(())
    }
    fn poll_output(&self, context: &mut Context<'_>) -> io::Result<()> {
        self.check_output()?;
        let mut revoked = self.revoked.lock();
        if let Some(future) = revoked.as_mut() {
            if Pin::new(future).poll(context).is_pending() {
                return self.check_output();
            }
        }
        revoked.take();
        self.check_output()?;
        Err(io::ErrorKind::ConnectionAborted.into())
    }
    fn allocation_budget(&self) -> &ByteBudget {
        &self.owner.original
    }
    fn spawn_blocking(
        &self,
        work: BlockingWork,
    ) -> io::Result<AdmittedFuture<'static, io::Result<()>>> {
        self.check_output()?;
        Owner::spawn(
            &self.owner,
            NativeStage::Startup(self.startup.clone()),
            work,
        )
    }
    fn cancel_output(&self) {
        self.abandoned.store(true, Ordering::Release);
    }
}

/// A business view retains the exact arrival while native output binds later policy.
struct BusinessOrigin(Shared<Origin>);

impl fmt::Debug for BusinessOrigin {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output
            .debug_struct("HttpBusinessOrigin")
            .finish_non_exhaustive()
    }
}

impl RequestOrigin for BusinessOrigin {
    fn allocation_budget(&self) -> &ByteBudget {
        self.0.allocation_budget()
    }
    fn received_at(&self) -> Instant {
        self.0.received_at
    }
    fn deadline(&self) -> Option<Instant> {
        // HTTP reading cannot replace a service's configured or explicit clock.
        None
    }
    fn check(&self) -> io::Result<()> {
        self.0.check_for(Direction::Output)
    }
    fn output_owner(&self) -> io::Result<Output> {
        Origin::output(&self.0, Direction::Output)
    }
}

/// Decoder production and response production have separate abandonment signals.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Direction {
    Input,
    Output,
}

/// The original HTTP origin backs native production through middleware and aliases.
struct BodyOutput {
    revoked: InlineMutex<Option<AdmittedFuture<'static, ()>>, Spinlock>,
    origin: Shared<Origin>,
    direction: Direction,
}

impl fmt::Debug for BodyOutput {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output
            .debug_struct("HttpBodyOutput")
            .finish_non_exhaustive()
    }
}

impl OutputOwner for BodyOutput {
    fn check_output(&self) -> io::Result<()> {
        self.origin.check_for(self.direction)?;
        let cancelled = match self.direction {
            Direction::Input => &self.origin.input_cancelled,
            Direction::Output => &self.origin.output_cancelled,
        };
        if cancelled.load(Ordering::Acquire) {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        Ok(())
    }

    fn poll_output(&self, context: &mut Context<'_>) -> io::Result<()> {
        self.check_output()?;
        let mut revoked = self.revoked.lock();
        if let Some(future) = revoked.as_mut() {
            if Pin::new(future).poll(context).is_pending() {
                return self.check_output();
            }
        }
        revoked.take();
        Err(io::ErrorKind::ConnectionAborted.into())
    }

    fn allocation_budget(&self) -> &ByteBudget {
        self.origin.allocation_budget()
    }

    fn spawn_blocking(
        &self,
        work: BlockingWork,
    ) -> io::Result<AdmittedFuture<'static, io::Result<()>>> {
        self.check_output()?;
        Owner::spawn(
            &self.origin.slot.0,
            NativeStage::Request {
                origin: self.origin.clone(),
                direction: self.direction,
            },
            work,
        )
    }

    fn cancel_output(&self) {
        match self.direction {
            Direction::Input => &self.origin.input_cancelled,
            Direction::Output => &self.origin.output_cancelled,
        }
        .store(true, Ordering::Release);
    }
}

pub(crate) struct Upgrade {
    pub(crate) output: Output,
    pub(crate) process: Cancellation,
    pub(crate) retired: oneshot::Receiver<()>,
}

struct UpgradeDrain {
    started: OnceLock<Instant>,
    timeout: Duration,
}

impl UpgradeDrain {
    fn deadline(&self) -> Option<Instant> {
        self.started
            .get_or_init(Instant::now)
            .checked_add(self.timeout)
    }
}

/// Existing admitted bytes and the terminal frame may flush for one bounded drain.
struct UpgradeOutput {
    expiry: InlineMutex<AdmittedFuture<'static, ()>, Spinlock>,
    origin: Shared<Origin>,
    drain: Shared<UpgradeDrain>,
    // This observer wakes after the native output owner releases the original slot.
    _retire: oneshot::Sender<()>,
}

impl fmt::Debug for UpgradeOutput {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output
            .debug_struct("WebSocketOutput")
            .finish_non_exhaustive()
    }
}

impl OutputOwner for UpgradeOutput {
    fn check_output(&self) -> io::Result<()> {
        let owner = &self.origin.slot.0;
        if self.origin.output_cancelled.load(Ordering::Acquire)
            || owner.failed.load(Ordering::Acquire)
        {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        if owner.stopping()
            && self
                .drain
                .deadline()
                .is_none_or(|deadline| Instant::now() >= deadline)
        {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    }

    fn poll_output(&self, context: &mut Context<'_>) -> io::Result<()> {
        self.check_output()?;
        if Pin::new(&mut *self.expiry.lock()).poll(context).is_ready() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.check_output()
    }

    fn allocation_budget(&self) -> &ByteBudget {
        self.origin.allocation_budget()
    }

    fn spawn_blocking(
        &self,
        _: BlockingWork,
    ) -> io::Result<AdmittedFuture<'static, io::Result<()>>> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn cancel_output(&self) {
        self.origin.output_cancelled.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingress::RequestArrival;
    use bytes::Bytes;
    use ng_gateway_runtime::cancellation::Authority;
    use ng_gateway_runtime::execution::{RuntimeContext, RuntimeOwner};
    use ng_gateway_utils::zip_stream;
    use std::{error::Error, sync::Arc, time::Duration};

    /// The independent quota origin can retain source work when the data owner is full.
    #[test]
    fn quota_management_admits_and_joins_while_original_data_admission_is_full(
    ) -> Result<(), Box<dyn Error>> {
        let budget = ByteBudget::try_new(64 * 1024 * 1024)?;
        let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) = RuntimeOwner::build(
            tokio::runtime::Builder::new_current_thread().enable_all(),
            budget.clone(),
        )?
        .into();
        let process = Authority::new(budget.clone())?;
        runtime.block_on(async {
            let quota = Owner::new_quota_management(&execution, process.clone().into())?;
            quota.bind_management_policy(crate::ingress::JsonPolicy::MANAGEMENT)?;
            let data = Owner::new(execution, process.into(), 1, 1)?;
            let start = Instant::now();
            let ordinary = Owner::arrive(&data, start)?;
            let ordinary_origin = Origin::business(&ordinary)?;
            let pressure = budget
                .reserve(budget.limit() - budget.used_bytes())
                .ok_or("original data reservation")?;
            assert!(matches!(
                Owner::arrive(&data, start),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock
            ));
            let origin = Owner::arrive(&quota, start)?;
            let arrival = RequestArrival {
                business: Origin::business(&origin)?,
                origin,
                received_at: start,
            };
            let request = arrival.fixed(())?;
            assert!(!request.origin().allocation_budget().is_same_domain(&budget));
            assert!(quota.owns_request_origin(&**request.origin()));
            assert!(!quota.owns_request_origin(&*ordinary_origin));
            assert!(!data.owns_request_origin(&**request.origin()));
            arrival.reserve_quota_source(&request)?;
            let second = Owner::arrive(&quota, start)?;
            let second = RequestArrival {
                business: Origin::business(&second)?,
                origin: second,
                received_at: start,
            };
            let second_request = second.fixed(())?;
            assert!(matches!(
                second.reserve_quota_source(&second_request),
                Err(ng_gateway_error::web::WebError::TooManyRequests)
            ));
            let held = quota
                .sample_quota_management()
                .ok_or("original management snapshot")?;
            assert_eq!(held.ingress.requests.used.0, 2);
            assert_eq!(held.refused_source_backing.0, 1);
            let file =
                ng_gateway_common::settings::resource_quotas::SOURCE_OBSERVATION_RESERVATION_BYTES
                    as u64;
            assert!(held.backing.used.0 >= file);
            assert!(held.backing.peak.0 >= file);
            drop(second_request);
            assert!(matches!(
                Owner::arrive(&quota, start),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock
            ));
            assert_eq!(arrival.blocking(request.context(), 17, Ok).await?, 17);
            assert_eq!(quota.native_active.load(Ordering::Acquire), 0);
            drop(request);
            drop(arrival);
            drop(second);
            quota.stop().await?;
            assert!(quota.is_retired());
            let retired = quota
                .sample_quota_management()
                .ok_or("retired management snapshot")?;
            assert!(!retired.ingress.accepting);
            assert_eq!(retired.ingress.requests.used.0, 0);
            assert_eq!(retired.ingress.native_work.used.0, 0);
            assert!(retired.backing.used.0 < file);
            assert!(retired.backing.peak.0 >= file);
            assert_eq!(retired.refused_source_backing.0, 1);
            assert_eq!(data.active.load(Ordering::Acquire), 1);
            assert_eq!(budget.used_bytes(), budget.limit());
            drop(pressure);
            drop(ordinary_origin);
            drop(ordinary);
            drop(Owner::arrive(&data, start)?);
            data.stop().await?;
            assert!(data.is_retired());
            Ok(())
        })
    }

    /// A completed initializer releases the only native slot before genuine startup data work.
    #[test]
    fn startup_input_reuses_one_native_slot_without_fabricating_an_http_arrival(
    ) -> Result<(), Box<dyn Error>> {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) = RuntimeOwner::build(
            tokio::runtime::Builder::new_current_thread().enable_all(),
            original.clone(),
        )?
        .into();
        let process = Authority::new(original.clone())?;
        let owner = Owner::new(execution, process.clone().into(), 1, 1)?;
        let startup = StartupContext {
            deadline: Instant::now() + Duration::from_secs(5),
            cancellation: process.clone().into(),
        };
        runtime.block_on(Owner::startup_native(
            &owner,
            startup.clone(),
            |_, _| Ok(()),
        ))?;
        assert_eq!(owner.native_active.load(Ordering::Acquire), 0);
        let input = Owner::startup_input(&owner, startup.clone())?;
        assert!(input.origin().allocation_budget().is_same_domain(&original));
        assert_eq!(input.origin().deadline(), Some(startup.deadline));
        assert_eq!(owner.active.load(Ordering::Acquire), 0);
        let output = input.origin().output_owner()?;
        let expected_runtime = owner.runtime.id();
        let (work, result) = BlockingWork::new(&original, move || {
            move || {
                input.check()?;
                if Handle::try_current().map_err(io::Error::other)?.id() != expected_runtime {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                Ok(input.map(|()| 17u64))
            }
        })?;
        let value = runtime.block_on(async {
            output.spawn_blocking(work)?.await?;
            result.await
        })?;
        assert_eq!(*value, 17);
        assert_eq!(owner.active.load(Ordering::Acquire), 0);
        assert_eq!(owner.native_active.load(Ordering::Acquire), 0);
        drop(value);
        drop(output);
        runtime.block_on(owner.stop())?;
        Ok(())
    }

    /// Refused activation data cannot consume a slot; the same original domain recovers.
    #[test]
    fn startup_input_refuses_expired_cancelled_and_quota_states_without_new_work(
    ) -> Result<(), Box<dyn Error>> {
        for cancelled in [false, true] {
            let original = ByteBudget::try_new(64 * 1024 * 1024)?;
            let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) =
                RuntimeOwner::build(
                    tokio::runtime::Builder::new_current_thread().enable_all(),
                    original.clone(),
                )?
                .into();
            let process = Authority::new(original.clone())?;
            let owner = Owner::new(execution, process.clone().into(), 1, 1)?;
            let startup = StartupContext {
                deadline: if cancelled {
                    Instant::now() + Duration::from_secs(5)
                } else {
                    Instant::now()
                },
                cancellation: process.clone().into(),
            };
            if cancelled {
                process.cancel();
            }
            assert!(Owner::startup_input(&owner, startup).is_err());
            assert_eq!(owner.active.load(Ordering::Acquire), 0);
            assert_eq!(owner.native_active.load(Ordering::Acquire), 0);
            runtime.block_on(owner.stop())?;
        }
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) = RuntimeOwner::build(
            tokio::runtime::Builder::new_current_thread().enable_all(),
            original.clone(),
        )?
        .into();
        let process = Authority::new(original.clone())?;
        let owner = Owner::new(execution, process.clone().into(), 1, 1)?;
        let startup = StartupContext {
            deadline: Instant::now() + Duration::from_secs(5),
            cancellation: process.clone().into(),
        };
        let pressure = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or("startup pressure")?;
        assert!(Owner::startup_input(&owner, startup.clone()).is_err());
        assert_eq!(owner.native_active.load(Ordering::Acquire), 0);
        drop(pressure);
        let input = Owner::startup_input(&owner, startup)?;
        assert!(input.origin().allocation_budget().is_same_domain(&original));
        drop(input);
        runtime.block_on(owner.stop())?;
        Ok(())
    }

    /// Abandoning a startup observer cannot detach its real callback or release shutdown early.
    #[test]
    fn startup_input_abandoned_waiter_keeps_native_join_and_rejects_late_result(
    ) -> Result<(), Box<dyn Error>> {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) = RuntimeOwner::build(
            tokio::runtime::Builder::new_current_thread().enable_all(),
            original.clone(),
        )?
        .into();
        let process = Authority::new(original.clone())?;
        let owner = Owner::new(execution, process.clone().into(), 1, 1)?;
        let startup = StartupContext {
            deadline: Instant::now() + Duration::from_secs(5),
            cancellation: process.clone().into(),
        };
        let input = Owner::startup_input(&owner, startup)?;
        let output = input.origin().output_owner()?;
        let (entered, entering) = oneshot::channel();
        let (release, releasing) = std::sync::mpsc::sync_channel(0);
        let published = Arc::new(AtomicBool::new(false));
        let publication = Arc::clone(&published);
        let (work, result) = BlockingWork::new(&original, move || {
            move || {
                entered
                    .send(())
                    .map_err(|_| io::ErrorKind::ConnectionAborted)?;
                releasing
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(io::Error::other)?;
                input.check()?;
                publication.store(true, Ordering::Release);
                Ok(input.map(|()| 19u64))
            }
        })?;
        runtime.block_on(output.spawn_blocking(work)?)?;
        let mut observed = Box::pin(result);
        runtime.block_on(async {
            tokio::select! {
                result = observed.as_mut() => { result?; Err(io::Error::other("native completed before release")) },
                entered = tokio::time::timeout(Duration::from_secs(1), entering) => { entered.map_err(io::Error::other)?.map_err(io::Error::other)?; Ok(()) },
            }
        })?;
        drop(observed);
        drop(output);
        assert_eq!(owner.native_active.load(Ordering::Acquire), 1);
        assert_eq!(owner.active.load(Ordering::Acquire), 0);
        let mut stopping = Box::pin(owner.stop());
        runtime.block_on(async {
            assert!(
                tokio::time::timeout(Duration::from_millis(20), stopping.as_mut())
                    .await
                    .is_err()
            );
        });
        release.send(())?;
        runtime.block_on(stopping)?;
        assert!(!published.load(Ordering::Acquire));
        assert_eq!(owner.native_active.load(Ordering::Acquire), 0);
        Ok(())
    }

    #[test]
    fn upgraded_output_retains_the_original_slot_during_bounded_stop() -> Result<(), Box<dyn Error>>
    {
        let original = ByteBudget::try_new(4 * 1024 * 1024)?;
        let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) = RuntimeOwner::build(
            tokio::runtime::Builder::new_current_thread().enable_all(),
            original.clone(),
        )?
        .into();
        let process = Authority::new(original.clone())?;
        let owner = Owner::new(execution, process.into(), 1, 1)?;
        let origin = Owner::arrive(&owner, Instant::now())?;
        let ordinary = Origin::output(&origin, Direction::Output)?;
        let Upgrade {
            output,
            mut retired,
            ..
        } = Origin::upgrade_output(&origin, Duration::from_secs(2))?;
        let expired = Origin::upgrade_output(&origin, Duration::ZERO)?;
        drop(origin);

        owner.begin_stop();
        let mut context = Context::from_waker(std::task::Waker::noop());
        assert!(ordinary.check_output().is_err());
        assert!(output.allocation_budget().is_same_domain(&original));
        runtime.block_on(async {
            output.poll_output(&mut context)?;
            Ok::<_, io::Error>(())
        })?;
        assert!(matches!(
            expired.output.check_output(),
            Err(error) if error.kind() == io::ErrorKind::TimedOut
        ));
        assert!(matches!(
            retired.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        drop(ordinary);
        drop(expired);
        assert_eq!(owner.active.load(Ordering::Acquire), 1);
        drop(output);
        assert!(matches!(
            retired.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        assert_eq!(owner.active.load(Ordering::Acquire), 0);
        runtime.block_on(owner.stop())?;
        Ok(())
    }

    /// A failed async supervisor cannot return the slot of an actually running callback.
    #[test]
    fn native_stage_survives_supervisor_teardown() -> Result<(), Box<dyn Error>> {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) = RuntimeOwner::build(
            tokio::runtime::Builder::new_current_thread().enable_all(),
            original.clone(),
        )?
        .into();
        let process = Authority::new(original.clone())?;
        let owner = Owner::new(execution.clone(), process.into(), 1, 1)?;
        let origin = Owner::arrive(&owner, Instant::now())?;
        let output = Origin::output(&origin, Direction::Output)?;
        let (entered, entering) = oneshot::channel();
        let (release, releasing) = std::sync::mpsc::sync_channel(0);
        let (work, mut result) = BlockingWork::new(&original, move || {
            move || {
                entered
                    .send(())
                    .map_err(|_| io::ErrorKind::ConnectionAborted)?;
                releasing
                    .recv()
                    .map_err(|_| io::ErrorKind::ConnectionAborted)?;
                Ok(())
            }
        })?;
        runtime.block_on(async {
            output.spawn_blocking(work)?.await?;
            tokio::time::timeout(Duration::from_secs(2), entering)
                .await
                .map_err(io::Error::other)?
                .map_err(io::Error::other)
        })?;
        drop(output);
        drop(origin);
        runtime.shutdown_background();
        let held_while_running = owner.native_active.load(Ordering::Acquire) == 1;
        let mut context = Context::from_waker(std::task::Waker::noop());
        let completion_failed = matches!(Pin::new(&mut result).poll(&mut context),
            std::task::Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::ConnectionAborted);
        drop(result);
        release.send(())?;
        let deadline = Instant::now() + Duration::from_secs(2);
        while owner.native_active.load(Ordering::Acquire) != 0
            || owner.active.load(Ordering::Acquire) != 0
        {
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "native callback did not retire",
                )
                .into());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let mut stop = Box::pin(owner.stop());
        let stop_reported_failure = matches!(
            stop.as_mut().poll(&mut context),
            std::task::Poll::Ready(Err(_))
        );
        drop(stop);
        assert!(
            held_while_running,
            "async teardown returned an executing native slot"
        );
        assert!(
            completion_failed,
            "a cancelled supervisor cannot publish native success"
        );
        assert!(
            stop_reported_failure,
            "shutdown must preserve the cancelled supervisor failure"
        );
        assert!(owner.is_retired());
        Ok(())
    }

    struct NativeInput {
        bytes: Vec<u8>,
        original: ByteBudget,
        retired: Arc<AtomicBool>,
    }
    impl Drop for NativeInput {
        fn drop(&mut self) {
            assert!(self.original.used_bytes() >= self.bytes.capacity());
            drop(std::mem::take(&mut self.bytes));
            self.retired.store(true, Ordering::Release);
        }
    }

    /// Deferred native input cannot start after its original reading deadline.
    #[test]
    fn deferred_native_input_keeps_the_original_read_deadline() -> Result<(), Box<dyn Error>> {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) = RuntimeOwner::build(
            tokio::runtime::Builder::new_current_thread().enable_all(),
            original.clone(),
        )?
        .into();
        let process = Authority::new(original.clone())?;
        let owner = Owner::new(execution.clone(), process.into(), 1, 1)?;
        let received_at = Instant::now();
        let origin = Owner::arrive(&owner, received_at)?;
        origin.bind_read_deadline(received_at + Duration::from_millis(100))?;
        let output = Origin::output(&origin, Direction::Input)?;
        let called = Arc::new(AtomicBool::new(false));
        let invoked = Arc::clone(&called);
        let (work, result) = BlockingWork::new(&original, move || {
            move || {
                invoked.store(true, Ordering::Release);
                Ok(())
            }
        })?;
        let submitted = output.spawn_blocking(work)?;
        runtime.block_on(async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert!(submitted
                .await
                .is_err_and(|error| error.kind() == io::ErrorKind::TimedOut));
        });
        assert!(!called.load(Ordering::Acquire));
        drop(result);
        drop(output);
        drop(origin);
        runtime.block_on(owner.stop())?;
        drop(owner);
        drop(runtime);
        assert_eq!(original.used_bytes(), 24);
        Ok(())
    }

    #[test]
    fn cancelled_http_and_stop_waiters_retain_real_native_input() -> Result<(), Box<dyn Error>> {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) = RuntimeOwner::build(
            tokio::runtime::Builder::new_current_thread().enable_all(),
            original.clone(),
        )?
        .into();
        let process = Authority::new(original.clone())?;
        let owner = Owner::new(execution.clone(), process.into(), 1, 1)?;
        let baseline = original.used_bytes();
        let retired = Arc::new(AtomicBool::new(false));
        runtime.block_on(async {
            let received_at = Instant::now();
            let origin = Owner::arrive(&owner, received_at)?;
            origin.bind_read_deadline(received_at + Duration::from_secs(30))?;
            let business = Origin::business(&origin)?;
            let input = RequestInput::new(business.clone(), || {
                let credit = original
                    .reserve(32 * 1024)
                    .ok_or(io::ErrorKind::OutOfMemory)?;
                let mut bytes = Vec::new();
                bytes.try_reserve_exact(32 * 1024)?;
                bytes.resize(32 * 1024, 7);
                Ok((
                    NativeInput {
                        bytes,
                        original: original.clone(),
                        retired: Arc::clone(&retired),
                    },
                    credit,
                ))
            })?;
            let arrival = RequestArrival {
                received_at,
                origin,
                business,
            };
            let native = arrival.clone();
            let (entered, entering) = oneshot::channel();
            let (release, releasing) = std::sync::mpsc::channel();
            let caller = tokio::spawn(async move {
                arrival
                    .run_input(input, move |input, context| async move {
                        native
                            .blocking(context, input, move |input| {
                                let _ = entered.send(());
                                releasing.recv().map_err(|_| {
                                    ng_gateway_error::web::WebError::ServiceUnavailable
                                })?;
                                Ok(input.bytes.len())
                            })
                            .await
                    })
                    .await
            });
            tokio::time::timeout(Duration::from_secs(1), entering).await??;
            caller.abort();
            assert!(caller.await.is_err_and(|error| error.is_cancelled()));
            assert!(!retired.load(Ordering::Acquire));
            assert!(original.used_bytes() >= baseline + 32 * 1024);
            let mut stop = Box::pin(owner.stop());
            assert!(tokio::time::timeout(Duration::from_millis(20), &mut stop)
                .await
                .is_err());
            drop(stop);
            assert!(!owner.is_retired());
            assert_eq!(owner.native_active.load(Ordering::Acquire), 1);
            assert_eq!(owner.active.load(Ordering::Acquire), 1);
            assert!(!retired.load(Ordering::Acquire));
            release.send(())?;
            tokio::time::timeout(Duration::from_secs(1), owner.stop()).await??;
            assert!(owner.is_retired());
            assert!(retired.load(Ordering::Acquire));
            assert_eq!(owner.native_active.load(Ordering::Acquire), 0);
            assert_eq!(owner.active.load(Ordering::Acquire), 0);
            Ok::<_, Box<dyn Error>>(())
        })?;
        drop(owner);
        drop(runtime);
        assert_eq!(original.used_bytes(), 24);
        Ok(())
    }

    #[test]
    fn stop_poll_releases_registry_before_parent_native_registration() -> Result<(), Box<dyn Error>>
    {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) = RuntimeOwner::build(
            tokio::runtime::Builder::new_current_thread().enable_all(),
            original.clone(),
        )?
        .into();
        let process = Authority::new(original.clone())?;
        let owner = Owner::new(execution.clone(), process.into(), 1, 1)?;
        let called = Arc::new(AtomicBool::new(false));
        runtime.block_on(async {
            let received_at = Instant::now();
            let origin = Owner::arrive(&owner, received_at)?;
            origin.bind_read_deadline(received_at + Duration::from_secs(30))?;
            let business = Origin::business(&origin)?;
            let arrival = RequestArrival {
                received_at,
                origin,
                business,
            };
            let input = arrival.fixed(7_u8)?;
            let native = arrival.clone();
            let invoked = Arc::clone(&called);
            let (entered, entering) = oneshot::channel();
            let (release, releasing) = oneshot::channel();
            let caller = tokio::spawn(async move {
                arrival
                    .run_input(input, move |input, context| async move {
                        let _ = entered.send(());
                        let _released = releasing.await;
                        native
                            .blocking(context, input, move |value| {
                                invoked.store(true, Ordering::Release);
                                Ok(value)
                            })
                            .await
                    })
                    .await
            });
            entering.await?;
            caller.abort();
            assert!(caller.await.is_err_and(|error| error.is_cancelled()));
            let mut stop = Box::pin(owner.stop());
            assert!(tokio::time::timeout(Duration::from_millis(20), &mut stop)
                .await
                .is_err());
            let _ = release.send(());
            tokio::time::timeout(Duration::from_secs(1), &mut stop).await??;
            assert!(owner.is_retired());
            assert!(!called.load(Ordering::Acquire));
            Ok::<_, Box<dyn Error>>(())
        })?;
        drop(owner);
        drop(runtime);
        assert_eq!(original.used_bytes(), 24);
        Ok(())
    }

    #[test]
    fn full_zip_queue_observes_original_stop_and_process_cancellation() -> Result<(), Box<dyn Error>>
    {
        for process_cancel in [false, true] {
            let original = ByteBudget::try_new(64 * 1024 * 1024)?;
            let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) =
                RuntimeOwner::build(
                    tokio::runtime::Builder::new_current_thread().enable_all(),
                    original.clone(),
                )?
                .into();
            let process = Authority::new(original.clone())?;
            let owner = Owner::new(execution.clone(), process.clone().into(), 1, 1)?;
            let origin = Owner::arrive(&owner, Instant::now())?;
            let output = Origin::output(&origin, Direction::Output)?;
            let (tx, rx) = zip_stream::channel(output.clone(), runtime.handle().clone())?;
            let (entered, entering) = oneshot::channel();
            let (work, completed) = BlockingWork::new(&original, move || {
                move || {
                    for _ in 0..32 {
                        tx.blocking_send(Ok(Bytes::from_static(b"queued")))?;
                    }
                    let _ = entered.send(());
                    tx.blocking_send(Ok(Bytes::from_static(b"blocked")))
                }
            })?;
            runtime.block_on(async {
                output.spawn_blocking(work)?.await?;
                entering.await?;
                tokio::time::sleep(Duration::from_millis(20)).await;
                if process_cancel {
                    process.cancel();
                } else {
                    owner.begin_stop();
                }
                let result = tokio::time::timeout(Duration::from_secs(1), completed).await?;
                assert!(result.is_err_and(|error| error.kind() == io::ErrorKind::BrokenPipe));
                assert_eq!(owner.native_active.load(Ordering::Acquire), 0);
                assert_eq!(owner.active.load(Ordering::Acquire), 1);
                assert!(!owner.is_retired());
                // The queue consumer remains alive until after the actual native join.
                drop(rx);
                drop(output);
                drop(origin);
                tokio::time::timeout(Duration::from_secs(1), owner.stop()).await??;
                assert!(owner.is_retired());
                Ok::<_, Box<dyn Error>>(())
            })?;
            drop(owner);
            drop(process);
            drop(runtime);
            assert_eq!(original.used_bytes(), 24);
        }
        Ok(())
    }

    #[test]
    fn full_original_domain_refuses_input_before_its_factory() -> Result<(), Box<dyn Error>> {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) = RuntimeOwner::build(
            tokio::runtime::Builder::new_current_thread().enable_all(),
            original.clone(),
        )?
        .into();
        let process = Authority::new(original.clone())?;
        let owner = Owner::new(execution.clone(), process.into(), 1, 1)?;
        owner.bind_management_policy(crate::ingress::JsonPolicy::MANAGEMENT)?;
        let origin = Owner::arrive(&owner, Instant::now())?;
        assert!(Owner::arrive(&owner, Instant::now())
            .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock));
        let measured = owner
            .sample_http_ingress()
            .ok_or("original HTTP policy unavailable")?;
        assert_eq!(measured.requests.used.0, 1);
        assert_eq!(measured.requests.peak.0, 1);
        assert_eq!(measured.refused_request_slots.0, 1);
        let business = Origin::business(&origin)?;
        let remaining = original.limit() - original.used_bytes();
        let full = original
            .reserve(remaining)
            .ok_or_else(|| io::Error::from(io::ErrorKind::OutOfMemory))?;
        let called = AtomicBool::new(false);
        let input = RequestInput::new(business.clone(), || {
            called.store(true, Ordering::Release);
            Ok((
                (),
                ng_gateway_runtime::admission::ByteLease::new(original.clone()),
            ))
        });
        assert!(input.is_err_and(|error| error.kind() == io::ErrorKind::OutOfMemory));
        assert!(!called.load(Ordering::Acquire));
        assert_eq!(original.used_bytes(), original.limit());
        drop(full);
        drop(business);
        drop(origin);
        let measured = owner
            .sample_http_ingress()
            .ok_or("original HTTP policy unavailable")?;
        assert_eq!(measured.requests.used.0, 0);
        assert_eq!(measured.refused_request_slots.0, 1);
        runtime.block_on(owner.stop())?;
        drop(owner);
        drop(runtime);
        assert_eq!(original.used_bytes(), 24);
        Ok(())
    }

    #[test]
    fn startup_native_cold_file_uses_original_runtime_domain_and_real_join(
    ) -> Result<(), Box<dyn Error>> {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) = RuntimeOwner::build(
            tokio::runtime::Builder::new_current_thread().enable_all(),
            original.clone(),
        )?
        .into();
        let process = Authority::new(original.clone())?;
        let owner = Owner::new(execution.clone(), process.clone().into(), 1, 1)?;
        let startup = StartupContext {
            deadline: Instant::now() + Duration::from_secs(2),
            cancellation: process.clone().into(),
        };
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("cold-state");
        std::fs::write(&path, b"original startup data")?;
        let budget = owner.allocation_budget().clone();
        let value = runtime.block_on(Owner::startup_native(
            &owner,
            startup,
            move |witness, actual| {
                NativeStage::Startup(witness).check()?;
                if Handle::try_current().map_err(io::Error::other)?.id() != actual.id() {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                let mut file = std::fs::File::open(path)?;
                let len = usize::try_from(file.metadata()?.len()).map_err(io::Error::other)?;
                let credit = budget.reserve(len).ok_or(io::ErrorKind::OutOfMemory)?;
                let mut bytes = Vec::new();
                bytes.try_reserve_exact(len).map_err(io::Error::other)?;
                bytes.resize(len, 0);
                std::io::Read::read_exact(&mut file, &mut bytes)?;
                Ok(ng_gateway_runtime::allocation::BackingOwner::new(
                    bytes, credit,
                ))
            },
        ))?;
        assert_eq!(value.as_slice(), b"original startup data");
        assert_eq!(owner.active.load(Ordering::Acquire), 0);
        assert_eq!(owner.native_active.load(Ordering::Acquire), 0);
        drop(value);
        runtime.block_on(owner.stop())?;
        drop(owner);
        drop(process);
        drop(execution);
        drop(runtime);
        assert_eq!(original.used_bytes(), 24);
        Ok(())
    }

    #[test]
    fn startup_native_expired_or_cancelled_witness_never_invokes_callback(
    ) -> Result<(), Box<dyn Error>> {
        for cancelled in [false, true] {
            let original = ByteBudget::try_new(64 * 1024 * 1024)?;
            let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) =
                RuntimeOwner::build(
                    tokio::runtime::Builder::new_current_thread().enable_all(),
                    original.clone(),
                )?
                .into();
            let process = Authority::new(original.clone())?;
            let owner = Owner::new(execution.clone(), process.clone().into(), 1, 1)?;
            let startup = StartupContext {
                deadline: if cancelled {
                    Instant::now() + Duration::from_secs(2)
                } else {
                    Instant::now()
                },
                cancellation: process.clone().into(),
            };
            if cancelled {
                process.cancel();
            }
            let called = Arc::new(AtomicBool::new(false));
            let invoked = Arc::clone(&called);
            let result = runtime.block_on(Owner::startup_native(&owner, startup, move |_, _| {
                invoked.store(true, Ordering::Release);
                Ok(())
            }));
            assert!(result.is_err());
            assert!(!called.load(Ordering::Acquire));
            assert_eq!(owner.native_active.load(Ordering::Acquire), 0);
            assert_eq!(owner.active.load(Ordering::Acquire), 0);
            runtime.block_on(owner.stop())?;
            drop(owner);
            drop(process);
            drop(execution);
            drop(runtime);
        }
        Ok(())
    }

    #[test]
    fn startup_native_abandoned_waiter_keeps_registered_callback_and_stop_pending(
    ) -> Result<(), Box<dyn Error>> {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) = RuntimeOwner::build(
            tokio::runtime::Builder::new_current_thread().enable_all(),
            original.clone(),
        )?
        .into();
        let process = Authority::new(original.clone())?;
        let owner = Owner::new(execution.clone(), process.clone().into(), 1, 1)?;
        let startup = StartupContext {
            deadline: Instant::now() + Duration::from_secs(2),
            cancellation: process.clone().into(),
        };
        let (entered, entering) = oneshot::channel();
        let (release, releasing) = std::sync::mpsc::sync_channel(0);
        let mut pending = Box::pin(Owner::startup_native(&owner, startup, move |_, _| {
            entered
                .send(())
                .map_err(|_| io::ErrorKind::ConnectionAborted)?;
            releasing
                .recv_timeout(Duration::from_secs(2))
                .map_err(io::Error::other)?;
            Ok(())
        }));
        runtime.block_on(async {
            tokio::select! {
                result = pending.as_mut() => { result?; Err(io::Error::other("startup published before callback release")) },
                entered = tokio::time::timeout(Duration::from_secs(1), entering) => { entered.map_err(io::Error::other)?.map_err(io::Error::other)?; Ok(()) },
            }
        })?;
        drop(pending);
        assert_eq!(owner.native_active.load(Ordering::Acquire), 1);
        runtime.block_on(async {
            assert!(
                tokio::time::timeout(Duration::from_millis(20), owner.stop())
                    .await
                    .is_err()
            );
        });
        assert!(!owner.is_retired());
        release.send(())?;
        runtime.block_on(owner.stop())?;
        assert!(owner.is_retired());
        assert_eq!(owner.native_active.load(Ordering::Acquire), 0);
        drop(owner);
        drop(process);
        drop(execution);
        drop(runtime);
        assert_eq!(original.used_bytes(), 24);
        Ok(())
    }

    #[test]
    fn startup_native_deadline_or_cancel_rejects_publication_only_after_real_join(
    ) -> Result<(), Box<dyn Error>> {
        for cancelled in [false, true] {
            let original = ByteBudget::try_new(64 * 1024 * 1024)?;
            let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) =
                RuntimeOwner::build(
                    tokio::runtime::Builder::new_current_thread().enable_all(),
                    original.clone(),
                )?
                .into();
            let process = Authority::new(original.clone())?;
            let owner = Owner::new(execution.clone(), process.clone().into(), 1, 1)?;
            let startup = StartupContext {
                deadline: Instant::now()
                    + if cancelled {
                        Duration::from_secs(2)
                    } else {
                        Duration::from_millis(100)
                    },
                cancellation: process.clone().into(),
            };
            let (entered, entering) = oneshot::channel();
            let (release, releasing) = std::sync::mpsc::sync_channel(0);
            let mut pending = Box::pin(Owner::startup_native(&owner, startup, move |_, _| {
                entered
                    .send(())
                    .map_err(|_| io::ErrorKind::ConnectionAborted)?;
                releasing
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(io::Error::other)?;
                Ok(17u64)
            }));
            runtime.block_on(async {
                tokio::select! {
                    result = pending.as_mut() => { result?; Err(io::Error::other("startup completed before release")) },
                    entered = tokio::time::timeout(Duration::from_secs(1), entering) => { entered.map_err(io::Error::other)?.map_err(io::Error::other)?; Ok(()) },
                }
            })?;
            if cancelled {
                process.cancel();
            } else {
                runtime.block_on(async {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                });
            }
            runtime.block_on(async {
                assert!(
                    tokio::time::timeout(Duration::from_millis(20), pending.as_mut())
                        .await
                        .is_err()
                );
            });
            assert_eq!(owner.native_active.load(Ordering::Acquire), 1);
            release.send(())?;
            let result = runtime.block_on(pending);
            assert!(result.is_err_and(|error| error.kind()
                == if cancelled {
                    io::ErrorKind::ConnectionAborted
                } else {
                    io::ErrorKind::TimedOut
                }));
            assert_eq!(owner.native_active.load(Ordering::Acquire), 0);
            runtime.block_on(owner.stop())?;
            drop(owner);
            drop(process);
            drop(execution);
            drop(runtime);
        }
        Ok(())
    }

    #[test]
    fn startup_native_count_and_bytes_refuse_before_callback_then_recover(
    ) -> Result<(), Box<dyn Error>> {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) = RuntimeOwner::build(
            tokio::runtime::Builder::new_current_thread().enable_all(),
            original.clone(),
        )?
        .into();
        let process = Authority::new(original.clone())?;
        let owner = Owner::new(execution.clone(), process.clone().into(), 1, 1)?;
        let startup = StartupContext {
            deadline: Instant::now() + Duration::from_secs(2),
            cancellation: process.clone().into(),
        };
        let called = Arc::new(AtomicBool::new(false));
        let pressure = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or("startup pressure fixture")?;
        let invoked = Arc::clone(&called);
        assert!(runtime
            .block_on(Owner::startup_native(
                &owner,
                startup.clone(),
                move |_, _| {
                    invoked.store(true, Ordering::Release);
                    Ok(())
                }
            ))
            .is_err());
        assert!(!called.load(Ordering::Acquire));
        assert_eq!(owner.native_active.load(Ordering::Acquire), 0);
        drop(pressure);
        let (entered, entering) = oneshot::channel();
        let (release, releasing) = std::sync::mpsc::sync_channel(0);
        let mut first = Box::pin(Owner::startup_native(
            &owner,
            startup.clone(),
            move |_, _| {
                entered
                    .send(())
                    .map_err(|_| io::ErrorKind::ConnectionAborted)?;
                releasing
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(io::Error::other)?;
                Ok(())
            },
        ));
        runtime.block_on(async {
            tokio::select! {
                result = first.as_mut() => { result?; Err(io::Error::other("startup completed before release")) },
                entered = tokio::time::timeout(Duration::from_secs(1), entering) => { entered.map_err(io::Error::other)?.map_err(io::Error::other)?; Ok(()) },
            }
        })?;
        let invoked = Arc::clone(&called);
        let refused = runtime.block_on(Owner::startup_native(
            &owner,
            startup.clone(),
            move |_, _| {
                invoked.store(true, Ordering::Release);
                Ok(())
            },
        ));
        assert!(refused.is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock));
        assert!(!called.load(Ordering::Acquire));
        release.send(())?;
        runtime.block_on(first)?;
        assert_eq!(
            runtime.block_on(Owner::startup_native(&owner, startup, |_, _| Ok(19u64)))?,
            19
        );
        runtime.block_on(owner.stop())?;
        drop(owner);
        drop(process);
        drop(execution);
        drop(runtime);
        Ok(())
    }
}
