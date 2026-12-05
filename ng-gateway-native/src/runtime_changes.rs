//! Publish only host-scoped topology and authorization notices.

use crate::{budget::HostBudgetProvider, endpoint::Endpoint};
use ng_gateway_runtime::{admission::ByteBudget, cancellation::Authority};
use ng_gateway_sdk::{
    admission::ByteBudget as SdkBudget,
    error::{NorthwardError, NorthwardResult},
    ffi::{
        abi::{
            NgByteSlice, NgHostRuntimeChanges, NgNativeObject, NgOperationHandle, NgOperationInput,
            NgOperationRequest, NgPointIds, NgRuntimeNotice, NgRuntimeSubscribe,
            NG_POINT_CHANGE_BATCH, NG_POINT_CHANGE_RESCAN, NG_SCOPE_ALL, NG_SCOPE_APP,
            NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE,
            NG_STATUS_RESOURCE_LIMIT, NG_STATUS_RESOURCE_RETIRED, NG_SUBSCRIBE_POINTS,
            NG_SUBSCRIBE_SCOPE,
        },
        operation::{self, AcknowledgementMode, Reply},
    },
    northward::runtime_api::{
        NorthwardRuntimeApi, PointChange, PointChanges, ScopeChange, ScopeChanges,
    },
};
use std::{
    ffi::c_void,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    num::NonZeroU64,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr,
    sync::Arc,
};
use tokio::runtime::Handle;

struct Installed {
    original: SdkBudget,
    runtime: Handle,
    generation: NonZeroU64,
    scoped: Arc<dyn ScopedRuntimeChanges>,
    stop: Authority,
}

/// The original app identity and device authorization protecting these live event feeds.
pub trait ScopedRuntimeChanges: NorthwardRuntimeApi {
    /// Identify the app used by the installed authorization implementation.
    fn app_id(&self) -> i32;
}

/// The actual application event feeds with explicit terminal shutdown.
pub struct RuntimeChangeProvider {
    endpoint: Endpoint<Installed>,
}

impl RuntimeChangeProvider {
    /// Install the original host scope capability for this exact application.
    pub fn new(
        original: &ByteBudget,
        runtime: Handle,
        generation: NonZeroU64,
        scoped: Arc<dyn ScopedRuntimeChanges>,
    ) -> StdResult<Self> {
        if scoped.app_id() <= 0 {
            return Err(StdErrorKind::InvalidInput.into());
        }
        let stop = Authority::new(original.clone()).map_err(|_| StdErrorKind::OutOfMemory)?;
        let operations = HostBudgetProvider::retained_sdk(original)?;
        let endpoint = Endpoint::new(original, || Installed {
            original: operations,
            runtime,
            generation,
            scoped,
            stop,
        })?;
        Ok(Self { endpoint })
    }

    /// Publish the original subscription context for synchronous retention.
    pub fn callbacks(&self) -> NgHostRuntimeChanges {
        NgHostRuntimeChanges {
            owner: self.endpoint.callbacks(),
            generation: self.endpoint.value().generation.get(),
            subscribe: Some(subscribe),
            cancel: Some(operation::cancel),
            release: Some(operation::release),
        }
    }

    /// Refuse new subscriptions and signal every accepted worker's real exit.
    pub fn close(&self) {
        self.endpoint.close();
        self.endpoint.value().stop.cancel();
    }
}

impl Drop for RuntimeChangeProvider {
    fn drop(&mut self) {
        self.close();
    }
}

unsafe extern "C" fn subscribe(
    context: *mut c_void,
    request: NgRuntimeSubscribe,
    output: *mut NgOperationHandle,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: This synchronous call exclusively owns the result slot.
    unsafe { output.write(ptr::null_mut()) };
    // SAFETY: The peer retains the original installed provider through the call.
    let Some(installed) = (unsafe { Endpoint::<Installed>::accepting(context) }) else {
        return NG_STATUS_RESOURCE_RETIRED;
    };
    if request.key.generation != installed.generation.get() {
        return NG_STATUS_RESOURCE_RETIRED;
    }
    if request.reserved != 0 || !matches!(request.kind, NG_SUBSCRIBE_POINTS | NG_SUBSCRIBE_SCOPE) {
        return NG_STATUS_INVALID_BUFFER;
    }
    let Some(deliver) = request.changes.deliver else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let result = catch_unwind(AssertUnwindSafe(|| {
        let feed = match request.kind {
            NG_SUBSCRIBE_SCOPE => installed.scoped.subscribe_scope_changes().map(Feed::Scope),
            _ => installed.scoped.subscribe_point_changes().map(Feed::Points),
        };
        let mut feed = match feed {
            Ok(feed) => feed,
            Err(error) => return status(error),
        };
        let stop = installed.stop.clone();
        let operation = NgOperationRequest {
            key: request.key,
            input: NgOperationInput {
                owner: request.changes.owner,
                bytes: NgByteSlice::absent(),
                objects: [NgNativeObject::absent(); 2],
            },
            receiver: request.terminal,
            operation: 0,
            reserved: 0,
        };
        // SAFETY: The caller supplies retained event and completion contexts through the worker.
        unsafe {
            operation::start(
                &installed.runtime,
                &installed.original,
                operation,
                output,
                AcknowledgementMode::Direct,
                move |input, cancel| async move {
                    loop {
                        let update = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Reply::status(NG_STATUS_OK),
                            _ = stop.cancelled() => return Reply::status(NG_STATUS_OK),
                            update = feed.next() => update,
                        };
                        let notice = match update {
                            Ok(Some(Change::Scope(ScopeChange::App(app_id)))) => {
                                NgRuntimeNotice::hint(NG_SCOPE_APP, app_id)
                            }
                            Ok(Some(Change::Scope(ScopeChange::All))) => {
                                NgRuntimeNotice::hint(NG_SCOPE_ALL, 0)
                            }
                            Ok(Some(Change::Points(PointChange::Rescan))) => {
                                NgRuntimeNotice::hint(NG_POINT_CHANGE_RESCAN, 0)
                            }
                            Ok(Some(Change::Points(PointChange::Batch {
                                device_id,
                                added,
                                updated,
                                removed,
                            }))) => {
                                let notice = NgRuntimeNotice {
                                    device_id,
                                    added: ids(added.as_deref().unwrap_or_default()),
                                    updated: ids(updated.as_deref().unwrap_or_default()),
                                    removed: ids(removed.as_deref().unwrap_or_default()),
                                    ..NgRuntimeNotice::hint(NG_POINT_CHANGE_BATCH, 0)
                                };
                                let code = deliver(input.context(), notice);
                                if code != NG_STATUS_OK {
                                    return Reply::status(code);
                                }
                                continue;
                            }
                            Ok(None) => return Reply::status(NG_STATUS_OK),
                            Err(error) => return Reply::status(status(error)),
                        };
                        let status = deliver(input.context(), notice);
                        if status != NG_STATUS_OK {
                            return Reply::status(status);
                        }
                    }
                },
            )
        }
    }));
    result.unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}

enum Feed {
    Scope(ScopeChanges),
    Points(PointChanges),
}

enum Change {
    Scope(ScopeChange),
    Points(PointChange),
}

impl Feed {
    async fn next(&mut self) -> NorthwardResult<Option<Change>> {
        match self {
            Self::Scope(feed) => feed.next().await.map(|value| value.map(Change::Scope)),
            Self::Points(feed) => feed.next().await.map(|value| value.map(Change::Points)),
        }
    }
}

pub(crate) fn status(error: NorthwardError) -> u32 {
    match error {
        NorthwardError::NotConnected => NG_STATUS_RESOURCE_RETIRED,
        NorthwardError::ResourceExhausted { .. } => NG_STATUS_RESOURCE_LIMIT,
        _ => NG_STATUS_PLUGIN_FAILURE,
    }
}

fn ids(values: &[i32]) -> NgPointIds {
    if values.is_empty() {
        NgPointIds::absent()
    } else {
        NgPointIds {
            data: values.as_ptr(),
            len: values.len() as u64,
        }
    }
}
