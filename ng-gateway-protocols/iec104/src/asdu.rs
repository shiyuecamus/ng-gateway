//! Exact IEC104 application identities; reserved octets never become another supported type.

use crate::command::{Message, Request, MAX_BYTES};
use bytes::{Bytes, BytesMut};
use std::fmt::{Display, Formatter, Result as FmtResult};

/// An unsupported wire identity cannot become an accepted application value.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    /// The identity has no established supported application interpretation.
    #[error("unsupported IEC104 ASDU type identifier {0}")]
    TypeId(u8),
    /// A configured or incremented IOA is outside the complete three-octet domain.
    #[error("IEC104 information object address {0} exceeds 16777215")]
    Address(u32),
    /// A raw or requested VSQ count exceeds the protocol's seven-bit envelope.
    #[error("IEC104 information object count {0} exceeds127")]
    Count(usize),
    /// A cause octet has no established standardized meaning.
    #[error("unsupported IEC104 cause of transmission {0}")]
    Cause(u8),
    /// The complete six-octet identifier is absent or has extra bytes.
    #[error("IEC104 identifier length {0} must be6")]
    Identifier(usize),
    /// A type has no admitted payload layout in this kernel.
    #[error("IEC104 payload layout for {0:?} is unestablished")]
    Layout(TypeId),
    /// The count, sequence encoding or body length disagrees with the exact type layout.
    #[error("IEC104 payload shape disagrees with its identifier")]
    Payload,
    /// Explicit builder addresses cannot be silently replaced by an inferred SQ sequence.
    #[error("IEC104 sequence address is not consecutive")]
    SequenceAddress,
}

/// One complete three-octet IOA; zero remains available for irrelevant system addresses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Address(u32);

impl TryFrom<u32> for Address {
    type Error = Error;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        if value > 0x00ff_ffff {
            return Err(Error::Address(value));
        }
        Ok(Self(value))
    }
}

impl From<Address> for u32 {
    fn from(value: Address) -> Self {
        value.0
    }
}

impl From<[u8; 3]> for Address {
    fn from(value: [u8; 3]) -> Self {
        Self(u32::from_le_bytes([value[0], value[1], value[2], 0]))
    }
}

impl From<Address> for [u8; 3] {
    fn from(value: Address) -> Self {
        let bytes = value.0.to_le_bytes();
        [bytes[0], bytes[1], bytes[2]]
    }
}

impl Address {
    /// The largest address representable by the complete three-octet wire field.
    pub const MAX: Self = Self(0x00ff_ffff);
    /// SQ progression crosses the low16bit boundary without wrapping the complete address.
    pub fn next(self) -> Result<Self, Error> {
        Self::try_from(self.0 + 1)
    }
}

impl std::fmt::Display for Address {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

/// Standard IEC type mnemonics retain their exact one-octet assignments.
#[allow(non_camel_case_types)]
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
#[repr(u8)]
pub enum TypeId {
    M_SP_NA_1 = 1,
    M_SP_TA_1 = 2,
    M_DP_NA_1 = 3,
    M_DP_TA_1 = 4,
    M_ST_NA_1 = 5,
    M_ST_TA_1 = 6,
    M_BO_NA_1 = 7,
    M_BO_TA_1 = 8,
    M_ME_NA_1 = 9,
    M_ME_TA_1 = 10,
    M_ME_NB_1 = 11,
    M_ME_TB_1 = 12,
    M_ME_NC_1 = 13,
    M_ME_TC_1 = 14,
    M_IT_NA_1 = 15,
    M_IT_TA_1 = 16,
    M_EP_TA_1 = 17,
    M_EP_TB_1 = 18,
    M_EP_TC_1 = 19,
    M_PS_NA_1 = 20,
    M_ME_ND_1 = 21,
    M_SP_TB_1 = 30,
    M_DP_TB_1 = 31,
    M_ST_TB_1 = 32,
    M_BO_TB_1 = 33,
    M_ME_TD_1 = 34,
    M_ME_TE_1 = 35,
    M_ME_TF_1 = 36,
    M_IT_TB_1 = 37,
    M_EP_TD_1 = 38,
    M_EP_TE_1 = 39,
    M_EP_TF_1 = 40,
    S_IT_TC_1 = 41,
    C_SC_NA_1 = 45,
    C_DC_NA_1 = 46,
    C_RC_NA_1 = 47,
    C_SE_NA_1 = 48,
    C_SE_NB_1 = 49,
    C_SE_NC_1 = 50,
    C_BO_NA_1 = 51,
    C_SC_TA_1 = 58,
    C_DC_TA_1 = 59,
    C_RC_TA_1 = 60,
    C_SE_TA_1 = 61,
    C_SE_TB_1 = 62,
    C_SE_TC_1 = 63,
    C_BO_TA_1 = 64,
    M_EI_NA_1 = 70,
    S_CH_NA_1 = 81,
    S_RP_NA_1 = 82,
    S_AR_NA_1 = 83,
    S_KR_NA_1 = 84,
    S_KS_NA_1 = 85,
    S_KC_NA_1 = 86,
    S_ER_NA_1 = 87,
    S_US_NA_1 = 90,
    S_UQ_NA_1 = 91,
    S_UR_NA_1 = 92,
    S_UK_NA_1 = 93,
    S_UA_NA_1 = 94,
    S_UC_NA_1 = 95,
    C_IC_NA_1 = 100,
    C_CI_NA_1 = 101,
    C_RD_NA_1 = 102,
    C_CS_NA_1 = 103,
    C_TS_NA_1 = 104,
    C_RP_NA_1 = 105,
    C_CD_NA_1 = 106,
    C_TS_TA_1 = 107,
    P_ME_NA_1 = 110,
    P_ME_NB_1 = 111,
    P_ME_NC_1 = 112,
    P_AC_NA_1 = 113,
    F_FR_NA_1 = 120,
    F_SR_NA_1 = 121,
    F_SC_NA_1 = 122,
    F_LS_NA_1 = 123,
    F_AF_NA_1 = 124,
    F_SG_NA_1 = 125,
    F_DR_TA_1 = 126,
    F_SC_NB_1 = 127,
}

impl TypeId {
    /// Timed process commands require an explicitly supplied CP56Time2a.
    pub fn needs_time(&self) -> bool {
        matches!(
            *self,
            Self::C_SC_TA_1
                | Self::C_DC_TA_1
                | Self::C_RC_TA_1
                | Self::C_BO_TA_1
                | Self::C_SE_TA_1
                | Self::C_SE_TB_1
                | Self::C_SE_TC_1
        )
    }

    /// Map a supported process measurement to its corresponding command identity.
    pub fn map_to_command(&self) -> Option<Self> {
        // A command preserves its exact application identity.
        match *self {
            Self::C_SC_NA_1
            | Self::C_SC_TA_1
            | Self::C_DC_NA_1
            | Self::C_DC_TA_1
            | Self::C_RC_NA_1
            | Self::C_RC_TA_1
            | Self::C_BO_NA_1
            | Self::C_BO_TA_1
            | Self::C_SE_NA_1
            | Self::C_SE_TA_1
            | Self::C_SE_NB_1
            | Self::C_SE_TB_1
            | Self::C_SE_NC_1
            | Self::C_SE_TC_1 => return Some(*self),
            _ => {}
        }

        // Measurement types (M_*) mapped to command types (C_*), per design doc.
        Some(match *self {
            // Single point
            Self::M_SP_NA_1 => Self::C_SC_NA_1,
            Self::M_SP_TA_1 | Self::M_SP_TB_1 => Self::C_SC_TA_1,
            // Double point
            Self::M_DP_NA_1 => Self::C_DC_NA_1,
            Self::M_DP_TA_1 | Self::M_DP_TB_1 => Self::C_DC_TA_1,
            // Step
            Self::M_ST_NA_1 => Self::C_RC_NA_1,
            Self::M_ST_TA_1 | Self::M_ST_TB_1 => Self::C_RC_TA_1,
            // 32-bit bitstring
            Self::M_BO_NA_1 => Self::C_BO_NA_1,
            Self::M_BO_TA_1 | Self::M_BO_TB_1 => Self::C_BO_TA_1,
            // Measurements: Normalized/Scaled/Float
            Self::M_ME_NA_1 | Self::M_ME_ND_1 => Self::C_SE_NA_1,
            Self::M_ME_TA_1 | Self::M_ME_TD_1 => Self::C_SE_TA_1,
            Self::M_ME_NB_1 => Self::C_SE_NB_1,
            Self::M_ME_TB_1 | Self::M_ME_TE_1 => Self::C_SE_TB_1,
            Self::M_ME_NC_1 => Self::C_SE_NC_1,
            Self::M_ME_TC_1 | Self::M_ME_TF_1 => Self::C_SE_TC_1,
            _ => return None,
        })
    }
}

impl TryFrom<u8> for TypeId {
    type Error = Error;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::M_SP_NA_1),
            2 => Ok(Self::M_SP_TA_1),
            3 => Ok(Self::M_DP_NA_1),
            4 => Ok(Self::M_DP_TA_1),
            5 => Ok(Self::M_ST_NA_1),
            6 => Ok(Self::M_ST_TA_1),
            7 => Ok(Self::M_BO_NA_1),
            8 => Ok(Self::M_BO_TA_1),
            9 => Ok(Self::M_ME_NA_1),
            10 => Ok(Self::M_ME_TA_1),
            11 => Ok(Self::M_ME_NB_1),
            12 => Ok(Self::M_ME_TB_1),
            13 => Ok(Self::M_ME_NC_1),
            14 => Ok(Self::M_ME_TC_1),
            15 => Ok(Self::M_IT_NA_1),
            16 => Ok(Self::M_IT_TA_1),
            17 => Ok(Self::M_EP_TA_1),
            18 => Ok(Self::M_EP_TB_1),
            19 => Ok(Self::M_EP_TC_1),
            20 => Ok(Self::M_PS_NA_1),
            21 => Ok(Self::M_ME_ND_1),
            30 => Ok(Self::M_SP_TB_1),
            31 => Ok(Self::M_DP_TB_1),
            32 => Ok(Self::M_ST_TB_1),
            33 => Ok(Self::M_BO_TB_1),
            34 => Ok(Self::M_ME_TD_1),
            35 => Ok(Self::M_ME_TE_1),
            36 => Ok(Self::M_ME_TF_1),
            37 => Ok(Self::M_IT_TB_1),
            38 => Ok(Self::M_EP_TD_1),
            39 => Ok(Self::M_EP_TE_1),
            40 => Ok(Self::M_EP_TF_1),
            41 => Ok(Self::S_IT_TC_1),
            45 => Ok(Self::C_SC_NA_1),
            46 => Ok(Self::C_DC_NA_1),
            47 => Ok(Self::C_RC_NA_1),
            48 => Ok(Self::C_SE_NA_1),
            49 => Ok(Self::C_SE_NB_1),
            50 => Ok(Self::C_SE_NC_1),
            51 => Ok(Self::C_BO_NA_1),
            58 => Ok(Self::C_SC_TA_1),
            59 => Ok(Self::C_DC_TA_1),
            60 => Ok(Self::C_RC_TA_1),
            61 => Ok(Self::C_SE_TA_1),
            62 => Ok(Self::C_SE_TB_1),
            63 => Ok(Self::C_SE_TC_1),
            64 => Ok(Self::C_BO_TA_1),
            70 => Ok(Self::M_EI_NA_1),
            81 => Ok(Self::S_CH_NA_1),
            82 => Ok(Self::S_RP_NA_1),
            83 => Ok(Self::S_AR_NA_1),
            84 => Ok(Self::S_KR_NA_1),
            85 => Ok(Self::S_KS_NA_1),
            86 => Ok(Self::S_KC_NA_1),
            87 => Ok(Self::S_ER_NA_1),
            90 => Ok(Self::S_US_NA_1),
            91 => Ok(Self::S_UQ_NA_1),
            92 => Ok(Self::S_UR_NA_1),
            93 => Ok(Self::S_UK_NA_1),
            94 => Ok(Self::S_UA_NA_1),
            95 => Ok(Self::S_UC_NA_1),
            100 => Ok(Self::C_IC_NA_1),
            101 => Ok(Self::C_CI_NA_1),
            102 => Ok(Self::C_RD_NA_1),
            103 => Ok(Self::C_CS_NA_1),
            104 => Ok(Self::C_TS_NA_1),
            105 => Ok(Self::C_RP_NA_1),
            106 => Ok(Self::C_CD_NA_1),
            107 => Ok(Self::C_TS_TA_1),
            110 => Ok(Self::P_ME_NA_1),
            111 => Ok(Self::P_ME_NB_1),
            112 => Ok(Self::P_ME_NC_1),
            113 => Ok(Self::P_AC_NA_1),
            120 => Ok(Self::F_FR_NA_1),
            121 => Ok(Self::F_SR_NA_1),
            122 => Ok(Self::F_SC_NA_1),
            123 => Ok(Self::F_LS_NA_1),
            124 => Ok(Self::F_AF_NA_1),
            125 => Ok(Self::F_SG_NA_1),
            126 => Ok(Self::F_DR_TA_1),
            127 => Ok(Self::F_SC_NB_1),
            _ => Err(Error::TypeId(value)),
        }
    }
}

impl From<TypeId> for u8 {
    fn from(value: TypeId) -> Self {
        value as u8
    }
}

/// VSQ owns the sequence flag and an exactly bounded information-object count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VariableStructure {
    sequence: bool,
    count: u8,
}

impl TryFrom<(bool, usize)> for VariableStructure {
    type Error = Error;
    fn try_from((sequence, count): (bool, usize)) -> Result<Self, Self::Error> {
        if count > 127 {
            return Err(Error::Count(count));
        }
        Ok(Self {
            sequence,
            count: count as u8,
        })
    }
}
impl From<u8> for VariableStructure {
    fn from(value: u8) -> Self {
        Self {
            sequence: value & 0x80 != 0,
            count: value & 0x7f,
        }
    }
}
impl From<VariableStructure> for u8 {
    fn from(value: VariableStructure) -> Self {
        value.count | if value.sequence { 0x80 } else { 0 }
    }
}
impl VariableStructure {
    /// The complete sequence flag; it does not imply type-specific applicability.
    pub fn sequence(self) -> bool {
        self.sequence
    }
    /// Exact count, before type-specific cardinality validation.
    pub fn count(self) -> usize {
        usize::from(self.count)
    }
}

/// Exact standardized low-six-bit cause identity, excluding unassigned values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Cause {
    Periodic = 1,
    Background = 2,
    Spontaneous = 3,
    Initialized = 4,
    Request = 5,
    Activation = 6,
    ActivationCon = 7,
    Deactivation = 8,
    DeactivationCon = 9,
    ActivationTerm = 10,
    ReturnInfoRemote = 11,
    ReturnInfoLocal = 12,
    FileTransfer = 13,
    Authentication = 14,
    SessionKey = 15,
    UserRoleAndUpdateKey = 16,
    InterrogatedByStation = 20,
    InterrogatedByGroup1 = 21,
    InterrogatedByGroup2 = 22,
    InterrogatedByGroup3 = 23,
    InterrogatedByGroup4 = 24,
    InterrogatedByGroup5 = 25,
    InterrogatedByGroup6 = 26,
    InterrogatedByGroup7 = 27,
    InterrogatedByGroup8 = 28,
    InterrogatedByGroup9 = 29,
    InterrogatedByGroup10 = 30,
    InterrogatedByGroup11 = 31,
    InterrogatedByGroup12 = 32,
    InterrogatedByGroup13 = 33,
    InterrogatedByGroup14 = 34,
    InterrogatedByGroup15 = 35,
    InterrogatedByGroup16 = 36,
    RequestByGeneralCounter = 37,
    RequestByGroup1Counter = 38,
    RequestByGroup2Counter = 39,
    RequestByGroup3Counter = 40,
    RequestByGroup4Counter = 41,
    UnknownTypeId = 44,
    UnknownCOT = 45,
    UnknownCA = 46,
    UnknownIOA = 47,
}
impl TryFrom<u8> for Cause {
    type Error = Error;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Periodic),
            2 => Ok(Self::Background),
            3 => Ok(Self::Spontaneous),
            4 => Ok(Self::Initialized),
            5 => Ok(Self::Request),
            6 => Ok(Self::Activation),
            7 => Ok(Self::ActivationCon),
            8 => Ok(Self::Deactivation),
            9 => Ok(Self::DeactivationCon),
            10 => Ok(Self::ActivationTerm),
            11 => Ok(Self::ReturnInfoRemote),
            12 => Ok(Self::ReturnInfoLocal),
            13 => Ok(Self::FileTransfer),
            14 => Ok(Self::Authentication),
            15 => Ok(Self::SessionKey),
            16 => Ok(Self::UserRoleAndUpdateKey),
            20 => Ok(Self::InterrogatedByStation),
            21 => Ok(Self::InterrogatedByGroup1),
            22 => Ok(Self::InterrogatedByGroup2),
            23 => Ok(Self::InterrogatedByGroup3),
            24 => Ok(Self::InterrogatedByGroup4),
            25 => Ok(Self::InterrogatedByGroup5),
            26 => Ok(Self::InterrogatedByGroup6),
            27 => Ok(Self::InterrogatedByGroup7),
            28 => Ok(Self::InterrogatedByGroup8),
            29 => Ok(Self::InterrogatedByGroup9),
            30 => Ok(Self::InterrogatedByGroup10),
            31 => Ok(Self::InterrogatedByGroup11),
            32 => Ok(Self::InterrogatedByGroup12),
            33 => Ok(Self::InterrogatedByGroup13),
            34 => Ok(Self::InterrogatedByGroup14),
            35 => Ok(Self::InterrogatedByGroup15),
            36 => Ok(Self::InterrogatedByGroup16),
            37 => Ok(Self::RequestByGeneralCounter),
            38 => Ok(Self::RequestByGroup1Counter),
            39 => Ok(Self::RequestByGroup2Counter),
            40 => Ok(Self::RequestByGroup3Counter),
            41 => Ok(Self::RequestByGroup4Counter),
            44 => Ok(Self::UnknownTypeId),
            45 => Ok(Self::UnknownCOT),
            46 => Ok(Self::UnknownCA),
            47 => Ok(Self::UnknownIOA),
            _ => Err(Error::Cause(value)),
        }
    }
}
impl From<Cause> for u8 {
    fn from(value: Cause) -> Self {
        value as u8
    }
}

/// Test and negative confirmation flags are independent of the cause identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transmission {
    pub test: bool,
    pub negative: bool,
    pub cause: Cause,
}
impl TryFrom<u8> for Transmission {
    type Error = Error;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Ok(Self {
            test: value & 0x80 != 0,
            negative: value & 0x40 != 0,
            cause: Cause::try_from(value & 0x3f)?,
        })
    }
}
impl From<Transmission> for u8 {
    fn from(value: Transmission) -> Self {
        u8::from(value.cause)
            | if value.test { 0x80 } else { 0 }
            | if value.negative { 0x40 } else { 0 }
    }
}

/// The one IEC104 identifier envelope contains no transport or SDK ownership.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identifier {
    pub type_id: TypeId,
    pub variable: VariableStructure,
    pub transmission: Transmission,
    pub originator: u8,
    pub common_address: u16,
}
/// Two identification octets, two COT/OA octets and two common-address octets.
pub const IDENTIFIER_BYTES: usize = 6;
impl TryFrom<&[u8]> for Identifier {
    type Error = Error;
    fn try_from(value: &[u8]) -> Result<Self, Self::Error> {
        if value.len() != IDENTIFIER_BYTES {
            return Err(Error::Identifier(value.len()));
        }
        Ok(Self {
            type_id: TypeId::try_from(value[0])?,
            variable: VariableStructure::from(value[1]),
            transmission: Transmission::try_from(value[2])?,
            originator: value[3],
            common_address: u16::from_le_bytes([value[4], value[5]]),
        })
    }
}
impl From<Identifier> for [u8; IDENTIFIER_BYTES] {
    fn from(value: Identifier) -> Self {
        let address = value.common_address.to_le_bytes();
        [
            u8::from(value.type_id),
            u8::from(value.variable),
            u8::from(value.transmission),
            value.originator,
            address[0],
            address[1],
        ]
    }
}
impl std::fmt::Display for Identifier {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for octet in <[u8; IDENTIFIER_BYTES]>::from(*self) {
            write!(formatter, "[{octet:02X}]")?;
        }
        Ok(())
    }
}

impl TypeId {
    /// Exact element width excludes IOA; monitoring formats own their value and time layouts.
    pub fn element_bytes(self) -> Option<usize> {
        if let Ok(format) = crate::monitoring::Format::try_from(self) {
            return Some(format.bytes());
        }
        if let Ok(format) = crate::command::Format::try_from(self) {
            return Some(format.bytes());
        }
        if let Ok(format) = crate::parameter::Format::try_from(self) {
            return Some(format.bytes());
        }
        if let Ok(format) = crate::file::Format::try_from(self) {
            return format.bytes();
        }
        crate::security::Format::try_from(self)
            .ok()
            .map(crate::security::Format::bytes)
    }

    /// Process/system commands and single-object file exchanges cannot carry multiple objects.
    pub fn single_object(self) -> bool {
        matches!(
            self,
            Self::C_SC_NA_1
                | Self::C_DC_NA_1
                | Self::C_RC_NA_1
                | Self::C_SE_NA_1
                | Self::C_SE_NB_1
                | Self::C_SE_NC_1
                | Self::C_BO_NA_1
                | Self::C_SC_TA_1
                | Self::C_DC_TA_1
                | Self::C_RC_TA_1
                | Self::C_SE_TA_1
                | Self::C_SE_TB_1
                | Self::C_SE_TC_1
                | Self::C_BO_TA_1
                | Self::M_EI_NA_1
                | Self::C_IC_NA_1
                | Self::C_CI_NA_1
                | Self::C_RD_NA_1
                | Self::C_CS_NA_1
                | Self::C_TS_NA_1
                | Self::C_RP_NA_1
                | Self::C_CD_NA_1
                | Self::C_TS_TA_1
                | Self::F_FR_NA_1
                | Self::F_SR_NA_1
                | Self::F_SC_NA_1
                | Self::F_LS_NA_1
                | Self::F_AF_NA_1
                | Self::F_SG_NA_1
                | Self::F_SC_NB_1
        )
    }
}

impl Identifier {
    /// Compute the complete admitted payload bound before allocation or output mutation.
    pub fn payload_bytes(self) -> Result<usize, Error> {
        let width = self
            .type_id
            .element_bytes()
            .ok_or(Error::Layout(self.type_id))?;
        let count = self.variable.count();
        if count == 0 || (self.type_id.single_object() && (count != 1 || self.variable.sequence()))
        {
            return Err(Error::Payload);
        }
        let expected = if self.variable.sequence() {
            3 + count * width
        } else {
            count * (3 + width)
        };
        if IDENTIFIER_BYTES + expected > crate::frame::MAX_DATA_BYTES - 4 {
            return Err(Error::Payload);
        }
        Ok(expected)
    }

    /// Validate exact fixed payload bounds before allocation, transport admission or receive ACK.
    pub fn validate_payload(self, payload: &[u8]) -> Result<(), Error> {
        if self.type_id == TypeId::F_SG_NA_1 {
            return crate::file::validate_segment(self, payload);
        }
        let expected = self.payload_bytes()?;
        if payload.len() != expected {
            return Err(Error::Payload);
        }
        if self.variable.sequence() {
            let start = Address::from([payload[0], payload[1], payload[2]]);
            Address::try_from(u32::from(start) + (self.variable.count() as u32 - 1))?;
        }
        Ok(())
    }
}

/// Fully admitted fixed-width bytes have one address iterator shared by all native object families.
#[derive(Clone, Copy, Debug)]
pub struct FixedPayload<'a> {
    identifier: Identifier,
    payload: &'a [u8],
    width: usize,
}

impl<'a> TryFrom<(Identifier, &'a [u8])> for FixedPayload<'a> {
    type Error = Error;
    fn try_from((identifier, payload): (Identifier, &'a [u8])) -> Result<Self, Self::Error> {
        let width = identifier
            .type_id
            .element_bytes()
            .ok_or(Error::Layout(identifier.type_id))?;
        identifier.validate_payload(payload)?;
        Ok(Self {
            identifier,
            payload,
            width,
        })
    }
}

impl FixedPayload<'_> {
    /// Identity remains immutable after the entire layout and terminal SQ address have been proved.
    pub fn identifier(self) -> Identifier {
        self.identifier
    }
}

/// One native element borrows exactly its admitted width, excluding its complete IOA.
#[derive(Clone, Copy, Debug)]
pub struct Element<'a> {
    pub address: Address,
    pub data: &'a [u8],
}

/// No iterator step can discover a truncated body after earlier objects were delivered.
pub struct Elements<'a> {
    message: FixedPayload<'a>,
    index: usize,
    offset: usize,
}

impl<'a> IntoIterator for FixedPayload<'a> {
    type Item = Element<'a>;
    type IntoIter = Elements<'a>;
    fn into_iter(self) -> Self::IntoIter {
        Elements {
            message: self,
            index: 0,
            offset: 0,
        }
    }
}

impl<'a> Iterator for Elements<'a> {
    type Item = Element<'a>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.index == self.message.identifier.variable.count() {
            return None;
        }
        let message = &self.message;
        let address = if message.identifier.variable.sequence() {
            let first = u32::from(Address::from([
                message.payload[0],
                message.payload[1],
                message.payload[2],
            ]));
            let bytes = (first + self.index as u32).to_le_bytes();
            if self.index == 0 {
                self.offset += 3;
            }
            Address::from([bytes[0], bytes[1], bytes[2]])
        } else {
            let bytes = &message.payload[self.offset..self.offset + 3];
            self.offset += 3;
            Address::from([bytes[0], bytes[1], bytes[2]])
        };
        let end = self.offset + message.width;
        let data = &message.payload[self.offset..end];
        self.offset = end;
        self.index += 1;
        Some(Element { address, data })
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.message.identifier.variable.count() - self.index;
        (remaining, Some(remaining))
    }
}
impl ExactSizeIterator for Elements<'_> {}
impl std::iter::FusedIterator for Elements<'_> {}

impl VariableStructure {
    /// Complete explicit address count and SQ continuity are proved before any addresses are omitted.
    pub fn validate_addresses(
        self,
        addresses: impl ExactSizeIterator<Item = Address>,
    ) -> Result<(), Error> {
        if self.count() == 0 || addresses.len() != self.count() {
            return Err(Error::Payload);
        }
        let mut previous = None;
        for address in addresses {
            if self.sequence() {
                if let Some(previous) = previous {
                    if address != Address::next(previous)? {
                        return Err(Error::SequenceAddress);
                    }
                }
            }
            previous = Some(address);
        }
        Ok(())
    }
}

/// Admitted owned ASDU construction from a process/system request preserves both typed causes.
#[derive(Debug, thiserror::Error)]
pub enum OwnedError {
    /// Original native application identity or payload failure.
    #[error(transparent)]
    Asdu(#[from] Error),
    /// Original native process/system request validation failure.
    #[error(transparent)]
    Command(#[from] crate::command::Error),
}

// ASDU format
//       | data unit identification | information object <1..n> |
//
//       | <------------  data unit identification ------------>|
//       | typeID | variable struct | cause  |  common address  |
// bytes |    1   |      1          | [1,2]  |      [1,2]       |
//       | <------------  information object ------------------>|
//       | object address | element set  |  object time scale   |
// bytes |     [1,2,3]    |              |                      |

/// Owned native ASDU bytes may cross a caller queue without depending on its runtime.
#[derive(Debug, Clone)]
pub struct Asdu {
    /// Original native identity, validated with the exact body before encoding.
    pub identifier: Identifier,
    /// Original body bytes, excluding the six-octet identifier.
    pub raw: Bytes,
}

impl Display for Asdu {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        self.identifier.fmt(formatter)?;
        for octet in &self.raw {
            write!(formatter, "[{octet:#04X}]")?;
        }
        Ok(())
    }
}

impl Asdu {
    /// Construct an owned runtime payload only after the canonical layout is fully validated.
    pub fn new(identifier: Identifier, raw: Bytes) -> Result<Self, Error> {
        identifier.validate_payload(&raw)?;
        Ok(Self { identifier, raw })
    }
}

impl TryFrom<Bytes> for Asdu {
    type Error = Error;

    fn try_from(bytes: Bytes) -> Result<Self, Self::Error> {
        let identifier = Identifier::try_from(
            bytes
                .get(..IDENTIFIER_BYTES)
                .ok_or(Error::Identifier(bytes.len()))?,
        )?;
        Self::new(identifier, bytes.slice(IDENTIFIER_BYTES..))
    }
}

impl TryFrom<Request> for Asdu {
    type Error = OwnedError;

    /// Own exactly the native request bytes across a caller's queue or task boundary.
    fn try_from(request: Request) -> Result<Self, Self::Error> {
        let message = Message::from(request);
        let mut wire = [0; MAX_BYTES];
        let used = message.write(&mut wire)?;
        Ok(Self::try_from(Bytes::copy_from_slice(&wire[..used]))?)
    }
}

impl TryFrom<Asdu> for Bytes {
    type Error = Error;

    fn try_from(asdu: Asdu) -> Result<Self, Self::Error> {
        asdu.identifier.validate_payload(&asdu.raw)?;
        let mut output = BytesMut::with_capacity(IDENTIFIER_BYTES + asdu.raw.len());
        output.extend_from_slice(&<[u8; IDENTIFIER_BYTES]>::from(asdu.identifier));
        output.extend_from_slice(&asdu.raw);
        Ok(output.freeze())
    }
}
