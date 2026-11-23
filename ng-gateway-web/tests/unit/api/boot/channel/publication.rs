//! Publication metadata regression for the real channel-page receiver.
//!
//! Include as a child module of `channel_page_tests`. The fixture uses the real
//! boot constraints and catalog APIs; it does not qualify route authorization.

use super::fixture::{params, web_owner, Fixture, OwnedSystem, TestResult};
use super::{load_page, page_data, RuntimeState};
use chrono::Utc;
use ng_gateway_error::{storage::StorageError, web::WebError};
use ng_gateway_models::{
    domain::{
        common::SortOrder,
        engineering::{AssetInfo, AssetSource, XmlEncoding},
        engineering_publication::EngineeringPublicationRecord,
    },
    settings::{EngineeringPublicationQuotaLimits, EngineeringSettings},
};
use ng_gateway_repository::{
    channel_configuration::ChannelConfigurationRepository,
    engineering_asset::EngineeringAssetRepository,
    engineering_publication::{EngineeringPublicationRepository, PublicationInsert},
};
use ng_gateway_sdk::engineering::AssetDigest;
use sea_orm::{
    sqlx, ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, Statement, TransactionTrait,
};
use std::io;

async fn publish(
    db: &DatabaseConnection,
    channel_id: i32,
    desired_revision: i64,
    base_revision: Option<i64>,
    source_digest: AssetDigest,
) -> TestResult {
    let record = EngineeringPublicationRecord {
        channel_id,
        desired_revision: desired_revision.to_string(),
        base_revision: base_revision.map(|revision| revision.to_string()),
        source_digest,
        preview_digest: AssetDigest::from([3; 32]),
        published_by: "user:1".into(),
        created_at: Utc::now(),
    };
    let transaction = db.begin().await?;
    let inserted = EngineeringPublicationRepository::insert(
        &transaction,
        &record,
        "{}",
        None,
        &[],
        &EngineeringPublicationQuotaLimits::from(&EngineeringSettings::default()),
    )
    .await?;
    assert_eq!(inserted, PublicationInsert::Inserted);
    transaction.commit().await?;
    Ok(())
}

/// The boot schema accepts deterministic Julian-day text, whereas SQLx's
/// chrono decoder only accepts RFC3339/the enumerated year-month-day formats.
/// Insert a fresh immutable row; do not UPDATE or disable any publication guard.
async fn insert_sqlite_valid_but_undecodable_date(
    db: &DatabaseConnection,
    channel_id: i32,
    source_digest: AssetDigest,
) -> TestResult {
    let request_json = "{}";
    let contract_json = "null";
    let published_by = "user:1";
    // Exactly the existing insert() charge with no contract documents/dependencies.
    let charged = request_json
        .len()
        .checked_add(contract_json.len())
        .and_then(|bytes| bytes.checked_add(published_by.len()))
        .and_then(|bytes| bytes.checked_add(512))
        .and_then(|bytes| i64::try_from(bytes).ok())
        .ok_or_else(|| io::Error::other("publication fixture charge overflow"))?;
    let settings = EngineeringSettings::default();
    let maximum_bytes = i64::try_from(settings.max_publication_bytes)?;
    let maximum_count = i64::try_from(settings.max_publications)?;
    let transaction = db.begin().await?;
    let capacity = transaction
        .execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "UPDATE engineering_publication_capacity SET used_count=used_count+1,used_bytes=used_bytes+? WHERE singleton=1 AND used_count<? AND used_bytes<=?-?",
            vec![charged.into(), maximum_count.into(), maximum_bytes.into(), charged.into()],
        ))
        .await?;
    if capacity.rows_affected() != 1 {
        return Err(io::Error::other("publication fixture capacity was not admitted").into());
    }
    let inserted = transaction
        .execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "INSERT INTO engineering_publication(channel_id,desired_revision,base_revision,source_digest,preview_digest,published_by,request_json,contract_json,charged_bytes,created_at) VALUES(?,?,?,?,?,?,?,?,?,?)",
            vec![
                channel_id.into(),
                1_i64.into(),
                Option::<i64>::None.into(),
                source_digest.to_string().into(),
                AssetDigest::from([4; 32]).to_string().into(),
                published_by.into(),
                request_json.into(),
                contract_json.into(),
                charged.into(),
                "2451544.5".into(),
            ],
        ))
        .await?;
    if inserted.rows_affected() != 1 {
        return Err(io::Error::other("publication fixture row was not inserted").into());
    }
    transaction.commit().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn publication_revision_matching_decimal_and_error_order_remain_exact() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture
        .seed_channel(1, "publication first", "{}", "{}", None, 0)
        .await?;
    let source_digest = AssetDigest::from([2; 32]);
    EngineeringAssetRepository::insert(
        &fixture.db,
        &AssetInfo {
            digest: source_digest,
            size_bytes: 1,
            source: AssetSource::Scl {
                profile: "2007B4".into(),
                encoding: XmlEncoding::Utf8,
            },
            imported_by: "user:1".into(),
            created_at: Utc::now(),
        },
    )
    .await?;
    publish(&fixture.db, 1, 1, None, source_digest).await?;
    let owner = web_owner()?;
    let runtime = RuntimeState::new(1, "installed-fixture");
    let reply = load_page(
        &fixture.db,
        params(1, 10, None, None, Some("id"), Some(SortOrder::Asc)),
        &owner,
        &runtime,
        true,
    )
    .await?;
    let page = page_data(&reply)?;
    assert_eq!(page.records.len(), 1);
    let channel = &page.records[0];
    let configuration = channel
        .configuration
        .as_ref()
        .ok_or("missing current configuration")?;
    let publication = channel
        .engineering_publication
        .as_ref()
        .ok_or("missing current publication")?;
    assert_eq!(configuration.desired_revision, "1");
    assert_eq!(publication.desired_revision, "1");
    assert_eq!(publication.base_revision, None);
    assert_eq!(publication.source_digest, source_digest);
    drop(reply);

    ChannelConfigurationRepository::advance(&fixture.db, 1, 1).await?;
    let reply = load_page(
        &fixture.db,
        params(1, 10, None, None, Some("id"), Some(SortOrder::Asc)),
        &owner,
        &runtime,
        true,
    )
    .await?;
    let channel = &page_data(&reply)?.records[0];
    assert_eq!(
        channel
            .configuration
            .as_ref()
            .ok_or("missing advanced configuration")?
            .desired_revision,
        "2"
    );
    assert!(
        channel.engineering_publication.is_none(),
        "an ordinary new revision inherited historical provenance"
    );
    drop(reply);

    // This valid persisted state is far beyond JavaScript's exact integer range.
    sqlx::query("UPDATE channel_configuration SET desired_revision=? WHERE channel_id=1")
        .bind(i64::MAX)
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;
    publish(&fixture.db, 1, i64::MAX, Some(i64::MAX - 1), source_digest).await?;
    let reply = load_page(
        &fixture.db,
        params(1, 10, None, None, Some("id"), Some(SortOrder::Asc)),
        &owner,
        &runtime,
        true,
    )
    .await?;
    let channel = &page_data(&reply)?.records[0];
    let publication = channel
        .engineering_publication
        .as_ref()
        .ok_or("missing large-revision publication")?;
    assert_eq!(
        channel
            .configuration
            .as_ref()
            .ok_or("missing large configuration")?
            .desired_revision,
        i64::MAX.to_string()
    );
    assert_eq!(publication.desired_revision, i64::MAX.to_string());
    assert_eq!(
        publication.base_revision.as_deref(),
        Some((i64::MAX - 1).to_string().as_str())
    );
    let wire = serde_json::to_value(page_data(&reply)?)?;
    assert_eq!(
        wire["records"][0]["configuration"]["desiredRevision"],
        i64::MAX.to_string()
    );
    assert_eq!(
        wire["records"][0]["engineeringPublication"]["desiredRevision"],
        i64::MAX.to_string()
    );
    assert_eq!(
        wire["records"][0]["engineeringPublication"]["baseRevision"],
        (i64::MAX - 1).to_string()
    );
    drop(reply);

    fixture
        .seed_channel(2, "publication second", "{}", "{}", Some(1000), 0)
        .await?;
    insert_sqlite_valid_but_undecodable_date(&fixture.db, 2, source_digest).await?;
    sqlx::query("DELETE FROM channel_configuration WHERE channel_id=1")
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;
    let oracle = EngineeringPublicationRepository::list_current(&fixture.db, &[1, 2])
        .await
        .expect_err("the existing publication reader must reject the stored chrono value");
    let expected = oracle.to_string();
    assert!(
        expected.contains("invalid datetime: 2451544.5"),
        "unexpected oracle error: {expected}"
    );
    let actual = load_page(
        &fixture.db,
        params(1, 10, None, None, Some("id"), Some(SortOrder::Asc)),
        &owner,
        &runtime,
        true,
    )
    .await;
    match actual {
        Err(WebError::StorageError(StorageError::DBError(DbErr::Custom(message)))) => {
            assert_eq!(message, expected);
        }
        Err(error) => {
            return Err(io::Error::other(format!(
                "publication corruption lost its original precedence/category: {error}"
            ))
            .into())
        }
        Ok(reply) => {
            drop(reply);
            return Err(io::Error::other(
                "corrupt publication was accepted despite missing earlier configuration",
            )
            .into());
        }
    }
    owner.stop().await?;
    fixture.close().await
}
