//! Immutable engineering catalog plus bounded poll admission for one live owner.
use crate::{
    co_owner::CoIntent,
    config::{config_error, PathStep, ReportKind, ReportMember, RootReference},
    model::{ControlPoint, Device, MmsChannel, ParameterPoint, Point},
    session::VerifiedControl,
};
use arc_swap::ArcSwapOption;
use chrono::Utc;
use ng_gateway_sdk::{
    control::{ControlBindingRequest, ControlContext, ControlOutcome},
    control_binding::{ControlBinding, ControlFootprint, PhysicalAuthorityId},
    error::{DriverError, DriverResult},
    ingress::{IngressGeneration, SampleIngress},
    northward::{buffer::DeviceBuffers, NorthwardData},
    sample::PointSample,
    southward::{
        concurrency::CollectorConcurrencyProfile,
        model::SouthwardInitContext,
        supervised::SouthwardHandle,
        types::{AccessMode, CollectionType, Status},
        CollectItem, RuntimeAction, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    value::NGValue,
};
use ng_proto_iec61850::mms::report::{binding::Binding, Limits as ReportLimits};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

/// Complete immutable point, root, control and RCB engineering for one MMS association.
pub(crate) struct MmsCatalog {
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

    fn retained_bytes(&self) -> DriverResult<usize> {
        let base = self
            .path
            .capacity()
            .checked_mul(std::mem::size_of::<PathStep>())
            .and_then(|bytes| bytes.checked_add(std::mem::size_of::<Self>()))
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
                std::mem::size_of::<Device>()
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
                match point.access_mode() {
                    AccessMode::Read => {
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
                        if points.len() + parameters.len() + controls.len()
                            >= channel.config.limits.max_points
                        {
                            return Err(config_error("Point catalog exceeds maxPoints"));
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
                            std::mem::size_of::<PathStep>()
                                + std::mem::size_of::<usize>()
                                + match step {
                                    PathStep::Component(name) => name.len(),
                                    PathStep::Index(_) => 0,
                                }
                        })
                        .sum::<usize>();
                        charge(
                            std::mem::size_of::<Point>()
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
                        points.push(point);
                    }
                    AccessMode::Write => {
                        if let Ok(point) = Arc::clone(point).downcast_arc::<ParameterPoint>() {
                            if point.root.domain != device.logical_device {
                                return Err(config_error(format!(
                                    "Parameter {} domain {} does not match Device {} logicalDevice {}",
                                    point.id, point.root.domain, device.id, device.logical_device
                                )));
                            }
                            if device.status != Status::Enabled {
                                continue;
                            }
                            if points.len() + parameters.len() + controls.len()
                                >= channel.config.limits.max_points
                                || roots.len() + parameter_roots.len() + control_roots.len()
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
                                std::mem::size_of::<ParameterPoint>()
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
                            let point =
                                Arc::clone(point)
                                    .downcast_arc::<ControlPoint>()
                                    .map_err(|_| {
                                        config_error("Mismatched IEC writable point runtime model")
                                    })?;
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
                            if points.len() + parameters.len() + controls.len()
                                >= channel.config.limits.max_points
                                || roots.len() + parameter_roots.len() + control_roots.len()
                                    >= channel.config.limits.max_roots
                            {
                                return Err(config_error(
                                    "Control catalog exceeds point or root quota",
                                ));
                            }
                            let object_key =
                                format!("{}/{}", point.object.domain(), point.object.item());
                            if !control_roots.insert(object_key) {
                                return Err(config_error(
                                    "One IEC control object is assigned more than once",
                                ));
                            }
                            charge(
                                std::mem::size_of::<ControlPoint>()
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
                    AccessMode::ReadWrite => {
                        return Err(config_error(
                            "IEC point purpose requires one exact access mode",
                        ));
                    }
                }
            }
        }
        let mut reports = Vec::new();
        if !channel.config.report_sources.is_empty() {
            let mut mapped = HashSet::new();
            charge(
                points
                    .len()
                    .checked_mul(std::mem::size_of::<usize>() + 24)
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
                        .checked_mul(std::mem::size_of::<crate::config::ReportMember>())
                        .ok_or_else(|| config_error("report member descriptor charge overflow"))?,
                )?;
                charge(
                    source
                        .points
                        .capacity()
                        .checked_mul(std::mem::size_of::<crate::config::ReportPoint>())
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
                            .checked_mul(std::mem::size_of::<PathStep>())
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
                    charge(value.retained_bytes()?)?;
                    if let Some(field) = &quality {
                        charge(field.retained_bytes()?)?;
                    }
                    if let Some(field) = &time {
                        charge(field.retained_bytes()?)?;
                    }
                    charge(std::mem::size_of::<ReportPointEngineering>())?;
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
                charge(std::mem::size_of::<ReportEngineering>())?;
                reports.push(ReportEngineering {
                    source_index,
                    binding,
                    points: point_bindings,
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
    fn indices(&self, items: &[CollectItem]) -> DriverResult<Vec<usize>> {
        let mut result = Vec::new();
        let mut seen = HashSet::new();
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
                if !seen.insert(index) {
                    return Err(config_error("Duplicate point in one poll attempt"));
                }
                result.push(index);
            }
        }
        Ok(result)
    }
    pub fn envelopes(&self, samples: Vec<(usize, PointSample)>) -> Vec<NorthwardData> {
        let mut buffers = BTreeMap::new();
        for (index, sample) in samples {
            let point = &self.points[index];
            let name = self.devices[&point.device_id].name.as_str();
            buffers
                .entry(point.device_id)
                .or_insert_with(|| DeviceBuffers::new(name))
                .push(point.kind, sample);
        }
        let now = Utc::now();
        buffers
            .into_iter()
            .flat_map(|(id, buffer)| buffer.into_northward(id, now))
            .collect()
    }
}
pub(crate) struct Job {
    pub indices: Arc<[usize]>,
    pub context: ng_gateway_sdk::collection::CollectionContext,
    pub deadline: Instant,
    pub reply: oneshot::Sender<DriverResult<PollReply>>,
    pub point_quota: OwnedSemaphorePermit,
}
pub(crate) struct PollReply {
    pub data: Vec<NorthwardData>,
    pub point_quota: OwnedSemaphorePermit,
    pub result_bytes: OwnedSemaphorePermit,
}
pub(crate) struct ControlJob {
    pub point: Arc<dyn RuntimePoint>,
    pub value: NGValue,
    pub context: ControlContext,
    pub reply: oneshot::Sender<DriverResult<ControlOutcome>>,
    pub payload_quota: OwnedSemaphorePermit,
    pub count_quota: OwnedSemaphorePermit,
}
pub(crate) struct Live {
    pub generation: IngressGeneration,
    pub calling_window: u16,
    pub tx: mpsc::Sender<Job>,
    pub control_tx: mpsc::Sender<ControlJob>,
    pub query_tx: mpsc::Sender<crate::query_owner::Job>,
    pub query_count: Arc<Semaphore>,
    pub query_bytes: Arc<Semaphore>,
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
    pub(crate) live: ArcSwapOption<Live>,
}
impl MmsHandle {
    pub(crate) fn new(
        channel: Arc<MmsChannel>,
        catalog: Arc<MmsCatalog>,
        ingress: Arc<dyn SampleIngress>,
    ) -> Self {
        Self {
            channel,
            catalog,
            ingress,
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
        let point = point
            .downcast_ref::<ParameterPoint>()
            .ok_or_else(|| config_error("IEC parameter point has another runtime type"))?;
        let registered_device =
            self.catalog.devices.get(&device.id).ok_or_else(|| {
                config_error("IEC parameter device is not in the channel catalog")
            })?;
        let registered_point = self
            .catalog
            .parameters
            .get(&point.id)
            .ok_or_else(|| config_error("IEC parameter point is not enabled"))?;
        if !std::ptr::eq(registered_device.as_ref(), device)
            || !std::ptr::eq(registered_point.as_ref(), point)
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
        if !std::ptr::eq(registered_device.as_ref(), device)
            || !std::ptr::eq(registered_point.as_ref(), point)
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
    fn resolve_control_binding(
        &self,
        authority_id: PhysicalAuthorityId,
        request: ControlBindingRequest<'_>,
    ) -> DriverResult<ControlBinding> {
        match request {
            ControlBindingRequest::Point {
                device,
                point,
                value,
            } if point.downcast_ref::<ParameterPoint>().is_some() => {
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
    async fn collect_data(
        &self,
        items: &[CollectItem],
        context: ng_gateway_sdk::collection::CollectionContext,
    ) -> DriverResult<ng_gateway_sdk::collection::CollectionOutcome> {
        if self.channel.collection_type == CollectionType::Report {
            return Err(config_error(
                "report channels cannot start a polling collection",
            ));
        }
        let indices = self.catalog.indices(items)?;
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
        let count =
            u32::try_from(indices.len()).map_err(|_| config_error("Poll point quota overflow"))?;
        let (reply, receive) = oneshot::channel();
        let received = context
            .run(async {
                let permit = Arc::clone(&live.quota)
                    .try_acquire_many_owned(count)
                    .map_err(|_| DriverError::ServiceUnavailable)?;
                live.tx
                    .send(Job {
                        indices: indices.into(),
                        context: context.clone(),
                        deadline,
                        reply,
                        point_quota: permit,
                    })
                    .await
                    .map_err(|_| DriverError::ServiceUnavailable)?;
                receive.await.map_err(|_| DriverError::ServiceUnavailable)?
            })
            .await?;
        let mut outcome =
            ng_gateway_sdk::collection::CollectionOutcome::from_data(&context, received.data)?;
        outcome.retain_permit(received.point_quota);
        outcome.retain_permit(received.result_bytes);
        Ok(outcome)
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
        if target.channel_id != self.channel.id || target.device_id != device.id() {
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
            NGValue::String(text) => text.len(),
            NGValue::Binary(bytes) => bytes.len(),
            _ => 0,
        };
        let charge = std::mem::size_of::<ControlJob>()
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
        let queued_value = match value {
            NGValue::Binary(bytes) => NGValue::Binary(bytes::Bytes::copy_from_slice(bytes)),
            _ => value.clone(),
        };
        let deadline = context.deadline();
        let cancelled = context.cancellation().clone();
        let (reply, receive) = oneshot::channel();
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
            result = tokio::time::timeout_at(deadline.into(), live.control_tx.send(job)) => {
                result.map_err(|_| DriverError::Timeout(Duration::ZERO))?
                    .map_err(|_| DriverError::ServiceUnavailable)?;
            }
        }
        tokio::select! {
            biased;
            _ = cancelled.cancelled() => Err(DriverError::ServiceUnavailable),
            result = tokio::time::timeout_at(deadline.into(), receive) => {
                result.map_err(|_| DriverError::Timeout(Duration::ZERO))?
                    .map_err(|_| DriverError::ServiceUnavailable)?
            }
        }
    }
}
