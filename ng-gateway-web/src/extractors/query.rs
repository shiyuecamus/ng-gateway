//! Original-domain text admission for the closed management query DTO surface.
//!
//! Native Serde and validator implementations remain the grammar and validation
//! authority. The bound covers their transient input-derived text before entry;
//! only successfully validated values release retired working credit.

pub(crate) mod bound;
use super::{native_text_failure::NativeTextFailure, validation_failure};
use crate::ingress::{input_error, RequestArrival};
use actix_web::{web, Error, HttpMessage, HttpRequest};
use ng_gateway_models::{
    domain::{
        action::ActionPageParams,
        app::{AppPageParams, DeleteAppRequest},
        app_sub::AppSubPageParams,
        channel::ChannelPageParams,
        common::SortParams,
        control_request::ControlIdentityQuery,
        device::DevicePageParams,
        driver::{DriverPageParams, TemplateQuery},
        plugin::PluginPageParams,
        point::PointPageParams,
        role::RolePageParams,
        user::UserPageParams,
    },
    web::input::RequestInput,
};
use ng_gateway_runtime::admission::ByteLease;
use serde::de::DeserializeOwned;
use std::io;
use validator::Validate;

/// Only these reviewed DTOs share the pinned native text bound in `bound`.
/// A new type requires reviewing its deserializers and validators first.
pub(crate) trait Parameters: DeserializeOwned + Validate {
    /// Select the proven native text bound owned by this closed query DTO.
    /// Existing DTOs retain their original byte-for-byte admission formula.
    fn text_peak(query_len: usize) -> io::Result<usize> {
        bound::text_peak(query_len)
    }

    /// Count actual final owned text, after all native temporary values retire.
    fn retained_bytes(&self) -> io::Result<usize>;
}

/// Preserve the native query/validation failure and its original storage lease.
pub(super) fn extract<T: Parameters>(request: &HttpRequest) -> Result<RequestInput<T>, Error> {
    let arrival = request
        .extensions()
        .get::<RequestArrival>()
        .cloned()
        .ok_or_else(|| input_error(io::ErrorKind::NotConnected.into()))?;
    let query = request.query_string();
    let original = arrival.business.allocation_budget().clone();
    RequestInput::new(arrival.business, || {
        let mut credit = ByteLease::new(original);
        let peak = T::text_peak(query.len())?;
        if !credit.grow(peak) {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        // No QueryConfig is installed on this closed management surface.
        // Calling the public parser retains every original flattened-field,
        // duplicate-key, numeric-adapter, enum and UTF-8 decoding decision.
        let result = web::Query::<T>::from_query(query)
            .map_err(Error::from)
            .and_then(|value| {
                let value = value.into_inner();
                value.validate().map_err(validation_failure)?;
                Ok(value)
            });
        if let Ok(value) = &result {
            let retained = value.retained_bytes()?;
            if !credit.shrink_to(retained) {
                // An implementation outside the reviewed bound must never be
                // published as admitted data. Drop its value before its lease.
                drop(result);
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        Ok((result, credit))
    })
    .map_err(input_error)?
    .transpose()
    .map_err(|error| NativeTextFailure::new(error).into())
}

/// Sum concrete String capacities without allocating an accounting collection.
fn capacities(values: &[Option<&String>]) -> io::Result<usize> {
    values.iter().try_fold(0usize, |total, value| {
        total
            .checked_add(value.map_or(0, String::capacity))
            .ok_or_else(|| io::ErrorKind::OutOfMemory.into())
    })
}

impl Parameters for RolePageParams {
    fn retained_bytes(&self) -> io::Result<usize> {
        capacities(&[self.name.as_ref(), self.code.as_ref()])
    }
}

impl Parameters for UserPageParams {
    fn retained_bytes(&self) -> io::Result<usize> {
        capacities(&[self.username.as_ref(), self.email.as_ref()])
    }
}

impl Parameters for ActionPageParams {
    fn retained_bytes(&self) -> io::Result<usize> {
        capacities(&[
            self.name.as_ref(),
            self.command.as_ref(),
            self.sort.sort_by.as_ref(),
        ])
    }
}

impl Parameters for ChannelPageParams {
    fn retained_bytes(&self) -> io::Result<usize> {
        capacities(&[self.name.as_ref(), self.sort.sort_by.as_ref()])
    }
}

impl Parameters for DevicePageParams {
    fn retained_bytes(&self) -> io::Result<usize> {
        capacities(&[
            self.device_name.as_ref(),
            self.device_type.as_ref(),
            self.sort.sort_by.as_ref(),
        ])
    }
}

impl Parameters for AppSubPageParams {
    fn retained_bytes(&self) -> io::Result<usize> {
        Ok(0)
    }
}

impl Parameters for DriverPageParams {
    fn retained_bytes(&self) -> io::Result<usize> {
        capacities(&[
            self.name.as_ref(),
            self.driver_type.as_ref(),
            self.version.as_ref(),
            self.sdk_version.as_ref(),
        ])
    }
}

impl Parameters for PluginPageParams {
    fn retained_bytes(&self) -> io::Result<usize> {
        capacities(&[
            self.name.as_ref(),
            self.plugin_type.as_ref(),
            self.version.as_ref(),
            self.sdk_version.as_ref(),
        ])
    }
}

impl Parameters for AppPageParams {
    fn retained_bytes(&self) -> io::Result<usize> {
        capacities(&[self.name.as_ref()])
    }
}

impl Parameters for PointPageParams {
    fn retained_bytes(&self) -> io::Result<usize> {
        capacities(&[
            self.name.as_ref(),
            self.key.as_ref(),
            self.sort.sort_by.as_ref(),
        ])
    }
}

impl Parameters for SortParams {
    fn retained_bytes(&self) -> io::Result<usize> {
        capacities(&[self.sort_by.as_ref()])
    }
}

impl Parameters for TemplateQuery {
    fn retained_bytes(&self) -> io::Result<usize> {
        capacities(&[self.locale.as_ref()])
    }
}

impl Parameters for DeleteAppRequest {
    fn retained_bytes(&self) -> io::Result<usize> {
        Ok(self.expected_revision.capacity())
    }
}

/// The original required String has the same native URL/storage classes as the
/// closed default bound. Its14-byte field name is shorter than expectedRevision;
/// no validation attributes or backend identity checks are introduced here.
impl Parameters for ControlIdentityQuery {
    fn retained_bytes(&self) -> io::Result<usize> {
        Ok(self.idempotency_key.capacity())
    }
}
