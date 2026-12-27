//! Serialize asset metadata using its original catalog and response backing.

use ng_gateway_contracts::management::{
    channel::Sha256Digest,
    connection::DecimalU64,
    engineering::asset::{
        AssetInfoView, AssetPreviewView, AssetSourceView, CaptureDeclarations, NsdIdentityView,
        ServerPreviewView, XmlEncodingView,
    },
};
use ng_gateway_domain::domain::engineering::{
    AssetInfo, AssetPreview, AssetSource, ServerPreview, XmlEncoding,
};
use ng_gateway_sdk::engineering::{CapturedDeclarationProvenance, NsdIdentity};
use serde::{ser::SerializeSeq, Serialize, Serializer};

/// Keep the original catalog record alive while its management view is written.
pub(super) struct AssetInfoBody(pub AssetInfo);

impl Serialize for AssetInfoBody {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        asset_info(&self.0).serialize(serializer)
    }
}

/// Keep the admitted page and its bounded graph selection alive during transport.
pub(super) struct AssetPreviewBody(pub AssetPreview);

impl Serialize for AssetPreviewBody {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        AssetPreviewView {
            asset: asset_info(&self.0.asset),
            total_servers: self.0.total_servers,
            offset: self.0.offset,
            servers: Servers(&self.0.servers),
        }
        .serialize(serializer)
    }
}

struct Servers<'a>(&'a [ServerPreview]);

impl Serialize for Servers<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut output = serializer.serialize_seq(Some(self.0.len()))?;
        for server in self.0 {
            output.serialize_element(&ServerPreviewView {
                index: server.index,
                ied_name: server.ied_name.as_deref(),
                access_point_count: server.access_point_count,
                logical_device_count: server.logical_device_count,
                logical_node_count: server.logical_node_count,
                report_count: server.report_count,
                goose_count: server.goose_count,
            })?;
        }
        output.end()
    }
}

pub(super) fn asset_info(info: &AssetInfo) -> AssetInfoView<'_> {
    AssetInfoView {
        digest: Sha256Digest(info.digest.into()),
        size_bytes: DecimalU64(info.size_bytes),
        source: asset_source(&info.source),
        imported_by: &info.imported_by,
        created_at: info.created_at,
    }
}

fn asset_source(source: &AssetSource) -> AssetSourceView<'_> {
    match source {
        AssetSource::Document {} => AssetSourceView::Document {},
        AssetSource::Scl { profile, encoding } => AssetSourceView::Scl {
            profile,
            encoding: encoding_view(*encoding),
        },
        AssetSource::Nsd {
            schema,
            identity,
            encoding,
        } => AssetSourceView::Nsd {
            schema,
            identity: nsd_identity(identity),
            encoding: encoding_view(*encoding),
        },
        AssetSource::DraftMms {
            draft_id,
            draft_revision,
            endpoint,
            driver_sha256,
            capture_id,
            configuration_epoch,
            association_epoch,
            started_at,
            completed_at,
        } => AssetSourceView::DraftMms {
            draft_id: *draft_id,
            draft_revision: DecimalU64(*draft_revision),
            endpoint: endpoint.to_string(),
            driver_sha256: Sha256Digest((*driver_sha256).into()),
            capture_id: *capture_id,
            configuration_epoch,
            association_epoch,
            started_at: *started_at,
            completed_at: *completed_at,
        },
        AssetSource::Mms {
            channel_id,
            configuration_revision,
            capture_id,
            configuration_epoch,
            association_epoch,
            started_at,
            completed_at,
            declarations,
        } => AssetSourceView::Mms {
            channel_id: *channel_id,
            configuration_revision: DecimalU64((*configuration_revision).into()),
            capture_id: *capture_id,
            configuration_epoch,
            association_epoch,
            started_at: *started_at,
            completed_at: *completed_at,
            declarations: match declarations {
                CapturedDeclarationProvenance::Unrecorded {} => CaptureDeclarations::Unrecorded {},
                CapturedDeclarationProvenance::Published { snapshot_digest } => {
                    CaptureDeclarations::Published {
                        snapshot_digest: Sha256Digest((*snapshot_digest).into()),
                    }
                }
            },
        },
    }
}

fn encoding_view(encoding: XmlEncoding) -> XmlEncodingView {
    match encoding {
        XmlEncoding::Utf8 => XmlEncodingView::Utf8,
        XmlEncoding::Utf16Le => XmlEncodingView::Utf16Le,
        XmlEncoding::Utf16Be => XmlEncodingView::Utf16Be,
    }
}

fn nsd_identity(identity: &NsdIdentity) -> NsdIdentityView<'_> {
    match identity {
        NsdIdentity::Data {
            namespace,
            namespace_type,
            version,
            revision,
            release,
            publication_stage,
        } => NsdIdentityView::Data {
            namespace,
            namespace_type: namespace_type.as_deref(),
            version: *version,
            revision: *revision,
            release: *release,
            publication_stage,
        },
        NsdIdentity::Service {
            namespace,
            version,
            revision,
            release,
            publication_stage,
        } => NsdIdentityView::Service {
            namespace,
            version: *version,
            revision: *revision,
            release: *release,
            publication_stage,
        },
        NsdIdentity::Applicability { version, date } => NsdIdentityView::Applicability {
            version: *version,
            date,
        },
    }
}
