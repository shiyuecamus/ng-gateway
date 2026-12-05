//! Data identifiers retain their complete original width and byte order.

use crate::{control::Version, error::Error};
use std::{
    fmt::{Display, Formatter, Result as FmtResult},
    str::FromStr,
};

/// A native identifier; selecting 1997 must validate that no high bits are lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Di(pub u32);

impl Di {
    /// Select the exact native identifier width, rejecting truncation.
    pub fn width(self, version: Version) -> Result<usize, Error> {
        match version {
            Version::V1997 if self.0 > u32::from(u16::MAX) => Err(Error::Field {
                field: "1997 DI width",
                value: u64::from(self.0),
            }),
            Version::V1997 => Ok(2),
            Version::V2007 => Ok(4),
        }
    }
    /// Read only the original version-qualified identifier prefix.
    pub fn decode(input: &[u8], version: Version) -> Result<Self, Error> {
        let width = match version {
            Version::V1997 => 2,
            Version::V2007 => 4,
        };
        let bytes = input.get(..width).ok_or(Error::Truncated {
            field: "DI",
            needed: width,
            available: input.len(),
        })?;
        let mut raw = [0; 4];
        raw[..width].copy_from_slice(bytes);
        Ok(Self(u32::from_le_bytes(raw)))
    }
}
impl FromStr for Di {
    type Err = Error;
    fn from_str(value: &str) -> Result<Self, Error> {
        if !matches!(value.len(), 4 | 8) || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(Error::Field {
                field: "DI hexadecimal digits",
                value: value.len() as u64,
            });
        }
        u32::from_str_radix(value, 16)
            .map(Self)
            .map_err(|_| Error::Field {
                field: "DI",
                value: 0,
            })
    }
}
impl Display for Di {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        write!(f, "{:08X}", self.0)
    }
}
