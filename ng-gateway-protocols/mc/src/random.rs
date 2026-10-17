//! Exact random WORD/DWORD requests and their original response projection.

use crate::{
    device::{Address, Addressing, Device, Unit},
    error::Error,
    frame::{self, Expectation, Format, Route},
};
use bytes::{BufMut, Bytes, BytesMut};

/// Explicit random-access width; device identity alone does not define transfer width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Width {
    /// One sixteen-bit transfer.
    Word,
    /// One thirty-two-bit transfer.
    DoubleWord,
}

impl Width {
    /// Actual original response/write data size in bytes.
    pub fn bytes(self) -> usize {
        match self {
            Self::Word => 2,
            Self::DoubleWord => 4,
        }
    }
}

/// One native random transfer, without a gateway point identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Item {
    /// Original memory address.
    pub address: Address,
    /// Exact transferred width.
    pub width: Width,
}

impl Item {
    /// Qualify native address units and avoid treating a DWORD device as two devices.
    pub fn qualify(self, addressing: Addressing) -> Result<Self, Error> {
        if addressing == Addressing::Legacy {
            return Err(Error::Unsupported {
                feature: "legacy random WORD/DWORD service",
            });
        }
        if self.address.bit.is_some() {
            return Err(Error::Unsupported {
                feature: "bit suffix in random word access",
            });
        }
        if matches!(
            self.address.device,
            Device::Lts | Device::Ltc | Device::Lsts | Device::Lstc
        ) {
            return Err(Error::Unsupported {
                feature: "long timer contacts require coupled current-value read",
            });
        }
        let count = match (self.address.device.unit(), self.width) {
            (Unit::Bit, Width::Word) => 16,
            (Unit::Bit, Width::DoubleWord) => 32,
            (Unit::Word, Width::Word) => 1,
            (Unit::Word, Width::DoubleWord) => 2,
            (Unit::DoubleWord, Width::DoubleWord) => 1,
            (Unit::DoubleWord, Width::Word) => {
                return Err(Error::Unsupported {
                    feature: "WORD access to DWORD device",
                })
            }
        };
        let address = self.address.qualify(addressing, count)?;
        Ok(Self { address, ..self })
    }

    /// Emit one exact original address using the selected native schema.
    fn encode(self, addressing: Addressing, output: &mut BytesMut) -> Result<(), Error> {
        let item = self.qualify(addressing)?;
        encode_address(item.address, addressing, output)
    }
}

/// Emit an already qualified original native device address for either random access unit.
fn encode_address(
    address: Address,
    addressing: Addressing,
    output: &mut BytesMut,
) -> Result<(), Error> {
    let code = address.device.code(addressing)?;
    match addressing {
        Addressing::Standard => {
            output.extend_from_slice(&address.head.to_le_bytes()[..3]);
            output.put_u8(u8::try_from(code).map_err(|_| Error::Field {
                field: "random device code width",
                value: u64::from(code),
            })?);
        }
        Addressing::Extended => {
            output.put_u32_le(address.head);
            output.put_u16_le(code);
        }
        Addressing::Legacy => {
            return Err(Error::Unsupported {
                feature: "legacy random access",
            })
        }
    }
    Ok(())
}

/// One exact native bit write, without boolean truthiness or gateway metadata.
#[derive(Debug, Clone, Copy)]
pub struct BitWriteItem {
    /// Original native bit-device address.
    pub address: Address,
    /// Original ON/OFF intent.
    pub value: bool,
}

/// Explicit random BIT service, including long timer contacts and coils.
#[derive(Debug, Clone)]
pub struct BitWrite {
    /// Original modern device schema.
    pub addressing: Addressing,
    /// Original ordered bit accesses.
    pub items: Vec<BitWriteItem>,
}

impl BitWrite {
    /// Validate the entire command before emitting a request or retaining partial values.
    pub fn encode(
        &self,
        format: Format,
        route: Route,
        serial: Option<u16>,
        timer: u16,
        maximum_access_points: usize,
        maximum_bytes: usize,
    ) -> Result<Bytes, Error> {
        if format == Format::OneE || self.addressing == Addressing::Legacy {
            return Err(Error::Unsupported {
                feature: "legacy random BIT service",
            });
        }
        if self.items.is_empty()
            || self.items.len() > maximum_access_points
            || self.items.len() > 255
        {
            return Err(Error::Capacity {
                resource: "random BIT accesses",
                limit: maximum_access_points.min(255),
            });
        }
        for item in &self.items {
            if item.address.bit.is_some()
                || item.address.device.unit() != Unit::Bit
                || item.address.device == Device::S
            {
                return Err(Error::Unsupported {
                    feature: "random BIT on non-bit device",
                });
            }
            item.address.qualify(self.addressing, 1)?;
        }
        let expected = Expectation {
            format,
            route,
            serial,
            legacy_command: None,
            payload_bytes: 0,
        };
        let mut payload = BytesMut::new();
        payload.put_u16_le(0x1402);
        payload.put_u16_le(if self.addressing == Addressing::Extended {
            3
        } else {
            1
        });
        payload.put_u8(self.items.len() as u8);
        for item in &self.items {
            encode_address(item.address, self.addressing, &mut payload)?;
            if self.addressing == Addressing::Extended {
                payload.put_u16_le(u16::from(item.value));
            } else {
                payload.put_u8(u8::from(item.value));
            }
        }
        frame::request(expected, timer, &payload, maximum_bytes)
    }
}

/// Native random read with separately counted WORD and DWORD request groups.
#[derive(Debug, Clone)]
pub struct Read {
    /// Original address schema.
    pub addressing: Addressing,
    /// WORD items, in their original request order.
    pub words: Vec<Address>,
    /// DWORD items, in their original request order.
    pub double_words: Vec<Address>,
}

impl Read {
    /// Validate count fields and native footprints before retaining a plan.
    pub fn validate(&self, maximum_access_points: usize) -> Result<(), Error> {
        let count = self
            .words
            .len()
            .checked_add(self.double_words.len())
            .ok_or(Error::Capacity {
                resource: "random access points",
                limit: maximum_access_points,
            })?;
        if count == 0
            || count > maximum_access_points
            || self.words.len() > 255
            || self.double_words.len() > 255
        {
            return Err(Error::Capacity {
                resource: "random access points",
                limit: maximum_access_points.min(510),
            });
        }
        for address in &self.words {
            Item {
                address: *address,
                width: Width::Word,
            }
            .qualify(self.addressing)?;
        }
        for address in &self.double_words {
            Item {
                address: *address,
                width: Width::DoubleWord,
            }
            .qualify(self.addressing)?;
        }
        Ok(())
    }

    /// Exact original successful response size; rejected frames carry another native status.
    pub fn payload_bytes(&self) -> usize {
        self.words.len() * 2 + self.double_words.len() * 4
    }

    /// Encode an admitted modern read and keep original count/order as response ownership.
    pub fn encode(
        &self,
        format: Format,
        route: Route,
        serial: Option<u16>,
        timer: u16,
        maximum_access_points: usize,
        maximum_bytes: usize,
    ) -> Result<Bytes, Error> {
        self.validate(maximum_access_points)?;
        if format == Format::OneE {
            return Err(Error::Unsupported {
                feature: "1E random read",
            });
        }
        let expected = Expectation {
            format,
            route,
            serial,
            legacy_command: None,
            payload_bytes: self.payload_bytes(),
        };
        expected.validate(maximum_bytes)?;
        let mut payload = BytesMut::new();
        payload.put_u16_le(0x0403);
        payload.put_u16_le(if self.addressing == Addressing::Extended {
            2
        } else {
            0
        });
        payload.put_u8(self.words.len() as u8);
        payload.put_u8(self.double_words.len() as u8);
        for address in &self.words {
            Item {
                address: *address,
                width: Width::Word,
            }
            .encode(self.addressing, &mut payload)?;
        }
        for address in &self.double_words {
            Item {
                address: *address,
                width: Width::DoubleWord,
            }
            .encode(self.addressing, &mut payload)?;
        }
        frame::request(expected, timer, &payload, maximum_bytes)
    }

    /// Project only an exact fully qualified payload, preserving all original group positions.
    pub fn project(&self, payload: Bytes) -> Result<Vec<Bytes>, Error> {
        self.validate(510)?;
        if payload.len() != self.payload_bytes() {
            return Err(Error::Field {
                field: "random response footprint",
                value: payload.len() as u64,
            });
        }
        let mut values = Vec::with_capacity(self.words.len() + self.double_words.len());
        let mut offset = 0;
        for width in std::iter::repeat_n(Width::Word, self.words.len()).chain(std::iter::repeat_n(
            Width::DoubleWord,
            self.double_words.len(),
        )) {
            values.push(payload.slice(offset..offset + width.bytes()));
            offset += width.bytes();
        }
        Ok(values)
    }
}

/// One completely encoded native random write value, before any SDK transformation.
#[derive(Debug, Clone)]
pub struct WriteItem {
    /// Exact original address/transfer width.
    pub item: Item,
    /// Complete native memory value in little-endian order.
    pub value: Bytes,
}

/// Modern random WORD/DWORD write with original exact grouped counts.
#[derive(Debug, Clone)]
pub struct Write {
    /// Original address schema.
    pub addressing: Addressing,
    /// WORD values in original request order.
    pub words: Vec<WriteItem>,
    /// DWORD values in original request order.
    pub double_words: Vec<WriteItem>,
}

impl Write {
    /// Validate every command before any physical dispatch authority is used.
    pub fn encode(
        &self,
        format: Format,
        route: Route,
        serial: Option<u16>,
        timer: u16,
        maximum_weighted_points: usize,
        maximum_bytes: usize,
    ) -> Result<Bytes, Error> {
        if format == Format::OneE || self.addressing == Addressing::Legacy {
            return Err(Error::Unsupported {
                feature: "legacy random write uses its own native schema",
            });
        }
        let count = self.words.len() + self.double_words.len();
        let weighted = self.words.len() * 12 + self.double_words.len() * 14;
        if count == 0
            || weighted > maximum_weighted_points
            || self.words.len() > 255
            || self.double_words.len() > 255
        {
            return Err(Error::Capacity {
                resource: "random write weighted points",
                limit: maximum_weighted_points,
            });
        }
        let expected = Expectation {
            format,
            route,
            serial,
            legacy_command: None,
            payload_bytes: 0,
        };
        let mut payload = BytesMut::new();
        payload.put_u16_le(0x1402);
        payload.put_u16_le(if self.addressing == Addressing::Extended {
            2
        } else {
            0
        });
        payload.put_u8(self.words.len() as u8);
        payload.put_u8(self.double_words.len() as u8);
        for (items, width) in [
            (&self.words, Width::Word),
            (&self.double_words, Width::DoubleWord),
        ] {
            for value in items {
                if value.item.address.device == Device::S {
                    return Err(Error::Unsupported {
                        feature: "modern S device is read-only",
                    });
                }
                if value.item.width != width || value.value.len() != width.bytes() {
                    return Err(Error::Field {
                        field: "random write value footprint",
                        value: value.value.len() as u64,
                    });
                }
                value.item.encode(self.addressing, &mut payload)?;
                payload.extend_from_slice(&value.value);
            }
        }
        frame::request(expected, timer, &payload, maximum_bytes)
    }
}
