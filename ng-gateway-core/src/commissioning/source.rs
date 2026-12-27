//! Offline input validation and the single staging path for frozen source pages.

use super::CommissioningService;
use chrono::Utc;
use ng_gateway_domain::{
    domain::{
        commissioning::{
            candidate::{coordinate, validate_entry, Declaration},
            invalid, Authority, Draft, DraftVersion, Edit, Source,
        },
        engineering::AssetSource,
    },
    enums::common::AccessMode,
    error::{engineering::EngineeringError, NGError, NGResult},
    ports::engineering::Engineering,
};
use ng_gateway_models::commissioning::{Coverage, Entry, EntryKind, Protocol, SourceKind};
use ng_gateway_sdk::engineering::AssetDigest;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::io::{ErrorKind as StdErrorKind, Result as StdResult, Write};
use uuid::Uuid;

/// The future that owns the source also owns its parsed fields and input until the writer accepts them.
pub(super) struct Acquisition {
    pub source: Source,
    pub entries: Vec<Entry>,
}

/// Validate and normalize a single unobserved declaration before staging.
pub(super) fn declaration(protocol: Protocol, row: Declaration) -> NGResult<Entry> {
    let parent = row.device.unwrap_or_default();
    let native_id = coordinate(protocol, &parent, &row.driver_config)?;
    let access = row.access_mode.unwrap_or(AccessMode::Read);
    let entry = Entry {
        native_id,
        parent,
        label: row.name,
        purpose: EntryKind::Point,
        key: Some(row.key),
        data_type: Some(row.data_type),
        unit: row.unit,
        readable: access != AccessMode::Write,
        writable: access != AccessMode::Read,
        configuration: row.driver_config,
        sample: None,
        unavailable: None,
    };
    validate_entry(&entry)?;
    Ok(entry)
}

impl Acquisition {
    /// Offline records cannot synthesize an observation, a signature, or a control result.
    pub(super) fn manual(
        protocol: Protocol,
        label: String,
        rows: Vec<Declaration>,
    ) -> NGResult<Self> {
        if rows.is_empty() {
            return Err(invalid("an engineering table must contain points"));
        }
        let mut entries = Vec::with_capacity(rows.len());
        for row in rows {
            let entry = declaration(protocol, row)?;
            entries.push(entry);
        }
        let mut hash = SourceHash(Sha256::new());
        serde_json::to_writer(&mut hash, &entries)?;
        let kind = SourceKind::Manual;
        let digest = hash.0.finalize().into();
        let source = Source {
            retired: 0,
            id: Uuid::new_v4(),
            kind,
            label,
            digest,
            asset: None,
            coverage: Coverage {
                complete: true,
                ..Coverage::default()
            },
            entries: entries.len(),
            created_ms: Utc::now().timestamp_millis(),
        };
        Ok(Self { source, entries })
    }
}

/// Stream the normalized source without allocating a second JSON document.
struct SourceHash(Sha256);

impl Write for SourceHash {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

/// Count the actual serialized row without keeping an extra copy of its values.
struct Counter(usize);

impl Write for Counter {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        self.0 = self
            .0
            .checked_add(bytes.len())
            .filter(|size| *size <= 131072)
            .ok_or(StdErrorKind::InvalidData)?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

impl CommissioningService {
    /// Attach a trusted existing engineering original. Never run an MMS query in a read path.
    pub(super) async fn asset(
        &self,
        draft: &Draft,
        label: String,
        digest: AssetDigest,
    ) -> NGResult<Acquisition> {
        if draft.protocol != Protocol::Iec61850 {
            return Err(invalid("SCL and MMS assets require IEC 61850"));
        }
        let info = self.engineering.asset_info(digest).await?;
        let kind = match &info.source {
            AssetSource::Scl { .. } => SourceKind::Scl,
            AssetSource::DraftMms { draft_id, .. } if draft.version.draft_id == *draft_id => {
                SourceKind::Mms
            }
            AssetSource::Mms { channel_id, .. } if Some(*channel_id) == draft.channel_id => {
                SourceKind::Mms
            }
            _ => {
                return Err(invalid(
                    "the selected asset cannot identify this IED in this scope",
                ))
            }
        };
        let mut entries = Vec::new();
        loop {
            let result = self
                .engineering
                .preview(digest, entries.len(), self.browse_count)
                .await?;
            let page = &result.page;
            if page.total_servers > self.limits.max_candidates
                || page.offset != entries.len()
                || (page.servers.is_empty() && page.total_servers > entries.len())
            {
                return Err(EngineeringError::Capacity("engineering server directory").into());
            }
            for server in &page.servers {
                entries.push(Entry{
                    native_id:format!("{}:{}",digest,server.index),
                    parent:String::new(),label:server.ied_name.clone().unwrap_or_else(||format!("IED {}",server.index+1)),purpose:EntryKind::Device,
                    key:None,data_type:None,unit:None,readable:false,writable:false,
                    configuration:json!({"digest":digest,"server":server.index,"access_points":server.access_point_count,
                        "logical_devices":server.logical_device_count,"reports":server.report_count,"goose":server.goose_count}),
                    sample:None,unavailable:None,
                });
            }
            if entries.len() >= page.total_servers {
                break;
            }
        }
        let source = Source {
            retired: 0,
            id: Uuid::new_v4(),
            kind,
            label,
            digest: digest.into(),
            asset: Some(digest),
            coverage: Coverage {
                endpoint: match info.source {
                    AssetSource::DraftMms { endpoint, .. } => Some(endpoint),
                    _ => None,
                },
                complete: true,
                ..Coverage::default()
            },
            entries: entries.len(),
            created_ms: Utc::now().timestamp_millis(),
        };
        Ok(Acquisition { source, entries })
    }

    /// An incomplete or unauthorized paged result cannot advance the draft revision.
    pub(super) async fn attach(
        &self,
        access: Authority,
        v: DraftVersion,
        acquisition: Acquisition,
    ) -> NGResult<DraftVersion> {
        let Acquisition { source, entries } = acquisition;
        let id = source.id;
        self.store
            .edit(access, v, Edit::BeginSource(source))
            .await?;
        let attempt = self.append(access, v, id, entries).await;
        if let Err(primary) = attempt {
            if let Err(cleanup) = self.store.edit(access, v, Edit::Abandon(id)).await {
                tracing::warn!(source_id=%id,%cleanup,"Staging cleanup deferred to retirement");
            }
            return Err(primary);
        }
        self.store.edit(access, v, Edit::Seal(id)).await
    }

    /// Split before retaining a writer command, never split a confirmed publication.
    async fn append(
        &self,
        access: Authority,
        v: DraftVersion,
        id: Uuid,
        entries: Vec<Entry>,
    ) -> NGResult<()> {
        let mut rows = Vec::new();
        let mut after = 0u32;
        let mut bytes = 0usize;
        for entry in entries {
            let mut size = Counter(0);
            serde_json::to_writer(&mut size, &entry)
                .map_err(|_| EngineeringError::Capacity("one candidate"))?;
            if rows.len() == 512 || bytes + size.0 + 1 > 512 * 1024 {
                let count = u32::try_from(rows.len())?;
                self.store
                    .edit(
                        access,
                        v,
                        Edit::Append {
                            source_id: id,
                            after,
                            rows,
                        },
                    )
                    .await?;
                after = after
                    .checked_add(count)
                    .ok_or_else(|| NGError::ResourceExhausted("candidate index overflow".into()))?;
                bytes = 0;
                rows = Vec::new();
            }
            bytes += size.0 + 1;
            rows.push(entry);
        }
        if !rows.is_empty() {
            self.store
                .edit(
                    access,
                    v,
                    Edit::Append {
                        source_id: id,
                        after,
                        rows,
                    },
                )
                .await?;
        }
        Ok(())
    }
}
