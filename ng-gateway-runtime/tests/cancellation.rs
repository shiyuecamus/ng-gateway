//! Real byte-domain and cancellation ownership across waiting and queued callers.

use ng_gateway_runtime::{
    admission::ByteBudget,
    cancellation::{Authority, Cancellation, CancellationError},
};
use std::{
    error::Error,
    future::Future,
    sync::Arc,
    task::{Context, Poll, Waker},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

#[test]
fn allocation_refusal_and_recovery_leave_no_parent_child_capacity() -> Result<(), Box<dyn Error>> {
    let root31 = ByteBudget::control_bytes().expect("test root layout");
    let denied = ByteBudget::try_new(root31.checked_add(0).expect("test quota total"))
        .expect("test budget admission");
    let channel = CancellationToken::new();
    assert!(matches!(
        Cancellation::scope(Some(channel.clone().into()), denied.clone()),
        Err(CancellationError::Capacity)
    ));
    assert!(!channel.is_cancelled());
    let root32 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root32.checked_add(65536).expect("test quota total"))
        .expect("test budget admission");
    for _ in 0..128 {
        let attempt = Cancellation::scope(Some(channel.clone().into()), budget.clone())?;
        let current = budget.used_bytes();
        assert!(current > ByteBudget::control_bytes().expect("root layout"));
        let occupied = budget
            .reserve(budget.limit() - current)
            .ok_or("cannot occupy byte domain")?;
        assert!(matches!(
            attempt.request(),
            Err(CancellationError::Capacity)
        ));
        assert!(!attempt.is_cancelled());
        drop(occupied);
        let request = attempt.request()?;
        assert!(budget.used_bytes() > current);
        assert!(matches!(
            request.request(),
            Err(CancellationError::NestedRequest)
        ));
        drop(request);
        assert_eq!(budget.used_bytes(), current);
        drop(attempt);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    assert!(!channel.is_cancelled());
    Ok(())
}

#[test]
fn dropped_native_caller_preserves_admission_until_queued_signal_retires(
) -> Result<(), Box<dyn Error>> {
    let root33 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root33.checked_add(65536).expect("test quota total"))
        .expect("test budget admission");
    let attempt = Cancellation::scope(Some(CancellationToken::new().into()), budget.clone())?;
    let request = attempt.request()?;
    let sibling = attempt.request()?;
    let queued = request.clone();
    let before = budget.used_bytes();
    let waiting = request.cancel_on_drop();
    drop(waiting);
    assert!(queued.is_cancelled());
    assert!(!sibling.is_cancelled());
    assert!(!attempt.is_cancelled());
    assert_eq!(budget.used_bytes(), before);
    drop(attempt);
    drop(sibling);
    assert!(budget.used_bytes() > root33);
    drop(queued);
    assert_eq!(budget.used_bytes(), root33);
    Ok(())
}

#[tokio::test]
async fn parent_stop_wakes_every_attempt_and_request_waiter() -> Result<(), Box<dyn Error>> {
    let channel = CancellationToken::new();
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
            .expect("test budget admission")
    };
    let attempt = Cancellation::scope(Some(channel.clone().into()), budget.clone())?;
    let request = attempt.request()?;
    tokio::time::timeout(Duration::from_secs(1), async {
        tokio::join!(
            attempt.cancelled(),
            attempt.cancelled(),
            request.cancelled(),
            async {
                tokio::task::yield_now().await;
                channel.cancel();
            }
        );
    })
    .await?;
    assert!(attempt.is_cancelled());
    assert!(request.is_cancelled());
    drop(attempt);
    drop(request);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[tokio::test]
async fn local_cancellation_before_or_during_wait_never_stops_a_sibling(
) -> Result<(), Box<dyn Error>> {
    let channel = CancellationToken::new();
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
            .expect("test budget admission")
    };
    let attempt = Cancellation::scope(Some(channel.clone().into()), budget.clone())?;
    let sibling = Cancellation::scope(Some(channel.clone().into()), budget.clone())?;
    tokio::time::timeout(Duration::from_secs(1), async {
        tokio::join!(attempt.cancelled(), attempt.cancelled(), async {
            tokio::task::yield_now().await;
            attempt.cancel();
        });
    })
    .await?;
    tokio::time::timeout(Duration::from_secs(1), attempt.cancelled()).await?;
    assert!(!sibling.is_cancelled());
    assert!(!channel.is_cancelled());
    drop(attempt);
    drop(sibling);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn standalone_scope_denial_recovery_and_last_queue_owner_share_exact_admission(
) -> Result<(), Box<dyn Error>> {
    let root34 = ByteBudget::control_bytes().expect("test root layout");
    let denied = ByteBudget::try_new(root34.checked_add(0).expect("test quota total"))
        .expect("test budget admission");
    assert!(matches!(
        Cancellation::scope(None, denied.clone()),
        Err(CancellationError::Capacity)
    ));
    assert_eq!(denied.used_bytes(), root34);
    let root35 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root35.checked_add(65536).expect("test quota total"))
        .expect("test budget admission");
    let scope = Cancellation::scope(None, budget.clone())?;
    let admitted = budget.used_bytes();
    let occupied = budget
        .reserve(budget.limit() - admitted)
        .ok_or("cannot occupy the remaining domain")?;
    assert!(matches!(scope.request(), Err(CancellationError::Capacity)));
    assert!(!scope.is_cancelled());
    drop(occupied);
    let request = scope.request()?;
    let queued_scope = scope.clone();
    let queued_request = request.clone();
    let all_admitted = budget.used_bytes();
    drop(scope);
    drop(request);
    assert_eq!(budget.used_bytes(), all_admitted);
    drop(queued_scope);
    // The leaf still owns its original scope allocation as well as its own.
    assert_eq!(budget.used_bytes(), all_admitted);
    drop(queued_request);
    assert_eq!(budget.used_bytes(), root35);
    let recovered = Cancellation::scope(None, budget.clone())?;
    assert_eq!(budget.used_bytes(), admitted);
    drop(recovered);
    assert_eq!(budget.used_bytes(), root35);
    Ok(())
}

#[tokio::test]
async fn standalone_scope_wakes_multiple_waiters_and_preserves_independent_siblings(
) -> Result<(), Box<dyn Error>> {
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
            .expect("test budget admission")
    };
    let scope = Cancellation::scope(None, budget.clone())?;
    let sibling = Cancellation::scope(None, budget.clone())?;
    let request = scope.request()?;
    tokio::time::timeout(Duration::from_secs(1), async {
        tokio::join!(
            scope.cancelled(),
            scope.cancelled(),
            request.cancelled(),
            async {
                tokio::task::yield_now().await;
                scope.cancel();
            }
        );
    })
    .await?;
    assert!(scope.is_cancelled());
    assert!(request.is_cancelled());
    assert!(!sibling.is_cancelled());
    // A cancellation that precedes registration remains immediately observable.
    tokio::time::timeout(Duration::from_secs(1), scope.cancelled()).await?;
    tokio::time::timeout(Duration::from_secs(1), request.cancelled()).await?;
    drop(scope);
    drop(request);
    drop(sibling);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn standalone_leaf_cancellation_is_local_and_scope_stop_reaches_every_leaf(
) -> Result<(), Box<dyn Error>> {
    let root36 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root36.checked_add(65536).expect("test quota total"))
        .expect("test budget admission");
    let scope = Cancellation::scope(None, budget.clone())?;
    let first = scope.request()?;
    let second = scope.request()?;
    assert!(matches!(
        second.request(),
        Err(CancellationError::NestedRequest)
    ));
    drop(first.clone().cancel_on_drop());
    assert!(first.is_cancelled());
    assert!(!second.is_cancelled());
    assert!(!scope.is_cancelled());
    scope.cancel();
    assert!(second.is_cancelled());
    let charge = budget.used_bytes();
    drop(scope);
    assert_eq!(budget.used_bytes(), charge);
    drop(first);
    assert!(budget.used_bytes() > root36);
    drop(second);
    assert_eq!(budget.used_bytes(), root36);
    Ok(())
}

/// Dropping registered waiters removes their intrusive nodes without cancelling their scope.
#[test]
fn pending_waiters_can_retire_before_first_cancel_and_register_after_close(
) -> Result<(), Box<dyn Error>> {
    let root37 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root37.checked_add(65536).expect("test quota total"))
        .expect("test budget admission");
    let scope = Cancellation::scope(None, budget.clone())?;
    let admitted = budget.used_bytes();
    let mut context = Context::from_waker(Waker::noop());
    {
        let mut first = std::pin::pin!(scope.cancelled());
        let mut second = std::pin::pin!(scope.cancelled());
        assert_eq!(first.as_mut().poll(&mut context), Poll::Pending);
        assert_eq!(second.as_mut().poll(&mut context), Poll::Pending);
    }
    assert!(!scope.is_cancelled());
    assert_eq!(budget.used_bytes(), admitted);
    scope.cancel();
    scope.cancel();
    {
        let mut late = std::pin::pin!(scope.cancelled());
        assert_eq!(late.as_mut().poll(&mut context), Poll::Ready(()));
    }
    drop(scope);
    assert_eq!(budget.used_bytes(), root37);
    Ok(())
}

/// Cancellation racing first registration wakes all waiters and remains terminal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_cancellation_racing_registration_wakes_every_local_waiter(
) -> Result<(), Box<dyn Error>> {
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
            .expect("test budget admission")
    };
    let scope = Cancellation::scope(None, budget.clone())?;
    let barrier = Arc::new(tokio::sync::Barrier::new(17));
    let mut waiters = tokio::task::JoinSet::new();
    for _ in 0..16 {
        let signal = scope.clone();
        let start = Arc::clone(&barrier);
        waiters.spawn(async move {
            start.wait().await;
            signal.cancelled().await;
            assert!(signal.is_cancelled());
        });
    }
    barrier.wait().await;
    scope.cancel();
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(result) = waiters.join_next().await {
            result?;
        }
        Ok::<(), tokio::task::JoinError>(())
    })
    .await??;
    drop(scope);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Root allocation refuses cleanly and every descendant retains its actual original owner.
#[test]
fn authority_operation_and_native_leaf_have_fixed_depth_and_original_domains(
) -> Result<(), Box<dyn Error>> {
    let root38 = ByteBudget::control_bytes().expect("test root layout");
    let denied = ByteBudget::try_new(root38.checked_add(0).expect("test quota total"))
        .expect("test budget admission");
    assert!(matches!(
        Authority::new(denied.clone()),
        Err(CancellationError::Capacity)
    ));
    assert_eq!(denied.used_bytes(), root38);
    let root39 = ByteBudget::control_bytes().expect("test root layout");
    let root_budget = ByteBudget::try_new(root39.checked_add(65536).expect("test quota total"))
        .expect("test budget admission");
    let root40 = ByteBudget::control_bytes().expect("test root layout");
    let operation_budget =
        ByteBudget::try_new(root40.checked_add(65536).expect("test quota total"))
            .expect("test budget admission");
    let root = Authority::new(root_budget.clone())?;
    let root_charge = root_budget.used_bytes();
    let operation = Cancellation::scope(Some(root.clone().into()), operation_budget.clone())?;
    let operation_charge = operation_budget.used_bytes();
    let leaf = operation.request()?;
    assert_eq!(root_budget.used_bytes(), root_charge);
    assert!(operation_budget.used_bytes() > operation_charge);
    assert!(matches!(
        Cancellation::scope(Some(operation.clone()), operation_budget.clone()),
        Err(CancellationError::NestedScope)
    ));
    assert!(matches!(
        leaf.request(),
        Err(CancellationError::NestedRequest)
    ));
    drop(root);
    drop(operation);
    assert_eq!(root_budget.used_bytes(), root_charge);
    assert!(operation_budget.used_bytes() > operation_charge);
    drop(leaf);
    assert_eq!(root_budget.used_bytes(), root40);
    assert_eq!(operation_budget.used_bytes(), root40);
    Ok(())
}

/// Cancelling one operation cannot revoke its root or sibling; root revocation reaches all leaves.
#[tokio::test]
async fn authority_revocation_wakes_operations_without_child_cancellation_upstream(
) -> Result<(), Box<dyn Error>> {
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
            .expect("test budget admission")
    };
    let root = Authority::new(budget.clone())?;
    let first = Cancellation::from(root.clone()).request()?;
    let sibling = Cancellation::from(root.clone()).request()?;
    let leaf = sibling.request()?;
    first.cancel();
    assert!(!root.is_cancelled());
    assert!(!sibling.is_cancelled());
    tokio::time::timeout(Duration::from_secs(1), async {
        tokio::join!(sibling.cancelled(), leaf.cancelled(), async {
            tokio::task::yield_now().await;
            root.cancel();
        });
    })
    .await?;
    assert!(sibling.is_cancelled());
    assert!(leaf.is_cancelled());
    drop(first);
    drop(sibling);
    drop(leaf);
    drop(root);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// A joined driver work scope and an actual protocol exchange have distinct final owners.
#[tokio::test]
async fn native_work_has_one_request_leaf_and_request_completion_keeps_work_healthy(
) -> Result<(), Box<dyn Error>> {
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
            .expect("test budget admission")
    };
    let root = Authority::new(budget.clone())?;
    let operation = Cancellation::scope(Some(root.clone().into()), budget.clone())?;
    let work = operation.work()?;
    assert!(matches!(
        work.work(),
        Err(CancellationError::InvalidWorkParent)
    ));
    let first = work.request()?;
    assert!(matches!(
        first.request(),
        Err(CancellationError::NestedRequest)
    ));
    let charged = budget.used_bytes();
    drop(first.clone().cancel_on_drop());
    assert!(first.is_cancelled());
    assert!(!work.is_cancelled());
    assert!(!operation.is_cancelled());
    drop(first);
    assert!(budget.used_bytes() < charged);
    let next = work.request()?;
    tokio::time::timeout(Duration::from_secs(1), async {
        tokio::join!(next.cancelled(), async {
            tokio::task::yield_now().await;
            work.cancel();
        });
    })
    .await?;
    assert!(next.is_cancelled());
    assert!(!operation.is_cancelled());
    drop(root);
    drop(operation);
    drop(work);
    assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
    drop(next);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}
