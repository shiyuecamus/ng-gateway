//! Preserve native query/path plaintext errors with original-domain output.
//!
//! Pinned Actix 4.17 QueryPayloadError, the native Path extractor's default
//! ErrorNotFound, and validation_failure's ErrorBadRequest all render Display
//! as UTF-8 plain text with no newline. Delegate their actual status, including
//! Path's default 404. No custom PathConfig/QueryConfig handler is installed on
//! this closed management surface; custom response bodies are not generalized.

use crate::response::error::output_failure;
use actix_web::{
    body::BoxBody,
    http::{header, StatusCode},
    Error, HttpResponse, ResponseError,
};
use bytes::Bytes;
use header::HeaderValue;
use ng_gateway_domain::web::input::RequestInput;
use ng_gateway_runtime::admission::output::Buffer as OutputBuffer;
use std::{
    fmt::{Debug, Display, Formatter, Result as FmtResult},
    io::{Result as StdResult, Write as _},
};

/// Retain the original decoder/validation text receipt with the actual error.
/// RequestInput destroys its native error before releasing its shared credit.
pub(super) struct NativeTextFailure(RequestInput<Error>);

impl NativeTextFailure {
    /// Accept only the closed native query/path errors or validation_failure's result.
    /// The caller must have admitted their text peak before decoding/validation.
    /// On this error branch, keep the conservative peak until the error retires;
    /// no private native-error storage inspection or shared-credit shrink occurs.
    pub(super) fn new(input: RequestInput<Error>) -> Self {
        Self(input)
    }

    fn render(&self) -> StdResult<HttpResponse> {
        // capture_arrival established this origin before extraction. Its public
        // output adapter retains the original process domain and HTTP deadline.
        let output = self.0.origin().output_owner()?;
        let mut bytes = OutputBuffer::new(output.clone())?;

        // Native Error Display delegates to the existing query/path error or String.
        // Write directly: no to_string(), native error_response(), or raw body
        // intermediate. OutputBuffer admits replacement capacity before copying.
        write!(&mut bytes, "{}", *self.0)?;

        // This is the real wire copy's owner. When the Actix Error/response head
        // retires, its input text may retire too; body clones/slices still retain
        // OutputBuffer's independent actual backing credit until their last drop.
        let bytes = Bytes::from_owner(bytes);
        let body = BoxBody::try_new(bytes, output.allocation_budget())?;
        let mut response = HttpResponse::with_body(self.status_code(), body);
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        response.head_mut().output_owner = Some(output);
        Ok(response)
    }
}

impl Debug for NativeTextFailure {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        // Avoid adding a second diagnostic channel containing native input text.
        output
            .debug_struct("NativeTextFailure")
            .finish_non_exhaustive()
    }
}

impl Display for NativeTextFailure {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        Display::fmt(&*self.0, output)
    }
}

impl ResponseError for NativeTextFailure {
    fn status_code(&self) -> StatusCode {
        self.0.as_response_error().status_code()
    }

    fn error_response(&self) -> HttpResponse {
        match self.render() {
            Ok(response) => response,
            Err(error) => output_failure(error),
        }
    }
}
