#[path = "../collector_concurrency.rs"]
mod concurrency;
#[cfg(ng_measurement)]
pub mod preparation_observer;
#[cfg(ng_measurement)]
use crate::dirty_observation;
use crate::{
    collection::plan::{CollectionPlanRequest, CompiledChannelPlan, CompiledGroupBackend},
    native_operation::ComponentBackend,
    southward::{
        ingress::{collection::CollectionAttempt, ChannelSampleIngress},
        native_driver::RuntimeDriver,
        NGSouthwardManager,
    },
};
use chrono::Utc;
use concurrency::CollectionConcurrency;
use futures::{stream as futures_stream, StreamExt};
use ng_gateway_common::metrics::{
    southward::{CollectBatchOutcome, SouthwardChannelMetricHandles},
    NGMetricsHub,
};
use ng_gateway_domain::{
    core::metrics::CollectorMetricsSnapshot,
    error::{NGError, NGResult},
    settings::Collector,
};
use ng_gateway_models::{collection::CollectionPlanCacheKey, generation::SessionGeneration};
#[cfg(ng_measurement)]
use ng_gateway_native::collection_observation;
use ng_gateway_native::operation::NativeObject;
use ng_gateway_runtime::allocation::Shared;
use ng_gateway_sdk::{
    collection::{CollectionOutcome, CollectionReceipt},
    error::DriverError,
    ingress::{IngressGeneration, SampleIngress},
    retry::{RetryController, RetryDecision, RetryPolicy},
};
#[cfg(ng_measurement)]
use preparation_observer::FirstUse;
#[cfg(ng_measurement)]
use std::io::Result as StdResult;
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    sync::{Mutex, RwLock},
    task::JoinHandle,
    time::{self, interval, sleep, MissedTickBehavior},
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, instrument, warn, Instrument};

/// Flush collection preparation and native ABI traces after the owning runtime has retired.
#[cfg(ng_measurement)]
pub fn write_observations() -> StdResult<()> {
    preparation_observer::write()
        .and(collection_observation::write())
        .and(dirty_observation::write())
}

enum GroupOutcome {
    Native(Shared<NativeObject>),
    Fixture(CollectionOutcome),
}

#[derive(Debug)]
struct GroupCollectError {
    error: NGError,
    is_timeout: bool,
}

/// Context for a group collection execution
struct GroupCollectContext {
    deadline: Instant,
    ingress: Arc<ChannelSampleIngress>,
    retry_policy: RetryPolicy,
    semaphore: Arc<CollectionConcurrency>,
    metrics_hub: Arc<NGMetricsHub>,
    prom: Option<Arc<SouthwardChannelMetricHandles>>,
    token: CancellationToken,
}

impl GroupCollectContext {
    /// A retry must still belong to exactly the negotiated plan.
    fn permits_retry(
        &self,
        driver: &RuntimeDriver,
        source: IngressGeneration,
        key: CollectionPlanCacheKey,
    ) -> bool {
        self.ingress.generation().ok() == Some(source)
            && driver.session_capabilities(source).ok().flatten() == Some(key.capabilities)
    }
}

/// Collection engine with enhanced performance and reliability
#[derive(Clone)]
pub struct NGCollector {
    /// Runtime of the gateway owner; HTTP workers must never own collection tasks.
    host_runtime: Handle,
    /// Engine configuration
    config: Collector,
    /// Channel manager reference
    southward_manager: Arc<NGSouthwardManager>,
    /// Metrics hub (single source of truth).
    metrics_hub: Arc<NGMetricsHub>,
    /// Collection tasks by channel ID
    collection_tasks: Arc<RwLock<HashMap<i32, JoinHandle<()>>>>,
    /// Serialize replacement/removal so two callers cannot orphan an old task.
    task_lifecycle: Arc<Mutex<Option<String>>>,
    /// Master cancellation token
    master_token: CancellationToken,
    /// Channel-specific cancellation tokens
    channel_tokens: Arc<RwLock<HashMap<i32, CancellationToken>>>,
    /// Fixed semaphore for bounded concurrency
    semaphore: Arc<CollectionConcurrency>,
}

impl NGCollector {
    async fn refresh_active_tasks_metric(&self) {
        // Best-effort: number of per-channel collection tasks currently registered.
        let n = self.collection_tasks.read().await.len() as u64;
        self.metrics_hub.set_collector_active_tasks(n);
    }

    /// Create a new collection engine
    pub fn new(
        config: Collector,
        southward_manager: Arc<NGSouthwardManager>,
        metrics_hub: Arc<NGMetricsHub>,
        master_token: CancellationToken,
        host_runtime: Handle,
    ) -> Self {
        let max_concurrency = config.max_concurrent_collections();
        Self {
            host_runtime,
            config,
            southward_manager,
            metrics_hub,
            collection_tasks: Arc::new(RwLock::new(HashMap::new())),
            task_lifecycle: Arc::new(Mutex::new(None)),
            master_token,
            channel_tokens: Arc::new(RwLock::new(HashMap::new())),
            semaphore: Arc::new(CollectionConcurrency::new(max_concurrency)),
        }
    }

    /// Change admission capacity while retaining ownership of all active permits.
    pub fn set_max_concurrent_collections(&self, max: usize) -> NGResult<()> {
        self.semaphore.set_limit(max)
    }

    #[instrument(name = "collection-start", skip_all)]
    /// Start the collection engine
    pub async fn start(&self) -> NGResult<()> {
        let mut lifecycle = self.task_lifecycle.lock().await;
        if self.master_token.is_cancelled() || lifecycle.is_some() {
            return Err(NGError::InvalidStateError(
                "Collector cannot restart after stopping; construct a new owner".into(),
            ));
        }
        if !self.collection_tasks.read().await.is_empty() {
            return Err(NGError::InvalidStateError(
                "Collector is already running".into(),
            ));
        }

        // Create channel-specific cancellation tokens
        let channel_ids = self.southward_manager.get_collectable_channels();
        for channel_id in &channel_ids {
            let channel_token = self.master_token.child_token();
            self.channel_tokens
                .write()
                .await
                .insert(*channel_id, channel_token);
        }

        // Registration performs no protocol I/O. Keep it in this owner so cancellation
        // cannot detach bootstrap tasks that publish new collectors after shutdown.
        let mut started = 0;
        for channel_id in channel_ids {
            if let Err(error) = self.start_channel_collection(channel_id).await {
                let cleanup = self.drain_collection_tasks(&mut lifecycle).await;
                return Err(NGError::InitializationError(format!(
                    "Channel {channel_id} collector registration failed: {error}; cleanup={cleanup:?}"
                )));
            }
            started += 1;
        }
        info!(started, "Collection engine started");
        self.refresh_active_tasks_metric().await;
        Ok(())
    }

    #[instrument(name = "channel-collection-start", skip_all)]
    /// Start collection for a specific channel
    async fn start_channel_collection(&self, channel_id: i32) -> NGResult<()> {
        let channel =
            self.southward_manager
                .get_channel(channel_id)
                .ok_or(NGError::InitializationError(format!(
                    "Channel {channel_id} not found"
                )))?;

        if !channel.config.collectable() {
            return Ok(());
        }

        debug!("🔄 Starting collection for channel id: [{channel_id}]");

        let channel_token = self
            .channel_tokens
            .read()
            .await
            .get(&channel_id)
            .cloned()
            .ok_or(NGError::InitializationError(format!(
                "No token for channel {channel_id}"
            )))?;

        let period_ms = channel.config.period().unwrap_or(10000);
        let southward_manager = Arc::clone(&self.southward_manager);
        let metrics_hub = Arc::clone(&self.metrics_hub);
        let config = self.config.clone();
        let semaphore = Arc::clone(&self.semaphore);
        let channel_name = channel.config.name().to_string();
        let driver_id = channel.config.driver_id();

        // Bind a per-channel span so logs can be attributed to `channel_id` without
        // requiring every log callsite to manually include the field.
        let span = tracing::info_span!(
            "southward-channel",
            channel_id = channel_id,
            channel_name = %channel_name,
            driver_id = driver_id
        );

        // Acquire publication ownership before spawning. There must be no await between
        // creating the task and retaining its handle in the collection owner.
        let mut tasks = self.collection_tasks.write().await;
        if tasks.contains_key(&channel_id) {
            return Err(NGError::InvalidStateError(format!(
                "Channel {channel_id} collector is already registered"
            )));
        }
        let task = self.host_runtime.spawn(async move {
            let mut interval = interval(Duration::from_millis(period_ms as u64));
            interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
            let channel_name = channel_name.clone();

            // Add jitter to prevent thundering herd effect
            let jitter =
                Duration::from_millis((channel_id as u64 * 37) % (period_ms as u64 / 10).max(1));
            tokio::select! {
                _ = channel_token.cancelled() => return,
                _ = sleep(jitter) => {}
            }

            info!(
                "✅ Channel [{channel_name}] collection task started with {period_ms}ms interval"
            );

            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        if let Err(e) = Self::collect_channel_data(
                            channel_id,
                            &channel_name,
                            &southward_manager,
                            &metrics_hub,
                            &config,
                            &semaphore,
                            &channel_token,
                        ).await {
                            error!(error=%e, "❌ Failed to collect data for channel [{channel_name}]");
                        }
                    }
                    _ = channel_token.cancelled() => {
                        info!("📨 Channel [{channel_name}] collection cancelled");
                        break;
                    }
                }
            }
        }.instrument(span));

        tasks.insert(channel_id, task);

        Ok(())
    }

    /// Record one collector cycle with unified success/fail/timeout semantics.
    fn record_collector_cycle(
        metrics_hub: &NGMetricsHub,
        ok: bool,
        is_timeout: bool,
        elapsed_ns: u64,
        elapsed_seconds: f64,
    ) {
        if ok {
            metrics_hub.record_collector_cycle_success(elapsed_ns, elapsed_seconds);
        } else if is_timeout {
            metrics_hub.record_collector_cycle_timeout(elapsed_ns, elapsed_seconds);
        } else {
            metrics_hub.record_collector_cycle_fail(elapsed_ns, elapsed_seconds);
        }
    }

    /// Execute one compiled driver group call using only per-tick dynamic state.
    async fn collect_one_group(
        driver: RuntimeDriver,
        channel_plan: Arc<CompiledChannelPlan>,
        group_idx: usize,
        ctx: GroupCollectContext,
        initial: CollectionAttempt,
    ) -> Result<CollectionReceipt, GroupCollectError> {
        let started = Instant::now();
        let group = &channel_plan.groups[group_idx];
        let expected = Arc::clone(&group.expected);
        let identity = initial.context().identity();
        #[cfg(ng_measurement)]
        let mut first_use = FirstUse::new(group.take_first_use_probe(), identity);
        let mut attempt = Some(initial);
        let mut retry =
            RetryController::try_from(&ctx.retry_policy).map_err(|error| GroupCollectError {
                error: NGError::ConfigurationError(error.to_string()),
                is_timeout: false,
            })?;
        let sem = Arc::clone(&ctx.semaphore);
        loop {
            let owner = match attempt.take() {
                Some(owner) => owner,
                None => ctx
                    .ingress
                    .begin_collection(
                        identity.generation,
                        Arc::clone(&expected),
                        ctx.deadline,
                        ctx.token.clone(),
                    )
                    .map_err(|error| GroupCollectError {
                        error: NGError::DriverError(error.to_string()),
                        is_timeout: Instant::now() >= ctx.deadline,
                    })?,
            };
            let context = owner.context().clone();
            let mut retryable = true;
            let result = context
                .run(async {
                    let _permit = sem.acquire().await?;
                    match (&driver.backend(), &group.backend) {
                        (ComponentBackend::Native(native), CompiledGroupBackend::Native(plan)) => {
                            #[cfg(ng_measurement)]
                            first_use.observe(context.identity());
                            native
                                .collect(plan, &context)
                                .await
                                .map(GroupOutcome::Native)
                        }
                        (
                            ComponentBackend::Fixture(_),
                            CompiledGroupBackend::Fixture(protocol_plan),
                        ) => {
                            #[cfg(ng_measurement)]
                            first_use.observe(context.identity());
                            driver
                                .execute_fixture_plan(protocol_plan, context.clone())
                                .await
                                .map(GroupOutcome::Fixture)
                        }
                        _ => Err(DriverError::InvalidStateError(
                            "compiled collection plan backend mismatch".into(),
                        )),
                    }
                })
                .await;
            let local_timeout = matches!(&result, Err(DriverError::Timeout(_)));
            let result = match result {
                Ok(outcome) => {
                    retryable = false;
                    match outcome {
                        GroupOutcome::Native(outcome) => owner.finish_native(&outcome),
                        GroupOutcome::Fixture(outcome) => owner.finish(outcome),
                    }
                    .map_err(|error| NGError::DriverError(error.to_string()))
                }
                Err(error) => {
                    if matches!(
                        error,
                        DriverError::ValidationError(_) | DriverError::ConfigurationError(_)
                    ) {
                        retryable = false;
                    }
                    drop(owner);
                    Err(NGError::DriverError(error.to_string()))
                }
            };
            let elapsed = started.elapsed();
            let ok = result
                .as_ref()
                .is_ok_and(|receipt| receipt.failed_points == 0);
            let is_timeout = local_timeout || Instant::now() >= ctx.deadline;
            if let Some(prom) = &ctx.prom {
                let now_ms = Utc::now().timestamp_millis().max(0) as u64;
                prom.record_collect_batch(
                    group.device_ids.iter().copied(),
                    CollectBatchOutcome {
                        ok,
                        is_timeout,
                        points: expected.plan().points().len() as u64,
                        elapsed_ns: elapsed.as_nanos().min(u64::MAX as u128) as u64,
                        elapsed_seconds: elapsed.as_secs_f64(),
                        now_ms,
                    },
                );
            }
            if ok {
                Self::record_collector_cycle(
                    &ctx.metrics_hub,
                    true,
                    false,
                    elapsed.as_nanos().min(u64::MAX as u128) as u64,
                    elapsed.as_secs_f64(),
                );
                return result.map_err(|error| GroupCollectError {
                    error,
                    is_timeout: false,
                });
            }
            let error = match result {
                Ok(receipt) => NGError::DriverError(format!(
                    "collection accepted with {} unavailable or missing points",
                    receipt.failed_points
                )),
                Err(error) => error,
            };
            let delay = if retryable && !ctx.token.is_cancelled() && Instant::now() < ctx.deadline {
                match retry.on_failure() {
                    RetryDecision::RetryAfter(delay) => Some(delay),
                    RetryDecision::Exhausted => None,
                }
            } else {
                None
            };
            if let Some(delay) = delay {
                let mut lifecycle = driver.subscribe_connection_state();
                lifecycle.borrow_and_update();
                if ctx.permits_retry(&driver, identity.generation, channel_plan.cache_key) {
                    tokio::select! {
                        biased;
                        _ = ctx.token.cancelled() => {}
                        _ = lifecycle.changed() => {}
                        _ = time::sleep_until(ctx.deadline.into()) => {}
                        _ = sleep(delay) => {
                            if ctx.permits_retry(&driver, identity.generation, channel_plan.cache_key) {
                                if local_timeout {
                                    ctx.metrics_hub.inc_collector_retries_timeout();
                                } else {
                                    ctx.metrics_hub.inc_collector_retries_error();
                                }
                                continue;
                            }
                        }
                    }
                }
            }
            Self::record_collector_cycle(
                &ctx.metrics_hub,
                false,
                is_timeout,
                elapsed.as_nanos().min(u64::MAX as u128) as u64,
                elapsed.as_secs_f64(),
            );
            return Err(GroupCollectError { error, is_timeout });
        }
    }

    /// Execute one real production collector tick for unit verification.
    #[cfg(test)]
    pub(crate) async fn collect_channel_once(
        &self,
        channel_id: i32,
        channel_name: &str,
    ) -> NGResult<()> {
        Self::collect_channel_data(
            channel_id,
            channel_name,
            &self.southward_manager,
            &self.metrics_hub,
            &self.config,
            &self.semaphore,
            &self.master_token,
        )
        .await
    }

    #[instrument(name = "channel-collection", skip_all)]
    /// Execute one polling tick using the channel's capability-fenced compiled plan.
    async fn collect_channel_data(
        channel_id: i32,
        channel_name: &str,
        southward_manager: &Arc<NGSouthwardManager>,
        metrics_hub: &Arc<NGMetricsHub>,
        config: &Collector,
        semaphore: &Arc<CollectionConcurrency>,
        cancellation_token: &CancellationToken,
    ) -> NGResult<()> {
        if cancellation_token.is_cancelled() {
            return Ok(());
        }
        if !southward_manager.is_channel_collectable(channel_id) {
            return Ok(());
        }

        let (ingress, planner, driver, prom) = {
            let channel = southward_manager.get_channel(channel_id).ok_or_else(|| {
                NGError::InvalidStateError(format!("channel {channel_id} disappeared"))
            })?;
            (
                Arc::clone(&channel.ingress),
                Arc::clone(&channel.collection_planner),
                channel.driver.clone(),
                Some(Arc::clone(&channel.prom)),
            )
        };

        let generation = match ingress.generation() {
            Ok(gen) => gen,
            Err(_) => {
                planner.invalidate();
                return Ok(());
            }
        };
        let cycle = ingress
            .collection_cycle(generation)
            .map_err(|error| NGError::DriverError(error.to_string()))?;
        let Some(session_generation) = SessionGeneration::from_raw(generation.session_epoch.get())
        else {
            planner.invalidate();
            return Ok(());
        };

        // Never reuse a compiled plan while session capabilities are unknown (`None`).
        let capabilities = match driver
            .session_capabilities(generation)
            .map_err(|error| NGError::DriverError(error.to_string()))?
        {
            Some(caps) => caps,
            None => {
                planner.invalidate();
                debug!(
                    channel_id,
                    "Channel [{channel_name}] session capabilities not yet negotiated; skipping tick"
                );
                return Ok(());
            }
        };

        let profile = driver
            .collector_concurrency_profile()
            .map_err(|error| NGError::DriverError(error.to_string()))?;
        let cache_key = CollectionPlanCacheKey {
            activation_generation: cycle.before.activation_generation,
            session_generation,
            capabilities,
            concurrency_profile: u16::try_from(profile.get()).unwrap_or(u16::MAX),
        };

        let start_time = Instant::now();
        let deadline = start_time
            .checked_add(Duration::from_millis(config.collection_timeout_ms().max(1)))
            .ok_or_else(|| NGError::InvalidStateError("collection deadline overflow".into()))?;

        let compiled = match planner.get_or_compile(
            CollectionPlanRequest {
                channel_id,
                cache_key,
                max_in_flight: profile.get(),
                generation,
                driver: &driver,
                ingress: &ingress,
                southward_manager,
            },
            &cycle,
        ) {
            Ok(compiled) => compiled,
            Err(error) => {
                let elapsed = start_time.elapsed();
                Self::record_collector_cycle(
                    metrics_hub,
                    false,
                    Instant::now() >= deadline,
                    elapsed.as_nanos().min(u128::from(u64::MAX)) as u64,
                    elapsed.as_secs_f64(),
                );
                if let Err(disposition) = ingress.fail_collection_plan(&cycle) {
                    warn!(channel_id, %disposition, "Failed to publish collection compilation disposition");
                }
                return Err(error);
            }
        };
        if compiled.groups.is_empty() {
            debug!("📭 Channel [{channel_name}] no collectable points; skipping tick");
            return Ok(());
        }

        let retry_policy = config.retry_policy();
        let max_in_flight = compiled.max_in_flight;
        let mut successful = 0;
        let mut failed = 0;
        let mut timeouts = 0;

        // Register all groups before the first transport wait. The admitted array
        // and every queued cancellation owner stay charged through drain or drop.
        let attempts = match ingress.begin_cycle(
            &cycle,
            compiled.groups.iter().map(|group| &group.expected),
            deadline,
            cancellation_token,
        ) {
            Ok(attempts) => attempts,
            Err(error) => {
                if let Err(disposition) = ingress.fail_collection_plan(&cycle) {
                    warn!(channel_id,%disposition,"Failed to publish collection admission disposition");
                }
                return Err(NGError::DriverError(error.to_string()));
            }
        };
        drop(cycle);

        let mut stream =
            futures_stream::iter(attempts.into_iter())
                .map(|(group_idx, attempt)| {
                    let driver = driver.clone();
                    let compiled = Arc::clone(&compiled);
                    let ctx = GroupCollectContext {
                        deadline,
                        ingress: Arc::clone(&ingress),
                        retry_policy,
                        semaphore: Arc::clone(semaphore),
                        metrics_hub: Arc::clone(metrics_hub),
                        prom: prom.clone(),
                        token: cancellation_token.clone(),
                    };
                    async move {
                        Self::collect_one_group(driver, compiled, group_idx, ctx, attempt).await
                    }
                })
                .buffer_unordered(max_in_flight);

        while let Some(result) = stream.next().await {
            match result {
                Ok(_) => {
                    successful += 1;
                }
                Err(e) => {
                    debug!(
                        channel_id,
                        error = %e.error,
                        is_timeout = e.is_timeout,
                        "Collection group failed"
                    );
                    if e.is_timeout {
                        timeouts += 1;
                    } else {
                        failed += 1;
                    }
                }
            }
        }

        let (current, total) = semaphore.snapshot()?;
        metrics_hub.set_collector_concurrency_permits(
            current as u64,
            total.saturating_sub(current) as u64,
        );

        let collection_duration_ms = start_time.elapsed().as_millis();
        debug!(
            "📈 Channel [{channel_name}] collection completed: {successful} successful, {failed} failed, {timeouts} timeouts, duration in {collection_duration_ms}ms"
        );

        Ok(())
    }

    #[instrument(name = "collection-engine-stop", skip_all)]
    /// Stop the collection engine gracefully
    pub async fn stop(&self) -> NGResult<()> {
        let mut failure = self.task_lifecycle.lock().await;
        self.master_token.cancel();
        self.drain_collection_tasks(&mut failure).await
    }

    /// Pause scheduled collection while retaining the engine's shutdown authority for resume.
    pub async fn pause(&self) -> NGResult<()> {
        let mut failure = self.task_lifecycle.lock().await;
        self.drain_collection_tasks(&mut failure).await
    }

    /// The lifecycle guard remains held by the caller; each joined handle stays in its table.
    async fn drain_collection_tasks(&self, failure: &mut Option<String>) -> NGResult<()> {
        for token in self.channel_tokens.read().await.values() {
            token.cancel();
        }
        let mut tasks = self.collection_tasks.write().await;
        while let Some((&channel_id, task)) = tasks.iter_mut().next() {
            // Await the stored handle by reference: caller timeout/cancellation cannot detach it.
            let result = task.await;
            tasks.remove(&channel_id);
            if let Err(error) = result {
                error!(channel_id,%error,"Collector task did not exit normally");
                failure.get_or_insert_with(|| error.to_string());
            }
        }
        drop(tasks);
        self.channel_tokens.write().await.clear();
        self.refresh_active_tasks_metric().await;
        match failure.as_ref() {
            Some(reason) => Err(NGError::ShutdownError(reason.clone())),
            None => Ok(()),
        }
    }

    /// Get current engine metrics
    pub async fn get_snapshot(&self) -> CollectorMetricsSnapshot {
        self.metrics_hub.snapshot_collector()
    }

    /// Add a new channel for collection
    pub async fn add_channel(&self, channel_id: i32) -> NGResult<()> {
        let mut lifecycle = self.task_lifecycle.lock().await;
        if self.master_token.is_cancelled() {
            return Err(NGError::InvalidStateError(
                "collector is stopping".to_string(),
            ));
        }
        if let Some(reason) = lifecycle.as_ref() {
            return Err(NGError::ShutdownError(reason.clone()));
        }
        if let Err(error) = self.remove_channel_task(channel_id).await {
            lifecycle.get_or_insert_with(|| error.to_string());
            return Err(error);
        }
        let channel_token = self.master_token.child_token();
        self.channel_tokens
            .write()
            .await
            .insert(channel_id, channel_token);
        self.start_channel_collection(channel_id).await?;
        self.refresh_active_tasks_metric().await;
        Ok(())
    }

    /// Remove a channel from collection
    pub async fn remove_channel(&self, channel_id: i32) -> NGResult<()> {
        let mut lifecycle = self.task_lifecycle.lock().await;
        if let Some(reason) = lifecycle.as_ref() {
            return Err(NGError::ShutdownError(reason.clone()));
        }
        if let Err(error) = self.remove_channel_task(channel_id).await {
            lifecycle.get_or_insert_with(|| error.to_string());
            return Err(error);
        }
        self.refresh_active_tasks_metric().await;
        Ok(())
    }

    async fn remove_channel_task(&self, channel_id: i32) -> NGResult<()> {
        if let Some(token) = self.channel_tokens.read().await.get(&channel_id) {
            token.cancel();
        }
        let mut tasks = self.collection_tasks.write().await;
        if let Some(task) = tasks.get_mut(&channel_id) {
            task.abort();
            let result = task.await;
            tasks.remove(&channel_id);
            if let Err(error) = result {
                if !error.is_cancelled() {
                    return Err(NGError::ShutdownError(error.to_string()));
                }
            }
        }
        drop(tasks);
        self.channel_tokens.write().await.remove(&channel_id);
        Ok(())
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    use dashmap::DashMap;
    use futures::poll;
    use ng_gateway_domain::settings::Southward;
    use ng_gateway_runtime::admission::ByteBudget;
    use ng_gateway_sdk::{engineering, revocation};
    use tokio::{runtime::Handle, sync::oneshot};

    fn collector() -> NGResult<NGCollector> {
        let metrics = Arc::new(NGMetricsHub::new()?);
        let manager = Arc::new(NGSouthwardManager::new(
            Arc::new(DashMap::new()),
            Arc::clone(&metrics),
            Arc::new(Southward::default()),
            Arc::new(revocation::Unavailable),
            Arc::new(engineering::Unavailable),
            {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(
                    root.checked_add(256 * 1024 * 1024)
                        .expect("test quota total"),
                )
                .expect("test budget admission")
            }
            .into(),
            Handle::current(),
        )?);
        Ok(NGCollector::new(
            Collector::default(),
            manager,
            metrics,
            CancellationToken::new(),
            Handle::current(),
        ))
    }

    #[tokio::test]
    async fn cancelling_shutdown_keeps_the_unfinished_task_owned_until_joined() -> NGResult<()> {
        let collector = collector()?;
        let (release, wait) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            assert!(wait.await.is_ok());
        });
        collector.collection_tasks.write().await.insert(7, task);
        let mut stopping = Box::pin(collector.stop());
        assert!(poll!(&mut stopping).is_pending());
        assert!(collector.master_token.is_cancelled());
        drop(stopping);
        assert!(collector.collection_tasks.read().await.contains_key(&7));
        release
            .send(())
            .map_err(|_| NGError::Error("shutdown detached or aborted its owned task".into()))?;
        collector.stop().await?;
        assert!(collector.collection_tasks.read().await.is_empty());
        assert!(matches!(
            collector.start().await,
            Err(NGError::InvalidStateError(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn task_failure_remains_visible_and_prevents_restart() -> NGResult<()> {
        let collector = collector()?;
        collector.collection_tasks.write().await.insert(
            7,
            tokio::spawn(async { panic!("injected collector task failure") }),
        );
        assert!(matches!(
            collector.pause().await,
            Err(NGError::ShutdownError(_))
        ));
        assert!(matches!(
            collector.stop().await,
            Err(NGError::ShutdownError(_))
        ));
        assert!(matches!(
            collector.start().await,
            Err(NGError::InvalidStateError(_))
        ));
        assert!(collector.collection_tasks.read().await.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn pause_drains_children_without_revoking_the_resume_authority() -> NGResult<()> {
        let collector = collector()?;
        let child = collector.master_token.child_token();
        collector
            .channel_tokens
            .write()
            .await
            .insert(7, child.clone());
        collector
            .collection_tasks
            .write()
            .await
            .insert(7, tokio::spawn(async move { child.cancelled().await }));
        collector.pause().await?;
        assert!(!collector.master_token.is_cancelled());
        assert!(collector.collection_tasks.read().await.is_empty());
        assert!(collector.channel_tokens.read().await.is_empty());
        collector.start().await?;
        collector.stop().await?;
        Ok(())
    }
}
