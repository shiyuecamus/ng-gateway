//! Publication metadata regression for the real channel-page receiver.
//!
//! Include as a child module of `channel_page_tests`. The fixture uses the real
//! boot constraints and catalog APIs; it does not qualify route authorization.

use super::{
    fixture::{params, web_owner, Fixture, OwnedSystem, TestResult},
    load_page, page_data, RuntimeState,
};
use crate::response::error::WebError;
use chrono::Utc;
use ng_gateway_domain::{
    domain::{common::SortOrder, engineering_publication::EngineeringPublicationRecord},
    settings::EngineeringSettings,
};
use ng_gateway_sdk::engineering::AssetDigest;
use ng_gateway_test_support::{sqlite::database_cause, sqlite_rows};
use sea_orm::{
    sqlx, ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, Statement, TransactionTrait,
    Value,
};
use std::io::Error as IoError;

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
        preview_digest: ng_gateway_domain::domain::commissioning::publication::ReviewDigest(
            [3; 32],
        ),
        published_by: "user:1".into(),
        created_at: Utc::now(),
    };
    seed_publication(db, &record, record.created_at.into()).await
}

/// The boot schema accepts deterministic Julian-day text, whereas SQLx's
/// chrono decoder only accepts RFC3339/the enumerated year-month-day formats.
async fn insert_sqlite_valid_but_undecodable_date(
    db: &DatabaseConnection,
    channel_id: i32,
    source_digest: AssetDigest,
) -> TestResult {
    let record = EngineeringPublicationRecord {
        channel_id,
        desired_revision: "1".into(),
        base_revision: None,
        source_digest,
        preview_digest: ng_gateway_domain::domain::commissioning::publication::ReviewDigest(
            [4; 32],
        ),
        published_by: "user:1".into(),
        created_at: Utc::now(),
    };
    seed_publication(db, &record, "2451544.5".into()).await
}

/// Prepare real persisted reader fixtures without exposing the writer's helper.
async fn seed_publication(
    db: &DatabaseConnection,
    record: &EngineeringPublicationRecord,
    created_at: Value,
) -> TestResult {
    let contract_json = "null";
    let published_by = record.published_by.as_str();
    // Exactly the existing insert() charge with no contract documents/dependencies.
    let charged = "{}"
        .len()
        .checked_add(contract_json.len())
        .and_then(|size| size.checked_add(published_by.len()))
        .and_then(|bytes| bytes.checked_add(512))
        .and_then(|bytes| i64::try_from(bytes).ok())
        .ok_or_else(|| IoError::other("publication fixture charge overflow"))?;
    let settings = EngineeringSettings::default();
    let maximum_bytes = i64::try_from(settings.max_publication_bytes)?;
    let maximum_count = i64::try_from(settings.max_publications)?;
    let transaction = db.begin().await?;
    let worksheet = ng_gateway_test_support::sqlite_rows::seal_worksheet(
        &transaction,
        record.source_digest,
        "{}",
    )
    .await?
    .to_string();
    let capacity = transaction
        .execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "UPDATE engineering_publication_capacity SET used_count=used_count+1,used_bytes=used_bytes+? WHERE singleton=1 AND used_count<? AND used_bytes<=?-?",
            vec![charged.into(), maximum_count.into(), maximum_bytes.into(), charged.into()],
        ))
        .await?;
    if capacity.rows_affected() != 1 {
        return Err(IoError::other("publication fixture capacity was not admitted").into());
    }
    let inserted = transaction
        .execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "INSERT INTO engineering_publication(channel_id,desired_revision,base_revision,source_digest,preview_digest,published_by,worksheet_id,contract_json,charged_bytes,created_at) VALUES(?,?,?,?,?,?,?,?,?,?)",
            vec![
                record.channel_id.into(),
                record.desired_revision.parse::<i64>()?.into(),
                record.base_revision.as_deref().map(str::parse::<i64>).transpose()?.into(),
                record.source_digest.to_string().into(),
                record.preview_digest.to_string().into(),
                published_by.into(),
                worksheet.into(),
                contract_json.into(),
                charged.into(),
                created_at,
            ],
        ))
        .await?;
    if inserted.rows_affected() != 1 {
        return Err(IoError::other("publication fixture row was not inserted").into());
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
    fixture.seed_reference(source_digest).await?;
    publish(&fixture.seed_db, 1, 1, None, source_digest).await?;
    let owner = web_owner()?;
    let runtime = RuntimeState::new(1, "installed-fixture");
    let reply = load_page(
        &fixture,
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
    assert_eq!(publication.source_digest.0, <[u8; 32]>::from(source_digest));
    drop(reply);

    let updated = fixture.seed_db.execute_raw(sqlite_rows::statement(
        "UPDATE channel_configuration SET desired_revision=2,state='pending',last_error=NULL,updated_at=CURRENT_TIMESTAMP WHERE channel_id=1 AND desired_revision=1",
        [],
    )).await?;
    assert_eq!(updated.rows_affected(), 1);
    let reply = load_page(
        &fixture,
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
        .execute(fixture.seed_db.get_sqlite_connection_pool())
        .await?;
    publish(
        &fixture.seed_db,
        1,
        i64::MAX,
        Some(i64::MAX - 1),
        source_digest,
    )
    .await?;
    let reply = load_page(
        &fixture,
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
        wire["records"][0]["configuration"]["desired_revision"],
        i64::MAX.to_string()
    );
    assert_eq!(
        wire["records"][0]["engineering_publication"]["desired_revision"],
        i64::MAX.to_string()
    );
    assert_eq!(
        wire["records"][0]["engineering_publication"]["base_revision"],
        (i64::MAX - 1).to_string()
    );
    drop(reply);

    fixture
        .seed_channel(2, "publication second", "{}", "{}", Some(1000), 0)
        .await?;
    insert_sqlite_valid_but_undecodable_date(&fixture.seed_db, 2, source_digest).await?;
    sqlx::query("DELETE FROM channel_configuration WHERE channel_id=1")
        .execute(fixture.seed_db.get_sqlite_connection_pool())
        .await?;
    let oracle = fixture
        .publication_timestamp(2)
        .await
        .expect_err("the existing publication reader must reject the stored chrono value");
    let expected = oracle.to_string();
    assert!(
        expected.contains("invalid datetime: 2451544.5"),
        "unexpected oracle error: {expected}"
    );
    let actual = load_page(
        &fixture,
        params(1, 10, None, None, Some("id"), Some(SortOrder::Asc)),
        &owner,
        &runtime,
        true,
    )
    .await;
    match actual {
        Err(error) => {
            let WebError::StorageError(cause) = &error else {
                return Err(error.into());
            };
            let Some(DbErr::Custom(message)) = database_cause(cause) else {
                return Err(IoError::other(format!(
                    "publication corruption lost its original precedence/category: {error}"
                ))
                .into());
            };
            assert_eq!(message, &expected);
        }
        Ok(reply) => {
            drop(reply);
            return Err(IoError::other(
                "corrupt publication was accepted despite missing earlier configuration",
            )
            .into());
        }
    }
    owner.stop().await?;
    fixture.close().await
}
