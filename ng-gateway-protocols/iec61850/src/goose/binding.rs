//! Exact configured source/model matching, independent of counter freshness or authentication.
//!
//! A caller must first qualify the applicable mapping/profile and assign a source
//! domain. Matching raw flag patterns here does not infer an IEC edition, receiver
//! Behaviour, simulation semantics, or permission to publish a Current sample.

use crate::{
    error::ProtocolError,
    goose::wire::{EthernetHeader, Frame, Header, Vlan},
    mms::{data::Data, model::Shape},
};
use std::{collections::HashSet, mem::size_of, sync::Arc};

/// Construction bounds cover every complete type, including unprojected siblings.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Maximum type recursion with each member root at depth zero.
    pub max_depth: usize,
    /// Cumulative compact type nodes across all ordered members.
    pub max_nodes: usize,
    /// Complete retained identity/type storage and bounded validation scratch.
    pub max_bytes: usize,
}

/// Trusted immutable source declaration; members remain positional, including duplicates.
pub struct Declaration {
    /// Exact source/destination and full tag identity expected on this capture interface.
    pub ethernet: EthernetHeader,
    /// Exact ordinary APPID and supported Reserved1/Reserved2 pattern.
    pub header: Header,
    /// Exact gocbRef; no name normalization or suffix matching.
    pub control_block_reference: Arc<str>,
    /// Exact datSet reference, independent of gocbRef.
    pub data_set_reference: Arc<str>,
    /// Exact goID presence and text; absence is never synthesized from gocbRef.
    pub goose_id: Option<Arc<str>>,
    /// Expected declared data-set configuration revision.
    pub configuration_revision: u32,
    /// Expected raw context-tag-7 value after its DEFAULT false rule.
    /// This is not member q.test and does not assign semantic meaning to the bit.
    pub pdu_flag: bool,
    /// Complete ordered type descriptions from the qualified model owner.
    pub members: Arc<[Shape]>,
}

/// Immutable exact source binding retained by the receiver's model owner.
pub struct Binding {
    declaration: Declaration,
    retained_bytes: usize,
}

/// Stable rejection reason; mismatched traffic never renews a source supervision timer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    /// Source/destination, tag, APPID or reference/goID identity differs.
    Identity,
    /// Ordinary extension words or the separately configured PDU flag differ.
    Flags,
    /// The publisher explicitly needs commissioning.
    Commissioning,
    /// The publisher data-set revision differs from the qualified model.
    ConfigurationRevision,
    /// A zero state or TAL cannot establish a qualified observation.
    CounterOrTal,
    /// Ordered membership or one complete member type differs.
    Members,
}

/// A complete frame matched against one exact model; this token grants no freshness.
pub struct Matched<'a, 'wire> {
    pub(super) frame: &'a Frame<'wire>,
}

/// Payload relation to a previously matched observation, independent of sequence ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateConsistency {
    /// The observations name different source/flag/revision identities.
    OtherSource,
    /// The state number differs; the separate serial-number supervisor decides its order.
    DifferentState,
    /// Same state-change time and abstract data values; TAL/sqNum may change normally.
    Consistent,
    /// The same state number carries another event time or a changed member value.
    Conflict,
}

impl Binding {
    /// Validate bounded ordinary-frame configuration before retaining its binding.
    pub fn new(declaration: Declaration, limits: Limits) -> Result<Self, ProtocolError> {
        if limits.max_depth > 64 || limits.max_nodes == 0 || limits.max_bytes == 0 {
            return Err(ProtocolError::InvalidConfiguration("GOOSE catalog limits"));
        }
        let text = |value: &str| {
            !value.is_empty()
                && value.len() <= 512
                && value.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
        };
        let vlan_valid = match declaration.ethernet.vlan {
            Vlan::Untagged => true,
            Vlan::Tagged {
                identifier,
                priority,
                drop_eligible,
            } => identifier <= 4094 && priority <= 7 && !drop_eligible,
        };
        if !text(&declaration.control_block_reference)
            || !text(&declaration.data_set_reference)
            || declaration.goose_id.as_deref().is_some_and(|id| !text(id))
            || declaration.configuration_revision == 0
            || declaration.members.is_empty()
            || declaration.members.len() > 4096
            || !matches!(declaration.header.app_id, 0x0000..=0x3fff | 0x8000..=0xbfff)
            || !matches!(declaration.header.reserved_one, 0 | 0x8000)
            || declaration.header.reserved_two != 0
            || declaration.ethernet.source == [0; 6]
            || declaration.ethernet.source[0] & 1 != 0
            || declaration.ethernet.destination[0] & 1 == 0
            || !vlan_valid
        {
            return Err(ProtocolError::InvalidConfiguration(
                "GOOSE exact source/model binding",
            ));
        }
        let mut budget = CatalogBudget {
            limits,
            bytes: 0,
            nodes: 0,
        };
        budget.charge(size_of::<Self>())?;
        for name in [
            Some(declaration.control_block_reference.as_ref()),
            Some(declaration.data_set_reference.as_ref()),
            declaration.goose_id.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            budget.shared_text(name)?;
        }
        budget.charge(4 * size_of::<usize>())?;
        budget.array(declaration.members.len(), size_of::<Shape>())?;
        for member in &*declaration.members {
            budget.shape(member, 0)?;
        }
        Ok(Self {
            declaration,
            retained_bytes: budget.bytes,
        })
    }

    /// Borrow the retained immutable catalog without copying or extending its admission.
    pub fn declaration(&self) -> &Declaration {
        &self.declaration
    }

    /// Conservative complete-catalog construction charge, including validation scratch.
    pub const fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }

    /// Verify complete identity, both flag locations, commission/revision and every member.
    /// The member q.test and raw source timestamps are inspected only as their exact types.
    pub fn match_frame<'frame, 'wire>(
        &self,
        frame: &'frame Frame<'wire>,
    ) -> Result<Matched<'frame, 'wire>, Rejection> {
        let expected = &self.declaration;
        if frame.ethernet != expected.ethernet
            || frame.header.app_id != expected.header.app_id
            || frame.pdu.control_block_reference.as_ref()
                != expected.control_block_reference.as_ref()
            || frame.pdu.data_set_reference.as_ref() != expected.data_set_reference.as_ref()
            || frame.pdu.goose_id.as_deref() != expected.goose_id.as_deref()
        {
            return Err(Rejection::Identity);
        }
        if frame.header.reserved_one != expected.header.reserved_one
            || frame.header.reserved_two != expected.header.reserved_two
            || frame.pdu.flag.unwrap_or(false) != expected.pdu_flag
        {
            return Err(Rejection::Flags);
        }
        if frame.pdu.needs_commissioning.unwrap_or(false) {
            return Err(Rejection::Commissioning);
        }
        if frame.pdu.configuration_revision != expected.configuration_revision {
            return Err(Rejection::ConfigurationRevision);
        }
        if frame.pdu.state_number == 0 || frame.pdu.time_allowed_to_live == 0 {
            return Err(Rejection::CounterOrTal);
        }
        if frame.pdu.members.len() != expected.members.len()
            || expected
                .members
                .iter()
                .zip(&frame.pdu.members)
                .any(|(shape, value)| shape.validate(value).is_err())
        {
            return Err(Rejection::Members);
        }
        Ok(Matched { frame })
    }
}

/// Validate compact schemas once at admission; receive never rebuilds their type graph.
struct CatalogBudget {
    limits: Limits,
    bytes: usize,
    nodes: usize,
}

impl CatalogBudget {
    /// Charge retained allocations and scratch before any additional allocation.
    fn charge(&mut self, bytes: usize) -> Result<(), ProtocolError> {
        self.bytes = self
            .bytes
            .checked_add(bytes)
            .filter(|bytes| *bytes <= self.limits.max_bytes)
            .ok_or(ProtocolError::LimitExceeded {
                resource: "GOOSE catalog bytes",
                limit: self.limits.max_bytes,
            })?;
        Ok(())
    }

    /// Reject multiplication overflow without allocating validation storage.
    fn array(&mut self, count: usize, width: usize) -> Result<(), ProtocolError> {
        self.charge(
            count
                .checked_mul(width)
                .ok_or(ProtocolError::AllocationFailed)?,
        )
    }

    /// Include the immutable text allocation, reference counts and alignment allowance.
    fn shared_text(&mut self, text: &str) -> Result<(), ProtocolError> {
        self.charge(text.len())?;
        self.charge(4 * size_of::<usize>())
    }

    /// Every ordered schema is checked; compact arrays never expand their cardinality.
    fn shape(&mut self, shape: &Shape, depth: usize) -> Result<(), ProtocolError> {
        if depth > self.limits.max_depth {
            return Err(ProtocolError::LimitExceeded {
                resource: "GOOSE catalog type depth",
                limit: self.limits.max_depth,
            });
        }
        self.nodes = self
            .nodes
            .checked_add(1)
            .filter(|nodes| *nodes <= self.limits.max_nodes)
            .ok_or(ProtocolError::LimitExceeded {
                resource: "GOOSE catalog type nodes",
                limit: self.limits.max_nodes,
            })?;
        match shape {
            Shape::Array { count, element } => {
                if *count > u32::MAX as usize {
                    return Err(invalid_catalog(
                        "array cardinality exceeds the MMS wire type",
                    ));
                }
                self.charge(size_of::<Shape>())?;
                self.shape(element, depth + 1)?;
            }
            Shape::Structure(fields) => {
                if fields.len() > self.limits.max_nodes - self.nodes {
                    return Err(ProtocolError::LimitExceeded {
                        resource: "GOOSE catalog type nodes",
                        limit: self.limits.max_nodes,
                    });
                }
                self.array(fields.capacity(), size_of::<(Option<Arc<str>>, Shape)>())?;
                let named = fields.iter().filter(|(name, _)| name.is_some()).count();
                if named != 0 {
                    // Include the minimum table and SIMD control tail separately;
                    // the per-entry allowance also covers capacity rounding.
                    self.charge(size_of::<[usize; 16]>())?;
                    self.array(named, size_of::<[usize; 8]>())?;
                }
                let mut names = HashSet::new();
                names
                    .try_reserve(named)
                    .map_err(|_| ProtocolError::AllocationFailed)?;
                for (name, value) in fields {
                    if let Some(name) = name {
                        if name.is_empty()
                            || name.len() > 255
                            || !name.is_ascii()
                            || name.bytes().any(|byte| byte.is_ascii_control())
                            || !names.insert(name.as_ref())
                        {
                            return Err(invalid_catalog(
                                "invalid or duplicate structure component name",
                            ));
                        }
                        self.shared_text(name)?;
                    }
                    self.shape(value, depth + 1)?;
                }
            }
            Shape::Signed(width) | Shape::Unsigned(width) if !(1..=128).contains(width) => {
                return Err(invalid_catalog("unsupported integer width"));
            }
            _ => {}
        }
        Ok(())
    }
}

/// Invalid typed catalog input is distinct from a rejected received frame.
fn invalid_catalog(reason: &'static str) -> ProtocolError {
    ProtocolError::InvalidSchema {
        layer: "GOOSE complete catalog",
        reason,
    }
}

impl<'wire> Matched<'_, 'wire> {
    /// Check a retransmission's full semantic payload before granting timer renewal.
    /// Header t is the last state-change event time, separate from member timestamps.
    /// A conflict may indicate a model/source problem or restart ambiguity; no
    /// authentication or attack conclusion is inferred from this comparison.
    pub fn compare_state(
        &self,
        earlier: &Matched<'_, '_>,
    ) -> Result<StateConsistency, ProtocolError> {
        let current = self.frame;
        let old = earlier.frame;
        if current.ethernet != old.ethernet
            || current.header != old.header
            || current.pdu.control_block_reference != old.pdu.control_block_reference
            || current.pdu.data_set_reference != old.pdu.data_set_reference
            || current.pdu.goose_id != old.pdu.goose_id
            || current.pdu.configuration_revision != old.pdu.configuration_revision
            || current.pdu.flag.unwrap_or(false) != old.pdu.flag.unwrap_or(false)
        {
            return Ok(StateConsistency::OtherSource);
        }
        if current.pdu.state_number != old.pdu.state_number {
            return Ok(StateConsistency::DifferentState);
        }
        if current.pdu.timestamp != old.pdu.timestamp
            || current.pdu.members.len() != old.pdu.members.len()
        {
            return Ok(StateConsistency::Conflict);
        }
        for (current, old) in current.pdu.members.iter().zip(&old.pdu.members) {
            if !current.same_value(old)? {
                return Ok(StateConsistency::Conflict);
            }
        }
        Ok(StateConsistency::Consistent)
    }

    /// Borrow already type-verified members without copying the capture payload.
    pub fn members(&self) -> &[Data<'wire>] {
        &self.frame.pdu.members
    }

    /// Borrow the complete matched wire observation for the separate supervision owner.
    pub fn frame(&self) -> &Frame<'wire> {
        self.frame
    }
}
