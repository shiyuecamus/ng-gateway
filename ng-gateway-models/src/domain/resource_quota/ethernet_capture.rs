//! Typed policy and running witness for the original host Ethernet capture registry.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
    QuotaUsage,
};
use crate::settings::{EthernetCaptureQuotaLimits, Settings, Southward};
use chrono::{DateTime, Utc};
use ng_gateway_error::{NGError, NGResult};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Startup fields owned by the original Ethernet capture registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EthernetCaptureQuotaKey {
    /// Maximum simultaneously retained Ethernet interface leases.
    EthernetCaptureMaxInterfaces,
    /// Shared bytes across physical capture and retained models/runtime.
    EthernetCaptureMaxBytes,
}

impl EthernetCaptureQuotaKey {
    /// Read the actual lease limits from the original registry snapshot.
    pub fn running(self, sample: &EthernetCaptureQuotaSnapshot) -> QuotaAmount {
        match self {
            Self::EthernetCaptureMaxInterfaces => sample.interfaces.limit,
            Self::EthernetCaptureMaxBytes => sample.bytes.limit,
        }
    }
}

impl GlobalQuotaKey for EthernetCaptureQuotaKey {
    type Values = EthernetCaptureQuotaLimits;
    const ALL: &'static [Self] = &[
        Self::EthernetCaptureMaxInterfaces,
        Self::EthernetCaptureMaxBytes,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::EthernetCaptureMaxInterfaces => "ethernet_capture_max_interfaces",
            Self::EthernetCaptureMaxBytes => "ethernet_capture_max_bytes",
        }
    }

    fn effect(self) -> QuotaEffectMode {
        QuotaEffectMode::RestartProcess
    }

    fn unit(self) -> QuotaUnit {
        match self {
            Self::EthernetCaptureMaxInterfaces => QuotaUnit::Count,
            Self::EthernetCaptureMaxBytes => QuotaUnit::Bytes,
        }
    }

    fn bounds(self) -> (QuotaAmount, QuotaAmount) {
        match self {
            Self::EthernetCaptureMaxInterfaces => (
                QuotaAmount(1),
                EthernetCaptureQuotaLimits::MAX_INTERFACES.into(),
            ),
            Self::EthernetCaptureMaxBytes => (
                QuotaAmount(1),
                QuotaAmount((usize::MAX as u64).min(i64::MAX as u64)),
            ),
        }
    }

    fn configured(self, policy: &Self::Values) -> QuotaAmount {
        match self {
            Self::EthernetCaptureMaxInterfaces => policy.max_interfaces.into(),
            Self::EthernetCaptureMaxBytes => policy.max_bytes.into(),
        }
    }
}

/// Desired file values to be bound by verified startup of the real capture owner.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EthernetCaptureQuotaPatch {
    /// Proposed startup interface bound.
    pub ethernet_capture_max_interfaces: Option<QuotaAmount>,
    /// Proposed startup byte bound.
    pub ethernet_capture_max_bytes: Option<QuotaAmount>,
}

impl GlobalQuotaPatch for EthernetCaptureQuotaPatch {
    type Values = EthernetCaptureQuotaLimits;
    type Key = EthernetCaptureQuotaKey;
    const TABLE_PATH: &'static [&'static str] = &["general", "southward"];
    const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::EthernetCapture;
    const REQUIRES_PROCESS_RESTART: bool = true;

    fn values(settings: &Settings) -> Self::Values {
        (&settings.general.southward).into()
    }

    fn defaults() -> Self::Values {
        (&Southward::default()).into()
    }

    fn validate(policy: &Self::Values) -> NGResult<()> {
        policy.validate()
    }

    fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
        [
            self.ethernet_capture_max_interfaces,
            self.ethernet_capture_max_bytes,
        ]
        .into_iter()
        .zip(Self::Key::ALL.iter().copied())
        .filter_map(|(value, key)| value.map(|value| (key, value)))
    }

    fn desired(self, mut previous: Self::Values) -> NGResult<Self::Values> {
        for (key, amount) in self.entries() {
            let (min, max) = key.bounds();
            if !(min.0..=max.0).contains(&amount.0) {
                return Err(NGError::ConfigurationError(format!(
                    "{} is outside the supported range",
                    key.as_str()
                )));
            }
            match key {
                EthernetCaptureQuotaKey::EthernetCaptureMaxInterfaces => {
                    previous.max_interfaces = usize::try_from(amount.0)?;
                }
                EthernetCaptureQuotaKey::EthernetCaptureMaxBytes => {
                    previous.max_bytes = usize::try_from(amount.0)?;
                }
            }
        }
        previous.validate()?;
        Ok(previous)
    }
}

/// Actual original capture registry admission, separate from network traffic or link health.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EthernetCaptureQuotaSnapshot {
    /// Identity of the process's actual Ethernet capture registry.
    pub owner_id: Uuid,
    /// Startup policy revision of the original registry.
    pub policy_revision: QuotaAmount,
    /// Time at which the original registry was observed.
    pub sampled_at: DateTime<Utc>,
    /// Whether the process can admit new capture leases.
    pub accepting: bool,
    /// Exclusive leases, including interfaces retained through retirement.
    pub interfaces: QuotaUsage,
    /// One shared limit for captures, models and runtime leases.
    pub bytes: QuotaUsage,
    /// Portion of the shared reservation held by native capture owners.
    pub capture_bytes: QuotaAmount,
    /// Portion held independently by the model, source and staging owners.
    pub runtime_bytes: QuotaAmount,
    /// Refused re-acquisition of a still-owned interface.
    pub refused_occupied_interface: QuotaAmount,
    /// Refused distinct interfaces at the actual interface limit.
    pub refused_interface_count: QuotaAmount,
    /// Refused native capture leases at the shared byte limit.
    pub refused_capture_bytes: QuotaAmount,
    /// Refused model, source or staging leases at the shared byte limit.
    pub refused_runtime_bytes: QuotaAmount,
}

impl EthernetCaptureQuotaSnapshot {
    /// Verify all requested limits against the current startup registry.
    pub fn has_policy(&self, policy: &EthernetCaptureQuotaLimits) -> bool {
        EthernetCaptureQuotaKey::ALL
            .iter()
            .all(|key| key.running(self) == key.configured(policy))
    }
}
