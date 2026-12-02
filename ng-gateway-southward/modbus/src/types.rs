use ng_gateway_models::value::data_type::DataType;
use ng_gateway_sdk::{
    error::DriverError,
    southward::{
        model::ConnectionPolicy,
        types::{AccessMode, CollectionType, DataPointType, ReportType, Status},
        DriverConfig, RuntimeAction, RuntimeChannel, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    transform::Transform,
};
use serde::{Deserialize, Serialize};
use serde_repr::{Deserialize_repr, Serialize_repr};
use std::sync::Arc;

/// Modbus channel
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModbusChannel {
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
    pub config: ModbusChannelConfig,
}

/// Modbus channel configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModbusChannelConfig {
    /// Connection settings based on processor type
    pub connection: ModbusConnection,
    /// Byte order (endianness)
    pub byte_order: Endianness,
    /// Word order
    pub word_order: Endianness,
    /// Maximum register PDU quantity (0x03/0x04), strictly within 1..=125.
    #[serde(default = "ModbusChannelConfig::default_max_batch_registers")]
    pub max_batch_registers: u16,
    /// Maximum address gap for coalescing register reads (0x03/0x04).
    #[serde(default = "ModbusChannelConfig::default_max_gap_registers")]
    pub max_gap_registers: u16,
    /// Maximum bit PDU quantity (0x01/0x02), strictly within 1..=2000.
    #[serde(default = "ModbusChannelConfig::default_max_batch_bits")]
    pub max_batch_bits: u16,
    /// Maximum address gap for coalescing bit reads (0x01/0x02).
    #[serde(default = "ModbusChannelConfig::default_max_gap_bits")]
    pub max_gap_bits: u16,
    /// Bound all logical fields before native planning or I/O.
    #[serde(default = "ModbusChannelConfig::default_planning_inputs")]
    pub max_planning_inputs: usize,
    /// Bound PDU-to-logical-field references for aliases and split records.
    #[serde(default = "ModbusChannelConfig::default_planning_references")]
    pub max_planning_references: usize,
    /// Bound the complete decoded native result before SDK projection.
    #[serde(default = "ModbusChannelConfig::default_collection_bytes")]
    pub max_collection_bytes: usize,
    /// Active plus waiting native operations per actual connection/bus owner.
    #[serde(default = "ModbusChannelConfig::default_pending_operations")]
    pub max_pending_operations: usize,
    /// Bound queued plus active native plans and complete logical value reservations.
    #[serde(default = "ModbusChannelConfig::default_pending_bytes")]
    pub max_pending_bytes: usize,
}

impl ModbusChannelConfig {
    /// Validate original PDU and explicit native planning budgets before any connection I/O.
    pub fn validate(&self) -> ng_gateway_sdk::error::DriverResult<()> {
        if self.max_pending_operations == 0
            || self.max_pending_operations > tokio::sync::Semaphore::MAX_PERMITS
        {
            return Err(DriverError::ConfigurationError(
                "invalid Modbus pending operation capacity".into(),
            ));
        }
        if self.max_pending_bytes < 260
            || self.max_pending_bytes > u32::MAX as usize
            || self.max_pending_bytes > tokio::sync::Semaphore::MAX_PERMITS
        {
            return Err(DriverError::ConfigurationError(
                "invalid Modbus pending native byte capacity".into(),
            ));
        }
        match &self.connection {
            ModbusConnection::Rtu { port, .. }
                if port.is_empty() || port.as_bytes().contains(&0) =>
            {
                return Err(DriverError::ConfigurationError(
                    "Modbus RTU port must be nonempty and contain no NUL bytes".into(),
                ));
            }
            ModbusConnection::Rtu {
                parity, stop_bits, ..
            } if (*parity == Parity::None && *stop_bits != StopBits::Two)
                || (*parity != Parity::None && *stop_bits != StopBits::One) =>
            {
                return Err(DriverError::ConfigurationError(
                    "standard Modbus RTU requires eight data bits, parity plus one stop bit or no parity plus two stop bits".into(),
                ));
            }
            ModbusConnection::Tcp { host, port }
                if *port == 0 || host.trim().is_empty() || host.trim() != host =>
            {
                return Err(DriverError::ConfigurationError(
                    "Modbus TCP host and port must be nonempty and canonical".into(),
                ))
            }
            ModbusConnection::Rtu {
                baud_rate,
                data_bits,
                ..
            } if *baud_rate == 0 || *data_bits != DataBits::Eight => {
                return Err(DriverError::ConfigurationError(
                    "Modbus RTU requires a nonzero baud rate and eight data bits".into(),
                ))
            }
            _ => {}
        }
        if let ModbusConnection::Tcp { host, port } = &self.connection {
            ng_gateway_southward_transport::tcp::Endpoint::try_from((host.as_str(), *port))
                .map_err(DriverError::from)?;
        }
        crate::planner::Limits {
            registers: self.max_batch_registers,
            bits: self.max_batch_bits,
            register_gap: self.max_gap_registers,
            bit_gap: self.max_gap_bits,
            inputs: self.max_planning_inputs,
            references: self.max_planning_references,
            value_bytes: self.max_collection_bytes,
        }
        .validate()
        .map_err(|error| DriverError::ConfigurationError(error.to_string()))
    }

    /// Default value for register batch size (best practice: 120, protocol limit: 125).
    fn default_max_batch_registers() -> u16 {
        120
    }

    /// Default maximum unbound register gap: 8 addresses.
    fn default_max_gap_registers() -> u16 {
        8
    }

    /// Default bit PDU quantity: 2000.
    fn default_max_batch_bits() -> u16 {
        2000
    }

    /// Default maximum unbound bit gap: 500 addresses.
    fn default_max_gap_bits() -> u16 {
        500
    }

    fn default_planning_inputs() -> usize {
        4096
    }
    fn default_planning_references() -> usize {
        65536
    }
    fn default_collection_bytes() -> usize {
        16 * 1024 * 1024
    }
    fn default_pending_operations() -> usize {
        32
    }
    fn default_pending_bytes() -> usize {
        32 * 1024 * 1024
    }
}

impl DriverConfig for ModbusChannelConfig {}

impl RuntimeChannel for ModbusChannel {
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

/// Modbus-specific device
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModbusDevice {
    pub id: i32,
    /// Channel ID
    pub channel_id: i32,
    /// Device Name
    pub device_name: String,
    /// Device Type
    pub device_type: String,
    /// Status
    pub status: Status,
    /// Slave ID
    pub slave_id: u8,
}

impl RuntimeDevice for ModbusDevice {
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

/// Modbus-specific point
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModbusPoint {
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
    pub function_code: ModbusFunctionCode,
    pub address: u16,
    pub quantity: u16,
}

impl RuntimePoint for ModbusPoint {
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

    fn retained_backing_bytes(&self) -> Option<usize> {
        self.name
            .capacity()
            .checked_add(self.key.capacity())?
            .checked_add(self.unit.as_ref().map_or(0, String::capacity))
    }
}

impl ModbusPoint {
    /// Admit the full configured field and access mode before native planning or I/O.
    pub(crate) fn validate(&self) -> ng_gateway_sdk::error::DriverResult<()> {
        let function = crate::planner::Function::try_from(self.function_code)?;
        crate::planner::Input {
            function,
            address: self.address,
            quantity: self.quantity,
        }
        .end()
        .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
        match function {
            crate::planner::Function::Coils | crate::planner::Function::DiscreteInputs => {
                if self.quantity != 1 || self.data_type != DataType::Boolean {
                    return Err(DriverError::ConfigurationError(
                        "Modbus scalar bit point requires Boolean quantity=1".into(),
                    ));
                }
            }
            _ => crate::value_codec::validate(self.data_type, self.quantity)?,
        }
        if matches!(self.access_mode, AccessMode::Write | AccessMode::ReadWrite)
            && matches!(
                function,
                crate::planner::Function::DiscreteInputs | crate::planner::Function::InputRegisters
            )
        {
            return Err(DriverError::ConfigurationError(
                "Modbus input memory cannot have write access".into(),
            ));
        }
        if matches!(self.access_mode, AccessMode::Write | AccessMode::ReadWrite)
            && function == crate::planner::Function::HoldingRegisters
            && self.quantity > 123
        {
            return Err(DriverError::ConfigurationError(
                "Modbus writable point exceeds one complete write PDU".into(),
            ));
        }
        let logical = self.logical_data_type();
        if !logical.is_numeric()
            && (logical != self.data_type || !self.transform.is_identity_numeric())
        {
            return Err(DriverError::ConfigurationError(
                "Modbus nonnumeric point requires identity wire/logical projection".into(),
            ));
        }
        if logical == DataType::Int128 && !self.transform.is_identity_numeric() {
            return Err(DriverError::ConfigurationError(
                "Modbus Int128 logical projection requires an identity numeric transform".into(),
            ));
        }
        Ok(())
    }
}

/// Modbus-specific parameter
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModbusParameter {
    pub name: String,
    pub key: String,
    pub data_type: DataType,
    pub required: bool,
    pub default_value: Option<serde_json::Value>,
    pub max_value: Option<f64>,
    pub min_value: Option<f64>,
    #[serde(default)]
    pub transform: Transform,
    pub function_code: ModbusFunctionCode,
    pub address: u16,
    pub quantity: u16,
}

impl RuntimeParameter for ModbusParameter {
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

impl ModbusParameter {
    /// Admit an entire action parameter without changing its declared quantity or function.
    pub(crate) fn validate(&self) -> ng_gateway_sdk::error::DriverResult<()> {
        let maximum = match self.function_code {
            ModbusFunctionCode::WriteSingleCoil | ModbusFunctionCode::WriteSingleRegister => 1,
            ModbusFunctionCode::WriteMultipleCoils => 1968,
            ModbusFunctionCode::WriteMultipleRegisters => 123,
            _ => {
                return Err(DriverError::ConfigurationError(
                    "Modbus action requires a write function".into(),
                ))
            }
        };
        if self.quantity == 0
            || self.quantity > maximum
            || u32::from(self.address) + u32::from(self.quantity) > 65536
        {
            return Err(DriverError::ConfigurationError(
                "Modbus action span exceeds original PDU limits".into(),
            ));
        }
        if matches!(
            self.function_code,
            ModbusFunctionCode::WriteSingleCoil | ModbusFunctionCode::WriteMultipleCoils
        ) {
            if self.data_type != DataType::Boolean {
                return Err(DriverError::ConfigurationError(
                    "Modbus coil parameter requires Boolean".into(),
                ));
            }
        } else {
            crate::value_codec::validate(self.data_type, self.quantity)?;
        }
        Ok(())
    }
}

/// Modbus-specific action
#[derive(Debug, Clone)]
pub struct ModbusAction {
    pub id: i32,
    pub device_id: i32,
    pub name: String,
    pub command: String,
    pub input_parameters: Vec<Arc<dyn RuntimeParameter>>,
}

impl RuntimeAction for ModbusAction {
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

/// Modbus connection configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    tag = "kind",
    deny_unknown_fields
)]
pub enum ModbusConnection {
    Tcp {
        host: String,
        port: u16,
    },
    Rtu {
        port: String,
        baud_rate: u32,
        data_bits: DataBits,
        stop_bits: StopBits,
        parity: Parity,
    },
}

/// Serial communication settings
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(i16)]
pub enum DataBits {
    Five = 5,
    Six = 6,
    Seven = 7,
    Eight = 8,
}

impl From<DataBits> for tokio_serial::DataBits {
    fn from(data_bits: DataBits) -> Self {
        match data_bits {
            DataBits::Five => tokio_serial::DataBits::Five,
            DataBits::Six => tokio_serial::DataBits::Six,
            DataBits::Seven => tokio_serial::DataBits::Seven,
            DataBits::Eight => tokio_serial::DataBits::Eight,
        }
    }
}

impl From<&DataBits> for tokio_serial::DataBits {
    fn from(data_bits: &DataBits) -> Self {
        match data_bits {
            DataBits::Five => tokio_serial::DataBits::Five,
            DataBits::Six => tokio_serial::DataBits::Six,
            DataBits::Seven => tokio_serial::DataBits::Seven,
            DataBits::Eight => tokio_serial::DataBits::Eight,
        }
    }
}

/// Serial stop bits
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(i16)]
pub enum StopBits {
    One = 1,
    Two = 2,
}

impl From<StopBits> for tokio_serial::StopBits {
    fn from(stop_bits: StopBits) -> Self {
        match stop_bits {
            StopBits::One => tokio_serial::StopBits::One,
            StopBits::Two => tokio_serial::StopBits::Two,
        }
    }
}

impl From<&StopBits> for tokio_serial::StopBits {
    fn from(stop_bits: &StopBits) -> Self {
        match stop_bits {
            StopBits::One => tokio_serial::StopBits::One,
            StopBits::Two => tokio_serial::StopBits::Two,
        }
    }
}

/// Serial parity settings
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(i16)]
pub enum Parity {
    None = 0,
    Odd = 1,
    Even = 2,
}

impl From<Parity> for tokio_serial::Parity {
    fn from(parity: Parity) -> Self {
        match parity {
            Parity::None => tokio_serial::Parity::None,
            Parity::Odd => tokio_serial::Parity::Odd,
            Parity::Even => tokio_serial::Parity::Even,
        }
    }
}

impl From<&Parity> for tokio_serial::Parity {
    fn from(parity: &Parity) -> Self {
        match parity {
            Parity::None => tokio_serial::Parity::None,
            Parity::Odd => tokio_serial::Parity::Odd,
            Parity::Even => tokio_serial::Parity::Even,
        }
    }
}

/// Byte order (endianness)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(i16)]
pub enum Endianness {
    BigEndian = 0,
    LittleEndian = 1,
}

/// Modbus function codes
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(i16)]
pub enum ModbusFunctionCode {
    /// Read Coils (0x01)
    ReadCoils = 1,
    /// Read Discrete Inputs (0x02)
    ReadDiscreteInputs = 2,
    /// Read Holding Registers (0x03)
    ReadHoldingRegisters = 3,
    /// Read Input Registers (0x04)
    ReadInputRegisters = 4,
    /// Write Single Coil (0x05)
    WriteSingleCoil = 5,
    /// Write Single Register (0x06)
    WriteSingleRegister = 6,
    /// Write Multiple Coils (0x0F)
    WriteMultipleCoils = 15,
    /// Write Multiple Registers (0x10)
    WriteMultipleRegisters = 16,
}

impl From<ModbusFunctionCode> for u8 {
    fn from(function_code: ModbusFunctionCode) -> Self {
        function_code as u8
    }
}

impl From<&ModbusFunctionCode> for u8 {
    fn from(function_code: &ModbusFunctionCode) -> Self {
        *function_code as u8
    }
}

impl TryFrom<u8> for ModbusFunctionCode {
    type Error = DriverError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(ModbusFunctionCode::ReadCoils),
            2 => Ok(ModbusFunctionCode::ReadDiscreteInputs),
            3 => Ok(ModbusFunctionCode::ReadHoldingRegisters),
            4 => Ok(ModbusFunctionCode::ReadInputRegisters),
            5 => Ok(ModbusFunctionCode::WriteSingleCoil),
            6 => Ok(ModbusFunctionCode::WriteSingleRegister),
            15 => Ok(ModbusFunctionCode::WriteMultipleCoils),
            16 => Ok(ModbusFunctionCode::WriteMultipleRegisters),
            _ => Err(DriverError::ConfigurationError(format!(
                "Invalid function code: {value}"
            ))),
        }
    }
}

impl TryFrom<ModbusFunctionCode> for crate::planner::Function {
    type Error = DriverError;
    fn try_from(value: ModbusFunctionCode) -> Result<Self, Self::Error> {
        match value {
            ModbusFunctionCode::ReadCoils => Ok(Self::Coils),
            ModbusFunctionCode::ReadDiscreteInputs => Ok(Self::DiscreteInputs),
            ModbusFunctionCode::ReadHoldingRegisters => Ok(Self::HoldingRegisters),
            ModbusFunctionCode::ReadInputRegisters => Ok(Self::InputRegisters),
            _ => Err(DriverError::ConfigurationError(
                "Modbus point requires an original read address space".into(),
            )),
        }
    }
}

impl From<Endianness> for crate::layout::Order {
    fn from(value: Endianness) -> Self {
        match value {
            Endianness::BigEndian => Self::Big,
            Endianness::LittleEndian => Self::Little,
        }
    }
}
