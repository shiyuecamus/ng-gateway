//! Serve one app's actual extension store from its owning host runtime.

use crate::{budget::HostBudgetProvider, endpoint::Endpoint, wire};

use ng_gateway_plugin_wire::extension::{ExtensionFailure, ExtensionReply};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    admission::ByteBudget as SdkBudget,
    error::NorthwardResult,
    ffi::{
        abi::{
            NgHostExtensionStore, NgOperationHandle, NgOperationRequest, NG_HOST_EXTENSION_EXECUTE,
            NG_STATUS_CANCELLED, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE,
            NG_STATUS_RESOURCE_LIMIT, NG_STATUS_RESOURCE_RETIRED,
        },
        operation::{self, Acknowledgement, AcknowledgementMode, Reply},
    },
};
use std::{
    ffi::c_void,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    num::NonZeroU64,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr,
    sync::Arc,
    time::Instant,
};
use tokio::runtime::Handle;

struct Store {
    generation: NonZeroU64,
    runtime: Handle,
    original: ByteBudget,
    operations: SdkBudget,
    scoped: Arc<dyn ScopedStore>,
}

/// An installed host service decodes and admits requests with its original app policy.
#[async_trait::async_trait]
pub trait ScopedStore: Send + Sync {
    /// Execute the existing store operation and retain its original handoff receipt.
    async fn request(&self, input: &[u8], received: Instant) -> NorthwardResult<StoredReply>;
}

/// A successful database operation whose receipt follows the native reply handoff.
pub struct StoredReply {
    pub value: ExtensionReply,
    pub acknowledgement: Arc<dyn Acknowledgement>,
}

/// Retain the host-assigned store. The peer never supplies an application ID.
pub struct ExtensionStoreProvider {
    endpoint: Endpoint<Store>,
}

impl ExtensionStoreProvider {
    /// Install the existing scoped store before publishing callable services.
    pub fn new(
        runtime: Handle,
        original: &ByteBudget,
        generation: NonZeroU64,
        scoped: Arc<dyn ScopedStore>,
    ) -> StdResult<Self> {
        let operations = HostBudgetProvider::retained_sdk(original)?;
        let endpoint = Endpoint::new(original, || Store {
            generation,
            runtime,
            original: original.clone(),
            operations,
            scoped,
        })?;
        Ok(Self { endpoint })
    }

    /// Publish a borrowed capability for synchronous retention by the peer.
    pub fn callbacks(&self) -> NgHostExtensionStore {
        NgHostExtensionStore {
            owner: self.endpoint.callbacks(),
            generation: self.endpoint.value().generation.get(),
            start: Some(start),
            cancel: Some(operation::cancel),
            acknowledge: Some(operation::acknowledge),
            release: Some(operation::release),
        }
    }

    /// Close newly submitted work while existing actor requests keep their true owner.
    pub fn close(&self) {
        self.endpoint.close();
    }
}

unsafe extern "C" fn start(
    context: *mut c_void,
    request: NgOperationRequest,
    output: *mut NgOperationHandle,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: A native caller supplies this exclusive result for this dispatch.
    unsafe { output.write(ptr::null_mut()) };
    if request.operation != NG_HOST_EXTENSION_EXECUTE
        || request
            .input
            .objects
            .iter()
            .any(|object| !object.is_absent())
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The caller retains the exact installed store context through this synchronous call.
    let Some(state) = (unsafe { Endpoint::<Store>::accepting(context) }) else {
        return NG_STATUS_RESOURCE_RETIRED;
    };
    if request.key.generation != state.generation.get() {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    let received = Instant::now();
    let result = catch_unwind(AssertUnwindSafe(|| {
        let store = Arc::clone(&state.scoped);
        let budget = state.original.clone();
        // SAFETY: The worker retains both original request contexts before deferring.
        unsafe {
            operation::start(
                &state.runtime,
                &state.operations,
                request,
                output,
                AcknowledgementMode::AfterConsumption,
                move |input, cancel| async move {
                    // The actual actor observes an abandoned waiter. It still owns any SQL
                    // already started and keeps its original admission through that terminal.
                    let response = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Reply::status(NG_STATUS_CANCELLED),
                        response = store.request(input.bytes(), received) => response,
                    };
                    let (reply, acknowledgement) = match response {
                        Ok(stored) => (Ok(stored.value), Some(stored.acknowledgement)),
                        Err(error) => (Err(ExtensionFailure::from(error)), None),
                    };
                    match wire::json(&budget, &reply) {
                        Ok(bytes) => {
                            Reply::bytes(NG_STATUS_OK, bytes).with_acknowledgement(acknowledgement)
                        }
                        Err(error) if error.kind() == StdErrorKind::OutOfMemory => {
                            Reply::status(NG_STATUS_RESOURCE_LIMIT)
                        }
                        Err(_) => Reply::status(NG_STATUS_PLUGIN_FAILURE),
                    }
                },
            )
        }
    }));
    result.unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}
