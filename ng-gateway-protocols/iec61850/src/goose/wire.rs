//! Bounded ordinary BER GOOSE carried in an Ethernet capture, without I/O.

use crate::{
    asn1::{children, context, string_octets, DecodeBudget},
    ber::{Class, Element, Tag},
    error::ProtocolError,
    mms::data::{self, Data},
};
use std::{borrow::Cow, mem::size_of, str};

const GOOSE_ETHER_TYPE: u16 = 0x88b8;
const VLAN_ETHER_TYPE: u16 = 0x8100;
const MINIMUM_ETHERNET_FRAME: usize = 60;

/// A priority-tagged VLAN zero remains distinct from an untagged frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Vlan {
    /// No IEEE 802.1Q tag was present in the captured Ethernet header.
    Untagged,
    /// All TCI fields are retained independently of subscription matching.
    Tagged {
        identifier: u16,
        priority: u8,
        drop_eligible: bool,
    },
}

/// Exact frame provenance; source and destination are never interchangeable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EthernetHeader {
    /// Destination MAC on the captured Ethernet frame.
    pub destination: [u8; 6],
    /// Original publisher MAC on the captured Ethernet frame.
    pub source: [u8; 6],
    /// Tag presence and complete IEEE 802.1Q TCI.
    pub vlan: Vlan,
}

/// Header extension bits are observations, not inferred security capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Header {
    /// Original unsigned APPID, checked by the subscription's applicable profile.
    pub app_id: u16,
    /// Original Reserved1 word, including any Ethernet simulation indication.
    pub reserved_one: u16,
    /// Original Reserved2 word; unsupported extension profiles cannot be ignored.
    pub reserved_two: u16,
}

/// Ordinary GOOSE PDU; DEFAULT flags retain whether they appeared on the wire.
#[derive(Debug, PartialEq, Eq)]
pub struct Pdu<'a> {
    /// Exact gocbRef text, never normalized into another object identity.
    pub control_block_reference: Cow<'a, str>,
    /// Publisher-advertised TAL; subscriber expiry is a separate profile decision.
    pub time_allowed_to_live: u32,
    /// Exact datSet text, preserving the configured ordered member identity.
    pub data_set_reference: Cow<'a, str>,
    /// Optional goID, with absence distinct from an explicitly empty identifier.
    pub goose_id: Option<Cow<'a, str>>,
    /// State-change event time with all fraction and time-quality bits intact.
    /// This is not automatically a data-set member's source timestamp.
    pub timestamp: [u8; 8],
    /// Original publisher state number, including invalid observations such as zero.
    pub state_number: u32,
    /// Original sequence number; zero is retained for first state transmissions.
    pub sequence_number: u32,
    /// Original context-tag-7 flag, interpreted only by the applicable mapping.
    /// It is independent of member quality.test and of the Ethernet Reserved1 word.
    pub flag: Option<bool>,
    /// Original data-set configuration revision.
    pub configuration_revision: u32,
    /// Original ndsCom DEFAULT flag; true cannot establish a valid baseline.
    pub needs_commissioning: Option<bool>,
    /// Ordered complete values, including repeated data-set slots and exact types.
    pub members: Vec<Data<'a>>,
}

/// One complete capture with its exact Ethernet provenance and GOOSE values.
#[derive(Debug, PartialEq, Eq)]
pub struct Frame<'a> {
    /// Link-layer identity preceding the GOOSE header.
    pub ethernet: EthernetHeader,
    /// APPID and original extension words.
    pub header: Header,
    /// Complete bounded ordinary BER GOOSE PDU.
    pub pdu: Pdu<'a>,
}

impl Frame<'_> {
    /// Transfer complete Ethernet/PDU evidence into a bounded owner before capture reuse.
    /// The owning receiver separately fences source identity, epoch and host receipts.
    pub fn retain(
        self,
        budget: &mut crate::asn1::retention::Budget,
    ) -> Result<Frame<'static>, ProtocolError> {
        budget.allocation(size_of::<Frame<'static>>())?;
        let mut members = budget.vector::<Data<'static>>(self.pdu.members.len())?;
        for member in self.pdu.members {
            members.push(member.retain(budget)?);
        }
        Ok(Frame {
            ethernet: self.ethernet,
            header: self.header,
            pdu: Pdu {
                control_block_reference: budget.text(self.pdu.control_block_reference)?,
                time_allowed_to_live: self.pdu.time_allowed_to_live,
                data_set_reference: budget.text(self.pdu.data_set_reference)?,
                goose_id: self.pdu.goose_id.map(|id| budget.text(id)).transpose()?,
                timestamp: self.pdu.timestamp,
                state_number: self.pdu.state_number,
                sequence_number: self.pdu.sequence_number,
                flag: self.pdu.flag,
                configuration_revision: self.pdu.configuration_revision,
                needs_commissioning: self.pdu.needs_commissioning,
                members,
            },
        })
    }
}

/// Resource policy for a single capture; shared schema/BER accounting is separate.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Maximum complete captured frame, including its Ethernet header and padding.
    pub max_frame_bytes: usize,
    /// Maximum original reference/goID octets before interpretation or allocation.
    pub max_reference_bytes: usize,
    /// Maximum ordered data-set slot count.
    pub max_members: usize,
    /// Recursive Data policy under the same decode budget.
    pub data: data::Limits,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_frame_bytes: 9216,
            max_reference_bytes: 512,
            max_members: 4096,
            data: data::Limits::default(),
        }
    }
}

fn invalid(reason: &'static str) -> ProtocolError {
    ProtocolError::InvalidSchema {
        layer: "GOOSE",
        reason,
    }
}

fn word(bytes: &[u8], offset: usize) -> Result<u16, ProtocolError> {
    let value: [u8; 2] = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| invalid("truncated Ethernet/GOOSE header"))?
        .try_into()
        .map_err(|_| invalid("invalid two-octet header word"))?;
    Ok(u16::from_be_bytes(value))
}

impl EthernetHeader {
    /// Parse the original untagged/single-tag GOOSE Ethernet header without allocation.
    /// Returns the start of the GOOSE-specific header, not an admitted subscription.
    pub fn parse(captured: &[u8]) -> Result<(Self, usize), ProtocolError> {
        if captured.len() < 14 {
            return Err(invalid("truncated Ethernet header"));
        }
        let destination = captured[..6]
            .try_into()
            .map_err(|_| invalid("invalid destination MAC"))?;
        let source = captured[6..12]
            .try_into()
            .map_err(|_| invalid("invalid source MAC"))?;
        let (vlan, type_offset) = if word(captured, 12)? == VLAN_ETHER_TYPE {
            let tci = word(captured, 14)?;
            (
                Vlan::Tagged {
                    identifier: tci & 0x0fff,
                    priority: (tci >> 13) as u8,
                    drop_eligible: tci & 0x1000 != 0,
                },
                16,
            )
        } else {
            (Vlan::Untagged, 12)
        };
        if word(captured, type_offset)? != GOOSE_ETHER_TYPE {
            return Err(ProtocolError::UnsupportedAssociation {
                layer: "GOOSE Ethernet",
                feature: "EtherType or stacked VLAN profile",
            });
        }
        Ok((
            Self {
                destination,
                source,
                vlan,
            },
            type_offset + 2,
        ))
    }
}

/// Complete FCS-free Ethernet envelope, inspectable before any ASN.1 allocation.
/// The native header is exact evidence; a source/profile matcher still owns admission.
pub struct Envelope<'a> {
    /// Exact source, destination and VLAN identity from the restored capture.
    pub ethernet: EthernetHeader,
    /// Original APPID and both reserved words, without profile inference.
    pub header: Header,
    captured: &'a [u8],
    payload_offset: usize,
    end: usize,
}

impl<'a> Envelope<'a> {
    /// Validate complete lengths and one-tag Ethernet shape without decoding a PDU.
    pub fn parse(
        captured: &'a [u8],
        wire_len: usize,
        maximum_bytes: usize,
    ) -> Result<Self, ProtocolError> {
        if maximum_bytes < 22 {
            return Err(ProtocolError::InvalidConfiguration(
                "GOOSE frame/reference limits",
            ));
        }
        if captured.len() > maximum_bytes {
            return Err(ProtocolError::LimitExceeded {
                resource: "GOOSE captured frame bytes",
                limit: maximum_bytes,
            });
        }
        if captured.len() != wire_len || captured.len() < 22 {
            return Err(invalid("incomplete or truncated Ethernet capture"));
        }
        let (ethernet, header_offset) = EthernetHeader::parse(captured)?;
        let length = usize::from(word(captured, header_offset + 2)?);
        if length < 8 {
            return Err(invalid("GOOSE length omits mandatory header words"));
        }
        let end = header_offset
            .checked_add(length)
            .filter(|end| *end <= captured.len())
            .ok_or_else(|| invalid("declared GOOSE length exceeds the complete capture"))?;
        if end != captured.len()
            && (end >= MINIMUM_ETHERNET_FRAME || captured.len() != MINIMUM_ETHERNET_FRAME)
        {
            return Err(invalid("trailing bytes are not minimum Ethernet padding"));
        }
        let header = Header {
            app_id: word(captured, header_offset)?,
            reserved_one: word(captured, header_offset + 4)?,
            reserved_two: word(captured, header_offset + 6)?,
        };
        Ok(Self {
            ethernet,
            header,
            captured,
            payload_offset: header_offset + 8,
            end,
        })
    }

    /// Decode one subscribed ordinary PDU under the original caller's shared schema quota.
    pub fn decode(
        self,
        limits: Limits,
        budget: &mut DecodeBudget,
    ) -> Result<Frame<'a>, ProtocolError> {
        if limits.max_reference_bytes == 0 || limits.max_frame_bytes < 22 {
            return Err(ProtocolError::InvalidConfiguration(
                "GOOSE frame/reference limits",
            ));
        }
        if self.captured.len() > limits.max_frame_bytes {
            return Err(ProtocolError::LimitExceeded {
                resource: "GOOSE captured frame bytes",
                limit: limits.max_frame_bytes,
            });
        }
        budget.raw(&self.captured[..self.payload_offset])?;
        budget.raw(&self.captured[self.end..])?;
        let pdu = decode_pdu(
            &self.captured[self.payload_offset..self.end],
            limits,
            budget,
        )?;
        Ok(Frame {
            ethernet: self.ethernet,
            header: self.header,
            pdu,
        })
    }
}

fn unsigned(element: Element<'_>, tag: u32) -> Result<u32, ProtocolError> {
    if element.tag != context(tag, false) {
        return Err(invalid("unsigned field has another tag or encoding form"));
    }
    u32::try_from(element.unsigned_u128()?).map_err(|_| invalid("unsigned field exceeds 32 bits"))
}

fn text<'a>(
    element: Element<'a>,
    tag: u32,
    limit: usize,
    budget: &mut DecodeBudget,
) -> Result<Cow<'a, str>, ProtocolError> {
    if element.tag.class != Class::Context || element.tag.number != tag {
        return Err(invalid("reference field has another tag"));
    }
    let bytes = string_octets(&element, limit, budget)?;
    if bytes.iter().any(|byte| !(0x20..=0x7e).contains(byte)) {
        return Err(invalid("reference is not an ASN.1 VisibleString"));
    }
    match bytes {
        Cow::Borrowed(bytes) => str::from_utf8(bytes)
            .map(Cow::Borrowed)
            .map_err(|_| invalid("invalid reference encoding")),
        Cow::Owned(bytes) => String::from_utf8(bytes)
            .map(Cow::Owned)
            .map_err(|_| invalid("invalid reference encoding")),
    }
}

/// Decode exactly one ordinary GOOSE PDU. Security/fixed-length extensions require
/// their own verified profile and are explicitly unsupported by this decoder.
pub fn decode_pdu<'a>(
    bytes: &'a [u8],
    limits: Limits,
    budget: &mut DecodeBudget,
) -> Result<Pdu<'a>, ProtocolError> {
    let root = budget.parse(bytes)?;
    let fields = children(root, Tag::new(Class::Application, true, 1))?;
    let mut control_block_reference = None;
    let mut time_allowed_to_live = None;
    let mut data_set_reference = None;
    let mut goose_id = None;
    let mut timestamp = None;
    let mut state_number = None;
    let mut sequence_number = None;
    let mut flag = None;
    let mut configuration_revision = None;
    let mut needs_commissioning = None;
    let mut declared_members = None;
    let mut members = None;
    let mut previous = None;
    for field in fields {
        budget.work(1)?;
        if field.tag.class != Class::Context {
            return Err(invalid("PDU field is not context-specific"));
        }
        let tag = field.tag.number;
        if previous.is_some_and(|old| tag <= old) {
            return Err(invalid("duplicate or reordered PDU field"));
        }
        previous = Some(tag);
        match tag {
            0 => {
                control_block_reference =
                    Some(text(field, tag, limits.max_reference_bytes, budget)?)
            }
            1 => time_allowed_to_live = Some(unsigned(field, tag)?),
            2 => data_set_reference = Some(text(field, tag, limits.max_reference_bytes, budget)?),
            3 => goose_id = Some(text(field, tag, limits.max_reference_bytes, budget)?),
            4 => {
                let octets = string_octets(&field, 8, budget)?;
                timestamp = Some(
                    octets
                        .as_ref()
                        .try_into()
                        .map_err(|_| invalid("event timestamp must contain eight octets"))?,
                );
            }
            5 => state_number = Some(unsigned(field, tag)?),
            6 => sequence_number = Some(unsigned(field, tag)?),
            7 | 9 => {
                if field.tag != context(tag, false) {
                    return Err(invalid("DEFAULT flag must be primitive BOOLEAN"));
                }
                let value = field.boolean()?;
                if tag == 7 {
                    flag = Some(value);
                } else {
                    needs_commissioning = Some(value);
                }
            }
            8 => configuration_revision = Some(unsigned(field, tag)?),
            10 => declared_members = Some(unsigned(field, tag)?),
            11 => {
                let children = children(field, context(tag, true))?;
                if children.len() > limits.max_members {
                    return Err(ProtocolError::LimitExceeded {
                        resource: "GOOSE data-set members",
                        limit: limits.max_members,
                    });
                }
                let mut values = budget.vector(children.len())?;
                for child in children {
                    values.push(data::decode_element(child, limits.data, budget)?);
                }
                members = Some(values);
            }
            _ => {
                return Err(ProtocolError::UnsupportedAssociation {
                    layer: "GOOSE",
                    feature: "security, fixed-length or unknown PDU extension",
                })
            }
        }
    }
    let members = members.ok_or_else(|| invalid("missing allData"))?;
    let declared_members = declared_members.ok_or_else(|| invalid("missing numDatSetEntries"))?;
    if usize::try_from(declared_members)
        .map_err(|_| invalid("member count is not representable"))?
        != members.len()
    {
        return Err(invalid(
            "numDatSetEntries differs from complete ordered allData",
        ));
    }
    Ok(Pdu {
        control_block_reference: control_block_reference
            .ok_or_else(|| invalid("missing gocbRef"))?,
        time_allowed_to_live: time_allowed_to_live
            .ok_or_else(|| invalid("missing timeAllowedToLive"))?,
        data_set_reference: data_set_reference.ok_or_else(|| invalid("missing datSet"))?,
        goose_id,
        timestamp: timestamp.ok_or_else(|| invalid("missing event timestamp"))?,
        state_number: state_number.ok_or_else(|| invalid("missing stNum"))?,
        sequence_number: sequence_number.ok_or_else(|| invalid("missing sqNum"))?,
        flag,
        configuration_revision: configuration_revision.ok_or_else(|| invalid("missing confRev"))?,
        needs_commissioning,
        members,
    })
}
