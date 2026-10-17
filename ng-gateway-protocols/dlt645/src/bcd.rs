//! Exact little-endian BCD mantissas; host scaling never enters native parsing.

use crate::error::Error;
use bytes::{Bytes, BytesMut};

/// An exact sign and integer magnitude before any host decimal scaling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Number {
    /// Exact integer mantissa; it has not been narrowed through floating point.
    pub magnitude: u64,
    /// Sign carried only when the declared native format reserves bit 7.
    pub negative: bool,
}

impl Number {
    /// Decode one to eight original octets with optional sign in bit 7 of the final octet.
    pub fn decode(input: &[u8], signed: bool) -> Result<Self, Error> {
        if input.is_empty() || input.len() > 8 {
            return Err(Error::Capacity {
                resource: "BCD octets (1..8)",
                limit: 8,
            });
        }
        let mut magnitude = 0;
        let mut multiplier = 1;
        let mut negative = false;
        for (index, &raw) in input.iter().enumerate() {
            let last = index + 1 == input.len();
            let byte = if signed && last {
                negative = raw & 0x80 != 0;
                raw & 0x7f
            } else {
                raw
            };
            let low = byte & 0x0f;
            let high = byte >> 4;
            if low > 9 || high > 9 {
                return Err(Error::Field {
                    field: "BCD digit",
                    value: u64::from(raw),
                });
            }
            magnitude += u64::from(low + 10 * high) * multiplier;
            if !last {
                multiplier *= 100;
            }
        }
        Ok(Self {
            magnitude,
            negative,
        })
    }
    /// Encode the exact declared native width, without rounding, saturation or omitted zero octets.
    pub fn encode(self, width: usize, signed: bool) -> Result<Bytes, Error> {
        if width == 0 || width > 8 {
            return Err(Error::Capacity {
                resource: "BCD octets (1..8)",
                limit: 8,
            });
        }
        if self.negative && !signed {
            return Err(Error::Field {
                field: "unsigned BCD sign",
                value: 1,
            });
        }
        let mut rest = self.magnitude;
        let mut output = BytesMut::with_capacity(width);
        for _ in 0..width {
            let low = (rest % 10) as u8;
            rest /= 10;
            let high = (rest % 10) as u8;
            rest /= 10;
            let byte = low | high << 4;
            output.extend_from_slice(&[byte]);
        }
        if rest != 0 {
            return Err(Error::Capacity {
                resource: "BCD magnitude",
                limit: width,
            });
        }
        if signed {
            let last = output.len() - 1;
            if output[last] & 0x80 != 0 {
                return Err(Error::Capacity {
                    resource: "signed BCD magnitude",
                    limit: width,
                });
            }
            if self.negative {
                output[last] |= 0x80;
            }
        }
        Ok(output.freeze())
    }
}
