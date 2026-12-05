//! Explicit engineering and resource policy. Unsupported feature fields are errors.

use crate::goose::configuration::{GooseConfig, PointConfig as ConfigurationPointConfig};
use activation::Policy;
use model::{Limits as ModelLimits, Step};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{types::CollectionType, DriverConfig},
};
use ng_proto_iec61850::mms::{
    alternate::Selection,
    codec::{ObjectName, VariableDefinition},
    control::layout::{ControlObject, Model},
    model,
    report::{activation, rcb},
};
use rcb::Kind;
use rustls::pki_types::ServerName;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fmt::{Display, Formatter, Result as FmtResult},
    iter, mem,
    net::IpAddr,
    path::{Component, PathBuf},
    str as std_str,
    sync::Arc,
};

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MmsReference {
    pub domain: String,
    pub item: String,
}

impl MmsReference {
    fn validate(&self) -> DriverResult<()> {
        identifier(&self.domain)?;
        if self.item.is_empty() || self.item.len() > 255 || self.item.split('$').count() < 2 {
            return Err(config_error(
                "MMS item must be a bounded dollar-separated reference",
            ));
        }
        for part in self.item.split('$') {
            identifier(part)?;
        }
        Ok(())
    }

    pub(crate) fn display(&self) -> String {
        format!("{}/{}", self.domain, self.item)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReportKind {
    Buffered,
    Unbuffered,
}

impl From<ReportKind> for Kind {
    fn from(value: ReportKind) -> Self {
        match value {
            ReportKind::Buffered => Self::Buffered,
            ReportKind::Unbuffered => Self::Unbuffered,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum ReservationPolicy {
    UrUnreserved,
    BrTimed { seconds: i16 },
    BrImplicitNoReservationField,
}

impl From<ReservationPolicy> for Policy {
    fn from(value: ReservationPolicy) -> Self {
        match value {
            ReservationPolicy::UrUnreserved => Self::UrUnreserved,
            ReservationPolicy::BrTimed { seconds } => Self::BrTimed { seconds },
            ReservationPolicy::BrImplicitNoReservationField => Self::BrImplicitNoReservationField,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReportSource {
    pub rcb: MmsReference,
    pub kind: ReportKind,
    pub report_id: String,
    pub data_set: MmsReference,
    pub conf_rev: u32,
    pub reservation: ReservationPolicy,
    pub members: Vec<ReportMember>,
    /// Explicit value, quality and time membership for each enabled gateway point.
    pub points: Vec<ReportPoint>,
}

/// Ordered member identity includes array/component access; repetitions remain distinct slots.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReportMember {
    /// Actual base variable used by MMS GetVariableAccessAttributes.
    pub variable: MmsReference,
    /// Explicit semantic path selected by an unnamed, single-path AlternateAccess chain.
    /// Empty selects the whole variable; Index(0) always selects a concrete element.
    pub selection: Vec<PathStep>,
}

impl ReportMember {
    /// Validate syntax and tree-work policy before retaining runtime engineering.
    fn validate(&self, maximum_depth: usize) -> DriverResult<()> {
        self.variable.validate()?;
        if self.selection.len() > maximum_depth {
            return Err(config_error(
                "report member selection exceeds nesting policy",
            ));
        }
        for step in &self.selection {
            if let PathStep::Component(name) = step {
                identifier(name)?;
            }
        }
        Ok(())
    }

    /// Exact list-position comparison; named aggregates/ranges never become a scalar path.
    pub(crate) fn matches_definition(&self, actual: &VariableDefinition<'_>) -> DriverResult<bool> {
        if !matches!(&actual.name, ObjectName::Domain { domain, item } if &**domain == self.variable.domain.as_str() && &**item == self.variable.item.as_str())
        {
            return Ok(false);
        }
        let mut access = actual.alternate_access.as_ref();
        for expected in &self.selection {
            let Some(current) = access else {
                return Ok(false);
            };
            let [entry] = current.entries.as_slice() else {
                return Err(config_error(
                    "aggregate AlternateAccess is not a single IEC report member path",
                ));
            };
            if entry.component_name.is_some() {
                return Err(config_error(
                    "named AlternateAccess is not an IEC report member path",
                ));
            }
            if !matches!((&entry.selection, expected), (Selection::Component(actual), PathStep::Component(expected)) if &**actual == expected.as_str())
                && !matches!((&entry.selection, expected), (Selection::Index(actual), PathStep::Index(expected)) if actual == expected)
            {
                return Ok(false);
            }
            access = entry.nested.as_ref();
        }
        Ok(access.is_none())
    }
}

impl Display for ReportMember {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        write!(output, "{}/{}", self.variable.domain, self.variable.item)?;
        for step in &self.selection {
            match step {
                PathStep::Component(name) => write!(output, "${name}")?,
                PathStep::Index(index) => write!(output, "({index})")?,
            }
        }
        Ok(())
    }
}

/// Explicitly binds one gateway point's semantic fields to ordered data-set members.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReportPoint {
    /// Registered gateway point to be built from this RCB's ordered members.
    pub point_id: i32,
    /// Data-set member that contains the configured logical value.
    pub value_member: usize,
    /// Data-set member that contains the configured quality path.
    pub quality_member: Option<usize>,
    /// Data-set member that contains the configured source-time path.
    pub time_member: Option<usize>,
}

impl ReportSource {
    fn validate(&self, limits: &Limits) -> DriverResult<()> {
        self.rcb.validate()?;
        self.data_set.validate()?;
        if self.conf_rev == 0
            || self.report_id.is_empty()
            || self.report_id.len() > 1024
            || self
                .report_id
                .bytes()
                .any(|byte| !(0x20..=0x7e).contains(&byte))
            || self.members.is_empty()
            || self.members.len() > limits.max_dataset_members
            || self.points.is_empty()
            || self.points.len() > limits.max_points
        {
            return Err(config_error(
                "IEC report source identity or member count is invalid",
            ));
        }
        let functions = self.rcb.item.split('$').collect::<Vec<_>>();
        if functions.len() < 3
            || functions[1]
                != match self.kind {
                    ReportKind::Buffered => "BR",
                    ReportKind::Unbuffered => "RP",
                }
        {
            return Err(config_error(
                "RCB MMS item functional constraint differs from its kind",
            ));
        }
        if !matches!(
            (self.kind, self.reservation),
            (ReportKind::Unbuffered, ReservationPolicy::UrUnreserved)
                | (
                    ReportKind::Buffered,
                    ReservationPolicy::BrTimed { seconds: 1.. }
                )
                | (
                    ReportKind::Buffered,
                    ReservationPolicy::BrImplicitNoReservationField
                )
        ) {
            return Err(config_error(
                "RCB reservation policy differs from its report kind",
            ));
        }
        for member in &self.members {
            member.validate(usize::from(limits.max_nesting))?;
        }
        let mut points = HashSet::new();
        for point in &self.points {
            if point.point_id <= 0
                || !points.insert(point.point_id)
                || point.value_member >= self.members.len()
                || point
                    .quality_member
                    .is_some_and(|index| index >= self.members.len())
                || point
                    .time_member
                    .is_some_and(|index| index >= self.members.len())
            {
                return Err(config_error(
                    "report point identity or field member index is invalid",
                ));
            }
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum Transport {
    /// Explicit unencrypted transport; this is never a TLS failure fallback.
    Tcp { host: String, port: u16 },
    /// Mutual TLS has a separate identity, pinned files and complete trust policy.
    Tls {
        host: String,
        port: u16,
        security: Box<TlsConfig>,
    },
}

/// One immutable operator-managed material reference; private bytes never enter JSON.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TlsFile {
    /// Absolute source path; relative paths and parent traversal are rejected.
    pub path: PathBuf,
    /// Lowercase SHA-256 of the complete original file, checked after every bounded read.
    pub sha256: String,
}

impl TlsFile {
    /// Bound references before file access; a digest never substitutes for crypto validation.
    pub(crate) fn validate(&self) -> DriverResult<()> {
        if !self.path.is_absolute()
            || self.path.as_os_str().len() > 4096
            || self
                .path
                .components()
                .any(|part| matches!(part, Component::ParentDir))
            || self.sha256.len() != 64
            || !self
                .sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(config_error(
                "TLS files require absolute bounded paths and lowercase SHA-256",
            ));
        }
        Ok(())
    }
}

/// An explicit protocol set; unsupported versions cannot silently negotiate plaintext.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TlsVersion {
    /// TLS 1.2 with the selected provider's current supported cipher suites.
    Tls12,
    /// TLS 1.3; 0-RTT and cross-identity resumption remain disabled.
    Tls13,
}

/// Independent complete-material count and byte admission, enforced before allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TlsLimits {
    /// Maximum encoded bytes per referenced file.
    pub max_file_bytes: usize,
    /// Cumulative encoded material across identity, key, anchors and CRLs.
    pub max_material_bytes: usize,
    /// Maximum parsed certificates across all chains and roots.
    pub max_certificates: usize,
    /// Maximum parsed CRLs across all input files.
    pub max_revocation_lists: usize,
}

impl Default for TlsLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: 256 * 1024,
            max_material_bytes: 1024 * 1024,
            max_certificates: 32,
            max_revocation_lists: 16,
        }
    }
}

/// One MMS trust realm; OPC UA identities and global system roots are not consulted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TlsConfig {
    /// Explicit DNS/IP certificate identity, independent of the literal TCP destination.
    pub server_name: String,
    /// PEM certificate chain with the client leaf first.
    pub client_certificate: TlsFile,
    /// PEM PKCS#8/PKCS#1/SEC1 private key, read under a private-file permission boundary.
    pub private_key: TlsFile,
    /// Explicit CA roots for this server trust realm only.
    pub trust_anchors: Vec<TlsFile>,
    /// Complete signed CRLs; unknown status and expired nextUpdate fail closed.
    pub revocation_lists: Vec<TlsFile>,
    /// Explicit pinned CA signer certificates authenticate CRL knowledge without adding TLS roots.
    pub revocation_issuers: Vec<TlsFile>,
    /// Nonempty explicit allowed protocol versions.
    pub versions: Vec<TlsVersion>,
    /// Active material/time validation interval; unchanged content is never auto-reloaded.
    pub material_check_interval_ms: u64,
    /// Absolute budget for one owned material operation; retries cannot renew it.
    pub material_timeout_ms: u64,
    /// Resource policy is separate from authentication and certificate validity.
    #[serde(default)]
    pub limits: TlsLimits,
}

impl TlsConfig {
    /// Bound encoded/DER/key/verifier state, two policy owners and a live original-file sweep.
    /// This measures logical material obligations, not allocations hidden inside crypto libraries.
    pub(crate) fn material_envelope_bytes(&self, encoded_bytes: usize) -> DriverResult<usize> {
        if encoded_bytes > self.limits.max_material_bytes {
            return Err(config_error("TLS encoded material exceeds its admission"));
        }
        let mut policy_bytes = mem::size_of::<Self>()
            + self.server_name.len()
            + self.versions.len() * mem::size_of::<TlsVersion>();
        for source in iter::once(&self.client_certificate)
            .chain(iter::once(&self.private_key))
            .chain(&self.trust_anchors)
            .chain(&self.revocation_issuers)
            .chain(&self.revocation_lists)
        {
            policy_bytes = policy_bytes
                .checked_add(mem::size_of::<TlsFile>())
                .and_then(|bytes| bytes.checked_add(source.path.as_os_str().len()))
                .and_then(|bytes| bytes.checked_add(source.sha256.len()))
                .ok_or_else(|| config_error("TLS policy byte reservation overflow"))?;
        }
        encoded_bytes
            .checked_mul(4)
            .and_then(|bytes| bytes.checked_add(self.limits.max_file_bytes))
            .and_then(|bytes| {
                policy_bytes
                    .checked_mul(2)
                    .and_then(|policy| bytes.checked_add(policy))
            })
            .and_then(|bytes| bytes.checked_add(128 * 1024))
            .ok_or_else(|| config_error("TLS material byte reservation overflow"))
    }

    /// Validate the complete policy without IO before desired-state publication.
    pub(crate) fn validate(&self) -> DriverResult<()> {
        if !cfg!(any(target_os = "linux", target_os = "macos")) {
            return Err(config_error(
                "MMS TLS private-file ACL admission is unavailable on this platform",
            ));
        }
        if self.server_name.is_empty()
            || self.server_name.len() > 255
            || ServerName::try_from(self.server_name.as_str()).is_err()
            || !(1..=16).contains(&self.trust_anchors.len())
            || !(1..=16).contains(&self.revocation_lists.len())
            || !(1..=16).contains(&self.revocation_issuers.len())
            || !(1..=2).contains(&self.versions.len())
            || self.versions.iter().collect::<HashSet<_>>().len() != self.versions.len()
            || !(100..=60_000).contains(&self.material_check_interval_ms)
            || !(100..=5000).contains(&self.material_timeout_ms)
            || !(1024..=1024 * 1024).contains(&self.limits.max_file_bytes)
            || self.limits.max_material_bytes < self.limits.max_file_bytes
            || self.limits.max_material_bytes > 16 * 1024 * 1024
            || !(3..=256).contains(&self.limits.max_certificates)
            || !(1..=256).contains(&self.limits.max_revocation_lists)
        {
            return Err(config_error(
                "TLS identity, revocation, versions or resource policy is invalid",
            ));
        }
        let mut paths = HashSet::new();
        for file in iter::once(&self.client_certificate)
            .chain(iter::once(&self.private_key))
            .chain(&self.trust_anchors)
            .chain(&self.revocation_lists)
            .chain(&self.revocation_issuers)
        {
            file.validate()?;
            if !paths.insert(&file.path) {
                return Err(config_error("TLS material paths cannot overlap roles"));
            }
        }
        Ok(())
    }
}
/// Selectors are actual octets, represented as hexadecimal in engineering JSON.
/// Missing values mean omission, not an inferred IEC edition's default selector.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Association {
    pub calling_transport: Option<String>,
    pub called_transport: Option<String>,
    pub calling_session: Option<String>,
    pub called_session: Option<String>,
    pub calling_presentation: Option<String>,
    pub called_presentation: Option<String>,
    pub calling_ap_title: Option<String>,
    pub called_ap_title: Option<String>,
    pub calling_ae_qualifier: Option<i64>,
    pub called_ae_qualifier: Option<i64>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Limits {
    pub max_devices: usize,
    pub max_points: usize,
    pub max_roots: usize,
    /// Aggregate retained engineering and verified type-tree allocation charge.
    pub max_schema_bytes: usize,
    pub max_pdu_bytes: usize,
    pub max_nesting: u8,
    pub max_read_variables: usize,
    /// AccessResult fields in one unconfirmed MMS InformationReport.
    pub max_report_results: usize,
    /// Ordered members in one engineered or discovered MMS data set.
    pub max_dataset_members: usize,
    pub max_report_sources: usize,
    /// Absolute time budget for one RCB reservation and enable sequence.
    pub report_activation_timeout_ms: u64,
    /// Absolute time budget for one source's GI request and complete baseline.
    pub report_gi_timeout_ms: u64,
    /// Absolute time budget for the entire report activation and GI startup.
    pub report_startup_timeout_ms: u64,
    /// Delay between complete readback sweeps of every enabled RCB.
    pub report_health_interval_ms: u64,
    /// Absolute budget for one complete RCB readback sweep.
    pub report_health_scan_timeout_ms: u64,
    pub max_pending_reports: usize,
    pub max_segments_per_report: usize,
    pub report_segment_timeout_ms: u64,
    pub max_array_elements: u32,
    pub max_discovery_pages: usize,
    pub max_discovery_names: usize,
    /// Proposed MMS confirmed-request window, reduced by the peer's response.
    pub max_outstanding_requests: u16,
    /// Bound for a transmitted request whose caller has already timed out.
    pub retired_response_grace_ms: u64,
    /// Retain exact CO correlation and durable termination evidence after its caller expires.
    pub control_evidence_grace_ms: u64,
    pub max_pending_jobs: usize,
    /// Pending control intents admitted to the association owner.
    pub max_pending_controls: usize,
    /// Total retained bytes charged across admitted control intents.
    pub max_control_queue_bytes: usize,
    /// Observational jobs retained through active and retired MMS requests.
    pub max_pending_queries: usize,
    /// Aggregate retained observation input; each admission reserves its complete boundary.
    pub max_query_queue_bytes: usize,
    pub max_queued_points: usize,
    /// Shared output charge, retained through pending reply delivery.
    pub max_batch_bytes: usize,
    /// Non-correlated MMS messages that one confirmed exchange may process.
    pub max_interleaved_events: usize,
    pub max_interleaved_bytes: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_devices: 1024,
            max_points: 4096,
            max_roots: 1024,
            max_schema_bytes: 8 * 1024 * 1024,
            max_pdu_bytes: 65000,
            max_nesting: 10,
            max_read_variables: 32,
            max_report_results: 4096,
            max_dataset_members: 1024,
            max_report_sources: 64,
            report_activation_timeout_ms: 30_000,
            report_gi_timeout_ms: 30_000,
            report_startup_timeout_ms: 300_000,
            report_health_interval_ms: 30_000,
            report_health_scan_timeout_ms: 10_000,
            max_pending_reports: 16,
            max_segments_per_report: 64,
            report_segment_timeout_ms: 5_000,
            max_array_elements: 4096,
            max_discovery_pages: 256,
            max_discovery_names: 65536,
            max_outstanding_requests: 4,
            retired_response_grace_ms: 5000,
            control_evidence_grace_ms: 5000,
            max_pending_jobs: 4,
            max_pending_controls: 4,
            max_control_queue_bytes: 1024 * 1024,
            max_pending_queries: 2,
            max_query_queue_bytes: 64 * 1024,
            max_queued_points: 8192,
            max_batch_bytes: 16 * 1024 * 1024,
            max_interleaved_events: 4096,
            max_interleaved_bytes: 16 * 1024 * 1024,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
/// Association and operation policy owned only by the MMS implementation.
pub struct MmsConfig {
    pub transport: Transport,
    pub association: Association,
    #[serde(default)]
    pub report_sources: Vec<ReportSource>,
    #[serde(default)]
    pub limits: Limits,
}

/// Mandatory wire discriminant; neither transport shape nor acquisition selects a protocol.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "protocol", rename_all = "camelCase", deny_unknown_fields)]
pub enum ChannelConfig {
    /// MMS collection or engineered RCB reporting, independently selected by collection_type.
    Mms(Box<MmsConfig>),
    /// Ordinary multicast subscription has separate immutable source and capture policy.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Goose(Box<GooseConfig>),
}

impl DriverConfig for MmsConfig {}
impl MmsConfig {
    pub(crate) fn validate(&self, collection_type: CollectionType) -> DriverResult<()> {
        let (host, port) = match &self.transport {
            Transport::Tcp { host, port } => (host, port),
            Transport::Tls {
                host,
                port,
                security,
            } => {
                security.validate()?;
                (host, port)
            }
        };
        if host.is_empty() || host.len() > 253 || host.parse::<IpAddr>().is_err() || *port == 0 {
            return Err(config_error("TCP host must be an IPv4/IPv6 literal and port must be nonzero; DNS is not supported"));
        }
        for (value, max) in [
            (&self.association.calling_transport, 32),
            (&self.association.called_transport, 32),
            (&self.association.calling_session, 16),
            (&self.association.called_session, 16),
            (&self.association.calling_presentation, 16),
            (&self.association.called_presentation, 16),
        ] {
            if let Some(value) = value {
                selector(value, max)?;
            }
        }
        for title in [
            &self.association.calling_ap_title,
            &self.association.called_ap_title,
        ]
        .into_iter()
        .flatten()
        {
            oid(title)?;
        }
        let l = &self.limits;
        if l.max_devices == 0
            || l.max_devices > 65536
            || l.max_points == 0
            || l.max_points > 65536
            || l.max_roots == 0
            || l.max_roots > l.max_points
            || !(512..=1024 * 1024).contains(&l.max_pdu_bytes)
            || !(1..=12).contains(&l.max_nesting)
            || l.max_read_variables == 0
            || l.max_read_variables > 1024
            || l.max_report_results == 0
            || l.max_report_results > 65_536
            || l.max_dataset_members == 0
            || l.max_dataset_members > 65_536
            || l.max_report_sources == 0
            || l.max_report_sources > 1024
            || !(1..=300_000).contains(&l.report_activation_timeout_ms)
            || !(1..=300_000).contains(&l.report_gi_timeout_ms)
            || !(1..=3_600_000).contains(&l.report_startup_timeout_ms)
            || !(1_000..=3_600_000).contains(&l.report_health_interval_ms)
            || !(100..=300_000).contains(&l.report_health_scan_timeout_ms)
            || l.max_pending_reports == 0
            || l.max_pending_reports > 1024
            || l.max_segments_per_report == 0
            || l.max_segments_per_report > 1024
            || !(1..=300_000).contains(&l.report_segment_timeout_ms)
            || l.max_array_elements == 0
            || l.max_array_elements > 16384
            || l.max_schema_bytes == 0
            || l.max_schema_bytes > 256 * 1024 * 1024
            || l.max_discovery_pages == 0
            || l.max_discovery_pages > 4096
            || l.max_discovery_names == 0
            || l.max_discovery_names > 1_000_000
            || l.max_outstanding_requests == 0
            || l.max_outstanding_requests > 16
            || !(1..=60_000).contains(&l.retired_response_grace_ms)
            || !(1..=300_000).contains(&l.control_evidence_grace_ms)
            || l.max_pending_jobs == 0
            || l.max_pending_jobs > 64
            || l.max_pending_controls == 0
            || l.max_pending_controls > 64
            || l.max_control_queue_bytes == 0
            || l.max_control_queue_bytes > 64 * 1024 * 1024
            || !(1..=64).contains(&l.max_pending_queries)
            || !(32 * 1024..=16 * 1024 * 1024).contains(&l.max_query_queue_bytes)
            || l.max_queued_points < l.max_points
            || l.max_queued_points > 1_000_000
            || l.max_batch_bytes == 0
            || l.max_batch_bytes > 256 * 1024 * 1024
            || l.max_interleaved_events == 0
            || l.max_interleaved_events > 65_536
            || l.max_interleaved_bytes == 0
            || l.max_interleaved_bytes > 256 * 1024 * 1024
        {
            return Err(config_error(
                "IEC 61850 resource limits exceed the supported bounded ranges",
            ));
        }
        if self.report_sources.len() > l.max_report_sources
            || matches!(collection_type, CollectionType::Collection)
                && !self.report_sources.is_empty()
            || matches!(collection_type, CollectionType::Report) && self.report_sources.is_empty()
        {
            return Err(config_error(
                "IEC report sources differ from channel mode or quota",
            ));
        }
        let mut blocks = HashSet::new();
        let mut report_ids = HashSet::new();
        for source in &self.report_sources {
            source.validate(l)?;
            if !blocks.insert((&source.rcb.domain, &source.rcb.item))
                || !report_ids.insert(source.report_id.as_str())
            {
                return Err(config_error(
                    "RCB instance or RptID is bound more than once",
                ));
            }
        }
        Ok(())
    }
}
/// One gateway Device binds exactly one MMS logical-device domain.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceConfig {
    pub logical_device: String,
}
impl DeviceConfig {
    pub(crate) fn validate(&self) -> DriverResult<()> {
        identifier(&self.logical_device)
    }
}

/// Array traversal is performed against the returned, verified type tree. No
/// unsupported MMS AlternateAccess request is synthesized from an index.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PathStep {
    Component(String),
    Index(u32),
}

impl<'a> From<&'a PathStep> for Step<'a> {
    fn from(step: &'a PathStep) -> Self {
        match step {
            PathStep::Component(name) => Self::Component(name),
            PathStep::Index(index) => Self::Index(*index),
        }
    }
}

impl From<&Limits> for ModelLimits {
    fn from(limits: &Limits) -> Self {
        Self {
            max_depth: usize::from(limits.max_nesting),
            max_array_elements: limits.max_array_elements,
            max_bytes: limits.max_schema_bytes,
        }
    }
}
/// One IEC point purpose. A control object is never a polled FCDA.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "configuration",
    rename_all = "camelCase",
    deny_unknown_fields
)]
pub enum PointConfig {
    Read(ReadPointConfig),
    ParameterWrite(ParameterWritePointConfig),
    Control(ControlPointConfig),
    /// Ordered GOOSE member projection; this purpose is always read-only.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    GooseRead(ConfigurationPointConfig),
}

/// The read-only MMS value and optional quality/time projection.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReadPointConfig {
    pub object_reference: String,
    pub functional_constraint: String,
    #[serde(default)]
    pub value_path: Vec<PathStep>,
    pub quality_path: Option<Vec<PathStep>>,
    pub time_path: Option<Vec<PathStep>>,
}

/// An exact writable FCDA; this never names a CO service or a status value.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ParameterWritePointConfig {
    pub object_reference: String,
    pub functional_constraint: String,
}

/// The expected IEC control object and explicit operator-side service policy.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ControlPointConfig {
    pub object_reference: String,
    pub expected_control_model: u8,
    pub origin_category: u8,
    pub origin_identifier_hex: String,
    pub synchronism_check: bool,
    pub interlocking_check: bool,
    pub test: bool,
    pub sbo_class: Option<SboClass>,
    pub selection_timeout_ms: Option<u64>,
    pub termination_timeout_ms: Option<u64>,
}

/// The remote SBO selection lifetime after a successful Select.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SboClass {
    OperateOnce,
    OperateMany,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct RootReference {
    pub domain: Arc<str>,
    pub item: Arc<str>,
}
impl ReadPointConfig {
    pub(crate) fn validate(&self) -> DriverResult<RootReference> {
        // CO includes SBO selection reads; observation must never trigger selection.
        if !matches!(
            self.functional_constraint.as_str(),
            "ST" | "MX" | "SP" | "SV" | "CF" | "DC" | "SG" | "SE" | "SR" | "OR" | "BL" | "EX"
        ) {
            return Err(config_error(
                "Unsupported functional constraint; CO, report blocks and control are not polled",
            ));
        }
        let (domain, object) = self.object_reference.split_once('/').ok_or_else(|| {
            config_error(
                "objectReference must be the actual MMS logical-device name followed by /LN.DO[.DA]",
            )
        })?;
        identifier(domain)?;
        let parts = object.split('.').collect::<Vec<_>>();
        if parts.len() < 2 || parts.len() > 32 {
            return Err(config_error(
                "objectReference must include logical node and data object",
            ));
        }
        for part in &parts {
            identifier(part)?;
        }
        for path in [
            Some(&self.value_path),
            self.quality_path.as_ref(),
            self.time_path.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            if path.len() > 32 {
                return Err(config_error("point traversal path exceeds 32 components"));
            }
            for step in path {
                if let PathStep::Component(name) = step {
                    identifier(name)?;
                }
            }
        }
        let item = format!(
            "{}${}${}",
            parts[0],
            self.functional_constraint,
            parts[1..].join("$")
        );
        if item.len() > 255 {
            return Err(config_error("MMS item identifier exceeds 255 octets"));
        }
        Ok(RootReference {
            domain: Arc::from(domain),
            item: Arc::from(item),
        })
    }
    pub(crate) fn source_id(&self, root: &RootReference) -> DriverResult<Arc<str>> {
        serde_json::to_string(&(
            "iec61850.mms",
            root.domain.as_ref(),
            root.item.as_ref(),
            &self.value_path,
            &self.quality_path,
            &self.time_path,
        ))
        .map(Arc::from)
        .map_err(|error| config_error(error.to_string()))
    }
}

impl ParameterWritePointConfig {
    /// Validate one writable parameter FCDA without inferring write permission.
    pub(crate) fn validate(&self) -> DriverResult<RootReference> {
        if !matches!(self.functional_constraint.as_str(), "SP" | "SV" | "CF") {
            return Err(config_error(
                "parameter Write requires SP, SV or CF; CO, status and setting groups are separate services",
            ));
        }
        let (domain, object) = self.object_reference.split_once('/').ok_or_else(|| {
            config_error("parameter Write needs an MMS logical device and LN.DO.DA")
        })?;
        identifier(domain)?;
        let parts = object.split('.').collect::<Vec<_>>();
        if !(3..=32).contains(&parts.len()) {
            return Err(config_error(
                "parameter Write must target one exact data attribute",
            ));
        }
        for part in &parts {
            identifier(part)?;
        }
        if parts.iter().skip(2).any(|component| {
            matches!(
                *component,
                "stVal"
                    | "ctlVal"
                    | "SBO"
                    | "SBOw"
                    | "Oper"
                    | "Cancel"
                    | "ctlModel"
                    | "sboClass"
                    | "sboTimeout"
                    | "operTimeout"
            )
        }) {
            return Err(config_error(
                "parameter Write path traverses a control or status attribute",
            ));
        }
        let item = format!(
            "{}${}${}",
            parts[0],
            self.functional_constraint,
            parts[1..].join("$")
        );
        if item.len() > 255 {
            return Err(config_error("parameter Write MMS item exceeds 255 octets"));
        }
        Ok(RootReference {
            domain: Arc::from(domain),
            item: Arc::from(item),
        })
    }
}

impl ControlPointConfig {
    /// Validate the declared object and policy before any online service probe.
    pub(crate) fn validate(&self) -> DriverResult<ControlObject> {
        let (domain, reference) = self
            .object_reference
            .split_once('/')
            .ok_or_else(|| config_error("control object needs an MMS logical device and LN.DO"))?;
        let [logical_node, data_object] =
            <[&str; 2]>::try_from(reference.split('.').collect::<Vec<_>>())
                .map_err(|_| config_error("control object must name LN.DO, not an attribute"))?;
        identifier(domain)?;
        identifier(logical_node)?;
        identifier(data_object)?;
        let object = ControlObject::new(domain, &format!("{logical_node}$CO${data_object}"))
            .map_err(|cause| config_error(cause.to_string()))?;
        let model = Model::try_from(self.expected_control_model)
            .map_err(|cause| config_error(cause.to_string()))?;
        if self.origin_category > 8 {
            return Err(config_error(
                "control origin category exceeds the IEC range",
            ));
        }
        selector(&self.origin_identifier_hex, 64)?;
        let selected = matches!(model, Model::SelectNormal | Model::SelectEnhanced);
        let enhanced = matches!(model, Model::DirectEnhanced | Model::SelectEnhanced);
        if selected != self.sbo_class.is_some()
            || selected != self.selection_timeout_ms.is_some()
            || enhanced != self.termination_timeout_ms.is_some()
            || self
                .selection_timeout_ms
                .is_some_and(|value| !(1..=3_600_000).contains(&value))
            || self
                .termination_timeout_ms
                .is_some_and(|value| !(1..=3_600_000).contains(&value))
        {
            return Err(config_error(
                "control selection/termination policy differs from ctlModel or bounded deadlines",
            ));
        }
        Ok(object)
    }
}
pub(crate) fn identifier(value: &str) -> DriverResult<()> {
    if value.is_empty()
        || value.len() > 255
        || value
            .bytes()
            .any(|b| !(0x21..=0x7e).contains(&b) || matches!(b, b'$' | b'/' | b'.' | b'[' | b']'))
    {
        return Err(config_error(
            "IEC object components must be nonempty visible identifiers without path delimiters",
        ));
    }
    Ok(())
}
pub(crate) fn selector(value: &str, max: usize) -> DriverResult<Vec<u8>> {
    if !value.len().is_multiple_of(2) || value.len() / 2 > max {
        return Err(config_error(
            "selector must be even-length hexadecimal within its octet limit",
        ));
    }
    value
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|part| {
            let text = std_str::from_utf8(part)
                .map_err(|_| config_error("selector is not hexadecimal"))?;
            u8::from_str_radix(text, 16).map_err(|_| config_error("selector is not hexadecimal"))
        })
        .collect()
}
pub(crate) fn oid(text: &str) -> DriverResult<Vec<u8>> {
    let arcs = text
        .split('.')
        .map(|arc| {
            arc.parse::<u64>()
                .map_err(|_| config_error("AP title must be a dotted decimal OBJECT IDENTIFIER"))
        })
        .collect::<DriverResult<Vec<_>>>()?;
    if !(2..=32).contains(&arcs.len()) || arcs[0] > 2 || (arcs[0] < 2 && arcs[1] > 39) {
        return Err(config_error("invalid AP-title OID arcs"));
    }
    let first = arcs[0]
        .checked_mul(40)
        .and_then(|value| value.checked_add(arcs[1]))
        .ok_or_else(|| config_error("AP-title OID first subidentifier overflow"))?;
    let mut bytes = Vec::new();
    for mut arc in iter::once(first).chain(arcs[2..].iter().copied()) {
        let mut encoded = [0u8; 10];
        let mut start = 9;
        encoded[start] = (arc & 0x7f) as u8;
        arc >>= 7;
        while arc != 0 {
            start -= 1;
            encoded[start] = (arc & 0x7f) as u8 | 0x80;
            arc >>= 7;
        }
        bytes.extend_from_slice(&encoded[start..]);
    }
    if bytes.len() > 128 {
        return Err(config_error("AP-title OID exceeds 128 octets"));
    }
    Ok(bytes)
}
pub(crate) fn config_error(message: impl Into<String>) -> DriverError {
    DriverError::ConfigurationError(message.into())
}
