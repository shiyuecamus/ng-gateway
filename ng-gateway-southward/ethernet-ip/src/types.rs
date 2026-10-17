use ng_gateway_sdk::{
    southward::{
        model::{ActionModel, ConnectionPolicy, Parameter, PointModel},
        types::{AccessMode, CollectionType, DataPointType, DataType, ReportType, Status},
        DriverConfig, RuntimeAction, RuntimeChannel, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    transform::Transform,
};
use rust_ethernet_ip::scalar::{read::types::ReadTypes, ScalarType};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Explicit native meaning of an indexed tag; no storage layout is guessed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TagAddressKind {
    #[default]
    Scalar,
    PackedBooleanElement,
}
impl From<TagAddressKind> for rust_ethernet_ip::scalar::AddressKind {
    fn from(value: TagAddressKind) -> Self {
        match value {
            TagAddressKind::Scalar => Self::Scalar,
            TagAddressKind::PackedBooleanElement => Self::PackedBooleanElement,
        }
    }
}

/// Untrusted point/action-input DTO before native layout admission.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TagInput {
    tag_name: String,
    #[serde(default)]
    address_kind: Option<TagAddressKind>,
}

/// Admitted host configuration with an explicit native interpretation.
#[derive(Debug, Clone)]
pub(crate) struct ScalarTarget {
    pub name: String,
    pub address: rust_ethernet_ip::scalar::ScalarAddress,
    /// Original physical storage kinds admitted before any native value ownership.
    pub read_types: ReadTypes,
}
impl TryFrom<(serde_json::Value, DataType)> for ScalarTarget {
    type Error = ng_gateway_sdk::error::DriverError;
    fn try_from((value, data_type): (serde_json::Value, DataType)) -> Result<Self, Self::Error> {
        let raw: TagInput = serde_json::from_value(value).map_err(|error| {
            Self::Error::ConfigurationError(format!("Invalid CIP tag configuration: {error}"))
        })?;
        let tag_name = raw.tag_name.trim().to_owned();
        let parsed = rust_ethernet_ip::tag_path::TagPath::parse(&tag_name)
            .map_err(|error| Self::Error::ConfigurationError(error.to_string()))?;
        let address_kind = raw.address_kind.unwrap_or_default();
        let address =
            rust_ethernet_ip::scalar::ScalarAddress::try_from((&parsed, address_kind.into()))
                .map_err(|error| Self::Error::ConfigurationError(error.to_string()))?;
        if data_type == DataType::Boolean
            && address.is_array_element()
            && raw.address_kind.is_none()
        {
            return Err(Self::Error::ConfigurationError("Boolean array elements require explicit addressKind: scalar or packedBooleanElement".into()));
        }
        let selected = match data_type {
            DataType::Boolean => ScalarType::Bool.into(),
            DataType::Int8 => ScalarType::Sint.into(),
            DataType::Int16 => ScalarType::Int.into(),
            DataType::Int32 => ScalarType::Dint.into(),
            DataType::Int64 | DataType::Timestamp => ScalarType::Lint.into(),
            DataType::UInt8 => ScalarType::Usint.into(),
            DataType::UInt16 => ScalarType::Uint.into(),
            DataType::UInt32 => {
                ReadTypes::from(ScalarType::Udint) | ReadTypes::from(ScalarType::Dword)
            }
            DataType::UInt64 => ScalarType::Ulint.into(),
            DataType::Float32 => ScalarType::Real.into(),
            DataType::Float64 => ScalarType::Lreal.into(),
            DataType::String => {
                ReadTypes::from(ScalarType::String)
                    | ReadTypes::from(ScalarType::ShortString)
                    | ReadTypes::from(ScalarType::AbbreviatedStructure)
            }
            DataType::Int128 | DataType::Binary => {
                return Err(Self::Error::ConfigurationError(
                    "CIP tag has no matching supported scalar wire type".into(),
                ))
            }
        };
        let read_types = address
            .read_storage_types(selected)
            .map_err(|error| Self::Error::ConfigurationError(error.to_string()))?;
        Ok(Self {
            name: tag_name,
            address,
            read_types,
        })
    }
}

/// Ethernet/IP channel
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EthernetIpChannel {
    pub id: i32,
    pub name: String,
    pub driver_id: i32,
    pub collection_type: CollectionType,
    pub report_type: ReportType,
    pub period: Option<u32>,
    pub status: Status,
    /// Connection policy
    pub connection_policy: ConnectionPolicy,
    /// Channel configuration
    pub config: EthernetIpChannelConfig,
}

impl EthernetIpChannel {
    /// Admit the actual collection capability before opening a native session.
    pub(crate) fn validate(&self) -> Result<(), ng_gateway_sdk::error::DriverError> {
        self.config.validate()?;
        if self.collection_type != CollectionType::Collection {
            return Err(ng_gateway_sdk::error::DriverError::ConfigurationError(
                "EtherNet/IP requires polling collection mode".into(),
            ));
        }
        Ok(())
    }
}

/// Ethernet/IP channel configuration
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EthernetIpChannelConfig {
    pub host: String,
    /// Explicit symbolic operation set; never inferred from returned datatypes.
    pub controller_profile: ControllerProfile,
    /// Exact engineered target, verified on every pool connection before Ready.
    pub controller_identity: ControllerIdentity,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub backplane_slot: Option<u8>,
    /// Native messaging for both reads and writes; controls never switch modes/replay.
    #[serde(default)]
    pub message_mode: MessageMode,
    /// Explicit character interpretation of native string octets.
    #[serde(default)]
    pub string_encoding: StringEncoding,
    /// Bound encoded string bytes before native decoding or control submission.
    #[serde(default = "default_string_bytes")]
    pub max_string_bytes: usize,
    #[serde(default = "default_timeout")]
    pub timeout: u64,
    /// Number of TCP connections in the session pool.
    ///
    /// Multiple CIP sessions allow distributing tag reads across independent
    /// connections, reducing end-to-end collection latency from `N_batches * RTT`
    /// to roughly `ceil(N_batches / pool_size) * RTT`.
    ///
    /// Default: 1 independent native session.
    #[serde(default = "default_pool_size")]
    pub pool_size: u8,
    /// Maximum number of tags per single CIP batch read request.
    ///
    /// Larger batches reduce round-trips but increase per-request payload size.
    /// Default: 50.
    #[serde(default = "default_batch_size")]
    pub batch_size: u16,
    /// Maximum point projections admitted by one collection.
    #[serde(default = "default_max_points")]
    pub max_points: usize,
    /// Complete native response bytes per exchange.
    #[serde(default = "default_response_bytes")]
    pub max_response_bytes: usize,
    /// Cumulative metadata octets per native batch/control qualification and cached layout octets per connection.
    #[serde(default = "default_metadata_bytes")]
    pub max_metadata_bytes: usize,
    /// Symbol/member work per native operation and cached layout entries per connection.
    #[serde(default = "default_metadata_entries")]
    pub max_metadata_entries: usize,
    /// Maximum datatype-probe/Symbol/Template/change-indicator exchanges per native operation.
    #[serde(default = "default_metadata_exchanges")]
    pub max_metadata_exchanges: usize,
    /// Upper bound for one collection's shared staging charge.
    #[serde(default = "default_pending_bytes")]
    pub max_pending_bytes: usize,
}

/// Engineered symbolic service contract, not an inferred hardware family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ControllerProfile {
    Logix5000,
    CountedScalar,
}

impl From<ControllerProfile> for rust_ethernet_ip::controller::ControllerProfile {
    fn from(value: ControllerProfile) -> Self {
        match value {
            ControllerProfile::Logix5000 => Self::Logix5000,
            ControllerProfile::CountedScalar => Self::CountedScalar,
        }
    }
}

/// Standard stable Identity attributes; operational status is deliberately excluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ControllerIdentity {
    pub vendor_id: u16,
    pub device_type: u16,
    pub product_code: u16,
    pub revision_major: u8,
    pub revision_minor: u8,
    pub serial_number: u32,
}

impl From<ControllerIdentity> for rust_ethernet_ip::controller::ControllerIdentity {
    fn from(value: ControllerIdentity) -> Self {
        Self {
            vendor_id: value.vendor_id,
            device_type: value.device_type,
            product_code: value.product_code,
            revision_major: value.revision_major,
            revision_minor: value.revision_minor,
            serial_number: value.serial_number,
        }
    }
}

impl TryFrom<&EthernetIpChannelConfig> for rust_ethernet_ip::controller::ControllerContract {
    type Error = ng_gateway_sdk::error::DriverError;
    fn try_from(config: &EthernetIpChannelConfig) -> Result<Self, Self::Error> {
        Self::new(
            config.controller_profile.into(),
            config.controller_identity.into(),
        )
        .map_err(|error| Self::Error::ConfigurationError(error.to_string()))
    }
}

/// Application interpretation of eight-bit PLC string payloads.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StringEncoding {
    #[default]
    Latin1,
    Utf8,
    Ascii,
}

impl From<StringEncoding> for rust_ethernet_ip::scalar::text::TextEncoding {
    fn from(value: StringEncoding) -> Self {
        match value {
            StringEncoding::Latin1 => Self::Latin1,
            StringEncoding::Utf8 => Self::Utf8,
            StringEncoding::Ascii => Self::Ascii,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MessageMode {
    #[default]
    UnconnectedSend,
    DirectCip,
}

impl From<MessageMode> for rust_ethernet_ip::request::MessagingMode {
    fn from(mode: MessageMode) -> Self {
        match mode {
            MessageMode::UnconnectedSend => Self::UnconnectedSend,
            MessageMode::DirectCip => Self::DirectCip,
        }
    }
}

impl From<&EthernetIpChannelConfig> for rust_ethernet_ip::logix::MetadataLimits {
    fn from(config: &EthernetIpChannelConfig) -> Self {
        Self {
            max_bytes: config.max_metadata_bytes,
            max_entries: config.max_metadata_entries,
            max_exchanges: config.max_metadata_exchanges,
        }
    }
}

impl EthernetIpChannelConfig {
    /// Build the native codec policy from validated host configuration.
    pub(crate) fn scalar_profile(
        &self,
    ) -> Result<rust_ethernet_ip::scalar::text::ScalarProfile, ng_gateway_sdk::error::DriverError>
    {
        rust_ethernet_ip::scalar::text::ScalarProfile::new(
            self.string_encoding.into(),
            self.max_string_bytes,
        )
        .map_err(|error| ng_gateway_sdk::error::DriverError::ConfigurationError(error.to_string()))
    }

    pub(crate) fn validate(&self) -> Result<(), ng_gateway_sdk::error::DriverError> {
        self.scalar_profile()?;
        rust_ethernet_ip::controller::ControllerContract::try_from(self)?;
        rust_ethernet_ip::logix::MetadataLimits::from(self)
            .validate()
            .map_err(|error| {
                ng_gateway_sdk::error::DriverError::ConfigurationError(error.to_string())
            })?;
        if self.backplane_slot.is_some() && self.message_mode == MessageMode::DirectCip {
            return Err(ng_gateway_sdk::error::DriverError::ConfigurationError(
                "Direct CIP cannot carry a backplane route".into(),
            ));
        }
        if self.host.trim().is_empty()
            || self.port == 0
            || !(1..=3_600_000).contains(&self.timeout)
            || !(1..=32).contains(&self.pool_size)
            || self.batch_size == 0
            || self.max_points == 0
            || !(8..=usize::from(u16::MAX)).contains(&self.max_response_bytes)
            || self.max_pending_bytes < self.max_response_bytes
        {
            return Err(ng_gateway_sdk::error::DriverError::ConfigurationError(
                "Invalid CIP endpoint, deadline or count/byte capacity".into(),
            ));
        }
        Ok(())
    }
}

fn default_metadata_bytes() -> usize {
    rust_ethernet_ip::logix::MetadataLimits::default().max_bytes
}
fn default_metadata_entries() -> usize {
    rust_ethernet_ip::logix::MetadataLimits::default().max_entries
}
fn default_metadata_exchanges() -> usize {
    rust_ethernet_ip::logix::MetadataLimits::default().max_exchanges
}

fn default_string_bytes() -> usize {
    255
}

fn default_batch_size() -> u16 {
    50
}

fn default_max_points() -> usize {
    4096
}
fn default_response_bytes() -> usize {
    65535
}
fn default_pending_bytes() -> usize {
    8 * 1024 * 1024
}

fn default_pool_size() -> u8 {
    1
}

fn default_port() -> u16 {
    44818
}

fn default_timeout() -> u64 {
    2000
}

impl DriverConfig for EthernetIpChannelConfig {}

impl RuntimeChannel for EthernetIpChannel {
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

/// Ethernet/IP device
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EthernetIpDevice {
    pub id: i32,
    /// Channel ID
    pub channel_id: i32,
    /// Device Name
    pub device_name: String,
    /// Device Type
    pub device_type: String,
    /// Status
    pub status: Status,
}

impl RuntimeDevice for EthernetIpDevice {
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

/// Ethernet/IP point
#[derive(Debug, Clone)]
pub struct EthernetIpPoint {
    pub(crate) id: i32,
    pub(crate) device_id: i32,
    pub(crate) name: String,
    pub(crate) key: String,
    pub(crate) r#type: DataPointType,
    pub(crate) data_type: DataType,
    pub(crate) access_mode: AccessMode,
    pub(crate) unit: Option<String>,
    pub(crate) min_value: Option<f64>,
    pub(crate) max_value: Option<f64>,
    pub(crate) transform: Transform,
    /// Validated immutable native target, compiled before publication.
    pub(crate) target: ScalarTarget,
}

impl TryFrom<PointModel> for EthernetIpPoint {
    type Error = ng_gateway_sdk::error::DriverError;
    fn try_from(point: PointModel) -> Result<Self, Self::Error> {
        let target = ScalarTarget::try_from((point.driver_config, point.data_type))?;
        if matches!(point.access_mode, AccessMode::Read | AccessMode::ReadWrite) {
            target
                .address
                .validate_read_capacity()
                .map_err(|error| Self::Error::ConfigurationError(error.to_string()))?;
        }
        Ok(Self {
            id: point.id,
            device_id: point.device_id,
            name: point.name,
            key: point.key,
            r#type: point.r#type,
            data_type: point.data_type,
            access_mode: point.access_mode,
            unit: point.unit,
            min_value: point.min_value,
            max_value: point.max_value,
            transform: point.transform,
            target,
        })
    }
}

impl RuntimePoint for EthernetIpPoint {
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

/// Ethernet/IP action
#[derive(Debug, Clone)]
pub struct EthernetIpAction {
    pub(crate) id: i32,
    pub(crate) device_id: i32,
    pub(crate) name: String,
    pub(crate) command: String,
    pub(crate) input_parameters: Vec<Arc<dyn RuntimeParameter>>,
}

impl TryFrom<ActionModel> for EthernetIpAction {
    type Error = ng_gateway_sdk::error::DriverError;
    fn try_from(action: ActionModel) -> Result<Self, Self::Error> {
        Ok(Self {
            id: action.id,
            device_id: action.device_id,
            name: action.name,
            command: action.command,
            input_parameters: action
                .inputs
                .into_iter()
                .map(|input| {
                    EthernetIpParameter::try_from(input)
                        .map(|parameter| Arc::new(parameter) as Arc<dyn RuntimeParameter>)
                })
                .collect::<Result<_, _>>()?,
        })
    }
}

impl RuntimeAction for EthernetIpAction {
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

/// Ethernet/IP parameter
#[derive(Debug, Clone)]
pub struct EthernetIpParameter {
    pub(crate) name: String,
    pub(crate) key: String,
    pub(crate) data_type: DataType,
    pub(crate) required: bool,
    pub(crate) default_value: Option<serde_json::Value>,
    pub(crate) max_value: Option<f64>,
    pub(crate) min_value: Option<f64>,
    pub(crate) transform: Transform,
    /// Validated immutable native target, compiled before publication.
    pub(crate) target: ScalarTarget,
}

impl TryFrom<Parameter> for EthernetIpParameter {
    type Error = ng_gateway_sdk::error::DriverError;
    fn try_from(input: Parameter) -> Result<Self, Self::Error> {
        let target = ScalarTarget::try_from((input.driver_config, input.data_type))?;
        Ok(Self {
            name: input.name,
            key: input.key,
            data_type: input.data_type,
            required: input.required,
            default_value: input.default_value,
            max_value: input.max_value,
            min_value: input.min_value,
            transform: input.transform,
            target,
        })
    }
}

impl RuntimeParameter for EthernetIpParameter {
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

    fn default_value(&self) -> Option<&serde_json::Value> {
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
