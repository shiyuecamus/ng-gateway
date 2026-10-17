//! Bounded owned MMS value models shared by confirmed Read, reports and GOOSE.
//! Application values, SDK identities, transports and clocks stay outside this model.

use crate::{
    error::ProtocolError,
    mms::{
        codec::TypeSpecification,
        data::{BinaryTime, Data, FloatingPoint},
    },
};
use std::{collections::HashSet, sync::Arc};

/// Construction policy for cumulative retained type descriptions.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Maximum type-tree recursion, with the root at depth zero.
    pub max_depth: usize,
    /// Maximum declared array length; the element schema is retained once.
    pub max_array_elements: u32,
    /// Aggregate logical allocation charge across all compiled roots.
    pub max_bytes: usize,
}

/// Borrowed semantic path step, independent of gateway configuration serialization.
pub enum Step<'a> {
    /// A named structure component, never a positional array offset.
    Component(&'a str),
    /// A concrete zero-based array position.
    Index(u32),
}

fn invalid(reason: &'static str) -> ProtocolError {
    ProtocolError::InvalidSchema {
        layer: "MMS value model",
        reason,
    }
}

#[derive(Debug, PartialEq, Eq)]
/// Owned supported type structure; provenance/edition qualification belongs to its caller.
pub enum Shape {
    /// Fixed cardinality and one shared element type.
    Array {
        /// Declared number of concrete array positions.
        count: usize,
        /// Repeated immutable element type, stored once.
        element: Box<Shape>,
    },
    /// Ordered named/anonymous slots; arrays never substitute for structures.
    Structure(Vec<(Option<Arc<str>>, Shape)>),
    /// Exact MMS boolean Data choice.
    Boolean,
    /// Signed fixed/maximum bit count from TypeSpecification.
    Bits(i32),
    /// Signed integer width in bits, admitted within 1..=128.
    Signed(u8),
    /// Unsigned integer width in bits, admitted within 1..=128.
    Unsigned(u8),
    /// Binary32 with the eight-bit exponent format.
    Float32,
    /// Binary64 with the eleven-bit exponent format.
    Float64,
    /// Signed fixed/maximum encoded octet count.
    Octets(i32),
    /// Signed fixed/maximum visible character count, identical to ASCII octet count.
    Visible(i32),
    /// Signed fixed/maximum Unicode scalar count for the supported UTF8String model.
    Utf8(i32),
    /// MMS TimeOfDay, with true selecting the six-octet dated form.
    BinaryTime(bool),
    /// Raw eight-octet IEC UTC-time value, including time-quality bits.
    Utc,
    /// Object identifier without an invented declaration length bound.
    Oid,
}
impl Shape {
    /// Compile a fully resolved description, retaining the cumulative allocation charge.
    /// Packed aggregates and unresolved named types remain explicit failures.
    pub fn compile(
        spec: &TypeSpecification<'_>,
        limits: Limits,
        charged: &mut usize,
    ) -> Result<Self, ProtocolError> {
        if limits.max_depth > 64 || limits.max_bytes == 0 {
            return Err(ProtocolError::InvalidConfiguration(
                "MMS owned type model limits",
            ));
        }
        Self::build(spec, limits, charged, 0)
    }
    fn build(
        spec: &TypeSpecification<'_>,
        limits: Limits,
        charged: &mut usize,
        depth: usize,
    ) -> Result<Self, ProtocolError> {
        if depth > limits.max_depth {
            return Err(ProtocolError::LimitExceeded {
                resource: "MMS type model depth",
                limit: limits.max_depth,
            });
        }
        charge(charged, std::mem::size_of::<Shape>(), limits.max_bytes)?;
        Ok(match spec {
            TypeSpecification::Array { elements, .. } if *elements > limits.max_array_elements => {
                return Err(ProtocolError::LimitExceeded {
                    resource: "MMS type model array cardinality",
                    limit: limits.max_array_elements as usize,
                });
            }
            TypeSpecification::Array {
                packed: false,
                elements,
                element,
            } => Self::Array {
                count: usize::try_from(*elements).map_err(|_| invalid("array size overflow"))?,
                element: Box::new(Self::build(element, limits, charged, depth + 1)?),
            },
            TypeSpecification::Structure {
                packed: false,
                components,
            } => {
                charge(
                    charged,
                    components
                        .len()
                        .checked_mul(std::mem::size_of::<(Option<Arc<str>>, Shape)>() + 32)
                        .ok_or_else(|| invalid("schema allocation overflow"))?,
                    limits.max_bytes,
                )?;
                let mut fields: Vec<(Option<Arc<str>>, Shape)> = Vec::new();
                fields
                    .try_reserve_exact(components.len())
                    .map_err(|_| ProtocolError::AllocationFailed)?;
                let mut seen = HashSet::<&str>::new();
                seen.try_reserve(components.len())
                    .map_err(|_| ProtocolError::AllocationFailed)?;
                for component in components {
                    if let Some(name) = &component.name {
                        if name.is_empty() || name.len() > 255 || !name.is_ascii() {
                            return Err(invalid("type component name violates identifier policy"));
                        }
                        charge(charged, name.len(), limits.max_bytes)?;
                        if !seen.insert(name.as_ref()) {
                            return Err(invalid(
                                "Remote structure contains duplicate component names",
                            ));
                        }
                    }
                    let name = component
                        .name
                        .as_ref()
                        .map(|name| Arc::<str>::from(name.as_ref()));
                    fields.push((
                        name,
                        Self::build(&component.specification, limits, charged, depth + 1)?,
                    ));
                }
                Self::Structure(fields)
            }
            TypeSpecification::Boolean => Self::Boolean,
            TypeSpecification::BitString(size) => Self::Bits(*size),
            TypeSpecification::Integer(bits @ 1..=128) => Self::Signed(*bits),
            TypeSpecification::Unsigned(bits @ 1..=128) => Self::Unsigned(*bits),
            TypeSpecification::FloatingPoint {
                format_width: 32,
                exponent_width: 8,
            } => Self::Float32,
            TypeSpecification::FloatingPoint {
                format_width: 64,
                exponent_width: 11,
            } => Self::Float64,
            TypeSpecification::OctetString(size) => Self::Octets(*size),
            TypeSpecification::VisibleString(size) => Self::Visible(*size),
            TypeSpecification::MmsString(size) => Self::Utf8(*size),
            TypeSpecification::BinaryTime(date) => Self::BinaryTime(*date),
            TypeSpecification::UtcTime => Self::Utc,
            TypeSpecification::ObjectIdentifier => Self::Oid,
            TypeSpecification::Array { packed: true, .. }
            | TypeSpecification::Structure { packed: true, .. } => {
                return Err(ProtocolError::UnsupportedValueModel("packed aggregate"))
            }
            TypeSpecification::Named(_) => {
                return Err(ProtocolError::UnsupportedValueModel(
                    "unresolved named type",
                ))
            }
            TypeSpecification::Integer(0) | TypeSpecification::Unsigned(0) => {
                return Err(invalid("zero integer width"))
            }
            _ => {
                return Err(ProtocolError::UnsupportedValueModel(
                    "primitive representation",
                ))
            }
        })
    }
    /// Upper estimate for primitive scalar BER inside the compiled containers.
    /// Constructed scalar encodings and negotiated frame limits are separate.
    /// Unconstrained OIDs and overflowing composites have no declaration bound.
    /// BER integers include a possible positive sign octet.
    pub fn maximum_primitive_data_bytes(&self) -> Option<usize> {
        let content = match self {
            Self::Array { count, element } => element
                .maximum_primitive_data_bytes()?
                .checked_mul(*count)?,
            Self::Structure(fields) => fields.iter().try_fold(0usize, |sum, (_, field)| {
                sum.checked_add(field.maximum_primitive_data_bytes()?)
            })?,
            Self::Boolean => 1,
            Self::Bits(size) => usize::try_from(size.unsigned_abs())
                .ok()?
                .checked_add(7)?
                .checked_div(8)?
                .checked_add(1)?,
            Self::Signed(bits) | Self::Unsigned(bits) => usize::from(*bits).div_ceil(8) + 1,
            Self::Float32 => 5,
            Self::Float64 => 9,
            Self::Octets(size) | Self::Visible(size) => {
                usize::try_from(size.unsigned_abs()).ok()?
            }
            Self::Utf8(size) => usize::try_from(size.unsigned_abs()).ok()?.checked_mul(4)?,
            Self::BinaryTime(date) => {
                if *date {
                    6
                } else {
                    4
                }
            }
            Self::Utc => 8,
            Self::Oid => return None,
        };
        content.checked_add(6)
    }
    /// Resolve a compiled immutable type cursor without allocating on report ingress.
    pub fn at(&self, path: &[usize]) -> Result<&Self, ProtocolError> {
        let mut shape = self;
        for index in path {
            shape = match shape {
                Self::Array { count, element } if index < count => element,
                Self::Structure(fields) => {
                    &fields
                        .get(*index)
                        .ok_or_else(|| invalid("compiled member type cursor is out of range"))?
                        .1
                }
                _ => {
                    return Err(invalid(
                        "compiled member type cursor no longer selects a container",
                    ))
                }
            };
        }
        Ok(shape)
    }

    /// Resolve borrowed semantic steps into a reusable numeric cursor.
    /// Callers charge cursor retention separately from the shared type description.
    pub fn path<'a>(
        &self,
        path: impl ExactSizeIterator<Item = Step<'a>>,
    ) -> Result<(Vec<usize>, &Self), ProtocolError> {
        let mut shape = self;
        let mut indices = Vec::new();
        indices
            .try_reserve_exact(path.len())
            .map_err(|_| ProtocolError::AllocationFailed)?;
        for step in path {
            match (shape, step) {
                (Self::Structure(fields), Step::Component(name)) => {
                    let (index, (_, child)) = fields
                        .iter()
                        .enumerate()
                        .find(|(_, (actual, _))| actual.as_deref() == Some(name))
                        .ok_or_else(|| invalid("type structure has no requested component"))?;
                    indices.push(index);
                    shape = child;
                }
                (Self::Array { count, element }, Step::Index(index)) => {
                    let index =
                        usize::try_from(index).map_err(|_| invalid("array index overflow"))?;
                    if index >= *count {
                        return Err(invalid("Array path index exceeds actual TypeSpecification"));
                    }
                    indices.push(index);
                    shape = element;
                }
                _ => {
                    return Err(invalid(
                        "Point traversal differs from actual array/structure type",
                    ))
                }
            }
        }
        Ok((indices, shape))
    }
    /// Validate the entire returned root, including siblings of selected leaves.
    pub fn validate(&self, value: &Data<'_>) -> Result<(), ProtocolError> {
        let valid = match (self, value) {
            (Self::Array { count, element }, Data::Array(items)) if *count == items.len() => {
                for item in items {
                    element.validate(item)?;
                }
                true
            }
            (Self::Structure(fields), Data::Structure(items)) if fields.len() == items.len() => {
                for ((_, shape), item) in fields.iter().zip(items) {
                    shape.validate(item)?;
                }
                true
            }
            (Self::Boolean, Data::Boolean(_)) => true,
            (Self::Bits(size), Data::BitString(bits)) => length_valid(*size, bits.as_bits()?.len()),
            (Self::Signed(bits @ 1..=128), Data::Integer(value)) => {
                *bits == 128
                    || (*value >= -(1_i128 << (*bits - 1)) && *value < (1_i128 << (*bits - 1)))
            }
            (Self::Unsigned(bits @ 1..=128), Data::Unsigned(value)) => {
                *bits == 128 || *value < (1_u128 << *bits)
            }
            (Self::Float32, Data::Float(FloatingPoint::Binary32(_)))
            | (Self::Float64, Data::Float(FloatingPoint::Binary64(_))) => true,
            (Self::Octets(size), Data::OctetString(value)) => length_valid(*size, value.len()),
            (Self::Visible(size), Data::VisibleString(value)) => {
                length_valid(*size, value.len())
                    && value.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
            }
            (Self::Utf8(size), Data::MmsString(value)) => {
                length_valid(*size, value.chars().count())
            }
            (Self::BinaryTime(false), Data::BinaryTime(BinaryTime::TimeOnly(_)))
            | (Self::BinaryTime(true), Data::BinaryTime(BinaryTime::TimeAndDate(_)))
            | (Self::Utc, Data::UtcTime(_))
            | (Self::Oid, Data::ObjectIdentifier(_)) => true,
            _ => false,
        };
        if valid {
            Ok(())
        } else {
            Err(invalid("data differs from compiled TypeSpecification"))
        }
    }
    /// Semantic scalar/container name used in diagnostics without formatting values.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Array { .. } => "array",
            Self::Structure(_) => "structure",
            Self::Boolean => "boolean",
            Self::Bits(_) => "bit string",
            Self::Signed(_) => "signed integer",
            Self::Unsigned(_) => "unsigned integer",
            Self::Float32 => "binary32",
            Self::Float64 => "binary64",
            Self::Octets(_) => "octet string",
            Self::Visible(_) => "visible string",
            Self::Utf8(_) => "MMS string",
            Self::BinaryTime(_) => "binary time",
            Self::Utc => "UTC time",
            Self::Oid => "object identifier",
        }
    }
}

fn charge(used: &mut usize, bytes: usize, limit: usize) -> Result<(), ProtocolError> {
    let next = used
        .checked_add(bytes)
        .ok_or(ProtocolError::LimitExceeded {
            resource: "MMS type model bytes",
            limit,
        })?;
    if next > limit {
        return Err(ProtocolError::LimitExceeded {
            resource: "MMS type model bytes",
            limit,
        });
    }
    *used = next;
    Ok(())
}
fn length_valid(size: i32, actual: usize) -> bool {
    match size.cmp(&0) {
        std::cmp::Ordering::Equal => actual == 0,
        std::cmp::Ordering::Greater => u32::try_from(actual).ok() == Some(size.unsigned_abs()),
        std::cmp::Ordering::Less => {
            u32::try_from(actual).is_ok_and(|value| value <= size.unsigned_abs())
        }
    }
}
