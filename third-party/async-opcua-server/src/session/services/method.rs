use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use opcua_types::{
    admission::{buffer::StagedVec, DecodeScope, Decoded},
    CallRequest, EncodingResult, Error, StatusCode,
};

use crate::{
    node_manager::{MethodCall, NodeManagers},
    session::{message_handler::Request, response::Response},
};

use super::method_results::MethodResults;

/// The actual pinned callback future allocation retires before its original byte lease.
struct Invocation<F> {
    future: Pin<Box<F>>,
    _lease: ByteLease,
}

impl<F: Future<Output = ()>> Invocation<F> {
    /// Reserve the concrete future layout before constructing or allocating its async body.
    fn new(budget: &ByteBudget, build: impl FnOnce() -> F) -> EncodingResult<Self> {
        let lease = budget.reserve(std::mem::size_of::<F>()).ok_or_else(|| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Method invocation future exceeds original admission",
            )
        })?;
        Ok(Self {
            future: Box::pin(build()),
            _lease: lease,
        })
    }
}

impl<F: Future<Output = ()>> Future for Invocation<F> {
    type Output = ();
    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        self.get_mut().future.as_mut().poll(context)
    }
}

/// Execute a finite method request while every DTO, output and dispatch scratch owner stays admitted.
pub(crate) async fn call(
    node_managers: NodeManagers,
    request: Request<CallRequest>,
) -> Decoded<Response> {
    let context = request.context();
    let method_calls = take_service_items!(
        request,
        request.request.methods_to_call,
        request.info.operational_limits.max_nodes_per_method_call
    );
    let budget = request.encoding.allocation_budget();
    if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
        budget,
        &request.info.allocation_budget,
    ) {
        return service_fault!(request, StatusCode::BadInvalidArgument);
    }
    let bits = request.request.request_header.return_diagnostics;
    let scope = DecodeScope::new(budget);
    let mut results = match MethodResults::new(budget, method_calls.len(), bits) {
        Ok(results) => results,
        Err(error) => return service_fault!(request, error.status()),
    };
    let mut calls = match scope.vector::<MethodCall<'_>>(method_calls.len()) {
        Ok(calls) => calls,
        Err(error) => return service_fault!(request, error.status()),
    };
    for input in &method_calls {
        calls.push(MethodCall::new(input, bits, budget));
    }
    let mut refs = match scope.vector::<&mut MethodCall<'_>>(calls.len()) {
        Ok(refs) => refs,
        Err(error) => return service_fault!(request, error.status()),
    };
    refs.extend(calls.iter_mut());
    let mut remaining = refs.as_mut_slice();
    let mut invocations = match StagedVec::new(&scope, node_managers.len()) {
        Ok(invocations) => invocations,
        Err(error) => return service_fault!(request, error.status()),
    };
    if let Err(status) = invocations.reserve(node_managers.len()) {
        return service_fault!(request, status);
    }
    for (index, manager) in node_managers.iter().enumerate() {
        let mut end = 0;
        for cursor in 0..remaining.len() {
            if manager.owns_node(remaining[cursor].method_id())
                && remaining[cursor].status() == StatusCode::BadMethodInvalid
            {
                remaining.swap(end, cursor);
                end += 1;
            }
        }
        let (group, next) = remaining.split_at_mut(end);
        remaining = next;
        if group.is_empty() {
            continue;
        }
        let mut context = context.clone();
        context.current_node_manager_index = index;
        if let Err(error) = invocations.push_with(|| {
            Invocation::new(budget, || async move {
                if let Err(status) = manager.call(&context, group).await {
                    for operation in group {
                        operation.set_status(status);
                    }
                }
            })
            .map(Some)
        }) {
            // Prepared futures have not been polled; quota refusal cannot invoke application code.
            return service_fault!(request, error.status());
        }
    }
    std::future::poll_fn(|context| {
        let mut pending = false;
        for slot in invocations.as_mut() {
            if let Some(invocation) = slot {
                if Pin::new(invocation).poll(context).is_ready() {
                    *slot = None;
                } else {
                    pending = true;
                }
            }
        }
        if pending {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await;
    drop(invocations);
    drop(refs);
    for call in calls {
        let value = match call.into_result() {
            Ok(value) => value,
            Err(error) => return service_fault!(request, error.status()),
        };
        if let Err(error) = results.push(value) {
            return service_fault!(request, error.status());
        }
    }
    let response = match results.finish(request.request_handle) {
        Ok(response) => response,
        Err(error) => return service_fault!(request, error.status()),
    };
    Response::encode(response.as_ref(), request.request_id, &request.encoding)
}

#[cfg(test)]
mod invocation_admission_contract_tests {
    use super::*;
    use std::cell::Cell;

    /// Concrete async frame admission precedes even construction of the application invocation.
    #[test]
    fn method_invocation_factory_is_not_called_when_original_frame_admission_is_full() {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(0).expect("test quota total"))
                .expect("test budget admission")
        };
        let invoked = Cell::new(false);
        let result = Invocation::new(&budget, || {
            invoked.set(true);
            let backing = [7u8; 64];
            async move {
                std::hint::black_box(backing);
                std::future::pending::<()>().await;
            }
        });
        assert!(
            matches!(result,Err(error) if error.status()==StatusCode::BadEncodingLimitsExceeded)
        );
        assert!(!invoked.get());
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
}
