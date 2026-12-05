//! Same-revision documentary snapshots use the real boot SQLite constraints and caller transaction.

use chrono::Utc;
use ng_gateway_domain::{
    domain::engineering::{AssetSource, XmlEncoding},
    error::engineering::EngineeringError,
};
use ng_gateway_repository::installation::SqliteRepository;
use ng_gateway_sdk::{
    engineering::{AssetDigest, NsdIdentity},
    sdk::{SDK_BOOT_CONTRACT, SDK_VERSION},
};
use ng_gateway_test_support::{sqlite::InstalledSqlite, sqlite_rows::ConfigurationRow};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use serde_json::Error as JsonError;
use std::{error::Error, path::Path};

async fn database(path: &Path) -> Result<(SqliteRepository, DatabaseConnection), Box<dyn Error>> {
    let (repository, db) = InstalledSqlite::open_at_with_pool(path).await?;
    db.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
        "INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(1,'fixture','fixture',0,'1.0.0',?,?,2,1,1,'/fixture/driver',?,'{}')",
        [SDK_BOOT_CONTRACT.into(), SDK_VERSION.into(), "a".repeat(64).into()],
    )).await?;
    db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite, "INSERT INTO channel(id,driver_id,name,connection_policy,driver_config) VALUES(1,1,'fixture','{}','{}')")).await?;
    ConfigurationRow::seed(&db, 1).await?;
    for (digest, source) in [
        (AssetDigest::from([1; 32]), AssetSource::Document {}),
        (
            AssetDigest::from([2; 32]),
            AssetSource::Scl {
                profile: "2007B4".into(),
                encoding: XmlEncoding::Utf8,
            },
        ),
        (
            AssetDigest::from([4; 32]),
            AssetSource::Nsd {
                schema: "2017B6".into(),
                identity: NsdIdentity::Data {
                    namespace: "IEC 61850-7-2".into(),
                    namespace_type: Some("basic".into()),
                    version: 2007,
                    revision: 'A',
                    release: 1,
                    publication_stage: "IS".into(),
                },
                encoding: XmlEncoding::Utf8,
            },
        ),
    ] {
        // Arrange these originals in the repository's own SQLite test fixture.
        source.validate()?;
        let inserted = db.execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "INSERT INTO engineering_asset(digest,size_bytes,source_json,imported_by,created_at) VALUES(?,1,?,'user:1',?)",
            [digest.to_string().into(), serde_json::to_string(&source)?.into(), Utc::now().into()],
        )).await?;
        assert_eq!(inserted.rows_affected(), 1);
    }
    Ok((repository, db))
}

#[tokio::test]
async fn invalid_catalog_provenance_preserves_the_original_decode_error(
) -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let (repository, db) = database(&directory.path().join("capture.db")).await?;
    let reader = repository.engineering_asset_reader();
    assert_eq!(reader.usage().await?, (3, 3));
    let catalog = reader.list(3).await?;
    assert_eq!(
        catalog.iter().map(|row| row.digest).collect::<Vec<_>>(),
        [1, 2, 4].map(|byte| AssetDigest::from([byte; 32]))
    );
    let digest = AssetDigest::from([0x93; 32]);
    assert!(reader.get(digest).await?.is_none());
    db.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "INSERT INTO engineering_asset(digest,size_bytes,source_json,imported_by,created_at) VALUES(?,1,?,'fixture',CURRENT_TIMESTAMP)",
        [digest.to_string().into(), r#"{"kind":"document","unrecognized":true}"#.into()],
    ))
    .await?;
    let error = reader
        .get(digest)
        .await
        .expect_err("the actual stored source must fail strict provenance decoding");
    assert!(matches!(
        &error,
        EngineeringError::CatalogConversion {
            field: "engineering_asset.source_json",
            target: "AssetSource",
            ..
        }
    ));
    assert!(error
        .source()
        .and_then(|cause| cause.downcast_ref::<JsonError>())
        .is_some_and(JsonError::is_data));

    assert_eq!(reader.usage().await?, (4, 4));
    assert!(matches!(
        reader.list(3).await,
        Err(EngineeringError::Capacity(
            "engineering catalog startup count"
        ))
    ));
    let malformed_list = reader
        .list(4)
        .await
        .expect_err("the original catalog codec must reject the malformed provenance");
    assert!(malformed_list
        .source()
        .and_then(|cause| cause.downcast_ref::<JsonError>())
        .is_some_and(JsonError::is_data));
    if let Ok(overflowing_limit) = usize::try_from(i64::MAX) {
        let error = reader
            .list(overflowing_limit)
            .await
            .expect_err("the SQLite row limit cannot represent the overflow sentinel");
        assert!(matches!(
            error,
            EngineeringError::Integrity("engineering catalog query limit overflow")
        ));
    }
    Ok(())
}
