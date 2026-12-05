//! Exact native BCD, whole-field unavailable/error markers, calendar and unit facts.

use crate::{error::Error, identity::Profile};
use std::{
    fmt::{Display, Formatter, Result as FmtResult},
    str::FromStr,
};

/// A complete original field can be present, unsupported or erroneous without invalidating siblings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State<T> {
    /// A validated original native value.
    Present(T),
    /// Every original field octet, including its unit, was FFH.
    Unsupported,
    /// Every original field octet was EEH.
    Faulty,
}
impl<T> State<T> {
    /// Retain native markers only when the complete original field has the exact marker shape.
    pub fn marker(input: &[u8]) -> Option<Self> {
        if !input.is_empty() && input.iter().all(|byte| *byte == 0xff) {
            Some(Self::Unsupported)
        } else if !input.is_empty() && input.iter().all(|byte| *byte == 0xee) {
            Some(Self::Faulty)
        } else {
            None
        }
    }
}

/// Exact native decimal, before any host floating conversion or engineering transform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decimal {
    /// Signed integer mantissa; a highest F nibble is a sign marker, never a digit.
    pub mantissa: i64,
    /// Decimal fraction digits in the original field schema.
    pub decimals: u8,
}
impl Decimal {
    /// Decode one to eight original little-endian BCD octets with the CJ/T188 F-nibble sign.
    pub fn decode(input: &[u8], decimals: u8) -> Result<Self, Error> {
        if input.is_empty() || input.len() > 8 || decimals > 16 {
            return Err(Error::Field {
                field: "BCD width/decimals",
                value: input.len() as u64,
            });
        }
        let mut magnitude = 0u64;
        let mut multiplier = 1u64;
        let mut negative = false;
        for (index, &byte) in input.iter().enumerate() {
            let low = byte & 15;
            let mut high = byte >> 4;
            if index + 1 == input.len() && high == 15 {
                negative = true;
                high = 0;
            }
            if low > 9 || high > 9 {
                return Err(Error::Field {
                    field: "BCD digit",
                    value: u64::from(byte),
                });
            }
            magnitude += u64::from(low + 10 * high) * multiplier;
            if index + 1 != input.len() {
                multiplier *= 100;
            }
        }
        let mantissa = i64::try_from(magnitude).map_err(|_| Error::Field {
            field: "BCD mantissa",
            value: magnitude,
        })?;
        Ok(Self {
            mantissa: if negative { -mantissa } else { mantissa },
            decimals,
        })
    }
}

/// Protocol quantity dimensions; a unit must match its original field dimension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dimension {
    /// Accumulated energy.
    Energy,
    /// Energy per time or power.
    Power,
    /// Accumulated volume.
    Volume,
    /// Volume per time.
    Flow,
}

/// One exact standard unit byte with a rational basis multiplier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unit(u8);
impl Unit {
    /// Apply the published edition's unit-code allowlist to native data.
    pub(crate) fn from_wire(profile: Profile, code: u8) -> Result<Self, Error> {
        if profile == Profile::Standard2004
            && !matches!(
                code,
                0x01 | 0x02
                    | 0x05
                    | 0x08
                    | 0x0a
                    | 0x0b
                    | 0x0e
                    | 0x11
                    | 0x13
                    | 0x14
                    | 0x17
                    | 0x1a
                    | 0x29
                    | 0x2c
                    | 0x32
                    | 0x35
            )
        {
            return Err(Error::Field {
                field: "CJ/T188-2004 Table 13 unit code",
                value: u64::from(code),
            });
        }
        Self::try_from(code)
    }

    /// Return the native quantity dimension, retaining the original code separately.
    pub fn dimension(self) -> Dimension {
        match self.0 {
            0x01..=0x13 => Dimension::Energy,
            0x14..=0x1c | 0x40 | 0x43..=0x4b => Dimension::Power,
            0x29..=0x2e => Dimension::Volume,
            _ => Dimension::Flow,
        }
    }
    /// Exact numerator/denominator to Joules, Watts, cubic metres or cubic metres per hour.
    pub fn basis_factor(self) -> (u64, u64) {
        let (base, power, denominator) = match self.0 {
            0x01 => (1, 0, 1),
            0x02..=0x0a => (
                3600u64 * 1000u64.pow(u32::from((self.0 - 2) / 3)),
                (self.0 - 2) % 3,
                1,
            ),
            0x0b..=0x13 => (
                1000u64.pow(1 + u32::from((self.0 - 0x0b) / 3)),
                (self.0 - 0x0b) % 3,
                1,
            ),
            0x14..=0x1c => (
                1000u64.pow(u32::from((self.0 - 0x14) / 3)),
                (self.0 - 0x14) % 3,
                1,
            ),
            0x29..=0x2b => (1, self.0 - 0x29, 1000),
            0x2c..=0x2e => (1, self.0 - 0x2c, 1),
            0x32..=0x34 => (1, self.0 - 0x32, 1000),
            0x35..=0x37 => (1, self.0 - 0x35, 1),
            0x40 => (1, 0, 3600),
            _ => (
                1000u64.pow(1 + u32::from((self.0 - 0x43) / 3)),
                (self.0 - 0x43) % 3,
                3600,
            ),
        };
        (base * 10u64.pow(u32::from(power)), denominator)
    }
}
impl TryFrom<u8> for Unit {
    type Error = Error;
    fn try_from(value: u8) -> Result<Self, Error> {
        if matches!(value,0x01..=0x1c|0x29..=0x2e|0x32..=0x37|0x40|0x43..=0x4b) {
            Ok(Self(value))
        } else {
            Err(Error::Field {
                field: "unit code",
                value: u64::from(value),
            })
        }
    }
}
impl From<Unit> for u8 {
    fn from(value: Unit) -> Self {
        value.0
    }
}
impl FromStr for Unit {
    type Err = Error;
    fn from_str(value: &str) -> Result<Self, Error> {
        let code = match value {
            "J" => 0x01,
            "Wh" => 0x02,
            "Wh×10" => 0x03,
            "Wh×100" => 0x04,
            "kWh" => 0x05,
            "kWh×10" => 0x06,
            "kWh×100" => 0x07,
            "MWh" => 0x08,
            "MWh×10" => 0x09,
            "MWh×100" => 0x0a,
            "kJ" => 0x0b,
            "kJ×10" => 0x0c,
            "kJ×100" => 0x0d,
            "MJ" => 0x0e,
            "MJ×10" => 0x0f,
            "MJ×100" => 0x10,
            "GJ" => 0x11,
            "GJ×10" => 0x12,
            "GJ×100" => 0x13,
            "W" => 0x14,
            "W×10" => 0x15,
            "W×100" => 0x16,
            "kW" => 0x17,
            "kW×10" => 0x18,
            "kW×100" => 0x19,
            "MW" => 0x1a,
            "MW×10" => 0x1b,
            "MW×100" => 0x1c,
            "L" => 0x29,
            "L×10" => 0x2a,
            "L×100" => 0x2b,
            "m³" | "m3" => 0x2c,
            "m³×10" => 0x2d,
            "m³×100" => 0x2e,
            "L/h" => 0x32,
            "L/h×10" => 0x33,
            "L/h×100" => 0x34,
            "m³/h" | "m3/h" => 0x35,
            "m³/h×10" => 0x36,
            "m³/h×100" => 0x37,
            "J/h" => 0x40,
            "kJ/h" => 0x43,
            "kJ/h×10" => 0x44,
            "kJ/h×100" => 0x45,
            "MJ/h" => 0x46,
            "MJ/h×10" => 0x47,
            "MJ/h×100" => 0x48,
            "GJ/h" => 0x49,
            "GJ/h×10" => 0x4a,
            "GJ/h×100" => 0x4b,
            _ => {
                return Err(Error::Unsupported {
                    feature: "unqualified engineering output unit",
                })
            }
        };
        Ok(Self(code))
    }
}

/// Original local calendar fields; UTC interpretation belongs only to an explicit adapter policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Calendar {
    /// Full original four-digit Gregorian year.
    pub year: u16,
    /// Calendar month.
    pub month: u8,
    /// Calendar day.
    pub day: u8,
    /// Local hour.
    pub hour: u8,
    /// Local minute.
    pub minute: u8,
    /// Local second.
    pub second: u8,
}
impl Calendar {
    /// Decode exact ss/mm/hh/DD/MM/YY/CC original octets and validate Gregorian boundaries.
    pub fn decode(input: &[u8]) -> Result<Self, Error> {
        if input.len() != 7 {
            return Err(Error::Field {
                field: "calendar width",
                value: input.len() as u64,
            });
        }
        let mut digits = [0u8; 7];
        for (index, &byte) in input.iter().enumerate() {
            if byte & 15 > 9 || byte >> 4 > 9 {
                return Err(Error::Field {
                    field: "calendar BCD",
                    value: u64::from(byte),
                });
            }
            digits[index] = (byte >> 4) * 10 + (byte & 15);
        }
        let [second, minute, hour, day, month, year, century] = digits;
        let year = u16::from(century) * 100 + u16::from(year);
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let maximum = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if leap => 29,
            2 => 28,
            _ => 0,
        };
        if year == 0 || day == 0 || day > maximum || hour > 23 || minute > 59 || second > 59 {
            return Err(Error::Field {
                field: "Gregorian calendar",
                value: u64::from(year),
            });
        }
        Ok(Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
        })
    }
}

/// Exact raw ST, including the vendor-owned second octet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Status(pub u16);

impl Display for Decimal {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        let magnitude = self.mantissa.unsigned_abs();
        let scale = 10u64.pow(u32::from(self.decimals));
        if self.mantissa < 0 {
            f.write_str("-")?;
        }
        if self.decimals == 0 {
            write!(f, "{magnitude}")
        } else {
            write!(
                f,
                "{}.{:0width$}",
                magnitude / scale,
                magnitude % scale,
                width = usize::from(self.decimals)
            )
        }
    }
}
