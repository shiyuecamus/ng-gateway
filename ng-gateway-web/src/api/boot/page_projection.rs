//! Numbered page projections from admitted host observations to private wire values.

use crate::{
    ingress::{
        decode::{Failure, Scope},
        input_error,
    },
    response::{error::WebError, WebResult},
};
use ng_gateway_contracts::management::{
    channel::ChannelConnectionPolicyView,
    commissioning::DraftChannelView,
    connection::{
        BackoffView, ConfigurationStateView, ConnectionFailureKind, ConnectionFailurePhase,
        ConnectionFailureView, ConnectionPhase, ConnectionStateView, DecimalU64, RetryBudgetView,
        RetryPolicyView,
    },
};
use ng_gateway_domain::{
    domain::{channel::NewChannel, configuration::ConfigurationState},
    web::input::InputRetention,
};
use ng_gateway_sdk::{
    retry::RetryPolicy,
    supervision::state::{ConnectionState, FailureKind, FailurePhase, Phase},
};
use std::sync::Arc;

/// Keep the native DTO owners while admitting the new row array in the same request.
pub(super) fn rows<T, U>(
    values: Vec<T>,
    retention: &InputRetention,
    project: impl Fn(T) -> U,
) -> WebResult<Vec<U>> {
    let origin = retention.origin();
    origin.check().map_err(input_error)?;
    let mut scope = Scope::new(origin.allocation_budget());
    let mut records = Vec::new();
    for value in values {
        scope
            .push::<_, Failure>(&mut records, project(value))
            .map_err(|_| WebError::TooManyRequests)?;
    }
    retention
        .storage_credit()
        .merge(&mut scope.into_credit())
        .map_err(input_error)?;
    origin.check().map_err(input_error)?;
    Ok(records)
}

/// Copy the semantic configuration state without carrying the ORM enum into the contract.
pub(super) fn configuration_state(state: ConfigurationState) -> ConfigurationStateView {
    match state {
        ConfigurationState::Pending => ConfigurationStateView::Pending,
        ConfigurationState::Activating => ConfigurationStateView::Activating,
        ConfigurationState::Confirming => ConfigurationStateView::Confirming,
        ConfigurationState::Blocked => ConfigurationStateView::Blocked,
        ConfigurationState::Active => ConfigurationStateView::Active,
        ConfigurationState::Disabled => ConfigurationStateView::Disabled,
        ConfigurationState::Failed => ConfigurationStateView::Failed,
    }
}

/// Preserve complete retry values and their full integer widths.
pub(super) fn retry_policy(policy: RetryPolicy) -> RetryPolicyView {
    RetryPolicyView {
        max_attempts: policy.max_attempts,
        initial_interval_ms: DecimalU64(policy.initial_interval_ms),
        max_interval_ms: DecimalU64(policy.max_interval_ms),
        randomization_factor: policy.randomization_factor,
        multiplier: policy.multiplier,
        max_elapsed_time_ms: policy.max_elapsed_time_ms.map(DecimalU64),
    }
}

/// Move an observation into the wire view while keeping its original diagnostic backing.
pub(super) fn connection_state(state: ConnectionState) -> ConnectionStateView {
    ConnectionStateView {
        phase: match state.phase {
            Phase::Disconnected => ConnectionPhase::Disconnected,
            Phase::Connecting => ConnectionPhase::Connecting,
            Phase::Initializing => ConnectionPhase::Initializing,
            Phase::Connected => ConnectionPhase::Connected,
            Phase::Reconnecting => ConnectionPhase::Reconnecting,
            Phase::Failed => ConnectionPhase::Failed,
        },
        attempt: DecimalU64(state.attempt),
        emitted_at_unix_ms: DecimalU64(state.emitted_at_unix_ms),
        phase_entered_at_unix_ms: DecimalU64(state.phase_entered_at_unix_ms),
        backoff: state.backoff.map(|backoff| BackoffView {
            secs: DecimalU64(backoff.as_secs()),
            nanos: backoff.subsec_nanos(),
        }),
        last_failure: state
            .last_failure
            .as_deref()
            .map(|report| ConnectionFailureView {
                phase: match report.phase {
                    FailurePhase::Connect => ConnectionFailurePhase::Connect,
                    FailurePhase::Init => ConnectionFailurePhase::Init,
                    FailurePhase::Run => ConnectionFailurePhase::Run,
                },
                kind: match report.kind {
                    FailureKind::Retryable => ConnectionFailureKind::Retryable,
                    FailureKind::Fatal => ConnectionFailureKind::Fatal,
                    FailureKind::Stop => ConnectionFailureKind::Stop,
                    FailureKind::ShutdownIncomplete => ConnectionFailureKind::ShutdownIncomplete,
                },
                summary: Arc::clone(&report.summary),
                code: report.code.as_ref().map(Arc::clone),
            }),
        budget: RetryBudgetView {
            exhausted: state.budget.exhausted,
            remaining_hint: state.budget.remaining_hint,
        },
    }
}

/// Use the same exact connection timeouts in a draft and its recovered engineering worksheet.
pub(super) fn draft_channel(c: NewChannel) -> DraftChannelView {
    DraftChannelView {
        name: c.name,
        driver_id: c.driver_id,
        collection_type: c.collection_type as i16,
        period: c.period,
        report_type: c.report_type as i16,
        status: c.status as i16,
        driver_config: c.driver_config,
        connection_policy: ChannelConnectionPolicyView {
            connect_timeout_ms: DecimalU64(c.connection_policy.connect_timeout_ms),
            read_timeout_ms: DecimalU64(c.connection_policy.read_timeout_ms),
            write_timeout_ms: DecimalU64(c.connection_policy.write_timeout_ms),
            backoff: retry_policy(c.connection_policy.backoff),
        },
    }
}
