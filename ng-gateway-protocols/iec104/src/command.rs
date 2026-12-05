//! Process and system ASDUs retain received facts; side-effecting requests require separate admission.

use crate::{
    asdu::{Address, Cause, Error as AsduError, Identifier, TypeId, IDENTIFIER_BYTES},
    information::NormalizedValue,
    time::{Elapsed, Full},
};
use bitfield_struct::bitfield;
use num_enum::{IntoPrimitive, TryFromPrimitive};

/// Request errors never rewrite a cause, clamp a state or manufacture time.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum Error {
    /// The identity has no process/system interpretation in this module.
    #[error("IEC104 type {0:?} is not a supported process/system object")]
    Type(TypeId),
    /// Identifier/cardinality/length errors remain owned by the ASDU envelope.
    #[error(transparent)]
    Asdu(#[from] AsduError),
    /// Value or time shape disagrees with the exact identity.
    #[error("IEC104 object value or time disagrees with {0:?}")]
    Object(TypeId),
    /// COT and its negative flag cannot become another outgoing request.
    #[error("IEC104 request cause or negative flag is invalid for {0:?}")]
    Cause(TypeId),
    /// A reserved state/qualifier cannot enter a side-effecting request.
    #[error("IEC104 {field} value {value} is unadmitted for an outgoing request")]
    Field { field: &'static str, value: u8 },
    /// A system IOA is irrelevant and must not become a process target.
    #[error("IEC104 system object requires information object address zero")]
    SystemAddress,
    /// Invalid source time cannot enter a timed control request.
    #[error("IEC104 timed request requires valid explicit CP56 fields")]
    Time,
    /// Non-finite command values are rejected without normalization.
    #[error("IEC104 floating-point control value is non-finite")]
    Float,
    /// No destination bytes change when the caller-owned buffer is too small.
    #[error("IEC104 output requires {required} bytes but only {available} are available")]
    Buffer { required: usize, available: usize },
}

impl Error {
    /// Preserve an unestablished output mode as the original QU field.
    fn output_mode(value: u8) -> Self {
        Self::Field { field: "QU", value }
    }
    /// Monitoring intermediate/indeterminate values are not switch control states.
    fn switch_state(value: u8) -> Self {
        Self::Field {
            field: "DCS",
            value,
        }
    }
    /// Regulating directions have their own raw RCS error identity.
    fn step_direction(value: u8) -> Self {
        Self::Field {
            field: "RCS",
            value,
        }
    }
}

/// Established QOC output modes; unknown/private codes remain inspectable only as received facts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, IntoPrimitive, TryFromPrimitive)]
#[num_enum(error_type(name = Error, constructor = Error::output_mode))]
#[repr(u8)]
pub enum OutputMode {
    #[default]
    DeviceDefault = 0,
    ShortPulse = 1,
    LongPulse = 2,
    Persistent = 3,
}
/// Double commands accept OFF/ON; monitor intermediate states are not command states.
#[derive(Clone, Copy, Debug, PartialEq, Eq, IntoPrimitive, TryFromPrimitive)]
#[num_enum(error_type(name = Error, constructor = Error::switch_state))]
#[repr(u8)]
pub enum SwitchState {
    Off = 1,
    On = 2,
}
/// Regulating directions remain distinct from absolute step positions and switch states.
#[derive(Clone, Copy, Debug, PartialEq, Eq, IntoPrimitive, TryFromPrimitive)]
#[num_enum(error_type(name = Error, constructor = Error::step_direction))]
#[repr(u8)]
pub enum StepDirection {
    Lower = 1,
    Higher = 2,
}
/// SCO retains state, reserved bit, QU and SE without authorizing a request.
#[bitfield(u8, order = Lsb, new = false, default = false, conversion = false, debug = false)]
#[derive(Debug, PartialEq, Eq)]
pub struct Single {
    /// SCS is independent of output mode and selection.
    #[bits(1, access = RO)]
    pub state: bool,
    /// The received reserved bit is observable for outgoing Request denial.
    #[bits(1, access = RO)]
    reserved: bool,
    /// Raw QU remains distinct from validated output mode.
    #[bits(5, access = RO)]
    qualifier: u8,
    /// SE is independent of COT.
    #[bits(1, access = RO)]
    pub select: bool,
}

impl Single {
    /// Typed construction clears the reserved bit without granting a protocol send.
    pub fn new(state: bool, select: bool, mode: OutputMode) -> Self {
        Self(
            (u8::from(state) << Self::STATE_OFFSET)
                | (u8::from(mode) << Self::QUALIFIER_OFFSET)
                | (u8::from(select) << Self::SELECT_OFFSET),
        )
    }
    /// Unknown/private QU codes retain their exact typed error.
    pub fn output_mode(self) -> Result<OutputMode, Error> {
        OutputMode::try_from(self.qualifier())
    }
}

/// DCO retains raw state, QU and SE without authorizing a request.
#[bitfield(u8, order = Lsb, new = false, default = false, conversion = false, debug = false)]
#[derive(Debug, PartialEq, Eq)]
pub struct Double {
    /// Received reserved DCS states remain raw facts.
    #[bits(2, access = RO)]
    state_bits: u8,
    /// QU is independently admitted.
    #[bits(5, access = RO)]
    qualifier: u8,
    /// SE remains independent of command state.
    #[bits(1, access = RO)]
    pub select: bool,
}

impl Double {
    /// Typed construction requires OFF/ON rather than reducing an integer modulo four.
    pub fn new(state: SwitchState, select: bool, mode: OutputMode) -> Self {
        Self(
            (u8::from(state) << Self::STATE_BITS_OFFSET)
                | (u8::from(mode) << Self::QUALIFIER_OFFSET)
                | (u8::from(select) << Self::SELECT_OFFSET),
        )
    }
    /// Reserved received states cannot become an OFF/ON control default.
    pub fn state(self) -> Result<SwitchState, Error> {
        SwitchState::try_from(self.state_bits())
    }
    /// Unknown QU cannot become another output mode.
    pub fn output_mode(self) -> Result<OutputMode, Error> {
        OutputMode::try_from(self.qualifier())
    }
}

/// RCO retains raw direction, QU and SE without authorizing a request.
#[bitfield(u8, order = Lsb, new = false, default = false, conversion = false, debug = false)]
#[derive(Debug, PartialEq, Eq)]
pub struct Regulating {
    /// RCS does not infer direction from absolute position.
    #[bits(2, access = RO)]
    direction_bits: u8,
    /// Raw QU remains independently observable.
    #[bits(5, access = RO)]
    qualifier: u8,
    /// SE is independent of direction.
    #[bits(1, access = RO)]
    pub select: bool,
}

impl Regulating {
    /// Typed construction requires LOWER/HIGHER without truncating another state.
    pub fn new(direction: StepDirection, select: bool, mode: OutputMode) -> Self {
        Self(
            (u8::from(direction) << Self::DIRECTION_BITS_OFFSET)
                | (u8::from(mode) << Self::QUALIFIER_OFFSET)
                | (u8::from(select) << Self::SELECT_OFFSET),
        )
    }
    /// Both reserved received states remain unadmitted for control.
    pub fn direction(self) -> Result<StepDirection, Error> {
        StepDirection::try_from(self.direction_bits())
    }
    /// Preserve established or unestablished output mode semantics.
    pub fn output_mode(self) -> Result<OutputMode, Error> {
        OutputMode::try_from(self.qualifier())
    }
}

/// QOS retains raw qualifier and selection without authorizing a request.
#[bitfield(u8, order = Lsb, new = false, default = false, conversion = false, debug = false)]
#[derive(Debug, PartialEq, Eq)]
pub struct SetpointQualifier {
    /// Original QL remains a fact until additional Request admission.
    #[bits(7, access = RO)]
    pub level: u8,
    /// Selection does not change QL.
    #[bits(1, access = RO)]
    pub select: bool,
}

impl SetpointQualifier {
    /// Explicit construction rejects qualifier truncation before creating a raw octet.
    pub fn new(select: bool, level: u8) -> Result<Self, Error> {
        if level > 127 {
            return Err(Error::Field {
                field: "QL",
                value: level,
            });
        }
        Ok(Self(
            (level << Self::LEVEL_OFFSET) | (u8::from(select) << Self::SELECT_OFFSET),
        ))
    }
}

/// Established interrogation targets are station20 or groups21..=36.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InterrogationQualifier(u8);
impl TryFrom<u8> for InterrogationQualifier {
    type Error = Error;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        if !(20..=36).contains(&value) {
            return Err(Error::Field {
                field: "QOI",
                value,
            });
        }
        Ok(Self(value))
    }
}
impl From<InterrogationQualifier> for u8 {
    fn from(value: InterrogationQualifier) -> Self {
        value.0
    }
}

/// RQT and FRZ retain independent semantics; read never implies freeze/reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Freeze {
    Read = 0,
    WithoutReset = 1,
    WithReset = 2,
    CounterReset = 3,
}

/// QCC raw fields are private to the validated counter qualifier boundary.
#[bitfield(u8, order = Lsb, new = false, default = false, conversion = false, debug = false)]
#[derive(Debug, PartialEq, Eq)]
struct CounterFields {
    /// RQT remains distinct from the freeze operation.
    #[bits(6, access = RO)]
    group: u8,
    /// All four FRZ operations retain their independent side effects.
    #[bits(2, access = RO)]
    freeze: u8,
}

/// Only established counter groups1..=5 may enter an outgoing counter qualifier.
///
/// A raw generated field view must never grant this validated conversion:
/// ```compile_fail
/// use ng_proto_iec104::command::CounterQualifier;
/// let invalid: CounterQualifier = 0u8.into();
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CounterQualifier(CounterFields);
impl TryFrom<u8> for CounterQualifier {
    type Error = Error;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        let fields = CounterFields::from(value);
        if !(1..=5).contains(&fields.group()) {
            return Err(Error::Field {
                field: "RQT",
                value: fields.group(),
            });
        }
        Ok(Self(fields))
    }
}
impl From<CounterQualifier> for u8 {
    fn from(value: CounterQualifier) -> Self {
        Self::from(value.0)
    }
}
impl CounterQualifier {
    /// The validated group is independent of freeze/reset authority.
    pub fn group(self) -> u8 {
        self.0.group()
    }
    /// Both freeze and counter reset remain explicit side effects.
    pub fn freeze(self) -> Freeze {
        match self.0.freeze() {
            0 => Freeze::Read,
            1 => Freeze::WithoutReset,
            2 => Freeze::WithReset,
            _ => Freeze::CounterReset,
        }
    }
}

/// COI retains the numeric cause and independent local-parameter-change fact.
#[bitfield(u8, order = Lsb, new = false, default = false, conversion = false, debug = false)]
#[derive(Debug, PartialEq, Eq)]
pub struct InitializationCause {
    /// Unestablished causes remain their original numeric identity.
    #[bits(7, access = RO)]
    pub cause: u8,
    /// Changed local parameters do not alter the cause.
    #[bits(1, access = RO)]
    pub parameters_changed: bool,
}

/// Every existing process/system layout has a native value and a single semantic owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Value {
    Single(Single),
    Double(Double),
    Regulating(Regulating),
    Normalized {
        value: NormalizedValue,
        qualifier: SetpointQualifier,
    },
    Scaled {
        value: i16,
        qualifier: SetpointQualifier,
    },
    ShortFloat {
        bits: u32,
        qualifier: SetpointQualifier,
    },
    Bitstring(u32),
    Interrogation(u8),
    CounterInterrogation(u8),
    Read,
    ClockSynchronization(Full),
    Test(u16),
    Reset(u8),
    Delay(Elapsed),
    TimedTest {
        sequence: u16,
        time: Full,
    },
    Initialization(InitializationCause),
}

/// A complete24bit address and explicit optional CP56 belong to one exact native value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Object {
    pub address: Address,
    pub value: Value,
    pub time: Option<Full>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Single,
    Double,
    Regulating,
    Normalized,
    Scaled,
    ShortFloat,
    Bitstring,
    Interrogation,
    CounterInterrogation,
    Read,
    ClockSynchronization,
    Test,
    Reset,
    Delay,
    TimedTest,
    Initialization,
}

impl Kind {
    fn bytes(self) -> usize {
        match self {
            Self::Single
            | Self::Double
            | Self::Regulating
            | Self::Interrogation
            | Self::CounterInterrogation
            | Self::Reset
            | Self::Initialization => 1,
            Self::Normalized | Self::Scaled => 3,
            Self::ShortFloat => 5,
            Self::Bitstring => 4,
            Self::Read => 0,
            Self::ClockSynchronization => 7,
            Self::Test | Self::Delay => 2,
            Self::TimedTest => 9,
        }
    }
    fn process(self) -> bool {
        matches!(
            self,
            Self::Single
                | Self::Double
                | Self::Regulating
                | Self::Normalized
                | Self::Scaled
                | Self::ShortFloat
                | Self::Bitstring
        )
    }
    fn irrelevant_address(self) -> bool {
        !self.process() && self != Self::Read
    }
}

/// Type, scalar and time width are inseparable; ASDU admission consumes this exact format.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Format {
    kind: Kind,
    timed: bool,
}
impl TryFrom<TypeId> for Format {
    type Error = Error;
    fn try_from(value: TypeId) -> Result<Self, Self::Error> {
        let (kind, timed) = match value {
            TypeId::C_SC_NA_1 => (Kind::Single, false),
            TypeId::C_SC_TA_1 => (Kind::Single, true),
            TypeId::C_DC_NA_1 => (Kind::Double, false),
            TypeId::C_DC_TA_1 => (Kind::Double, true),
            TypeId::C_RC_NA_1 => (Kind::Regulating, false),
            TypeId::C_RC_TA_1 => (Kind::Regulating, true),
            TypeId::C_SE_NA_1 => (Kind::Normalized, false),
            TypeId::C_SE_TA_1 => (Kind::Normalized, true),
            TypeId::C_SE_NB_1 => (Kind::Scaled, false),
            TypeId::C_SE_TB_1 => (Kind::Scaled, true),
            TypeId::C_SE_NC_1 => (Kind::ShortFloat, false),
            TypeId::C_SE_TC_1 => (Kind::ShortFloat, true),
            TypeId::C_BO_NA_1 => (Kind::Bitstring, false),
            TypeId::C_BO_TA_1 => (Kind::Bitstring, true),
            TypeId::C_IC_NA_1 => (Kind::Interrogation, false),
            TypeId::C_CI_NA_1 => (Kind::CounterInterrogation, false),
            TypeId::C_RD_NA_1 => (Kind::Read, false),
            TypeId::C_CS_NA_1 => (Kind::ClockSynchronization, false),
            TypeId::C_TS_NA_1 => (Kind::Test, false),
            TypeId::C_RP_NA_1 => (Kind::Reset, false),
            TypeId::C_CD_NA_1 => (Kind::Delay, false),
            TypeId::C_TS_TA_1 => (Kind::TimedTest, false),
            TypeId::M_EI_NA_1 => (Kind::Initialization, false),
            _ => return Err(Error::Type(value)),
        };
        Ok(Self { kind, timed })
    }
}
impl Format {
    pub(crate) fn bytes(self) -> usize {
        self.kind.bytes() + if self.timed { 7 } else { 0 }
    }
    /// The complete width is validated before any indexing; raw errors remain received facts.
    fn decode(self, bytes: &[u8]) -> (Value, Option<Full>) {
        let word = || u16::from_le_bytes([bytes[0], bytes[1]]);
        let full = |offset: usize| {
            Full::from([
                bytes[offset],
                bytes[offset + 1],
                bytes[offset + 2],
                bytes[offset + 3],
                bytes[offset + 4],
                bytes[offset + 5],
                bytes[offset + 6],
            ])
        };
        let value = match self.kind {
            Kind::Single => Value::Single(Single::from(bytes[0])),
            Kind::Double => Value::Double(Double::from(bytes[0])),
            Kind::Regulating => Value::Regulating(Regulating::from(bytes[0])),
            Kind::Normalized => Value::Normalized {
                value: NormalizedValue::from(word() as i16),
                qualifier: SetpointQualifier::from(bytes[2]),
            },
            Kind::Scaled => Value::Scaled {
                value: word() as i16,
                qualifier: SetpointQualifier::from(bytes[2]),
            },
            Kind::ShortFloat => Value::ShortFloat {
                bits: u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
                qualifier: SetpointQualifier::from(bytes[4]),
            },
            Kind::Bitstring => {
                Value::Bitstring(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
            }
            Kind::Interrogation => Value::Interrogation(bytes[0]),
            Kind::CounterInterrogation => Value::CounterInterrogation(bytes[0]),
            Kind::Read => Value::Read,
            Kind::ClockSynchronization => Value::ClockSynchronization(full(0)),
            Kind::Test => Value::Test(word()),
            Kind::Reset => Value::Reset(bytes[0]),
            Kind::Delay => Value::Delay(Elapsed::from(word())),
            Kind::TimedTest => Value::TimedTest {
                sequence: word(),
                time: full(2),
            },
            Kind::Initialization => Value::Initialization(InitializationCause::from(bytes[0])),
        };
        (
            value,
            if self.timed {
                Some(full(self.kind.bytes()))
            } else {
                None
            },
        )
    }
}

impl Value {
    fn kind(self) -> Kind {
        match self {
            Self::Single(_) => Kind::Single,
            Self::Double(_) => Kind::Double,
            Self::Regulating(_) => Kind::Regulating,
            Self::Normalized { .. } => Kind::Normalized,
            Self::Scaled { .. } => Kind::Scaled,
            Self::ShortFloat { .. } => Kind::ShortFloat,
            Self::Bitstring(_) => Kind::Bitstring,
            Self::Interrogation(_) => Kind::Interrogation,
            Self::CounterInterrogation(_) => Kind::CounterInterrogation,
            Self::Read => Kind::Read,
            Self::ClockSynchronization(_) => Kind::ClockSynchronization,
            Self::Test(_) => Kind::Test,
            Self::Reset(_) => Kind::Reset,
            Self::Delay(_) => Kind::Delay,
            Self::TimedTest { .. } => Kind::TimedTest,
            Self::Initialization(_) => Kind::Initialization,
        }
    }
    fn write(self, output: &mut [u8]) {
        match self {
            Self::Single(v) => output[0] = u8::from(v),
            Self::Double(v) => output[0] = u8::from(v),
            Self::Regulating(v) => output[0] = u8::from(v),
            Self::Normalized { value, qualifier } => {
                output[..2].copy_from_slice(&i16::from(value).to_le_bytes());
                output[2] = u8::from(qualifier);
            }
            Self::Scaled { value, qualifier } => {
                output[..2].copy_from_slice(&value.to_le_bytes());
                output[2] = u8::from(qualifier);
            }
            Self::ShortFloat { bits, qualifier } => {
                output[..4].copy_from_slice(&bits.to_le_bytes());
                output[4] = u8::from(qualifier);
            }
            Self::Bitstring(bits) => output.copy_from_slice(&bits.to_le_bytes()),
            Self::Interrogation(v) | Self::CounterInterrogation(v) | Self::Reset(v) => {
                output[0] = v
            }
            Self::Read => {}
            Self::ClockSynchronization(time) => output.copy_from_slice(&<[u8; 7]>::from(time)),
            Self::Test(word) => output.copy_from_slice(&word.to_le_bytes()),
            Self::Delay(elapsed) => output.copy_from_slice(&<[u8; 2]>::from(elapsed)),
            Self::TimedTest { sequence, time } => {
                output[..2].copy_from_slice(&sequence.to_le_bytes());
                output[2..].copy_from_slice(&<[u8; 7]>::from(time));
            }
            Self::Initialization(cause) => output[0] = u8::from(cause),
        }
    }
}

/// The maximum complete ASDU is IOA+short-float/QOS+CP56 under the fixed identifier.
pub const MAX_BYTES: usize = IDENTIFIER_BYTES + 3 + 5 + 7;

/// Immutable complete wire facts may describe a request, response or original malformed field.
#[derive(Clone, Copy, Debug)]
pub struct Message {
    identifier: Identifier,
    object: Object,
    format: Format,
}

impl TryFrom<(Identifier, Object)> for Message {
    type Error = Error;
    fn try_from((identifier, object): (Identifier, Object)) -> Result<Self, Self::Error> {
        let format = Format::try_from(identifier.type_id)?;
        identifier.payload_bytes()?;
        if format.kind != object.value.kind() || format.timed != object.time.is_some() {
            return Err(Error::Object(identifier.type_id));
        }
        Ok(Self {
            identifier,
            object,
            format,
        })
    }
}
impl TryFrom<(Identifier, &[u8])> for Message {
    type Error = Error;
    fn try_from((identifier, payload): (Identifier, &[u8])) -> Result<Self, Self::Error> {
        let format = Format::try_from(identifier.type_id)?;
        identifier.validate_payload(payload)?;
        let address = Address::from([payload[0], payload[1], payload[2]]);
        let (value, time) = format.decode(&payload[3..]);
        Self::try_from((
            identifier,
            Object {
                address,
                value,
                time,
            },
        ))
    }
}
impl Message {
    /// The original COT/OA/CA are returned by value without granting side-effect permission.
    pub fn identifier(self) -> Identifier {
        self.identifier
    }
    /// Decoding preserves the exact addressed native value and original source time.
    pub fn object(self) -> Object {
        self.object
    }
    /// Write only a previously validated complete message; output remains unchanged on denial.
    pub fn write(self, output: &mut [u8]) -> Result<usize, Error> {
        let required = IDENTIFIER_BYTES + 3 + self.format.bytes();
        if output.len() < required {
            return Err(Error::Buffer {
                required,
                available: output.len(),
            });
        }
        output[..IDENTIFIER_BYTES]
            .copy_from_slice(&<[u8; IDENTIFIER_BYTES]>::from(self.identifier));
        output[IDENTIFIER_BYTES..IDENTIFIER_BYTES + 3]
            .copy_from_slice(&<[u8; 3]>::from(self.object.address));
        let offset = IDENTIFIER_BYTES + 3;
        let end = offset + self.format.kind.bytes();
        self.object.value.write(&mut output[offset..end]);
        if let Some(time) = self.object.time {
            output[end..required].copy_from_slice(&<[u8; 7]>::from(time));
        }
        Ok(required)
    }
}

/// A request is a separately qualified native intent; received errors never become outgoing commands.
#[derive(Clone, Copy, Debug)]
pub struct Request(Message);
impl TryFrom<Message> for Request {
    type Error = Error;
    fn try_from(message: Message) -> Result<Self, Self::Error> {
        let identifier = message.identifier;
        let object = message.object;
        let cause = identifier.transmission.cause;
        let kind = message.format.kind;
        let cause_valid = if kind.process() || kind == Kind::Interrogation {
            matches!(cause, Cause::Activation | Cause::Deactivation)
        } else {
            match kind {
                Kind::Read => cause == Cause::Request,
                Kind::Delay => matches!(cause, Cause::Activation | Cause::Spontaneous),
                Kind::Initialization => false,
                _ => cause == Cause::Activation,
            }
        };
        if !cause_valid || identifier.transmission.negative {
            return Err(Error::Cause(identifier.type_id));
        }
        if kind.irrelevant_address() && object.address != Address::default() {
            return Err(Error::SystemAddress);
        }
        if object.time.is_some_and(|time| !time.fields_valid()) {
            return Err(Error::Time);
        }
        match object.value {
            Value::Single(v) => {
                if v.reserved() {
                    return Err(Error::Field {
                        field: "SCO reserved bit",
                        value: u8::from(v),
                    });
                }
                v.output_mode()?;
            }
            Value::Double(v) => {
                v.state()?;
                v.output_mode()?;
            }
            Value::Regulating(v) => {
                v.direction()?;
                v.output_mode()?;
            }
            Value::Normalized { qualifier, .. }
            | Value::Scaled { qualifier, .. }
            | Value::ShortFloat { qualifier, .. } => {
                if qualifier.level() != 0 {
                    return Err(Error::Field {
                        field: "QL",
                        value: qualifier.level(),
                    });
                }
                if let Value::ShortFloat { bits, .. } = object.value {
                    if !f32::from_bits(bits).is_finite() {
                        return Err(Error::Float);
                    }
                }
            }
            Value::Interrogation(value) => {
                InterrogationQualifier::try_from(value)?;
            }
            Value::CounterInterrogation(value) => {
                CounterQualifier::try_from(value)?;
            }
            Value::ClockSynchronization(time) | Value::TimedTest { time, .. } => {
                if !time.fields_valid() {
                    return Err(Error::Time);
                }
            }
            Value::Test(word) => {
                if word != 0x55aa {
                    return Err(Error::Object(identifier.type_id));
                }
            }
            Value::Reset(value) => {
                if !matches!(value, 1 | 2) {
                    return Err(Error::Field {
                        field: "QRP",
                        value,
                    });
                }
            }
            Value::Bitstring(_) | Value::Read | Value::Delay(_) | Value::Initialization(_) => {}
        }
        Ok(Self(message))
    }
}
impl From<Request> for Message {
    fn from(request: Request) -> Self {
        request.0
    }
}
