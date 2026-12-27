//! Text admission for the closed management query DTO surface.
//!
//! Native Serde and validator implementations remain the grammar and validation
//! authority. The bound covers their transient input-derived text before entry;
//! only successfully validated values release retired working credit.

use web::Query;
pub(crate) mod bound;
use super::{native_text_failure::NativeTextFailure, validation_failure};
use crate::{
    ingress::{input_error, RequestArrival},
    response::{error::WebError, WebResult},
};
use actix_web::{web, Error, HttpMessage, HttpRequest};
use ng_gateway_contracts::management::{
    action::{ActionListRequest, ActionPageRequest},
    app::{AppDeleteRequest, AppPageRequest},
    app_sub::AppSubPageRequest,
    channel::{ChannelListRequest, ChannelPageRequest},
    commissioning::EditQuery,
    control::ControlByKeyRequest,
    device::{DeviceListRequest, DevicePageRequest},
    device_directory::DeviceDirectoryRequest,
    driver::DriverPageRequest,
    plugin::PluginPageRequest,
    point::PointPageRequest,
    query::{PageQueryError, SortDirection},
    role::RolePageRequest,
    user::UserPageRequest,
};
use ng_gateway_domain::{
    domain::{
        common::{SortOrder, SortParams},
        driver::TemplateQuery,
    },
    web::input::RequestInput,
};
use ng_gateway_models::query::PageWindow;
use ng_gateway_runtime::admission::{ByteLease, DataLease};
use serde::de::DeserializeOwned;
use std::io::{ErrorKind as StdErrorKind, Result as StdResult};
use validator::Validate;

/// Only these reviewed DTOs share the pinned native text bound in `bound`.
/// A new type requires reviewing its deserializers and validators first.
pub(crate) trait Parameters: DeserializeOwned + Validate {
    /// Select the proven native text bound owned by this closed query DTO.
    /// Existing DTOs retain their original byte-for-byte admission formula.
    fn text_peak(query_len: usize) -> StdResult<usize> {
        bound::text_peak(query_len)
    }

    /// Count actual final owned text, after all native temporary values retire.
    fn retained_bytes(&self) -> StdResult<usize>;
}

/// Preserve the native query/validation failure and its original storage lease.
pub(super) fn extract<T: Parameters>(request: &HttpRequest) -> Result<RequestInput<T>, Error> {
    let arrival = request
        .extensions()
        .get::<RequestArrival>()
        .cloned()
        .ok_or_else(|| input_error(StdErrorKind::NotConnected.into()))?;
    let query = request.query_string();
    let original = arrival.business.allocation_budget().clone();
    RequestInput::new(arrival.business, || {
        let mut credit = ByteLease::new(original);
        let peak = T::text_peak(query.len())?;
        if !credit.grow(peak) {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        // No QueryConfig is installed on this closed management surface.
        // Calling the public parser retains every original flattened-field,
        // duplicate-key, numeric-adapter, enum and UTF-8 decoding decision.
        let result = Query::<T>::from_query(query)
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
                return Err(StdErrorKind::InvalidData.into());
            }
        }
        Ok((result, credit))
    })
    .map_err(input_error)?
    .transpose()
    .map_err(|error| NativeTextFailure::new(error).into())
}

/// Sum concrete String capacities without allocating an accounting collection.
fn capacities(values: &[Option<&String>]) -> StdResult<usize> {
    values.iter().try_fold(0usize, |total, value| {
        total
            .checked_add(value.map_or(0, String::capacity))
            .ok_or_else(|| StdErrorKind::OutOfMemory.into())
    })
}

impl Parameters for RolePageRequest {
    fn text_peak(query_len: usize) -> StdResult<usize> {
        bound::strict_fields_text_peak(
            query_len,
            &[
                "name",
                "code",
                "status",
                "page",
                "page_size",
                "start_time",
                "end_time",
            ],
        )
    }

    fn retained_bytes(&self) -> StdResult<usize> {
        capacities(&[
            self.name.as_ref(),
            self.code.as_ref(),
            self.page.as_ref(),
            self.page_size.as_ref(),
        ])
    }
}

/// Convert a decoded paging failure while retaining its diagnostic in the request lease.
pub(crate) fn page_window(
    result: Result<PageWindow, PageQueryError>,
    receiving: &DataLease,
) -> WebResult<PageWindow> {
    result.map_err(|error| {
        let (message, failure): (_, fn(String) -> WebError) = match error {
            PageQueryError::Syntax => (PageQueryError::SYNTAX_MESSAGE, WebError::BadRequest),
            PageQueryError::Range(range) => (range.message(), WebError::UnprocessableEntity),
        };
        receiving
            .grow(message.len())
            .map_or(WebError::TooManyRequests, |()| failure(message.to_owned()))
    })
}

/// Move the management sort fields into the repository's sort selection.
pub(crate) fn page_sort(sort_by: Option<String>, direction: Option<SortDirection>) -> SortParams {
    SortParams {
        sort_by,
        sort_order: direction.map(|direction| match direction {
            SortDirection::Asc => SortOrder::Asc,
            SortDirection::Desc => SortOrder::Desc,
        }),
    }
}

impl Parameters for UserPageRequest {
    fn text_peak(query_len: usize) -> StdResult<usize> {
        bound::strict_fields_text_peak(
            query_len,
            &[
                "username",
                "email",
                "status",
                "page",
                "page_size",
                "start_time",
                "end_time",
            ],
        )
    }

    fn retained_bytes(&self) -> StdResult<usize> {
        capacities(&[
            self.username.as_ref(),
            self.email.as_ref(),
            self.page.as_ref(),
            self.page_size.as_ref(),
        ])
    }
}

impl Parameters for ActionPageRequest {
    fn text_peak(query_len: usize) -> StdResult<usize> {
        bound::strict_fields_text_peak(
            query_len,
            &[
                "name",
                "command",
                "device_id",
                "page",
                "page_size",
                "sort_by",
                "sort_order",
            ],
        )
    }

    fn retained_bytes(&self) -> StdResult<usize> {
        capacities(&[
            self.name.as_ref(),
            self.command.as_ref(),
            self.sort_by.as_ref(),
            self.page.as_ref(),
            self.page_size.as_ref(),
        ])
    }
}

impl Parameters for ChannelPageRequest {
    fn text_peak(query_len: usize) -> StdResult<usize> {
        bound::strict_fields_text_peak(
            query_len,
            &[
                "name",
                "status",
                "page",
                "page_size",
                "sort_by",
                "sort_order",
            ],
        )
    }

    fn retained_bytes(&self) -> StdResult<usize> {
        capacities(&[
            self.name.as_ref(),
            self.page.as_ref(),
            self.page_size.as_ref(),
            self.sort_by.as_ref(),
        ])
    }
}

impl Parameters for ActionListRequest {
    fn text_peak(query_len: usize) -> StdResult<usize> {
        bound::strict_fields_text_peak(query_len, &["sort_by", "sort_order"])
    }
    fn retained_bytes(&self) -> StdResult<usize> {
        capacities(&[self.sort_by.as_ref()])
    }
}

impl Parameters for ChannelListRequest {
    fn text_peak(query_len: usize) -> StdResult<usize> {
        bound::strict_fields_text_peak(query_len, &["sort_by", "sort_order"])
    }
    fn retained_bytes(&self) -> StdResult<usize> {
        capacities(&[self.sort_by.as_ref()])
    }
}

impl Parameters for DeviceDirectoryRequest {
    fn text_peak(query_len: usize) -> StdResult<usize> {
        bound::strict_fields_text_peak(query_len, &["channel_id", "after_id", "page_size"])
    }
    fn retained_bytes(&self) -> StdResult<usize> {
        Ok(0)
    }
}

impl Parameters for DeviceListRequest {
    fn text_peak(query_len: usize) -> StdResult<usize> {
        bound::strict_fields_text_peak(query_len, &["sort_by", "sort_order"])
    }
    fn retained_bytes(&self) -> StdResult<usize> {
        capacities(&[self.sort_by.as_ref()])
    }
}

impl Parameters for DevicePageRequest {
    fn text_peak(query_len: usize) -> StdResult<usize> {
        bound::strict_fields_text_peak(
            query_len,
            &[
                "device_name",
                "device_type",
                "channel_id",
                "status",
                "page",
                "page_size",
                "sort_by",
                "sort_order",
            ],
        )
    }

    fn retained_bytes(&self) -> StdResult<usize> {
        capacities(&[
            self.device_name.as_ref(),
            self.device_type.as_ref(),
            self.sort_by.as_ref(),
            self.page.as_ref(),
            self.page_size.as_ref(),
        ])
    }
}

impl Parameters for AppSubPageRequest {
    fn text_peak(query_len: usize) -> StdResult<usize> {
        bound::strict_fields_text_peak(query_len, &["app_id", "page", "page_size"])
    }

    fn retained_bytes(&self) -> StdResult<usize> {
        capacities(&[self.page.as_ref(), self.page_size.as_ref()])
    }
}

impl Parameters for DriverPageRequest {
    fn text_peak(query_len: usize) -> StdResult<usize> {
        bound::artifact_page_text_peak(query_len, "driver_type")
    }

    fn retained_bytes(&self) -> StdResult<usize> {
        capacities(&[
            self.name.as_ref(),
            self.driver_type.as_ref(),
            self.version.as_ref(),
            self.sdk_version.as_ref(),
            self.page.as_ref(),
            self.page_size.as_ref(),
        ])
    }
}

impl Parameters for PluginPageRequest {
    fn text_peak(query_len: usize) -> StdResult<usize> {
        bound::artifact_page_text_peak(query_len, "plugin_type")
    }

    fn retained_bytes(&self) -> StdResult<usize> {
        capacities(&[
            self.name.as_ref(),
            self.plugin_type.as_ref(),
            self.version.as_ref(),
            self.sdk_version.as_ref(),
            self.page.as_ref(),
            self.page_size.as_ref(),
        ])
    }
}

impl Parameters for AppPageRequest {
    fn text_peak(query_len: usize) -> StdResult<usize> {
        bound::strict_fields_text_peak(
            query_len,
            &[
                "name",
                "plugin_id",
                "status",
                "page",
                "page_size",
                "start_time",
                "end_time",
            ],
        )
    }

    fn retained_bytes(&self) -> StdResult<usize> {
        capacities(&[
            self.name.as_ref(),
            self.page.as_ref(),
            self.page_size.as_ref(),
        ])
    }
}

impl Parameters for PointPageRequest {
    fn text_peak(query_len: usize) -> StdResult<usize> {
        bound::strict_fields_text_peak(
            query_len,
            &[
                "name",
                "key",
                "device_id",
                "type",
                "data_type",
                "access_mode",
                "page",
                "page_size",
                "sort_by",
                "sort_order",
            ],
        )
    }

    fn retained_bytes(&self) -> StdResult<usize> {
        capacities(&[
            self.name.as_ref(),
            self.key.as_ref(),
            self.sort_by.as_ref(),
            self.page.as_ref(),
            self.page_size.as_ref(),
        ])
    }
}

impl Parameters for SortParams {
    fn retained_bytes(&self) -> StdResult<usize> {
        capacities(&[self.sort_by.as_ref()])
    }
}

impl Parameters for TemplateQuery {
    fn retained_bytes(&self) -> StdResult<usize> {
        capacities(&[self.locale.as_ref()])
    }
}

impl Parameters for AppDeleteRequest {
    fn retained_bytes(&self) -> StdResult<usize> {
        Ok(self.expected_revision.capacity())
    }
}

/// The original required String has the same native URL/storage classes as the
/// closed default bound. Its field name is shorter than expected_revision;
/// no validation attributes or backend identity checks are introduced here.
impl Parameters for EditQuery {
    fn text_peak(query_len: usize) -> StdResult<usize> {
        // Strict field diagnostics and a UUID visitor. Only the expected set retains text.
        Ok(
            bound::strict_fields_text_peak(query_len, &["request_id", "expected"])?
                .max(bound::control_operation_text_peak(query_len)?),
        )
    }

    fn retained_bytes(&self) -> StdResult<usize> {
        Ok(self.expected.capacity())
    }
}

impl Parameters for ControlByKeyRequest {
    fn retained_bytes(&self) -> StdResult<usize> {
        Ok(self.idempotency_key.capacity())
    }
}
