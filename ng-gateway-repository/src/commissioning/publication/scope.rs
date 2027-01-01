//! Bind a review to its installed artifact, exact selections, control routes and northward consumers.
use super::{
    super::{conflict, digest, uuid},
    baseline::Identity,
    effects::Effects,
};
use crate::{
    persistence::{
        configuration_state::ConfigurationState as StoredState,
        control_verification::ControlVerificationState as StoredVerification,
        driver::Entity as Driver,
    },
    writer::fingerprint::Transcript,
};
use futures_util::TryStreamExt;
use ng_gateway_domain::{
    domain::{
        commissioning::{
            iec61850::MappingRef,
            invalid,
            publication::{DependencyDigest, ReviewContext, ReviewDigest},
            Draft,
        },
        configuration::ConfigurationState,
        control::ControlVerificationState,
        driver::DriverArtifactIdentity,
    },
    error::{engineering::EngineeringError, storage::StorageError, NGResult},
};
use ng_gateway_models::{
    commissioning::{EntryKind, SourceKind},
    control::binding::PhysicalAuthorityId,
};
use ng_gateway_runtime::admission::ByteLease;
use ng_gateway_sdk::engineering::AssetDigest;
use sea_orm::{
    raw_sql, ConnectionTrait, DatabaseTransaction, EntityTrait, FromQueryResult, StreamTrait,
};

#[derive(FromQueryResult)]
struct Head {
    desired_revision: i64,
    applied_revision: Option<i64>,
    state: StoredState,
    last_error: Option<String>,
}

#[derive(FromQueryResult)]
struct Binding {
    device_id: i32,
    authority_id: String,
    revision: i64,
    authority_revision: Option<i64>,
    state: StoredVerification,
    configuration_fingerprint: String,
    current_revision: i64,
}

impl Head {
    async fn installed(tx: &DatabaseTransaction, id: i32) -> NGResult<Self> {
        let row = Self::find_by_statement(raw_sql!(
            Sqlite,
            r#"
            SELECT desired_revision,applied_revision,state,last_error
              FROM channel_configuration WHERE channel_id={id}
        "#
        ))
        .one(tx)
        .await
        .map_err(StorageError::database)?
        .ok_or(EngineeringError::NotFound("commissioning record"))?;
        ConfigurationState::from(row.state)
            .validate_stored(
                row.desired_revision,
                row.applied_revision,
                row.last_error.as_deref(),
            )
            .map_err(|_| EngineeringError::Integrity("invalid channel head for review"))?;
        Ok(row)
    }

    async fn bind(
        &self,
        tx: &DatabaseTransaction,
        id: i32,
        evidence: &mut Transcript,
    ) -> NGResult<()> {
        if matches!(
            self.state,
            StoredState::Activating
                | StoredState::Pending
                | StoredState::Confirming
                | StoredState::Blocked
        ) {
            return Err(conflict(
                "wait for the previous activation before reviewing this channel",
            ));
        }
        evidence.row(
            2,
            &(self.desired_revision, self.applied_revision, self.state),
        )?;
        let sql = raw_sql!(
            Sqlite,
            r#"
            SELECT r.device_id,r.authority_id,r.revision,r.authority_revision,r.state,
                   r.configuration_fingerprint,a.revision AS current_revision
              FROM control_authority_route_binding AS r
              JOIN control_authority AS a ON a.authority_id=r.authority_id
             WHERE r.channel_id={id}
             ORDER BY r.device_id
        "#
        );
        let mut rows = tx.stream_raw(sql).await.map_err(StorageError::database)?;
        while let Some(row) = rows.try_next().await.map_err(StorageError::database)? {
            let route = Binding::from_query_result(&row, "").map_err(StorageError::database)?;
            let authority = PhysicalAuthorityId::try_from(uuid(&route.authority_id)?)
                .map_err(|_| EngineeringError::Integrity("invalid physical authority"))?;
            let state = ControlVerificationState::from(route.state);
            if (state == ControlVerificationState::Verified) != route.authority_revision.is_some() {
                return Err(EngineeringError::Integrity("incomplete route verification").into());
            }
            evidence.row(
                3,
                &(
                    route.device_id,
                    authority,
                    route.revision,
                    route.authority_revision,
                    state,
                    route.configuration_fingerprint,
                    route.current_revision,
                ),
            )?;
        }
        Ok(())
    }
}

#[derive(FromQueryResult)]
struct Original {
    source_id: String,
    kind: String,
    digest: Vec<u8>,
    asset_digest: Option<String>,
    scope: String,
    entries: i64,
}

impl Original {
    async fn bind(
        tx: &DatabaseTransaction,
        draft: &Draft,
        evidence: &mut Transcript,
    ) -> NGResult<()> {
        let key = draft.version.draft_id.to_string();
        let sql = raw_sql!(
            Sqlite,
            r#"
            SELECT source_id,kind,digest,asset_digest,scope,entries
              FROM commissioning_source
             WHERE draft_id={key} AND sealed=1
             ORDER BY source_id
        "#
        );
        let mut rows = tx.stream_raw(sql).await.map_err(StorageError::database)?;
        while let Some(row) = rows.try_next().await.map_err(StorageError::database)? {
            let source = Self::from_query_result(&row, "").map_err(StorageError::database)?;
            let kind = source
                .kind
                .parse::<SourceKind>()
                .map_err(|_| EngineeringError::Integrity("invalid original type"))?;
            let asset = source
                .asset_digest
                .as_deref()
                .map(str::parse::<AssetDigest>)
                .transpose()
                .map_err(StorageError::database)?;
            // Scope is signed as originally captured, not a re-encoded JSON tree.
            evidence.row(
                5,
                &(
                    uuid(&source.source_id)?,
                    kind,
                    digest(source.digest)?,
                    asset,
                    source.scope,
                    source.entries,
                ),
            )?;
        }
        Ok(())
    }
}

#[derive(FromQueryResult)]
struct Published {
    source_digest: String,
    preview_digest: String,
    source_id: String,
    proposal: String,
    contract_json: String,
}

#[derive(FromQueryResult)]
struct Dependency {
    digest: String,
    source_json: String,
}

impl Published {
    async fn load(tx: &DatabaseTransaction, id: i32, revision: i64) -> NGResult<Option<Self>> {
        Self::find_by_statement(raw_sql!(
            Sqlite,
            r#"
            SELECT p.source_digest,p.preview_digest,w.source_id,w.proposal,p.contract_json
              FROM engineering_publication AS p
              JOIN commissioning_iec61850 AS w ON w.source_id=p.worksheet_id
             WHERE p.channel_id={id} AND p.desired_revision={revision}
        "#
        ))
        .one(tx)
        .await
        .map_err(StorageError::database)
        .map_err(Into::into)
    }

    async fn bind(
        self,
        tx: &DatabaseTransaction,
        id: i32,
        revision: i64,
        head: i64,
        evidence: &mut Transcript,
    ) -> NGResult<bool> {
        let current = Self::load(tx, id, head).await?;
        let changed = current.is_none_or(|now| {
            self.source_digest != now.source_digest
                || self.proposal != now.proposal
                || self.contract_json != now.contract_json
        });
        evidence.row(14, &changed)?;
        let source = self
            .source_digest
            .parse::<AssetDigest>()
            .map_err(StorageError::database)?;
        let review = self.preview_digest.parse::<ReviewDigest>()?;
        evidence.row(
            12,
            &(
                revision,
                source,
                review.to_string(),
                uuid(&self.source_id)?,
                self.proposal,
                self.contract_json,
            ),
        )?;
        let sql = raw_sql!(
            Sqlite,
            r#"
            SELECT digest,source_json
              FROM engineering_publication_dependency
             WHERE channel_id={id} AND desired_revision={revision}
             ORDER BY digest
        "#
        );
        let mut rows = tx.stream_raw(sql).await.map_err(StorageError::database)?;
        while let Some(row) = rows.try_next().await.map_err(StorageError::database)? {
            let dependency =
                Dependency::from_query_result(&row, "").map_err(StorageError::database)?;
            let asset = dependency
                .digest
                .parse::<AssetDigest>()
                .map_err(StorageError::database)?;
            evidence.row(13, &(asset, dependency.source_json))?;
        }
        Ok(changed)
    }
}

#[derive(FromQueryResult)]
struct MappingMember {
    ordinal: i64,
    parent: String,
    native_id: String,
    purpose: String,
    label: String,
    descriptor: String,
}

#[derive(FromQueryResult)]
struct Applied {
    binding: Vec<u8>,
}

impl MappingMember {
    async fn bind(
        tx: &DatabaseTransaction,
        draft: &Draft,
        desired: Option<i64>,
        reference: MappingRef,
        evidence: &mut Transcript,
    ) -> NGResult<bool> {
        let channel = draft.channel_id;
        let current = Applied::find_by_statement(raw_sql!(
            Sqlite,
            r#"
            SELECT p.binding FROM engineering_publication AS h
              JOIN commissioning_iec61850 AS p ON p.source_id=h.worksheet_id
             WHERE h.channel_id={channel} AND h.desired_revision={desired}
        "#
        ))
        .one(tx)
        .await
        .map_err(StorageError::database)?;
        let changed =
            current.map(|row| digest(row.binding)).transpose()? != Some(reference.binding);
        evidence.row(8, &changed)?;
        evidence.row(6, &reference)?;
        let key = draft.version.draft_id.to_string();
        let source = reference.source_id.to_string();
        let intent = reference.intent.to_vec();
        let binding = reference.binding.to_vec();
        let valid = tx
            .query_one_raw(raw_sql!(
                Sqlite,
                r#"
            SELECT 1 FROM commissioning_iec61850
             WHERE draft_id={key} AND source_id={source} AND intent={intent} AND binding={binding}
        "#
            ))
            .await
            .map_err(StorageError::database)?;
        if valid.is_none() {
            return Err(conflict("engineering intent changed"));
        }
        let rows = raw_sql!(
            Sqlite,
            r#"
            SELECT ordinal,parent,native_id,purpose,label,descriptor
              FROM commissioning_candidate
             WHERE source_id={source}
             ORDER BY ordinal
        "#
        );
        let mut records = tx.stream_raw(rows).await.map_err(StorageError::database)?;
        let mut n = 0usize;
        while let Some(row) = records.try_next().await.map_err(StorageError::database)? {
            let member = Self::from_query_result(&row, "").map_err(StorageError::database)?;
            n += 1;
            if n > reference.points || usize::try_from(member.ordinal)? != n {
                return Err(conflict("engineering mapping ordinal is missing"));
            }
            let purpose = member
                .purpose
                .parse::<EntryKind>()
                .map_err(|_| EngineeringError::Integrity("unknown mapping entry type"))?;
            evidence.row(
                7,
                &(
                    n,
                    member.parent,
                    member.native_id,
                    purpose,
                    member.label,
                    member.descriptor,
                ),
            )?;
        }
        if n != reference.points {
            return Err(conflict("engineering mapping is incomplete"));
        }
        Ok(changed)
    }
}

/// The same read is performed on the preview snapshot and within the write fence.
pub(super) struct Dependencies {
    pub digest: DependencyDigest,
    pub effects: Effects,
    pub desired: Option<i64>,
    pub baseline: Option<Identity>,
    pub applied: Option<i64>,
    pub work: usize,
    pub engineering_changed: bool,
    pub history_original: bool,
}

impl Dependencies {
    pub(super) async fn read(
        tx: &DatabaseTransaction,
        context: &ReviewContext,
        draft: &Draft,
        driver_id: i32,
        maximum: usize,
        storage: Option<&mut ByteLease>,
    ) -> NGResult<Self> {
        let image = Driver::find_by_id(driver_id)
            .one(tx)
            .await
            .map_err(StorageError::database)?
            .ok_or_else(|| invalid("selected driver is not installed"))?;
        let identity = DriverArtifactIdentity::try_from(&image)
            .map_err(|_| invalid("invalid installed driver identity"))?;
        if context.driver != identity || draft.protocol.as_str() != image.driver_type {
            return Err(conflict(
                "the loaded driver differs from the selected artifact",
            ));
        }
        let mut evidence = Transcript::new(maximum.saturating_mul(1024));
        let actor = context.authority;
        evidence.row(
            0,
            &(
                "commissioning-scope",
                context.boot,
                actor.session.user_id,
                actor.session.generation,
                actor.session.session_id,
                actor.policy_revision,
                context.installed,
                &identity,
            ),
        )?;
        evidence.row(
            1,
            &(
                draft.version,
                draft.protocol,
                draft.channel_id,
                draft.device_id,
                draft.base_revision,
                &draft.target,
                draft.selected,
            ),
        )?;
        let mut baseline = None;
        let (desired, applied) = if let Some(id) = draft.channel_id {
            let head = Head::installed(tx, id).await?;
            if draft.base_revision != Some(head.desired_revision)
                || draft.target.restoration.is_some()
            {
                let original = Identity::read(tx, draft, head.desired_revision).await?;
                evidence.row(9, &original)?;
                baseline = Some(original);
            }
            head.bind(tx, id, &mut evidence).await?;
            (Some(head.desired_revision), head.applied_revision)
        } else {
            let channel = draft
                .target
                .channel
                .as_ref()
                .ok_or_else(|| invalid("complete the proposed channel first"))?;
            let name = channel.name.as_str();
            if tx
                .query_one_raw(raw_sql!(Sqlite, "SELECT id FROM channel WHERE name={name}"))
                .await
                .map_err(StorageError::database)?
                .is_some()
            {
                return Err(conflict("this channel name is already installed"));
            }
            (None, None)
        };
        let effects = Effects::read(tx, draft.channel_id, &mut evidence, storage).await?;
        Original::bind(tx, draft, &mut evidence).await?;
        let mut history_original = false;
        let mut engineering_changed = false;
        if let (Some(id), Some(history)) = (draft.channel_id, draft.target.restoration) {
            let revision = history.target.revision;
            if let Some(original) = Published::load(tx, id, revision).await? {
                history_original = true;
                engineering_changed = original
                    .bind(tx, id, revision, history.target.head, &mut evidence)
                    .await?;
            }
        }
        if let Some(reference) = draft.engineering {
            engineering_changed =
                MappingMember::bind(tx, draft, desired, reference, &mut evidence).await?;
        }
        let (digest, bytes, rows) = evidence.finish();
        Ok(Self {
            digest: DependencyDigest(digest),
            effects,
            engineering_changed,
            history_original,
            desired,
            baseline,
            applied,
            work: rows.max(bytes.div_ceil(1024)),
        })
    }
}
