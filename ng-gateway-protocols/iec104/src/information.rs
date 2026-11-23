//! Information-element semantics are independent of the driver, transport and SDK value model.

use bitfield_struct::bitfield;
use num_enum::{IntoPrimitive, TryFromPrimitive};
/// Explicit positions outside the signed seven-bit domain cannot enter an encoded object.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum Error {
    /// VTI carries a signed position in -64..=63 and an independent transient flag.
    #[error("IEC104 step position {0} is outside -64..=63")]
    StepPosition(i8),
    /// A double-point constructor cannot normalize an out-of-domain state.
    #[error("IEC104 double-point state {0} is outside 0..=3")]
    DoubleState(u8),
    /// BCR sequence numbers occupy exactly five bits.
    #[error("IEC104 counter sequence {0} is outside 0..=31")]
    CounterSequence(u8),
    /// A normalized request cannot be clamped into the signed binary fraction domain.
    #[error("IEC104 normalized value {0} is outside -1..=32767/32768 or is non-finite")]
    Normalized(f64),
}

/// NVA owns the signed binary fraction, independently of SDK transforms or wire endianness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NormalizedValue(i16);

impl From<i16> for NormalizedValue {
    fn from(value: i16) -> Self {
        Self(value)
    }
}
impl From<NormalizedValue> for i16 {
    fn from(value: NormalizedValue) -> Self {
        value.0
    }
}
impl From<NormalizedValue> for f64 {
    fn from(value: NormalizedValue) -> Self {
        f64::from(value.0) / 32768.0
    }
}
impl TryFrom<f64> for NormalizedValue {
    type Error = Error;
    /// Quantize to the nearest binary-fraction step only after proving the complete source range.
    fn try_from(value: f64) -> Result<Self, Self::Error> {
        if !value.is_finite() || !(-1.0..=32767.0 / 32768.0).contains(&value) {
            return Err(Error::Normalized(value));
        }
        Ok(Self((value * 32768.0).round() as i16))
    }
}

/// Shared quality has one raw high-nibble layout, independent of each containing information object.
#[bitfield(u8, order = Lsb, new = false, default = false, conversion = false, debug = false)]
#[derive(Debug, PartialEq, Eq)]
struct QualityBits {
    /// Lower source fields do not participate in shared quality projection.
    #[bits(4)]
    __source: u8,
    /// BL records blocked acquisition.
    #[bits(1, access = RO)]
    blocked: bool,
    /// SB records source substitution.
    #[bits(1, access = RO)]
    substituted: bool,
    /// NT records non-topical data.
    #[bits(1, access = RO)]
    non_topical: bool,
    /// IV invalidates the measurement.
    #[bits(1, access = RO)]
    invalid: bool,
}

/// The four shared quality flags retain their independent meanings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QualityFlags {
    pub invalid: bool,
    pub non_topical: bool,
    pub substituted: bool,
    pub blocked: bool,
}

impl From<u8> for QualityFlags {
    fn from(value: u8) -> Self {
        let bits = QualityBits::from(value);
        Self {
            invalid: bits.invalid(),
            non_topical: bits.non_topical(),
            substituted: bits.substituted(),
            blocked: bits.blocked(),
        }
    }
}

impl From<QualityFlags> for u8 {
    fn from(value: QualityFlags) -> Self {
        (u8::from(value.invalid) << QualityBits::INVALID_OFFSET)
            | (u8::from(value.non_topical) << QualityBits::NON_TOPICAL_OFFSET)
            | (u8::from(value.substituted) << QualityBits::SUBSTITUTED_OFFSET)
            | (u8::from(value.blocked) << QualityBits::BLOCKED_OFFSET)
    }
}

/// SIQ retains state and every reserved/quality bit as one raw octet.
#[bitfield(u8, order = Lsb, new = false, default = false, conversion = false, debug = false)]
#[derive(Debug, PartialEq, Eq)]
pub struct SinglePoint {
    /// The information bit is independent of quality.
    #[bits(1, access = RO)]
    pub state: bool,
    /// Received reserved bits are retained by the complete representation.
    #[bits(3)]
    __reserved: u8,
    /// Shared quality remains the original high nibble.
    #[bits(4)]
    __quality: u8,
}

impl SinglePoint {
    /// Explicit construction clears reserved bits and combines independently typed quality.
    pub fn new(state: bool, quality: QualityFlags) -> Self {
        Self(u8::from(quality) | (u8::from(state) << Self::STATE_OFFSET))
    }
}

/// All four double-point states remain distinct, including intermediate and indeterminate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, IntoPrimitive, TryFromPrimitive)]
#[num_enum(error_type(name = Error, constructor = Error::DoubleState))]
#[repr(u8)]
pub enum DoubleState {
    Intermediate = 0,
    Off = 1,
    On = 2,
    Indeterminate = 3,
}
/// DIQ retains every raw state, reserved and quality bit.
#[bitfield(u8, order = Lsb, new = false, default = false, conversion = false, debug = false)]
#[derive(Debug, PartialEq, Eq)]
pub struct DoublePoint {
    /// All four received state codes are established monitoring facts.
    #[bits(2, access = RO)]
    state_bits: u8,
    /// Reserved source bits remain in the raw octet.
    #[bits(2)]
    __reserved: u8,
    /// Shared source quality is independent of the state.
    #[bits(4)]
    __quality: u8,
}

impl DoublePoint {
    /// Explicit construction requires an established monitoring state and clears reserved bits.
    pub fn new(state: DoubleState, quality: QualityFlags) -> Self {
        Self(u8::from(quality) | (u8::from(state) << Self::STATE_BITS_OFFSET))
    }
    /// The complete two-bit field has exactly these four monitoring states.
    pub fn state(self) -> DoubleState {
        match self.state_bits() {
            0 => DoubleState::Intermediate,
            1 => DoubleState::Off,
            2 => DoubleState::On,
            _ => DoubleState::Indeterminate,
        }
    }
}

/// QDS retains overflow, reserved bits and independent shared quality.
#[bitfield(u8, order = Lsb, new = false, default = false, conversion = false, debug = false)]
#[derive(Debug, PartialEq, Eq)]
pub struct QualityDescriptor {
    /// Overflow affects the measurement independently of IV/NT/SB/BL.
    #[bits(1, access = RO)]
    pub overflow: bool,
    /// Received reserved bits remain unchanged.
    #[bits(3)]
    __reserved: u8,
    /// Shared quality is retained as received.
    #[bits(4)]
    __quality: u8,
}

impl QualityDescriptor {
    /// Explicit construction never sets reserved bits.
    pub fn new(quality: QualityFlags, overflow: bool) -> Self {
        Self(u8::from(quality) | (u8::from(overflow) << Self::OVERFLOW_OFFSET))
    }
}
/// The BCR descriptor has one octet layout; the full counter retains explicit little-endian bytes.
#[bitfield(u8, order = Lsb, new = false, default = false, conversion = false, debug = false)]
#[derive(Debug, PartialEq, Eq)]
struct CounterDescriptor {
    /// The sequence occupies exactly five bits.
    #[bits(5, access = RO)]
    sequence: u8,
    /// CY reports a carry independently of adjustment.
    #[bits(1, access = RO)]
    carry: bool,
    /// CA reports an adjustment independently of carry.
    #[bits(1, access = RO)]
    adjusted: bool,
    /// IV invalidates the counter independently of its signed value.
    #[bits(1, access = RO)]
    invalid: bool,
}

/// BCR preserves the signed counter and the complete original descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CounterReading([u8; 5]);
impl From<[u8; 5]> for CounterReading {
    fn from(value: [u8; 5]) -> Self {
        Self(value)
    }
}
impl From<CounterReading> for [u8; 5] {
    fn from(value: CounterReading) -> Self {
        value.0
    }
}
impl CounterReading {
    /// A constructor denies sequence truncation before creating any wire value.
    pub fn new(
        value: i32,
        sequence: u8,
        carry: bool,
        adjusted: bool,
        invalid: bool,
    ) -> Result<Self, Error> {
        if sequence > 31 {
            return Err(Error::CounterSequence(sequence));
        }
        let octets = value.to_le_bytes();
        Ok(Self([
            octets[0],
            octets[1],
            octets[2],
            octets[3],
            sequence
                | (u8::from(carry) << CounterDescriptor::CARRY_OFFSET)
                | (u8::from(adjusted) << CounterDescriptor::ADJUSTED_OFFSET)
                | (u8::from(invalid) << CounterDescriptor::INVALID_OFFSET),
        ]))
    }
    /// Counter values are signed INT32, independent of CY/CA/IV.
    pub fn value(self) -> i32 {
        i32::from_le_bytes([self.0[0], self.0[1], self.0[2], self.0[3]])
    }
    /// Exact quality and sequence evidence is retained for the adapter.
    pub fn descriptor(self) -> u8 {
        self.0[4]
    }
    /// The five-bit sequence is never interpreted as a quality flag.
    pub fn sequence(self) -> u8 {
        CounterDescriptor::from(self.0[4]).sequence()
    }
    /// CY records a counter carry, separately from an adjusted reading.
    pub fn carry(self) -> bool {
        CounterDescriptor::from(self.0[4]).carry()
    }
    /// CA records an adjustment since the previous reading.
    pub fn adjusted(self) -> bool {
        CounterDescriptor::from(self.0[4]).adjusted()
    }
    /// IV invalidates the counter, independently of the signed value.
    pub fn invalid(self) -> bool {
        CounterDescriptor::from(self.0[4]).invalid()
    }
}

/// QDP retains elapsed-time invalidity independently of measurement quality.
#[bitfield(u8, order = Lsb, new = false, default = false, conversion = false, debug = false)]
#[derive(Debug, PartialEq, Eq)]
pub struct ProtectionQuality {
    /// Low source bits remain untouched.
    #[bits(3)]
    __reserved: u8,
    /// EI invalidates elapsed time and is not measurement overflow.
    #[bits(1, access = RO)]
    pub elapsed_invalid: bool,
    /// Shared quality remains independent of EI.
    #[bits(4)]
    __quality: u8,
}

/// SEP retains its two-bit event state and independent original QDP facts.
#[bitfield(u8, order = Lsb, new = false, default = false, conversion = false, debug = false)]
#[derive(Debug, PartialEq, Eq)]
pub struct ProtectionEvent {
    /// Both indeterminate states remain observable without boolean coercion.
    #[bits(2, access = RO)]
    pub state: u8,
    /// Original reserved and quality bits remain in the representation.
    #[bits(6)]
    __quality: u8,
}

impl From<ProtectionEvent> for ProtectionQuality {
    fn from(value: ProtectionEvent) -> Self {
        Self(value.0 & (u8::MAX << ProtectionEvent::STATE_BITS))
    }
}

/// SPE retains the six start events and both received reserved bits.
#[bitfield(u8, order = Lsb, new = false, default = false, conversion = false, debug = false)]
#[derive(Debug, PartialEq, Eq)]
pub struct StartEvents {
    /// General start occupies bit0.
    #[bits(1, access = RO)]
    pub general: bool,
    /// Phase L1 occupies bit1.
    #[bits(1, access = RO)]
    pub phase_l1: bool,
    /// Phase L2 occupies bit2.
    #[bits(1, access = RO)]
    pub phase_l2: bool,
    /// Phase L3 occupies bit3.
    #[bits(1, access = RO)]
    pub phase_l3: bool,
    /// Earth-current start occupies bit4.
    #[bits(1, access = RO)]
    pub earth_current: bool,
    /// Reverse-direction start occupies bit5.
    #[bits(1, access = RO)]
    pub reverse: bool,
    /// Both received reserved bits remain in the raw octet.
    #[bits(2)]
    __reserved: u8,
}

/// OCI retains the four output circuits and original reserved nibble.
#[bitfield(u8, order = Lsb, new = false, default = false, conversion = false, debug = false)]
#[derive(Debug, PartialEq, Eq)]
pub struct OutputCircuits {
    /// General output occupies bit0.
    #[bits(1, access = RO)]
    pub general: bool,
    /// Phase L1 occupies bit1.
    #[bits(1, access = RO)]
    pub phase_l1: bool,
    /// Phase L2 occupies bit2.
    #[bits(1, access = RO)]
    pub phase_l2: bool,
    /// Phase L3 occupies bit3.
    #[bits(1, access = RO)]
    pub phase_l3: bool,
    /// Original reserved bits remain unchanged.
    #[bits(4)]
    __reserved: u8,
}

/// VTI retains a signed seven-bit position and an independent transient flag.
#[bitfield(u8, order = Lsb, new = false, default = false, conversion = false, debug = false)]
#[derive(Debug, PartialEq, Eq)]
pub struct StepPosition {
    /// Sign-extend the exact source position independently of the transient flag.
    #[bits(7, access = RO)]
    pub position: i8,
    /// The source explicitly reports a position currently in transition.
    #[bits(1, access = RO)]
    pub transient: bool,
}

impl StepPosition {
    /// Explicit construction rejects values outside the signed seven-bit domain.
    pub fn new(position: i8, transient: bool) -> Result<Self, Error> {
        if !(-64..=63).contains(&position) {
            return Err(Error::StepPosition(position));
        }
        let position_mask = u8::MAX >> (u8::BITS as usize - Self::POSITION_BITS);
        Ok(Self(
            (position as u8 & position_mask) | (u8::from(transient) << Self::TRANSIENT_OFFSET),
        ))
    }
}
