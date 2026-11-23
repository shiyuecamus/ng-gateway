//! CIP request, response, and Common Packet Format codecs.

/// Borrowed native Symbol Object enumeration records and page framing.
pub mod symbol;

use bytes::{Buf, BufMut, BytesMut};

use crate::{Decode, Encode, ProtocolError, Result};

/// CIP Read Tag service code.
pub const READ_TAG: u8 = 0x4C;
/// CIP Write Tag service code.
pub const WRITE_TAG: u8 = 0x4D;
#[allow(dead_code)]
/// CIP Multiple Service Packet service code.
pub const MULTIPLE_SERVICE_PACKET: u8 = 0x0A;

/// An unconnected CIP service request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CipRequest {
    /// CIP service code.
    pub service: u8,
    /// Word-aligned encoded request path.
    pub path: Vec<u8>,
    /// Service-specific request data.
    pub data: Vec<u8>,
}

impl CipRequest {
    /// Creates a request from an encoded path and service data.
    pub fn new(service: u8, path: Vec<u8>, data: Vec<u8>) -> Self {
        Self {
            service,
            path,
            data,
        }
    }

    /// Validates path presence, alignment, and the one-byte word-count limit.
    pub fn validate(&self) -> Result<()> {
        if self.path.is_empty() {
            return Err(ProtocolError::new(format!(
                "invalid CIP request path for service 0x{:02X}: path must not be empty",
                self.service
            )));
        }

        if !self.path.len().is_multiple_of(2) {
            return Err(ProtocolError::new(format!(
                "invalid CIP request path for service 0x{:02X}: path length {} is not word-aligned",
                self.service,
                self.path.len()
            )));
        }

        let path_words = self.path.len() / 2;
        if path_words > usize::from(u8::MAX) {
            return Err(ProtocolError::new(format!(
                "invalid CIP request path for service 0x{:02X}: path length {} bytes exceeds 510-byte CIP limit",
                self.service,
                self.path.len()
            )));
        }

        Ok(())
    }

    /// Validates and appends the encoded request to `buf`.
    pub fn encode(&self, buf: &mut BytesMut) -> Result<()> {
        self.validate()?;
        buf.put_u8(self.service);
        let path_words =
            u8::try_from(self.path.len() / 2).expect("validated path word count fits in u8");
        buf.put_u8(path_words);
        buf.put_slice(&self.path);
        buf.put_slice(&self.data);
        Ok(())
    }
}

impl Decode for CipRequest {
    fn decode(buf: &mut impl Buf) -> Result<Self> {
        if buf.remaining() < 2 {
            return Err(ProtocolError::new("CIP request too short".to_string()));
        }

        let service = buf.get_u8();
        let path_size_words = buf.get_u8() as usize;
        let path_len = path_size_words * 2;
        if buf.remaining() < path_len {
            return Err(ProtocolError::new("CIP request path truncated".to_string()));
        }
        let path = buf.copy_to_bytes(path_len).to_vec();
        let data = buf.copy_to_bytes(buf.remaining()).to_vec();

        Ok(Self {
            service,
            path,
            data,
        })
    }
}

/// A decoded CIP service response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CipResponse {
    /// Reply service code, normally the request service with bit 7 set.
    pub service: u8,
    /// CIP general status code.
    pub status: u8,
    /// Optional 16-bit extended status words.
    pub additional_status: Vec<u16>,
    /// Service-specific response data.
    pub data: Vec<u8>,
}

impl Encode for CipResponse {
    fn encode(&self, buf: &mut BytesMut) {
        buf.put_u8(self.service);
        buf.put_u8(0);
        buf.put_u8(self.status);
        buf.put_u8(self.additional_status.len() as u8);
        for status in &self.additional_status {
            buf.put_u16_le(*status);
        }
        buf.put_slice(&self.data);
    }
}

impl Decode for CipResponse {
    fn decode(buf: &mut impl Buf) -> Result<Self> {
        if buf.remaining() < 4 {
            return Err(ProtocolError::new("CIP response too short".to_string()));
        }

        let service = buf.get_u8();
        let _reserved = buf.get_u8();
        let status = buf.get_u8();
        let additional_status_size = buf.get_u8() as usize;
        if buf.remaining() < additional_status_size * 2 {
            return Err(ProtocolError::new(
                "CIP response additional status truncated".to_string(),
            ));
        }

        let mut additional_status = Vec::with_capacity(additional_status_size);
        for _ in 0..additional_status_size {
            additional_status.push(buf.get_u16_le());
        }
        let data = buf.copy_to_bytes(buf.remaining()).to_vec();

        Ok(Self {
            service,
            status,
            additional_status,
            data,
        })
    }
}

/// One Common Packet Format item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpfItem {
    /// CPF item type identifier.
    pub type_id: u16,
    /// Item payload.
    pub data: Vec<u8>,
}

/// Payload carried by SendRRData or SendUnitData encapsulation commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendDataRequest {
    /// Encapsulation interface handle; zero for CIP.
    pub interface_handle: u32,
    /// Encapsulation timeout in seconds.
    pub timeout: u16,
    /// Common Packet Format items.
    pub items: Vec<CpfItem>,
}

impl SendDataRequest {
    /// Wraps an unconnected CIP message in the standard null-address/data items.
    pub fn unconnected(item_data: &[u8]) -> Self {
        Self {
            interface_handle: 0,
            timeout: 5,
            items: vec![
                CpfItem {
                    type_id: 0x0000,
                    data: Vec::new(),
                },
                CpfItem {
                    type_id: 0x00B2,
                    data: item_data.to_vec(),
                },
            ],
        }
    }
}

impl Encode for SendDataRequest {
    fn encode(&self, buf: &mut BytesMut) {
        buf.put_u32_le(self.interface_handle);
        buf.put_u16_le(self.timeout);
        buf.put_u16_le(self.items.len() as u16);
        for item in &self.items {
            buf.put_u16_le(item.type_id);
            buf.put_u16_le(item.data.len() as u16);
            buf.put_slice(&item.data);
        }
    }
}

impl Decode for SendDataRequest {
    fn decode(buf: &mut impl Buf) -> Result<Self> {
        if buf.remaining() < 8 {
            return Err(ProtocolError::new("CPF data too short"));
        }

        let interface_handle = buf.get_u32_le();
        let timeout = buf.get_u16_le();
        let item_count = buf.get_u16_le() as usize;
        let mut items = Vec::with_capacity(item_count);
        for _ in 0..item_count {
            if buf.remaining() < 4 {
                return Err(ProtocolError::new("Response truncated while parsing items"));
            }
            let type_id = buf.get_u16_le();
            let item_length = buf.get_u16_le() as usize;
            if buf.remaining() < item_length {
                return Err(ProtocolError::new("Data item truncated"));
            }
            items.push(CpfItem {
                type_id,
                data: buf.copy_to_bytes(item_length).to_vec(),
            });
        }

        Ok(Self {
            interface_handle,
            timeout,
            items,
        })
    }
}

/// Stable mandatory Identity Object fields, excluding operational status and name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControllerIdentity {
    /// ODVA vendor identifier.
    pub vendor_id: u16,
    /// Identity device type.
    pub device_type: u16,
    /// Vendor product code.
    pub product_code: u16,
    /// Major product revision.
    pub revision_major: u8,
    /// Minor product revision.
    pub revision_minor: u8,
    /// Stable product serial number; not cryptographic attestation.
    pub serial_number: u32,
}

impl TryFrom<&CipResponse> for ControllerIdentity {
    type Error = ProtocolError;

    fn try_from(reply: &CipResponse) -> Result<Self> {
        if reply.service != 0x81 || reply.status != 0 {
            return Err(ProtocolError::new(
                "Identity requires successful Get_Attributes_All reply",
            ));
        }
        let data = &reply.data;
        let fixed = data
            .get(..15)
            .ok_or_else(|| ProtocolError::new("Incomplete standard Identity attributes"))?;
        let name_end = 15 + usize::from(fixed[14]);
        if data.get(15..name_end).is_none() {
            return Err(ProtocolError::new(
                "Incomplete counted Identity product name",
            ));
        }
        Ok(Self {
            vendor_id: u16::from_le_bytes([fixed[0], fixed[1]]),
            device_type: u16::from_le_bytes([fixed[2], fixed[3]]),
            product_code: u16::from_le_bytes([fixed[4], fixed[5]]),
            revision_major: fixed[6],
            revision_minor: fixed[7],
            serial_number: u32::from_le_bytes([fixed[10], fixed[11], fixed[12], fixed[13]]),
        })
    }
}

#[cfg(test)]
mod identity_projection_tests {
    use super::*;

    fn response() -> CipResponse {
        CipResponse {
            service: 0x81,
            status: 0,
            additional_status: Vec::new(),
            data: vec![
                1, 0, 14, 0, 0x34, 0x12, 32, 2, 5, 0x80, 0x98, 0xBA, 0xDC, 0xFE, 3, b'L', b'A',
                b'B',
            ],
        }
    }

    #[test]
    fn identity_pin_preserves_all_six_fields_and_excludes_live_status() -> Result<()> {
        let mut reply = response();
        let first = ControllerIdentity::try_from(&reply)?;
        assert_eq!(
            first,
            ControllerIdentity {
                vendor_id: 1,
                device_type: 14,
                product_code: 0x1234,
                revision_major: 32,
                revision_minor: 2,
                serial_number: 0xFEDCBA98
            }
        );
        reply.data[8..10].copy_from_slice(&0x1234u16.to_le_bytes());
        assert_eq!(ControllerIdentity::try_from(&reply)?, first);
        reply.data.extend_from_slice(&[7, 8]);
        assert_eq!(ControllerIdentity::try_from(&reply)?, first);
        Ok(())
    }

    #[test]
    fn every_truncated_identity_or_wrong_service_status_fails_closed() -> Result<()> {
        let original = response();
        for length in 0..original.data.len() {
            let mut reply = original.clone();
            reply.data.truncate(length);
            assert!(ControllerIdentity::try_from(&reply).is_err());
        }
        let mut reply = original.clone();
        reply.status = 8;
        assert!(ControllerIdentity::try_from(&reply).is_err());
        reply = original;
        reply.service = 0xCC;
        assert!(ControllerIdentity::try_from(&reply).is_err());
        Ok(())
    }
}

/// Borrowed, exactly bounded service replies inside one correlated Multiple Service Packet.
pub struct MultipleServiceReplies<'a> {
    body: &'a [u8],
    base: usize,
    count: usize,
}

impl<'a> MultipleServiceReplies<'a> {
    /// Validate complete native offsets before publishing any borrowed service reply.
    pub fn new(body: &'a [u8], count: usize) -> Result<Self> {
        let header = body
            .get(..4)
            .ok_or_else(|| ProtocolError::new("Truncated MSP response header"))?;
        if header[0] != 0x8A
            || header[1] != 0
            || !matches!(header[2], 0 | 0x1E)
            || count == 0
            || count > usize::from(u16::MAX)
        {
            return Err(ProtocolError::new(
                "Invalid MSP response header or expected count",
            ));
        }
        let base = 4 + usize::from(header[3]) * 2;
        let encoded = body
            .get(base..base + 2)
            .ok_or_else(|| ProtocolError::new("Truncated MSP reply count"))?;
        if usize::from(u16::from_le_bytes([encoded[0], encoded[1]])) != count {
            return Err(ProtocolError::new("MSP reply count differs from request"));
        }
        let table_end = base + 2 + count * 2;
        let table = body
            .get(base + 2..table_end)
            .ok_or_else(|| ProtocolError::new("Truncated MSP reply offsets"))?;
        let mut previous = None;
        for word in table.as_chunks::<2>().0 {
            let start = base + usize::from(u16::from_le_bytes([word[0], word[1]]));
            if start < table_end
                || start >= body.len()
                || previous.is_some_and(|offset| offset >= start)
            {
                return Err(ProtocolError::new("Invalid MSP service boundaries"));
            }
            if previous.is_none() && start != table_end {
                return Err(ProtocolError::new("Unclaimed MSP response prefix"));
            }
            previous = Some(start);
        }
        let result = Self { body, base, count };
        for reply in result.replies() {
            let header = reply
                .get(..4)
                .ok_or_else(|| ProtocolError::new("Truncated MSP embedded service header"))?;
            if header[1] != 0 || reply.len() < 4 + usize::from(header[3]) * 2 {
                return Err(ProtocolError::new(
                    "Malformed MSP embedded additional status",
                ));
            }
        }
        Ok(result)
    }

    /// Iterate the original count of disjoint, ordered native service replies without copying.
    pub fn replies(&self) -> impl ExactSizeIterator<Item = &'a [u8]> + '_ {
        (0..self.count).map(move |index| {
            let entry = self.base + 2 + index * 2;
            let start = self.base
                + usize::from(u16::from_le_bytes([self.body[entry], self.body[entry + 1]]));
            let end = if index + 1 == self.count {
                self.body.len()
            } else {
                self.base
                    + usize::from(u16::from_le_bytes([
                        self.body[entry + 2],
                        self.body[entry + 3],
                    ]))
            };
            &self.body[start..end]
        })
    }
}

#[cfg(test)]
mod multiple_reply_tests {
    use super::*;
    #[test]
    fn partial_service_and_outer_additional_status_keep_exact_native_leaf_bytes() -> Result<()> {
        let body = [
            0x8A, 0, 0x1E, 1, 0x34, 0x12, 2, 0, 6, 0, 12, 0, 0xCC, 0, 0, 0, 0xC4, 0, 0xCC, 0, 8, 1,
            0x78, 0x56,
        ];
        let parsed = MultipleServiceReplies::new(&body, 2)?;
        let replies: Vec<_> = parsed.replies().collect();
        assert_eq!(replies, [&body[12..18], &body[18..]]);
        assert!(std::ptr::eq(replies[0].as_ptr(), body[12..].as_ptr()));
        Ok(())
    }
    #[test]
    fn malformed_offsets_counts_and_unclaimed_prefix_fail_before_publication() -> Result<()> {
        let valid = vec![
            0x8A, 0, 0, 0, 2, 0, 6, 0, 10, 0, 0xCC, 0, 0, 0, 0xCC, 0, 0, 0,
        ];
        assert_eq!(MultipleServiceReplies::new(&valid, 2)?.replies().len(), 2);
        for length in 0..14 {
            assert!(MultipleServiceReplies::new(&valid[..length], 2).is_err());
        }
        for (index, value) in [(0, 0xCC), (1, 1), (2, 6), (4, 1), (6, 7), (8, 6), (8, 255)] {
            let mut invalid = valid.clone();
            invalid[index] = value;
            assert!(MultipleServiceReplies::new(&invalid, 2).is_err());
        }
        assert!(MultipleServiceReplies::new(&valid, 0).is_err());
        Ok(())
    }
}
