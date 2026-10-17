//! Bounded MMS AlternateAccess syntax; selection semantics belong to the profile adapter.
//!
//! Tags were cross-checked against Wireshark's pinned MMS ASN.1 and libIEC61850's
//! independently generated AlternateAccess/AlternateAccessSelection descriptors.

use super::codec::{identifier, Limits};
use crate::{
    asn1::{children, context, universal, DecodeBudget},
    ber::{Element, LengthForm, Tag, Writer},
    error::ProtocolError,
};
use std::borrow::Cow;

/// Ordered access alternatives, without collapsing named selections or aggregates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlternateAccess<'a> {
    /// Each entry is retained in wire order; more than one entry is an aggregate.
    pub entries: Vec<Entry<'a>>,
}

/// One named or unnamed alternative and its optional recursive selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry<'a> {
    /// A named aggregate's output component, distinct from the selected source field.
    pub component_name: Option<Cow<'a, str>>,
    /// Actual source selection at this level.
    pub selection: Selection<'a>,
    /// Present only for selectAlternateAccess, never conflated with selectAccess.
    pub nested: Option<AlternateAccess<'a>>,
}

/// Exact MMS selection syntax; ranges/all-elements are never approximated as a scalar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selection<'a> {
    /// Native component identifier, retained literally by the wire layer.
    Component(Cow<'a, str>),
    /// Zero-based concrete array element.
    Index(u32),
    /// A range's low index and cardinality, without expansion.
    IndexRange {
        /// First selected index, exactly as encoded.
        low_index: u32,
        /// Number of selected elements, without materialization.
        count: u32,
    },
    /// The complete array, distinct from element zero and an omitted selector.
    AllElements,
}

impl<'a> AlternateAccess<'a> {
    /// Decode one explicit nesting owner with shared descriptor/work admission.
    pub(super) fn decode(
        element: Element<'a>,
        tag: Tag,
        limits: Limits,
        budget: &mut DecodeBudget,
        depth: usize,
    ) -> Result<Self, ProtocolError> {
        if depth > limits.data.max_depth.min(64) {
            return Err(ProtocolError::LimitExceeded {
                resource: "MMS alternate access depth",
                limit: limits.data.max_depth.min(64),
            });
        }
        let entries = children(element, tag)?;
        if entries.is_empty() {
            return Err(ProtocolError::InvalidValue("empty AlternateAccess"));
        }
        if entries.len() > limits.max_alternate_selections {
            return Err(ProtocolError::LimitExceeded {
                resource: "MMS alternate selections",
                limit: limits.max_alternate_selections,
            });
        }
        budget.work(entries.len())?;
        let mut parsed = budget.vector(entries.len())?;
        for entry in entries {
            parsed.push(Entry::decode(entry, limits, budget, depth)?);
        }
        Ok(Self { entries: parsed })
    }

    /// Encode with the same hard nesting boundary even for caller-constructed trees.
    pub(super) fn encode(
        &self,
        writer: &mut Writer,
        tag: Tag,
        limits: Limits,
        depth: usize,
    ) -> Result<(), ProtocolError> {
        if depth > limits.data.max_depth.min(64) {
            return Err(ProtocolError::LimitExceeded {
                resource: "MMS alternate access depth",
                limit: limits.data.max_depth.min(64),
            });
        }
        if self.entries.is_empty() {
            return Err(ProtocolError::InvalidValue("empty AlternateAccess"));
        }
        if self.entries.len() > limits.max_alternate_selections {
            return Err(ProtocolError::LimitExceeded {
                resource: "MMS alternate selections",
                limit: limits.max_alternate_selections,
            });
        }
        writer.constructed(tag, LengthForm::Definite, |writer| {
            for entry in &self.entries {
                if let Some(name) = &entry.component_name {
                    writer.constructed(context(5, true), LengthForm::Definite, |writer| {
                        writer.primitive(context(0, false), name.as_bytes())?;
                        entry.encode(writer, limits, depth)
                    })?;
                } else {
                    entry.encode(writer, limits, depth)?;
                }
            }
            Ok(())
        })
    }
}

impl<'a> Entry<'a> {
    /// Named output labels and recursive source selectors have different ASN.1 owners.
    fn decode(
        element: Element<'a>,
        limits: Limits,
        budget: &mut DecodeBudget,
        depth: usize,
    ) -> Result<Self, ProtocolError> {
        let (component_name, access) = if element.tag == context(5, true) {
            let parts = children(element, context(5, true))?;
            budget.work(parts.len())?;
            let [name, access]: [Element<'_>; 2] = parts
                .try_into()
                .map_err(|_| ProtocolError::InvalidValue("named AlternateAccess fields"))?;
            if name.tag != context(0, false) {
                return Err(ProtocolError::InvalidValue(
                    "named AlternateAccess componentName tag",
                ));
            }
            (Some(identifier(&name, limits, budget)?), access)
        } else {
            (None, element)
        };
        if access.tag == context(0, true) {
            let parts = children(access, context(0, true))?;
            budget.work(parts.len())?;
            let [selection, nested]: [Element<'_>; 2] = parts
                .try_into()
                .map_err(|_| ProtocolError::InvalidValue("recursive AlternateAccess fields"))?;
            let selection = Selection::decode(selection, 0, limits, budget)?;
            let nested =
                AlternateAccess::decode(nested, universal(16, true), limits, budget, depth + 1)?;
            Ok(Self {
                component_name,
                selection,
                nested: Some(nested),
            })
        } else {
            let selection = Selection::decode(access, 1, limits, budget)?;
            Ok(Self {
                component_name,
                selection,
                nested: None,
            })
        }
    }

    /// Recursive selection uses tags 0..3; terminal selectAccess uses tags 1..4.
    fn encode(
        &self,
        writer: &mut Writer,
        limits: Limits,
        depth: usize,
    ) -> Result<(), ProtocolError> {
        if let Some(nested) = &self.nested {
            writer.constructed(context(0, true), LengthForm::Definite, |writer| {
                self.selection.encode(writer, 0)?;
                nested.encode(writer, universal(16, true), limits, depth + 1)
            })
        } else {
            self.selection.encode(writer, 1)
        }
    }
}

impl<'a> Selection<'a> {
    /// Integer and NULL constraints are validated before a selector is retained.
    fn decode(
        element: Element<'a>,
        first_tag: u32,
        limits: Limits,
        budget: &mut DecodeBudget,
    ) -> Result<Self, ProtocolError> {
        budget.work(1)?;
        Ok(if element.tag == context(first_tag, false) {
            Self::Component(identifier(&element, limits, budget)?)
        } else if element.tag == context(first_tag + 1, false) {
            Self::Index(
                u32::try_from(element.integer_i128()?).map_err(|_| {
                    ProtocolError::InvalidValue("alternate index exceeds Unsigned32")
                })?,
            )
        } else if element.tag == context(first_tag + 2, true) {
            let parts = children(element, context(first_tag + 2, true))?;
            budget.work(parts.len())?;
            if parts.len() != 2
                || parts[0].tag != context(0, false)
                || parts[1].tag != context(1, false)
            {
                return Err(ProtocolError::InvalidValue("alternate indexRange fields"));
            }
            Self::IndexRange {
                low_index: u32::try_from(parts[0].integer_i128()?).map_err(|_| {
                    ProtocolError::InvalidValue("alternate lowIndex exceeds Unsigned32")
                })?,
                count: u32::try_from(parts[1].integer_i128()?).map_err(|_| {
                    ProtocolError::InvalidValue("alternate range count exceeds Unsigned32")
                })?,
            }
        } else if element.tag == context(first_tag + 3, false) {
            if !element.primitive()?.is_empty() {
                return Err(ProtocolError::InvalidValue(
                    "alternate allElements must be NULL",
                ));
            }
            Self::AllElements
        } else {
            return Err(ProtocolError::InvalidValue("AlternateAccess selection tag"));
        })
    }

    /// No range expansion or semantic coercion happens in a wire encoder.
    fn encode(&self, writer: &mut Writer, first_tag: u32) -> Result<(), ProtocolError> {
        match self {
            Self::Component(name) => writer.primitive(context(first_tag, false), name.as_bytes()),
            Self::Index(index) => {
                writer.unsigned_u64(context(first_tag + 1, false), u64::from(*index))
            }
            Self::IndexRange { low_index, count } => writer.constructed(
                context(first_tag + 2, true),
                LengthForm::Definite,
                |writer| {
                    writer.unsigned_u64(context(0, false), u64::from(*low_index))?;
                    writer.unsigned_u64(context(1, false), u64::from(*count))
                },
            ),
            Self::AllElements => writer.primitive(context(first_tag + 3, false), &[]),
        }
    }
}
