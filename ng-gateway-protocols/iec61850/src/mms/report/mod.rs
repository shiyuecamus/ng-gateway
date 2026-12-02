//! IEC 61850 InformationReport fields after MMS syntax validation.
//!
//! This layer checks the Ed2 MMS report mapping and preserves source bytes and
//! per-member failures. It does not establish a live RCB binding, current-state
//! baseline, report sequence continuity, or buffered resynchronization.

use super::{
    codec::{InformationReport, ObjectName, VariableAccess},
    data::{AccessResult, BinaryTime, Data},
};
use crate::{asn1::BitStringValue, error::ProtocolError};
use std::{borrow::Cow, vec::IntoIter};

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_members: usize,
    pub max_binding_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_members: 4096,
            max_binding_bytes: 1024 * 1024,
        }
    }
}

/// The ten reported-option bits, numbered in ASN.1 bit order. Bit zero is
/// reserved and must be clear. Segmentation is the reported bit, not a guess
/// from SqNum or the configured RCB option value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReportedOptions {
    pub sequence_number: bool,
    pub report_time_stamp: bool,
    pub reason_for_inclusion: bool,
    pub data_set_name: bool,
    pub data_reference: bool,
    pub buffer_overflow: bool,
    pub entry_id: bool,
    pub conf_rev: bool,
    pub segmentation: bool,
}

impl TryFrom<BitStringValue<'_>> for ReportedOptions {
    type Error = ProtocolError;

    fn try_from(value: BitStringValue<'_>) -> Result<Self, Self::Error> {
        let bits = value.as_bits()?;
        if bits.len() != 10 || bits.bit(0) != Some(false) {
            return Err(ProtocolError::InvalidMms(
                "reported OptFlds must have ten bits and a clear reserved bit",
            ));
        }
        Ok(Self {
            sequence_number: bits.bit(1) == Some(true),
            report_time_stamp: bits.bit(2) == Some(true),
            reason_for_inclusion: bits.bit(3) == Some(true),
            data_set_name: bits.bit(4) == Some(true),
            data_reference: bits.bit(5) == Some(true),
            buffer_overflow: bits.bit(6) == Some(true),
            entry_id: bits.bit(7) == Some(true),
            conf_rev: bits.bit(8) == Some(true),
            segmentation: bits.bit(9) == Some(true),
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Member<'a> {
    pub index: usize,
    pub reference: Option<Cow<'a, str>>,
    pub value: AccessResult<'a>,
    pub reason: Option<Reason<'a>>,
}

/// The five established reason bits are interpreted while additional bits
/// remain visible to the binding policy. Unknown bits never silently become GI.
#[derive(Debug, PartialEq, Eq)]
pub struct Reason<'a> {
    pub raw: BitStringValue<'a>,
    pub data_change: bool,
    pub quality_change: bool,
    pub data_update: bool,
    pub integrity: bool,
    pub general_interrogation: bool,
    pub unknown_set: bool,
}

impl<'a> TryFrom<BitStringValue<'a>> for Reason<'a> {
    type Error = ProtocolError;

    fn try_from(raw: BitStringValue<'a>) -> Result<Self, Self::Error> {
        let bits = raw.as_bits()?;
        if bits.len() < 6 || bits.bit(0) != Some(false) {
            return Err(ProtocolError::InvalidMms(
                "ReasonForInclusion lacks its five flags or sets the reserved bit",
            ));
        }
        let reason = Self {
            data_change: bits.bit(1) == Some(true),
            quality_change: bits.bit(2) == Some(true),
            data_update: bits.bit(3) == Some(true),
            integrity: bits.bit(4) == Some(true),
            general_interrogation: bits.bit(5) == Some(true),
            unknown_set: (6..bits.len()).any(|index| bits.bit(index) == Some(true)),
            raw,
        };
        Ok(reason)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Report<'a> {
    pub id: Cow<'a, str>,
    pub options: ReportedOptions,
    pub sequence_number: Option<u128>,
    pub time_of_entry: Option<[u8; 6]>,
    pub data_set: Option<Cow<'a, str>>,
    pub buffer_overflow: Option<bool>,
    pub entry_id: Option<Cow<'a, [u8]>>,
    pub conf_rev: Option<u128>,
    pub sub_sequence_number: Option<u16>,
    pub more_segments_follow: Option<bool>,
    pub member_count: usize,
    pub inclusion: BitStringValue<'a>,
    pub members: Vec<Member<'a>>,
}

fn next_value<'a>(
    results: &mut IntoIter<AccessResult<'a>>,
    missing: &'static str,
) -> Result<Data<'a>, ProtocolError> {
    match results.next() {
        Some(AccessResult::Success(value)) => Ok(value),
        Some(AccessResult::Failure(_)) => Err(ProtocolError::InvalidMms(
            "report metadata contains an access failure",
        )),
        None => Err(ProtocolError::InvalidMms(missing)),
    }
}

fn visible<'a>(value: Data<'a>, field: &'static str) -> Result<Cow<'a, str>, ProtocolError> {
    match value {
        Data::VisibleString(value) if !value.is_empty() => Ok(value),
        _ => Err(ProtocolError::InvalidMms(field)),
    }
}

fn unsigned(value: Data<'_>, field: &'static str) -> Result<u128, ProtocolError> {
    match value {
        Data::Unsigned(value) => Ok(value),
        _ => Err(ProtocolError::InvalidMms(field)),
    }
}

fn bits<'a>(value: Data<'a>, field: &'static str) -> Result<BitStringValue<'a>, ProtocolError> {
    match value {
        Data::BitString(value) => Ok(value),
        _ => Err(ProtocolError::InvalidMms(field)),
    }
}

/// Decode the fixed header, inclusion bitmap and included members for one
/// already verified data-set size. The caller must separately compare RptID,
/// DatSet, ConfRev, sequence and every member type to its active RCB binding.
pub fn decode<'a>(
    information: InformationReport<'a>,
    member_count: usize,
    limits: Limits,
) -> Result<Report<'a>, ProtocolError> {
    if !matches!(
        information.access,
        VariableAccess::Named(ObjectName::Vmd(name)) if name == "RPT"
    ) {
        return Err(ProtocolError::InvalidMms(
            "IEC report must use the VMD-specific RPT variable-list name",
        ));
    }
    if member_count == 0 || member_count > limits.max_members {
        return Err(ProtocolError::LimitExceeded {
            resource: "report data-set members",
            limit: limits.max_members,
        });
    }
    let max_results = member_count
        .checked_mul(3)
        .and_then(|count| count.checked_add(11))
        .ok_or(ProtocolError::InvalidConfiguration(
            "report access-result capacity overflow",
        ))?;
    if information.results.len() > max_results {
        return Err(ProtocolError::LimitExceeded {
            resource: "report access results",
            limit: max_results,
        });
    }
    let mut results = information.results.into_iter();
    let id = visible(
        next_value(&mut results, "missing RptID")?,
        "RptID must be a nonempty VisibleString",
    )?;
    let options = ReportedOptions::try_from(bits(
        next_value(&mut results, "missing reported OptFlds")?,
        "reported OptFlds must be a BIT STRING",
    )?)?;
    let sequence_number = options
        .sequence_number
        .then(|| {
            unsigned(
                next_value(&mut results, "missing SqNum")?,
                "SqNum must be Unsigned",
            )
        })
        .transpose()?;
    let time_of_entry = options
        .report_time_stamp
        .then(|| match next_value(&mut results, "missing TimeOfEntry")? {
            Data::BinaryTime(BinaryTime::TimeAndDate(value)) => Ok(value),
            _ => Err(ProtocolError::InvalidMms(
                "TimeOfEntry must be six-octet BinaryTime",
            )),
        })
        .transpose()?;
    let data_set = options
        .data_set_name
        .then(|| {
            visible(
                next_value(&mut results, "missing DatSet")?,
                "DatSet must be a nonempty VisibleString",
            )
        })
        .transpose()?;
    let buffer_overflow = options
        .buffer_overflow
        .then(|| match next_value(&mut results, "missing BufOvfl")? {
            Data::Boolean(value) => Ok(value),
            _ => Err(ProtocolError::InvalidMms("BufOvfl must be Boolean")),
        })
        .transpose()?;
    let entry_id = options
        .entry_id
        .then(|| match next_value(&mut results, "missing EntryID")? {
            Data::OctetString(value) if !value.is_empty() => Ok(value),
            _ => Err(ProtocolError::InvalidMms(
                "EntryID must be a nonempty OctetString",
            )),
        })
        .transpose()?;
    let conf_rev = options
        .conf_rev
        .then(|| {
            unsigned(
                next_value(&mut results, "missing ConfRev")?,
                "ConfRev must be Unsigned",
            )
        })
        .transpose()?;
    let sub_sequence_number = options
        .segmentation
        .then(|| {
            u16::try_from(unsigned(
                next_value(&mut results, "missing SubSeqNum")?,
                "SubSeqNum must be Unsigned",
            )?)
            .map_err(|_| ProtocolError::InvalidMms("SubSeqNum exceeds Unsigned16"))
        })
        .transpose()?;
    let more_segments_follow = options
        .segmentation
        .then(
            || match next_value(&mut results, "missing MoreSegmentsFollow")? {
                Data::Boolean(value) => Ok(value),
                _ => Err(ProtocolError::InvalidMms(
                    "MoreSegmentsFollow must be Boolean",
                )),
            },
        )
        .transpose()?;
    let inclusion = bits(
        next_value(&mut results, "missing inclusion bitstring")?,
        "inclusion must be a BIT STRING",
    )?;
    let included = inclusion.as_bits()?;
    if included.len() != member_count {
        return Err(ProtocolError::InvalidMms(
            "inclusion bit count differs from the bound data-set size",
        ));
    }
    let mut indices = Vec::new();
    indices
        .try_reserve_exact(member_count)
        .map_err(|_| ProtocolError::AllocationFailed)?;
    for index in 0..member_count {
        if included.bit(index) == Some(true) {
            indices.push(index);
        }
    }
    let mut references = Vec::new();
    references
        .try_reserve_exact(indices.len())
        .map_err(|_| ProtocolError::AllocationFailed)?;
    for _ in 0..indices.len() {
        references.push(if options.data_reference {
            Some(visible(
                next_value(&mut results, "missing data reference")?,
                "data reference must be a nonempty VisibleString",
            )?)
        } else {
            None
        });
    }
    let mut members = Vec::new();
    members
        .try_reserve_exact(indices.len())
        .map_err(|_| ProtocolError::AllocationFailed)?;
    for (index, reference) in indices.into_iter().zip(references) {
        members.push(Member {
            index,
            reference,
            value: results
                .next()
                .ok_or(ProtocolError::InvalidMms("missing report member value"))?,
            reason: None,
        });
    }
    if options.reason_for_inclusion {
        for member in &mut members {
            member.reason = Some(Reason::try_from(bits(
                next_value(&mut results, "missing reason for inclusion")?,
                "reason for inclusion must be a BIT STRING",
            )?)?);
        }
    }
    if results.next().is_some() {
        return Err(ProtocolError::InvalidMms(
            "extra report access results after members",
        ));
    }
    Ok(Report {
        id,
        options,
        sequence_number,
        time_of_entry,
        data_set,
        buffer_overflow,
        entry_id,
        conf_rev,
        sub_sequence_number,
        more_segments_follow,
        member_count,
        inclusion,
        members,
    })
}

pub mod activation;
#[path = "../../../tests/unit/mms/report/baseline.rs"]
pub mod baseline;
pub mod binding;
pub mod order;
pub mod rcb;
pub mod segments;
