//! Immutable, durable source metadata for offline engineering.
use ng_gateway_sdk::engineering::AssetDigest;

use crate::domain::engineering::{AssetInfo, AssetSource};
use sea_orm::entity::prelude::*;

/// A row can exist only after its digest-named source file is durably published.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "engineering_asset")]
pub struct Model {
    /// Lowercase SHA-256 of the original uploaded bytes.
    #[sea_orm(primary_key, auto_increment = false)]
    pub digest: String,
    /// Exact original file length in the positive SQLite integer domain.
    pub size_bytes: i64,
    /// Strict tagged source provenance; its kind is never guessed from bytes or filename.
    pub source_json: String,
    /// Host-authorized importer identity, preserved as historical evidence.
    pub imported_by: String,
    /// Catalog commit time, independent of any field/source time.
    pub created_at: DateTimeUtc,
}

impl TryFrom<&Model> for AssetInfo {
    type Error = DbErr;
    fn try_from(model: &Model) -> Result<Self, Self::Error> {
        let digest: AssetDigest = model
            .digest
            .parse()
            .map_err(|error| DbErr::Type(format!("invalid engineering digest: {error}")))?;
        let size_bytes = u64::try_from(model.size_bytes)
            .ok()
            .filter(|bytes| *bytes > 0)
            .ok_or_else(|| DbErr::Type("engineering asset length must be positive".into()))?;
        let source: AssetSource = serde_json::from_str(&model.source_json)
            .map_err(|error| DbErr::Type(format!("invalid engineering provenance: {error}")))?;
        source
            .validate()
            .map_err(|error| DbErr::Type(error.to_string()))?;
        Ok(Self {
            digest,
            size_bytes,
            source,
            imported_by: model.imported_by.clone(),
            created_at: model.created_at,
        })
    }
}

/// Asset lifetime is independent of importer-account deletion.
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
