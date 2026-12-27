//! Real SQLite publication accounting, revision capture and immutable originals.

use super::{assets, PublicationInsert, PublicationSql};
use crate::{
    channel_configuration::ChannelConfigurationRepository, installation::SqliteRepository,
};
use chrono::Utc;
use ng_gateway_domain::{
    domain::{
        engineering::{AssetInfo, AssetSource, XmlEncoding},
        engineering_publication::EngineeringPublicationRecord,
        ied_contract::CapturedDeclarations,
    },
    error::NGError,
    lifecycle::installation::DatabaseOpen,
    settings::{EngineeringPublicationQuotaLimits, EngineeringSettings, RuntimeSettings, Sqlite},
};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    engineering::{
        declarations::{
            DocumentReference, DocumentRole, Edition, IedContract, PartDeclaration, StandardPart,
            MAX_CONTRACT_BYTES,
        },
        AssetDigest, NsdIdentity,
    },
    sdk::{SDK_BOOT_CONTRACT, SDK_VERSION},
};
use ng_gateway_test_support::{sqlite::InstalledSqlite, sqlite_rows::seal_worksheet};
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement, TransactionTrait};
use std::{error::Error, path::Path};

async fn database(path: &Path) -> Result<(SqliteRepository, DatabaseConnection), Box<dyn Error>> {
    let config = Sqlite {
        path: path
            .to_str()
            .ok_or("the fixture path must be UTF-8")?
            .into(),
        max_read_connections: 1,
        ..Sqlite::default()
    };
    let budget = ByteBudget::try_new(RuntimeSettings::default().storage_bytes)?;
    let repository = SqliteRepository::open(
        &config,
        budget.into(),
        DatabaseOpen::InitializeEmpty([0x41; 32].into()),
    )
    .await?;
    let db = InstalledSqlite::fixture_connection(&config).await?;
    db.execute_raw(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
        "INSERT INTO driver(id,name,driver_type,source,version,boot_contract,sdk_version,os_type,os_arch,size,path,checksum,metadata) VALUES(1,'fixture','fixture',0,'1.0.0',?,?,2,1,1,'/fixture/driver',?,'{}')",
        [SDK_BOOT_CONTRACT.into(), SDK_VERSION.into(), "a".repeat(64).into()],
    )).await?;
    db.execute_raw(Statement::from_string(DatabaseBackend::Sqlite, "INSERT INTO channel(id,driver_id,name,connection_policy,driver_config) VALUES(1,1,'fixture','{}','{}')")).await?;
    ChannelConfigurationRepository::insert_initial(&db, 1).await?;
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
        assets::insert(
            &db,
            &AssetInfo {
                digest,
                size_bytes: 1,
                source,
                imported_by: "user:1".into(),
                created_at: Utc::now(),
            },
        )
        .await?;
    }
    Ok((repository, db))
}

fn contract() -> IedContract {
    let document = AssetDigest::from([1; 32]);
    IedContract {
        substitution: vec![],
        manufacturer: Some("Declared vendor".into()),
        model: None,
        firmware: None,
        domains: vec!["Plant".into()],
        documents: vec![DocumentReference {
            digest: document,
            roles: vec![DocumentRole::Pics, DocumentRole::Pixit],
            label: "Original declarations".into(),
            locator: Some("clause 12".into()),
        }],
        parts: vec![PartDeclaration {
            part: StandardPart::Acsi72,
            edition: Edition {
                major: 2,
                amendment: 0,
            },
            publication: "IEC 61850-7-2:2010".into(),
            sources: vec![document],
        }],
    }
}

#[tokio::test]
async fn old_claims_remain_snapshot_evidence_and_cannot_be_substituted_after_revision_advance(
) -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let (repository, db) = database(&directory.path().join("capture.db")).await?;
    let reader = repository.engineering_capture_store();
    let revision = "1".parse()?;
    assert!(matches!(
        reader
            .capture_declarations(1, revision, MAX_CONTRACT_BYTES)
            .await?,
        CapturedDeclarations::Unrecorded {}
    ));
    let record = EngineeringPublicationRecord {
        channel_id: 1,
        desired_revision: "1".into(),
        base_revision: None,
        source_digest: AssetDigest::from([2; 32]),
        preview_digest: ng_gateway_domain::domain::commissioning::publication::ReviewDigest(
            [3; 32],
        ),
        published_by: "user:1".into(),
        created_at: Utc::now(),
    };
    let tx = db.begin().await?;
    tx.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "INSERT INTO channel(id,driver_id,name,connection_policy,driver_config) VALUES(513,1,'next batch','{}','{}')",
    ))
    .await?;
    ChannelConfigurationRepository::insert_initial(&tx, 513).await?;
    let next_batch = EngineeringPublicationRecord {
        channel_id: 513,
        ..record.clone()
    };
    let limits = EngineeringPublicationQuotaLimits::from(&EngineeringSettings::default());
    let small = EngineeringPublicationQuotaLimits {
        max_publication_bytes: EngineeringPublicationQuotaLimits::MIN_BYTES,
        ..limits
    };
    let reviewed_body = serde_json::json!({ "review": "test evidence ".repeat(320) }).to_string();
    let large = seal_worksheet(&tx, record.source_digest, &reviewed_body).await?;
    let current = seal_worksheet(&tx, record.source_digest, "{}").await?;
    let other = seal_worksheet(&tx, next_batch.source_digest, "{}").await?;
    assert_eq!(
        PublicationSql::insert(&tx, &record, large, Some(&contract()), &[], &small,).await?,
        PublicationInsert::ByteLimit
    );
    let accounting = tx
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT used_count,used_bytes FROM engineering_publication_capacity WHERE singleton=1",
        ))
        .await?
        .ok_or("publication accounting fixture missing")?;
    assert_eq!(
        (
            accounting.try_get::<i64>("", "used_count")?,
            accounting.try_get::<i64>("", "used_bytes")?
        ),
        (0, 0)
    );
    let inserted =
        PublicationSql::insert(&tx, &record, current, Some(&contract()), &[], &limits).await?;
    assert_eq!(inserted, PublicationInsert::Inserted);
    assert_eq!(
        PublicationSql::insert(&tx, &next_batch, other, None, &[], &limits).await?,
        PublicationInsert::Inserted
    );
    tx.commit().await?;
    // Both boundary IDs refer to their own live desired revision.
    assert_eq!(reader.current(1).await?, Some(record.clone()));
    assert_eq!(reader.current(513).await?, Some(next_batch.clone()));
    assert!(reader.current(512).await?.is_none());
    let (count, bytes) = reader.usage().await?;
    assert_eq!(count, 2);
    assert!(bytes > 0);
    let captured = reader
        .capture_declarations(1, revision, MAX_CONTRACT_BYTES)
        .await?;
    let CapturedDeclarations::Published { snapshot } = &captured else {
        return Err("published snapshot missing".into());
    };
    assert_eq!(snapshot.publication, record);
    assert_eq!(snapshot.contract, contract());
    assert!(matches!(
        reader.capture_declarations(1, revision, 1).await,
        Err(NGError::ResourceExhausted(_))
    ));
    ChannelConfigurationRepository::advance(&db, 1, 1).await?;
    assert_eq!(reader.current(513).await?, Some(next_batch));
    assert!(reader.current(1).await?.is_none());
    assert!(matches!(
        reader
            .capture_declarations(1, revision, MAX_CONTRACT_BYTES)
            .await,
        Err(NGError::ConfigurationConflict(_))
    ));
    assert!(matches!(
        reader
            .capture_declarations(1, "2".parse()?, MAX_CONTRACT_BYTES)
            .await?,
        CapturedDeclarations::Unrecorded {}
    ));
    assert_eq!(snapshot.contract, contract());
    captured.validate(1, revision)?;
    assert!(captured.validate(1, "2".parse()?).is_err());
    Ok(())
}

/// Activation verifies each distinct immutable original across every digest page.
#[tokio::test]
async fn activation_reads_all_originals_in_digest_order() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("publication.sqlite");
    let (repository, db) = database(&path).await?;
    let shared_document_and_dependency = AssetDigest::from([4; 32]);
    let dependency_source = repository
        .engineering_asset_reader()
        .get(shared_document_and_dependency)
        .await?
        .ok_or("missing standard reference")?
        .source;
    let mut dependencies = vec![shared_document_and_dependency];
    for digest in (5..=37).map(|byte| AssetDigest::from([byte; 32])) {
        assets::insert(
            &db,
            &AssetInfo {
                digest,
                size_bytes: 1,
                source: dependency_source.clone(),
                imported_by: "user:1".into(),
                created_at: Utc::now(),
            },
        )
        .await?;
        dependencies.push(digest);
    }
    let record = EngineeringPublicationRecord {
        channel_id: 1,
        desired_revision: "1".into(),
        base_revision: None,
        source_digest: AssetDigest::from([2; 32]),
        preview_digest: ng_gateway_domain::domain::commissioning::publication::ReviewDigest(
            [3; 32],
        ),
        published_by: "user:1".into(),
        created_at: Utc::now(),
    };
    let mut contract = contract();
    contract.documents.push(DocumentReference {
        digest: shared_document_and_dependency,
        roles: vec![DocumentRole::StandardReference],
        label: "Reference names".into(),
        locator: None,
    });
    let transaction = db.begin().await?;
    assert_eq!(
        PublicationSql::insert(
            &transaction,
            &record,
            seal_worksheet(&transaction, record.source_digest, "{}").await?,
            Some(&contract),
            &dependencies,
            &EngineeringPublicationQuotaLimits::from(&EngineeringSettings::default()),
        )
        .await?,
        PublicationInsert::Inserted
    );
    transaction.commit().await?;

    let mut expected = vec![contract.documents[0].digest, record.source_digest];
    expected.extend(dependencies);
    let reader = repository.engineering_publication_reader();
    let first = reader.activation_originals_page(1, 1, None).await?;
    assert_eq!(first, expected[..32]);
    let second = reader
        .activation_originals_page(1, 1, first.last().copied())
        .await?;
    assert_eq!(second, expected[32..]);
    assert!(reader
        .activation_originals_page(1, 1, second.last().copied())
        .await?
        .is_empty());
    assert!(reader
        .activation_originals_page(1, 2, None)
        .await?
        .is_empty());
    Ok(())
}

/// The typed name check binds the name as data and fences the retained channel by ID.
#[tokio::test]
async fn engineering_channel_name_check_preserves_identity_and_literal_names(
) -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let (_repository, db) = database(&directory.path().join("capture.db")).await?;
    assert!(matches!(
        PublicationSql::check_name(&db, "fixture", None).await,
        Err(NGError::ConfigurationConflict(_))
    ));
    assert!(matches!(
        PublicationSql::check_name(&db, "fixture", Some(2)).await,
        Err(NGError::ConfigurationConflict(_))
    ));
    PublicationSql::check_name(&db, "fixture", Some(1)).await?;
    PublicationSql::check_name(&db, "customer's factory", None).await?;
    Ok(())
}

/// SQL enforces the same provenance boundary even when a caller bypasses the coordinator.
#[tokio::test]
async fn namespace_citations_remain_standard_only_through_atomic_publication_and_capture(
) -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let (repository, db) = database(&directory.path().join("capture.db")).await?;
    let namespace = AssetDigest::from([4; 32]);
    let record = EngineeringPublicationRecord {
        channel_id: 1,
        desired_revision: "1".into(),
        base_revision: None,
        source_digest: AssetDigest::from([2; 32]),
        preview_digest: ng_gateway_domain::domain::commissioning::publication::ReviewDigest(
            [3; 32],
        ),
        published_by: "user:1".into(),
        created_at: Utc::now(),
    };
    let mut reference = contract();
    reference.documents[0].digest = namespace;
    reference.documents[0].roles = vec![DocumentRole::StandardReference];
    reference.parts[0].sources = vec![namespace];
    for (digest, roles) in [
        (namespace, vec![DocumentRole::Pics]),
        (namespace, vec![DocumentRole::Mics]),
        (
            namespace,
            vec![DocumentRole::StandardReference, DocumentRole::Pics],
        ),
        (
            AssetDigest::from([2; 32]),
            vec![DocumentRole::StandardReference],
        ),
    ] {
        let mut invalid = reference.clone();
        invalid.documents[0].digest = digest;
        invalid.documents[0].roles = roles;
        invalid.parts[0].sources = vec![digest];
        let tx = db.begin().await?;
        assert!(matches!(
            PublicationSql::insert(
                &tx,
                &record,
                seal_worksheet(&tx, record.source_digest, "{}").await?,
                Some(&invalid),
                &[],
                &EngineeringPublicationQuotaLimits::from(&EngineeringSettings::default()),
            )
            .await,
            Err(NGError::StorageError(_))
        ));
        tx.rollback().await?;
        let quota = db.query_one_raw(Statement::from_string(DatabaseBackend::Sqlite,
            "SELECT used_count,used_bytes FROM engineering_publication_capacity WHERE singleton=1",
        )).await?.ok_or("publication quota missing")?;
        assert_eq!(quota.try_get::<i64>("", "used_count")?, 0);
        assert_eq!(quota.try_get::<i64>("", "used_bytes")?, 0);
    }
    let tx = db.begin().await?;
    let inserted = PublicationSql::insert(
        &tx,
        &record,
        seal_worksheet(&tx, record.source_digest, "{}").await?,
        Some(&reference),
        &[],
        &EngineeringPublicationQuotaLimits::from(&EngineeringSettings::default()),
    )
    .await?;
    assert_eq!(inserted, PublicationInsert::Inserted);
    tx.commit().await?;
    let tx = db.begin().await?;
    let captured =
        PublicationSql::capture_declarations(&tx, 1, "1".parse()?, MAX_CONTRACT_BYTES).await?;
    tx.commit().await?;
    let CapturedDeclarations::Published { snapshot } = captured else {
        return Err("namespace citation capture missing".into());
    };
    assert_eq!(snapshot.contract, reference);
    assert!(matches!(
        repository
            .engineering_asset_reader()
            .get(namespace)
            .await?
            .ok_or("namespace missing")?
            .source,
        AssetSource::Nsd { .. }
    ));
    assert!(db
        .execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "DELETE FROM engineering_asset WHERE digest=?",
            [namespace.to_string().into()],
        ))
        .await
        .is_err());
    Ok(())
}
