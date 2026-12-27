//! Shared ASN.1 schema accounting above the generic BER parser.
//!
//! One budget may span Presentation and its embedded ACSE values. Schema work
//! and requested descriptor capacity are charged separately from the BER tree.
//! Constructed strings follow X.690 (12/1997) §§8.6, 8.7, 8.18 and 8.20;
//! §8.18 notes that EXTERNAL wire representation is unchanged from X.208/1990.
//! Character-string octets remain encoded octets; no UTF-8 or ISO-2022 text
//! interpretation is claimed by the Presentation/ACSE layer.
//! <https://www.itu.int/ITU-T/studygroups/com10/languages/X.690_1297.pdf>

pub mod retention;

use crate::{
    asn1::retention::Budget,
    ber::{
        BitString, Class, DecodeBudget as BerDecodeBudget, Element, LengthForm,
        Limits as BerLimits, Reader, Tag, Usage as BerUsage, Value, Writer,
    },
    error::ProtocolError,
};
use std::{borrow::Cow, mem::size_of};

/// Limits for one cumulative schema operation; these are local resource policies.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Generic BER limits, including recursive parsing of embedded values.
    pub ber: BerLimits,
    /// Total schema descriptors admitted across nested codecs.
    pub max_items: usize,
    /// Requested capacity of schema-owned vectors, independent of BER vectors.
    pub max_allocation_bytes: usize,
    /// Semantic field inspections and primitive octets validated.
    pub max_work: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            ber: BerLimits::default(),
            max_items: 4096,
            max_allocation_bytes: 1024 * 1024,
            max_work: 2 * 1024 * 1024,
        }
    }
}
/// Cumulative usage remains charged even when a schema rejects its input.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub items: usize,
    pub allocation_bytes: usize,
    pub work: usize,
}
/// Decode owner; never reset a budget when descending into ACSE or user data.
pub struct DecodeBudget {
    ber: BerDecodeBudget,
    limits: Limits,
    usage: Usage,
}
/// An inbound ASN.1 value tied to the exact slice and cumulative decoding
/// budget that admitted it. Only the Presentation decoder can hand off an
/// already validated element. Consumers cannot pair a tree with different bytes.
pub struct InboundValue<'a, 'budget> {
    pub(crate) wire: &'a [u8],
    pub(crate) root: Option<Element<'a>>,
    pub(crate) budget: &'budget mut DecodeBudget,
}

impl AsRef<[u8]> for InboundValue<'_, '_> {
    fn as_ref(&self) -> &[u8] {
        self.wire
    }
}

impl DecodeBudget {
    /// Bind an unparsed standalone PDU. The request owner checks association,
    /// time and negotiated size before decoding any bytes.
    pub fn standalone<'a>(&mut self, wire: &'a [u8]) -> InboundValue<'a, '_> {
        InboundValue {
            wire,
            root: None,
            budget: self,
        }
    }

    pub fn new(limits: Limits) -> Result<Self, ProtocolError> {
        Ok(Self {
            ber: BerDecodeBudget::new(limits.ber)?,
            limits,
            usage: Usage::default(),
        })
    }
    pub const fn usage(&self) -> Usage {
        self.usage
    }
    pub fn ber_usage(&self) -> BerUsage {
        self.ber.usage()
    }
    /// Admit caller-owned schema lookup and queue descriptors before allocating their storage.
    /// This is logical capacity accounting, independent of allocator overhead and process RSS.
    pub fn external_descriptors<T>(&mut self, count: usize) -> Result<(), ProtocolError> {
        charge(
            &mut self.usage.items,
            count,
            self.limits.max_items,
            "ASN.1 schema items",
        )?;
        self.allocation(
            count
                .checked_mul(size_of::<T>())
                .ok_or(ProtocolError::AllocationFailed)?,
        )
    }
    /// Admit both newly allocated bytes and storage transferred from a different decode owner.
    pub(crate) fn allocation(&mut self, bytes: usize) -> Result<(), ProtocolError> {
        charge(
            &mut self.usage.allocation_bytes,
            bytes,
            self.limits.max_allocation_bytes,
            "ASN.1 schema allocation",
        )
    }
    pub(crate) fn parse<'a>(&mut self, bytes: &'a [u8]) -> Result<Element<'a>, ProtocolError> {
        let mut reader = Reader::new(bytes, &mut self.ber)?;
        let element = reader
            .read()?
            .ok_or(ProtocolError::Truncated { offset: 0 })?;
        reader.finish()?;
        Ok(element)
    }
    pub(crate) fn raw(&mut self, bytes: &[u8]) -> Result<(), ProtocolError> {
        self.ber.charge_input_bytes(bytes.len())?;
        self.work(bytes.len())
    }
    pub(crate) fn work(&mut self, count: usize) -> Result<(), ProtocolError> {
        charge(
            &mut self.usage.work,
            count,
            self.limits.max_work,
            "ASN.1 schema work",
        )
    }
    pub(crate) fn byte_buffer(&mut self, bytes: usize) -> Result<Vec<u8>, ProtocolError> {
        self.allocation(bytes)?;
        let mut result = Vec::new();
        result
            .try_reserve_exact(bytes)
            .map_err(|_| ProtocolError::AllocationFailed)?;
        Ok(result)
    }
    pub(crate) fn boxed<T>(&mut self, value: T) -> Result<Box<T>, ProtocolError> {
        charge(
            &mut self.usage.items,
            1,
            self.limits.max_items,
            "ASN.1 schema items",
        )?;
        self.allocation(size_of::<T>())?;
        Ok(Box::new(value))
    }
    /// Admit geometric descriptor capacity before growing a schema-owned vector.
    pub(crate) fn push<T>(&mut self, values: &mut Vec<T>, value: T) -> Result<(), ProtocolError> {
        if values.len() == values.capacity() {
            let capacity = if values.capacity() == 0 {
                4
            } else {
                values
                    .capacity()
                    .checked_mul(2)
                    .ok_or(ProtocolError::AllocationFailed)?
            };
            let additional = capacity - values.capacity();
            charge(
                &mut self.usage.items,
                additional,
                self.limits.max_items,
                "ASN.1 schema items",
            )?;
            self.allocation(
                additional
                    .checked_mul(size_of::<T>())
                    .ok_or(ProtocolError::AllocationFailed)?,
            )?;
            values
                .try_reserve_exact(capacity - values.len())
                .map_err(|_| ProtocolError::AllocationFailed)?;
        }
        values.push(value);
        Ok(())
    }

    pub(crate) fn vector<T>(&mut self, count: usize) -> Result<Vec<T>, ProtocolError> {
        charge(
            &mut self.usage.items,
            count,
            self.limits.max_items,
            "ASN.1 schema items",
        )?;
        let bytes = count
            .checked_mul(size_of::<T>())
            .ok_or(ProtocolError::AllocationFailed)?;
        self.allocation(bytes)?;
        let mut vector = Vec::new();
        vector
            .try_reserve_exact(count)
            .map_err(|_| ProtocolError::AllocationFailed)?;
        Ok(vector)
    }
}
fn charge(
    used: &mut usize,
    amount: usize,
    limit: usize,
    resource: &'static str,
) -> Result<(), ProtocolError> {
    let total = used
        .checked_add(amount)
        .filter(|total| *total <= limit)
        .ok_or(ProtocolError::LimitExceeded { resource, limit })?;
    *used = total;
    Ok(())
}
/// Canonical BER OBJECT IDENTIFIER contents; equality is semantic because leading
/// zero base-128 subidentifier groups and unterminated groups are rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectIdentifier<'a>(Cow<'a, [u8]>);
impl<'a> ObjectIdentifier<'a> {
    /// Validate canonical borrowed BER contents before retaining their identity.
    pub fn new(bytes: &'a [u8]) -> Result<Self, ProtocolError> {
        if bytes.is_empty() {
            return Err(ProtocolError::InvalidValue("empty OBJECT IDENTIFIER"));
        }
        let mut first = true;
        for byte in bytes {
            if first && *byte == 0x80 {
                return Err(ProtocolError::InvalidValue(
                    "nonminimal OBJECT IDENTIFIER subidentifier",
                ));
            }
            first = byte & 0x80 == 0;
        }
        if !first {
            return Err(ProtocolError::InvalidValue(
                "unterminated OBJECT IDENTIFIER subidentifier",
            ));
        }
        Ok(Self(Cow::Borrowed(bytes)))
    }
    pub fn contents(&self) -> &[u8] {
        self.0.as_ref()
    }

    pub(crate) fn owned_capacity(&self) -> usize {
        match &self.0 {
            Cow::Borrowed(_) => 0,
            Cow::Owned(bytes) => bytes.capacity(),
        }
    }

    /// Move owned contents or copy borrowed bytes under a separate retention owner.
    pub fn retain(self, budget: &mut Budget) -> Result<ObjectIdentifier<'static>, ProtocolError> {
        Ok(ObjectIdentifier(budget.bytes(self.0)?))
    }
}
pub(crate) const fn universal(number: u32, constructed: bool) -> Tag {
    Tag::new(Class::Universal, constructed, number)
}
pub(crate) const fn context(number: u32, constructed: bool) -> Tag {
    Tag::new(Class::Context, constructed, number)
}
pub(crate) const fn application(number: u32, constructed: bool) -> Tag {
    Tag::new(Class::Application, constructed, number)
}
pub(crate) fn children<'a>(
    element: Element<'a>,
    tag: Tag,
) -> Result<Vec<Element<'a>>, ProtocolError> {
    if element.tag != tag {
        return Err(ProtocolError::InvalidValue("unexpected ASN.1 tag"));
    }
    match element.value {
        Value::Constructed(children) => Ok(children),
        _ => Err(ProtocolError::InvalidValue(
            "expected constructed ASN.1 value",
        )),
    }
}
pub(crate) fn explicit<'a>(element: Element<'a>) -> Result<Element<'a>, ProtocolError> {
    match element.value {
        Value::Constructed(mut items) if element.tag.constructed && items.len() == 1 => items
            .pop()
            .ok_or(ProtocolError::InvalidValue("empty explicit value")),
        _ => Err(ProtocolError::InvalidValue(
            "explicit field must contain exactly one value",
        )),
    }
}
pub(crate) fn oid<'a>(
    element: &Element<'a>,
    budget: &mut DecodeBudget,
) -> Result<ObjectIdentifier<'a>, ProtocolError> {
    let bytes = element.primitive()?;
    budget.work(bytes.len())?;
    ObjectIdentifier::new(bytes)
}
pub(crate) fn ordered(previous: &mut Option<u32>, number: u32) -> Result<(), ProtocolError> {
    if previous.is_some_and(|old| number <= old) {
        return Err(ProtocolError::InvalidValue(
            "duplicate or out-of-order SEQUENCE field",
        ));
    }
    *previous = Some(number);
    Ok(())
}

/// The three encodings shared by ASN.1 EXTERNAL and Presentation PDV-list.
#[derive(Debug, PartialEq, Eq)]
pub enum EmbeddedValue<'a> {
    SingleAsn1(Element<'a>),
    Octets(Cow<'a, [u8]>),
    Bits(BitStringValue<'a>),
}
pub(crate) fn encode_embedded(
    writer: &mut Writer,
    value: &EmbeddedValue<'_>,
) -> Result<(), ProtocolError> {
    match value {
        EmbeddedValue::SingleAsn1(element) => {
            writer.constructed(context(0, true), LengthForm::Definite, |writer| {
                writer.element(element)
            })
        }
        EmbeddedValue::Octets(bytes) => writer.primitive(context(1, false), bytes),
        EmbeddedValue::Bits(bits) => writer.bit_string(context(2, false), bits.as_bits()?),
    }
}

/// A primitive or normalized constructed BER string. Normalization is fallible
/// and charged to the same cumulative schema budget as the owning APDU.
pub(crate) fn string_octets<'a>(
    element: &Element<'a>,
    max: usize,
    budget: &mut DecodeBudget,
) -> Result<Cow<'a, [u8]>, ProtocolError> {
    fn measure(el: &Element<'_>, budget: &mut DecodeBudget) -> Result<usize, ProtocolError> {
        budget.work(1)?;
        match &el.value {
            Value::Primitive(bytes) => {
                budget.work(bytes.len())?;
                Ok(bytes.len())
            }
            Value::Constructed(children) => {
                let mut total: usize = 0;
                for child in children {
                    if child.tag.class != Class::Universal || child.tag.number != 4 {
                        return Err(ProtocolError::InvalidValue(
                            "constructed string segment has the wrong tag",
                        ));
                    }
                    total = total
                        .checked_add(measure(child, budget)?)
                        .ok_or(ProtocolError::AllocationFailed)?;
                }
                Ok(total)
            }
        }
    }
    fn append(el: &Element<'_>, out: &mut Vec<u8>) {
        match &el.value {
            Value::Primitive(bytes) => out.extend_from_slice(bytes),
            Value::Constructed(children) => {
                for child in children {
                    append(child, out);
                }
            }
        }
    }
    let length = measure(element, budget)?;
    if length > max {
        return Err(ProtocolError::LimitExceeded {
            resource: "ASN.1 normalized string",
            limit: max,
        });
    }
    match &element.value {
        Value::Primitive(bytes) => Ok(Cow::Borrowed(bytes)),
        Value::Constructed(_) => {
            let mut bytes = budget.byte_buffer(length)?;
            budget.work(length)?;
            append(element, &mut bytes);
            Ok(Cow::Owned(bytes))
        }
    }
}
/// BER BIT STRING normalized without losing the number of unused tail bits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BitStringValue<'a> {
    bytes: Cow<'a, [u8]>,
    unused: u8,
}
impl<'a> From<BitString<'a>> for BitStringValue<'a> {
    fn from(value: BitString<'a>) -> Self {
        Self {
            bytes: Cow::Borrowed(value.bytes()),
            unused: value.unused_bits(),
        }
    }
}
impl<'a> BitStringValue<'a> {
    /// Validate owned or borrowed octets before exposing the exact bit-string value.
    pub fn new(bytes: Cow<'a, [u8]>, unused: u8) -> Result<Self, ProtocolError> {
        BitString::new(unused, &bytes)?;
        Ok(Self { bytes, unused })
    }
    pub fn as_bits(&self) -> Result<BitString<'_>, ProtocolError> {
        BitString::new(self.unused, &self.bytes)
    }

    pub(crate) fn owned_capacity(&self) -> usize {
        match &self.bytes {
            Cow::Borrowed(_) => 0,
            Cow::Owned(bytes) => bytes.capacity(),
        }
    }

    /// Retain exact bits and unused wire padding without an implicit unbounded clone.
    pub fn retain(self, budget: &mut Budget) -> Result<BitStringValue<'static>, ProtocolError> {
        Ok(BitStringValue {
            bytes: budget.bytes(self.bytes)?,
            unused: self.unused,
        })
    }
}
pub(crate) fn bit_string<'a>(
    element: &Element<'a>,
    max: usize,
    budget: &mut DecodeBudget,
) -> Result<BitStringValue<'a>, ProtocolError> {
    fn measure(el: &Element<'_>, budget: &mut DecodeBudget) -> Result<(usize, u8), ProtocolError> {
        budget.work(1)?;
        match &el.value {
            Value::Primitive(_) => {
                let bits = el.bit_string()?;
                budget.work(bits.bytes().len())?;
                Ok((bits.bytes().len(), bits.unused_bits()))
            }
            Value::Constructed(children) => {
                let mut size: usize = 0;
                let mut unused = 0;
                for child in children {
                    if unused != 0 {
                        return Err(ProtocolError::InvalidValue(
                            "nonfinal BIT STRING segment has unused bits",
                        ));
                    }
                    if child.tag.class != Class::Universal || child.tag.number != 3 {
                        return Err(ProtocolError::InvalidValue(
                            "BIT STRING segment has the wrong tag",
                        ));
                    }
                    let (length, tail) = measure(child, budget)?;
                    size = size
                        .checked_add(length)
                        .ok_or(ProtocolError::AllocationFailed)?;
                    unused = tail;
                }
                Ok((size, unused))
            }
        }
    }
    fn append(el: &Element<'_>, bytes: &mut Vec<u8>) -> Result<(), ProtocolError> {
        match &el.value {
            Value::Primitive(_) => bytes.extend_from_slice(el.bit_string()?.bytes()),
            Value::Constructed(children) => {
                for child in children {
                    append(child, bytes)?;
                }
            }
        }
        Ok(())
    }
    let (size, unused) = measure(element, budget)?;
    if size > max {
        return Err(ProtocolError::LimitExceeded {
            resource: "ASN.1 normalized BIT STRING",
            limit: max,
        });
    }
    match &element.value {
        Value::Primitive(_) => Ok(element.bit_string()?.into()),
        Value::Constructed(_) => {
            let mut bytes = budget.byte_buffer(size)?;
            budget.work(size)?;
            append(element, &mut bytes)?;
            Ok(BitStringValue {
                bytes: Cow::Owned(bytes),
                unused,
            })
        }
    }
}
