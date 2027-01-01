//! Immutable engineering catalog plus bounded poll admission for one live owner.
use crate::{
    co_owner::CoIntent,
    config::{config_error, PathStep, ReportKind, ReportMember, ReportPoint, RootReference},
    model::{ControlPoint, Device, MmsChannel, ParameterPoint, Point},
    observation::Signal,
    session::VerifiedControl,
};
use arc_swap::ArcSwapOption;
use mpsc::Sender as MpscSender;
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    control::binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId},
    generation::CapabilityVersion,
    value::{text::BoundedText, NGValue},
};
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease},
    collection::{
        compiled::{CompiledProtocolPlan, PlanLayout},
        output::CollectionOutput,
        plan::CollectionPlan,
        CollectionContext, CollectionOutcome,
    },
    control::{
        control_diagnostic, ControlBindingRequest, ControlContext, ControlOutcome, DIAGNOSTIC_BYTES,
    },
    error::{DriverError, DriverResult},
    ingress::{IngressGeneration, SampleIngress},
    southward::{
        commissioning::{observation::Tap, ObservationScope, Session as ObservationSession},
        concurrency::CollectorConcurrencyProfile,
        model::SouthwardInitContext,
        supervised::SouthwardHandle,
        types::{AccessMode, CollectionType, Status},
        CollectItem, RuntimeAction, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
};
use oneshot::Sender;

use ng_proto_iec61850::mms::report::{binding::Binding, Limits as ReportLimits};
use std::{
    alloc::Layout,
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Arguments,
    mem, ptr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore},
    time,
};
use tokio_util::sync::CancellationToken;

/// Complete immutable point, root, control and RCB engineering for one MMS association.
pub(crate) struct MmsCatalog {
    pub tap: Arc<Tap<Signal>>,
    /// Original host budget for temporary native model verification batches.
    pub model_budget: ByteBudget,
    pub points: Vec<Arc<Point>>,
    pub parameters: BTreeMap<i32, Arc<ParameterPoint>>,
    pub controls: BTreeMap<i32, Arc<ControlPoint>>,
    pub roots: Vec<RootReference>,
    pub point_roots: Vec<usize>,
    pub devices: HashMap<i32, Arc<Device>>,
    pub reports: Vec<ReportEngineering>,
    by_id: HashMap<i32, usize>,
    pub metadata_bytes: usize,
}

pub(crate) struct ReportEngineering {
    pub source_index: usize,
    pub binding: Arc<Binding>,
    pub points: Vec<ReportPointEngineering>,
    // Charged as part of the source descriptor. A replacement catalog starts empty.
    checkpoint: Mutex<Option<ReportCheckpoint>>,
}

struct ReportCheckpoint {
    owner: IngressGeneration,
    entry: Option<[u8; 8]>,
}

impl ReportEngineering {
    /// Hand the same RCB's admitted position to a subsequent association only.
    pub(crate) fn begin_session(&self, owner: IngressGeneration) -> DriverResult<Option<[u8; 8]>> {
        if !self.binding.buffered() {
            return Ok(None);
        }
        let mut saved = self
            .checkpoint
            .lock()
            .map_err(|_| DriverError::ServiceUnavailable)?;
        let entry = match saved.as_ref() {
            None => None,
            Some(last) if last.owner.config_epoch < owner.config_epoch => None,
            Some(last)
                if last.owner.config_epoch == owner.config_epoch
                    && last.owner.session_epoch < owner.session_epoch =>
            {
                last.entry
            }
            Some(_) => {
                return Err(DriverError::InvalidStateError(
                    "obsolete BRCB association".into(),
                ))
            }
        };
        *saved = Some(ReportCheckpoint { owner, entry });
        Ok(entry)
    }

    /// Late receipts and rejection from a retired owner cannot change the next resume point.
    pub(crate) fn record_entry(
        &self,
        owner: IngressGeneration,
        entry: Option<[u8; 8]>,
    ) -> DriverResult<()> {
        if !self.binding.buffered() || entry == Some([0; 8]) {
            return Err(config_error("invalid buffered report checkpoint"));
        }
        let mut saved = self
            .checkpoint
            .lock()
            .map_err(|_| DriverError::ServiceUnavailable)?;
        if saved.as_ref().is_some_and(|last| last.owner != owner) {
            return Err(DriverError::InvalidStateError(
                "retired BRCB receipt".into(),
            ));
        }
        *saved = Some(ReportCheckpoint { owner, entry });
        Ok(())
    }
}

pub(crate) struct ReportPointEngineering {
    pub point_index: usize,
    pub value: ReportFieldEngineering,
    pub quality: Option<ReportFieldEngineering>,
    pub time: Option<ReportFieldEngineering>,
}

pub(crate) struct ReportFieldEngineering {
    pub member_index: usize,
    pub path: Vec<PathStep>,
}

impl ReportFieldEngineering {
    fn new(
        point: &Point,
        member: &ReportMember,
        member_index: usize,
        field_path: &[PathStep],
    ) -> DriverResult<Self> {
        if point.root.domain.as_ref() != member.variable.domain {
            return Err(config_error(format!(
                "Point {} field and data-set member {member} belong to different domains",
                point.id
            )));
        }
        let expected = point
            .root
            .item
            .split('$')
            .map(|name| PathStep::Component(name.into()))
            .chain(field_path.iter().cloned())
            .collect::<Vec<_>>();
        let selected = member
            .variable
            .item
            .split('$')
            .map(|name| PathStep::Component(name.into()))
            .chain(member.selection.iter().cloned())
            .collect::<Vec<_>>();
        if !expected.starts_with(&selected) {
            return Err(config_error(format!(
                "data-set member {member} does not contain Point {} field",
                point.id
            )));
        }
        let path = expected[selected.len()..].to_vec();
        Ok(Self { member_index, path })
    }

    /// The parent ReportPointEngineering already includes all inline field slots.
    fn path_bytes(&self) -> DriverResult<usize> {
        let base = self
            .path
            .capacity()
            .checked_mul(mem::size_of::<PathStep>())
            .ok_or_else(|| config_error("report field projection byte charge overflow"))?;
        self.path
            .iter()
            .try_fold(base, |bytes, step| {
                bytes.checked_add(match step {
                    PathStep::Component(name) => name.capacity(),
                    PathStep::Index(_) => 0,
                })
            })
            .ok_or_else(|| config_error("report field projection byte charge overflow"))
    }
}

impl MmsCatalog {
    pub fn new(ctx: &SouthwardInitContext, channel: &MmsChannel) -> DriverResult<Self> {
        if ctx.devices.len() > channel.config.limits.max_devices {
            return Err(config_error("Device catalog exceeds maxDevices"));
        }
        let mut metadata_bytes = 0usize;
        let mut charge = |bytes: usize| -> DriverResult<()> {
            metadata_bytes = metadata_bytes
                .checked_add(bytes)
                .ok_or_else(|| config_error("Engineering byte quota overflow"))?;
            if metadata_bytes > channel.config.limits.max_schema_bytes {
                return Err(config_error(
                    "Engineering catalog exceeds schema byte quota",
                ));
            }
            Ok(())
        };
        let mut devices = HashMap::new();
        let mut domains = HashSet::new();
        for device in &ctx.devices {
            let device = Arc::clone(device)
                .downcast_arc::<Device>()
                .map_err(|_| config_error("Mismatched IEC device runtime model"))?;
            if device.channel_id != channel.id || device.id <= 0 || devices.contains_key(&device.id)
            {
                return Err(config_error("IEC device identity/ownership is invalid"));
            }
            if !domains.insert(Arc::clone(&device.logical_device)) {
                return Err(config_error(format!(
                    "MMS domain {} is bound by more than one Device in this channel",
                    device.logical_device
                )));
            }
            charge(
                mem::size_of::<Device>()
                    + device.name.len()
                    + device.kind.len()
                    + device.logical_device.len()
                    + 128,
            )?;
            devices.insert(device.id, device);
        }
        let mut points = Vec::new();
        let mut parameters = BTreeMap::new();
        let mut controls = BTreeMap::new();
        let mut roots = Vec::new();
        let mut point_roots = Vec::new();
        let mut by_id = HashMap::new();
        let mut root_indices = HashMap::new();
        let mut identities = HashSet::new();
        let mut parameter_roots = HashSet::new();
        let mut control_roots = HashSet::new();
        for (device_id, configured) in &ctx.points_by_device {
            let device = devices
                .get(device_id)
                .ok_or_else(|| config_error("Point catalog contains unregistered device"))?;
            let mut keys = HashSet::new();
            for point in configured {
                if point.id() <= 0
                    || point.device_id() != *device_id
                    || !identities.insert(point.id())
                    || !keys.insert(Arc::<str>::from(point.key()))
                {
                    return Err(config_error("IEC point identity/key/ownership is invalid"));
                }
                if identities.len() > channel.config.limits.max_points {
                    return Err(config_error("Point catalog exceeds maxPoints"));
                }
                let writer = if !matches!(point.access_mode(), AccessMode::Write) {
                    let point = Arc::clone(point)
                        .downcast_arc::<Point>()
                        .map_err(|_| config_error("Mismatched IEC read point runtime model"))?;
                    if point.root.domain != device.logical_device {
                        return Err(config_error(format!(
                            "Point {} domain {} does not match Device {} logicalDevice {}",
                            point.id, point.root.domain, device.id, device.logical_device
                        )));
                    }
                    if device.status != Status::Enabled {
                        continue;
                    }
                    let path_bytes = [
                        Some(&point.config.value_path),
                        point.config.quality_path.as_ref(),
                        point.config.time_path.as_ref(),
                    ]
                    .into_iter()
                    .flatten()
                    .flat_map(|path| path.iter())
                    .map(|step| {
                        mem::size_of::<PathStep>()
                            + mem::size_of::<usize>()
                            + match step {
                                PathStep::Component(name) => name.len(),
                                PathStep::Index(_) => 0,
                            }
                    })
                    .sum::<usize>();
                    charge(
                        mem::size_of::<Point>()
                            + point.name.len()
                            + point.key.len()
                            + point.unit.as_deref().map_or(0, str::len)
                            + point.source_id.len()
                            + point.config.object_reference.len()
                            + point.config.functional_constraint.len()
                            + point.root.domain.len()
                            + point.root.item.len()
                            + path_bytes
                            + 256,
                    )?;
                    let root = match root_indices.get(&point.root) {
                        Some(index) => *index,
                        None => {
                            if roots.len() + parameter_roots.len() + control_roots.len()
                                >= channel.config.limits.max_roots
                            {
                                return Err(config_error("Root catalog exceeds maxRoots"));
                            }
                            let index = roots.len();
                            roots.push(point.root.clone());
                            root_indices.insert(point.root.clone(), index);
                            index
                        }
                    };
                    point_roots.push(root);
                    by_id.insert(point.id, points.len());
                    let writer = point.writer.as_ref().map(Arc::clone);
                    points.push(point);
                    let Some(writer) = writer else {
                        continue;
                    };
                    Some(writer)
                } else {
                    Arc::clone(point).downcast_arc::<ParameterPoint>().ok()
                };
                if let Some(point) = writer {
                    if point.root.domain != device.logical_device {
                        return Err(config_error(format!(
                            "Parameter {} domain {} does not match Device {} logicalDevice {}",
                            point.id, point.root.domain, device.id, device.logical_device
                        )));
                    }
                    if device.status != Status::Enabled {
                        continue;
                    }
                    if roots.len() + parameter_roots.len() + control_roots.len()
                        >= channel.config.limits.max_roots
                    {
                        return Err(config_error(
                            "Parameter catalog exceeds point or root quota",
                        ));
                    }
                    if !parameter_roots.insert(point.root.clone()) {
                        return Err(config_error(
                            "One MMS parameter FCDA is assigned more than once",
                        ));
                    }
                    charge(
                        mem::size_of::<ParameterPoint>()
                            + point.name.len()
                            + point.key.len()
                            + point.unit.as_deref().map_or(0, str::len)
                            + point.config.object_reference.len()
                            + point.config.functional_constraint.len()
                            + point.root.domain.len()
                            + point.root.item.len()
                            + 256,
                    )?;
                    parameters.insert(point.id, point);
                } else {
                    let point = Arc::clone(point)
                        .downcast_arc::<ControlPoint>()
                        .map_err(|_| config_error("Mismatched IEC writable point runtime model"))?;
                    if point.config.validate()? != point.object
                        || point.object.domain() != device.logical_device.as_ref()
                        || !point.transform.is_identity_numeric()
                        || point.transform.resolve_logical_datatype(point.data_type)
                            != point.data_type
                    {
                        return Err(config_error(
                            "IEC control object differs from its immutable engineering",
                        ));
                    }
                    if device.status != Status::Enabled {
                        continue;
                    }
                    if roots.len() + parameter_roots.len() + control_roots.len()
                        >= channel.config.limits.max_roots
                    {
                        return Err(config_error("Control catalog exceeds point or root quota"));
                    }
                    let object_key = format!("{}/{}", point.object.domain(), point.object.item());
                    if !control_roots.insert(object_key) {
                        return Err(config_error(
                            "One IEC control object is assigned more than once",
                        ));
                    }
                    charge(
                        mem::size_of::<ControlPoint>()
                            + point.name.len()
                            + point.key.len()
                            + point.unit.as_deref().map_or(0, str::len)
                            + point.config.object_reference.len()
                            + point.config.origin_identifier_hex.len()
                            + point.object.domain().len()
                            + point.object.item().len()
                            + 256,
                    )?;
                    controls.insert(point.id, point);
                }
            }
        }
        let mut reports = Vec::new();
        if !channel.config.report_sources.is_empty() {
            let sources = channel.config.report_sources.len();
            charge(
                Layout::array::<ReportEngineering>(sources)
                    .map_err(|_| config_error("report source descriptor charge overflow"))?
                    .size(),
            )?;
            reports
                .try_reserve_exact(sources)
                .map_err(|_| DriverError::DataAdmission)?;
            if reports.capacity() != sources {
                return Err(DriverError::DataAdmission);
            }
            let mut mapped = HashSet::new();
            charge(
                points
                    .len()
                    .checked_mul(mem::size_of::<usize>() + 24)
                    .ok_or_else(|| config_error("report point-source byte charge overflow"))?,
            )?;
            for (source_index, source) in channel.config.report_sources.iter().enumerate() {
                if !devices.values().any(|device| {
                    device.status == Status::Enabled
                        && device.logical_device.as_ref() == source.rcb.domain
                }) {
                    return Err(config_error("RCB domain has no enabled gateway Device"));
                }
                for value in [
                    &source.rcb.domain,
                    &source.rcb.item,
                    &source.report_id,
                    &source.data_set.domain,
                    &source.data_set.item,
                ] {
                    charge(value.len())?;
                }
                charge(
                    source
                        .members
                        .capacity()
                        .checked_mul(mem::size_of::<ReportMember>())
                        .ok_or_else(|| config_error("report member descriptor charge overflow"))?,
                )?;
                charge(
                    source
                        .points
                        .capacity()
                        .checked_mul(mem::size_of::<ReportPoint>())
                        .ok_or_else(|| config_error("report point descriptor charge overflow"))?,
                )?;
                let mut names = Vec::new();
                let mut point_bindings = Vec::new();
                names
                    .try_reserve_exact(source.members.len())
                    .map_err(|cause| {
                        config_error(format!("report member allocation failed: {cause}"))
                    })?;
                point_bindings
                    .try_reserve_exact(source.points.len())
                    .map_err(|cause| {
                        config_error(format!("report mapping allocation failed: {cause}"))
                    })?;
                for member in &source.members {
                    for value in [&member.variable.domain, &member.variable.item] {
                        charge(value.len())?;
                    }
                    charge(
                        member
                            .selection
                            .capacity()
                            .checked_mul(mem::size_of::<PathStep>())
                            .ok_or_else(|| {
                                config_error("report selector allocation charge overflow")
                            })?,
                    )?;
                    for step in &member.selection {
                        if let PathStep::Component(name) = step {
                            charge(name.capacity())?;
                        }
                    }
                    names.push(member.to_string());
                }
                for configured in &source.points {
                    let point_index = *by_id.get(&configured.point_id).ok_or_else(|| {
                        config_error(format!(
                            "report Point {} is not an enabled channel point",
                            configured.point_id
                        ))
                    })?;
                    if !mapped.insert(point_index) {
                        return Err(config_error("one IEC point is bound by multiple RCBs"));
                    }
                    let point = &points[point_index];
                    let value = ReportFieldEngineering::new(
                        point,
                        &source.members[configured.value_member],
                        configured.value_member,
                        &point.config.value_path,
                    )?;
                    let quality = match (&point.config.quality_path, configured.quality_member) {
                        (Some(path), Some(member_index)) => Some(ReportFieldEngineering::new(
                            point,
                            &source.members[member_index],
                            member_index,
                            path,
                        )?),
                        (None, None) => None,
                        _ => {
                            return Err(config_error(format!(
                                "Point {} quality member differs from its configured quality path",
                                point.id
                            )))
                        }
                    };
                    let time = match (&point.config.time_path, configured.time_member) {
                        (Some(path), Some(member_index)) => Some(ReportFieldEngineering::new(
                            point,
                            &source.members[member_index],
                            member_index,
                            path,
                        )?),
                        (None, None) => None,
                        _ => {
                            return Err(config_error(format!(
                                "Point {} time member differs from its configured time path",
                                point.id
                            )))
                        }
                    };
                    charge(value.path_bytes()?)?;
                    if let Some(field) = &quality {
                        charge(field.path_bytes()?)?;
                    }
                    if let Some(field) = &time {
                        charge(field.path_bytes()?)?;
                    }
                    charge(mem::size_of::<ReportPointEngineering>())?;
                    point_bindings.push(ReportPointEngineering {
                        point_index,
                        value,
                        quality,
                        time,
                    });
                }
                let binding = Arc::new(
                    Binding::new(
                        source.report_id.clone(),
                        source.data_set.display(),
                        u128::from(source.conf_rev),
                        names,
                        source.kind == ReportKind::Buffered,
                        ReportLimits {
                            max_members: channel.config.limits.max_dataset_members,
                            max_binding_bytes: channel.config.limits.max_schema_bytes,
                        },
                    )
                    .map_err(|cause| config_error(format!("RCB binding is invalid: {cause}")))?,
                );
                charge(binding.retained_bytes())?;
                reports.push(ReportEngineering {
                    source_index,
                    binding,
                    points: point_bindings,
                    checkpoint: Mutex::new(None),
                });
            }
            if channel.collection_type == CollectionType::Report
                && (points.is_empty() || mapped.len() != points.len())
            {
                return Err(config_error(
                    "every enabled report point must match exactly one data-set member",
                ));
            }
        }
        Ok(Self {
            tap: Arc::new(Tap::default()),
            model_budget: ctx.model_budget.clone(),
            points,
            parameters,
            controls,
            roots,
            point_roots,
            devices,
            reports,
            by_id,
            metadata_bytes,
        })
    }
    fn poll_bindings(
        &self,
        items: &[CollectItem],
        count: usize,
    ) -> DriverResult<Vec<(usize, usize)>> {
        let mut result = Vec::with_capacity(count);
        for (device, points) in items {
            let actual = self
                .devices
                .get(&device.id())
                .ok_or_else(|| config_error("Collect device is not registered"))?;
            if device.channel_id() != actual.channel_id || actual.status != Status::Enabled {
                return Err(config_error(
                    "Collect device is disabled or belongs to another channel",
                ));
            }
            for point in points.iter() {
                let index = *self
                    .by_id
                    .get(&point.id())
                    .ok_or_else(|| config_error("Collect point is not registered"))?;
                let registered = &self.points[index];
                let supplied = point
                    .downcast_ref::<Point>()
                    .ok_or_else(|| config_error("Collect point has another runtime type"))?;
                if supplied.device_id != device.id()
                    || supplied.key != registered.key
                    || supplied.source_id != registered.source_id
                    || supplied.data_type != registered.data_type
                {
                    return Err(config_error(
                        "Collect point does not match immutable engineering",
                    ));
                }
                result.push((self.point_roots[index], index));
            }
        }
        result.sort_unstable();
        if result.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(config_error("Duplicate point in one poll attempt"));
        }
        Ok(result)
    }
}
/// Precompiled immutable MMS polling plan holding pre-grouped root projections.
#[derive(Debug)]
pub(crate) struct CompiledMmsPlan {
    cache_key: CollectionPlanCacheKey,
    devices: Box<[(i32, Arc<str>)]>,
    pub(crate) roots: Box<[(usize, Box<[usize]>)]>,
    point_count: u32,
    lease: ByteLease,
}

impl CompiledProtocolPlan for CompiledMmsPlan {
    fn cache_key(&self) -> CollectionPlanCacheKey {
        self.cache_key
    }

    fn retained_bytes(&self) -> usize {
        self.lease.bytes()
    }
}

pub(crate) struct Job {
    /// Actual SDK projection storage stays in the queued/running owner.
    pub output: CollectionOutput,
    pub plan: Arc<CompiledMmsPlan>,
    pub context: CollectionContext,
    pub deadline: Instant,
    pub reply: Sender<DriverResult<CollectionOutcome>>,
}
pub(crate) struct ControlJob {
    pub point: Arc<dyn RuntimePoint>,
    pub value: NGValue,
    pub context: ControlContext,
    pub reply: Sender<DriverResult<ControlOutcome>>,
    pub payload_quota: OwnedSemaphorePermit,
    pub count_quota: OwnedSemaphorePermit,
}

/// Keep the unknown outcome even when the association's diagnostic is much
/// larger than the command's admitted terminal event.
pub(crate) fn unconfirmed(message: Arguments<'_>) -> ControlOutcome {
    let prefix = BoundedText::<{ 4 * DIAGNOSTIC_BYTES }>::prefix(message, DIAGNOSTIC_BYTES);
    let reason = match prefix
        .as_ref()
        .ok()
        .and_then(|text| <&str>::try_from(text).ok())
    {
        Some(text) => control_diagnostic(text.to_owned()),
        None => "IEC control response unavailable".into(),
    };
    ControlOutcome::SentWithoutConfirmation { reason }
}

pub(crate) struct Live {
    pub generation: IngressGeneration,
    pub calling_window: u16,
    pub send_bound: usize,
    pub receive_bound: usize,
    pub tx: MpscSender<Job>,
    pub control_tx: MpscSender<ControlJob>,
    pub controls: Arc<BTreeMap<i32, VerifiedControl>>,
    pub control_bytes: Arc<Semaphore>,
    pub control_count: Arc<Semaphore>,
    pub cancel: CancellationToken,
    pub quota: Arc<Semaphore>,
    pub result_bytes: Arc<Semaphore>,
}
/// SDK data-plane handle. It never owns or clones the TCP stream.
pub struct MmsHandle {
    pub(crate) channel: Arc<MmsChannel>,
    pub(crate) catalog: Arc<MmsCatalog>,
    pub(crate) ingress: Arc<dyn SampleIngress>,
    /// Actual gateway-wide report projection admission domain.
    pub(crate) pending_ingress: ByteBudget,
    pub(crate) live: ArcSwapOption<Live>,
}
impl MmsHandle {
    pub(crate) fn new(
        channel: Arc<MmsChannel>,
        catalog: Arc<MmsCatalog>,
        ingress: Arc<dyn SampleIngress>,
        pending_ingress: ByteBudget,
    ) -> Self {
        Self {
            channel,
            catalog,
            ingress,
            pending_ingress,
            live: ArcSwapOption::empty(),
        }
    }

    fn parameter_binding(
        &self,
        authority_id: PhysicalAuthorityId,
        device: &dyn RuntimeDevice,
        point: &dyn RuntimePoint,
        value: &NGValue,
    ) -> DriverResult<ControlBinding> {
        let device = device
            .downcast_ref::<Device>()
            .ok_or_else(|| config_error("IEC parameter device has another runtime type"))?;
        let point = if let Some(reader) = point.downcast_ref::<Point>() {
            if self
                .catalog
                .by_id
                .get(&reader.id)
                .and_then(|index| self.catalog.points.get(*index))
                .is_none_or(|known| !ptr::eq(known.as_ref(), reader))
            {
                return Err(config_error("foreign IEC read/write point"));
            }
            reader
                .writer
                .as_deref()
                .ok_or_else(|| config_error("IEC point has no parameter target"))?
        } else {
            point
                .downcast_ref::<ParameterPoint>()
                .ok_or_else(|| config_error("IEC parameter point has another runtime type"))?
        };
        let registered_device =
            self.catalog.devices.get(&device.id).ok_or_else(|| {
                config_error("IEC parameter device is not in the channel catalog")
            })?;
        let registered_point = self
            .catalog
            .parameters
            .get(&point.id)
            .ok_or_else(|| config_error("IEC parameter point is not enabled"))?;
        if !ptr::eq(registered_device.as_ref(), device)
            || !ptr::eq(registered_point.as_ref(), point)
            || device.channel_id != self.channel.id
            || point.device_id != device.id
            || point.root.domain != device.logical_device
            || value.data_type() != point.data_type
        {
            return Err(config_error(
                "IEC parameter intent differs from its immutable channel engineering",
            ));
        }
        Ok(ControlBinding {
            authority_id,
            footprints: vec![ControlFootprint::Object {
                space: "iec61850.mms.parameter".into(),
                key: format!("{}/{}", point.root.domain, point.root.item),
            }],
            requires_termination: false,
            requires_release: false,
        })
    }

    fn control_binding(
        &self,
        authority_id: PhysicalAuthorityId,
        device: &dyn RuntimeDevice,
        point: &dyn RuntimePoint,
        value: &NGValue,
    ) -> DriverResult<ControlBinding> {
        let device = device
            .downcast_ref::<Device>()
            .ok_or_else(|| config_error("IEC control device has another runtime type"))?;
        let point = point
            .downcast_ref::<ControlPoint>()
            .ok_or_else(|| config_error("IEC control point has another runtime type"))?;
        let registered_device = self
            .catalog
            .devices
            .get(&device.id)
            .ok_or_else(|| config_error("IEC control device is not in the channel catalog"))?;
        let registered_point = self
            .catalog
            .controls
            .get(&point.id)
            .ok_or_else(|| config_error("IEC control point is not enabled"))?;
        if !ptr::eq(registered_device.as_ref(), device)
            || !ptr::eq(registered_point.as_ref(), point)
            || device.channel_id != self.channel.id
            || point.device_id != device.id
            || point.object.domain() != device.logical_device.as_ref()
            || value.data_type() != point.data_type
        {
            return Err(config_error(
                "IEC control intent differs from its immutable channel engineering",
            ));
        }
        let live = self.live.load();
        let live = live.as_ref().ok_or(DriverError::ServiceUnavailable)?;
        let verified = live
            .controls
            .get(&point.id)
            .ok_or_else(|| config_error("IEC control object lacks its verified online layout"))?;
        Ok(CoIntent::new(point, verified, value)?.binding(authority_id))
    }
}
#[async_trait::async_trait]
impl SouthwardHandle for MmsHandle {
    fn prepare_observation(
        &self,
        scope: ObservationScope,
    ) -> DriverResult<Arc<dyn ObservationSession>> {
        let live = self.live.load();
        if scope.channel_id != self.channel.id
            || live.as_ref().is_none_or(|live| {
                live.cancel.is_cancelled()
                    || Some(live.generation) != self.ingress.generation().ok()
            })
            || scope.device.as_deref().is_some_and(|domain| {
                !self
                    .catalog
                    .devices
                    .values()
                    .any(|device| device.logical_device.as_ref() == domain)
            })
        {
            return Err(config_error("inactive MMS observation scope"));
        }
        self.catalog.tap.prepare(scope)
    }
    fn resolve_control_binding(
        &self,
        authority_id: PhysicalAuthorityId,
        request: ControlBindingRequest<'_>,
    ) -> DriverResult<ControlBinding> {
        match request {
            ControlBindingRequest::Method { .. } => Err(DriverError::CapabilityNotSupported {
                capability_id: "control.method".into(),
            }),
            ControlBindingRequest::Point {
                device,
                point,
                value,
            } if point.downcast_ref::<ParameterPoint>().is_some()
                || point
                    .downcast_ref::<Point>()
                    .is_some_and(|p| p.writer.is_some()) =>
            {
                self.parameter_binding(authority_id, device, point, value)
            }
            ControlBindingRequest::Point {
                device,
                point,
                value,
            } if point.downcast_ref::<ControlPoint>().is_some() => {
                self.control_binding(authority_id, device, point, value)
            }
            ControlBindingRequest::Point { .. } => {
                Err(config_error("IEC writable point has another runtime type"))
            }
            ControlBindingRequest::Action { .. } => {
                Err(config_error("IEC 61850 actions are not implemented"))
            }
        }
    }
    fn collector_concurrency_profile(&self) -> CollectorConcurrencyProfile {
        self.live
            .load()
            .as_ref()
            .map(|live| {
                CollectorConcurrencyProfile::concurrent(
                    usize::from(live.calling_window)
                        .min(self.channel.config.limits.max_pending_jobs),
                )
            })
            .unwrap_or_else(CollectorConcurrencyProfile::serial)
    }
    fn session_capabilities(&self) -> Option<SessionCapabilities> {
        if self.channel.collection_type == CollectionType::Report {
            return Some(SessionCapabilities::static_default());
        }
        let live = self.live.load_full()?;
        Some(SessionCapabilities {
            version: CapabilityVersion::initial(),
            pdu_bytes: live
                .send_bound
                .min(live.receive_bound)
                .min(u32::MAX as usize) as u32,
            namespace_version: 0,
            max_items_per_request: self.channel.config.limits.max_roots.min(u32::MAX as usize)
                as u32,
            max_in_flight_requests: live.calling_window,
        })
    }

    fn compile_collection_plan(
        &self,
        items: &[CollectItem],
        _expected: &Arc<CollectionPlan>,
        plan_key: CollectionPlanCacheKey,
        budget: &ByteBudget,
    ) -> DriverResult<Arc<dyn CompiledProtocolPlan>> {
        if self.channel.collection_type == CollectionType::Report {
            return Err(config_error(
                "report channels cannot start a polling collection",
            ));
        }
        let count = items
            .iter()
            .try_fold(0usize, |sum, (_, p)| sum.checked_add(p.len()))
            .ok_or(DriverError::DataAdmission)?;
        let point_count =
            u32::try_from(count).map_err(|_| config_error("Poll point quota overflow"))?;
        let fixed = PlanLayout::devices::<CompiledMmsPlan>(items).array::<usize>(count);
        let mut lease = fixed.array::<(usize, usize)>(count).reserve(budget)?;
        let pairs = self.catalog.poll_bindings(items, count)?;
        let root_count = pairs.chunk_by(|a, b| a.0 == b.0).count();
        let retained = fixed.array::<(usize, Box<[usize]>)>(root_count).bytes()?;
        if !lease.grow(retained - fixed.bytes()?) {
            return Err(DriverError::DataAdmission);
        }
        let devices = items
            .iter()
            .map(|(device, _)| (device.id(), Arc::from(device.device_name())))
            .collect();
        let mut roots = Vec::with_capacity(root_count);
        for group in pairs.chunk_by(|a, b| a.0 == b.0) {
            roots.push((group[0].0, group.iter().map(|(_, index)| *index).collect()));
        }
        drop(pairs);
        lease.shrink_to(retained);
        Ok(Arc::new(CompiledMmsPlan {
            cache_key: plan_key,
            devices,
            roots: roots.into_boxed_slice(),
            point_count,
            lease,
        }))
    }

    async fn execute_compiled_plan(
        &self,
        plan: &Arc<dyn CompiledProtocolPlan>,
        context: CollectionContext,
    ) -> DriverResult<CollectionOutcome> {
        if self.channel.collection_type == CollectionType::Report {
            return Err(config_error(
                "report channels cannot start a polling collection",
            ));
        }
        let compiled = Arc::clone(plan)
            .downcast_arc::<CompiledMmsPlan>()
            .map_err(|_| config_error("Unexpected compiled IEC 61850 MMS collection plan"))?;
        let live = self
            .live
            .load_full()
            .ok_or(DriverError::ServiceUnavailable)?;
        if live.generation != context.identity().generation {
            return Err(DriverError::InvalidStateError(
                "obsolete collection association".into(),
            ));
        }
        let deadline = context.deadline().min(
            Instant::now()
                .checked_add(Duration::from_millis(
                    self.channel.connection_policy.read_timeout_ms,
                ))
                .ok_or_else(|| config_error("Read deadline overflow"))?,
        );
        let context = context.with_deadline(deadline);
        let output = CollectionOutput::new(
            &context,
            compiled
                .devices
                .iter()
                .map(|(id, name)| (*id, name.as_ref())),
            1,
        )?;
        let count = compiled.point_count;
        let (reply, receive) = oneshot::channel();
        context
            .run(async {
                let permit = Arc::clone(&live.quota)
                    .try_acquire_many_owned(count)
                    .map_err(|_| DriverError::ServiceUnavailable)?;
                live.tx
                    .send(Job {
                        output: output.with_permit(permit)?,
                        plan: compiled,
                        context: context.clone(),
                        deadline,
                        reply,
                    })
                    .await
                    .map_err(|_| DriverError::ServiceUnavailable)?;
                receive.await.map_err(|_| DriverError::ServiceUnavailable)?
            })
            .await
    }
    async fn execute_action(
        &self,
        _: Arc<dyn RuntimeDevice>,
        _: Arc<dyn RuntimeAction>,
        _: Vec<(Arc<dyn RuntimeParameter>, NGValue)>,
        _: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        Err(config_error("IEC 61850 actions are not implemented"))
    }
    async fn write_point(
        &self,
        device: Arc<dyn RuntimeDevice>,
        point: Arc<dyn RuntimePoint>,
        value: &NGValue,
        context: ControlContext,
    ) -> DriverResult<ControlOutcome> {
        let target = context.target();
        if i32::from(target.channel_id) != self.channel.id
            || i32::from(target.device_id) != device.id()
        {
            return Err(DriverError::InvalidStateError(
                "IEC parameter authority targets another channel or device".into(),
            ));
        }
        let actual = self.resolve_control_binding(
            target.binding.authority_id,
            ControlBindingRequest::Point {
                device: device.as_ref(),
                point: point.as_ref(),
                value,
            },
        )?;
        if !target.binding.covers(&actual) {
            return Err(DriverError::InvalidStateError(
                "IEC parameter exceeds the admitted physical control scope".into(),
            ));
        }
        let live = self
            .live
            .load_full()
            .ok_or(DriverError::ServiceUnavailable)?;
        if live.generation != target.generation {
            return Err(DriverError::InvalidStateError(
                "IEC parameter association generation changed".into(),
            ));
        }
        context.remaining()?;
        let payload_bytes = match value {
            NGValue::String(text) => Layout::new::<[usize; 2]>()
                .extend(
                    Layout::array::<u8>(text.len())
                        .map_err(|_| config_error("IEC parameter string layout overflow"))?,
                )
                .map(|(layout, _)| layout.pad_to_align().size())
                .map_err(|_| config_error("IEC parameter string owner layout overflow"))?,
            NGValue::Binary(bytes) => bytes
                .retained_heap_bytes()
                .ok_or_else(|| config_error("IEC parameter binary owner layout overflow"))?,
            _ => 0,
        };
        let charge = mem::size_of::<ControlJob>()
            .checked_add(payload_bytes)
            .ok_or_else(|| config_error("IEC parameter queue byte charge overflow"))?;
        let permits = u32::try_from(charge)
            .map_err(|_| config_error("IEC parameter queue byte charge exceeds semaphore"))?;
        let payload_quota = Arc::clone(&live.control_bytes)
            .try_acquire_many_owned(permits)
            .map_err(|_| DriverError::ServiceUnavailable)?;
        let count_quota = Arc::clone(&live.control_count)
            .try_acquire_owned()
            .map_err(|_| DriverError::ServiceUnavailable)?;
        let queued_value = value.clone();
        let deadline = context.deadline();
        let cancelled = context.cancellation().clone();
        let (reply, receive) = oneshot::channel();
        let point: Arc<dyn RuntimePoint> = match point.downcast_ref::<Point>() {
            Some(reader) => Arc::clone(
                reader
                    .writer
                    .as_ref()
                    .ok_or_else(|| config_error("read-only observation"))?,
            ) as Arc<dyn RuntimePoint>,
            None => point,
        };
        let job = ControlJob {
            point,
            value: queued_value,
            context,
            reply,
            payload_quota,
            count_quota,
        };
        tokio::select! {
            biased;
            _ = cancelled.cancelled() => return Err(DriverError::ServiceUnavailable),
            result = time::timeout_at(deadline.into(), live.control_tx.send(job)) => {
                result.map_err(|_| DriverError::Timeout(Duration::ZERO))?
                    .map_err(|_| DriverError::ServiceUnavailable)?;
            }
        }
        tokio::select! {
            biased;
            _ = cancelled.cancelled() => Err(DriverError::ServiceUnavailable),
            result = time::timeout_at(deadline.into(), receive) => {
                result.map_err(|_| DriverError::Timeout(Duration::ZERO))?
                    .map_err(|_| DriverError::ServiceUnavailable)?
            }
        }
    }
}
