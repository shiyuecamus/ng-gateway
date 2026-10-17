//! Exercise the actual generic loop under a suspended Publish consumer.

use super::*;
use futures::{
    future::{pending, ready, BoxFuture},
    FutureExt,
};
use std::time::Duration;
use tokio::{sync::watch, time::timeout};

/// No scheduled tick competes with the explicit trigger or response under test.
struct NoScheduledTick;
impl SubscriptionCache for NoScheduledTick {
    fn next_publish_time(&mut self, _: bool) -> Option<Instant> {
        None
    }
}

/// The public loop supports a consumer that deliberately applies backpressure.
fn suspended_publish() -> BoxFuture<'static, Result<bool, StatusCode>> {
    pending().boxed()
}

type LoopState = SubscriptionEventLoopState<
    BoxFuture<'static, Result<bool, StatusCode>>,
    fn() -> BoxFuture<'static, Result<bool, StatusCode>>,
    NoScheduledTick,
>;

/// Construct the native state machine with one ordinary one-second subscription.
fn fixture(
    subscriptions: usize,
) -> (
    LoopState,
    watch::Sender<Instant>,
    watch::Sender<PublishLimits>,
) {
    let (trigger, receiver) = watch::channel(Instant::now());
    let mut limits = PublishLimits::new(PublishLimits::DEFAULT_MAX_PENDING_REQUESTS);
    limits.update_subscriptions(subscriptions, Duration::from_secs(1));
    let (budget, budget_rx) = watch::channel(limits);
    (
        SubscriptionEventLoopState::new(1, receiver, budget_rx, suspended_publish, NoScheduledTick),
        trigger,
        budget,
    )
}

/// Advance the monotonic trigger identity without depending on elapsed wall time.
async fn trigger_once(
    state: &mut LoopState,
    trigger: &watch::Sender<Instant>,
) -> Result<Instant, Box<dyn std::error::Error>> {
    let next = *trigger.borrow() + Duration::from_nanos(1);
    trigger.send_replace(next);
    let mut receiver = state.trigger_publish_recv.clone();
    timeout(Duration::from_secs(1), state.tick(None, &mut receiver)).await?;
    Ok(next)
}

#[tokio::test]
async fn external_trigger_bursts_obey_the_native_window() -> Result<(), Box<dyn std::error::Error>>
{
    let (mut state, trigger, _budget) = fixture(1);
    let maximum = state.publish_limits_rx.borrow().max_publish_requests;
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
    state.futures.push(suspended_publish());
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
    let mut receiver = state.trigger_publish_recv.clone();
    let event = timeout(Duration::from_secs(1), state.tick(None, &mut receiver)).await?;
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
        state.futures.push(suspended_publish());
    }
    state.futures.push(ready(Ok(true)).boxed());
    let mut smaller = PublishLimits::new(PublishLimits::DEFAULT_MAX_PENDING_REQUESTS);
    smaller.update_subscriptions(1, Duration::from_secs(1));
    budget.send_replace(smaller);
    let mut receiver = state.trigger_publish_recv.clone();
    let event = timeout(Duration::from_secs(1), state.tick(None, &mut receiver)).await?;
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
fn a_full_window_suspends_an_already_expired_tick() {
    let (state, _trigger, _budget) = fixture(1);
    state.futures.push(suspended_publish());
    state.futures.push(suspended_publish());
    let past = Instant::now() - Duration::from_secs(1);
    assert!(state
        .wait_for_next_tick(Some(past))
        .now_or_never()
        .is_none());
}

#[tokio::test]
async fn another_successful_outstanding_reply_releases_server_backoff(
) -> Result<(), Box<dyn std::error::Error>> {
    let (mut state, trigger, _budget) = fixture(1);
    let (reply, receive) = tokio::sync::oneshot::channel();
    state
        .futures
        .push(async move { receive.await.map_err(|_| StatusCode::BadConnectionClosed)? }.boxed());
    state
        .futures
        .push(ready(Err(StatusCode::BadTooManyPublishRequests)).boxed());
    let mut receiver = state.trigger_publish_recv.clone();
    let first = timeout(Duration::from_secs(1), state.tick(None, &mut receiver)).await?;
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
    let next = timeout(Duration::from_secs(1), state.tick(None, &mut receiver)).await?;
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
