//! Explicit original-domain inputs for backend behavioral fixtures.
//! These factories exercise receiving ownership; JSON backing is tested at actual Web ingress.

use futures::task::AtomicWaker;
use ng_gateway_domain::web::input::{RequestInput, RequestOrigin};
use ng_gateway_runtime::{
    admission::{
        blocking::{BlockingCompletion, BlockingJob, BlockingWork},
        future::AdmittedFuture,
        native::NativeJoinScope,
        output::{Output, OutputOwner},
        ByteBudget,
    },
    allocation::Shared,
};
use std::{
    alloc::Layout,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    sync::atomic::{AtomicBool, Ordering},
    task::Context,
    thread::Builder as ThreadBuilder,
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
    /// An explicit test-owned native registry for operations that read or write actual files.
    native: Option<NativeJoinScope>,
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
    fn check(&self) -> StdResult<()> {
        if self.0.cancelled.load(Ordering::Acquire) {
            Err(StdErrorKind::ConnectionAborted.into())
        } else {
            Ok(())
        }
    }
    fn output_owner(&self) -> StdResult<Output> {
        Output::new(Self(self.0.clone()))
    }
}

impl OutputOwner for ControlledOrigin {
    fn check_output(&self) -> StdResult<()> {
        self.check()
    }
    fn poll_output(&self, context: &mut Context<'_>) -> StdResult<()> {
        self.0.wake.register(context.waker());
        self.check()
    }
    fn allocation_budget(&self) -> &ByteBudget {
        &self.0.original
    }
    fn spawn_blocking(
        &self,
        work: BlockingWork,
    ) -> StdResult<AdmittedFuture<'static, StdResult<()>>> {
        self.check()?;
        let native = self.0.native.clone().ok_or(StdErrorKind::Unsupported)?;
        if !work.is_admitted_by(native.budget()) {
            return Err(StdErrorKind::InvalidInput.into());
        }
        AdmittedFuture::new(&self.0.original, move || async move {
            let (job, completion): (BlockingJob, BlockingCompletion) = work.into();
            let retired = async {
                native
                    .spawn(ThreadBuilder::new(), || {}, move || job.run())
                    .await?
                    .await
                    .map_err(|_| StdErrorKind::BrokenPipe)?
            }
            .await;
            match retired {
                Ok(()) => completion.finish(),
                Err(error) => completion.reject(error),
            }
            Ok(())
        })
        .ok_or_else(|| StdErrorKind::OutOfMemory.into())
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
) -> StdResult<(RequestInput<T>, InputControl)> {
    controlled_input(original, None, make)
}

/// Bind a revocable input to one bounded native registry and its original byte budget.
pub(crate) fn revocable_input_on<T>(
    native: &NativeJoinScope,
    make: impl FnOnce() -> T,
) -> StdResult<(RequestInput<T>, InputControl)> {
    controlled_input(native.budget(), Some(native.clone()), make)
}

fn controlled_input<T>(
    original: &ByteBudget,
    native: Option<NativeJoinScope>,
    make: impl FnOnce() -> T,
) -> StdResult<(RequestInput<T>, InputControl)> {
    let state = Shared::try_new(original, || ControlledState {
        original: original.clone(),
        arrival: Instant::now(),
        cancelled: AtomicBool::new(false),
        wake: AtomicWaker::new(),
        native,
    })?;
    let control = InputControl(state.clone());
    let origin = Shared::try_new(original, || ControlledOrigin(state))?;
    let origin = Shared::map(origin, |origin| origin as &dyn RequestOrigin);
    let input = RequestInput::new(origin, || {
        let credit = original
            .reserve(Layout::new::<T>().size())
            .ok_or(StdErrorKind::OutOfMemory)?;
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
    fn check(&self) -> StdResult<()> {
        Ok(())
    }
    fn output_owner(&self) -> StdResult<Output> {
        Err(StdErrorKind::Unsupported.into())
    }
}

/// Bind fixture data to the actual receiving service's budget, without an HTTP renderer.
pub(crate) fn input<T>(
    original: &ByteBudget,
    make: impl FnOnce() -> T,
) -> StdResult<RequestInput<T>> {
    let origin = Shared::try_new(original, || Origin {
        original: original.clone(),
        received_at: Instant::now(),
    })?;
    let origin = Shared::map(origin, |origin| origin as &dyn RequestOrigin);
    RequestInput::new(origin, || {
        let credit = original
            .reserve(Layout::new::<T>().size())
            .ok_or(StdErrorKind::OutOfMemory)?;
        Ok((make(), credit))
    })
}

/// A metadata-only output fixture uses the real original domain without claiming HTTP authority.
#[derive(Debug)]
struct OutputFixture(ByteBudget);
impl OutputOwner for OutputFixture {
    fn check_output(&self) -> StdResult<()> {
        Ok(())
    }
    fn poll_output(&self, _: &mut Context<'_>) -> StdResult<()> {
        Ok(())
    }
    fn allocation_budget(&self) -> &ByteBudget {
        &self.0
    }
    fn spawn_blocking(&self, _: BlockingWork) -> StdResult<AdmittedFuture<'static, StdResult<()>>> {
        Err(StdErrorKind::Unsupported.into())
    }
    fn cancel_output(&self) {}
}
/// Encoding fixtures bind actual output allocation to the same existing process budget.
pub(crate) fn output(original: &ByteBudget) -> StdResult<Output> {
    Output::new(OutputFixture(original.clone()))
}
