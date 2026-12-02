//! Explicit original-domain inputs for backend behavioral fixtures.
//! These factories exercise receiving ownership; JSON backing is tested at actual Web ingress.

use futures::task::AtomicWaker;
use ng_gateway_domain::web::input::{RequestInput, RequestOrigin};
use ng_gateway_runtime::{
    admission::{output::Output, ByteBudget},
    allocation::Shared,
};
use std::{
    alloc::Layout,
    io,
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

/// A direct native fixture preserves one mutable original authority without creating HTTP input.
#[derive(Debug)]
struct ControlledState {
    /// The same original process domain admits every input/output/control allocation.
    original: ByteBudget,
    /// Arrival is captured exactly once for all operations and cleanup observations.
    arrival: Instant,
    /// Business revocation never substitutes a different numeric budget.
    cancelled: AtomicBool,
    /// Actual pending native waits are notified by the same revocation event.
    wake: AtomicWaker,
}

/// A test may revoke only the actual original input it created.
#[derive(Clone, Debug)]
pub(crate) struct InputControl(Shared<ControlledState>);

impl InputControl {
    /// Trigger real original-origin checks and wake the actual registered native wait.
    pub(crate) fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::Release);
        self.0.wake.wake();
    }
}

/// The actual origin and output keep the same admitted control storage through their last user.
#[derive(Debug)]
struct ControlledOrigin(Shared<ControlledState>);

impl RequestOrigin for ControlledOrigin {
    fn allocation_budget(&self) -> &ByteBudget {
        &self.0.original
    }
    fn received_at(&self) -> Instant {
        self.0.arrival
    }
    fn deadline(&self) -> Option<Instant> {
        None
    }
    fn check(&self) -> io::Result<()> {
        if self.0.cancelled.load(Ordering::Acquire) {
            Err(io::ErrorKind::ConnectionAborted.into())
        } else {
            Ok(())
        }
    }
    fn output_owner(&self) -> io::Result<Output> {
        Output::new(Self(self.0.clone()))
    }
}

impl ng_gateway_runtime::admission::output::OutputOwner for ControlledOrigin {
    fn check_output(&self) -> io::Result<()> {
        self.check()
    }
    fn poll_output(&self, context: &mut std::task::Context<'_>) -> io::Result<()> {
        self.0.wake.register(context.waker());
        self.check()
    }
    fn allocation_budget(&self) -> &ByteBudget {
        &self.0.original
    }
    fn spawn_blocking(
        &self,
        _: ng_gateway_runtime::admission::blocking::BlockingWork,
    ) -> io::Result<ng_gateway_runtime::admission::future::AdmittedFuture<'static, io::Result<()>>>
    {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn cancel_output(&self) {
        self.0.cancelled.store(true, Ordering::Release);
        self.0.wake.wake();
    }
}

/// Direct native data/effect tests get an original valid output and an explicit revocation handle.
pub(crate) fn revocable_input<T>(
    original: &ByteBudget,
    make: impl FnOnce() -> T,
) -> io::Result<(RequestInput<T>, InputControl)> {
    let state = Shared::try_new(original, || ControlledState {
        original: original.clone(),
        arrival: Instant::now(),
        cancelled: AtomicBool::new(false),
        wake: AtomicWaker::new(),
    })?;
    let control = InputControl(state.clone());
    let origin = Shared::try_new(original, || ControlledOrigin(state))?;
    let origin = Shared::map(origin, |origin| origin as &dyn RequestOrigin);
    let input = RequestInput::new(origin, || {
        let credit = original
            .reserve(Layout::new::<T>().size())
            .ok_or(io::ErrorKind::OutOfMemory)?;
        Ok((make(), credit))
    })?;
    Ok((input, control))
}

#[derive(Debug)]
struct Origin {
    original: ByteBudget,
    received_at: Instant,
}
impl RequestOrigin for Origin {
    fn allocation_budget(&self) -> &ByteBudget {
        &self.original
    }
    fn received_at(&self) -> Instant {
        self.received_at
    }
    fn deadline(&self) -> Option<Instant> {
        None
    }
    fn check(&self) -> io::Result<()> {
        Ok(())
    }
    fn output_owner(&self) -> io::Result<Output> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// Bind fixture data to the actual receiving service's budget, without an HTTP renderer.
pub(crate) fn input<T>(
    original: &ByteBudget,
    make: impl FnOnce() -> T,
) -> io::Result<RequestInput<T>> {
    let origin = Shared::try_new(original, || Origin {
        original: original.clone(),
        received_at: Instant::now(),
    })?;
    let origin = Shared::map(origin, |origin| origin as &dyn RequestOrigin);
    RequestInput::new(origin, || {
        let credit = original
            .reserve(Layout::new::<T>().size())
            .ok_or(io::ErrorKind::OutOfMemory)?;
        Ok((make(), credit))
    })
}

/// A metadata-only output fixture uses the real original domain without claiming HTTP authority.
#[derive(Debug)]
struct OutputFixture(ByteBudget);
impl ng_gateway_runtime::admission::output::OutputOwner for OutputFixture {
    fn check_output(&self) -> io::Result<()> {
        Ok(())
    }
    fn poll_output(&self, _: &mut std::task::Context<'_>) -> io::Result<()> {
        Ok(())
    }
    fn allocation_budget(&self) -> &ByteBudget {
        &self.0
    }
    fn spawn_blocking(
        &self,
        _: ng_gateway_runtime::admission::blocking::BlockingWork,
    ) -> io::Result<ng_gateway_runtime::admission::future::AdmittedFuture<'static, io::Result<()>>>
    {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn cancel_output(&self) {}
}
/// Encoding fixtures bind actual output allocation to the same existing process budget.
pub(crate) fn output(original: &ByteBudget) -> io::Result<Output> {
    Output::new(OutputFixture(original.clone()))
}
