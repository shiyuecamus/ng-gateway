use ng_gateway_models::{
    control::method::ActionTarget,
    sample::FeedbackBasis,
    value::{data_type::DataType, range::NumericBound},
};
use ng_gateway_sdk::{
    southward::{
        model::ConnectionPolicy,
        types::{AccessMode, CollectionType, DataPointType, ReportType, Status},
        DriverConfig, RuntimeAction, RuntimeChannel, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    transform::Transform,
};
use ng_proto_s7::{address::Address, error::Error as ErrorError, tsap::Tsap};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_repr::{Deserialize_repr, Serialize_repr};
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum TsapConfig {
    RackSlot { rack: u8, slot: u8 },
    Tsap { src: u16, dst: u16 },
}

/// S7 Channel
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct S7Channel {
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
    pub config: S7ChannelConfig,
}
/// S7 channel configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct S7ChannelConfig {
    /// CPU type
    pub cpu: CpuType,
    /// Remote host
    pub host: String,
    /// Remote port (default 102)
    #[serde(default = "S7ChannelConfig::default_port")]
    pub port: u16,
    /// TSAP configuration
    pub tsap: TsapConfig,
    /// Preferred S7 PDU size in bytes; None lets PLC decide
    pub preferred_pdu_size: Option<u16>,
    /// Preferred Max AmQ Caller-Ack (big-endian on wire), None lets PLC decide
    pub preferred_amq_caller: Option<u16>,
    /// Preferred Max AmQ Callee-Ack (big-endian on wire), None lets PLC decide
    pub preferred_amq_callee: Option<u16>,
}

impl S7ChannelConfig {
    fn default_port() -> u16 {
        102
    }
}

impl DriverConfig for S7ChannelConfig {}

impl RuntimeChannel for S7Channel {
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

/// S7 runtime device
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct S7Device {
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

impl RuntimeDevice for S7Device {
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

/// S7 runtime point
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct S7Point {
    pub id: i32,
    pub device_id: i32,
    pub name: String,
    pub key: String,
    pub r#type: DataPointType,
    pub data_type: DataType,
    pub access_mode: AccessMode,
    pub unit: Option<String>,
    pub min_value: Option<NumericBound>,
    pub max_value: Option<NumericBound>,
    #[serde(default)]
    pub transform: Transform,
    /// Address expression like "DB1.DBD0" or "I0.0"
    #[serde(with = "address_serde")]
    pub address: Address,
}

impl RuntimePoint for S7Point {
    fn retained_backing_bytes(&self) -> Option<usize> {
        // The address is parsed into scalars. Only these strings survive conversion.
        self.name
            .capacity()
            .checked_add(self.key.capacity())?
            .checked_add(self.unit.as_ref().map_or(0, String::capacity))
    }

    fn feedback_basis(&self) -> Option<FeedbackBasis> {
        self.readable().then_some(FeedbackBasis::CompleteRead)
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

/// S7 runtime parameter
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct S7Parameter {
    pub name: String,
    pub key: String,
    pub data_type: DataType,
    pub required: bool,
    pub default_value: Option<Value>,
    pub max_value: Option<NumericBound>,
    pub min_value: Option<NumericBound>,
    #[serde(default)]
    pub transform: Transform,
    /// Address expression if needed for write
    #[serde(with = "address_serde")]
    pub address: Address,
}

impl RuntimeParameter for S7Parameter {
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
    fn max_value(&self) -> Option<NumericBound> {
        self.max_value
    }
    fn min_value(&self) -> Option<NumericBound> {
        self.min_value
    }

    fn transform(&self) -> &Transform {
        &self.transform
    }
}

/// S7 runtime action
#[derive(Debug, Clone)]
pub struct S7Action {
    pub id: i32,
    pub device_id: i32,
    pub name: String,
    pub command: String,
    pub input_parameters: Vec<Arc<dyn RuntimeParameter>>,
}

impl RuntimeAction for S7Action {
    fn target(&self) -> &ActionTarget {
        &ActionTarget::Parameters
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

/// PLC family used only to choose this adapter's configured TSAP policy.
#[derive(Debug, Clone, Copy, PartialEq, Serialize_repr, Deserialize_repr)]
#[repr(i16)]
pub enum CpuType {
    /// Classic S7-200.
    S7200 = 0,
    /// S7-200 SMART.
    S7200Smart = 1,
    /// S7-300.
    S7300 = 2,
    /// S7-400.
    S7400 = 3,
    /// S7-1200.
    S71200 = 4,
    /// S7-1500.
    S71500 = 5,
    /// LOGO! 0BA8.
    Logo0BA8 = 6,
}

impl CpuType {
    /// Apply family-specific adapter policy after native rack/slot qualification.
    pub fn tsaps(self, rack: u8, slot: u8) -> Result<(Tsap, Tsap), ErrorError> {
        let station = Tsap::station(3, rack, slot)?;
        Ok(match self {
            Self::S7200 => (Tsap::from(0x1000), Tsap::from(0x1001)),
            Self::Logo0BA8 => (Tsap::from(0x0100), Tsap::from(0x0102)),
            _ => (Tsap::from(0x0100), station),
        })
    }
}

/// Serialization is an adapter boundary, not a dependency of native addresses.
mod address_serde {
    use ng_proto_s7::{address::Address, variable::Variable};
    use serde::{de::Error as DeserializeError, Deserialize, Deserializer, Serialize, Serializer};

    /// Exact existing runtime-model field names, validated before native construction.
    #[derive(Serialize, Deserialize)]
    struct AddressFields {
        area: u8,
        db_number: u16,
        byte_address: u32,
        bit_index: u8,
        transport_size: u8,
    }

    /// Preserve the runtime-model serialized form without a compatibility protocol API.
    pub fn serialize<S: Serializer>(address: &Address, serializer: S) -> Result<S::Ok, S::Error> {
        AddressFields {
            area: address.area,
            db_number: address.db_number,
            byte_address: address.byte_address,
            bit_index: address.bit_index,
            transport_size: address.transport_size,
        }
        .serialize(serializer)
    }

    /// Untrusted serialized runtime addresses must pass native admission.
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Address, D::Error> {
        let fields = AddressFields::deserialize(deserializer)?;
        let address = Address {
            area: fields.area,
            db_number: fields.db_number,
            byte_address: fields.byte_address,
            bit_index: fields.bit_index,
            transport_size: fields.transport_size,
        };
        Variable::try_from(&address).map_err(DeserializeError::custom)?;
        Ok(address)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/retained_point.rs"]
mod retained_point;
