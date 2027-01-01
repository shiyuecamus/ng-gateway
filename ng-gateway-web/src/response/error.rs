use actix_multipart::MultipartError;
use actix_web::{http::StatusCode, web::Bytes, HttpResponse, HttpResponseBuilder, ResponseError};
use ng_gateway_domain::{
    error::{
        auth::AuthError,
        engineering::EngineeringError,
        material::MaterialError,
        network::NetworkAdmissionError,
        rbac::RBACError,
        storage::{StorageError, WriterError},
        NGError,
    },
    ports::driver_read::DriverReadError,
};
use ng_gateway_runtime::admission::output::{Buffer as OutputBuffer, Output};
use serde::{ser::SerializeMap, Serialize, Serializer};
use std::{
    fmt::Display,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
};
use thiserror::Error;

#[derive(Error, Debug)]
pub enum WebError {
    #[error("Request deadline exceeded")]
    RequestTimeout,
    #[error("Too many requests")]
    TooManyRequests,
    /// Only a static diagnostic is visible. No user or target data crosses this boundary.
    #[error("Engineering capacity unavailable ({0})")]
    EngineeringCapacity(&'static str),
    /// A measured, permanent request limit has different retry semantics from a busy worker.
    #[error("{resource} exceeds its limit ({requested} requested, maximum {maximum})")]
    EngineeringLimit {
        resource: &'static str,
        requested: usize,
        maximum: usize,
    },
    /// Preserve the allocation refusal as the cause of the fixed public response.
    #[error("Too many requests")]
    AllocationCapacity(#[source] IoError),
    #[error("Request body exceeds its admitted limit")]
    PayloadTooLarge,
    #[error("Unauthorized")]
    Unauthorized,
    #[error("BadRequest: `{0}`")]
    BadRequest(String),
    #[error("`{0}` not found")]
    NotFound(String),
    #[error("Forbidden: `{0}`")]
    Forbidden(String),
    #[error("UnprocessableEntity: `{0}`")]
    UnprocessableEntity(String),
    #[error("Conflict: `{0}`")]
    Conflict(String),
    /// Valid intent with no effective change. Separate from a stale form.
    #[error("The installed configuration is unchanged")]
    Unchanged,
    #[error("ServiceUnavailable")]
    ServiceUnavailable,
    /// The resident native runtime budget is unavailable until the installation is restarted.
    #[error("{0}")]
    NativeRuntimeCapacity(String),
    /// Keep the original native cause while exposing its stable transport classification.
    #[error("{}", Self::network_admission_message(.0))]
    NetworkAdmission(#[from] NetworkAdmissionError),
    #[error("InternalError: `{0}`")]
    InternalError(String),
    /// Preserve NGError storage classification without allocating a diagnostic copy.
    #[error("InternalError: `{0}`")]
    InternalStorage(#[source] StorageError),
    #[error("DBError: `{0}`")]
    StorageError(#[source] StorageError),
    #[error("MultipartError: `{0}`")]
    MultipartError(String),
}

impl WebError {
    fn network_admission_message(error: &NetworkAdmissionError) -> &'static str {
        match error {
            NetworkAdmissionError::Capacity(_) => "Too many requests",
            NetworkAdmissionError::Deadline(_) => "Request deadline exceeded",
            NetworkAdmissionError::Unavailable(_) => "ServiceUnavailable",
        }
    }
}

impl From<IoError> for WebError {
    fn from(e: IoError) -> Self {
        WebError::InternalError(e.to_string())
    }
}

impl From<WriterError> for WebError {
    fn from(error: WriterError) -> Self {
        match error {
            WriterError::Capacity => Self::TooManyRequests,
            WriterError::TooLarge => Self::PayloadTooLarge,
            WriterError::Expired => Self::RequestTimeout,
            WriterError::Unavailable => Self::ServiceUnavailable,
            WriterError::CommitUnknown { .. }
            | WriterError::TransactionRollback { .. }
            | WriterError::RollbackUnconfirmed { .. }
            | WriterError::RolledBack { .. } => Self::InternalStorage(StorageError::Writer(error)),
        }
    }
}

impl From<StorageError> for WebError {
    fn from(error: StorageError) -> Self {
        match error {
            StorageError::Writer(cause) => Self::from(cause),
            cause => Self::StorageError(cause),
        }
    }
}

impl From<DriverReadError> for WebError {
    fn from(error: DriverReadError) -> Self {
        match error {
            DriverReadError::Storage(error) => error.into(),
            DriverReadError::Capacity => Self::TooManyRequests,
            DriverReadError::PageCount(error) => Self::InternalError(error.message().into()),
        }
    }
}

impl From<NGError> for WebError {
    fn from(e: NGError) -> Self {
        match e {
            NGError::StorageError(StorageError::Writer(error)) => Self::from(error),
            NGError::DataAdmission | NGError::AppConfigurationBusy => Self::TooManyRequests,
            NGError::IoError(error) if error.kind() == StdErrorKind::OutOfMemory => {
                Self::AllocationCapacity(error)
            }
            NGError::IoError(error) if error.kind() == StdErrorKind::TimedOut => {
                Self::RequestTimeout
            }
            NGError::NetworkAdmission(error) => Self::NetworkAdmission(error),
            NGError::Material(error) => match error {
                MaterialError::Invalid(message) => Self::UnprocessableEntity(message),
                MaterialError::Capacity(_) => Self::TooManyRequests,
                MaterialError::Deadline => Self::RequestTimeout,
                MaterialError::Unavailable => Self::ServiceUnavailable,
                MaterialError::Native(message) => Self::InternalError(message),
            },
            NGError::Authentication(error) => error.into(),
            NGError::Engineering(error) => match error {
                EngineeringError::Discovery(problem) => {
                    Self::UnprocessableEntity(problem.to_string())
                }
                EngineeringError::InvalidInput(message)
                | EngineeringError::SchemaRejected(message) => Self::UnprocessableEntity(message),
                EngineeringError::NotFound(name) => Self::NotFound(name.into()),
                EngineeringError::Unchanged => Self::Unchanged,
                EngineeringError::Capacity(resource) => Self::EngineeringCapacity(resource),
                EngineeringError::Limit {
                    resource,
                    requested,
                    maximum,
                } => Self::EngineeringLimit {
                    resource,
                    requested,
                    maximum,
                },
                EngineeringError::Deadline => Self::RequestTimeout,
                EngineeringError::Stopping | EngineeringError::ValidatorUnavailable(_) => {
                    Self::ServiceUnavailable
                }
                other => Self::InternalError(other.to_string()),
            },
            NGError::Error(message) => Self::InternalError(message),
            NGError::ConfigurationConflict(message) => WebError::Conflict(message),
            NGError::ConfigurationError(message) => WebError::UnprocessableEntity(message),
            NGError::ControlTargetRejected(reason) | NGError::PointWriteRejected { reason, .. } => {
                WebError::UnprocessableEntity(reason.into())
            }
            unwritable @ (NGError::ControlRouteUnavailable | NGError::WireWriteValue(_)) => {
                WebError::UnprocessableEntity(unwritable.to_string())
            }
            NGError::ServiceUnavailable => WebError::ServiceUnavailable,
            NGError::ResourceExhausted(_) => WebError::ServiceUnavailable,
            NGError::NativeRuntimeCapacity(reason) => Self::NativeRuntimeCapacity(reason),
            NGError::StorageError(StorageError::EntityNotFound(msg)) => WebError::NotFound(msg),
            NGError::StorageError(error) => Self::InternalStorage(error),
            NGError::Timeout(dur) => {
                WebError::BadRequest(format!("Timeout: {} ms", dur.as_millis()))
            }
            other => WebError::InternalError(other.to_string()),
        }
    }
}

impl From<AuthError> for WebError {
    fn from(error: AuthError) -> Self {
        match error {
            AuthError::InvalidCredentials | AuthError::InvalidSession => Self::Unauthorized,
            AuthError::InvalidRequest => Self::BadRequest("Invalid authentication request".into()),
            AuthError::PasswordChangeRequired => {
                Self::Forbidden("Password change is required".into())
            }
            AuthError::Forbidden => Self::Forbidden("Permission denied".into()),
            AuthError::LastAdministrator => Self::Conflict(
                "At least one enabled administrator with a changed password must remain".into(),
            ),
            AuthError::Capacity | AuthError::Writer(WriterError::Capacity) => Self::TooManyRequests,
            AuthError::Writer(WriterError::TooLarge) => Self::PayloadTooLarge,
            AuthError::Writer(WriterError::Expired) => Self::RequestTimeout,
            AuthError::Writer(_) => Self::ServiceUnavailable,
            AuthError::Configuration(_) | AuthError::Storage(_) | AuthError::Unavailable(_) => {
                Self::ServiceUnavailable
            }
        }
    }
}

impl From<RBACError> for WebError {
    fn from(error: RBACError) -> Self {
        match error {
            RBACError::Authorization(error) => error.into(),
            error => Self::InternalError(error.to_string()),
        }
    }
}

impl From<MultipartError> for WebError {
    fn from(e: MultipartError) -> Self {
        WebError::MultipartError(e.to_string())
    }
}

/// Streaming wire payload preserves the existing error/message contract.
impl Serialize for WebError {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let label = match self {
            Self::RequestTimeout
            | Self::TooManyRequests
            | Self::AllocationCapacity(_)
            | Self::PayloadTooLarge
            | Self::NetworkAdmission(
                NetworkAdmissionError::Capacity(_) | NetworkAdmissionError::Deadline(_),
            ) => None,
            Self::EngineeringCapacity(_) => Some("EngineeringCapacity"),
            Self::EngineeringLimit { .. } => Some("EngineeringLimit"),
            Self::Conflict(_) => Some("Conflict"),
            Self::Unchanged => Some("ConfigurationUnchanged"),
            Self::ServiceUnavailable
            | Self::NativeRuntimeCapacity(_)
            | Self::NetworkAdmission(NetworkAdmissionError::Unavailable(_)) => {
                Some("Service Unavailable")
            }
            Self::Unauthorized => Some("Unauthorized"),
            Self::BadRequest(_) => Some("Bad Request"),
            Self::NotFound(_) => Some("Not Found"),
            Self::Forbidden(_) => Some("Forbidden"),
            Self::UnprocessableEntity(_) => Some("Unprocessable Entity"),
            Self::InternalError(_) | Self::InternalStorage(_) => Some("Internal Server Error"),
            Self::StorageError(_) => Some("Storage Error"),
            Self::MultipartError(_) => Some("Multipart Error"),
        };
        let extra = match self {
            Self::EngineeringLimit { .. } => 3,
            Self::EngineeringCapacity(_) => 1,
            _ => 0,
        };
        let mut map =
            serializer.serialize_map(Some(extra + if label.is_some() { 2 } else { 1 }))?;
        if let Some(label) = label {
            map.serialize_entry("error", label)?;
        }
        match self {
            Self::MultipartError(message) => map.serialize_entry("message", message)?,
            _ => map.serialize_entry("message", &Displayed(self))?,
        }
        if let Self::EngineeringCapacity(resource) = self {
            map.serialize_entry("resource", resource)?;
        }
        if let Self::EngineeringLimit {
            resource,
            requested,
            maximum,
        } = self
        {
            map.serialize_entry("resource", resource)?;
            map.serialize_entry("requested", requested)?;
            map.serialize_entry("maximum", maximum)?;
        }
        map.end()
    }
}

/// serde_json streams Display fragments directly, without a temporary message String.
struct Displayed<'a>(&'a dyn Display);
impl Serialize for Displayed<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self.0)
    }
}

/// Serialize into actual admitted backing before constructing a native response.
pub fn json_response<T: Serialize>(
    owner: Output,
    builder: &mut HttpResponseBuilder,
    value: &T,
) -> StdResult<HttpResponse> {
    owner.check_output()?;
    let mut buffer = OutputBuffer::new(owner.clone())?;
    serde_json::to_writer(&mut buffer, value).map_err(|error| {
        IoError::from(error.io_error_kind().unwrap_or(StdErrorKind::InvalidData))
    })?;
    owner.check_output()?;
    let bytes = Bytes::from_owner(buffer);
    let mut response = builder.content_type("application/json").body(bytes);
    response.head_mut().output_owner = Some(owner);
    Ok(response)
}

/// Resource refusal uses fixed bytes even when no additional allocation is possible.
pub fn output_failure(error: IoError) -> HttpResponse {
    match error.kind() {
        StdErrorKind::OutOfMemory | StdErrorKind::WouldBlock => HttpResponse::TooManyRequests()
            .insert_header(("Retry-After", "1"))
            .content_type("application/json")
            .body(r#"{"message":"Too many requests"}"#),
        StdErrorKind::TimedOut => HttpResponse::RequestTimeout()
            .content_type("application/json")
            .body(r#"{"message":"Request deadline exceeded"}"#),
        StdErrorKind::InvalidData => HttpResponse::InternalServerError()
            .content_type("application/json")
            .body(r#"{"error":"Internal Server Error","message":"Response encoding failed"}"#),
        _ => HttpResponse::ServiceUnavailable()
            .content_type("application/json")
            .body(r#"{"error":"Service Unavailable","message":"ServiceUnavailable"}"#),
    }
}

impl ResponseError for WebError {
    fn status_code(&self) -> StatusCode {
        match self {
            Self::RequestTimeout | Self::NetworkAdmission(NetworkAdmissionError::Deadline(_)) => {
                StatusCode::REQUEST_TIMEOUT
            }
            Self::TooManyRequests
            | Self::EngineeringCapacity(_)
            | Self::AllocationCapacity(_)
            | Self::NetworkAdmission(NetworkAdmissionError::Capacity(_)) => {
                StatusCode::TOO_MANY_REQUESTS
            }
            Self::PayloadTooLarge | Self::EngineeringLimit { .. } => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::UnprocessableEntity(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Conflict(_) | Self::Unchanged => StatusCode::CONFLICT,
            Self::ServiceUnavailable
            | Self::NativeRuntimeCapacity(_)
            | Self::NetworkAdmission(NetworkAdmissionError::Unavailable(_)) => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            Self::InternalError(_)
            | Self::InternalStorage(_)
            | Self::StorageError(_)
            | Self::MultipartError(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn error_response(&self) -> HttpResponse {
        let status = self.status_code();
        let mut builder = HttpResponse::build(status);
        if status == StatusCode::TOO_MANY_REQUESTS {
            builder.insert_header(("Retry-After", "1"));
        }
        match Output::current().and_then(|owner| json_response(owner, &mut builder, self)) {
            Ok(response) => response,
            Err(error) => output_failure(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::response::engineering::EngineeringResponse;
    use actix_web::{body::MessageBody, test::TestRequest, Responder};
    use ng_gateway_domain::{
        error::NGResult,
        ports::engineering::{EngineeringBodyReservation, EngineeringOutput},
    };
    use ng_gateway_runtime::admission::{
        blocking::BlockingWork, future::AdmittedFuture, output::OutputOwner, ByteBudget,
    };
    use ng_gateway_test_support::sqlite::InstalledSqlite;
    use sea_orm::{ConnectionTrait, DbErr, RuntimeErr};
    use serde_json::Value;
    use std::{
        cell::Cell,
        error::Error as StdError,
        fs::File,
        io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
        iter,
        path::Path,
        task::Context,
    };

    #[test]
    fn engineering_page_renders_response() -> Result<(), Box<dyn StdError>> {
        struct Reservation;
        impl EngineeringBodyReservation for Reservation {
            fn capacity(&self) -> usize {
                4096
            }

            fn into_body(self: Box<Self>, bytes: OutputBuffer) -> NGResult<Bytes> {
                Ok(Bytes::from_owner(bytes))
            }
        }

        let (_, owner) = output()?;
        let page = EngineeringOutput::new("semantic page", Box::new(Reservation));
        let response = owner.sync_scope(|| {
            EngineeringResponse(page).respond_to(&TestRequest::default().to_http_request())
        });
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get("Cache-Control")
                .and_then(|value| value.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            response
                .headers()
                .get("Content-Type")
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
        let bytes = response
            .into_body()
            .try_into_bytes()
            .map_err(|_| IoError::other("expected owned engineering bytes"))?;
        assert_eq!(
            bytes.as_ref(),
            br#"{"code":0,"message":"success","data":"semantic page"}"#
        );
        Ok(())
    }

    #[derive(Debug)]
    struct TestOutput(ByteBudget);
    impl OutputOwner for TestOutput {
        fn check_output(&self) -> StdResult<()> {
            Ok(())
        }
        fn poll_output(&self, _: &mut Context<'_>) -> StdResult<()> {
            Ok(())
        }
        fn allocation_budget(&self) -> &ByteBudget {
            &self.0
        }
        fn spawn_blocking(
            &self,
            _: BlockingWork,
        ) -> StdResult<AdmittedFuture<'static, StdResult<()>>> {
            Err(StdErrorKind::Unsupported.into())
        }
        fn cancel_output(&self) {}
    }
    fn output() -> StdResult<(ByteBudget, Output)> {
        let budget = ByteBudget::try_new(64 * 1024 * 1024)?;
        let owner = Output::new(TestOutput(budget.clone()))?;
        Ok((budget, owner))
    }

    #[test]
    fn engineering_resource_failure_is_http_429_with_retry_and_invalid_input_is_422(
    ) -> StdResult<()> {
        let (_, owner) = output()?;
        owner.sync_scope(|| {
            let capacity = WebError::from(NGError::Engineering(EngineeringError::Capacity(
                "observed engineering graph",
            )))
            .error_response();
            assert_eq!(capacity.status().as_u16(), 429);
            assert_eq!(
                capacity
                    .headers()
                    .get("Retry-After")
                    .and_then(|value| value.to_str().ok()),
                Some("1")
            );
            let invalid = WebError::from(NGError::Engineering(EngineeringError::InvalidInput(
                "unsupported read representation".into(),
            )))
            .error_response();
            assert_eq!(invalid.status().as_u16(), 422);
        });
        Ok(())
    }

    /// Configuration admission can retry after capacity is available.
    #[test]
    fn configuration_io_capacity_is_retryable() -> StdResult<()> {
        let (_, owner) = output()?;
        owner.sync_scope(|| {
            let error = NGError::from(IoError::from(StdErrorKind::OutOfMemory));
            let web = WebError::from(error);
            assert_eq!(
                web.source()
                    .and_then(|source| source.downcast_ref::<IoError>())
                    .map(IoError::kind),
                Some(StdErrorKind::OutOfMemory)
            );
            let response = web.error_response();
            assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(
                response
                    .headers()
                    .get("Retry-After")
                    .and_then(|value| value.to_str().ok()),
                Some("1")
            );
            let invalid = NGError::ConfigurationError("invalid point".into());
            assert_eq!(
                WebError::from(invalid).status_code(),
                StatusCode::UNPROCESSABLE_ENTITY
            );
        });
        Ok(())
    }

    #[test]
    fn native_network_admission_preserves_io_cause_and_admitted_http_response() -> StdResult<()> {
        let unavailable =
            File::open(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml/fixture"))
                .expect_err("the fixture's parent is a file");
        assert!(unavailable.raw_os_error().is_some());
        let capacity = r#"{"message":"Too many requests"}"#;
        let deadline = r#"{"message":"Request deadline exceeded"}"#;
        let stopped = r#"{"error":"Service Unavailable","message":"ServiceUnavailable"}"#;
        for (cause, status, body) in [
            (StdErrorKind::OutOfMemory.into(), 429, capacity),
            (StdErrorKind::WouldBlock.into(), 429, capacity),
            (StdErrorKind::TimedOut.into(), 408, deadline),
            (unavailable, 503, stopped),
        ] {
            let expected = Some((cause.kind(), cause.raw_os_error()));
            let core = NGError::network_admission(cause);
            assert_eq!(network_io_source(&core), expected);
            let web = WebError::from(core);
            assert_eq!(network_io_source(&web), expected);

            let (budget, owner) = output()?;
            let admitted = budget.used_bytes();
            let response = owner.clone().sync_scope(|| web.error_response());
            assert_eq!(response.status().as_u16(), status);
            assert_eq!(
                response
                    .headers()
                    .get("Retry-After")
                    .and_then(|value| value.to_str().ok()),
                (status == 429).then_some("1")
            );
            assert!(response
                .head()
                .output_owner
                .as_ref()
                .is_some_and(|source| source.ptr_eq(&owner)));
            let bytes = response
                .into_body()
                .try_into_bytes()
                .map_err(|_| StdErrorKind::InvalidData)?;
            assert_eq!(bytes.as_ref(), body.as_bytes());
            assert!(budget.used_bytes() > admitted);
            drop(bytes);
            assert_eq!(budget.used_bytes(), admitted);
        }
        Ok(())
    }

    fn network_io_source(error: &dyn StdError) -> Option<(StdErrorKind, Option<i32>)> {
        error
            .source()?
            .source()?
            .downcast_ref::<IoError>()
            .map(|source| (source.kind(), source.raw_os_error()))
    }

    #[tokio::test]
    async fn admitted_error_wire_preserves_status_headers_escaping_and_body_alias_lifetime(
    ) -> StdResult<()> {
        let cases = [
            (
                WebError::RequestTimeout,
                408,
                r#"{"message":"Request deadline exceeded"}"#,
            ),
            (
                WebError::TooManyRequests,
                429,
                r#"{"message":"Too many requests"}"#,
            ),
            (
                WebError::from(NGError::Engineering(EngineeringError::Limit {
                    resource: "draft_candidates",
                    requested: 100001,
                    maximum: 100000,
                })),
                413,
                r#"{"error":"EngineeringLimit","message":"draft_candidates exceeds its limit (100001 requested, maximum 100000)","resource":"draft_candidates","requested":100001,"maximum":100000}"#,
            ),
            (
                WebError::PayloadTooLarge,
                413,
                r#"{"message":"Request body exceeds its admitted limit"}"#,
            ),
            (
                WebError::Unauthorized,
                401,
                r#"{"error":"Unauthorized","message":"Unauthorized"}"#,
            ),
            (
                WebError::BadRequest("quoted \"line\"\n雪".into()),
                400,
                r#"{"error":"Bad Request","message":"BadRequest: `quoted \"line\"\n雪`"}"#,
            ),
            (
                WebError::NotFound("point".into()),
                404,
                r#"{"error":"Not Found","message":"`point` not found"}"#,
            ),
            (
                WebError::Forbidden("point".into()),
                403,
                r#"{"error":"Forbidden","message":"Forbidden: `point`"}"#,
            ),
            (
                WebError::UnprocessableEntity("point".into()),
                422,
                r#"{"error":"Unprocessable Entity","message":"UnprocessableEntity: `point`"}"#,
            ),
            (
                WebError::Conflict("revision".into()),
                409,
                r#"{"error":"Conflict","message":"Conflict: `revision`"}"#,
            ),
            (
                WebError::ServiceUnavailable,
                503,
                r#"{"error":"Service Unavailable","message":"ServiceUnavailable"}"#,
            ),
            (
                WebError::InternalError("failed".into()),
                500,
                r#"{"error":"Internal Server Error","message":"InternalError: `failed`"}"#,
            ),
            (
                WebError::StorageError(StorageError::StorageUnavailable),
                500,
                r#"{"error":"Storage Error","message":"DBError: `database unavailable`"}"#,
            ),
            (
                WebError::MultipartError("raw".into()),
                500,
                r#"{"error":"Multipart Error","message":"raw"}"#,
            ),
        ];
        for (error, status, expected) in cases {
            let (budget, owner) = output()?;
            let before = budget.used_bytes();
            let response = owner.clone().sync_scope(|| error.error_response());
            assert_eq!(response.status().as_u16(), status);
            assert_eq!(
                response
                    .headers()
                    .get("Content-Type")
                    .and_then(|value| value.to_str().ok()),
                Some("application/json")
            );
            assert_eq!(
                response.headers().get("Retry-After").is_some(),
                status == 429
            );
            assert!(response
                .head()
                .output_owner
                .as_ref()
                .is_some_and(|value| value.ptr_eq(&owner)));
            let bytes = response
                .into_body()
                .try_into_bytes()
                .map_err(|_| StdErrorKind::Other)?;
            assert_eq!(bytes.as_ref(), expected.as_bytes());
            let retained = budget.used_bytes();
            assert!(retained > before);
            let alias = bytes.clone();
            drop(bytes);
            assert_eq!(budget.used_bytes(), retained);
            drop(alias);
            assert_eq!(budget.used_bytes(), before);
            drop(owner);
            assert_eq!(budget.used_bytes(), ByteBudget::control_bytes()?);
        }
        Ok(())
    }

    #[test]
    fn full_original_budget_refuses_before_serialize_and_recovers_without_replacement_domain(
    ) -> StdResult<()> {
        struct Observed<'a>(&'a Cell<usize>);
        impl Serialize for Observed<'_> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                self.0.set(self.0.get() + 1);
                serializer.serialize_str("accepted")
            }
        }
        let (budget, owner) = output()?;
        let calls = Cell::new(0);
        let occupied = budget
            .reserve(budget.limit() - budget.used_bytes())
            .ok_or(StdErrorKind::Other)?;
        let response = json_response(owner.clone(), &mut HttpResponse::Ok(), &Observed(&calls));
        assert!(matches!(response, Err(error) if error.kind() == StdErrorKind::OutOfMemory));
        assert_eq!(calls.get(), 0);
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(occupied);
        let response = json_response(owner.clone(), &mut HttpResponse::Ok(), &Observed(&calls))?;
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(calls.get(), 1);
        drop(response);
        drop(owner);
        assert_eq!(budget.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }

    /// Typed native storage avoids a second application String while preserving the previous HTTP body.
    #[test]
    fn internal_storage_web_projection_keeps_the_original_status_label_and_text(
    ) -> Result<(), Box<dyn StdError>> {
        let cause = DbErr::Custom("bad metadata \u{7f}".into());
        let expected = WebError::InternalError(format!("database error: `{cause}`"));
        let actual = WebError::from(NGError::from(StorageError::database(cause)));
        assert!(matches!(&actual, WebError::InternalStorage(_)));
        assert_eq!(
            serde_json::to_value(&actual)?,
            serde_json::to_value(&expected)?
        );
        assert_eq!(actual.to_string(), expected.to_string());
        Ok(())
    }

    #[tokio::test]
    async fn rollback_renders_internal_error() -> Result<(), Box<dyn StdError>> {
        let fixture = InstalledSqlite::new().await?;
        let (repository, db) = InstalledSqlite::open_at_with_pool(fixture.path()).await?;
        db.execute_unprepared(
            "INSERT INTO app (id,plugin_id,name,config,retry_policy,queue_policy)
             VALUES (101,1,'rollback-wire','{}','{}','{}')",
        )
        .await?;
        db.execute_unprepared(
            "CREATE TRIGGER refuse_wire_deletion BEFORE DELETE ON app
             BEGIN SELECT RAISE(ROLLBACK, 'fixture automatically rolled back app deletion'); END",
        )
        .await?;
        let Err(error) = repository.app_deletion().delete(101).await else {
            return Err(IoError::other("SQLite unexpectedly deleted the application").into());
        };
        let error = WebError::from(error);
        assert!(matches!(
            &error,
            WebError::InternalStorage(StorageError::Writer(
                WriterError::TransactionRollback { .. }
            ))
        ));
        let primary = iter::successors(error.source(), |&cause| cause.source())
            .find_map(|cause| cause.downcast_ref::<DbErr>());
        assert!(matches!(
            primary,
            Some(DbErr::Exec(RuntimeErr::SqlxError(error)))
                if error.as_database_error().is_some_and(|cause| cause.code().as_deref() == Some("1811")
                    && cause.message() == "fixture automatically rolled back app deletion")
        ));
        let (_, owner) = output()?;
        let response = owner.sync_scope(|| error.error_response());
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = response
            .into_body()
            .try_into_bytes()
            .map_err(|_| IoError::other("expected retained storage error bytes"))?;
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes)?,
            serde_json::json!({"error": "Internal Server Error", "message": "InternalError: `database transaction failed`"})
        );
        drop(db);
        repository.close().await?;
        Ok(())
    }
}
