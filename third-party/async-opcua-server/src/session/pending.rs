//! Finite controller-owned service futures, independent from queued Publish work.

use super::response::Response;
use futures::Stream;
use ng_gateway_runtime::admission::{future::AdmittedFuture, ByteBudget};
use opcua_types::{
    admission::{buffer::StagedVec, DecodeScope, Decoded},
    EncodingResult, StatusCode,
};
use std::{
    future::Future,
    num::NonZeroUsize,
    pin::Pin,
    task::{Context, Poll},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PendingLane {
    Service,
    Publish,
}

struct PendingResponse {
    future: AdmittedFuture<'static, EncodingResult<Decoded<Response>>>,
    lane: PendingLane,
}

/// The controller owns every future directly; no per-request scheduler or private waker exists.
pub(super) struct PendingResponses {
    values: StagedVec<PendingResponse>,
    services: usize,
    service_limit: usize,
    reserved: usize,
    capacity: usize,
    cursor: usize,
}

impl PendingResponses {
    pub(super) fn new(
        budget: &ByteBudget,
        service_limit: NonZeroUsize,
        maximum_sessions: usize,
        per_session_publish_limit: usize,
    ) -> EncodingResult<Self> {
        // One extra Publish slot permits the standard's oldest-request displacement.
        // Ready replies are polled before another incoming message can consume this headroom.
        let capacity = maximum_sessions
            .checked_mul(per_session_publish_limit)
            .and_then(|n| n.checked_add(1))
            .and_then(|n| n.checked_add(service_limit.get()))
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        let scope = DecodeScope::new(budget);
        let mut values = StagedVec::new(&scope, capacity)?;
        let initial = service_limit
            .get()
            .checked_add(1)
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        values.reserve(initial.min(capacity))?;
        Ok(Self {
            values,
            services: 0,
            service_limit: service_limit.get(),
            reserved: 0,
            capacity,
            cursor: 0,
        })
    }

    pub(super) fn is_empty(&self) -> bool {
        self.values.as_slice().is_empty()
    }

    /// Reserve a count slot before dispatching a handler or allocating its actual future.
    pub(super) fn admit(&mut self, lane: PendingLane) -> Result<PendingPermit<'_>, StatusCode> {
        if (lane == PendingLane::Service && self.services == self.service_limit)
            || self
                .values
                .as_slice()
                .len()
                .checked_add(self.reserved)
                .is_none_or(|n| n >= self.capacity)
        {
            return Err(StatusCode::BadServerTooBusy);
        }
        let required = self
            .values
            .as_slice()
            .len()
            .checked_add(self.reserved)
            .and_then(|n| n.checked_add(1))
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        self.values.reserve(required)?;
        self.reserved += 1;
        if lane == PendingLane::Service {
            self.services += 1;
        }
        Ok(PendingPermit {
            owner: self,
            lane,
            committed: false,
        })
    }
}

pub(super) struct PendingPermit<'a> {
    owner: &'a mut PendingResponses,
    lane: PendingLane,
    committed: bool,
}
impl PendingPermit<'_> {
    /// Only an intrinsically admitted future can occupy the preallocated slot.
    pub(super) fn commit(
        mut self,
        future: AdmittedFuture<'static, EncodingResult<Decoded<Response>>>,
    ) -> EncodingResult<()> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            future.allocation_budget(),
            self.owner.values.allocation_budget(),
        ) {
            return Err(StatusCode::BadInvalidArgument.into());
        }
        let lane = self.lane;
        self.owner
            .values
            .push_with(|| Ok(PendingResponse { future, lane }))?;
        self.owner.reserved -= 1;
        self.committed = true;
        Ok(())
    }
}
impl Drop for PendingPermit<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.owner.reserved -= 1;
            if self.lane == PendingLane::Service {
                self.owner.services -= 1;
            }
        }
    }
}

impl Stream for PendingResponses {
    type Item = EncodingResult<Decoded<Response>>;
    fn poll_next(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let count = this.values.as_slice().len();
        if count == 0 {
            return Poll::Ready(None);
        }
        for index in (this.cursor..count).chain(0..this.cursor) {
            if let Poll::Ready(result) =
                Pin::new(&mut this.values.as_mut()[index].future).poll(context)
            {
                let Some(retired) = this.values.swap_remove(index) else {
                    return Poll::Ready(Some(Err(StatusCode::BadInternalError.into())));
                };
                let lane = retired.lane;
                drop(retired);
                if lane == PendingLane::Service {
                    this.services -= 1;
                }
                let count = this.values.as_slice().len();
                this.cursor = if count == 0 { 0 } else { (index + 1) % count };
                return Poll::Ready(Some(result));
            }
        }
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::Cell,
        future::{pending, ready},
        task::Waker,
    };

    #[test]
    fn original_zero_byte_domain_refuses_complete_pending_metadata_before_work() {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(0).expect("test quota total"))
                .expect("test budget admission")
        };
        assert!(
            matches!(PendingResponses::new(&budget, NonZeroUsize::MIN, 1, 2), Err(error) if error.status()==StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }

    #[test]
    fn service_count_refuses_before_factory_while_publish_and_abandoned_permits_recover(
    ) -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut values = PendingResponses::new(&budget, NonZeroUsize::MIN, 1, 2)?;
        let base = budget.used_bytes();
        drop(values.admit(PendingLane::Service)?);
        let permit = values.admit(PendingLane::Service)?;
        let future =
            AdmittedFuture::new(&budget, pending).ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        permit.commit(future)?;
        let called = Cell::new(false);
        let result = values.admit(PendingLane::Service).map(|permit| {
            called.set(true);
            drop(permit);
        });
        assert_eq!(result, Err(StatusCode::BadServerTooBusy));
        assert!(!called.get());
        let permit = values.admit(PendingLane::Publish)?;
        let future = AdmittedFuture::new(&budget, || ready(Err(StatusCode::BadTimeout.into())))
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        permit.commit(future)?;
        let mut context = Context::from_waker(Waker::noop());
        assert!(
            matches!(Pin::new(&mut values).poll_next(&mut context), Poll::Ready(Some(Err(error))) if error.status()==StatusCode::BadTimeout)
        );
        assert_eq!(values.services, 1);
        assert!(budget.used_bytes() >= base);
        let foreign = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let permit = values.admit(PendingLane::Publish)?;
        let future = AdmittedFuture::new(&foreign, || ready(Err(StatusCode::BadTimeout.into())))
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        assert!(
            matches!(permit.commit(future), Err(error) if error.status()==StatusCode::BadInvalidArgument)
        );
        assert_eq!(
            foreign.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        assert_eq!(values.reserved, 0);
        drop(values);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
