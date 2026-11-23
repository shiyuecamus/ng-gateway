//! Exercise the actual generic loop under a suspended Publish consumer.

use super::*;
use crate::services::subscriptions::PublishLimits;
use futures::{
    future::{pending, ready, BoxFuture},
    FutureExt,
};
use std::time::Duration;
use tokio::time::timeout;

/// No scheduled tick competes with the explicit trigger or response under test.
struct NoScheduledTick;
impl SubscriptionCache for NoScheduledTick {
    fn next_publish_time(&mut self, _: bool) -> Option<Instant> {
        None
    }
}

/// The public loop supports a consumer that deliberately applies backpressure.
fn suspended_publish() -> BoxFuture<'static, Result<bool, Error>> {
    pending().boxed()
}

type LoopState = SubscriptionEventLoopState<
    BoxFuture<'static, Result<bool, Error>>,
    fn() -> BoxFuture<'static, Result<bool, Error>>,
    NoScheduledTick,
>;

/// Construct the native state machine with one ordinary one-second subscription.
fn fixture(
    subscriptions: usize,
) -> (
    LoopState,
    SharedDecoded<PublicationDemand>,
    SharedDecoded<PublicationDemand>,
) {
    let budget = {
        let root =
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
        ng_gateway_runtime::admission::ByteBudget::try_new(
            root.checked_add(65536).expect("test quota total"),
        )
        .expect("test budget admission")
    };
    let demand = PublicationDemand::new(&budget, PublishLimits::DEFAULT_MAX_PENDING_REQUESTS)
        .expect("admitted demand fixture");
    demand.subscriptions_changed(subscriptions, Duration::from_secs(1));
    let state = SubscriptionEventLoopState::new(
        1,
        demand.clone(),
        suspended_publish as fn() -> BoxFuture<'static, Result<bool, Error>>,
        NoScheduledTick,
    )
    .expect("admitted native loop fixture");
    (state, demand.clone(), demand)
}

/// Advance the monotonic trigger identity without depending on elapsed wall time.
async fn trigger_once(
    state: &mut LoopState,
    trigger: &PublicationDemand,
) -> Result<Instant, Box<dyn std::error::Error>> {
    let next = trigger.snapshot().trigger + Duration::from_nanos(1);
    trigger.request_publish(next);
    let demand = state.publication.clone();
    timeout(Duration::from_secs(1), state.tick(None, &demand)).await?;
    Ok(next)
}

#[tokio::test]
async fn external_trigger_bursts_obey_the_native_window() -> Result<(), Box<dyn std::error::Error>>
{
    let (mut state, trigger, _budget) = fixture(1);
    let maximum = state.publication.snapshot().limits.max_publish_requests;
    for _ in 0..64 {
        trigger_once(&mut state, &trigger).await?;
    }
    assert!(
        state.futures.len() <= maximum,
        "external triggers retained {} Publish futures with a window of {maximum}",
        state.futures.len()
    );
    Ok(())
}

#[tokio::test]
async fn backoff_consumes_a_trigger_even_when_it_cannot_publish(
) -> Result<(), Box<dyn std::error::Error>> {
    let (mut state, trigger, _budget) = fixture(1);
    state.futures.try_enqueue(suspended_publish)?;
    state.waiting_for_response = true;
    let next = trigger_once(&mut state, &trigger).await?;
    assert_eq!(
        state.last_external_trigger, next,
        "an unconsumed ready watch would spin while waiting for a response"
    );
    assert_eq!(state.futures.len(), 1);
    Ok(())
}

#[tokio::test]
async fn backoff_with_no_outstanding_request_retires_the_association(
) -> Result<(), Box<dyn std::error::Error>> {
    let (mut state, _trigger, _budget) = fixture(1);
    state.waiting_for_response = true;
    let demand = state.publication.clone();
    let event = timeout(Duration::from_secs(1), state.tick(None, &demand)).await?;
    assert!(matches!(
        event,
        ActivityOrNext::Activity(SubscriptionActivity::FatalFailure(
            StatusCode::BadTooManyPublishRequests
        ))
    ));
    assert!(state.futures.is_empty());
    Ok(())
}

#[tokio::test]
async fn zero_subscriptions_never_create_publish_work() -> Result<(), Box<dyn std::error::Error>> {
    let (mut state, trigger, _budget) = fixture(0);
    trigger_once(&mut state, &trigger).await?;
    assert!(state.futures.is_empty());
    Ok(())
}

#[tokio::test]
async fn more_notifications_does_not_refill_a_shrinking_window(
) -> Result<(), Box<dyn std::error::Error>> {
    let (mut state, _trigger, budget) = fixture(2);
    for _ in 0..3 {
        state.futures.try_enqueue(suspended_publish)?;
    }
    state.futures.try_enqueue(|| ready(Ok(true)).boxed())?;
    budget.subscriptions_changed(1, Duration::from_secs(1));
    let demand = state.publication.clone();
    let event = timeout(Duration::from_secs(1), state.tick(None, &demand)).await?;
    assert!(matches!(
        event,
        ActivityOrNext::Activity(SubscriptionActivity::Publish)
    ));
    assert_eq!(
        state.futures.len(),
        3,
        "a completed request was refilled beyond the smaller current window"
    );
    Ok(())
}

#[test]
fn a_full_window_suspends_an_already_expired_tick() -> Result<(), Box<dyn std::error::Error>> {
    let (mut state, _trigger, _budget) = fixture(1);
    state.futures.try_enqueue(suspended_publish)?;
    state.futures.try_enqueue(suspended_publish)?;
    let past = Instant::now() - Duration::from_secs(1);
    assert!(state
        .wait_for_next_tick(Some(past))
        .now_or_never()
        .is_none());
    Ok(())
}

#[tokio::test]
async fn another_successful_outstanding_reply_releases_server_backoff(
) -> Result<(), Box<dyn std::error::Error>> {
    let (mut state, trigger, _budget) = fixture(1);
    let (reply, receive) = tokio::sync::oneshot::channel();
    state.futures.try_enqueue(|| {
        async move {
            receive.await.map_err(|_| {
                Error::new(
                    StatusCode::BadConnectionClosed,
                    "Publish test response closed",
                )
            })?
        }
        .boxed()
    })?;
    state.futures.try_enqueue(|| {
        ready(Err(Error::new(
            StatusCode::BadTooManyPublishRequests,
            "Peer backoff",
        )))
        .boxed()
    })?;
    let demand = state.publication.clone();
    let first = timeout(Duration::from_secs(1), state.tick(None, &demand)).await?;
    assert!(matches!(
        first,
        ActivityOrNext::Activity(SubscriptionActivity::PublishFailed(
            StatusCode::BadTooManyPublishRequests
        ))
    ));
    assert!(state.waiting_for_response);
    trigger_once(&mut state, &trigger).await?;
    assert_eq!(state.futures.len(), 1);
    reply
        .send(Ok(true))
        .map_err(|_| "Publish consumer disappeared")?;
    let next = timeout(Duration::from_secs(1), state.tick(None, &demand)).await?;
    assert!(matches!(
        next,
        ActivityOrNext::Activity(SubscriptionActivity::Publish)
    ));
    assert!(!state.waiting_for_response);
    assert_eq!(state.futures.len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_fatal_activity_quiesces_the_publisher_until_its_owner_drops_it(
) -> Result<(), Box<dyn std::error::Error>> {
    let (mut state, _trigger, _budget) = fixture(1);
    state.waiting_for_response = true;
    let activity = timeout(Duration::from_secs(1), state.iter_loop()).await?;
    assert!(matches!(
        activity,
        SubscriptionActivity::FatalFailure(StatusCode::BadTooManyPublishRequests)
    ));
    assert!(state.iter_loop().now_or_never().is_none());
    assert!(state.futures.is_empty());
    Ok(())
}

/// Invalid responses and local admission failures cannot silently discard a live baseline.
#[tokio::test]
async fn nonrecoverable_publish_errors_retire_the_original_loop(
) -> Result<(), Box<dyn std::error::Error>> {
    for status in [
        StatusCode::BadUnexpectedError,
        StatusCode::BadDecodingError,
        StatusCode::BadEncodingLimitsExceeded,
        StatusCode::BadSecurityChecksFailed,
    ] {
        let (mut state, _trigger, _budget) = fixture(1);
        state
            .futures
            .try_enqueue(|| ready(Err(Error::from(status))).boxed())?;
        let activity = timeout(Duration::from_secs(1), state.iter_loop()).await?;
        assert!(
            matches!(activity, SubscriptionActivity::FatalFailure(code) if code == status),
            "nonrecoverable {status} left the subscription active: {activity:?}"
        );
        assert!(state.iter_loop().now_or_never().is_none());
    }
    Ok(())
}

/// A server timeout does not prove notification loss and remains a bounded retry.
#[tokio::test]
async fn a_publish_timeout_keeps_the_existing_retry_policy(
) -> Result<(), Box<dyn std::error::Error>> {
    let (mut state, _trigger, _budget) = fixture(1);
    state
        .futures
        .try_enqueue(|| ready(Err(Error::from(StatusCode::BadTimeout))).boxed())?;
    let activity = timeout(Duration::from_secs(1), state.iter_loop()).await?;
    assert!(matches!(
        activity,
        SubscriptionActivity::PublishFailed(StatusCode::BadTimeout)
    ));
    assert!(!state.terminated);
    Ok(())
}
