//! Request parsing and validation owned at the HTTP boundary.

mod native_text_failure;
mod path;
pub(crate) mod query;

use crate::{
    extractors::{path::Parameters, query::Parameters as QueryParameters},
    ingress::{decode::Decode, RequestJson},
};
use actix_web::{dev::Payload, error::ErrorBadRequest, Error, FromRequest, HttpRequest};
use futures_util::{future::Map, FutureExt};
use ng_gateway_domain::web::input::RequestInput;
use std::{
    future::{ready, Ready},
    ops::Deref,
};
use validator::{Validate, ValidationErrors, ValidationErrorsKind};

/// Validation diagnostics contain field paths and codes, never input values or params.
fn validation_failure(errors: ValidationErrors) -> Error {
    let mut fields = Vec::new();
    for (field, kind) in errors.errors() {
        let code = match kind {
            ValidationErrorsKind::Field(values) => values
                .first()
                .map(|error| error.code.as_ref())
                .unwrap_or("invalid"),
            ValidationErrorsKind::Struct(_) => "invalid_nested_object",
            ValidationErrorsKind::List(_) => "invalid_list_item",
        };
        fields.push(format!("{field}:{code}"));
    }
    fields.sort_unstable();
    ErrorBadRequest(format!("Request validation failed: {}", fields.join(", ")))
}

/// JSON payload after configured Actix parsing and domain validation.
pub(crate) struct ValidatedJson<T>(RequestInput<T>);

impl<T> ValidatedJson<T> {
    /// Transfer the already validated input to the application.
    pub(crate) fn into_inner(self) -> RequestInput<T> {
        self.0
    }
}

impl<T> Deref for ValidatedJson<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: Decode + Validate> ValidatedJson<T> {
    fn validate_native(result: Result<RequestJson<T>, Error>) -> Result<Self, Error> {
        let value = result?.into_inner();
        value.validate().map_err(validation_failure)?;
        Ok(Self(value))
    }
}

impl<T: Decode + Validate + 'static> FromRequest for ValidatedJson<T> {
    type Error = Error;
    type Future = Map<
        <RequestJson<T> as FromRequest>::Future,
        fn(Result<RequestJson<T>, Error>) -> Result<Self, Error>,
    >;

    fn from_request(request: &HttpRequest, payload: &mut Payload) -> Self::Future {
        RequestJson::<T>::from_request(request, payload).map(Self::validate_native)
    }
}

/// Native path parameters and their original-domain text receipt.
pub(crate) struct ValidatedPath<T>(RequestInput<T>);

impl<T> ValidatedPath<T> {
    /// Move the native path value and its original receipt to the actual reader.
    pub(crate) fn into_inner(self) -> RequestInput<T> {
        self.0
    }
}

impl<T> Deref for ValidatedPath<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: Parameters + 'static> FromRequest for ValidatedPath<T> {
    type Error = Error;
    type Future = Ready<Result<Self, Error>>;

    fn from_request(request: &HttpRequest, payload: &mut Payload) -> Self::Future {
        ready(path::extract(request, payload).map(Self))
    }
}

/// Flat query parameters after native decoding and domain validation.
pub(crate) struct ValidatedQuery<T>(RequestInput<T>);

impl<T> ValidatedQuery<T> {
    /// Transfer the original input data and its receipt to the application.
    pub(crate) fn into_inner(self) -> RequestInput<T> {
        self.0
    }
}

impl<T> Deref for ValidatedQuery<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: QueryParameters + 'static> FromRequest for ValidatedQuery<T> {
    type Error = Error;
    type Future = Ready<Result<Self, Error>>;

    fn from_request(request: &HttpRequest, _: &mut Payload) -> Self::Future {
        ready(query::extract(request).map(Self))
    }
}

#[cfg(test)]
#[path = "../../tests/unit/ingress/mod.rs"]
mod ingress_tests;
