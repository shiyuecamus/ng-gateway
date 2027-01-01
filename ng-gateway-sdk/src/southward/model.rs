use super::{
    super::{
        error::{DriverError, DriverResult},
        retry::RetryPolicy,
        supervision::observer::{NoopObserverFactory, ObserverFactory},
        transform::Transform,
    },
    transport::{noop::NoopSouthwardTransportMeter, SouthwardTransportMeter},
    types::{AccessMode, CollectionType, DataPointType, ReportType, Status},
    RuntimeChannel, RuntimeDevice, RuntimePoint,
};
use crate::{
    admission::ByteBudget,
    ingress::SampleIngress,
    installation::InstallationRoot,
    revocation::Authority,
    southward::{preparation::Prepared, transport::ethernet::EthernetCaptureRegistry},
};
use ng_gateway_models::{
    control::method::ActionTarget,
    value::{data_type::DataType, range::NumericBound},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashMap, sync::Arc, time::Duration};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChannelModel {
    pub id: i32,
    /// Driver ID
    pub driver_id: i32,
    /// Name
    pub name: String,
    /// Collection type
    pub collection_type: CollectionType,
    /// Period
    pub period: Option<u32>,
    /// Report type
    pub report_type: ReportType,
    /// Status
    pub status: Status,
    /// Connection policy
    pub connection_policy: ConnectionPolicy,
    /// Driver configuration
    pub driver_config: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceModel {
    pub id: i32,
    /// Channel ID
    pub channel_id: i32,
    /// Device Name
    pub device_name: String,
    /// Device Type
    pub device_type: String,
    /// Enabled
    pub status: Status,
    /// Driver configuration
    pub driver_config: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PointModel {
    pub id: i32,
    /// Device ID
    pub device_id: i32,
    /// Name
    pub name: String,
    /// Key
    pub key: String,
    /// Type
    pub r#type: DataPointType,
    /// Data Type
    pub data_type: DataType,
    /// Access Mode
    pub access_mode: AccessMode,
    /// Unit
    pub unit: Option<String>,
    /// Min Value
    pub min_value: Option<NumericBound>,
    /// Max Value
    pub max_value: Option<NumericBound>,
    /// Logical-layer transformation rules for this point.
    ///
    /// This is always present. The identity transform means:
    /// - `datatype = None` (logical type follows wire `data_type`)
    /// - `scale = None` (treated as 1.0)
    /// - `offset = None` (treated as 0.0)
    /// - `negate = false`
    #[serde(default)]
    pub transform: Transform,
    /// Driver configuration
    pub driver_config: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionModel {
    pub id: i32,
    /// Device ID
    pub device_id: i32,
    /// Name
    pub name: String,
    /// Command
    pub command: String,
    /// Inputs
    pub inputs: Vec<Parameter>,
    /// Exact operation kind, independently of the number of input parameters.
    pub target: ActionTarget,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Parameter {
    /// Name
    pub name: String,
    /// Key
    pub key: String,
    /// Data type
    pub data_type: DataType,
    /// Required
    pub required: bool,
    /// Default value
    pub default_value: Option<Value>,
    /// Max value
    pub max_value: Option<NumericBound>,
    /// Min value
    pub min_value: Option<NumericBound>,
    /// Logical-layer transformation rules for this parameter.
    ///
    /// This is always present; see `PointModel::transform` for identity semantics.
    #[serde(default)]
    pub transform: Transform,
    /// Driver configuration
    pub driver_config: Value,
}

/// Runtime init context for a southbound driver
///
/// Consolidated view of channel topology plus host-injected capabilities for driver initialization.
/// @author saiki
#[derive(Clone)]
pub struct SouthwardInitContext {
    /// Installed filesystem root supplied by the host creating this native instance.
    pub installation_root: InstallationRoot,
    /// Exact original process domain for actual actor output and runtime storage.
    pub allocation_budget: ByteBudget,
    /// Installed protocol indexes and projected configuration. Retain their
    /// credit through the final reader of each mapping generation.
    pub model_budget: ByteBudget,
    /// Host-global sample staging capacity shared by every channel and producer.
    pub pending_ingress: ByteBudget,
    /// Canonical compiled resources retain their host byte admission until native retirement.
    pub prepared: Option<Prepared>,
    /// Host-owned durable revocation knowledge; offline contexts fail closed.
    pub revocations: Arc<dyn Authority>,
    /// Host-shared physical Ethernet capture ownership, retained through native shutdown.
    pub ethernet_captures: Arc<EthernetCaptureRegistry>,
    /// All devices under this channel
    pub devices: Vec<Arc<dyn RuntimeDevice>>,
    /// Points grouped by device id
    pub points_by_device: HashMap<i32, Vec<Arc<dyn RuntimePoint>>>,
    /// Runtime channel configuration and policies
    pub runtime_channel: Arc<dyn RuntimeChannel>,
    /// Host-owned authoritative latest-state admission boundary.
    pub ingress: Arc<dyn SampleIngress>,
    /// Channel id (fast access; avoid repeated downcasts).
    pub channel_id: i32,
    /// Host-injected transport meter (authoritative measured bytes).
    pub transport_meter: Arc<dyn SouthwardTransportMeter>,
    /// Host-provided supervision observer factory (low-frequency control plane).
    pub observer_factory: Arc<dyn ObserverFactory>,
}

impl SouthwardInitContext {
    /// Attach a disabled/no-op observability configuration.
    ///
    /// This is intended for tests and offline tools that do not run inside the gateway host.
    pub fn with_noop_observability(mut self) -> Self {
        self.transport_meter = Arc::new(NoopSouthwardTransportMeter);
        self.observer_factory = Arc::new(NoopObserverFactory);
        self
    }
}

/// Driver metrics
#[derive(Debug, Clone, Default)]
pub struct DriverMetrics {
    pub total_requests: u64,
    pub successful_requests: u64,
    pub failed_requests: u64,
    pub average_response_time: Duration,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionPolicy {
    #[serde(default = "ConnectionPolicy::default_connect_timeout_ms")]
    pub connect_timeout_ms: u64,
    #[serde(default = "ConnectionPolicy::default_read_timeout_ms")]
    pub read_timeout_ms: u64,
    #[serde(default = "ConnectionPolicy::default_write_timeout_ms")]
    pub write_timeout_ms: u64,
    #[serde(default)]
    pub backoff: RetryPolicy,
}

impl ConnectionPolicy {
    /// Validate connection timeouts and the original reconnect policy together.
    pub fn validate(&self) -> DriverResult<()> {
        if self.connect_timeout_ms == 0 || self.read_timeout_ms == 0 || self.write_timeout_ms == 0 {
            return Err(DriverError::ConfigurationError(
                "Connection timeouts must be positive".into(),
            ));
        }
        self.backoff.validate()
    }

    fn default_connect_timeout_ms() -> u64 {
        10000
    }
    fn default_read_timeout_ms() -> u64 {
        10000
    }
    fn default_write_timeout_ms() -> u64 {
        10000
    }
}

impl Default for ConnectionPolicy {
    fn default() -> Self {
        Self {
            connect_timeout_ms: ConnectionPolicy::default_connect_timeout_ms(),
            read_timeout_ms: ConnectionPolicy::default_read_timeout_ms(),
            write_timeout_ms: ConnectionPolicy::default_write_timeout_ms(),
            backoff: RetryPolicy::default(),
        }
    }
}
