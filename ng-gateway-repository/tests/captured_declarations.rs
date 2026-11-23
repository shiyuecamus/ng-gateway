//! Same-revision documentary snapshots use the real boot SQLite constraints and caller transaction.

use chrono::Utc;
use ng_gateway_error::NGError;
use ng_gateway_models::{
    domain::{
        engineering::{AssetInfo, AssetSource, XmlEncoding},
        engineering_publication::EngineeringPublicationRecord,
        ied_contract::CapturedDeclarations,
    },
    settings::{EngineeringPublicationQuotaLimits, EngineeringSettings},
};
use ng_gateway_repository::{
    channel_configuration::ChannelConfigurationRepository,
    engineering_asset::EngineeringAssetRepository,
    engineering_publication::{EngineeringPublicationRepository, PublicationInsert},
};
use ng_gateway_sdk::engineering::declarations::{
    DocumentReference, DocumentRole, Edition, IedContract, PartDeclaration, StandardPart,
    MAX_CONTRACT_BYTES,
};
use ng_gateway_sdk::{
    engineering::{AssetDigest, NsdIdentity},
    sdk::{SDK_BOOT_CONTRACT, SDK_VERSION},
};
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseBackend, DatabaseConnection, Statement,
    TransactionTrait,
};
use std::error::Error;

async fn database(url: &str) -> Result<DatabaseConnection, Box<dyn Error>> {
    let mut options = ConnectOptions::new(url);
    options.max_connections(1);
    let db = Database::connect(options).await?;
    ng_gateway_storage::boot::initialize(&db).await?;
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
        EngineeringAssetRepository::insert(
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
    Ok(db)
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
    let db = database("sqlite::memory:").await?;
    let revision = "1".parse()?;
    let tx = db.begin().await?;
    assert!(matches!(
        EngineeringPublicationRepository::capture_declarations(
            &tx,
            1,
            revision,
            MAX_CONTRACT_BYTES
        )
        .await?,
        CapturedDeclarations::Unrecorded {}
    ));
    tx.commit().await?;
    let record = EngineeringPublicationRecord {
        channel_id: 1,
        desired_revision: "1".into(),
        base_revision: None,
        source_digest: AssetDigest::from([2; 32]),
        preview_digest: AssetDigest::from([3; 32]),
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
    assert_eq!(
        EngineeringPublicationRepository::insert(
            &tx,
            &record,
            &reviewed_body,
            Some(&contract()),
            &[],
            &small,
        )
        .await?,
        PublicationInsert::ByteLimit
    );
    assert_eq!(EngineeringPublicationRepository::usage(&tx).await?, (0, 0));
    let inserted = EngineeringPublicationRepository::insert(
        &tx,
        &record,
        "{}",
        Some(&contract()),
        &[],
        &limits,
    )
    .await?;
    assert_eq!(inserted, PublicationInsert::Inserted);
    assert_eq!(
        EngineeringPublicationRepository::insert(&tx, &next_batch, "{}", None, &[], &limits)
            .await?,
        PublicationInsert::Inserted
    );
    tx.commit().await?;
    // Require a publication from each chunk and repeat one ID across the boundary.
    let mut wanted: Vec<i32> = (1..=513).collect();
    wanted.push(1);
    let listed = EngineeringPublicationRepository::list_current(&db, &wanted).await?;
    assert_eq!(listed.len(), 2);
    assert_eq!(listed.get(&1), Some(&record));
    assert_eq!(listed.get(&513), Some(&next_batch));
    assert_eq!(
        EngineeringPublicationRepository::current(&db, 1).await?,
        Some(record.clone())
    );
    let tx = db.begin().await?;
    let captured = EngineeringPublicationRepository::capture_declarations(
        &tx,
        1,
        revision,
        MAX_CONTRACT_BYTES,
    )
    .await?;
    tx.commit().await?;
    let CapturedDeclarations::Published { snapshot } = &captured else {
        return Err("published snapshot missing".into());
    };
    assert_eq!(snapshot.publication, record);
    assert_eq!(snapshot.contract, contract());
    let tx = db.begin().await?;
    assert!(matches!(
        EngineeringPublicationRepository::capture_declarations(&tx, 1, revision, 1).await,
        Err(NGError::ResourceExhausted(_))
    ));
    tx.rollback().await?;
    ChannelConfigurationRepository::advance(&db, 1, 1).await?;
    let listed = EngineeringPublicationRepository::list_current(&db, &wanted).await?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed.get(&513), Some(&next_batch));
    assert!(EngineeringPublicationRepository::current(&db, 1)
        .await?
        .is_none());
    let tx = db.begin().await?;
    assert!(matches!(
        EngineeringPublicationRepository::capture_declarations(
            &tx,
            1,
            revision,
            MAX_CONTRACT_BYTES
        )
        .await,
        Err(NGError::ConfigurationConflict(_))
    ));
    tx.rollback().await?;
    let tx = db.begin().await?;
    assert!(matches!(
        EngineeringPublicationRepository::capture_declarations(
            &tx,
            1,
            "2".parse()?,
            MAX_CONTRACT_BYTES
        )
        .await?,
        CapturedDeclarations::Unrecorded {}
    ));
    tx.commit().await?;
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
    let db = database(&format!("sqlite://{}?mode=rwc", path.display())).await?;
    let shared_document_and_dependency = AssetDigest::from([4; 32]);
    let dependency_source = EngineeringAssetRepository::get(&db, shared_document_and_dependency)
        .await?
        .ok_or("missing standard reference")?
        .source;
    let mut dependencies = vec![shared_document_and_dependency];
    for digest in (5..=37).map(|byte| AssetDigest::from([byte; 32])) {
        EngineeringAssetRepository::insert(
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
        preview_digest: AssetDigest::from([3; 32]),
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
        EngineeringPublicationRepository::insert(
            &transaction,
            &record,
            "{}",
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
    let first =
        EngineeringPublicationRepository::activation_originals_page(&db, 1, 1, None).await?;
    assert_eq!(first, expected[..32]);
    let second = EngineeringPublicationRepository::activation_originals_page(
        &db,
        1,
        1,
        first.last().copied(),
    )
    .await?;
    assert_eq!(second, expected[32..]);
    assert!(EngineeringPublicationRepository::activation_originals_page(
        &db,
        1,
        1,
        second.last().copied(),
    )
    .await?
    .is_empty());
    assert!(
        EngineeringPublicationRepository::activation_originals_page(&db, 1, 2, None)
            .await?
            .is_empty()
    );
    Ok(())
}

/// The typed name check binds the name as data and fences the retained channel by ID.
#[tokio::test]
async fn engineering_channel_name_check_preserves_identity_and_literal_names(
) -> Result<(), Box<dyn Error>> {
    let db = database("sqlite::memory:").await?;
    assert!(matches!(
        EngineeringPublicationRepository::check_name(&db, "fixture", None).await,
        Err(NGError::ConfigurationConflict(_))
    ));
    assert!(matches!(
        EngineeringPublicationRepository::check_name(&db, "fixture", Some(2)).await,
        Err(NGError::ConfigurationConflict(_))
    ));
    EngineeringPublicationRepository::check_name(&db, "fixture", Some(1)).await?;
    EngineeringPublicationRepository::check_name(&db, "customer's factory", None).await?;
    Ok(())
}

/// SQL enforces the same provenance boundary even when a caller bypasses the coordinator.
#[tokio::test]
async fn namespace_citations_remain_standard_only_through_atomic_publication_and_capture(
) -> Result<(), Box<dyn Error>> {
    let db = database("sqlite::memory:").await?;
    let namespace = AssetDigest::from([4; 32]);
    let record = EngineeringPublicationRecord {
        channel_id: 1,
        desired_revision: "1".into(),
        base_revision: None,
        source_digest: AssetDigest::from([2; 32]),
        preview_digest: AssetDigest::from([3; 32]),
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
            EngineeringPublicationRepository::insert(
                &tx,
                &record,
                "{}",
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
    let inserted = EngineeringPublicationRepository::insert(
        &tx,
        &record,
        "{}",
        Some(&reference),
        &[],
        &EngineeringPublicationQuotaLimits::from(&EngineeringSettings::default()),
    )
    .await?;
    assert_eq!(inserted, PublicationInsert::Inserted);
    tx.commit().await?;
    let tx = db.begin().await?;
    let captured = EngineeringPublicationRepository::capture_declarations(
        &tx,
        1,
        "1".parse()?,
        MAX_CONTRACT_BYTES,
    )
    .await?;
    tx.commit().await?;
    let CapturedDeclarations::Published { snapshot } = captured else {
        return Err("namespace citation capture missing".into());
    };
    assert_eq!(snapshot.contract, reference);
    assert!(matches!(
        EngineeringAssetRepository::get(&db, namespace)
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
