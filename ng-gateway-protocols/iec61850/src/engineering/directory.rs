//! Exact native directory pagination evidence, without transports or a caller completion flag.

use super::{work::Work, FunctionalConstraint};
use crate::error::ProtocolError;
use std::{collections::BTreeSet, mem::size_of};

/// An actual page retains both the request position and the response continuation.
pub struct Page<'page, 'name> {
    /// Exact continuation sent in this captured GetNameList request.
    pub requested_after: Option<&'name str>,
    /// Original returned names, without normalization or inferred roots.
    pub names: &'page [&'name str],
    /// Original moreFollows bit.
    pub more_follows: bool,
    /// Exact captured continuation derived from the original response.
    pub continue_after: Option<&'name str>,
}

/// One exact top-level FC object root; child suffixes remain independently inspectable.
#[derive(Clone, Copy)]
pub struct Root<'name> {
    /// Exact case-sensitive LN name.
    pub logical_node: &'name str,
    /// Supported data FC, distinct from RCB and other service directories.
    pub functional_constraint: FunctionalConstraint,
    /// Exact DO root before any native child suffix.
    pub object: &'name str,
}

/// A native directory name may be a prefix, a supported FCD or an independently scoped service.
#[derive(Clone, Copy)]
pub enum Name<'name> {
    Prefix,
    Fcd(Root<'name>),
    Other,
}

impl<'name> TryFrom<&'name str> for Name<'name> {
    type Error = ProtocolError;

    fn try_from(value: &'name str) -> Result<Self, Self::Error> {
        if value.is_empty()
            || value.len() > 255
            || !value.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
        {
            return Err(ProtocolError::InvalidValue(
                "native variable directory name",
            ));
        }
        let mut parts = value.split('$');
        let logical_node = parts
            .next()
            .ok_or(ProtocolError::InvalidValue("native variable LN"))?;
        let Some(fc) = parts.next() else {
            return Ok(Self::Prefix);
        };
        let Some(object) = parts.next() else {
            return Ok(Self::Prefix);
        };
        let Ok(functional_constraint) = fc.parse::<FunctionalConstraint>() else {
            return Ok(Self::Other);
        };
        for identifier in [logical_node, object] {
            if !identifier
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                || identifier.is_empty()
            {
                return Err(ProtocolError::InvalidValue("native FCD root identifier"));
            }
        }
        Ok(Self::Fcd(Root {
            logical_node,
            functional_constraint,
            object,
        }))
    }
}

/// One bounded stream owns continuation, ordering and duplicate checks until its actual final page.
pub struct Stream<'name> {
    expected_after: Option<&'name str>,
    started: bool,
    complete: bool,
    valid: bool,
    last: Option<&'name str>,
    names: BTreeSet<&'name str>,
    reserved_bytes: usize,
    maximum_bytes: usize,
    maximum_names: usize,
}

impl<'name> Stream<'name> {
    /// Admit an exact directory stream before inspecting any captured page.
    pub fn new(maximum_names: usize, maximum_bytes: usize) -> Result<Self, ProtocolError> {
        if maximum_names == 0 || maximum_bytes < size_of::<Self>() {
            return Err(ProtocolError::InvalidConfiguration(
                "native directory evidence bounds",
            ));
        }
        Ok(Self {
            expected_after: None,
            started: false,
            complete: false,
            valid: true,
            last: None,
            names: BTreeSet::new(),
            reserved_bytes: size_of::<Self>(),
            maximum_bytes,
            maximum_names,
        })
    }

    /// Every raw page must advance the one original continuation; no partial stream can close itself.
    pub fn accept(
        &mut self,
        page: Page<'_, 'name>,
        work: &mut Work<'_>,
    ) -> Result<(), ProtocolError> {
        if !self.valid {
            return Err(ProtocolError::InvalidValue(
                "native directory stream was rejected",
            ));
        }
        self.valid = false;
        work.visit(1)?;
        if self.complete || page.requested_after != self.expected_after {
            return Err(ProtocolError::InvalidValue(
                "native directory page continuation",
            ));
        }
        for name in page.names {
            work.visit(
                name.len()
                    .saturating_mul((usize::BITS - self.names.len().leading_zeros()) as usize + 2),
            )?;
            if name.is_empty()
                || name.len() > 255
                || !name.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
                || self.last.is_some_and(|last| *name <= last)
            {
                return Err(ProtocolError::InvalidValue(
                    "native directory order or identifier",
                ));
            }
            if self.names.len() >= self.maximum_names {
                return Err(ProtocolError::LimitExceeded {
                    resource: "native directory names",
                    limit: self.maximum_names,
                });
            }
            let charge = size_of::<&str>() + 64;
            self.reserved_bytes = self
                .reserved_bytes
                .checked_add(charge)
                .filter(|bytes| *bytes <= self.maximum_bytes)
                .ok_or(ProtocolError::LimitExceeded {
                    resource: "native directory index bytes",
                    limit: self.maximum_bytes,
                })?;
            if !self.names.insert(name) {
                return Err(ProtocolError::InvalidValue(
                    "native directory duplicate name",
                ));
            }
            self.last = Some(name);
        }
        if page.more_follows {
            if page.names.is_empty()
                || page.continue_after != page.names.last().copied()
                || page.continue_after == self.expected_after
            {
                return Err(ProtocolError::InvalidValue(
                    "native directory non-progressing page",
                ));
            }
            self.expected_after = page.continue_after;
        } else {
            if page.continue_after.is_some() {
                return Err(ProtocolError::InvalidValue(
                    "final native directory has continuation",
                ));
            }
            self.complete = true;
        }
        self.started = true;
        work.finish()?;
        self.valid = true;
        Ok(())
    }

    /// Only an actual terminal page establishes complete discovery.
    pub fn finish(&self, work: &mut Work<'_>) -> Result<(), ProtocolError> {
        work.visit(1)?;
        if !self.valid || !self.started || !self.complete {
            return Err(ProtocolError::InvalidValue(
                "native directory stream is incomplete",
            ));
        }
        work.finish()
    }

    /// Complete raw names remain borrowed from the retained capture archive.
    pub fn names(&self) -> impl Iterator<Item = &'name str> + '_ {
        self.names.iter().copied()
    }

    /// Exact admitted name cardinality, without exposing a mutable index.
    pub fn len(&self) -> usize {
        self.names.len()
    }

    /// A completed empty directory remains actual absence evidence.
    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// Full stream/index reservation participates in the joined caller's byte envelope.
    pub fn reserved_bytes(&self) -> usize {
        self.reserved_bytes
    }
}
