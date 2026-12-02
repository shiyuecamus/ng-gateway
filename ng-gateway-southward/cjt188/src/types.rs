//! Typed gateway configuration; all wire facts are owned by ng-proto-cjt188.

use ng_gateway_models::value::data_type::DataType;
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{
        model::ConnectionPolicy,
        types::{AccessMode, CollectionType, DataPointType, ReportType, Status},
        DriverConfig, RuntimeChannel, RuntimeDevice, RuntimePoint,
    },
    transform::Transform,
};
use ng_proto_cjt188::identity::{Address, MeterType, Profile};
use serde::{Deserialize, Serialize};
use serde_repr::{Deserialize_repr, Serialize_repr};
use std::time::Duration;

/// Explicitly qualified plaintext protocol profile; existing configurations must select one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Cjt188Profile {
    /// CJ/T 188-2004 unencrypted exchange.
    Standard2004,
    /// Original 2018 record and low-first identifier convention.
    Standard2018,
    /// Manufacturer-qualified Yidu optical water meter V1.2.
    YiduWaterV12,
}
impl From<Cjt188Profile> for Profile {
    fn from(profile: Cjt188Profile) -> Self {
        match profile {
            Cjt188Profile::Standard2004 => Self::Standard2004,
            Cjt188Profile::Standard2018 => Self::Standard2018,
            Cjt188Profile::YiduWaterV12 => Self::YiduWaterV12,
        }
    }
}

// --- Configuration Structures ---

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr, Default)]
#[repr(u8)]
pub enum SerialDataBits {
    Five = 5,
    Six = 6,
    Seven = 7,
    #[default]
    Eight = 8,
}

impl From<SerialDataBits> for tokio_serial::DataBits {
    fn from(bits: SerialDataBits) -> Self {
        match bits {
            SerialDataBits::Five => tokio_serial::DataBits::Five,
            SerialDataBits::Six => tokio_serial::DataBits::Six,
            SerialDataBits::Seven => tokio_serial::DataBits::Seven,
            SerialDataBits::Eight => tokio_serial::DataBits::Eight,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr, Default)]
#[repr(u8)]
pub enum SerialStopBits {
    #[default]
    One = 1,
    Two = 2,
}

impl From<SerialStopBits> for tokio_serial::StopBits {
    fn from(bits: SerialStopBits) -> Self {
        match bits {
            SerialStopBits::One => tokio_serial::StopBits::One,
            SerialStopBits::Two => tokio_serial::StopBits::Two,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SerialParity {
    None,
    Odd,
    #[default]
    Even,
}

impl From<SerialParity> for tokio_serial::Parity {
    fn from(parity: SerialParity) -> Self {
        match parity {
            SerialParity::None => tokio_serial::Parity::None,
            SerialParity::Odd => tokio_serial::Parity::Odd,
            SerialParity::Even => tokio_serial::Parity::Even,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum Cjt188Connection {
    Serial {
        port: String,
        #[serde(rename = "baudRate")]
        baud_rate: u32,
        #[serde(default)]
        #[serde(rename = "dataBits")]
        data_bits: SerialDataBits,
        #[serde(default)]
        #[serde(rename = "stopBits")]
        stop_bits: SerialStopBits,
        #[serde(default)]
        parity: SerialParity,
    },
    Tcp {
        host: String,
        port: u16,
    },
}

/// Complete bounded channel configuration, validated before transport creation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Cjt188ChannelConfig {
    /// Explicit standard or independently documented manufacturer profile.
    pub profile: Cjt188Profile,
    /// Connector-owned serial or TCP endpoint.
    pub connection: Cjt188Connection,
    /// Two to four FEH octets. An omitted wakeup is valid only outside Standard2004.
    #[serde(default = "Cjt188ChannelConfig::default_wakeup_preamble")]
    pub wakeup_preamble: Vec<u8>,
    /// Minimum line idle interval; does not renew an operation deadline.
    #[serde(default = "Cjt188ChannelConfig::default_idle_ms")]
    pub idle_ms: u64,
    /// Maximum active plus waiting requests on the original bus.
    #[serde(default = "Cjt188ChannelConfig::default_pending")]
    pub max_pending_requests: usize,
    /// Maximum discarded noise bytes per original communication.
    #[serde(default = "Cjt188ChannelConfig::default_noise")]
    pub max_noise_bytes: usize,
    /// Explicit meter-local UTC offset; absence leaves source time unknown.
    #[serde(default)]
    pub source_utc_offset_minutes: Option<i16>,
}
impl Cjt188ChannelConfig {
    fn default_wakeup_preamble() -> Vec<u8> {
        vec![0xfe; 4]
    }
    fn default_idle_ms() -> u64 {
        30
    }
    fn default_pending() -> usize {
        32
    }
    fn default_noise() -> usize {
        1024
    }
    /// Validate all transport/profile/time budgets without performing I/O.
    pub fn validate(&self) -> DriverResult<()> {
        crate::bus::Config::from(self)
            .validate()
            .map_err(DriverError::from)?;
        if self.profile == Cjt188Profile::Standard2004 && self.wakeup_preamble.is_empty() {
            return Err(DriverError::ConfigurationError(
                "CJ/T188-2004 requires two to four FEH preamble octets".into(),
            ));
        }
        if self
            .source_utc_offset_minutes
            .is_some_and(|value| !(-1439..=1439).contains(&value))
        {
            return Err(DriverError::ConfigurationError(
                "CJ/T188 source UTC offset exceeds one day".into(),
            ));
        }
        if let Cjt188Connection::Serial {
            baud_rate,
            data_bits,
            stop_bits,
            parity,
            ..
        } = &self.connection
        {
            if ![300, 600, 1200, 2400, 4800, 9600].contains(baud_rate)
                || *data_bits != SerialDataBits::Eight
                || *stop_bits != SerialStopBits::One
                || *parity != SerialParity::Even
            {
                return Err(DriverError::ConfigurationError(
                    "CJ/T188 serial requires a standard baud rate and 8E1".into(),
                ));
            }
        }
        Ok(())
    }
}
impl From<&Cjt188ChannelConfig> for crate::bus::Config {
    fn from(config: &Cjt188ChannelConfig) -> Self {
        Self {
            wakeup_preamble: config.wakeup_preamble.clone(),
            idle: Duration::from_millis(config.idle_ms),
            noise_bytes: config.max_noise_bytes,
            pending_requests: config.max_pending_requests,
        }
    }
}

impl DriverConfig for Cjt188ChannelConfig {}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cjt188Channel {
    pub id: i32,
    pub name: String,
    pub driver_id: i32,
    pub collection_type: CollectionType,
    pub report_type: ReportType,
    pub period: Option<u32>,
    pub status: Status,
    pub connection_policy: ConnectionPolicy,
    pub config: Cjt188ChannelConfig,
}

impl RuntimeChannel for Cjt188Channel {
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

// --- Device ---

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Cjt188Device {
    pub id: i32,
    pub channel_id: i32,
    pub device_name: String,
    pub device_type: String,
    pub status: Status,
    /// CJ/T 188 meter type (T field).
    ///
    /// This value is encoded into each request frame and can also be used
    /// to interpret certain payload units.
    #[serde(with = "meter_type_serde")]
    pub meter_type: MeterType,
    /// CJ/T 188 address field (A0..A6).
    ///
    /// Format: **14 decimal digits** string representing `A6..A0` bytes (high address first, user-friendly).
    /// The protocol wire format is still `A0..A6` (low byte first) as required by the standard.
    pub address: String,
}

impl Cjt188Device {
    /// Parse and validate a native unicast BCD address before any request is sent.
    pub fn address_struct(&self) -> DriverResult<Address> {
        let address: Address =
            self.address
                .parse()
                .map_err(|error: ng_proto_cjt188::error::Error| {
                    DriverError::ConfigurationError(error.to_string())
                })?;
        Ok(address)
    }
}

impl RuntimeDevice for Cjt188Device {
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

// --- Point ---

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Cjt188Point {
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

    /// Data Identifier (DI) to read for this point
    ///
    /// The 16-bit DI value (e.g., 0x901F for full meter reading)
    pub di: u16,

    /// Field key within the DI response (REQUIRED)
    ///
    /// Specifies which field to extract from the DI response.
    /// Must match a field key defined in the DI's response schema.
    /// This is a MANDATORY field - no default or fallback behavior.
    ///
    /// # Examples
    /// - di=0x901F, field_key="current_flow"
    ///   -> Extract only "current_flow" value from 901F response
    ///
    /// # Common field keys
    /// - "current_flow": Current cumulative flow
    /// - "settlement_flow": Settlement date flow
    /// - "datetime": Real-time timestamp (7 bytes BCD)
    /// - "status": Status bytes (2 bytes with bit flags)
    ///
    /// # Error Handling
    /// If the specified field_key does not exist in the schema:
    /// - The complete topology is rejected before transport I/O.
    /// - No value or source quality is fabricated.
    pub field_key: String,
}

impl RuntimePoint for Cjt188Point {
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

/// Serde is a gateway adapter concern; it does not enter the native protocol crate.
mod meter_type_serde {
    use ng_proto_cjt188::identity::MeterType;
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(value: &MeterType, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u8(u8::from(*value))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<MeterType, D::Error> {
        MeterType::try_from(u8::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}
