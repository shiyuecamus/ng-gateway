//! Receive configured topology into the original management request.

use crate::{
    ingress::decode::{Failure, Scope},
    response::{error::WebError, WebResult},
};
use ng_gateway_domain::{
    enums::common::EntityType,
    error::storage::StorageError,
    json_bound::value_bound_from_slice,
    lifecycle::ApplicationReadiness,
    ports::topology::{
        DeviceRead, DeviceRows, PointRead, PointRows, TopologyJsonError, TopologyReadError,
        TopologyReader,
    },
    web::input::{InputRetention, RequestInput},
};
use ng_gateway_models::change::NullablePatch;
use ng_gateway_runtime::{admission::ByteBudget, allocation::Shared};
use serde_json::Value;
use std::sync::Arc;

pub(super) fn nullable_update<T>(patch: NullablePatch<T>) -> Option<Option<T>> {
    match patch {
        NullablePatch::Keep => None,
        NullablePatch::Set(value) => Some(Some(value)),
        NullablePatch::Clear => Some(None),
    }
}

pub(crate) struct TopologyReads {
    reader: Arc<dyn TopologyReader>,
    readiness: Shared<dyn ApplicationReadiness>,
}

impl TopologyReads {
    pub(crate) fn new(
        reader: Arc<dyn TopologyReader>,
        readiness: Shared<dyn ApplicationReadiness>,
    ) -> Self {
        Self { reader, readiness }
    }

    pub(super) fn reader(&self) -> Result<&dyn TopologyReader, StorageError> {
        if self.readiness.is_ready() {
            Ok(self.reader.as_ref())
        } else {
            Err(StorageError::StorageUnavailable)
        }
    }

    pub(super) async fn devices<T>(
        &self,
        request: RequestInput<DeviceRead>,
        render: impl Fn(&dyn DeviceRows, RequestInput<()>) -> RequestInput<WebResult<T>>,
    ) -> RequestInput<WebResult<T>> {
        let reader = match self.reader() {
            Ok(reader) => reader,
            Err(error) => return request.map(|_| Err(error.into())),
        };
        let parts = request.into_parts();
        let retention = parts.retention;
        let mut response = None;
        let selection = reader
            .read_devices(parts.value, &retention, &mut |rows| {
                response = Some(render(rows, retention.clone().wrap(())));
            })
            .await;
        selected(selection, response, retention, EntityType::Device)
    }

    pub(super) async fn points<T>(
        &self,
        request: RequestInput<PointRead>,
        render: impl Fn(&dyn PointRows, RequestInput<()>) -> RequestInput<WebResult<T>>,
    ) -> RequestInput<WebResult<T>> {
        let reader = match self.reader() {
            Ok(reader) => reader,
            Err(error) => return request.map(|_| Err(error.into())),
        };
        let parts = request.into_parts();
        let retention = parts.retention;
        let mut response = None;
        let selection = reader
            .read_points(parts.value, &retention, &mut |rows| {
                response = Some(render(rows, retention.clone().wrap(())));
            })
            .await;
        selected(selection, response, retention, EntityType::Point)
    }
}

fn selected<T>(
    selection: Result<bool, TopologyReadError>,
    response: Option<RequestInput<WebResult<T>>>,
    retention: InputRetention,
    entity: EntityType,
) -> RequestInput<WebResult<T>> {
    match selection {
        Ok(true) => {
            response.unwrap_or_else(|| retention.wrap(Err(StorageError::StorageUnavailable.into())))
        }
        Ok(false) => retention.wrap(Err(WebError::NotFound(entity.to_string()))),
        Err(error) => retention.wrap(Err(failure(error))),
    }
}

pub(super) fn failure(error: TopologyReadError) -> WebError {
    match error {
        TopologyReadError::Storage(error) => error.into(),
        TopologyReadError::Capacity => WebError::TooManyRequests,
        TopologyReadError::PageCount(error) => WebError::InternalError(error.message().into()),
    }
}

pub(super) fn driver_config(
    bytes: &[u8],
    original: &ByteBudget,
    scope: &mut Scope,
) -> Result<Value, TopologyJsonError> {
    let work = bytes
        .len()
        .checked_mul(10)
        .and_then(|value| value.checked_add(4096))
        .ok_or(TopologyJsonError::Capacity)?;
    let _working = original.reserve(work).ok_or(TopologyJsonError::Capacity)?;
    let bound = value_bound_from_slice(bytes, 0)?;
    scope
        .reserve::<Failure>(bound.peak)
        .map_err(|_| TopologyJsonError::Capacity)?;
    let value = serde_json::from_slice(bytes)?;
    scope
        .release::<Failure>(bound.peak - bound.retained)
        .map_err(|_| TopologyJsonError::Capacity)?;
    Ok(value)
}
