//! Typed immutable runtime engineering models.
use crate::config::{
    ControlPointConfig, MmsConfig, ParameterWritePointConfig, ReadPointConfig, RootReference,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::goose::configuration::{GooseConfig, PointConfig};
use ng_gateway_models::value::data_type::DataType;
use ng_gateway_sdk::{
    southward::{
        model::ConnectionPolicy,
        types::{AccessMode, CollectionType, DataPointType, ReportType, Status},
        DriverConfig, RuntimeChannel, RuntimeDevice, RuntimePoint,
    },
    transform::Transform,
};
use ng_proto_iec61850::mms::control::layout::ControlObject;
use std::sync::Arc;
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
    pub min_value: Option<f64>,
    pub max_value: Option<f64>,
    pub transform: Transform,
    pub config: ReadPointConfig,
    pub root: RootReference,
    pub source_id: Arc<str>,
}
impl RuntimePoint for Point {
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
    fn min_value(&self) -> Option<f64> {
        self.min_value
    }
    fn max_value(&self) -> Option<f64> {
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
    pub min_value: Option<f64>,
    pub max_value: Option<f64>,
    pub transform: Transform,
    pub config: ParameterWritePointConfig,
    pub root: RootReference,
}

impl RuntimePoint for ParameterPoint {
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
    fn min_value(&self) -> Option<f64> {
        self.min_value
    }
    fn max_value(&self) -> Option<f64> {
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
    pub min_value: Option<f64>,
    pub max_value: Option<f64>,
    pub transform: Transform,
    pub config: ControlPointConfig,
    pub object: ControlObject,
}

impl RuntimePoint for ControlPoint {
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
    fn min_value(&self) -> Option<f64> {
        self.min_value
    }
    fn max_value(&self) -> Option<f64> {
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
    pub min_value: Option<f64>,
    pub max_value: Option<f64>,
    pub transform: Transform,
    pub config: PointConfig,
}
#[cfg(any(target_os = "linux", target_os = "macos"))]
impl RuntimePoint for GoosePoint {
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
    fn min_value(&self) -> Option<f64> {
        self.min_value
    }
    fn max_value(&self) -> Option<f64> {
        self.max_value
    }
    fn transform(&self) -> &Transform {
        &self.transform
    }
}
