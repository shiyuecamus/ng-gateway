//! One bounded alarm observer under the original northward host lifecycle.

use super::{actor::AppActor, extension::HostExtensionStoreHub};
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use ng_gateway_common::{
    metrics::NGMetricsHub,
    settings::resource_quotas::{
        ExtensionStorePolicyObservation, SOURCE_OBSERVATION_RESERVATION_BYTES,
    },
};
use ng_gateway_error::{NGError, NGResult};
use ng_gateway_models::{
    domain::{
        resource_alarm::{
            AppAlarmClock, QuotaAlarmHealth, QuotaAlarmPriorSample, QuotaAlarmResource,
        },
        resource_quota::{web_http_ingress::QuotaManagementSource, QuotaAmount},
    },
    lifecycle::StartupContext,
    settings::{ExtensionStoreSettings, Settings},
};
use ng_gateway_repository::resource_alarm::{AppAlarmSweepCursor, QuotaAlarmStore};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::Shared,
};
use parking_lot::Mutex as StateLock;
use sea_orm::DatabaseConnection;
use std::{
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use tokio::{runtime::Handle, sync::Mutex, task::JoinHandle, time::MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn, Instrument};
use uuid::Uuid;

const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const CONTINUITY_LIMIT: Duration = Duration::from_secs(3);

/// One sampler observes original admission owners independently of their busy paths.
#[cfg_attr(test, derive(Default))]
pub(super) struct QuotaAlarmMonitor {
    cancellation: CancellationToken,
    task: Mutex<Task>,
    health: Arc<StateLock<Health>>,
    sources: Arc<AlarmSources>,
}

#[derive(Default)]
struct AlarmSources {
    management: Arc<OnceLock<Shared<dyn QuotaManagementSource>>>,
    apps: Arc<DashMap<i32, Arc<AppActor>>>,
    app_epoch: StateLock<Option<AppAlarmEpoch>>,
}

struct AppAlarmEpoch {
    id: Uuid,
    started: Instant,
    storage_failed: bool,
}

impl AlarmSources {
    fn app_clock(&self) -> Option<AppAlarmClock> {
        let epoch = self.app_epoch.lock();
        let epoch = epoch.as_ref()?;
        Some(AppAlarmClock {
            id: epoch.id,
            elapsed_ms: u64::try_from(epoch.started.elapsed().as_millis()).ok()?,
            persistence_unavailable: epoch.storage_failed,
        })
    }

    /// A storage failure invalidates continuity for every app, including apps
    /// scheduled on pages that will be read after the database becomes writable.
    fn note_app_storage(&self, failed: bool) -> bool {
        let mut epoch = self.app_epoch.lock();
        let Some(epoch) = epoch.as_mut() else {
            return false;
        };
        if epoch.storage_failed == failed {
            return false;
        }
        if failed {
            epoch.id = Uuid::new_v4();
            epoch.started = Instant::now();
        }
        epoch.storage_failed = failed;
        true
    }
}

#[derive(Default)]
struct Task {
    started: bool,
    running: Option<JoinHandle<()>>,
    failure: Option<Arc<NGError>>,
}

#[derive(Default)]
struct Health {
    extension_last_success: Option<(Instant, DateTime<Utc>)>,
    management_last_success: Option<(Instant, DateTime<Utc>)>,
    persistence_unavailable: bool,
    extension_history_saturated: bool,
    management_history_saturated: bool,
    extension_source_available: bool,
    management_current: bool,
}

/// One retained native file read at a time, using the original process admission domain.
pub(super) struct ExtensionStoreSourceProbe {
    settings: Settings,
    budget: ByteBudget,
    previous: Option<ExtensionStorePolicyObservation>,
}

impl ExtensionStoreSourceProbe {
    /// Reuse the original startup settings and process allocation identity.
    pub(super) fn new(settings: Settings, budget: ByteBudget) -> Self {
        Self {
            settings,
            budget,
            previous: None,
        }
    }

    async fn observe(&mut self) -> NGResult<ExtensionStoreSettings> {
        let mut credit = ByteLease::new(self.budget.clone());
        if !credit.grow(SOURCE_OBSERVATION_RESERVATION_BYTES) {
            return Err(NGError::DataAdmission);
        }
        let settings = self.settings.clone();
        let previous = self.previous.take();
        // The single sampler awaits this native work before it can start another
        // read or retire. The actual file and parse backing drop before credit.
        let next = tokio::task::spawn_blocking(move || {
            let _credit = credit;
            ExtensionStorePolicyObservation::sample(&settings, previous)
        })
        .await
        .map_err(NGError::JoinError)??;
        let policy = next.policy;
        self.previous = Some(next);
        Ok(policy)
    }
}

impl QuotaAlarmMonitor {
    /// Observe the same owner registered for scoped quota requests at startup.
    pub(super) fn new(
        management: Arc<OnceLock<Shared<dyn QuotaManagementSource>>>,
        apps: Arc<DashMap<i32, Arc<AppActor>>>,
    ) -> Self {
        Self {
            cancellation: CancellationToken::new(),
            task: Mutex::default(),
            health: Arc::default(),
            sources: Arc::new(AlarmSources {
                management,
                apps,
                app_epoch: StateLock::new(None),
            }),
        }
    }

    /// The app's durable readback compares its sample with this exact running sampler.
    pub(super) fn app_clock(&self) -> Option<AppAlarmClock> {
        if self.cancellation.is_cancelled() {
            return None;
        }
        self.sources.app_clock()
    }

    /// A runtime health observation requires neither SQLite nor an ExtensionStore mailbox slot.
    pub(super) fn health(&self, resource: QuotaAlarmResource) -> QuotaAlarmHealth {
        let facts = self.health.lock();
        let (last_success, history_saturated, source_available, sample_usable) = match resource {
            QuotaAlarmResource::ExtensionStore => (
                facts.extension_last_success,
                facts.extension_history_saturated,
                facts.extension_source_available,
                true,
            ),
            QuotaAlarmResource::QuotaManagement => (
                facts.management_last_success,
                facts.management_history_saturated,
                facts.management_current,
                facts.management_current,
            ),
            QuotaAlarmResource::NorthwardAppQueue => return QuotaAlarmHealth::default(),
        };
        let age = last_success.map(|(sampled, _)| sampled.elapsed());
        QuotaAlarmHealth {
            sampled_at: last_success.map(|(_, at)| at),
            sample_age_ms: age
                .map(|elapsed| QuotaAmount(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))),
            current: !self.cancellation.is_cancelled()
                && !facts.persistence_unavailable
                && sample_usable
                && age.is_some_and(|elapsed| elapsed <= CONTINUITY_LIMIT),
            persistence_unavailable: facts.persistence_unavailable,
            history_saturated,
            source_available,
        }
    }

    /// Verify the boot schema and retain the actual observer immediately after activation.
    pub(super) async fn start(
        &self,
        db: &DatabaseConnection,
        hub: HostExtensionStoreHub,
        runtime: &Handle,
        context: &StartupContext,
        source: ExtensionStoreSourceProbe,
        metrics: Arc<NGMetricsHub>,
    ) -> NGResult<()> {
        let mut task = self.task.lock().await;
        if task.started || self.cancellation.is_cancelled() {
            return Err(NGError::InvalidStateError(
                "Quota alarm observer was already activated or stopped".into(),
            ));
        }
        context.check()?;
        QuotaAlarmStore::verify(db).await?;
        context.check()?;
        if self.cancellation.is_cancelled() {
            return Err(NGError::ServiceUnavailable);
        }
        *self.sources.app_epoch.lock() = Some(AppAlarmEpoch {
            id: Uuid::new_v4(),
            started: Instant::now(),
            storage_failed: false,
        });
        task.running = Some(
            runtime.spawn(
                sample(
                    db.clone(),
                    hub,
                    self.cancellation.clone(),
                    Arc::clone(&self.health),
                    Arc::clone(&self.sources),
                    source,
                    metrics,
                )
                .instrument(tracing::info_span!("resource-quota-alarms")),
            ),
        );
        task.started = true;
        Ok(())
    }

    /// Stop starting observations and wait for the outstanding SQLite transaction and task.
    /// A cancelled stop waiter retains the same join for the next retirement attempt.
    pub(super) async fn stop(&self) -> NGResult<()> {
        self.cancellation.cancel();
        let mut task = self.task.lock().await;
        if let Some(error) = &task.failure {
            return Err(NGError::StdError(Box::new(Arc::clone(error))));
        }
        if let Some(join) = task.running.as_mut() {
            let finished = join.await;
            task.running = None;
            if let Err(error) = finished {
                let error = Arc::new(NGError::JoinError(error));
                task.failure = Some(Arc::clone(&error));
                return Err(NGError::StdError(Box::new(error)));
            }
        }
        Ok(())
    }
}

impl Drop for QuotaAlarmMonitor {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

async fn sample(
    db: DatabaseConnection,
    hub: HostExtensionStoreHub,
    cancel: CancellationToken,
    health: Arc<StateLock<Health>>,
    sources: Arc<AlarmSources>,
    mut source: ExtensionStoreSourceProbe,
    metrics: Arc<NGMetricsHub>,
) {
    let mut tick = tokio::time::interval(SAMPLE_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut last_extension: Option<(Instant, QuotaAlarmPriorSample)> = None;
    let mut last_management: Option<(Instant, QuotaAlarmPriorSample)> = None;
    let mut storage_failed = false;
    let mut extension_history_saturated = false;
    let mut management_history_saturated = false;
    let mut source_failed = false;
    let mut app_sweep = None;
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = tick.tick() => {}
        }
        let interval_started = Instant::now();
        let source_policy = match source.observe().await {
            Ok(policy) => {
                source_failed = false;
                Some(policy)
            }
            Err(error) => {
                if !source_failed {
                    warn!(%error, "Original ExtensionStore configuration could not be sampled");
                    source_failed = true;
                }
                None
            }
        };
        health.lock().extension_source_available = source_policy.is_some();
        if cancel.is_cancelled() {
            break;
        }
        let sampled_at = Instant::now();
        let recent_prior = |last: Option<(Instant, QuotaAlarmPriorSample)>| {
            last.filter(|(at, _)| sampled_at.duration_since(*at) <= CONTINUITY_LIMIT)
                .map(|(_, evidence)| evidence)
        };
        let facts = hub.quota_snapshot();
        let management_facts = sources
            .management
            .get()
            .and_then(|source| source.sample_quota_management());
        match QuotaAlarmStore::observe(
            &db,
            &facts,
            recent_prior(last_extension),
            source_policy,
            management_facts
                .as_ref()
                .map(|sample| (sample, recent_prior(last_management))),
        )
        .await
        {
            Ok(observation) => {
                last_extension = Some((sampled_at, QuotaAlarmPriorSample::from(&facts)));
                last_management = management_facts
                    .as_ref()
                    .filter(|sample| sample.ingress.accepting)
                    .map(|sample| (sampled_at, QuotaAlarmPriorSample::from(sample)));
                let durable_management_at = management_facts
                    .as_ref()
                    .filter(|_| observation.management_current)
                    .map(|sample| sample.ingress.sampled_at);
                if let Some(at) = durable_management_at {
                    metrics.record_quota_management_alarm_observation(
                        at.timestamp(),
                        observation.management_history_saturated,
                    );
                }
                metrics.record_quota_alarm_observation(
                    facts.sampled_at.timestamp(),
                    source_policy.is_some(),
                    observation.extension_history_saturated,
                    sampled_at,
                    observation.notifications,
                );
                {
                    let mut state = health.lock();
                    state.extension_last_success = Some((sampled_at, facts.sampled_at));
                    if let Some(at) = durable_management_at {
                        state.management_last_success = Some((sampled_at, at));
                    }
                    state.management_current = observation.management_current;
                    state.persistence_unavailable = false;
                    state.extension_history_saturated |= observation.extension_history_saturated;
                    state.management_history_saturated |= observation.management_history_saturated;
                }
                if storage_failed {
                    info!("Resource quota alarm observations are durable again");
                    storage_failed = false;
                }
                if observation.extension_history_saturated && !extension_history_saturated {
                    warn!("ExtensionStore alarm history is at its durable admission bound");
                }
                if observation.management_history_saturated && !management_history_saturated {
                    warn!("Independent management alarm history is at its durable admission bound");
                }
                extension_history_saturated = observation.extension_history_saturated;
                management_history_saturated = observation.management_history_saturated;
            }
            Err(error) => {
                metrics.record_quota_alarm_fault();
                {
                    let mut state = health.lock();
                    state.persistence_unavailable = true;
                    state.management_current = false;
                }
                last_extension = None;
                last_management = None;
                if !storage_failed {
                    warn!(%error, "Resource quota alarm observation could not be persisted");
                    storage_failed = true;
                }
            }
        }
        if cancel.is_cancelled() {
            break;
        }
        match sample_app_catalog(
            &db,
            &sources,
            &cancel,
            &metrics,
            &mut app_sweep,
            interval_started,
        )
        .await
        {
            Ok(true) if sources.note_app_storage(false) => {
                info!("Application quota alarm observations are durable again");
            }
            Ok(_) => {}
            Err(error) => {
                metrics.record_app_quota_alarm_fault();
                if sources.note_app_storage(true) {
                    warn!(%error, "Application quota alarm observation could not be persisted");
                }
            }
        }
    }
    metrics.stop_quota_alarm_notifications();
}

/// Advance one or more committed pages within the original observation interval.
/// The first page retains its opportunity even when the preceding observers were slow.
async fn sample_app_catalog(
    db: &DatabaseConnection,
    sources: &AlarmSources,
    cancel: &CancellationToken,
    metrics: &NGMetricsHub,
    cursor: &mut Option<AppAlarmSweepCursor>,
    interval_started: Instant,
) -> NGResult<bool> {
    loop {
        if cancel.is_cancelled() {
            return Ok(false);
        }
        let Some(clock) = sources.app_clock() else {
            return Ok(false);
        };
        *cursor = QuotaAlarmStore::observe_app_page(db, *cursor, clock, |app_id| {
            let actor = sources.apps.get(&app_id)?;
            actor.value().queue_quota_snapshot()
        })
        .await?;
        if cursor.is_none() || interval_started.elapsed() >= SAMPLE_INTERVAL {
            break;
        }
    }
    if cancel.is_cancelled() {
        return Ok(false);
    }
    let Some(clock) = sources.app_clock() else {
        return Ok(false);
    };
    let notifications = QuotaAlarmStore::app_notifications(db, clock).await?;
    if cancel.is_cancelled() {
        return Ok(false);
    }
    metrics.record_app_quota_alarm_observation(Utc::now().timestamp(), notifications);
    Ok(true)
}
