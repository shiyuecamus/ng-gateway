//! Original edition, seven-octet BCD address, meter type and identifier facts.

use crate::error::Error;
use std::{
    fmt::{Display, Formatter, Result as FmtResult},
    str::FromStr,
};

/// An explicitly selected native edition; no runtime fallback is inferred.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version {
    /// Original 2004 service/profile.
    V2004,
    /// Original 2018 service/profile with explicit D3 transfer mode.
    V2018,
}

/// A qualified original edition or independently documented manufacturer profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    /// CJ/T 188-2004 unencrypted exchange using the Table 5 DI0/DI1 notation.
    Standard2004,
    /// Original 2018 plaintext records and explicit cipher indication.
    Standard2018,
    /// Yidu optical water-meter V1.2, with high-first DI and reserved zero fields.
    YiduWaterV12,
}
impl From<Profile> for Version {
    fn from(profile: Profile) -> Self {
        match profile {
            Profile::Standard2018 => Self::V2018,
            Profile::Standard2004 | Profile::YiduWaterV12 => Self::V2004,
        }
    }
}
impl Profile {
    /// Encode the explicitly qualified identifier order; no response probing is permitted.
    pub fn identifier_bytes(self, di: Di) -> [u8; 2] {
        match self {
            // Table 5 lists the printed identifier as DI0/DI1, already in frame order.
            Self::Standard2004 => di.0.to_be_bytes(),
            // Table 10 lists DI1/DI0; frames in Tables 6 and 7 carry DI0 before DI1.
            Self::Standard2018 => di.0.to_le_bytes(),
            Self::YiduWaterV12 => di.0.to_be_bytes(),
        }
    }
}

/// Original meter family; unknown types never become a custom schema implicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    /// Water meter codes 10H..19H.
    Water,
    /// Heat/cooling meter codes 20H..29H.
    Heat,
    /// Gas meter codes 30H..39H.
    Gas,
    /// Explicit additional meter codes 40H..49H.
    Other,
}

/// Complete native meter type octet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MeterType(u8);
impl MeterType {
    /// Cold-water native type.
    pub const COLD_WATER: Self = Self(0x10);
    /// Native heat meter type.
    pub const HEAT: Self = Self(0x20);
    /// Native gas meter type.
    pub const GAS: Self = Self(0x30);
    /// Determine family only for a valid original native type.
    pub fn family(self) -> Family {
        match self.0 {
            0x10..=0x19 => Family::Water,
            0x20..=0x29 => Family::Heat,
            0x30..=0x39 => Family::Gas,
            _ => Family::Other,
        }
    }
}
impl TryFrom<u8> for MeterType {
    type Error = Error;
    fn try_from(value: u8) -> Result<Self, Error> {
        if matches!(value,0x10..=0x19|0x20..=0x29|0x30..=0x39|0x40..=0x49) {
            Ok(Self(value))
        } else {
            Err(Error::Field {
                field: "meter type",
                value: u64::from(value),
            })
        }
    }
}
impl From<MeterType> for u8 {
    fn from(value: MeterType) -> Self {
        value.0
    }
}
impl Display for MeterType {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        write!(f, "{:02X}", self.0)
    }
}

/// Exact seven-octet native address, including explicitly represented wildcard octets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Address([u8; 7]);
impl Address {
    /// Borrow the original low-octet-first address without allocation.
    pub fn bytes(&self) -> &[u8; 7] {
        &self.0
    }
    /// Addressed read admission does not permit broadcast or wildcard routes.
    pub fn is_unicast(self, version: Version) -> bool {
        (version != Version::V2018 || self.0 != [0x99; 7]) && !self.0.contains(&0xaa)
    }
}
impl TryFrom<[u8; 7]> for Address {
    type Error = Error;
    fn try_from(value: [u8; 7]) -> Result<Self, Error> {
        for byte in value {
            if byte != 0xaa && (byte & 15 > 9 || byte >> 4 > 9) {
                return Err(Error::Field {
                    field: "BCD address",
                    value: u64::from(byte),
                });
            }
        }
        Ok(Self(value))
    }
}
impl FromStr for Address {
    type Err = Error;
    fn from_str(value: &str) -> Result<Self, Error> {
        if value.len() != 14 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(Error::Field {
                field: "14 decimal address digits",
                value: value.len() as u64,
            });
        }
        let mut raw = [0; 7];
        for (index, pair) in value.as_bytes().as_chunks::<2>().0.iter().enumerate() {
            raw[6 - index] = (pair[0] - b'0') << 4 | (pair[1] - b'0');
        }
        Ok(Self(raw))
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

/// Exact two-octet identifier; schemas qualify its meaning independently of its wire identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Di(pub u16);
impl FromStr for Di {
    type Err = Error;
    fn from_str(value: &str) -> Result<Self, Error> {
        if value.len() != 4 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(Error::Field {
                field: "four hexadecimal DI digits",
                value: value.len() as u64,
            });
        }
        u16::from_str_radix(value, 16)
            .map(Self)
            .map_err(|_| Error::Field {
                field: "DI",
                value: 0,
            })
    }
}
impl Display for Di {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        write!(f, "{:04X}", self.0)
    }
}
