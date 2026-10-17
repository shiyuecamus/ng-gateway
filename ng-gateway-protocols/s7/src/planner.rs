//! Bounded batching and byte-exact projection of original memory requests.

use crate::{
    error::Error,
    scalar::{Area, ReturnCode, ScalarType},
    value::Value,
    variable::{read_items, write_request, Variable},
};
use bytes::{Bytes, BytesMut};
use std::ops::Range;

/// Explicit planning bounds supplied by the adapter, independent of socket defaults.
#[derive(Debug, Clone, Copy)]
pub struct PlannerConfig {
    /// Full negotiated application PDU size, including the S7 header.
    pub s7_pdu_len: u16,
    /// Maximum original variables per operation.
    pub maximum_items: usize,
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
            || self.maximum_items == 0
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
        if variables.len() > self.maximum_items {
            return Err(Error::Capacity {
                resource: "operation variables",
                limit: self.maximum_items,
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
    variable: Variable,
    pieces: Vec<(usize, Range<usize>)>,
}

/// Immutable bounded read plan; the constructor owns batching and projection invariants.
#[derive(Debug, Clone)]
pub struct ReadPlan {
    /// Each batch fits both request and response PDU bounds.
    pub batches: Vec<Vec<Variable>>,
    originals: Vec<Variable>,
    fragments: Vec<Vec<Fragment>>,
}

impl ReadPlan {
    /// Group only compatible native ranges, split in native address units and
    /// preserve a complete projection back to every caller's original position.
    pub fn new(config: &PlannerConfig, variables: &[Variable]) -> Result<Self, Error> {
        config.admit(variables)?;
        let mut ordered: Vec<_> = variables.iter().copied().enumerate().collect();
        ordered.sort_by_key(|(_, variable)| {
            (key(*variable), variable.byte_address, variable.bit_index)
        });
        let mut groups: Vec<Group> = Vec::with_capacity(ordered.len());
        for (index, variable) in ordered {
            let element_bytes = variable.transport_size.element_bytes();
            let stride = if matches!(variable.area, Area::T | Area::C) {
                1
            } else {
                element_bytes
            };
            let group = groups.last_mut().filter(|group| {
                if key(group.variable) != key(variable)
                    || matches!(
                        variable.transport_size,
                        ScalarType::Bit | ScalarType::String | ScalarType::WString
                    )
                {
                    return false;
                }
                let end =
                    group.variable.byte_address + u32::from(group.variable.count) * stride as u32;
                let Some(gap) = variable.byte_address.checked_sub(end) else {
                    return false;
                };
                let gap_bytes = gap as usize / stride * element_bytes;
                (gap as usize).is_multiple_of(stride)
                    && gap_bytes <= config.gap_bytes.unwrap_or(0)
                    && usize::from(group.variable.count)
                        + gap as usize / stride
                        + usize::from(variable.count)
                        <= usize::from(u16::MAX)
            });
            if let Some(group) = group {
                let start = (variable.byte_address - group.variable.byte_address) as usize / stride
                    * element_bytes;
                group
                    .pieces
                    .push((index, start..start + variable.byte_len()));
                group.variable.count = ((start + variable.byte_len()) / element_bytes) as u16;
            } else {
                groups.push(Group {
                    variable,
                    pieces: vec![(index, 0..variable.byte_len())],
                });
            }
        }
        let mut plan = Self {
            batches: Vec::new(),
            originals: variables.to_vec(),
            fragments: vec![Vec::new(); variables.len()],
        };
        let cap = usize::from(config.s7_pdu_len);
        let mut response_bytes = 14usize;
        let mut planned_bytes = 0usize;
        let mut last_key = None;
        for group in groups {
            let indexed = matches!(group.variable.area, Area::T | Area::C);
            let bit = group.variable.transport_size == ScalarType::Bit;
            // Memory-format size and wire transfer units are distinct. A DTL,
            // STRING or WSTRING can span multiple bounded BYTE requests.
            let element_bytes = if indexed { 2 } else { 1 };
            let total_elements = group.variable.byte_len() / element_bytes;
            let maximum_elements = (((cap - 18) & !1) / element_bytes)
                .min(8191 / element_bytes)
                .min(usize::from(u16::MAX));
            if maximum_elements == 0 {
                return Err(Error::Capacity {
                    resource: "read scalar",
                    limit: cap,
                });
            }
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
                response_bytes += needed + if new_batch { 0 } else { penalty };
                last_key = Some(key(variable));
                let range = start_element * element_bytes..(start_element + count) * element_bytes;
                for (index, piece) in &group.pieces {
                    let start = range.start.max(piece.start);
                    let end = range.end.min(piece.end);
                    if start < end {
                        plan.fragments[*index].push(Fragment {
                            batch: batch_index,
                            item: item_index,
                            source: start - range.start..end - range.start,
                            target: start - piece.start..end - piece.start,
                        });
                    }
                }
                start_element += count;
            }
        }
        Ok(plan)
    }

    /// Enumerate the response batches required to complete one original input.
    /// Adapter reception clocks stay outside this pure native plan.
    pub fn input_batches(&self, input: usize) -> impl Iterator<Item = usize> + '_ {
        self.fragments
            .get(input)
            .into_iter()
            .flatten()
            .map(|fragment| fragment.batch)
    }

    /// Decode each complete response once. Missing or malformed batches preserve
    /// original result cardinality without indexing absent items or inventing success.
    pub fn merge(&self, responses: &[ReadBatch]) -> Vec<ReadItemMerged> {
        let decoded: Vec<_> = self
            .batches
            .iter()
            .enumerate()
            .map(|(index, batch)| match responses.get(index) {
                Some(ReadBatch::Payload(raw)) => {
                    read_items(raw, batch.len()).map_err(|_| ReadStatus::Invalid)
                }
                Some(ReadBatch::HeaderRejected(code)) => Err(ReadStatus::HeaderRejected(*code)),
                Some(ReadBatch::Unavailable) | None => Err(ReadStatus::Missing),
            })
            .collect();
        let mut results = Vec::with_capacity(self.originals.len());
        for (index, fragments) in self.fragments.iter().enumerate() {
            let mut status = ReadStatus::Peer(ReturnCode::Success);
            let total = self.originals[index].byte_len();
            let mut output = BytesMut::with_capacity(total);
            let mut ranges = Vec::with_capacity(fragments.len());
            for fragment in fragments {
                let item = match &decoded[fragment.batch] {
                    Err(failure) => {
                        status = failure.clone();
                        break;
                    }
                    Ok(items) => items.get(fragment.item),
                };
                let Some(item) = item else {
                    status = ReadStatus::Invalid;
                    break;
                };
                if item.return_code != ReturnCode::Success {
                    status = ReadStatus::Peer(item.return_code);
                    break;
                }
                let specification = self.batches[fragment.batch][fragment.item];
                if item.data.len() != specification.byte_len() {
                    status = ReadStatus::Invalid;
                    break;
                }
                let Some(data) = item.data.get(fragment.source.clone()) else {
                    status = ReadStatus::Invalid;
                    break;
                };
                ranges.push((fragment.target.clone(), data));
            }
            if status == ReadStatus::Peer(ReturnCode::Success) {
                let mut cursor = 0;
                for (range, data) in ranges {
                    if range.start != cursor || range.end - range.start != data.len() {
                        status = ReadStatus::Invalid;
                        break;
                    }
                    output.extend_from_slice(data);
                    cursor = range.end;
                }
                if cursor != total {
                    status = ReadStatus::Invalid;
                }
            }
            let data = if status == ReadStatus::Peer(ReturnCode::Success) {
                output.freeze()
            } else {
                Bytes::new()
            };
            results.push(ReadItemMerged { status, data });
        }
        results
    }

    /// Typed scalar decoding happens only after exact complete byte projection.
    pub fn merge_typed(&self, responses: &[ReadBatch]) -> Vec<ReadItemTyped> {
        self.merge(responses)
            .into_iter()
            .zip(&self.originals)
            .map(|(raw, variable)| {
                if raw.status != ReadStatus::Peer(ReturnCode::Success) {
                    return ReadItemTyped {
                        status: raw.status,
                        value: None,
                    };
                }
                if variable.count != 1 {
                    return ReadItemTyped {
                        status: ReadStatus::Invalid,
                        value: None,
                    };
                }
                match Value::decode(variable.transport_size, &raw.data) {
                    Ok(value) => ReadItemTyped {
                        status: raw.status,
                        value: Some(value),
                    },
                    Err(_) => ReadItemTyped {
                        status: ReadStatus::Invalid,
                        value: None,
                    },
                }
            })
            .collect()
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
        if items.len() > config.maximum_items {
            return Err(Error::Capacity {
                resource: "write variables",
                limit: config.maximum_items,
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
