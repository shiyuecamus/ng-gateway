//! Stage independent bounded pages. Only the seal transaction changes the visible draft.

use super::{apply_one, conflict, required, statement, storage::Storage};
use ng_gateway_domain::{
    domain::commissioning::{
        candidate::validate_entry, invalid, limits::CommissioningSettings, valid_text,
        DraftVersion, Source,
    },
    error::{engineering::EngineeringError, storage::StorageError, NGResult},
};
use ng_gateway_models::commissioning::{Entry, SourceKind};
use ng_gateway_sdk::engineering::AssetDigest;
use sea_orm::{raw_sql, ConnectionTrait, DatabaseTransaction, FromQueryResult};
use uuid::Uuid;

/// A page is compacted before writer admission. It never retains the whole input tree.
pub(super) struct Batch {
    /// Acquisition still hidden from all readers.
    pub source_id: Uuid,
    /// Last successfully staged ordinal.
    pub after: u32,
    /// Number of rows explicitly included in the page.
    pub count: usize,
    /// Bound JSON array passed as one parameter to SQLite json_each.
    pub rows: String,
    /// Logical bytes for descriptor, indexable text and row bookkeeping.
    charge: usize,
}

impl Batch {
    /// Validate all fields before acquiring the database writer.
    pub(super) fn prepare(source_id: Uuid, after: u32, rows: Vec<Entry>) -> NGResult<Self> {
        if source_id.is_nil() || rows.is_empty() || rows.len() > 1024 {
            return Err(invalid("invalid candidate page size or source"));
        }
        let mut charge = 0usize;
        let mut encoded = Vec::new();
        encoded.push(b'[');
        for (i, entry) in rows.iter().enumerate() {
            validate_entry(entry)?;
            if i > 0 {
                encoded.push(b',');
            }
            let start = encoded.len();
            serde_json::to_writer(&mut encoded, entry)?;
            let size = encoded.len() - start;
            if size > 131072 || encoded.len() >= 1024 * 1024 {
                return Err(EngineeringError::Capacity("candidate page bytes").into());
            }
            charge = charge.saturating_add(
                size + entry.parent.len() * 2 + entry.native_id.len() * 2 + entry.label.len() + 128,
            );
        }
        encoded.push(b']');
        let count = rows.len();
        let rows = String::from_utf8(encoded)
            .map_err(|_| EngineeringError::Integrity("invalid entry encoding"))?;
        Ok(Self {
            source_id,
            after,
            count,
            rows,
            charge,
        })
    }

    /// The offset and source revision act as a compare-and-swap at every append.
    pub(super) async fn append(
        self,
        db: &DatabaseTransaction,
        v: DraftVersion,
        limits: &CommissioningSettings,
    ) -> NGResult<()> {
        Storage::reserve_source(db, self.charge, limits.max_source_bytes).await?;
        let draft = v.draft_id.to_string();
        let revision = v.revision;
        let source = self.source_id.to_string();
        let after = i64::from(self.after);
        let end = after
            .checked_add(i64::try_from(self.count)?)
            .ok_or(EngineeringError::Integrity("source page overflow"))?;
        let delta = i64::try_from(self.charge)?;
        apply_one(
            db,
            raw_sql!(
                Sqlite,
                r#"
            UPDATE commissioning_source SET charged_bytes=charged_bytes+{delta}
             WHERE draft_id={draft} AND source_id={source} AND draft_revision={revision}
               AND sealed=0 AND retired=0 AND entries>={end}
               AND coalesce((SELECT max(ordinal) FROM commissioning_candidate
                              WHERE source_id={source}),0)={after}
        "#
            ),
        )
        .await?;
        // Move the complete admitted page into the SQL statement. The raw SQL
        // interpolation macro clones each binding on the locked SeaQuery release.
        let result = db
            .execute_raw(statement(
                r#"
            INSERT INTO commissioning_candidate(
                source_id,ordinal,parent,native_id,purpose,label,bulk_read,descriptor)
            SELECT ?1,?2+1+j.key,j.value ->> 'parent',j.value ->> 'native_id',
                   j.value ->> 'purpose',j.value ->> 'label',
                   j.value ->> 'purpose'='point' AND j.value ->> 'readable'=1
                   AND j.value ->> 'unavailable' IS NULL,j.value
              FROM json_each(?3) AS j
        "#,
                [source.as_str().into(), after.into(), self.rows.into()],
            ))
            .await
            .map_err(StorageError::database)?;
        if usize::try_from(result.rows_affected())? != self.count {
            return Err(conflict("source staging did not append exactly one page"));
        }
        let actual = PageCharge::find_by_statement(raw_sql!(
            Sqlite,
            r#"
            SELECT coalesce(sum(charge),0) AS bytes FROM commissioning_candidate
             WHERE source_id={source} AND ordinal>{after} AND ordinal<={end}
        "#
        ))
        .one(db)
        .await
        .map_err(StorageError::database)?
        .ok_or(EngineeringError::Integrity("missing candidate charge"))?;
        if actual.bytes != delta {
            return Err(EngineeringError::Integrity("candidate storage charge mismatch").into());
        }
        Ok(())
    }
}

#[derive(FromQueryResult)]
struct PageCharge {
    bytes: i64,
}

/// An admission record retains one copy of the original and the original provenance.
pub(super) struct Opening {
    /// Identity of this acquisition, not merely of its input bytes.
    id: Uuid,
    /// Host-selected provenance.
    kind: SourceKind,
    /// Sanitized source label.
    pub label: String,
    /// Original byte digest.
    digest: [u8; 32],
    /// Optional reference to an engineering-owned original.
    asset: Option<AssetDigest>,
    /// Exact expected count used to guard the sealing transition.
    entries: usize,
    /// Indexed coverage result.
    complete: bool,
    /// Independent coverage loss counter.
    gaps: u32,
    /// Reception time.
    created_ms: i64,
    /// Exact frozen coverage summary.
    pub coverage: String,
}

impl Opening {
    /// Metadata from a live device cannot masquerade as a signed engineering asset.
    pub(super) fn prepare(source: Source) -> NGResult<Self> {
        if source.id.is_nil()
            || source.retired != 0
            || !valid_text(&source.label, 256)
            || source.entries > 1_000_000
            || source.created_ms <= 0
            || source.coverage.gaps > 0 && source.coverage.complete
        {
            return Err(invalid("invalid commissioning source metadata"));
        }
        let requires_asset = matches!(
            source.kind,
            SourceKind::Scl | SourceKind::Mms | SourceKind::Workbook | SourceKind::Engineering
        );
        if requires_asset != source.asset.is_some() {
            return Err(invalid("source does not match its immutable original"));
        }
        let coverage = serde_json::to_string(&source.coverage)?;
        if coverage.len() > 65536 {
            return Err(EngineeringError::Capacity("source coverage").into());
        }
        Ok(Self {
            id: source.id,
            kind: source.kind,
            label: source.label,
            digest: source.digest,
            asset: source.asset,
            entries: source.entries,
            complete: source.coverage.complete,
            gaps: source.coverage.gaps,
            created_ms: source.created_ms,
            coverage,
        })
    }

    /// Check the owner's live quota before reserving a new source.
    pub(super) async fn begin(
        self,
        db: &DatabaseTransaction,
        v: DraftVersion,
        limits: &CommissioningSettings,
    ) -> NGResult<()> {
        let id = v.draft_id.to_string();
        let group = required(
            db,
            "SELECT count(*) AS sources,coalesce(sum(entries),0) AS entries
            FROM commissioning_source WHERE draft_id=?",
            [id.clone().into()],
        )
        .await?;
        let sources = usize::try_from(group.field::<i64>("sources")?)?.saturating_add(1);
        let entries = usize::try_from(group.field::<i64>("entries")?)?.saturating_add(self.entries);
        for (resource, requested, maximum) in [
            ("draft_sources", sources, limits.max_sources),
            ("draft_candidates", entries, limits.max_candidates),
        ] {
            if requested > maximum {
                return Err(EngineeringError::Limit {
                    resource,
                    requested,
                    maximum,
                }
                .into());
            }
        }
        let bytes = self.label.len() + self.coverage.len() + 256;
        Storage::reserve_source(db, bytes, limits.max_source_bytes).await?;
        let row = self;
        if let Some(asset) = row.asset {
            if <[u8; 32]>::from(asset) != row.digest {
                return Err(invalid("asset digest is not the original project identity"));
            }
            let role = match row.kind {
                SourceKind::Workbook | SourceKind::Engineering => "document",
                other => other.as_str(),
            };
            if row.kind == SourceKind::Mms {
                required(db,"SELECT a.digest FROM engineering_asset a JOIN commissioning_draft d ON d.draft_id=? WHERE a.digest=? AND d.revision=?
                    AND ((json_extract(a.source_json,'$.kind')='draftMms' AND json_extract(a.source_json,'$.draftId')=d.draft_id
                    AND json_extract(a.source_json,'$.draftRevision')<=d.revision AND json_extract(a.source_json,'$.endpoint')=json_extract(?,'$.endpoint'))
                    OR (json_extract(a.source_json,'$.kind')='mms' AND json_extract(a.source_json,'$.channelId')=d.channel_id))",
                    [id.clone().into(),asset.to_string().into(),v.revision.into(),row.coverage.clone().into()]).await?;
            } else {
                required(db,"SELECT digest FROM engineering_asset WHERE digest=? AND json_extract(source_json,'$.kind')=?",
                    [asset.to_string().into(),role.into()]).await?;
            }
        }
        let source = row.id.to_string();
        let kind = row.kind.as_str();
        let digest = row.digest.to_vec();
        let asset = row.asset.map(|item| item.to_string());
        let label = row.label;
        let coverage = row.coverage;
        let count = i64::try_from(row.entries)?;
        let charge = i64::try_from(bytes)?;
        let complete = row.complete;
        let gaps = i64::from(row.gaps);
        let created = row.created_ms;
        let revision = v.revision;
        apply_one(
            db,
            raw_sql!(
                Sqlite,
                r#"
            INSERT INTO commissioning_source(
                draft_id,draft_revision,source_id,sealed,kind,label,digest,
                asset_digest,scope,entries,charged_bytes,complete,gaps,created_ms
            ) VALUES (
                {id},{revision},{source},0,{kind},{label},{digest},
                {asset},{coverage},{count},{charge},{complete},{gaps},{created}
            )
        "#
            ),
        )
        .await
    }
}

/// Only contiguous append operations are accepted and each page starts after the previous maximum.
pub(super) async fn seal(db: &DatabaseTransaction, v: DraftVersion, id: Uuid) -> NGResult<()> {
    let draft = v.draft_id.to_string();
    let source = id.to_string();
    let revision = v.revision;
    apply_one(
        db,
        raw_sql!(
            Sqlite,
            r#"
        UPDATE commissioning_source SET sealed=1
         WHERE draft_id={draft} AND source_id={source} AND draft_revision={revision}
           AND sealed=0 AND retired=0
           AND entries=coalesce((SELECT max(ordinal) FROM commissioning_candidate
                                WHERE source_id={source}),0)
    "#
        ),
    )
    .await
}
