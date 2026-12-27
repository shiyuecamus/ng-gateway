//! One bounded source group, with exact native routing and one deadline slot per source.

use crate::{
    config::config_error,
    goose::receiver::{Context as ReceiverContext, Model, Outcome, Reception, Source},
    observation::Signal,
};
use chrono::{DateTime, Utc};
use ng_gateway_sdk::{
    admission::ByteBudget,
    error::{DriverError, DriverResult},
    ingress::{IngressGeneration, SampleIngress},
    southward::commissioning::observation::Tap,
    southward::transport::ethernet::{EthernetCaptureRegistry, EthernetRuntimeLease},
};

use ng_proto_iec61850::{
    asn1::{
        retention::{Budget, Pool},
        DecodeBudget, Limits as DecodeLimits,
    },
    goose::{
        source::{Ignored, Status},
        supervision::Supervisor,
        wire::{Envelope, EthernetHeader, Header, Limits as WireLimits},
    },
};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fmt::{Display, Result as FmtResult, Write},
    mem::size_of,
    sync::Arc,
    time::{Duration, Instant},
};

/// One exact source plan; the caller must qualify its immutable engineering/profile.
pub struct Input {
    /// Stable digest-bound binding ID, distinct across raw flag domains.
    pub id: Arc<str>,
    /// Complete ordered types and registered read point fields.
    pub model: Model,
}

/// Host-owned capabilities captured once before a physical capture attempt starts.
pub struct Context {
    /// Positive owning channel scope.
    pub channel_id: i32,
    /// Original host configuration/connection fence, never refreshed by this owner.
    pub generation: IngressGeneration,
    /// Shared source clock origin for this capture attempt.
    pub clock_origin: Instant,
    /// Genuine complete admission boundary.
    pub ingress: Arc<dyn SampleIngress>,
    /// Host-global pending sample capacity, shared with every other producer.
    pub pending_samples: ByteBudget,
    /// Host-global native/model/runtime memory admission and physical-interface registry.
    pub ethernet: Arc<EthernetCaptureRegistry>,
}

/// Source count, all runtime capacity, and per-frame decode policy.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Maximum immutable source entries; routing and deadlines never grow past it.
    pub max_sources: usize,
    /// Total registered point ownership across all sources.
    pub max_points: usize,
    /// Conservative routing/cursor/diagnostic construction allowance.
    pub max_model_bytes: usize,
    /// Simultaneously retained full source frames, reserved globally before construction.
    pub max_retained_frame_bytes: usize,
    /// Sum of complete old/candidate sample allowances, independently host-admitted.
    pub max_retained_sample_bytes: usize,
    /// One cumulative schema/BER policy, including temporary decode storage.
    pub decode: DecodeLimits,
    /// One ordinary FCS-free Ethernet/PDU resource profile.
    pub wire: WireLimits,
    /// Retry interval for an owned freshness delivery refused by the host.
    pub freshness_retry_ms: u64,
}

/// Native identity is checked before any ASN.1 allocation, including both reserved words.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Link {
    ethernet: EthernetHeader,
    header: Header,
}

/// Fixed-size diagnostic counters; malformed traffic cannot create queued work.
#[derive(Clone, Copy, Debug, Default)]
pub struct Counters {
    /// Complete host admissions, including valid unchanged heartbeats.
    pub delivered: u64,
    /// Fully matched recovery observations that have not acquired Current.
    pub probing: u64,
    /// Source-owned protocol rejection without freshness renewal.
    pub ignored: u64,
    /// Projection, admission or freshness failures for this source only.
    pub failures: u64,
}

/// Borrowed source state for low-frequency observations; it grants no activation authority.
pub struct Inspection<'a> {
    /// Stable configured source binding ID.
    pub id: &'a str,
    /// Last source protocol delivery qualification.
    pub status: Status,
    /// Source epoch actually delivered through the exact host generation.
    pub source_epoch: u64,
    /// Registered complete projection size.
    pub point_count: usize,
    /// Source-local receive/qualification/admission counters.
    pub counters: Counters,
    /// Last explicit ignored decision; absence is not proof of conformance.
    pub rejection: Option<Ignored>,
    /// Bounded failure text, empty after a successful complete admission.
    pub failure: &'a str,
    /// Host delivery of a freshness transition is still retained for retry.
    pub freshness_pending: bool,
}

/// Keep diagnostic strings bounded even if an injected boundary formats a large error.
struct Summary(String);
impl Write for Summary {
    fn write_str(&mut self, text: &str) -> FmtResult {
        let mut length = text.len().min(512usize.saturating_sub(self.0.len()));
        while !text.is_char_boundary(length) {
            length -= 1;
        }
        self.0.push_str(&text[..length]);
        Ok(())
    }
}

struct Record {
    id: Arc<str>,
    source: Source,
    point_count: usize,
    deadline: Option<Instant>,
    counters: Counters,
    rejection: Option<Ignored>,
    failure: Summary,
}

impl Record {
    /// Retain a source-local failure without logging/allocating unbounded packet text.
    fn fail(&mut self, error: &DriverError) {
        self.counters.failures = self.counters.failures.saturating_add(1);
        self.failure.0.clear();
        // Summary is an infallible bounded formatting sink.
        let result = write!(&mut self.failure, "{error}");
        debug_assert!(result.is_ok());
    }
}

/// Complete capture source state; declaration order retires all owners before its global lease.
pub struct Sources {
    records: Vec<Record>,
    routes: HashMap<Link, HashMap<Box<str>, [Option<usize>; 2]>>,
    deadlines: BTreeSet<(Instant, usize)>,
    context: Context,
    limits: Limits,
    malformed: u64,
    filtered: u64,
    /// The original ingress generation has been permanently fenced by its host.
    host_retired: bool,
    _memory: EthernetRuntimeLease,
}

/// Count, complete model, decode and simultaneous output budgets are identical before and during activation.
struct GroupBudget {
    points: usize,
    runtime_bytes: usize,
}
impl GroupBudget {
    fn compile(inputs: &[Input], channel_id: i32, limits: Limits) -> DriverResult<Self> {
        if channel_id <= 0
            || inputs.is_empty()
            || inputs.len() > limits.max_sources
            || !(1..=1024).contains(&limits.max_sources)
            || !(1..=65_536).contains(&limits.max_points)
            || limits.max_retained_frame_bytes == 0
            || !(1..=10_000).contains(&limits.freshness_retry_ms)
        {
            return Err(config_error(
                "GOOSE group requires explicit bounded source/point/memory/retry policies",
            ));
        }
        DecodeBudget::new(limits.decode).map_err(protocol_error)?;
        let mut points = 0usize;
        let mut models = size_of::<Sources>();
        let mut source_models = 0usize;
        let mut samples = 0usize;
        for input in inputs {
            source_models = source_models
                .checked_add(input.model.limits.max_model_bytes)
                .ok_or_else(|| resource("GOOSE source catalog allowance overflow"))?;
            points = points
                .checked_add(input.model.points.len())
                .filter(|count| *count <= limits.max_points)
                .ok_or_else(|| resource("GOOSE group point count"))?;
            models = models
                .checked_add(input.model.limits.max_model_bytes)
                .and_then(|bytes| {
                    bytes.checked_add(
                        size_of::<Record>()
                            + 512
                            + 1024
                            + input.id.len()
                            + input.model.declaration.control_block_reference.len(),
                    )
                })
                .filter(|bytes| *bytes <= limits.max_model_bytes)
                .ok_or_else(|| resource("GOOSE group model/cursor bytes"))?;
            samples = samples
                .checked_add(
                    input
                        .model
                        .limits
                        .max_output_bytes
                        .checked_mul(2)
                        .ok_or_else(|| resource("GOOSE sample allowance overflow"))?,
                )
                .filter(|bytes| *bytes <= limits.max_retained_sample_bytes)
                .ok_or_else(|| resource("GOOSE group old/candidate sample allowance"))?;
        }
        let runtime_bytes = limits
            .max_model_bytes
            .checked_sub(source_models)
            .ok_or_else(|| resource("GOOSE group catalog allowance"))?
            .checked_add(limits.max_retained_frame_bytes)
            .and_then(|bytes| bytes.checked_add(limits.max_retained_sample_bytes))
            .and_then(|bytes| bytes.checked_add(limits.decode.max_allocation_bytes))
            .and_then(|bytes| bytes.checked_add(limits.decode.ber.max_allocation_bytes))
            .ok_or_else(|| resource("GOOSE complete runtime allowance overflow"))?;
        Ok(Self {
            points,
            runtime_bytes,
        })
    }
}

impl Sources {
    /// An observer is passive, never able to open or modify a capture filter.
    pub(super) fn observe(&mut self, tap: &Arc<Tap<Signal>>) {
        for record in &mut self.records {
            record.source.tap = Some(Arc::clone(tap));
        }
    }
    /// Validate every complete model and exact route before a candidate has a live ingress generation.
    pub(super) fn validate_models(
        inputs: Vec<Input>,
        channel_id: i32,
        ethernet: &Arc<EthernetCaptureRegistry>,
        limits: Limits,
    ) -> DriverResult<()> {
        GroupBudget::compile(&inputs, channel_id, limits)?;
        let _staging = ethernet.reserve_runtime(limits.max_model_bytes)?;
        let mut ids = HashSet::new();
        let mut points = HashSet::new();
        let mut routes = HashSet::new();
        ids.try_reserve(inputs.len())
            .map_err(|_| resource("GOOSE construction source index"))?;
        routes
            .try_reserve(inputs.len())
            .map_err(|_| resource("GOOSE construction route index"))?;
        for input in inputs {
            if input.id.is_empty() || input.id.len() > 512 || !ids.insert(Arc::clone(&input.id)) {
                return Err(config_error(
                    "GOOSE complete source IDs are invalid or duplicated",
                ));
            }
            let declaration = &input.model.declaration;
            let route = (
                Link {
                    ethernet: declaration.ethernet,
                    header: declaration.header,
                },
                Arc::clone(&declaration.control_block_reference),
                declaration.pdu_flag,
            );
            if !routes.insert(route) {
                return Err(config_error(
                    "GOOSE exact native/control/raw-flag route is duplicated",
                ));
            }
            points
                .try_reserve(input.model.points.len())
                .map_err(|_| resource("GOOSE construction point index"))?;
            if input
                .model
                .points
                .iter()
                .any(|binding| !points.insert(binding.point.id()))
            {
                return Err(config_error(
                    "GOOSE projected point has multiple source owners",
                ));
            }
            if !(2..=16).contains(&input.model.policy.recovery_confirmations) {
                return Err(config_error(
                    "GOOSE source recovery confirmations are invalid",
                ));
            }
            Supervisor::new(input.model.policy.timing).map_err(protocol_error)?;
            Budget::new(input.model.policy.retention).map_err(protocol_error)?;
            input.model.compile(channel_id, ethernet)?;
        }
        Ok(())
    }

    /// Reserve group storage before construction; each source independently retains
    /// its complete catalog admission through the final destruction of its owners.
    pub fn new(inputs: Vec<Input>, context: Context, limits: Limits) -> DriverResult<Self> {
        let GroupBudget {
            points,
            runtime_bytes: bytes,
        } = GroupBudget::compile(&inputs, context.channel_id, limits)?;
        let memory = context.ethernet.reserve_runtime(bytes)?;
        let pool = Pool::new(limits.max_retained_frame_bytes).map_err(protocol_error)?;
        let mut ids = HashSet::new();
        let mut point_ids = HashSet::new();
        ids.try_reserve(inputs.len())
            .map_err(|_| resource("GOOSE source index allocation"))?;
        point_ids
            .try_reserve(points)
            .map_err(|_| resource("GOOSE point index allocation"))?;
        let mut records = Vec::new();
        records
            .try_reserve_exact(inputs.len())
            .map_err(|_| resource("GOOSE source record allocation"))?;
        let mut routes: HashMap<Link, HashMap<Box<str>, [Option<usize>; 2]>> = HashMap::new();
        routes
            .try_reserve(inputs.len())
            .map_err(|_| resource("GOOSE native route allocation"))?;
        for (index, input) in inputs.into_iter().enumerate() {
            if !ids.insert(Arc::clone(&input.id))
                || input
                    .model
                    .points
                    .iter()
                    .any(|binding| !point_ids.insert(binding.point.id()))
            {
                return Err(config_error("GOOSE source IDs and projected point ownership must be unique within the interface group"));
            }
            let declaration = &input.model.declaration;
            let link = Link {
                ethernet: declaration.ethernet,
                header: declaration.header,
            };
            let route = routes.entry(link).or_default();
            route
                .try_reserve(1)
                .map_err(|_| resource("GOOSE control-block route allocation"))?;
            let slots = route
                .entry(declaration.control_block_reference.as_ref().into())
                .or_insert([None, None]);
            let slot = &mut slots[usize::from(declaration.pdu_flag)];
            if slot.replace(index).is_some() {
                return Err(config_error("GOOSE native/control-block/raw-flag identity is assigned to multiple source owners"));
            }
            let point_count = input.model.points.len();
            let source = Source::new(
                input.model,
                ReceiverContext {
                    channel_id: context.channel_id,
                    source_index: u32::try_from(index)
                        .map_err(|_| config_error("GOOSE source ordinal overflow"))?,
                    source_id: Arc::clone(&input.id),
                    generation: context.generation,
                    clock_origin: context.clock_origin,
                    ingress: Arc::clone(&context.ingress),
                    retained_frames: Arc::clone(&pool),
                    pending_samples: context.pending_samples.clone(),
                    ethernet: Arc::clone(&context.ethernet),
                },
            )?;
            let mut failure = String::new();
            failure
                .try_reserve_exact(512)
                .map_err(|_| resource("GOOSE diagnostic allocation"))?;
            records.push(Record {
                id: input.id,
                source,
                point_count,
                deadline: None,
                counters: Counters::default(),
                rejection: None,
                failure: Summary(failure),
            });
        }
        Ok(Self {
            records,
            routes,
            deadlines: BTreeSet::new(),
            context,
            limits,
            malformed: 0,
            filtered: 0,
            host_retired: false,
            _memory: memory,
        })
    }

    /// Reject a retired host generation without substituting a new fence for this capture.
    pub fn check_generation(&self) -> DriverResult<()> {
        if self.context.ingress.generation().map_err(protocol_error)? != self.context.generation {
            return Err(DriverError::ServiceUnavailable);
        }
        Ok(())
    }

    /// Fence every source and attempt every freshness withdrawal after physical/clock loss.
    pub fn retire(&mut self, wall: DateTime<Utc>) -> DriverResult<()> {
        self.deadlines.clear();
        let mut failure = None;
        for record in &mut self.records {
            record.deadline = None;
            if let Err(error) = record.source.retire(wall) {
                record.fail(&error);
                if failure.is_none() {
                    failure = Some(error);
                }
            }
        }
        failure.map_or(Ok(()), Err)
    }

    /// Confirm complete host withdrawal of the original generation. Source-local
    /// batch refusals are superseded only by this authoritative host acknowledgment.
    pub fn retire_generation(&mut self, wall: DateTime<Utc>) -> DriverResult<()> {
        if self.host_retired {
            return Ok(());
        }
        // Always fence all sources first; a failed freshness batch is still owned
        // until the host's generation operation succeeds.
        let _withdrawal = self.retire(wall);
        self.context
            .ingress
            .retire_generation(self.context.generation)
            .map_err(protocol_error)?;
        for record in &mut self.records {
            record.source.confirm_host_retirement(wall);
            record.deadline = None;
        }
        self.deadlines.clear();
        self.host_retired = true;
        Ok(())
    }

    /// The configured source retry period also bounds generation-withdrawal polling.
    pub fn retirement_retry_interval(&self) -> Duration {
        Duration::from_millis(self.limits.freshness_retry_ms)
    }

    /// Inspect source-local facts without copying retained samples or raw source frames.
    pub fn inspect(&self) -> impl ExactSizeIterator<Item = Inspection<'_>> {
        self.records.iter().map(|record| Inspection {
            id: &record.id,
            status: record.source.status(),
            source_epoch: record.source.source_epoch(),
            point_count: record.point_count,
            counters: record.counters,
            rejection: record.rejection,
            failure: &record.failure.0,
            freshness_pending: record.source.freshness_pending(),
        })
    }

    /// Number of currently scheduled deadlines; at most one entry belongs to each source.
    pub fn scheduled_count(&self) -> usize {
        self.deadlines.len()
    }

    /// Earliest source/probe/pending-freshness boundary, independent of incoming traffic.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.deadlines.first().map(|(deadline, _)| *deadline)
    }

    /// Complete native frames rejected before source routing or during bounded ASN.1 decode.
    pub fn rejected_frames(&self) -> (u64, u64) {
        (self.filtered, self.malformed)
    }

    /// Process due sources once per turn; one failure cannot repeatedly monopolize the timer.
    pub fn advance_due(&mut self, now: Instant, wall: DateTime<Utc>) -> DriverResult<()> {
        for _ in 0..self.records.len() {
            let Some((deadline, index)) = self
                .deadlines
                .first()
                .copied()
                .filter(|(deadline, _)| *deadline <= now)
            else {
                break;
            };
            self.deadlines.remove(&(deadline, index));
            let record = self
                .records
                .get_mut(index)
                .ok_or_else(|| config_error("GOOSE deadline references an absent source"))?;
            record.deadline = None;
            if let Err(error) = record.source.advance(now, wall) {
                record.fail(&error);
            }
            self.reschedule(index, now)?;
        }
        Ok(())
    }

    /// Route a borrowed complete native frame; no frame queue or per-input source task exists.
    pub fn receive(
        &mut self,
        bytes: &[u8],
        wire_len: usize,
        reception: Reception,
    ) -> DriverResult<()> {
        self.advance_due(reception.processed_at, reception.processed_utc)?;
        let envelope = match Envelope::parse(bytes, wire_len, self.limits.wire.max_frame_bytes) {
            Ok(envelope) => envelope,
            Err(_) => {
                self.malformed = self.malformed.saturating_add(1);
                return Ok(());
            }
        };
        let link = Link {
            ethernet: envelope.ethernet,
            header: envelope.header,
        };
        let Some(routes) = self.routes.get(&link) else {
            self.filtered = self.filtered.saturating_add(1);
            return Ok(());
        };
        let mut decode = DecodeBudget::new(self.limits.decode).map_err(protocol_error)?;
        let frame = match envelope.decode(self.limits.wire, &mut decode) {
            Ok(frame) => frame,
            Err(_) => {
                self.malformed = self.malformed.saturating_add(1);
                return Ok(());
            }
        };
        let Some(index) = routes
            .get::<str>(frame.pdu.control_block_reference.as_ref())
            .and_then(|slots| slots[usize::from(frame.pdu.flag.unwrap_or(false))])
        else {
            self.filtered = self.filtered.saturating_add(1);
            return Ok(());
        };
        let record = self
            .records
            .get_mut(index)
            .ok_or_else(|| config_error("GOOSE routing references an absent source"))?;
        match record.source.receive(frame, reception) {
            Ok(Outcome::Delivered(_)) => {
                record.counters.delivered = record.counters.delivered.saturating_add(1);
                record.failure.0.clear();
                record.rejection = None;
            }
            Ok(Outcome::Probing { .. }) => {
                record.counters.probing = record.counters.probing.saturating_add(1);
                record.rejection = None;
            }
            Ok(Outcome::Ignored(reason)) => {
                record.counters.ignored = record.counters.ignored.saturating_add(1);
                record.rejection = Some(reason);
            }
            Err(error) => record.fail(&error),
        }
        self.reschedule(index, Instant::now())
    }

    /// Replace the original source's one timer entry; no stale heap entries accumulate.
    fn reschedule(&mut self, index: usize, now: Instant) -> DriverResult<()> {
        let record = self
            .records
            .get_mut(index)
            .ok_or_else(|| config_error("GOOSE schedule references an absent source"))?;
        if let Some(deadline) = record.deadline.take() {
            self.deadlines.remove(&(deadline, index));
        }
        let retry = now
            .checked_add(Duration::from_millis(self.limits.freshness_retry_ms))
            .ok_or_else(|| config_error("GOOSE freshness retry deadline overflow"))?;
        let deadline =
            record
                .source
                .next_deadline()?
                .map(|deadline| if deadline <= now { retry } else { deadline });
        let next = if record.source.freshness_pending() {
            Some(deadline.map_or(retry, |deadline| deadline.min(retry)))
        } else {
            deadline
        };
        record.deadline = next;
        if let Some(deadline) = next {
            self.deadlines.insert((deadline, index));
        }
        Ok(())
    }
}

/// Translate only at the actual driver/protocol/host boundary.
fn protocol_error(error: impl Display) -> DriverError {
    DriverError::SessionError(error.to_string())
}

/// A rejected allocation is never a successful partial source group.
fn resource(name: &str) -> DriverError {
    DriverError::ResourceExhausted {
        resource: name.into(),
    }
}
