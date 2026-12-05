//! Explicit ordinary Ethernet subscription policy, independent of MMS transport.

use crate::{
    config::{config_error, PathStep},
    goose::{
        capture::Policy as CapturePolicy,
        catalog::{Bounds, Reference, WireSelection},
        group::Limits as GroupLimits,
        receiver::{Field as ReceiverField, Limits as ReceiverLimits},
    },
};
use ber::Limits as BerLimits;
use data::Limits as DataLimits;
use ng_gateway_sdk::{
    engineering::namespaces::NamespaceBasis,
    error::DriverResult,
    southward::{types::CollectionType, DriverConfig},
};
use ng_proto_iec61850::{
    asn1::{retention, Limits as DecodeLimits},
    ber,
    goose::{source, supervision, wire},
    mms::data,
};
use retention::Limits as RetentionLimits;
use serde::{Deserialize, Serialize};
use source::Policy;
use std::{collections::HashSet, iter};
use supervision::{Policy as SupervisionPolicy, Supervisor};
use wire::{Limits as WireLimits, Vlan};

/// A static observer selects an exact traffic domain; it does not emulate LPHD.Sim takeover.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TrafficDomain {
    /// Ordinary 8-1:2011 traffic: Reserved1.S and context-tag-7 are both false.
    Normal,
    /// Simulated 8-1:2011 traffic: Reserved1.S and context-tag-7 are both true.
    Simulated,
}

/// Tag absence is distinct from an IEEE 802.1Q priority tag with VID zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum Tag {
    Untagged,
    Tagged { identifier: u16, priority: u8 },
}

/// Complete source inputs contain identities and policies, never serialized type graphs or grants.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Source {
    /// Stable source identity within this complete immutable channel.
    pub id: String,
    /// Exact SCL, captured MMS and network coordinates.
    pub reference: Reference,
    /// Exact pinned namespace originals and explicit inspected rule basis.
    pub namespaces: NamespaceBasis,
    /// Independent actual unicast publisher MAC.
    pub publisher: [u8; 6],
    /// Explicit accepted tag presence and ordinary VID/PCP.
    pub tag: Tag,
    /// Fixed gateway observer domain under the captured mapping edition.
    pub traffic_domain: TrafficDomain,
    /// Multiplier in the original reception TAL expiry formula.
    pub tal_multiplier: u32,
    /// Additional subscriber tolerance in milliseconds.
    pub expiry_offset_ms: u32,
    /// Upper bound on an untrusted publisher TAL.
    pub max_tal_ms: u32,
    /// Forward complete observations required to restore Current after loss.
    pub recovery_confirmations: u8,
}

impl Source {
    pub(super) fn selection(&self) -> WireSelection {
        let simulated = self.traffic_domain == TrafficDomain::Simulated;
        WireSelection {
            publisher: self.publisher,
            vlan: match self.tag {
                Tag::Untagged => Vlan::Untagged,
                Tag::Tagged {
                    identifier,
                    priority,
                } => Vlan::Tagged {
                    identifier,
                    priority,
                    drop_eligible: false,
                },
            },
            reserved_one: if simulated { 0x8000 } else { 0 },
            reserved_two: 0,
            pdu_flag: simulated,
        }
    }

    pub(super) fn policy(&self, limits: &Limits) -> Policy {
        Policy {
            timing: SupervisionPolicy {
                tal_multiplier: self.tal_multiplier,
                offset_ms: self.expiry_offset_ms,
                max_tal_ms: self.max_tal_ms,
            },
            recovery_confirmations: self.recovery_confirmations,
            retention: RetentionLimits {
                max_depth: limits.compilation.max_depth,
                max_nodes: limits.max_type_nodes,
                max_bytes: limits.max_source_frame_bytes,
            },
        }
    }
}

/// Separate construction, complete output, simultaneous frame and decode envelopes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Limits {
    /// Original, graph, complete type and cumulative source compilation allowance.
    pub compilation: Bounds,
    /// Maximum simultaneously required source entries.
    pub max_sources: usize,
    /// Maximum complete registered point projection.
    pub max_points: usize,
    /// Maximum registered business devices.
    pub max_devices: usize,
    /// Complete retained catalog/cursor budget for one source.
    pub max_source_model_bytes: usize,
    /// Group routing, source models and connector construction capacity.
    pub max_group_model_bytes: usize,
    /// Maximum complete projected output from one source.
    pub max_source_output_bytes: usize,
    /// Simultaneous old and candidate sample capacity across the group.
    pub max_retained_sample_bytes: usize,
    /// Complete retained baseline or probe frame capacity for one source.
    pub max_source_frame_bytes: usize,
    /// Simultaneously retained frame capacity shared by every source.
    pub max_retained_frame_bytes: usize,
    /// Cumulative full type/value node count, including unprojected siblings.
    pub max_type_nodes: usize,
    /// Maximum complete ordered data-set slots.
    pub max_dataset_members: usize,
    /// One frame schema/BER allocation allowance.
    pub max_decode_bytes: usize,
    /// One frame cumulative BER/schema inspection allowance.
    pub max_decode_work: usize,
    /// Retry interval for an owned host-refused freshness delivery.
    pub freshness_retry_ms: u64,
}

impl Limits {
    pub(super) fn receiver(&self) -> ReceiverLimits {
        ReceiverLimits {
            max_points: self.max_points,
            max_devices: self.max_devices,
            max_model_bytes: self.max_source_model_bytes,
            max_type_depth: self.compilation.max_depth,
            max_type_nodes: self.max_type_nodes,
            max_output_bytes: self.max_source_output_bytes,
        }
    }

    pub(super) fn group(&self, capture: &CapturePolicy) -> GroupLimits {
        GroupLimits {
            max_sources: self.max_sources,
            max_points: self.max_points,
            max_model_bytes: self.max_group_model_bytes,
            max_retained_frame_bytes: self.max_retained_frame_bytes,
            max_retained_sample_bytes: self.max_retained_sample_bytes,
            decode: DecodeLimits {
                ber: BerLimits {
                    max_depth: self.compilation.max_depth,
                    max_nodes: self.max_type_nodes,
                    max_input_bytes: capture.max_frame_bytes,
                    max_allocation_bytes: self.max_decode_bytes,
                    max_work: self.max_decode_work,
                },
                max_items: self.max_type_nodes,
                max_allocation_bytes: self.max_decode_bytes,
                max_work: self.max_decode_work,
            },
            wire: WireLimits {
                max_frame_bytes: capture.max_frame_bytes,
                max_reference_bytes: 129,
                max_members: self.max_dataset_members,
                data: DataLimits {
                    max_depth: self.compilation.max_depth,
                    max_children: self.max_type_nodes,
                    max_string_bytes: capture.max_frame_bytes,
                    max_bit_string_bytes: capture.max_frame_bytes,
                    max_oid_bytes: 128,
                },
            },
            freshness_retry_ms: self.freshness_retry_ms,
        }
    }
}

/// All acquisition and supervision policies are mandatory; no transport-shape inference occurs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GooseConfig {
    /// Named physical interface and native count/byte/timestamp policy.
    pub capture: CapturePolicy,
    /// Every required independent source; none may be omitted from readiness.
    pub sources: Vec<Source>,
    /// Separate engineering, projection, retention and decode envelopes.
    pub limits: Limits,
    /// Absolute first initialization allowance for every required live source.
    pub initialization_timeout_ms: u64,
    /// Absolute first shutdown allowance retained across dropped waiters.
    pub shutdown_timeout_ms: u64,
    /// Maximum interval between physical interface/generation health checks.
    pub health_interval_ms: u64,
}
impl DriverConfig for GooseConfig {}

impl GooseConfig {
    pub(crate) fn validate(&self, collection: CollectionType) -> DriverResult<()> {
        self.capture.validate()?;
        let limits = &self.limits;
        if collection != CollectionType::Report
            || self.sources.is_empty()
            || !(1..=1024).contains(&limits.max_sources)
            || self.sources.len() > limits.max_sources
            || !(1..=65_536).contains(&limits.max_points)
            || !(1..=65_536).contains(&limits.max_devices)
            || !(1..=64).contains(&limits.compilation.max_depth)
            || !(1..=65_536).contains(&limits.max_dataset_members)
            || !(1..=10_000).contains(&limits.freshness_retry_ms)
            || !(1..=30_000).contains(&self.health_interval_ms)
            || !(1..=3_600_000).contains(&self.initialization_timeout_ms)
            || !(1..=300_000).contains(&self.shutdown_timeout_ms)
        {
            return Err(config_error("GOOSE requires bounded report acquisition, complete sources and explicit lifecycle deadlines"));
        }
        for bytes in [
            limits.compilation.max_original_bytes,
            limits.compilation.max_graph_bytes,
            limits.compilation.max_type_bytes,
            limits.compilation.max_catalog_bytes,
            limits.max_source_model_bytes,
            limits.max_group_model_bytes,
            limits.max_source_output_bytes,
            limits.max_retained_sample_bytes,
            limits.max_source_frame_bytes,
            limits.max_retained_frame_bytes,
            limits.max_decode_bytes,
        ] {
            if bytes == 0 || bytes > 1024 * 1024 * 1024 {
                return Err(config_error("GOOSE byte envelopes must be within 1..=1GiB"));
            }
        }
        if limits.compilation.max_work == 0
            || limits.max_type_nodes == 0
            || limits.max_decode_work == 0
            || limits.max_type_nodes > 16 * 1024 * 1024
        {
            return Err(config_error(
                "GOOSE compilation and decode work must be bounded",
            ));
        }
        let mut ids = HashSet::new();
        for source in &self.sources {
            source
                .namespaces
                .validate(
                    source.reference.declaration.digest,
                    source.reference.observation.digest,
                )
                .map_err(config_error)?;
            for name in [
                &source.reference.domain,
                &source.reference.control,
                &source.reference.access_point,
                &source.reference.subnetwork,
            ] {
                if name.is_empty()
                    || name.len() > 255
                    || !name.bytes().all(|value| (0x20..=0x7e).contains(&value))
                {
                    return Err(config_error(
                        "GOOSE source selection requires exact bounded visible names",
                    ));
                }
            }
            if source.reference.declaration.digest == source.reference.observation.digest {
                return Err(config_error(
                    "GOOSE declaration and observation must be separate originals",
                ));
            }
            if source.id.is_empty()
                || source.id.len() > 255
                || !source.id.bytes().all(|value| {
                    value.is_ascii_alphanumeric() || matches!(value, b'_' | b'-' | b'.')
                })
                || !ids.insert(source.id.as_str())
                || source.publisher == [0; 6]
                || source.publisher[0] & 1 != 0
                || !(2..=16).contains(&source.recovery_confirmations)
                || matches!(source.tag, Tag::Tagged {identifier, priority} if identifier > 4094 || priority > 7)
            {
                return Err(config_error("GOOSE source requires a unique bounded ID, unicast publisher and explicit ordinary tag/recovery policy"));
            }
            Supervisor::new(source.policy(limits).timing)
                .map_err(|cause| config_error(cause.to_string()))?;
        }
        Ok(())
    }
}

/// A complete field chooses one ordered slot and an exact semantic path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Field {
    /// Zero-based ordered slot; repeated data-set members remain distinct.
    pub member_index: usize,
    /// Exact component/index path within the complete selected member.
    pub path: Vec<PathStep>,
}
impl Field {
    pub(super) fn native(&self) -> ReceiverField {
        ReceiverField {
            member_index: self.member_index,
            path: self.path.clone(),
        }
    }
}

/// GOOSE header time cannot stand in for an absent member source-time selection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PointConfig {
    /// Exact immutable configured source identity.
    pub source_id: String,
    /// Required logical value member and path.
    pub value: Field,
    /// Optional actual member quality; missing quality remains Unknown.
    pub quality: Option<Field>,
    /// Optional actual member source time; missing time remains absent.
    pub time: Option<Field>,
}
impl PointConfig {
    pub(crate) fn validate(&self) -> DriverResult<()> {
        if self.source_id.is_empty() || self.source_id.len() > 255 {
            return Err(config_error(
                "GOOSE read point requires an exact bounded source ID",
            ));
        }
        for field in iter::once(&self.value)
            .chain(self.quality.as_ref())
            .chain(self.time.as_ref())
        {
            if field.member_index >= 65_536 || field.path.len() > 64 {
                return Err(config_error(
                    "GOOSE field exceeds ordered member/path policy",
                ));
            }
            for step in &field.path {
                if matches!(step, PathStep::Component(name) if name.is_empty() || name.len()>255 || !name.bytes().all(|value| (0x20..=0x7e).contains(&value)))
                {
                    return Err(config_error(
                        "GOOSE field component must be a bounded visible identifier",
                    ));
                }
            }
        }
        Ok(())
    }
}
