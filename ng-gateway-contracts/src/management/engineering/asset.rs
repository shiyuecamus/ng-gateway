//! Immutable source metadata and bounded server previews.

use super::super::{channel::Sha256Digest, connection::DecimalU64};
use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

/// Original document encoding, independent of the parser's in-memory encoding.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum XmlEncodingView {
    /// UTF-8, with or without a byte order mark.
    Utf8,
    /// Little-endian UTF-16.
    Utf16Le,
    /// Big-endian UTF-16.
    Utf16Be,
}

/// Role-specific namespace evidence derived from validated original bytes.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum NsdIdentityView<'a> {
    /// Data namespace coordinates and purpose.
    Data {
        /// Declared namespace identifier.
        namespace: &'a str,
        /// Declared namespace purpose when the schema supplies one.
        namespace_type: Option<&'a str>,
        /// Declared namespace version.
        version: u16,
        /// Declared namespace revision.
        revision: char,
        /// Declared namespace release.
        release: u8,
        /// Declared publication stage.
        publication_stage: &'a str,
    },
    /// Service namespace coordinates.
    Service {
        /// Declared namespace identifier.
        namespace: &'a str,
        /// Declared namespace version.
        version: u16,
        /// Declared namespace revision.
        revision: char,
        /// Declared namespace release.
        release: u8,
        /// Declared publication stage.
        publication_stage: &'a str,
    },
    /// Versioned applicability references.
    Applicability {
        /// Declared applicability version.
        version: u32,
        /// Declared applicability date.
        date: &'a str,
    },
}

/// Documentary evidence held by an immutable live capture.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CaptureDeclarations {
    /// The capture has no same-revision published declarations.
    Unrecorded {},
    /// Identity of the retained documentary snapshot.
    Published {
        /// SHA-256 identity of the exact snapshot bytes.
        snapshot_digest: Sha256Digest,
    },
}

/// Provenance supplied by the original import or capture owner.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AssetSourceView<'a> {
    /// Supporting material with immutable original bytes.
    Document {},
    /// Source validated against the declared SCL schema profile.
    Scl {
        /// Validating schema profile.
        profile: &'a str,
        /// Original document encoding.
        encoding: XmlEncodingView,
    },
    /// Source validated against the declared NSD schema.
    Nsd {
        /// Validating schema revision.
        schema: &'a str,
        /// Role and namespace evidence.
        identity: NsdIdentityView<'a>,
        /// Original document encoding.
        encoding: XmlEncodingView,
    },
    /// Isolated commissioning capture with no published documentary authority.
    DraftMms {
        /// Originating commissioning draft.
        #[cfg_attr(test, schemars(schema_with = "super::super::schema::uuid_text_schema"))]
        draft_id: Uuid,
        /// Revision on which the connection was explicitly requested.
        draft_revision: DecimalU64,
        /// Canonical original literal socket address.
        endpoint: String,
        /// Exact native driver artifact.
        driver_sha256: Sha256Digest,
        /// Host-issued capture identity.
        #[cfg_attr(test, schemars(schema_with = "super::super::schema::uuid_text_schema"))]
        capture_id: Uuid,
        /// Temporary connection configuration.
        #[cfg_attr(test, schemars(schema_with = "super::super::schema::count_schema"))]
        configuration_epoch: &'a str,
        /// Isolated connection generation.
        #[cfg_attr(test, schemars(schema_with = "super::super::schema::count_schema"))]
        association_epoch: &'a str,
        /// Start of the acquisition.
        #[cfg_attr(test, schemars(with = "String"))]
        started_at: DateTime<Utc>,
        /// Last successful directory step.
        #[cfg_attr(test, schemars(with = "String"))]
        completed_at: DateTime<Utc>,
    },
    /// Observed evidence from one admitted association.
    Mms {
        /// Channel whose live association supplied the observations.
        channel_id: i32,
        /// Installed revision used by the capture.
        configuration_revision: DecimalU64,
        /// Exact capture identity assigned by the host.
        #[cfg_attr(test, schemars(schema_with = "super::super::schema::uuid_text_schema"))]
        capture_id: Uuid,
        /// Configuration generation fenced by the capture owner.
        #[cfg_attr(test, schemars(schema_with = "super::super::schema::count_schema"))]
        configuration_epoch: &'a str,
        /// Association generation fenced by the capture owner.
        #[cfg_attr(test, schemars(schema_with = "super::super::schema::count_schema"))]
        association_epoch: &'a str,
        /// Time when observation started.
        #[cfg_attr(test, schemars(with = "String"))]
        started_at: DateTime<Utc>,
        /// Time when observation completed.
        #[cfg_attr(test, schemars(with = "String"))]
        completed_at: DateTime<Utc>,
        /// Captured documentary association and identity.
        declarations: CaptureDeclarations,
    },
}

/// Immutable asset metadata returned consistently by ingestion, capture and reads.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct AssetInfoView<'a> {
    /// Original-byte SHA-256 identity.
    pub digest: Sha256Digest,
    /// Exact original byte length.
    pub size_bytes: DecimalU64,
    /// Original classification and provenance.
    pub source: AssetSourceView<'a>,
    /// Principal recorded by the authenticated host.
    pub imported_by: &'a str,
    /// UTC commit time recorded by the catalog.
    #[cfg_attr(test, schemars(with = "String"))]
    pub created_at: DateTime<Utc>,
}

/// Declaration counts for one server in a bounded selection page.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct ServerPreviewView<'a> {
    /// Stable server position in the immutable source graph.
    pub index: usize,
    /// Declared IED name, distinct from live physical authority.
    pub ied_name: Option<&'a str>,
    /// Number of access points attached to this server.
    pub access_point_count: usize,
    /// Number of declared logical devices.
    pub logical_device_count: usize,
    /// Number of declared logical nodes.
    pub logical_node_count: usize,
    /// Number of declared report controls.
    pub report_count: usize,
    /// Number of declared GOOSE controls.
    pub goose_count: usize,
}

/// An immutable source with one admitted server-selection page.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct AssetPreviewView<'a, Servers> {
    /// Metadata shared with the original asset read.
    pub asset: AssetInfoView<'a>,
    /// Total server declarations in the source.
    pub total_servers: usize,
    /// Offset of this returned page.
    pub offset: usize,
    /// Bounded server declarations.
    pub servers: Servers,
}
