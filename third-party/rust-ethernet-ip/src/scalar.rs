//! Strict scalar addressing and data layouts, independent of gateway projections.
pub(crate) mod msp;
pub mod read;
pub mod text;
use crate::{
    error::{EtherNetIpError, Result},
    request::ServiceStatus,
    tag_path::TagPath,
    PlcValue,
};
use std::{borrow::Cow, str::FromStr};
use text::ScalarProfile;

/// Maximum CIP request bytes for the declared unconnected scalar profile.
pub const MAX_UNCONNECTED_REQUEST_BYTES: usize = 504;

/// Declared native interpretation of an indexed Boolean value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressKind {
    /// One atomic scalar, or an explicit integer-bit selector.
    Scalar,
    /// One logical BOOL in a one-dimensional Logix DWORD-backed array.
    PackedBooleanElement,
}

/// Native response data identity, retained independently of host value boxing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum ScalarType {
    /// Eight-bit Boolean source.
    Bool = 0xC1,
    /// Signed eight-bit integer.
    Sint = 0xC2,
    /// Signed sixteen-bit integer.
    Int = 0xC3,
    /// Signed thirty-two-bit integer.
    Dint = 0xC4,
    /// Signed sixty-four-bit integer.
    Lint = 0xC5,
    /// Unsigned eight-bit integer.
    Usint = 0xC6,
    /// Unsigned sixteen-bit integer.
    Uint = 0xC7,
    /// Unsigned thirty-two-bit integer, distinct from DWORD.
    Udint = 0xC8,
    /// Unsigned sixty-four-bit integer.
    Ulint = 0xC9,
    /// IEEE single-precision floating point.
    Real = 0xCA,
    /// IEEE double-precision floating point.
    Lreal = 0xCB,
    /// UINT-counted single-octet string.
    String = 0xD0,
    /// Thirty-two-bit bit string, used by packed BOOL storage.
    Dword = 0xD3,
    /// USINT-counted single-octet string.
    ShortString = 0xDA,
    /// Abbreviated structure descriptor marker.
    AbbreviatedStructure = 0x02A0,
}
impl TryFrom<u16> for ScalarType {
    type Error = EtherNetIpError;
    fn try_from(value: u16) -> Result<Self> {
        Ok(match value {
            0xC1 => Self::Bool,
            0xC2 => Self::Sint,
            0xC3 => Self::Int,
            0xC4 => Self::Dint,
            0xC5 => Self::Lint,
            0xC6 => Self::Usint,
            0xC7 => Self::Uint,
            0xC8 => Self::Udint,
            0xC9 => Self::Ulint,
            0xCA => Self::Real,
            0xCB => Self::Lreal,
            0xD0 => Self::String,
            0xD3 => Self::Dword,
            0xDA => Self::ShortString,
            0x02A0 => Self::AbbreviatedStructure,
            _ => return Err(invalid("unsupported native scalar type identity")),
        })
    }
}
impl From<ScalarType> for u16 {
    fn from(value: ScalarType) -> Self {
        value as Self
    }
}

/// Compiled symbolic address with an optional terminal integer-bit selector.
/// A bit selector is deliberately absent from the CIP encoded path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ScalarAddress {
    read_request: Vec<u8>,
    bit: Option<u8>,
    read_name: String,
    expected_type: Option<ScalarType>,
    array_element: bool,
}

impl FromStr for ScalarAddress {
    type Err = EtherNetIpError;
    fn from_str(text: &str) -> Result<Self> {
        Self::try_from((&TagPath::parse(text)?, AddressKind::Scalar))
    }
}

impl TryFrom<(&TagPath, AddressKind)> for ScalarAddress {
    type Error = EtherNetIpError;
    fn try_from((logical, kind): (&TagPath, AddressKind)) -> Result<Self> {
        let array_element = matches!(logical, TagPath::Array { .. });
        let (physical, bit, expected_type) = match kind {
            AddressKind::Scalar => match logical {
                TagPath::Bit {
                    base_path,
                    bit_index,
                } if *bit_index < 64 => (Cow::Borrowed(base_path.as_ref()), Some(*bit_index), None),
                TagPath::Bit { .. } => {
                    return Err(invalid("bit selector exceeds atomic integer width"))
                }
                _ => (Cow::Borrowed(logical), None, None),
            },
            AddressKind::PackedBooleanElement => {
                let TagPath::Array { base_path, indices } = logical else {
                    return Err(invalid(
                        "packed BOOL element requires a terminal array index",
                    ));
                };
                if indices.len() != 1 {
                    return Err(invalid(
                        "packed BOOL elements require one-dimensional addressing",
                    ));
                }
                base_path.to_cip_path()?;
                let index = indices[0];
                (
                    Cow::Owned(TagPath::Array {
                        base_path: base_path.clone(),
                        indices: vec![index / 32],
                    }),
                    Some((index % 32) as u8),
                    Some(ScalarType::Dword),
                )
            }
        };
        let path = physical.to_cip_path()?;
        let mut read_request = Vec::with_capacity(path.len() + 4);
        read_request.extend_from_slice(&[0x4C, (path.len() / 2) as u8]);
        read_request.extend_from_slice(&path);
        read_request.extend_from_slice(&1u16.to_le_bytes());
        Ok(Self {
            read_request,
            bit,
            read_name: physical.as_string(),
            expected_type,
            array_element,
        })
    }
}

impl ScalarAddress {
    /// Terminal bit selector, whose value is always a native Boolean.
    pub fn bit_index(&self) -> Option<u8> {
        self.bit
    }

    /// Whether this logical address ends in an array element rather than an explicit bit.
    pub fn is_array_element(&self) -> bool {
        self.array_element
    }

    /// Complete single Read Tag service size, excluding its MSP offset entry.
    pub fn read_request_bytes(&self) -> usize {
        self.read_request.len()
    }

    /// Validate local scalar control semantics before a send grant is requested.
    pub fn validate_write(&self, value: &PlcValue) -> Result<()> {
        if self.bit.is_some() && !matches!(value, PlcValue::Bool(_)) {
            return Err(invalid("integer-bit control requires a Boolean value"));
        }
        if matches!(value, PlcValue::Udt(_)) {
            return Err(invalid("container control is not a scalar service"));
        }
        Ok(())
    }

    /// Encoded physical read coordinates, excluding logical bit selection.
    pub fn read_path(&self) -> &[u8] {
        &self.read_request[2..self.read_request.len() - 2]
    }

    /// Canonical symbolic name of the same physical read target.
    pub fn read_name(&self) -> &str {
        &self.read_name
    }

    pub(crate) fn needs_profile(&self, value: &PlcValue) -> bool {
        self.bit.is_some() || matches!(value, PlcValue::String(_))
    }

    pub(crate) fn read_request(&self) -> &[u8] {
        &self.read_request
    }

    fn service(&self, service: u8) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.read_path().len() + 100);
        // The path constructor proves the one-byte word count before narrowing.
        out.extend_from_slice(&[service, (self.read_path().len() / 2) as u8]);
        out.extend_from_slice(self.read_path());
        out
    }

    /// Select one logical bit while borrowing unselected values without a text copy.
    pub fn project<'a>(
        &self,
        value: &'a PlcValue,
        source_type: Option<ScalarType>,
    ) -> Result<Cow<'a, PlcValue>> {
        if self.expected_type.is_some() && self.expected_type != source_type {
            return Err(invalid("packed BOOL storage must have native DWORD type"));
        }
        let Some(bit) = self.bit else {
            return Ok(Cow::Borrowed(value));
        };
        let (bits, width) = integer_bits(value)?;
        if usize::from(bit) >= width * 8 {
            return Err(invalid("bit exceeds observed native integer width"));
        }
        Ok(Cow::Owned(PlcValue::Bool(bits & (1u64 << bit) != 0)))
    }

    /// Use a controller-side RMW so other bits cannot be lost between read and write.
    pub(crate) fn write_request(
        &self,
        value: &PlcValue,
        observed: Option<&[u8]>,
        profile: ScalarProfile,
        template: Option<crate::logix::StringTemplate>,
    ) -> Result<Vec<u8>> {
        self.validate_write(value)?;
        if let Some(bit) = self.bit {
            let bytes =
                observed.ok_or_else(|| invalid("bit control requires observed native type"))?;
            let head = bytes
                .get(..2)
                .ok_or_else(|| invalid("missing native bit-storage type"))?;
            let source_type = ScalarType::try_from(u16::from_le_bytes([head[0], head[1]]))?;
            if self.expected_type.is_some() && self.expected_type != Some(source_type) {
                return Err(invalid("packed BOOL storage must have native DWORD type"));
            }
            let observed = decode(
                observed.ok_or_else(|| invalid("bit control requires observed atomic width"))?,
                profile,
                None,
            )?;
            let (_, width) = integer_bits(&observed)?;
            if usize::from(bit) >= width * 8 {
                return Err(invalid("bit exceeds observed native integer width"));
            }
            let PlcValue::Bool(set) = value else {
                return Err(invalid("non-Boolean bit control"));
            };
            let mut request = self.service(0x4E);
            request.extend_from_slice(&(width as u16).to_le_bytes());
            let mask = 1u64 << bit;
            let or_mask = if *set { mask } else { 0 };
            let and_mask = if *set { u64::MAX } else { !mask };
            request.extend_from_slice(&or_mask.to_le_bytes()[..width]);
            request.extend_from_slice(&and_mask.to_le_bytes()[..width]);
            return Ok(request);
        }
        let mut request = self.service(0x4D);
        match value {
            PlcValue::String(text) => {
                let layout = string_layout(
                    observed.ok_or_else(|| {
                        invalid("STRING control requires correlated native profile")
                    })?,
                    template,
                )?;
                let encoded = profile.encoded_len(text)?;
                if encoded > layout.capacity {
                    return Err(EtherNetIpError::StringTooLong {
                        max_length: layout.capacity,
                        actual_length: encoded,
                    });
                }
                request.extend_from_slice(layout.descriptor);
                request.extend_from_slice(&1u16.to_le_bytes());
                let size = layout.fixed_size.unwrap_or(layout.prefix + encoded);
                match layout.prefix {
                    1 => request.push(encoded as u8),
                    2 => request.extend_from_slice(&(encoded as u16).to_le_bytes()),
                    _ => request.extend_from_slice(&(encoded as u32).to_le_bytes()),
                }
                let start = request.len() - layout.prefix;
                profile.encode_into(text, &mut request)?;
                request.resize(start + size, 0);
            }
            _ => {
                request.extend_from_slice(&value.get_data_type().to_le_bytes());
                request.extend_from_slice(&1u16.to_le_bytes());
                request.extend_from_slice(&value.to_bytes());
            }
        }
        Ok(request)
    }
}

fn integer_bits(value: &PlcValue) -> Result<(u64, usize)> {
    Ok(match *value {
        PlcValue::Sint(value) => (u64::from(value as u8), 1),
        PlcValue::Int(value) => (u64::from(value as u16), 2),
        PlcValue::Dint(value) => (u64::from(value as u32), 4),
        PlcValue::Lint(value) => (value as u64, 8),
        PlcValue::Usint(value) => (u64::from(value), 1),
        PlcValue::Uint(value) => (u64::from(value), 2),
        PlcValue::Udint(value) => (u64::from(value), 4),
        PlcValue::Ulint(value) => (value, 8),
        _ => return Err(invalid("bit selector requires a native integer")),
    })
}

fn invalid(reason: &str) -> EtherNetIpError {
    EtherNetIpError::Protocol(format!("CIP scalar: {reason}"))
}

pub(crate) fn status(reply: &[u8], service: u8) -> Result<(ServiceStatus, &[u8])> {
    if reply.len() < 4 || reply[0] != service || reply[1] != 0 {
        return Err(invalid("uncorrelated service header"));
    }
    let start = 4 + usize::from(reply[3]) * 2;
    let payload = reply
        .get(start..)
        .ok_or_else(|| invalid("truncated additional status"))?;
    Ok((
        ServiceStatus {
            service,
            general_status: reply[2],
            additional_status: reply[4..start]
                .chunks_exact(2)
                .map(|word| u16::from_le_bytes([word[0], word[1]]))
                .collect(),
        },
        payload,
    ))
}

pub(crate) fn data(reply: &[u8], service: u8) -> Result<&[u8]> {
    let (status, payload) = status(reply, service)?;
    if status.general_status != 0 {
        return Err(EtherNetIpError::ServiceRejected {
            service,
            general_status: status.general_status,
            additional_status: status.additional_status,
        });
    }
    Ok(payload)
}

pub(crate) fn decode(
    data: &[u8],
    profile: ScalarProfile,
    template: Option<crate::logix::StringTemplate>,
) -> Result<PlcValue> {
    if data.len() < 2 {
        return Err(invalid("missing data type"));
    }
    let kind = u16::from_le_bytes([data[0], data[1]]);
    let bytes = &data[2..];
    macro_rules! fixed {
        ($size:literal, $native:ty, $variant:ident) => {{
            let raw: [u8; $size] = bytes
                .try_into()
                .map_err(|_| invalid("scalar width differs from requested single element"))?;
            Ok(PlcValue::$variant(<$native>::from_le_bytes(raw)))
        }};
    }
    match kind {
        0xC1 if bytes.len() == 1 => Ok(PlcValue::Bool(bytes[0] != 0)),
        0xC2 => fixed!(1, i8, Sint),
        0xC3 => fixed!(2, i16, Int),
        0xC4 => fixed!(4, i32, Dint),
        0xC5 => fixed!(8, i64, Lint),
        0xC6 => fixed!(1, u8, Usint),
        0xC7 => fixed!(2, u16, Uint),
        0xC8 | 0xD3 => fixed!(4, u32, Udint),
        0xC9 => fixed!(8, u64, Ulint),
        0xCA => fixed!(4, f32, Real),
        0xCB => fixed!(8, f64, Lreal),
        0xD0 | 0xDA | 0x02A0 => {
            let info = string_layout(data, template)?;
            Ok(PlcValue::String(profile.decode(info.text)?))
        }
        _ => Err(invalid("unsupported scalar type or malformed BOOL")),
    }
}

struct StringLayout<'a> {
    descriptor: &'a [u8],
    text: &'a [u8],
    prefix: usize,
    capacity: usize,
    fixed_size: Option<usize>,
}
fn string_layout(
    data: &[u8],
    template: Option<crate::logix::StringTemplate>,
) -> Result<StringLayout<'_>> {
    let (descriptor, prefix, capacity, fixed_size, len) = match data {
        [0xA0, 2, ..] => {
            let template = template
                .ok_or_else(|| invalid("structure STRING lacks Symbol/Template qualification"))?;
            let text = template.text(data)?;
            (
                &data[..4],
                4,
                template.capacity,
                Some(template.structure_bytes),
                text.len(),
            )
        }
        [0xD0, 0, low, high, rest @ ..]
            if rest.len() == usize::from(u16::from_le_bytes([*low, *high])) =>
        {
            (&data[..2], 2, usize::from(u16::MAX), None, rest.len())
        }
        [0xDA, 0, length, rest @ ..] if rest.len() == usize::from(*length) => {
            (&data[..2], 1, 255, None, rest.len())
        }
        _ => {
            let kind = data
                .get(..2)
                .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]));
            return Err(invalid(&format!(
                "STRING profile unsupported: type_code={kind:?}, encoded_bytes={}",
                data.len()
            )));
        }
    };
    if len > capacity {
        return Err(invalid("STRING length exceeds native capacity"));
    }
    let start = descriptor.len() + prefix;
    let text = data
        .get(start..start + len)
        .ok_or_else(|| invalid("truncated STRING data"))?;
    Ok(StringLayout {
        descriptor,
        text,
        prefix,
        capacity,
        fixed_size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct PackedVectors {
        vectors: Vec<PackedVector>,
    }
    #[derive(Deserialize)]
    struct PackedVector {
        logical_index: u32,
        native_write_target: String,
        native_bit: u8,
        native_request_path: String,
    }

    #[test]
    fn packed_boolean_word_coordinates_match_unmodified_python_driver() -> Result<()> {
        let fixture: PackedVectors =
            serde_json::from_str(include_str!("../tests/fixtures/pycomm3-packed-bools.json"))
                .map_err(|error| invalid(&error.to_string()))?;
        assert_eq!(fixture.vectors.len(), 8);
        for vector in fixture.vectors {
            let logical = TagPath::parse(&format!("Flags[{}]", vector.logical_index))?;
            let address = ScalarAddress::try_from((&logical, AddressKind::PackedBooleanElement))?;
            assert_eq!(address.read_name(), vector.native_write_target);
            assert_eq!(address.bit_index(), Some(vector.native_bit));
            let expected = vector
                .native_request_path
                .as_bytes()
                .chunks_exact(2)
                .map(|pair| {
                    let text =
                        std::str::from_utf8(pair).map_err(|error| invalid(&error.to_string()))?;
                    u8::from_str_radix(text, 16).map_err(|error| invalid(&error.to_string()))
                })
                .collect::<Result<Vec<_>>>()?;
            let request = address.read_request();
            assert_eq!(&request[1..request.len() - 2], expected);
            let mask = 1u32 << vector.native_bit;
            assert_eq!(
                address
                    .project(&PlcValue::Udint(mask), Some(ScalarType::Dword))?
                    .as_ref(),
                &PlcValue::Bool(true)
            );
            assert!(address
                .project(&PlcValue::Udint(mask), Some(ScalarType::Udint))
                .is_err());
            let write = address.write_request(
                &PlcValue::Bool(true),
                Some(&[0xD3, 0, 0, 0, 0, 0]),
                ScalarProfile::default(),
                None,
            )?;
            assert_eq!(write[0], 0x4E);
            let start = 2 + address.read_path().len();
            assert_eq!(&write[start..start + 2], &[4, 0]);
            assert_eq!(&write[start + 2..start + 6], &mask.to_le_bytes());
            assert_eq!(&write[start + 6..], &u32::MAX.to_le_bytes());
            assert!(address
                .write_request(
                    &PlcValue::Bool(true),
                    Some(&[0xC8, 0, 0, 0, 0, 0]),
                    ScalarProfile::default(),
                    None
                )
                .is_err());
        }
        let nested = TagPath::parse("Rows[2].DATA[33]")?;
        assert_eq!(
            ScalarAddress::try_from((&nested, AddressKind::PackedBooleanElement))?.read_name(),
            "Rows[2].DATA[1]"
        );
        Ok(())
    }

    #[derive(Deserialize)]
    struct Captures {
        vectors: Vec<Capture>,
    }
    #[derive(Deserialize)]
    struct Capture {
        tag: String,
        bit: u8,
        width: usize,
        request: String,
        set: bool,
    }

    #[derive(Deserialize)]
    struct StringVectors {
        vectors: Vec<StringVector>,
    }
    #[derive(Deserialize)]
    struct StringVector {
        r#type: u16,
        text: String,
        payload: String,
    }

    fn check_counted_strings(kind: u16) -> Result<()> {
        let fixture: StringVectors =
            serde_json::from_str(include_str!("../tests/fixtures/pycomm3-strings.json"))
                .map_err(|error| invalid(&error.to_string()))?;
        for vector in fixture
            .vectors
            .into_iter()
            .filter(|vector| vector.r#type == kind)
        {
            let mut data = kind.to_le_bytes().to_vec();
            for pair in vector.payload.as_bytes().chunks_exact(2) {
                let text =
                    std::str::from_utf8(pair).map_err(|error| invalid(&error.to_string()))?;
                data.push(
                    u8::from_str_radix(text, 16).map_err(|error| invalid(&error.to_string()))?,
                );
            }
            assert_eq!(
                decode(&data, ScalarProfile::default(), None)?,
                PlcValue::String(vector.text.clone())
            );
            let address: ScalarAddress = "Text".parse()?;
            let actual = address.write_request(
                &PlcValue::String(vector.text),
                Some(&data),
                ScalarProfile::default(),
                None,
            )?;
            let mut expected = vec![0x4D, 3, 0x91, 4, b'T', b'e', b'x', b't'];
            expected.extend_from_slice(&kind.to_le_bytes());
            expected.extend_from_slice(&[1, 0]);
            expected.extend_from_slice(&data[2..]);
            assert_eq!(
                actual, expected,
                "outbound count and octets differ from native Python encoder"
            );
            data.push(0);
            assert!(
                decode(&data, ScalarProfile::default(), None).is_err(),
                "storage padding must not be accepted as one counted scalar"
            );
        }
        Ok(())
    }

    #[test]
    fn cip_string_uses_counted_characters_instead_of_a_fixed_storage_slot() -> Result<()> {
        check_counted_strings(0xD0)
    }

    #[test]
    fn short_string_preserves_iso_8859_1_octets_without_utf8_replacement() -> Result<()> {
        check_counted_strings(0xDA)
    }

    #[test]
    fn rmw_bytes_match_unmodified_libplctag_native_client_captures() -> Result<()> {
        let captures: Captures =
            serde_json::from_str(include_str!("../tests/fixtures/libplctag-rmw.json"))
                .map_err(|error| invalid(&error.to_string()))?;
        assert_eq!(captures.vectors.len(), 8);
        for capture in captures.vectors {
            let address: ScalarAddress = format!("{}.{}", capture.tag, capture.bit).parse()?;
            let kind = match capture.width {
                1 => 0xC2,
                2 => 0xC3,
                4 => 0xC4,
                8 => 0xC5,
                _ => return Err(invalid("unexpected authority integer width")),
            };
            let mut observed = vec![kind, 0];
            observed.resize(2 + capture.width, 0);
            let actual = address.write_request(
                &PlcValue::Bool(capture.set),
                Some(&observed),
                ScalarProfile::default(),
                None,
            )?;
            let expected = capture
                .request
                .as_bytes()
                .chunks_exact(2)
                .map(|pair| {
                    let text =
                        std::str::from_utf8(pair).map_err(|error| invalid(&error.to_string()))?;
                    u8::from_str_radix(text, 16).map_err(|error| invalid(&error.to_string()))
                })
                .collect::<Result<Vec<_>>>()?;
            assert_eq!(
                actual, expected,
                "{} bit={} set={}",
                capture.tag, capture.bit, capture.set
            );
        }
        Ok(())
    }

    #[test]
    fn bit_read_and_atomic_write_use_the_observed_complete_integer_width() -> Result<()> {
        let address: ScalarAddress = "ControlWord.2".parse()?;
        let path = TagPath::parse("ControlWord")?.to_cip_path()?;
        assert_eq!(&address.read_request()[2..2 + path.len()], path);
        assert_eq!(
            address.project(&PlcValue::Dint(4), None)?.into_owned(),
            PlcValue::Bool(true)
        );
        assert_eq!(
            address.project(&PlcValue::Dint(32), None)?.into_owned(),
            PlcValue::Bool(false)
        );
        for (kind, width) in [(0xC2, 1), (0xC3, 2), (0xC4, 4), (0xC5, 8), (0xD3, 4)] {
            let mut observed = vec![kind, 0];
            observed.resize(2 + width, 0);
            for set in [true, false] {
                let request = address.write_request(
                    &PlcValue::Bool(set),
                    Some(&observed),
                    ScalarProfile::default(),
                    None,
                )?;
                assert_eq!(request[0], 0x4E);
                let start = path.len() + 2;
                assert_eq!(&request[start..start + 2], &(width as u16).to_le_bytes());
                let expected_or = if set { 4u64 } else { 0 };
                let expected_and = if set { u64::MAX } else { !4u64 };
                assert_eq!(
                    &request[start + 2..start + 2 + width],
                    &expected_or.to_le_bytes()[..width]
                );
                assert_eq!(
                    &request[start + 2 + width..],
                    &expected_and.to_le_bytes()[..width]
                );
            }
        }
        let high: ScalarAddress = "Counter.63".parse()?;
        assert_eq!(
            high.project(&PlcValue::Lint(i64::MIN), None)?.into_owned(),
            PlcValue::Bool(true)
        );
        assert!(high
            .write_request(
                &PlcValue::Bool(true),
                Some(&[0xC4, 0, 0, 0, 0, 0]),
                ScalarProfile::default(),
                None
            )
            .is_err());
        assert!(address
            .write_request(&PlcValue::Dint(1), None, ScalarProfile::default(), None)
            .is_err());
        Ok(())
    }

    #[test]
    fn msp_offset_boundaries_and_additional_status_are_exact() -> Result<()> {
        let first: ScalarAddress = "parts".parse()?;
        let second: ScalarAddress = "ControlWord".parse()?;
        let request = msp::encode(
            [first.read_request(), second.read_request()].into_iter(),
            MAX_UNCONNECTED_REQUEST_BYTES,
        )?;
        assert_eq!(
            &request[..12],
            &[0x0A, 2, 0x20, 2, 0x24, 1, 2, 0, 6, 0, 0x12, 0]
        );
        let bytes = [
            0x8A, 0, 0x1E, 0, 2, 0, 6, 0, 13, 0, 0xCC, 0, 0, 0, 0xC2, 0, 7, 0xCC, 0, 5, 1, 0x07,
            0x21,
        ];
        let parts = msp::replies(&bytes, 2)?;
        assert_eq!(
            decode(data(parts[0], 0xCC)?, ScalarProfile::default(), None)?,
            PlcValue::Sint(7)
        );
        let (refusal, _) = status(parts[1], 0xCC)?;
        assert_eq!(refusal.general_status, 5);
        assert_eq!(refusal.additional_status, [0x2107]);
        for size in 0..bytes.len() {
            assert!(msp::replies(&bytes[..size], 2)
                .and_then(|parts| {
                    for part in parts {
                        status(part, 0xCC)?;
                    }
                    Ok(())
                })
                .is_err());
        }
        Ok(())
    }
}

#[cfg(test)]
mod template_qualification_regression {
    use super::*;
    #[test]
    fn a_structure_handle_and_byte_count_cannot_establish_a_string_type() {
        let mut arbitrary_structure = vec![0xA0, 2, 0xCE, 0x0F];
        arbitrary_structure.extend_from_slice(&[0; 88]);
        assert!(
            decode(&arbitrary_structure, ScalarProfile::default(), None).is_err(),
            "unqualified 16-bit structure handle and storage size admitted arbitrary UDT as STRING"
        );
    }
}
