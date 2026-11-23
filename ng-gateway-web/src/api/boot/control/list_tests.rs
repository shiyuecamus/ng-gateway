//! Native discovery query and actual receiving/output boundaries; no control dispatch.
#[path = "list_fixture.rs"]
mod fixture;
use super::{ControlReadPrincipal, OperationListQuery};
use crate::{
    extractors::ValidatedQuery,
    ingress::{
        owner::{Origin, Owner},
        RequestArrival,
    },
    rbac::{has_any_role, has_scope},
};
use actix_web::{
    body::MessageBody, dev::Payload, http::StatusCode, test, web, Error, FromRequest, HttpMessage,
    HttpRequest, HttpResponse, Responder, ResponseError,
};
use async_trait::async_trait;
use bytes::Bytes;
use ng_gateway_error::{auth::AuthError, rbac::RBACError, web::WebError};
use ng_gateway_models::{
    authentication::{
        AuthenticatedPrincipal, AuthenticatedSessionLease, AuthenticationAuthority,
        AuthorizationDecision, ControlAuthorizationLease, DispatchAuthorization, IdentityMutation,
        Permission,
    },
    constants::SYSTEM_ADMIN_ROLE_CODE,
    domain::{
        auth::{Claims, LoginRequest, LoginResponse},
        control_request::ControlOperationPage,
    },
    rbac::{AuthorizationContext, PermRule},
    web::{input::RequestInput, WebResponse},
};
use ng_gateway_repository::control_operation::{
    ControlOperationRepository, ControlOperationSearch,
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::{Buffer, Shared},
    cancellation::Authority,
    execution::{RuntimeContext, RuntimeOwner},
};
use sea_orm::DatabaseConnection;
use std::{
    collections::VecDeque,
    io,
    sync::{Arc, Mutex},
    time::Instant,
};
use tokio::sync::watch;

pub(super) type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
tokio::task_local! {static TEST_EXECUTION: RuntimeContext;}

/// Test-only system owns its original runtime domain and its shutdown.
pub(super) struct OwnedSystem {
    runtime: actix_web::rt::SystemRunner,
    execution: RuntimeContext,
}
impl OwnedSystem {
    pub(super) fn new() -> Self {
        let original = ByteBudget::try_new(64 * 1024 * 1024).expect("discovery fixture domain");
        let (runtime, execution): (tokio::runtime::Runtime, RuntimeContext) = RuntimeOwner::build(
            tokio::runtime::Builder::new_current_thread().enable_all(),
            original,
        )
        .expect("discovery fixture runtime")
        .into();
        Self {
            runtime: actix_web::rt::System::with_tokio_rt(move || runtime),
            execution,
        }
    }
    pub(super) fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        self.runtime
            .block_on(TEST_EXECUTION.scope(self.execution.clone(), future))
    }
}

pub(super) fn web_owner() -> io::Result<Shared<Owner>> {
    TEST_EXECUTION.with(|execution| {
        let process =
            Authority::new(execution.allocation_budget().clone()).map_err(io::Error::other)?;
        Owner::new(execution.clone(), process.into(), 8, 2)
    })
}
pub(super) fn request(owner: &Shared<Owner>, raw: &str) -> TestResult<HttpRequest> {
    let request = test::TestRequest::get()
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
pub(super) fn receiving(owner: &Shared<Owner>) -> io::Result<RequestInput<()>> {
    let origin = Owner::arrive(owner, Instant::now())?;
    let business = Origin::business(&origin)?;
    let budget = business.allocation_budget().clone();
    RequestInput::new(business, || Ok(((), ByteLease::new(budget))))
}
async fn extract(request: &HttpRequest) -> Result<RequestInput<OperationListQuery>, Error> {
    ValidatedQuery::<OperationListQuery>::from_request(request, &mut Payload::None)
        .await
        .map(ValidatedQuery::into_inner)
}
fn bytes<B: MessageBody>(body: B) -> TestResult<Bytes> {
    body.try_into_bytes()
        .map_err(|_| io::Error::other("expected an owned complete body").into())
}
fn error_wire(error: Error) -> TestResult<(StatusCode, Bytes)> {
    let response = HttpResponse::from_error(error);
    Ok((response.status(), bytes(response.into_body())?))
}
fn occupy(original: &ByteBudget) -> io::Result<Buffer<u8>> {
    let available = original
        .limit()
        .checked_sub(original.used_bytes())
        .ok_or(io::ErrorKind::InvalidInput)?;
    Buffer::try_new(original, available, |_| 0)
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn operation_query_keeps_native_fields_duplicates_unknowns_and_first_errors() -> TestResult {
    let owner = web_owner()?;
    let cases = [
        ("", true),
        ("audience=mine&unresolvedOnly=false&state=releasePendingLate&channelId=1&deviceId=2&authorityId=550e8400-e29b-41d4-a716-446655440000&from=2026-10-30T12%3A00%3A00%2B08%3A00&until=2026-10-31T00%3A00%3A00Z&beforeSequence=10&limit=100", true),
        ("audience=all&unresolvedOnly=true&beforeSequence=a%2Bb%FF&limit=0", true),
        ("channelId=-2147483648&deviceId=2147483647&limit=4294967295", true),
        ("state=partialProtocolCompleted&authorityId=550e8400e29b41d4a716446655440000", true),
        ("from=-0001-01-01T00%3A00%3A00Z&until=%2B10000-01-01T00%3A00%3A00Z", true),
        ("audience=other&limit=bad", false),
        ("limit=bad&audience=other", false),
        ("audience=mine&audience=all", false),
        ("beforeSequence=1&beforeSequence=2", false),
        ("unknown=x&from=bad", false),
        ("from=bad&unknown=x", false),
        ("audience=%FF", false),
        ("state=unknown", false),
        ("unresolvedOnly=1", false),
        ("unresolvedOnly=TRUE", false),
        ("limit=4294967296", false),
        ("channelId=2147483648", false),
        ("deviceId=", false),
        ("from=2026-13-01T00%3A00%3A00Z", false),
        ("authorityId=00000000-0000-0000-0000-000000000000", false),
        ("authorityId=%E7%95%8C", false),
        ("authorityId=550e8400-e29b-41d4-a716-44665544000", false),
        ("authorityId=abc-def", false),
        ("authorityId=", false),
    ];
    for (raw, success) in cases {
        let native = web::Query::<OperationListQuery>::from_query(raw).map_err(Error::from);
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
                return Err(io::Error::other(format!("native query result diverged: {raw}")).into())
            }
        }
    }
    for raw in [
        format!("state={}", "%7F".repeat(4096)),
        format!("{}=x", "%FF".repeat(4096)),
        format!("authorityId={}", "a".repeat(4096)),
    ] {
        let expected = error_wire(
            web::Query::<OperationListQuery>::from_query(&raw)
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
    let request = request(&owner, "beforeSequence=a%2Bb%FF")?;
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
    assert_eq!(input.before_sequence.as_deref(), Some("a+b�"));
    assert_eq!(
        input.storage_credit().bytes(),
        input
            .before_sequence
            .as_ref()
            .ok_or("cursor text absent")?
            .capacity()
    );
    let response = input
        .map(|value| Ok::<_, WebError>(WebResponse::ok(value.before_sequence)))
        .respond_to(&request);
    assert_eq!(response.status(), StatusCode::OK);
    let body = bytes(response.into_body())?;
    let alias = body.clone();
    drop(body);
    drop(request);
    let retained = original.used_bytes();
    assert!(retained > baseline);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&alias)?["data"],
        "a+b�"
    );
    drop(alias);
    assert_eq!(original.used_bytes(), baseline);
    owner.stop().await?;
    Ok(())
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn canonical_cursor_matches_original_decimal_and_retains_errors() -> TestResult {
    let owner = web_owner()?;
    for value in [
        "",
        "0",
        "00",
        "01",
        "+1",
        "-1",
        " 1",
        "1 ",
        "１",
        "١",
        "1",
        "9",
        "9223372036854775807",
        "9223372036854775808",
        "18446744073709551615",
        "18446744073709551616",
    ] {
        let input = receiving(&owner)?;
        let query = OperationListQuery {
            before_sequence: Some(value.into()),
            ..web::Query::<OperationListQuery>::from_query("")?.into_inner()
        };
        let expected =
            super::positive_decimal(value, "Cursor sequence").map(|number| Some(number as i64));
        let actual = query.cursor(input.storage_credit());
        match (expected, actual) {
            (Ok(expected), Ok(actual)) => assert_eq!(actual, expected),
            (Err(expected), Err(actual)) => {
                assert_eq!(actual.status_code(), expected.status_code());
                assert_eq!(actual.to_string(), expected.to_string());
                assert!(
                    input.storage_credit().bytes()
                        >= "Cursor sequence must be a canonical positive decimal string".len()
                );
            }
            _ => return Err(io::Error::other(format!("cursor semantics changed: {value}")).into()),
        }
    }
    let input = receiving(&owner)?;
    let query = web::Query::<OperationListQuery>::from_query("beforeSequence=01")?.into_inner();
    let original = owner.allocation_budget().clone();
    let pressure = occupy(&original)?;
    assert!(matches!(
        query.cursor(input.storage_credit()),
        Err(WebError::TooManyRequests)
    ));
    drop(pressure);
    let error = query
        .cursor(input.storage_credit())
        .err()
        .ok_or("invalid cursor accepted")?;
    let response = input
        .map(|_| Err::<WebResponse<()>, _>(error))
        .respond_to(&test::TestRequest::get().to_http_request());
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = bytes(response.into_body())?;
    let alias = body.clone();
    drop(body);
    let retained = original.used_bytes();
    drop(alias);
    assert!(original.used_bytes() < retained);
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
            .map_err(|_| io::Error::other("fixture mutex poisoned"))?
            .clone())
    }
}
#[async_trait]
impl AuthenticationAuthority for ScriptedAuthority {
    async fn login(
        &self,
        input: RequestInput<LoginRequest>,
    ) -> RequestInput<Result<LoginResponse, AuthError>> {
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
        _: Box<dyn std::fmt::Debug + Send + Sync>,
    ) -> Result<Arc<ControlAuthorizationLease>, AuthError> {
        Err(AuthError::Forbidden)
    }
    async fn dispatch_authorization(
        &self,
        _: &ControlAuthorizationLease,
    ) -> Result<DispatchAuthorization, AuthError> {
        Err(AuthError::Forbidden)
    }
    fn policy_events(&self) -> watch::Receiver<i64> {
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
        let observed = identity.may_read_all(&actual, input.storage_credit()).await;
        match (expected, observed) {
            (Ok(expected), Ok(actual)) => {
                assert_eq!(actual, expected);
                assert_eq!(
                    owner.allocation_budget().used_bytes(),
                    before,
                    "temporary permission backing must retire"
                );
            }
            (Err(expected), Err(actual)) => {
                assert!(matches!(expected, RBACError::Primitive));
                assert_eq!(actual.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
                assert_eq!(
                    actual.to_string(),
                    WebError::InternalError(expected.to_string()).to_string()
                );
            }
            _ => return Err(io::Error::other("authorization result diverged").into()),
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
            .may_read_all(&authority, input.storage_credit())
            .await,
        Err(WebError::TooManyRequests)
    ));
    assert!(authority.observed()?.is_empty());
    drop(pressure);
    assert!(
        identity
            .may_read_all(&authority, input.storage_credit())
            .await?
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

/// Exercise the real repository-to-Responder adapter without a fabricated Gateway.
async fn page(
    db: &DatabaseConnection,
    owner: &Shared<Owner>,
    limit: u32,
) -> TestResult<RequestInput<Result<WebResponse<ControlOperationPage>, WebError>>> {
    let input = receiving(owner)?;
    let result = ControlOperationRepository::list(
        db,
        ControlOperationSearch {
            principal: None,
            unresolved_only: false,
            state: None,
            channel_id: None,
            device_id: None,
            authority_id: None,
            from: None,
            until: None,
            before: None,
            limit,
        },
        input.storage_credit(),
    )
    .await
    .map(WebResponse::ok)
    .map_err(|error| WebError::from(error.into_received_error(input.storage_credit())));
    Ok(input.map(|()| result))
}

#[actix_web::rt::test(system = "OwnedSystem")]
async fn actual_sqlite_page_refuses_recovers_and_keeps_last_body_alias() -> TestResult {
    let owner = web_owner()?;
    let fixture = fixture::Fixture::new().await?;
    fixture
        .seed(1, "user:17", "2026-10-30T00:00:00+00:00")
        .await?;
    fixture
        .seed(2, "user:17", "2026-10-30T00:00:01.123456789+00:00")
        .await?;
    let original = owner.allocation_budget().clone();
    let baseline = original.used_bytes();
    let reply = page(&fixture.db, &owner, 1).await?;
    let response = reply.respond_to(&test::TestRequest::get().to_http_request());
    assert_eq!(response.status(), StatusCode::OK);
    let body = bytes(response.into_body())?;
    let value: serde_json::Value = serde_json::from_slice(&body)?;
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
    assert_eq!(value["data"]["items"][0]["recordSequence"], "2");
    assert_eq!(value["data"]["items"][0]["principal"], "user:17");
    assert_eq!(value["data"]["nextCursor"]["sequence"], "2");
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
    let refused = ControlOperationRepository::list(
        &fixture.db,
        ControlOperationSearch {
            principal: None,
            unresolved_only: false,
            state: None,
            channel_id: None,
            device_id: None,
            authority_id: None,
            from: None,
            until: None,
            before: None,
            limit: 1,
        },
        input.storage_credit(),
    )
    .await;
    assert!(matches!(
        refused,
        Err(ng_gateway_repository::control_operation::ControlError::ReceivingCapacity)
    ));
    drop(pressure);
    drop(input);
    let reply = page(&fixture.db, &owner, 1).await?;
    let pressure = occupy(&original)?;
    let refused = reply.respond_to(&test::TestRequest::get().to_http_request());
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    drop(refused);
    drop(pressure);
    let response = page(&fixture.db, &owner, 1)
        .await?
        .respond_to(&test::TestRequest::get().to_http_request());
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
    let fixture = fixture::Fixture::new().await?;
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
        let reply = page(&fixture.db, &owner, 1).await?;
        assert!(matches!(&*reply, Err(error) if error.status_code() == status));
        let response = reply.respond_to(&test::TestRequest::get().to_http_request());
        assert_eq!(response.status(), status);
        let body = bytes(response.into_body())?;
        let wire: serde_json::Value = serde_json::from_slice(&body)?;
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
