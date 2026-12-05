//! Explicit inspected SCSM applicability, independent of SCL format and namespace coordinates.

use std::iter;
/// Mapping facts remain representation evidence, not service capability or reference-target proof.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rules {
    /// IEC 61850-8-1:2011 Edition 2.0, including clauses 8.1.3.2.1-8.1.3.2.3.
    Iec81Edition2,
}

/// Two normative reference syntaxes share the wire type but never delimiter interpretation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Syntax {
    /// ORG and Tracking data attributes carry ACSI object references.
    Acsi,
    /// Control-block attributes carry scoped MMS object references.
    Mms,
}

/// SCL IED-relative references and configured online references have separate provenance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// Exact SCL declaration may refer to a declared ldInst via @.
    Declaration,
    /// Configured wire values retain their absolute MMS/ACSI scope.
    Observation,
}

/// Explicit context prevents treating a string as a mapping or source-role authority.
pub struct Input<'value> {
    /// Inspected applicable SCSM publication.
    pub rules: Rules,
    /// Independently established semantic owner context.
    pub syntax: Syntax,
    /// Immutable declaration or captured online value origin.
    pub origin: Origin,
    /// Original value, borrowed without normalization or delimiter conversion.
    pub value: &'value str,
}

/// Invalid syntax never yields a partial reference or a silently normalized alias.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// The complete reference exceeds its publication-specific wire bound.
    #[error("object reference exceeds its mapped byte bound")]
    Length,
    /// A name or exact delimiter structure is invalid for this semantic context.
    #[error("object reference has invalid names or syntax")]
    Syntax,
    /// An array selector is empty, signed, nested incorrectly or exceeds u32.
    #[error("object reference array index is invalid")]
    Index,
}

/// Borrowed original structure; lexical validity alone grants no target or runtime authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reference<'value> {
    target: Target<'value>,
    original: &'value str,
}

/// Immutable scope information extracted from one validated original value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target<'value> {
    /// The normative NULL ObjectReference retains its original empty string.
    Null,
    /// Absolute ACSI LD reference, optionally continuing into an LN and descendants.
    Acsi {
        domain: &'value str,
        logical_node: Option<&'value str>,
        path: &'value str,
    },
    /// Exact SCL IED-relative ldInst, independently resolved through its declaration owner.
    IedRelative {
        instance: &'value str,
        logical_node: Option<&'value str>,
        path: &'value str,
    },
    /// Server-specific ACSI instance path, outside all logical devices.
    AcsiServer { path: &'value str },
    /// TPAA-specific ACSI instance path preserves the normative @/ prefix.
    AcsiAssociation { path: &'value str },
    /// A control-block field references one exact domain-specific MMS item.
    MmsDomain {
        domain: &'value str,
        item: &'value str,
    },
    /// A control-block field references one exact AA-specific MMS item.
    MmsAssociation { item: &'value str },
    /// A control-block field references one exact VMD-specific MMS item.
    MmsVmd { item: &'value str },
}

impl<'value> Reference<'value> {
    /// Borrow the parsed scope without exposing a reference mutator.
    pub fn target(&self) -> Target<'value> {
        self.target
    }
    /// The unchanged original preserves reference spelling and positional lexemes for diagnostics.
    pub fn original(&self) -> &'value str {
        self.original
    }
    /// Traverse validated ACSI descendants without allocating or flattening positional axes.
    pub fn components(&self) -> impl Iterator<Item = Component<'value>> + 'value {
        let path = match self.target {
            Target::Acsi { path, .. }
            | Target::IedRelative { path, .. }
            | Target::AcsiServer { path }
            | Target::AcsiAssociation { path } => path,
            _ => "",
        };
        path.split('.').filter(|part| !part.is_empty()).map(|part| {
            let split = part.find('(').unwrap_or(part.len());
            let (name, selectors) = part.split_at(split);
            Component { name, selectors }
        })
    }
}

impl<'value> TryFrom<Input<'value>> for Reference<'value> {
    type Error = Error;
    fn try_from(input: Input<'value>) -> Result<Self, Self::Error> {
        let maximum = match input.rules {
            Rules::Iec81Edition2 => 129,
        };
        let value = input.value;
        if value.len() > maximum {
            return Err(Error::Length);
        }
        if value.is_empty() {
            return Ok(Self {
                target: Target::Null,
                original: value,
            });
        }
        if !value.is_ascii() {
            return Err(Error::Syntax);
        }
        match input.syntax {
            Syntax::Mms => {
                if let Some(item) = value.strip_prefix('@') {
                    mms_name(item)?;
                    return Ok(Self {
                        target: Target::MmsAssociation { item },
                        original: value,
                    });
                }
                let (domain, item) = value.split_once('/').ok_or(Error::Syntax)?;
                mms_name(item)?;
                if domain.is_empty() {
                    Ok(Self {
                        target: Target::MmsVmd { item },
                        original: value,
                    })
                } else {
                    mms_name(domain)?;
                    Ok(Self {
                        target: Target::MmsDomain { domain, item },
                        original: value,
                    })
                }
            }
            Syntax::Acsi => {
                if let Some(path) = value.strip_prefix("@/").or_else(|| value.strip_prefix('/')) {
                    if path.is_empty() {
                        return Err(Error::Syntax);
                    }
                    if path.len() > 64 {
                        return Err(Error::Length);
                    }
                    for part in path.split('.') {
                        Component::try_from(part)?;
                    }
                    return Ok(Self {
                        original: value,
                        target: if value.starts_with("@/") {
                            Target::AcsiAssociation { path }
                        } else {
                            Target::AcsiServer { path }
                        },
                    });
                }
                let (domain, rest) = value
                    .split_once('/')
                    .map_or((value, None), |(domain, rest)| (domain, Some(rest)));
                let relative = domain.strip_prefix('@');
                if relative.is_some() && input.origin != Origin::Declaration {
                    return Err(Error::Syntax);
                }
                if let Some(instance) = relative {
                    identifier(instance)?;
                    if !instance
                        .as_bytes()
                        .first()
                        .is_some_and(u8::is_ascii_alphanumeric)
                    {
                        return Err(Error::Syntax);
                    }
                } else {
                    name(domain)?;
                }
                let (logical_node, path) = match rest {
                    None => (None, ""),
                    Some(rest) => {
                        if rest.len() > 64 {
                            return Err(Error::Length);
                        }
                        let (node, path) = rest.split_once('.').unwrap_or((rest, ""));
                        name(node)?;
                        // The four-character LN class is additional to prefix + instance <= 12.
                        if node.len() > 16 {
                            return Err(Error::Length);
                        }
                        if rest.contains('.') && path.is_empty() {
                            return Err(Error::Syntax);
                        }
                        if !path.is_empty() {
                            for part in path.split('.') {
                                Component::try_from(part)?;
                            }
                        }
                        (Some(node), path)
                    }
                };
                Ok(Self {
                    original: value,
                    target: match relative {
                        Some(instance) => Target::IedRelative {
                            instance,
                            logical_node,
                            path,
                        },
                        None => Target::Acsi {
                            domain,
                            logical_node,
                            path,
                        },
                    },
                })
            }
        }
    }
}

fn name(value: &str) -> Result<(), Error> {
    identifier(value)?;
    if !value
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphabetic)
    {
        Err(Error::Syntax)
    } else {
        Ok(())
    }
}

fn identifier(value: &str) -> Result<(), Error> {
    if value.is_empty()
        || value.len() > 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        Err(Error::Syntax)
    } else {
        Ok(())
    }
}
fn mms_name(value: &str) -> Result<(), Error> {
    if value.is_empty()
        || value.len() > 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$'))
    {
        Err(Error::Syntax)
    } else {
        Ok(())
    }
}

/// One borrowed ACSI descendant preserves each anonymous axis without allocating a path tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Component<'value> {
    /// Exact name before any positional selector.
    name: &'value str,
    selectors: &'value str,
}
impl<'value> TryFrom<&'value str> for Component<'value> {
    type Error = Error;
    fn try_from(value: &'value str) -> Result<Self, Error> {
        let split = value.find('(').unwrap_or(value.len());
        let (field, selectors) = value.split_at(split);
        name(field)?;
        let mut rest = selectors;
        while !rest.is_empty() {
            let selected = rest.strip_prefix('(').ok_or(Error::Index)?;
            let (index, remaining) = selected.split_once(')').ok_or(Error::Index)?;
            if index.is_empty()
                || !index.bytes().all(|byte| byte.is_ascii_digit())
                || index.parse::<u32>().is_err()
            {
                return Err(Error::Index);
            }
            rest = remaining;
        }
        Ok(Self {
            name: field,
            selectors,
        })
    }
}
impl<'value> Component<'value> {
    /// Exact original component name.
    pub fn name(&self) -> &'value str {
        self.name
    }
    /// Exact validated indices, in original outer-to-inner order, without a heap allocation.
    pub fn indices(self) -> impl Iterator<Item = u32> + 'value {
        let mut rest = self.selectors;
        iter::from_fn(move || {
            let selected = rest.strip_prefix('(')?;
            let (index, remaining) = selected.split_once(')')?;
            rest = remaining;
            index.parse().ok()
        })
    }
}
