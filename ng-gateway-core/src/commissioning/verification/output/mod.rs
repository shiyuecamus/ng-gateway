//! Scope actual output evidence to an exact activation, application revision and native ticket.

mod fields;

use super::WindowState;
use crate::{commissioning::mailbox::Sender, northward::canonical_batch::CanonicalPointEntry};
use ng_gateway_domain::{
    domain::{
        commissioning::verification::{
            record::{Customer, Output, Receipt},
            Fact,
        },
        configuration::ConfigurationRevision,
    },
    error::{engineering::EngineeringError, NGResult},
};
use ng_gateway_models::generation::ActivationGeneration;
use ng_gateway_native::budget::HostBudgetProvider;
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use ng_gateway_sdk::{
    admission::ByteBudget as SdkBudget,
    delivery::{
        output::{Originals, Recorder},
        DeliveryConfirmation, DeliveryFencing,
    },
};
use serde_json::value::to_raw_value;
use std::{
    fmt::{Debug, Formatter, Result as FmtResult},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Weak,
    },
    time::Instant,
};
use uuid::Uuid;

/// An observer is visible only to state versions newer than its registration boundary.
pub(crate) struct Routes {
    floor: AtomicU64,
    open: AtomicBool,
    points: Vec<i32>,
    apps: Vec<(i32, i64)>,
    captured: Box<[AtomicBool]>,
    remaining: AtomicUsize,
    state: Arc<WindowState>,
    queue: Sender<Delivery>,
    original: SdkBudget,
    budget: ByteBudget,
    _credit: ByteLease,
}

impl Debug for Routes {
    fn fmt(&self, out: &mut Formatter<'_>) -> FmtResult {
        out.debug_struct("Routes")
            .field("eligible", &self.captured.len())
            .finish_non_exhaustive()
    }
}

impl Routes {
    pub(super) fn new(
        points: &[i32],
        apps: &[(i32, i64)],
        state: Arc<WindowState>,
        budget: &ByteBudget,
        queue: Sender<Delivery>,
    ) -> NGResult<Self> {
        let count = points
            .len()
            .checked_mul(apps.len())
            .ok_or(EngineeringError::Capacity("destination path count"))?;
        let bytes = count
            .saturating_add(size_of_val(points))
            .saturating_add(size_of_val(apps))
            .saturating_add(16384);
        let credit = budget
            .reserve(bytes)
            .ok_or(EngineeringError::Capacity("destination path coverage"))?;
        let original = HostBudgetProvider::retained_sdk(budget)?;
        Ok(Self {
            floor: AtomicU64::new(u64::MAX),
            open: AtomicBool::new(true),
            points: points.to_vec(),
            apps: apps.to_vec(),
            captured: (0..count).map(|_| AtomicBool::new(false)).collect(),
            remaining: AtomicUsize::new(count),
            state,
            queue,
            original,
            budget: budget.clone(),
            _credit: credit,
        })
    }

    pub(crate) fn begin(&self, floor: u64) {
        self.floor.store(floor, Ordering::Release);
    }

    pub(crate) fn close(&self) {
        self.open.store(false, Ordering::Release);
    }

    pub(super) fn pending(&self) -> bool {
        self.remaining.load(Ordering::Acquire) != 0
    }

    fn live(&self) -> bool {
        self.open.load(Ordering::Acquire) && self.pending() && Instant::now() < self.state.until
    }

    /// Delivery deduplication retains its original semantics. The independent observation
    /// counter is never zeroed for Change-mode deliveries.
    pub(crate) fn sample(
        self: &Arc<Self>,
        activation: ActivationGeneration,
        point: i32,
        version: u64,
        observation: u64,
    ) -> Option<Stamp> {
        if version <= self.floor.load(Ordering::Acquire) || observation == 0 || !self.live() {
            return None;
        }
        let index = self.points.binary_search(&point).ok()?;
        Some(Stamp {
            activation,
            index,
            version,
            observation,
            route: Arc::downgrade(self),
        })
    }
}

/// A queued state never pins a closed verification window or authorizes a new one.
#[derive(Debug)]
pub(crate) struct Stamp {
    route: Weak<Routes>,
    index: usize,
    version: u64,
    observation: u64,
    activation: ActivationGeneration,
}

/// Only enrolled samples retain their exact original, under a separate byte lease.
struct Selected {
    entry: Arc<CanonicalPointEntry>,
    index: usize,
}

/// The ledger discards this owner without emitting a fact when its route or session retires.
pub(crate) struct Attempt {
    routes: Weak<Routes>,
    application: i32,
    revision: u64,
    selected: Vec<Selected>,
    pub(crate) log: Recorder,
    _credit: ByteLease,
}

impl Attempt {
    pub(crate) fn select(
        destination: Option<(i32, u64)>,
        entries: &[Arc<CanonicalPointEntry>],
    ) -> Option<Self> {
        let (application, revision) = destination?;
        let routes = entries
            .iter()
            .filter_map(|entry| entry.witness.as_ref()?.route.upgrade())
            .find(|r| r.live())?;
        let app = routes
            .apps
            .binary_search(&(application, i64::try_from(revision).ok()?))
            .ok()?;
        let mut credit = ByteLease::new(routes.budget.clone());
        let mut selected = Vec::new();
        let scope = Arc::downgrade(&routes);
        for entry in entries {
            let Some(stamp) = entry
                .witness
                .as_ref()
                .filter(|tag| tag.route.ptr_eq(&scope))
            else {
                continue;
            };
            let index = app * routes.points.len() + stamp.index;
            if routes.captured[index].load(Ordering::Acquire) {
                continue;
            }
            if selected.len() == selected.capacity() {
                let additional = selected.capacity().max(4);
                if !credit.grow(additional * size_of::<Selected>() * 2)
                    || selected.try_reserve_exact(additional).is_err()
                {
                    routes.state.miss(1);
                    return None;
                }
            }
            if !credit.grow(
                size_of::<CanonicalPointEntry>()
                    + entry.sample.retained_heap_bytes()?
                    + entry.device_name.len()
                    + 128,
            ) {
                routes.state.miss(1);
                return None;
            }
            selected.push(Selected {
                entry: Arc::clone(entry),
                index,
            });
        }
        if selected.is_empty() {
            return None;
        }
        let log = Recorder::new(&routes.original)
            .inspect_err(|_| routes.state.miss(1))
            .ok()?;
        Some(Self {
            routes: scope,
            application,
            revision,
            selected,
            log,
            _credit: credit,
        })
    }

    /// Only called after matching the attempt and all four current fencing generations.
    pub(crate) fn confirmed(
        self,
        id: Uuid,
        fencing: DeliveryFencing,
        boundary: DeliveryConfirmation,
        now: Instant,
    ) {
        let Some(routes) = self.routes.upgrade() else {
            return;
        };
        if !routes.open.load(Ordering::Acquire) || now >= routes.state.until {
            return;
        }
        let Ok(permit) = routes.queue.channel.try_reserve() else {
            routes.state.miss(self.selected.len() as u64);
            return;
        };
        let mut selected = self.selected;
        selected.retain(|item| !routes.captured[item.index].swap(true, Ordering::AcqRel));
        if selected.is_empty() {
            return;
        }
        let originals = self.log.drain();
        let captured = selected.len();
        routes.remaining.fetch_sub(captured, Ordering::AcqRel);
        permit.send(Delivery {
            id,
            fencing,
            application: self.application,
            revision: self.revision,
            boundary,
            originals,
            selected,
            received_ms: chrono::Utc::now().timestamp_millis(),
            _credit: self._credit,
        });
    }
}

/// No return path into the broker or data producer.
pub(super) struct Delivery {
    id: Uuid,
    fencing: DeliveryFencing,
    application: i32,
    revision: u64,
    boundary: DeliveryConfirmation,
    originals: Originals,
    selected: Vec<Selected>,
    received_ms: i64,
    _credit: ByteLease,
}

impl Delivery {
    /// Prepare output-level evidence from the actual encoding, off the collection and
    /// confirmation paths. The caller charges both the decoded graph and the retained facts.
    pub(super) fn facts(&self) -> NGResult<(Vec<Fact>, ByteLease)> {
        let budget = self._credit.budget();
        let mut credit = ByteLease::new(budget.clone());
        let mut fields = fields::Index::new(&self.originals, &mut credit)?;
        let mut rows = Vec::new();
        if !credit.grow(self.selected.len() * (size_of::<Fact>() + 512)) {
            return Err(EngineeringError::Capacity("output paths").into());
        }
        rows.try_reserve_exact(self.selected.len())
            .map_err(|_| EngineeringError::Capacity("output paths"))?;
        let invalid = || EngineeringError::Integrity("invalid installed delivery identity");
        let application_revision = ConfigurationRevision::try_from(i64::try_from(self.revision)?)
            .map_err(|_| invalid())?;
        let app_instance = self
            .fencing
            .app_instance_id
            .try_into()
            .map_err(|_| invalid())?;
        for selected in &self.selected {
            let entry = &selected.entry;
            let Some(stamp) = &entry.witness else {
                return Err(
                    EngineeringError::Integrity("missing original observation identity").into(),
                );
            };
            let output = if self.boundary == DeliveryConfirmation::NotApplicable {
                Output::Filtered
            } else {
                fields.resolve(entry, self.boundary)?
            };
            let key = format!(
                "{}/{}/{}/{}/{}",
                stamp.activation,
                entry.point_key.slot,
                entry.point_key.generation,
                stamp.version,
                stamp.observation
            );
            if !credit.grow(entry.encoded_bytes().saturating_mul(2) + 4096) {
                return Err(EngineeringError::Capacity("output evidence").into());
            }
            let kind = output.kind();
            let field = output.field().to_owned();
            let metadata = Receipt {
                application_revision,
                boundary: self.boundary,
                delivery_id: self.id,
                app_instance,
                session: self.fencing.sink_session_generation,
                route: self.fencing.route_generation,
                repair: self.fencing.repair_generation,
                observation: stamp.observation.try_into().map_err(|_| invalid())?,
                version: stamp.version.try_into().map_err(|_| invalid())?,
                semantic: entry.token.semantic,
                sample_key: key.clone(),
                sample: entry.sample.clone(),
                output,
                customer: Customer::Unverified,
            };
            metadata.validate()?;
            let fact = to_raw_value(&metadata)?;
            if fact.get().len() > 65536 {
                return Err(EngineeringError::Capacity("output record too large").into());
            }
            rows.push(Fact {
                point_id: entry.sample.point_id,
                app_id: self.application,
                field,
                kind,
                sample_key: key,
                qualified: false,
                fact,
                observed_ms: self.received_ms,
            });
        }
        Ok((rows, credit))
    }
}
