//! Scoped, bounded normalization of actual MMS named-type definitions.
//!
//! Raw definitions remain source evidence. Normalization never invents a type,
//! changes a name scope, expands array elements or supplies a missing definition.

use super::codec::{ObjectName, TypeComponent, TypeSpecification};
use crate::{asn1::DecodeBudget, error::ProtocolError};
use std::{borrow::Cow, collections::BTreeMap, iter};

/// One actual named-type definition from the same verified MMS association.
pub struct Definition<'a, 'wire> {
    /// Complete type identity; equal item strings in different scopes stay distinct.
    pub name: &'a ObjectName<'wire>,
    /// Actual body, potentially referencing other explicitly scoped definitions.
    pub specification: &'a TypeSpecification<'wire>,
}

/// Owned actual definition retained across async discovery and decoded-frame lifetimes.
pub struct OwnedDefinition {
    /// Exact scoped identity, never inferred from the requesting variable.
    pub name: ObjectName<'static>,
    /// Original unresolved type body retained from its actual response.
    pub specification: TypeSpecification<'static>,
}

impl OwnedDefinition {
    /// Retain only borrowed text and rebuild bounded descriptors before releasing the wire frame.
    pub fn capture(
        name: ObjectName<'_>,
        specification: TypeSpecification<'_>,
        maximum_depth: usize,
        budget: &mut DecodeBudget,
    ) -> Result<Self, ProtocolError> {
        if !(1..=64).contains(&maximum_depth) {
            return Err(ProtocolError::InvalidMms(
                "named-type capture depth must be 1..64",
            ));
        }
        validate_name(&name, budget)?;
        Ok(Self {
            name: retain_name(name, budget)?,
            specification: retain(specification, 1, maximum_depth, budget)?,
        })
    }
}

/// Association-scoped owned definitions with a single persistent ordered lookup.
/// Inserting a definition admits its index storage before it becomes visible.
#[derive(Default)]
pub struct OwnedCatalog {
    definitions: BTreeMap<ObjectName<'static>, TypeSpecification<'static>>,
}

impl OwnedCatalog {
    /// Test exact identity without allocating a second retained name.
    pub fn contains(&self, name: &ObjectName<'_>) -> bool {
        self.definitions.contains_key(name)
    }

    /// Retain one actual body; duplicate definitions are never silently replaced.
    pub fn insert(
        &mut self,
        definition: OwnedDefinition,
        budget: &mut DecodeBudget,
    ) -> Result<(), ProtocolError> {
        validate_name(&definition.name, budget)?;
        if self.contains(&definition.name) {
            return Err(ProtocolError::InvalidMms("duplicate named-type identity"));
        }
        // Charge logical tree descriptors separately from text and type allocations.
        // This is a local capacity policy, not an allocator-overhead or RSS promise.
        budget
            .external_descriptors::<(ObjectName<'static>, TypeSpecification<'static>, usize)>(2)?;
        self.definitions
            .insert(definition.name, definition.specification);
        Ok(())
    }

    /// Borrow the existing ordered index; each root avoids rebuilding the full catalog.
    pub fn resolver(&self) -> Resolver<'_, 'static> {
        Resolver {
            lookup: Lookup::Owned(self),
        }
    }
}

/// Move owned text without copying, charging its capacity to the retaining owner.
/// Borrowed text is copied only after admitting its exact capacity.
fn retain_text(
    value: Cow<'_, str>,
    budget: &mut DecodeBudget,
) -> Result<Cow<'static, str>, ProtocolError> {
    match value {
        Cow::Owned(value) => {
            budget.allocation(value.capacity())?;
            Ok(Cow::Owned(value))
        }
        Cow::Borrowed(value) => {
            budget.work(value.len())?;
            let mut bytes = budget.byte_buffer(value.len())?;
            bytes.extend_from_slice(value.as_bytes());
            Ok(Cow::Owned(String::from_utf8(bytes).map_err(|_| {
                ProtocolError::InvalidMms("invalid retained type text")
            })?))
        }
    }
}

/// Retain all name fields without joining scopes into a string identifier.
fn retain_name(
    name: ObjectName<'_>,
    budget: &mut DecodeBudget,
) -> Result<ObjectName<'static>, ProtocolError> {
    Ok(match name {
        ObjectName::Vmd(item) => ObjectName::Vmd(retain_text(item, budget)?),
        ObjectName::Domain { domain, item } => ObjectName::Domain {
            domain: retain_text(domain, budget)?,
            item: retain_text(item, budget)?,
        },
        ObjectName::Association(item) => ObjectName::Association(retain_text(item, budget)?),
    })
}

/// Preserve unresolved aliases, packing and cardinalities in a budgeted owned source body.
fn retain(
    specification: TypeSpecification<'_>,
    depth: usize,
    maximum_depth: usize,
    budget: &mut DecodeBudget,
) -> Result<TypeSpecification<'static>, ProtocolError> {
    if depth > maximum_depth {
        return Err(ProtocolError::LimitExceeded {
            resource: "MMS retained type depth",
            limit: maximum_depth,
        });
    }
    budget.work(1)?;
    Ok(match specification {
        TypeSpecification::Named(name) => TypeSpecification::Named(retain_name(name, budget)?),
        TypeSpecification::Array {
            packed,
            elements,
            element,
        } => {
            let element = retain(*element, depth + 1, maximum_depth, budget)?;
            TypeSpecification::Array {
                packed,
                elements,
                element: budget.boxed(element)?,
            }
        }
        TypeSpecification::Structure { packed, components } => {
            let mut retained = budget.vector(components.len())?;
            for component in components {
                retained.push(TypeComponent {
                    name: component
                        .name
                        .map(|name| retain_text(name, budget))
                        .transpose()?,
                    specification: retain(
                        component.specification,
                        depth + 1,
                        maximum_depth,
                        budget,
                    )?,
                });
            }
            TypeSpecification::Structure {
                packed,
                components: retained,
            }
        }
        TypeSpecification::Boolean => TypeSpecification::Boolean,
        TypeSpecification::BitString(size) => TypeSpecification::BitString(size),
        TypeSpecification::Integer(width) => TypeSpecification::Integer(width),
        TypeSpecification::Unsigned(width) => TypeSpecification::Unsigned(width),
        TypeSpecification::FloatingPoint {
            format_width,
            exponent_width,
        } => TypeSpecification::FloatingPoint {
            format_width,
            exponent_width,
        },
        TypeSpecification::OctetString(size) => TypeSpecification::OctetString(size),
        TypeSpecification::VisibleString(size) => TypeSpecification::VisibleString(size),
        TypeSpecification::GeneralizedTime => TypeSpecification::GeneralizedTime,
        TypeSpecification::BinaryTime(date) => TypeSpecification::BinaryTime(date),
        TypeSpecification::Bcd(width) => TypeSpecification::Bcd(width),
        TypeSpecification::ObjectIdentifier => TypeSpecification::ObjectIdentifier,
        TypeSpecification::MmsString(size) => TypeSpecification::MmsString(size),
        TypeSpecification::UtcTime => TypeSpecification::UtcTime,
    })
}

/// Immutable lookup borrows one captured definition set; traversal budgets stay caller-owned.
pub struct Resolver<'a, 'wire> {
    lookup: Lookup<'a, 'wire>,
}

/// Captured source slices and async-owned definitions share the same traversal.
enum Lookup<'a, 'wire> {
    Indexed {
        definitions: &'a [Definition<'a, 'wire>],
        indices: Vec<usize>,
    },
    Owned(&'a OwnedCatalog),
}

/// One traversal retains its complete active alias path without heap allocation.
struct Traversal<'a, 'budget> {
    active: [Option<&'a ObjectName<'a>>; 64],
    active_count: usize,
    maximum_depth: usize,
    budget: &'budget mut DecodeBudget,
}

impl TypeSpecification<'_> {
    /// Retain a wire body across async boundaries with exact descriptor and text accounting.
    pub fn retain(
        self,
        maximum_depth: usize,
        budget: &mut DecodeBudget,
    ) -> Result<TypeSpecification<'static>, ProtocolError> {
        if !(1..=64).contains(&maximum_depth) {
            return Err(ProtocolError::InvalidMms(
                "retained type depth must be 1..64",
            ));
        }
        retain(self, 1, maximum_depth, budget)
    }

    /// Enumerate original scoped dependencies without resolving them or expanding array elements.
    pub fn named_references(
        &self,
        maximum_depth: usize,
        budget: &mut DecodeBudget,
    ) -> Result<Vec<&ObjectName<'_>>, ProtocolError> {
        if !(1..=64).contains(&maximum_depth) {
            return Err(ProtocolError::InvalidMms(
                "named-type dependency depth must be 1..64",
            ));
        }
        let mut references = Vec::new();
        collect(self, 1, maximum_depth, budget, &mut references)?;
        Ok(references)
    }
}

impl ObjectName<'_> {
    /// Retain a scoped lookup key before its source frame or borrowed definition can disappear.
    pub fn retain(&self, budget: &mut DecodeBudget) -> Result<ObjectName<'static>, ProtocolError> {
        Ok(match self {
            Self::Vmd(item) => ObjectName::Vmd(retain_text(Cow::Borrowed(item), budget)?),
            Self::Domain { domain, item } => ObjectName::Domain {
                domain: retain_text(Cow::Borrowed(domain), budget)?,
                item: retain_text(Cow::Borrowed(item), budget)?,
            },
            Self::Association(item) => {
                ObjectName::Association(retain_text(Cow::Borrowed(item), budget)?)
            }
        })
    }
}

/// Borrow dependencies in wire order, with cumulative work and descriptor-capacity bounds.
fn collect<'a, 'wire>(
    specification: &'a TypeSpecification<'wire>,
    depth: usize,
    maximum_depth: usize,
    budget: &mut DecodeBudget,
    references: &mut Vec<&'a ObjectName<'wire>>,
) -> Result<(), ProtocolError> {
    if depth > maximum_depth {
        return Err(ProtocolError::LimitExceeded {
            resource: "MMS named-type dependency depth",
            limit: maximum_depth,
        });
    }
    budget.work(1)?;
    match specification {
        TypeSpecification::Named(name) => budget.push(references, name)?,
        TypeSpecification::Array { element, .. } => {
            collect(element, depth + 1, maximum_depth, budget, references)?
        }
        TypeSpecification::Structure { components, .. } => {
            for component in components {
                collect(
                    &component.specification,
                    depth + 1,
                    maximum_depth,
                    budget,
                    references,
                )?;
            }
        }
        _ => {}
    }
    Ok(())
}

impl<'a, 'wire> Resolver<'a, 'wire> {
    /// Validate exact identities and build a bounded index before resolving any root.
    pub fn new(
        definitions: &'a [Definition<'a, 'wire>],
        budget: &mut DecodeBudget,
    ) -> Result<Self, ProtocolError> {
        let mut indices = budget.vector(definitions.len())?;
        for (index, definition) in definitions.iter().enumerate() {
            validate_name(definition.name, budget)?;
            indices.push(index);
        }
        budget.work(definitions.len().saturating_mul(usize::BITS as usize))?;
        indices.sort_unstable_by(|left, right| {
            identity(definitions[*left].name).cmp(&identity(definitions[*right].name))
        });
        if indices
            .windows(2)
            .any(|pair| identity(definitions[pair[0]].name) == identity(definitions[pair[1]].name))
        {
            return Err(ProtocolError::InvalidMms("duplicate named-type identity"));
        }
        Ok(Self {
            lookup: Lookup::Indexed {
                definitions,
                indices,
            },
        })
    }

    /// Use the stored index while retaining the catalog key for cycle detection.
    fn definition<'s>(
        &'s self,
        name: &ObjectName<'s>,
    ) -> Option<(&'s ObjectName<'s>, &'s TypeSpecification<'s>)> {
        match &self.lookup {
            Lookup::Indexed {
                definitions,
                indices,
            } => {
                let position = indices
                    .binary_search_by(|index| {
                        identity(definitions[*index].name).cmp(&identity(name))
                    })
                    .ok()?;
                let definition = &definitions[indices[position]];
                Some((definition.name, definition.specification))
            }
            Lookup::Owned(catalog) => catalog.definitions.get_key_value(name),
        }
    }

    /// Normalize a root with cumulative work/allocation accounting and a bounded active path.
    /// Component names remain borrowed; cardinalities, packing and native widths stay exact.
    pub fn resolve<'s>(
        &'s self,
        specification: &'s TypeSpecification<'_>,
        maximum_depth: usize,
        budget: &mut DecodeBudget,
    ) -> Result<TypeSpecification<'s>, ProtocolError> {
        if !(1..=64).contains(&maximum_depth) {
            return Err(ProtocolError::InvalidMms(
                "named-type resolution depth must be 1..64",
            ));
        }
        self.visit(
            specification,
            1,
            &mut Traversal {
                active: [None; 64],
                active_count: 0,
                maximum_depth,
                budget,
            },
        )
    }

    /// Resolve the actual tree; alias depth participates in the same bound as structural depth.
    fn visit<'s>(
        &'s self,
        specification: &'s TypeSpecification<'_>,
        depth: usize,
        traversal: &mut Traversal<'s, '_>,
    ) -> Result<TypeSpecification<'s>, ProtocolError> {
        if depth > traversal.maximum_depth {
            return Err(ProtocolError::LimitExceeded {
                resource: "MMS named-type resolution depth",
                limit: traversal.maximum_depth,
            });
        }
        traversal.budget.work(1)?;
        Ok(match specification {
            TypeSpecification::Named(name) => {
                let (identity, specification) = self
                    .definition(name)
                    .ok_or(ProtocolError::InvalidMms("named-type definition missing"))?;
                if traversal.active[..traversal.active_count].contains(&Some(identity)) {
                    return Err(ProtocolError::InvalidMms("cyclic named-type definitions"));
                }
                if traversal.active_count == traversal.active.len() {
                    return Err(ProtocolError::LimitExceeded {
                        resource: "MMS named-type alias path",
                        limit: traversal.active.len(),
                    });
                }
                traversal.active[traversal.active_count] = Some(identity);
                traversal.active_count += 1;
                let resolved = self.visit(specification, depth + 1, traversal);
                traversal.active_count -= 1;
                resolved?
            }
            TypeSpecification::Array {
                packed,
                elements,
                element,
            } => {
                let element = self.visit(element, depth + 1, traversal)?;
                TypeSpecification::Array {
                    packed: *packed,
                    elements: *elements,
                    element: traversal.budget.boxed(element)?,
                }
            }
            TypeSpecification::Structure { packed, components } => {
                let mut resolved = traversal.budget.vector(components.len())?;
                for component in components {
                    resolved.push(TypeComponent {
                        name: component.name.as_deref().map(Cow::Borrowed),
                        specification: self.visit(
                            &component.specification,
                            depth + 1,
                            traversal,
                        )?,
                    });
                }
                TypeSpecification::Structure {
                    packed: *packed,
                    components: resolved,
                }
            }
            TypeSpecification::Boolean => TypeSpecification::Boolean,
            TypeSpecification::BitString(size) => TypeSpecification::BitString(*size),
            TypeSpecification::Integer(width) => TypeSpecification::Integer(*width),
            TypeSpecification::Unsigned(width) => TypeSpecification::Unsigned(*width),
            TypeSpecification::FloatingPoint {
                format_width,
                exponent_width,
            } => TypeSpecification::FloatingPoint {
                format_width: *format_width,
                exponent_width: *exponent_width,
            },
            TypeSpecification::OctetString(size) => TypeSpecification::OctetString(*size),
            TypeSpecification::VisibleString(size) => TypeSpecification::VisibleString(*size),
            TypeSpecification::GeneralizedTime => TypeSpecification::GeneralizedTime,
            TypeSpecification::BinaryTime(date) => TypeSpecification::BinaryTime(*date),
            TypeSpecification::Bcd(width) => TypeSpecification::Bcd(*width),
            TypeSpecification::ObjectIdentifier => TypeSpecification::ObjectIdentifier,
            TypeSpecification::MmsString(size) => TypeSpecification::MmsString(*size),
            TypeSpecification::UtcTime => TypeSpecification::UtcTime,
        })
    }
}

/// Validate exact visible name fields without flattening their scopes.
fn validate_name(name: &ObjectName<'_>, budget: &mut DecodeBudget) -> Result<(), ProtocolError> {
    let (scope, domain, item) = identity(name);
    for name in iter::once(item).chain((scope == 1).then_some(domain)) {
        budget.work(name.len())?;
        if name.is_empty()
            || name.len() > 255
            || !name.is_ascii()
            || name.bytes().any(|byte| byte.is_ascii_control())
        {
            return Err(ProtocolError::InvalidMms("invalid named-type identity"));
        }
    }
    Ok(())
}

/// Scoped keys use separate fields; no separator-joined name can alias another scope.
fn identity<'a>(name: &'a ObjectName<'_>) -> (u8, &'a str, &'a str) {
    match name {
        ObjectName::Vmd(item) => (0, "", item),
        ObjectName::Domain { domain, item } => (1, domain, item),
        ObjectName::Association(item) => (2, "", item),
    }
}
