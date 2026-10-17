use crate::{storage::StorageError, NGError};
use actix_web::{HttpResponse, ResponseError};
use serde_json::json;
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
            NGError::ConfigurationConflict(message) => WebError::Conflict(message),
            NGError::ConfigurationError(message) => WebError::UnprocessableEntity(message),
            NGError::ServiceUnavailable => WebError::ServiceUnavailable,
            NGError::ResourceExhausted(_) => WebError::ServiceUnavailable,
            NGError::StorageError(StorageError::EntityNotFound(msg)) => WebError::NotFound(msg),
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

impl ResponseError for WebError {
    fn error_response(&self) -> HttpResponse {
        let mut body = json!({
            "message": self.to_string()
        });
        match self {
            WebError::RequestTimeout => HttpResponse::RequestTimeout().json(body),
            WebError::TooManyRequests => HttpResponse::TooManyRequests()
                .insert_header(("Retry-After", "1"))
                .json(body),
            WebError::PayloadTooLarge => HttpResponse::PayloadTooLarge().json(body),
            WebError::Conflict(_) => {
                body["error"] = json!("Conflict");
                HttpResponse::Conflict().json(body)
            }
            WebError::ServiceUnavailable => {
                body["error"] = json!("Service Unavailable");
                HttpResponse::ServiceUnavailable().json(body)
            }
            WebError::Unauthorized => {
                body["error"] = json!("Unauthorized");
                HttpResponse::Unauthorized().json(body)
            }
            WebError::BadRequest(_) => {
                body["error"] = json!("Bad Request");
                HttpResponse::BadRequest().json(body)
            }
            WebError::NotFound(_) => {
                body["error"] = json!("Not Found");
                HttpResponse::NotFound().json(body)
            }
            WebError::Forbidden(_) => {
                body["error"] = json!("Forbidden");
                HttpResponse::Forbidden().json(body)
            }
            WebError::UnprocessableEntity(_) => {
                body["error"] = json!("Unprocessable Entity");
                HttpResponse::UnprocessableEntity().json(body)
            }
            WebError::InternalError(_) => {
                body["error"] = json!("Internal Server Error");
                HttpResponse::InternalServerError().json(body)
            }
            WebError::StorageError(_) => {
                body["error"] = json!("Storage Error");
                HttpResponse::InternalServerError().json(body)
            }
            WebError::MultipartError(msg) => {
                body["error"] = json!("Multipart Error");
                body["message"] = json!(msg);
                HttpResponse::InternalServerError().json(body)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::WebError;
    use crate::{engineering::EngineeringError, NGError};
    use actix_web::ResponseError;

    #[test]
    fn engineering_resource_failure_is_http_429_with_retry_and_invalid_input_is_422() {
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
    }
}
