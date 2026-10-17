//! Instance namespace references keep publication coordinates separate from NSD component pins.

pub mod effective;
pub mod observed;

use super::{ComponentIdentity, Definition, Error};
use crate::engineering::{namespace::Origin, DeclaredValue};

/// Borrowed NamespaceID:VersionRevision syntax from IEC 61850-7-1:2011 clause 13.3.2.
/// The name carries no component release/stage and cannot prove a device edition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Name<'value> {
    /// Exact namespace identifier; no whitespace, case or punctuation aliases are generated.
    pub id: &'value str,
    /// Explicit four-digit publication year, independently of a component release.
    pub year: u16,
    /// Explicit revision; a year-only reference never invents the NSD schema's A default.
    pub revision: Option<char>,
    /// Original (Tr) marker, distinct from the identifier and runtime support.
    pub transitional: bool,
}

impl<'value> TryFrom<&'value str> for Name<'value> {
    type Error = Error;

    /// Parse the inspected name syntax without normalization or an edition-dependent default.
    fn try_from(value: &'value str) -> Result<Self, Error> {
        if value.is_empty()
            || value.len() > 255
            || !value.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
        {
            return Err(Error::Invalid {
                offset: 0,
                reason: "instance namespace name is empty, non-visible or unbounded",
            });
        }
        let (transitional, value) = match value.strip_prefix("(Tr) ") {
            Some(name) => (true, name),
            None => (false, value),
        };
        let (id, publication) = value.rsplit_once(':').ok_or(Error::Unsupported {
            offset: 0,
            feature: "instance namespace lacks NamespaceID:VersionRevision syntax",
        })?;
        if id.is_empty() || id.starts_with(' ') || id.ends_with(' ') {
            return Err(Error::Invalid {
                offset: 0,
                reason: "instance namespace identifier is empty or padded",
            });
        }
        let bytes = publication.as_bytes();
        if !matches!(bytes.len(), 4 | 5) || !bytes[..4].iter().all(u8::is_ascii_digit) {
            return Err(Error::Unsupported {
                offset: 0,
                feature: "instance namespace publication syntax",
            });
        }
        let revision = match bytes.get(4) {
            Some(byte) if byte.is_ascii_uppercase() => Some(char::from(*byte)),
            Some(_) => {
                return Err(Error::Unsupported {
                    offset: 0,
                    feature: "instance namespace revision syntax",
                })
            }
            None => None,
        };
        let year = publication[..4]
            .parse::<u16>()
            .map_err(|_| Error::Invalid {
                offset: 0,
                reason: "instance namespace publication year",
            })?;
        Ok(Self {
            id,
            year,
            revision,
            transitional,
        })
    }
}

/// Exact admitted data-component binding, not an implicit choice of the newest release.
#[derive(Clone, Copy)]
pub enum Binding<'original> {
    /// Exactly pinned original supplies these namespace coordinates.
    Matched(&'original ComponentIdentity),
    /// The original name does not establish a revision; profile/default evidence remains required.
    UnspecifiedRevision,
    /// No admitted data original supplies the exact reference coordinates.
    Missing,
}

/// The declaration hierarchy is explicitly selected from an inspected publication.
#[derive(Clone, Copy)]
pub enum Rules {
    /// IEC 61850-7-1:2011 clauses 13.3-13.4; no device edition is inferred from SCL.
    Iec71Edition2,
}

/// Original namespace value owner survives inheritance to another declaration level.
#[derive(Clone, Copy)]
pub enum Level {
    /// Original LLN0 nameplate base value.
    LogicalDevice,
    /// Original LN nameplate override.
    LogicalNode,
    /// Original DATA namespace override.
    Data,
    /// Original CDC namespace override.
    Cdc,
}

/// A missing fact never acquires a namespace default or a native capability.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unknown {
    /// Complete declaration has no base value; no edition default was qualified.
    MissingBase,
    /// Declared attribute exists but no value was established.
    UnspecifiedValue,
    /// MMS type evidence has not read this namespace value.
    Unobserved,
    /// Values depend on an unselected setting group.
    SettingGroup,
    /// The original namespace name did not establish its revision.
    UnspecifiedRevision,
    /// No exact pinned data original matches the reference.
    MissingOriginal,
    /// The declaration did not establish its LN class or CDC identity.
    MissingType,
    /// The actual original definition is absent from the selected imported category.
    MissingDefinition,
}

/// Exact declaration value provenance, independently of actual MMS namespace reads.
#[derive(Clone, Copy)]
pub struct Value<'declaration> {
    /// Unmodified original namespace value.
    pub declaration: &'declaration DeclaredValue,
    /// Original template or concrete DAI owner.
    pub origin: Origin<'declaration>,
    /// Actual declaring level, preserved across inheritance.
    pub level: Level,
}

/// Bound originals and unresolved declarations are different outcomes.
#[derive(Clone, Copy)]
pub enum State<'declaration, 'original> {
    /// Exact namespace coordinates bind one admitted original; source value remains retained.
    Matched {
        component: &'original ComponentIdentity,
        value: Value<'declaration>,
    },
    /// No default or newer release is guessed; original unresolved value remains inspectable.
    Unknown {
        reason: Unknown,
        value: Option<Value<'declaration>>,
    },
    /// CDC default is established by an actual imported original definition, not dataNs copying.
    Definition(Definition<'original>),
}

/// Declaration namespace and type ownership only; presence/profile/native authority stays separate.
pub struct Declarations<'declaration, 'original> {
    /// Bound LD base namespace or unresolved original value.
    pub ld: State<'declaration, 'original>,
    /// Bound effective LN namespace, separately from its class definition.
    pub ln: State<'declaration, 'original>,
    /// Bound effective DATA namespace, separately from member conformance.
    pub data: State<'declaration, 'original>,
    /// CDC namespace or actual imported CDC definition owner.
    pub cdc: State<'declaration, 'original>,
    /// Actual imported original LN definition when the identity is established.
    pub logical_node_definition: Option<Definition<'original>>,
    /// Actual imported original CDC definition when the identity is established.
    pub cdc_definition: Option<Definition<'original>>,
}
