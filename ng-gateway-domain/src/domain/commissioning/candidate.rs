//! Stable source projections and explicit, non-destructive selection intent.

use super::{check_public_config, comparison::Reconciled, invalid, valid_text};
use crate::{domain::control::feedback::Rule, enums::common::AccessMode, error::NGResult};
use ng_gateway_models::{
    commissioning::{
        binding::Native, Acquisition, Disposition, Entry, EntryKind, ObservedValue, Protocol,
    },
    value::data_type::DataType,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use uuid::Uuid;

/// An offline point declaration has no fields for runtime samples, quality or provenance.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Declaration {
    /// Display name supplied in the project.
    pub name: String,
    /// Proposed business key on the selected device.
    pub key: String,
    /// Native value type.
    pub data_type: DataType,
    /// Engineering unit if known.
    pub unit: Option<String>,
    /// Native configuration, interpreted by the selected protocol.
    pub driver_config: Value,
    /// The reviewed per-coordinate access declaration. Omission is read only.
    pub access_mode: Option<AccessMode>,
    /// Optional native device identity, such as the common address.
    pub device: Option<String>,
}

/// Exact fields that define the server-side result set, including bulk selection.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CandidateFilter {
    /// Optional authenticated inventory. It remains separate from a publication preview.
    pub inventory_id: Option<Uuid>,
    /// Apply an inventory partition to the original source positions.
    pub disposition: Option<Disposition>,
    /// Optional directory parent. The empty string identifies the root.
    pub parent: Option<String>,
    /// Literal search expression, not a SQL pattern.
    pub search: Option<String>,
    /// Optional fixed entry role.
    pub purpose: Option<EntryKind>,
    /// Exclude rows not included in the current selection.
    #[serde(default)]
    pub selected_only: bool,
}

impl CandidateFilter {
    /// Bound a filter before it is retained or used in a query.
    pub fn validate(&self) -> NGResult<()> {
        if self.inventory_id.is_some_and(|id| id.is_nil())
            || self.disposition.is_some() && self.inventory_id.is_none()
        {
            return Err(invalid(
                "inventory filtering requires a current comparison identity",
            ));
        }
        if self
            .parent
            .as_ref()
            .is_some_and(|s| s.len() > 4096 || s.contains('\0'))
            || self
                .search
                .as_ref()
                .is_some_and(|s| s.len() > 256 || s.contains('\0'))
        {
            return Err(invalid("candidate filter is too long or contains a NUL"));
        }
        Ok(())
    }
}

/// Deletions and changes of physical address are always single, deliberate choices.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Intent {
    /// Create a distinct item or retain an exact unchanged match.
    Add,
    /// Rebind this precise installed point, preserving its business identity.
    Associate {
        /// Existing point in the original device.
        point_id: i32,
    },
    /// Remove only this exact reviewed match in the same device.
    Remove {
        /// Existing point or action with matching role and coordinate.
        existing_id: i32,
    },
}

/// Explicit value override. Absence of the outer field leaves an existing value intact.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(
    tag = "kind",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Override<T> {
    /// Use the given value even when it is zero or false.
    Set(T),
    /// Remove an optional value.
    Clear,
}

/// User intent for one row. The acquisition facts themselves are immutable.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    /// One of the local devices in the draft.
    pub device_ref: String,
    /// Reviewed field choices cannot be manufactured by an ordinary row edit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconciled: Option<Reconciled>,
    /// Add, rebind or explicitly retire.
    pub intent: Intent,
    /// Override the display name.
    pub name: Option<String>,
    /// Proposal for a new business key only.
    pub key: Option<String>,
    /// A measured native type cannot be silently overridden.
    pub data_type: Option<DataType>,
    /// New points default to read only. Writes require independent evidence.
    pub access: Option<AccessMode>,
    /// Explicit user override of the unit.
    pub unit: Option<Override<String>>,
    /// Logical affine multiplier.
    pub scale: Option<Override<f64>>,
    /// Logical affine increment.
    pub offset: Option<Override<f64>>,
    /// Logical bool or sign reversal.
    pub negate: Option<bool>,
    /// An explicitly configured native write binding, distinct from a read address.
    pub write_binding: Option<Value>,
    /// Ordered, explicit feedback conditions bound after resolving every new point.
    #[serde(default)]
    pub feedback: Vec<Rule>,
    /// Exact application identities to grant. Local execution still requires authorization.
    #[serde(default)]
    pub applications: Vec<i32>,
}

impl Selection {
    /// Check override shape independently of the selected protocol and topology.
    pub fn validate(&self) -> NGResult<()> {
        Rule::validate(&self.feedback)?;
        if !valid_text(&self.device_ref, 128)
            || self.name.as_ref().is_some_and(|s| !valid_text(s, 256))
            || self.key.as_ref().is_some_and(|s| !valid_text(s, 256))
            || matches!(&self.unit, Some(Override::Set(unit)) if !valid_text(unit, 64))
            || matches!(self.scale, Some(Override::Set(n)) if !n.is_finite() || n == 0.0)
            || matches!(self.offset, Some(Override::Set(n)) if !n.is_finite())
            || !self.feedback.is_empty()
                && (self.intent != Intent::Add
                    || self.access.is_none_or(|mode| mode == AccessMode::Read))
            || self.applications.len() > 128
            || self.applications.iter().any(|id| *id <= 0)
            || self.applications.iter().collect::<BTreeSet<_>>().len() != self.applications.len()
        {
            return Err(invalid("invalid or repeated candidate override"));
        }
        if let Some(binding) = &self.write_binding {
            check_public_config(binding)?;
        }
        let id = match self.intent {
            Intent::Add => return Ok(()),
            Intent::Associate { point_id } => point_id,
            Intent::Remove { existing_id } => existing_id,
        };
        if id <= 0
            || self.key.is_some()
            || self.write_binding.is_some()
            || !self.applications.is_empty()
            || self.access.is_some_and(|a| a != AccessMode::Read)
        {
            return Err(invalid(
                "rebind and removal cannot transfer a key or control grant",
            ));
        }
        Ok(())
    }
}

/// Frozen row identifiers or the full filter with explicit exclusions.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "snake_case", deny_unknown_fields)]
pub enum Range {
    /// One or more explicit ordinals in one sealed source.
    Rows {
        /// Unique positive row indices.
        ordinals: Vec<u32>,
    },
    /// Exact filter as displayed, bound to the original source and draft revision.
    Matching {
        /// Only publishable candidates can be selected through a filter.
        filter: CandidateFilter,
        /// Explicit exceptions on any page.
        except: Vec<u32>,
    },
}

/// A batch cannot silently turn a read into a broad write authorization.
#[derive(Debug, Clone, Serialize)]
pub struct SelectionChange {
    /// One immutable acquisition.
    pub source_id: Uuid,
    /// Scope selected in the UI.
    pub range: Range,
    /// A missing selection means unselect, without any production deletion.
    pub selection: Option<Selection>,
}

impl SelectionChange {
    /// Bulk updates may choose a device and read candidates only.
    pub fn validate(&self) -> NGResult<()> {
        let (ordinals, single) = match &self.range {
            Range::Rows { ordinals } => {
                if ordinals.is_empty() {
                    return Err(invalid("select at least one candidate"));
                }
                (ordinals, ordinals.len() == 1)
            }
            Range::Matching { filter, except } => {
                filter.validate()?;
                (except, false)
            }
        };
        if ordinals.len() > 4096
            || ordinals.contains(&0)
            || ordinals.iter().collect::<BTreeSet<_>>().len() != ordinals.len()
        {
            return Err(invalid("invalid selection ordinals"));
        }
        if let Some(choice) = &self.selection {
            choice.validate()?;
            if !single
                && (choice.intent != Intent::Add
                    || choice.reconciled.is_some()
                    || choice.key.is_some()
                    || choice.name.is_some()
                    || choice.access.is_some_and(|mode| mode != AccessMode::Read)
                    || choice.write_binding.is_some()
                    || !choice.feedback.is_empty()
                    || !choice.applications.is_empty())
            {
                return Err(invalid(
                    "select each write, action, removal or association separately",
                ));
            }
        }
        Ok(())
    }
}

/// Validate an immutable candidate before it is admitted to a draft.
pub fn validate_entry(entry: &Entry) -> NGResult<()> {
    if !valid_text(&entry.native_id, 4096)
        || !valid_text(&entry.label, 1024)
        || entry.parent.len() > 4096
        || entry.parent.contains('\0')
        || entry.key.as_ref().is_some_and(|s| !valid_text(s, 256))
        || entry.unit.as_ref().is_some_and(|s| !valid_text(s, 64))
        || entry
            .unavailable
            .as_ref()
            .is_some_and(|s| !valid_text(s, 2048))
        || !entry.configuration.is_object()
    {
        return Err(invalid(
            "invalid native coordinate, display fields or configuration",
        ));
    }
    check_public_config(&entry.configuration)?;
    if let Some(sample) = &entry.sample {
        if entry.purpose != EntryKind::Point || entry.writable {
            return Err(invalid(
                "a source sample must be a non-authorizing point observation",
            ));
        }
        validate_sample(sample)?;
    }
    Ok(())
}

/// A quality-only report must never inherit the preceding value. A monitored
/// item with a zero-length queue cannot establish coverage.
fn validate_sample(sample: &ObservedValue) -> NGResult<()> {
    check_public_config(&sample.value)?;
    if sample.value_present == sample.value.is_null()
        || sample
            .source_time
            .as_ref()
            .is_some_and(|v| !valid_text(v, 256))
        || sample
            .origin
            .as_ref()
            .and_then(|o| o.source_id.as_deref())
            .is_some_and(|v| !valid_text(v, 4096))
    {
        return Err(invalid(
            "invalid source observation value, clock or identifier",
        ));
    }
    if let Some(raw) = sample.quality.as_ref().and_then(|q| q.raw.as_ref()) {
        if !valid_text(&raw.protocol, 256)
            || raw.bit_len == 0
            || usize::from(raw.bit_len).div_ceil(8) != raw.bytes.len()
        {
            return Err(invalid("inconsistent source quality bits"));
        }
    }
    match sample.acquisition {
        Acquisition::OpcuaSubscription {
            requested_publishing_ms,
            requested_queue_size,
            revised_sampling_ms,
            revised_publishing_ms,
            revised_queue_size,
            ..
        } => {
            if requested_publishing_ms == 0
                || requested_queue_size == 0
                || revised_queue_size == 0
                || !revised_sampling_ms.is_finite()
                || revised_sampling_ms < 0.0
                || !revised_publishing_ms.is_finite()
                || revised_publishing_ms <= 0.0
            {
                return Err(invalid("invalid OPC UA monitored item revision"));
            }
        }
        Acquisition::Iec104 { cause, .. } => {
            if !(1..=63).contains(&cause) || sample.quality.as_ref().and_then(|q| q.test).is_none()
            {
                return Err(invalid("missing IEC 104 transmission evidence"));
            }
        }
        Acquisition::OpcuaRead
        | Acquisition::MmsRead
        | Acquisition::MmsReport
        | Acquisition::Goose => {}
    }
    Ok(())
}

/// Invalid native identity must fail before a declaration can enter any source.
pub fn coordinate(protocol: Protocol, parent: &str, configuration: &Value) -> NGResult<String> {
    Native::try_from((protocol, configuration))
        .and_then(|point| point.coordinate(parent))
        .map_err(|cause| invalid(&cause.to_string()))
}

#[cfg(test)]
mod tests {
    use super::{validate_sample, Acquisition, ObservedValue};
    use ng_gateway_models::sample::{QualityValidity, RawQuality, SourceQuality};
    use serde_json::Value;
    use std::sync::Arc;

    #[test]
    fn a_partial_report_may_lack_a_value_but_never_claim_an_impossible_receipt() {
        let mut report = ObservedValue {
            acquisition: Acquisition::MmsReport,
            quality: Some(SourceQuality {
                validity: QualityValidity::Invalid,
                test: Some(false),
                raw: Some(RawQuality {
                    protocol: Arc::from("iec61850.quality"),
                    bytes: Arc::from([0x40, 0]),
                    bit_len: 13,
                }),
            }),
            value_present: false,
            value: Value::Null,
            origin: None,
            source_time: None,
            received_ms: 7,
        };
        assert!(validate_sample(&report).is_ok());
        report.value_present = true;
        assert!(validate_sample(&report).is_err());
        report.value = Value::Bool(false);
        assert!(validate_sample(&report).is_ok());
        if let Some(quality) = &mut report.quality {
            if let Some(raw) = &mut quality.raw {
                raw.bit_len = 17;
            }
        }
        assert!(validate_sample(&report).is_err());
        report.quality = None;
        report.acquisition = Acquisition::Iec104 {
            cause: 3,
            originator: 0,
            negative: false,
        };
        assert!(validate_sample(&report).is_err());
        for (sampling, publishing, queue, accepted) in [
            (0.0, 100.125, 1, true),
            (200.5, 250.0, 4, true),
            (-0.1, 100.0, 4, false),
            (f64::NAN, 100.0, 4, false),
            (1.0, f64::INFINITY, 4, false),
            (50.0, 0.0, 4, false),
            (50.0, 100.0, 0, false),
        ] {
            report.acquisition = Acquisition::OpcuaSubscription {
                requested_sampling_ms: 75,
                requested_publishing_ms: 100,
                requested_queue_size: 4,
                revised_sampling_ms: sampling,
                revised_publishing_ms: publishing,
                revised_queue_size: queue,
                discard_oldest: false,
            };
            assert_eq!(validate_sample(&report).is_ok(), accepted);
        }
    }
}
