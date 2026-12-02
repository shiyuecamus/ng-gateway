//! Same-definition count references resolved against concrete instance scopes.

use super::{
    compile::{optional_u32, valid_identifier, value_kind, Budget},
    error::{Error, SclNode},
};
use crate::{
    engineering::{ArrayDimension, CountReference, CountResolution, ValueKind},
    xml::{Document, Node},
};
use std::collections::BTreeMap;

/// SCL zero denotes a scalar only for a literal declaration, never a referenced value.
#[derive(Clone, Copy)]
pub(super) enum Count<'d> {
    /// Absent or literal zero count declares a scalar.
    Scalar,
    /// A positive literal cardinality has no referenced value source.
    Fixed(u32),
    /// Exact scalar integer attribute name in the same type definition.
    Reference(&'d str),
}

impl<'d> Count<'d> {
    /// Recognize one bounded literal or exact same-definition attribute name.
    pub fn parse(field: &'d Node<'_>) -> Result<Self, Error> {
        let Some(raw) = field.attribute("count") else {
            return Ok(Self::Scalar);
        };
        // Every admitted SCL tDO lacks count; a scalar-looking zero is invalid too.
        if field.name == Some("DO") {
            return Err(field.invalid("top-level DO cannot declare count"));
        }
        let raw = raw.trim();
        match raw.parse::<u32>() {
            Ok(0) => Ok(Self::Scalar),
            Ok(count) => Ok(Self::Fixed(count)),
            Err(_) if raw.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) => {
                valid_identifier(raw, field)?;
                Ok(Self::Reference(raw))
            }
            Err(_) => Err(field.invalid("invalid array cardinality")),
        }
    }

    /// References require a scalar integer DA/BDA in this exact type definition.
    pub fn counter<'a>(
        self,
        fields: &BTreeMap<&'d str, &'d Node<'a>>,
        at: &Node<'_>,
        xml: &Document<'a>,
        budget: &mut Budget,
    ) -> Result<Option<&'d Node<'a>>, Error> {
        let Self::Reference(name) = self else {
            return Ok(None);
        };
        budget.lookup(fields.len())?;
        let counter = fields.get(name).copied().ok_or_else(|| Error::Unresolved {
            offset: at.offset,
            kind: "array count attribute",
            name: name.into(),
        })?;
        if !matches!(counter.name, Some("DA" | "BDA"))
            || !matches!(Self::parse(counter)?, Self::Scalar)
            || !matches!(
                counter.attribute("bType"),
                Some(
                    "INT8"
                        | "INT16"
                        | "INT24"
                        | "INT32"
                        | "INT64"
                        | "INT128"
                        | "INT8U"
                        | "INT16U"
                        | "INT24U"
                        | "INT32U"
                )
            )
        {
            return Err(at.invalid("array count reference requires a scalar integer attribute"));
        }
        for value in xml.named(counter, "Val") {
            budget.search(1)?;
            value.text().trim().parse::<u32>().map_err(|_| {
                value.invalid("referenced array count is not a nonnegative 32-bit integer")
            })?;
        }
        Ok(Some(counter))
    }

    /// Preserve unknown cardinality instead of guessing a template-global value.
    pub fn resolve(
        self,
        field: &Node<'_>,
        counter: Option<&Node<'_>>,
        scope: &Scope<'_, '_>,
        xml: &Document<'_>,
        budget: &mut Budget,
    ) -> Result<Option<ArrayDimension>, Error> {
        let (count, reference) = match self {
            Self::Scalar => return Ok(None),
            Self::Fixed(count) => (Some(count), None),
            Self::Reference(name) => {
                let counter =
                    counter.ok_or_else(|| field.invalid("unvalidated array count reference"))?;
                let kind = value_kind(counter.attribute("valKind").unwrap_or("Set"), counter)?;
                let overrides = scope.named(name, budget)?;
                let mut evidence = Evidence::default();
                if overrides.is_empty() || scope.expected != Some(overrides.len()) {
                    evidence.observe(counter, xml, kind, false, budget)?;
                }
                for record in overrides {
                    if record.node.attribute("ix").is_some() {
                        return Err(record
                            .node
                            .invalid("array count attribute cannot be indexed"));
                    }
                    if xml.named(record.node, "Val").next().is_some() {
                        let kind = record
                            .node
                            .attribute("valKind")
                            .map(|kind| value_kind(kind, record.node))
                            .transpose()?
                            .unwrap_or(kind);
                        evidence.observe(record.node, xml, kind, true, budget)?;
                    } else {
                        evidence.observe(counter, xml, kind, false, budget)?;
                    }
                }
                budget.node::<CountReference>()?;
                (
                    evidence.count(),
                    Some(CountReference {
                        name: budget.text(name)?,
                        resolution: evidence.resolution(),
                        value_kind: evidence.kind.flatten(),
                    }),
                )
            }
        };
        budget.node::<ArrayDimension>()?;
        Ok(Some(ArrayDimension {
            count,
            packed: None,
            count_reference: reference,
        }))
    }
}

/// Borrowed XML instance record; indexing does not copy strings or expand arrays.
struct Record<'d, 'a> {
    /// Borrowed source container; no instance data is synthesized.
    node: &'d Node<'a>,
    /// Exact local name used by this scope's immutable index.
    name: &'d str,
    /// Stable ordinal of the represented parent container.
    owner: usize,
}

/// All explicit containers representing one compact native type scope.
pub(super) struct Scope<'d, 'a> {
    /// Name/owner/source-offset ordered instance records.
    records: Vec<Record<'d, 'a>>,
    /// Total concrete instances when established, including any uncovered defaults.
    expected: Option<usize>,
}

impl<'d, 'a> Scope<'d, 'a> {
    /// One LN owns its own count resolution even when it shares LNodeType.
    pub fn root(
        xml: &'d Document<'a>,
        node: &'d Node<'a>,
        budget: &mut Budget,
    ) -> Result<Self, Error> {
        Self::new(xml, &[node], Some(1), budget)
    }

    /// Build a bounded name index once per concrete scope.
    fn new(
        xml: &'d Document<'a>,
        owners: &[&'d Node<'a>],
        expected: Option<usize>,
        budget: &mut Budget,
    ) -> Result<Self, Error> {
        let total = owners.iter().try_fold(0usize, |total, owner| {
            total
                .checked_add(xml.children(owner).count())
                .ok_or(Error::AllocationFailed)
        })?;
        budget.search(total)?;
        let mut records = Vec::new();
        for _ in 0..total {
            budget.node::<Record<'d, 'a>>()?;
        }
        records
            .try_reserve_exact(total)
            .map_err(|_| Error::AllocationFailed)?;
        for (owner, node) in owners.iter().enumerate() {
            for child in xml.children(node) {
                if matches!(child.name, Some("DOI" | "SDI" | "DAI")) {
                    records.push(Record {
                        node: child,
                        name: child.required("name")?,
                        owner,
                    });
                }
            }
        }
        budget.search(
            records
                .len()
                .saturating_mul((usize::BITS - records.len().leading_zeros()) as usize + 1),
        )?;
        records.sort_unstable_by(|left, right| {
            left.name
                .cmp(right.name)
                .then_with(|| left.owner.cmp(&right.owner))
                .then_with(|| left.node.offset.cmp(&right.node.offset))
        });
        Ok(Self { records, expected })
    }

    /// Exact names cannot select a sibling in another template or LN.
    fn named(&self, name: &str, budget: &mut Budget) -> Result<&[Record<'d, 'a>], Error> {
        budget.lookup(self.records.len())?;
        budget.lookup(self.records.len())?;
        let start = self.records.partition_point(|record| record.name < name);
        let end = self.records.partition_point(|record| record.name <= name);
        budget.search(end - start)?;
        Ok(&self.records[start..end])
    }

    /// Indexed containers remain sparse; unindexed array declarations are not elements.
    pub fn child(
        &self,
        xml: &'d Document<'a>,
        name: &str,
        array: bool,
        expected: Option<usize>,
        budget: &mut Budget,
    ) -> Result<Self, Error> {
        let records = self.named(name, budget)?;
        let mut owners = Vec::new();
        for _ in records {
            budget.node::<&Node<'_>>()?;
        }
        owners
            .try_reserve_exact(records.len())
            .map_err(|_| Error::AllocationFailed)?;
        for record in records {
            if !array || record.node.attribute("ix").is_some() {
                owners.push(record.node);
            }
        }
        Self::new(xml, &owners, expected, budget)
    }
}

/// Uniform declared evidence across explicit instances and any remaining defaults.
#[derive(Default)]
struct Evidence {
    /// Most recent established candidate; conflicts remain sticky in unknown.
    value: Option<u32>,
    /// A missing, conditional or nonuniform extent cannot become a known count.
    unknown: Option<CountResolution>,
    /// Outer None means unseen; inner None means nonuniform provenance.
    kind: Option<Option<ValueKind>>,
    /// At least one represented instance uses its template default.
    defaults: bool,
    /// At least one represented instance supplies an explicit value.
    overrides: bool,
}

impl Evidence {
    /// No setting group or missing value is selected implicitly.
    fn observe(
        &mut self,
        node: &Node<'_>,
        xml: &Document<'_>,
        kind: ValueKind,
        instance: bool,
        budget: &mut Budget,
    ) -> Result<(), Error> {
        self.defaults |= !instance;
        self.overrides |= instance;
        self.kind = Some(match self.kind {
            None => Some(kind),
            Some(Some(previous)) if previous == kind => Some(kind),
            _ => None,
        });
        let mut number = 0usize;
        let mut selected = None;
        let mut grouped = false;
        for value in xml.named(node, "Val") {
            budget.search(1)?;
            number += 1;
            grouped |= optional_u32(value, "sGroup")?.is_some();
            let count = value.text().trim().parse::<u32>().map_err(|_| {
                value.invalid("referenced array count is not a nonnegative 32-bit integer")
            })?;
            selected = Some(count);
        }
        if number == 0 {
            self.unknown.get_or_insert(CountResolution::MissingValue);
            return Ok(());
        }
        if grouped || number > 1 {
            self.unknown
                .get_or_insert(CountResolution::SettingGroupDependent);
            return Ok(());
        }
        let count = selected.ok_or_else(|| node.invalid("array count evidence is absent"))?;
        if self.value.is_some_and(|previous| previous != count) {
            self.unknown = Some(CountResolution::NonUniformInstances);
        }
        self.value = Some(count);
        Ok(())
    }

    /// Only uniform, established evidence can authorize an element bound check.
    fn count(&self) -> Option<u32> {
        if self.unknown.is_some() {
            None
        } else {
            self.value
        }
    }

    /// The origin of a known value and the reason for an unknown value remain distinct.
    fn resolution(&self) -> CountResolution {
        self.unknown
            .unwrap_or(match (self.defaults, self.overrides) {
                (true, true) => CountResolution::TemplateAndInstance,
                (false, true) => CountResolution::InstanceOverride,
                _ => CountResolution::TemplateDefault,
            })
    }
}
