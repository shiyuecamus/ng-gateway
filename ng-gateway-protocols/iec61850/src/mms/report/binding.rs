//! Exact report identity and option validation for one engineered RCB.
//!
//! A structurally decoded report is not evidence that it belongs to the active
//! data set or that its buffered history is complete. This binding check does
//! not establish a GI baseline or authorize a Current observation.

use super::{Limits, Report};
use crate::error::ProtocolError;
use std::mem::size_of;

#[derive(Debug)]
pub struct Binding {
    report_id: String,
    data_set: String,
    conf_rev: u128,
    members: Vec<String>,
    buffered: bool,
    retained_bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Issue {
    #[error("report member count differs from the active data set")]
    MemberCount,
    #[error("RptID differs from the active RCB")]
    ReportId,
    #[error("SqNum exceeds the RCB report type's declared width")]
    SequenceRange,
    #[error("required report option is absent: {0}")]
    MissingOption(&'static str),
    #[error("URCB reported buffered-only options")]
    BufferedOptionOnUrcb,
    #[error("DatSet differs from the active RCB")]
    DataSet,
    #[error("ConfRev differs from the active data set")]
    ConfigurationRevision,
    #[error("buffer overflow invalidates the report baseline")]
    BufferOverflow,
    #[error("reported EntryID is the reserved all-zero value")]
    ZeroEntryId,
    #[error("reported EntryID does not match the buffered RCB's eight octets")]
    EntryIdWidth,
    #[error("reported data reference differs at member {0}")]
    DataReference(usize),
    #[error("included member lacks ReasonForInclusion")]
    MissingReason,
    #[error("ReasonForInclusion has an unknown set bit")]
    UnknownReason,
}

impl Binding {
    pub fn report_id(&self) -> &str {
        &self.report_id
    }

    pub fn data_set(&self) -> &str {
        &self.data_set
    }

    pub const fn conf_rev(&self) -> u128 {
        self.conf_rev
    }

    pub const fn buffered(&self) -> bool {
        self.buffered
    }

    pub const fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }

    pub fn member_count(&self) -> usize {
        self.members.len()
    }

    pub const fn sequence_modulus(&self) -> u32 {
        if self.buffered {
            1 << 16
        } else {
            1 << 8
        }
    }

    pub fn new(
        report_id: String,
        data_set: String,
        conf_rev: u128,
        members: Vec<String>,
        buffered: bool,
        limits: Limits,
    ) -> Result<Self, ProtocolError> {
        if report_id.is_empty()
            || data_set.is_empty()
            || conf_rev == 0
            || members.is_empty()
            || members.len() > limits.max_members
            || members.iter().any(String::is_empty)
        {
            return Err(ProtocolError::InvalidConfiguration(
                "invalid report binding identity or member list",
            ));
        }
        let bytes = members.iter().try_fold(
            size_of::<Self>()
                .checked_add(report_id.capacity())
                .and_then(|size| size.checked_add(data_set.capacity()))
                .and_then(|size| {
                    size.checked_add(members.capacity().checked_mul(size_of::<String>())?)
                })
                .ok_or(ProtocolError::InvalidConfiguration(
                    "report binding byte charge overflow",
                ))?,
            |size, member| {
                size.checked_add(member.capacity())
                    .ok_or(ProtocolError::InvalidConfiguration(
                        "report binding byte charge overflow",
                    ))
            },
        )?;
        if bytes > limits.max_binding_bytes {
            return Err(ProtocolError::LimitExceeded {
                resource: "report binding bytes",
                limit: limits.max_binding_bytes,
            });
        }
        Ok(Self {
            report_id,
            data_set,
            conf_rev,
            members,
            buffered,
            retained_bytes: bytes,
        })
    }

    pub fn validate(&self, report: &Report<'_>) -> Result<(), Issue> {
        if report.member_count != self.members.len() {
            return Err(Issue::MemberCount);
        }
        if report.id != self.report_id {
            return Err(Issue::ReportId);
        }
        if !report.options.sequence_number || report.sequence_number.is_none() {
            return Err(Issue::MissingOption("sequence-number"));
        }
        if report
            .sequence_number
            .is_some_and(|sequence| sequence >= u128::from(self.sequence_modulus()))
        {
            return Err(Issue::SequenceRange);
        }
        if !report.options.data_set_name || report.data_set.is_none() {
            return Err(Issue::MissingOption("data-set-name"));
        }
        if !report.options.conf_rev || report.conf_rev.is_none() {
            return Err(Issue::MissingOption("conf-revision"));
        }
        if !report.options.reason_for_inclusion {
            return Err(Issue::MissingOption("reason-for-inclusion"));
        }
        if self.buffered {
            if !report.options.buffer_overflow || report.buffer_overflow.is_none() {
                return Err(Issue::MissingOption("buffer-overflow"));
            }
            if !report.options.entry_id || report.entry_id.is_none() {
                return Err(Issue::MissingOption("entryID"));
            }
            if report.entry_id.as_deref().is_some_and(|id| id.len() != 8) {
                return Err(Issue::EntryIdWidth);
            }
        } else if report.options.buffer_overflow || report.options.entry_id {
            return Err(Issue::BufferedOptionOnUrcb);
        }
        if report.data_set.as_deref() != Some(self.data_set.as_str()) {
            return Err(Issue::DataSet);
        }
        if report.conf_rev != Some(self.conf_rev) {
            return Err(Issue::ConfigurationRevision);
        }
        if report
            .entry_id
            .as_deref()
            .is_some_and(|entry| entry.iter().all(|byte| *byte == 0))
        {
            return Err(Issue::ZeroEntryId);
        }
        for member in &report.members {
            let expected = self.members.get(member.index).ok_or(Issue::MemberCount)?;
            if member
                .reference
                .as_deref()
                .is_some_and(|reference| reference != expected.as_str())
            {
                return Err(Issue::DataReference(member.index));
            }
            let reason = member.reason.as_ref().ok_or(Issue::MissingReason)?;
            if reason.unknown_set {
                return Err(Issue::UnknownReason);
            }
        }
        if report.buffer_overflow == Some(true) {
            return Err(Issue::BufferOverflow);
        }
        Ok(())
    }
}
