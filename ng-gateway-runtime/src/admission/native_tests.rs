//! Deterministic completion tests for a child module of `admission::native`.
//!
//! The timeouts are deadlock guards only. Ordering is established by synchronous
//! native gates, explicit notifications and direct receiver polling, never sleeps.

use super::NativeJoinScope;
use crate::admission::ByteBudget;
use std::{
    cell::RefCell,
    io,
    sync::{mpsc, Arc},
    thread::Builder as ThreadBuilder,
    time::Duration,
};
use tokio::{
    runtime::Builder as RuntimeBuilder,
    sync::{oneshot, Notify},
    time::timeout,
};

const DEADLOCK_GUARD: Duration = Duration::from_secs(10);

thread_local! {
    static TLS_TAIL: RefCell<Option<TlsTail>> = const { RefCell::new(None) };
}

/// The actual worker's TLS destructor cannot return until its independent gate opens.
struct TlsTail {
    entered: Arc<Notify>,
    release: mpsc::Receiver<()>,
    retired: Arc<Notify>,
}

impl Drop for TlsTail {
    fn drop(&mut self) {
        self.entered.notify_one();
        // Cleanup may drop the sender instead of sending; both release this waiter.
        let _released = self.release.recv();
        self.retired.notify_one();
    }
}

/// Every error or unwind opens both gates before the test runtime is destroyed.
#[derive(Default)]
struct ReleaseGates {
    work: Option<mpsc::Sender<()>>,
    tls: Option<mpsc::Sender<()>>,
}

impl ReleaseGates {
    fn work(&mut self) -> io::Result<()> {
        self.work
            .take()
            .ok_or_else(|| io::Error::other("work gate already released"))?
            .send(())
            .map_err(|_| io::Error::other("native work retired before its release"))
    }

    fn tls(&mut self) -> io::Result<()> {
        self.tls
            .take()
            .ok_or_else(|| io::Error::other("TLS gate already released"))?
            .send(())
            .map_err(|_| io::Error::other("native TLS retired before its release"))
    }

    fn release_all(&mut self) {
        // Receiver closure means that phase has already retired. Dropping a
        // still-live sender is also an unconditional release of `recv` above.
        drop(self.work.take());
        drop(self.tls.take());
    }
}

impl Drop for ReleaseGates {
    fn drop(&mut self) {
        self.release_all();
    }
}

#[derive(Debug)]
enum Completion {
    Joined(io::Result<()>),
    SenderLost,
}

/// Preserve an early result instead of polling a completed oneshot a second time.
fn still_pending(
    receiver: &mut oneshot::Receiver<io::Result<()>>,
    early: &mut Option<Completion>,
) -> bool {
    if early.is_some() {
        return false;
    }
    match receiver.try_recv() {
        Err(oneshot::error::TryRecvError::Empty) => true,
        Err(oneshot::error::TryRecvError::Closed) => {
            *early = Some(Completion::SenderLost);
            false
        }
        Ok(result) => {
            *early = Some(Completion::Joined(result));
            false
        }
    }
}

async fn notified(notification: &Notify, phase: &'static str) -> io::Result<()> {
    timeout(DEADLOCK_GUARD, notification.notified())
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, phase))
}

async fn completed(
    receiver: &mut oneshot::Receiver<io::Result<()>>,
    early: Option<Completion>,
) -> io::Result<Completion> {
    if let Some(observed) = early {
        return Ok(observed);
    }
    Ok(match timeout(DEADLOCK_GUARD, receiver).await {
        Ok(Ok(result)) => Completion::Joined(result),
        Ok(Err(_)) => Completion::SenderLost,
        Err(_) => {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "native completion did not settle after gate release",
            ));
        }
    })
}

#[test]
fn cancelled_supervisor_preserves_completion_until_actual_native_and_tls_join() -> io::Result<()> {
    cancelled_supervisor(false)
}

#[test]
fn cancellation_callback_panic_still_joins_before_completion() -> io::Result<()> {
    cancelled_supervisor(true)
}

fn cancelled_supervisor(cancel_panics: bool) -> io::Result<()> {
    // One executor worker may be inside the synchronous permission-drop join;
    // a second worker keeps test notifications and deadlock guards serviceable.
    let runtime = RuntimeBuilder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let original = ByteBudget::try_new(2 * 1024 * 1024)?;
    let scope = NativeJoinScope::new(runtime.handle(), &original, 1)?;
    let work_entered = Arc::new(Notify::new());
    let cancelled = Arc::new(Notify::new());
    let tls_entered = Arc::new(Notify::new());
    let tls_retired = Arc::new(Notify::new());
    let (work_tx, work_rx) = mpsc::channel();
    let (tls_tx, tls_rx) = mpsc::channel();
    let mut gates = ReleaseGates {
        work: Some(work_tx),
        tls: Some(tls_tx),
    };
    let native_entered = Arc::clone(&work_entered);
    let native_cancelled = Arc::clone(&cancelled);
    let native_tls_entered = Arc::clone(&tls_entered);
    let native_tls_retired = Arc::clone(&tls_retired);

    runtime.block_on(async {
        let mut done = scope
            .spawn(
                ThreadBuilder::new().name("native-completion-cancel-fixture".into()),
                move || {
                    native_cancelled.notify_one();
                    assert!(!cancel_panics, "controlled cancellation callback panic");
                },
                move || {
                    // Construct the blocking destructor only inside real native
                    // work; refused spawn must not block while dropping captures.
                    TLS_TAIL.with(|slot| {
                        *slot.borrow_mut() = Some(TlsTail {
                            entered: native_tls_entered,
                            release: tls_rx,
                            retired: native_tls_retired,
                        });
                    });
                    native_entered.notify_one();
                    // The worker stays inside its real main function until released.
                    let _released = work_rx.recv();
                },
            )
            .await?;
        let mut early = None;
        let observations: io::Result<(bool, bool)> = async {
            notified(&work_entered, "native work did not start").await?;
            scope.0.tasks.lock().await.abort_all();
            // K runs immediately before the abandoned permission's synchronous
            // join. The worker is still held by its independent main gate.
            notified(&cancelled, "supervisor cancellation did not reach its permission").await?;
            let pending_during_work = still_pending(&mut done, &mut early);
            gates.work()?;
            notified(&tls_entered, "native TLS destructor did not start").await?;
            let pending_during_tls = still_pending(&mut done, &mut early);
            gates.tls()?;
            notified(&tls_retired, "native TLS destructor did not retire").await?;
            Ok((pending_during_work, pending_during_tls))
        }
        .await;

        // Do this before propagating any observation error or asserting. The
        // actual TaskSet drain below collects the cancelled supervisor only
        // after its permission-drop join has returned.
        gates.release_all();
        let drained = timeout(DEADLOCK_GUARD, scope.shutdown()).await;
        let terminal = completed(&mut done, early).await;

        let (pending_during_work, pending_during_tls) = observations?;
        let drained = drained
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "native scope did not drain"))?;
        let terminal = terminal?;
        assert!(
            matches!(drained, Err(ref error) if error.kind() == io::ErrorKind::Other),
            "cancelled supervisor must remain a visible scope failure: {drained:?}"
        );
        assert!(pending_during_work, "completion escaped before worker main retired: {terminal:?}");
        assert!(pending_during_tls, "completion escaped before native TLS retired: {terminal:?}");
        if cancel_panics {
            assert!(matches!(terminal, Completion::Joined(Err(ref error)) if error.kind() == io::ErrorKind::Other),
                "cancellation panic must be reported after the actual fallback join: {terminal:?}");
        } else {
            assert!(matches!(terminal, Completion::Joined(Ok(()))),
                "the actual successful fallback join result must survive supervisor cancellation: {terminal:?}");
        }
        Ok(())
    })
}

#[test]
fn worker_panic_result_is_published_only_after_actual_tls_join() -> io::Result<()> {
    let runtime = RuntimeBuilder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let original = ByteBudget::try_new(2 * 1024 * 1024)?;
    let scope = NativeJoinScope::new(runtime.handle(), &original, 1)?;
    let tls_entered = Arc::new(Notify::new());
    let tls_retired = Arc::new(Notify::new());
    let (tls_tx, tls_rx) = mpsc::channel();
    let mut gates = ReleaseGates {
        work: None,
        tls: Some(tls_tx),
    };
    let native_tls_entered = Arc::clone(&tls_entered);
    let native_tls_retired = Arc::clone(&tls_retired);

    runtime.block_on(async {
        let mut done = scope
            .spawn(
                ThreadBuilder::new().name("native-completion-panic-fixture".into()),
                || {},
                move || {
                    TLS_TAIL.with(|slot| {
                        *slot.borrow_mut() = Some(TlsTail {
                            entered: native_tls_entered,
                            release: tls_rx,
                            retired: native_tls_retired,
                        });
                    });
                    panic!("controlled native worker panic before TLS retirement");
                },
            )
            .await?;
        let mut early = None;
        let observed: io::Result<bool> = async {
            notified(&tls_entered, "panicking worker TLS destructor did not start").await?;
            let pending_during_tls = still_pending(&mut done, &mut early);
            gates.tls()?;
            notified(&tls_retired, "panicking worker TLS destructor did not retire").await?;
            Ok(pending_during_tls)
        }
        .await;

        gates.release_all();
        let drained = timeout(DEADLOCK_GUARD, scope.shutdown()).await;
        let terminal = completed(&mut done, early).await;

        let pending_during_tls = observed?;
        let drained = drained
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "panicked native scope did not drain"))?;
        let terminal = terminal?;
        assert!(pending_during_tls, "panic result escaped before TLS retirement: {terminal:?}");
        assert!(
            matches!(terminal, Completion::Joined(Err(ref error)) if error.kind() == io::ErrorKind::Other),
            "preserve the actual native join failure, not a lost completion sender: {terminal:?}"
        );
        assert!(
            matches!(drained, Err(ref error) if error.kind() == io::ErrorKind::Other),
            "native worker panic must remain a visible scope failure: {drained:?}"
        );
        Ok(())
    })
}

#[test]
fn nonterminal_drain_preserves_registry_for_the_next_owned_native_job() -> io::Result<()> {
    let runtime = RuntimeBuilder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let original = ByteBudget::try_new(2 * 1024 * 1024)?;
    runtime.block_on(async {
        let scope=NativeJoinScope::new(runtime.handle(),&original,1)?;
        for _ in 0..2 {
            let done=scope.spawn(ThreadBuilder::new().name("reusable-native-drain".into()),||{},||{}).await?;
            done.await.map_err(|_|io::Error::other("native completion closed"))??;
            scope.drain().await?;
        }
        scope.shutdown().await?;
        assert!(matches!(scope.spawn(ThreadBuilder::new(),||{},||{}).await,Err(error) if error.kind()==io::ErrorKind::BrokenPipe));
        Ok(())
    })
}
