//! Native batch device services and precise bit/word transfer units.

use crate::{
    device::{Address, Addressing, Device, Unit},
    error::Error,
    frame::{self, Expectation, Format, Route},
};
use bytes::{BufMut, Bytes, BytesMut};

/// Actual transfer unit, independent of the native device's stored value type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// One point per addressed bit; two binary nibbles occupy one response octet.
    Bits,
    /// One sixteen-bit word; one word addresses sixteen points on a bit device.
    Words,
}

/// Exact native read/write batch, before frame serial or gateway mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Batch {
    /// Original logical device/head.
    pub address: Address,
    /// Schema selected by the declared peer profile.
    pub addressing: Addressing,
    /// Explicit access unit.
    pub access: Access,
    /// Points in the original command's transfer units.
    pub points: u16,
}

impl Batch {
    /// Validate the whole address footprint and command-specific device admission.
    pub fn validate(self, format: Format, write: bool) -> Result<Self, Error> {
        if (format == Format::OneE) != (self.addressing == Addressing::Legacy) {
            return Err(Error::Unsupported {
                feature: "frame/address schema combination",
            });
        }
        if self.address.bit.is_some() {
            return Err(Error::Unsupported {
                feature: "bit suffix as a native batch transfer",
            });
        }
        if self.points == 0 || format == Format::OneE && self.points > 256 {
            return Err(Error::Field {
                field: "batch points",
                value: u64::from(self.points),
            });
        }
        if write && self.addressing != Addressing::Legacy && self.address.device == Device::S {
            return Err(Error::Unsupported {
                feature: "modern S device is read-only",
            });
        }
        let unit = self.address.device.unit();
        if self.access == Access::Bits && unit != Unit::Bit {
            return Err(Error::Unsupported {
                feature: "bit transfer on non-bit device",
            });
        }
        // Vendor69/86/92: long timer contacts are coupled to current-value
        // reads, and current-value writes require random DWORD access. LZ
        // similarly requires an explicit DWORD-capable command.
        if matches!(
            self.address.device,
            Device::Lts | Device::Ltc | Device::Lsts | Device::Lstc
        ) || self.access == Access::Words && self.address.device == Device::Lz
        {
            return Err(Error::Unsupported {
                feature: "device requires another native service",
            });
        }
        if write && matches!(self.address.device, Device::Ltn | Device::Lstn) {
            return Err(Error::Unsupported {
                feature: "long timer write requires random DWORD service",
            });
        }
        let span = match (self.access, unit) {
            (Access::Words, Unit::Bit) => u32::from(self.points) * 16,
            (Access::Words, Unit::DoubleWord) => {
                let words = match self.address.device {
                    Device::Ltn | Device::Lstn => 4,
                    Device::Lcn => 2,
                    _ => {
                        return Err(Error::Unsupported {
                            feature: "batch access to this DWORD device",
                        })
                    }
                };
                if !self.points.is_multiple_of(words) {
                    return Err(Error::Field {
                        field: "complete long-device transfer words",
                        value: u64::from(self.points),
                    });
                }
                u32::from(self.points / words)
            }
            _ => u32::from(self.points),
        };
        let address = self.address.qualify(self.addressing, span)?;
        Ok(Self { address, ..self })
    }

    /// Exact successful data footprint, including only an unused final bit nibble.
    pub fn payload_bytes(self) -> usize {
        match self.access {
            Access::Bits => usize::from(self.points).div_ceil(2),
            Access::Words => usize::from(self.points) * 2,
        }
    }

    /// Native response expectation remains bound to original command/count/route/serial.
    pub fn expectation(
        self,
        format: Format,
        route: Route,
        serial: Option<u16>,
        write: bool,
    ) -> Result<Expectation, Error> {
        let batch = self.validate(format, write)?;
        let legacy_command = if format == Format::OneE {
            Some(match (batch.access, write) {
                (Access::Bits, false) => 0,
                (Access::Words, false) => 1,
                (Access::Bits, true) => 2,
                (Access::Words, true) => 3,
            })
        } else {
            None
        };
        Ok(Expectation {
            format,
            route,
            serial,
            legacy_command,
            payload_bytes: if write { 0 } else { batch.payload_bytes() },
        })
    }

    /// Encode one exact batch command. Payloads are fully qualified before a frame is emitted.
    pub fn encode(
        self,
        expected: Expectation,
        monitoring_timer: u16,
        data: Option<&[u8]>,
        maximum_bytes: usize,
    ) -> Result<Bytes, Error> {
        let write = data.is_some();
        let batch = self.validate(expected.format, write)?;
        if expected != batch.expectation(expected.format, expected.route, expected.serial, write)? {
            return Err(Error::Field {
                field: "command/response expectation mismatch",
                value: 0,
            });
        }
        if let Some(data) = data {
            if data.len() != batch.payload_bytes() {
                return Err(Error::Field {
                    field: "batch write payload footprint",
                    value: data.len() as u64,
                });
            }
            if batch.access == Access::Bits {
                validate_bits(data, batch.points)?;
            }
        }
        let mut payload = BytesMut::new();
        if expected.format != Format::OneE {
            payload.put_u16_le(if write { 0x1401 } else { 0x0401 });
            payload.put_u16_le(match (batch.addressing, batch.access) {
                (Addressing::Standard, Access::Words) => 0,
                (Addressing::Standard, Access::Bits) => 1,
                (Addressing::Extended, Access::Words) => 2,
                (Addressing::Extended, Access::Bits) => 3,
                _ => {
                    return Err(Error::Unsupported {
                        feature: "modern command schema",
                    })
                }
            });
        }
        let code = batch.address.device.code(batch.addressing)?;
        match batch.addressing {
            Addressing::Standard => {
                let bytes = batch.address.head.to_le_bytes();
                payload.extend_from_slice(&bytes[..3]);
                payload.put_u8(u8::try_from(code).map_err(|_| Error::Field {
                    field: "standard device code width",
                    value: u64::from(code),
                })?);
            }
            Addressing::Legacy | Addressing::Extended => {
                payload.put_u32_le(batch.address.head);
                payload.put_u16_le(code);
            }
        }
        if expected.format == Format::OneE {
            payload.put_u8(if batch.points == 256 {
                0
            } else {
                batch.points as u8
            });
            payload.put_u8(0);
        } else {
            payload.put_u16_le(batch.points);
        }
        if let Some(data) = data {
            payload.extend_from_slice(data);
        }
        frame::request(expected, monitoring_timer, &payload, maximum_bytes)
    }
}

/// Reject invalid nibbles and nonzero dummy data without converting them into boolean truthiness.
pub fn validate_bits(input: &[u8], points: u16) -> Result<(), Error> {
    if points == 0 || input.len() != usize::from(points).div_ceil(2) {
        return Err(Error::Field {
            field: "bit payload length",
            value: input.len() as u64,
        });
    }
    for (index, byte) in input.iter().copied().enumerate() {
        let high = byte >> 4;
        let low = byte & 15;
        if high > 1 || low > 1 || index * 2 + 1 == usize::from(points) && low != 0 {
            return Err(Error::Field {
                field: "bit payload nibble",
                value: u64::from(byte),
            });
        }
    }
    Ok(())
}

/// Encode native bit points in original order, with an explicit final zero dummy nibble.
pub fn pack_bits(values: &[bool]) -> Result<Bytes, Error> {
    if values.is_empty() || values.len() > usize::from(u16::MAX) {
        return Err(Error::Capacity {
            resource: "bit values",
            limit: usize::from(u16::MAX),
        });
    }
    let mut output = BytesMut::with_capacity(values.len().div_ceil(2));
    for pair in values.chunks(2) {
        output.put_u8((u8::from(pair[0]) << 4) | pair.get(1).map_or(0, |value| u8::from(*value)));
    }
    Ok(output.freeze())
}

/// Original eight-byte LTN/LSTN batch-read record, including system-owned bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LongTimer {
    /// Current value in the first two words, preserved as raw unsigned bits.
    pub current: u32,
    /// Original third word; bit0 is coil, bit1 is contact and bits2..15 belong to the system.
    pub status: u16,
    /// Original fourth word is system-owned and is never normalized to zero.
    pub system: u16,
}

impl TryFrom<&[u8]> for LongTimer {
    type Error = Error;
    fn try_from(input: &[u8]) -> Result<Self, Error> {
        if input.len() != 8 {
            return Err(Error::Field {
                field: "long timer record bytes",
                value: input.len() as u64,
            });
        }
        Ok(Self {
            current: u32::from_le_bytes([input[0], input[1], input[2], input[3]]),
            status: u16::from_le_bytes([input[4], input[5]]),
            system: u16::from_le_bytes([input[6], input[7]]),
        })
    }
}
