//! Deployment-owned commissioning policy. No network destinations are enabled by default.

use crate::error::{NGError, NGResult};
use ng_gateway_models::commissioning::Protocol;
use ng_gateway_sdk::delivery::readback::Reader;
use serde::Deserialize;
use std::{
    collections::HashSet,
    net::{IpAddr, SocketAddr},
};

/// A single non-production endpoint reached through a dedicated, restricted interface.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IsolatedTarget {
    /// The protocol authorized on this one endpoint.
    pub protocol: Protocol,
    /// Exact IP literal and service port. No subnet or resolver expansion.
    pub endpoint: SocketAddr,
    /// Source address assigned to the isolated interface.
    pub source_ip: IpAddr,
    /// Trusted OS interface, fixed by deployment rather than supplied by a client.
    pub interface: String,
    /// Exact TLS policy with pinned file references. A configured TLS target cannot downgrade.
    pub mms_tls: Option<serde_json::Value>,
}

/// Limits apply independently of normal collection, control and managed data ingress.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CommissioningSettings {
    /// Total slots for recoverable onboarding and short-lived management reviews.
    pub max_drafts: usize,
    /// Maximum distinct source snapshots in one draft, including in-progress transfers.
    pub max_sources: usize,
    /// Maximum source candidate count per draft.
    pub max_candidates: usize,
    /// Shared logical storage for sources, reviews, staged commands and lossless configuration archives.
    pub max_source_bytes: usize,
    /// Maximum original and staged work lifetime without further edits.
    pub draft_ttl_secs: u32,
    /// Absolute validity of a review before the operator must refresh it.
    pub preview_ttl_secs: u32,
    /// Maximum active production observation or isolated engineering tasks.
    pub max_tasks: usize,
    /// Absolute task lease, independent of browser lifetime.
    pub max_task_secs: u32,
    /// Shared upper bound for temporary source building and native sessions.
    pub max_task_bytes: usize,
    /// Maximum simultaneous verification windows, independent of discovery or control.
    pub max_verifications: usize,
    /// Aggregate queue and worker memory for retaining committed observations.
    pub verification_bytes: usize,
    /// Maximum passive window for collecting fresh production evidence.
    pub verification_secs: u32,
    /// Aggregate size of immutable evidence, excluding the configuration and original artifacts.
    pub max_evidence_bytes: usize,
    /// Default-deny set of exact, independently isolated lab endpoints.
    pub isolated_targets: Vec<IsolatedTarget>,
    /// Exact optional independent output readers. No implicit endpoints or credentials.
    pub readers: Vec<Reader>,
}

/// An installation-wide observation. Per-operator availability can be less
/// than the unoccupied capacity when a slot is reserved for another account.
#[derive(Debug, Clone, Copy)]
pub struct Occupancy {
    pub limit: u64,
    pub used: u64,
    pub available: u64,
}

impl Occupancy {
    /// A lowered ceiling blocks growth without hiding outstanding usage.
    pub fn measured(limit: u64, used: u64) -> Self {
        Self {
            limit,
            used,
            available: limit.saturating_sub(used),
        }
    }
}

/// Limits owned by the service that publishes independent original files.
#[derive(Debug, Clone, Copy)]
pub struct OriginalLimits {
    pub files: u64,
    pub bytes: u64,
}

/// Capacity if this precise review were confirmed at the current writer snapshot.
/// This forecast is not a reservation. Confirmation checks the actual ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublicationSpace {
    /// New history records and staged material becoming immutable.
    pub permanent_growth: u64,
    /// Permanent bytes from all publications, before optional background compaction.
    pub permanent_after: u64,
    /// Total occupied bytes after retiring this review and charging history.
    pub projected: u64,
    /// Maximum occupancy after both activity reservations.
    pub ceiling: u64,
    /// Still-unspent bytes protected for a future onboarding session.
    pub onboarding_reserve: u64,
    /// Still-unspent bytes protected for a future management change.
    pub editing_reserve: u64,
}

impl PublicationSpace {
    /// The projected total may equal the ceiling exactly.
    pub fn fits(self) -> bool {
        self.projected <= self.ceiling
    }
    /// Amount another change could add without consuming reserved space.
    pub fn remaining(self) -> u64 {
        self.ceiling.saturating_sub(self.projected)
    }
    /// Additional space required at the present reservation levels.
    pub fn shortfall(self) -> u64 {
        self.projected.saturating_sub(self.ceiling)
    }
}

/// The reviewed intent remains stable even if another operator consumes space.
#[derive(Debug, Clone)]
pub struct Assessed<T> {
    /// Immutable proposal bound to the confirmation.
    pub review: T,
    /// Current storage forecast, deliberately excluded from intent identity.
    pub storage: PublicationSpace,
}

/// Point-in-time information only. All permissions and capacities are rechecked on mutation.
#[derive(Debug)]
pub struct Capacity {
    pub onboarding: Occupancy,
    pub previews: Occupancy,
    pub source_bytes: Occupancy,
    pub original_files: Occupancy,
    pub original_bytes: Occupancy,
    pub evidence_bytes: Occupancy,
    pub history_bytes: u64,
    /// Effective installation ceiling after both minimum work reserves.
    pub publication_ceiling: u64,
    pub preview_bytes: u64,
    pub onboarding_available: u64,
    pub edit_available: u64,
    pub retirement_pending: bool,
}

/// Admission limits for a quick-edit review. Never copy endpoint or reader policies into the writer.
#[derive(Clone, Copy, Debug)]
pub struct EditLimits {
    /// All still-editable drafts across the installation.
    pub max_drafts: usize,
    /// Shared persisted source and review capacity.
    pub max_source_bytes: usize,
    /// Review lifetime measured from staging, including writer queue time.
    pub preview_ttl_secs: u32,
}

impl From<&CommissioningSettings> for EditLimits {
    fn from(settings: &CommissioningSettings) -> Self {
        Self {
            max_drafts: settings.max_drafts,
            max_source_bytes: settings.max_source_bytes,
            preview_ttl_secs: settings.preview_ttl_secs,
        }
    }
}

impl Default for CommissioningSettings {
    fn default() -> Self {
        Self {
            max_drafts: 128,
            max_sources: 64,
            max_candidates: 250_000,
            max_source_bytes: 512 * 1024 * 1024,
            draft_ttl_secs: 7 * 86_400,
            preview_ttl_secs: 900,
            max_tasks: 2,
            max_task_secs: 900,
            max_task_bytes: 128 * 1024 * 1024,
            max_verifications: 16,
            verification_bytes: 96 * 1024 * 1024,
            verification_secs: 300,
            max_evidence_bytes: 512 * 1024 * 1024,
            isolated_targets: Vec::new(),
            readers: Vec::new(),
        }
    }
}

impl CommissioningSettings {
    /// Reject overflows, ambiguous routes, cross-family endpoints and broad network grants.
    pub fn validate(&self) -> NGResult<()> {
        if !(2..=4096).contains(&self.max_drafts)
            || !(1..=256).contains(&self.max_sources)
            || !(1..=1_000_000).contains(&self.max_candidates)
            || !(4096..=i32::MAX as usize).contains(&self.max_source_bytes)
            || !(60..=90 * 86_400).contains(&self.draft_ttl_secs)
            || !(1..=self.draft_ttl_secs.min(3600)).contains(&self.preview_ttl_secs)
            || !(1..=32).contains(&self.max_tasks)
            || !(1..=86_400).contains(&self.max_task_secs)
            || !(4096..=1024 * 1024 * 1024).contains(&self.max_task_bytes)
            || !(1..=256).contains(&self.max_verifications)
            || !(1024 * 1024..=1024 * 1024 * 1024).contains(&self.verification_bytes)
            || !(1..=86400).contains(&self.verification_secs)
            || !(4096..=i32::MAX as usize).contains(&self.max_evidence_bytes)
            || self.isolated_targets.len() > 256
        {
            return Err(NGError::ConfigurationError(
                "invalid commissioning capacity or lifetime".into(),
            ));
        }
        let mut scopes = HashSet::new();
        if self.readers.len() > 4096
            || self
                .readers
                .iter()
                .any(|r| !r.valid() || !scopes.insert((r.app_id, r.revision, r.device_id)))
        {
            return Err(NGError::ConfigurationError(
                "invalid or duplicated output reader".into(),
            ));
        }
        let mut endpoints = HashSet::new();
        for target in &self.isolated_targets {
            let ip = target.endpoint.ip();
            if let Some(profile) = &target.mms_tls {
                if target.protocol != Protocol::Iec61850
                    || !profile.is_object()
                    || profile.get("privateKey").is_none()
                {
                    return Err(NGError::ConfigurationError(
                        "isolated MMS TLS requires an exact security profile".into(),
                    ));
                }
                super::check_public_config(profile)?;
            }
            if target.endpoint.port() == 0
                || ip.is_ipv4() != target.source_ip.is_ipv4()
                || ip.is_loopback() != target.source_ip.is_loopback()
                || [ip, target.source_ip].into_iter().any(|addr| {
                    addr.is_unspecified()
                        || addr.is_multicast()
                        || matches!(addr, IpAddr::V4(v) if v.is_broadcast())
                        || matches!(addr, IpAddr::V6(v) if v.to_ipv4_mapped().is_some())
                })
                || target.interface.is_empty()
                || target.interface.len() > 63
                || !target
                    .interface
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte))
                || !endpoints.insert(target.endpoint)
            {
                return Err(NGError::ConfigurationError(
                    "invalid or repeated isolated commissioning target".into(),
                ));
            }
        }
        Ok(())
    }
}

/// A trusted route can additionally restrict the exact TLS profile for its one endpoint.
impl IsolatedTarget {
    pub fn matches(&self, config: &serde_json::Value) -> bool {
        if self.protocol != Protocol::Iec61850 {
            return true;
        }
        match (
            config
                .pointer("/transport/kind")
                .and_then(serde_json::Value::as_str),
            self.mms_tls.as_ref(),
            config.pointer("/transport/security"),
        ) {
            (Some("tls"), Some(authorized), Some(selected)) => authorized == selected,
            (Some("tcp"), None, None) => true,
            _ => false,
        }
    }
}
