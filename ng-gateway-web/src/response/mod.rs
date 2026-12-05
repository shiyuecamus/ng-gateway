//! Final HTTP response rendering on the original Actix request owner.

pub(crate) mod engineering;
pub(crate) mod error;
pub(crate) mod handler;
mod owned;

use actix_web::{body::BoxBody, HttpRequest, HttpResponse, Responder};
use error::{json_response, output_failure, WebError};
use ng_gateway_runtime::admission::output::Output;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;

pub(crate) type WebResult<T, E = WebError> = Result<T, E>;

/// Response code
enum ResponseCode {
    /// Success
    Success = 0,
    /// Error
    Error = 500,
}

/// Standard response structure for all REST API endpoints
#[derive(Debug, Serialize, Deserialize)]
pub struct WebResponse<T> {
    /// Response code
    pub code: u16,
    /// Human-readable message describing the result
    pub message: Cow<'static, str>,
    /// Optional payload data (present on success, may be absent on errors)
    pub data: Option<T>,
}

impl<T> WebResponse<T> {
    /// Create a success response with data
    pub fn ok(data: T) -> Self {
        Self {
            code: ResponseCode::Success as u16,
            message: Cow::Borrowed("success"),
            data: Some(data),
        }
    }

    /// Create an empty success response.
    pub fn ok_empty() -> WebResponse<()> {
        WebResponse {
            code: ResponseCode::Success as u16,
            message: Cow::Borrowed("success"),
            data: None,
        }
    }

    /// Create an error response with message
    pub fn error(message: &str) -> Self {
        Self {
            code: ResponseCode::Error as u16,
            message: Cow::Owned(message.to_owned()),
            data: None,
        }
    }
}

/// Implement Responder for WebResponse<T> so it can be returned from actix-web handlers
impl<T> Responder for WebResponse<T>
where
    T: Serialize,
{
    type Body = BoxBody;

    fn respond_to(self, _req: &HttpRequest) -> HttpResponse<BoxBody> {
        match Output::current()
            .and_then(|owner| json_response(owner, &mut HttpResponse::Ok(), &self))
        {
            Ok(response) => response,
            Err(error) => output_failure(error),
        }
    }
}
