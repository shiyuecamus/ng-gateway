//! Logix atomic and structure type codes and payload codecs.

use bytes::{Buf, BufMut, BytesMut};

use crate::{Decode, Encode, ProtocolError, Result};
use rust_ethernet_ip_types::{PlcValue, UdtData};

/// CIP type code for `BOOL`.
pub const BOOL: u16 = 0x00C1;
/// CIP type code for `SINT`.
pub const SINT: u16 = 0x00C2;
/// CIP type code for `INT`.
pub const INT: u16 = 0x00C3;
/// CIP type code for `DINT`.
pub const DINT: u16 = 0x00C4;
/// CIP type code for `LINT`.
pub const LINT: u16 = 0x00C5;
/// CIP type code for `USINT`.
pub const USINT: u16 = 0x00C6;
/// CIP type code for `UINT`.
pub const UINT: u16 = 0x00C7;
/// CIP type code for `UDINT`.
pub const UDINT: u16 = 0x00C8;
/// CIP type code for `ULINT`.
pub const ULINT: u16 = 0x00C9;
/// CIP type code for `REAL`.
pub const REAL: u16 = 0x00CA;
/// CIP type code for `LREAL`.
pub const LREAL: u16 = 0x00CB;
/// CIP type code for a UINT-counted single-octet string.
pub const COUNTED_STRING: u16 = 0x00D0;
/// CIP type code for a standard string payload.
pub const STRING: u16 = 0x00CE;
/// CIP type code for a short string payload.
pub const ALT_STRING: u16 = 0x00DA;
/// CIP type code returned for packed `BOOL` array storage.
pub const BOOL_ARRAY_DWORD: u16 = 0x00D3;
/// Generic structure type marker.
pub const UDT: u16 = 0x00A0;
/// Logix abbreviated structure type marker.
pub const AB_UDT: u16 = 0x02A0;
/// Structure handle used by the built-in Logix `STRING` type.
pub const STANDARD_STRING_HANDLE: u16 = 0x0FCE;
/// Maximum byte length of the built-in Logix `STRING.DATA` array.
pub const STANDARD_STRING_DATA_LEN: usize = 82;
/// Padding bytes following a built-in Logix `STRING.DATA` array.
pub const STANDARD_STRING_PAD_LEN: usize = 2;
/// Total encoded payload length of a built-in Logix `STRING`.
pub const STANDARD_STRING_PAYLOAD_LEN: usize =
    4 + STANDARD_STRING_DATA_LEN + STANDARD_STRING_PAD_LEN;

/// Explicit application interpretation of PLC text octets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextEncoding {
    /// One octet per ISO-8859-1 code point.
    Latin1,
    /// Valid UTF-8 only; invalid octets are never replaced.
    Utf8,
    /// Seven-bit ASCII only.
    Ascii,
}

/// Native value conversion with a declared, bounded text interpretation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValueCodec {
    encoding: TextEncoding,
    max_string_bytes: usize,
}

impl ValueCodec {
    /// Validate the encoded-octet limit before admitting any text conversion.
    pub fn new(encoding: TextEncoding, max_string_bytes: usize) -> Result<Self> {
        if !(1..=usize::from(u16::MAX)).contains(&max_string_bytes) {
            return Err(ProtocolError::new("Invalid string byte capacity"));
        }
        Ok(Self {
            encoding,
            max_string_bytes,
        })
    }

    /// Maximum UTF-8 storage returned for an accepted encoded PLC string.
    pub fn max_decoded_bytes(self) -> usize {
        match self.encoding {
            TextEncoding::Latin1 => self.max_string_bytes * 2,
            TextEncoding::Utf8 | TextEncoding::Ascii => self.max_string_bytes,
        }
    }

    /// Check representability before encoded length, matching the original channel contract.
    pub fn encoded_len(self, text: &str) -> Result<usize> {
        let count = match self.encoding {
            TextEncoding::Latin1 => {
                if text.chars().any(|character| u32::from(character) > 255) {
                    return Err(ProtocolError::new(
                        "character cannot be represented in ISO-8859-1",
                    ));
                }
                text.chars().count()
            }
            TextEncoding::Ascii => {
                if !text.is_ascii() {
                    return Err(ProtocolError::new(
                        "character cannot be represented in ASCII",
                    ));
                }
                text.len()
            }
            TextEncoding::Utf8 => text.len(),
        };
        self.check_len(count)?;
        Ok(count)
    }

    /// Decode with the native layout parser and explicit text policy.
    /// Scalar payloads contain exactly one element; unconfigured decoding keeps
    /// the upstream prefix-decoding behavior for existing native callers.
    pub fn decode(self, data_type: u16, value_data: &[u8]) -> Result<PlcValue> {
        let scalar_width = match data_type {
            BOOL | SINT | USINT => Some(1),
            INT | UINT => Some(2),
            DINT | UDINT | REAL | BOOL_ARRAY_DWORD => Some(4),
            LINT | ULINT | LREAL => Some(8),
            _ => None,
        };
        if let Some(width) = scalar_width {
            require_exact_len(value_data, width)?;
        }
        if data_type == AB_UDT {
            require_len(value_data, 2, "abbreviated structure handle")?;
        }
        match data_type {
            COUNTED_STRING => decode_counted_string(value_data, Some(self)),
            STRING => decode_dint_string(value_data, Some(self)),
            ALT_STRING => decode_short_string(value_data, Some(self)),
            AB_UDT | UDT => decode_structure_payload(value_data, Some(self)),
            _ => decode_payload(data_type, value_data),
        }
    }

    /// Encode the native value payload without silently truncating a string.
    /// Every text/layout rejection occurs before changing the caller's buffer.
    pub fn encode_payload(self, value: &PlcValue, output: &mut BytesMut) -> Result<()> {
        let PlcValue::String(text) = value else {
            encode_payload(value, output);
            return Ok(());
        };
        let length = self.encoded_len(text)?;
        if length > STANDARD_STRING_DATA_LEN {
            return Err(ProtocolError::new(format!(
                "String exceeds standard STRING capacity: {length} > {STANDARD_STRING_DATA_LEN}"
            )));
        }
        let final_len = output
            .len()
            .checked_add(STANDARD_STRING_PAYLOAD_LEN)
            .ok_or_else(|| ProtocolError::new("String output length overflow"))?;
        output.put_u32_le(length as u32);
        match self.encoding {
            TextEncoding::Latin1 => {
                for character in text.chars() {
                    output.put_u8(u32::from(character) as u8);
                }
            }
            TextEncoding::Utf8 | TextEncoding::Ascii => output.put_slice(text.as_bytes()),
        }
        output.resize(final_len, 0);
        Ok(())
    }

    /// Encode text octets under the selected character and encoded-size contract.
    pub fn encode_text(self, text: &str) -> Result<Vec<u8>> {
        let length = self.encoded_len(text)?;
        let mut octets = Vec::with_capacity(length);
        match self.encoding {
            TextEncoding::Latin1 => {
                octets.extend(text.chars().map(|character| u32::from(character) as u8))
            }
            TextEncoding::Utf8 | TextEncoding::Ascii => octets.extend_from_slice(text.as_bytes()),
        }
        Ok(octets)
    }

    fn check_len(self, count: usize) -> Result<()> {
        if count > self.max_string_bytes {
            return Err(ProtocolError::new(format!(
                "String byte capacity exceeded: {count} > {}",
                self.max_string_bytes
            )));
        }
        Ok(())
    }

    /// Decode already delimited native text without replacement or truncation.
    pub fn decode_text(self, octets: &[u8]) -> Result<String> {
        self.check_len(octets.len())?;
        match self.encoding {
            TextEncoding::Latin1 => {
                let utf8_len = octets.len() + octets.iter().filter(|octet| **octet >= 128).count();
                let mut text = String::with_capacity(utf8_len);
                for octet in octets {
                    text.push(char::from(*octet));
                }
                Ok(text)
            }
            TextEncoding::Utf8 => std::str::from_utf8(octets)
                .map(str::to_owned)
                .map_err(|error| ProtocolError::new(error.to_string())),
            TextEncoding::Ascii if octets.is_ascii() => {
                Ok(octets.iter().copied().map(char::from).collect())
            }
            TextEncoding::Ascii => Err(ProtocolError::new("native text contains non-ASCII octets")),
        }
    }
}

fn decode_text(octets: &[u8], codec: Option<ValueCodec>) -> Result<String> {
    match codec {
        Some(codec) => codec.decode_text(octets),
        None => Ok(String::from_utf8_lossy(octets).to_string()),
    }
}

/// Returns the CIP type word used for a write request.
pub fn write_data_type(value: &PlcValue) -> u16 {
    if let PlcValue::Udt(_) = value {
        value.known_data_type().unwrap_or(UDT)
    } else {
        value.get_data_type()
    }
}

/// Encodes the CIP type prefix used for a write request.
pub fn write_data_type_bytes(value: &PlcValue) -> Vec<u8> {
    if matches!(value, PlcValue::String(_)) {
        let mut bytes = Vec::with_capacity(4);
        bytes.extend_from_slice(&AB_UDT.to_le_bytes());
        bytes.extend_from_slice(&STANDARD_STRING_HANDLE.to_le_bytes());
        bytes
    } else {
        write_data_type(value).to_le_bytes().to_vec()
    }
}

/// Appends a value payload without a type prefix.
pub fn encode_payload(value: &PlcValue, buf: &mut BytesMut) {
    match value {
        PlcValue::Bool(v) => buf.put_u8(if *v { 0xFF } else { 0x00 }),
        PlcValue::Sint(v) => buf.put_i8(*v),
        PlcValue::Int(v) => buf.put_i16_le(*v),
        PlcValue::Dint(v) => buf.put_i32_le(*v),
        PlcValue::Lint(v) => buf.put_i64_le(*v),
        PlcValue::Usint(v) => buf.put_u8(*v),
        PlcValue::Uint(v) => buf.put_u16_le(*v),
        PlcValue::Udint(v) => buf.put_u32_le(*v),
        PlcValue::Ulint(v) => buf.put_u64_le(*v),
        PlcValue::Real(v) => buf.put_slice(&v.to_le_bytes()),
        PlcValue::Lreal(v) => buf.put_slice(&v.to_le_bytes()),
        PlcValue::String(v) => encode_standard_string_payload(v, buf),
        PlcValue::Udt(udt_data) => buf.put_slice(&udt_data.data),
    }
}

/// Appends a CIP type prefix followed by the encoded value payload.
pub fn encode_type_prefixed(value: &PlcValue, buf: &mut BytesMut) {
    buf.put_slice(&write_data_type_bytes(value));
    match value {
        PlcValue::String(v) => encode_standard_string_payload(v, buf),
        PlcValue::Udt(udt_data) => buf.put_slice(&udt_data.data),
        _ => encode_payload(value, buf),
    }
}

/// Decodes a value payload for the supplied CIP type code.
pub fn decode_payload(data_type: u16, value_data: &[u8]) -> Result<PlcValue> {
    match data_type {
        BOOL => {
            require_len(value_data, 1, "BOOL")?;
            Ok(PlcValue::Bool(value_data[0] != 0))
        }
        SINT => {
            require_len(value_data, 1, "SINT")?;
            Ok(PlcValue::Sint(value_data[0] as i8))
        }
        INT => {
            require_len(value_data, 2, "INT")?;
            Ok(PlcValue::Int(i16::from_le_bytes([
                value_data[0],
                value_data[1],
            ])))
        }
        DINT => {
            require_len(value_data, 4, "DINT")?;
            Ok(PlcValue::Dint(i32::from_le_bytes([
                value_data[0],
                value_data[1],
                value_data[2],
                value_data[3],
            ])))
        }
        LINT => {
            require_len(value_data, 8, "LINT")?;
            Ok(PlcValue::Lint(i64::from_le_bytes(
                value_data[..8]
                    .try_into()
                    .expect("length checked before fixed-width LINT decode"),
            )))
        }
        USINT => {
            require_len(value_data, 1, "USINT")?;
            Ok(PlcValue::Usint(value_data[0]))
        }
        UINT => {
            require_len(value_data, 2, "UINT")?;
            Ok(PlcValue::Uint(u16::from_le_bytes([
                value_data[0],
                value_data[1],
            ])))
        }
        UDINT => {
            require_len(value_data, 4, "UDINT")?;
            Ok(PlcValue::Udint(u32::from_le_bytes([
                value_data[0],
                value_data[1],
                value_data[2],
                value_data[3],
            ])))
        }
        ULINT => {
            require_len(value_data, 8, "ULINT")?;
            Ok(PlcValue::Ulint(u64::from_le_bytes(
                value_data[..8]
                    .try_into()
                    .expect("length checked before fixed-width ULINT decode"),
            )))
        }
        REAL => {
            require_len(value_data, 4, "REAL")?;
            Ok(PlcValue::Real(f32::from_le_bytes([
                value_data[0],
                value_data[1],
                value_data[2],
                value_data[3],
            ])))
        }
        LREAL => {
            require_len(value_data, 8, "LREAL")?;
            Ok(PlcValue::Lreal(f64::from_le_bytes(
                value_data[..8]
                    .try_into()
                    .expect("length checked before fixed-width LREAL decode"),
            )))
        }
        COUNTED_STRING => decode_counted_string(value_data, None),
        STRING => decode_dint_string(value_data, None),
        ALT_STRING => decode_short_string(value_data, None),
        AB_UDT | UDT => decode_structure_payload(value_data, None),
        BOOL_ARRAY_DWORD => {
            if value_data.len() >= 4 {
                Ok(PlcValue::Udint(u32::from_le_bytes([
                    value_data[0],
                    value_data[1],
                    value_data[2],
                    value_data[3],
                ])))
            } else {
                Err(ProtocolError::new(
                    "Insufficient data for DWORD value".to_string(),
                ))
            }
        }
        _ => Err(ProtocolError::new(format!(
            "Unsupported data type: 0x{data_type:04X}"
        ))),
    }
}

/// Decodes one array element for the supplied CIP element type.
pub fn decode_array_element(data_type: u16, chunk: &[u8]) -> Result<PlcValue> {
    decode_payload(data_type, chunk)
}

fn encode_standard_string_payload(value: &str, buf: &mut BytesMut) {
    let string_bytes = value.as_bytes();
    let data_len = string_bytes.len().min(STANDARD_STRING_DATA_LEN);
    buf.put_u32_le(data_len as u32);
    buf.put_slice(&string_bytes[..data_len]);
    buf.resize(buf.len() + (STANDARD_STRING_DATA_LEN - data_len), 0);
    buf.resize(buf.len() + STANDARD_STRING_PAD_LEN, 0);
}

fn decode_structure_payload(value_data: &[u8], codec: Option<ValueCodec>) -> Result<PlcValue> {
    if value_data.len() >= 2 {
        let handle = u16::from_le_bytes([value_data[0], value_data[1]]);
        if handle == STANDARD_STRING_HANDLE {
            return decode_standard_string_structure(value_data, codec);
        }
    }

    Ok(PlcValue::Udt(UdtData {
        symbol_id: 0,
        data: value_data.to_vec(),
    }))
}

fn decode_standard_string_structure(
    value_data: &[u8],
    codec: Option<ValueCodec>,
) -> Result<PlcValue> {
    let required = 2 + STANDARD_STRING_PAYLOAD_LEN;
    if value_data.len() < required {
        return Err(ProtocolError::new(format!(
            "Insufficient data for standard STRING structure: need {required} bytes, have {} bytes",
            value_data.len()
        )));
    }

    if codec.is_some() {
        require_exact_len(value_data, required)?;
    }
    let payload = &value_data[2..];
    let length = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
    if length > STANDARD_STRING_DATA_LEN {
        return Err(ProtocolError::new(format!(
            "Invalid standard STRING length: {length} > {STANDARD_STRING_DATA_LEN}"
        )));
    }

    Ok(PlcValue::String(decode_text(
        &payload[4..4 + length],
        codec,
    )?))
}

fn decode_counted_string(value_data: &[u8], codec: Option<ValueCodec>) -> Result<PlcValue> {
    let header = value_data
        .get(..2)
        .ok_or_else(|| ProtocolError::new("Insufficient data for UINT-counted STRING length"))?;
    let length = usize::from(u16::from_le_bytes([header[0], header[1]]));
    let octets = value_data
        .get(2..2 + length)
        .ok_or_else(|| ProtocolError::new("Truncated UINT-counted STRING value"))?;
    if codec.is_some() {
        require_exact_len(value_data, 2 + length)?;
    }
    Ok(PlcValue::String(decode_text(octets, codec)?))
}

fn decode_dint_string(value_data: &[u8], codec: Option<ValueCodec>) -> Result<PlcValue> {
    if value_data.len() < 4 {
        return Err(ProtocolError::new(
            "Insufficient data for STRING length field".to_string(),
        ));
    }

    let length =
        u32::from_le_bytes([value_data[0], value_data[1], value_data[2], value_data[3]]) as usize;
    if value_data.len() - 4 < length {
        return Err(ProtocolError::new(format!(
            "Insufficient data for STRING value: need {} bytes, have {} bytes",
            4 + length,
            value_data.len()
        )));
    }
    if codec.is_some() {
        require_exact_len(value_data, 4 + length)?;
    }
    Ok(PlcValue::String(decode_text(
        &value_data[4..4 + length],
        codec,
    )?))
}

fn decode_short_string(value_data: &[u8], codec: Option<ValueCodec>) -> Result<PlcValue> {
    if value_data.is_empty() {
        if codec.is_some() {
            return Err(ProtocolError::new(
                "Insufficient data for SHORT_STRING length field",
            ));
        }
        return Ok(PlcValue::String(String::new()));
    }
    let length = value_data[0] as usize;
    if value_data.len() < 1 + length {
        return Err(ProtocolError::new(
            "Insufficient data for STRING value".to_string(),
        ));
    }
    if codec.is_some() {
        require_exact_len(value_data, 1 + length)?;
    }
    Ok(PlcValue::String(decode_text(
        &value_data[1..1 + length],
        codec,
    )?))
}

fn require_exact_len(value_data: &[u8], expected: usize) -> Result<()> {
    if value_data.len() != expected {
        return Err(ProtocolError::new(format!(
            "Invalid single-value payload length: expected {expected}, have {}",
            value_data.len()
        )));
    }
    Ok(())
}

fn require_len(value_data: &[u8], min_len: usize, name: &str) -> Result<()> {
    if value_data.len() < min_len {
        let msg = if min_len == 1 {
            format!("No data for {name} value")
        } else {
            format!("Insufficient data for {name} value")
        };
        Err(ProtocolError::new(msg))
    } else {
        Ok(())
    }
}

impl Encode for PlcValue {
    fn encode(&self, buf: &mut BytesMut) {
        encode_type_prefixed(self, buf);
    }
}

impl Decode for PlcValue {
    fn decode(buf: &mut impl Buf) -> Result<Self> {
        if buf.remaining() < 2 {
            return Err(ProtocolError::new("Data too short for type".to_string()));
        }
        let data_type = buf.get_u16_le();
        let remaining = buf.copy_to_bytes(buf.remaining());
        decode_payload(data_type, &remaining)
    }
}

impl Encode for UdtData {
    fn encode(&self, buf: &mut BytesMut) {
        buf.put_slice(&self.data);
    }
}

impl Decode for UdtData {
    fn decode(buf: &mut impl Buf) -> Result<Self> {
        let data = buf.copy_to_bytes(buf.remaining()).to_vec();
        Ok(Self { symbol_id: 0, data })
    }
}

#[cfg(test)]
mod strict_text_tests {
    use super::*;

    fn dint_string(octets: &[u8]) -> Vec<u8> {
        let mut data = (octets.len() as u32).to_le_bytes().to_vec();
        data.extend_from_slice(octets);
        data
    }

    #[test]
    fn every_latin1_octet_is_preserved_without_replacement() -> Result<()> {
        let codec = ValueCodec::new(TextEncoding::Latin1, 256)?;
        let octets: Vec<_> = (0..=255).collect();
        let wanted: String = octets.iter().copied().map(char::from).collect();
        let PlcValue::String(actual) = codec.decode(STRING, &dint_string(&octets))? else {
            return Err(ProtocolError::new("expected native string"));
        };
        assert_eq!(actual, wanted);
        assert!(actual.len() <= codec.max_decoded_bytes());
        assert_eq!(codec.encoded_len(&actual)?, octets.len());
        Ok(())
    }

    #[test]
    fn all_original_native_string_layouts_use_the_selected_policy() -> Result<()> {
        let latin = ValueCodec::new(TextEncoding::Latin1, 2)?;
        let utf8 = ValueCodec::new(TextEncoding::Utf8, 2)?;
        let ascii = ValueCodec::new(TextEncoding::Ascii, 2)?;
        let mut standard = vec![0; 2 + STANDARD_STRING_PAYLOAD_LEN];
        standard[..2].copy_from_slice(&STANDARD_STRING_HANDLE.to_le_bytes());
        standard[2..6].copy_from_slice(&1u32.to_le_bytes());
        standard[6] = 0xE9;
        for (kind, data) in [
            (STRING, dint_string(&[0xE9])),
            (ALT_STRING, vec![1, 0xE9]),
            (AB_UDT, standard),
        ] {
            assert_eq!(latin.decode(kind, &data)?, PlcValue::String("é".into()));
            assert!(utf8.decode(kind, &data).is_err());
            assert!(ascii.decode(kind, &data).is_err());
        }
        assert_eq!(
            utf8.decode(STRING, &dint_string(&[0xC3, 0xA9]))?,
            PlcValue::String("é".into())
        );
        assert_eq!(
            ascii.decode(ALT_STRING, &[0])?,
            PlcValue::String(String::new())
        );
        assert!(ascii.decode(ALT_STRING, &[]).is_err());
        assert_eq!(
            decode_payload(ALT_STRING, &[])?,
            PlcValue::String(String::new())
        );
        Ok(())
    }

    #[test]
    fn original_representability_and_byte_limit_error_order_is_preserved() -> Result<()> {
        for bound in [0, usize::from(u16::MAX) + 1] {
            assert!(ValueCodec::new(TextEncoding::Utf8, bound).is_err());
        }
        let latin = ValueCodec::new(TextEncoding::Latin1, 1)?;
        let ascii = ValueCodec::new(TextEncoding::Ascii, 1)?;
        let utf8 = ValueCodec::new(TextEncoding::Utf8, 1)?;
        assert!(
            latin
                .encoded_len("汉汉")
                .err()
                .is_some_and(|error| error.to_string().contains("ISO-8859-1"))
        );
        assert!(
            ascii
                .encoded_len("éé")
                .err()
                .is_some_and(|error| error.to_string().contains("ASCII"))
        );
        assert!(
            utf8.encoded_len("é")
                .err()
                .is_some_and(|error| error.to_string().contains("capacity"))
        );
        assert!(
            ascii
                .decode(STRING, &dint_string(&[0xFF, 0xFF]))
                .err()
                .is_some_and(|error| error.to_string().contains("capacity"))
        );
        assert_eq!(latin.encoded_len("é")?, 1);
        Ok(())
    }

    #[test]
    fn encoded_native_string_has_exact_latin1_bytes_length_and_padding() -> Result<()> {
        let codec = ValueCodec::new(TextEncoding::Latin1, 82)?;
        let text = "éÿ".repeat(41);
        let mut data = BytesMut::new();
        codec.encode_payload(&PlcValue::String(text.clone()), &mut data)?;
        assert_eq!(data.len(), STANDARD_STRING_PAYLOAD_LEN);
        assert_eq!(&data[..4], &82u32.to_le_bytes());
        assert_eq!(&data[4..86], [0xE9, 0xFF].repeat(41));
        assert_eq!(&data[86..], &[0, 0]);
        let mut standard = STANDARD_STRING_HANDLE.to_le_bytes().to_vec();
        standard.extend_from_slice(&data);
        assert_eq!(codec.decode(AB_UDT, &standard)?, PlcValue::String(text));
        Ok(())
    }

    #[test]
    fn native_encoding_rejections_leave_the_original_buffer_unchanged() -> Result<()> {
        for (encoding, limit, text) in [
            (TextEncoding::Latin1, 82, "汉".into()),
            (TextEncoding::Ascii, 82, "é".into()),
            (TextEncoding::Utf8, 1, "é".into()),
            (TextEncoding::Utf8, 100, "é".repeat(42)),
        ] {
            let codec = ValueCodec::new(encoding, limit)?;
            let mut data = BytesMut::from(&b"original"[..]);
            assert!(
                codec
                    .encode_payload(&PlcValue::String(text), &mut data)
                    .is_err()
            );
            assert_eq!(&data[..], b"original");
        }
        let utf8 = ValueCodec::new(TextEncoding::Utf8, 82)?;
        let text = "é".repeat(41);
        let mut data = BytesMut::new();
        utf8.encode_payload(&PlcValue::String(text.clone()), &mut data)?;
        assert_eq!(&data[..4], &82u32.to_le_bytes());
        assert_eq!(&data[4..86], text.as_bytes());
        Ok(())
    }

    #[test]
    fn non_string_native_values_and_unknown_udt_payloads_keep_original_codec() -> Result<()> {
        let codec = ValueCodec::new(TextEncoding::Ascii, 1)?;
        for (kind, data) in [
            (DINT, 25i32.to_le_bytes().to_vec()),
            (ULINT, u64::MAX.to_le_bytes().to_vec()),
            (UDT, vec![0, 0, 0xFF, 0xFE]),
        ] {
            assert_eq!(codec.decode(kind, &data)?, decode_payload(kind, &data)?);
        }
        let mut actual = BytesMut::new();
        codec.encode_payload(&PlcValue::Dint(25), &mut actual)?;
        let mut native = BytesMut::new();
        encode_payload(&PlcValue::Dint(25), &mut native);
        assert_eq!(actual, native);
        Ok(())
    }
}

#[cfg(test)]
mod counted_text_tests {
    use super::*;

    #[test]
    fn original_uint_counted_string_keeps_length_encoding_and_refusal() -> Result<()> {
        let latin = ValueCodec::new(TextEncoding::Latin1, 1)?;
        assert_eq!(
            latin.decode(COUNTED_STRING, &[1, 0, 0xE9])?,
            PlcValue::String("é".into())
        );
        assert_eq!(
            latin.decode(COUNTED_STRING, &[0, 0])?,
            PlcValue::String(String::new())
        );
        for incomplete in [&[][..], &[1][..], &[2, 0, b'A'][..]] {
            assert!(latin.decode(COUNTED_STRING, incomplete).is_err());
        }
        assert!(latin.decode(COUNTED_STRING, &[2, 0, b'A', b'B']).is_err());
        assert!(
            ValueCodec::new(TextEncoding::Utf8, 1)?
                .decode(COUNTED_STRING, &[1, 0, 0xE9])
                .is_err()
        );
        Ok(())
    }
}

#[cfg(test)]
mod single_value_tests {
    use super::*;

    #[test]
    fn configured_scalars_require_exact_width_and_keep_nonzero_bool() -> Result<()> {
        let codec = ValueCodec::new(TextEncoding::Latin1, 255)?;
        for (kind, width) in [
            (BOOL, 1),
            (SINT, 1),
            (USINT, 1),
            (INT, 2),
            (UINT, 2),
            (DINT, 4),
            (UDINT, 4),
            (REAL, 4),
            (BOOL_ARRAY_DWORD, 4),
            (LINT, 8),
            (ULINT, 8),
            (LREAL, 8),
        ] {
            let valid = vec![0; width];
            assert_eq!(codec.decode(kind, &valid)?, decode_payload(kind, &valid)?);
            assert!(codec.decode(kind, &valid[..width - 1]).is_err());
            let oversized = vec![0; width + 1];
            assert!(codec.decode(kind, &oversized).is_err());
            assert!(decode_payload(kind, &oversized).is_ok());
        }
        for octet in [1, 2, 0xFF] {
            assert_eq!(codec.decode(BOOL, &[octet])?, PlcValue::Bool(true));
        }
        assert_eq!(codec.decode(BOOL, &[0])?, PlcValue::Bool(false));
        Ok(())
    }

    #[test]
    fn configured_counted_text_rejects_trailing_or_missing_octets() -> Result<()> {
        let codec = ValueCodec::new(TextEncoding::Latin1, 255)?;
        for (kind, mut raw) in [
            (COUNTED_STRING, vec![1, 0, 0xE9]),
            (STRING, vec![1, 0, 0, 0, 0xE9]),
            (ALT_STRING, vec![1, 0xE9]),
        ] {
            assert_eq!(codec.decode(kind, &raw)?, PlcValue::String("é".into()));
            assert!(codec.decode(kind, &raw[..raw.len() - 1]).is_err());
            raw.push(0);
            assert!(codec.decode(kind, &raw).is_err());
            assert!(decode_payload(kind, &raw).is_ok());
        }
        Ok(())
    }

    #[test]
    fn configured_standard_string_keeps_fixed_padding_and_exact_container() -> Result<()> {
        let codec = ValueCodec::new(TextEncoding::Latin1, 255)?;
        let mut raw = vec![0; 2 + STANDARD_STRING_PAYLOAD_LEN];
        raw[..2].copy_from_slice(&STANDARD_STRING_HANDLE.to_le_bytes());
        raw[2..6].copy_from_slice(&1u32.to_le_bytes());
        raw[6] = 0xE9;
        // Unused DATA and alignment octets are not part of the declared text.
        raw[7..].fill(0xFF);
        assert_eq!(codec.decode(AB_UDT, &raw)?, PlcValue::String("é".into()));
        assert!(codec.decode(AB_UDT, &raw[..raw.len() - 1]).is_err());
        raw.push(0);
        assert!(codec.decode(AB_UDT, &raw).is_err());
        assert!(decode_payload(AB_UDT, &raw).is_ok());
        Ok(())
    }
}

#[cfg(test)]
mod abbreviated_structure_tests {
    use super::*;

    #[test]
    fn configured_abbreviated_structure_requires_handle_but_generic_binary_stays_opaque()
    -> Result<()> {
        let codec = ValueCodec::new(TextEncoding::Latin1, 255)?;
        for raw in [&[][..], &[0x34][..]] {
            assert!(codec.decode(AB_UDT, raw).is_err());
            assert_eq!(codec.decode(UDT, raw)?, decode_payload(UDT, raw)?);
            assert!(decode_payload(AB_UDT, raw).is_ok());
        }
        let raw = [0x34, 0x12];
        assert_eq!(codec.decode(AB_UDT, &raw)?, decode_payload(AB_UDT, &raw)?);
        Ok(())
    }
}
