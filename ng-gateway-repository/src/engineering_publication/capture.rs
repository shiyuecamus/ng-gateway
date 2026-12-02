//! Exact SQLite declaration and source-catalog transactions.

use super::{assets, PublicationSql, SqlitePublicationStore};
use crate::auth_identity::AuthIdentityRepository;
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::{
        configuration::ConfigurationRevision,
        engineering::{AssetInfo, AssetSource},
        ied_contract::CapturedDeclarations,
    },
    error::{engineering::EngineeringError, storage::StorageError, NGError, NGResult},
    ports::engineering_publication::{
        AssetCommit, CaptureWrite, CaptureWriteRuntime, EngineeringCaptureStore,
    },
};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseTransaction, Statement, TransactionTrait};

/// Acquire the same SQLite writer before evaluating the existing authorized session.
const AUTHORIZATION_FENCE: &str = "UPDATE auth_policy_state SET revision=revision WHERE id=1";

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
        transaction
            .execute_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                AUTHORIZATION_FENCE,
            ))
            .await
            .map_err(StorageError::database)?;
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
        info: &AssetInfo,
        evidence: &CaptureWrite<'_>,
        runtime: &dyn CaptureWriteRuntime,
    ) -> NGResult<AssetCommit> {
        let transaction = self.db.begin().await.map_err(EngineeringError::storage)?;
        let result = async {
            runtime.check()?;
            transaction
                .execute_raw(Statement::from_string(
                    DatabaseBackend::Sqlite,
                    AUTHORIZATION_FENCE,
                ))
                .await
                .map_err(EngineeringError::storage)?;
            AuthIdentityRepository::guard_authorized_session(
                &transaction,
                evidence.principal,
                evidence.policy_revision,
            )
            .await?;
            recheck_declarations(&transaction, &info.source, evidence, runtime).await?;
            runtime.check_binding()?;
            let row = assets::insert(&transaction, info).await?;
            runtime.check()?;
            runtime.check_binding()?;
            Ok::<_, NGError>(row)
        }
        .await;
        match result {
            Ok(row) => match transaction.commit().await {
                Ok(()) => Ok(AssetCommit::Committed(row)),
                Err(error) => Ok(AssetCommit::Uncertain(
                    EngineeringError::storage(error).into(),
                )),
            },
            Err(primary) => match transaction.rollback().await {
                Ok(()) => Ok(AssetCommit::RolledBack(primary)),
                Err(error) => Ok(AssetCommit::Uncertain(
                    EngineeringError::storage(error).into(),
                )),
            },
        }
    }
}
