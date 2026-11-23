//! IEC binary time fields preserve original flags without a clock, timezone or calendar default.

/// Time decoding and explicit construction failures never normalize invalid source fields.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    /// The exact binary time layout is absent.
    #[error("IEC104 binary time length {actual} must be {expected}")]
    Length { expected: usize, actual: usize },
    /// Explicitly constructed fields exceed their protocol/calendar domain.
    #[error("IEC104 binary time field {0} is outside its domain")]
    Field(&'static str),
    /// A timed object requires the caller to supply the exact corresponding time layout.
    #[error("IEC104 timed object requires explicit {0}")]
    Required(&'static str),
}

/// One source-supplied minute and milliseconds, with independent invalid/substitution flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Partial {
    octets: [u8; 3],
}

impl From<[u8; 3]> for Partial {
    fn from(octets: [u8; 3]) -> Self {
        Self { octets }
    }
}

impl TryFrom<&[u8]> for Partial {
    type Error = Error;
    fn try_from(value: &[u8]) -> Result<Self, Self::Error> {
        let octets = <[u8; 3]>::try_from(value).map_err(|_| Error::Length {
            expected: 3,
            actual: value.len(),
        })?;
        Ok(Self::from(octets))
    }
}
impl From<Partial> for [u8; 3] {
    fn from(value: Partial) -> Self {
        value.octets
    }
}
impl Partial {
    /// Milliseconds within the source minute, without modulo normalization.
    pub fn milliseconds(self) -> u16 {
        u16::from_le_bytes([self.octets[0], self.octets[1]])
    }
    /// Original minute field, independent of invalid/substituted bits.
    pub fn minute(self) -> u8 {
        self.octets[2] & 0x3f
    }
    /// IV declares invalid time, independently of measurement validity.
    pub fn invalid(self) -> bool {
        self.octets[2] & 0x80 != 0
    }
    /// An intermediate station explicitly substituted the time.
    pub fn substituted(self) -> bool {
        self.octets[2] & 0x40 != 0
    }
    /// A partial valid time still requires an independent hour/date/zone anchor.
    pub fn valid(self) -> bool {
        !self.invalid() && self.milliseconds() < 60_000 && self.minute() < 60
    }
}

/// Explicit full CP56 fields; the century and timezone remain independent adapter inputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fields {
    pub milliseconds: u16,
    pub minute: u8,
    pub hour: u8,
    pub day: u8,
    pub weekday: u8,
    pub month: u8,
    pub year: u8,
    pub invalid: bool,
    pub substituted: bool,
    pub summer_time: bool,
}

impl Fields {
    /// Reject a day that cannot exist for this month and two-digit year.
    fn possible_calendar_day(self) -> bool {
        let last_day = match self.month {
            // Year 00 may be a leap year. The adapter supplies the actual century.
            2 if self.year.is_multiple_of(4) => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            _ => return false,
        };
        (1..=last_day).contains(&self.day)
    }
}

/// Full binary source time, retaining every original octet even if it is invalid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Full {
    octets: [u8; 7],
}
impl From<[u8; 7]> for Full {
    fn from(octets: [u8; 7]) -> Self {
        Self { octets }
    }
}
impl TryFrom<&[u8]> for Full {
    type Error = Error;
    fn try_from(value: &[u8]) -> Result<Self, Self::Error> {
        let octets = <[u8; 7]>::try_from(value).map_err(|_| Error::Length {
            expected: 7,
            actual: value.len(),
        })?;
        Ok(Self::from(octets))
    }
}
impl From<Full> for [u8; 7] {
    fn from(value: Full) -> Self {
        value.octets
    }
}
impl Full {
    /// Extract exact fields without selecting a century, UTC offset or daylight-saving rule.
    pub fn fields(self) -> Fields {
        let partial = Partial {
            octets: [self.octets[0], self.octets[1], self.octets[2]],
        };
        Fields {
            milliseconds: partial.milliseconds(),
            minute: partial.minute(),
            hour: self.octets[3] & 0x1f,
            day: self.octets[4] & 0x1f,
            weekday: self.octets[4] >> 5,
            month: self.octets[5] & 0x0f,
            year: self.octets[6] & 0x7f,
            invalid: partial.invalid(),
            substituted: partial.substituted(),
            summer_time: self.octets[3] & 0x80 != 0,
        }
    }
    /// Check field ranges and calendar feasibility without choosing a century or UTC offset.
    pub fn fields_valid(self) -> bool {
        let value = self.fields();
        !value.invalid
            && value.milliseconds < 60_000
            && value.minute < 60
            && value.hour < 24
            && value.year <= 99
            && value.possible_calendar_day()
            && self.octets[3] & 0x60 == 0
            && self.octets[5] & 0xf0 == 0
            && self.octets[6] & 0x80 == 0
    }
}
impl TryFrom<Fields> for Full {
    type Error = Error;
    fn try_from(value: Fields) -> Result<Self, Self::Error> {
        if value.milliseconds >= 60_000 {
            return Err(Error::Field("milliseconds"));
        }
        if value.minute >= 60 {
            return Err(Error::Field("minute"));
        }
        if value.hour >= 24 {
            return Err(Error::Field("hour"));
        }
        if value.day == 0 || value.day > 31 {
            return Err(Error::Field("day"));
        }
        if value.weekday > 7 {
            return Err(Error::Field("weekday"));
        }
        if value.month == 0 || value.month > 12 {
            return Err(Error::Field("month"));
        }
        if value.year > 99 {
            return Err(Error::Field("year"));
        }
        if !value.possible_calendar_day() {
            return Err(Error::Field("day"));
        }
        let milliseconds = value.milliseconds.to_le_bytes();
        Ok(Self {
            octets: [
                milliseconds[0],
                milliseconds[1],
                value.minute
                    | if value.invalid { 0x80 } else { 0 }
                    | if value.substituted { 0x40 } else { 0 },
                value.hour | if value.summer_time { 0x80 } else { 0 },
                value.day | (value.weekday << 5),
                value.month,
                value.year,
            ],
        })
    }
}

/// Time layout remains explicit; partial fields are never silently promoted to full source dates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Partial(Partial),
    Full(Full),
}

impl Source {
    /// A CP24 builder cannot silently shorten or manufacture a full timestamp.
    pub fn partial(self) -> Result<Partial, Error> {
        match self {
            Self::Partial(value) => Ok(value),
            _ => Err(Error::Required("CP24Time2a")),
        }
    }
    /// A CP56 builder requires a complete explicit source value.
    pub fn full(self) -> Result<Full, Error> {
        match self {
            Self::Full(value) => Ok(value),
            _ => Err(Error::Required("CP56Time2a")),
        }
    }
}

/// CP16 is an elapsed millisecond quantity, not a calendar timestamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Elapsed(u16);
impl From<u16> for Elapsed {
    fn from(value: u16) -> Self {
        Self(value)
    }
}
impl From<Elapsed> for [u8; 2] {
    fn from(value: Elapsed) -> Self {
        value.0.to_le_bytes()
    }
}
impl From<Elapsed> for u16 {
    fn from(value: Elapsed) -> Self {
        value.0
    }
}
