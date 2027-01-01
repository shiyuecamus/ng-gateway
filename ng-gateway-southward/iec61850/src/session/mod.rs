//! Attempt-scoped native owner. Cancellation never detaches its join handle.
mod attributes;

use self::attributes::{Names, TypeWindow};
use crate::{
    association::{
        budget, error, Link, PendingWrite, Purpose, RequestDeadlines, SessionPayload, WriteStep,
        Writer,
    },
    co_owner::{
        next_progress as next_co_progress, prepare_job as prepare_co_job,
        resolve_response as resolve_co_response, route_report as route_co_report, CoWork,
    },
    config::{self, config_error, Limits, MmsReference, ReportMember, RootReference, SboClass},
    connector,
    gi_owner::GiOwner,
    handle::{
        unconfirmed, ControlJob, Job, Live, MmsCatalog, MmsHandle, ReportEngineering,
        ReportFieldEngineering,
    },
    mapping::{report_time_of_entry, stale, Mapping, MemberType, ScalarCodec},
    model::{ControlPoint, ParameterPoint},
    observation::Signal,
    report_owner::{self, ReportActivation},
    report_projection::ReportProjection,
    report_stream::{self, ActiveSource, Context, Incoming, Policy},
};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures_util::{stream::FuturesUnordered, StreamExt};
use mms::{
    ObjectClass, ObjectName, ObjectScope, Pdu, Request, Response, TypeSpecification,
    VariableAccess, WriteResult,
};
use mpsc::Receiver as MpscReceiver;
use ng_gateway_models::control::phase::ControlSendPhase;
use ng_gateway_sdk::{
    cancellation::Cancellation,
    control::{self as sdk_control, ControlOutcome},
    error::{DriverError, DriverResult},
    ingress::IngressGeneration,
    southward::types::CollectionType,
    supervision::{
        protocol::{RunOutcome, Session, SessionContext},
        r#loop::SupervisorParams,
        state::{FailurePhase, FailureReport},
    },
};
use oneshot::Sender;
use rcb::Layout;
use watch::Receiver;

use ng_proto_iec61850::{
    asn1::{DecodeBudget, Limits as SchemaLimits},
    mms::{
        codec as mms,
        control::{
            self,
            layout::{Layout as ControlLayout, Model as ControlModel},
        },
        data::{AccessError, AccessResult, Data},
        model::{Shape, Step},
        named::{OwnedCatalog, OwnedDefinition},
        owner::{ReceiveOutcome, Retirement, Ticket, UnconfirmedFrame, WriteCompletion},
        report::{
            activation::{Activation, Issue as ActivationIssue},
            rcb,
        },
    },
};
use serde_json::json;
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    future::{self, Future},
    mem,
    pin::Pin,
    ptr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, oneshot, watch, OwnedSemaphorePermit, Semaphore},
    task::JoinHandle,
    time,
};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

pub(crate) struct Verified {
    shapes: Vec<Arc<Shape>>,
    mappings: Vec<Mapping>,
    pub(crate) reports: Vec<ReportActivation>,
    parameters: BTreeMap<i32, Shape>,
    pub(crate) controls: Arc<BTreeMap<i32, VerifiedControl>>,
}

pub(crate) struct VerifiedControl {
    pub(crate) layout: ControlLayout,
    pub(crate) value_shape: Shape,
}

#[derive(Clone)]
enum OwnerExit {
    Running,
    Reconnect,
    Failed(FailureReport),
    Stopped,
    TlsShutdownFailed(Arc<str>),
}

fn owner_failure(cause: &DriverError) -> OwnerExit {
    OwnerExit::Failed(FailureReport {
        phase: FailurePhase::Run,
        kind: connector::failure_kind(cause),
        summary: Arc::from(cause.to_string()),
        code: Some(Arc::from("iec_mms_owner_failed")),
    })
}
/// The unique owner of one association and its single native request task.
pub struct MmsSession {
    handle: Arc<MmsHandle>,
    link: Option<Link>,
    generation: IngressGeneration,
    deadline: Instant,
    cancel: Option<CancellationToken>,
    task: Option<JoinHandle<()>>,
    ended: Option<Receiver<OwnerExit>>,
    shutdown_failure: Option<String>,
}
impl MmsSession {
    pub(crate) fn new(
        handle: Arc<MmsHandle>,
        link: Link,
        generation: IngressGeneration,
        deadline: Instant,
    ) -> Self {
        Self {
            handle,
            link: Some(link),
            generation,
            deadline,
            cancel: None,
            task: None,
            ended: None,
            shutdown_failure: None,
        }
    }
}
#[async_trait::async_trait]
impl Session for MmsSession {
    type Handle = MmsHandle;
    type Error = DriverError;
    fn handle(&self) -> &Arc<Self::Handle> {
        &self.handle
    }
    async fn init(&mut self, ctx: &SessionContext) -> DriverResult<()> {
        let link = self
            .link
            .as_mut()
            .ok_or_else(|| error("Session init cannot be repeated"))?;
        link.establish(
            &self.handle.channel.config,
            Purpose::Acquisition(self.handle.channel.collection_type),
            self.deadline,
            &ctx.cancel,
        )
        .await?;
        let verified = verify(link, &self.handle, self.deadline, &ctx.cancel).await?;
        if ctx.cancel.is_cancelled() || Instant::now() >= self.deadline {
            return Err(error("initialization cancelled or expired"));
        }
        let startup_budget =
            Duration::from_millis(self.handle.channel.config.limits.report_startup_timeout_ms);
        let startup_deadline = Instant::now()
            .checked_add(startup_budget)
            .ok_or_else(|| config_error("report startup deadline overflow"))?;
        let (readiness_sender, readiness_receiver) =
            if self.handle.channel.collection_type == CollectionType::Report {
                let (sender, receiver) = oneshot::channel();
                (Some(sender), Some(receiver))
            } else {
                (None, None)
            };
        let link = self
            .link
            .take()
            .ok_or_else(|| error("missing initialized transport"))?;
        let calling_window = link.calling_window()?;
        let send_bound = link.send_bound;
        let receive_bound = link.receive_bound;
        let cancel = ctx.cancel.child_token();
        let (tx, rx) = mpsc::channel(self.handle.channel.config.limits.max_pending_jobs);
        let (control_tx, control_rx) =
            mpsc::channel(self.handle.channel.config.limits.max_pending_controls);
        let (done, ended) = watch::channel(OwnerExit::Running);
        let live = Arc::new(Live {
            generation: self.generation,
            calling_window,
            send_bound,
            receive_bound,
            tx,
            control_tx,
            controls: Arc::clone(&verified.controls),
            control_bytes: Arc::new(Semaphore::new(
                self.handle.channel.config.limits.max_control_queue_bytes,
            )),
            control_count: Arc::new(Semaphore::new(
                self.handle.channel.config.limits.max_pending_controls,
            )),
            cancel: cancel.clone(),
            result_bytes: Arc::new(Semaphore::new(
                self.handle.channel.config.limits.max_batch_bytes,
            )),
            quota: Arc::new(Semaphore::new(
                self.handle.channel.config.limits.max_queued_points,
            )),
        });
        self.handle.live.store(Some(Arc::clone(&live)));
        let handle = Arc::clone(&self.handle);
        let task_live = Arc::clone(&live);
        self.task = Some(tokio::spawn(
            async move {
                let exit = run_owner(
                    link,
                    verified,
                    OwnerRequests {
                        polls: rx,
                        controls: control_rx,
                    },
                    &handle,
                    &task_live,
                    readiness_sender,
                )
                .await;
                handle
                    .live
                    .compare_and_swap(&Some(Arc::clone(&task_live)), None);
                done.send_replace(exit);
            }
            .in_current_span(),
        ));
        self.cancel = Some(cancel);
        self.ended = Some(ended);
        if let Some(receiver) = readiness_receiver {
            let readiness = tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => Err(DriverError::ServiceUnavailable),
                _ = time::sleep_until(startup_deadline.into()) => Err(DriverError::Timeout(startup_budget)),
                result = receiver => result.map_err(|_| error("report owner ended before startup readiness"))?,
            };
            if let Err(cause) = readiness {
                self.shutdown().await?;
                return Err(cause);
            }
        }
        Ok(())
    }
    async fn run(&mut self, ctx: SessionContext) -> DriverResult<RunOutcome> {
        let ended = self
            .ended
            .as_mut()
            .ok_or_else(|| error("Session was not initialized"))?;
        loop {
            match ended.borrow().clone() {
                OwnerExit::Running => {}
                OwnerExit::Reconnect => {
                    return Ok(RunOutcome::ReconnectRequested(Arc::from(
                        "MMS I/O owner requested another association",
                    )));
                }
                OwnerExit::Failed(report) => return Ok(RunOutcome::Fatal(report)),
                OwnerExit::Stopped => return Ok(RunOutcome::Disconnected),
                OwnerExit::TlsShutdownFailed(reason) => {
                    return Err(DriverError::ShutdownIncomplete {
                        reason: reason.to_string(),
                    });
                }
            }
            tokio::select! {biased;_=ctx.cancel.cancelled()=>return Ok(RunOutcome::Disconnected),result=ended.changed()=>if result.is_err(){return Ok(RunOutcome::Disconnected);}}
        }
    }
    async fn shutdown(&mut self) -> DriverResult<()> {
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
        }
        // A replaced epoch must not be detached by an old session's cleanup.
        if let Some(live) = self.handle.live.load_full() {
            if live.generation == self.generation {
                self.handle.live.compare_and_swap(&Some(live), None);
            }
        }
        self.link = None;
        if let Some(task) = self.task.as_mut() {
            let result = task.await;
            self.task = None;
            if let Err(cause) = result {
                self.shutdown_failure = Some(format!("MMS native owner join failed: {cause}"));
            } else if let Some(ended) = &self.ended {
                if let OwnerExit::TlsShutdownFailed(reason) = &*ended.borrow() {
                    // A cancelled run observer may have missed the actor's terminal close result.
                    self.shutdown_failure = Some(reason.to_string());
                }
            }
        }
        if let Some(reason) = &self.shutdown_failure {
            return Err(DriverError::ShutdownIncomplete {
                reason: reason.clone(),
            });
        }
        Ok(())
    }
}
fn object(root: &RootReference) -> ObjectName<'_> {
    ObjectName::Domain {
        domain: Cow::Borrowed(&root.domain),
        item: Cow::Borrowed(&root.item),
    }
}
fn report_object(reference: &MmsReference) -> ObjectName<'_> {
    ObjectName::Domain {
        domain: Cow::Borrowed(&reference.domain),
        item: Cow::Borrowed(&reference.item),
    }
}
fn reject_unexpected_report(frame: UnconfirmedFrame<'_>) -> DriverResult<()> {
    Err(error(format!(
        "MMS report arrived without an active report binding: {:?}",
        frame.report().access
    )))
}

async fn verify_exchange(
    link: &mut Link,
    request: &Request<'_>,
    deadline: Instant,
    cancel: &CancellationToken,
    limits: &Limits,
) -> DriverResult<Bytes> {
    let ticket = link.submit(request, deadline, cancel).await?;
    receive_verified(link, deadline, cancel, limits, |actual, raw| {
        if actual != ticket {
            return Err(error("unexpected MMS reply during verification"));
        }
        Ok(Some(raw))
    })
    .await
}

/// Verification owns every outstanding invocation until the whole group is
/// resolved. An unsolicited report, alien ticket or abandoned group invalidates
/// this association. Neither a late reply nor an extra frame buys more time.
async fn receive_verified<T>(
    link: &mut Link,
    deadline: Instant,
    cancel: &CancellationToken,
    limits: &Limits,
    mut accept: impl FnMut(Ticket, Bytes) -> DriverResult<Option<T>>,
) -> DriverResult<T> {
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(DriverError::ServiceUnavailable),
        _ = time::sleep_until(deadline.into()) => Err(error("MMS verification deadline elapsed")),
        result = async {
            let mut events = 0usize;
            let mut bytes = 0usize;
            loop {
                let mut payload = link.receive_payload().await?;
                let (raw, outcome) = link.classify(&mut payload)?;
                match outcome {
                    ReceiveOutcome::Matched { ticket, .. } => {
                        if let Some(completed) = accept(ticket, raw)? {
                            return Ok(completed);
                        }
                    }
                    ReceiveOutcome::Unconfirmed(frame) => reject_unexpected_report(frame)?,
                    ReceiveOutcome::Late { invoke_id, .. } => {
                        events = events.saturating_add(1);
                        bytes = bytes.saturating_add(raw.len());
                        if events > limits.max_interleaved_events
                            || bytes > limits.max_interleaved_bytes
                        {
                            return Err(error("MMS verification event budget exceeded"));
                        }
                        tracing::warn!(invoke_id, "MMS late response ignored during verification");
                    }
                    other => return Err(error(format!("unexpected MMS verification event: {other:?}"))),
                }
            }
        } => result,
    };
    if result.is_err() {
        link.invalidate();
    }
    result
}
/// Actual named definitions live only for this association's verification attempt.
struct NamedTypes {
    definitions: OwnedCatalog,
    budget: DecodeBudget,
    maximum_depth: usize,
}
impl NamedTypes {
    /// Bound retained definitions, dependency descriptors and normalization work independently.
    fn new(limits: &Limits) -> DriverResult<Self> {
        Ok(Self {
            definitions: OwnedCatalog::default(),
            maximum_depth: usize::from(limits.max_nesting).min(64),
            budget: DecodeBudget::new(SchemaLimits {
                max_items: limits.max_discovery_names.min(65536),
                max_allocation_bytes: limits.max_schema_bytes,
                max_work: limits
                    .max_schema_bytes
                    .checked_mul(4)
                    .ok_or_else(|| config_error("named-type work budget overflow"))?,
                ..SchemaLimits::default()
            })
            .map_err(error)?,
        })
    }

    /// Fetch each exact dependency once, on the sole link and its unchanged total deadline.
    /// The visitor consumes a fully normalized type while borrowed definition text stays alive.
    async fn with_type<T>(
        &mut self,
        link: &mut Link,
        specification: TypeSpecification<'_>,
        deadline: Instant,
        cancel: &CancellationToken,
        limits: &Limits,
        visitor: impl FnOnce(&TypeSpecification<'_>) -> DriverResult<T>,
    ) -> DriverResult<T> {
        let visit = |actual: &TypeSpecification<'_>| {
            if cancel.is_cancelled() || Instant::now() >= deadline {
                return Err(error("MMS type verification cancelled or expired"));
            }
            let result = visitor(actual)?;
            if cancel.is_cancelled() || Instant::now() >= deadline {
                return Err(error("MMS type verification cancelled or expired"));
            }
            Ok(result)
        };
        if cancel.is_cancelled() || Instant::now() >= deadline {
            return Err(error("MMS type verification cancelled or expired"));
        }
        let references = specification
            .named_references(self.maximum_depth, &mut self.budget)
            .map_err(error)?;
        if references.is_empty() {
            return visit(&specification);
        }
        if references
            .iter()
            .all(|name| self.definitions.contains(name))
        {
            let resolver = self.definitions.resolver();
            let resolved = resolver
                .resolve(&specification, self.maximum_depth, &mut self.budget)
                .map_err(error)?;
            return visit(&resolved);
        }
        drop(references);
        let root = specification
            .retain(self.maximum_depth, &mut self.budget)
            .map_err(error)?;
        let mut pending = BTreeSet::new();
        for name in root
            .named_references(self.maximum_depth, &mut self.budget)
            .map_err(error)?
        {
            if !self.definitions.contains(name) && !pending.contains(name) {
                self.budget
                    .external_descriptors::<(ObjectName<'static>, usize)>(4)
                    .map_err(error)?;
                pending.insert(name.retain(&mut self.budget).map_err(error)?);
            }
        }
        while let Some(name) = pending.pop_first() {
            if self.definitions.contains(&name) {
                continue;
            }
            let request_name = match &name {
                ObjectName::Vmd(item) => ObjectName::Vmd(Cow::Borrowed(item)),
                ObjectName::Domain { domain, item } => ObjectName::Domain {
                    domain: Cow::Borrowed(domain),
                    item: Cow::Borrowed(item),
                },
                ObjectName::Association(item) => ObjectName::Association(Cow::Borrowed(item)),
            };
            let bytes = verify_exchange(
                link,
                &Request::GetNamedTypeAttributes(request_name),
                deadline,
                cancel,
                limits,
            )
            .await?;
            let Pdu::Response {
                service: Response::GetNamedTypeAttributes { specification, .. },
                ..
            } = mms::decode(&bytes, link.codec_limits(), &mut budget()?).map_err(error)?
            else {
                return Err(config_error("named-type definition lookup failed"));
            };
            let captured =
                OwnedDefinition::capture(name, specification, self.maximum_depth, &mut self.budget)
                    .map_err(error)?;
            for dependency in captured
                .specification
                .named_references(self.maximum_depth, &mut self.budget)
                .map_err(error)?
            {
                if dependency != &captured.name
                    && !self.definitions.contains(dependency)
                    && !pending.contains(dependency)
                {
                    self.budget
                        .external_descriptors::<(ObjectName<'static>, usize)>(4)
                        .map_err(error)?;
                    pending.insert(dependency.retain(&mut self.budget).map_err(error)?);
                }
            }
            self.definitions
                .insert(captured, &mut self.budget)
                .map_err(error)?;
        }
        let resolver = self.definitions.resolver();
        let resolved = resolver
            .resolve(&root, self.maximum_depth, &mut self.budget)
            .map_err(error)?;
        visit(&resolved)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/session.rs"]
mod named_type_tests;

async fn discover(
    link: &mut Link,
    class: ObjectClass,
    scope: ObjectScope<'_>,
    needed: &HashSet<&str>,
    handle: &MmsHandle,
    deadline: Instant,
    cancel: &CancellationToken,
) -> DriverResult<()> {
    let limits = &handle.channel.config.limits;
    let mut missing = needed.clone();
    let mut cursor = None::<String>;
    let mut cursors = HashSet::new();
    let mut count = 0usize;
    for _ in 0..limits.max_discovery_pages {
        let request = Request::GetNameList {
            class,
            scope: scope.clone(),
            continue_after: cursor.as_deref().map(Cow::Borrowed),
        };
        let bytes = verify_exchange(link, &request, deadline, cancel, limits).await?;
        let (names, more_follows) =
            match mms::decode(&bytes, link.codec_limits(), &mut budget()?).map_err(error)? {
                Pdu::Response {
                    service:
                        Response::GetNameList {
                            names,
                            more_follows,
                        },
                    ..
                } => (names, more_follows),
                Pdu::ConfirmedError { error: cause, .. } => {
                    tracing::warn!(
                        ?cause,
                        "MMS directory denied; exact variable attributes still required"
                    );
                    return Ok(());
                }
                Pdu::Reject(cause) => {
                    tracing::warn!(
                        ?cause,
                        "MMS directory rejected; exact variable attributes still required"
                    );
                    return Ok(());
                }
                _ => return Err(error("unexpected GetNameList response")),
            };
        count = count
            .checked_add(names.len())
            .ok_or_else(|| config_error("discovery count overflow"))?;
        if count > limits.max_discovery_names {
            tracing::warn!("MMS directory enumeration stopped at the name budget; exact variable attributes still required");
            return Ok(());
        }
        for name in &names {
            missing.remove::<str>(name.as_ref());
        }
        if missing.is_empty() {
            return Ok(());
        }
        if !more_follows {
            // Directory expansion of hierarchical members is not assumed. The
            // exact name still has to pass GVA/type validation before Ready.
            tracing::warn!(
                missing_count = missing.len(),
                "MMS members not listed; validating their exact variable attributes"
            );
            return Ok(());
        }
        let next = names
            .last()
            .ok_or_else(|| error("empty continuing discovery page"))?
            .to_string();
        if !cursors.insert(next.clone()) {
            return Err(error("GetNameList cursor cycle"));
        }
        cursor = Some(next);
    }
    tracing::warn!("MMS directory enumeration stopped at the page budget; exact variable attributes still required");
    Ok(())
}
pub(crate) async fn verify(
    link: &mut Link,
    handle: &MmsHandle,
    deadline: Instant,
    cancel: &CancellationToken,
) -> DriverResult<Verified> {
    let catalog = &handle.catalog;
    let domains = catalog
        .roots
        .iter()
        .map(|root| root.domain.as_ref())
        .collect::<HashSet<_>>();
    if link.has_directory && !domains.is_empty() {
        discover(
            link,
            ObjectClass::Domain,
            ObjectScope::Vmd,
            &domains,
            handle,
            deadline,
            cancel,
        )
        .await?;
    }
    if !link.has_directory {
        tracing::warn!(
            "MMS peer does not advertise directory service; verifying configured exact names only"
        );
    }
    let has_directory = link.has_directory;
    for domain in domains.into_iter().filter(|_| has_directory) {
        let needed = catalog
            .roots
            .iter()
            .filter(|root| root.domain.as_ref() == domain)
            .map(|root| root.item.as_ref())
            .collect();
        discover(
            link,
            ObjectClass::NamedVariable,
            ObjectScope::Domain(Cow::Borrowed(domain)),
            &needed,
            handle,
            deadline,
            cancel,
        )
        .await?;
    }
    let mut pool = VerifiedShapes::default();
    let mut charged = catalog
        .roots
        .len()
        .checked_mul(mem::size_of::<Arc<Shape>>())
        .and_then(|handles| handles.checked_add(catalog.metadata_bytes))
        .filter(|total| *total <= handle.channel.config.limits.max_schema_bytes)
        .ok_or_else(|| config_error("root descriptor storage exceeds MMS schema byte quota"))?;
    let mut shapes = Vec::new();
    shapes
        .try_reserve_exact(catalog.roots.len())
        .map_err(|cause| config_error(format!("MMS root allocation failed: {cause}")))?;
    let mut named_types = NamedTypes::new(&handle.channel.config.limits)?;
    let config = &handle.channel.config;
    let required = config
        .report_sources
        .iter()
        .map(|source| source.members.len())
        .max()
        .unwrap_or(0)
        .max(catalog.roots.len())
        .max(1);
    let width = required.min(usize::from(link.calling_window()?));
    let mut window = TypeWindow::new(&catalog.model_budget, width, link.receive_bound)?;
    for group in catalog.roots.chunks(window.width()) {
        window
            .fetch(link, Names::Roots(group), deadline, cancel, &config.limits)
            .await?;
        for (index, root) in group.iter().enumerate() {
            let bytes = window.response(index)?;
            let specification =
                match mms::decode(bytes, link.codec_limits(), &mut budget()?).map_err(error)? {
                    Pdu::Response {
                        service: Response::GetVariableAccessAttributes { specification, .. },
                        ..
                    } => specification,
                    Pdu::ConfirmedError { error: cause, .. } => {
                        return Err(config_error(format!(
                            "GetVariableAccessAttributes rejected {}/{}: {cause:?}",
                            root.domain, root.item
                        )))
                    }
                    Pdu::Reject(cause) => {
                        return Err(config_error(format!(
                            "GetVariableAccessAttributes rejected {}/{}: {cause:?}",
                            root.domain, root.item
                        )))
                    }
                    _ => return Err(error("Unexpected GetVariableAccessAttributes response")),
                };
            shapes.push(
                named_types
                    .with_type(
                        link,
                        specification,
                        deadline,
                        cancel,
                        &handle.channel.config.limits,
                        |specification| {
                            pool.intern(specification, &handle.channel.config.limits, &mut charged)
                        },
                    )
                    .await
                    .map_err(|cause| {
                        config_error(format!(
                            "Unsupported actual type at {}/{}: {cause}",
                            root.domain, root.item
                        ))
                    })?,
            );
        }
    }
    if (!catalog.parameters.is_empty() || !catalog.controls.is_empty()) && !link.has_write {
        return Err(config_error(
            "peer did not advertise MMS Write for engineered parameters or controls",
        ));
    }
    let mut parameters = BTreeMap::new();
    for (id, point) in &catalog.parameters {
        let bytes = verify_exchange(
            link,
            &Request::GetVariableAccessAttributes(object(&point.root)),
            deadline,
            cancel,
            &handle.channel.config.limits,
        )
        .await?;
        let specification =
            match mms::decode(&bytes, link.codec_limits(), &mut budget()?).map_err(error)? {
                Pdu::Response {
                    service: Response::GetVariableAccessAttributes { specification, .. },
                    ..
                } => specification,
                other => {
                    return Err(config_error(format!(
                        "parameter {} online type lookup failed: {other:?}",
                        point.root.item
                    )))
                }
            };
        let shape = named_types
            .with_type(
                link,
                specification,
                deadline,
                cancel,
                &handle.channel.config.limits,
                |specification| {
                    Shape::compile(
                        specification,
                        (&handle.channel.config.limits).into(),
                        &mut charged,
                    )
                    .map_err(|cause| config_error(cause.to_string()))
                },
            )
            .await?;
        ScalarCodec { shape: &shape }.check_writable_type(point.data_type)?;
        parameters.insert(*id, shape);
    }
    let mut controls = BTreeMap::new();
    for (id, point) in &catalog.controls {
        controls.insert(
            *id,
            verify_control_source(
                link,
                point,
                &handle.channel.config.limits,
                &mut charged,
                &mut named_types,
                deadline,
                cancel,
            )
            .await?,
        );
    }
    let mut reports = Vec::new();
    reports
        .try_reserve_exact(catalog.reports.len())
        .map_err(|cause| config_error(format!("report activation allocation failed: {cause}")))?;
    let mut member_types = ReportTypes {
        window,
        pool,
        entries: HashMap::new(),
        charged: &mut charged,
        named: &mut named_types,
    };
    for engineering in &catalog.reports {
        reports.push(
            verify_report_source(
                link,
                handle,
                engineering,
                &shapes,
                &mut member_types,
                deadline,
                cancel,
            )
            .await?,
        );
    }
    let mappings = catalog
        .points
        .iter()
        .enumerate()
        .map(|(index, point)| {
            Mapping::new(&shapes[catalog.point_roots[index]], point).map_err(|cause| {
                config_error(format!(
                    "Point {} binding validation failed: {cause}",
                    point.id
                ))
            })
        })
        .collect::<DriverResult<Vec<_>>>()?;
    Ok(Verified {
        shapes,
        mappings,
        reports,
        parameters,
        controls: Arc::new(controls),
    })
}

async fn read_control_attribute(
    link: &mut Link,
    point: &ControlPoint,
    attribute: &str,
    optional: bool,
    limits: &Limits,
    deadline: Instant,
    cancel: &CancellationToken,
) -> DriverResult<Option<i128>> {
    let item = format!(
        "{}${attribute}",
        point.object.item().replacen("$CO$", "$CF$", 1)
    );
    if item.len() > 255 {
        return Err(config_error(
            "IEC control attribute MMS name exceeds 255 octets",
        ));
    }
    let bytes = verify_exchange(
        link,
        &Request::Read {
            specification_with_result: false,
            access: VariableAccess::Explicit(
                vec![ObjectName::Domain {
                    domain: Cow::Borrowed(point.object.domain()),
                    item: Cow::Borrowed(&item),
                }]
                .into_iter()
                .map(Into::into)
                .collect(),
            ),
        },
        deadline,
        cancel,
        limits,
    )
    .await?;
    let pdu = mms::decode(&bytes, link.codec_limits(), &mut budget()?).map_err(error)?;
    match pdu {
        Pdu::Response {
            service: Response::Read { results, .. },
            ..
        } => match results.as_slice() {
            [AccessResult::Success(Data::Integer(value))] => Ok(Some(*value)),
            [AccessResult::Success(Data::Unsigned(value))] => i128::try_from(*value)
                .map(Some)
                .map_err(|_| config_error(format!("IEC control {attribute} exceeds signed range"))),
            [AccessResult::Failure(
                AccessError::ObjectUndefined | AccessError::ObjectNonExistent,
            )] if optional => {
                tracing::info!(point_id = point.id, attribute, "IEC control attribute is not online-readable; explicit engineering remains authoritative");
                Ok(None)
            }
            [AccessResult::Failure(cause)] => Err(config_error(format!(
                "IEC control {attribute} read was denied: {cause:?}"
            ))),
            _ => Err(config_error(format!(
                "IEC control {attribute} has another online value type or result count"
            ))),
        },
        other => Err(config_error(format!(
            "IEC control {attribute} online read failed: {other:?}"
        ))),
    }
}

async fn verify_control_source(
    link: &mut Link,
    point: &ControlPoint,
    limits: &Limits,
    charged: &mut usize,
    named: &mut NamedTypes,
    deadline: Instant,
    cancel: &CancellationToken,
) -> DriverResult<VerifiedControl> {
    let expected = ControlModel::try_from(point.config.expected_control_model)
        .map_err(|cause| config_error(cause.to_string()))?;
    let observed = read_control_attribute(link, point, "ctlModel", false, limits, deadline, cancel)
        .await?
        .ok_or_else(|| config_error("IEC control ctlModel is not online-readable"))?;
    if observed != i128::from(point.config.expected_control_model) {
        return Err(config_error(format!(
            "IEC control {} ctlModel changed: expected {} observed {observed}",
            point.object.item(),
            point.config.expected_control_model
        )));
    }
    if matches!(
        expected,
        ControlModel::SelectNormal | ControlModel::SelectEnhanced
    ) {
        let observed =
            read_control_attribute(link, point, "sboClass", true, limits, deadline, cancel).await?;
        let configured = point
            .config
            .sbo_class
            .ok_or_else(|| config_error("IEC SBO control lacks engineered sboClass"))?;
        let expected_class = match configured {
            SboClass::OperateOnce => 0,
            SboClass::OperateMany => 1,
        };
        if configured == SboClass::OperateMany && observed != Some(1) {
            return Err(config_error(
                "IEC operateMany requires an online-readable matching sboClass",
            ));
        }
        if observed.is_some_and(|value| value != expected_class) {
            return Err(config_error(
                "IEC control sboClass differs from engineering",
            ));
        }
        let observed =
            read_control_attribute(link, point, "sboTimeout", true, limits, deadline, cancel)
                .await?;
        let configured = point
            .config
            .selection_timeout_ms
            .ok_or_else(|| config_error("IEC SBO control lacks engineered selection timeout"))?;
        if observed.is_some_and(|value| value != i128::from(configured)) {
            return Err(config_error(
                "IEC control sboTimeout differs from engineering",
            ));
        }
    }
    if matches!(
        expected,
        ControlModel::DirectEnhanced | ControlModel::SelectEnhanced
    ) {
        let observed =
            read_control_attribute(link, point, "operTimeout", true, limits, deadline, cancel)
                .await?;
        let configured = point
            .config
            .termination_timeout_ms
            .ok_or_else(|| config_error("IEC enhanced control lacks termination timeout"))?;
        if observed.is_some_and(|value| value != i128::from(configured)) {
            return Err(config_error(
                "IEC control operTimeout differs from engineering",
            ));
        }
    }
    let bytes = verify_exchange(
        link,
        &Request::GetVariableAccessAttributes(ObjectName::Domain {
            domain: Cow::Borrowed(point.object.domain()),
            item: Cow::Borrowed(point.object.item()),
        }),
        deadline,
        cancel,
        limits,
    )
    .await?;
    let specification =
        match mms::decode(&bytes, link.codec_limits(), &mut budget()?).map_err(error)? {
            Pdu::Response {
                service: Response::GetVariableAccessAttributes { specification, .. },
                ..
            } => specification,
            other => {
                return Err(config_error(format!(
                    "IEC control {} online CO type lookup failed: {other:?}",
                    point.object.item()
                )))
            }
        };
    let (layout, value_shape) = named
        .with_type(
            link,
            specification,
            deadline,
            cancel,
            limits,
            |specification| {
                let (layout, value_specification) =
                    ControlLayout::from_type(point.object.clone(), expected, specification)
                        .map_err(|cause| config_error(cause.to_string()))?;
                let value_shape = Shape::compile(value_specification, (limits).into(), charged)
                    .map_err(|cause| config_error(cause.to_string()))?;
                Ok((layout, value_shape))
            },
        )
        .await?;
    let origin_identifier = config::selector(&point.config.origin_identifier_hex, 64)?;
    if !layout
        .operate()
        .accepts_origin_identifier(origin_identifier.len())
    {
        return Err(config_error(
            "IEC control origin identifier length differs from online CO type",
        ));
    }
    *charged = charged
        .checked_add(
            mem::size_of::<ControlLayout>()
                + point.object.domain().len()
                + point.object.item().len(),
        )
        .filter(|bytes| *bytes <= limits.max_schema_bytes)
        .ok_or_else(|| config_error("IEC control layout exceeds schema byte budget"))?;
    ScalarCodec {
        shape: &value_shape,
    }
    .check_writable_type(point.data_type)?;
    Ok(VerifiedControl {
        layout,
        value_shape,
    })
}

/// Physical names are always read and validated independently. Only the
/// normalized immutable type can be shared, after structural equality including
/// component names, order, widths and array cardinalities has been established.
#[derive(Default)]
struct VerifiedShapes {
    unique: HashSet<Arc<Shape>>,
}

impl VerifiedShapes {
    fn intern(
        &mut self,
        specification: &TypeSpecification<'_>,
        limits: &Limits,
        used: &mut usize,
    ) -> DriverResult<Arc<Shape>> {
        // The candidate is real concurrent storage even when it is a duplicate.
        // Compile within the remaining quota. Drop the candidate before returning
        // shared backing, never weaken limits to admit a cache hit.
        let mut peak = *used;
        let candidate = Shape::compile(specification, limits.into(), &mut peak)
            .map_err(|cause| config_error(cause.to_string()))?;
        if let Some(known) = self.unique.get(&candidate) {
            return Ok(Arc::clone(known));
        }
        // Arc counters, alignment and old/new hash table slots at a grow.
        // At most four buckets per entry on the initial insertion.
        let reserved = peak
            .checked_add(128)
            .filter(|total| *total <= limits.max_schema_bytes)
            .ok_or_else(|| config_error("verified MMS shape index exceeds schema byte quota"))?;
        self.unique
            .try_reserve(1)
            .map_err(|cause| config_error(format!("MMS shape index allocation failed: {cause}")))?;
        let shape = Arc::new(candidate);
        self.unique.insert(Arc::clone(&shape));
        *used = reserved;
        Ok(shape)
    }
}

/// Connection-attempt type cache; every selector reuses the same verified base tree.
struct ReportTypes<'a> {
    window: TypeWindow,
    pool: VerifiedShapes,
    /// Source names are retained only within this startup attempt.
    entries: HashMap<MmsReference, Arc<Shape>>,
    /// Shared channel schema admission, including descriptor and cache ownership.
    charged: &'a mut usize,
    /// Shared actual named definitions, never carried into another association.
    named: &'a mut NamedTypes,
}

impl ReportTypes<'_> {
    /// Drain and check each distinct native name before reusing its parsed
    /// type across ordered alternate-access selectors in this association.
    async fn load(
        &mut self,
        link: &mut Link,
        members: &[ReportMember],
        limits: &Limits,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> DriverResult<()> {
        let names = Names::Members {
            group: members,
            known: &self.entries,
        };
        self.window
            .fetch(link, names, deadline, cancel, limits)
            .await?;
        let mut slot = 0;
        for member in members {
            let reference = &member.variable;
            if self.entries.contains_key(reference) {
                continue;
            }
            let bytes = self.window.response(slot)?;
            slot += 1;
            let specification =
                match mms::decode(bytes, link.codec_limits(), &mut budget()?).map_err(error)? {
                    Pdu::Response {
                        service: Response::GetVariableAccessAttributes { specification, .. },
                        ..
                    } => specification,
                    other => {
                        return Err(config_error(format!(
                            "data-set base variable {} type lookup failed: {other:?}",
                            reference.display()
                        )))
                    }
                };
            let actual = self
                .named
                .with_type(
                    link,
                    specification,
                    deadline,
                    cancel,
                    limits,
                    |specification| self.pool.intern(specification, limits, self.charged),
                )
                .await
                .map_err(|cause| {
                    config_error(format!(
                        "data-set base variable {} type invalid: {cause}",
                        reference.display()
                    ))
                })?;
            let extra = reference
                .domain
                .len()
                .checked_add(reference.item.len())
                .and_then(|bytes| bytes.checked_add(128 + 2 * mem::size_of::<usize>()))
                .ok_or_else(|| config_error("report type cache byte charge overflow"))?;
            *self.charged = self
                .charged
                .checked_add(extra)
                .filter(|bytes| *bytes <= limits.max_schema_bytes)
                .ok_or_else(|| config_error("report type cache exceeds schema byte quota"))?;
            self.entries.try_reserve(1).map_err(|cause| {
                config_error(format!("report type cache allocation failed: {cause}"))
            })?;
            self.entries.insert(reference.clone(), actual);
        }
        Ok(())
    }
}

async fn verify_report_source(
    link: &mut Link,
    handle: &MmsHandle,
    engineering: &ReportEngineering,
    shapes: &[Arc<Shape>],
    member_types: &mut ReportTypes<'_>,
    deadline: Instant,
    cancel: &CancellationToken,
) -> DriverResult<ReportActivation> {
    let source = &handle.channel.config.report_sources[engineering.source_index];
    let limits = &handle.channel.config.limits;
    let bytes = verify_exchange(
        link,
        &Request::GetNamedVariableListAttributes(report_object(&source.data_set)),
        deadline,
        cancel,
        limits,
    )
    .await?;
    let variables = match mms::decode(&bytes, link.codec_limits(), &mut budget()?).map_err(error)? {
        Pdu::Response {
            service: Response::GetNamedVariableListAttributes { variables, .. },
            ..
        } => variables,
        other => {
            return Err(config_error(format!(
                "data-set {} member lookup failed: {other:?}",
                source.data_set.display()
            )))
        }
    };
    if variables.len() != source.members.len() {
        return Err(config_error(format!(
            "data-set {} member count differs from engineering",
            source.data_set.display()
        )));
    }
    for (index, (actual, configured)) in variables.iter().zip(&source.members).enumerate() {
        if !configured.matches_definition(actual)? {
            return Err(config_error(format!(
                "data-set {} member {index} differs from engineering",
                source.data_set.display()
            )));
        }
    }

    let bytes = verify_exchange(
        link,
        &Request::GetVariableAccessAttributes(report_object(&source.rcb)),
        deadline,
        cancel,
        limits,
    )
    .await?;
    let layout = match mms::decode(&bytes, link.codec_limits(), &mut budget()?).map_err(error)? {
        Pdu::Response {
            service: Response::GetVariableAccessAttributes { specification, .. },
            ..
        } => member_types
            .named
            .with_type(
                link,
                specification,
                deadline,
                cancel,
                limits,
                |specification| {
                    Layout::from_type(source.kind.into(), specification)
                        .map_err(|cause| config_error(cause.to_string()))
                },
            )
            .await
            .map_err(|cause| {
                config_error(format!(
                    "RCB {} type mismatch: {cause}",
                    source.rcb.display()
                ))
            })?,
        other => {
            return Err(config_error(format!(
                "RCB {} type lookup failed: {other:?}",
                source.rcb.display()
            )))
        }
    };
    let bytes = verify_exchange(
        link,
        &Request::Read {
            specification_with_result: false,
            access: VariableAccess::Explicit(
                vec![report_object(&source.rcb)]
                    .into_iter()
                    .map(Into::into)
                    .collect(),
            ),
        },
        deadline,
        cancel,
        limits,
    )
    .await?;
    let activation =
        match mms::decode(&bytes, link.codec_limits(), &mut budget()?).map_err(error)? {
            Pdu::Response {
                service: Response::Read { results, .. },
                ..
            } if results.len() == 1 => {
                let AccessResult::Success(value) = &results[0] else {
                    return Err(config_error(format!(
                        "RCB {} read was denied",
                        source.rcb.display()
                    )));
                };
                let state = layout.read(value).map_err(|cause| {
                    config_error(format!(
                        "RCB {} value mismatch: {cause}",
                        source.rcb.display()
                    ))
                })?;
                if let Some(time_of_entry) = state.time_of_entry {
                    report_time_of_entry(time_of_entry)?;
                }
                Activation::new(
                    Arc::clone(&engineering.binding),
                    &state,
                    source.reservation.into(),
                )
                .map_err(|cause| {
                    config_error(format!(
                        "RCB {} cannot be activated: {cause}",
                        source.rcb.display()
                    ))
                })?
            }
            other => {
                return Err(config_error(format!(
                    "RCB {} read failed: {other:?}",
                    source.rcb.display()
                )))
            }
        };
    let descriptor_bytes = source
        .members
        .len()
        .checked_mul(mem::size_of::<MemberType>())
        .ok_or_else(|| config_error("report member type descriptors overflow"))?;
    *member_types.charged = member_types
        .charged
        .checked_add(descriptor_bytes)
        .filter(|bytes| *bytes <= limits.max_schema_bytes)
        .ok_or_else(|| config_error("report member type descriptors exceed schema byte quota"))?;
    let mut member_shapes = Vec::new();
    member_shapes
        .try_reserve_exact(source.members.len())
        .map_err(|cause| config_error(format!("report member type allocation failed: {cause}")))?;
    for members in source.members.chunks(member_types.window.width()) {
        member_types
            .load(link, members, limits, deadline, cancel)
            .await?;
        for member in members {
            let base = member_types
                .entries
                .get(&member.variable)
                .ok_or_else(|| error("missing actual report member type"))?;
            member_shapes.push(MemberType::new(
                Arc::clone(base),
                &member.selection,
                limits,
                member_types.charged,
            )?);
        }
    }
    for binding in &engineering.points {
        let point = &handle.catalog.points[binding.point_index];
        let root = &shapes[handle.catalog.point_roots[binding.point_index]];
        let (_, expected_value) = root
            .path(point.config.value_path.iter().map(Step::from))
            .map_err(|cause| config_error(cause.to_string()))?;
        verify_report_field(
            &binding.value,
            expected_value,
            &member_shapes,
            point.id,
            "value",
        )?;
        if let (Some(field), Some(path)) = (&binding.quality, &point.config.quality_path) {
            let (_, expected_quality) = root
                .path(path.iter().map(Step::from))
                .map_err(|cause| config_error(cause.to_string()))?;
            verify_report_field(field, expected_quality, &member_shapes, point.id, "quality")?;
        }
        if let (Some(field), Some(path)) = (&binding.time, &point.config.time_path) {
            let (_, expected_time) = root
                .path(path.iter().map(Step::from))
                .map_err(|cause| config_error(cause.to_string()))?;
            verify_report_field(
                field,
                expected_time,
                &member_shapes,
                point.id,
                "source time",
            )?;
        }
    }
    let projection = ReportProjection::compile(
        member_shapes,
        engineering,
        &handle.catalog,
        member_types.charged,
        limits,
        handle.pending_ingress.clone(),
    )?;
    Ok(ReportActivation {
        source_index: engineering.source_index,
        source_epoch: 1,
        layout,
        activation,
        projection,
    })
}

fn verify_report_field(
    field: &ReportFieldEngineering,
    expected: &Shape,
    member_shapes: &[MemberType],
    point_id: i32,
    label: &str,
) -> DriverResult<()> {
    let (_, actual) = member_shapes[field.member_index]
        .shape()?
        .path(field.path.iter().map(Step::from))
        .map_err(|cause| config_error(cause.to_string()))?;
    if actual != expected {
        return Err(config_error(format!(
            "Point {point_id} {label} type differs from data-set member {}",
            field.member_index
        )));
    }
    Ok(())
}
struct Flight {
    ticket: Ticket,
    start: usize,
    end: usize,
}

struct EarlyResponse {
    ticket: Ticket,
    raw: Bytes,
    received: DateTime<Utc>,
}

struct PollWork {
    id: u64,
    job: Job,
    cursor: usize,
    flight: Option<Flight>,
    result_bytes: OwnedSemaphorePermit,
    done: CancellationToken,
}

struct PollPreparation {
    result_bytes: OwnedSemaphorePermit,
}

impl PollPreparation {
    /// Admit retained output byte quota for an already compiled root projection.
    fn new(job: &Job, quota: &Arc<Semaphore>) -> DriverResult<Self> {
        job.context.remaining()?;
        let result_bytes = reserve_bytes(quota, job.output.admitted_bytes())?;
        Ok(Self { result_bytes })
    }
}

enum PollResponseError {
    Local(DriverError),
    Protocol(DriverError),
}

impl PollWork {
    fn new(id: u64, job: Job, prepared: PollPreparation) -> Self {
        Self {
            id,
            job,
            cursor: 0,
            flight: None,
            result_bytes: prepared.result_bytes,
            done: CancellationToken::new(),
        }
    }

    fn ready(&self) -> bool {
        self.flight.is_none() && self.cursor < self.job.plan.roots.len()
    }

    fn request<'a>(
        &self,
        catalog: &'a MmsCatalog,
        verified: &Verified,
        link: &Link,
        max_variables: usize,
    ) -> DriverResult<(Request<'a>, usize)> {
        let mut end = self.cursor;
        let mut request_bytes = 64usize;
        let mut response_bytes = 64usize;
        while end < self.job.plan.roots.len() && end - self.cursor < max_variables {
            let root = self.job.plan.roots[end].0;
            let reference = &catalog.roots[root];
            let next_request = request_bytes
                .checked_add(reference.domain.len() + reference.item.len() + 32)
                .ok_or_else(|| error("Read request estimate overflow"))?;
            let next_response = verified.shapes[root]
                .maximum_primitive_data_bytes()
                .and_then(|bytes| response_bytes.checked_add(bytes));
            if next_request > link.send_bound
                || next_response.is_none_or(|bytes| bytes > link.receive_bound)
            {
                if end == self.cursor {
                    return Err(config_error(
                        "one MMS Read root exceeds the negotiated PDU limit",
                    ));
                }
                break;
            }
            request_bytes = next_request;
            response_bytes = next_response.ok_or_else(|| error("Read response size overflow"))?;
            end += 1;
        }
        if end == self.cursor {
            return Err(error("Poll has no sendable Read roots"));
        }
        Ok((
            Request::Read {
                specification_with_result: false,
                access: VariableAccess::Explicit(
                    self.job.plan.roots[self.cursor..end]
                        .iter()
                        .map(|(root, _)| object(&catalog.roots[*root]).into())
                        .collect(),
                ),
            },
            end,
        ))
    }

    fn accept_response(
        &mut self,
        pdu: Pdu<'_>,
        received: DateTime<Utc>,
        verified: &Verified,
        catalog: &MmsCatalog,
        quota: &Arc<Semaphore>,
        generation: IngressGeneration,
    ) -> Result<(), PollResponseError> {
        let flight = self.flight.take().ok_or_else(|| {
            PollResponseError::Protocol(error("Read response has no owned flight"))
        })?;
        let chunk = &self.job.plan.roots[flight.start..flight.end];
        let output = &mut self.job.output;
        let result_bytes = &mut self.result_bytes;
        let mut project = |index: usize,
                           data: Option<&Data<'_>>|
         -> Result<(), PollResponseError> {
            let point = &catalog.points[index];
            let mapping = &verified.mappings[index];
            let maximum = mapping
                .heap_bytes(point, data)
                .map_err(PollResponseError::Local)?;
            let mut native = reserve_bytes(quota, maximum).map_err(PollResponseError::Local)?;
            let before = output.admitted_bytes();
            output.project(point.id, maximum, |expected| {
                let sample = if let Some(data) = data {
                    match mapping.sample(point, data, received, generation, Arc::clone(&expected.point_key)) {
                        Ok(sample) => {Signal::poll(&catalog.tap,point,&sample);sample},
                        Err(cause) => {
                            tracing::warn!(point_id=point.id,%cause,"MMS scalar mapping rejected; preserving previous value");
                            stale(point, generation, Arc::clone(&expected.point_key))
                        }
                    }
                } else {
                    stale(point, generation, Arc::clone(&expected.point_key))
                };
                Ok(Some(sample))
            }).map_err(PollResponseError::Local)?;
            let retained = output
                .admitted_bytes()
                .checked_sub(before)
                .filter(|retained| *retained <= maximum)
                .ok_or_else(|| {
                    PollResponseError::Local(error("poll retained layout exceeds its admission"))
                })?;
            drop(native.split(maximum - retained).ok_or_else(|| {
                PollResponseError::Local(error("poll temporary quota split failed"))
            })?);
            result_bytes.merge(native);
            Ok(())
        };

        match pdu {
            Pdu::Response {
                service: Response::Read { results, .. },
                ..
            } => {
                if results.len() != chunk.len() {
                    return Err(PollResponseError::Protocol(error(
                        "Read result count differs from request",
                    )));
                }
                for ((root, indices), result) in chunk.iter().zip(&results) {
                    match result {
                        AccessResult::Success(data) => {
                            verified.shapes[*root].validate(data).map_err(|cause| {
                                PollResponseError::Protocol(DriverError::CodecError(
                                    cause.to_string(),
                                ))
                            })?;
                            for index in indices.iter() {
                                project(*index, Some(data))?;
                            }
                        }
                        AccessResult::Failure(cause) => {
                            for index in indices.iter() {
                                tracing::warn!(
                                    point_id = catalog.points[*index].id,
                                    ?cause,
                                    "MMS per-variable access failed"
                                );
                                project(*index, None)?;
                            }
                        }
                    }
                }
                Ok(())
            }
            Pdu::ConfirmedError { error: cause, .. } => {
                tracing::warn!(?cause, "MMS Read service rejected");
                for (_, indices) in chunk {
                    for index in indices.iter() {
                        project(*index, None)?;
                    }
                }
                Ok(())
            }
            Pdu::Reject(cause) => Err(PollResponseError::Local(error(format!(
                "MMS Read rejected: {cause:?}"
            )))),
            other => Err(PollResponseError::Protocol(error(format!(
                "unexpected Read response: {other:?}"
            )))),
        }
    }

    fn finish(self) {
        self.done.cancel();
        let Job { output, reply, .. } = self.job;
        let mut result_bytes = self.result_bytes;
        let result = output.finish(Utc::now()).and_then(|outcome| {
            let retained = outcome.retained_bytes();
            let excess = result_bytes
                .num_permits()
                .checked_sub(retained)
                .ok_or_else(|| error("poll native quota is smaller than its retained result"))?;
            drop(
                result_bytes
                    .split(excess)
                    .ok_or_else(|| error("poll working quota split failed"))?,
            );
            outcome.with_byte_quota(result_bytes)
        });
        if reply.send(result).is_err() {
            tracing::debug!("MMS poll receiver ended before delivery; host owns the loss");
        }
    }

    fn fail(self, cause: DriverError) {
        self.done.cancel();
        tracing::warn!(%cause, "MMS poll failed; host owns freshness disposition");
        if self.job.reply.send(Err(cause)).is_err() {
            tracing::debug!("Failed MMS poll receiver already closed");
        }
    }
}

pub(crate) async fn watch_work(host: Cancellation, done: CancellationToken) {
    tokio::select! {
        _ = host.cancelled() => {},
        _ = done.cancelled() => {},
    }
}

async fn wait_for_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => time::sleep_until(deadline.into()).await,
        None => future::pending().await,
    }
}

fn next_ready_work(works: &[PollWork], last_dispatched: u64) -> Option<usize> {
    works
        .iter()
        .enumerate()
        .filter(|(_, work)| work.ready() && work.id > last_dispatched)
        .min_by_key(|(_, work)| work.id)
        .or_else(|| {
            works
                .iter()
                .enumerate()
                .filter(|(_, work)| work.ready())
                .min_by_key(|(_, work)| work.id)
        })
        .map(|(index, _)| index)
}

fn resolve_response(
    works: &mut Vec<PollWork>,
    ticket: Ticket,
    pdu: Pdu<'_>,
    received: DateTime<Utc>,
    verified: &Verified,
    handle: &MmsHandle,
    live: &Live,
) -> DriverResult<()> {
    let index = works
        .iter()
        .position(|work| {
            work.flight
                .as_ref()
                .is_some_and(|flight| flight.ticket == ticket)
        })
        .ok_or_else(|| error("MMS response has no active work owner"))?;
    let mut work = works.swap_remove(index);
    match work.accept_response(
        pdu,
        received,
        verified,
        &handle.catalog,
        &live.result_bytes,
        live.generation,
    ) {
        Ok(()) => {
            works.push(work);
            Ok(())
        }
        Err(PollResponseError::Local(cause)) => {
            work.fail(cause);
            Ok(())
        }
        Err(PollResponseError::Protocol(cause)) => {
            work.fail(error(format!(
                "MMS response invalidated association: {cause}"
            )));
            Err(cause)
        }
    }
}

enum OwnerEvent {
    Shutdown,
    Wake,
    Timer,
    Job(Option<Job>),
    Control(Option<ControlJob>),
    Grant(DriverResult<()>),
    CoProgress(usize, DriverResult<()>),
    Receive(DriverResult<SessionPayload>),
    Write(DriverResult<WriteStep>),
}

pub(crate) enum ParameterPrepareError {
    Local(DriverError),
    Association(DriverError),
}

pub(crate) struct ParameterWork {
    pub(crate) job: ControlJob,
    point: Arc<ParameterPoint>,
    pub(crate) grant: Option<Pin<Box<dyn Future<Output = DriverResult<()>> + Send>>>,
    pub(crate) ticket: Option<Ticket>,
    pub(crate) sent: bool,
    wire_deadline: Option<Instant>,
}

impl ParameterWork {
    pub(crate) fn validate_job(
        job: &ControlJob,
        shapes: &BTreeMap<i32, Shape>,
    ) -> DriverResult<Arc<ParameterPoint>> {
        let point = Arc::clone(&job.point)
            .downcast_arc::<ParameterPoint>()
            .map_err(|_| config_error("IEC parameter job has another point purpose"))?;
        if job.value.data_type() != point.data_type {
            return Err(config_error(
                "IEC parameter wire value type changed after admission",
            ));
        }
        let shape = shapes
            .get(&point.id)
            .ok_or_else(|| config_error("IEC parameter lacks its online type"))?;
        ScalarCodec { shape }.encode_write(&job.value)?;
        Ok(point)
    }

    pub(crate) fn new(job: ControlJob, point: Arc<ParameterPoint>) -> Self {
        let context = job.context.clone();
        let proof = json!({
            "protocol":"iec61850.mms","service":"Write",
            "domain":point.root.domain,"item":point.root.item,
            "confirmedError":"x".repeat(sdk_control::DIAGNOSTIC_BYTES),
        });
        let grant = Box::pin(async move {
            context.preflight_batch(proof).await?;
            context.before_send(ControlSendPhase::ParameterWrite).await
        });
        Self {
            job,
            point,
            grant: Some(grant),
            ticket: None,
            sent: false,
            wire_deadline: None,
        }
    }

    pub(crate) fn ready(&self) -> bool {
        self.grant.is_none() && self.ticket.is_none()
    }

    pub(crate) fn deadline(&self) -> Instant {
        self.wire_deadline.unwrap_or(self.job.context.deadline())
    }

    pub(crate) fn expired(&self) -> bool {
        Instant::now() >= self.deadline()
            || self.job.context.cancellation().is_cancelled()
            || self.job.reply.is_closed()
    }

    pub(crate) fn prepare(
        &mut self,
        link: &mut Link,
        shapes: &BTreeMap<i32, Shape>,
        read_timeout: Duration,
    ) -> Result<PendingWrite, ParameterPrepareError> {
        self.job
            .context
            .remaining()
            .map_err(ParameterPrepareError::Local)?;
        let deadline = Instant::now()
            .checked_add(read_timeout)
            .ok_or_else(|| {
                ParameterPrepareError::Local(config_error("IEC parameter read deadline overflow"))
            })?
            .min(self.job.context.deadline());
        let shape = shapes.get(&self.point.id).ok_or_else(|| {
            ParameterPrepareError::Local(config_error("IEC parameter lacks its online type"))
        })?;
        let value = ScalarCodec { shape }
            .encode_write(&self.job.value)
            .map_err(ParameterPrepareError::Local)?;
        let pending = link
            .prepare_request(
                &Request::Write {
                    access: VariableAccess::Explicit(
                        vec![object(&self.point.root)]
                            .into_iter()
                            .map(Into::into)
                            .collect(),
                    ),
                    values: vec![value],
                },
                RequestDeadlines {
                    send: deadline,
                    response: deadline,
                },
            )
            .map_err(ParameterPrepareError::Association)?;
        self.ticket = Some(pending.ticket);
        self.wire_deadline = Some(deadline);
        Ok(pending)
    }

    pub(crate) fn finish(self, result: DriverResult<ControlOutcome>) {
        let point_id = self.point.id;
        let ControlJob {
            reply,
            payload_quota,
            count_quota,
            ..
        } = self.job;
        if reply.send(result).is_err() {
            tracing::warn!(
                point_id,
                "IEC parameter result arrived after host request ended"
            );
        }
        drop(payload_quota);
        drop(count_quota);
    }

    pub(crate) fn fail(self, cause: DriverError) {
        if self.sent {
            self.finish(Ok(unconfirmed(format_args!(
                "IEC parameter request may have reached the peer: {cause}"
            ))));
        } else {
            self.finish(Err(cause));
        }
    }

    pub(crate) fn response(self, pdu: Pdu<'_>) -> DriverResult<()> {
        if !self.sent {
            self.fail(error(
                "IEC parameter response precedes its network submission",
            ));
            return Err(error(
                "IEC parameter response precedes its network submission",
            ));
        }
        let outcome = match pdu {
            Pdu::Response {
                service: Response::Write { results },
                ..
            } => match results.as_slice() {
                [WriteResult::Success] => ControlOutcome::ServiceAccepted {
                    response: Some(json!({
                        "protocol":"iec61850.mms",
                        "service":"Write",
                        "domain":self.point.root.domain,
                        "item":self.point.root.item,
                    })),
                },
                [WriteResult::Failure(cause)] => ControlOutcome::ProtocolRejected {
                    evidence: json!({
                        "protocol":"iec61850.mms",
                        "service":"Write",
                        "domain":self.point.root.domain,
                        "item":self.point.root.item,
                        "accessError":sdk_control::control_diagnostic(format!("{cause:?}")),
                    }),
                },
                _ => {
                    self.fail(error(
                        "IEC parameter WriteResponse has another result count",
                    ));
                    return Err(error(
                        "IEC parameter WriteResponse has another result count",
                    ));
                }
            },
            Pdu::ConfirmedError { error: cause, .. } => ControlOutcome::ProtocolRejected {
                evidence: json!({"protocol":"iec61850.mms","service":"Write","confirmedError":sdk_control::control_diagnostic(format!("{cause:?}"))}),
            },
            Pdu::Reject(cause) => ControlOutcome::ProtocolRejected {
                evidence: json!({"protocol":"iec61850.mms","service":"Write","reject":sdk_control::control_diagnostic(format!("{cause:?}"))}),
            },
            _ => {
                self.fail(error("IEC parameter received another MMS service outcome"));
                return Err(error("IEC parameter received another MMS service outcome"));
            }
        };
        self.finish(Ok(outcome));
        Ok(())
    }
}

/// The one live association epoch retained during report activation and streaming.
pub(crate) struct ReportOwnerEpoch<'a> {
    pub generation: IngressGeneration,
    pub cancel: &'a CancellationToken,
}

pub(crate) async fn run_reporting(
    link: &mut Link,
    writer: &mut Writer,
    verified: &mut Verified,
    handle: &MmsHandle,
    controls: &mut MpscReceiver<ControlJob>,
    epoch: ReportOwnerEpoch<'_>,
    readiness: &mut Option<Sender<DriverResult<()>>>,
) -> DriverResult<()> {
    let generation = epoch.generation;
    let cancel = epoch.cancel;
    for setup in &mut verified.reports {
        let source = handle
            .catalog
            .reports
            .get(setup.source_index)
            .filter(|source| ptr::eq(source.binding.as_ref(), setup.activation.binding()))
            .ok_or_else(|| config_error("report activation lost its engineered binding"))?;
        if let Some(entry) = source.begin_session(generation)? {
            setup.activation.resume_from(entry).map_err(error)?;
        }
    }
    let activation = report_owner::activate(
        link,
        writer,
        &mut verified.reports,
        &handle.catalog,
        &handle.channel.config,
        Duration::from_millis(handle.channel.config.limits.report_activation_timeout_ms),
        cancel,
    )
    .await;
    if activation.is_err() {
        for setup in &verified.reports {
            if setup.activation.failure() == Some(ActivationIssue::ResumeRejected) {
                handle.catalog.reports[setup.source_index].record_entry(generation, None)?;
                tracing::warn!(
                    source_index = setup.source_index,
                    "BRCB resume position unavailable, a fresh GI is required"
                );
            }
        }
    }
    let mut early = activation?;
    let mut active = Vec::<ActiveSource>::new();
    active
        .try_reserve_exact(verified.reports.len())
        .map_err(|cause| error(format!("report source owner allocation failed: {cause}")))?;
    for source_index in 0..verified.reports.len() {
        let evidence = {
            let mut gi = GiOwner {
                link,
                writer,
                setups: &verified.reports,
                catalog: &handle.catalog,
                channel: &handle.channel.config,
                early: &mut early,
                active: &mut active,
                ingress: handle.ingress.as_ref(),
                generation,
                cancel,
            };
            gi.request(source_index).await?
        };
        let retained_reports = evidence.history.len();
        let candidate_segments = evidence.candidate.len();
        let resynchronized = evidence.resynchronized;
        let source = evidence.admit_baseline(
            &verified.reports[source_index],
            &handle.catalog,
            handle.ingress.as_ref(),
            generation,
        )?;
        tracing::info!(
            source_index,
            accepted_points = verified.reports[source_index].projection.point_count(),
            retained_reports,
            candidate_segments,
            resynchronized,
            "GI baseline admitted by host"
        );
        active.push(source);
    }
    if !early.frames.is_empty() || !early.requires_resync.is_empty() {
        return Err(error("unprocessed reports remain after every source GI"));
    }
    if let Some(sender) = readiness.take() {
        sender
            .send(Ok(()))
            .map_err(|_| error("report startup readiness receiver disappeared"))?;
    }
    let context = Context {
        setups: &verified.reports,
        catalog: &handle.catalog,
        ingress: handle.ingress.as_ref(),
        generation,
        limits: &handle.channel.config.limits,
        codec_limits: link.codec_limits(),
    };
    let policy = Policy {
        channel: &handle.channel,
        parameters: &verified.parameters,
        controls: &verified.controls,
    };
    report_stream::run(
        link,
        writer,
        &mut active,
        &context,
        &policy,
        Incoming { controls },
        cancel,
    )
    .await
}

fn close_controls(controls: &mut MpscReceiver<ControlJob>) {
    controls.close();
    while let Ok(job) = controls.try_recv() {
        if job
            .reply
            .send(Err(DriverError::ServiceUnavailable))
            .is_err()
        {
            tracing::debug!("IEC parameter caller ended before queued owner cleanup");
        }
    }
}

struct OwnerRequests {
    polls: MpscReceiver<Job>,
    controls: MpscReceiver<ControlJob>,
}

async fn run_owner(
    mut link: Link,
    mut verified: Verified,
    requests: OwnerRequests,
    handle: &MmsHandle,
    live: &Live,
    mut readiness: Option<Sender<DriverResult<()>>>,
) -> OwnerExit {
    let OwnerRequests {
        polls: mut jobs,
        mut controls,
    } = requests;
    let mut writer = match link.activate() {
        Ok(writer) => writer,
        Err(cause) => {
            tracing::warn!(%cause, "MMS actor failed to take ownership of both transport halves");
            let outcome = owner_failure(&cause);
            if let Some(sender) = readiness.take() {
                let _ = sender.send(Err(cause));
            }
            live.cancel.cancel();
            jobs.close();
            close_controls(&mut controls);
            while let Ok(job) = jobs.try_recv() {
                drop(job);
            }
            drop(link);
            return outcome;
        }
    };
    if handle.channel.collection_type == CollectionType::Report {
        jobs.close();
        while let Ok(job) = jobs.try_recv() {
            drop(job);
        }
        let outcome = match run_reporting(
            &mut link,
            &mut writer,
            &mut verified,
            handle,
            &mut controls,
            ReportOwnerEpoch {
                generation: live.generation,
                cancel: &live.cancel,
            },
            &mut readiness,
        )
        .await
        {
            Ok(()) => OwnerExit::Stopped,
            Err(_) if live.cancel.is_cancelled() => OwnerExit::Stopped,
            Err(cause) => {
                // A passive observer cannot recover the missed stream from a later GI.
                handle.catalog.tap.mark_gap();
                tracing::warn!(%cause, "report stream ended; closing association");
                let outcome = owner_failure(&cause);
                if let Some(sender) = readiness.take() {
                    let _ = sender.send(Err(cause));
                }
                outcome
            }
        };
        live.cancel.cancel();
        close_controls(&mut controls);
        drop(writer);
        drop(link);
        return outcome;
    }
    let mut sending = None::<PendingWrite>;
    let mut early_response = None::<EarlyResponse>;
    let mut works = Vec::<PollWork>::new();
    let mut parameter = None::<ParameterWork>;
    let mut co = Vec::<CoWork>::new();
    let mut watchers = FuturesUnordered::new();
    let mut next_id = 0u64;
    let mut next_control_number = 1u8;
    let mut last_dispatched = 0u64;
    let mut accepting = true;
    let mut accepting_controls = true;
    let mut interleaved_events = 0usize;
    let mut interleaved_bytes = 0usize;
    let max_active = handle.channel.config.limits.max_pending_jobs;
    let mut security_failure = None;
    let mut planned_shutdown = false;
    let max_controls = handle.channel.config.limits.max_pending_controls;
    'association: loop {
        if live.cancel.is_cancelled() {
            planned_shutdown = true;
            break;
        }
        if let Err(cause) = link.check_security(&live.cancel).await {
            if live.cancel.is_cancelled() {
                planned_shutdown = matches!(cause, DriverError::ServiceUnavailable);
                break;
            }
            tracing::warn!(%cause, "MMS TLS material/time obligation failed");
            security_failure = Some(cause);
            break;
        }
        let sweep = match link.expire() {
            Ok(sweep) => sweep,
            Err(cause) => {
                tracing::warn!(%cause, "MMS request expiration failed");
                break;
            }
        };
        for retirement in sweep.retired {
            let may_have_sent = matches!(retirement, Retirement::Unconfirmed { .. });
            let ticket = match retirement {
                Retirement::NotSent { ticket, .. } | Retirement::Unconfirmed { ticket, .. } => {
                    ticket
                }
            };
            if parameter
                .as_ref()
                .is_some_and(|work| work.ticket == Some(ticket))
            {
                if let Some(mut work) = parameter.take() {
                    work.sent |= may_have_sent
                        || sending
                            .as_ref()
                            .is_some_and(|pending| pending.ticket == ticket && pending.started());
                    work.fail(DriverError::Timeout(Duration::ZERO));
                }
                tracing::warn!(?ticket, "IEC parameter ticket expired; closing association");
                break 'association;
            }
            if let Some(index) = co.iter().position(|work| work.ticket == Some(ticket)) {
                co.remove(index).lost(DriverError::Timeout(Duration::ZERO));
                tracing::warn!(?ticket, "IEC CO ticket expired; closing association");
                break 'association;
            }
            if let Some(index) = works.iter().position(|work| {
                work.flight
                    .as_ref()
                    .is_some_and(|flight| flight.ticket == ticket)
            }) {
                works
                    .swap_remove(index)
                    .fail(DriverError::Timeout(Duration::ZERO));
            }
        }
        if sweep.close_required {
            tracing::warn!("MMS retired-request grace elapsed; closing association");
            break;
        }
        if parameter.as_ref().is_some_and(ParameterWork::expired) {
            if let Some(mut work) = parameter.take() {
                let in_flight = work.ticket.is_some();
                work.sent |= sending.as_ref().is_some_and(|pending| {
                    work.ticket == Some(pending.ticket) && pending.started()
                });
                work.fail(DriverError::Timeout(Duration::ZERO));
                if in_flight {
                    tracing::warn!(
                        "IEC parameter deadline or caller cancellation closed its association"
                    );
                    break 'association;
                }
            }
        }
        let mut index = 0;
        while index < co.len() {
            if !co[index].expired() {
                index += 1;
                continue;
            }
            if co[index].late_evidence_expired() {
                let cancel_waiting = co[index].late_cancel_waiting();
                co.remove(index);
                if cancel_waiting {
                    tracing::warn!(
                        "IEC Cancel evidence window ended with an outstanding MMS ticket"
                    );
                    break 'association;
                }
                continue;
            }
            if co[index].expire() {
                index += 1;
                continue;
            }
            let outstanding = co[index].ticket.is_some();
            co.remove(index);
            if outstanding {
                tracing::warn!("IEC CO deadline closed its in-flight association");
                break 'association;
            }
        }
        let mut index = 0;
        while index < works.len() {
            let work = &works[index];
            let expired = Instant::now() >= work.job.deadline;
            let cancelled =
                work.job.context.cancellation().is_cancelled() || work.job.reply.is_closed();
            if !expired && !cancelled {
                index += 1;
                continue;
            }
            let work = works.swap_remove(index);
            let had_flight = work.flight.is_some();
            if let Some(flight) = work.flight.as_ref() {
                match link.cancel(flight.ticket) {
                    Ok(sweep) if sweep.close_required => {
                        work.fail(DriverError::ServiceUnavailable);
                        break 'association;
                    }
                    Ok(_) => {}
                    Err(cause) => {
                        tracing::warn!(%cause, "MMS request cancellation failed");
                        work.fail(DriverError::ServiceUnavailable);
                        break 'association;
                    }
                }
            }
            work.fail(if expired {
                DriverError::Timeout(Duration::ZERO)
            } else {
                DriverError::ServiceUnavailable
            });
            if had_flight
                && works.is_empty()
                && jobs.is_empty()
                && parameter.is_none()
                && co.is_empty()
                && controls.is_empty()
            {
                tracing::debug!("Last cancelled MMS poll closed its exact association");
                break 'association;
            }
        }
        if sending.is_none()
            && matches!(
                (link.outstanding_count(), link.calling_window()),
                (Ok(count), Ok(window)) if count < usize::from(window)
            )
        {
            if let Some(index) = co.iter().position(CoWork::ready) {
                match co[index].prepare(
                    &mut link,
                    Duration::from_millis(handle.channel.connection_policy.read_timeout_ms),
                ) {
                    Ok(pending) => {
                        sending = Some(pending);
                        let work = co.remove(index);
                        co.push(work);
                    }
                    Err(
                        ParameterPrepareError::Local(cause)
                        | ParameterPrepareError::Association(cause),
                    ) => {
                        co.remove(index).lost(cause);
                        link.invalidate();
                        break 'association;
                    }
                }
            }
        }
        if sending.is_none()
            && matches!(
                (link.outstanding_count(), link.calling_window()),
                (Ok(count), Ok(window)) if count < usize::from(window)
            )
        {
            if let Some(work) = parameter.as_mut().filter(|work| work.ready()) {
                match work.prepare(
                    &mut link,
                    &verified.parameters,
                    Duration::from_millis(handle.channel.connection_policy.read_timeout_ms),
                ) {
                    Ok(pending) => sending = Some(pending),
                    Err(ParameterPrepareError::Local(cause)) => {
                        if let Some(work) = parameter.take() {
                            work.fail(cause);
                        }
                    }
                    Err(ParameterPrepareError::Association(cause)) => {
                        if let Some(work) = parameter.take() {
                            work.fail(cause);
                        }
                        link.invalidate();
                        break 'association;
                    }
                }
            }
        }
        while sending.is_none()
            && matches!(
                (link.outstanding_count(), link.calling_window()),
                (Ok(count), Ok(window)) if count < usize::from(window)
            )
        {
            let Some(index) = next_ready_work(&works, last_dispatched) else {
                break;
            };
            let id = works[index].id;
            let (request, end) = match works[index].request(
                &handle.catalog,
                &verified,
                &link,
                handle.channel.config.limits.max_read_variables,
            ) {
                Ok(request) => request,
                Err(cause) => {
                    works.swap_remove(index).fail(cause);
                    continue;
                }
            };
            let deadline = works[index].job.deadline;
            let start = works[index].cursor;
            if live.cancel.is_cancelled() || works[index].job.context.cancellation().is_cancelled()
            {
                works
                    .swap_remove(index)
                    .fail(DriverError::ServiceUnavailable);
                continue;
            }
            match link.prepare_request(
                &request,
                RequestDeadlines {
                    send: deadline,
                    response: deadline,
                },
            ) {
                Ok(pending) => {
                    let ticket = pending.ticket;
                    works[index].flight = Some(Flight { ticket, start, end });
                    works[index].cursor = end;
                    last_dispatched = id;
                    sending = Some(pending);
                }
                Err(cause) => {
                    works.swap_remove(index).fail(cause);
                    link.invalidate();
                    break 'association;
                }
            }
        }
        let mut index = 0;
        while index < works.len() {
            if works[index].flight.is_none()
                && works[index].cursor == works[index].job.plan.roots.len()
            {
                works.swap_remove(index).finish();
            } else {
                index += 1;
            }
        }
        if !accepting
            && !accepting_controls
            && works.is_empty()
            && parameter.is_none()
            && co.is_empty()
            && sending.is_none()
            && matches!(link.outstanding_count(), Ok(0))
        {
            break;
        }
        let retirement = match link.next_retirement_deadline() {
            Ok(deadline) => deadline,
            Err(cause) => {
                tracing::warn!(%cause, "MMS retirement timer failed");
                break;
            }
        };
        let deadline = works
            .iter()
            .map(|work| work.job.deadline)
            .chain(parameter.as_ref().map(ParameterWork::deadline))
            .chain(co.iter().map(CoWork::deadline))
            .chain(retirement)
            .chain(link.next_security_deadline())
            .min();
        let control_cancel = parameter
            .as_ref()
            .map(|work| work.job.context.cancellation().clone());
        let event = tokio::select! {
            biased;
            _ = live.cancel.cancelled() => OwnerEvent::Shutdown,
            _ = async {
                match control_cancel {
                    Some(cancel) => cancel.cancelled().await,
                    None => future::pending().await,
                }
            } => OwnerEvent::Wake,
            Some(_) = watchers.next(), if !watchers.is_empty() => OwnerEvent::Wake,
            _ = wait_for_deadline(deadline) => OwnerEvent::Timer,
            event = async {
                tokio::select! {
                    job = jobs.recv(), if accepting && works.len() < max_active => OwnerEvent::Job(job),
                    job = controls.recv(), if accepting_controls && parameter.is_none() && co.len() < max_controls => OwnerEvent::Control(job),
                    grant = async {
                        match parameter.as_mut().and_then(|work| work.grant.as_mut()) {
                            Some(grant) => grant.await,
                            None => future::pending().await,
                        }
                    } => OwnerEvent::Grant(grant),
                    progress = next_co_progress(&mut co) => OwnerEvent::CoProgress(progress.0, progress.1),
                    received = link.receive_payload() => OwnerEvent::Receive(received),
                    progress = async {
                        match sending.as_mut() {
                            Some(pending) => writer.advance(pending).await,
                            None => future::pending::<DriverResult<WriteStep>>().await,
                        }
                    } => OwnerEvent::Write(progress),
                }
            } => event,
        };
        match event {
            OwnerEvent::Shutdown => {
                planned_shutdown = true;
                break;
            }
            OwnerEvent::Wake | OwnerEvent::Timer => continue,
            OwnerEvent::Control(job) => match job {
                Some(job)
                    if job.context.target().generation != live.generation
                        || job.context.remaining().is_err()
                        || job.reply.is_closed() =>
                {
                    if job
                        .reply
                        .send(Err(DriverError::ServiceUnavailable))
                        .is_err()
                    {
                        tracing::debug!("IEC parameter caller ended before owner admission");
                    }
                }
                Some(job) if job.point.downcast_ref::<ControlPoint>().is_some() => {
                    match prepare_co_job(&job, Arc::clone(&live.controls), next_control_number) {
                        Ok(prepared) => {
                            next_control_number = next_control_number.wrapping_add(1);
                            let mut work = CoWork::new(
                                job,
                                prepared,
                                Duration::from_millis(
                                    handle.channel.config.limits.control_evidence_grace_ms,
                                ),
                            );
                            if co.iter().any(|active| active.same_object(&work)) {
                                work.lost(DriverError::InvalidStateError(
                                    "IEC CO object already has an active association owner".into(),
                                ));
                            } else {
                                watchers.push(watch_work(work.cancellation().into(), work.done()));
                                co.push(work);
                            }
                        }
                        Err(cause) => {
                            if job.reply.send(Err(cause)).is_err() {
                                tracing::debug!("IEC CO validation caller already ended");
                            }
                        }
                    }
                }
                Some(job) => match ParameterWork::validate_job(&job, &verified.parameters) {
                    Ok(point) => parameter = Some(ParameterWork::new(job, point)),
                    Err(cause) => {
                        if job.reply.send(Err(cause)).is_err() {
                            tracing::debug!("IEC parameter validation caller already ended");
                        }
                    }
                },
                None => accepting_controls = false,
            },
            OwnerEvent::Grant(result) => {
                if let Some(work) = parameter.as_mut() {
                    work.grant = None;
                }
                if let Err(cause) = result {
                    if let Some(work) = parameter.take() {
                        work.fail(cause);
                    }
                }
            }
            OwnerEvent::CoProgress(index, result) => {
                let completed = co
                    .get_mut(index)
                    .ok_or_else(|| config_error("IEC CO progress has no owning attempt"))
                    .and_then(|work| work.progress_completed(result));
                match completed {
                    Ok(Some(outcome)) => {
                        co.remove(index).respond(Ok(outcome));
                    }
                    Ok(None) => {
                        let work = co.remove(index);
                        co.push(work);
                    }
                    Err(cause) => {
                        if index < co.len() {
                            co.remove(index).lost(cause);
                        }
                        link.invalidate();
                        break 'association;
                    }
                }
            }
            OwnerEvent::Job(job) => match job {
                Some(job)
                    if job.context.cancellation().is_cancelled()
                        || job.reply.is_closed()
                        || Instant::now() >= job.deadline =>
                {
                    drop(job);
                }
                Some(job) => {
                    let Some(id) = next_id.checked_add(1) else {
                        tracing::warn!("MMS work identifiers exhausted");
                        break;
                    };
                    next_id = id;
                    match PollPreparation::new(&job, &live.result_bytes) {
                        Ok(prepared) => {
                            let work = PollWork::new(id, job, prepared);
                            watchers.push(watch_work(
                                work.job.context.cancellation().clone(),
                                work.done.clone(),
                            ));
                            works.push(work);
                        }
                        Err(cause) => {
                            tracing::warn!(%cause, "MMS poll admission failed");
                            if job.reply.send(Err(cause)).is_err() {
                                tracing::debug!("MMS poll admission receiver already closed");
                            }
                        }
                    }
                }
                None => accepting = false,
            },
            OwnerEvent::Receive(received) => {
                let mut payload = match received {
                    Ok(received) => received,
                    Err(cause) => {
                        tracing::warn!(%cause, "MMS association receive failed");
                        break;
                    }
                };
                let received = Utc::now();
                let (raw, outcome) = match link.classify(&mut payload) {
                    Ok(pair) => pair,
                    Err(cause) => {
                        tracing::warn!(%cause,"MMS association classification failed");
                        break;
                    }
                };
                match outcome {
                    ReceiveOutcome::Matched { ticket, pdu } => {
                        interleaved_events = 0;
                        interleaved_bytes = 0;
                        if sending
                            .as_ref()
                            .is_some_and(|pending| pending.ticket == ticket)
                        {
                            if !sending.as_ref().is_some_and(PendingWrite::started) {
                                tracing::warn!(
                                    ?ticket,
                                    "MMS response arrived before any request byte was written"
                                );
                                break;
                            }
                            if early_response.is_some() {
                                tracing::warn!(
                                    ?ticket,
                                    "MMS writer received more than one early response"
                                );
                                break;
                            }
                            if let Some(work) = parameter
                                .as_mut()
                                .filter(|work| work.ticket == Some(ticket))
                            {
                                work.sent = true;
                            }
                            if let Some(work) =
                                co.iter_mut().find(|work| work.ticket == Some(ticket))
                            {
                                if let Err(cause) = work.send_started() {
                                    tracing::warn!(%cause, "IEC CO response preceded a valid sending phase");
                                    break;
                                }
                            }
                            early_response = Some(EarlyResponse {
                                ticket,
                                raw: raw.clone(),
                                received,
                            });
                        } else if parameter
                            .as_ref()
                            .is_some_and(|work| work.ticket == Some(ticket))
                        {
                            if let Some(work) = parameter.take() {
                                if let Err(cause) = work.response(pdu) {
                                    tracing::warn!(%cause, "IEC parameter response invalidated association");
                                    link.invalidate();
                                    break;
                                }
                            }
                        } else if co.iter().any(|work| work.ticket == Some(ticket)) {
                            if let Err(cause) = resolve_co_response(&mut co, ticket, &pdu) {
                                tracing::warn!(%cause, "IEC CO response invalidated association");
                                link.invalidate();
                                break;
                            }
                        } else if let Err(cause) = resolve_response(
                            &mut works, ticket, pdu, received, &verified, handle, live,
                        ) {
                            tracing::warn!(%cause, "MMS response invalidated association");
                            link.invalidate();
                            break;
                        }
                    }
                    ReceiveOutcome::Unconfirmed(frame) => {
                        if !co.is_empty() {
                            if let Some(work) = co.iter_mut().find(|work| {
                                sending.as_ref().is_some_and(|pending| {
                                    work.ticket == Some(pending.ticket) && pending.started()
                                })
                            }) {
                                if let Err(cause) = work.send_started() {
                                    tracing::warn!(%cause, "IEC CO report preceded a valid sending phase");
                                    break;
                                }
                            }
                            interleaved_events = interleaved_events.saturating_add(1);
                            interleaved_bytes = interleaved_bytes.saturating_add(raw.len());
                            if interleaved_events
                                > handle.channel.config.limits.max_interleaved_events
                                || interleaved_bytes
                                    > handle.channel.config.limits.max_interleaved_bytes
                            {
                                tracing::warn!("IEC CO unconfirmed-event budget exhausted");
                                break;
                            }
                            match control::classify(frame.into_report()) {
                                Ok(Some(report)) => {
                                    if let Err(cause) = route_co_report(&mut co, &report) {
                                        tracing::warn!(%cause, "IEC CO report invalidated association");
                                        break;
                                    }
                                }
                                Ok(None) => {
                                    tracing::warn!(
                                        "unbound RCB report arrived on IEC CO poll association"
                                    );
                                    break;
                                }
                                Err(cause) => {
                                    tracing::warn!(%cause, "IEC CO report classification failed");
                                    break;
                                }
                            }
                        } else if let Err(cause) = reject_unexpected_report(frame) {
                            tracing::warn!(%cause, "MMS association received an unbound report");
                            break;
                        }
                    }
                    ReceiveOutcome::Late { invoke_id, .. } => {
                        interleaved_events = interleaved_events.saturating_add(1);
                        interleaved_bytes = interleaved_bytes.saturating_add(raw.len());
                        if interleaved_events > handle.channel.config.limits.max_interleaved_events
                            || interleaved_bytes
                                > handle.channel.config.limits.max_interleaved_bytes
                        {
                            tracing::warn!("MMS late-response budget exhausted");
                            break;
                        }
                        tracing::warn!(invoke_id, "MMS late response ignored by owner");
                    }
                    other => {
                        tracing::warn!(?other, "Unexpected MMS owner event");
                        break;
                    }
                }
            }
            OwnerEvent::Write(progress) => match progress {
                Ok(WriteStep::More) => {
                    if let Some(pending) = &sending {
                        if pending.started() {
                            if let Some(work) = parameter
                                .as_mut()
                                .filter(|work| work.ticket == Some(pending.ticket))
                            {
                                work.sent = true;
                            }
                            if let Some(work) = co
                                .iter_mut()
                                .find(|work| work.ticket == Some(pending.ticket))
                            {
                                if let Err(cause) = work.send_started() {
                                    tracing::warn!(%cause, "IEC CO writer did not own a granted phase");
                                    link.invalidate();
                                    break;
                                }
                            }
                        }
                    }
                }
                Ok(WriteStep::Complete(ticket)) => {
                    if let Some(work) = parameter
                        .as_mut()
                        .filter(|work| work.ticket == Some(ticket))
                    {
                        work.sent = true;
                    }
                    if let Some(work) = co.iter_mut().find(|work| work.ticket == Some(ticket)) {
                        if let Err(cause) = work.sent() {
                            tracing::warn!(%cause, "IEC CO send completion differs from its stage");
                            link.invalidate();
                            break;
                        }
                    }
                    let completion = match link.written(ticket) {
                        Ok(completion) => completion,
                        Err(cause) => {
                            tracing::warn!(%cause, "MMS writer completion failed");
                            break;
                        }
                    };
                    let early = early_response.take();
                    if !(completion == WriteCompletion::AwaitingResponse && early.is_none()
                        || completion == WriteCompletion::IgnoredRetired && early.is_some())
                    {
                        tracing::warn!(?ticket, "MMS writer and response evidence disagree");
                        break;
                    }
                    sending = None;
                    if let Some(early) = early {
                        if early.ticket != ticket {
                            tracing::warn!(?ticket, "MMS early response belongs to another writer");
                            break;
                        }
                        let mut decode = match budget() {
                            Ok(decode) => decode,
                            Err(cause) => {
                                tracing::warn!(%cause, "MMS early response budget failed");
                                break;
                            }
                        };
                        let pdu = match mms::decode(&early.raw, link.codec_limits(), &mut decode) {
                            Ok(pdu) => pdu,
                            Err(cause) => {
                                tracing::warn!(%cause, "MMS early response reparse failed");
                                break;
                            }
                        };
                        if parameter
                            .as_ref()
                            .is_some_and(|work| work.ticket == Some(ticket))
                        {
                            if let Some(work) = parameter.take() {
                                if let Err(cause) = work.response(pdu) {
                                    tracing::warn!(%cause, "IEC parameter early response invalidated association");
                                    link.invalidate();
                                    break;
                                }
                            }
                        } else if co.iter().any(|work| work.ticket == Some(ticket)) {
                            if let Err(cause) = resolve_co_response(&mut co, ticket, &pdu) {
                                tracing::warn!(%cause, "IEC CO early response invalidated association");
                                link.invalidate();
                                break;
                            }
                        } else if let Err(cause) = resolve_response(
                            &mut works,
                            ticket,
                            pdu,
                            early.received,
                            &verified,
                            handle,
                            live,
                        ) {
                            tracing::warn!(%cause, "MMS early response invalidated association");
                            link.invalidate();
                            break;
                        }
                    }
                }
                Err(cause) => {
                    if let Some(pending) = &sending {
                        if let Some(work) = parameter
                            .as_mut()
                            .filter(|work| work.ticket == Some(pending.ticket))
                        {
                            work.sent |= pending.started();
                        }
                        if pending.started() {
                            if let Some(work) = co
                                .iter_mut()
                                .find(|work| work.ticket == Some(pending.ticket))
                            {
                                if let Err(error) = work.send_started() {
                                    tracing::warn!(%error, "IEC CO partial write phase changed");
                                }
                            }
                        }
                    }
                    tracing::warn!(%cause, "MMS writer failed; closing exact association");
                    link.invalidate();
                    break;
                }
            },
        }
    }
    let stopped = live.cancel.is_cancelled();
    let close_deadline = planned_shutdown.then(|| {
        let write_budget = Duration::from_millis(handle.channel.connection_policy.write_timeout_ms);
        Instant::now() + write_budget.min(SupervisorParams::default().shutdown_timeout)
    });
    live.cancel.cancel();
    jobs.close();
    close_controls(&mut controls);
    while let Ok(job) = jobs.try_recv() {
        drop(job);
    }
    if let Some(work) = parameter.take() {
        work.fail(DriverError::ServiceUnavailable);
    }
    for mut work in co.drain(..) {
        work.lost(DriverError::ServiceUnavailable);
    }
    drop(works);
    drop(watchers);
    let unfinished_write = sending.is_some();
    drop(sending);
    drop(early_response);
    if let Some(deadline) = close_deadline {
        if let Err(cause) = link.close_tls(writer, unfinished_write, deadline).await {
            return OwnerExit::TlsShutdownFailed(Arc::from(format!(
                "MMS TLS close_notify failed: {cause}"
            )));
        }
    } else {
        drop(writer);
        drop(link);
    }
    if let Some(cause) = security_failure {
        owner_failure(&cause)
    } else if stopped {
        OwnerExit::Stopped
    } else {
        OwnerExit::Reconnect
    }
}
fn reserve_bytes(quota: &Arc<Semaphore>, bytes: usize) -> DriverResult<OwnedSemaphorePermit> {
    let permits = u32::try_from(bytes).map_err(|_| error("sample byte charge overflow"))?;
    Arc::clone(quota)
        .try_acquire_many_owned(permits)
        .map_err(|_| error("poll output byte quota exceeded"))
}

#[cfg(test)]
mod shape_tests {
    use super::{Limits, TypeSpecification, VerifiedShapes};
    use ng_gateway_sdk::error::DriverResult;
    use ng_proto_iec61850::mms::codec::TypeComponent;
    use std::{borrow::Cow, sync::Arc};

    fn pair(first: &'static str, second: &'static str, width: u8) -> TypeSpecification<'static> {
        TypeSpecification::Structure {
            packed: false,
            components: [first, second]
                .into_iter()
                .map(|name| TypeComponent {
                    name: Some(Cow::Borrowed(name)),
                    specification: TypeSpecification::Integer(width),
                })
                .collect(),
        }
    }

    #[test]
    fn equal_shapes_share_only_within_the_verified_attempt() -> DriverResult<()> {
        let limits = Limits::default();
        let mut charged = 0;
        let mut pool = VerifiedShapes::default();
        let first = pool.intern(&pair("a", "b", 32), &limits, &mut charged)?;
        let after = charged;
        let same = pool.intern(&pair("a", "b", 32), &limits, &mut charged)?;
        assert!(Arc::ptr_eq(&first, &same));
        assert_eq!(charged, after);
        let short = Limits {
            max_schema_bytes: after,
            ..Limits::default()
        };
        assert!(pool
            .intern(&pair("a", "b", 32), &short, &mut charged)
            .is_err());
        assert_eq!(charged, after);
        for spec in [pair("b", "a", 32), pair("a", "c", 32), pair("a", "b", 16)] {
            assert!(!Arc::ptr_eq(
                &first,
                &pool.intern(&spec, &limits, &mut charged)?
            ));
        }
        let held = charged;
        assert!(pool
            .intern(&pair("a", "a", 32), &limits, &mut charged)
            .is_err());
        assert_eq!(held, charged);
        drop(pool);
        assert_eq!(Arc::strong_count(&first), 2);
        let next = VerifiedShapes::default().intern(&pair("a", "b", 32), &limits, &mut 0)?;
        assert!(!Arc::ptr_eq(&same, &next));
        Ok(())
    }
}
