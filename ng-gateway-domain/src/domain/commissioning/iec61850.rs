//! A sealed IEC mapping keeps the original asset, editable intent and exact native compilation separate.

use super::{
    candidate::{coordinate, validate_entry},
    check_public_config, invalid, Draft,
};
use crate::{
    domain::{
        channel::NewChannel,
        engineering_publication::{
            PublicationAcquisition, PublicationMapping, PublicationRequest, PublicationTarget,
        },
    },
    enums::common::{AccessMode, CollectionType},
    error::{engineering::EngineeringError, NGResult},
    ports::engineering::EngineeringOutput,
};
use ng_gateway_models::commissioning::{Entry, EntryKind, Protocol};
use ng_gateway_runtime::admission::ByteLease;
use ng_gateway_sdk::engineering::AssetDigest;
use serde::Serialize;
use uuid::Uuid;

/// Lightweight pointer included in a resumable draft. Only this mapping contributes to review.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct MappingRef {
    /// One sealed source with a candidate at each reviewed point ordinal.
    pub source_id: Uuid,
    /// Original SCL or captured MMS content, never compiled candidate JSON.
    pub asset: AssetDigest,
    /// Number of explicitly mapped points.
    pub points: usize,
    /// Digest of the complete normalized request.
    pub intent: [u8; 32],
    /// Digest of the compiled proposal.
    pub binding: [u8; 32],
}

/// A saved worksheet can be reopened from the draft or from its exact installed base.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorksheetOrigin {
    /// A still editable proposal, or its committed receipt.
    Draft,
    /// The exact prior channel revision selected when creating an extension.
    Installed,
}

/// Driver-neutral engineering work for the editor. Loading it performs no discovery or activation.
pub struct Worksheet {
    /// The authentic SCL or MMS original.
    pub asset: AssetDigest,
    /// Exact proposal bound to this original. The caller must stage a new target separately.
    pub request: PublicationRequest,
}

/// Exact normalized proposal retained under the caller's original byte budget.
pub struct Stored {
    /// Draft-specific reference.
    pub reference: MappingRef,
    /// Original, typed publication selection.
    pub request: String,
    /// Charged through deserialization and complete model validation.
    pub credit: ByteLease,
}

/// A complete, independently recompiled source, usable only with its reviewed draft and driver.
pub struct Project {
    /// Storage witness and authority retained until the writer completes.
    pub stored: Stored,
    /// Typed proposal used during this compilation.
    pub request: PublicationRequest,
    /// Native graph retained by the real mapping lane.
    pub mapping: EngineeringOutput<PublicationMapping>,
}

impl PublicationRequest {
    /// Validate the native target against the enclosing draft, independently of the HTTP adapter.
    pub fn check_target(&self, draft: &Draft) -> NGResult<()> {
        if draft.protocol != Protocol::Iec61850 {
            return Err(invalid("IEC engineering requires an IEC 61850 draft"));
        }
        match (&self.target, draft.channel_id, draft.base_revision) {
            (PublicationTarget::Create, None, None) => {}
            (
                PublicationTarget::Extend {
                    channel_id,
                    base_revision,
                },
                Some(id),
                Some(revision),
            ) if *channel_id == id && i64::from(*base_revision) == revision => {}
            _ => {
                return Err(invalid(
                    "the engineering proposal targets another channel or revision",
                ))
            }
        }
        check_public_config(&self.channel.connection_config)?;
        Ok(())
    }

    /// Report membership is supplied only by the mapping compiler after permanent IDs are resolved.
    pub fn connection(&self) -> NewChannel {
        let channel = &self.channel;
        NewChannel {
            status: channel.status,
            name: channel.name.clone(),
            driver_id: channel.driver_id,
            collection_type: match &self.acquisition {
                PublicationAcquisition::Mms { mapping, .. } if mapping.reports.is_empty() => {
                    CollectionType::Collection
                }
                _ => CollectionType::Report,
            },
            period: channel.period,
            report_type: channel.report_type,
            connection_policy: channel.connection_policy.clone(),
            driver_config: channel.connection_config.clone(),
        }
    }
}

impl PublicationMapping {
    /// Exact independently compiled row. The draft ordinal remains a local coordinate.
    pub fn candidate(&self, index: usize) -> NGResult<Entry> {
        let point = self
            .points
            .get(index)
            .ok_or(EngineeringError::Integrity("missing mapped point"))?;
        let device = self
            .devices
            .get(point.device_index)
            .ok_or(EngineeringError::Integrity("missing mapped logical device"))?;
        let entry = Entry {
            native_id: coordinate(Protocol::Iec61850, &device.domain, &point.driver_config)?,
            parent: device.domain.clone(),
            label: point.name.clone(),
            purpose: EntryKind::Point,
            key: Some(point.key.clone()),
            data_type: Some(point.data_type),
            unit: point.unit.clone(),
            readable: point.access_mode != AccessMode::Write,
            writable: point.access_mode != AccessMode::Read,
            configuration: point.driver_config.clone(),
            sample: None,
            unavailable: None,
        };
        validate_entry(&entry)?;
        Ok(entry)
    }
}
