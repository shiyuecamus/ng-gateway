//! Bounded ingestion failures; callers decide how to expose diagnostics.

/// XML, declaration, reference or resource failure; no partial model is returned.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The configured stack bound is outside the implemented safe range.
    #[error("invalid SCL limits: {0}")]
    InvalidLimits(&'static str),
    /// A caller-supplied quota would be exceeded.
    #[error("SCL {resource} exceeds limit {limit}")]
    LimitExceeded {
        resource: &'static str,
        limit: usize,
    },
    /// Allocation failed after resource admission.
    #[error("SCL allocation failed")]
    AllocationFailed,
    /// Raw XML syntax, character or namespace validation failed.
    #[error("invalid XML at byte {offset}: {reason}")]
    Xml { offset: usize, reason: &'static str },
    /// A recognized declaration violates SCL semantics.
    #[error("invalid SCL declaration at byte {offset}: {reason}")]
    Invalid { offset: usize, reason: &'static str },
    /// A required declaration is absent.
    #[error("missing SCL {field} at byte {offset}")]
    Missing { offset: usize, field: &'static str },
    /// A valid but currently unimplemented feature must not be silently omitted.
    #[error("unsupported SCL {feature} at byte {offset}")]
    Unsupported {
        offset: usize,
        feature: &'static str,
    },
    /// Two declarations compete for the same identity.
    #[error("duplicate SCL {kind} {name} at byte {offset}")]
    Duplicate {
        offset: usize,
        kind: &'static str,
        name: Box<str>,
    },
    /// A reference cannot resolve to its required target kind.
    #[error("unresolved SCL {kind} {name} at byte {offset}")]
    Unresolved {
        offset: usize,
        kind: &'static str,
        name: Box<str>,
    },
    /// Template or access-point references contain a cycle.
    #[error("cyclic SCL {kind} reference at byte {offset}")]
    Cycle { offset: usize, kind: &'static str },
}

impl From<crate::xml::Error> for Error {
    /// Attach SCL resource/semantic context at its real XML adaptation boundary.
    fn from(error: crate::xml::Error) -> Self {
        match error {
            crate::xml::Error::InvalidLimits(reason) => Self::InvalidLimits(reason),
            crate::xml::Error::LimitExceeded { resource, limit } => {
                Self::LimitExceeded { resource, limit }
            }
            crate::xml::Error::AllocationFailed => Self::AllocationFailed,
            crate::xml::Error::Cancelled => Self::Invalid {
                offset: 0,
                reason: "XML caller authority expired",
            },
            crate::xml::Error::Xml { offset, reason } => Self::Xml { offset, reason },
            crate::xml::Error::Invalid { offset, reason } => Self::Invalid { offset, reason },
            crate::xml::Error::Unsupported { offset, feature } => {
                Self::Unsupported { offset, feature }
            }
            crate::xml::Error::Duplicate { offset, kind, name } => {
                Self::Duplicate { offset, kind, name }
            }
        }
    }
}

/// SCL declaration errors belong to SCL semantics rather than the XML tokenizer.
pub(super) trait SclNode {
    /// Require a nonempty SCL attribute without interpreting foreign attributes.
    fn required(&self, name: &'static str) -> Result<&str, Error>;
    /// Report a concrete SCL declaration invariant at its original byte offset.
    fn invalid(&self, reason: &'static str) -> Error;
    /// Reject unsupported SCL semantics instead of silently omitting them.
    fn unsupported(&self, feature: &'static str) -> Error;
}

impl SclNode for crate::xml::Node<'_> {
    fn required(&self, name: &'static str) -> Result<&str, Error> {
        self.attribute(name)
            .filter(|value| !value.is_empty())
            .ok_or(Error::Missing {
                offset: self.offset,
                field: name,
            })
    }
    fn invalid(&self, reason: &'static str) -> Error {
        Error::Invalid {
            offset: self.offset,
            reason,
        }
    }
    fn unsupported(&self, feature: &'static str) -> Error {
        Error::Unsupported {
            offset: self.offset,
            feature,
        }
    }
}

pub(super) fn check(value: usize, limit: usize, resource: &'static str) -> Result<(), Error> {
    if value > limit {
        Err(Error::LimitExceeded { resource, limit })
    } else {
        Ok(())
    }
}

pub(super) fn add(
    used: &mut usize,
    amount: usize,
    limit: usize,
    resource: &'static str,
) -> Result<(), Error> {
    let next = used
        .checked_add(amount)
        .ok_or(Error::LimitExceeded { resource, limit })?;
    check(next, limit, resource)?;
    *used = next;
    Ok(())
}
