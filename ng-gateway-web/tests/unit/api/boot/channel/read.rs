//! Include as a child of `channel_page_tests` using `#[path = "read_tests.rs"]`.
//! Reuses that module's real boot/native/Web fixtures; no Gateway or auth facade.
//! Missing-row adaptation mirrors the detail handler, without claiming route authorization.

use super::super::receiver;
use super::{
    configuration_error_message,
    fixture::{receiving, web_owner, Fixture, OwnedSystem, TestResult},
    into_bytes, occupy_except, persisted_json_error, RuntimeState,
};
use crate::ingress::{input_error, owner::Owner};
use actix_web::{http::StatusCode, test, Responder, ResponseError};
use bytes::Bytes;
use chrono::Utc;
use ng_gateway_error::{storage::StorageError, web::WebError, WebResult};
use ng_gateway_models::{
    domain::{
        channel::ChannelInfo,
        common::{SortOrder, SortParams},
        engineering::{AssetInfo, AssetSource, XmlEncoding},
    },
    enums::common::EntityType,
    settings::EngineeringSettings,
    web::{input::RequestInput, WebResponse},
    SouthwardManager,
};
use ng_gateway_repository::{
    channel::read::ChannelSnapshot, channel_configuration::ChannelConfigurationRepository,
    engineering_asset::EngineeringAssetRepository,
    engineering_publication::EngineeringPublicationRepository,
};
use ng_gateway_runtime::allocation::Shared;
use ng_gateway_sdk::engineering::AssetDigest;
use sea_orm::{
    sqlx, ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, Statement, TransactionTrait,
};
use serde::Serialize;
use serde_json::Value;
use std::{io, sync::atomic::Ordering};

type Reply<T> = RequestInput<WebResult<WebResponse<T>>>;

fn sort(field: Option<&str>, order: Option<SortOrder>) -> SortParams {
    SortParams {
        sort_by: field.map(str::to_owned),
        sort_order: order,
    }
}

async fn list(
    db: &DatabaseConnection,
    query: SortParams,
    owner: &Shared<Owner>,
    runtime: &dyn SouthwardManager,
) -> WebResult<Reply<Vec<ChannelInfo>>> {
    let input = receiving(owner).map_err(input_error)?;
    let snapshot = ChannelSnapshot::list(db.clone(), query, input.storage_credit())
        .await
        .map_err(receiver::failure)?;
    receiver::receive_list(snapshot, input, runtime, false).await
}

async fn detail(
    db: &DatabaseConnection,
    id: i32,
    owner: &Shared<Owner>,
    runtime: &dyn SouthwardManager,
) -> WebResult<Reply<ChannelInfo>> {
    let input = receiving(owner).map_err(input_error)?;
    let snapshot = ChannelSnapshot::detail(db.clone(), id, input.storage_credit())
        .await
        .map_err(receiver::failure)?
        .ok_or_else(|| WebError::NotFound(EntityType::Channel.to_string()))?;
    receiver::receive_detail(snapshot, input, runtime, false).await
}

async fn metadata(
    db: &DatabaseConnection,
    id: i32,
    owner: &Shared<Owner>,
) -> WebResult<RequestInput<ChannelInfo>> {
    let input = receiving(owner).map_err(input_error)?;
    let snapshot = ChannelSnapshot::detail(db.clone(), id, input.storage_credit())
        .await
        .map_err(receiver::failure)?
        .ok_or_else(|| WebError::NotFound(EntityType::Channel.to_string()))?;
    receiver::receive_metadata(snapshot, input).await
}

fn data<T>(reply: &Reply<T>) -> TestResult<&T> {
    match &**reply {
        Ok(response) => response
            .data
            .as_ref()
            .ok_or_else(|| io::Error::other("read response omitted data").into()),
        Err(error) => Err(io::Error::other(format!("inner read error: {error}")).into()),
    }
}

fn error<T>(result: WebResult<T>) -> TestResult<WebError> {
    match result {
        Err(error) => Ok(error),
        Ok(value) => {
            drop(value);
            Err(io::Error::other("corrupt or refused read unexpectedly succeeded").into())
        }
    }
}

fn render<T: Serialize>(reply: Reply<T>, uri: &str) -> TestResult<Bytes> {
    let request = test::TestRequest::get().uri(uri).to_http_request();
    let response = reply.respond_to(&request);
    assert_eq!(response.status(), StatusCode::OK);
    into_bytes(response)
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn list_default_unknown_and_direction_only_keep_name_order_without_pagination() -> TestResult
{
    let fixture = Fixture::new().await?;
    fixture
        .seed_channel(1, "same", "{}", "null", None, 0)
        .await?;
    fixture
        .seed_channel(2, "same", "{}", "{}", Some(500), 1)
        .await?;
    fixture
        .seed_channel(3, "alpha", "{}", "{}", None, 0)
        .await?;
    for id in 4..=27 {
        fixture
            .seed_channel(id, &format!("z-{id:02}"), "{}", "{}", None, 0)
            .await?;
    }
    let owner = web_owner()?;
    let runtime = RuntimeState::new(2, "previous-installed-protocol");
    let ascending: Vec<i32> = [3, 1, 2].into_iter().chain(4..=27).collect();
    let descending: Vec<i32> = (4..=27).rev().chain([1, 2, 3]).collect();
    let cases = [
        (sort(None, None), ascending.clone()),
        (
            sort(Some("unknown"), Some(SortOrder::Desc)),
            ascending.clone(),
        ),
        (sort(None, Some(SortOrder::Desc)), ascending),
        (sort(Some("name"), Some(SortOrder::Desc)), descending),
        (
            sort(Some("id"), Some(SortOrder::Desc)),
            (1..=27).rev().collect(),
        ),
    ];
    for (query, expected) in cases {
        let reply = list(&fixture.db, query, &owner, &runtime).await?;
        let rows = data(&reply)?;
        assert_eq!(rows.iter().map(|row| row.id).collect::<Vec<_>>(), expected);
        assert_eq!(rows.len(), 27, "list must not inherit a page-size window");
        assert!(rows
            .iter()
            .all(|row| !row.can_activate && row.configuration.is_some()));
        let installed = rows
            .iter()
            .find(|row| row.id == 2)
            .ok_or("missing installed row")?;
        assert_eq!(installed.driver_type, "fixture:1.0.0");
        assert_eq!(
            installed.runtime_driver_type.as_deref(),
            Some("previous-installed-protocol")
        );
        let absent = rows
            .iter()
            .find(|row| row.id == 1)
            .ok_or("missing absent-runtime row")?;
        assert!(absent.connection_state.is_none() && absent.runtime_driver_type.is_none());
        assert_eq!(absent.driver_config, Value::Null);
        let wire: Value = serde_json::from_slice(&render(reply, "/api/channel/list")?)?;
        assert_eq!(
            wire["data"]
                .as_array()
                .ok_or("list wire is not an array")?
                .len(),
            27
        );
    }
    assert_eq!(runtime.visits.load(Ordering::Acquire), 5);
    owner.stop().await?;
    fixture.close().await
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn detail_absence_and_list_cross_batch_validation_keep_distinct_errors() -> TestResult {
    let fixture = Fixture::new().await?;
    for id in 1..=501 {
        fixture
            .seed_channel(id, &format!("batch-{id:03}"), "{}", "{}", None, 0)
            .await?;
    }
    let owner = web_owner()?;
    let runtime = RuntimeState::new(501, "must-not-enrich-before-validation");
    let input = receiving(&owner)?;
    assert!(
        ChannelSnapshot::detail(fixture.db.clone(), 9999, input.storage_credit())
            .await?
            .is_none()
    );
    drop(input);
    let absent = error(detail(&fixture.db, 9999, &owner, &runtime).await)?;
    assert!(matches!(absent, WebError::NotFound(_)));
    assert_eq!(absent.status_code(), StatusCode::NOT_FOUND);
    sqlx::query("DELETE FROM channel_configuration WHERE channel_id=1")
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;
    let missing = error(detail(&fixture.db, 1, &owner, &runtime).await)?;
    assert!(
        matches!(missing, WebError::StorageError(StorageError::EntityNotFound(ref message))
        if message == "configuration state for channel 1")
    );
    assert_eq!(missing.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    sqlx::query("UPDATE channel SET connection_policy=? WHERE id=501")
        .bind(r#"{"connectTimeoutMs":0}"#)
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;
    let policy = error(list(&fixture.db, SortParams::default(), &owner, &runtime).await)?;
    assert!(
        matches!(policy, WebError::StorageError(StorageError::DBError(DbErr::Type(ref message)))
        if message.contains("Connection timeouts must be positive"))
    );
    sqlx::query("UPDATE channel SET connection_policy='{}' WHERE id=501")
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;
    let missing = error(list(&fixture.db, SortParams::default(), &owner, &runtime).await)?;
    assert!(matches!(
        missing,
        WebError::StorageError(StorageError::EntityNotFound(_))
    ));
    ChannelConfigurationRepository::insert_initial(&fixture.db, 1).await?;
    sqlx::query("UPDATE channel_configuration SET state='failed',last_error=? WHERE channel_id=1")
        .bind("\t")
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;
    sqlx::query("UPDATE channel_configuration SET updated_at='2451544.5' WHERE channel_id=501")
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;
    let ids: Vec<i32> = (1..=501).collect();
    let expected = ChannelConfigurationRepository::list(&fixture.db, &ids)
        .await
        .expect_err(
            "original batch reader must reject the final date before early domain validation",
        );
    let actual = error(list(&fixture.db, SortParams::default(), &owner, &runtime).await)?;
    assert_eq!(configuration_error_message(&actual)?, expected.to_string());
    sqlx::query(
        "UPDATE channel_configuration SET updated_at='2001-01-01 00:00:00' WHERE channel_id=501",
    )
    .execute(fixture.db.get_sqlite_connection_pool())
    .await?;
    let expected = ChannelConfigurationRepository::list(&fixture.db, &ids)
        .await
        .expect_err("the early whitespace diagnostic must remain invalid");
    let actual = error(list(&fixture.db, SortParams::default(), &owner, &runtime).await)?;
    assert_eq!(configuration_error_message(&actual)?, expected.to_string());
    assert_eq!(runtime.visits.load(Ordering::Acquire), 0);
    sqlx::query(
        "UPDATE channel_configuration SET last_error='retained failure' WHERE channel_id=1",
    )
    .execute(fixture.db.get_sqlite_connection_pool())
    .await?;
    let reply = list(&fixture.db, SortParams::default(), &owner, &runtime).await?;
    assert_eq!(data(&reply)?.len(), 501);
    drop(reply);
    owner.stop().await?;
    fixture.close().await
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn large_list_and_detail_refuse_then_recover_and_keep_final_wire_alias_credit() -> TestResult
{
    // Each shape completes actual close/join before checking its final body alias.
    for as_list in [true, false] {
        let owner = web_owner()?;
        let original = owner.allocation_budget().clone();
        let baseline = original.used_bytes();
        let fixture = Fixture::new().await?;
        let payload = "v".repeat(64 * 1024);
        let driver_json = serde_json::to_string(&serde_json::json!({"payload": &payload}))?;
        let diagnostic = format!("{}!", "界".repeat(1365));
        assert_eq!(diagnostic.len(), 4096);
        fixture
            .seed_channel(1, "large receiving", "{}", &driver_json, None, 0)
            .await?;
        sqlx::query(
            "UPDATE channel_configuration SET state='failed',last_error=? WHERE channel_id=1",
        )
        .bind(&diagnostic)
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;
        let runtime = RuntimeState::new(1, "actual-installed");
        let row_baseline = fixture.rows.used_bytes();
        let input = receiving(&owner)?;
        let same_origin = input.context();
        let snapshot = if as_list {
            ChannelSnapshot::list(
                fixture.db.clone(),
                SortParams::default(),
                input.storage_credit(),
            )
            .await?
        } else {
            ChannelSnapshot::detail(fixture.db.clone(), 1, input.storage_credit())
                .await?
                .ok_or("missing fixture")?
        };
        assert!(fixture.rows.used_bytes() >= row_baseline + driver_json.len());
        let pressure = occupy_except(&original, 0)?;
        let refused = if as_list {
            error(receiver::receive_list(snapshot, input, &runtime, false).await)?
        } else {
            error(receiver::receive_detail(snapshot, input, &runtime, false).await)?
        };
        assert!(matches!(refused, WebError::TooManyRequests));
        assert_eq!(refused.status_code(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(fixture.rows.used_bytes(), row_baseline);
        assert_eq!(runtime.visits.load(Ordering::Acquire), 0);
        drop(pressure);

        // Reuse the same arrival and shared storage receipt after real pressure retires.
        let input = same_origin.context();
        let bytes = if as_list {
            let snapshot = ChannelSnapshot::list(
                fixture.db.clone(),
                SortParams::default(),
                input.storage_credit(),
            )
            .await?;
            let reply = receiver::receive_list(snapshot, input, &runtime, false).await?;
            let row = &data(&reply)?[0];
            assert_eq!(
                row.driver_config["payload"].as_str(),
                Some(payload.as_str())
            );
            assert_eq!(
                row.configuration
                    .as_ref()
                    .ok_or("missing configuration")?
                    .last_error
                    .as_deref(),
                Some(diagnostic.as_str())
            );
            render(reply, "/api/channel/list")?
        } else {
            let snapshot = ChannelSnapshot::detail(fixture.db.clone(), 1, input.storage_credit())
                .await?
                .ok_or("missing fixture")?;
            let reply = receiver::receive_detail(snapshot, input, &runtime, false).await?;
            let row = data(&reply)?;
            assert_eq!(
                row.driver_config["payload"].as_str(),
                Some(payload.as_str())
            );
            assert_eq!(
                row.configuration
                    .as_ref()
                    .ok_or("missing configuration")?
                    .last_error
                    .as_deref(),
                Some(diagnostic.as_str())
            );
            render(reply, "/api/channel/detail/1")?
        };
        drop(same_origin);
        assert_eq!(runtime.visits.load(Ordering::Acquire), 1);
        let wire: Value = serde_json::from_slice(&bytes)?;
        let row = if as_list {
            &wire["data"][0]
        } else {
            &wire["data"]
        };
        assert_eq!(
            row["driverConfig"]["payload"].as_str(),
            Some(payload.as_str())
        );
        assert_eq!(
            row["configuration"]["lastError"].as_str(),
            Some(diagnostic.as_str())
        );
        assert_eq!(fixture.rows.used_bytes(), row_baseline);
        fixture.close().await?;
        let retained = original.used_bytes();
        assert!(retained > baseline);
        let alias = bytes.clone();
        let slice = bytes.slice(7..23);
        let expected = bytes[7..23].to_vec();
        drop(bytes);
        assert_eq!(original.used_bytes(), retained);
        drop(alias);
        assert_eq!(original.used_bytes(), retained);
        assert_eq!(&slice[..], expected.as_slice());
        drop(slice);
        assert_eq!(original.used_bytes(), baseline);
        owner.stop().await?;
    }
    Ok(())
}

/// Reuse the existing publication fixture's exact capacity charge and immutable INSERT.
/// Deterministic Julian TEXT passes boot constraints but fails the SQLx chrono decoder.
async fn bad_publication(db: &DatabaseConnection, channel_id: i32) -> TestResult {
    let source_digest = AssetDigest::from([2; 32]);
    EngineeringAssetRepository::insert(
        db,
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
    let request_json = "{}";
    let contract_json = "null";
    let published_by = "user:1";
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
    let capacity = transaction.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "UPDATE engineering_publication_capacity SET used_count=used_count+1,used_bytes=used_bytes+? WHERE singleton=1 AND used_count<? AND used_bytes<=?-?",
        vec![charged.into(), maximum_count.into(), maximum_bytes.into(), charged.into()],
    )).await?;
    assert_eq!(
        capacity.rows_affected(),
        1,
        "real publication capacity was not admitted"
    );
    let inserted = transaction.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "INSERT INTO engineering_publication(channel_id,desired_revision,base_revision,source_digest,preview_digest,published_by,request_json,contract_json,charged_bytes,created_at) VALUES(?,?,?,?,?,?,?,?,?,?)",
        vec![channel_id.into(), 1_i64.into(), Option::<i64>::None.into(), source_digest.to_string().into(),
             AssetDigest::from([4; 32]).to_string().into(), published_by.into(), request_json.into(),
             contract_json.into(), charged.into(), "2451544.5".into()],
    )).await?;
    assert_eq!(inserted.rows_affected(), 1);
    transaction.commit().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn metadata_keeps_full_preflight_and_activation_configuration_keeps_the_owner() -> TestResult
{
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let fixture = Fixture::new().await?;
    for id in 1..=3 {
        fixture
            .seed_channel(id, &format!("metadata-{id}"), "{}", "{}", None, 0)
            .await?;
    }
    bad_publication(&fixture.db, 2).await?;
    let runtime = RuntimeState::new(2, "must-not-be-visited");
    sqlx::query("DELETE FROM channel_configuration WHERE channel_id=1")
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;
    let missing = error(metadata(&fixture.db, 1, &owner).await)?;
    assert!(matches!(
        missing,
        WebError::StorageError(StorageError::EntityNotFound(_))
    ));
    assert_eq!(missing.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    let malformed = " \n{\"bad\":\"\\uD800\"}";
    sqlx::query("UPDATE channel SET driver_config=? WHERE id=2")
        .bind(malformed)
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;
    let expected_json = serde_json::from_str::<Value>(malformed)
        .expect_err("the malformed persisted fixture must remain native JSON failure");
    let malformed_error = error(metadata(&fixture.db, 2, &owner).await)?;
    let actual_json = persisted_json_error(&malformed_error)?;
    assert_eq!(actual_json.classify(), expected_json.classify());
    assert_eq!(
        (actual_json.line(), actual_json.column()),
        (expected_json.line(), expected_json.column())
    );
    assert_eq!(actual_json.to_string(), expected_json.to_string());
    assert_eq!(
        malformed_error.status_code(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    sqlx::query("UPDATE channel SET driver_config='{}' WHERE id=2")
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;
    sqlx::query("UPDATE channel SET connection_policy=? WHERE id=2")
        .bind(r#"{"connectTimeoutMs":0}"#)
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;
    for failure in [
        error(metadata(&fixture.db, 2, &owner).await)?,
        error(detail(&fixture.db, 2, &owner, &runtime).await)?,
    ] {
        assert!(
            matches!(failure, WebError::StorageError(StorageError::DBError(DbErr::Type(ref message)))
            if message.contains("Connection timeouts must be positive"))
        );
    }
    sqlx::query("UPDATE channel SET connection_policy='{}' WHERE id=2")
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;
    let expected = EngineeringPublicationRepository::list_current(&fixture.db, &[1, 2, 3])
        .await
        .expect_err("the existing publication reader rejects deterministic Julian TEXT")
        .to_string();
    for failure in [
        error(metadata(&fixture.db, 2, &owner).await)?,
        error(detail(&fixture.db, 2, &owner, &runtime).await)?,
        error(list(&fixture.db, SortParams::default(), &owner, &runtime).await)?,
    ] {
        assert_eq!(configuration_error_message(&failure)?, expected);
        assert_eq!(failure.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    }
    assert_eq!(
        runtime.visits.load(Ordering::Acquire),
        0,
        "runtime enrichment must follow every persisted validation stage"
    );

    let diagnostic = format!("{}!", "界".repeat(1365));
    sqlx::query("UPDATE channel_configuration SET state='failed',last_error=? WHERE channel_id=3")
        .bind(&diagnostic)
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;
    let validated = metadata(&fixture.db, 3, &owner).await?;
    assert!(validated.connection_state.is_none() && validated.runtime_driver_type.is_none());
    assert!(!validated.can_activate);
    let receipt = validated.storage_credit().clone();
    let charged = receipt.bytes();
    assert!(charged >= diagnostic.len());
    // This is the activation handler's exact projection, with no runtime call.
    let configuration = validated.map(|channel| {
        channel.configuration.map(WebResponse::ok).ok_or_else(|| {
            WebError::InternalError("configuration activation evidence is missing".into())
        })
    });
    assert!(Shared::ptr_eq(configuration.storage_credit(), &receipt));
    assert_eq!(configuration.storage_credit().bytes(), charged);
    assert_eq!(
        data(&configuration)?.last_error.as_deref(),
        Some(diagnostic.as_str())
    );
    drop(receipt);
    let bytes = render(configuration, "/api/channel/3/activate")?;
    assert_eq!(runtime.visits.load(Ordering::Acquire), 0);
    fixture.close().await?;
    let retained = original.used_bytes();
    assert!(retained > baseline);
    let alias = bytes.clone();
    drop(bytes);
    assert_eq!(original.used_bytes(), retained);
    let wire: Value = serde_json::from_slice(&alias)?;
    assert_eq!(
        wire["data"]["lastError"].as_str(),
        Some(diagnostic.as_str())
    );
    drop(alias);
    assert_eq!(original.used_bytes(), baseline);
    owner.stop().await?;
    Ok(())
}
