//! Include as a child test module of `api::boot::channel`, beside `fixture.rs`
//! and `publication_tests.rs`. Exercises actual repository queries, receiving
//! ownership and the normal RequestInput JSON responder. The supplied capability
//! boolean is a projection input, not proof of real route authorization;
//! `activation_allowed` and production Gateway authorization remain separate.

#[path = "fixture.rs"]
mod fixture;
#[path = "publication_tests.rs"]
mod publication_tests;
#[path = "read_tests.rs"]
mod read_tests;

use super::receiver;
use crate::ingress::{input_error, owner::Owner};
use actix_web::{
    body::MessageBody, http::StatusCode, test, HttpResponse, Responder, ResponseError,
};
use bytes::Bytes;
use fixture::{params, receiving, web_owner, Fixture, OwnedSystem, TestResult};
use ng_gateway_error::{storage::StorageError, web::WebError, WebResult};
use ng_gateway_models::{
    domain::{
        channel::{ChannelInfo, ChannelPageParams},
        common::{PageResult, SortOrder},
    },
    web::{input::RequestInput, WebResponse},
    SouthwardManager,
};
use ng_gateway_repository::{
    channel::read::ChannelSnapshot, channel_configuration::ChannelConfigurationRepository,
};
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{Buffer, Shared},
};
use ng_gateway_sdk::supervision::state::{ConnectionState, Phase};
use sea_orm::{sqlx, DatabaseConnection, DbErr, RuntimeErr};
use serde_json::Value;
use std::{
    io,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

type PageReply = RequestInput<WebResult<WebResponse<PageResult<ChannelInfo>>>>;

/// A bounded installed-runtime snapshot supplied through the existing trait.
/// It deliberately differs from desired DB metadata and has no Gateway/auth facade.
struct RuntimeState {
    channel_id: i32,
    state: Arc<ConnectionState>,
    driver_type: &'static str,
    visits: AtomicUsize,
}

impl RuntimeState {
    fn new(channel_id: i32, driver_type: &'static str) -> Self {
        Self {
            channel_id,
            state: Arc::new(ConnectionState::new(Phase::Connected, 3, 123, 111)),
            driver_type,
            visits: AtomicUsize::new(0),
        }
    }
}

impl SouthwardManager for RuntimeState {
    fn get_channel_connection_state(&self, channel_id: i32) -> Option<Arc<ConnectionState>> {
        (channel_id == self.channel_id).then(|| Arc::clone(&self.state))
    }

    fn visit_channel_runtime_driver_type(
        &self,
        channel_id: i32,
        visitor: &mut dyn FnMut(&str) -> io::Result<()>,
    ) -> io::Result<bool> {
        if channel_id != self.channel_id {
            return Ok(false);
        }
        self.visits.fetch_add(1, Ordering::AcqRel);
        visitor(self.driver_type)?;
        Ok(true)
    }
}

async fn load_page(
    db: &DatabaseConnection,
    query: ChannelPageParams,
    owner: &Shared<Owner>,
    runtime: &dyn SouthwardManager,
    can_activate: bool,
) -> WebResult<PageReply> {
    let input = receiving(owner).map_err(input_error)?;
    let snapshot = ChannelSnapshot::page(db.clone(), query, input.storage_credit())
        .await
        .map_err(receiver::failure)?;
    receiver::receive_page(snapshot, input, runtime, can_activate).await
}

fn page_data(reply: &PageReply) -> TestResult<&PageResult<ChannelInfo>> {
    match &**reply {
        Ok(response) => response
            .data
            .as_ref()
            .ok_or_else(|| io::Error::other("page response omitted its data").into()),
        Err(error) => {
            Err(io::Error::other(format!("page helper returned an inner error: {error}")).into())
        }
    }
}

fn into_bytes(response: HttpResponse) -> TestResult<Bytes> {
    response
        .into_body()
        .try_into_bytes()
        .map_err(|_| io::Error::other("page responder did not return its owned Bytes body").into())
}

fn render(reply: PageReply) -> TestResult<Bytes> {
    let request = test::TestRequest::get()
        .uri("/api/channel/page")
        .to_http_request();
    let response = reply.respond_to(&request);
    assert_eq!(response.status(), StatusCode::OK);
    into_bytes(response)
}

fn unexpected_success(result: WebResult<PageReply>, label: &'static str) -> TestResult<WebError> {
    match result {
        Err(error) => Ok(error),
        Ok(_) => Err(io::Error::other(label).into()),
    }
}

fn persisted_json_error(error: &WebError) -> TestResult<&serde_json::Error> {
    if let WebError::StorageError(StorageError::DBError(DbErr::Query(RuntimeErr::SqlxError(
        driver,
    )))) = error
    {
        if let sqlx::Error::ColumnDecode { source, .. } = driver.as_ref() {
            return source.downcast_ref::<serde_json::Error>().ok_or_else(|| {
                io::Error::other("persisted JSON error lost its original serde_json source").into()
            });
        }
    }
    Err(io::Error::other(format!("persisted JSON error changed category: {error}")).into())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn page_filters_sort_ties_empty_pages_and_installed_runtime_projection_are_preserved(
) -> TestResult {
    let fixture = Fixture::new().await?;
    // Current enum values are Enabled=0 and Disabled=1.
    fixture.seed_channel(1, "same", "{}", "{}", None, 0).await?;
    fixture
        .seed_channel(2, "same", "{}", "{}", Some(500), 0)
        .await?;
    fixture
        .seed_channel(3, "alpha", "{}", "{}", None, 0)
        .await?;
    fixture
        .seed_channel(4, "same-disabled", "{}", "{}", None, 1)
        .await?;
    let owner = web_owner()?;
    let runtime = RuntimeState::new(2, "installed-previous-protocol");

    let first = load_page(
        &fixture.db,
        params(
            1,
            1,
            Some("same"),
            Some(0),
            Some("name"),
            Some(SortOrder::Desc),
        ),
        &owner,
        &runtime,
        false,
    )
    .await?;
    let page = page_data(&first)?;
    assert_eq!(
        (page.total, page.pages, page.page, page.page_size),
        (2, 2, 1, 1)
    );
    assert_eq!(page.records.len(), 1);
    assert_eq!(page.records[0].id, 1);
    assert!(!page.records[0].can_activate);
    assert!(page.records[0].connection_state.is_none());
    assert!(page.records[0].runtime_driver_type.is_none());
    drop(first);

    let second = load_page(
        &fixture.db,
        params(
            2,
            1,
            Some("same"),
            Some(0),
            Some("name"),
            Some(SortOrder::Desc),
        ),
        &owner,
        &runtime,
        true,
    )
    .await?;
    let page = page_data(&second)?;
    assert_eq!(page.records[0].id, 2);
    assert!(page.records[0].can_activate);
    assert_eq!(page.records[0].period, Some(500));
    assert_eq!(page.records[0].driver_type, "fixture:1.0.0");
    assert_eq!(
        page.records[0].runtime_driver_type.as_deref(),
        Some("installed-previous-protocol")
    );
    let state = page.records[0]
        .connection_state
        .as_ref()
        .ok_or("installed runtime state missing")?;
    assert_eq!(state.phase, Phase::Connected);
    assert_eq!(state.attempt, 3);
    assert_eq!(runtime.visits.load(Ordering::Acquire), 1);
    let wire: Value = serde_json::from_slice(&render(second)?)?;
    assert_eq!(
        wire["data"]["records"][0]["runtimeDriverType"],
        "installed-previous-protocol"
    );

    let unknown_sort = load_page(
        &fixture.db,
        params(1, 8, None, None, Some("unknown"), Some(SortOrder::Desc)),
        &owner,
        &runtime,
        false,
    )
    .await?;
    assert_eq!(
        page_data(&unknown_sort)?
            .records
            .iter()
            .map(|row| row.id)
            .collect::<Vec<_>>(),
        vec![1, 2, 3, 4]
    );
    drop(unknown_sort);
    let empty = load_page(
        &fixture.db,
        params(
            3,
            1,
            Some("same"),
            Some(0),
            Some("name"),
            Some(SortOrder::Desc),
        ),
        &owner,
        &runtime,
        false,
    )
    .await?;
    let page = page_data(&empty)?;
    assert_eq!((page.total, page.pages), (2, 2));
    assert!(page.records.is_empty());
    drop(empty);
    owner.stop().await?;
    fixture.close().await
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn persisted_json_keeps_duplicate_numeric_null_and_native_error_details() -> TestResult {
    let fixture = Fixture::new().await?;
    let policy = r#"{"connectTimeoutMs":1,"connectTimeoutMs":2}"#;
    let driver = r#"{"big":9007199254740993,"key":1,"key":2,"fraction":-0.125,"nil":null}"#;
    fixture
        .seed_channel(1, "json", policy, driver, None, 0)
        .await?;
    fixture
        .seed_channel(2, "json-null", "{}", "null", None, 0)
        .await?;
    let owner = web_owner()?;
    let runtime = RuntimeState::new(-1, "not-installed");
    let reply = load_page(
        &fixture.db,
        params(1, 4, None, None, None, None),
        &owner,
        &runtime,
        false,
    )
    .await?;
    let page = page_data(&reply)?;
    assert_eq!(page.records[0].connection_policy.connect_timeout_ms, 2);
    assert_eq!(
        page.records[0].driver_config,
        serde_json::from_str::<Value>(driver)?
    );
    assert_eq!(
        page.records[0].driver_config["big"].as_u64(),
        Some(9_007_199_254_740_993)
    );
    assert_eq!(page.records[0].driver_config["key"], 2);
    assert!(page.records[0].period.is_none());
    assert!(page.records[1].driver_config.is_null());
    assert!(page.records[1]
        .configuration
        .as_ref()
        .ok_or("configuration missing")?
        .applied_revision
        .is_none());
    drop(reply);

    for malformed in ["  \n {\"broken\":", " \n  {\"broken\":\"\\uD800\"}"] {
        let expected = serde_json::from_slice::<Value>(malformed.as_bytes())
            .expect_err("fixture must be malformed native JSON");
        sqlx::query("UPDATE channel SET driver_config=? WHERE id=1")
            .bind(malformed)
            .execute(fixture.db.get_sqlite_connection_pool())
            .await?;
        let error = unexpected_success(
            load_page(
                &fixture.db,
                params(1, 4, None, None, None, None),
                &owner,
                &runtime,
                false,
            )
            .await,
            "malformed persisted JSON became a successful page",
        )?;
        assert_eq!(error.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!matches!(error, WebError::BadRequest(_)));
        let actual = persisted_json_error(&error)?;
        assert_eq!(actual.classify(), expected.classify());
        assert_eq!(actual.line(), expected.line());
        assert_eq!(actual.column(), expected.column());
        assert_eq!(actual.to_string(), expected.to_string());
    }
    sqlx::query("UPDATE channel SET driver_config='{}',connection_policy='null' WHERE id=1")
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;
    let error = unexpected_success(
        load_page(
            &fixture.db,
            params(1, 4, None, None, None, None),
            &owner,
            &runtime,
            false,
        )
        .await,
        "JSON null became a valid ConnectionPolicy",
    )?;
    assert!(matches!(
        error,
        WebError::StorageError(StorageError::DBError(DbErr::Json(_)))
    ));
    owner.stop().await?;
    fixture.close().await
}

fn configuration_error_message(error: &WebError) -> TestResult<&str> {
    match error {
        WebError::StorageError(StorageError::DBError(DbErr::Custom(message))) => Ok(message),
        other => Err(io::Error::other(format!(
            "configuration error changed its original outer category: {other}"
        ))
        .into()),
    }
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn channel_then_cross_batch_configuration_errors_keep_the_original_priority() -> TestResult {
    let fixture = Fixture::new().await?;
    for id in 1..=501 {
        fixture
            .seed_channel(id, &format!("batch-{id:03}"), "{}", "{}", None, 0)
            .await?;
    }
    let owner = web_owner()?;
    let runtime = RuntimeState::new(-1, "not-installed");
    sqlx::query("DELETE FROM channel_configuration WHERE channel_id=1")
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;
    sqlx::query("UPDATE channel SET connection_policy=? WHERE id=501")
        .bind(r#"{"connectTimeoutMs":0}"#)
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;

    // Every selected ChannelInfo is decoded before the configuration lookup.
    let error = unexpected_success(
        load_page(
            &fixture.db,
            params(1, 501, None, None, None, None),
            &owner,
            &runtime,
            false,
        )
        .await,
        "invalid final channel policy was accepted",
    )?;
    assert!(
        matches!(error, WebError::StorageError(StorageError::DBError(DbErr::Type(ref message)))
        if message.contains("Connection timeouts must be positive"))
    );
    sqlx::query("UPDATE channel SET connection_policy='{}' WHERE id=501")
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;
    let error = unexpected_success(
        load_page(
            &fixture.db,
            params(1, 501, None, None, None, None),
            &owner,
            &runtime,
            false,
        )
        .await,
        "missing configuration was replaced by a default",
    )?;
    assert!(
        matches!(error, WebError::StorageError(StorageError::EntityNotFound(ref message))
        if message == "configuration state for channel 1")
    );
    ChannelConfigurationRepository::insert_initial(&fixture.db, 1).await?;

    // SQLite trim() removes spaces by default, whereas the existing Model's
    // trim() also treats a tab as empty. This is schema-admitted but domain-invalid.
    sqlx::query("UPDATE channel_configuration SET state='failed',last_error=? WHERE channel_id=1")
        .bind("\t")
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;
    // Deterministic Julian-day text satisfies the boot CHECK, while the SQLx
    // TEXT datetime decoder accepts calendar formats rather than Julian numbers.
    sqlx::query("UPDATE channel_configuration SET updated_at='2451544.5' WHERE channel_id=501")
        .execute(fixture.db.get_sqlite_connection_pool())
        .await?;
    let ids: Vec<i32> = (1..=501).collect();
    let expected = ChannelConfigurationRepository::list(&fixture.db, &ids)
        .await
        .expect_err("the old full-batch path must encounter the final timestamp decode error");
    let error = unexpected_success(
        load_page(
            &fixture.db,
            params(1, 501, None, None, None, None),
            &owner,
            &runtime,
            false,
        )
        .await,
        "invalid persisted timestamp was accepted",
    )?;
    assert_eq!(configuration_error_message(&error)?, expected.to_string());
    assert!(configuration_error_message(&error)?.contains("updated_at"));

    // Once the later field error is repaired, the earlier domain validation
    // error becomes visible, using the existing repository as an independent oracle.
    sqlx::query(
        "UPDATE channel_configuration SET updated_at='2001-01-01 00:00:00' WHERE channel_id=501",
    )
    .execute(fixture.db.get_sqlite_connection_pool())
    .await?;
    let expected = ChannelConfigurationRepository::list(&fixture.db, &ids)
        .await
        .expect_err("the whitespace-only Failed diagnostic remains invalid");
    let error = unexpected_success(
        load_page(
            &fixture.db,
            params(1, 501, None, None, None, None),
            &owner,
            &runtime,
            false,
        )
        .await,
        "invalid Failed diagnostic was accepted",
    )?;
    assert_eq!(configuration_error_message(&error)?, expected.to_string());
    sqlx::query(
        "UPDATE channel_configuration SET last_error='retained failure' WHERE channel_id=1",
    )
    .execute(fixture.db.get_sqlite_connection_pool())
    .await?;
    let recovered = load_page(
        &fixture.db,
        params(1, 501, None, None, None, None),
        &owner,
        &runtime,
        false,
    )
    .await?;
    let page = page_data(&recovered)?;
    assert_eq!(page.records.len(), 501);
    assert_eq!(
        page.records[0]
            .configuration
            .as_ref()
            .ok_or("configuration missing after repair")?
            .last_error
            .as_deref(),
        Some("retained failure")
    );
    drop(recovered);
    owner.stop().await?;
    fixture.close().await
}

fn occupy_except(original: &ByteBudget, remaining: usize) -> io::Result<Buffer<u8>> {
    let bytes = original
        .limit()
        .checked_sub(original.used_bytes())
        .and_then(|available| available.checked_sub(remaining))
        .ok_or(io::ErrorKind::InvalidInput)?;
    Buffer::try_new(original, bytes, |_| 0)
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn receiving_refusal_recovers_in_the_same_origin_and_final_body_alias_keeps_credit(
) -> TestResult {
    // Capture the owner-only baseline before the fixture adds its native scope.
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let owner_baseline = original.used_bytes();
    let fixture = Fixture::new().await?;
    let payload = "v".repeat(32 * 1024);
    let driver_json = serde_json::to_string(&serde_json::json!({"payload": &payload}))?;
    fixture
        .seed_channel(1, "bounded-json", "{}", &driver_json, None, 0)
        .await?;
    let runtime = RuntimeState::new(1, "actual-installed");
    let row_baseline = fixture.rows.used_bytes();
    let input = receiving(&owner)?;
    let same_origin = input.context();
    let snapshot = ChannelSnapshot::page(
        fixture.db.clone(),
        params(1, 1, None, None, None, None),
        input.storage_credit(),
    )
    .await?;
    assert!(fixture.rows.used_bytes() >= row_baseline + driver_json.len());
    let pressure = occupy_except(&original, 0)?;
    let error = unexpected_success(
        receiver::receive_page(snapshot, input, &runtime, false).await,
        "the receiving decoder allocated through exhausted original quota",
    )?;
    assert!(matches!(error, WebError::TooManyRequests));
    assert_eq!(error.status_code(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(fixture.rows.used_bytes(), row_baseline);
    drop(pressure);

    // Reuse the same origin/receipt rather than minting an equal-sized budget.
    let input = same_origin.context();
    let snapshot = ChannelSnapshot::page(
        fixture.db.clone(),
        params(1, 1, None, None, None, None),
        input.storage_credit(),
    )
    .await?;
    let reply = receiver::receive_page(snapshot, input, &runtime, false).await?;
    assert_eq!(
        page_data(&reply)?.records[0].runtime_driver_type.as_deref(),
        Some("actual-installed")
    );
    drop(same_origin);
    let bytes = render(reply)?;
    let observed: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        observed["data"]["records"][0]["driverConfig"]["payload"].as_str(),
        Some(payload.as_str())
    );
    assert_eq!(fixture.rows.used_bytes(), row_baseline);
    // The final wire owner remains independent of SQLite's actual close/join.
    fixture.close().await?;
    let retained = original.used_bytes();
    assert!(retained > owner_baseline);
    let alias = bytes.clone();
    let slice = bytes.slice(7..23);
    let expected_slice = bytes[7..23].to_vec();
    drop(bytes);
    assert_eq!(original.used_bytes(), retained);
    drop(alias);
    assert_eq!(original.used_bytes(), retained);
    assert_eq!(&slice[..], expected_slice.as_slice());
    drop(slice);
    assert_eq!(original.used_bytes(), owner_baseline);
    owner.stop().await?;
    Ok(())
}
