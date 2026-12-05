//! Two-octet S7 endpoint identifiers. CPU defaults are adapter policy.

use crate::error::Error;
use std::{
    fmt::{Display, Formatter, Result as FmtResult},
    str::FromStr,
};

/// The exact two-octet identifier, including its connection resource byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Tsap(u16);

impl Tsap {
    /// Encode the actual three-bit rack and five-bit slot fields without aliasing.
    pub fn station(resource: u8, rack: u8, slot: u8) -> Result<Self, Error> {
        if rack > 7 {
            return Err(Error::Field {
                field: "rack",
                value: u64::from(rack),
            });
        }
        if slot > 31 {
            return Err(Error::Field {
                field: "slot",
                value: u64::from(slot),
            });
        }
        Ok(Self(u16::from_be_bytes([resource, rack * 32 + slot])))
    }
}

impl From<u16> for Tsap {
    fn from(value: u16) -> Self {
        Self(value)
    }
}

impl From<Tsap> for u16 {
    fn from(value: Tsap) -> Self {
        value.0
    }
}

impl From<Tsap> for [u8; 2] {
    fn from(value: Tsap) -> Self {
        value.0.to_be_bytes()
    }
}

impl FromStr for Tsap {
    type Err = Error;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let input = input.trim();
        if let Some((high, low)) = input.split_once(':') {
            let byte = |part: &str| {
                let part = part.trim();
                u8::from_str_radix(
                    part.strip_prefix("0x")
                        .or_else(|| part.strip_prefix("0X"))
                        .unwrap_or(part),
                    16,
                )
                .map_err(|_| Error::Tsap)
            };
            return Ok(Self(u16::from_be_bytes([byte(high)?, byte(low)?])));
        }
        let value = match input
            .strip_prefix("0x")
            .or_else(|| input.strip_prefix("0X"))
        {
            Some(hex) => u16::from_str_radix(hex, 16),
            None => input.parse::<u16>(),
        }
        .map_err(|_| Error::Tsap)?;
        Ok(Self(value))
    }
}

impl Display for Tsap {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        let [high, low] = <[u8; 2]>::from(*self);
        write!(output, "{high:02X}:{low:02X}")
    }
}
