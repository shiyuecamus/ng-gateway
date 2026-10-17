//! Information-element semantics are independent of the driver, transport and SDK value model.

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
        Self {
            invalid: value & 0x80 != 0,
            non_topical: value & 0x40 != 0,
            substituted: value & 0x20 != 0,
            blocked: value & 0x10 != 0,
        }
    }
}

impl From<QualityFlags> for u8 {
    fn from(value: QualityFlags) -> Self {
        (u8::from(value.invalid) << 7)
            | (u8::from(value.non_topical) << 6)
            | (u8::from(value.substituted) << 5)
            | (u8::from(value.blocked) << 4)
    }
}

/// SIQ preserves its state, shared quality and original reserved bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SinglePoint(u8);

impl From<u8> for SinglePoint {
    fn from(value: u8) -> Self {
        Self(value)
    }
}
impl From<SinglePoint> for u8 {
    fn from(value: SinglePoint) -> Self {
        value.0
    }
}
impl SinglePoint {
    /// Explicit construction sets reserved bits to zero.
    pub fn new(state: bool, quality: QualityFlags) -> Self {
        Self(u8::from(quality) | u8::from(state))
    }
    /// The information bit is independent of the quality flags.
    pub fn state(self) -> bool {
        self.0 & 1 != 0
    }
}

/// All four double-point states remain distinct, including intermediate and indeterminate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DoubleState {
    Intermediate = 0,
    Off = 1,
    On = 2,
    Indeterminate = 3,
}
impl TryFrom<u8> for DoubleState {
    type Error = Error;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Intermediate),
            1 => Ok(Self::Off),
            2 => Ok(Self::On),
            3 => Ok(Self::Indeterminate),
            _ => Err(Error::DoubleState(value)),
        }
    }
}
impl From<DoubleState> for u8 {
    fn from(value: DoubleState) -> Self {
        value as u8
    }
}

/// DIQ retains the original state and quality octet without a modulo constructor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DoublePoint(u8);
impl From<u8> for DoublePoint {
    fn from(value: u8) -> Self {
        Self(value)
    }
}
impl From<DoublePoint> for u8 {
    fn from(value: DoublePoint) -> Self {
        value.0
    }
}
impl DoublePoint {
    /// Explicit construction requires an established two-bit state.
    pub fn new(state: DoubleState, quality: QualityFlags) -> Self {
        Self(u8::from(quality) | u8::from(state))
    }
    /// The masked field has exactly four possible protocol states.
    pub fn state(self) -> DoubleState {
        match self.0 & 3 {
            0 => DoubleState::Intermediate,
            1 => DoubleState::Off,
            2 => DoubleState::On,
            _ => DoubleState::Indeterminate,
        }
    }
}

/// QDS retains the original octet; overflow is not a shared status-quality bit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QualityDescriptor(u8);
impl From<u8> for QualityDescriptor {
    fn from(value: u8) -> Self {
        Self(value)
    }
}
impl From<QualityDescriptor> for u8 {
    fn from(value: QualityDescriptor) -> Self {
        value.0
    }
}
impl QualityDescriptor {
    /// Explicit construction never sets reserved bits.
    pub fn new(quality: QualityFlags, overflow: bool) -> Self {
        Self(u8::from(quality) | u8::from(overflow))
    }
    /// Overflow affects the measurement, independently of IV/NT/SB/BL.
    pub fn overflow(self) -> bool {
        self.0 & 1 != 0
    }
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
                | (u8::from(carry) << 5)
                | (u8::from(adjusted) << 6)
                | (u8::from(invalid) << 7),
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
        self.0[4] & 0x1f
    }
    /// CY records a counter carry, separately from an adjusted reading.
    pub fn carry(self) -> bool {
        self.0[4] & 0x20 != 0
    }
    /// CA records an adjustment since the previous reading.
    pub fn adjusted(self) -> bool {
        self.0[4] & 0x40 != 0
    }
    /// IV invalidates the counter, independently of the signed value.
    pub fn invalid(self) -> bool {
        self.0[4] & 0x80 != 0
    }
}

/// QDP keeps elapsed-time invalidity separate from measurement quality.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProtectionQuality(u8);
impl From<u8> for ProtectionQuality {
    fn from(value: u8) -> Self {
        Self(value)
    }
}
impl From<ProtectionQuality> for u8 {
    fn from(value: ProtectionQuality) -> Self {
        value.0
    }
}
impl ProtectionQuality {
    /// EI is bit3; it is not the QDS overflow bit.
    pub fn elapsed_invalid(self) -> bool {
        self.0 & 0x08 != 0
    }
}

/// SEP preserves the two-bit event state and the original QDP evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProtectionEvent(u8);
impl From<u8> for ProtectionEvent {
    fn from(value: u8) -> Self {
        Self(value)
    }
}
impl From<ProtectionEvent> for u8 {
    fn from(value: ProtectionEvent) -> Self {
        value.0
    }
}
impl From<ProtectionEvent> for ProtectionQuality {
    fn from(value: ProtectionEvent) -> Self {
        Self(value.0 & 0xfc)
    }
}
impl ProtectionEvent {
    /// Both indeterminate states remain observable, without boolean coercion.
    pub fn state(self) -> u8 {
        self.0 & 3
    }
}

/// SPE uses the low six bits for start events; the upper two bits remain reserved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StartEvents(u8);
impl From<u8> for StartEvents {
    fn from(value: u8) -> Self {
        Self(value)
    }
}
impl From<StartEvents> for u8 {
    fn from(value: StartEvents) -> Self {
        value.0
    }
}
impl StartEvents {
    /// General start of operation occupies bit0.
    pub fn general(self) -> bool {
        self.0 & 0x01 != 0
    }
    /// Phase L1 start occupies bit1.
    pub fn phase_l1(self) -> bool {
        self.0 & 0x02 != 0
    }
    /// Phase L2 start occupies bit2.
    pub fn phase_l2(self) -> bool {
        self.0 & 0x04 != 0
    }
    /// Phase L3 start occupies bit3.
    pub fn phase_l3(self) -> bool {
        self.0 & 0x08 != 0
    }
    /// Earth-current start occupies bit4.
    pub fn earth_current(self) -> bool {
        self.0 & 0x10 != 0
    }
    /// Reverse-direction start occupies bit5.
    pub fn reverse(self) -> bool {
        self.0 & 0x20 != 0
    }
}

/// OCI uses the low four bits for outputs; no event is shifted into reserved bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputCircuits(u8);
impl From<u8> for OutputCircuits {
    fn from(value: u8) -> Self {
        Self(value)
    }
}
impl From<OutputCircuits> for u8 {
    fn from(value: OutputCircuits) -> Self {
        value.0
    }
}
impl OutputCircuits {
    /// General output command occupies bit0.
    pub fn general(self) -> bool {
        self.0 & 0x01 != 0
    }
    /// Phase L1 output occupies bit1.
    pub fn phase_l1(self) -> bool {
        self.0 & 0x02 != 0
    }
    /// Phase L2 output occupies bit2.
    pub fn phase_l2(self) -> bool {
        self.0 & 0x04 != 0
    }
    /// Phase L3 output occupies bit3.
    pub fn phase_l3(self) -> bool {
        self.0 & 0x08 != 0
    }
}

/// VTI retains every original bit; its position is signed and its transient flag is independent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StepPosition(u8);

impl From<u8> for StepPosition {
    fn from(octet: u8) -> Self {
        Self(octet)
    }
}

impl From<StepPosition> for u8 {
    fn from(value: StepPosition) -> Self {
        value.0
    }
}

impl StepPosition {
    /// Construct a valid signed position without clamping, modulo reduction or losing the flag.
    pub fn new(position: i8, transient: bool) -> Result<Self, Error> {
        if !(-64..=63).contains(&position) {
            return Err(Error::StepPosition(position));
        }
        Ok(Self((position as u8 & 0x7f) | (u8::from(transient) << 7)))
    }

    /// Sign-extend the seven-bit two's-complement position, excluding the transient flag.
    pub fn position(self) -> i8 {
        ((self.0 << 1) as i8) >> 1
    }

    /// The source explicitly reports a position currently in transition.
    pub fn transient(self) -> bool {
        self.0 & 0x80 != 0
    }
}
