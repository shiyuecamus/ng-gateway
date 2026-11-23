//! Transactional source catalog; callers own prior file durability.

use ng_gateway_sdk::engineering::AssetDigest;

use ng_gateway_models::{
    domain::engineering::AssetInfo,
    entities::engineering_asset::{self, Entity, Model},
};
use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DbErr, EntityTrait, QueryOrder, QuerySelect, Set, Statement,
};

/// Durable source operations never open a second connection behind the caller.
pub struct EngineeringAssetRepository;

impl EngineeringAssetRepository {
    /// Read and validate one optional immutable record.
    pub async fn get<C: ConnectionTrait>(
        db: &C,
        digest: AssetDigest,
    ) -> Result<Option<AssetInfo>, DbErr> {
        Entity::find_by_id(digest.to_string())
            .one(db)
            .await?
            .as_ref()
            .map(AssetInfo::try_from)
            .transpose()
    }

    /// Insert only after the caller has durably written the digest-named file.
    pub async fn insert<C: ConnectionTrait>(db: &C, info: &AssetInfo) -> Result<AssetInfo, DbErr> {
        info.source
            .validate()
            .map_err(|error| DbErr::Type(error.to_string()))?;
        let row = engineering_asset::ActiveModel {
            digest: Set(info.digest.to_string()),
            size_bytes: Set(i64::try_from(info.size_bytes)
                .map_err(|_| DbErr::Type("engineering length overflow".into()))?),
            source_json: Set(serde_json::to_string(&info.source)
                .map_err(|error| DbErr::Type(error.to_string()))?),
            imported_by: Set(info.imported_by.clone()),
            created_at: Set(info.created_at),
        }
        .insert(db)
        .await?;
        AssetInfo::try_from(&row)
    }

    /// Read aggregate durable quota usage in the caller's transaction snapshot.
    pub async fn usage<C: ConnectionTrait>(db: &C) -> Result<(u64, u64), DbErr> {
        let row = db.query_one_raw(Statement::from_string(db.get_database_backend(), "SELECT COUNT(*) AS count, COALESCE(SUM(size_bytes),0) AS bytes FROM engineering_asset"))
            .await?.ok_or_else(|| DbErr::Type("engineering usage returned no row".into()))?;
        let count: i64 = row.try_get("", "count")?;
        let bytes: i64 = row.try_get("", "bytes")?;
        Ok((
            u64::try_from(count).map_err(|_| DbErr::Type("negative engineering count".into()))?,
            u64::try_from(bytes).map_err(|_| DbErr::Type("negative engineering bytes".into()))?,
        ))
    }

    /// Enumerate immutable records within a caller-approved startup bound.
    pub async fn list<C: ConnectionTrait>(db: &C, maximum: usize) -> Result<Vec<AssetInfo>, DbErr> {
        let rows: Vec<Model> = Entity::find()
            .order_by_asc(engineering_asset::Column::Digest)
            .limit(maximum as u64 + 1)
            .all(db)
            .await?;
        if rows.len() > maximum {
            return Err(DbErr::Type(
                "engineering catalog exceeds its startup count budget".into(),
            ));
        }
        rows.iter().map(AssetInfo::try_from).collect()
    }
}
