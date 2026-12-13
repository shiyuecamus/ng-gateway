use super::*;
use ng_gateway_common::metrics::NGMetricsHub;
use ng_gateway_models::generation::RouteGeneration;
use ng_gateway_native::{budget::HostBudgetProvider, observer::ObserverProvider};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    ffi::{
        abi::{NgByteSlice, NG_OBSERVER_STATE, NG_STATUS_INVALID_BUFFER, NG_STATUS_RESOURCE_LIMIT},
        observer::NativeObserver,
    },
    supervision::state::{FailureKind, FailurePhase},
};
use std::error::Error;

#[test]
fn native_reports_preserve_app_state_and_metrics() -> Result<(), Box<dyn Error>> {
    let metrics = NGMetricsHub::new()?;
    let queue = QueuePolicy::default();
    let io = AppIo::new(&metrics, 701, 71, queue, RouteGeneration::initial())?;
    let other = AppIo::new(&metrics, 702, 71, queue, RouteGeneration::initial())?;
    let mut transitions = io.conn_state.subscribe();
    let other_transitions = other.conn_state.subscribe();
    let owner = NorthwardAppObserverFactory::new(701, &io, queue).create_northward(
        NorthwardObserverLabels {
            app_id: 701,
            plugin_kind: Arc::<str>::from("native-observer-fixture"),
        },
    );
    let original = ByteBudget::try_new(64 * 1024)?;
    let baseline = original.used_bytes();
    let provider = ObserverProvider::new(&original, owner)?;
    // SAFETY: The provider stays installed while this SDK observer retains its table.
    let sdk = HostBudgetProvider::retained_sdk(&original)?;
    // SAFETY: The observer provider is retained while its SDK adapter acquires the callback context.
    let observer = unsafe { NativeObserver::from_abi(provider.callbacks(), &sdk) }
        .map_err(|status| format!("fixture observer retain status {status}"))?;
    let exact = (1 << 53) + 17;
    let connected = ConnectionState::new(Phase::Connected, exact, u64::MAX, exact);
    observer.on_state(&connected);
    assert_eq!(io.conn_state.latest.load().phase, Phase::Connected);
    assert_eq!(io.conn_state.latest.load().attempt, exact);
    assert_eq!(io.conn_state.latest.load().emitted_at_unix_ms, u64::MAX);
    assert_eq!(other.conn_state.latest.load().phase, Phase::Disconnected);
    assert!(transitions.has_changed()?);
    assert!(!other_transitions.has_changed()?);
    assert!(Arc::ptr_eq(
        &io.conn_state.latest.load(),
        &transitions.borrow_and_update()
    ));

    let failure = FailureReport {
        phase: FailurePhase::Run,
        kind: FailureKind::Retryable,
        summary: Arc::<str>::from("native fixture failure"),
        code: Some(Arc::<str>::from("fixture")),
    };
    observer.on_failure(&failure);
    assert!(io.prom.snapshot().last_error.is_some());
    assert!(other.prom.snapshot().last_error.is_none());
    let pause = Duration::new(3, 29);
    let mut retrying = ConnectionState::new(Phase::Reconnecting, exact + 1, exact, exact);
    retrying.backoff = Some(pause);
    retrying.last_failure = Some(Arc::new(failure));
    retrying.budget.remaining_hint = Some(2);
    observer.on_backoff(pause, &retrying.budget);
    observer.on_state(&retrying);
    observer.on_state(&retrying);
    assert_eq!(io.prom.snapshot().retries, 1);
    assert_eq!(other.prom.snapshot().retries, 0);
    assert_eq!(io.conn_state.latest.load().backoff, Some(pause));
    assert_eq!(io.conn_state.latest.load().budget.remaining_hint, Some(2));

    let callbacks = provider.callbacks();
    let report = callbacks
        .report
        .ok_or("fixture observer report callback is missing")?;
    // SAFETY: The retained observer keeps the actual context live during both borrows.
    assert_eq!(
        // SAFETY: The observer remains installed and the payload lives through the synchronous report.
        unsafe {
            report(
                callbacks.owner.context,
                NG_OBSERVER_STATE,
                NgByteSlice::from_static(b"{"),
            )
        },
        NG_STATUS_INVALID_BUFFER,
    );
    let used = original.used_bytes();
    let pressure = original
        .reserve(original.limit() - used)
        .ok_or("fixture budget pressure refused")?;
    // SAFETY: The original context remains retained while admission rejects this input.
    assert_eq!(
        // SAFETY: The retained observer owns this callback context until the report returns.
        unsafe {
            report(
                callbacks.owner.context,
                NG_OBSERVER_STATE,
                NgByteSlice::from_static(b"{}"),
            )
        },
        NG_STATUS_RESOURCE_LIMIT,
    );
    drop(pressure);
    provider.close();
    observer.on_state(&connected);
    assert_eq!(io.conn_state.latest.load().phase, Phase::Reconnecting);
    assert_eq!(io.prom.snapshot().retries, 1);
    drop(observer);
    drop(sdk);
    drop(provider);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}
