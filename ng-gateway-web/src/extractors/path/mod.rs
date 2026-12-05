//! Original-domain text admission for the existing native path receivers.
//!
//! The existing router match_info and Actix Path extractor remain authoritative.
//! No parser, normalizer, capture reconstruction or replacement counter is added.

use web::Path;
mod bound;

use super::{native_text_failure::NativeTextFailure, validation_failure};
use crate::ingress::{input_error, RequestArrival};
use actix_web::{dev::Payload, web, Error, FromRequest, HttpMessage, HttpRequest};
use ng_gateway_contracts::management::{
    action::ActionDetailRequest, channel::ChannelDetailRequest, control::ControlDetailRequest,
    device::DeviceDetailRequest, point::PointDetailRequest,
};
use ng_gateway_domain::{
    domain::{common::PathId, driver::PathEntityId},
    web::input::RequestInput,
};
use ng_gateway_models::control::binding::PhysicalAuthorityId;
use ng_gateway_runtime::admission::ByteLease;
use serde::de::DeserializeOwned;
use std::io::{ErrorKind as StdErrorKind, Result as StdResult};
use validator::{Validate, ValidationErrors};

/// Only these reviewed native DTOs and scalars select their proven text bound.
pub(super) trait Parameters: DeserializeOwned {
    /// Preserve each existing DTO's native validation after native path decoding.
    fn validate_native(&self) -> Result<(), ValidationErrors>;
    /// Select only the proven text bound for this concrete native receiver.
    fn text_peak(request: &HttpRequest) -> StdResult<usize> {
        bound::text_peak(request)
    }

    /// Count actual final owned text after native temporary values have retired.
    fn retained_bytes(&self) -> usize;
}

impl Parameters for PathId {
    fn validate_native(&self) -> Result<(), ValidationErrors> {
        Validate::validate(self)
    }
    fn retained_bytes(&self) -> usize {
        0
    }
}

impl Parameters for ActionDetailRequest {
    fn validate_native(&self) -> Result<(), ValidationErrors> {
        Validate::validate(self)
    }
    fn retained_bytes(&self) -> usize {
        0
    }
}

impl Parameters for ChannelDetailRequest {
    fn validate_native(&self) -> Result<(), ValidationErrors> {
        Validate::validate(self)
    }
    fn retained_bytes(&self) -> usize {
        0
    }
}

impl Parameters for DeviceDetailRequest {
    fn validate_native(&self) -> Result<(), ValidationErrors> {
        Validate::validate(self)
    }
    fn retained_bytes(&self) -> usize {
        0
    }
}

impl Parameters for PointDetailRequest {
    fn validate_native(&self) -> Result<(), ValidationErrors> {
        Validate::validate(self)
    }
    fn retained_bytes(&self) -> usize {
        0
    }
}

impl Parameters for PathEntityId {
    fn validate_native(&self) -> Result<(), ValidationErrors> {
        Validate::validate(self)
    }
    fn retained_bytes(&self) -> usize {
        self.entity.capacity()
    }
}

/// A plain UUID keeps native scalar cardinality and accepts nil, as the old route did.
impl Parameters for ControlDetailRequest {
    fn validate_native(&self) -> Result<(), ValidationErrors> {
        Ok(())
    }
    fn text_peak(request: &HttpRequest) -> StdResult<usize> {
        bound::uuid_text_peak(request)
    }
    fn retained_bytes(&self) -> usize {
        0
    }
}

/// Native serde first decodes Uuid, then rejects nil through the existing TryFrom.
/// Its fixed binding diagnostic is shorter than the existing UUID diagnostic bound.
impl Parameters for PhysicalAuthorityId {
    fn validate_native(&self) -> Result<(), ValidationErrors> {
        Ok(())
    }
    fn text_peak(request: &HttpRequest) -> StdResult<usize> {
        bound::uuid_text_peak(request)
    }
    fn retained_bytes(&self) -> usize {
        0
    }
}

/// Preserve the scalar's native sign, range and cardinality, including zero/negative IDs.
/// The original bound already covers i32 diagnostics and one-capture cardinality.
impl Parameters for i32 {
    fn validate_native(&self) -> Result<(), ValidationErrors> {
        Ok(())
    }
    fn retained_bytes(&self) -> usize {
        0
    }
}

/// Admit text before native extraction; retain original errors without changing 404.
pub(super) fn extract<T: Parameters>(
    request: &HttpRequest,
    payload: &mut Payload,
) -> Result<RequestInput<T>, Error> {
    let arrival = request
        .extensions()
        .get::<RequestArrival>()
        .cloned()
        .ok_or_else(|| input_error(StdErrorKind::NotConnected.into()))?;
    let original = arrival.business.allocation_budget().clone();
    RequestInput::new(arrival.business, || {
        let mut credit = ByteLease::new(original);
        let peak = T::text_peak(request)?;
        if !credit.grow(peak) {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        // The pinned public Path::Future is actix_utils::future::Ready.
        // Its into_inner() consumes this freshly created, never-polled future.
        // Keep native capture decoding, field/error order and default 404 intact.
        let result = Path::<T>::from_request(request, payload)
            .into_inner()
            .and_then(|value| {
                let value = value.into_inner();
                value.validate_native().map_err(validation_failure)?;
                Ok(value)
            });
        if let Ok(value) = &result {
            let retained = value.retained_bytes();
            if !credit.shrink_to(retained) {
                drop(result);
                return Err(StdErrorKind::InvalidData.into());
            }
        }
        Ok((result, credit))
    })
    .map_err(input_error)?
    .transpose()
    .map_err(|error| NativeTextFailure::new(error).into())
}
