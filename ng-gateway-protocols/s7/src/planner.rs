//! Bounded batching and byte-exact projection of original memory requests.

use crate::{
    error::Error,
    scalar::{Area, ReturnCode, ScalarType},
    value::Value,
    variable::{read_items, write_request, Variable},
};
use bytes::{Bytes, BytesMut};
use std::{mem::size_of, ops::Range};

/// Explicit planning bounds supplied by the adapter, independent of socket defaults.
#[derive(Debug, Clone, Copy)]
pub struct PlannerConfig {
    /// Full negotiated application PDU size, including the S7 header.
    pub s7_pdu_len: u16,
    /// Logical inputs before deduplication. This covers the complete caller projection.
    pub maximum_logical_items: usize,
    /// Distinct read observations per group, or write commands per operation.
    pub maximum_group_items: usize,
    /// Maximum native output memory bytes per operation.
    pub maximum_result_bytes: usize,
    /// Maximum planned frames and their merge metadata.
    pub maximum_batches: usize,
    /// Optional aligned memory gap to coalesce. None means strict adjacency.
    pub gap_bytes: Option<usize>,
    /// Maximum actual wire items in one frame, capped at 255.
    pub max_items_per_request: Option<usize>,
    /// Optional capacity penalty for changing native region in a batch.
    pub area_switch_penalty_bytes: Option<usize>,
}

impl PlannerConfig {
    /// Validate all resource limits before allocating an operation plan.
    pub fn validate(self) -> Result<(), Error> {
        if self.s7_pdu_len < 28
            || self.maximum_group_items == 0
            || self.maximum_logical_items == 0
            || self.maximum_result_bytes == 0
            || self.maximum_batches == 0
            || self.max_items_per_request == Some(0)
        {
            return Err(Error::Value("planner configuration"));
        }
        Ok(())
    }

    /// Admit complete source memory footprints before ordering or grouping them.
    fn admit(self, variables: &[Variable]) -> Result<(), Error> {
        self.validate()?;
        if variables.len() > self.maximum_logical_items {
            return Err(Error::Capacity {
                resource: "operation variables",
                limit: self.maximum_logical_items,
            });
        }
        let mut bytes = 0usize;
        for variable in variables {
            variable.validate()?;
            bytes = bytes
                .checked_add(variable.byte_len())
                .filter(|bytes| *bytes <= self.maximum_result_bytes)
                .ok_or(Error::Capacity {
                    resource: "operation memory",
                    limit: self.maximum_result_bytes,
                })?;
        }
        Ok(())
    }
}

/// Actual batch outcome; a received header rejection is not a missing response.
#[derive(Debug, Clone)]
pub enum ReadBatch {
    /// Original accepted ReadVar data bytes.
    Payload(Bytes),
    /// Original nonzero Ack/AckData header error word.
    HeaderRejected(u16),
    /// No complete qualified reply was obtained within this operation.
    Unavailable,
}

/// Native peer status and local inability to obtain a complete observation are distinct.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadStatus {
    /// The exact peer per-item status, including unknown codes.
    Peer(ReturnCode),
    /// Every fragment succeeded, but separate reads cannot prove a coherent string.
    Segmented,
    /// The original application header rejected this entire batch.
    HeaderRejected(u16),
    /// The corresponding request did not obtain a complete response.
    Missing,
    /// Native bytes or the declared scalar could not be qualified.
    Invalid,
}

/// One raw result aligned to an original request, never a successful zero-filled substitute.
#[derive(Debug, Clone)]
pub struct ReadItemMerged {
    /// Exact native or local status.
    pub status: ReadStatus,
    /// Original memory bytes, empty unless complete and accepted.
    pub data: Bytes,
}

/// One scalar result aligned to an original request.
#[derive(Debug, Clone)]
pub struct ReadItemTyped {
    /// Exact native or local status.
    pub status: ReadStatus,
    /// Present only for complete, accepted, representable native bytes.
    pub value: Option<Value>,
}

/// Mapping of one original memory range into a planned response item.
#[derive(Debug, Clone)]
struct Fragment {
    batch: usize,
    item: usize,
    source: Range<usize>,
    target: Range<usize>,
}

/// A coalesced native range and its original subranges.
struct Group {
    starts_window: bool,
    variable: Variable,
    pieces: Vec<(usize, Range<usize>)>,
}

/// Response batches that contributed to one native observation.
pub struct ReadSources<'a>(&'a [Fragment]);

impl ReadSources<'_> {
    /// Yield the original batch indices in native memory order.
    pub fn batches(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().map(|fragment| fragment.batch)
    }
}

/// Unique observations retained once and projected in the caller's original order.
#[derive(Debug)]
pub struct ReadResults<T> {
    observations: Vec<T>,
    inputs: Vec<usize>,
}

impl<T> Default for ReadResults<T> {
    /// An empty input set has no observations or wire access.
    fn default() -> Self {
        Self {
            observations: Vec::new(),
            inputs: Vec::new(),
        }
    }
}

impl<T> ReadResults<T> {
    /// Borrow one result for every original input, including aliases.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = &T> {
        self.inputs.iter().map(|&index| &self.observations[index])
    }
}

/// Immutable bounded read plan; the constructor owns batching and projection invariants.
#[derive(Debug, Clone)]
pub struct ReadPlan {
    /// Each batch fits both request and response PDU bounds.
    pub batches: Vec<Vec<Variable>>,
    observations: Vec<Variable>,
    fragments: Vec<Vec<Fragment>>,
    inputs: Vec<usize>,
}

/// A validated read set ordered by physical address. The adapter can
/// reserve the logical projection before sorting and the physical storage
/// after aliases are known, without sorting a second time.
pub struct ReadOrder {
    config: PlannerConfig,
    ordered: Vec<(usize, Variable)>,
    unique: usize,
    source_bytes: usize,
}

impl ReadOrder {
    /// Every input owns a sort entry and a destination, including aliases.
    pub fn projection_bytes(count: usize) -> Option<usize> {
        count.checked_mul(size_of::<(usize, Variable)>() + size_of::<usize>())
    }

    /// Qualify the entire logical request before collapsing any memory reads.
    pub fn new(config: &PlannerConfig, variables: &[Variable]) -> Result<Self, Error> {
        config.admit(variables)?;
        let mut ordered: Vec<_> = variables.iter().copied().enumerate().collect();
        ordered.sort_unstable_by_key(|(_, variable)| {
            (
                key(*variable),
                variable.byte_address,
                variable.bit_index,
                variable.count,
            )
        });
        let mut unique = 0;
        let mut source_bytes = 0;
        for run in ordered.chunk_by(|a, b| a.1 == b.1) {
            unique += 1;
            // Logical byte admission above also bounds the sum of unique widths.
            source_bytes += run[0].1.byte_len();
        }
        Ok(Self {
            config: *config,
            ordered,
            unique,
            source_bytes,
        })
    }

    /// Additional peak for groups, batches and merge metadata. Only distinct
    /// observations own fragments. Keep the existing backing growth bounds.
    pub fn physical_bytes(&self) -> usize {
        let config = self.config;
        let n = self.unique;
        let source_bytes = self.source_bytes;
        // Rounding the payload down to a whole number of fixed-width
        // scalars always leaves at least half the usable octets.
        let slice = ((usize::from(config.s7_pdu_len) - 18) & !1).min(8190) / 2;
        let planned = source_bytes
            .saturating_add(n.saturating_mul(config.gap_bytes.unwrap_or(0)))
            .min(config.maximum_result_bytes);
        let chunks = n.saturating_add(planned / slice);
        let fragments = n.saturating_mul(2).saturating_add(source_bytes / slice);
        n.saturating_mul(
            3 * size_of::<Group>()
                + size_of::<Variable>()
                + size_of::<Vec<Fragment>>()
                + 6 * size_of::<(usize, Range<usize>)>(),
        )
        .saturating_add(
            chunks.saturating_mul(6 * (size_of::<Variable>() + size_of::<(usize, usize)>())),
        )
        .saturating_add(
            chunks
                .min(config.maximum_batches)
                .saturating_mul(6 * size_of::<Vec<Variable>>()),
        )
        .saturating_add(fragments.saturating_mul(6 * size_of::<Fragment>()))
    }
}

impl TryFrom<ReadOrder> for ReadPlan {
    type Error = Error;

    /// Coalesce only compatible ranges. A window counts physical observations.
    fn try_from(order: ReadOrder) -> Result<Self, Error> {
        let ReadOrder {
            config,
            ordered,
            unique,
            ..
        } = order;
        let mut groups: Vec<Group> = Vec::with_capacity(unique.min(config.maximum_group_items));
        let mut observations = Vec::with_capacity(unique);
        let mut inputs = vec![0; ordered.len()];
        for (input, variable) in ordered {
            if observations.last() == Some(&variable) {
                inputs[input] = observations.len() - 1;
                continue;
            }
            let index = observations.len();
            inputs[input] = index;
            observations.push(variable);
            let element_bytes = variable.transport_size.element_bytes();
            let stride = if matches!(variable.area, Area::T | Area::C) {
                1
            } else {
                element_bytes
            };
            // Start a new native window only after projecting all aliases.
            // Even an adjacent address cannot straddle the per-window bound.
            let starts_window = index.is_multiple_of(config.maximum_group_items);
            let group = groups.last_mut().filter(|group| {
                if starts_window
                    || key(group.variable) != key(variable)
                    || matches!(
                        variable.transport_size,
                        ScalarType::Bit | ScalarType::String | ScalarType::WString
                    )
                {
                    return false;
                }
                let offset = (variable.byte_address - group.variable.byte_address) as usize;
                let start = offset / stride;
                let gap_bytes =
                    start.saturating_sub(usize::from(group.variable.count)) * element_bytes;
                offset.is_multiple_of(stride)
                    && gap_bytes <= config.gap_bytes.unwrap_or(0)
                    && start + usize::from(variable.count) <= usize::from(u16::MAX)
            });
            if let Some(group) = group {
                let start = (variable.byte_address - group.variable.byte_address) as usize / stride
                    * element_bytes;
                group
                    .pieces
                    .push((index, start..start + variable.byte_len()));
                let end = ((start + variable.byte_len()) / element_bytes) as u16;
                group.variable.count = group.variable.count.max(end);
            } else {
                groups.push(Group {
                    starts_window,
                    variable,
                    pieces: vec![(index, 0..variable.byte_len())],
                });
            }
        }
        let fragments = vec![Vec::new(); observations.len()];
        let mut plan = ReadPlan {
            batches: Vec::new(),
            observations,
            fragments,
            inputs,
        };
        let cap = usize::from(config.s7_pdu_len);
        let mut response_bytes = 14usize;
        let mut planned_bytes = 0usize;
        let mut last_key = None;
        let mut locations = Vec::new();
        for group in groups {
            let indexed = matches!(group.variable.area, Area::T | Area::C);
            let bit = group.variable.transport_size == ScalarType::Bit;
            // The wire reads BYTEs, but grouping admits only identical native
            // types at integral strides. Cut from the group's origin in those
            // strides, not at an arbitrary even boundary in a changing PLC.
            let unit = if indexed { 2 } else { 1 };
            let total_elements = group.variable.byte_len() / unit;
            let stride = match group.variable.transport_size {
                ScalarType::String | ScalarType::WString => 1,
                native => native.element_bytes(),
            };
            let usable = ((cap - 18) & !1).min(8191);
            let slice_bytes = usable - usable % stride;
            let maximum_elements = slice_bytes / unit;
            if maximum_elements == 0 {
                return Err(Error::Capacity {
                    resource: "read scalar",
                    limit: cap,
                });
            }
            locations.clear();
            let mut start_element = 0usize;
            while start_element < total_elements {
                let count = maximum_elements.min(total_elements - start_element);
                let mut variable = group.variable;
                variable.byte_address = variable
                    .byte_address
                    .checked_add(start_element as u32)
                    .ok_or(Error::Value("split address"))?;
                if !indexed && !bit {
                    variable.transport_size = ScalarType::Byte;
                }
                variable.count = count as u16;
                variable.validate()?;
                let bytes = variable.byte_len();
                planned_bytes = planned_bytes
                    .checked_add(bytes)
                    .filter(|bytes| *bytes <= config.maximum_result_bytes)
                    .ok_or(Error::Capacity {
                        resource: "retained read bytes",
                        limit: config.maximum_result_bytes,
                    })?;
                let penalty = if last_key.is_some_and(|last| last != key(variable)) {
                    config.area_switch_penalty_bytes.unwrap_or(0)
                } else {
                    0
                };
                let wire_count = plan.batches.last().map_or(0, Vec::len);
                let maximum_items = config.max_items_per_request.unwrap_or(255).min(255);
                let needed = 4 + bytes + bytes % 2;
                let new_batch = plan.batches.is_empty()
                    || (group.starts_window && start_element == 0)
                    || wire_count >= maximum_items
                    || 12 + (wire_count + 1) * 12 > cap
                    || response_bytes
                        .checked_add(needed)
                        .and_then(|bytes| bytes.checked_add(penalty))
                        .is_none_or(|bytes| bytes > cap);
                if new_batch {
                    if plan.batches.len() >= config.maximum_batches {
                        return Err(Error::Capacity {
                            resource: "read batches",
                            limit: config.maximum_batches,
                        });
                    }
                    plan.batches.push(Vec::new());
                    response_bytes = 14;
                }
                let batch_index = plan.batches.len() - 1;
                let batch = &mut plan.batches[batch_index];
                let item_index = batch.len();
                batch.push(variable);
                locations.push((batch_index, item_index));
                response_bytes += needed + if new_batch { 0 } else { penalty };
                last_key = Some(key(variable));
                start_element += count;
            }
            for (index, piece) in group.pieces {
                let first = piece.start / slice_bytes;
                let end = piece.end.div_ceil(slice_bytes);
                for (slice, &(batch, item)) in locations.iter().enumerate().take(end).skip(first) {
                    let offset = slice * slice_bytes;
                    let start = offset.max(piece.start);
                    let stop = (offset + slice_bytes).min(piece.end);
                    plan.fragments[index].push(Fragment {
                        batch,
                        item,
                        source: start - offset..stop - offset,
                        target: start - piece.start..stop - piece.start,
                    });
                }
            }
        }
        Ok(plan)
    }
}

impl ReadPlan {
    /// Validate, order and plan one caller-owned request.
    pub fn new(config: &PlannerConfig, variables: &[Variable]) -> Result<Self, Error> {
        ReadOrder::new(config, variables)?.try_into()
    }

    /// All retained Vec backing, including per-observation fragment lists and alias indices.
    pub fn retained_heap_bytes(&self) -> usize {
        self.batches.capacity() * size_of::<Vec<Variable>>()
            + self
                .batches
                .iter()
                .map(|v| v.capacity() * size_of::<Variable>())
                .sum::<usize>()
            + self.observations.capacity() * size_of::<Variable>()
            + self.fragments.capacity() * size_of::<Vec<Fragment>>()
            + self
                .fragments
                .iter()
                .map(|v| v.capacity() * size_of::<Fragment>())
                .sum::<usize>()
            + self.inputs.capacity() * size_of::<usize>()
    }

    /// Return raw memory with all aliases borrowing the same qualified bytes.
    pub fn merge(self, responses: &[ReadBatch]) -> ReadResults<ReadItemMerged> {
        let observations = self.merge_observations(responses);
        ReadResults {
            observations,
            inputs: self.inputs,
        }
    }

    /// Decode each accepted response once and determine each unique observation.
    fn merge_observations(&self, responses: &[ReadBatch]) -> Vec<ReadItemMerged> {
        let decoded: Vec<_> = self
            .batches
            .iter()
            .enumerate()
            .map(|(index, batch)| match responses.get(index) {
                Some(ReadBatch::Payload(raw)) => read_items(raw, batch.len())
                    .map(|items| (raw, items))
                    .map_err(|_| ReadStatus::Invalid),
                Some(ReadBatch::HeaderRejected(code)) => Err(ReadStatus::HeaderRejected(*code)),
                Some(ReadBatch::Unavailable) | None => Err(ReadStatus::Missing),
            })
            .collect();
        let mut results = Vec::with_capacity(self.observations.len());
        for (index, fragments) in self.fragments.iter().enumerate() {
            let total = self.observations[index].byte_len();
            let observed = (|| {
                let mut cursor = 0;
                let mut output = BytesMut::new();
                for fragment in fragments {
                    let (raw, items) = decoded[fragment.batch].as_ref().map_err(Clone::clone)?;
                    let item = items.get(fragment.item).ok_or(ReadStatus::Invalid)?;
                    if item.return_code != ReturnCode::Success {
                        return Err(ReadStatus::Peer(item.return_code));
                    }
                    if item.data.len() != self.batches[fragment.batch][fragment.item].byte_len() {
                        return Err(ReadStatus::Invalid);
                    }
                    let data = item
                        .data
                        .get(fragment.source.clone())
                        .ok_or(ReadStatus::Invalid)?;
                    if fragment.target.start != cursor || fragment.target.len() != data.len() {
                        return Err(ReadStatus::Invalid);
                    }
                    cursor = fragment.target.end;
                    if fragments.len() == 1 && cursor == total {
                        return Ok(raw.slice_ref(data));
                    }
                    if output.is_empty() {
                        output.reserve(total);
                    }
                    output.extend_from_slice(data);
                }
                if cursor != total {
                    return Err(ReadStatus::Invalid);
                }
                Ok(output.freeze())
            })();
            let (status, data) = match observed {
                Ok(data) => (ReadStatus::Peer(ReturnCode::Success), data),
                Err(status) => (status, Bytes::new()),
            };
            results.push(ReadItemMerged { status, data });
        }
        results
    }

    /// Decode and project each unique scalar with its own response provenance.
    pub fn merge_typed<T>(
        &self,
        responses: &[ReadBatch],
        mut project: impl FnMut(ReadItemTyped, ReadSources<'_>) -> T,
    ) -> ReadResults<T> {
        let observations = self
            .merge_observations(responses)
            .into_iter()
            .zip(self.observations.iter())
            .zip(self.fragments.iter())
            .map(|((raw, variable), fragments)| {
                let mut status = raw.status;
                let mut value = None;
                if status == ReadStatus::Peer(ReturnCode::Success) {
                    if variable.count == 1 {
                        value = Value::decode(variable.transport_size, &raw.data).ok();
                    }
                    if value.is_none() {
                        status = ReadStatus::Invalid;
                    } else if fragments.len() > 1 {
                        if matches!(
                            variable.transport_size,
                            ScalarType::String | ScalarType::WString
                        ) {
                            status = ReadStatus::Segmented;
                        } else {
                            status = ReadStatus::Invalid;
                            value = None;
                        }
                    }
                }
                project(ReadItemTyped { status, value }, ReadSources(fragments))
            })
            .collect();
        ReadResults {
            observations,
            inputs: self.inputs.clone(),
        }
    }
}

/// Native region identity including memory format and address-unit semantics.
fn key(variable: Variable) -> (u8, u16, u8) {
    (
        variable.area as u8,
        variable.db_number,
        variable.transport_size as u8,
    )
}

/// Atomic write batches. One scalar command is never split across frames.
#[derive(Debug, Clone)]
pub struct WritePlan {
    /// Native variables and their immutable complete memory payloads.
    pub batches: Vec<Vec<(Variable, Bytes)>>,
}

impl WritePlan {
    /// Validate every item and reject an oversized single command before dispatch.
    pub fn new(config: &PlannerConfig, items: &[(Variable, Bytes)]) -> Result<Self, Error> {
        if items.len() > config.maximum_group_items {
            return Err(Error::Capacity {
                resource: "write variables",
                limit: config.maximum_group_items,
            });
        }
        let variables: Vec<_> = items.iter().map(|(variable, _)| *variable).collect();
        config.admit(&variables)?;
        let cap = usize::from(config.s7_pdu_len);
        let maximum_items = config.max_items_per_request.unwrap_or(255).min(255);
        let mut batches: Vec<Vec<(Variable, Bytes)>> = Vec::new();
        let mut request_bytes = 12;
        for (variable, data) in items {
            write_request(&[(*variable, data)])?;
            let needed = 16 + data.len() + data.len() % 2;
            if 12 + needed > cap {
                return Err(Error::Capacity {
                    resource: "atomic write PDU",
                    limit: cap,
                });
            }
            let count = batches.last().map_or(0, Vec::len);
            if batches.is_empty()
                || count >= maximum_items
                || request_bytes + needed > cap
                || 14 + count + 1 > cap
            {
                if batches.len() >= config.maximum_batches {
                    return Err(Error::Capacity {
                        resource: "write batches",
                        limit: config.maximum_batches,
                    });
                }
                batches.push(Vec::new());
                request_bytes = 12;
            }
            let index = batches.len() - 1;
            batches[index].push((*variable, data.clone()));
            request_bytes += needed;
        }
        Ok(Self { batches })
    }
}
