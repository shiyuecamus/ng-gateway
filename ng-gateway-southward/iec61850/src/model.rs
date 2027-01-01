//! Typed immutable runtime engineering models.
use crate::config::{
    Association, ControlPointConfig, MmsConfig, MmsReference, ParameterWritePointConfig, PathStep,
    ReadPointConfig, ReportMember, ReportPoint, ReportSource, RootReference, TlsConfig, TlsFile,
    TlsVersion, Transport,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::goose::configuration::{GooseConfig, PointConfig};
use ng_gateway_models::{
    sample::FeedbackBasis,
    value::{data_type::DataType, range::NumericBound},
};
use ng_gateway_sdk::{
    southward::{
        model::ConnectionPolicy,
        types::{AccessMode, CollectionType, DataPointType, ReportType, Status},
        DriverConfig, RuntimeChannel, RuntimeDevice, RuntimePoint,
    },
    transform::Transform,
};
use ng_proto_iec61850::mms::control::layout::ControlObject;
use std::{
    alloc::Layout,
    sync::{atomic::AtomicUsize, Arc},
};

fn shared_bytes<T: ?Sized>(value: &Arc<T>) -> Option<usize> {
    let (layout, _) = Layout::new::<[AtomicUsize; 2]>()
        .extend(Layout::for_value(value.as_ref()))
        .ok()?;
    Some(layout.pad_to_align().size())
}

fn path_bytes(path: &Vec<PathStep>) -> Option<usize> {
    path.iter().try_fold(
        path.capacity().checked_mul(size_of::<PathStep>())?,
        |total, step| {
            total.checked_add(match step {
                PathStep::Component(name) => name.capacity(),
                PathStep::Index(_) => 0,
            })
        },
    )
}

fn root_bytes(root: &RootReference) -> Option<usize> {
    shared_bytes(&root.domain)?.checked_add(shared_bytes(&root.item)?)
}

impl MmsReference {
    fn backing_bytes(&self) -> Option<usize> {
        self.domain.capacity().checked_add(self.item.capacity())
    }
}

impl ReportSource {
    fn backing_bytes(&self) -> Option<usize> {
        let bytes = self
            .rcb
            .backing_bytes()?
            .checked_add(self.data_set.backing_bytes()?)?
            .checked_add(self.report_id.capacity())?
            .checked_add(
                self.points
                    .capacity()
                    .checked_mul(size_of::<ReportPoint>())?,
            )?
            .checked_add(
                self.members
                    .capacity()
                    .checked_mul(size_of::<ReportMember>())?,
            )?;
        self.members.iter().try_fold(bytes, |total, member| {
            total
                .checked_add(member.variable.backing_bytes()?)?
                .checked_add(path_bytes(&member.selection)?)
        })
    }
}

impl TlsFile {
    fn backing_bytes(&self) -> Option<usize> {
        self.path.capacity().checked_add(self.sha256.capacity())
    }
}

impl TlsConfig {
    // Counts the boxed configuration and its references. Loaded certificates
    // and live TLS state are owned separately by the material compiler.
    fn boxed_bytes(&self) -> Option<usize> {
        let bytes = size_of::<Self>()
            .checked_add(self.server_name.capacity())?
            .checked_add(self.client_certificate.backing_bytes()?)?
            .checked_add(self.private_key.backing_bytes()?)?
            .checked_add(
                self.versions
                    .capacity()
                    .checked_mul(size_of::<TlsVersion>())?,
            )?;
        [
            &self.trust_anchors,
            &self.revocation_lists,
            &self.revocation_issuers,
        ]
        .into_iter()
        .try_fold(bytes, |total, files| {
            let allocated = files.capacity().checked_mul(size_of::<TlsFile>())?;
            files
                .iter()
                .try_fold(total.checked_add(allocated)?, |sum, file| {
                    sum.checked_add(file.backing_bytes()?)
                })
        })
    }
}

impl Association {
    fn backing_bytes(&self) -> Option<usize> {
        [
            &self.calling_transport,
            &self.called_transport,
            &self.calling_session,
            &self.called_session,
            &self.calling_presentation,
            &self.called_presentation,
            &self.calling_ap_title,
            &self.called_ap_title,
        ]
        .into_iter()
        .flatten()
        .try_fold(0_usize, |total, field| total.checked_add(field.capacity()))
    }
}

/// A TCP/MMS channel cannot carry Ethernet subscription state.
#[derive(Debug)]
pub(crate) struct MmsChannel {
    pub id: i32,
    pub name: String,
    pub driver_id: i32,
    pub collection_type: CollectionType,
    pub report_type: ReportType,
    pub period: Option<u32>,
    pub status: Status,
    pub connection_policy: ConnectionPolicy,
    pub config: MmsConfig,
}
impl RuntimeChannel for MmsChannel {
    fn retained_backing_bytes(&self) -> Option<usize> {
        let MmsConfig {
            transport,
            association,
            report_sources,
            limits: _,
        } = &self.config;
        let transport_bytes = match transport {
            Transport::Tcp { host, .. } => host.capacity(),
            Transport::Tls { host, security, .. } => {
                host.capacity().checked_add(security.boxed_bytes()?)?
            }
        };
        let bytes = self
            .name
            .capacity()
            .checked_add(transport_bytes)?
            .checked_add(association.backing_bytes()?)?
            .checked_add(
                report_sources
                    .capacity()
                    .checked_mul(size_of::<ReportSource>())?,
            )?;
        report_sources.iter().try_fold(bytes, |total, source| {
            total.checked_add(source.backing_bytes()?)
        })
    }

    fn id(&self) -> i32 {
        self.id
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn driver_id(&self) -> i32 {
        self.driver_id
    }
    fn collection_type(&self) -> CollectionType {
        self.collection_type
    }
    fn report_type(&self) -> ReportType {
        self.report_type
    }
    fn period(&self) -> Option<u32> {
        self.period
    }
    fn status(&self) -> Status {
        self.status
    }
    fn connection_policy(&self) -> &ConnectionPolicy {
        &self.connection_policy
    }
    fn config(&self) -> &dyn DriverConfig {
        &self.config
    }
}
#[derive(Debug)]
pub(crate) struct Device {
    pub logical_device: Arc<str>,
    pub id: i32,
    pub channel_id: i32,
    pub name: String,
    pub kind: String,
    pub status: Status,
}
impl RuntimeDevice for Device {
    fn id(&self) -> i32 {
        self.id
    }
    fn channel_id(&self) -> i32 {
        self.channel_id
    }
    fn device_name(&self) -> &str {
        &self.name
    }
    fn device_type(&self) -> &str {
        &self.kind
    }
    fn status(&self) -> Status {
        self.status
    }
}
#[derive(Debug)]
pub(crate) struct Point {
    pub id: i32,
    pub device_id: i32,
    pub name: String,
    pub key: Arc<str>,
    pub kind: DataPointType,
    pub data_type: DataType,
    pub unit: Option<String>,
    pub min_value: Option<NumericBound>,
    pub max_value: Option<NumericBound>,
    pub transform: Transform,
    pub config: ReadPointConfig,
    /// Sole physical parameter target for this logical signal. Never inferred from the reader.
    pub writer: Option<Arc<ParameterPoint>>,
    pub root: RootReference,
    pub source_id: Arc<str>,
}
impl RuntimePoint for Point {
    fn feedback_basis(&self) -> Option<FeedbackBasis> {
        self.config
            .quality_path
            .as_ref()
            .map(|_| FeedbackBasis::SourceGood)
    }

    fn retained_backing_bytes(&self) -> Option<usize> {
        let base = self
            .name
            .capacity()
            .checked_add(self.unit.as_ref().map_or(0, String::capacity))?
            .checked_add(self.config.object_reference.capacity())?
            .checked_add(self.config.functional_constraint.capacity())?
            .checked_add(root_bytes(&self.root)?)?
            .checked_add(shared_bytes(&self.source_id)?)?;
        // A combined point shares its key with the separately owned write model.
        let holder = match &self.writer {
            None => shared_bytes(&self.key)?,
            Some(writer) => {
                let additional = if Arc::ptr_eq(&self.key, &writer.key) {
                    0
                } else {
                    shared_bytes(&self.key)?
                };
                shared_bytes(writer)?
                    .checked_add(writer.retained_backing_bytes()?)?
                    .checked_add(additional)?
            }
        };
        [
            Some(&self.config.value_path),
            self.config.quality_path.as_ref(),
            self.config.time_path.as_ref(),
        ]
        .into_iter()
        .flatten()
        .try_fold(base.checked_add(holder)?, |total, path| {
            total.checked_add(path_bytes(path)?)
        })
    }

    fn id(&self) -> i32 {
        self.id
    }
    fn device_id(&self) -> i32 {
        self.device_id
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn key(&self) -> &str {
        &self.key
    }
    fn r#type(&self) -> DataPointType {
        self.kind
    }
    fn data_type(&self) -> DataType {
        self.data_type
    }
    fn access_mode(&self) -> AccessMode {
        if self.writer.is_some() {
            AccessMode::ReadWrite
        } else {
            AccessMode::Read
        }
    }
    fn unit(&self) -> Option<&str> {
        self.unit.as_deref()
    }
    fn min_value(&self) -> Option<NumericBound> {
        self.min_value
    }
    fn max_value(&self) -> Option<NumericBound> {
        self.max_value
    }
    fn transform(&self) -> &Transform {
        &self.transform
    }
}

/// An exact FCDA write target; it never participates in polling or report projection.
#[derive(Debug)]
pub(crate) struct ParameterPoint {
    pub id: i32,
    pub device_id: i32,
    pub name: String,
    pub key: Arc<str>,
    pub kind: DataPointType,
    pub data_type: DataType,
    pub unit: Option<String>,
    pub min_value: Option<NumericBound>,
    pub max_value: Option<NumericBound>,
    pub transform: Transform,
    pub config: ParameterWritePointConfig,
    pub root: RootReference,
}

impl RuntimePoint for ParameterPoint {
    fn retained_backing_bytes(&self) -> Option<usize> {
        self.name
            .capacity()
            .checked_add(shared_bytes(&self.key)?)?
            .checked_add(self.unit.as_ref().map_or(0, String::capacity))?
            .checked_add(self.config.object_reference.capacity())?
            .checked_add(self.config.functional_constraint.capacity())?
            .checked_add(root_bytes(&self.root)?)
    }

    fn id(&self) -> i32 {
        self.id
    }
    fn device_id(&self) -> i32 {
        self.device_id
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn key(&self) -> &str {
        &self.key
    }
    fn r#type(&self) -> DataPointType {
        self.kind
    }
    fn data_type(&self) -> DataType {
        self.data_type
    }
    fn access_mode(&self) -> AccessMode {
        AccessMode::Write
    }
    fn unit(&self) -> Option<&str> {
        self.unit.as_deref()
    }
    fn min_value(&self) -> Option<NumericBound> {
        self.min_value
    }
    fn max_value(&self) -> Option<NumericBound> {
        self.max_value
    }
    fn transform(&self) -> &Transform {
        &self.transform
    }
}

/// An engineered CO object; its service layout is accepted only after online verification.
#[derive(Debug)]
pub(crate) struct ControlPoint {
    pub id: i32,
    pub device_id: i32,
    pub name: String,
    pub key: Arc<str>,
    pub kind: DataPointType,
    pub data_type: DataType,
    pub unit: Option<String>,
    pub min_value: Option<NumericBound>,
    pub max_value: Option<NumericBound>,
    pub transform: Transform,
    pub config: ControlPointConfig,
    pub object: ControlObject,
}

impl RuntimePoint for ControlPoint {
    fn retained_backing_bytes(&self) -> Option<usize> {
        self.name
            .capacity()
            .checked_add(shared_bytes(&self.key)?)?
            .checked_add(self.unit.as_ref().map_or(0, String::capacity))?
            .checked_add(self.config.object_reference.capacity())?
            .checked_add(self.config.origin_identifier_hex.capacity())?
            .checked_add(self.object.retained_backing_bytes()?)
    }

    fn id(&self) -> i32 {
        self.id
    }
    fn device_id(&self) -> i32 {
        self.device_id
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn key(&self) -> &str {
        &self.key
    }
    fn r#type(&self) -> DataPointType {
        self.kind
    }
    fn data_type(&self) -> DataType {
        self.data_type
    }
    fn access_mode(&self) -> AccessMode {
        AccessMode::Write
    }
    fn unit(&self) -> Option<&str> {
        self.unit.as_deref()
    }
    fn min_value(&self) -> Option<NumericBound> {
        self.min_value
    }
    fn max_value(&self) -> Option<NumericBound> {
        self.max_value
    }
    fn transform(&self) -> &Transform {
        &self.transform
    }
}

/// Ordinary Ethernet subscription owns no MMS association or control state.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug)]
pub(crate) struct GooseChannel {
    pub id: i32,
    pub name: String,
    pub driver_id: i32,
    pub collection_type: CollectionType,
    pub report_type: ReportType,
    pub period: Option<u32>,
    pub status: Status,
    pub connection_policy: ConnectionPolicy,
    pub config: GooseConfig,
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
impl RuntimeChannel for GooseChannel {
    fn id(&self) -> i32 {
        self.id
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn driver_id(&self) -> i32 {
        self.driver_id
    }
    fn collection_type(&self) -> CollectionType {
        self.collection_type
    }
    fn report_type(&self) -> ReportType {
        self.report_type
    }
    fn period(&self) -> Option<u32> {
        self.period
    }
    fn status(&self) -> Status {
        self.status
    }
    fn connection_policy(&self) -> &ConnectionPolicy {
        &self.connection_policy
    }
    fn config(&self) -> &dyn DriverConfig {
        &self.config
    }
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug)]
pub(crate) struct GoosePoint {
    pub id: i32,
    pub device_id: i32,
    pub name: String,
    pub key: Arc<str>,
    pub kind: DataPointType,
    pub data_type: DataType,
    pub unit: Option<String>,
    pub min_value: Option<NumericBound>,
    pub max_value: Option<NumericBound>,
    pub transform: Transform,
    pub config: PointConfig,
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
impl RuntimePoint for GoosePoint {
    fn feedback_basis(&self) -> Option<FeedbackBasis> {
        self.config
            .quality
            .as_ref()
            .map(|_| FeedbackBasis::SourceGood)
    }

    fn retained_backing_bytes(&self) -> Option<usize> {
        let base = self
            .name
            .capacity()
            .checked_add(shared_bytes(&self.key)?)?
            .checked_add(self.unit.as_ref().map_or(0, String::capacity))?
            .checked_add(self.config.source_id.capacity())?;
        [
            Some(&self.config.value),
            self.config.quality.as_ref(),
            self.config.time.as_ref(),
        ]
        .into_iter()
        .flatten()
        .try_fold(base, |sum, field| sum.checked_add(path_bytes(&field.path)?))
    }

    fn id(&self) -> i32 {
        self.id
    }
    fn device_id(&self) -> i32 {
        self.device_id
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn key(&self) -> &str {
        &self.key
    }
    fn r#type(&self) -> DataPointType {
        self.kind
    }
    fn data_type(&self) -> DataType {
        self.data_type
    }
    fn access_mode(&self) -> AccessMode {
        AccessMode::Read
    }
    fn unit(&self) -> Option<&str> {
        self.unit.as_deref()
    }
    fn min_value(&self) -> Option<NumericBound> {
        self.min_value
    }
    fn max_value(&self) -> Option<NumericBound> {
        self.max_value
    }
    fn transform(&self) -> &Transform {
        &self.transform
    }
}
