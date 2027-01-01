//! S7ANY requests and exact ReadVar/WriteVar application acknowledgements.

use crate::{
    address::{self, Address},
    error::Error,
    pdu::{Kind, Pdu},
    scalar::{Area, ReturnCode, ScalarType},
    value::Value,
};
use bytes::{BufMut, Bytes, BytesMut};

/// One native memory request. Composite scalar formats are mapped to BYTE access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Variable {
    /// Native memory format, independent of the actual wire access unit.
    pub transport_size: ScalarType,
    /// Number of fixed-size elements; composite scalar formats require one.
    pub count: u16,
    /// Data block number for DB/DI, otherwise zero.
    pub db_number: u16,
    /// Native memory area.
    pub area: Area,
    /// Byte offset, or timer/counter index in an indexed area.
    pub byte_address: u32,
    /// Addressed bit for a scalar bit, otherwise zero.
    pub bit_index: u8,
}

impl TryFrom<&Address> for Variable {
    type Error = Error;

    fn try_from(address: &Address) -> Result<Self, Error> {
        let value = Self {
            transport_size: address
                .transport_size
                .try_into()
                .map_err(|_| Error::Address("scalar format".into()))?,
            count: 1,
            db_number: address.db_number,
            area: address
                .area
                .try_into()
                .map_err(|_| Error::Address("memory area".into()))?,
            byte_address: address.byte_address,
            bit_index: address.bit_index,
        };
        value.validate()?;
        Ok(value)
    }
}

impl Variable {
    /// Qualify count, address units, type/area and complete native address range.
    pub fn validate(self) -> Result<(), Error> {
        if self.count == 0 || self.bit_index > 7 {
            return Err(Error::Value("variable count or bit"));
        }
        if self.transport_size != ScalarType::Bit && self.bit_index != 0 {
            return Err(Error::Value("non-bit variable offset"));
        }
        if matches!(
            self.transport_size,
            ScalarType::Bit | ScalarType::String | ScalarType::WString
        ) && self.count != 1
        {
            return Err(Error::Unsupported {
                field: "composite or bit array",
                value: u64::from(self.count),
            });
        }
        if !matches!(self.area, Area::DB | Area::DI) && self.db_number != 0 {
            return Err(Error::Value("non-DB block number"));
        }
        let indexed = matches!(self.area, Area::T | Area::C);
        if indexed != matches!(self.transport_size, ScalarType::Timer | ScalarType::Counter)
            || self.area == Area::T && self.transport_size != ScalarType::Timer
            || self.area == Area::C && self.transport_size != ScalarType::Counter
        {
            return Err(Error::Value("indexed area/type mismatch"));
        }
        if matches!(
            self.transport_size,
            ScalarType::IECTimer | ScalarType::IECEvent | ScalarType::HSCounter
        ) {
            return Err(Error::Unsupported {
                field: "scalar format",
                value: self.transport_size as u64,
            });
        }
        let extent = if indexed {
            u32::from(self.count)
        } else {
            self.byte_len() as u32
        };
        let maximum = if indexed {
            0x00ff_ffff
        } else {
            address::BYTE_SPACE
        };
        if self
            .byte_address
            .checked_add(extent)
            .is_none_or(|end| end > maximum)
        {
            return Err(Error::Address(
                "variable crosses native address range".into(),
            ));
        }
        Ok(())
    }

    /// Exact response memory size; scalar BIT occupies one response octet.
    pub fn byte_len(self) -> usize {
        usize::from(self.count) * self.transport_size.element_bytes()
    }

    /// Advance in native addressing units when a fixed-size read is split.
    pub fn advance(self, elements: usize) -> Result<Self, Error> {
        let stride = if matches!(self.area, Area::T | Area::C) {
            1
        } else {
            self.transport_size.element_bytes()
        };
        let offset = elements
            .checked_mul(stride)
            .and_then(|offset| u32::try_from(offset).ok())
            .ok_or(Error::Value("variable offset"))?;
        let mut next = self;
        next.byte_address = next
            .byte_address
            .checked_add(offset)
            .ok_or(Error::Value("variable address overflow"))?;
        Ok(next)
    }

    /// Wire access describes memory bytes, not local composite type discriminants.
    fn encode(self, actual_bytes: Option<usize>, output: &mut BytesMut) -> Result<(), Error> {
        self.validate()?;
        let (wire_type, count, address) = if matches!(self.area, Area::T | Area::C) {
            (self.transport_size as u8, self.count, self.byte_address)
        } else if self.transport_size == ScalarType::Bit {
            (1, 1, self.byte_address * 8 + u32::from(self.bit_index))
        } else {
            let length = actual_bytes.unwrap_or(self.byte_len());
            (
                2,
                u16::try_from(length).map_err(|_| Error::Value("S7ANY byte count"))?,
                self.byte_address * 8,
            )
        };
        output.extend_from_slice(&[0x12, 10, 0x10, wire_type]);
        output.put_u16(count);
        output.put_u16(self.db_number);
        output.put_u8(self.area as u8);
        let bytes = address.to_be_bytes();
        output.extend_from_slice(&bytes[1..]);
        Ok(())
    }
}

/// Original item status and its bounded native payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadItem<'a> {
    /// Raw peer return code, including unknown vendor codes.
    pub return_code: ReturnCode,
    /// Actual response data transport size.
    pub transport_size: u8,
    /// Original length in the transport size's declared unit.
    pub length: u16,
    /// Only this item's declared data bytes.
    pub data: &'a [u8],
}

/// Parse all declared read items, including padding and complete tail qualification.
pub fn read_items(input: &[u8], count: usize) -> Result<Vec<ReadItem<'_>>, Error> {
    if count == 0 || count > 255 {
        return Err(Error::Value("read item count"));
    }
    let mut rest = input;
    let mut result = Vec::with_capacity(count);
    for index in 0..count {
        let header = rest.get(..4).ok_or(Error::Value("read item header"))?;
        let code = ReturnCode::try_from(header[0]).map_err(|_| Error::Value("return code"))?;
        let size = u16::from_be_bytes([header[2], header[3]]);
        let bytes = match header[1] {
            3 => usize::from(size).div_ceil(8),
            4 | 5 if size % 8 == 0 => usize::from(size / 8),
            6 | 7 | 9 => usize::from(size),
            // An unsuccessful item has no data. Its length field is not a
            // successful payload length (Snap7, for example, returns four).
            0 if code != ReturnCode::Success => 0,
            _ => return Err(Error::Value("read transport size or length unit")),
        };
        if code != ReturnCode::Success && header[1] != 0 && size != 0 {
            return Err(Error::Value("failed item carries data"));
        }
        let data = rest
            .get(4..4 + bytes)
            .ok_or(Error::Value("read item payload"))?;
        rest = &rest[4 + bytes..];
        if index + 1 < count && bytes % 2 != 0 {
            if rest.first() != Some(&0) {
                return Err(Error::Value("read item padding"));
            }
            rest = &rest[1..];
        }
        result.push(ReadItem {
            return_code: code,
            transport_size: header[1],
            length: size,
            data,
        });
    }
    if !rest.is_empty() {
        return Err(Error::Value("read response trailing bytes"));
    }
    Ok(result)
}

/// Construct a complete Job from already qualified native parameters and data.
fn job(reference: u16, parameters: &[u8], data: &[u8]) -> Result<Bytes, Error> {
    let parameters_length =
        u16::try_from(parameters.len()).map_err(|_| Error::Value("parameter length"))?;
    let data_length = u16::try_from(data.len()).map_err(|_| Error::Value("data length"))?;
    let mut output = BytesMut::with_capacity(10 + parameters.len() + data.len());
    output.extend_from_slice(&[0x32, Kind::Job as u8, 0, 0]);
    output.put_u16(reference);
    output.put_u16(parameters_length);
    output.put_u16(data_length);
    output.extend_from_slice(parameters);
    output.extend_from_slice(data);
    Ok(output.freeze())
}

/// Encode a ReadVar job; a reference is assigned by the association owner at admission.
pub fn read_request(specifications: &[Variable]) -> Result<Bytes, Error> {
    let count =
        u8::try_from(specifications.len()).map_err(|_| Error::Value("read request item count"))?;
    if count == 0 {
        return Err(Error::Value("empty read request"));
    }
    let mut parameters = BytesMut::with_capacity(2 + specifications.len() * 12);
    parameters.extend_from_slice(&[4, count]);
    for variable in specifications {
        variable.encode(None, &mut parameters)?;
    }
    job(0, &parameters, &[])
}

/// Encode one atomic WriteVar frame. Item payload size is exact and padding appears
/// only between items. A command cannot silently change address units or truncate.
pub fn write_request(items: &[(Variable, &[u8])]) -> Result<Bytes, Error> {
    let count = u8::try_from(items.len()).map_err(|_| Error::Value("write item count"))?;
    if count == 0 {
        return Err(Error::Value("empty write request"));
    }
    let mut parameters = BytesMut::with_capacity(2 + items.len() * 12);
    parameters.extend_from_slice(&[5, count]);
    let mut data = BytesMut::new();
    for (index, (variable, payload)) in items.iter().enumerate() {
        variable.validate()?;
        if matches!(
            variable.transport_size,
            ScalarType::String | ScalarType::WString
        ) {
            if variable.count != 1 {
                return Err(Error::Value("string array write"));
            }
            Value::decode(variable.transport_size, payload)?;
        } else if payload.len() != variable.byte_len() {
            return Err(Error::Value("write memory footprint"));
        }
        variable.encode(Some(payload.len()), &mut parameters)?;
        let (transport, length) = if variable.transport_size == ScalarType::Bit {
            if payload != &[0] && payload != &[1] {
                return Err(Error::Value("bit write value"));
            }
            (3, 1)
        } else if matches!(variable.area, Area::T | Area::C) {
            (
                9,
                u16::try_from(payload.len()).map_err(|_| Error::Value("indexed write length"))?,
            )
        } else {
            (
                4,
                u16::try_from(
                    payload
                        .len()
                        .checked_mul(8)
                        .ok_or(Error::Value("write bit length"))?,
                )
                .map_err(|_| Error::Value("write bit length"))?,
            )
        };
        data.extend_from_slice(&[0, transport]);
        data.put_u16(length);
        data.extend_from_slice(payload);
        if index + 1 < items.len() && payload.len() % 2 != 0 {
            data.put_u8(0);
        }
    }
    job(0, &parameters, &data)
}

/// Require original response service, function, item count and header acceptance.
pub fn response<'a>(raw: &'a [u8], function: u8, count: usize) -> Result<Pdu<'a>, Error> {
    let pdu = Pdu::try_from(raw)?;
    if pdu.redundancy() != 0 {
        return Err(Error::Value("response redundancy"));
    }
    if !matches!(pdu.kind(), Kind::Ack | Kind::AckData) {
        return Err(Error::Value("response service"));
    }
    if let Some(code) = pdu.status().filter(|code| *code != 0) {
        return Err(Error::Rejected { code });
    }
    if pdu.kind() != Kind::AckData
        || pdu.parameters() != [function, count as u8]
        || !(1..=255).contains(&count)
    {
        return Err(Error::Value("response function or item count"));
    }
    Ok(pdu)
}
