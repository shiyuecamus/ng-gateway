//! Native discovery query and actual receiving/output boundaries; no control dispatch.
use ng_gateway_models::identity::OperationId;
use sea_orm::{ConnAcquireErr, DbErr};
use serde_json::Value;
use test::TestRequest;
use watch::Receiver;
use web::Query;
#[path = "../list_data.rs"]
mod fixture;
use super::{history_record, page_projection, ControlReadPrincipal};
use crate::{
    api::boot::control::list_tests::fixture::Fixture,
    extractors::ValidatedQuery,
    history_cursor::{CursorAuthority, HistoryCursorCodec},
    ingress::{
        owner::{Origin, Owner},
        RequestArrival,
    },
    rbac::{has_any_role, has_scope},
    response::{error::WebError, handler::RetainResponse, WebResponse},
};
use actix_web::{
    body::MessageBody,
    dev::Payload,
    http::StatusCode,
    rt::{System, SystemRunner},
    test, web, Error, FromRequest, HttpMessage, HttpRequest, HttpResponse, Responder,
    ResponseError,
};
use async_trait::async_trait;
use bytes::Bytes;
use ng_gateway_contracts::management::control_history::{
    ControlHistoryPageRequest, ControlHistoryPageView, CURSOR_TEXT_LENGTH,
};
use ng_gateway_domain::{
    authentication::{
        AuthenticatedPrincipal, AuthenticatedSessionLease, AuthenticationAuthority,
        AuthorizationDecision, ControlAuthorizationLease, DispatchAuthorization,
        EffectivePermissionProjection, IdentityMutation, Permission,
    },
    domain::{
        auth::{Claims, LoginAttempt, LoginOutcome},
        control::ControlCapacity,
    },
    error::{auth::AuthError, rbac::RBACError, NGError},
    ports::control_history::{
        ControlHistoryPosition, ControlHistoryReader, ControlOperationSearch,
    },
    rbac::{AuthorizationContext, PermRule, SYSTEM_ADMIN_ROLE_CODE},
    web::input::RequestInput,
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::{Buffer, Shared},
    cancellation::Authority,
    execution::{RuntimeContext, RuntimeOwner},
};
use ng_gateway_test_support::sqlite;
use std::{
    collections::VecDeque,
    error::Error as StdError,
    fmt::Debug,
    future::Future,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    sync::{Arc, Mutex},
    time::Instant,
};
use tokio::{
    runtime::{Builder, Runtime},
    sync::watch,
};
use uuid::Uuid;

pub(super) type TestResult<T = ()> = Result<T, Box<dyn StdError>>;
tokio::task_local! {static TEST_EXECUTION: RuntimeContext;}

/// Test-only system owns its original runtime domain and its shutdown.
pub(super) struct OwnedSystem {
    runtime: SystemRunner,
    execution: RuntimeContext,
}
impl OwnedSystem {
    pub(super) fn new() -> Self {
        let original = ByteBudget::try_new(64 * 1024 * 1024).expect("discovery fixture domain");
        let (runtime, execution): (Runtime, RuntimeContext) =
            RuntimeOwner::build(Builder::new_current_thread().enable_all(), original)
                .expect("discovery fixture runtime")
                .into();
        Self {
            runtime: System::with_tokio_rt(move || runtime),
            execution,
        }
    }
    pub(super) fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.runtime
            .block_on(TEST_EXECUTION.scope(self.execution.clone(), future))
    }
}

pub(super) fn web_owner() -> StdResult<Shared<Owner>> {
    TEST_EXECUTION.with(|execution| {
        let process =
            Authority::new(execution.allocation_budget().clone()).map_err(IoError::other)?;
        Owner::new(execution.clone(), process.into(), 8, 2)
    })
}
pub(super) fn request(owner: &Shared<Owner>, raw: &str) -> TestResult<HttpRequest> {
    let request = TestRequest::get()
        .uri(&format!("/?{raw}"))
        .to_http_request();
    let received_at = Instant::now();
    let origin = Owner::arrive(owner, received_at)?;
    let business = Origin::business(&origin)?;
    request.extensions_mut().insert(business.clone());
    request.extensions_mut().insert(RequestArrival {
        received_at,
        origin,
        business,
    });
    Ok(request)
}
pub(super) fn receiving(owner: &Shared<Owner>) -> StdResult<RequestInput<()>> {
    let origin = Owner::arrive(owner, Instant::now())?;
    let business = Origin::business(&origin)?;
    let budget = business.allocation_budget().clone();
    RequestInput::new(business, || Ok(((), ByteLease::new(budget))))
}
async fn extract(request: &HttpRequest) -> Result<RequestInput<ControlHistoryPageRequest>, Error> {
    ValidatedQuery::<ControlHistoryPageRequest>::from_request(request, &mut Payload::None)
        .await
        .map(ValidatedQuery::into_inner)
}
fn bytes<B: MessageBody>(body: B) -> TestResult<Bytes> {
    body.try_into_bytes()
        .map_err(|_| IoError::other("expected an owned complete body").into())
}
fn error_wire(error: Error) -> TestResult<(StatusCode, Bytes)> {
    let response = HttpResponse::from_error(error);
    Ok((response.status(), bytes(response.into_body())?))
}
fn occupy(original: &ByteBudget) -> StdResult<Buffer<u8>> {
    let available = original
        .limit()
        .checked_sub(original.used_bytes())
        .ok_or(StdErrorKind::InvalidInput)?;
    Buffer::try_new(original, available, |_| 0)
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn operation_query_keeps_native_fields_duplicates_unknowns_and_first_errors() -> TestResult {
    let owner = web_owner()?;
    let cases = [
        ("", true),
        (
            "audience=mine&unresolved_only=false&state=releasePendingLate&channel_id=1&device_id=2&authority_id=550e8400-e29b-41d4-a716-446655440000&from=2026-10-30T12%3A00%3A00%2B08%3A00&until=2026-10-31T00%3A00%3A00Z&cursor=text&limit=100",
            true,
        ),
        (
            "audience=all&unresolved_only=true&cursor=a%2Bb%FF&limit=0",
            true,
        ),
        (
            "channel_id=-2147483648&device_id=2147483647&limit=4294967295",
            true,
        ),
        (
            "state=partialProtocolCompleted&authority_id=550e8400e29b41d4a716446655440000",
            true,
        ),
        (
            "from=-0001-01-01T00%3A00%3A00Z&until=%2B10000-01-01T00%3A00%3A00Z",
            true,
        ),
        ("audience=other&limit=bad", false),
        ("limit=bad&audience=other", false),
        ("audience=mine&audience=all", false),
        ("cursor=first&cursor=second", false),
        ("beforeSequence=1", false),
        ("unknown=x&from=bad", false),
        ("from=bad&unknown=x", false),
        ("audience=%FF", false),
        ("state=unknown", false),
        ("unresolved_only=1", false),
        ("unresolved_only=TRUE", false),
        ("limit=4294967296", false),
        ("channel_id=2147483648", false),
        ("device_id=", false),
        ("from=2026-13-01T00%3A00%3A00Z", false),
        ("authority_id=00000000-0000-0000-0000-000000000000", false),
        ("authority_id=%E7%95%8C", false),
        ("authority_id=550e8400-e29b-41d4-a716-44665544000", false),
        ("authority_id=abc-def", false),
        ("authority_id=", false),
    ];
    for (raw, success) in cases {
        let native = Query::<ControlHistoryPageRequest>::from_query(raw).map_err(Error::from);
        assert_eq!(native.is_ok(), success, "declared native branch: {raw}");
        let request = request(&owner, raw)?;
        let actual = extract(&request).await;
        match (native, actual) {
            (Ok(native), Ok(actual)) => assert_eq!(
                format!("{:?}", native.into_inner()),
                format!("{:?}", *actual)
            ),
            (Err(native), Err(actual)) => {
                let expected = error_wire(native)?;
                let observed = error_wire(actual)?;
                assert_eq!(observed.0, expected.0, "status: {raw}");
                assert_eq!(observed.1, expected.1, "native first error: {raw}");
            }
            _ => {
                return Err(IoError::other(format!("native query result diverged: {raw}")).into());
            }
        }
    }
    for raw in [
        format!("state={}", "%7F".repeat(4096)),
        format!("{}=x", "%FF".repeat(4096)),
        format!("authority_id={}", "a".repeat(4096)),
    ] {
        let expected = error_wire(
            Query::<ControlHistoryPageRequest>::from_query(&raw)
                .err()
                .ok_or("native error expected")?
                .into(),
        )?;
        let request = request(&owner, &raw)?;
        let observed = error_wire(
            extract(&request)
                .await
                .err()
                .ok_or("query error expected")?,
        )?;
        assert_eq!(observed.0, expected.0);
        assert_eq!(observed.1, expected.1);
    }
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn operation_query_refuses_recovers_and_keeps_the_final_output_alias() -> TestResult {
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let request = request(&owner, "cursor=a%2Bb%FF")?;
    let pressure = occupy(&original)?;
    let refused = extract(&request)
        .await
        .err()
        .ok_or("full query domain accepted")?;
    assert_eq!(
        refused.as_response_error().status_code(),
        StatusCode::TOO_MANY_REQUESTS
    );
    drop(refused);
    drop(pressure);
    let input = extract(&request).await?;
    assert!(input.storage_credit().is_admitted_by(&original));
    assert_eq!(input.cursor.as_deref(), Some("a+b�"));
    assert_eq!(
        input.storage_credit().bytes(),
        input
            .cursor
            .as_ref()
            .ok_or("cursor text absent")?
            .capacity()
    );
    let response = input
        .map(|value| Ok::<_, WebError>(WebResponse::ok(value.cursor)))
        .retain_response()
        .respond_to(&request);
    assert_eq!(response.status(), StatusCode::OK);
    let body = bytes(response.into_body())?;
    let alias = body.clone();
    drop(body);
    drop(request);
    let retained = original.used_bytes();
    assert!(retained > baseline);
    assert_eq!(serde_json::from_slice::<Value>(&alias)?["data"], "a+b�");
    drop(alias);
    assert_eq!(original.used_bytes(), baseline);
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn issued_cursor_keeps_exact_sequence() -> TestResult {
    let owner = web_owner()?;
    let codec = HistoryCursorCodec::generate()?;
    let authority = cursor_authority();
    let search = search(1);
    for (upper, before) in [(1, 1), (i64::MAX, i64::MAX - 1)] {
        let input = receiving(&owner)?;
        let position = ControlHistoryPosition::new(upper, before).ok_or("position absent")?;
        let token = codec.seal(position, authority, &search, input.storage_credit())?;
        assert_eq!(token.len(), CURSOR_TEXT_LENGTH);
        assert_eq!(input.storage_credit().bytes(), token.capacity());
        assert_eq!(codec.open(&token, authority, &search), Some(position));
    }
    owner.stop().await?;
    Ok(())
}

/// Only authorize is exercised; every unrelated method fails without running work.
pub(super) struct ScriptedAuthority {
    outcomes: Mutex<VecDeque<Option<bool>>>,
    calls: Mutex<Vec<(i32, i64, String)>>,
}
impl ScriptedAuthority {
    pub(super) fn new(outcomes: &[Option<bool>]) -> Self {
        Self {
            outcomes: Mutex::new(outcomes.iter().copied().collect()),
            calls: Mutex::new(Vec::new()),
        }
    }
    pub(super) fn observed(&self) -> TestResult<Vec<(i32, i64, String)>> {
        Ok(self
            .calls
            .lock()
            .map_err(|_| IoError::other("fixture mutex poisoned"))?
            .clone())
    }
}
#[async_trait]
impl AuthenticationAuthority for ScriptedAuthority {
    async fn login(
        &self,
        input: RequestInput<LoginAttempt>,
    ) -> RequestInput<Result<LoginOutcome, AuthError>> {
        input.map(|_| Err(AuthError::Forbidden))
    }
    async fn authenticate(&self, _: &str) -> Result<AuthenticatedPrincipal, AuthError> {
        Err(AuthError::Forbidden)
    }
    async fn logout(&self, _: &AuthenticatedPrincipal) -> Result<(), AuthError> {
        Err(AuthError::Forbidden)
    }
    async fn change_password(
        &self,
        _: &AuthenticatedPrincipal,
        input: RequestInput<(String, String)>,
    ) -> RequestInput<Result<(), AuthError>> {
        input.map(|_| Err(AuthError::Forbidden))
    }
    async fn mutate(
        &self,
        _: &AuthenticatedPrincipal,
        input: RequestInput<IdentityMutation>,
    ) -> RequestInput<Result<(), AuthError>> {
        input.map(|_| Err(AuthError::Forbidden))
    }
    async fn authorize(
        &self,
        user_id: i32,
        generation: i64,
        permission: &Permission,
    ) -> Result<AuthorizationDecision, AuthError> {
        self.calls.lock().map_err(|_| AuthError::Forbidden)?.push((
            user_id,
            generation,
            format!("{permission:?}"),
        ));
        match self
            .outcomes
            .lock()
            .map_err(|_| AuthError::Forbidden)?
            .pop_front()
        {
            Some(Some(allowed)) => Ok(AuthorizationDecision {
                allowed,
                credential_generation: generation,
                policy_revision: 1,
            }),
            Some(None) | None => Err(AuthError::Forbidden),
        }
    }
    fn effective_projection(
        &self,
        _: &AuthenticatedSessionLease,
        _: &Permission,
    ) -> Result<EffectivePermissionProjection, AuthError> {
        Err(AuthError::Forbidden)
    }
    async fn session_lease(
        &self,
        _: &AuthenticatedPrincipal,
    ) -> Result<Arc<AuthenticatedSessionLease>, AuthError> {
        Err(AuthError::Forbidden)
    }
    async fn control_lease(
        &self,
        _: &AuthenticatedPrincipal,
        _: Permission,
        _: Box<dyn Debug + Send + Sync>,
    ) -> Result<Arc<ControlAuthorizationLease>, AuthError> {
        Err(AuthError::Forbidden)
    }
    async fn dispatch_authorization(
        &self,
        _: &ControlAuthorizationLease,
    ) -> Result<DispatchAuthorization, AuthError> {
        Err(AuthError::Forbidden)
    }
    fn policy_events(&self) -> Receiver<i64> {
        watch::channel(0).1
    }
    async fn refresh(&self) -> Result<(), AuthError> {
        Err(AuthError::Forbidden)
    }
    fn control_ready(&self) -> bool {
        false
    }
    async fn stop(&self) -> Result<(), AuthError> {
        Ok(())
    }
}
pub(super) fn principal() -> AuthenticatedPrincipal {
    AuthenticatedPrincipal {
        user_id: 17,
        credential_generation: 29,
        bootstrap_required: false,
        claims: Claims {
            jti: "fixture".into(),
            sub: "subject".into(),
            iss: "fixture".into(),
            aud: None,
            exp: 100,
            nbf: 0,
            iat: 0,
            user_id: "17".into(),
            username: "fixture".into(),
            access_token_expire: 100,
        },
    }
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn list_authority_matches_original_two_observations_short_circuit_and_errors() -> TestResult {
    let owner = web_owner()?;
    let identity = ControlReadPrincipal {
        user_id: 17,
        credential_generation: 29,
    };
    for outcomes in [
        vec![Some(true)],
        vec![Some(false), Some(true)],
        vec![Some(false), Some(false)],
        vec![None],
        vec![Some(false), None],
    ] {
        let actual = ScriptedAuthority::new(&outcomes);
        let baseline = Arc::new(ScriptedAuthority::new(&outcomes));
        let expected = has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
            .or(has_scope("control:read")?)
            .check(
                "GET",
                "/control/operations",
                AuthorizationContext {
                    principal: Arc::new(principal()),
                    authority: Arc::clone(&baseline) as Arc<dyn AuthenticationAuthority>,
                },
            )
            .await;
        let input = receiving(&owner)?;
        let before = owner.allocation_budget().used_bytes();
        let observed = identity
            .read_all_policy_revision(&actual, input.storage_credit())
            .await;
        match (expected, observed) {
            (Ok(expected), Ok(actual)) => {
                assert_eq!(actual, expected.then_some(1));
                assert_eq!(
                    owner.allocation_budget().used_bytes(),
                    before,
                    "temporary permission backing must retire"
                );
            }
            (Err(expected), Err(actual)) => {
                assert!(matches!(
                    expected,
                    RBACError::Authorization(AuthError::Forbidden)
                ));
                assert_eq!(actual.status_code(), StatusCode::FORBIDDEN);
                assert_eq!(actual.to_string(), WebError::from(expected).to_string());
            }
            _ => return Err(IoError::other("authorization result diverged").into()),
        }
        assert_eq!(actual.observed()?, baseline.observed()?);
    }
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn list_permission_backing_refuses_before_authority_then_recovers() -> TestResult {
    let owner = web_owner()?;
    let input = receiving(&owner)?;
    let original = owner.allocation_budget().clone();
    let identity = ControlReadPrincipal {
        user_id: 17,
        credential_generation: 29,
    };
    let authority = ScriptedAuthority::new(&[Some(false), Some(true)]);
    let pressure = occupy(&original)?;
    assert!(matches!(
        identity
            .read_all_policy_revision(&authority, input.storage_credit())
            .await,
        Err(WebError::TooManyRequests)
    ));
    assert!(authority.observed()?.is_empty());
    drop(pressure);
    assert_eq!(
        identity
            .read_all_policy_revision(&authority, input.storage_credit())
            .await?,
        Some(1)
    );
    assert_eq!(authority.observed()?.len(), 2);
    let request = request(&owner, "")?;
    assert!(matches!(
        ControlReadPrincipal::try_from(&request),
        Err(WebError::Unauthorized)
    ));
    request.extensions_mut().insert(principal());
    let copied = ControlReadPrincipal::try_from(&request)?;
    assert_eq!((copied.user_id, copied.credential_generation), (17, 29));
    let owner_text = copied.owner(input.storage_credit())?;
    assert_eq!(owner_text.as_str(), "user:17");
    drop(owner_text);
    drop(request);
    drop(input);
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn native_query_diagnostic_retires_into_actual_error_body_alias_owner() -> TestResult {
    let owner = web_owner()?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let request = request(&owner, &format!("state={}", "%7F".repeat(4096)))?;
    let error = extract(&request)
        .await
        .err()
        .ok_or("unknown state accepted")?;
    let before_output = original.used_bytes();
    assert!(before_output > baseline);
    let response = HttpResponse::from_error(error);
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = bytes(response.into_body())?;
    drop(request);
    let alias = body.clone();
    drop(body);
    let retained = original.used_bytes();
    // The native diagnostic can retire after the response head; its admitted
    // wire copy independently remains live through the last body alias.
    assert!(retained > baseline);
    assert!(String::from_utf8_lossy(&alias).contains("unknown variant"));
    drop(alias);
    assert_eq!(original.used_bytes(), baseline);
    owner.stop().await?;
    Ok(())
}

/// Use the same authenticated identity throughout the local history window.
fn cursor_authority() -> CursorAuthority {
    CursorAuthority {
        user_id: 17,
        credential_generation: 29,
        session_id: Uuid::from_u128(1),
        read_all_policy_revision: None,
    }
}

/// Keep the local SQLite assertion scoped to the authenticated test actor.
fn search(limit: u32) -> ControlOperationSearch<'static> {
    ControlOperationSearch {
        principal: Some("user:17"),
        unresolved_only: false,
        state: None,
        channel_id: None,
        device_id: None,
        authority_id: None,
        from: None,
        until: None,
        continuation: None,
        limit,
    }
}

/// Exercise the real row projection and Responder over locally installed SQLite.
async fn page(
    reader: &dyn ControlHistoryReader,
    owner: &Shared<Owner>,
    limit: u32,
) -> TestResult<RequestInput<Result<WebResponse<ControlHistoryPageView>, WebError>>> {
    let input = receiving(owner)?;
    let codec = HistoryCursorCodec::generate()?;
    let search = search(limit);
    let retention = input.context().into_parts().retention;
    let result = reader
        .list(search, &retention)
        .await
        .map_err(WebError::from)
        .and_then(|page| {
            let next_cursor = page
                .continuation
                .map(|position| {
                    codec.seal(
                        position,
                        cursor_authority(),
                        &search,
                        input.storage_credit(),
                    )
                })
                .transpose()?;
            let items = page_projection::rows(page.items, &retention, history_record)?;
            Ok(WebResponse::ok(ControlHistoryPageView {
                items,
                next_cursor,
            }))
        });
    Ok(input.map(|()| result))
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn actual_sqlite_page_refuses_recovers_and_keeps_last_body_alias() -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    fixture
        .seed(1, "user:17", "2026-10-30T00:00:00+00:00")
        .await?;
    fixture
        .seed(2, "user:17", "2026-10-30T00:00:01.123456789+00:00")
        .await?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let reply = page(fixture.history.as_ref(), &owner, 1).await?;
    let response = reply
        .retain_response()
        .respond_to(&TestRequest::get().to_http_request());
    assert_eq!(response.status(), StatusCode::OK);
    let body = bytes(response.into_body())?;
    let value: Value = serde_json::from_slice(&body)?;
    assert_eq!(
        value["data"]["items"]
            .as_array()
            .ok_or("items missing")?
            .len(),
        1
    );
    assert_eq!(
        value["data"]["items"][0]
            .as_object()
            .ok_or("summary missing")?
            .len(),
        10
    );
    assert_eq!(value["data"]["items"][0]["record_sequence"], "2");
    assert_eq!(value["data"]["items"][0]["principal"], "user:17");
    assert_eq!(
        value["data"]["next_cursor"].as_str().map(str::len),
        Some(CURSOR_TEXT_LENGTH)
    );
    let alias = body.clone();
    let retained = original.used_bytes();
    drop(body);
    assert_eq!(original.used_bytes(), retained);
    drop(alias);
    assert_eq!(original.used_bytes(), baseline);

    // Fill the actual receiving domain after its input witness exists, so the
    // repository cannot replace it with a numerically equivalent new budget.
    let input = receiving(&owner)?;
    let pressure = occupy(&original)?;
    let retention = input.into_parts().retention;
    let refused = fixture.history.list(search(1), &retention).await;
    assert!(matches!(refused, Err(NGError::DataAdmission)));
    drop(pressure);
    drop(retention);
    let reply = page(fixture.history.as_ref(), &owner, 1).await?;
    let pressure = occupy(&original)?;
    let refused = reply
        .retain_response()
        .respond_to(&TestRequest::get().to_http_request());
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    drop(refused);
    drop(pressure);
    let response = page(fixture.history.as_ref(), &owner, 1)
        .await?
        .retain_response()
        .respond_to(&TestRequest::get().to_http_request());
    assert_eq!(response.status(), StatusCode::OK);
    drop(response);
    assert_eq!(original.used_bytes(), baseline);
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn actual_sqlite_diagnostics_keep_original_500_and_422_wire_categories() -> TestResult {
    let owner = web_owner()?;
    let fixture = Fixture::new().await?;
    fixture
        .seed(1, "user:17", "2026-10-30T00:00:00+00:00")
        .await?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let state = format!("'{}'", "invalid \u{7f}界".repeat(1024));
    for (column, expression, status, text) in [
        (
            "state",
            state.as_str(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "unknown variant",
        ),
        (
            "authority_id",
            "'00000000-0000-0000-0000-000000000000'",
            StatusCode::UNPROCESSABLE_ENTITY,
            "physical authority must be a non-nil UUID",
        ),
    ] {
        fixture.project(&[(column, expression)]).await?;
        let reply = page(fixture.history.as_ref(), &owner, 1).await?;
        assert!(matches!(&*reply, Err(error) if error.status_code() == status));
        let response = reply
            .retain_response()
            .respond_to(&TestRequest::get().to_http_request());
        assert_eq!(response.status(), status);
        let body = bytes(response.into_body())?;
        let wire: Value = serde_json::from_slice(&body)?;
        assert!(wire["message"]
            .as_str()
            .ok_or("message absent")?
            .contains(text));
        let alias = body.clone();
        let retained = original.used_bytes();
        drop(body);
        assert_eq!(original.used_bytes(), retained);
        drop(alias);
        assert_eq!(original.used_bytes(), baseline);
    }
    fixture.close().await?;
    owner.stop().await?;
    Ok(())
}

/// Exercise both retained detail reads through the actual installed SQLite owner.
#[actix_web::rt::test(system = "OwnedSystem")]
async fn installed_details_keep_receipt() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture
        .seed(7, "user:7", "2026-10-30T01:02:03+00:00")
        .await?;
    let history = Arc::clone(&fixture.history);
    let owner = web_owner()?;
    let retention = receiving(&owner)?.into_parts().retention;
    let original = retention.storage_credit();
    let before = original.bytes();
    let limits = ControlCapacity {
        max_operations: 16,
        max_bytes: 8 * 1024 * 1024,
        max_event_bytes: 4096,
        max_request_bytes: 4096,
        max_json_depth: 64,
        max_json_nodes: 4096,
        max_footprints: 16,
        max_binding_bytes: 4096,
    };
    let id = OperationId::try_from(Uuid::from_u128(7))?;
    assert_eq!(
        history
            .find_identity(
                "user:7",
                "control",
                &"fixture-7".parse()?,
                &limits,
                &retention
            )
            .await?,
        Some(id)
    );
    assert_eq!(
        history
            .find_identity(
                "user:8",
                "control",
                &"fixture-7".parse()?,
                &limits,
                &retention
            )
            .await?,
        None
    );
    assert_eq!(original.bytes(), before);
    assert!(OperationId::try_from(Uuid::nil()).is_err());
    assert!(history
        .snapshot(Uuid::from_u128(98765).try_into()?, &retention)
        .await?
        .is_none());
    assert_eq!(original.bytes(), before);

    let details = history
        .snapshot(id, &retention)
        .await?
        .ok_or("installed detail missing")?;
    assert_eq!(details.operation.operation_id, id);
    assert_eq!(details.operation.principal, "user:7");
    assert_eq!(details.operation.event_count, 0);
    assert!(details.events.is_empty());
    let retained = original.bytes();
    assert!(retained > before);
    fixture.close().await?;

    assert_eq!(details.operation.principal, "user:7");
    assert_eq!(original.bytes(), retained);
    assert!(matches!(
        history.snapshot(id, &retention).await,
        Err(NGError::StorageError(cause))
            if matches!(sqlite::database_cause(&cause),
                Some(DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed)))
    ));
    // Preserve the distinct original error contract on the admitted identity path.
    let original_cause = DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed);
    assert!(matches!(
        history.find_identity("user:7", "control", &"fixture-7".parse()?, &limits, &retention).await,
        Err(NGError::Error(message)) if message==original_cause.to_string()
    ));
    assert!(original.bytes() >= retained + original_cause.to_string().len());
    drop(details);
    drop(retention);
    drop(history);
    owner.stop().await?;
    Ok(())
}
