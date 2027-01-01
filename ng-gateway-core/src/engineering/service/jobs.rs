//! Owned task admission, cancellation, dispatch and native joins.

use super::{EngineeringService, Job, JobAuthority, Reply, Work};
use crate::engineering::quota_meter::EngineeringJobQuota;
use ng_gateway_domain::{
    domain::engineering::EngineeringOriginal,
    error::{engineering::EngineeringError, NGError, NGResult},
    ports::engineering::EngineeringOutput,
    web::input::{InputRetention, RequestInput},
};
use ng_gateway_runtime::admission::{
    blocking::{BlockingCompletion, BlockingJob, BlockingWork},
    task::TaskSet,
    ByteBudget,
};
use std::{
    future::Future,
    io::ErrorKind as StdErrorKind,
    sync::{atomic::Ordering, Arc},
    time::Duration,
};
use tokio::{
    runtime::{Handle, PreparedBlockingTask},
    sync::oneshot,
    time::{timeout_at, Instant},
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

/// Unaccepted work drops its captures before data reservations and logical authority.
struct NativeJob<F, R> {
    work: F,
    retained: R,
    authority: Option<JobAuthority>,
}

impl<F, R> NativeJob<F, R> {
    /// Borrow retained resources during execution and return the entire result without flattening.
    fn run<T>(self) -> (T, R, Option<JobAuthority>)
    where
        F: FnOnce(&mut R) -> T,
    {
        // Local declaration order also keeps authority last during unwinding.
        let Self {
            authority,
            mut retained,
            work,
        } = self;
        let value = work(&mut retained);
        (value, retained, authority)
    }
}

impl Job {
    /// Acquire the existing service count; the supplied retention is never replaced by a new domain.
    pub(super) fn admit(
        jobs: &EngineeringJobQuota,
        input: Option<InputRetention>,
    ) -> Result<Self, EngineeringError> {
        let permit = jobs
            .reserve()
            .ok_or(EngineeringError::Capacity("owned engineering jobs"))?;
        Ok(Self {
            authority: Some(JobAuthority {
                _input: input,
                _permit: permit,
            }),
        })
    }

    /// Keep callback data, explicit reservations and job authority in the real native owner.
    /// Cleanup deliberately inherits its caller's checks; no new deadline or cancellation fence is added here.
    pub(super) fn blocking<'a, F, R, T>(
        &'a mut self,
        runtime: &'a Handle,
        original: &'a ByteBudget,
        retained: R,
        work: F,
    ) -> impl Future<Output = Result<(T, R), EngineeringError>> + Send + 'a
    where
        F: FnOnce(&mut R) -> T + Send + 'static,
        R: Send + 'static,
        T: Send + 'static,
    {
        // A never-polled future must also destroy work captures before reservations.
        let mut packet = NativeJob {
            work,
            retained,
            authority: None,
        };
        async move {
            packet.authority = Some(self.authority.take().ok_or(EngineeringError::Integrity(
                "engineering job authority is absent",
            ))?);
            let (work, result) = BlockingWork::new(original, move || move || Ok(packet.run()))
                .map_err(|error| {
                    if error.kind() == StdErrorKind::OutOfMemory {
                        EngineeringError::Capacity("engineering native data storage")
                    } else {
                        EngineeringError::io("prepare engineering native data", error)
                    }
                })?;
            let (job, completed): (BlockingJob, BlockingCompletion) = work.into();
            let native = PreparedBlockingTask::new(runtime, move || job.run_to_completion())
                .try_spawn()
                .map_err(|(error, refused)| {
                    drop(refused);
                    EngineeringError::io("submit engineering native work", error)
                })?;
            native
                .await
                .map_err(|error| EngineeringError::Task(error.to_string()))?;
            completed.finish();
            let (value, retained, authority) = result
                .await
                .map_err(|error| EngineeringError::io("receive engineering native data", error))?;
            self.authority = authority;
            Ok((value, retained))
        }
    }
}

/// Dropping an HTTP observer cancels its owned job without dropping worker handles.
struct CallerWait {
    cancelled: CancellationToken,
}
impl Drop for CallerWait {
    fn drop(&mut self) {
        self.cancelled.cancel();
    }
}

impl EngineeringService {
    /// Reclaim actual completed handles before one task factory; never retry allocation.
    /// A nested material read can coexist with its bounded postcompile completion task.
    async fn prepare_task_slot(&self, tasks: &mut TaskSet<()>, deadline: Instant) -> NGResult<()> {
        while let Some(result) = tasks.try_join_next() {
            result.map_err(|error| EngineeringError::Task(error.to_string()))?;
        }
        let capacity = self
            .settings
            .max_jobs
            .checked_mul(2)
            .ok_or(EngineeringError::Capacity(
                "engineering task registry layout",
            ))?;
        while tasks.len() >= capacity {
            let result = timeout_at(deadline, tasks.join_next())
                .await
                .map_err(|_| EngineeringError::Deadline)?
                .ok_or(EngineeringError::Stopping)?;
            result.map_err(|error| EngineeringError::Task(error.to_string()))?;
        }
        self.check(&self.stopped, deadline).map_err(NGError::from)
    }

    /// Submit into an owned task, then bound the caller's observation lifetime separately.
    pub(super) async fn submit(
        &self,
        work: Work,
        requested_deadline: Option<Instant>,
    ) -> NGResult<Reply> {
        self.submit_job(
            requested_deadline,
            move |service, job, cancelled, deadline| async move {
                service.run(work, job, &cancelled, deadline).await
            },
        )
        .await
    }

    /// Retain a typed job input, its execution slot and its original deadline in the worker.
    pub(super) async fn submit_job<T, F>(
        &self,
        requested_deadline: Option<Instant>,
        run: impl FnOnce(Arc<Self>, Job, CancellationToken, Instant) -> F + Send + 'static,
    ) -> NGResult<T>
    where
        T: Send + 'static,
        F: Future<Output = NGResult<T>> + Send + 'static,
    {
        if self.stopping.load(Ordering::Acquire) {
            return Err(EngineeringError::Stopping.into());
        }
        let job = Job::admit(&self.jobs, None)?;
        let configured_deadline =
            Instant::now() + Duration::from_millis(self.settings.request_timeout_ms);
        let deadline = requested_deadline.map_or(configured_deadline, |deadline| {
            deadline.min(configured_deadline)
        });
        self.check(&self.stopped, deadline)?;
        let cancelled = self.stopped.child_token();
        let (send, receive) = oneshot::channel();
        {
            let mut tasks = self.tasks.lock().await;
            self.prepare_task_slot(&mut tasks, deadline).await?;
            if self.stopping.load(Ordering::Acquire) {
                return Err(EngineeringError::Stopping.into());
            }
            let service = self.owner.upgrade().ok_or(EngineeringError::Stopping)?;
            let job_cancel = cancelled.clone();
            tasks
                .try_spawn_on(&self.runtime, move || async move {
                    let result = run(service, job, job_cancel, deadline).await;
                    if send.send(result).is_err() {
                        debug!("engineering worker completed after its caller disconnected");
                    }
                })
                .map_err(|_| EngineeringError::Capacity("engineering task metadata"))?;
        }
        let waiter = CallerWait { cancelled };
        let result = timeout_at(deadline, receive).await;
        drop(waiter);
        match result {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => Err(EngineeringError::Task(error.to_string()).into()),
            Err(_) => Err(EngineeringError::Deadline.into()),
        }
    }

    /// HTTP input and both outcomes stay inside the actual worker through every native join.
    pub(super) async fn submit_input(
        &self,
        input: RequestInput<Work>,
        requested: Option<Instant>,
    ) -> RequestInput<NGResult<Reply>> {
        let failed = input.context();
        let prepared = (|| {
            if !input
                .origin()
                .allocation_budget()
                .is_same_domain(&self.original)
                || input.check().is_err()
            {
                return Err(EngineeringError::Stopping.into());
            }
            let configured = input
                .origin()
                .received_at()
                .checked_add(Duration::from_millis(self.settings.request_timeout_ms))
                .ok_or(EngineeringError::Deadline)?;
            let deadline = Instant::from_std(
                input
                    .origin()
                    .deadline()
                    .map_or(configured, |resource| resource.min(configured)),
            );
            let deadline = requested.map_or(deadline, |requested| requested.min(deadline));
            self.check(&self.stopped, deadline)?;
            let retention = input.context().into_parts().retention;
            let job = Job::admit(&self.jobs, Some(retention))?;
            let channel = oneshot::channel();
            Ok::<_, NGError>((deadline, job, channel))
        })();
        let (deadline, job, (send, receive)) = match prepared {
            Ok(value) => value,
            Err(error) => return input.map(|_| Err(error)),
        };
        let cancelled = self.stopped.child_token();
        {
            let mut tasks = self.tasks.lock().await;
            if let Err(error) = self.prepare_task_slot(&mut tasks, deadline).await {
                return input.map(|_| Err(error));
            }
            if self.stopping.load(Ordering::Acquire) || input.check().is_err() {
                return input.map(|_| Err(EngineeringError::Stopping.into()));
            }
            let service = match self.owner.upgrade() {
                Some(service) => service,
                None => return input.map(|_| Err(EngineeringError::Stopping.into())),
            };
            let job_cancel = cancelled.clone();
            if tasks
                .try_spawn_on(&self.runtime, move || async move {
                    let result =
                        input
                            .then(|work| async move {
                                service.run(work, job, &job_cancel, deadline).await
                            })
                            .await;
                    drop(send.send(result));
                })
                .is_err()
            {
                return failed
                    .map(|()| Err(EngineeringError::Capacity("engineering task metadata").into()));
            }
        }
        let waiter = CallerWait { cancelled };
        let result = timeout_at(deadline, receive).await;
        drop(waiter);
        match result {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => {
                failed.map(|()| Err(EngineeringError::Task(error.to_string()).into()))
            }
            Err(_) => failed.map(|()| Err(EngineeringError::Deadline.into())),
        }
    }

    /// Reject expiry/stop at every publication boundary without aborting owned cleanup.
    pub(super) fn check(
        &self,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> Result<(), EngineeringError> {
        if self.stopping.load(Ordering::Acquire) || cancelled.is_cancelled() {
            Err(EngineeringError::Stopping)
        } else if Instant::now() >= deadline {
            Err(EngineeringError::Deadline)
        } else {
            Ok(())
        }
    }

    /// Execute one accepted job; all blocking tasks are awaited before releasing its slot.
    pub(super) async fn run(
        &self,
        work: Work,
        mut job: Job,
        cancelled: &CancellationToken,
        deadline: Instant,
    ) -> NGResult<Reply> {
        self.check(cancelled, deadline)?;
        match work {
            Work::Compilation(compiler) => self
                .compile_native(job, compiler, cancelled, deadline)
                .await
                .map(Reply::Compilation),
            Work::Document { bytes, principal } => self
                .store_document(job, bytes, principal, cancelled, deadline)
                .await
                .map(Reply::Import),
            Work::Info { digest } => {
                let info = self.info(digest).await?;
                self.check(cancelled, deadline)?;
                drop(job);
                Ok(Reply::Info(info))
            }
            Work::Contract { channel_id } => {
                if channel_id <= 0 {
                    return Err(EngineeringError::InvalidInput(
                        "IED contract channel identity must be positive".into(),
                    )
                    .into());
                }
                let output = self.reserve_page()?;
                let page = self
                    .capture_store
                    .current_contract(channel_id, self.settings.max_browse_bytes)
                    .await?;
                self.check(cancelled, deadline)?;
                drop(job);
                Ok(Reply::Contract(Box::new(EngineeringOutput::new(
                    page,
                    Box::new(output),
                ))))
            }
            Work::VerifyPublication {
                channel_id,
                revision,
            } => self
                .verify_revision(job, channel_id, revision, cancelled, deadline)
                .await
                .map(|()| Reply::VerifiedPublication),
            Work::Publication {
                digest,
                request,
                coordinator,
            } => self
                .build_proposal(job, digest, request, coordinator, cancelled, deadline)
                .await
                .map(Reply::Publication),
            Work::Import { bytes, principal } => self
                .store_scl(job, bytes, principal, cancelled, deadline)
                .await
                .map(Reply::Import),
            Work::Nsd {
                role,
                bytes,
                principal,
            } => self
                .store_namespace(job, role, bytes, principal, cancelled, deadline)
                .await
                .map(Reply::Import),
            Work::Preview {
                digest,
                offset,
                limit,
            } => self
                .preview_page(job, digest, offset, limit, cancelled, deadline)
                .await
                .map(Reply::Preview),
            Work::Original { digest, max_bytes } => {
                let info = self.info(digest).await?;
                let (source, bytes) = self.read_original_bytes(&mut job, info, max_bytes).await?;
                self.check(cancelled, deadline)?;
                drop(job);
                Ok(Reply::Original(EngineeringOriginal { source, bytes }))
            }
            Work::ModelInput {
                digest,
                max_bytes,
                max_model_bytes,
            } => {
                let source = self
                    .verified_model_input(
                        &mut job,
                        digest,
                        max_bytes,
                        max_model_bytes,
                        cancelled,
                        deadline,
                    )
                    .await?;
                drop(job);
                Ok(Reply::ModelInput(source))
            }
            Work::Mapping { digest, request } => self
                .mapping_page(job, digest, request, cancelled, deadline)
                .await
                .map(Reply::Mapping),
            Work::GooseSource(request) => self
                .goose_source_plan(job, request, cancelled, deadline)
                .await
                .map(Reply::GooseSource),
            Work::Comparison(request) => self
                .comparison_page(job, request, cancelled, deadline)
                .await
                .map(Reply::Comparison),
            Work::Browse { digest, request } => self
                .browse_page(job, digest, request, cancelled, deadline)
                .await
                .map(Reply::Browse),
        }
    }
}
