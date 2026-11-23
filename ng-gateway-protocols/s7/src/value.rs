//! Exact scalar memory representations. Calendar arithmetic has no clock dependency.

use crate::{error::Error, scalar::ScalarType};
use bytes::BufMut;
use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, Timelike};

/// One native scalar, before any gateway transformation or logical coercion.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// A single addressed bit.
    Bit(bool),
    /// Unsigned byte.
    Byte(u8),
    /// Latin-1 character.
    Char(char),
    /// Unsigned word.
    Word(u16),
    /// Signed integer.
    Int(i16),
    /// Unsigned double word.
    DWord(u32),
    /// Signed double integer.
    DInt(i32),
    /// IEEE-754 single precision.
    Real(f32),
    /// STRING[254] with a two-byte envelope.
    String(String),
    /// WSTRING[254] with a four-byte envelope.
    WString(String),
    /// Indexed timer in S5TIME format.
    Timer(Duration),
    /// Indexed counter in three-digit BCD format.
    Counter(i32),
    /// Days since 1990-01-01.
    Date(NaiveDate),
    /// Eight-byte DATE_AND_TIME in BCD.
    DateTime(NaiveDateTime),
    /// Twelve-byte DTL memory structure.
    DateTimeLong(NaiveDateTime),
    /// Milliseconds since midnight.
    TimeOfDay(NaiveTime),
    /// Three-digit BCD duration and two-bit time base.
    S5Time(Duration),
    /// Signed 32-bit duration in milliseconds.
    Time(Duration),
}

impl Value {
    /// Exact native scalar format carried by this value.
    pub fn scalar_type(&self) -> ScalarType {
        match self {
            Self::Bit(_) => ScalarType::Bit,
            Self::Byte(_) => ScalarType::Byte,
            Self::Char(_) => ScalarType::Char,
            Self::Word(_) => ScalarType::Word,
            Self::Int(_) => ScalarType::Int,
            Self::DWord(_) => ScalarType::DWord,
            Self::DInt(_) => ScalarType::DInt,
            Self::Real(_) => ScalarType::Real,
            Self::String(_) => ScalarType::String,
            Self::WString(_) => ScalarType::WString,
            Self::Timer(_) => ScalarType::Timer,
            Self::Counter(_) => ScalarType::Counter,
            Self::Date(_) => ScalarType::Date,
            Self::DateTime(_) => ScalarType::DateTime,
            Self::DateTimeLong(_) => ScalarType::DateTimeLong,
            Self::TimeOfDay(_) => ScalarType::TimeOfDay,
            Self::S5Time(_) => ScalarType::S5Time,
            Self::Time(_) => ScalarType::Time,
        }
    }
    /// Exact memory footprint; encoding separately qualifies representability.
    pub fn encoded_len(&self) -> usize {
        match self {
            Self::Bit(_) | Self::Byte(_) | Self::Char(_) => 1,
            Self::Word(_)
            | Self::Int(_)
            | Self::Date(_)
            | Self::Timer(_)
            | Self::Counter(_)
            | Self::S5Time(_) => 2,
            Self::DWord(_) | Self::DInt(_) | Self::Real(_) | Self::Time(_) | Self::TimeOfDay(_) => {
                4
            }
            Self::DateTime(_) => 8,
            Self::DateTimeLong(_) => 12,
            Self::String(value) => 2 + value.chars().count(),
            Self::WString(value) => 4 + value.encode_utf16().count() * 2,
        }
    }

    /// Validate the entire value before writing any bytes. No rounding, clamping,
    /// truncation, replacement character, or fabricated calendar value is allowed.
    pub fn encode<B: BufMut>(&self, output: &mut B) -> Result<(), Error> {
        let invalid = |why| Error::Value(why);
        match self {
            Self::Char(value) if u32::from(*value) > 255 => {
                return Err(invalid("CHAR is not Latin-1"))
            }
            Self::String(value)
                if value.chars().count() > 254 || value.chars().any(|c| u32::from(c) > 255) =>
            {
                return Err(invalid("STRING[254] is not representable"))
            }
            Self::WString(value) if value.encode_utf16().count() > 254 => {
                return Err(invalid("WSTRING[254] is not representable"))
            }
            Self::Real(value) if !value.is_finite() => return Err(invalid("non-finite REAL")),
            Self::Counter(value) if !(0..=999).contains(value) => {
                return Err(invalid("COUNTER outside 0..999"))
            }
            Self::Date(value) => {
                let base = NaiveDate::from_ymd_opt(1990, 1, 1).ok_or(invalid("DATE base"))?;
                u16::try_from((*value - base).num_days()).map_err(|_| invalid("DATE range"))?;
            }
            Self::DateTime(value)
                if !(1990..=2089).contains(&value.year())
                    || value.nanosecond() % 1_000_000 != 0 =>
            {
                return Err(invalid("DATE_AND_TIME range or precision"))
            }
            Self::DateTimeLong(value)
                if !(1970..=2262).contains(&value.year())
                    || value.nanosecond() >= 1_000_000_000 =>
            {
                return Err(invalid("DTL range"))
            }
            Self::TimeOfDay(value) if value.nanosecond() % 1_000_000 != 0 => {
                return Err(invalid("TOD precision"))
            }
            Self::Time(value) => {
                exact_millis(*value)?;
                i32::try_from(value.num_milliseconds()).map_err(|_| invalid("TIME range"))?;
            }
            Self::S5Time(value) | Self::Timer(value) => {
                encode_s5time(*value)?;
            }
            _ => {}
        }
        match self {
            Self::Bit(value) => output.put_u8(u8::from(*value)),
            Self::Byte(value) => output.put_u8(*value),
            Self::Char(value) => output.put_u8(*value as u8),
            Self::Word(value) => output.put_u16(*value),
            Self::Int(value) => output.put_i16(*value),
            Self::DWord(value) => output.put_u32(*value),
            Self::DInt(value) => output.put_i32(*value),
            Self::Real(value) => output.put_u32(value.to_bits()),
            Self::String(value) => {
                output.put_u8(254);
                output.put_u8(value.chars().count() as u8);
                for character in value.chars() {
                    output.put_u8(character as u8);
                }
            }
            Self::WString(value) => {
                output.put_u16(254);
                output.put_u16(value.encode_utf16().count() as u16);
                for unit in value.encode_utf16() {
                    output.put_u16(unit);
                }
            }
            Self::Timer(value) | Self::S5Time(value) => output.put_u16(encode_s5time(*value)?),
            Self::Counter(value) => output.put_u16(bcd3(*value as u16)),
            Self::Date(value) => {
                let base = NaiveDate::from_ymd_opt(1990, 1, 1).ok_or(invalid("DATE base"))?;
                output.put_u16(
                    u16::try_from((*value - base).num_days()).map_err(|_| invalid("DATE range"))?,
                );
            }
            Self::DateTime(value) => {
                output.put_u8(bcd2((value.year() % 100) as u8));
                for component in [
                    value.month(),
                    value.day(),
                    value.hour(),
                    value.minute(),
                    value.second(),
                ] {
                    output.put_u8(bcd2(component as u8));
                }
                let millis = value.nanosecond() / 1_000_000;
                output.put_u8(bcd2((millis / 10) as u8));
                output.put_u8(
                    ((millis % 10) as u8) << 4 | (value.weekday().num_days_from_sunday() + 1) as u8,
                );
            }
            Self::DateTimeLong(value) => {
                output.put_u16(value.year() as u16);
                output.put_u8(value.month() as u8);
                output.put_u8(value.day() as u8);
                output.put_u8((value.weekday().num_days_from_sunday() + 1) as u8);
                output.put_u8(value.hour() as u8);
                output.put_u8(value.minute() as u8);
                output.put_u8(value.second() as u8);
                output.put_u32(value.nanosecond());
            }
            Self::TimeOfDay(value) => output
                .put_u32(value.num_seconds_from_midnight() * 1000 + value.nanosecond() / 1_000_000),
            Self::Time(value) => output.put_i32(
                i32::try_from(value.num_milliseconds()).map_err(|_| invalid("TIME range"))?,
            ),
        }
        Ok(())
    }

    /// Decode exactly one fixed scalar or a validated STRING/WSTRING envelope.
    /// String capacity bytes can follow the current value but never substitute for it.
    pub fn decode(kind: ScalarType, input: &[u8]) -> Result<Self, Error> {
        let size = kind.element_bytes();
        if !matches!(kind, ScalarType::String | ScalarType::WString) && input.len() != size {
            return Err(Error::Value("scalar byte count"));
        }
        let two = || u16::from_be_bytes([input[0], input[1]]);
        let four = || u32::from_be_bytes([input[0], input[1], input[2], input[3]]);
        let value = match kind {
            ScalarType::Bit if input[0] <= 1 => Self::Bit(input[0] != 0),
            ScalarType::Byte => Self::Byte(input[0]),
            ScalarType::Char => Self::Char(char::from(input[0])),
            ScalarType::Word => Self::Word(two()),
            ScalarType::Int => Self::Int(two() as i16),
            ScalarType::DWord => Self::DWord(four()),
            ScalarType::DInt => Self::DInt(four() as i32),
            ScalarType::Real => Self::Real(f32::from_bits(four())),
            ScalarType::Date => {
                let base = NaiveDate::from_ymd_opt(1990, 1, 1).ok_or(Error::Value("DATE base"))?;
                Self::Date(
                    base.checked_add_signed(Duration::days(i64::from(two())))
                        .ok_or(Error::Value("DATE range"))?,
                )
            }
            ScalarType::Time => Self::Time(Duration::milliseconds(i64::from(four() as i32))),
            ScalarType::TimeOfDay => {
                let millis = four();
                Self::TimeOfDay(
                    NaiveTime::from_num_seconds_from_midnight_opt(
                        millis / 1000,
                        millis % 1000 * 1_000_000,
                    )
                    .ok_or(Error::Value("TOD range"))?,
                )
            }
            ScalarType::S5Time => Self::S5Time(decode_s5time(two())?),
            ScalarType::Timer => Self::Timer(decode_s5time(two())?),
            ScalarType::Counter => Self::Counter(i32::from(decode_bcd3(two())?)),
            ScalarType::DateTime => {
                let year = i32::from(decimal(input[0])?);
                let year = if year < 90 { 2000 + year } else { 1900 + year };
                let date = NaiveDate::from_ymd_opt(
                    year,
                    u32::from(decimal(input[1])?),
                    u32::from(decimal(input[2])?),
                )
                .ok_or(Error::Value("DATE_AND_TIME calendar"))?;
                if input[7] >> 4 > 9 || !(1..=7).contains(&(input[7] & 15)) {
                    return Err(Error::Value("DATE_AND_TIME final octet"));
                }
                let millis = u32::from(decimal(input[6])?) * 10 + u32::from(input[7] >> 4);
                Self::DateTime(
                    date.and_hms_milli_opt(
                        u32::from(decimal(input[3])?),
                        u32::from(decimal(input[4])?),
                        u32::from(decimal(input[5])?),
                        millis,
                    )
                    .ok_or(Error::Value("DATE_AND_TIME time"))?,
                )
            }
            ScalarType::DateTimeLong => {
                let year = i32::from(two());
                if !(1970..=2262).contains(&year) || !(1..=7).contains(&input[4]) {
                    return Err(Error::Value("DTL year or weekday"));
                }
                let date = NaiveDate::from_ymd_opt(year, u32::from(input[2]), u32::from(input[3]))
                    .ok_or(Error::Value("DTL calendar"))?;
                let nanos = u32::from_be_bytes([input[8], input[9], input[10], input[11]]);
                if nanos >= 1_000_000_000 {
                    return Err(Error::Value("DTL nanoseconds"));
                }
                Self::DateTimeLong(
                    date.and_hms_nano_opt(
                        u32::from(input[5]),
                        u32::from(input[6]),
                        u32::from(input[7]),
                        nanos,
                    )
                    .ok_or(Error::Value("DTL time"))?,
                )
            }
            ScalarType::String => {
                let header = input.get(..2).ok_or(Error::Value("STRING header"))?;
                let [maximum, length] = [usize::from(header[0]), usize::from(header[1])];
                if maximum > 254 || length > maximum || input.len() > 256 {
                    return Err(Error::Value("STRING length"));
                }
                let data = input
                    .get(2..2 + length)
                    .ok_or(Error::Value("STRING data"))?;
                Self::String(data.iter().copied().map(char::from).collect())
            }
            ScalarType::WString => {
                let header = input.get(..4).ok_or(Error::Value("WSTRING header"))?;
                let maximum = usize::from(u16::from_be_bytes([header[0], header[1]]));
                let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
                if maximum > 254
                    || length > maximum
                    || input.len() > 512
                    || !input.len().is_multiple_of(2)
                {
                    return Err(Error::Value("WSTRING length"));
                }
                let data = input
                    .get(4..4 + length * 2)
                    .ok_or(Error::Value("WSTRING data"))?;
                let units: Vec<_> = data
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
                    .collect();
                Self::WString(
                    String::from_utf16(&units).map_err(|_| Error::Value("WSTRING UTF-16"))?,
                )
            }
            _ => {
                return Err(Error::Unsupported {
                    field: "scalar type",
                    value: kind as u64,
                })
            }
        };
        if matches!(value, Self::Real(value) if !value.is_finite()) {
            return Err(Error::Value("non-finite REAL"));
        }
        Ok(value)
    }
}

/// Encode two validated decimal digits.
fn bcd2(value: u8) -> u8 {
    ((value / 10) << 4) | (value % 10)
}

/// Decode BCD without treating A..F as decimal digits.
fn decimal(value: u8) -> Result<u8, Error> {
    if value >> 4 > 9 || value & 15 > 9 {
        return Err(Error::Value("BCD digit"));
    }
    Ok((value >> 4) * 10 + (value & 15))
}

/// Encode three validated decimal digits.
fn bcd3(value: u16) -> u16 {
    ((value / 100) << 8) | (((value / 10) % 10) << 4) | (value % 10)
}

/// Counter values carry neither a time base nor a binary integer sign bit.
fn decode_bcd3(value: u16) -> Result<u16, Error> {
    if value >> 12 != 0 || (value >> 8) & 15 > 9 {
        return Err(Error::Value("three-digit BCD"));
    }
    Ok(((value >> 8) & 15) * 100 + u16::from(decimal(value as u8)?))
}

/// Signed duration must have whole millisecond precision.
fn exact_millis(value: Duration) -> Result<(), Error> {
    if value != Duration::milliseconds(value.num_milliseconds()) {
        return Err(Error::Value("duration millisecond precision"));
    }
    Ok(())
}

/// Select the smallest exact supported S5TIME base; never approximate a command.
fn encode_s5time(value: Duration) -> Result<u16, Error> {
    exact_millis(value)?;
    let millis =
        u64::try_from(value.num_milliseconds()).map_err(|_| Error::Value("negative S5TIME"))?;
    for (base, step) in [(0, 10), (1, 100), (2, 1000), (3, 10_000)] {
        if millis % step == 0 && millis / step <= 999 {
            return Ok(base << 12 | bcd3((millis / step) as u16));
        }
    }
    Err(Error::Value("S5TIME range or precision"))
}

/// The two reserved high bits must be zero and all three BCD digits valid.
fn decode_s5time(value: u16) -> Result<Duration, Error> {
    if value & 0xc000 != 0 {
        return Err(Error::Value("S5TIME reserved bits"));
    }
    let digits = decode_bcd3(value & 0x0fff)?;
    let multiplier = [10, 100, 1000, 10_000][usize::from(value >> 12)];
    Ok(Duration::milliseconds(i64::from(digits) * multiplier))
}
