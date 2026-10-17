//! Native memory formats and original per-item response status.

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Native S7 memory areas, including distinct indexed timer/counter areas.
pub enum Area {
    /// System info of 200 family
    SI200 = 0x03,
    /// System flags of 200 family
    SF200 = 0x05,
    /// Analog inputs of 200 family
    AI200 = 0x06,
    /// Analog outputs of 200 family
    AO200 = 0x07,
    /// Direct peripheral access
    DP = 0x80,
    /// Inputs
    I = 0x81,
    /// Outputs
    O = 0x82,
    /// Merkers
    M = 0x83,
    /// Data Blocks (DB)
    DB = 0x84,
    /// Instance data blocks
    DI = 0x85,
    /// Local data
    L = 0x86,
    /// Unknown yet
    V = 0x87,
    /// Counters
    C = 0x1C,
    /// Timers
    T = 0x1D,
    /// IEC counters of 200 family
    Iecc = 0x1E,
    ///IEC timers of 200 family
    Iecd = 0x1F,
}

impl TryFrom<u8> for Area {
    type Error = ();
    fn try_from(v: u8) -> Result<Self, Self::Error> {
        match v {
            0x03 => Ok(Area::SI200),
            0x05 => Ok(Area::SF200),
            0x06 => Ok(Area::AI200),
            0x07 => Ok(Area::AO200),
            0x80 => Ok(Area::DP),
            0x81 => Ok(Area::I),
            0x82 => Ok(Area::O),
            0x83 => Ok(Area::M),
            0x84 => Ok(Area::DB),
            0x85 => Ok(Area::DI),
            0x86 => Ok(Area::L),
            0x87 => Ok(Area::V),
            0x1C => Ok(Area::C),
            0x1D => Ok(Area::T),
            0x1E => Ok(Area::Iecc),
            0x1F => Ok(Area::Iecd),
            _ => Err(()),
        }
    }
}

/// Native scalar memory formats. Composite formats are accessed as BYTE;
/// the discriminants are local address formats and are not blindly sent on the wire.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScalarType {
    Bit = 0x01,
    Byte = 0x02,
    Char = 0x03,
    Word = 0x04,
    Int = 0x05,
    DWord = 0x06,
    DInt = 0x07,
    Real = 0x08,
    Date = 0x09,
    TimeOfDay = 0x0A,
    Time = 0x0B,
    S5Time = 0x0C,
    DateTime = 0x0F,
    DateTimeLong = 0x10,
    Counter = 0x1C,
    Timer = 0x1D,
    WString = 0xFF,
    String = 0x00,
    IECTimer = 0x1E,
    IECEvent = 0x1F,
    HSCounter = 0x20,
}

impl TryFrom<u8> for ScalarType {
    type Error = ();
    fn try_from(v: u8) -> Result<Self, Self::Error> {
        Ok(match v {
            0x01 => ScalarType::Bit,
            0x02 => ScalarType::Byte,
            0x03 => ScalarType::Char,
            0x04 => ScalarType::Word,
            0x05 => ScalarType::Int,
            0x06 => ScalarType::DWord,
            0x07 => ScalarType::DInt,
            0x08 => ScalarType::Real,
            0x09 => ScalarType::Date,
            0x0A => ScalarType::TimeOfDay,
            0x0B => ScalarType::Time,
            0x0C => ScalarType::S5Time,
            0x0F => ScalarType::DateTime,
            0x10 => ScalarType::DateTimeLong,
            0x1C => ScalarType::Counter,
            0x1D => ScalarType::Timer,
            0x1E => ScalarType::IECTimer,
            0x1F => ScalarType::IECEvent,
            0x20 => ScalarType::HSCounter,
            0x00 => ScalarType::String,
            0xFF => ScalarType::WString,
            _ => Err(())?,
        })
    }
}

impl ScalarType {
    /// Return the default number of bytes per element for this transport size.
    ///
    /// Notes
    /// - Bit is treated as 1 byte here as a safe upper bound when planning/fragmenting.
    /// - String/WString represent full envelope sizes when addressed via S7Any on wire:
    ///   STRING: 256 bytes ([max: u8][len: u8] + 254 payload)
    ///   WSTRING: 512 bytes ([max: u16][len: u16] + 254*2 payload)
    /// - DTL is a twelve-octet memory structure, accessed as BYTE on the wire.
    pub fn element_bytes(self) -> usize {
        match self {
            ScalarType::Bit => 1,
            ScalarType::Byte | ScalarType::Char => 1,
            ScalarType::Word
            | ScalarType::Int
            | ScalarType::Date
            | ScalarType::S5Time
            | ScalarType::Counter
            | ScalarType::Timer
            | ScalarType::IECTimer
            | ScalarType::IECEvent => 2,
            ScalarType::DateTimeLong => 12,
            ScalarType::String => 256,
            ScalarType::WString => 512,
            ScalarType::DWord
            | ScalarType::DInt
            | ScalarType::Real
            | ScalarType::TimeOfDay
            | ScalarType::Time
            | ScalarType::HSCounter => 4,
            ScalarType::DateTime => 8,
        }
    }
}

/// Return code present in AckData data items
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReturnCode {
    Reserved = 0x00,
    Success = 0xFF,
    HardwareFault = 0x01,
    AccessDenied = 0x03,
    AddressOutOfRange = 0x05,
    DataTypeNotSupported = 0x06,
    DataTypeInconsistent = 0x07,
    ObjectDoesNotExist = 0x0A,
    ObjectNotAvailable = 0x0B,
    Unknown(u8),
}

impl TryFrom<u8> for ReturnCode {
    type Error = ();
    fn try_from(v: u8) -> Result<Self, Self::Error> {
        Ok(match v {
            0x00 => ReturnCode::Reserved,
            0xFF => ReturnCode::Success,
            0x01 => ReturnCode::HardwareFault,
            0x03 => ReturnCode::AccessDenied,
            0x05 => ReturnCode::AddressOutOfRange,
            0x06 => ReturnCode::DataTypeNotSupported,
            0x07 => ReturnCode::DataTypeInconsistent,
            0x0A => ReturnCode::ObjectDoesNotExist,
            0x0B => ReturnCode::ObjectNotAvailable,
            other => ReturnCode::Unknown(other),
        })
    }
}

impl From<ReturnCode> for u8 {
    fn from(value: ReturnCode) -> Self {
        match value {
            ReturnCode::Reserved => 0x00,
            ReturnCode::Success => 0xFF,
            ReturnCode::HardwareFault => 0x01,
            ReturnCode::AccessDenied => 0x03,
            ReturnCode::AddressOutOfRange => 0x05,
            ReturnCode::DataTypeNotSupported => 0x06,
            ReturnCode::DataTypeInconsistent => 0x07,
            ReturnCode::ObjectDoesNotExist => 0x0A,
            ReturnCode::ObjectNotAvailable => 0x0B,
            ReturnCode::Unknown(v) => v,
        }
    }
}
