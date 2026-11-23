use actix_web::{body::BoxBody, HttpResponse, Responder};
use ng_gateway_error::web::{json_response, output_failure};
use ng_gateway_runtime::admission::output::Output;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;

pub mod input;
mod response;

/// Response code
pub enum ResponseCode {
    /// Success
    Success = 0,
    /// Error
    Error = 500,
}

/// Prometheus text exposition payload.
///
/// # Notes
/// - This DTO is intentionally minimal and does NOT depend on the `prometheus` crate.
/// - It is used to expose `GET /metrics` without introducing crate dependency cycles.
#[derive(Debug, Clone)]
pub struct PrometheusTextPayload {
    /// HTTP content type for Prometheus text exposition format.
    pub content_type: String,
    /// Response body in Prometheus text exposition format.
    pub body: Vec<u8>,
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
    /// Create a new response with specified message and optional data
    pub fn new(code: ResponseCode, message: &str, data: Option<T>) -> Self {
        Self {
            code: code as u16,
            message: Cow::Owned(message.to_owned()),
            data,
        }
    }

    /// Create a success response with data
    pub fn ok(data: T) -> Self {
        Self {
            code: ResponseCode::Success as u16,
            message: Cow::Borrowed("success"),
            data: Some(data),
        }
    }

    /// Create a success response with message and data
    pub fn ok_with_message(message: &str, data: T) -> Self {
        Self {
            code: ResponseCode::Success as u16,
            message: Cow::Owned(message.to_owned()),
            data: Some(data),
        }
    }

    /// Create an empty success response (no data)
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

    fn respond_to(self, _req: &actix_web::HttpRequest) -> HttpResponse<BoxBody> {
        match Output::current()
            .and_then(|owner| json_response(owner, &mut HttpResponse::Ok(), &self))
        {
            Ok(response) => response,
            Err(error) => output_failure(error),
        }
    }
}
