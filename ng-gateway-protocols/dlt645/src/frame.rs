//! Bounded frame admission and noise resynchronization without I/O or SDK traits.

use crate::{
    address::Address,
    control::{Control, Version},
    error::Error,
};
use bytes::{Bytes, BytesMut};

/// Maximum original read data field in both admitted editions.
pub const MAX_DATA_BYTES: usize = 200;
/// Complete native read frame bound, excluding wakeup/noise octets.
pub const MAX_FRAME_BYTES: usize = MAX_DATA_BYTES + 12;

/// One native frame whose owned data octets have the 0x33 bias removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// Original six-octet meter identity, before any gateway route projection.
    pub address: Address,
    /// Exact original control byte; semantic use also requires the configured edition.
    pub control: Control,
    /// Original data octets after removing the uniform 0x33 bias exactly once.
    pub data: Bytes,
}

impl Frame {
    /// Encode exactly one native frame, allocating once for the entire wire object.
    pub fn encode(&self) -> Result<Bytes, Error> {
        if self.data.len() > MAX_DATA_BYTES {
            return Err(Error::Capacity {
                resource: "frame data bytes",
                limit: MAX_DATA_BYTES,
            });
        }
        let mut output = BytesMut::with_capacity(12 + self.data.len());
        output.extend_from_slice(&[0x68]);
        output.extend_from_slice(self.address.bytes());
        output.extend_from_slice(&[0x68, self.control.0, self.data.len() as u8]);
        output.extend(self.data.iter().map(|value| value.wrapping_add(0x33)));
        let checksum = output
            .iter()
            .fold(0u8, |sum, value| sum.wrapping_add(*value));
        output.extend_from_slice(&[checksum, 0x16]);
        Ok(output.freeze())
    }
    /// Validate an exact complete frame and remove bias in its owned bounded buffer.
    pub fn decode(mut input: BytesMut, version: Version) -> Result<Self, Error> {
        let length = validated_length(&input)?;
        if input.len() != length {
            return Err(Error::Field {
                field: "exact frame length",
                value: input.len() as u64,
            });
        }
        let mut address = [0; 6];
        address.copy_from_slice(&input[1..7]);
        let address = Address::try_from(address)?;
        let control = Control(input[8]);
        control.function(version)?;
        if (!control.is_response() && (control.0 & 0x60 != 0))
            || (control.is_exception() && control.has_more())
        {
            return Err(Error::Field {
                field: "control flags",
                value: u64::from(control.0),
            });
        }
        for byte in &mut input[10..length - 2] {
            *byte = byte.wrapping_sub(0x33);
        }
        let data = input.freeze().slice(10..length - 2);
        Ok(Self {
            address,
            control,
            data,
        })
    }
}

/// Exact progress made by scanning a bounded transport buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scan {
    /// Discard only proven noise and retain the original partial candidate.
    More { discard: usize },
    /// A complete checksum-qualified native frame follows proven noise.
    Complete { discard: usize, bytes: usize },
}
impl Scan {
    /// Examine each noise octet at most once; malformed candidates cannot retain unbounded input.
    pub fn inspect(input: &[u8]) -> Self {
        let mut offset = 0;
        while offset < input.len() {
            if input[offset] != 0x68 {
                offset += 1;
                continue;
            }
            let candidate = &input[offset..];
            if candidate.len() < 10 {
                return Self::More { discard: offset };
            }
            if candidate[7] != 0x68 || usize::from(candidate[9]) > MAX_DATA_BYTES {
                offset += 1;
                continue;
            }
            let bytes = 12 + usize::from(candidate[9]);
            if candidate.len() < bytes {
                return Self::More { discard: offset };
            }
            if validated_length(&candidate[..bytes]).is_ok() {
                return Self::Complete {
                    discard: offset,
                    bytes,
                };
            }
            offset += 1;
        }
        Self::More { discard: offset }
    }
}
fn validated_length(input: &[u8]) -> Result<usize, Error> {
    if input.len() < 12 {
        return Err(Error::Truncated {
            field: "frame",
            needed: 12,
            available: input.len(),
        });
    }
    if input[0] != 0x68 || input[7] != 0x68 {
        return Err(Error::Field {
            field: "start characters",
            value: u64::from(input[0]),
        });
    }
    let data = usize::from(input[9]);
    if data > MAX_DATA_BYTES {
        return Err(Error::Capacity {
            resource: "read data bytes",
            limit: MAX_DATA_BYTES,
        });
    }
    let length = 12 + data;
    if input.len() < length {
        return Err(Error::Truncated {
            field: "data and trailer",
            needed: length,
            available: input.len(),
        });
    }
    if input[length - 1] != 0x16 {
        return Err(Error::Field {
            field: "stop character",
            value: u64::from(input[length - 1]),
        });
    }
    let checksum = input[..length - 2]
        .iter()
        .fold(0u8, |sum, value| sum.wrapping_add(*value));
    if checksum != input[length - 2] {
        return Err(Error::Checksum);
    }
    Ok(length)
}
