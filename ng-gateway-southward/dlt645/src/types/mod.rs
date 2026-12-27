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
use ng_proto_dlt645::{address::Address, control::Version, di::Di, request::Security};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_repr::{Deserialize_repr, Serialize_repr};
use std::{str as std_str, sync::Arc};
use tokio_serial::{DataBits as TokioSerialDataBits, Parity, StopBits as TokioSerialStopBits};

/// DL/T 645 protocol version enumeration.
///
/// This enum allows the driver to adapt behavior for different versions of the
/// DL/T 645 standard (e.g., control codes and DI semantics).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(i16)]
pub enum Dl645Version {
    /// Legacy DL/T 645-1997.
    V1997 = 1997,
    /// Widely deployed DL/T 645-2007.
    V2007 = 2007,
}

impl From<Dl645Version> for Version {
    fn from(value: Dl645Version) -> Self {
        match value {
            Dl645Version::V1997 => Self::V1997,
            Dl645Version::V2007 => Self::V2007,
        }
    }
}

/// Serial data bits configuration for RS-485 links.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(i16)]
pub enum DataBits {
    Five = 5,
    Six = 6,
    Seven = 7,
    Eight = 8,
}

impl From<DataBits> for TokioSerialDataBits {
    fn from(data_bits: DataBits) -> Self {
        match data_bits {
            DataBits::Five => TokioSerialDataBits::Five,
            DataBits::Six => TokioSerialDataBits::Six,
            DataBits::Seven => TokioSerialDataBits::Seven,
            DataBits::Eight => TokioSerialDataBits::Eight,
        }
    }
}

impl From<&DataBits> for TokioSerialDataBits {
    fn from(data_bits: &DataBits) -> Self {
        match data_bits {
            DataBits::Five => TokioSerialDataBits::Five,
            DataBits::Six => TokioSerialDataBits::Six,
            DataBits::Seven => TokioSerialDataBits::Seven,
            DataBits::Eight => TokioSerialDataBits::Eight,
        }
    }
}

/// Serial stop bits configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(i16)]
pub enum StopBits {
    One = 1,
    Two = 2,
}

impl From<StopBits> for TokioSerialStopBits {
    fn from(stop_bits: StopBits) -> Self {
        match stop_bits {
            StopBits::One => TokioSerialStopBits::One,
            StopBits::Two => TokioSerialStopBits::Two,
        }
    }
}

impl From<&StopBits> for TokioSerialStopBits {
    fn from(stop_bits: &StopBits) -> Self {
        match stop_bits {
            StopBits::One => TokioSerialStopBits::One,
            StopBits::Two => TokioSerialStopBits::Two,
        }
    }
}

/// Serial parity configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(i16)]
pub enum Dl645Parity {
    None = 0,
    Odd = 1,
    Even = 2,
}

impl From<Dl645Parity> for Parity {
    fn from(parity: Dl645Parity) -> Self {
        match parity {
            Dl645Parity::None => Parity::None,
            Dl645Parity::Odd => Parity::Odd,
            Dl645Parity::Even => Parity::Even,
        }
    }
}

impl From<&Dl645Parity> for Parity {
    fn from(parity: &Dl645Parity) -> Self {
        match parity {
            Dl645Parity::None => Parity::None,
            Dl645Parity::Odd => Parity::Odd,
            Dl645Parity::Even => Parity::Even,
        }
    }
}

/// DL/T 645 channel runtime model.
///
/// This struct represents a single DL/T 645 bus (typically one RS-485 line)
/// managed by the gateway. It contains logical settings plus protocol-specific
/// configuration and connection policy.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Dl645Channel {
    pub id: i32,
    pub name: String,
    pub driver_id: i32,
    pub collection_type: CollectionType,
    pub report_type: ReportType,
    pub period: Option<u32>,
    pub status: Status,
    /// Connection policy (timeouts and backoff settings).
    pub connection_policy: ConnectionPolicy,
    /// Protocol-specific channel configuration.
    pub config: Dl645ChannelConfig,
}

/// DL/T 645 connection configuration (serial or TCP).
///
/// This enum allows a single driver implementation to support both native
/// serial (RS-485) and TCP (e.g., serial device servers).
///
/// Serial fields use the metadata/API names `baudRate`, `dataBits` and `stopBits`.
/// Migrate previously stored `baud_rate`, `data_bits` and `stop_bits` keys to
/// those canonical names before loading; the accidental snake_case form has no alias.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    tag = "kind"
)]
pub enum Dl645Connection {
    /// Native serial connection over RS-485.
    Serial {
        /// Serial port path, e.g. `/dev/ttyS0` or `COM1`.
        port: String,
        /// Baud rate (e.g. 2400/4800/9600).
        baud_rate: u32,
        /// Data bits (normally 8).
        data_bits: DataBits,
        /// Stop bits (1 or 2).
        stop_bits: StopBits,
        /// Parity configuration.
        parity: Dl645Parity,
    },
    /// TCP connection to a device or serial server.
    Tcp {
        /// Remote host or IP address.
        host: String,
        /// Remote TCP port.
        port: u16,
    },
}

/// DL/T 645 channel configuration.
///
/// This struct holds physical link and protocol tuning parameters that are
/// deserialized from the channel's `driver_config` JSON.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Dl645ChannelConfig {
    /// Protocol version (1997/2007).
    pub version: Dl645Version,
    /// Underlying connection configuration (serial or TCP).
    pub connection: Dl645Connection,
    /// Maximum physical frames in one original logical response (1..=256).
    #[serde(default = "Dl645ChannelConfig::default_response_frames")]
    pub max_response_frames: usize,
    /// Complete value-byte reservation for one original logical response.
    #[serde(default = "Dl645ChannelConfig::default_response_bytes")]
    pub max_response_bytes: usize,
    /// Cumulative discarded noise bytes across a complete logical exchange.
    #[serde(default = "Dl645ChannelConfig::default_noise_bytes")]
    pub max_noise_bytes: usize,
    /// Count admission includes both active and waiting bus operations.
    #[serde(default = "Dl645ChannelConfig::default_pending_requests")]
    pub max_pending_requests: usize,
    /// Preamble bytes to wake up devices before a real DL/T 645 frame.
    ///
    /// Many meters expect four leading 0xFE bytes; this sequence is safe for
    /// most deployments because 0xFE is explicitly defined as a leading byte
    /// that should be ignored by protocol parsers until the first 0x68.
    /// Configure an empty array to disable preamble sending.
    #[serde(default = "Dl645ChannelConfig::default_wakeup_preamble")]
    pub wakeup_preamble: Vec<u8>,
}

impl Dl645ChannelConfig {
    fn default_response_frames() -> usize {
        8
    }
    fn default_response_bytes() -> usize {
        1600
    }
    fn default_noise_bytes() -> usize {
        1024
    }
    fn default_pending_requests() -> usize {
        32
    }

    /// Default preamble used to wake up DL/T 645 meters before sending frames.
    ///
    /// The standard practice is to send four 0xFE bytes; devices that do not
    /// require a preamble will safely ignore them.
    fn default_wakeup_preamble() -> Vec<u8> {
        vec![0xFE, 0xFE, 0xFE, 0xFE]
    }
}

impl DriverConfig for Dl645ChannelConfig {}

impl RuntimeChannel for Dl645Channel {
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

/// DL/T 645 device runtime model.
///
/// Each device corresponds to a single meter on the bus and is identified by a
/// 6-byte BCD address stored as a human-readable string.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Dl645Device {
    pub id: i32,
    /// Channel ID that owns this device.
    pub channel_id: i32,
    /// Human readable device name.
    pub device_name: String,
    /// Device type or model identifier.
    pub device_type: String,
    /// Device status flag.
    pub status: Status,
    /// 6-byte BCD address stored as string, for example "123456789012".
    #[serde(with = "address_serde")]
    pub address: Address,
    /// Password for protected operations (e.g. write, clear), usually 8 hex digits.
    pub password: String,
    /// Operator code for protected operations (e.g. write, clear), usually 8 hex digits.
    pub operator_code: Option<String>,
}

impl RuntimeDevice for Dl645Device {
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

impl Dl645Device {
    /// Parse the original four-octet credential fields in transmission order.
    pub fn security_params(&self) -> DriverResult<Security> {
        Ok(Security {
            password: Self::parse_security_param(&self.password)?,
            operator: self
                .operator_code
                .as_deref()
                .map(Self::parse_security_param)
                .transpose()?
                .unwrap_or([0; 4]),
        })
    }
    fn parse_security_param(value: &str) -> DriverResult<[u8; 4]> {
        if value.len() != 8 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(DriverError::ConfigurationError(
                "DL/T645 credential requires eight hex digits in native transmission order".into(),
            ));
        }
        let mut bytes = [0; 4];
        for (i, pair) in value.as_bytes().as_chunks::<2>().0.iter().enumerate() {
            let text = std_str::from_utf8(pair).map_err(|_| {
                DriverError::ConfigurationError("invalid DL/T645 credential".into())
            })?;
            bytes[i] = u8::from_str_radix(text, 16).map_err(|_| {
                DriverError::ConfigurationError("invalid DL/T645 credential".into())
            })?;
        }
        Ok(bytes)
    }
}

/// DL/T 645 point runtime model.
///
/// Each point is mapped to a DI (data identifier) of the meter. The DI is stored
/// as a numeric value (parsed once from configuration) and interpreted by the
/// driver when building frames.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Dl645Point {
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
    /// 4-byte DI encoded as a numeric value parsed from hex, such as 0x00010000.
    pub di: u32,
    /// Optional number of decimal places for BCD values.
    pub decimals: Option<u8>,
    /// Exact native BCD width; required for numeric writes and optional read qualification.
    #[serde(default)]
    pub bcd_bytes: Option<u8>,
    /// Native sign bit is independent of a floating gateway representation.
    #[serde(default)]
    pub bcd_signed: bool,
}

impl RuntimePoint for Dl645Point {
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

/// DL/T 645 function codes used at configuration and action parameter level.
///
/// This enum mirrors the low 5-bit function field (D0..D4) of the DL/T 645
/// control word, but is intentionally kept free of the `Unknown` variant so
/// that it can be serialized and deserialized using `serde` in a stable way.
/// For on-wire parsing and handling of unknown patterns the protocol layer
/// uses edition-qualified `ng_proto_dlt645::control::Function` identities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(i16)]
pub enum Dl645FunctionCode {
    /// 00000: Reserved.
    Reserved = 0b00000,
    /// 01000: Broadcast time synchronization.
    BroadcastTimeSync = 0b01000,
    /// 10001: Read data.
    ReadData = 0b10001,
    /// 10010: Read subsequent data.
    ReadNextData = 0b10010,
    /// 10011: Read communication address.
    ReadAddress = 0b10011,
    /// 10100: Write data.
    WriteData = 0b10100,
    /// 10101: Write communication address.
    WriteAddress = 0b10101,
    /// 10110: Freeze command.
    Freeze = 0b10110,
    /// 10111: Update baud rate.
    UpdateBaudRate = 0b10111,
    /// 11000: Modify password.
    ModifyPassword = 0b11000,
    /// 11001: Maximum demand clear.
    ClearMaxDemand = 0b11001,
    /// 11010: Meter clear.
    ClearMeter = 0b11010,
    /// 11011: Event clear.
    ClearEvents = 0b11011,
}

impl TryFrom<u8> for Dl645FunctionCode {
    type Error = DriverError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0b00000 => Ok(Dl645FunctionCode::Reserved),
            0b01000 => Ok(Dl645FunctionCode::BroadcastTimeSync),
            0b10001 => Ok(Dl645FunctionCode::ReadData),
            0b10010 => Ok(Dl645FunctionCode::ReadNextData),
            0b10011 => Ok(Dl645FunctionCode::ReadAddress),
            0b10100 => Ok(Dl645FunctionCode::WriteData),
            0b10101 => Ok(Dl645FunctionCode::WriteAddress),
            0b10110 => Ok(Dl645FunctionCode::Freeze),
            0b10111 => Ok(Dl645FunctionCode::UpdateBaudRate),
            0b11000 => Ok(Dl645FunctionCode::ModifyPassword),
            0b11001 => Ok(Dl645FunctionCode::ClearMaxDemand),
            0b11010 => Ok(Dl645FunctionCode::ClearMeter),
            0b11011 => Ok(Dl645FunctionCode::ClearEvents),
            _ => Err(DriverError::ConfigurationError(format!(
                "Invalid function code: {value}"
            ))),
        }
    }
}

/// DL/T 645 parameter model used for driver actions.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Dl645Parameter {
    pub name: String,
    pub key: String,
    pub data_type: DataType,
    pub required: bool,
    pub default_value: Option<Value>,
    pub max_value: Option<f64>,
    pub min_value: Option<f64>,
    #[serde(default)]
    pub transform: Transform,
    /// Optional number of decimal places for BCD-encoded numeric parameters.
    ///
    /// When present, this value controls how floating point and integer
    /// parameters are scaled during BCD encoding for DL/T 645 actions.
    /// If omitted, the codec falls back to a type-specific default.
    #[serde(default = "Dl645Parameter::default_decimals")]
    pub decimals: Option<u8>,
    /// Exact native BCD width; required for numeric writes and optional read qualification.
    #[serde(default)]
    pub bcd_bytes: Option<u8>,
    /// Native sign bit is independent of a floating gateway representation.
    #[serde(default)]
    pub bcd_signed: bool,
    /// DL/T 645 function code associated with this parameter.
    ///
    /// This value is deserialized directly from configuration using a
    /// numeric representation, similar to the `ModbusFunctionCode` used
    /// by the Modbus driver. It represents the low 5-bit function code
    /// encoded in the DL/T 645 control word.
    pub function_code: Dl645FunctionCode,
    /// Optional data identifier associated with this parameter.
    ///
    /// For classic "write data" style commands this field carries the DI
    /// (data identifier) that determines which register or energy value is
    /// addressed by the operation. For commands that do not rely on DI
    /// (such as broadcast time synchronization or clear meter commands),
    /// this field is left as `None`.
    pub di: Option<u32>,
}

impl Dl645Parameter {
    /// Default number of decimal places for BCD-encoded numeric parameters.
    fn default_decimals() -> Option<u8> {
        Some(3)
    }
}

impl RuntimeParameter for Dl645Parameter {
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

/// DL/T 645 action runtime model.
#[derive(Debug, Clone)]
pub struct Dl645Action {
    pub id: i32,
    pub device_id: i32,
    pub name: String,
    pub command: String,
    pub input_parameters: Vec<Arc<dyn RuntimeParameter>>,
}

impl RuntimeAction for Dl645Action {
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

/// Internal helper for parsing DI values from configuration.
pub fn parse_di_from_config(config: &Value) -> DriverResult<u32> {
    let di_value =
        config
            .get("di")
            .and_then(|v| v.as_str())
            .ok_or(DriverError::ConfigurationError(
                "DI is required for DL/T 645 point or parameter".to_string(),
            ))?;

    di_value.parse::<Di>().map(|di| di.0).map_err(|_| {
        DriverError::ConfigurationError(format!(
            "Invalid DL/T 645 DI in configuration: {}",
            di_value
        ))
    })
}

mod address_serde {
    use ng_proto_dlt645::address::Address;
    use serde::{de::Error as DeserializeError, Deserialize, Deserializer, Serialize, Serializer};
    pub fn serialize<S: Serializer>(address: &Address, serializer: S) -> Result<S::Ok, S::Error> {
        address.bytes().serialize(serializer)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Address, D::Error> {
        Address::try_from(<[u8; 6]>::deserialize(deserializer)?).map_err(DeserializeError::custom)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/types.rs"]
mod tests;
