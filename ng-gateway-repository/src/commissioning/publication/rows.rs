//! Bounded selected-row proof. The keyed block lookup avoids scanning the unselected catalogue.

use super::super::{statement, Record};
use crate::writer::fingerprint::Transcript;
use futures_util::TryStreamExt;
use ng_gateway_domain::{
    domain::commissioning::{
        candidate::{validate_entry, Selection},
        comparison::SourceRow,
        Draft,
    },
    error::{engineering::EngineeringError, storage::StorageError, NGResult},
};
use ng_gateway_models::commissioning::{Entry, SourceKind};
use ng_gateway_runtime::admission::ByteLease;
use sea_orm::{DatabaseTransaction, StreamTrait};
use std::time::Instant;
use uuid::Uuid;

/// The original declaration and one separately checked choice.
pub(super) struct Selected {
    pub engineered: Option<(usize, ng_gateway_domain::enums::common::DataPointType)>,
    pub location: SourceRow,
    pub entry: Entry,
    pub choice: Selection,
    pub observed: bool,
    pub endpoint: Option<std::net::SocketAddr>,
}

struct Raw {
    source: Uuid,
    ordinal: u32,
    descriptor: String,
    selection: String,
    kind: SourceKind,
    endpoint: Option<std::net::SocketAddr>,
    observed: bool,
}

/// No candidate JSON is decoded on a connection or in the writer.
pub(super) struct Rows {
    items: Vec<Raw>,
    pub proof: [u8; 32],
    pub work: usize,
}

const SELECTED: &str="SELECT i.source_id,c.ordinal,c.descriptor,s.kind,json_extract(s.scope,'$.endpoint') AS endpoint,
    i.choices ->> (j.value-1) AS selection,
    EXISTS(SELECT 1 FROM commissioning_source o JOIN commissioning_candidate seen
      ON seen.source_id=o.source_id AND seen.native_id=c.native_id AND seen.purpose=c.purpose
      WHERE o.draft_id=i.draft_id AND o.sealed=1 AND o.kind='observation'
      AND seen.parent=c.parent AND json_extract(seen.descriptor,'$.sample.value_present')=1
      AND json_extract(seen.descriptor,'$.configuration.installedPointId') IS json_extract(c.descriptor,'$.configuration.installedPointId')
      AND json_extract(seen.descriptor,'$.configuration.installedDeviceId') IS json_extract(c.descriptor,'$.configuration.installedDeviceId')
      AND json_extract(seen.descriptor,'$.unavailable') IS NULL) AS observed
    FROM commissioning_intent i
    JOIN commissioning_source s ON s.draft_id=i.draft_id AND s.source_id=i.source_id AND s.sealed=1
    CROSS JOIN json_each(i.positions) j
    CROSS JOIN commissioning_candidate c ON c.source_id=i.source_id AND c.ordinal=i.block*512+i.first_slot+j.key+1
    WHERE i.draft_id=? AND j.value>0
    ORDER BY i.source_id,i.block,j.key";

impl Rows {
    /// The second pass re-hashes the reviewed bytes under the writer and never retains them.
    pub(super) async fn read(
        tx: &DatabaseTransaction,
        draft: &Draft,
        deadline: Option<Instant>,
        maximum: usize,
        mut storage: Option<&mut ByteLease>,
    ) -> NGResult<Self> {
        let mut transcript = Transcript::new(maximum);
        let mut items = Vec::new();
        let mut rows = tx
            .stream_raw(statement(
                SELECTED,
                [draft.version.draft_id.to_string().into()],
            ))
            .await
            .map_err(StorageError::database)?;
        while let Some(row) = rows.try_next().await.map_err(StorageError::database)? {
            if deadline.is_some_and(|end| Instant::now() >= end) {
                return Err(EngineeringError::Deadline.into());
            }
            let row = Record(row);
            let source = row.id("source_id")?;
            let ordinal = row.field::<u32>("ordinal")?;
            let descriptor = row.field::<String>("descriptor")?;
            let selection = row.field::<String>("selection")?;
            let kind: SourceKind = row.tag("kind")?;
            let observed = row.field::<bool>("observed")?;
            let endpoint = row
                .field::<Option<String>>("endpoint")?
                .map(|s| {
                    s.parse()
                        .map_err(|_| EngineeringError::Integrity("invalid discovery endpoint"))
                })
                .transpose()?;
            transcript.row(
                1,
                &(source, ordinal, &descriptor, &selection, kind, observed),
            )?;
            if let Some(credit) = storage.as_mut() {
                let retained = descriptor.capacity().saturating_add(selection.capacity());
                if !credit.grow(retained.saturating_add(2 * size_of::<Raw>())) {
                    return Err(EngineeringError::Capacity("selected source bytes").into());
                }
                items.push(Raw {
                    source,
                    ordinal,
                    descriptor,
                    selection,
                    kind,
                    observed,
                    endpoint,
                });
            }
        }
        let (proof, bytes, rows) = transcript.finish();
        if rows != draft.selected {
            return Err(EngineeringError::Integrity("inconsistent selection dictionary").into());
        }
        Ok(Self {
            items,
            proof,
            work: rows.max(bytes.div_ceil(1024)),
        })
    }

    /// Charge before decoding. At most one row of intermediate JSON remains live.
    pub(super) fn decode(
        self,
        credit: &mut ByteLease,
        mut process: impl FnMut(Selected) -> NGResult<()>,
    ) -> NGResult<()> {
        for row in self.items {
            let peak = (row.descriptor.len() + row.selection.len())
                .saturating_mul(32)
                .saturating_add(4096);
            let _decode = credit
                .budget()
                .reserve(peak)
                .ok_or(EngineeringError::Capacity("selected declaration decode"))?;
            let entry: Entry = serde_json::from_str(&row.descriptor)?;
            let choice: Selection = serde_json::from_str(&row.selection)?;
            validate_entry(&entry)?;
            choice.validate()?;
            let retained =
                ng_gateway_domain::json_bound::owned_value_bound(&entry.configuration, 16384)
                    .map_err(|_| EngineeringError::Capacity("one projected declaration"))?
                    .0;
            let backing = retained
                .saturating_add(row.descriptor.len())
                .saturating_add(row.selection.len())
                .saturating_mul(2)
                .saturating_add(1536);
            if !credit.grow(backing) {
                return Err(EngineeringError::Capacity("projected topology bytes").into());
            }
            let observed = row.observed
                || matches!(row.kind, SourceKind::Observation | SourceKind::Isolated)
                    && entry.sample.as_ref().is_some_and(|s| s.value_present);
            process(Selected {
                engineered: None,
                location: SourceRow {
                    source_id: row.source,
                    ordinal: row.ordinal,
                },
                entry,
                choice,
                observed,
                endpoint: row.endpoint,
            })?;
        }
        Ok(())
    }
}
