//! A feedback condition describes a fresh observed state, never an execution receipt.

use super::{access::Subject, target::ResolvedControlTarget};
use crate::{
    authentication::DispatchAuthorization,
    domain::action::Parameter,
    error::{NGError, NGResult},
};
use ng_gateway_models::{
    control::method::ActionTarget,
    identity::PointId,
    sample::FeedbackBasis,
    value::{data_type::DataType, NGValue},
};
use serde::{Deserialize, Serialize};
use serde_json::{value::RawValue, Value};
use std::collections::BTreeSet;

/// At most eight independent feedback points may guard one controlled object.
pub const MAX_CONDITIONS: usize = 8;
/// Each bounded original is admitted before the durable effect grant.
pub const MAX_ORIGINAL: usize = 8192;

/// Value binding must be explicit even if a target is readable and writable.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Expected {
    /// Compare with the logical point value requested before inverse scaling.
    Written,
    /// Compare with one typed logical input to a command or Method.
    Argument {
        /// Exact declared input name.
        key: String,
    },
    /// A declared logical value, independent of the control request.
    Constant {
        /// A scalar in the declared feedback type.
        value: Value,
    },
}

impl Expected {
    /// Bind only mandatory scalar parameters. Optional omission cannot establish an expected value.
    pub fn action_input(
        &self,
        target: &ActionTarget,
        parameters: &[Parameter],
    ) -> Option<DataType> {
        let Self::Argument { key } = self else {
            return None;
        };
        match target {
            ActionTarget::Parameters => parameters
                .iter()
                .find(|p| p.required && p.key == *key)
                .map(|input| input.transform_data_type.unwrap_or(input.data_type)),
            ActionTarget::OpcuaMethod(method) => method
                .signature
                .inputs
                .iter()
                .find(|input| input.name == *key && input.value_rank == -1 && !input.optional)
                .and_then(|input| input.data_type),
        }
    }
}

/// Time, identity and tolerance are bound before the user confirms.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    /// Exact point key on the same device, resolved to one immutable ID at publication.
    pub point_key: String,
    /// Explicit source for the expected logical state.
    pub expected: Expected,
    /// Required source proof, never inferred from a missing validity bit.
    pub basis: FeedbackBasis,
    /// Absolute tolerance in logical units. Accepted only for float points.
    pub tolerance: Option<f64>,
    /// A pre-existing match alone never constitutes a change.
    pub require_change: bool,
    /// A second matching fresh observation must confirm the duration.
    pub stable_ms: u32,
    /// Wait only for existing updates, within this bound.
    pub timeout_ms: u32,
}

/// Frozen proof requirement checked against the exact native point at review
/// and again against the converted model on activation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Requirement {
    /// Permanent point identity in this topology.
    pub point_id: PointId,
    /// The proof explicitly required by its feedback rule.
    pub basis: FeedbackBasis,
}

/// A stored declarative rule bound to an immutable production point and type.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    /// Actual database identifier of the read point.
    pub point_id: PointId,
    /// Logical type of the observed point after transformations.
    pub data_type: DataType,
    /// The reviewed rule.
    pub rule: Rule,
}

/// Deny malformed controls before allocating any execution resources.
fn invalid() -> NGError {
    NGError::ConfigurationError("invalid or ambiguous feedback condition".into())
}

impl Rule {
    /// A condition must identify an individual readable point at most once.
    pub fn validate(rules: &[Self]) -> NGResult<()> {
        let mut keys = BTreeSet::new();
        if rules.len() > MAX_CONDITIONS {
            return Err(invalid());
        }
        let name = |key: &str| {
            !key.trim().is_empty() && key.len() <= 256 && !key.chars().any(char::is_control)
        };
        for rule in rules {
            if !name(&rule.point_key)
                || !keys.insert(&rule.point_key)
                || !(1..=300_000).contains(&rule.timeout_ms)
                || rule.stable_ms >= rule.timeout_ms
                || rule.tolerance.is_some_and(|v| !v.is_finite() || v < 0.0)
                || match &rule.expected {
                    Expected::Constant { value } => {
                        value.is_null()
                            || value.is_object()
                            || value.is_array()
                            || value.as_str().is_some_and(|v| v.len() > 512)
                    }
                    Expected::Argument { key } => !name(key),
                    Expected::Written => false,
                }
            {
                return Err(invalid());
            }
        }
        Ok(())
    }
}

impl Binding {
    /// Validate an exact control input or a literal against the final feedback type.
    pub fn check(&self, subject: Subject, input_type: Option<DataType>) -> NGResult<()> {
        if self.rule.tolerance.is_some()
            && !matches!(self.data_type, DataType::Float32 | DataType::Float64)
        {
            return Err(invalid());
        }
        match &self.rule.expected {
            Expected::Written
                if subject == Subject::Point && input_type == Some(self.data_type) =>
            {
                Ok(())
            }
            Expected::Argument { .. }
                if subject == Subject::Action && input_type == Some(self.data_type) =>
            {
                Ok(())
            }
            Expected::Constant { value }
                if NGValue::try_from_json_scalar(self.data_type, value).is_some() =>
            {
                Ok(())
            }
            _ => Err(invalid()),
        }
    }

    /// Resolve the registered logical request. Never compare a raw wire number with a logical value.
    pub fn expected(&self, target: &ResolvedControlTarget) -> NGResult<NGValue> {
        let logical = match &self.rule.expected {
            Expected::Written => match target {
                ResolvedControlTarget::Point { logical, .. } => logical.as_ref(),
                _ => return Err(invalid()),
            },
            Expected::Argument { key } => target.argument(key).ok_or_else(invalid)?,
            Expected::Constant { value } => {
                return NGValue::try_from_json_scalar(self.data_type, value).ok_or_else(invalid)
            }
        };
        if logical.data_type() != self.data_type
            || matches!(logical, NGValue::String(v) if v.len() > 512)
            || matches!(logical, NGValue::Binary(v) if v.len() > 256)
        {
            return Err(invalid());
        }
        Ok(logical.clone())
    }
}

/// A bounded observation taken before any effective execution grant.
#[derive(Debug)]
pub struct Baseline {
    /// Bound production read point.
    pub point_id: PointId,
    /// Original baseline value, version, quality and generation.
    pub original: Box<RawValue>,
    /// Deadline of the passive feedback observation.
    pub deadline_ms: i64,
}

/// Issued by the original operation supervisor, after resolving current authority.
#[derive(Default)]
pub struct Dispatch {
    /// Human authorization. App operations have an independently bound source lease.
    pub authorization: Option<DispatchAuthorization>,
    /// Required exactly once, at the effective send phase.
    pub baselines: Vec<Baseline>,
}

/// End states report what the observation proves separately from the protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// The source has not granted an effecting phase.
    Waiting,
    /// Capture was enrolled, waiting for a fresh eligible sample.
    Pending,
    /// The requested observation was captured after the operation boundary.
    Satisfied,
    /// The same value was already established in the baseline.
    AlreadyMet,
    /// Additional provenance is required.
    Uncertain,
    /// A valid newer observation did not meet the predicate.
    Mismatch,
    /// No eligible observation arrived before the deadline.
    Expired,
    /// No effecting phase was granted.
    NotSent,
}

impl Verdict {
    /// Closed database vocabulary for immutable outcomes.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Pending => "pending",
            Self::Satisfied => "satisfied",
            Self::AlreadyMet => "already_met",
            Self::Uncertain => "uncertain",
            Self::Mismatch => "mismatch",
            Self::Expired => "expired",
            Self::NotSent => "not_sent",
        }
    }
}

/// Returned under the authenticated operation's original history owner.
#[derive(Clone, Debug, Serialize)]
pub struct Evidence {
    /// Stable feedback identity.
    pub point_id: PointId,
    /// Reviewed predicate for this specific operation.
    pub condition: Box<RawValue>,
    /// Actual original before executing, including an explicitly absent baseline.
    pub baseline: Option<Box<RawValue>>,
    /// Bound deadline, absent if dispatch was not attempted.
    pub deadline_ms: Option<String>,
    /// What can be proven about the resulting state.
    pub verdict: Verdict,
    /// Eligible observation or reason for uncertainty. Never a live reread.
    pub observation: Option<Box<RawValue>>,
}
