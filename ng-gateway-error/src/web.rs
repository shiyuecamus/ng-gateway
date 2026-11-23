use crate::{storage::StorageError, NGError};
use actix_web::{http::StatusCode, web::Bytes, HttpResponse, HttpResponseBuilder, ResponseError};
use ng_gateway_runtime::admission::output::{Buffer as OutputBuffer, Output};
use serde::{ser::SerializeMap, Serialize, Serializer};
use std::io;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum WebError {
    #[error("Request deadline exceeded")]
    RequestTimeout,
    #[error("Too many requests")]
    TooManyRequests,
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
    #[error("ServiceUnavailable")]
    ServiceUnavailable,
    #[error("InternalError: `{0}`")]
    InternalError(String),
    /// Preserve NGError storage classification without allocating a diagnostic copy.
    #[error("InternalError: `{0}`")]
    InternalStorage(StorageError),
    #[error("DBError: `{0}`")]
    StorageError(#[from] StorageError),
    #[error("MultipartError: `{0}`")]
    MultipartError(String),
}

impl From<io::Error> for WebError {
    fn from(e: io::Error) -> Self {
        WebError::InternalError(e.to_string())
    }
}

impl From<NGError> for WebError {
    fn from(e: NGError) -> Self {
        match e {
            NGError::DataAdmission => Self::TooManyRequests,
            NGError::Material(error) => match error {
                crate::material::MaterialError::Invalid(message) => {
                    Self::UnprocessableEntity(message)
                }
                crate::material::MaterialError::Capacity(_) => Self::TooManyRequests,
                crate::material::MaterialError::Deadline => Self::RequestTimeout,
                crate::material::MaterialError::Unavailable => Self::ServiceUnavailable,
                crate::material::MaterialError::Native(message) => Self::InternalError(message),
            },
            NGError::Authentication(error) => error.into(),
            NGError::Engineering(error) => match error {
                crate::engineering::EngineeringError::InvalidInput(message)
                | crate::engineering::EngineeringError::SchemaRejected(message) => {
                    Self::UnprocessableEntity(message)
                }
                crate::engineering::EngineeringError::NotFound => {
                    Self::NotFound("engineering asset".into())
                }
                crate::engineering::EngineeringError::Capacity(_) => Self::TooManyRequests,
                crate::engineering::EngineeringError::Deadline => Self::RequestTimeout,
                crate::engineering::EngineeringError::Stopping
                | crate::engineering::EngineeringError::ValidatorUnavailable(_) => {
                    Self::ServiceUnavailable
                }
                other => Self::InternalError(other.to_string()),
            },
            NGError::Error(message) => Self::InternalError(message),
            NGError::ConfigurationConflict(message) => WebError::Conflict(message),
            NGError::ConfigurationError(message) => WebError::UnprocessableEntity(message),
            NGError::PointWriteRejected { reason, .. } => {
                WebError::UnprocessableEntity(reason.into())
            }
            unwritable @ (NGError::ControlRouteUnavailable | NGError::WireWriteValue(_)) => {
                WebError::UnprocessableEntity(unwritable.to_string())
            }
            NGError::ServiceUnavailable => WebError::ServiceUnavailable,
            NGError::ResourceExhausted(_) => WebError::ServiceUnavailable,
            NGError::StorageError(StorageError::EntityNotFound(msg)) => WebError::NotFound(msg),
            NGError::StorageError(error) => Self::InternalStorage(error),
            NGError::Timeout(dur) => {
                WebError::BadRequest(format!("Timeout: {} ms", dur.as_millis()))
            }
            other => WebError::InternalError(other.to_string()),
        }
    }
}

impl From<crate::auth::AuthError> for WebError {
    fn from(error: crate::auth::AuthError) -> Self {
        match error {
            crate::auth::AuthError::InvalidCredentials | crate::auth::AuthError::InvalidSession => {
                Self::Unauthorized
            }
            crate::auth::AuthError::InvalidRequest => {
                Self::BadRequest("Invalid authentication request".into())
            }
            crate::auth::AuthError::PasswordChangeRequired => {
                Self::Forbidden("Password change is required".into())
            }
            crate::auth::AuthError::Forbidden => Self::Forbidden("Permission denied".into()),
            crate::auth::AuthError::LastAdministrator => Self::Conflict(
                "At least one enabled administrator with a changed password must remain".into(),
            ),
            crate::auth::AuthError::Capacity => Self::TooManyRequests,
            crate::auth::AuthError::Configuration(_)
            | crate::auth::AuthError::Storage(_)
            | crate::auth::AuthError::Unavailable(_) => Self::ServiceUnavailable,
        }
    }
}

impl From<actix_multipart::MultipartError> for WebError {
    fn from(e: actix_multipart::MultipartError) -> Self {
        WebError::MultipartError(e.to_string())
    }
}

/// Streaming wire payload preserves the existing error/message contract.
impl Serialize for WebError {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let label = match self {
            Self::RequestTimeout | Self::TooManyRequests | Self::PayloadTooLarge => None,
            Self::Conflict(_) => Some("Conflict"),
            Self::ServiceUnavailable => Some("Service Unavailable"),
            Self::Unauthorized => Some("Unauthorized"),
            Self::BadRequest(_) => Some("Bad Request"),
            Self::NotFound(_) => Some("Not Found"),
            Self::Forbidden(_) => Some("Forbidden"),
            Self::UnprocessableEntity(_) => Some("Unprocessable Entity"),
            Self::InternalError(_) | Self::InternalStorage(_) => Some("Internal Server Error"),
            Self::StorageError(_) => Some("Storage Error"),
            Self::MultipartError(_) => Some("Multipart Error"),
        };
        let mut map = serializer.serialize_map(Some(if label.is_some() { 2 } else { 1 }))?;
        if let Some(label) = label {
            map.serialize_entry("error", label)?;
        }
        match self {
            Self::MultipartError(message) => map.serialize_entry("message", message)?,
            _ => map.serialize_entry("message", &Displayed(self))?,
        }
        map.end()
    }
}

/// serde_json streams Display fragments directly, without a temporary message String.
struct Displayed<'a>(&'a dyn std::fmt::Display);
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
) -> io::Result<HttpResponse> {
    owner.check_output()?;
    let mut buffer = OutputBuffer::new(owner.clone())?;
    serde_json::to_writer(&mut buffer, value).map_err(|error| {
        io::Error::from(error.io_error_kind().unwrap_or(io::ErrorKind::InvalidData))
    })?;
    owner.check_output()?;
    let bytes = Bytes::from_owner(buffer);
    let mut response = builder.content_type("application/json").body(bytes);
    response.head_mut().output_owner = Some(owner);
    Ok(response)
}

/// Resource refusal uses fixed bytes even when no additional allocation is possible.
pub fn output_failure(error: io::Error) -> HttpResponse {
    match error.kind() {
        io::ErrorKind::OutOfMemory | io::ErrorKind::WouldBlock => HttpResponse::TooManyRequests()
            .insert_header(("Retry-After", "1"))
            .content_type("application/json")
            .body(r#"{"message":"Too many requests"}"#),
        io::ErrorKind::TimedOut => HttpResponse::RequestTimeout()
            .content_type("application/json")
            .body(r#"{"message":"Request deadline exceeded"}"#),
        io::ErrorKind::InvalidData => HttpResponse::InternalServerError()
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
            Self::RequestTimeout => StatusCode::REQUEST_TIMEOUT,
            Self::TooManyRequests => StatusCode::TOO_MANY_REQUESTS,
            Self::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::UnprocessableEntity(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::ServiceUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::InternalError(_)
            | Self::InternalStorage(_)
            | Self::StorageError(_)
            | Self::MultipartError(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn error_response(&self) -> HttpResponse {
        let mut builder = HttpResponse::build(self.status_code());
        if matches!(self, Self::TooManyRequests) {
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
    use crate::{engineering::EngineeringError, NGError};
    use actix_web::body::MessageBody;
    use ng_gateway_runtime::admission::{
        blocking::BlockingWork, future::AdmittedFuture, output::OutputOwner, ByteBudget,
    };
    use std::{cell::Cell, task::Context};

    #[derive(Debug)]
    struct TestOutput(ByteBudget);
    impl OutputOwner for TestOutput {
        fn check_output(&self) -> io::Result<()> {
            Ok(())
        }
        fn poll_output(&self, _: &mut Context<'_>) -> io::Result<()> {
            Ok(())
        }
        fn allocation_budget(&self) -> &ByteBudget {
            &self.0
        }
        fn spawn_blocking(
            &self,
            _: BlockingWork,
        ) -> io::Result<AdmittedFuture<'static, io::Result<()>>> {
            Err(io::ErrorKind::Unsupported.into())
        }
        fn cancel_output(&self) {}
    }
    fn output() -> io::Result<(ByteBudget, Output)> {
        let budget = ByteBudget::try_new(64 * 1024 * 1024)?;
        let owner = Output::new(TestOutput(budget.clone()))?;
        Ok((budget, owner))
    }

    #[test]
    fn engineering_resource_failure_is_http_429_with_retry_and_invalid_input_is_422(
    ) -> io::Result<()> {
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

    #[tokio::test]
    async fn admitted_error_wire_preserves_status_headers_escaping_and_body_alias_lifetime(
    ) -> io::Result<()> {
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
                .map_err(|_| io::ErrorKind::Other)?;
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
    ) -> io::Result<()> {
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
            .ok_or(io::ErrorKind::Other)?;
        let response = json_response(owner.clone(), &mut HttpResponse::Ok(), &Observed(&calls));
        assert!(matches!(response, Err(error) if error.kind() == io::ErrorKind::OutOfMemory));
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
}
