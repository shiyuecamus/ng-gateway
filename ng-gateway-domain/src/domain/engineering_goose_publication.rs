//! Reviewed complete GOOSE source-group intent, separate from native compiled authority.

use super::{
    engineering::{MappedDevice, MappedPoint},
    engineering_goose::SourceRequest,
};
use crate::enums::common::DataPointType;
use ng_gateway_sdk::engineering::{declarations::IedContract, AssetDigest};
use serde::{Deserialize, Serialize};

/// A fixed gateway observer domain does not emulate protection IED LPHD.Sim takeover.
#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TrafficDomain {
    Normal,
    Simulated,
}

/// Untagged and priority-tagged VID zero are distinct reviewed native identities.
#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum Tag {
    Untagged,
    Tagged { identifier: u16, priority: u8 },
}

/// One complete immutable source and explicit subscriber policy, with no qualification flag.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Source {
    /// Stable source-group binding identity.
    pub id: String,
    /// Exact SCL/captured MMS/NSD and control/network source selection.
    pub selection: SourceRequest,
    /// Independently established actual unicast publisher MAC.
    pub publisher: [u8; 6],
    /// Explicit accepted ordinary tag domain.
    pub tag: Tag,
    /// Fixed normal/simulated observation domain under qualified source rules.
    pub traffic_domain: TrafficDomain,
    /// Original-reception TAL tolerance multiplier.
    pub tal_multiplier: u32,
    /// Additional subscriber expiry tolerance in milliseconds.
    pub expiry_offset_ms: u32,
    /// Upper bound on untrusted publisher TAL.
    pub max_tal_ms: u32,
    /// Forward complete observations required after loss before restoring Current.
    pub recovery_confirmations: u8,
}

/// Exact scalar projection within one ordered complete source member.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Field {
    /// Zero-based slot; repeated members retain their separate positions.
    pub member_index: usize,
    /// Exact structural path, never a flattened suffix search.
    pub path: Vec<Step>,
}

/// Component identity and zero-based array indices remain explicit in the wire intent.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Step {
    Component(String),
    Index(u32),
}

/// A reviewed read-only point has one source and independent quality/source-time fields.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Point {
    /// Zero-based source ordinal; no database/source-ID guessing occurs.
    pub source_index: usize,
    /// Reviewed point display name.
    pub name: String,
    /// Reviewed point key, unique within its logical device.
    pub key: String,
    /// Explicit northward category.
    pub r#type: DataPointType,
    /// Optional display unit, with no numeric transform.
    pub unit: Option<String>,
    /// Required logical scalar value selection.
    pub value: Field,
    /// Optional actual member quality; absence remains Unknown.
    pub quality: Option<Field>,
    /// Optional actual member source time; GOOSE header time cannot substitute it.
    pub source_time: Option<Field>,
}

/// Complete channel publication replaces every required source and enabled point together.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MappingRequest {
    /// Exact domain-to-business-device names; protocol identities never become global display-name aliases.
    pub devices: Vec<Device>,
    /// Every required source participates in complete initialization and atomic publication.
    pub sources: Vec<Source>,
    /// Every enabled read projection must select an actual source.
    pub points: Vec<Point>,
}

/// A business device name is reviewed independently of the effective IEC logical-device domain.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Device {
    /// Exact effective protocol domain used by selected sources.
    pub domain: String,
    /// Reviewed globally distinct gateway business-device name.
    pub name: String,
}

/// Original captured declarations stay source-owned; none is a mutable admission grant.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MappedSource {
    /// Exact reviewed immutable and physical source intent.
    pub source: Source,
    /// Full actual captured documentary snapshot from that source's MMS original.
    pub declarations: CapturedSourceDeclarations,
    /// Every source/namespace/supporting original whose FK must remain owned by publication.
    pub dependencies: Vec<AssetDigest>,
}

/// Exact native documentary input preserves its complete capture snapshot identity and values.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CapturedSourceDeclarations {
    /// Digest of the full original capture-time publication/declaration snapshot.
    pub snapshot_digest: AssetDigest,
    /// Full host-verified historical IED contract, with independent part/document evidence.
    pub contract: IedContract,
}

/// Complete compiler output shares the coordinator's existing device/point identity space.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Mapping {
    /// Exact primary declaration original, independent of source observation digests.
    pub digest: AssetDigest,
    /// All selected logical devices, with no fabricated DB IDs.
    pub devices: Vec<MappedDevice>,
    /// Names align with compiled logical-device ordinals and remain part of the preview digest.
    pub device_names: Vec<String>,
    /// All compiled native read projections in proposal order.
    pub points: Vec<MappedPoint>,
    /// Complete source-specific captured evidence and dependency ownership.
    pub sources: Vec<MappedSource>,
}
