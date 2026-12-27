//! Managed MMS point intent, report reservation and preview data.

use crate::management::{channel::Sha256Digest, connection::DecimalU64};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Exact location of a native IEC field.
#[derive(Deserialize, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct FieldTarget<Components> {
    pub functional_constraint: Option<String>,
    pub domain: String,
    pub logical_node: String,
    pub path: Components,
}

/// An independent operator choice for select-before-operate control.
#[derive(Clone, Copy, Deserialize, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SelectionClass {
    OperateOnce,
    OperateMany,
}

/// Explicit CO policy and exact wide timeouts.
#[derive(Deserialize, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ControlPolicy {
    pub expected_control_model: u8,
    pub origin_category: u8,
    pub origin_identifier_hex: String,
    pub synchronism_check: bool,
    pub interlocking_check: bool,
    pub test: bool,
    pub sbo_class: Option<SelectionClass>,
    pub selection_timeout_ms: Option<DecimalU64>,
    pub termination_timeout_ms: Option<DecimalU64>,
}

/// A scalar read, parameter write, or governed control, each with its own exact input.
#[derive(Deserialize, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MappingPurpose<Leaf> {
    Read {
        value: Leaf,
        quality: Option<Leaf>,
        source_time: Option<Leaf>,
    },
    /// One business point. The explicit writer never comes from guessing a related name.
    ReadWrite {
        value: Leaf,
        quality: Option<Leaf>,
        source_time: Option<Leaf>,
        write: Leaf,
    },
    ParameterWrite {
        target: Leaf,
    },
    Control {
        target: Leaf,
        policy: ControlPolicy,
    },
}

/// One complete reviewed scalar mapping.
#[derive(Deserialize, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct PointMapping<Kind, Purpose> {
    pub name: String,
    pub key: String,
    #[cfg_attr(test, schemars(schema_with = "super::super::request::binary_code"))]
    pub r#type: Kind,
    pub unit: Option<String>,
    pub purpose: Purpose,
}

/// The requested reservation mechanism, preserving absence versus a timed BR.
#[derive(Clone, Copy, Deserialize, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReportReservation {
    UrUnreserved {},
    BrTimed { seconds: i16 },
    BrImplicitNoReservationField {},
}

/// Ordered member assignments for one proposal point.
#[derive(Deserialize, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ReportPointMapping {
    pub point_index: usize,
    pub value_member: usize,
    pub quality_member: Option<usize>,
    pub time_member: Option<usize>,
}

/// Explicit RCB owner, live identity expectation and ordered points.
#[derive(Deserialize, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ReportMapping {
    pub domain: String,
    pub logical_node: String,
    pub report_name: String,
    pub report_id: String,
    pub reservation: ReportReservation,
    pub points: Vec<ReportPointMapping>,
}

/// Prepare a complete bounded MMS mapping under the selected immutable source.
#[derive(Deserialize, Serialize)]
#[cfg_attr(
    test,
    derive(schemars::JsonSchema),
    schemars(rename = "MmsMappingRequest")
)]
#[serde(deny_unknown_fields)]
pub struct MappingRequest<Point, Report> {
    pub server: usize,
    pub access_point: Option<String>,
    pub points: Vec<Point>,
    pub reports: Vec<Report>,
}

/// Report reference and ordered native selectors compiled into the driver schema.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct MappedReportView<'a, Points> {
    #[cfg_attr(test, schemars(with = "crate::management::schema::JsonValue"))]
    pub rcb: &'a Value,
    pub kind: &'a str,
    pub report_id: &'a str,
    #[cfg_attr(test, schemars(with = "crate::management::schema::JsonValue"))]
    pub data_set: &'a Value,
    pub conf_rev: u32,
    pub reservation: ReportReservation,
    #[cfg_attr(test, schemars(with = "Vec<crate::management::schema::JsonValue>"))]
    pub members: &'a [Value],
    pub points: Points,
}

/// Bounded standalone mapping review with ordered device and point projections.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct MappingPreviewView<'a, Devices, Points, Reports> {
    pub digest: Sha256Digest,
    pub server: usize,
    pub access_point: Option<&'a str>,
    pub devices: Devices,
    pub points: Points,
    pub reports: Reports,
}
