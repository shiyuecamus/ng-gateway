//! Six native BCD octets; textual and wire identities have one checked conversion.

use crate::error::Error;
use std::{
    fmt::{Display, Formatter, Result as FmtResult},
    str::FromStr,
};

/// A validated wire address, including explicit wildcard or broadcast addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Address([u8; 6]);

impl Address {
    /// The native broadcast address; its successful send cannot prove peer acceptance.
    pub const BROADCAST: Self = Self([0x99; 6]);

    /// Borrow native little-endian octets without another copy.
    pub fn bytes(&self) -> &[u8; 6] {
        &self.0
    }

    /// A governed request requires exactly one concrete meter address.
    pub fn is_unicast(self) -> bool {
        self != Self::BROADCAST && !self.0.contains(&0xaa)
    }
}

impl TryFrom<[u8; 6]> for Address {
    type Error = Error;
    fn try_from(value: [u8; 6]) -> Result<Self, Self::Error> {
        for byte in value {
            if byte != 0xaa && (byte & 0x0f > 9 || byte >> 4 > 9) {
                return Err(Error::Field {
                    field: "BCD address octet",
                    value: u64::from(byte),
                });
            }
        }
        Ok(Self(value))
    }
}

impl FromStr for Address {
    type Err = Error;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.len() != 12 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(Error::Field {
                field: "12 decimal address digits",
                value: value.len() as u64,
            });
        }
        let mut bytes = [0; 6];
        for (i, pair) in value.as_bytes().as_chunks::<2>().0.iter().enumerate() {
            bytes[5 - i] = ((pair[0] - b'0') << 4) | (pair[1] - b'0');
        }
        Ok(Self(bytes))
    }
}

impl Display for Address {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        for byte in self.0.iter().rev() {
            write!(f, "{byte:02X}")?;
        }
        Ok(())
    }
}
