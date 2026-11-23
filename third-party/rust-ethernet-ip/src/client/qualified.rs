//! Complete scoped schema models and validated path layouts; no values or operation owners.
use super::{
    EipClient, TemplateAttributes,
    controller::SymbolicModel,
    schema::{CacheFamily, Footprint},
};
use crate::error::{EtherNetIpError, Result};
use std::{collections::HashMap, mem::size_of, ops::Range};

/// Exact selected storage facts; no metadata owner escapes synchronous projection.
#[derive(Clone, Copy)]
pub(super) enum ReadLayout {
    Scalar(u16),
    Structured(TemplateAttributes, usize),
}

#[derive(Clone, Copy)]
pub(super) struct TextLayout {
    pub(super) generation: u64,
    pub(super) attributes: TemplateAttributes,
    pub(super) capacity: usize,
}
impl TextLayout {
    pub(super) fn payload_bytes(self) -> Result<usize> {
        (self.attributes.structure_size_bytes as usize)
            .checked_add(4)
            .ok_or_else(|| EtherNetIpError::Protocol("Qualified text payload overflow".into()))
    }
    fn footprint(path: &[u8]) -> Result<Footprint> {
        size_of::<(Vec<u8>, Self)>()
            .checked_add(path.len())
            .map(|bytes| Footprint::new(bytes, 1))
            .ok_or_else(|| EtherNetIpError::Protocol("Qualified text key layout overflow".into()))
    }
}
#[derive(Default)]
pub(super) struct QualifiedMetadata {
    entries: HashMap<Vec<u8>, TextLayout>,
    scopes: HashMap<Vec<u8>, SymbolScope>,
    templates: HashMap<u32, RawTemplate>,
    wire_types: HashMap<Vec<u8>, WireType>,
}

/// A complete, monotonic Symbol scope; normalized names remain owned by this model.
pub(super) struct SymbolScope {
    generation: u64,
    symbols: HashMap<Vec<u8>, u16>,
}
impl SymbolScope {
    pub(super) fn new(generation: u64) -> Self {
        Self {
            generation,
            symbols: HashMap::new(),
        }
    }
    pub(super) fn record_bytes(name: &[u8]) -> Result<usize> {
        if name.is_empty() {
            return Err(EtherNetIpError::Protocol("Invalid Symbol name".into()));
        }
        size_of::<(Vec<u8>, u16)>()
            .checked_add(name.len())
            .ok_or_else(|| EtherNetIpError::Protocol("Symbol model overflow".into()))
    }
    pub(super) fn insert(&mut self, name: &[u8], kind: u16) -> Result<()> {
        let key = name.to_ascii_lowercase();
        if self.symbols.insert(key, kind).is_some() {
            return Err(EtherNetIpError::Protocol(
                "Case-colliding Symbol scope".into(),
            ));
        }
        Ok(())
    }
    fn footprint(&self, key: &[u8]) -> Result<Footprint> {
        let bytes = self.symbols.keys().try_fold(
            size_of::<(Vec<u8>, Self)>()
                .checked_add(key.len())
                .ok_or_else(|| EtherNetIpError::Protocol("Scope model overflow".into()))?,
            |sum, name| {
                sum.checked_add(Self::record_bytes(name)?)
                    .ok_or_else(|| EtherNetIpError::Protocol("Scope model overflow".into()))
            },
        )?;
        Ok(Footprint::new(
            bytes,
            self.symbols
                .len()
                .checked_add(1)
                .ok_or_else(|| EtherNetIpError::Protocol("Scope count overflow".into()))?,
        ))
    }
    pub(super) fn kind(&self, normalized: &[u8]) -> Option<u16> {
        self.symbols.get(normalized).copied()
    }
}
#[derive(Clone, Copy)]
struct WireType {
    generation: u64,
    kind: u16,
}
impl WireType {
    fn footprint(path: &[u8]) -> Result<Footprint> {
        size_of::<(Vec<u8>, Self)>()
            .checked_add(path.len())
            .map(|bytes| Footprint::new(bytes, 1))
            .ok_or_else(|| EtherNetIpError::Protocol("Wire type key overflow".into()))
    }
}
/// Exact native member facts, copied independently of its borrowed name.
#[derive(Clone, Copy)]
pub(super) struct TemplateMember {
    pub(super) info: u16,
    pub(super) kind: u16,
    pub(super) offset: u32,
}
impl TemplateMember {
    pub(super) fn end_of_element(self, element_bytes: usize, index: Option<u32>) -> Result<usize> {
        usize::try_from(index.unwrap_or(0))
            .ok()
            .and_then(|index| index.checked_mul(element_bytes))
            .and_then(|bytes| bytes.checked_add(self.offset as usize))
            .and_then(|bytes| bytes.checked_add(element_bytes))
            .ok_or_else(|| EtherNetIpError::Protocol("Member element footprint overflow".into()))
    }
}
struct IndexedMember {
    name: Range<usize>,
    member: TemplateMember,
}
/// A complete immutable raw arena and its allocation-free member lookup index.
pub(super) struct RawTemplate {
    generation: u64,
    pub(super) attributes: TemplateAttributes,
    definition: Vec<u8>,
    members: Vec<IndexedMember>,
}
impl RawTemplate {
    pub(super) fn new(
        client: &EipClient,
        attributes: TemplateAttributes,
        definition: Vec<u8>,
        generation: u64,
    ) -> Result<Self> {
        client.check_qualified_publication(generation)?;
        let invalid = || EtherNetIpError::Protocol("Invalid complete Template definition".into());
        let logical = attributes
            .definition_size_words
            .checked_mul(4)
            .and_then(|bytes| bytes.checked_sub(23))
            .ok_or_else(invalid)? as usize;
        if definition.len() < logical
            || definition.len() - logical > 3
            || definition[logical..].iter().any(|byte| *byte != 0)
        {
            return Err(invalid());
        }
        let count = usize::from(attributes.member_count);
        let section = count
            .checked_mul(8)
            .filter(|bytes| *bytes <= logical)
            .ok_or_else(invalid)?;
        let read_name = |offset: &mut usize| -> Result<Range<usize>> {
            let tail = definition.get(*offset..logical).ok_or_else(invalid)?;
            let length = tail
                .iter()
                .position(|byte| *byte == 0)
                .ok_or_else(invalid)?;
            let range = *offset..*offset + length;
            *offset = range.end + 1;
            Ok(range)
        };
        // Validate the entire logical name arena before another owned allocation.
        let mut offset = section;
        if read_name(&mut offset)?.is_empty() {
            return Err(invalid());
        }
        let names_start = offset;
        for _ in 0..count {
            read_name(&mut offset)?;
        }
        if definition[offset..logical].iter().any(|byte| *byte != 0) {
            return Err(invalid());
        }
        let index_bytes = count
            .checked_mul(size_of::<IndexedMember>())
            .ok_or_else(invalid)?;
        let extra = definition
            .capacity()
            .checked_sub(logical)
            .and_then(|bytes| bytes.checked_add(size_of::<(u32, Self)>()))
            .and_then(|bytes| bytes.checked_add(index_bytes))
            .ok_or_else(invalid)?;
        client.admit_metadata_model(extra)?;
        let mut members = Vec::new();
        members
            .try_reserve_exact(count)
            .map_err(|_| EtherNetIpError::MetadataCapacity {
                resource: "Template index allocation",
                limit: index_bytes,
            })?;
        let actual_index_bytes = members
            .capacity()
            .checked_mul(size_of::<IndexedMember>())
            .ok_or_else(invalid)?;
        if actual_index_bytes > index_bytes {
            client.admit_metadata_model(actual_index_bytes - index_bytes)?;
        }
        offset = names_start;
        for record in definition[..section].as_chunks::<8>().0 {
            let name = read_name(&mut offset)?;
            let member = TemplateMember {
                info: u16::from_le_bytes([record[0], record[1]]),
                kind: u16::from_le_bytes([record[2], record[3]]),
                offset: u32::from_le_bytes([record[4], record[5], record[6], record[7]]),
            };
            if (member.kind >> 13) & 3 > 1
                || (!name.is_empty() && member.offset >= attributes.structure_size_bytes)
            {
                return Err(invalid());
            }
            members.push(IndexedMember { name, member });
        }
        members.sort_unstable_by(|a, b| {
            definition[a.name.clone()]
                .iter()
                .map(u8::to_ascii_lowercase)
                .cmp(
                    definition[b.name.clone()]
                        .iter()
                        .map(u8::to_ascii_lowercase),
                )
        });
        for pair in members.windows(2) {
            if !pair[0].name.is_empty()
                && definition[pair[0].name.clone()]
                    .eq_ignore_ascii_case(&definition[pair[1].name.clone()])
            {
                return Err(invalid());
            }
        }
        client.check_qualified_publication(generation)?;
        Ok(Self {
            generation,
            attributes,
            definition,
            members,
        })
    }
    pub(super) fn member(&self, wanted: &[u8]) -> Result<TemplateMember> {
        if !wanted.is_empty()
            && let Ok(index) = self.members.binary_search_by(|entry| {
                self.definition[entry.name.clone()]
                    .iter()
                    .map(u8::to_ascii_lowercase)
                    .cmp(wanted.iter().map(u8::to_ascii_lowercase))
            })
        {
            return Ok(self.members[index].member);
        }
        Err(EtherNetIpError::Protocol(
            "Requested member absent from complete Template".into(),
        ))
    }
    pub(super) fn text_capacity(&self) -> Result<usize> {
        let invalid =
            || EtherNetIpError::Protocol("STRING requires exact unique LEN/DATA layout".into());
        if self.attributes.member_count != 2 {
            return Err(invalid());
        }
        let length = self.member(b"LEN")?;
        let data = self.member(b"DATA")?;
        if length.info != 0
            || length.kind != 0xC4
            || length.offset != 0
            || data.info == 0
            || data.kind != 0x20C2
            || data.offset != 4
        {
            return Err(invalid());
        }
        let capacity = usize::from(data.info);
        if (4 + capacity + 3) & !3 != self.attributes.structure_size_bytes as usize {
            return Err(invalid());
        }
        Ok(capacity)
    }
    fn footprint(&self) -> Result<Footprint> {
        let bytes = self
            .members
            .capacity()
            .checked_mul(size_of::<IndexedMember>())
            .and_then(|bytes| bytes.checked_add(self.definition.capacity()))
            .and_then(|bytes| bytes.checked_add(size_of::<(u32, Self)>()))
            .ok_or_else(|| EtherNetIpError::Protocol("Template cache overflow".into()))?;
        Ok(Footprint::new(
            bytes,
            usize::from(self.attributes.member_count) + 1,
        ))
    }
}

impl EipClient {
    pub(super) fn cached_text_layout(&self, path: &[u8]) -> Result<Option<TextLayout>> {
        if self.schema_limits.is_none()
            || !self
                .controller
                .is_some_and(|a| a.policy.model == SymbolicModel::Logix)
        {
            return Ok(None);
        }
        if let Some(operation) = self.operation.as_ref() {
            operation.check()?;
        }
        let generation = self.schema_generation();
        let cache = self
            .qualified_metadata
            .lock()
            .map_err(|_| EtherNetIpError::Protocol("Qualified text cache poisoned".into()))?;
        let layout = cache
            .entries
            .get(path)
            .copied()
            .filter(|entry| entry.generation == generation);
        if generation != self.schema_generation() {
            return Err(EtherNetIpError::Protocol(
                "Schema changed during qualified text lookup".into(),
            ));
        }
        if let Some(operation) = self.operation.as_ref() {
            operation.check()?;
        }
        Ok(layout)
    }
    pub(super) fn retain_text_layout(&self, path: &[u8], layout: TextLayout) -> Result<()> {
        if self.schema_limits.is_none() {
            return Ok(());
        }
        if let Some(operation) = self.operation.as_ref() {
            operation.check()?;
        }
        let mut cache = self
            .qualified_metadata
            .lock()
            .map_err(|_| EtherNetIpError::Protocol("Qualified text cache poisoned".into()))?;
        if layout.generation != self.schema_generation() {
            return Err(EtherNetIpError::Protocol(
                "Schema changed before qualified text publication".into(),
            ));
        }
        if let Some(entry) = cache.entries.get_mut(path) {
            let previous = *entry;
            *entry = layout;
            let checked = self.check_qualified_publication(layout.generation);
            if checked.is_err() {
                *entry = previous;
            }
            return checked;
        }
        let footprint = TextLayout::footprint(path)?;
        self.replace_cache(CacheFamily::Qualified, Footprint::default(), footprint)?;
        if let Err(error) = self.admit_metadata_model(footprint.bytes()) {
            self.replace_cache(CacheFamily::Qualified, footprint, Footprint::default())?;
            return Err(error);
        }
        cache.entries.insert(path.to_vec(), layout);
        if let Err(error) = self.check_qualified_publication(layout.generation) {
            let removed = cache.entries.remove_entry(path);
            drop(removed);
            self.replace_cache(CacheFamily::Qualified, footprint, Footprint::default())?;
            return Err(error);
        }
        Ok(())
    }
    fn check_qualified_publication(&self, generation: u64) -> Result<()> {
        if let Some(operation) = self.operation.as_ref() {
            operation.check()?;
        }
        if generation != self.schema_generation() {
            return Err(EtherNetIpError::Protocol(
                "Schema changed during qualified text publication".into(),
            ));
        }
        Ok(())
    }

    pub(super) fn evict_text_layout(&self, path: &[u8]) -> Result<()> {
        let mut cache = self
            .qualified_metadata
            .lock()
            .map_err(|_| EtherNetIpError::Protocol("Qualified text cache poisoned".into()))?;
        if let Some((key, _)) = cache.entries.remove_entry(path) {
            let footprint = TextLayout::footprint(&key)?;
            drop(key);
            self.replace_cache(CacheFamily::Qualified, footprint, Footprint::default())?;
        }
        Ok(())
    }
    pub(super) fn cached_wire_type(&self, path: &[u8]) -> Result<Option<u16>> {
        if self.cached_text_layout(path)?.is_some() {
            return Ok(Some(0x02A0));
        }
        if self.schema_limits.is_none() {
            return Ok(None);
        }
        let generation = self.schema_generation();
        self.check_qualified_publication(generation)?;
        let cache = self
            .qualified_metadata
            .lock()
            .map_err(|_| EtherNetIpError::Protocol("Qualified metadata cache poisoned".into()))?;
        let kind = cache
            .wire_types
            .get(path)
            .filter(|entry| entry.generation == generation)
            .map(|entry| entry.kind);
        self.check_qualified_publication(generation)?;
        Ok(kind)
    }
    pub(super) fn retain_wire_type(&self, path: &[u8], kind: u16, generation: u64) -> Result<()> {
        if self.schema_limits.is_none() {
            return Ok(());
        }
        if !matches!(kind, 0xC1..=0xCB | 0xD0 | 0xD3 | 0xDA | 0xCE) {
            return Err(EtherNetIpError::Protocol(
                "Only self-describing scalar kinds can enter wire hints".into(),
            ));
        }
        let mut cache = self
            .qualified_metadata
            .lock()
            .map_err(|_| EtherNetIpError::Protocol("Qualified metadata cache poisoned".into()))?;
        self.check_qualified_publication(generation)?;
        if let Some(entry) = cache.wire_types.get_mut(path) {
            let previous = *entry;
            *entry = WireType { generation, kind };
            let result = self.check_qualified_publication(generation);
            if result.is_err() {
                *entry = previous;
            }
            return result;
        }
        let footprint = WireType::footprint(path)?;
        self.replace_cache(CacheFamily::Qualified, Footprint::default(), footprint)?;
        if let Err(error) = self.admit_metadata_model(footprint.bytes()) {
            self.replace_cache(CacheFamily::Qualified, footprint, Footprint::default())?;
            return Err(error);
        }
        cache
            .wire_types
            .insert(path.to_vec(), WireType { generation, kind });
        if let Err(error) = self.check_qualified_publication(generation) {
            drop(cache.wire_types.remove_entry(path));
            self.replace_cache(CacheFamily::Qualified, footprint, Footprint::default())?;
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn metadata_name_key(&self, raw: &[u8]) -> Result<Vec<u8>> {
        if let Some(operation) = self.operation.as_ref() {
            operation.check()?;
        }
        self.admit_metadata_model(raw.len())?;
        Ok(raw.to_ascii_lowercase())
    }
    pub(super) fn cached_symbol_kind(
        &self,
        scope: &[u8],
        wanted: &[u8],
    ) -> Result<Option<Option<u16>>> {
        if self.schema_limits.is_none() {
            return Ok(None);
        }
        let generation = self.schema_generation();
        self.check_qualified_publication(generation)?;
        let cache = self
            .qualified_metadata
            .lock()
            .map_err(|_| EtherNetIpError::Protocol("Qualified metadata cache poisoned".into()))?;
        let result = cache
            .scopes
            .get(scope)
            .filter(|model| model.generation == generation)
            .map(|model| model.kind(wanted));
        self.check_qualified_publication(generation)?;
        Ok(result)
    }
    pub(super) fn retain_symbol_scope(&self, key: &[u8], model: SymbolScope) -> Result<()> {
        if self.schema_limits.is_none() {
            return Ok(());
        }
        let mut cache = self
            .qualified_metadata
            .lock()
            .map_err(|_| EtherNetIpError::Protocol("Qualified metadata cache poisoned".into()))?;
        self.check_qualified_publication(model.generation)?;
        if cache.scopes.contains_key(key) {
            return Ok(());
        }
        let footprint = model.footprint(key)?;
        self.replace_cache(CacheFamily::Qualified, Footprint::default(), footprint)?;
        if let Err(error) = self.admit_metadata_model(
            size_of::<(Vec<u8>, SymbolScope)>()
                .checked_add(key.len())
                .ok_or_else(|| EtherNetIpError::Protocol("Scope key overflow".into()))?,
        ) {
            self.replace_cache(CacheFamily::Qualified, footprint, Footprint::default())?;
            return Err(error);
        }
        let generation = model.generation;
        cache.scopes.insert(key.to_vec(), model);
        if let Err(error) = self.check_qualified_publication(generation) {
            drop(cache.scopes.remove_entry(key));
            self.replace_cache(CacheFamily::Qualified, footprint, Footprint::default())?;
            return Err(error);
        }
        Ok(())
    }
    /// Project synchronously while the actual raw Template owner remains locked.
    /// Returned facts cannot borrow the model or cross an await with its storage.
    pub(super) fn with_cached_template<T: Copy>(
        &self,
        instance: u32,
        project: impl FnOnce(&RawTemplate) -> Result<T>,
    ) -> Result<Option<T>> {
        if self.schema_limits.is_none() {
            return Ok(None);
        }
        let generation = self.schema_generation();
        self.check_qualified_publication(generation)?;
        let cache = self
            .qualified_metadata
            .lock()
            .map_err(|_| EtherNetIpError::Protocol("Qualified metadata cache poisoned".into()))?;
        let result = cache
            .templates
            .get(&instance)
            .filter(|model| model.generation == generation)
            .map(project)
            .transpose()?;
        self.check_qualified_publication(generation)?;
        Ok(result)
    }
    pub(super) fn retain_raw_template(&self, instance: u32, model: RawTemplate) -> Result<()> {
        self.check_qualified_publication(model.generation)?;
        if self.schema_limits.is_none() {
            return Ok(());
        }
        let mut cache = self
            .qualified_metadata
            .lock()
            .map_err(|_| EtherNetIpError::Protocol("Qualified metadata cache poisoned".into()))?;
        self.check_qualified_publication(model.generation)?;
        if cache.templates.contains_key(&instance) {
            return Ok(());
        }
        let footprint = model.footprint()?;
        let generation = model.generation;
        self.replace_cache(CacheFamily::Qualified, Footprint::default(), footprint)?;
        cache.templates.insert(instance, model);
        if let Err(error) = self.check_qualified_publication(generation) {
            drop(cache.templates.remove(&instance));
            self.replace_cache(CacheFamily::Qualified, footprint, Footprint::default())?;
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn clear_qualified_metadata(&self) {
        let mut cache = self
            .qualified_metadata
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.entries.clear();
        cache.scopes.clear();
        cache.templates.clear();
        cache.wire_types.clear();
        self.cache_cleared(CacheFamily::Qualified);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    impl RawTemplate {
        fn fixture(client: &EipClient, generation: u64) -> Result<Self> {
            let mut definition = Vec::new();
            for (info, kind, offset) in [(0u16, 0xC4u16, 0u32), (8, 0x20C2, 4)] {
                definition.extend_from_slice(&info.to_le_bytes());
                definition.extend_from_slice(&kind.to_le_bytes());
                definition.extend_from_slice(&offset.to_le_bytes());
            }
            definition.extend_from_slice(b"STRING;ABCD\0LEN\0DATA\0");
            Self::new(
                client,
                TemplateAttributes {
                    structure_handle: 0x4321,
                    member_count: 2,
                    definition_size_words: 15,
                    structure_size_bytes: 12,
                },
                definition,
                generation,
            )
        }
    }

    use crate::client::schema::SchemaLimits;

    #[test]
    fn layout_payload_limits_are_shared_and_only_actual_clear_releases_entries() -> Result<()> {
        let mut client = EipClient::new_unconnected_for_testing();
        client.schema_limits = Some(SchemaLimits {
            max_entries: 1,
            ..SchemaLimits::default()
        });
        let alias = client.clone();
        let layout = TextLayout {
            generation: client.schema_generation(),
            attributes: TemplateAttributes {
                structure_handle: 0x1234,
                member_count: 2,
                definition_size_words: 15,
                structure_size_bytes: 88,
            },
            capacity: 82,
        };
        client.retain_text_layout(b"first", layout)?;
        assert_eq!(
            alias
                .qualified_metadata
                .lock()
                .map_err(|_| EtherNetIpError::Protocol("test cache poisoned".into()))?
                .entries
                .len(),
            1
        );
        assert!(matches!(
            alias.retain_text_layout(b"second", layout),
            Err(EtherNetIpError::MetadataCapacity {
                resource: "retained cache entries",
                limit: 1
            })
        ));
        assert_eq!(
            client
                .qualified_metadata
                .lock()
                .map_err(|_| EtherNetIpError::Protocol("test cache poisoned".into()))?
                .entries
                .len(),
            1
        );
        client.advance_schema_generation();
        assert!(
            alias
                .qualified_metadata
                .lock()
                .map_err(|_| EtherNetIpError::Protocol("test cache poisoned".into()))?
                .entries
                .is_empty()
        );
        alias.retain_text_layout(
            b"second",
            TextLayout {
                generation: client.schema_generation(),
                ..layout
            },
        )?;
        assert_eq!(
            client
                .qualified_metadata
                .lock()
                .map_err(|_| EtherNetIpError::Protocol("test cache poisoned".into()))?
                .entries
                .len(),
            1
        );
        Ok(())
    }

    #[test]
    fn layout_bytes_are_admitted_before_owned_key_materialization() -> Result<()> {
        let mut client = EipClient::new_unconnected_for_testing();
        let bytes = TextLayout::footprint(b"physical-path")?.bytes();
        client.schema_limits = Some(SchemaLimits {
            max_bytes: bytes - 1,
            ..SchemaLimits::default()
        });
        let layout = TextLayout {
            generation: client.schema_generation(),
            attributes: TemplateAttributes {
                structure_handle: 0x1234,
                member_count: 2,
                definition_size_words: 15,
                structure_size_bytes: 88,
            },
            capacity: 82,
        };
        assert!(matches!(
            client.retain_text_layout(b"physical-path", layout),
            Err(EtherNetIpError::MetadataCapacity {
                resource: "retained cache bytes",
                ..
            })
        ));
        assert!(
            client
                .qualified_metadata
                .lock()
                .map_err(|_| EtherNetIpError::Protocol("test cache poisoned".into()))?
                .entries
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn scopes_templates_and_layouts_share_credit_until_actual_generation_clear() -> Result<()> {
        let mut client = EipClient::new_unconnected_for_testing();
        let generation = client.schema_generation();
        let mut scope = SymbolScope::new(generation);
        scope.insert(b"Text", 0x8123)?;
        let attributes = TemplateAttributes {
            structure_handle: 0x4321,
            member_count: 2,
            definition_size_words: 15,
            structure_size_bytes: 12,
        };
        let mut raw = RawTemplate::fixture(&client, generation)?;
        raw.definition.reserve_exact(16);
        let stale_raw = RawTemplate::fixture(&client, generation)?;
        let layout = TextLayout {
            generation,
            attributes,
            capacity: 8,
        };
        let bytes = scope.footprint(b"")?.bytes()
            + raw.footprint()?.bytes()
            + TextLayout::footprint(b"Text")?.bytes();
        client.schema_limits = Some(SchemaLimits {
            max_bytes: bytes,
            max_entries: 6,
            ..SchemaLimits::default()
        });
        let alias = client.clone();
        client.retain_symbol_scope(b"", scope)?;
        client.retain_raw_template(0x123, raw)?;
        client.retain_text_layout(b"Text", layout)?;
        assert!(matches!(
            alias.retain_text_layout(b"More", layout),
            Err(EtherNetIpError::MetadataCapacity {
                resource: "retained cache bytes",
                ..
            })
        ));
        assert_eq!(alias.cached_symbol_kind(b"", b"text")?, Some(Some(0x8123)));
        assert_eq!(
            alias.with_cached_template(0x123, |model| Ok((
                model.attributes.structure_handle,
                model.definition.len()
            )))?,
            Some((0x4321, 37))
        );
        assert!(alias.cached_text_layout(b"Text")?.is_none()); // No controller admission in this pure owner test.
        client.advance_schema_generation();
        assert_eq!(alias.cached_symbol_kind(b"", b"text")?, None);
        assert_eq!(alias.with_cached_template(0x123, |_| Ok(()))?, None);
        for stale in [
            alias.retain_symbol_scope(b"", SymbolScope::new(generation)),
            alias.retain_raw_template(0x123, stale_raw),
            alias.retain_text_layout(b"Text", layout),
        ] {
            assert!(
                stale.is_err(),
                "stale producer repopulated cleared metadata"
            );
        }
        let current = client.schema_generation();
        alias.retain_text_layout(
            b"Text",
            TextLayout {
                generation: current,
                ..layout
            },
        )?;
        let cache = client
            .qualified_metadata
            .lock()
            .map_err(|_| EtherNetIpError::Protocol("test cache poisoned".into()))?;
        assert!(cache.scopes.is_empty() && cache.templates.is_empty());
        assert_eq!(cache.entries.len(), 1);
        Ok(())
    }

    #[test]
    fn scope_identity_template_instance_and_entry_refusal_do_not_alias() -> Result<()> {
        let mut client = EipClient::new_unconnected_for_testing();
        client.schema_limits = Some(SchemaLimits {
            max_entries: 4,
            ..SchemaLimits::default()
        });
        let generation = client.schema_generation();
        for (scope_key, kind) in [(&b""[..], 0x8123), (&b"program:main"[..], 0x8456)] {
            let mut scope = SymbolScope::new(generation);
            scope.insert(b"Text", kind)?;
            client.retain_symbol_scope(scope_key, scope)?;
        }
        assert_eq!(client.cached_symbol_kind(b"", b"text")?, Some(Some(0x8123)));
        assert_eq!(
            client.cached_symbol_kind(b"program:main", b"text")?,
            Some(Some(0x8456))
        );
        assert_eq!(
            client.cached_symbol_kind(b"program:main", b"absent")?,
            Some(None)
        );
        assert_eq!(client.cached_symbol_kind(b"program:other", b"text")?, None);
        assert!(matches!(
            client.retain_raw_template(0x456, RawTemplate::fixture(&client, generation)?),
            Err(EtherNetIpError::MetadataCapacity {
                resource: "retained cache entries",
                limit: 4
            })
        ));
        assert_eq!(client.with_cached_template(0x456, |_| Ok(()))?, None);
        assert!(matches!(
            client.retain_wire_type(b"Text", 0xD0, generation),
            Err(EtherNetIpError::MetadataCapacity {
                resource: "retained cache entries",
                limit: 4
            })
        ));
        assert_eq!(client.cached_wire_type(b"Text")?, None);
        client.advance_schema_generation();
        client.retain_raw_template(
            0x456,
            RawTemplate::fixture(&client, client.schema_generation())?,
        )?;
        assert_eq!(client.with_cached_template(0x123, |_| Ok(()))?, None);
        assert_eq!(client.with_cached_template(0x4321, |_| Ok(()))?, None);
        assert_eq!(
            client.with_cached_template(0x456, |model| Ok(model.attributes.structure_handle))?,
            Some(0x4321)
        );
        let current = client.schema_generation();
        client.retain_wire_type(b"Text", 0xD0, current)?;
        assert_eq!(client.cached_wire_type(b"Text")?, Some(0xD0));
        assert!(matches!(
            client.retain_wire_type(b"Other", 0xDA, current),
            Err(EtherNetIpError::MetadataCapacity {
                resource: "retained cache entries",
                limit: 4
            })
        ));
        client.advance_schema_generation();
        assert_eq!(client.cached_wire_type(b"Text")?, None);
        assert!(client.retain_wire_type(b"Text", 0xD0, current).is_err());
        client.retain_wire_type(b"Text", 0xDA, client.schema_generation())?;
        assert_eq!(client.cached_wire_type(b"Text")?, Some(0xDA));
        Ok(())
    }

    #[test]
    fn definition_names_and_transfer_padding_are_separate_from_data_padding() -> Result<()> {
        let client = EipClient::new_unconnected_for_testing();
        let generation = client.schema_generation();
        let model = RawTemplate::fixture(&client, generation)?;
        let attributes = model.attributes;
        let raw = model.definition;
        for length in 0..raw.len() {
            assert!(
                RawTemplate::new(&client, attributes, raw[..length].to_vec(), generation).is_err()
            );
        }
        let mut padded = raw.clone();
        padded.extend_from_slice(&[0, 0, 0]);
        RawTemplate::new(&client, attributes, padded.clone(), generation)?;
        padded.push(0);
        assert!(RawTemplate::new(&client, attributes, padded.clone(), generation).is_err());
        padded.pop();
        padded[raw.len()] = 1;
        assert!(RawTemplate::new(&client, attributes, padded, generation).is_err());
        let mut extra_name = raw.clone();
        *extra_name
            .last_mut()
            .ok_or_else(|| EtherNetIpError::Protocol("fixture name".into()))? = b'X';
        assert!(RawTemplate::new(&client, attributes, extra_name, generation).is_err());
        let mut opaque = raw;
        opaque[16] = 0xFF;
        assert_eq!(
            RawTemplate::new(&client, attributes, opaque, generation)?.text_capacity()?,
            8
        );
        Ok(())
    }
}
