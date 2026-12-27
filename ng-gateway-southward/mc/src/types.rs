use ng_gateway_models::value::data_type::DataType;
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{
        model::ConnectionPolicy,
        types::{AccessMode, CollectionType, DataPointType, ReportType, Status},
        DriverConfig, RuntimeAction, RuntimeChannel, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    transform::Transform,
};
use ng_proto_mc::{
    device::{Address, Addressing},
    frame::{Format, Route},
    planner::Limits,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

/// Declared PLC device schema; frame selection remains an independent operator choice.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum McSeries {
    /// A-compatible legacy device services.
    A,
    /// QnA classic device services.
    QnA,
    /// Q/L classic device services.
    QL,
    /// iQ-R extended device services.
    #[serde(rename = "iQR")]
    Iqr,
}

/// Admitted binary wire family, serialized only by the gateway adapter.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum McFrame {
    /// Legacy command-specific framing.
    #[serde(rename = "1e")]
    OneE,
    /// Modern in-order framing.
    #[serde(rename = "3e")]
    ThreeE,
    /// Modern serial-qualified framing.
    #[serde(rename = "4e")]
    FourE,
}

impl From<McFrame> for Format {
    fn from(value: McFrame) -> Self {
        match value {
            McFrame::OneE => Self::OneE,
            McFrame::ThreeE => Self::ThreeE,
            McFrame::FourE => Self::FourE,
        }
    }
}

/// Configured native destination; serde does not enter the protocol kernel.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McRoute {
    /// Destination network number.
    pub network: u8,
    /// Destination PC selector, also used by 1E.
    pub pc: u8,
    /// Destination module I/O number.
    pub module_io: u16,
    /// Destination module station number.
    pub station: u8,
}

impl Default for McRoute {
    fn default() -> Self {
        Self {
            network: 0,
            pc: 0xff,
            module_io: 0x03ff,
            station: 0,
        }
    }
}

impl From<McRoute> for Route {
    fn from(value: McRoute) -> Self {
        Self {
            network: value.network,
            pc: value.pc,
            module_io: value.module_io,
            station: value.station,
        }
    }
}

/// MC channel profile with explicit operation, queue and socket resource bounds.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McChannelConfig {
    /// PLC host or IP address.
    pub host: String,
    /// PLC TCP port.
    #[serde(default = "McChannelConfig::default_port")]
    pub port: u16,
    /// Declared target device schema.
    pub series: McSeries,
    /// Explicit binary family; old implicit frame configuration must be migrated.
    pub frame: McFrame,
    /// Original native destination.
    #[serde(default)]
    pub route: McRoute,
    /// Optional batch count cap, bounded by the declared target service profile.
    pub max_points_per_batch: Option<u16>,
    /// Complete frame byte cap, including all native headers.
    #[serde(default = "McChannelConfig::default_frame_bytes")]
    pub max_bytes_per_frame: usize,
    /// Independent serial TCP associations, not an in-flight window on one socket.
    #[serde(default = "McChannelConfig::default_connection_count")]
    pub connection_count: usize,
    /// Maximum source items retained by one collection or control operation.
    #[serde(default = "McChannelConfig::default_operation_items")]
    pub max_operation_items: usize,
    /// Maximum native data retained by one complete operation.
    #[serde(default = "McChannelConfig::default_operation_bytes")]
    pub max_operation_bytes: usize,
    /// Maximum actual transactions in one operation.
    #[serde(default = "McChannelConfig::default_operation_frames")]
    pub max_operation_frames: usize,
    /// Queued request count cap per association.
    #[serde(default = "McChannelConfig::default_queue_items")]
    pub request_queue_capacity: usize,
    /// Actual outbound bytes admitted per association, including active work.
    #[serde(default = "McChannelConfig::default_queue_bytes")]
    pub max_queued_bytes: usize,
    /// PLC monitoring timer in native 250 ms units; zero is not admitted.
    #[serde(default = "McChannelConfig::default_monitoring_timer")]
    pub monitoring_timer: u16,
}

impl McChannelConfig {
    /// Validate profile facts and derive native planner limits without opening a socket.
    pub fn limits(&self) -> DriverResult<Limits> {
        let format = Format::from(self.frame);
        let addressing = match (self.series, format) {
            (McSeries::A, Format::OneE) => Addressing::Legacy,
            (McSeries::QnA | McSeries::QL, Format::ThreeE | Format::FourE) => Addressing::Standard,
            (McSeries::Iqr, Format::ThreeE | Format::FourE) => Addressing::Extended,
            _ => {
                return Err(DriverError::ConfigurationError(
                    "MC frame and PLC device schema are incompatible".into(),
                ))
            }
        };
        let (words, bits) = match self.series {
            McSeries::A => (256, 256),
            McSeries::QnA => (480, 3584),
            McSeries::QL | McSeries::Iqr => (960, 7168),
        };
        let cap = self.max_points_per_batch.unwrap_or(words);
        if cap == 0
            || cap > words
            || !(1..=64).contains(&self.connection_count)
            || self.request_queue_capacity == 0
            || self.max_queued_bytes < self.max_bytes_per_frame
            || self.max_queued_bytes > u32::MAX as usize
            || self.monitoring_timer == 0
            || self.host.trim().is_empty()
            || self.port == 0
        {
            return Err(DriverError::ConfigurationError(
                "MC profile has invalid service or resource bounds".into(),
            ));
        }
        if format == Format::OneE
            && (self.route.network != 0
                || self.route.station != 0
                || self.route.module_io != 0x03ff
                || self.route.pc != 0xff && !(1..=0x40).contains(&self.route.pc))
        {
            return Err(DriverError::ConfigurationError(
                "1E admits only its original PC selector and no modern route".into(),
            ));
        }
        let limits = Limits {
            format,
            addressing,
            frame_bytes: self.max_bytes_per_frame,
            batch_words: cap,
            batch_bits: if self.max_points_per_batch.is_some() {
                cap.min(bits)
            } else {
                bits
            },
            random_read_items: self.random_access_limit(),
            random_write_weight: self.random_write_limit(),
            random_bit_items: self.random_bit_limit(),
            items: self.max_operation_items,
            retained_bytes: self.max_operation_bytes,
            frames: self.max_operation_frames,
        };
        limits
            .validate()
            .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
        Ok(limits)
    }

    /// Conservative random access cap for the admitted target schema.
    pub fn random_access_limit(&self) -> usize {
        match self.series {
            McSeries::A => 0,
            McSeries::QnA | McSeries::Iqr => 96,
            McSeries::QL => 192,
        }
    }

    /// Admitted weighted random WORD/DWORD write budget.
    pub fn random_write_limit(&self) -> usize {
        match self.series {
            McSeries::A => 0,
            McSeries::QnA | McSeries::Iqr => 960,
            McSeries::QL => 1920,
        }
    }

    /// Admitted random BIT cap from the declared vendor profile.
    pub fn random_bit_limit(&self) -> usize {
        match self.series {
            McSeries::A => 0,
            McSeries::QnA | McSeries::Iqr => 94,
            McSeries::QL => 188,
        }
    }

    fn default_port() -> u16 {
        5001
    }
    fn default_frame_bytes() -> usize {
        4096
    }
    fn default_connection_count() -> usize {
        1
    }
    fn default_operation_items() -> usize {
        4096
    }
    fn default_operation_bytes() -> usize {
        8 * 1024 * 1024
    }
    fn default_operation_frames() -> usize {
        4096
    }
    fn default_queue_items() -> usize {
        64
    }
    fn default_queue_bytes() -> usize {
        1024 * 1024
    }
    fn default_monitoring_timer() -> u16 {
        16
    }
}

impl DriverConfig for McChannelConfig {}

/// Runtime MC channel, wrapping common channel attributes and protocol config.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McChannel {
    /// Channel id.
    pub id: i32,
    /// Channel name.
    pub name: String,
    /// Driver id.
    pub driver_id: i32,
    /// Collection type (polling/event/etc).
    pub collection_type: CollectionType,
    /// Report type (telemetry/attribute).
    pub report_type: ReportType,
    /// Collection period in milliseconds.
    pub period: Option<u32>,
    /// Runtime status.
    pub status: Status,
    /// Connection policy shared with other southward drivers.
    pub connection_policy: ConnectionPolicy,
    /// MC specific protocol configuration.
    pub config: McChannelConfig,
}

impl RuntimeChannel for McChannel {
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

/// Runtime MC device metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McDevice {
    /// Device id.
    pub id: i32,
    /// Channel id this device belongs to.
    pub channel_id: i32,
    /// Human readable device name.
    pub device_name: String,
    /// Device type string from model.
    pub device_type: String,
    /// Runtime status.
    pub status: Status,
}

impl RuntimeDevice for McDevice {
    fn id(&self) -> i32 {
        self.id
    }

    fn device_name(&self) -> &str {
        &self.device_name
    }

    fn device_type(&self) -> &str {
        &self.device_type
    }

    fn channel_id(&self) -> i32 {
        self.channel_id
    }

    fn status(&self) -> Status {
        self.status
    }
}

/// Gateway serialization of a resolved native MC address.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McAddress {
    /// Raw address string from configuration (e.g. \"D100\", \"D20.2\", \"X1A0\").
    pub raw: String,
    /// Resolved logical address used by protocol layer, populated at runtime.
    #[serde(skip)]
    pub logical: Option<Address>,
}

/// Runtime MC point.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McPoint {
    pub id: i32,
    pub device_id: i32,
    pub name: String,
    pub key: String,
    pub r#type: DataPointType,
    pub data_type: DataType,
    pub access_mode: AccessMode,
    pub unit: Option<String>,
    pub min_value: Option<f64>,
    pub max_value: Option<f64>,
    #[serde(default)]
    pub transform: Transform,
    /// MC logical address.
    pub address: McAddress,
    /// Optional string length in bytes for string data points.
    pub string_len_bytes: Option<u16>,
}

impl RuntimePoint for McPoint {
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
        self.r#type
    }

    fn data_type(&self) -> DataType {
        self.data_type
    }

    fn access_mode(&self) -> AccessMode {
        self.access_mode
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

/// Runtime MC action input parameter.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McParameter {
    pub name: String,
    pub key: String,
    pub data_type: DataType,
    pub required: bool,
    pub default_value: Option<Value>,
    pub max_value: Option<f64>,
    pub min_value: Option<f64>,
    #[serde(default)]
    pub transform: Transform,
    /// MC logical address for this parameter when writing.
    pub address: McAddress,
    /// Optional string length in bytes for string parameters.
    ///
    /// When `data_type == DataType::String`, MC protocol requires a fixed read/write length
    /// (rounded up to word boundary). This field mirrors `McPoint.string_len_bytes` and is
    /// consumed by the driver to compute word length for typed writes.
    pub string_len_bytes: Option<u16>,
}

impl RuntimeParameter for McParameter {
    fn name(&self) -> &str {
        &self.name
    }

    fn key(&self) -> &str {
        &self.key
    }

    fn data_type(&self) -> DataType {
        self.data_type
    }

    fn required(&self) -> bool {
        self.required
    }

    fn default_value(&self) -> Option<&Value> {
        self.default_value.as_ref()
    }

    fn max_value(&self) -> Option<f64> {
        self.max_value
    }

    fn min_value(&self) -> Option<f64> {
        self.min_value
    }

    fn transform(&self) -> &Transform {
        &self.transform
    }
}

/// Runtime MC action.
#[derive(Debug, Clone)]
pub struct McAction {
    pub id: i32,
    pub device_id: i32,
    pub name: String,
    pub command: String,
    pub input_parameters: Vec<Arc<dyn RuntimeParameter>>,
}

impl RuntimeAction for McAction {
    fn target(&self) -> &ng_gateway_models::control::method::ActionTarget {
        &ng_gateway_models::control::method::ActionTarget::Parameters
    }

    fn id(&self) -> i32 {
        self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn device_id(&self) -> i32 {
        self.device_id
    }

    fn command(&self) -> &str {
        &self.command
    }

    fn input_parameters(&self) -> &[Arc<dyn RuntimeParameter>] {
        &self.input_parameters
    }
}
