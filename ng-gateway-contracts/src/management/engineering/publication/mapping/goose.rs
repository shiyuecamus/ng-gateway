//! Managed GOOSE acquisition and captured source declarations.

use crate::management::channel::Sha256Digest;
use serde::{Deserialize, Serialize};

/// One independently established fixed observation domain.
#[derive(Clone, Copy, Deserialize, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum TrafficDomain {
    Normal,
    Simulated,
}

/// Untagged and tagged VID zero are distinct configurations.
#[derive(Clone, Copy, Deserialize, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Tag {
    Untagged {},
    Tagged { identifier: u16, priority: u8 },
}

/// Reviewed subscriber policy and exact native source selection.
#[derive(Deserialize, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Source<Text, Selection> {
    pub id: Text,
    pub selection: Selection,
    pub publisher: [u8; 6],
    pub tag: Tag,
    pub traffic_domain: TrafficDomain,
    pub tal_multiplier: u32,
    pub expiry_offset_ms: u32,
    pub max_tal_ms: u32,
    pub recovery_confirmations: u8,
}

/// One exact path axis, independently of any display text.
#[derive(Deserialize, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum Step {
    Component(String),
    Index(u32),
}

/// Bound scalar field within one ordered native source member.
#[derive(Deserialize, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Field {
    pub member_index: usize,
    pub path: Vec<Step>,
}

/// Point selection and independent quality and time evidence.
#[derive(Deserialize, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Point<Kind> {
    pub source_index: usize,
    pub name: String,
    pub key: String,
    #[cfg_attr(test, schemars(schema_with = "super::super::request::binary_code"))]
    pub r#type: Kind,
    pub unit: Option<String>,
    pub value: Field,
    pub quality: Option<Field>,
    pub source_time: Option<Field>,
}

/// Gateway display identity of a selected protocol domain.
#[derive(Deserialize, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Device {
    pub domain: String,
    pub name: String,
}

/// Complete reviewed source group and point bindings.
#[derive(Deserialize, Serialize)]
#[cfg_attr(
    test,
    derive(schemars::JsonSchema),
    schemars(rename = "GooseMappingRequest")
)]
#[serde(deny_unknown_fields)]
pub struct MappingRequest<Device, Source, Point> {
    pub devices: Vec<Device>,
    pub sources: Vec<Source>,
    pub points: Vec<Point>,
}

/// Compiled sources retain the exact historical declaration and its dependencies.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct MappedSourceView<Source, Contract, Dependencies> {
    pub source: Source,
    pub declarations: CapturedDeclarationsView<Contract>,
    pub dependencies: Dependencies,
}

/// Digest-bound declaration snapshot recovered from the captured observation.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct CapturedDeclarationsView<Contract> {
    pub snapshot_digest: Sha256Digest,
    pub contract: Contract,
}
