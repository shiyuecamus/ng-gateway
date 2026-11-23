//! Quota catalog and startup-validated field changes for the original event bus.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, NorthwardEventsQuotaSnapshot,
    QuotaAmount, QuotaEffectMode, QuotaUnit,
};
use crate::settings::{Northward, NorthwardEventQuotaLimits, Settings};
use ng_gateway_error::{NGError, NGResult};
use serde::{Deserialize, Serialize};

/// Exact editable TOML leaves for the original command and RPC event policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NorthwardEventsQuotaKey {
    /// Maximum retained events across the current and draining queues.
    EventsMaxPending,
    /// Maximum retained logical encoded bytes.
    EventsMaxBytes,
    /// Encoding bound captured at the start of an event.
    EventMaxBytes,
    /// Maximum concurrent gateway handlers.
    EventsMaxInFlight,
    /// JSON nesting bound captured at the start of an event.
    EventMaxDepth,
}

impl NorthwardEventsQuotaKey {
    /// Effective value sampled from the original event bus.
    pub fn running(self, snapshot: &NorthwardEventsQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::EventsMaxPending => snapshot.pending.limit,
            Self::EventsMaxBytes => snapshot.bytes.limit,
            Self::EventMaxBytes => snapshot.max_event_bytes,
            Self::EventsMaxInFlight => snapshot.execution.limit,
            Self::EventMaxDepth => snapshot.max_json_depth,
        }
    }
}

impl GlobalQuotaKey for NorthwardEventsQuotaKey {
    type Values = NorthwardEventQuotaLimits;
    const ALL: &'static [Self] = &[
        Self::EventsMaxPending,
        Self::EventsMaxBytes,
        Self::EventMaxBytes,
        Self::EventsMaxInFlight,
        Self::EventMaxDepth,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::EventsMaxPending => "events_max_pending",
            Self::EventsMaxBytes => "events_max_bytes",
            Self::EventMaxBytes => "event_max_bytes",
            Self::EventsMaxInFlight => "events_max_in_flight",
            Self::EventMaxDepth => "event_max_depth",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        match self {
            Self::EventsMaxPending | Self::EventsMaxBytes | Self::EventsMaxInFlight => {
                QuotaEffectMode::HotAdmission
            }
            Self::EventMaxBytes | Self::EventMaxDepth => QuotaEffectMode::HotNextOperation,
        }
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::EventsMaxPending | Self::EventsMaxInFlight => QuotaUnit::Count,
            Self::EventMaxBytes | Self::EventsMaxBytes => QuotaUnit::Bytes,
            Self::EventMaxDepth => QuotaUnit::Depth,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        let max = match self {
            Self::EventMaxDepth => NorthwardEventQuotaLimits::MAX_JSON_DEPTH,
            _ => NorthwardEventQuotaLimits::MAX_AGGREGATE,
        };
        (QuotaAmount(1), max.into())
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::EventsMaxPending => policy.max_pending,
            Self::EventsMaxBytes => policy.max_bytes,
            Self::EventMaxBytes => policy.max_event_bytes,
            Self::EventsMaxInFlight => policy.max_in_flight,
            Self::EventMaxDepth => policy.max_json_depth,
        }
        .into()
    }
}

impl NorthwardEventsQuotaSnapshot {
    /// Confirm every running field independently of live occupancy and refusals.
    pub fn has_policy(&self, policy: &NorthwardEventQuotaLimits) -> bool {
        NorthwardEventsQuotaKey::ALL
            .iter()
            .all(|key| key.running(self) == key.configured(policy))
    }
}

/// Exact count, encoded-size and JSON-policy changes, preserving omitted fields.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NorthwardEventsQuotaPatch {
    /// Maximum retained events.
    pub events_max_pending: Option<QuotaAmount>,
    /// Maximum retained encoded bytes.
    pub events_max_bytes: Option<QuotaAmount>,
    /// Maximum encoded size of one event.
    pub event_max_bytes: Option<QuotaAmount>,
    /// Maximum executing handlers.
    pub events_max_in_flight: Option<QuotaAmount>,
    /// Maximum JSON nesting.
    pub event_max_depth: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for NorthwardEventsQuotaPatch {
    type Values = NorthwardEventQuotaLimits;
    type Key = NorthwardEventsQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["general", "northward"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::NorthwardEvents;

    fn values(settings: &Settings) -> Self::Values {
        (&settings.general.northward).into()
    }

    fn defaults() -> Self::Values {
        (&Northward::default()).into()
    }

    fn validate(policy: &Self::Values) -> NGResult<()> {
        policy.validate()
    }

    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
        [
            self.events_max_pending,
            self.events_max_bytes,
            self.event_max_bytes,
            self.events_max_in_flight,
            self.event_max_depth,
        ]
        .into_iter()
        .zip(Self::Key::ALL.iter().copied())
        .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut previous: Self::Values) -> NGResult<Self::Values> {
        for (key, value) in self.entries() {
            let (min, max) = key.bounds();
            let invalid = || {
                NGError::ConfigurationError(format!(
                    "{} is outside the supported range",
                    key.as_str()
                ))
            };
            if !(min.0..=max.0).contains(&value.0) {
                return Err(invalid());
            }
            let native = usize::try_from(value.0).map_err(|_| invalid())?;
            match key {
                NorthwardEventsQuotaKey::EventsMaxPending => previous.max_pending = native,
                NorthwardEventsQuotaKey::EventsMaxBytes => previous.max_bytes = native,
                NorthwardEventsQuotaKey::EventMaxBytes => previous.max_event_bytes = native,
                NorthwardEventsQuotaKey::EventsMaxInFlight => previous.max_in_flight = native,
                NorthwardEventsQuotaKey::EventMaxDepth => previous.max_json_depth = native,
            }
        }
        previous.validate()?;
        Ok(previous)
    }
}
