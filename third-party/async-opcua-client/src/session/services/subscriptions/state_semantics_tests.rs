//! Actual client cache semantics; no network peer is substituted for the state under test.

use super::*;
use crate::session::services::subscriptions::SubscriptionCallbacks;
use std::num::NonZeroUsize;

/// The real client cache and its original Publish demand watch.
fn fixture() -> (SubscriptionState, SharedDecoded<PublicationDemand>) {
    let root95 =
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
    let budget = ng_gateway_runtime::admission::ByteBudget::try_new(
        root95.checked_add(65536).expect("test quota total"),
    )
    .expect("test budget admission");
    let demand =
        PublicationDemand::new(&budget, NonZeroUsize::MIN).expect("admitted publication fixture");
    (
        SubscriptionState::new(Duration::from_nanos(1), demand.clone(), &budget, 1024),
        demand,
    )
}

/// Install a real subscription with distinct keepalive and lifetime counters.
fn subscription(
    budget: ng_gateway_runtime::admission::ByteBudget,
    enabled: bool,
) -> opcua_types::EncodingResult<Subscription> {
    Ok(Subscription::new(
        7,
        Duration::from_micros(125),
        300,
        3,
        0,
        0,
        enabled,
        {
            let callback_budget = budget.clone();
            crate::callback::SubscriptionCallback::build(
                DecodeScope::new(&callback_budget),
                |scope| SubscriptionCallbacks::new(scope, |_| {}, |_, _| {}, |_, _| {}),
            )?
        },
    ))
}

/// Exercise the canonical installation while retaining the same actual cache and original watch.
fn install(
    state: SubscriptionState,
    subscription: Subscription,
) -> opcua_types::EncodingResult<SubscriptionState> {
    let state = opcua_core::sync::Mutex::new(state);
    SubscriptionState::install(&state, subscription)?;
    Ok(state.into_inner())
}

/// Exercise the actual immutable job after preparation's mutable borrow has ended.
fn notify(
    state: &mut SubscriptionState,
    id: u32,
    message: &NotificationMessage,
    available: &[u32],
) -> opcua_types::EncodingResult<()> {
    let dispatch = state.prepare_notification(id, message, available)?;
    if let Some(dispatch) = dispatch {
        dispatch.dispatch(message);
    }
    Ok(())
}

#[test]
fn empty_keepalive_never_acknowledges_the_next_data_sequence() -> opcua_types::EncodingResult<()> {
    let (mut state, _observer) = fixture();
    let budget = state.allocation_budget.clone();
    let model = subscription(budget.clone(), true)?;
    state = install(state, model)?;
    for data in [None, Some(Vec::new())] {
        notify(
            &mut state,
            7,
            &NotificationMessage {
                sequence_number: 41,
                notification_data: data,
                ..Default::default()
            },
            &[41],
        )?;
        assert!(
            state
                .acknowledgements
                .snapshot()?
                .request_values()?
                .is_empty(),
            "keepalive acknowledged the next data sequence before the notification existed"
        );
    }
    Ok(())
}

#[test]
fn disabled_subscription_keepalive_uses_its_keepalive_counter_and_exact_duration(
) -> opcua_types::EncodingResult<()> {
    let (mut state, _observer) = fixture();
    let budget = state.allocation_budget.clone();
    let model = subscription(budget.clone(), false)?;
    state = install(state, model)?;
    assert_eq!(
        state.next_publish_time(),
        state.last_publish.checked_add(Duration::from_micros(375))
    );
    Ok(())
}

#[test]
fn modify_and_mode_changes_refresh_the_actual_publish_demand_watch(
) -> opcua_types::EncodingResult<()> {
    let (mut state, observer) = fixture();
    let budget = state.allocation_budget.clone();
    let model = subscription(budget.clone(), true)?;
    state = install(state, model)?;
    let before = observer.snapshot().limits.publish_interval;
    assert_eq!(before, Duration::from_micros(125));
    state.modify_subscription(
        7,
        super::super::revision::SubscriptionRevision::try_from((0.25, 300, 3))?,
        0,
        0,
    )?;
    assert_eq!(
        observer.snapshot().limits.publish_interval,
        Duration::from_micros(250),
        "ModifySubscription kept the previous native demand interval"
    );
    state.set_publishing_mode(&[7], false)?;
    assert_eq!(
        observer.snapshot().limits.publish_interval,
        Duration::ZERO,
        "disabled publishing still contributed an active data interval"
    );
    state.set_publishing_mode(&[7], true)?;
    assert_eq!(
        observer.snapshot().limits.publish_interval,
        Duration::from_micros(250)
    );
    Ok(())
}

/// Keepalive never carries data; a server without retransmission support must not receive ACKs.
#[test]
fn data_acknowledgement_respects_actual_retransmission_support() -> opcua_types::EncodingResult<()>
{
    let (mut state, _observer) = fixture();
    let budget = state.allocation_budget.clone();
    let model = subscription(budget.clone(), true)?;
    state = install(state, model)?;
    let snapshot = state.acknowledgements.snapshot()?.request_values()?;
    let budget = snapshot.allocation_budget().clone();
    drop(snapshot);
    let data = opcua_types::extension_object::ExtensionObject::build(
        opcua_types::admission::DecodeScope::new(&budget),
        |_| Ok(opcua_types::StatusChangeNotification::default()),
    )?;
    let notification = NotificationMessage {
        sequence_number: 41,
        notification_data: Some(vec![data]),
        ..Default::default()
    };
    notify(&mut state, 7, &notification, &[])?;
    assert!(state
        .acknowledgements
        .snapshot()?
        .request_values()?
        .is_empty());
    notify(&mut state, 7, &notification, &[41])?;
    let acknowledged = state.acknowledgements.snapshot()?.request_values()?;
    assert_eq!(acknowledged.len(), 1);
    assert_eq!(
        (
            acknowledged[0].subscription_id,
            acknowledged[0].sequence_number
        ),
        (7, 41)
    );
    Ok(())
}

/// A disabled subscription's earlier keepalive still bounds a mixed active/disabled cache.
#[test]
fn mixed_subscription_schedule_uses_the_earliest_data_or_keepalive_deadline(
) -> opcua_types::EncodingResult<()> {
    let (mut state, _observer) = fixture();
    let budget = state.allocation_budget.clone();
    let model = subscription(budget.clone(), true)?;
    state = install(state, model)?;
    state = install(
        state,
        Subscription::new(8, Duration::from_micros(10), 300, 3, 0, 0, false, {
            let callback_budget = budget.clone();
            crate::callback::SubscriptionCallback::build(
                DecodeScope::new(&callback_budget),
                |scope| SubscriptionCallbacks::new(scope, |_| {}, |_, _| {}, |_, _| {}),
            )?
        }),
    )?;
    assert_eq!(
        state.next_publish_time(),
        state.last_publish.checked_add(Duration::from_micros(30))
    );
    Ok(())
}

/// Unschedulable peer/cache durations cannot panic the actual monotonic timer path.
#[test]
fn overflowing_keepalive_duration_never_panics_or_wraps_a_monotonic_deadline(
) -> opcua_types::EncodingResult<()> {
    let (mut state, _observer) = fixture();
    let budget = state.allocation_budget.clone();
    state = install(
        state,
        Subscription::new(7, Duration::MAX, 300, 3, 0, 0, false, {
            let callback_budget = budget.clone();
            crate::callback::SubscriptionCallback::build(
                DecodeScope::new(&callback_budget),
                |scope| SubscriptionCallbacks::new(scope, |_| {}, |_, _| {}, |_, _| {}),
            )?
        }),
    )?;
    assert!(state.next_publish_time().is_none());
    Ok(())
}

/// A surviving metadata observer keeps its original credit; replacement admission includes both owners.
#[test]
fn resident_item_metadata_keeps_original_domain_through_last_observer_and_rejects_peak(
) -> opcua_types::EncodingResult<()> {
    let root96 =
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
    let budget = ng_gateway_runtime::admission::ByteBudget::try_new(
        root96.checked_add(8192).expect("test quota total"),
    )
    .expect("test budget admission");
    let node =
        opcua_types::ReadValueId::new_value(opcua_types::NodeId::new(2, "original/metadata/node"));
    let properties = super::super::ItemProperties::build(
        &node,
        &opcua_types::extension_object::ExtensionObject::null(),
        &opcua_types::extension_object::ExtensionObject::null(),
        &budget,
    )?;
    let observer = properties.clone();
    let retained = budget.used_bytes();
    assert!(retained > root96);
    assert!(observer.is_admitted_by(&budget));
    let mut pressure = ng_gateway_runtime::admission::ByteLease::new(budget.clone());
    assert!(pressure.grow(budget.limit() - retained));
    let replacement = super::super::ItemProperties::build(
        &node,
        &opcua_types::extension_object::ExtensionObject::null(),
        &opcua_types::extension_object::ExtensionObject::null(),
        &budget,
    );
    assert!(
        matches!(replacement,Err(ref error)if error.status()==StatusCode::BadEncodingLimitsExceeded)
    );
    assert_eq!(observer.item_to_monitor, node);
    drop(pressure);
    drop(properties);
    assert_eq!(budget.used_bytes(), retained);
    drop(observer);
    assert_eq!(budget.used_bytes(), root96);
    Ok(())
}

/// Resource rejection cannot destroy an application capture while holding the original cache mutex.
#[test]
fn rejected_subscription_registration_retires_capture_after_original_state_unlock(
) -> opcua_types::EncodingResult<()> {
    struct Witness {
        state: std::sync::Weak<opcua_core::sync::Mutex<SubscriptionState>>,
        seen: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }
    impl Drop for Witness {
        fn drop(&mut self) {
            let unlocked = self
                .state
                .upgrade()
                .is_some_and(|state| state.try_lock().is_some());
            self.seen
                .store(unlocked, std::sync::atomic::Ordering::Release);
        }
    }
    let (state, observer) = fixture();
    let budget = state.allocation_budget.clone();
    let baseline = budget.used_bytes();
    let original_trigger = observer.snapshot().trigger;
    let state = std::sync::Arc::new(opcua_core::sync::Mutex::new(state));
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let witness = Witness {
        state: std::sync::Arc::downgrade(&state),
        seen: std::sync::Arc::clone(&seen),
    };
    let subscription = Subscription::new(7, Duration::from_millis(1), 300, 3, 0, 0, true, {
        let callback_budget = budget.clone();
        crate::callback::SubscriptionCallback::build(DecodeScope::new(&callback_budget), |scope| {
            SubscriptionCallbacks::new(
                scope,
                |_| {},
                move |_, _| {
                    let _capture = &witness;
                },
                |_, _| {},
            )
        })?
    });
    let mut pressure = ng_gateway_runtime::admission::ByteLease::new(budget.clone());
    assert!(pressure.grow(budget.limit() - budget.used_bytes()));
    let result = SubscriptionState::install(&state, subscription);
    assert!(matches!(result,Err(error)if error.status()==StatusCode::BadEncodingLimitsExceeded));
    assert!(
        seen.load(std::sync::atomic::Ordering::Acquire),
        "rejected application capture retired while its original cache was locked"
    );
    assert_eq!(state.lock().len(), 0);
    assert_eq!(observer.snapshot().limits.subscriptions, 0);
    drop(pressure);
    assert_eq!(
        budget.used_bytes(),
        baseline,
        "the rejected callback must return its admitted storage"
    );

    drop(state);
    assert!(observer.is_admitted_by(&budget));
    let publication = observer.snapshot();
    assert_eq!(publication.trigger, original_trigger);
    assert_eq!(publication.limits.publish_interval, Duration::ZERO);
    assert_eq!(publication.limits.max_publish_requests, 0);
    drop(observer);
    assert_eq!(
        budget.used_bytes(),
        ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}
