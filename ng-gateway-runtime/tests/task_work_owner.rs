//! Real task handles supervise admitted futures while payload ownership survives result transfer.
#![forbid(unsafe_code)]

use bytes::Bytes;
use ng_gateway_runtime::{
    admission::{task::TaskSet, ByteBudget},
    allocation::mutable::Mutable,
};
use oneshot::Sender;
use std::{
    cell::Cell,
    future::{self, Future},
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    pin::Pin,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    task::{Context, Poll, Waker},
};
use tokio::{runtime::Builder, sync::oneshot};

/// A real pending body exposes the executor's waker and keeps its original input data.
struct PendingBody {
    payload: Mutable,
    entered: Option<Sender<()>>,
    late_waker: Arc<Mutex<Option<Waker>>>,
    dropped: Arc<AtomicUsize>,
    credit_at_drop: Arc<AtomicUsize>,
}

impl Future for PendingBody {
    type Output = ();

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        let body = self.get_mut();
        assert_eq!(body.payload.as_slice(), &[23; 64]);
        *body
            .late_waker
            .lock()
            .expect("fixture waker lock must not be poisoned") = Some(context.waker().clone());
        if let Some(entered) = body.entered.take() {
            entered
                .send(())
                .expect("fixture observer waits for the real poll");
        }
        Poll::Pending
    }
}

impl Drop for PendingBody {
    fn drop(&mut self) {
        self.credit_at_drop
            .store(self.payload.original().used_bytes(), Ordering::Release);
        self.dropped.fetch_add(1, Ordering::AcqRel);
    }
}

#[test]
fn cancellation_keeps_future_data_until_actual_drop_and_late_waker_does_not_retain_payload(
) -> StdResult<()> {
    let runtime = Builder::new_current_thread().build()?;
    let root = ByteBudget::control_bytes()?;
    let original = ByteBudget::try_new(root + 65536)?;
    let mut tasks = TaskSet::new(&original, 1)?;
    let registry = original.used_bytes();
    let mut payload = Mutable::with_capacity(&original, 64)?;
    payload.extend(&[23; 64])?;
    let dropped = Arc::new(AtomicUsize::new(0));
    let credit_at_drop = Arc::new(AtomicUsize::new(0));
    let late_waker = Arc::new(Mutex::new(None));
    let (entered, observed) = oneshot::channel();
    tasks.try_spawn_on(runtime.handle(), || PendingBody {
        payload,
        entered: Some(entered),
        late_waker: Arc::clone(&late_waker),
        dropped: Arc::clone(&dropped),
        credit_at_drop: Arc::clone(&credit_at_drop),
    })?;
    runtime.block_on(observed).map_err(IoError::other)?;
    let active = original.used_bytes();
    assert!(active > registry + 64);
    tasks.abort_all();
    assert_eq!(dropped.load(Ordering::Acquire), 0);
    assert_eq!(original.used_bytes(), active);
    assert_eq!(tasks.len(), 1);
    let joined = runtime
        .block_on(tasks.join_next())
        .ok_or(StdErrorKind::UnexpectedEof)?;
    assert!(joined.is_err_and(|error| error.is_cancelled()));
    assert_eq!(dropped.load(Ordering::Acquire), 1);
    assert_eq!(credit_at_drop.load(Ordering::Acquire), active);
    assert_eq!(original.used_bytes(), registry);
    let waker = late_waker
        .lock()
        .map_err(|_| StdErrorKind::Other)?
        .take()
        .ok_or(StdErrorKind::UnexpectedEof)?;
    waker.wake_by_ref();
    assert_eq!(original.used_bytes(), registry);
    tasks.close()?;
    assert_eq!(original.used_bytes(), root);
    drop(waker);
    Ok(())
}

#[test]
fn completed_slot_and_received_result_preserve_count_and_original_payload_independently(
) -> StdResult<()> {
    let runtime = Builder::new_current_thread().build()?;
    let root = ByteBudget::control_bytes()?;
    let original = ByteBudget::try_new(root + 65536)?;
    let mut tasks = TaskSet::<Bytes>::new(&original, 1)?;
    let registry = original.used_bytes();
    let mut payload = Mutable::with_capacity(&original, 64)?;
    payload.extend(&[29; 64])?;
    let pointer = payload.as_slice().as_ptr();
    let (finished, observed) = oneshot::channel();
    tasks.try_spawn_on(runtime.handle(), || async move {
        let bytes = payload.freeze();
        finished
            .send(())
            .expect("fixture observer waits for completion");
        bytes
    })?;
    runtime.block_on(observed).map_err(IoError::other)?;
    assert_eq!(tasks.len(), 1);
    assert_eq!(original.used_bytes(), registry + 64);
    let called = Cell::new(false);
    assert!(matches!(tasks.try_spawn_on(runtime.handle(), || {
        called.set(true);
        future::ready(Bytes::new())
    }), Err(error) if error.kind() == StdErrorKind::OutOfMemory));
    assert!(!called.get());
    assert!(matches!(tasks.close(), Err(error) if error.kind() == StdErrorKind::WouldBlock));
    let bytes = runtime
        .block_on(tasks.join_next())
        .ok_or(StdErrorKind::UnexpectedEof)?
        .map_err(IoError::other)?;
    assert_eq!(bytes.as_ptr(), pointer);
    assert_eq!(bytes.as_ref(), &[29; 64]);
    assert_eq!(tasks.len(), 0);
    tasks.close()?;
    assert_eq!(original.used_bytes(), root + 64);
    drop(bytes);
    assert_eq!(original.used_bytes(), root);
    Ok(())
}
