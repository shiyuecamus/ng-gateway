//! Source-owned complete projection and exact, generation-fenced host admission.
//!
//! A caller must qualify the immutable source/profile/model before construction.
//! This owner has no socket or task and never confuses counter progress with Current.

use super::projection::{Projection, Samples};
use crate::{
    config::{config_error, PathStep},
    goose::catalog::SourceOwner,
    observation::Signal,
};
use chrono::{DateTime, Utc};
use ng_gateway_models::sample::{Freshness, SampleOrigin};
use ng_gateway_sdk::{
    admission::ByteBudget,
    error::{DriverError, DriverResult},
    ingress::{IngressGeneration, IngressWork, SampleIngress},
    southward::{
        commissioning::observation::Tap,
        transport::ethernet::{EthernetCaptureRegistry, EthernetRuntimeLease},
        RuntimeDevice, RuntimePoint,
    },
};
use supervision::Reception as SupervisionReception;

use ng_proto_iec61850::{
    asn1::retention::Pool,
    error::ProtocolError,
    goose::{
        binding::{Binding, Declaration, Limits as CatalogLimits},
        source::{
            Admission, Commit, Guard, Identity, Ignored, Outcome as SourceOutcome, Policy, Status,
        },
        supervision::{self, Decision},
        wire::Frame,
    },
};
use std::{
    fmt::Display,
    mem::size_of,
    sync::Arc,
    time::{Duration, Instant},
};

/// Explicit ordered member selection; an empty path selects the entire member.
pub struct Field {
    /// Zero-based data-set slot; repeated members remain distinct slots.
    pub member_index: usize,
    /// Exact semantic path, compiled once into numeric member cursors.
    pub path: Vec<PathStep>,
}

/// One registered point's complete source fields; only Read is admissible.
pub struct PointBinding {
    /// Immutable channel-owned business device.
    pub device: Arc<dyn RuntimeDevice>,
    /// Immutable channel-owned read point, with its exact wire type and transform.
    pub point: Arc<dyn RuntimePoint>,
    /// Member/path containing the logical value.
    pub value: Field,
    /// Actual member quality; absence stays Unknown.
    pub quality: Option<Field>,
    /// Actual member source time; GOOSE header t never fills this field.
    pub time: Option<Field>,
}

/// Independent projection/model and simultaneous candidate output limits.
#[derive(Clone, Copy)]
pub struct Limits {
    /// Maximum registered projected points in one source.
    pub max_points: usize,
    /// Maximum distinct business-device owners in one source.
    pub max_devices: usize,
    /// Complete catalog, cursor/group/name construction charge.
    pub max_model_bytes: usize,
    /// Maximum complete type recursion, with each member root at depth zero.
    pub max_type_depth: usize,
    /// Cumulative compact type nodes, including every unprojected sibling.
    pub max_type_nodes: usize,
    /// Complete retained sample/output charge for one delivered/candidate batch.
    pub max_output_bytes: usize,
}

/// Explicit direct-native construction input; it supplies no host source/profile authority.
pub struct Input {
    /// Exact wire identity and every complete ordered member type.
    pub declaration: Declaration,
    /// Explicit timing, retention and recovery policy for this source.
    pub policy: Policy,
    /// Every enabled point belonging to this source, with independent field members.
    pub points: Vec<PointBinding>,
    /// Projection count, model and complete-output budgets.
    pub limits: Limits,
}

/// An inseparable receiving model; host source admission cannot be stripped from its types.
///
/// ```compile_fail
/// use ng_driver_iec61850::goose::receiver::Model;
/// fn detach(mut model: Model) { model.originals = None; }
/// ```
///
/// ```compile_fail
/// use ng_driver_iec61850::goose::receiver::Model;
/// fn detach_types(model: Model) { let _types = model.declaration.members; }
/// ```
pub struct Model {
    pub(crate) declaration: Declaration,
    pub(crate) policy: Policy,
    pub(crate) points: Vec<PointBinding>,
    pub(crate) limits: Limits,
    /// A host-compiled source retains its inseparable original/type byte admission.
    /// Direct native declarations have no host engineering catalogue; their entire
    /// model is independently admitted by the Ethernet registry in `Source::new`.
    pub(crate) originals: Option<SourceOwner>,
}

/// Complete source/projection validation has no ingress generation, socket or delivery authority.
pub(super) struct CompiledModel {
    pub binding: Binding,
    pub projection: Projection,
    pub policy: Policy,
    pub memory: EthernetRuntimeLease,
    pub originals: Option<SourceOwner>,
}
impl Model {
    /// Compile the complete model before activation; acquiring a generation belongs to connect.
    pub(super) fn compile(
        self,
        channel_id: i32,
        ethernet: &Arc<EthernetCaptureRegistry>,
    ) -> DriverResult<CompiledModel> {
        let model = self;
        if let Some(originals) = &model.originals {
            originals.verify(&model.declaration)?;
        }
        let memory = ethernet.reserve_runtime(model.limits.max_model_bytes)?;
        let binding = Binding::new(
            model.declaration,
            CatalogLimits {
                max_depth: model.limits.max_type_depth,
                max_nodes: model.limits.max_type_nodes,
                max_bytes: model.limits.max_model_bytes,
            },
        )
        .map_err(catalog_error)?;
        let projection_bytes = model
            .limits
            .max_model_bytes
            .checked_sub(binding.retained_bytes())
            .and_then(|bytes| bytes.checked_sub(size_of::<Source>()))
            .filter(|bytes| *bytes > 0)
            .ok_or_else(|| DriverError::ResourceExhausted {
                resource: "GOOSE complete catalog and projection bytes".into(),
            })?;
        let projection = Projection::compile(
            channel_id,
            &binding.declaration().members,
            model.points,
            Limits {
                max_model_bytes: projection_bytes,
                ..model.limits
            },
        )?;
        Ok(CompiledModel {
            binding,
            projection,
            policy: model.policy,
            memory,
            originals: model.originals,
        })
    }
}

impl From<Input> for Model {
    /// Native inputs enter the same complete registry/model validation before receiving.
    fn from(value: Input) -> Self {
        Self {
            declaration: value.declaration,
            policy: value.policy,
            points: value.points,
            limits: value.limits,
            originals: None,
        }
    }
}

/// Host-issued ownership shared across the interface's source owners.
pub struct Context {
    /// Positive owning channel ID, used as the source-group scope.
    pub channel_id: i32,
    /// Unique ordinal in this immutable capture group.
    pub source_index: u32,
    /// Stable digest-bound binding ID; raw flag domains must use different IDs.
    pub source_id: Arc<str>,
    /// Host fence captured once at capture-attempt construction.
    pub generation: IngressGeneration,
    /// Original monotonic clock origin, shared by all owners in the capture attempt.
    pub clock_origin: Instant,
    /// The authoritative, atomic host store; receipt count is checked independently.
    pub ingress: Arc<dyn SampleIngress>,
    /// Shared logical frame storage; the actual owner retains its byte leases.
    pub retained_frames: Arc<Pool>,
    /// Host-shared sample construction and retention admission, never per-task duplicated.
    pub pending_samples: ByteBudget,
    /// The actual host-wide retained-model admission, shared with native capture.
    pub ethernet: Arc<EthernetCaptureRegistry>,
}

/// Original qualified packet arrival and actual processing in one monotonic domain.
pub struct Reception {
    /// Conservative original native arrival; queue delay cannot renew this instant.
    pub received_at: Instant,
    /// Current application processing time, used to advance source state.
    pub processed_at: Instant,
    /// Qualified gateway reception wall time, independent of member/header source time.
    pub received_utc: DateTime<Utc>,
    /// Processing wall time used only for freshness transitions.
    pub processed_utc: DateTime<Utc>,
}

/// Visible receive decision; only Delivered has passed complete host admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Exact count and host generation were accepted within the original source window.
    Delivered(Commit),
    /// No value/freshness renewal was authorized by this frame.
    Ignored(Ignored),
    /// A complete recovery observation was retained without publishing Current.
    Probing { confirmations: u8, required: u8 },
}

/// One capture-attempt/source owner, with complete source-local freshness delivery.
pub struct Source {
    pub(super) tap: Option<Arc<Tap<Signal>>>,
    guard: Guard,
    projection: Projection,
    context: Context,
    samples: Option<Samples>,
    freshness_pending: bool,
    /// The complete owned graph and all cursors are destroyed before returning admission.
    _model_memory: EthernetRuntimeLease,
    /// Complete originals and type graphs remain admitted through source retirement/destruction.
    _originals: Option<SourceOwner>,
    /// Reusable Core preparation credit retires after every live sample owner.
    work: IngressWork,
}

impl Source {
    /// Compile one complete model before receive, without any I/O or background work.
    pub fn new(model: impl Into<Model>, context: Context) -> DriverResult<Self> {
        let model = model.into();
        if context.channel_id <= 0 || context.source_id.is_empty() || context.source_id.len() > 512
        {
            return Err(config_error(
                "GOOSE source requires an exact bounded channel/binding identity",
            ));
        }
        let CompiledModel {
            binding,
            projection,
            policy,
            memory,
            originals,
        } = model.compile(context.channel_id, &context.ethernet)?;
        let guard = Guard::new(
            Identity {
                scope: u64::try_from(context.channel_id)
                    .map_err(|_| config_error("invalid GOOSE channel"))?,
                model_generation: context.generation.config_epoch.get(),
                capture_generation: context.generation.session_epoch.get(),
                source_index: context.source_index,
            },
            binding,
            policy,
            Arc::clone(&context.retained_frames),
        )
        .map_err(protocol_error)?;
        let work = context
            .ingress
            .open_work(context.generation, &context.pending_samples)
            .map_err(protocol_error)?;
        Ok(Self {
            tap: None,
            guard,
            projection,
            context,
            samples: None,
            freshness_pending: false,
            _model_memory: memory,
            _originals: originals,
            work,
        })
    }

    /// Last complete protocol delivery status; a pending freshness update stays visible.
    pub fn status(&self) -> Status {
        self.guard.status()
    }

    /// Last complete source generation delivered to this exact host/capture binding.
    pub fn source_epoch(&self) -> u64 {
        self.guard.source_epoch()
    }

    /// Retryable freshness publication is owned even after a host capacity refusal.
    pub fn freshness_pending(&self) -> bool {
        self.freshness_pending
    }

    /// Fence a lost physical/clock generation and withdraw Current without changing q/t/values.
    pub fn retire(&mut self, wall: DateTime<Utc>) -> DriverResult<()> {
        self.guard.retire();
        self.publish_freshness(wall)
    }

    /// Supersede an outstanding freshness batch only after the host confirmed
    /// complete generation withdrawal; this grants no future ingress authority.
    pub(super) fn confirm_host_retirement(&mut self, wall: DateTime<Utc>) {
        self.guard.retire();
        if let Some(samples) = &mut self.samples {
            samples.freshness(Freshness::Stale, wall);
        }
        self.freshness_pending = false;
    }

    /// Next exclusive source deadline; caller schedules the whole interface without frame queues.
    pub fn next_deadline(&self) -> DriverResult<Option<Instant>> {
        self.guard
            .next_deadline_ms()
            .map(|ms| {
                self.context
                    .clock_origin
                    .checked_add(Duration::from_millis(ms))
                    .ok_or_else(|| config_error("GOOSE deadline overflow"))
            })
            .transpose()
    }

    /// Advance expiration even when no frame is received or all traffic is rejected.
    pub fn advance(&mut self, now: Instant, wall: DateTime<Utc>) -> DriverResult<()> {
        self.guard
            .advance(self.elapsed(now)?)
            .map_err(protocol_error)?;
        self.publish_freshness(wall)
    }

    /// Decode-independent complete source receive; host work is synchronous and owner-retained.
    /// A failed projection/admission invalidates only this source and preserves old evidence.
    pub fn receive(&mut self, frame: Frame<'_>, reception: Reception) -> DriverResult<Outcome> {
        let wall = reception.received_utc;
        self.advance(reception.processed_at, reception.processed_utc)?;
        let timing = SupervisionReception {
            received_at_ms: self.elapsed(reception.received_at)?,
            processed_at_ms: self.elapsed(reception.processed_at)?,
        };
        let mut result = (|| {
            match self.guard.plan(frame, timing).map_err(protocol_error)? {
                SourceOutcome::Ignored(reason) => Ok(Outcome::Ignored(reason)),
                SourceOutcome::Probing {
                    confirmations,
                    required,
                } => Ok(Outcome::Probing {
                    confirmations,
                    required,
                }),
                SourceOutcome::Plan(plan) => {
                    let window = plan.window();
                    let deadline = self
                        .context
                        .clock_origin
                        .checked_add(Duration::from_millis(window.deadline_ms))
                        .ok_or_else(|| config_error("GOOSE admission deadline overflow"))?;
                    let retransmission = matches!(plan.decision(), Decision::Retransmission { .. });
                    let origin = SampleOrigin {
                        source_id: Some(Arc::clone(&self.context.source_id)),
                        config_epoch: Some(self.context.generation.config_epoch),
                        session_epoch: Some(self.context.generation.session_epoch),
                        source_epoch: Some(window.source_epoch),
                    };
                    let mut previous_time = None;
                    let candidate = if retransmission {
                        let samples = self.samples.as_mut().ok_or_else(|| {
                            config_error(
                                "GOOSE retransmission lacks its complete projected baseline",
                            )
                        })?;
                        previous_time = Some(samples.renew(wall));
                        None
                    } else {
                        match self.projection.project(
                            &plan.frame().map_err(protocol_error)?.pdu.members,
                            plan.frame().map_err(protocol_error)?.pdu.timestamp,
                            origin,
                            wall,
                            &self.context.pending_samples,
                        ) {
                            Ok(samples) => Some(samples),
                            Err(cause) => {
                                plan.discard();
                                return Err(cause);
                            }
                        }
                    };
                    let data = &candidate
                        .as_ref()
                        .or(self.samples.as_ref())
                        .ok_or_else(|| {
                            config_error("GOOSE delivery lacks its complete projection")
                        })?
                        .data;
                    let receipt = match self.context.ingress.accept_with_work(
                        self.context.generation,
                        data,
                        Some(deadline),
                        &mut self.work,
                    ) {
                        Ok(receipt) => receipt,
                        Err(cause) => {
                            if let (Some(samples), Some(previous)) =
                                (&mut self.samples, previous_time)
                            {
                                samples.renew(previous);
                            }
                            plan.discard();
                            return Err(protocol_error(cause));
                        }
                    };
                    // Keep every potentially host-published point for fail-closed freshness,
                    // even if an invalid host implementation returns a partial receipt.
                    if let Some(candidate) = candidate {
                        self.samples = Some(candidate);
                    }
                    if receipt.receipt.accepted_samples != self.projection.count {
                        plan.discard();
                        return Err(DriverError::InvalidStateError(
                            "GOOSE host receipt does not cover every projected point".into(),
                        ));
                    }
                    let admitted =
                        elapsed(self.context.clock_origin, receipt.admitted_no_later_than)?;
                    let completed = elapsed(self.context.clock_origin, Instant::now())?;
                    let commit = plan
                        .commit(
                            Admission {
                                window,
                                admitted_at_ms: admitted,
                            },
                            completed,
                        )
                        .map_err(protocol_error)?;
                    if let (Some(tap), Some(samples)) = (&self.tap, &self.samples) {
                        if tap.enabled() {
                            self.projection.observe(tap, samples);
                        }
                    }
                    Ok(Outcome::Delivered(commit))
                }
            }
        })();
        // A receipt can return on a different side of the TAL boundary than admission.
        // Freshness is created at completion, independently of the original receipt time.
        let finished = Instant::now();
        let completion = self
            .guard
            .advance(self.elapsed(finished)?)
            .map_err(protocol_error);
        if let Ok(Outcome::Delivered(commit)) = &mut result {
            commit.status = self.guard.status();
        }
        let freshness = completion.and_then(|_| self.publish_freshness(Utc::now()));
        match (result, freshness) {
            (Err(cause), Err(freshness)) => Err(DriverError::SessionError(format!(
                "GOOSE source failure: {cause}; freshness remains pending: {freshness}"
            ))),
            (Err(cause), _) | (_, Err(cause)) => Err(cause),
            (Ok(outcome), Ok(())) => Ok(outcome),
        }
    }

    /// Monotonic source time is never taken from the publisher's event/source timestamp.
    fn elapsed(&self, at: Instant) -> DriverResult<u64> {
        elapsed(self.context.clock_origin, at)
    }

    /// Publish source-local loss/expiry with all original sample evidence intact.
    fn publish_freshness(&mut self, wall: DateTime<Utc>) -> DriverResult<()> {
        let freshness = match self.guard.status() {
            Status::Active => Freshness::Current,
            Status::Expired => Freshness::Stale,
            Status::Recovering => Freshness::Recovering,
            Status::Unknown => Freshness::Unknown,
        };
        let Some(samples) = &mut self.samples else {
            return Ok(());
        };
        self.freshness_pending |= samples.freshness(freshness, wall);
        if self.freshness_pending {
            let receipt = self
                .context
                .ingress
                .accept_with_work(self.context.generation, &samples.data, None, &mut self.work)
                .map_err(protocol_error)?
                .receipt;
            if receipt.accepted_samples != self.projection.count {
                return Err(DriverError::InvalidStateError(
                    "GOOSE freshness receipt does not cover every projected point".into(),
                ));
            }
            self.freshness_pending = false;
        }
        Ok(())
    }
}

/// One conversion to the explicit source clock, rejecting reordered local observations.
fn elapsed(origin: Instant, at: Instant) -> DriverResult<u64> {
    let duration = at
        .checked_duration_since(origin)
        .ok_or_else(|| config_error("GOOSE observation precedes its capture clock"))?;
    u64::try_from(duration.as_millis()).map_err(|_| config_error("GOOSE monotonic clock overflow"))
}

/// Protocol/ingress failures are translated only at this actual driver/host boundary.
fn protocol_error(cause: impl Display) -> DriverError {
    DriverError::SessionError(cause.to_string())
}

/// Construction limits and invalid schemas are configuration/admission failures.
fn catalog_error(cause: ProtocolError) -> DriverError {
    match cause {
        ProtocolError::LimitExceeded { resource, .. } => DriverError::ResourceExhausted {
            resource: resource.into(),
        },
        ProtocolError::AllocationFailed => DriverError::ResourceExhausted {
            resource: "GOOSE catalog allocation".into(),
        },
        other => config_error(other.to_string()),
    }
}
