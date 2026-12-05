//! SDK-local extension storage using the owning app's C callbacks.

use super::{
    abi::{
        NgHostExtensionStore, NgOperationHandle, NgOperationKey, NgOperationRequest,
        NG_HOST_EXTENSION_EXECUTE, NG_STATUS_INVALID_BUFFER, NG_STATUS_RESOURCE_LIMIT,
        NG_STATUS_RESOURCE_RETIRED,
    },
    client::{Call, Controls, Expectation, Signal},
    operation::Retained,
    wire,
};
use crate::{
    admission::ByteBudget,
    error::{NorthwardError, NorthwardResult},
    northward::extension::ExtensionStore,
};
use serde_json::Value;

use ng_gateway_plugin_wire::extension::{ExtensionFailure, ExtensionReply, ExtensionRequest};
use std::{
    collections::HashMap,
    ffi::c_void,
    io::ErrorKind as StdErrorKind,
    num::NonZeroU64,
    sync::atomic::{AtomicU64, Ordering},
};

type Start = unsafe extern "C" fn(*mut c_void, NgOperationRequest, *mut NgOperationHandle) -> u32;

/// One app-scoped storage capability retained from the owning host.
pub struct NativeExtensionStore {
    endpoint: Retained,
    original: ByteBudget,
    generation: NonZeroU64,
    next_operation: AtomicU64,
    start: Start,
    acknowledge: Signal,
    controls: Controls,
}

impl NativeExtensionStore {
    /// Retain the installed app context before allowing native async storage operations.
    ///
    /// # Safety
    /// The host supplies its canonical live app capability and thread-safe callbacks.
    pub unsafe fn from_abi(
        raw: NgHostExtensionStore,
        original: &ByteBudget,
    ) -> NorthwardResult<Self> {
        let (Some(generation), Some(start), Some(cancel), Some(acknowledge), Some(release)) = (
            NonZeroU64::new(raw.generation),
            raw.start,
            raw.cancel,
            raw.acknowledge,
            raw.release,
        ) else {
            return Err(transport_error(NG_STATUS_INVALID_BUFFER));
        };
        // SAFETY: The caller discloses the original scoped store for a synchronous retain.
        let endpoint = unsafe { Retained::open(raw.owner) }.map_err(transport_error)?;
        Ok(Self {
            endpoint,
            original: original.clone(),
            generation,
            next_operation: AtomicU64::new(1),
            start,
            acknowledge,
            controls: Controls { cancel, release },
        })
    }

    async fn request(
        &self,
        request: ExtensionRequest<&str, Value, &[&str]>,
    ) -> NorthwardResult<ExtensionReply> {
        let call = self.dispatch(request)?;
        let body = call
            .payload()
            .await
            .map_err(transport_error)?
            .ok_or_else(|| transport_error(NG_STATUS_INVALID_BUFFER))?;
        let reply: Result<ExtensionReply, ExtensionFailure> = serde_json::from_slice(&body)
            .map_err(|error| NorthwardError::DeserializationError {
                reason: error.to_string(),
            })?;
        let value = reply.map_err(NorthwardError::from)?;
        call.confirm_consumption(self.acknowledge)
            .map_err(transport_error)?;
        Ok(value)
    }

    fn dispatch(&self, request: ExtensionRequest<&str, Value, &[&str]>) -> NorthwardResult<Call> {
        let key = NgOperationKey {
            id: self
                .next_operation
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                .map_err(|_| transport_error(NG_STATUS_RESOURCE_LIMIT))?,
            generation: self.generation.get(),
        };
        let bytes = wire::json(&self.original, &request).map_err(|error| match error.kind() {
            StdErrorKind::OutOfMemory => transport_error(NG_STATUS_RESOURCE_LIMIT),
            _ => NorthwardError::SerializationError {
                reason: error.to_string(),
            },
        })?;
        Call::dispatch(
            &self.original,
            key,
            NG_HOST_EXTENSION_EXECUTE,
            bytes,
            self.controls,
            Expectation::Payload,
            |request, output| {
                // SAFETY: The original app capability and both request contexts are retained.
                unsafe { (self.start)(self.endpoint.context(), request, output) }
            },
        )
        .map_err(transport_error)
    }
}

#[async_trait::async_trait]
impl ExtensionStore for NativeExtensionStore {
    async fn delete(&self, key: &str) -> NorthwardResult<bool> {
        match self.request(ExtensionRequest::Delete { key }).await? {
            ExtensionReply::Bool(value) => Ok(value),
            _ => Err(transport_error(NG_STATUS_INVALID_BUFFER)),
        }
    }

    async fn delete_many(&self, keys: &[&str]) -> NorthwardResult<u64> {
        match self.request(ExtensionRequest::DeleteMany { keys }).await? {
            ExtensionReply::Deleted(count) => Ok(count),
            _ => Err(transport_error(NG_STATUS_INVALID_BUFFER)),
        }
    }

    async fn exists(&self, key: &str) -> NorthwardResult<bool> {
        match self.request(ExtensionRequest::Exists { key }).await? {
            ExtensionReply::Bool(value) => Ok(value),
            _ => Err(transport_error(NG_STATUS_INVALID_BUFFER)),
        }
    }

    async fn keys(&self) -> NorthwardResult<Vec<String>> {
        match self.request(ExtensionRequest::Keys).await? {
            ExtensionReply::Keys(keys) => Ok(keys),
            _ => Err(transport_error(NG_STATUS_INVALID_BUFFER)),
        }
    }

    async fn clear(&self) -> NorthwardResult<u64> {
        match self.request(ExtensionRequest::Clear).await? {
            ExtensionReply::Cleared(count) => Ok(count),
            _ => Err(transport_error(NG_STATUS_INVALID_BUFFER)),
        }
    }

    async fn len(&self) -> NorthwardResult<usize> {
        match self.request(ExtensionRequest::Len).await? {
            ExtensionReply::Length(count) => {
                usize::try_from(count).map_err(|_| transport_error(NG_STATUS_RESOURCE_LIMIT))
            }
            _ => Err(transport_error(NG_STATUS_INVALID_BUFFER)),
        }
    }

    async fn get_raw(&self, key: &str) -> NorthwardResult<Option<Value>> {
        match self.request(ExtensionRequest::GetRaw { key }).await? {
            ExtensionReply::Missing => Ok(None),
            ExtensionReply::Value(value) => Ok(Some(value)),
            _ => Err(transport_error(NG_STATUS_INVALID_BUFFER)),
        }
    }

    async fn set_raw(&self, key: &str, value: Value) -> NorthwardResult<()> {
        match self
            .request(ExtensionRequest::SetRaw { key, value })
            .await?
        {
            ExtensionReply::Unit => Ok(()),
            _ => Err(transport_error(NG_STATUS_INVALID_BUFFER)),
        }
    }

    async fn get_many_raw(&self, keys: &[&str]) -> NorthwardResult<HashMap<String, Value>> {
        match self.request(ExtensionRequest::GetManyRaw { keys }).await? {
            ExtensionReply::Map(values) => Ok(values),
            _ => Err(transport_error(NG_STATUS_INVALID_BUFFER)),
        }
    }
}

fn transport_error(status: u32) -> NorthwardError {
    match status {
        NG_STATUS_RESOURCE_RETIRED => NorthwardError::NotConnected,
        NG_STATUS_RESOURCE_LIMIT => NorthwardError::ResourceExhausted {
            resource: "native extension storage transport".into(),
        },
        status => NorthwardError::RuntimeError {
            reason: format!("Host extension storage transport returned status {status}"),
        },
    }
}

impl From<ExtensionFailure> for NorthwardError {
    fn from(error: ExtensionFailure) -> Self {
        match error {
            ExtensionFailure::NotConnected => Self::NotConnected,
            ExtensionFailure::Configuration { message } => Self::ConfigurationError { message },
            ExtensionFailure::Resource { resource } => Self::ResourceExhausted { resource },
            ExtensionFailure::Runtime { reason } => Self::RuntimeError { reason },
            ExtensionFailure::Serialization { reason } => Self::SerializationError { reason },
            ExtensionFailure::Storage { reason } => Self::StorageError { reason },
            ExtensionFailure::Timeout {
                timeout_ms,
                operation,
            } => Self::Timeout {
                timeout_ms,
                operation,
            },
        }
    }
}

impl From<NorthwardError> for ExtensionFailure {
    fn from(error: NorthwardError) -> Self {
        match error {
            NorthwardError::NotConnected => Self::NotConnected,
            NorthwardError::ConfigurationError { message } => Self::Configuration { message },
            NorthwardError::ResourceExhausted { resource } => Self::Resource { resource },
            NorthwardError::RuntimeError { reason } => Self::Runtime { reason },
            NorthwardError::SerializationError { reason } => Self::Serialization { reason },
            NorthwardError::StorageError { reason } => Self::Storage { reason },
            NorthwardError::Timeout {
                timeout_ms,
                operation,
            } => Self::Timeout {
                timeout_ms,
                operation,
            },
            other => Self::Runtime {
                reason: other.to_string(),
            },
        }
    }
}
