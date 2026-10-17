//! Connection-owned indexed metadata with explicit retained-capacity accounting.

use super::{
    dword, invalid, take, word, ControllerRevision, Definition, Member, MetadataLimits,
    StringTemplate, TemplateAttributes,
};
use crate::{error::Result, scalar::ScalarType};
use std::{cmp::Ordering, mem::size_of, ops::Range};

/// Exact logical allocations and records owned by one immutable metadata model.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(super) struct Usage {
    /// Actual vector capacities and owned key lengths, excluding inline owners.
    pub bytes: usize,
    /// Loaded records and model objects, independent of unused vector capacity.
    pub entries: usize,
}

impl Usage {
    /// Admit both dimensions before another owner allocates or retains metadata.
    fn check(self, limits: MetadataLimits) -> Result<()> {
        if self.bytes > limits.max_bytes || self.entries > limits.max_entries {
            return Err(invalid("retained metadata byte or entry limit"));
        }
        Ok(())
    }

    /// Compose disjoint owners without wrapping arithmetic.
    fn plus(self, other: Self) -> Result<Self> {
        Ok(Self {
            bytes: self
                .bytes
                .checked_add(other.bytes)
                .ok_or_else(|| invalid("metadata byte ownership overflow"))?,
            entries: self
                .entries
                .checked_add(other.entries)
                .ok_or_else(|| invalid("metadata entry ownership overflow"))?,
        })
    }
}

/// A borrowed name range points into exactly one owned raw metadata arena.
#[derive(Clone)]
struct Named<T> {
    /// Validated range of the original name octets in the raw arena.
    name: Range<usize>,
    /// Compact native facts, copied independently of name ownership.
    value: T,
}

/// Sorted names borrow one raw arena rather than allocating one String per record.
#[derive(Clone)]
struct Index<T> {
    /// Original records and names; no application values enter this arena.
    raw: Vec<u8>,
    /// Case-insensitive lookup positions into the immutable arena.
    names: Vec<Named<T>>,
}

impl<T> Default for Index<T> {
    fn default() -> Self {
        Self {
            raw: Vec::new(),
            names: Vec::new(),
        }
    }
}

impl<T: Copy> Index<T> {
    /// Count actual capacities, including spare index slots and raw octets.
    fn usage(&self) -> Result<Usage> {
        let bytes = self
            .names
            .capacity()
            .checked_mul(size_of::<Named<T>>())
            .and_then(|bytes| bytes.checked_add(self.raw.capacity()))
            .ok_or_else(|| invalid("metadata index capacity overflow"))?;
        Ok(Usage {
            bytes,
            entries: self.names.len(),
        })
    }

    /// Reserve a complete page/index delta before copying any remote metadata.
    fn reserve(&mut self, bytes: usize, entries: usize, limits: MetadataLimits) -> Result<()> {
        let raw = self
            .raw
            .len()
            .checked_add(bytes)
            .ok_or_else(|| invalid("metadata raw capacity overflow"))?;
        let count = self
            .names
            .len()
            .checked_add(entries)
            .ok_or_else(|| invalid("metadata index count overflow"))?;
        let planned = Usage {
            bytes: self
                .names
                .capacity()
                .max(count)
                .checked_mul(size_of::<Named<T>>())
                .and_then(|size| size.checked_add(self.raw.capacity().max(raw)))
                .ok_or_else(|| invalid("metadata planned capacity overflow"))?,
            entries: count,
        };
        planned.check(limits)?;
        self.raw
            .try_reserve_exact(bytes)
            .map_err(|_| invalid("cannot reserve admitted metadata arena"))?;
        self.names
            .try_reserve_exact(entries)
            .map_err(|_| invalid("cannot reserve admitted metadata index"))?;
        self.usage()?.check(limits)
    }

    /// Sort once and reject ambiguous names before this model can be published.
    fn finish(&mut self) -> Result<()> {
        let raw = &self.raw;
        self.names
            .sort_unstable_by(|a, b| compare(&raw[a.name.clone()], &raw[b.name.clone()]));
        for adjacent in self.names.windows(2) {
            let first = &raw[adjacent[0].name.clone()];
            let second = &raw[adjacent[1].name.clone()];
            // Unnamed private template padding is not an addressable member.
            if !first.is_empty() && first.eq_ignore_ascii_case(second) {
                return Err(invalid("duplicate case-insensitive metadata name"));
            }
        }
        Ok(())
    }

    /// Resolve names without allocating or rescanning the original name list.
    fn lookup(&self, wanted: &[u8]) -> Option<T> {
        if wanted.is_empty() {
            return None;
        }
        self.names
            .binary_search_by(|entry| compare(&self.raw[entry.name.clone()], wanted))
            .ok()
            .map(|index| self.names[index].value)
    }
}

/// A scoped Symbol list is indexed only after every monotonic page is complete.
#[derive(Clone)]
pub(super) struct Scope {
    /// Actual compiled program prefix, or the empty controller prefix.
    path: Box<[u8]>,
    /// Native Symbol types and names, shared by every target in this scope.
    symbols: Index<u16>,
}

/// An incomplete page sequence cannot be installed as a searchable scope.
pub(super) struct ScopeBuilder {
    /// Model retained under the builder's explicit storage budget.
    model: Scope,
    /// Exact next requested instance, or None after the terminal page.
    next: Option<u32>,
}

impl ScopeBuilder {
    /// Charge the program prefix before allocating a scoped model.
    pub fn new(path: &[u8], limits: MetadataLimits) -> Result<Self> {
        Usage {
            bytes: path.len(),
            entries: 0,
        }
        .check(limits)?;
        Ok(Self {
            model: Scope {
                path: path.into(),
                symbols: Index::default(),
            },
            next: Some(0),
        })
    }

    /// Parse a complete page twice: validate/admit, then retain exact name ranges.
    pub fn append(
        mut self,
        page: &[u8],
        start: u32,
        partial: bool,
        work_entries: usize,
        limits: MetadataLimits,
    ) -> Result<(Self, usize, Option<u32>)> {
        if self.next != Some(start) {
            return Err(invalid("Symbol page does not match its active cursor"));
        }
        let mut data = page;
        let mut count = 0usize;
        let mut last = None;
        while !data.is_empty() {
            let instance = dword(&mut data)?;
            if instance < start || last.is_some_and(|previous| instance <= previous) {
                return Err(invalid("nonmonotonic Symbol instances"));
            }
            let length = usize::from(word(&mut data)?);
            take(&mut data, length)?;
            word(&mut data)?;
            count = count
                .checked_add(1)
                .filter(|count| *count <= work_entries)
                .ok_or_else(|| invalid("metadata entry work limit"))?;
            last = Some(instance);
        }
        let limits = subtract(
            limits,
            Usage {
                bytes: self.model.path.len(),
                entries: 0,
            },
        )?;
        self.model.symbols.reserve(page.len(), count, limits)?;
        let base = self.model.symbols.raw.len();
        let mut data = page;
        for _ in 0..count {
            dword(&mut data)?;
            let length = usize::from(word(&mut data)?);
            let offset = base + page.len() - data.len();
            take(&mut data, length)?;
            let kind = word(&mut data)?;
            self.model.symbols.names.push(Named {
                name: offset..offset + length,
                value: kind,
            });
        }
        self.model.symbols.raw.extend_from_slice(page);
        let next = if partial {
            Some(
                last.and_then(|instance| instance.checked_add(1))
                    .ok_or_else(|| invalid("partial Symbol page did not advance"))?,
            )
        } else {
            None
        };
        self.next = next;
        Ok((self, count, next))
    }

    /// A partial prefix cannot become a searchable scope catalogue.
    pub fn finish(mut self) -> Result<Scope> {
        if self.next.is_some() {
            return Err(invalid("incomplete Symbol scope cannot be published"));
        }
        self.model.symbols.finish()?;
        Ok(self.model)
    }
}

impl Scope {
    /// Resolve one actual Symbol type within this exact controller/program scope.
    pub fn symbol(&self, name: &[u8]) -> Option<u16> {
        self.symbols.lookup(name)
    }

    /// Include all arena/index capacities and the owned program prefix.
    fn usage(&self) -> Result<Usage> {
        self.symbols.usage()?.plus(Usage {
            bytes: self.path.len(),
            entries: 1,
        })
    }
}

/// Native layout facts retained independently of borrowed member-name octets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MemberShape {
    /// Atomic zero, array extent, or BOOL bit position according to kind.
    pub info: u16,
    /// Actual type bits, including structure and array rank.
    pub kind: u16,
    /// Byte position within its complete parent structure.
    pub offset: u32,
}

impl MemberShape {
    /// Check one actual array element's footprint before trusting the child type.
    pub fn end_of_element(self, element_bytes: usize, index: Option<u32>) -> Result<usize> {
        let index =
            usize::try_from(index.unwrap_or(0)).map_err(|_| invalid("member index overflow"))?;
        let offset = usize::try_from(self.offset).map_err(|_| invalid("member offset overflow"))?;
        index
            .checked_mul(element_bytes)
            .and_then(|bytes| bytes.checked_add(offset))
            .and_then(|start| start.checked_add(element_bytes))
            .ok_or_else(|| invalid("member element footprint overflow"))
    }
}

impl From<Member<'_>> for MemberShape {
    fn from(member: Member<'_>) -> Self {
        Self {
            info: member.info,
            kind: member.kind,
            offset: member.offset,
        }
    }
}

/// One Template instance, indexed once and reused across root/member paths.
#[derive(Clone)]
pub(super) struct Template {
    /// Controller-local instance identity, distinct from its checksum handle.
    pub instance: u16,
    /// Qualified dimensions of its original metadata and complete data value.
    pub attributes: TemplateAttributes,
    /// Raw definition plus allocation-free named-member index.
    members: Index<MemberShape>,
}

impl Template {
    /// Reserve enough room for the complete raw definition and member index.
    pub fn admit(
        attributes: TemplateAttributes,
        raw_capacity: usize,
        limits: MetadataLimits,
    ) -> Result<()> {
        let bytes = attributes
            .members
            .checked_mul(size_of::<Named<MemberShape>>())
            .and_then(|bytes| bytes.checked_add(raw_capacity))
            .ok_or_else(|| invalid("Template retained capacity overflow"))?;
        Usage {
            bytes,
            entries: attributes.members,
        }
        .check(limits)
    }

    /// Validate and index one admitted raw definition without copying the arena.
    pub fn new(
        instance: u16,
        attributes: TemplateAttributes,
        raw: Vec<u8>,
        limits: MetadataLimits,
    ) -> Result<Self> {
        let definition = Definition::parse(attributes, &raw)?;
        let bytes = attributes
            .members
            .checked_mul(size_of::<Named<MemberShape>>())
            .and_then(|bytes| bytes.checked_add(raw.capacity()))
            .ok_or_else(|| invalid("Template index capacity overflow"))?;
        Usage {
            bytes,
            entries: attributes.members,
        }
        .check(limits)?;
        let mut names = Vec::new();
        names
            .try_reserve_exact(attributes.members)
            .map_err(|_| invalid("cannot reserve admitted member index"))?;
        let mut offset = definition.names_start;
        for member in definition.members() {
            // PM020I permits only one array axis inside a Logix structure;
            // two/three-dimensional root tags remain independently supported.
            if (member.kind >> 13) & 3 > 1 {
                return Err(invalid(
                    "structure member has invalid multidimensional array rank",
                ));
            }
            if !member.name.is_empty()
                && usize::try_from(member.offset)
                    .map_or(true, |offset| offset >= attributes.structure_bytes)
            {
                return Err(invalid("member offset lies outside its parent structure"));
            }
            names.push(Named {
                name: offset..offset + member.name.len(),
                value: member.into(),
            });
            offset += member.name.len() + 1;
        }
        let mut members = Index { raw, names };
        members.usage()?.check(limits)?;
        members.finish()?;
        Ok(Self {
            instance,
            attributes,
            members,
        })
    }

    /// Resolve one named member in logarithmic time without rebuilding a tree.
    pub fn member(&self, name: &[u8]) -> Option<MemberShape> {
        self.members.lookup(name)
    }

    /// Only the actual two-field STRING layout is admitted as text.
    pub fn string(&self) -> Result<StringTemplate> {
        let length = self
            .member(b"LEN")
            .ok_or_else(|| invalid("missing STRING LEN member"))?;
        let data = self
            .member(b"DATA")
            .ok_or_else(|| invalid("missing STRING DATA member"))?;
        StringTemplate::try_from((self.attributes, length, data))
    }

    /// Include every raw octet and actual member-index slot.
    fn usage(&self) -> Result<Usage> {
        self.members.usage()?.plus(Usage {
            bytes: 0,
            entries: 1,
        })
    }
}

/// A derived path projection borrows its semantic facts from the same revision.
#[derive(Clone)]
struct CachedString {
    /// Complete compiled target including scope, members and element selectors.
    path: Box<[u8]>,
    /// Proved text capacity and wire descriptor.
    layout: StringTemplate,
}

/// Self-describing representation observed on this exact connection.
#[derive(Clone)]
struct WireProfile {
    /// Complete compiled physical path, never a logical alias echo.
    path: Box<[u8]>,
    /// Datatype discriminator only; no application values are cached.
    kind: ScalarType,
}

/// All scoped symbols, templates and derived paths belong to one connection.
#[derive(Clone, Default)]
pub(crate) struct Catalog {
    /// Every retained model is qualified against these exact change indicators.
    pub(crate) revision: Option<ControllerRevision>,
    /// Actual retained allocations, updated before another model is admitted.
    used: Usage,
    /// Sorted program/controller scopes.
    scopes: Vec<Scope>,
    /// Sorted controller-local Template instances.
    templates: Vec<Template>,
    /// Sorted exact physical paths for the recurring collection hot path.
    strings: Vec<CachedString>,
    /// Generic CIP representation hints are connection-owned, not controller proof.
    wire_profiles: Vec<WireProfile>,
}

impl Catalog {
    /// Metadata ownership is meaningful only inside an observed controller epoch.
    fn active(&self) -> Result<()> {
        if self.revision.is_none() {
            return Err(invalid("metadata ownership has no controller generation"));
        }
        Ok(())
    }

    /// Refuse a later operation that attempts to inherit a larger cached model.
    pub(crate) fn check(&self, limits: MetadataLimits) -> Result<()> {
        self.used.check(limits)
    }

    /// Clear every dependent index together when the controller generation changes.
    pub(super) fn observe(&mut self, revision: ControllerRevision) {
        if self.revision != Some(revision) {
            *self = Self {
                revision: Some(revision),
                ..Self::default()
            };
        }
    }

    /// Look up an exact compiled STRING target without any metadata request.
    pub(crate) fn string(&self, path: &[u8]) -> Option<StringTemplate> {
        self.strings
            .binary_search_by(|entry| entry.path.as_ref().cmp(path))
            .ok()
            .map(|index| self.strings[index].layout)
    }

    /// Reuse an exact connection-local representation without a discovery read.
    pub(crate) fn wire_type(&self, path: &[u8]) -> Option<ScalarType> {
        self.wire_profiles
            .binary_search_by(|entry| entry.path.as_ref().cmp(path))
            .ok()
            .map(|index| self.wire_profiles[index].kind)
    }

    /// Charge generic wire hints with every other retained metadata allocation.
    pub(crate) fn insert_wire_type(
        &mut self,
        path: &[u8],
        kind: ScalarType,
        limits: MetadataLimits,
    ) -> Result<()> {
        if kind == ScalarType::AbbreviatedStructure {
            return Err(invalid(
                "a structure marker is not a self-describing wire profile",
            ));
        }
        let index = match self
            .wire_profiles
            .binary_search_by(|entry| entry.path.as_ref().cmp(path))
        {
            Ok(index) => {
                self.wire_profiles[index].kind = kind;
                return Ok(());
            }
            Err(index) => index,
        };
        reserve(&mut self.wire_profiles, &mut self.used, limits)?;
        let used = self.used.plus(Usage {
            bytes: path.len(),
            entries: 1,
        })?;
        used.check(limits)?;
        self.wire_profiles.insert(
            index,
            WireProfile {
                path: path.into(),
                kind,
            },
        );
        self.used = used;
        Ok(())
    }

    /// Resolve a namespace independently of its original ASCII spelling.
    pub(super) fn scope(&self, path: &[u8]) -> Option<&Scope> {
        self.scopes
            .binary_search_by(|scope| compare(&scope.path, path))
            .ok()
            .map(|index| &self.scopes[index])
    }

    /// Resolve a real Template instance rather than treating its CRC as identity.
    pub(super) fn template(&self, instance: u16) -> Option<&Template> {
        self.templates
            .binary_search_by_key(&instance, |template| template.instance)
            .ok()
            .map(|index| &self.templates[index])
    }

    /// Reserve the actual scope-container slot before loading its remote body.
    pub(super) fn scope_budget(&mut self, limits: MetadataLimits) -> Result<MetadataLimits> {
        self.active()?;
        reserve(&mut self.scopes, &mut self.used, limits)?;
        subtract(
            limits,
            self.used.plus(Usage {
                bytes: 0,
                entries: 1,
            })?,
        )
    }

    /// Reserve a Template-container slot before requesting or decoding metadata.
    pub(super) fn template_budget(&mut self, limits: MetadataLimits) -> Result<MetadataLimits> {
        self.active()?;
        reserve(&mut self.templates, &mut self.used, limits)?;
        subtract(
            limits,
            self.used.plus(Usage {
                bytes: 0,
                entries: 1,
            })?,
        )
    }

    /// Publish only one complete scope model after its full page sequence succeeds.
    pub(super) fn insert_scope(&mut self, scope: Scope, limits: MetadataLimits) -> Result<()> {
        self.active()?;
        let index = self
            .scopes
            .binary_search_by(|entry| compare(&entry.path, &scope.path))
            .err()
            .ok_or_else(|| invalid("duplicate completed Symbol scope"))?;
        let used = self.used.plus(scope.usage()?)?;
        used.check(limits)?;
        if self.scopes.len() == self.scopes.capacity() {
            return Err(invalid("Symbol owner slot was not admitted"));
        }
        self.scopes.insert(index, scope);
        self.used = used;
        Ok(())
    }

    /// Publish one fully parsed and uniquely indexed Template instance.
    pub(super) fn insert_template(
        &mut self,
        template: Template,
        limits: MetadataLimits,
    ) -> Result<()> {
        self.active()?;
        let index = self
            .templates
            .binary_search_by_key(&template.instance, |entry| entry.instance)
            .err()
            .ok_or_else(|| invalid("duplicate completed Template instance"))?;
        let used = self.used.plus(template.usage()?)?;
        used.check(limits)?;
        if self.templates.len() == self.templates.capacity() {
            return Err(invalid("Template owner slot was not admitted"));
        }
        self.templates.insert(index, template);
        self.used = used;
        Ok(())
    }

    /// Retain a derived projection only after its exact key and container fit.
    pub(super) fn insert_string(
        &mut self,
        path: &[u8],
        layout: StringTemplate,
        limits: MetadataLimits,
    ) -> Result<()> {
        self.active()?;
        let index = match self
            .strings
            .binary_search_by(|entry| entry.path.as_ref().cmp(path))
        {
            Ok(index) => {
                self.strings[index].layout = layout;
                return Ok(());
            }
            Err(index) => index,
        };
        reserve(&mut self.strings, &mut self.used, limits)?;
        let used = self.used.plus(Usage {
            bytes: path.len(),
            entries: 1,
        })?;
        used.check(limits)?;
        self.strings.insert(
            index,
            CachedString {
                path: path.into(),
                layout,
            },
        );
        self.used = used;
        Ok(())
    }
}

/// Container spare capacity is charged before accepting any nested owner.
fn reserve<T>(values: &mut Vec<T>, used: &mut Usage, limits: MetadataLimits) -> Result<()> {
    let previous = values.capacity();
    let planned = values
        .len()
        .checked_add(1)
        .ok_or_else(|| invalid("metadata owner count overflow"))?
        .max(previous);
    let additional = (planned - previous)
        .checked_mul(size_of::<T>())
        .ok_or_else(|| invalid("metadata owner capacity overflow"))?;
    used.plus(Usage {
        bytes: additional,
        entries: 1,
    })?
    .check(limits)?;
    values
        .try_reserve_exact(1)
        .map_err(|_| invalid("cannot reserve admitted metadata owner"))?;
    let additional = (values.capacity() - previous)
        .checked_mul(size_of::<T>())
        .ok_or_else(|| invalid("metadata owner capacity overflow"))?;
    *used = used.plus(Usage {
        bytes: additional,
        entries: 0,
    })?;
    used.check(limits)
}

/// A child model can spend only the capacity not already owned by its catalogue.
fn subtract(limits: MetadataLimits, used: Usage) -> Result<MetadataLimits> {
    used.check(limits)?;
    Ok(MetadataLimits {
        max_bytes: limits.max_bytes - used.bytes,
        max_entries: limits.max_entries - used.entries,
        max_exchanges: limits.max_exchanges,
    })
}

/// Logix names are ASCII case-insensitive; no normalization allocation is needed.
fn compare(first: &[u8], second: &[u8]) -> Ordering {
    first
        .iter()
        .map(u8::to_ascii_lowercase)
        .cmp(second.iter().map(u8::to_ascii_lowercase))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Independent packed Symbol records have no page-level count or padding.
    fn page(records: &[(u32, &[u8], u16)]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for (instance, name, kind) in records {
            bytes.extend_from_slice(&instance.to_le_bytes());
            bytes.extend_from_slice(&(name.len() as u16).to_le_bytes());
            bytes.extend_from_slice(name);
            bytes.extend_from_slice(&kind.to_le_bytes());
        }
        bytes
    }

    /// A complete two-field template with a native-independent structure handle.
    fn definition() -> (TemplateAttributes, Vec<u8>) {
        let mut bytes = Vec::new();
        for (info, kind, offset) in [(0u16, 0xC4u16, 0u32), (16, 0x20C2, 4)] {
            bytes.extend_from_slice(&info.to_le_bytes());
            bytes.extend_from_slice(&kind.to_le_bytes());
            bytes.extend_from_slice(&offset.to_le_bytes());
        }
        bytes.extend_from_slice(b"Text16;ABCD\0LEN\0DATA\0");
        (
            TemplateAttributes {
                definition_bytes: bytes.len(),
                structure_bytes: 20,
                members: 2,
                handle: 0x4321,
            },
            bytes,
        )
    }

    #[test]
    fn only_complete_monotonic_pages_can_publish_an_index() -> Result<()> {
        let limits = MetadataLimits::default();
        let first = page(&[(4, b"Zulu", 0x8123), (8, b"Alpha", 0xC4)]);
        let second = page(&[(11, b"Middle", 0xC3)]);
        let (builder, count, next) =
            ScopeBuilder::new(&[], limits)?.append(&first, 0, true, 3, limits)?;
        assert_eq!((count, next), (2, Some(9)));
        assert!(builder.finish().is_err());
        let (builder, _, _) = ScopeBuilder::new(&[], limits)?.append(&first, 0, true, 3, limits)?;
        assert!(builder.append(&second, 8, false, 1, limits).is_err());
        let (builder, _, _) = ScopeBuilder::new(&[], limits)?.append(&first, 0, true, 3, limits)?;
        let (builder, count, next) = builder.append(&second, 9, false, 1, limits)?;
        assert_eq!((count, next), (1, None));
        let scope = builder.finish()?;
        assert_eq!(scope.symbol(b"aLPHA"), Some(0xC4));
        assert_eq!(scope.symbol(b"MIDDLE"), Some(0xC3));
        assert_eq!(scope.symbol(b"Absent"), None);
        assert!(ScopeBuilder::new(&[], limits)?
            .append(&[], 0, true, 1, limits)
            .is_err());
        let duplicate = page(&[(4, b"A", 0xC4), (4, b"B", 0xC3)]);
        assert!(ScopeBuilder::new(&[], limits)?
            .append(&duplicate, 0, false, 2, limits)
            .is_err());
        Ok(())
    }

    #[test]
    fn case_collisions_and_incomplete_remote_fields_do_not_enter_the_catalogue() -> Result<()> {
        let limits = MetadataLimits::default();
        let raw = page(&[(1, b"Motor", 0xC4), (2, b"mOTOR", 0xC3)]);
        let (builder, _, _) = ScopeBuilder::new(&[], limits)?.append(&raw, 0, false, 2, limits)?;
        assert!(builder.finish().is_err());
        let raw = page(&[(1, b"Complete", 0xC4)]);
        for cut in 1..raw.len() {
            assert!(
                ScopeBuilder::new(&[], limits)?
                    .append(&raw[..cut], 0, false, 1, limits)
                    .is_err(),
                "cut={cut}"
            );
        }
        Ok(())
    }

    #[test]
    fn actual_capacity_and_work_are_admitted_before_model_allocation() -> Result<()> {
        let limits = MetadataLimits::default();
        let raw = page(&[(1, b"Field", 0xC4)]);
        assert!(ScopeBuilder::new(&[], limits)?
            .append(&raw, 0, false, 0, limits)
            .is_err());
        assert!(ScopeBuilder::new(&[], limits)?
            .append(
                &raw,
                0,
                false,
                1,
                MetadataLimits {
                    max_bytes: raw.len(),
                    ..limits
                }
            )
            .is_err());
        let mut catalog = Catalog::default();
        assert!(
            catalog.scope_budget(limits).is_err(),
            "unobserved epochs cannot own a catalogue"
        );
        catalog.observe(ControllerRevision([1; 5]));
        assert!(catalog
            .scope_budget(MetadataLimits {
                max_bytes: size_of::<Scope>() - 1,
                ..limits
            })
            .is_err());
        assert_eq!(
            catalog.used,
            Usage::default(),
            "refused container must remain unallocated"
        );
        let budget = catalog.scope_budget(limits)?;
        let (builder, _, _) = ScopeBuilder::new(&[], budget)?.append(&raw, 0, false, 1, budget)?;
        let scope = builder.finish()?;
        let expected = catalog.scopes.capacity() * size_of::<Scope>() + scope.usage()?.bytes;
        catalog.insert_scope(scope, limits)?;
        assert_eq!(
            catalog.used,
            Usage {
                bytes: expected,
                entries: 2
            }
        );
        assert!(catalog
            .check(MetadataLimits {
                max_bytes: expected - 1,
                ..limits
            })
            .is_err());
        assert!(catalog
            .check(MetadataLimits {
                max_entries: 1,
                ..limits
            })
            .is_err());
        Ok(())
    }

    #[test]
    fn program_symbols_and_template_instances_have_independent_identity() -> Result<()> {
        let limits = MetadataLimits::default();
        let mut catalog = Catalog::default();
        catalog.observe(ControllerRevision([1; 5]));
        for (scope, kind) in [(&b""[..], 0x8123), (&b"\x91\x0cProgram:Main"[..], 0x8456)] {
            let budget = catalog.scope_budget(limits)?;
            let (builder, _, _) = ScopeBuilder::new(scope, budget)?.append(
                &page(&[(1, b"Text", kind)]),
                0,
                false,
                1,
                budget,
            )?;
            catalog.insert_scope(builder.finish()?, limits)?;
        }
        assert_eq!(
            catalog.scope(&[]).and_then(|scope| scope.symbol(b"text")),
            Some(0x8123)
        );
        assert_eq!(
            catalog
                .scope(b"\x91\x0cProgram:MAIN")
                .and_then(|scope| scope.symbol(b"text")),
            Some(0x8456)
        );
        let (attributes, bytes) = definition();
        let budget = catalog.template_budget(limits)?;
        let template = Template::new(0x456, attributes, bytes, budget)?;
        assert_eq!(
            template.member(b"data"),
            Some(MemberShape {
                info: 16,
                kind: 0x20C2,
                offset: 4
            })
        );
        assert_eq!(template.string()?.capacity, 16);
        catalog.insert_template(template, limits)?;
        assert!(catalog.template(0x123).is_none());
        assert!(
            catalog.template(0x4321).is_none(),
            "CRC cannot locate a Template instance"
        );
        assert!(catalog.template(0x456).is_some());
        Ok(())
    }

    #[test]
    fn revision_change_drops_every_index_and_derived_layout_atomically() -> Result<()> {
        let limits = MetadataLimits::default();
        let revision = ControllerRevision([1; 5]);
        let mut catalog = Catalog::default();
        catalog.observe(revision);
        let budget = catalog.scope_budget(limits)?;
        let (builder, _, _) = ScopeBuilder::new(&[], budget)?.append(
            &page(&[(1, b"Text", 0x8456)]),
            0,
            false,
            1,
            budget,
        )?;
        catalog.insert_scope(builder.finish()?, limits)?;
        let (attributes, bytes) = definition();
        let budget = catalog.template_budget(limits)?;
        let template = Template::new(0x456, attributes, bytes, budget)?;
        let layout = template.string()?;
        catalog.insert_template(template, limits)?;
        catalog.insert_string(b"Text", layout, limits)?;
        let owned = catalog.used;
        catalog.observe(revision);
        assert_eq!(catalog.used, owned);
        assert_eq!(catalog.string(b"Text"), Some(layout));
        catalog.observe(ControllerRevision([2; 5]));
        assert_eq!(catalog.used, Usage::default());
        assert!(catalog.scope(&[]).is_none());
        assert!(catalog.template(0x456).is_none());
        assert!(catalog.string(b"Text").is_none());
        Ok(())
    }

    #[test]
    fn template_member_index_and_element_footprints_reject_invalid_layouts() -> Result<()> {
        let limits = MetadataLimits::default();
        let (attributes, bytes) = definition();
        assert!(Template::new(
            1,
            attributes,
            bytes.clone(),
            MetadataLimits {
                max_bytes: bytes.len(),
                ..limits
            }
        )
        .is_err());
        let mut multi_axis = bytes.clone();
        multi_axis[10..12].copy_from_slice(&0x40C2u16.to_le_bytes());
        assert!(Template::new(1, attributes, multi_axis, limits).is_err());
        let mut outside = bytes.clone();
        outside[12..16].copy_from_slice(&20u32.to_le_bytes());
        assert!(Template::new(1, attributes, outside, limits).is_err());
        let template = Template::new(1, attributes, bytes, limits)?;
        let data = template
            .member(b"DATA")
            .ok_or_else(|| invalid("fixture DATA"))?;
        assert_eq!(data.end_of_element(1, Some(15))?, 20);
        assert!(data.end_of_element(usize::MAX, Some(2)).is_err());
        Ok(())
    }
    #[test]
    fn self_describing_wire_hints_share_metadata_capacity_and_epoch_invalidation() -> Result<()> {
        let limits = MetadataLimits::default();
        let mut catalog = Catalog::default();
        catalog.insert_wire_type(b"Text", ScalarType::String, limits)?;
        let used = catalog.used;
        let full = MetadataLimits {
            max_bytes: used.bytes,
            max_entries: used.entries,
            ..limits
        };
        assert!(catalog
            .insert_wire_type(b"Other", ScalarType::ShortString, full)
            .is_err());
        assert_eq!(catalog.wire_type(b"Other"), None);
        assert!(catalog
            .check(MetadataLimits {
                max_bytes: used.bytes - 1,
                ..limits
            })
            .is_err());
        assert!(catalog
            .insert_wire_type(b"Fake", ScalarType::AbbreviatedStructure, limits)
            .is_err());
        catalog.observe(ControllerRevision([1, 2, 3, 4, 5]));
        assert_eq!(catalog.wire_type(b"Text"), None);
        assert_eq!(catalog.used.bytes, 0);
        Ok(())
    }
}
