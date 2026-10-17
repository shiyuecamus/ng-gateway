//! Bounded Logix Symbol/Template qualification, independent of gateway types.
//!
//! Wire layouts follow Rockwell 1756-PM020I, chapters 2 and 3. A structure
//! handle is a controller-local checksum and never establishes a STRING type.

use crate::scalar::{
    read::{shape::ReadShape, types::ReadTypes},
    ScalarType,
};
use crate::{
    error::{EtherNetIpError, Result},
    scalar::{self, ScalarAddress},
    EipClient,
};

pub(crate) mod catalog;
use catalog::{Catalog, MemberShape, ScopeBuilder, Template};

impl EipClient {
    /// Keep cumulative metadata work within the original operation capability.
    pub(crate) async fn metadata_exchange(&mut self, request: &[u8]) -> Result<Vec<u8>> {
        if self.controller.is_none() && request != crate::controller::IDENTITY_REQUEST {
            return Err(EtherNetIpError::ControllerContract {
                reason: "unqualified session may read only standard Identity",
            });
        }
        let packet = self.encode_owned_cip(request)?;
        let request_bytes = crate::cpf::UNCONNECTED_HEADER_BYTES
            .checked_add(packet.len())
            .ok_or_else(|| invalid("metadata request body overflow"))?;
        let options = self
            .request_options
            .as_mut()
            .ok_or_else(|| invalid("metadata lost original operation capability"))?;
        options.admit_metadata_work(1, request_bytes)?;
        options.metadata_exchanges = options
            .metadata_exchanges
            .checked_add(1)
            .filter(|count| *count <= options.metadata_limits.max_exchanges)
            .ok_or_else(|| invalid("metadata exchange limit"))?;
        options.metadata_bytes = options
            .metadata_bytes
            .checked_add(request_bytes)
            .filter(|bytes| *bytes <= options.metadata_limits.max_bytes)
            .ok_or_else(|| invalid("metadata cumulative byte limit"))?;
        let previous = options.max_response_bytes;
        options.max_response_bytes =
            previous.min(options.metadata_limits.max_bytes - options.metadata_bytes);
        if options.max_response_bytes < 4 {
            options.max_response_bytes = previous;
            return Err(invalid("metadata response has no remaining byte capacity"));
        }
        let response = self.send_rr_data_item(&packet).await;
        let options = self
            .request_options
            .as_mut()
            .ok_or_else(|| invalid("metadata lost original operation capability"))?;
        options.max_response_bytes = previous;
        let response = response?;
        options.metadata_bytes = options
            .metadata_bytes
            .checked_add(response.len())
            .filter(|bytes| *bytes <= options.metadata_limits.max_bytes)
            .ok_or_else(|| invalid("metadata cumulative byte limit"))?;
        options.check()?;
        self.validate_owned_cip(
            request,
            &response,
            matches!(request.first(), Some(0x55 | 0x4C)),
        )?;
        Ok(response)
    }

    /// Read all five documented change indicators on the original connection.
    pub(crate) async fn controller_revision(&mut self) -> Result<ControllerRevision> {
        if self.controller_profile()? != crate::controller::ControllerProfile::Logix5000 {
            return Err(EtherNetIpError::ControllerContract {
                reason: "controller contract does not admit Logix metadata",
            });
        }
        self.controller_guard()
            .await?
            .ok_or_else(|| invalid("Logix guard has no controller generation"))
    }

    /// Discard all cached layouts whenever their controller generation changes.
    pub(crate) fn require_revision(
        &mut self,
        expected: ControllerRevision,
        actual: ControllerRevision,
    ) -> Result<()> {
        if actual != expected {
            self.logix = Catalog::default();
            return Err(invalid(
                "controller changed; discard data and refresh Symbol/Template metadata",
            ));
        }
        Ok(())
    }

    /// Establish the one controller generation that owns this metadata transaction.
    pub(crate) async fn begin_metadata_revision(&mut self) -> Result<ControllerRevision> {
        let revision = self.controller_revision().await?;
        self.logix.observe(revision);
        Ok(revision)
    }

    /// Qualify one control target before its immutable command packet is granted.
    pub(crate) async fn qualify_string(
        &mut self,
        address: &ScalarAddress,
    ) -> Result<(StringTemplate, ControllerRevision)> {
        let revision = self.begin_metadata_revision().await?;
        if let Some(layout) = self.logix.string(address.read_path()) {
            self.request_options
                .as_ref()
                .ok_or_else(|| invalid("lost original metadata capability"))?
                .check()?;
            return Ok((layout, revision));
        }
        let layout = match self.resolve_read_layout(address).await? {
            ReadShape::Logix(template) => template,
            _ => {
                return Err(invalid(
                    "requested control target is not a structured STRING",
                ))
            }
        };
        let actual = self.controller_revision().await?;
        self.require_revision(revision, actual)?;
        Ok((layout, revision))
    }

    /// Resolve under the caller's active generation; that owner guards publication.
    /// A batch shares the same scope/template indexes and one revision boundary.
    pub(crate) async fn resolve_read_layout(
        &mut self,
        address: &ScalarAddress,
    ) -> Result<ReadShape> {
        let options = self
            .request_options
            .as_ref()
            .ok_or_else(|| invalid("lost original metadata capability"))?;
        options.check()?;
        let limits = options.metadata_limits;
        if self.logix.revision.is_none() {
            return Err(invalid("metadata resolution has no controller generation"));
        }
        if let Some(layout) = self.logix.string(address.read_path()) {
            return Ok(ReadShape::Logix(layout));
        }
        let mut path = address.read_path();
        let first = selector(&mut path)?;
        let (scope, root) = if first.name.starts_with(b"Program:") {
            if first.axes != 0 {
                return Err(invalid("indexed program scope"));
            }
            let used = address.read_path().len() - path.len();
            (&address.read_path()[..used], selector(&mut path)?)
        } else {
            (&[][..], first)
        };
        let mut kind = self.symbol_type(scope, root.name).await?;
        require_indices(kind, root)?;
        let mut visited = [0u16; 128];
        let mut depth = 0;
        let mut parent: Option<(usize, MemberShape, Option<u32>)> = None;
        loop {
            if kind & 0x1000 == 0 && kind & 0x8000 == 0 && path.is_empty() {
                let native = ScalarType::try_from(kind & 0xFF)?;
                if let Some((parent_bytes, member, index)) = parent {
                    if member.end_of_element(
                        *ReadTypes::from(native).fixed_byte_bounds()?.end(),
                        index,
                    )? > parent_bytes
                    {
                        return Err(invalid(
                            "selected atomic member exceeds actual parent structure",
                        ));
                    }
                }
                self.logix
                    .insert_wire_type(address.read_path(), native, limits)?;
                return Ok(ReadShape::Learned(native));
            }
            if kind & 0x8000 == 0 || kind & 0x1000 != 0 {
                return Err(invalid(
                    "selected Symbol/Template member is not an accessible structure",
                ));
            }
            let instance = kind & 0xFFF;
            if depth == visited.len() || visited[..depth].contains(&instance) {
                return Err(invalid("cyclic or excessively deep Template path"));
            }
            visited[depth] = instance;
            depth += 1;
            if self.logix.template(instance).is_none() {
                self.load_template(instance).await?;
            }
            let template = self
                .logix
                .template(instance)
                .ok_or_else(|| invalid("loaded Template absent from catalogue"))?;
            if let Some((parent_bytes, member, index)) = parent {
                if member.end_of_element(template.attributes.structure_bytes, index)? > parent_bytes
                {
                    return Err(invalid("selected member exceeds actual parent structure"));
                }
            }
            if path.is_empty() {
                let layout = template.string()?;
                self.request_options
                    .as_ref()
                    .ok_or_else(|| invalid("metadata lost original capability"))?
                    .check()?;
                self.logix
                    .insert_string(address.read_path(), layout, limits)?;
                return Ok(ReadShape::Logix(layout));
            }
            let selected = selector(&mut path)?;
            let member = template
                .member(selected.name)
                .ok_or_else(|| invalid("member absent from selected Template"))?;
            require_indices(member.kind, selected)?;
            if selected.axes == 1 && selected.indices[0] >= u32::from(member.info) {
                return Err(invalid("member index exceeds actual Template array size"));
            }
            parent = Some((
                template.attributes.structure_bytes,
                member,
                (selected.axes == 1).then_some(selected.indices[0]),
            ));
            kind = member.kind;
        }
    }

    /// Fetch each complete controller/program Symbol scope once per generation.
    async fn symbol_type(&mut self, scope: &[u8], wanted: &[u8]) -> Result<u16> {
        if let Some(model) = self.logix.scope(scope) {
            return model
                .symbol(wanted)
                .ok_or_else(|| invalid("requested root Symbol is absent"));
        }
        let limits = self
            .request_options
            .as_ref()
            .ok_or_else(|| invalid("lost metadata limits"))?
            .metadata_limits;
        let budget = self.logix.scope_budget(limits)?;
        let mut model = ScopeBuilder::new(scope, budget)?;
        let mut start = 0u32;
        loop {
            let mut request = Vec::with_capacity(scope.len() + 16);
            request.extend_from_slice(&[0x55, 0]);
            request.extend_from_slice(scope);
            request.extend_from_slice(&[0x20, 0x6B]);
            if let Ok(instance) = u16::try_from(start) {
                request.extend_from_slice(&[0x25, 0]);
                request.extend_from_slice(&instance.to_le_bytes());
            } else {
                request.extend_from_slice(&[0x26, 0]);
                request.extend_from_slice(&start.to_le_bytes());
            }
            request[1] = ((request.len() - 2) / 2)
                .try_into()
                .map_err(|_| invalid("scoped Symbol path capacity"))?;
            request.extend_from_slice(&[2, 0, 1, 0, 2, 0]);
            let response = self.metadata_exchange(&request).await?;
            let (status, data) = scalar::status(self.extract_cip_from_response(&response)?, 0xD5)?;
            if !matches!(status.general_status, 0 | 6) {
                return Err(EtherNetIpError::ServiceRejected {
                    service: status.service,
                    general_status: status.general_status,
                    additional_status: status.additional_status,
                });
            }
            let options = self
                .request_options
                .as_ref()
                .ok_or_else(|| invalid("Symbol parsing lost operation limits"))?;
            let remaining = options
                .metadata_limits
                .max_entries
                .checked_sub(options.metadata_entries)
                .ok_or_else(|| invalid("metadata work already exceeds capacity"))?;
            let (updated, count, next) =
                model.append(data, start, status.general_status == 6, remaining, budget)?;
            model = updated;
            let options = self
                .request_options
                .as_mut()
                .ok_or_else(|| invalid("Symbol parsing lost operation limits"))?;
            options.metadata_entries = options
                .metadata_entries
                .checked_add(count)
                .ok_or_else(|| invalid("metadata entry work overflow"))?;
            options.check()?;
            if status.general_status == 0 {
                let model = model.finish()?;
                options.check()?;
                let kind = model
                    .symbol(wanted)
                    .ok_or_else(|| invalid("requested root Symbol is absent"))?;
                self.logix.insert_scope(model, limits)?;
                return Ok(kind);
            }
            start = next.ok_or_else(|| invalid("partial Symbol page lost its next cursor"))?;
        }
    }

    /// Assemble only an admitted definition, preserving exact offset progress.
    async fn load_template(&mut self, instance: u16) -> Result<()> {
        let response = self
            .metadata_exchange(&template_attributes_request(instance)?)
            .await?;
        let options = self
            .request_options
            .as_mut()
            .ok_or_else(|| invalid("Template parsing lost operation limits"))?;
        let limits = options.metadata_limits;
        let attributes =
            TemplateAttributes::parse(self.extract_cip_from_response(&response)?, limits)?;
        let options = self
            .request_options
            .as_mut()
            .ok_or_else(|| invalid("Template parsing lost operation limits"))?;
        options.metadata_entries = options
            .metadata_entries
            .checked_add(attributes.members)
            .filter(|entries| *entries <= limits.max_entries)
            .ok_or_else(|| invalid("metadata entry work limit"))?;
        let budget = self.logix.template_budget(limits)?;
        Template::admit(attributes, attributes.definition_bytes, budget)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(attributes.definition_bytes)
            .map_err(|_| invalid("cannot reserve admitted Template definition"))?;
        Template::admit(attributes, bytes.capacity(), budget)?;
        while bytes.len() < attributes.definition_bytes {
            let count =
                (attributes.definition_bytes - bytes.len()).min(usize::from(u16::MAX)) as u16;
            let request = template_read_request(instance, bytes.len() as u32, count)?;
            let response = self.metadata_exchange(&request).await?;
            let (status, fragment) =
                scalar::status(self.extract_cip_from_response(&response)?, 0xCC)?;
            if !matches!(status.general_status, 0 | 6) {
                return Err(EtherNetIpError::ServiceRejected {
                    service: status.service,
                    general_status: status.general_status,
                    additional_status: status.additional_status,
                });
            }
            if fragment.is_empty() || fragment.len() > usize::from(count) {
                return Err(invalid("empty or oversized Template fragment"));
            }
            bytes.extend_from_slice(fragment);
            if status.general_status == 6 && bytes.len() == attributes.definition_bytes {
                return Err(invalid("partial Template status after complete definition"));
            }
        }
        let template = Template::new(instance, attributes, bytes, budget)?;
        self.request_options
            .as_ref()
            .ok_or_else(|| invalid("Template lost original capability"))?
            .check()?;
        self.logix.insert_template(template, limits)
    }
}

/// A borrowed symbolic segment with its explicit element selectors.
#[derive(Clone, Copy)]
struct Selector<'a> {
    name: &'a [u8],
    indices: [u32; 3],
    axes: usize,
}

/// Read compiled EPATH segments, avoiding configuration-string reparsing.
fn selector<'a>(path: &mut &'a [u8]) -> Result<Selector<'a>> {
    if take(path, 1)? != [0x91] {
        return Err(invalid("expected symbolic segment"));
    }
    let length = usize::from(take(path, 1)?[0]);
    let name = take(path, length)?;
    if length == 0 {
        return Err(invalid("empty symbolic segment"));
    }
    if length % 2 != 0 && take(path, 1)? != [0] {
        return Err(invalid("nonzero symbol alignment"));
    }
    let mut result = Selector {
        name,
        indices: [0; 3],
        axes: 0,
    };
    while let Some(&segment @ (0x28..=0x2A)) = path.first() {
        if result.axes == 3 {
            return Err(invalid("too many element axes"));
        }
        take(path, 1)?;
        let index = match segment {
            0x28 => u32::from(take(path, 1)?[0]),
            _ => {
                if take(path, 1)? != [0] {
                    return Err(invalid("nonzero logical-segment padding"));
                }
                if segment == 0x29 {
                    u32::from(word(path)?)
                } else {
                    dword(path)?
                }
            }
        };
        result.indices[result.axes] = index;
        result.axes += 1;
    }
    Ok(result)
}

/// An entire array is not a scalar STRING even when its first element looks valid.
fn require_indices(kind: u16, selector: Selector<'_>) -> Result<()> {
    if usize::from((kind >> 13) & 3) != selector.axes {
        return Err(invalid(
            "array rank differs from explicit scalar element selection",
        ));
    }
    Ok(())
}

/// Explicit count, storage and exchange limits for one metadata qualification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetadataLimits {
    /// Maximum cumulative complete request/response body octets per qualification.
    /// Retained catalog bytes use this limit independently per connection.
    pub max_bytes: usize,
    /// Maximum examined metadata records per operation and retained catalog entries.
    pub max_entries: usize,
    /// Maximum datatype-probe and Symbol/Template/change-indicator exchanges.
    pub max_exchanges: usize,
}

impl Default for MetadataLimits {
    fn default() -> Self {
        Self {
            max_bytes: 1024 * 1024,
            max_entries: 16_384,
            max_exchanges: 256,
        }
    }
}

impl MetadataLimits {
    /// Reject impossible limits before any metadata I/O or retained allocation.
    pub fn validate(self) -> Result<Self> {
        if self.max_bytes == 0 || self.max_entries == 0 || self.max_exchanges == 0 {
            return Err(invalid("zero metadata capacity"));
        }
        Ok(self)
    }
}

/// Exact controller change indicators, scoped to one original CIP connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ControllerRevision([u32; 5]);

impl TryFrom<&[u8]> for ControllerRevision {
    type Error = EtherNetIpError;

    fn try_from(reply: &[u8]) -> Result<Self> {
        let mut data = scalar::data(reply, 0x83)?;
        if word(&mut data)? != 5 {
            return Err(invalid("controller attribute count differs from request"));
        }
        let mut values = [0; 5];
        for (index, attribute) in [1, 2, 3, 4, 10].into_iter().enumerate() {
            attribute_header(&mut data, attribute)?;
            values[index] = if index < 2 {
                u32::from(word(&mut data)?)
            } else {
                dword(&mut data)?
            };
        }
        if !data.is_empty() {
            return Err(invalid("unclaimed controller attributes"));
        }
        Ok(Self(values))
    }
}

/// One documented Get_Attribute_List request, never grouped with a write.
pub(crate) const CONTROLLER_REVISION_REQUEST: [u8; 20] = [
    3, 3, 0x20, 0xAC, 0x25, 0, 1, 0, 5, 0, 1, 0, 2, 0, 3, 0, 4, 0, 10, 0,
];

/// Validated attributes of a particular controller-local Template instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TemplateAttributes {
    /// Definition octets, excluding undocumented transfer padding.
    pub definition_bytes: usize,
    /// Complete structure data octets, including data alignment padding.
    pub structure_bytes: usize,
    /// Number of member information records and corresponding names.
    pub members: usize,
    /// Read/Write Tag structure handle from attribute 1.
    pub handle: u16,
}

impl TemplateAttributes {
    /// Decode all four individually successful attributes before allocating data.
    pub fn parse(reply: &[u8], limits: MetadataLimits) -> Result<Self> {
        let mut data = scalar::data(reply, 0x83)?;
        if word(&mut data)? != 4 {
            return Err(invalid("template attribute count differs from request"));
        }
        attribute_header(&mut data, 4)?;
        let words = usize::try_from(dword(&mut data)?)
            .map_err(|_| invalid("template definition size overflow"))?;
        attribute_header(&mut data, 5)?;
        let structure_bytes = usize::try_from(dword(&mut data)?)
            .map_err(|_| invalid("template structure size overflow"))?;
        attribute_header(&mut data, 2)?;
        let members = usize::from(word(&mut data)?);
        attribute_header(&mut data, 1)?;
        let handle = word(&mut data)?;
        let definition_bytes = words
            .checked_mul(4)
            .and_then(|bytes| bytes.checked_sub(23))
            .ok_or_else(|| invalid("template definition size is invalid"))?;
        let minimum = members
            .checked_mul(9)
            .and_then(|bytes| bytes.checked_add(2))
            .ok_or_else(|| invalid("template member count overflow"))?;
        if !data.is_empty()
            || members == 0
            || members > limits.max_entries
            || structure_bytes == 0
            || structure_bytes > limits.max_bytes
            || definition_bytes < minimum
            || definition_bytes > limits.max_bytes
        {
            return Err(invalid("invalid or over-budget template attributes"));
        }
        Ok(Self {
            definition_bytes,
            structure_bytes,
            members,
            handle,
        })
    }
}

/// Encode the documented Template attributes 4, 5, 2 and 1 in that order.
pub(crate) fn template_attributes_request(instance: u16) -> Result<[u8; 18]> {
    if instance == 0 || instance > 0xFFF {
        return Err(invalid("invalid template instance"));
    }
    let [low, high] = instance.to_le_bytes();
    Ok([
        3, 3, 0x20, 0x6C, 0x25, 0, low, high, 4, 0, 4, 0, 5, 0, 2, 0, 1, 0,
    ])
}

/// Encode an explicitly bounded fragment of a previously admitted definition.
pub(crate) fn template_read_request(instance: u16, offset: u32, count: u16) -> Result<[u8; 14]> {
    template_attributes_request(instance)?;
    if count == 0 {
        return Err(invalid("empty template fragment"));
    }
    let [low, high] = instance.to_le_bytes();
    let mut request = [0x4C, 3, 0x20, 0x6C, 0x25, 0, low, high, 0, 0, 0, 0, 0, 0];
    request[8..12].copy_from_slice(&offset.to_le_bytes());
    request[12..].copy_from_slice(&count.to_le_bytes());
    Ok(request)
}

/// Borrowed member metadata; no expanded structure tree or value is retained.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Member<'a> {
    /// Original member octets, without lossy Unicode conversion.
    pub name: &'a [u8],
    /// Scalar zero, array extent, or BOOL bit position according to kind.
    pub info: u16,
    /// Exact Symbol type bits, including structure and array rank.
    pub kind: u16,
    /// Byte offset within the complete parent structure.
    pub offset: u32,
}

/// A complete definition whose member records and name list agree exactly.
pub(crate) struct Definition<'a> {
    pub attributes: TemplateAttributes,
    records: &'a [u8],
    names: &'a [u8],
    /// Byte offset of the first member name in the original definition arena.
    names_start: usize,
}

impl<'a> Definition<'a> {
    /// Validate logical definition length separately from at most three pad octets.
    pub fn parse(attributes: TemplateAttributes, bytes: &'a [u8]) -> Result<Self> {
        let logical = attributes.definition_bytes;
        if bytes.len() < logical
            || bytes.len() - logical > 3
            || bytes[logical..].iter().any(|byte| *byte != 0)
        {
            return Err(invalid(
                "template transfer size differs from admitted definition",
            ));
        }
        let bytes = &bytes[..logical];
        let records_len = attributes.members * 8;
        let records = bytes
            .get(..records_len)
            .ok_or_else(|| invalid("truncated template member records"))?;
        let mut names = &bytes[records_len..];
        let template_name = name(&mut names)?;
        if template_name.is_empty() {
            return Err(invalid("empty template name"));
        }
        let member_names = names;
        let names_start = bytes.len() - names.len();
        for _ in 0..attributes.members {
            name(&mut names)?;
        }
        if names.iter().any(|byte| *byte != 0) {
            return Err(invalid("unclaimed template member names"));
        }
        Ok(Self {
            attributes,
            records,
            names: member_names,
            names_start,
        })
    }

    /// Walk each fixed record and matching name once without owned expansion.
    pub fn members(&self) -> impl Iterator<Item = Member<'a>> + '_ {
        let mut names = self.names;
        self.records.chunks_exact(8).map(move |record| {
            // parse() proved one terminator per record; split avoids a panic path.
            let (member_name, remaining) = names.split_at(
                names
                    .iter()
                    .position(|byte| *byte == 0)
                    .unwrap_or(names.len()),
            );
            names = remaining.get(1..).unwrap_or_default();
            Member {
                name: member_name,
                info: u16::from_le_bytes([record[0], record[1]]),
                kind: u16::from_le_bytes([record[2], record[3]]),
                offset: u32::from_le_bytes([record[4], record[5], record[6], record[7]]),
            }
        })
    }
}

/// A STRING shape proved by its actual LEN and DATA members, never by a CRC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StringTemplate {
    pub handle: u16,
    pub capacity: usize,
    pub structure_bytes: usize,
}

impl TryFrom<(TemplateAttributes, MemberShape, MemberShape)> for StringTemplate {
    type Error = EtherNetIpError;
    fn try_from(
        (attributes, length, data): (TemplateAttributes, MemberShape, MemberShape),
    ) -> Result<Self> {
        if attributes.members != 2
            || length
                != (MemberShape {
                    info: 0,
                    kind: 0xC4,
                    offset: 0,
                })
            || data.kind != 0x20C2
            || data.offset != 4
            || data.info == 0
        {
            return Err(invalid(
                "STRING LEN/DATA types, offsets or uniqueness differ",
            ));
        }
        let capacity = usize::from(data.info);
        if ((4 + capacity + 3) & !3) != attributes.structure_bytes {
            return Err(invalid("STRING storage size differs from member layout"));
        }
        Ok(Self {
            handle: attributes.handle,
            capacity,
            structure_bytes: attributes.structure_bytes,
        })
    }
}

impl TryFrom<&Definition<'_>> for StringTemplate {
    type Error = EtherNetIpError;
    fn try_from(definition: &Definition<'_>) -> Result<Self> {
        let mut length = None;
        let mut data = None;
        for member in definition.members() {
            if member.name.eq_ignore_ascii_case(b"LEN") && length.is_none() {
                length = Some(member.into());
            } else if member.name.eq_ignore_ascii_case(b"DATA") && data.is_none() {
                data = Some(member.into());
            } else {
                return Err(invalid("STRING requires unique LEN and DATA members"));
            }
        }
        Self::try_from((
            definition.attributes,
            length.ok_or_else(|| invalid("missing STRING LEN member"))?,
            data.ok_or_else(|| invalid("missing STRING DATA member"))?,
        ))
    }
}

impl StringTemplate {
    /// Validate the exact structure descriptor and signed LEN before borrowing text.
    pub fn text(self, data: &[u8]) -> Result<&[u8]> {
        if data.len() != self.structure_bytes + 4
            || data[..2] != [0xA0, 2]
            || data[2..4] != self.handle.to_le_bytes()
        {
            return Err(invalid("STRING reply differs from qualified template"));
        }
        let length = i32::from_le_bytes([data[4], data[5], data[6], data[7]]);
        let length = usize::try_from(length)
            .ok()
            .filter(|length| *length <= self.capacity)
            .ok_or_else(|| invalid("STRING LEN exceeds declared DATA capacity"))?;
        Ok(&data[8..8 + length])
    }
}

/// Consume one attribute identity and its own success status before its value.
fn attribute_header(data: &mut &[u8], expected: u16) -> Result<()> {
    if word(data)? != expected || word(data)? != 0 {
        return Err(invalid(
            "attribute identity/order/status differs from request",
        ));
    }
    Ok(())
}

/// Consume one little-endian UINT with a checked input boundary.
fn word(data: &mut &[u8]) -> Result<u16> {
    let bytes = take(data, 2)?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

/// Consume one little-endian UDINT with a checked input boundary.
fn dword(data: &mut &[u8]) -> Result<u32> {
    let bytes = take(data, 4)?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// Consume a bounded borrowed field without allocating.
fn take<'a>(data: &mut &'a [u8], count: usize) -> Result<&'a [u8]> {
    let field = data
        .get(..count)
        .ok_or_else(|| invalid("truncated metadata field"))?;
    *data = &data[count..];
    Ok(field)
}

/// Consume a terminated octet name without lossy text replacement.
fn name<'a>(data: &mut &'a [u8]) -> Result<&'a [u8]> {
    let length = data
        .iter()
        .position(|byte| *byte == 0)
        .ok_or_else(|| invalid("unterminated metadata name"))?;
    let value = take(data, length)?;
    take(data, 1)?;
    Ok(value)
}

/// Keep native protocol errors at the native ownership boundary.
fn invalid(reason: &str) -> EtherNetIpError {
    EtherNetIpError::Protocol(format!("Logix metadata: {reason}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct PublishedVector {
        instance: u16,
        get_attributes_request: String,
        get_attributes_reply: String,
        read_template_request: String,
        definition: String,
    }

    fn hex(text: &str) -> Result<Vec<u8>> {
        if text.len() % 2 != 0 {
            return Err(invalid("odd fixture hex"));
        }
        text.as_bytes()
            .chunks_exact(2)
            .map(|bytes| {
                let text = std::str::from_utf8(bytes).map_err(|_| invalid("fixture encoding"))?;
                u8::from_str_radix(text, 16).map_err(|_| invalid("fixture hex"))
            })
            .collect()
    }

    fn string_definition(handle: u16, capacity: u16) -> (TemplateAttributes, Vec<u8>) {
        let mut bytes = Vec::new();
        for (info, kind, offset) in [(0u16, 0xC4u16, 0u32), (capacity, 0x20C2, 4)] {
            bytes.extend_from_slice(&info.to_le_bytes());
            bytes.extend_from_slice(&kind.to_le_bytes());
            bytes.extend_from_slice(&offset.to_le_bytes());
        }
        bytes.extend_from_slice(b"STRING;ABCD\0LEN\0DATA\0");
        (
            TemplateAttributes {
                definition_bytes: bytes.len(),
                structure_bytes: (4 + usize::from(capacity) + 3) & !3,
                members: 2,
                handle,
            },
            bytes,
        )
    }

    #[test]
    fn published_struct_b_attributes_definition_and_requests_match_independent_parser() -> Result<()>
    {
        let vector: PublishedVector =
            serde_json::from_str(include_str!("../tests/fixtures/rockwell-template.json"))
                .map_err(|error| invalid(&error.to_string()))?;
        let raw = hex(&vector.get_attributes_reply)?;
        let attributes = TemplateAttributes::parse(&raw, MetadataLimits::default())?;
        assert_eq!(
            attributes,
            TemplateAttributes {
                definition_bytes: 97,
                structure_bytes: 32,
                members: 4,
                handle: 0x9ECD
            }
        );
        assert_eq!(
            template_attributes_request(vector.instance)?.as_slice(),
            hex(&vector.get_attributes_request)?
        );
        assert_eq!(
            template_read_request(vector.instance, 0, 97)?.as_slice(),
            hex(&vector.read_template_request)?
        );
        let bytes = hex(&vector.definition)?;
        let definition = Definition::parse(attributes, &bytes)?;
        let members: Vec<_> = definition.members().collect();
        assert_eq!(members[1].name, b"pilot_on");
        assert_eq!(
            (members[2].kind, members[2].info, members[2].offset),
            (0x20C3, 12, 4)
        );
        assert_eq!((members[3].kind, members[3].offset), (0xCA, 28));
        assert!(StringTemplate::try_from(&definition).is_err());
        for length in 0..raw.len() {
            assert!(
                TemplateAttributes::parse(&raw[..length], MetadataLimits::default()).is_err(),
                "length={length}"
            );
        }
        let mut wrong = raw.clone();
        wrong[4] = 2;
        assert!(TemplateAttributes::parse(&wrong, MetadataLimits::default()).is_err());
        let mut wrong = raw.clone();
        wrong[8] = 0x14;
        assert!(TemplateAttributes::parse(&wrong, MetadataLimits::default()).is_err());
        let mut wrong = raw.clone();
        wrong.push(0);
        assert!(TemplateAttributes::parse(&wrong, MetadataLimits::default()).is_err());
        assert!(TemplateAttributes::parse(
            &raw,
            MetadataLimits {
                max_entries: 3,
                ..MetadataLimits::default()
            }
        )
        .is_err());
        assert!(TemplateAttributes::parse(
            &raw,
            MetadataLimits {
                max_bytes: 96,
                ..MetadataLimits::default()
            }
        )
        .is_err());
        Ok(())
    }

    #[test]
    fn actual_string_members_define_capacity_independently_of_checksum_or_padding() -> Result<()> {
        for (handle, capacity) in [(0x0FCE, 82), (0x1234, 10)] {
            let (attributes, bytes) = string_definition(handle, capacity);
            let definition = Definition::parse(attributes, &bytes)?;
            let template = StringTemplate::try_from(&definition)?;
            assert_eq!(template.capacity, usize::from(capacity));
            let mut value = vec![0xA0, 2];
            value.extend_from_slice(&handle.to_le_bytes());
            value.extend_from_slice(&3i32.to_le_bytes());
            value.extend_from_slice(b"abc");
            value.resize(attributes.structure_bytes + 4, 0);
            assert_eq!(template.text(&value)?, b"abc");
            assert_eq!(
                scalar::decode(
                    &value,
                    scalar::text::ScalarProfile::default(),
                    Some(template)
                )?,
                crate::PlcValue::String("abc".into())
            );
            assert!(scalar::decode(&value, scalar::text::ScalarProfile::default(), None).is_err());
            value[4..8].copy_from_slice(&(i32::from(capacity) + 1).to_le_bytes());
            assert!(template.text(&value).is_err());
            value[4..8].copy_from_slice(&(-1i32).to_le_bytes());
            assert!(template.text(&value).is_err());
            value[4..8].copy_from_slice(&0i32.to_le_bytes());
            value[2] ^= 1;
            assert!(template.text(&value).is_err());
            for (index, replacement) in [(2, 0xC3), (8, 0), (10, 0xC3), (12, 8)] {
                let mut different = bytes.clone();
                different[index] = replacement;
                assert!(
                    StringTemplate::try_from(&Definition::parse(attributes, &different)?).is_err(),
                    "changed layout byte {index}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn controller_generation_requires_every_successful_attribute_and_exact_count() -> Result<()> {
        let mut raw = vec![0x83, 0, 0, 0, 5, 0];
        for (index, attribute) in [1u16, 2, 3, 4, 10].into_iter().enumerate() {
            raw.extend_from_slice(&attribute.to_le_bytes());
            raw.extend_from_slice(&[0, 0]);
            if index < 2 {
                raw.extend_from_slice(&1u16.to_le_bytes());
            } else {
                raw.extend_from_slice(&1u32.to_le_bytes());
            }
        }
        let original = ControllerRevision::try_from(raw.as_slice())?;
        for length in 0..raw.len() {
            assert!(ControllerRevision::try_from(&raw[..length]).is_err());
        }
        let mut changed = raw.clone();
        changed[40] = 2;
        assert_ne!(original, ControllerRevision::try_from(changed.as_slice())?);
        for (index, value) in [(4, 2), (6, 2), (8, 1), (0, 0xCC)] {
            let mut wrong = raw.clone();
            wrong[index] = value;
            assert!(ControllerRevision::try_from(wrong.as_slice()).is_err());
        }
        Ok(())
    }

    #[test]
    fn definition_names_and_transfer_padding_are_separate_from_data_padding() -> Result<()> {
        let (attributes, raw) = string_definition(0x0FCE, 82);
        for length in 0..raw.len() {
            assert!(Definition::parse(attributes, &raw[..length]).is_err());
        }
        let mut padded = raw.clone();
        padded.extend_from_slice(&[0, 0, 0]);
        Definition::parse(attributes, &padded)?;
        padded.push(0);
        assert!(Definition::parse(attributes, &padded).is_err());
        padded.pop();
        padded[raw.len()] = 1;
        assert!(Definition::parse(attributes, &padded).is_err());
        let mut extra_name = raw;
        *extra_name
            .last_mut()
            .ok_or_else(|| invalid("fixture name"))? = b'X';
        assert!(Definition::parse(attributes, &extra_name).is_err());
        Ok(())
    }

    #[test]
    fn cached_layouts_are_exact_path_matches_with_explicit_storage_and_entry_limits() -> Result<()>
    {
        let (attributes, bytes) = string_definition(0x1234, 10);
        let layout = StringTemplate::try_from(&Definition::parse(attributes, &bytes)?)?;
        let first: ScalarAddress = "First".parse()?;
        let other: ScalarAddress = "Other".parse()?;
        let mut catalog = Catalog::default();
        catalog.observe(ControllerRevision([1; 5]));
        let limits = MetadataLimits {
            max_entries: 1,
            ..MetadataLimits::default()
        };
        catalog.insert_string(first.read_path(), layout, limits)?;
        assert_eq!(catalog.string(first.read_path()), Some(layout));
        assert_eq!(catalog.string(other.read_path()), None);
        assert!(catalog
            .insert_string(other.read_path(), layout, limits)
            .is_err());
        let mut small = Catalog::default();
        small.observe(ControllerRevision([1; 5]));
        assert!(small
            .insert_string(
                first.read_path(),
                layout,
                MetadataLimits {
                    max_bytes: 1,
                    ..limits
                }
            )
            .is_err());
        Ok(())
    }
}

#[cfg(test)]
mod network_tests;
