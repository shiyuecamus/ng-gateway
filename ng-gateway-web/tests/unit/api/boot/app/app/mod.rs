//! Complete AppInfo receiving against its original hand-written SQLite oracle.
//! No provider, capability inventory, certificate Session, or raw runtime model is started.
#[path = "../baseline.rs"]
mod baseline;
#[path = "../owned_system.rs"]
mod fixture;
#[path = "../policy.rs"]
mod policy_tests;

use super::{
    super::{
        opcua_server::{render_received_export, CertificateLoad, ExportMetadata},
        plugin::receiver as plugin_receiver,
    },
    receiver, AppReads,
};
use crate::{
    ingress::{input_error, owner::Owner},
    response::{error::WebError, handler::RetainResponse, WebResponse, WebResult},
};
use actix_web::{body::MessageBody, http::StatusCode, test, Responder, ResponseError};
use bytes::Bytes;
use fixture::{arrival, receiving, web_owner, Fixture, OwnedSystem, Seed, TestResult};
use ng_gateway_contracts::management::{
    app::{AppPageRequest, AppPageView},
    connection::DecimalU64,
};
use ng_gateway_domain::{
    domain::app::{AppInfo, AppPageQuery},
    enums::common::EntityType,
    error::storage::StorageError,
    lifecycle::ApplicationReadiness,
    ports::{
        app_read::{AppRead, AppReadError, AppReader},
        plugin_read::PluginRead,
    },
    web::input::RequestInput,
    NorthwardManager,
};
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::{Buffer, Shared},
};
use ng_gateway_sdk::{
    northward::opcua_server::OpcuaServerRuntimeSnapshot,
    supervision::state::{ConnectionState, FailureKind, FailurePhase, FailureReport, Phase},
};
use ng_gateway_test_support::sqlite::{database_cause, sqlite_row_limit};
use sea_orm::{sqlx, DbErr};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    io,
    mem::discriminant,
    ops::ControlFlow,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::sync::oneshot;
type Reply<T> = RequestInput<WebResult<WebResponse<T>>>;

/// Only the synchronous runtime metadata getter is substituted. DB and output are real.
#[derive(Default)]
struct States {
    values: Vec<(i32, Arc<ConnectionState>)>,
    calls: Mutex<Vec<i32>>,
}
impl States {
    fn take_calls(&self) -> Vec<i32> {
        std::mem::take(&mut *self.calls.lock().expect("state fixture call lock"))
    }
}
impl NorthwardManager for States {
    fn get_app_connection_state(&self, id: i32) -> Option<Arc<ConnectionState>> {
        self.calls.lock().expect("state fixture call lock").push(id);
        self.values
            .iter()
            .find(|(key, _)| *key == id)
            .map(|(_, state)| Arc::clone(state))
    }

    fn extension_store_quota(
        &self,
    ) -> ng_gateway_domain::error::NGResult<
        ng_gateway_domain::domain::resource_quota::ExtensionStoreQuotaSnapshot,
    > {
        Err(ng_gateway_domain::error::NGError::ServiceUnavailable)
    }

    fn publish_extension_store_quota(
        &self,
        _expected_owner: uuid::Uuid,
        _expected_revision: u64,
        _policy: ng_gateway_domain::settings::ExtensionStoreSettings,
    ) -> ng_gateway_domain::error::NGResult<u64> {
        Err(ng_gateway_domain::error::NGError::ServiceUnavailable)
    }

    fn quota_alarm_health(
        &self,
        _resource: ng_gateway_domain::domain::resource_alarm::QuotaAlarmResource,
    ) -> ng_gateway_domain::domain::resource_alarm::QuotaAlarmHealth {
        ng_gateway_domain::domain::resource_alarm::QuotaAlarmHealth::default()
    }

    fn app_quota_alarm_clock(
        &self,
    ) -> Option<ng_gateway_domain::domain::resource_alarm::AppAlarmClock> {
        None
    }
}
fn params(page: u32, size: u32, filters: &[(&str, Value)]) -> TestResult<AppPageQuery> {
    let mut value = json!({"page":page.to_string(),"page_size":size.to_string()});
    let object = value
        .as_object_mut()
        .ok_or("query fixture is not an object")?;
    for (key, value) in filters {
        object.insert((*key).to_owned(), value.clone());
    }
    let request: AppPageRequest = serde_json::from_value(value)?;
    Ok(AppPageQuery {
        window: request.window()?,
        name: request.name,
        plugin_id: request.plugin_id,
        status: request.status,
        start_time: request.start_time,
        end_time: request.end_time,
    })
}
async fn page(
    fixture: &Fixture,
    params: AppPageQuery,
    owner: &Shared<Owner>,
    states: &States,
) -> WebResult<Reply<AppPageView>> {
    let input = receiving(owner).map_err(input_error)?;
    let received = fixture
        .read_rows(AppRead::Page(params), &input, |rows| {
            receiver::Received::from_snapshot(rows, input.context(), true)
        })
        .await
        .map_err(receiver::failure)?
        .ok_or_else(|| WebError::InternalError("app page snapshot missing".into()))?;
    Ok(receiver::receive_page(received, states))
}
async fn list(
    fixture: &Fixture,
    owner: &Shared<Owner>,
    states: &States,
) -> WebResult<Reply<Vec<AppInfo>>> {
    let input = receiving(owner).map_err(input_error)?;
    let received = fixture
        .read_rows(AppRead::List, &input, |rows| {
            receiver::Received::from_snapshot(rows, input.context(), false)
        })
        .await
        .map_err(receiver::failure)?
        .ok_or_else(|| WebError::InternalError("app list snapshot missing".into()))?;
    Ok(receiver::receive_list(received, states))
}
async fn detail(
    fixture: &Fixture,
    id: i32,
    owner: &Shared<Owner>,
    states: &States,
) -> WebResult<Reply<AppInfo>> {
    let input = receiving(owner).map_err(input_error)?;
    let received = fixture
        .read_rows(AppRead::Detail(id), &input, |rows| {
            receiver::Received::from_snapshot(rows, input.context(), false)
        })
        .await
        .map_err(receiver::failure)?
        .ok_or_else(|| WebError::NotFound(EntityType::App.to_string()))?;
    Ok(receiver::receive_detail(received, states))
}
async fn metadata(
    fixture: &Fixture,
    id: i32,
    owner: &Shared<Owner>,
) -> TestResult<RequestInput<WebResult<AppInfo>>> {
    let input = receiving(owner)?;
    let received = fixture
        .read_rows(AppRead::Detail(id), &input, |rows| {
            receiver::Received::from_snapshot(rows, input.context(), false)
        })
        .await?
        .ok_or("metadata fixture missing")?;
    Ok(receiver::receive_metadata(received))
}
fn data<T>(reply: &Reply<T>) -> TestResult<&T> {
    match &**reply {
        Ok(value) => value
            .data
            .as_ref()
            .ok_or_else(|| io::Error::other("app response data absent").into()),
        Err(error) => {
            Err(io::Error::other(format!("unexpected app receiver error: {error}")).into())
        }
    }
}
fn inner_error<T>(reply: &Reply<T>) -> TestResult<&WebError> {
    match &**reply {
        Err(error) => Ok(error),
        Ok(_) => Err(io::Error::other("invalid app projection was accepted").into()),
    }
}
fn database_error<T>(reply: &Reply<T>) -> TestResult<&DbErr> {
    match inner_error(reply)? {
        WebError::StorageError(error) => database_cause(error).ok_or_else(|| {
            io::Error::other(format!("wrong native database cause: {error}")).into()
        }),
        other => Err(io::Error::other(format!("wrong app DB error: {other}")).into()),
    }
}
fn accepted<T>(input: RequestInput<WebResult<T>>) -> TestResult<RequestInput<T>> {
    match input.transpose() {
        Ok(value) => Ok(value),
        Err(error) => {
            Err(io::Error::other(format!("app receiving fixture failed: {}", *error)).into())
        }
    }
}
fn wire<T: Serialize>(reply: Reply<T>, status: StatusCode) -> TestResult<Bytes> {
    let response = reply
        .retain_response()
        .respond_to(&test::TestRequest::get().to_http_request());
    assert_eq!(response.status(), status);
    response
        .into_body()
        .try_into_bytes()
        .map_err(|_| io::Error::other("app response is not owned Bytes").into())
}
fn occupy(original: &ByteBudget) -> io::Result<Buffer<u8>> {
    let bytes = original
        .limit()
        .checked_sub(original.used_bytes())
        .ok_or(io::ErrorKind::InvalidInput)?;
    Buffer::try_new(original, bytes, |_| 0)
}
fn ids(rows: &[AppInfo]) -> Vec<i32> {
    rows.iter().map(|row| row.id).collect()
}

fn page_ids(page: &AppPageView) -> Vec<i32> {
    page.records.iter().map(|row| row.id).collect()
}

fn assert_page_matches(page: &AppPageView, original: baseline::OriginalAppPage) -> TestResult {
    assert_eq!(
        (page.total, page.pages, page.page, page.page_size),
        (
            original.total,
            original.pages,
            original.page,
            original.page_size
        )
    );
    assert_eq!(page.records.len(), original.records.len());
    for (row, before) in page.records.iter().zip(original.records) {
        assert_eq!(
            (row.id, row.plugin_id, row.status),
            (before.id, before.plugin_id, before.status as i16)
        );
        assert_eq!(
            (&row.name, &row.plugin_type, &row.description, &row.config),
            (
                &before.name,
                &before.plugin_type,
                &before.description,
                &before.config
            )
        );
        assert_eq!(
            (row.created_at, row.updated_at, row.configuration_updated_at),
            (
                before.created_at,
                before.updated_at,
                before.configuration_updated_at
            )
        );
        assert_eq!(
            (
                &row.desired_revision,
                &row.applied_revision,
                &row.activation_error
            ),
            (
                &before.desired_revision,
                &before.applied_revision,
                &before.activation_error
            )
        );
        assert_eq!(
            serde_json::to_value(row.configuration_state)?,
            serde_json::to_value(before.configuration_state)?
        );
        assert_eq!(
            row.retry_policy.initial_interval_ms.0,
            before.retry_policy.initial_interval_ms
        );
        assert_eq!(
            row.queue_policy.delivery_max_payload_bytes.0,
            before.queue_policy.delivery_max_payload_bytes
        );
        assert!(row.connection_state.is_none());
    }
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn complete_fields_decode_before_enrichment_and_keep_original_failure_arc_alias() -> TestResult
{
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    let config = r#"{"dup":1,"dup":2,"wide":9007199254740993,"u64":18446744073709551615,"nested":{"name":"界"}}"#;
    fixture
        .seed(Seed {
            config,
            desired: 9,
            applied: Some(8),
            state: "failed",
            error: Some("fixture activation failure"),
            ..Seed::new(1, "app 界")
        })
        .await?;
    fixture
        .seed(Seed {
            plugin_id: 2,
            description: None,
            config: "null",
            ..Seed::new(2, "second")
        })
        .await?;
    let failure = Arc::new(FailureReport {
        phase: FailurePhase::Connect,
        kind: FailureKind::Retryable,
        summary: Arc::from("retained producer summary 界"),
        code: Some(Arc::from("fixture-code")),
    });
    let mut state = ConnectionState::new(Phase::Reconnecting, u64::MAX, 9000, 8000);
    state.last_failure = Some(Arc::clone(&failure));
    state.backoff = Some(Duration::from_millis(100));
    let states = States {
        values: vec![(1, Arc::new(state))],
        ..States::default()
    };
    let reply = list(&fixture, &owner, &states).await?;
    let actual = data(&reply)?;
    let mut expected = baseline::list(&fixture.db).await?;
    for row in &mut expected {
        row.connection_state = states
            .values
            .iter()
            .find(|(id, _)| *id == row.id)
            .map(|(_, state)| state.as_ref().clone());
    }
    assert_eq!(
        serde_json::to_value(actual)?,
        serde_json::to_value(expected)?
    );
    assert_eq!(states.take_calls(), ids(actual));
    let observed = actual
        .iter()
        .find(|row| row.id == 1)
        .and_then(|row| row.connection_state.as_ref())
        .and_then(|state| state.last_failure.as_ref())
        .ok_or("state failure missing")?;
    assert!(Arc::ptr_eq(observed, &failure));
    assert!(Arc::ptr_eq(&observed.summary, &failure.summary));
    assert!(actual
        .iter()
        .find(|row| row.id == 2)
        .ok_or("second row missing")?
        .connection_state
        .is_none());
    let body: Value = serde_json::from_slice(&wire(reply, StatusCode::OK)?)?;
    for row in body["data"].as_array().ok_or("app list array")? {
        assert_eq!(row.as_object().ok_or("app wire object")?.len(), 17);
    }
    let reply = detail(&fixture, 1, &owner, &states).await?;
    assert_eq!(states.take_calls(), vec![1]);
    assert!(Arc::ptr_eq(
        data(&reply)?
            .connection_state
            .as_ref()
            .and_then(|state| state.last_failure.as_ref())
            .ok_or("detail failure missing")?,
        &failure
    ));
    drop(reply);
    let reply = page(&fixture, params(1, 20, &[])?, &owner, &states).await?;
    assert_eq!(states.take_calls(), vec![1, 2]);
    let page_result = data(&reply)?;
    assert_eq!(page_ids(page_result), vec![1, 2]);
    let state = page_result.records[0]
        .connection_state
        .as_ref()
        .ok_or("page runtime state missing")?;
    let projected = state
        .last_failure
        .as_ref()
        .ok_or("page runtime failure missing")?;
    assert_eq!(state.attempt, DecimalU64(u64::MAX));
    assert!(Arc::ptr_eq(&projected.summary, &failure.summary));
    let body: Value = serde_json::from_slice(&wire(reply, StatusCode::OK)?)?;
    let state = &body["data"]["records"][0]["connection_state"];
    assert_eq!(state["attempt"], "18446744073709551615");
    assert_eq!(state["backoff"], json!({"secs":"0","nanos":100_000_000}));
    // Even the first valid row cannot be enriched until every selected row decoded.
    fixture
        .project(&[("config", "CASE WHEN id=2 THEN '{bad' ELSE config END")])
        .await?;
    let reply = page(&fixture, params(1, 20, &[])?, &owner, &states).await?;
    assert!(matches!(inner_error(&reply)?, WebError::StorageError(_)));
    assert!(states.take_calls().is_empty());
    drop(reply);
    let reply = list(&fixture, &owner, &states).await?;
    assert!(matches!(inner_error(&reply)?, WebError::StorageError(_)));
    assert!(states.take_calls().is_empty());
    drop(reply);
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

struct ProjectionCase {
    overrides: Vec<(&'static str, &'static str)>,
}
#[actix_web::rt::test(system = "OwnedSystem")]
async fn immediate_null_left_join_count_and_sql_cast_keep_original_unvalidated_configuration(
) -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    let states = States::default();
    fixture.seed(Seed::new(1, "ordered-fields")).await?;
    for ProjectionCase { overrides } in [
        ProjectionCase {
            overrides: vec![("retry_policy", "NULL"), ("id", "NULL")],
        },
        ProjectionCase {
            overrides: vec![("retry_policy", "'null'"), ("id", "NULL")],
        },
        ProjectionCase {
            overrides: vec![("queue_policy", "NULL"), ("id", "NULL")],
        },
        ProjectionCase {
            overrides: vec![("queue_policy", "'null'"), ("id", "NULL")],
        },
        ProjectionCase {
            overrides: vec![("id", "NULL"), ("config", "'{bad'")],
        },
        ProjectionCase {
            overrides: vec![("plugin_id", "9999"), ("config", "'{bad'")],
        },
        ProjectionCase {
            overrides: vec![("name", "NULL"), ("config", "'{bad'")],
        },
        ProjectionCase {
            overrides: vec![("description", "42"), ("config", "'{bad'")],
        },
        ProjectionCase {
            overrides: vec![("config", "NULL"), ("status", "23")],
        },
        ProjectionCase {
            overrides: vec![("status", "23"), ("created_at", "'bad-time'")],
        },
        ProjectionCase {
            overrides: vec![("created_at", "NULL"), ("updated_at", "'bad-time'")],
        },
        ProjectionCase {
            overrides: vec![
                ("desired_revision", "NULL"),
                ("configuration_state", "'bad-state'"),
            ],
        },
    ] {
        fixture.project(&overrides).await?;
        let expected = baseline::one(&fixture.db)
            .await?
            .err()
            .ok_or("original immediate failure disappeared")?;
        let input = receiving(&owner)?;
        let received = fixture
            .read_rows(
                AppRead::Page(params(1, 20, &[])?),
                &input,
                |rows| -> TestResult<_> {
                    assert_eq!(rows.pagination().ok_or("page bounds missing")?.total, 1);
                    Ok(receiver::Received::from_snapshot(
                        rows,
                        input.context(),
                        true,
                    ))
                },
            )
            .await?
            .ok_or("app page snapshot missing")??;
        drop(input);
        let reply = receiver::receive_page(received, &states);
        let actual = database_error(&reply)?;
        assert_eq!(discriminant(actual), discriminant(&expected));
        assert_eq!(actual.to_string(), expected.to_string());
        assert!(states.take_calls().is_empty());
        drop(reply);
    }
    // These are projection-only counterexamples: the old Info reader casts text
    // and does not invoke AppModel::validate_configuration or canonicalize revisions.
    fixture
        .project(&[
            ("desired_revision", "'0007'"),
            ("applied_revision", "'0006'"),
            ("configuration_state", "'active'"),
            ("activation_error", "''"),
            ("config", "'null'"),
        ])
        .await?;
    let expected = serde_json::to_value(baseline::one(&fixture.db).await??)?;
    let reply = metadata(&fixture, 1, &owner)
        .await?
        .map(|result| result.map(WebResponse::ok));
    assert_eq!(serde_json::to_value(data(&reply)?)?, expected);
    assert_eq!(data(&reply)?.desired_revision, "0007");
    assert_eq!(data(&reply)?.applied_revision.as_deref(), Some("0006"));
    assert!(data(&reply)?.config.is_null());
    assert_eq!(data(&reply)?.activation_error.as_deref(), Some(""));
    drop(reply);
    fixture
        .project(&[
            ("desired_revision", "0"),
            ("applied_revision", "NULL"),
            ("configuration_state", "'active'"),
        ])
        .await?;
    let reply = metadata(&fixture, 1, &owner)
        .await?
        .map(|result| result.map(WebResponse::ok));
    assert_eq!(
        serde_json::to_value(data(&reply)?)?,
        serde_json::to_value(baseline::one(&fixture.db).await??)?
    );
    assert_eq!(data(&reply)?.desired_revision, "0");
    drop(reply);
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn three_required_date_and_state_diagnostics_keep_credit_until_last_error_alias() -> TestResult
{
    for column in [
        "created_at",
        "updated_at",
        "configuration_updated_at",
        "configuration_state",
    ] {
        let owner = web_owner()?;
        let budget = owner.allocation_budget().clone();
        let baseline_bytes = budget.used_bytes();
        let fixture = Fixture::new().await?;
        let states = States::default();
        fixture.seed(Seed::new(1, "long-error")).await?;
        let invalid = "invalid-app-field-".repeat(512);
        let expression = format!("'{invalid}'");
        fixture.project(&[(column, &expression)]).await?;
        let row_baseline = fixture.rows.used_bytes();
        let expected = baseline::one(&fixture.db)
            .await?
            .err()
            .ok_or("invalid original field accepted")?;
        assert!(expected.to_string().contains(&invalid));
        let reply = detail(&fixture, 1, &owner, &states).await?;
        assert_eq!(database_error(&reply)?.to_string(), expected.to_string());
        assert!(states.take_calls().is_empty());
        assert_eq!(fixture.rows.used_bytes(), row_baseline);
        assert!(reply.storage_credit().bytes() >= invalid.len());
        let message = inner_error(&reply)?.to_string();
        drop(expected);
        let bytes = wire(reply, StatusCode::INTERNAL_SERVER_ERROR)?;
        let body: Value = serde_json::from_slice(&bytes)?;
        assert_eq!(body["message"].as_str(), Some(message.as_str()));
        drop(body);
        drop(message);
        fixture.close().await?;
        let held = budget.used_bytes();
        assert!(held > baseline_bytes);
        let alias = bytes.clone();
        let last = bytes.slice(7..31);
        drop(bytes);
        assert_eq!(budget.used_bytes(), held);
        drop(alias);
        assert_eq!(budget.used_bytes(), held);
        drop(last);
        assert_eq!(budget.used_bytes(), baseline_bytes);
        owner.stop().await?;
    }
    Ok(())
}

struct FilterCase {
    filters: Vec<(&'static str, Value)>,
    expected_ids: Vec<i32>,
}
#[actix_web::rt::test(system = "OwnedSystem")]
async fn filters_native_inclusive_time_fraction_order_and_bounds_match_original_orm() -> TestResult
{
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    let states = States::default();
    for row in [
        Seed::new(30, "alpha_测"),
        Seed {
            plugin_id: 2,
            status: 0,
            created: "2026-10-31 01:02:03.001",
            ..Seed::new(10, "alphaX测")
        },
        Seed {
            status: 0,
            created: "2026-10-31 01:02:03.000001",
            ..Seed::new(20, "middle")
        },
        Seed {
            plugin_id: 2,
            created: "2026-10-31 01:02:03.000000001",
            ..Seed::new(40, "zulu")
        },
    ] {
        fixture.seed(row).await?;
    }
    for FilterCase {
        filters,
        expected_ids,
    } in [
        FilterCase {
            filters: vec![],
            expected_ids: vec![10, 20, 30, 40],
        },
        FilterCase {
            filters: vec![("name", json!("alpha_测"))],
            expected_ids: vec![10, 30],
        },
        FilterCase {
            filters: vec![("name", json!("%"))],
            expected_ids: vec![10, 20, 30, 40],
        },
        FilterCase {
            filters: vec![("plugin_id", json!(1))],
            expected_ids: vec![20, 30],
        },
        FilterCase {
            filters: vec![("status", json!(0))],
            expected_ids: vec![10, 20],
        },
        FilterCase {
            filters: vec![
                ("name", json!("middle")),
                ("plugin_id", json!(1)),
                ("status", json!(0)),
            ],
            expected_ids: vec![20],
        },
        FilterCase {
            filters: vec![("plugin_id", json!(999))],
            expected_ids: vec![],
        },
        FilterCase {
            filters: vec![("status", json!(23))],
            expected_ids: vec![],
        },
        FilterCase {
            filters: vec![
                ("start_time", json!("2026-10-31T01:02:03Z")),
                ("end_time", json!("2026-10-31T01:02:03.001Z")),
            ],
            expected_ids: vec![10, 20, 30, 40],
        },
        FilterCase {
            filters: vec![("start_time", json!("2099-01-01T00:00:00Z"))],
            expected_ids: vec![],
        },
    ] {
        let query = params(1, 20, &filters)?;
        let expected = baseline::page(&fixture.db, query.clone()).await?;
        let reply = page(&fixture, query, &owner, &states).await?;
        assert_eq!(page_ids(data(&reply)?), expected_ids);
        assert_page_matches(data(&reply)?, expected)?;
        drop(reply);
        drop(states.take_calls());
    }
    for (boundary, id) in [
        ("2026-10-31T01:02:03Z", 30),
        ("2026-10-31T09:02:03.001+08:00", 10),
        ("2026-10-31T01:02:03.000001Z", 20),
        ("2026-10-31T01:02:03.000000001Z", 40),
    ] {
        let query = params(
            1,
            20,
            &[
                ("start_time", json!(boundary)),
                ("end_time", json!(boundary)),
            ],
        )?;
        let expected = baseline::page(&fixture.db, query.clone()).await?;
        let reply = page(&fixture, query, &owner, &states).await?;
        assert_eq!(page_ids(data(&reply)?), vec![id]);
        assert_page_matches(data(&reply)?, expected)?;
        drop(reply);
        drop(states.take_calls());
    }
    let reply = list(&fixture, &owner, &states).await?;
    assert_eq!(
        serde_json::to_value(data(&reply)?)?,
        serde_json::to_value(baseline::list(&fixture.db).await?)?
    );
    drop(reply);
    drop(states.take_calls());
    for (number, expected_ids) in [(1, vec![10, 20]), (2, vec![30, 40]), (3, vec![])] {
        let reply = page(&fixture, params(number, 2, &[])?, &owner, &states).await?;
        assert_eq!(page_ids(data(&reply)?), expected_ids);
        assert_eq!((data(&reply)?.total, data(&reply)?.pages), (4, 2));
        drop(reply);
        drop(states.take_calls());
    }
    for (number, size) in [(0, 1), (1, 0), (1, 501), (u32::MAX, u32::MAX)] {
        assert!(params(number, size, &[]).is_err());
    }
    for query in [
        params(u32::MAX, 1, &[])?,
        params(1, 500, &[("plugin_id", json!(999))])?,
    ] {
        let reply = page(&fixture, query, &owner, &states).await?;
        assert!(data(&reply)?.records.is_empty());
        drop(reply);
        drop(states.take_calls());
    }
    let reply = page(&fixture, params(1, 500, &[])?, &owner, &states).await?;
    assert_eq!(page_ids(data(&reply)?), vec![10, 20, 30, 40]);
    drop(reply);
    drop(states.take_calls());
    let missing = detail(&fixture, 999, &owner, &states)
        .await
        .err()
        .ok_or("missing app accepted")?;
    assert!(matches!(&missing,WebError::NotFound(name) if name=="NORTHWARD_APP"));
    assert_eq!(missing.status_code(), StatusCode::NOT_FOUND);
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

struct Release(Option<std::sync::mpsc::Sender<()>>);
impl Release {
    fn finish(mut self) -> TestResult {
        self.0
            .take()
            .ok_or("app export gate already released")?
            .send(())?;
        Ok(())
    }
}
impl Drop for Release {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(());
        }
    }
}
fn render_snapshot() -> OpcuaServerRuntimeSnapshot {
    OpcuaServerRuntimeSnapshot {
        namespace_index: 1,
        namespace_uri: "urn:fixture:namespace".into(),
        application_uri: "urn:fixture:app".into(),
        product_uri: "urn:fixture:product".into(),
        bind_addr: "127.0.0.1:0".into(),
        advertised_endpoints: Vec::new(),
        cert_summary: None,
        materialized: Vec::new(),
    }
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn metadata_guards_keep_full_decode_and_app_name_moves_into_the_actual_joined_worker(
) -> TestResult {
    let owner = web_owner()?;
    let budget = owner.allocation_budget().clone();
    let baseline_bytes = budget.used_bytes();
    let fixture = Fixture::new().await?;
    let payload = "v".repeat(32 * 1024);
    let config = serde_json::to_string(&json!({"payload":&payload}))?;
    fixture.seed(Seed::new(1, "wrong-type")).await?;
    fixture
        .seed(Seed {
            plugin_id: 2,
            config: &config,
            ..Seed::new(2, "accepted-app-name")
        })
        .await?;
    let app = accepted(metadata(&fixture, 1, &owner).await?)?;
    assert!(app.connection_state.is_none());
    let guarded = CertificateLoad::check_app(app);
    assert!(
        matches!(&*guarded,Err(WebError::BadRequest(message)) if message=="App is not an OPC UA Server")
    );
    drop(wire(
        guarded.map(|result| result.map(WebResponse::ok)),
        StatusCode::BAD_REQUEST,
    )?);
    let app = accepted(metadata(&fixture, 1, &owner).await?)?;
    let before = app.storage_credit().bytes();
    let guarded = ExportMetadata::check_app(app);
    assert!(
        matches!(&*guarded,Err(WebError::BadRequest(message)) if message=="plugin type 'thingsboard' does not support OPC UA Server point export")
    );
    assert!(guarded.storage_credit().bytes() > before);
    drop(wire(
        guarded.map(|result| result.map(WebResponse::ok)),
        StatusCode::BAD_REQUEST,
    )?);
    let app = accepted(metadata(&fixture, 2, &owner).await?)?;
    let guarded = CertificateLoad::check_app(app);
    assert!((*guarded).is_ok());
    drop(guarded);
    // Even a wrong plugin type cannot bypass failure in another persisted App field.
    fixture
        .project(&[("config", "CASE WHEN id=1 THEN '{bad' ELSE config END")])
        .await?;
    let reply = metadata(&fixture, 1, &owner).await?;
    assert!(matches!(&*reply, Err(WebError::StorageError(_))));
    drop(reply);
    fixture.project(&[]).await?;

    let arrival = arrival(&owner)?;
    let input = arrival.fixed(())?;
    let selected = fixture
        .read_rows(AppRead::Detail(2), &input, |rows| {
            receiver::Received::from_snapshot(rows, input.context(), false)
        })
        .await?
        .ok_or("app fixture missing")?;
    drop(input);
    let app = accepted(receiver::receive_metadata(selected))?;
    assert!(app.connection_state.is_none());
    let pointer = app.name.as_ptr();
    let app_name = accepted(ExportMetadata::check_app(app))?;
    assert_eq!(app_name.as_ptr(), pointer);
    let plugin_input = app_name.context();
    let mut projected = None;
    let present = fixture
        .plugin_reader()
        .read(PluginRead::Detail(2), &plugin_input, &mut |rows| {
            projected = Some(plugin_receiver::receive_info(rows, plugin_input.context()));
        })
        .await?;
    assert!(present);
    drop(plugin_input);
    let plugin = accepted(projected.ok_or("plugin fixture missing")?)?;
    assert!(Shared::ptr_eq(app_name.origin(), plugin.origin()));
    assert!(Shared::ptr_eq(
        app_name.storage_credit(),
        plugin.storage_credit()
    ));
    let metadata = accepted(ExportMetadata::receive(app_name, plugin))?;
    let admitted = metadata.storage_credit().bytes();
    assert!(admitted >= payload.len());
    assert!(Shared::ptr_eq(metadata.origin(), &arrival.business));
    fixture.close().await?;
    let context = metadata.context();
    let completed = Arc::new(AtomicBool::new(false));
    let finished = Arc::clone(&completed);
    let original = budget.clone();
    let (entered, entering) = oneshot::channel();
    let (release, releasing) = std::sync::mpsc::channel();
    let release = Release(Some(release));
    let waiter = tokio::spawn(async move {
        arrival
            .blocking(context, metadata, move |metadata| {
                assert!(metadata.storage_credit().is_admitted_by(&original));
                assert_eq!(metadata.storage_credit().bytes(), admitted);
                let _ = entered.send(());
                releasing.recv().map_err(|_| WebError::ServiceUnavailable)?;
                let bytes = render_received_export(
                    &metadata,
                    &render_snapshot(),
                    &Default::default(),
                    &mut || Ok(()),
                )?
                .save_to_buffer()
                .map_err(|error| WebError::InternalError(error.to_string()))?;
                assert!(bytes.starts_with(b"PK"));
                drop(bytes);
                finished.store(true, Ordering::Release);
                Ok(())
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), entering).await??;
    waiter.abort();
    assert!(waiter.await.is_err_and(|error| error.is_cancelled()));
    assert!(!completed.load(Ordering::Acquire));
    assert!(budget.used_bytes() >= baseline_bytes + admitted);
    let mut stopped = Box::pin(owner.stop());
    assert!(futures_util::poll!(stopped.as_mut()).is_pending());
    assert!(!owner.is_retired());
    drop(stopped);
    release.finish()?;
    tokio::time::timeout(Duration::from_secs(5), owner.stop()).await??;
    assert!(completed.load(Ordering::Acquire));
    assert!(owner.is_retired());
    drop(owner);
    assert_eq!(budget.used_bytes(), ByteBudget::control_bytes()?);
    Ok(())
}

#[derive(Clone, Copy)]
enum Shape {
    Page,
    List,
    Detail,
}
impl Shape {
    /// Select the same stored row through each original response shape.
    fn selection(self) -> TestResult<AppRead> {
        Ok(match self {
            Self::Page => AppRead::Page(params(1, 1, &[])?),
            Self::List => AppRead::List,
            Self::Detail => AppRead::Detail(1),
        })
    }
}
fn assert_capacity<T>(reply: Reply<T>) -> TestResult {
    assert!(matches!(inner_error(&reply)?, WebError::TooManyRequests));
    drop(reply);
    Ok(())
}
fn output_refusal<T: Serialize>(reply: Reply<T>, original: &ByteBudget) -> TestResult {
    let pressure = occupy(original)?;
    drop(wire(reply, StatusCode::TOO_MANY_REQUESTS)?);
    drop(pressure);
    Ok(())
}
#[actix_web::rt::test(system = "OwnedSystem")]
async fn three_normal_shapes_refuse_row_receiving_and_output_then_keep_final_alias() -> TestResult {
    for shape in [Shape::Page, Shape::List, Shape::Detail] {
        let owner = web_owner()?;
        let original = owner.allocation_budget().clone();
        let baseline_bytes = original.used_bytes();
        let fixture = Fixture::new().await?;
        let states = States::default();
        let payload = "界".repeat(4096);
        let config = serde_json::to_string(&json!({"payload":&payload}))?;
        fixture
            .seed(Seed {
                config: &config,
                ..Seed::new(1, "quota")
            })
            .await?;
        let input = receiving(&owner)?;
        let same_origin = input.context();
        let row_baseline = fixture.rows.used_bytes();
        let pressure = occupy(&fixture.rows)?;
        let refused = fixture
            .read_rows(AppRead::Detail(1), &input, |_| ())
            .await
            .err()
            .ok_or("native row quota bypassed")?;
        assert!(matches!(&refused, AppReadError::Storage(error)
                if matches!(sqlite_row_limit(error), Some(sqlx::sqlite::SqliteResultLimitError::RetainedData { .. }))));
        drop(refused);
        drop(pressure);
        assert_eq!(fixture.rows.used_bytes(), row_baseline);
        let page = matches!(shape, Shape::Page);
        let (selected, pressure) = fixture
            .read_rows(shape.selection()?, &input, |rows| -> TestResult<_> {
                let pressure = occupy(&original)?;
                Ok((
                    receiver::Received::from_snapshot(rows, input.context(), page),
                    pressure,
                ))
            })
            .await?
            .ok_or("app quota fixture missing")??;
        drop(input);
        match shape {
            Shape::Page => assert_capacity(receiver::receive_page(selected, &states))?,
            Shape::List => assert_capacity(receiver::receive_list(selected, &states))?,
            Shape::Detail => assert_capacity(receiver::receive_detail(selected, &states))?,
        }
        assert!(states.take_calls().is_empty());
        drop(pressure);
        assert_eq!(fixture.rows.used_bytes(), row_baseline);
        let input = same_origin.context();
        let selected = fixture
            .read_rows(shape.selection()?, &input, |rows| {
                receiver::Received::from_snapshot(rows, input.context(), page)
            })
            .await?
            .ok_or("app quota fixture missing")?;
        drop(input);
        match shape {
            Shape::Page => output_refusal(receiver::receive_page(selected, &states), &original)?,
            Shape::List => output_refusal(receiver::receive_list(selected, &states), &original)?,
            Shape::Detail => {
                output_refusal(receiver::receive_detail(selected, &states), &original)?
            }
        }
        drop(states.take_calls());
        let input = same_origin.context();
        assert!(Shared::ptr_eq(input.origin(), same_origin.origin()));
        assert!(Shared::ptr_eq(
            input.storage_credit(),
            same_origin.storage_credit()
        ));
        let selected = fixture
            .read_rows(shape.selection()?, &input, |rows| {
                receiver::Received::from_snapshot(rows, input.context(), page)
            })
            .await?
            .ok_or("app quota fixture missing")?;
        drop(input);
        let bytes = match shape {
            Shape::Page => wire(receiver::receive_page(selected, &states), StatusCode::OK)?,
            Shape::List => wire(receiver::receive_list(selected, &states), StatusCode::OK)?,
            Shape::Detail => wire(receiver::receive_detail(selected, &states), StatusCode::OK)?,
        };
        drop(same_origin);
        let body: Value = serde_json::from_slice(&bytes)?;
        let row = match shape {
            Shape::Page => &body["data"]["records"][0],
            Shape::List => &body["data"][0],
            Shape::Detail => &body["data"],
        };
        assert_eq!(row["config"]["payload"].as_str(), Some(payload.as_str()));
        assert!(row["connectionState"].is_null());
        drop(body);
        fixture.close().await?;
        let held = original.used_bytes();
        assert!(held > baseline_bytes);
        let alias = bytes.clone();
        let last = bytes.slice(7..31);
        drop(bytes);
        assert_eq!(original.used_bytes(), held);
        drop(alias);
        assert_eq!(original.used_bytes(), held);
        drop(last);
        assert_eq!(original.used_bytes(), baseline_bytes);
        owner.stop().await?;
    }
    Ok(())
}

/// Use the same state interface as the installed HTTP reader.
struct AppReadiness(bool);

impl ApplicationReadiness for AppReadiness {
    fn is_ready(&self) -> bool {
        self.0
    }
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn readiness_gates_installed_queries() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.seed(Seed::new(10, "installed")).await?;
    fixture
        .project(&[("name", "'same physical checkout'")])
        .await?;
    let owner = web_owner()?;
    let input = receiving(&owner)?;
    let row_baseline = fixture.rows.used_bytes();
    let installed: Arc<dyn AppReader> = fixture.reader();
    let mut visited = 0;
    assert!(
        installed
            .read(AppRead::Detail(10), &input, &mut |rows| {
                assert!(fixture.rows.used_bytes() > row_baseline);
                rows.visit(&mut |row| {
                    if let Ok(head) = row.head() {
                        assert_eq!(head.name, "same physical checkout");
                        visited += 1;
                    }
                    ControlFlow::Continue(())
                });
            })
            .await?
    );
    assert_eq!(visited, 1);
    assert_eq!(fixture.rows.used_bytes(), row_baseline);

    let readiness = ByteBudget::try_new(64 * 1024)?;
    let references = fixture.references();
    let ready = AppReads::new(
        Arc::clone(&installed),
        Arc::clone(&references),
        Shared::try_new(&readiness, || AppReadiness(true))?
            .map(|state| state as &dyn ApplicationReadiness),
    );
    let stopped = AppReads::new(
        installed,
        references,
        Shared::try_new(&readiness, || AppReadiness(false))?
            .map(|state| state as &dyn ApplicationReadiness),
    );
    assert!(ready.references_plugin(1).await?);
    assert!(!ready.references_plugin(2).await?);
    assert!(matches!(
        stopped.references_plugin(1).await,
        Err(StorageError::StorageUnavailable)
    ));
    let missing =
        receiver::receive_metadata(ready.read(AppRead::Detail(99), input.context()).await);
    assert!(matches!(&*missing, Err(WebError::NotFound(_))));
    let refused =
        receiver::receive_metadata(stopped.read(AppRead::Detail(10), input.context()).await);
    assert!(matches!(
        &*refused,
        Err(WebError::StorageError(StorageError::StorageUnavailable))
    ));
    let selected = ready.read(AppRead::Detail(10), input.context()).await;
    assert_eq!(fixture.rows.used_bytes(), row_baseline);
    let metadata = receiver::receive_metadata(selected);
    assert!(Shared::ptr_eq(metadata.origin(), input.origin()));
    assert!(Shared::ptr_eq(
        metadata.storage_credit(),
        input.storage_credit()
    ));
    assert_eq!(accepted(metadata)?.name.as_str(), "same physical checkout");
    drop((input, missing, refused, ready, stopped));
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}
