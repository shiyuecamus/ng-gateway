//! Transactional source catalog; callers own prior file durability.

use super::SqlitePublicationStore;
use crate::persistence::engineering_asset::{self, Entity, Model};
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::engineering::AssetInfo, error::engineering::EngineeringError,
    ports::engineering_publication::EngineeringAssetReader,
};
use ng_gateway_sdk::engineering::AssetDigest;
use sea_orm::{
    ActiveModelTrait, ConnectionTrait, EntityTrait, QueryOrder, QuerySelect, Set, Statement,
};

/// Read and validate one optional immutable record.
pub(super) async fn get<C: ConnectionTrait>(
    db: &C,
    digest: AssetDigest,
) -> Result<Option<AssetInfo>, EngineeringError> {
    Entity::find_by_id(digest.to_string())
        .one(db)
        .await
        .map_err(EngineeringError::storage)?
        .as_ref()
        .map(AssetInfo::try_from)
        .transpose()
}

/// Insert only after the caller has durably written the digest-named file.
pub(super) async fn insert<C: ConnectionTrait>(
    db: &C,
    info: &AssetInfo,
) -> Result<AssetInfo, EngineeringError> {
    info.source.validate().map_err(|cause| {
        EngineeringError::catalog_conversion(
            "engineering_asset.source_json",
            "validated AssetSource",
            cause,
        )
    })?;
    let row = engineering_asset::ActiveModel {
        digest: Set(info.digest.to_string()),
        size_bytes: Set(i64::try_from(info.size_bytes).map_err(|cause| {
            EngineeringError::catalog_conversion(
                "engineering_asset.size_bytes",
                "SQLite signed integer",
                cause,
            )
        })?),
        source_json: Set(serde_json::to_string(&info.source).map_err(|cause| {
            EngineeringError::catalog_conversion(
                "engineering_asset.source_json",
                "JSON text",
                cause,
            )
        })?),
        imported_by: Set(info.imported_by.clone()),
        created_at: Set(info.created_at),
    }
    .insert(db)
    .await
    .map_err(EngineeringError::storage)?;
    AssetInfo::try_from(&row)
}

/// Read aggregate durable quota usage in the caller's transaction snapshot.
async fn usage<C: ConnectionTrait>(db: &C) -> Result<(u64, u64), EngineeringError> {
    let row = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            "SELECT COUNT(*) AS count, COALESCE(SUM(size_bytes),0) AS bytes FROM engineering_asset",
        ))
        .await
        .map_err(EngineeringError::storage)?
        .ok_or(EngineeringError::Integrity(
            "engineering usage returned no row",
        ))?;
    let count: i64 = row
        .try_get("", "count")
        .map_err(EngineeringError::storage)?;
    let bytes: i64 = row
        .try_get("", "bytes")
        .map_err(EngineeringError::storage)?;
    Ok((
        u64::try_from(count).map_err(|cause| {
            EngineeringError::catalog_conversion("asset aggregate count", "u64", cause)
        })?,
        u64::try_from(bytes).map_err(|cause| {
            EngineeringError::catalog_conversion("asset aggregate bytes", "u64", cause)
        })?,
    ))
}

/// Enumerate immutable records within a caller-approved startup bound.
async fn list<C: ConnectionTrait>(
    db: &C,
    maximum: usize,
) -> Result<Vec<AssetInfo>, EngineeringError> {
    let limit = i64::try_from(maximum)
        .ok()
        .and_then(|value| value.checked_add(1))
        .ok_or(EngineeringError::Integrity(
            "engineering catalog query limit overflow",
        ))?;
    let rows: Vec<Model> = Entity::find()
        .order_by_asc(engineering_asset::Column::Digest)
        .limit(limit as u64)
        .all(db)
        .await
        .map_err(EngineeringError::storage)?;
    if rows.len() > maximum {
        return Err(EngineeringError::Capacity(
            "engineering catalog startup count",
        ));
    }
    rows.iter().map(AssetInfo::try_from).collect()
}

#[async_trait]
impl EngineeringAssetReader for SqlitePublicationStore {
    async fn get(&self, digest: AssetDigest) -> Result<Option<AssetInfo>, EngineeringError> {
        get(&self.db, digest).await
    }

    async fn list(&self, maximum: usize) -> Result<Vec<AssetInfo>, EngineeringError> {
        list(&self.db, maximum).await
    }

    async fn usage(&self) -> Result<(u64, u64), EngineeringError> {
        usage(&self.db).await
    }
}
