//! Exact SQLite declaration and source-catalog transactions.

use super::{assets, PublicationSql, SqlitePublicationStore};
use crate::{
    auth_identity::AuthIdentityRepository,
    persistence,
    writer::{fingerprint, WriteAdmission, WriteClass, WriteCommand, WriteCommit},
};
use async_trait::async_trait;
use ng_gateway_domain::{
    authentication::SessionProof,
    domain::{
        engineering::{AssetInfo, AssetSource},
        ied_contract::CapturedDeclarations,
    },
    error::{storage::StorageError, NGError, NGResult},
    ports::engineering_publication::{
        AssetCommit, CaptureCommitFence, CaptureWrite, CaptureWriteRuntime, EngineeringCaptureStore,
    },
};
use ng_gateway_models::identity::ConfigurationRevision;
use ng_gateway_runtime::admission::ByteLease;
use ng_gateway_sdk::engineering::NsdIdentity;
use sea_orm::{DatabaseConnection, DatabaseTransaction, TransactionTrait};

/// Revalidate the captured declarations in the original writer transaction.
async fn recheck_declarations(
    transaction: &DatabaseTransaction,
    source: &AssetSource,
    evidence: &CaptureWrite<'_>,
    runtime: &dyn CaptureWriteRuntime,
) -> NGResult<()> {
    if let (
        Some(maximum_bytes),
        AssetSource::Mms {
            channel_id,
            configuration_revision,
            declarations,
            ..
        },
    ) = (evidence.declaration_max_bytes, source)
    {
        let current = PublicationSql::capture_declarations(
            transaction,
            *channel_id,
            *configuration_revision,
            maximum_bytes,
        )
        .await?;
        runtime.compare_declarations(&current, declarations)?;
    }
    Ok(())
}

#[async_trait]
impl EngineeringCaptureStore for SqlitePublicationStore {
    async fn capture_declarations(
        &self,
        channel_id: i32,
        revision: ConfigurationRevision,
        maximum_bytes: usize,
    ) -> NGResult<CapturedDeclarations> {
        let transaction = self.db.begin().await.map_err(StorageError::database)?;
        let declarations =
            PublicationSql::capture_declarations(&transaction, channel_id, revision, maximum_bytes)
                .await?;
        transaction.commit().await.map_err(StorageError::database)?;
        Ok(declarations)
    }

    async fn verify_existing(
        &self,
        source: &AssetSource,
        evidence: &CaptureWrite<'_>,
        runtime: &dyn CaptureWriteRuntime,
    ) -> NGResult<()> {
        let transaction = self.db.begin().await.map_err(StorageError::database)?;
        AuthIdentityRepository::guard_authorized_session(
            &transaction,
            evidence.principal,
            evidence.policy_revision,
        )
        .await?;
        recheck_declarations(&transaction, source, evidence, runtime).await?;
        runtime.check_binding()?;
        runtime.check()?;
        transaction.commit().await.map_err(StorageError::database)?;
        Ok(())
    }

    async fn record_new(
        &self,
        info: AssetInfo,
        evidence: &CaptureWrite<'_>,
        runtime: &dyn CaptureWriteRuntime,
    ) -> NGResult<AssetCommit> {
        let attempt: NGResult<AssetInfo> = async {
            let fence = runtime.fence();
            fence.check()?;
            let declarations = if let (
                Some(maximum),
                AssetSource::Mms {
                    channel_id,
                    configuration_revision,
                    declarations,
                    ..
                },
            ) = (evidence.declaration_max_bytes, &info.source)
            {
                let current = self
                    .capture_declarations(*channel_id, *configuration_revision, maximum)
                    .await?;
                runtime.compare_declarations(&current, declarations)?;
                let (digest, bytes) = fingerprint::bounded_json(&current, maximum)?;
                Some(DeclarationWitness {
                    channel: *channel_id,
                    revision: *configuration_revision,
                    maximum,
                    digest,
                    bytes,
                })
            } else {
                None
            };
            let session = SessionProof::try_from(evidence.principal)?;
            let source_bytes =
                retained_source(&info.source).saturating_add(info.imported_by.capacity());
            let bytes =
                source_bytes.saturating_add(declarations.as_ref().map_or(0, |item| item.bytes));
            let admission = WriteAdmission {
                class: WriteClass::Application,
                bytes,
                work: 1 + declarations
                    .as_ref()
                    .map_or(0, |item| item.bytes.div_ceil(64)),
                deadline: Some(fence.deadline.into_std()),
            };
            self.writer
                .submit(admission, || {
                    Ok(RegisterSource {
                        info,
                        declarations,
                        session,
                        revision: evidence.policy_revision,
                        fence,
                        _credit: self.writer.retain_input(source_bytes)?,
                    })
                })
                .await
        }
        .await;
        Ok(match attempt {
            Ok(info) => AssetCommit::Committed(info),
            Err(error) if error.unconfirmed_write().is_some() => AssetCommit::Uncertain(error),
            Err(error) => AssetCommit::RolledBack(error),
        })
    }
}

/// Compare durable declarations in the final write using the exact projection validated before SQL.
struct DeclarationWitness {
    channel: i32,
    revision: ConfigurationRevision,
    maximum: usize,
    digest: [u8; 32],
    bytes: usize,
}
struct RegisterSource {
    info: AssetInfo,
    declarations: Option<DeclarationWitness>,
    session: SessionProof,
    revision: i64,
    fence: CaptureCommitFence,
    _credit: ByteLease,
}
#[async_trait]
impl WriteCommand for RegisterSource {
    type Output = AssetInfo;
    type Error = NGError;
    async fn execute(self, db: &DatabaseConnection, commit: WriteCommit) -> NGResult<AssetInfo> {
        let tx = persistence::begin_writer(db).await?;
        let result: NGResult<AssetInfo> = async {
            self.fence.check()?;
            AuthIdentityRepository::validate_session(&tx, self.session, self.revision).await?;
            if let Some(proof) = self.declarations {
                let current = PublicationSql::capture_declarations(
                    &tx,
                    proof.channel,
                    proof.revision,
                    proof.maximum,
                )
                .await?;
                if fingerprint::bounded_json(&current, proof.maximum)?.0 != proof.digest {
                    return Err(NGError::ConfigurationConflict(
                        "captured documentary declarations changed before source commit".into(),
                    ));
                }
            }
            self.fence.check()?;
            let result = assets::insert(&tx, &self.info).await?;
            self.fence.check()?;
            Ok(result)
        }
        .await;
        let info = match result {
            Ok(info) => info,
            Err(primary) => return Err(commit.abort(tx, primary).await?),
        };
        commit
            .finish(tx, || {
                self.fence.check()?;
                Ok(info)
            })
            .await
    }
}

fn retained_source(source: &AssetSource) -> usize {
    match source {
        AssetSource::Document {} => 0,
        AssetSource::Scl { profile, .. } => profile.capacity(),
        AssetSource::DraftMms {
            configuration_epoch,
            association_epoch,
            ..
        }
        | AssetSource::Mms {
            configuration_epoch,
            association_epoch,
            ..
        } => configuration_epoch
            .capacity()
            .saturating_add(association_epoch.capacity()),
        AssetSource::Nsd {
            schema, identity, ..
        } => schema.capacity().saturating_add(match identity {
            NsdIdentity::Data {
                namespace,
                namespace_type,
                publication_stage,
                ..
            } => namespace
                .capacity()
                .saturating_add(namespace_type.as_ref().map_or(0, String::capacity))
                .saturating_add(publication_stage.capacity()),
            NsdIdentity::Service {
                namespace,
                publication_stage,
                ..
            } => namespace
                .capacity()
                .saturating_add(publication_stage.capacity()),
            NsdIdentity::Applicability { date, .. } => date.capacity(),
        }),
    }
}
