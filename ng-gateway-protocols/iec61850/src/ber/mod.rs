//! BER elements with a shared cumulative decode budget and bounded encoding.
//!
//! Constructed values are fully checked before being returned; primitive bytes
//! borrow the input. An application cannot accidentally skip a malformed nested
//! value by merely reading the outer tag. Depth is additionally capped at 64 to
//! bound the parser and destructor stack regardless of operator configuration.

use bytes::Bytes;
use std::mem::size_of;

use crate::error::ProtocolError;

const STACK_DEPTH_LIMIT: usize = 64;

/// ASN.1 tag class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// Types defined by ASN.1 itself.
    Universal,
    /// Types named by an application specification.
    Application,
    /// Implicit or explicit tags local to the enclosing schema.
    Context,
    /// Private-use tags.
    Private,
}

/// A tag including its primitive/constructed distinction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tag {
    /// Identifier class.
    pub class: Class,
    /// Whether contents contain nested BER elements.
    pub constructed: bool,
    /// Tag number, including the high-tag-number form.
    pub number: u32,
}

impl Tag {
    /// Construct a tag. Universal tag zero is reserved for the decoder's EOC.
    pub const fn new(class: Class, constructed: bool, number: u32) -> Self {
        Self {
            class,
            constructed,
            number,
        }
    }
}

/// Limits for one shared decode budget, possibly spanning multiple input slices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Maximum element depth; a top-level element has depth one.
    pub max_depth: usize,
    /// Total elements across all readers borrowing this budget.
    pub max_nodes: usize,
    /// Total source slice lengths admitted by the budget.
    pub max_input_bytes: usize,
    /// Requested capacity of owned child arrays; input slices remain borrowed.
    pub max_allocation_bytes: usize,
    /// Octets inspected or traversed. Failed parses still consume work.
    pub max_work: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_depth: 32,
            max_nodes: 16_384,
            max_input_bytes: 1024 * 1024,
            max_allocation_bytes: 2 * 1024 * 1024,
            max_work: 2 * 1024 * 1024,
        }
    }
}

/// Cumulative consumption of a decode budget.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    /// Elements attempted, including the element that later proved malformed.
    pub nodes: usize,
    /// Source octets admitted across readers.
    pub input_bytes: usize,
    /// Child-array capacity requested across the complete decode operation.
    pub allocation_bytes: usize,
    /// Source traversal and possible child-array relocation work, in octets.
    pub work: usize,
}

/// A caller-owned budget that is never implicitly reset by nested parsing.
#[derive(Debug)]
pub struct DecodeBudget {
    limits: Limits,
    usage: Usage,
}

impl DecodeBudget {
    /// Validate limits before accepting any input.
    pub fn new(limits: Limits) -> Result<Self, ProtocolError> {
        validate_depth(limits.max_depth)?;
        Ok(Self {
            limits,
            usage: Usage::default(),
        })
    }

    /// Consumption includes work performed before a parsing error.
    pub const fn usage(&self) -> Usage {
        self.usage
    }

    pub(crate) fn charge_input_bytes(&mut self, count: usize) -> Result<(), ProtocolError> {
        charge(
            &mut self.usage.input_bytes,
            count,
            self.limits.max_input_bytes,
            "BER input bytes",
        )
    }

    fn node(&mut self, depth: usize) -> Result<(), ProtocolError> {
        if depth > self.limits.max_depth {
            return Err(ProtocolError::LimitExceeded {
                resource: "BER depth",
                limit: self.limits.max_depth,
            });
        }
        charge(&mut self.usage.nodes, 1, self.limits.max_nodes, "BER nodes")
    }

    fn work(&mut self, count: usize) -> Result<(), ProtocolError> {
        charge(
            &mut self.usage.work,
            count,
            self.limits.max_work,
            "BER work",
        )
    }
}

/// A fully framed and recursively validated BER element.
#[derive(Debug, PartialEq, Eq)]
pub struct Element<'a> {
    /// Complete identifier, including the construction bit.
    pub tag: Tag,
    /// Borrowed primitive bytes or owned, validated child descriptors.
    pub value: Value<'a>,
    /// Element offset relative to this reader's input slice.
    pub offset: usize,
    /// Total wire size, including identifier, length and any EOC.
    pub encoded_len: usize,
    /// Whether the original encoding used the indefinite length form.
    pub indefinite: bool,
}

/// Primitive octets or a validated sequence of child elements.
#[derive(Debug, PartialEq, Eq)]
pub enum Value<'a> {
    /// Contents octets borrowed from the original input.
    Primitive(&'a [u8]),
    /// Children in wire order, fully parsed under the same budget.
    Constructed(Vec<Element<'a>>),
}

impl<'a> Element<'a> {
    /// Interpret primitive contents; implicit tags are checked by the schema.
    pub fn primitive(&self) -> Result<&'a [u8], ProtocolError> {
        match self.value {
            Value::Primitive(value) => Ok(value),
            Value::Constructed(_) => {
                Err(ProtocolError::InvalidValue("expected primitive contents"))
            }
        }
    }

    /// Interpret a signed BER INTEGER without narrowing an Ed1 INT128 value.
    pub fn integer_i128(&self) -> Result<i128, ProtocolError> {
        let value = self.primitive()?;
        validate_integer(value)?;
        if value.len() > 16 {
            return Err(ProtocolError::InvalidValue("INTEGER exceeds i128"));
        }
        let mut bytes = if value[0] & 0x80 != 0 {
            [0xff; 16]
        } else {
            [0; 16]
        };
        bytes[16 - value.len()..].copy_from_slice(value);
        Ok(i128::from_be_bytes(bytes))
    }

    /// Interpret a non-negative BER INTEGER, including the ninth sign octet.
    pub fn unsigned_u64(&self) -> Result<u64, ProtocolError> {
        let value = self.primitive()?;
        validate_integer(value)?;
        if value[0] & 0x80 != 0 || value.len() > 9 || (value.len() == 9 && value[0] != 0) {
            return Err(ProtocolError::InvalidValue(
                "INTEGER exceeds u64 or is negative",
            ));
        }
        let significant = if value.len() == 9 { &value[1..] } else { value };
        let mut bytes = [0; 8];
        bytes[8 - significant.len()..].copy_from_slice(significant);
        Ok(u64::from_be_bytes(bytes))
    }

    /// Interpret a non-negative INTEGER through u128, including its seventeenth
    /// sign octet. Larger integers are rejected rather than narrowed.
    pub fn unsigned_u128(&self) -> Result<u128, ProtocolError> {
        let value = self.primitive()?;
        validate_integer(value)?;
        if value[0] & 0x80 != 0 || value.len() > 17 || (value.len() == 17 && value[0] != 0) {
            return Err(ProtocolError::InvalidValue(
                "INTEGER exceeds u128 or is negative",
            ));
        }
        let significant = if value.len() == 17 {
            &value[1..]
        } else {
            value
        };
        let mut bytes = [0; 16];
        bytes[16 - significant.len()..].copy_from_slice(significant);
        Ok(u128::from_be_bytes(bytes))
    }

    /// BER permits any nonzero boolean contents octet for TRUE.
    pub fn boolean(&self) -> Result<bool, ProtocolError> {
        match self.primitive()? {
            [value] => Ok(*value != 0),
            _ => Err(ProtocolError::InvalidValue("BOOLEAN needs one octet")),
        }
    }

    /// Decode a primitive bit string, retaining the exact number of useful bits.
    pub fn bit_string(&self) -> Result<BitString<'a>, ProtocolError> {
        let (unused_bits, bytes) =
            self.primitive()?
                .split_first()
                .ok_or(ProtocolError::InvalidValue(
                    "BIT STRING lacks unused-bit count",
                ))?;
        BitString::new(*unused_bits, bytes)
    }
}

/// A primitive BER bit string. Padding is ignored, as permitted by BER.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BitString<'a> {
    unused_bits: u8,
    bytes: &'a [u8],
}

impl<'a> BitString<'a> {
    /// Check the unused-bit count; unlike DER, BER need not zero padding bits.
    pub fn new(unused_bits: u8, bytes: &'a [u8]) -> Result<Self, ProtocolError> {
        if unused_bits > 7 || (bytes.is_empty() && unused_bits != 0) {
            return Err(ProtocolError::InvalidValue(
                "invalid BIT STRING unused-bit count",
            ));
        }
        Ok(Self { unused_bits, bytes })
    }

    /// Number of useful bits.
    pub fn len(&self) -> usize {
        self.bytes
            .len()
            .saturating_mul(8)
            .saturating_sub(usize::from(self.unused_bits))
    }

    /// Whether the bit string has no useful bits.
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Read a bit in ASN.1 order, with bit zero the first octet's most significant bit.
    pub fn bit(&self, index: usize) -> Option<bool> {
        if index >= self.len() {
            return None;
        }
        self.bytes
            .get(index / 8)
            .map(|byte| byte & (0x80 >> (index % 8)) != 0)
    }

    /// Raw data octets, excluding the unused-bit count.
    pub const fn bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// Padding bits in the last octet.
    pub const fn unused_bits(&self) -> u8 {
        self.unused_bits
    }
}

/// A sequential BER reader sharing its caller's cumulative budget.
pub struct Reader<'a, 'budget> {
    input: &'a [u8],
    position: usize,
    budget: &'budget mut DecodeBudget,
    poisoned: bool,
}

impl<'a, 'budget> Reader<'a, 'budget> {
    /// Charge the complete input before parsing or allocating children.
    pub fn new(input: &'a [u8], budget: &'budget mut DecodeBudget) -> Result<Self, ProtocolError> {
        budget.charge_input_bytes(input.len())?;
        Ok(Self {
            input,
            position: 0,
            budget,
            poisoned: false,
        })
    }

    /// Read one complete element. A malformed input poisons this reader.
    pub fn read(&mut self) -> Result<Option<Element<'a>>, ProtocolError> {
        if self.poisoned {
            return Err(ProtocolError::Poisoned);
        }
        if self.position == self.input.len() {
            return Ok(None);
        }
        let result = self.element(1, self.input.len()).map(Some);
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }

    /// Require that the expected schema consumed the complete input.
    pub fn finish(self) -> Result<(), ProtocolError> {
        if self.poisoned {
            Err(ProtocolError::Poisoned)
        } else if self.position != self.input.len() {
            Err(ProtocolError::TrailingData {
                offset: self.position,
            })
        } else {
            Ok(())
        }
    }

    fn byte(&mut self, end: usize) -> Result<u8, ProtocolError> {
        self.budget.work(1)?;
        if self.position >= end {
            return Err(ProtocolError::Truncated {
                offset: self.position,
            });
        }
        let value = self.input[self.position];
        self.position += 1;
        Ok(value)
    }

    fn tag(&mut self, end: usize) -> Result<Tag, ProtocolError> {
        let offset = self.position;
        let first = self.byte(end)?;
        let class = match first >> 6 {
            0 => Class::Universal,
            1 => Class::Application,
            2 => Class::Context,
            _ => Class::Private,
        };
        let mut number = u32::from(first & 31);
        if number == 31 {
            number = 0;
            let mut initial = true;
            loop {
                let part = self.byte(end)?;
                if (initial && part & 0x7f == 0) || number > u32::MAX >> 7 {
                    return Err(ProtocolError::InvalidTag { offset });
                }
                initial = false;
                number = (number << 7) | u32::from(part & 0x7f);
                if part & 0x80 == 0 {
                    break;
                }
            }
            if number < 31 {
                return Err(ProtocolError::InvalidTag { offset });
            }
        }
        if class == Class::Universal && number == 0 {
            return Err(ProtocolError::UnexpectedEndOfContents { offset });
        }
        Ok(Tag {
            class,
            constructed: first & 0x20 != 0,
            number,
        })
    }

    fn length(&mut self, end: usize) -> Result<Option<usize>, ProtocolError> {
        let offset = self.position;
        let first = self.byte(end)?;
        if first < 0x80 {
            return Ok(Some(usize::from(first)));
        }
        if first == 0x80 {
            return Ok(None);
        }
        if first == 0xff {
            return Err(ProtocolError::InvalidLength { offset });
        }
        let mut length = 0usize;
        for _ in 0..first & 0x7f {
            let next = self.byte(end)?;
            length = length
                .checked_mul(256)
                .and_then(|n| n.checked_add(usize::from(next)))
                .ok_or(ProtocolError::InvalidLength { offset })?;
        }
        Ok(Some(length))
    }

    fn element(&mut self, depth: usize, parent_end: usize) -> Result<Element<'a>, ProtocolError> {
        self.budget.node(depth)?;
        let offset = self.position;
        let tag = self.tag(parent_end)?;
        let length = self.length(parent_end)?;
        let indefinite = length.is_none();
        let end = match length {
            Some(length) => self
                .position
                .checked_add(length)
                .filter(|end| *end <= parent_end)
                .ok_or(ProtocolError::Truncated {
                    offset: self.position,
                })?,
            None if tag.constructed => parent_end,
            None => {
                return Err(ProtocolError::InvalidLength {
                    offset: self.position - 1,
                })
            }
        };
        let value = if tag.constructed {
            let mut children = Vec::new();
            loop {
                if indefinite && self.position < end && self.input[self.position] == 0 {
                    let eoc = self.position;
                    self.byte(end)?;
                    if self.byte(end)? != 0 {
                        return Err(ProtocolError::UnexpectedEndOfContents { offset: eoc });
                    }
                    break;
                }
                if self.position == end {
                    if indefinite {
                        return Err(ProtocolError::Truncated {
                            offset: self.position,
                        });
                    }
                    break;
                }
                self.reserve_child(&mut children)?;
                children.push(self.element(depth + 1, end)?);
            }
            Value::Constructed(children)
        } else {
            self.budget.work(end - self.position)?;
            let primitive = &self.input[self.position..end];
            self.position = end;
            Value::Primitive(primitive)
        };
        Ok(Element {
            tag,
            value,
            offset,
            encoded_len: self.position - offset,
            indefinite,
        })
    }

    fn reserve_child(&mut self, children: &mut Vec<Element<'a>>) -> Result<(), ProtocolError> {
        if children.len() < children.capacity() {
            return Ok(());
        }
        let unit = size_of::<Element<'a>>();
        let available = self
            .budget
            .limits
            .max_allocation_bytes
            .saturating_sub(self.budget.usage.allocation_bytes)
            / unit;
        if available == 0 {
            return Err(ProtocolError::LimitExceeded {
                resource: "BER allocation bytes",
                limit: self.budget.limits.max_allocation_bytes,
            });
        }
        let additional = children.capacity().max(4).min(available);
        self.budget.work(children.len().saturating_mul(unit))?;
        charge(
            &mut self.budget.usage.allocation_bytes,
            additional * unit,
            self.budget.limits.max_allocation_bytes,
            "BER allocation bytes",
        )?;
        children
            .try_reserve_exact(additional)
            .map_err(|_| ProtocolError::AllocationFailed)
    }
}

fn validate_integer(value: &[u8]) -> Result<(), ProtocolError> {
    if value.is_empty() {
        return Err(ProtocolError::InvalidValue("INTEGER is empty"));
    }
    if value.len() > 1
        && ((value[0] == 0 && value[1] & 0x80 == 0) || (value[0] == 0xff && value[1] & 0x80 != 0))
    {
        return Err(ProtocolError::InvalidValue(
            "INTEGER has redundant sign octets",
        ));
    }
    Ok(())
}

fn validate_depth(depth: usize) -> Result<(), ProtocolError> {
    if depth == 0 || depth > STACK_DEPTH_LIMIT {
        return Err(ProtocolError::InvalidConfiguration(
            "BER depth must be between 1 and 64",
        ));
    }
    Ok(())
}

fn charge(
    used: &mut usize,
    count: usize,
    limit: usize,
    resource: &'static str,
) -> Result<(), ProtocolError> {
    let next = used
        .checked_add(count)
        .filter(|next| *next <= limit)
        .ok_or(ProtocolError::LimitExceeded { resource, limit })?;
    *used = next;
    Ok(())
}

/// Output and work quotas for a writer.
#[derive(Clone, Copy, Debug)]
pub struct EncodeLimits {
    /// Maximum resulting PDU bytes and requested output-buffer capacity.
    pub max_output_bytes: usize,
    /// Total encoded elements.
    pub max_nodes: usize,
    /// Maximum element depth, with a hard implementation ceiling of 64.
    pub max_depth: usize,
    /// Bytes emitted or potentially moved during allocation and length patching.
    pub max_work: usize,
}

impl Default for EncodeLimits {
    fn default() -> Self {
        Self {
            max_output_bytes: 1024 * 1024,
            max_nodes: 16_384,
            max_depth: 32,
            max_work: 4 * 1024 * 1024,
        }
    }
}

/// Length form for a constructed value.
#[derive(Clone, Copy, Debug)]
pub enum LengthForm {
    /// Encode the content length before the children.
    Definite,
    /// Terminate the constructed contents with EOC.
    Indefinite,
}

/// A bounded BER writer. Errors poison it so incomplete output cannot escape.
pub struct Writer {
    output: Vec<u8>,
    limits: EncodeLimits,
    nodes: usize,
    work: usize,
    depth: usize,
    poisoned: bool,
}

impl Writer {
    /// Validate quotas before encoding.
    pub fn new(limits: EncodeLimits) -> Result<Self, ProtocolError> {
        validate_depth(limits.max_depth)?;
        Ok(Self {
            output: Vec::new(),
            limits,
            nodes: 0,
            work: 0,
            depth: 0,
            poisoned: false,
        })
    }

    /// Encode primitive contents with an implicit or universal tag.
    pub fn primitive(&mut self, tag: Tag, value: &[u8]) -> Result<(), ProtocolError> {
        self.active()?;
        let result = self.primitive_inner(tag, value);
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }

    fn primitive_inner(&mut self, tag: Tag, value: &[u8]) -> Result<(), ProtocolError> {
        if tag.constructed {
            return Err(ProtocolError::InvalidValue("primitive tag is constructed"));
        }
        self.node()?;
        self.tag(tag)?;
        let (length, used) = encode_length(value.len());
        self.append(&length[..used])?;
        self.append(value)
    }

    /// Encode a constructed value, enforcing quotas through all nested calls.
    pub fn constructed<F>(
        &mut self,
        tag: Tag,
        form: LengthForm,
        encode: F,
    ) -> Result<(), ProtocolError>
    where
        F: FnOnce(&mut Self) -> Result<(), ProtocolError>,
    {
        self.active()?;
        let start = self.output.len();
        let old_depth = self.depth;
        let result = self.constructed_inner(tag, form, encode);
        self.depth = old_depth;
        if result.is_err() {
            self.output.truncate(start);
            self.poisoned = true;
        }
        result
    }

    fn constructed_inner<F>(
        &mut self,
        tag: Tag,
        form: LengthForm,
        encode: F,
    ) -> Result<(), ProtocolError>
    where
        F: FnOnce(&mut Self) -> Result<(), ProtocolError>,
    {
        if !tag.constructed {
            return Err(ProtocolError::InvalidValue("constructed tag is primitive"));
        }
        self.node()?;
        self.tag(tag)?;
        let length_position = self.output.len();
        self.append(&[if matches!(form, LengthForm::Indefinite) {
            0x80
        } else {
            0
        }])?;
        self.depth += 1;
        encode(self)?;
        self.active()?;
        match form {
            LengthForm::Indefinite => self.append(&[0, 0]),
            LengthForm::Definite => {
                let content_len = self.output.len() - length_position - 1;
                let (length, used) = encode_length(content_len);
                if used > 1 {
                    charge(
                        &mut self.work,
                        content_len,
                        self.limits.max_work,
                        "BER encode work",
                    )?;
                    let old_len = self.output.len();
                    self.append(&length[1..used])?;
                    self.output
                        .copy_within(length_position + 1..old_len, length_position + used);
                }
                self.output[length_position..length_position + used]
                    .copy_from_slice(&length[..used]);
                Ok(())
            }
        }
    }

    /// Encode an already parsed element through this writer's cumulative limits.
    /// Nested application values cannot bypass depth, node, byte, or work quotas.
    pub fn element(&mut self, element: &Element<'_>) -> Result<(), ProtocolError> {
        match &element.value {
            Value::Primitive(bytes) => self.primitive(element.tag, bytes),
            Value::Constructed(children) => {
                self.constructed(element.tag, LengthForm::Definite, |writer| {
                    for child in children {
                        writer.element(child)?;
                    }
                    Ok(())
                })
            }
        }
    }

    /// Encode a signed INTEGER using its minimal two's-complement representation.
    pub fn integer_i128(&mut self, tag: Tag, value: i128) -> Result<(), ProtocolError> {
        let bytes = value.to_be_bytes();
        let mut start = 0;
        while start < bytes.len() - 1
            && ((bytes[start] == 0 && bytes[start + 1] & 0x80 == 0)
                || (bytes[start] == 0xff && bytes[start + 1] & 0x80 != 0))
        {
            start += 1;
        }
        self.primitive(tag, &bytes[start..])
    }

    /// Encode an unsigned INTEGER, retaining a leading zero when required.
    pub fn unsigned_u64(&mut self, tag: Tag, value: u64) -> Result<(), ProtocolError> {
        let mut bytes = [0; 9];
        bytes[1..].copy_from_slice(&value.to_be_bytes());
        let mut start = 0;
        while start < 8 && bytes[start] == 0 && bytes[start + 1] & 0x80 == 0 {
            start += 1;
        }
        self.primitive(tag, &bytes[start..])
    }

    /// Encode an unsigned 128-bit integer with a positive sign octet when needed.
    pub fn unsigned_u128(&mut self, tag: Tag, value: u128) -> Result<(), ProtocolError> {
        let mut bytes = [0u8; 17];
        bytes[1..].copy_from_slice(&value.to_be_bytes());
        let mut start = 0;
        while start < bytes.len() - 1 && bytes[start] == 0 && bytes[start + 1] & 0x80 == 0 {
            start += 1;
        }
        self.primitive(tag, &bytes[start..])
    }

    /// Encode a BOOLEAN using the conventional zero/0xff representation.
    pub fn boolean(&mut self, tag: Tag, value: bool) -> Result<(), ProtocolError> {
        self.primitive(tag, &[if value { 0xff } else { 0 }])
    }

    /// Encode a bit string, preserving its bit count and clearing padding bits.
    pub fn bit_string(&mut self, tag: Tag, value: BitString<'_>) -> Result<(), ProtocolError> {
        self.active()?;
        let result = (|| {
            if tag.constructed {
                return Err(ProtocolError::InvalidValue("primitive tag is constructed"));
            }
            self.node()?;
            self.tag(tag)?;
            let content_len = value
                .bytes
                .len()
                .checked_add(1)
                .ok_or(ProtocolError::InvalidValue("BIT STRING too long"))?;
            let (length, used) = encode_length(content_len);
            self.append(&length[..used])?;
            self.append(&[value.unused_bits])?;
            self.append(value.bytes)?;
            if value.unused_bits != 0 {
                if let Some(last) = self.output.last_mut() {
                    *last &= 0xff << value.unused_bits;
                }
            }
            Ok(())
        })();
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }

    /// Complete the output; a prior error never returns a partial PDU.
    pub fn finish(self) -> Result<Bytes, ProtocolError> {
        self.active()?;
        Ok(Bytes::from(self.output))
    }

    fn active(&self) -> Result<(), ProtocolError> {
        if self.poisoned {
            Err(ProtocolError::Poisoned)
        } else {
            Ok(())
        }
    }

    fn node(&mut self) -> Result<(), ProtocolError> {
        if self.depth >= self.limits.max_depth {
            return Err(ProtocolError::LimitExceeded {
                resource: "BER encode depth",
                limit: self.limits.max_depth,
            });
        }
        charge(
            &mut self.nodes,
            1,
            self.limits.max_nodes,
            "BER encode nodes",
        )
    }

    fn append(&mut self, bytes: &[u8]) -> Result<(), ProtocolError> {
        let mut size = self.output.len();
        charge(
            &mut size,
            bytes.len(),
            self.limits.max_output_bytes,
            "BER output bytes",
        )?;
        charge(
            &mut self.work,
            bytes.len(),
            self.limits.max_work,
            "BER encode work",
        )?;
        if size > self.output.capacity() {
            let capacity = self
                .output
                .capacity()
                .saturating_mul(2)
                .max(64)
                .max(size)
                .min(self.limits.max_output_bytes);
            charge(
                &mut self.work,
                self.output.len(),
                self.limits.max_work,
                "BER encode work",
            )?;
            self.output
                .try_reserve_exact(capacity - self.output.len())
                .map_err(|_| ProtocolError::AllocationFailed)?;
        }
        self.output.extend_from_slice(bytes);
        Ok(())
    }

    fn tag(&mut self, tag: Tag) -> Result<(), ProtocolError> {
        if tag.class == Class::Universal && tag.number == 0 {
            return Err(ProtocolError::InvalidValue(
                "universal tag zero is reserved for EOC",
            ));
        }
        let class = match tag.class {
            Class::Universal => 0,
            Class::Application => 0x40,
            Class::Context => 0x80,
            Class::Private => 0xc0,
        };
        let flags = class | if tag.constructed { 0x20 } else { 0 };
        if tag.number < 31 {
            return self.append(&[flags | tag.number as u8]);
        }
        let mut bytes = [0; 6];
        let mut at = bytes.len() - 1;
        let mut number = tag.number;
        bytes[at] = (number & 0x7f) as u8;
        number >>= 7;
        while number != 0 {
            at -= 1;
            bytes[at] = (number as u8 & 0x7f) | 0x80;
            number >>= 7;
        }
        at -= 1;
        bytes[at] = flags | 31;
        self.append(&bytes[at..])
    }
}

fn encode_length(length: usize) -> ([u8; 1 + size_of::<usize>()], usize) {
    let mut output = [0; 1 + size_of::<usize>()];
    if length < 128 {
        output[0] = length as u8;
        return (output, 1);
    }
    let bytes = length.to_be_bytes();
    let leading = (length.leading_zeros() / 8) as usize;
    let used = bytes.len() - leading;
    output[0] = 0x80 | used as u8;
    output[1..=used].copy_from_slice(&bytes[leading..]);
    (output, used + 1)
}
