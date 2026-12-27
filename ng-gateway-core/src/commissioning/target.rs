//! A deployment-owned network scope and a local observation are separate operations.

use super::{task::Job, CommissioningService};
use crate::southward::commissioning::Issuer;
use ng_gateway_domain::{
    domain::commissioning::{
        check_public_config, invalid,
        task::{ChannelScope, Start},
        Authority, Draft,
    },
    error::{auth::AuthError, NGError, NGResult},
};
use ng_gateway_models::commissioning::Protocol;
use ng_gateway_sdk::southward::commissioning::{IsolatedTarget, Limits, ObservationScope, Setup};
#[cfg(unix)]
use nix::{ifaddrs::getifaddrs, net::if_::if_nametoindex};
use serde_json::Value;
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

/// No second task can acquire the same device or OS-bound lab destination.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Exclusive {
    Channel(i32),
    Endpoint(SocketAddr),
}

pub(super) struct Plan {
    pub setup: Setup,
    pub issuer: Issuer,
    pub duration: Duration,
    pub exclusive: Exclusive,
}

/// Validate the exact OS endpoint before every isolated operation. Route
/// selection is independently enforced again on the actual socket.
#[cfg(unix)]
pub(super) fn interface(name: &str, source: IpAddr) -> NGResult<u32> {
    let index = if_nametoindex(name).map_err(|_| invalid("isolated interface is unavailable"))?;
    let mut addresses = getifaddrs().map_err(|_| NGError::ServiceUnavailable)?;
    if index == 0
        || !addresses.any(|record| {
            record.interface_name == name
                && record.address.as_ref().is_some_and(|address| match source {
                    IpAddr::V4(ip) => address
                        .as_sockaddr_in()
                        .is_some_and(|value| value.ip() == ip),
                    IpAddr::V6(ip) => address
                        .as_sockaddr_in6()
                        .is_some_and(|value| value.ip() == ip),
                })
        })
    {
        return Err(invalid(
            "the isolated source address no longer belongs to this interface",
        ));
    }
    Ok(index)
}

#[cfg(not(unix))]
pub(super) fn interface(_: &str, _: IpAddr) -> NGResult<u32> {
    Err(invalid("isolated transport is not supported on this host"))
}

impl Job {
    /// A changed interface name, IP or index invalidates even already accepted work.
    pub(super) fn route(&self) -> NGResult<()> {
        if let Setup::Isolated(target) = &self.setup {
            if interface(&target.interface, target.source_ip)? != target.interface_index {
                return Err(invalid("the isolated interface was replaced"));
            }
        }
        Ok(())
    }
}

/// Do not expand a device-specific request to the whole station when a binding cannot be read.
fn device_scope(
    draft: &Draft,
    scope: &ChannelScope,
    requested: Option<String>,
) -> NGResult<Option<String>> {
    if draft.device_id.is_none() {
        return Ok(requested);
    }
    let identity = match draft.protocol {
        Protocol::Iec104 => scope
            .device
            .as_ref()
            .and_then(|v| v.get("ca"))
            .and_then(Value::as_u64)
            .map(|ca| ca.to_string()),
        Protocol::Iec61850 => scope
            .device
            .as_ref()
            .and_then(|v| v.get("logicalDevice"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        Protocol::OpcUa => draft.device_id.map(|id| id.to_string()),
    }
    .ok_or_else(|| invalid("missing native device identity"))?;
    if requested
        .as_ref()
        .is_some_and(|request| request != &identity)
    {
        return Err(invalid("device scope differs from the installed object"));
    }
    Ok(Some(identity))
}

impl CommissioningService {
    /// Build the operative target only from authenticated local state. No test
    /// flag, disabled channel or protocol advertisement grants network access.
    pub(super) async fn plan(
        &self,
        access: Authority,
        draft: &Draft,
        request: Start,
    ) -> NGResult<Plan> {
        if draft.target.restoration.is_some() {
            return Err(invalid("a historical proposal cannot open a session"));
        }
        let isolated = matches!(request, Start::Connect { .. });
        let existing = if draft.channel_id.is_some() {
            let scope = self
                .store
                .channel_scope(access, draft.version, isolated)
                .await?;
            if Some(scope.desired) != draft.base_revision {
                return Err(NGError::ConfigurationConflict(
                    "review the current installed configuration before acquiring a source".into(),
                ));
            }
            Some(scope)
        } else {
            None
        };
        let limits = Limits {
            page: u32::try_from(self.browse_count.min(1024))?,
            items: u32::try_from(self.limits.max_candidates)?,
            bytes: u32::try_from(self.limits.max_task_bytes)?,
            work: u32::try_from(self.limits.max_candidates.max(1024))?,
        };
        let (setup, driver_id, exclusive, seconds) = match request {
            Start::Observe {
                duration_secs,
                device,
            } => {
                let existing = existing
                    .ok_or_else(|| invalid("no production connection; use an offline source"))?;
                let id = draft
                    .channel_id
                    .ok_or_else(|| invalid("no installed channel"))?;
                if !existing.enabled {
                    return Err(invalid("the channel has no active production traffic"));
                }
                let device = device_scope(draft, &existing, device)?;
                let scope = ObservationScope {
                    channel_id: id,
                    revision: u64::try_from(existing.desired)?,
                    device,
                    duration_ms: duration_secs
                        .checked_mul(1000)
                        .ok_or_else(|| invalid("invalid observation window"))?,
                    limits,
                };
                (
                    Setup::Live(scope),
                    existing.driver_id,
                    Exclusive::Channel(id),
                    duration_secs,
                )
            }
            Start::Connect {
                endpoint,
                duration_secs,
            } => {
                let grant = self
                    .limits
                    .isolated_targets
                    .iter()
                    .find(|item| item.endpoint == endpoint && item.protocol == draft.protocol)
                    .ok_or(AuthError::Forbidden)?;
                let (driver_id, config) =
                    if let Some(existing) = existing {
                        if existing.enabled
                            || draft.channel_id.is_none_or(|id| {
                                self.southward.runtime.index.channels.get(&id).is_none_or(
                                    |installed| {
                                        installed.is_enabled()
                                            || !installed.state.phase.is_disconnected()
                                            || i64::try_from(installed.configuration_revision).ok()
                                                != Some(existing.desired)
                                    },
                                )
                            })
                        {
                            return Err(AuthError::Forbidden.into());
                        }
                        (
                            existing.driver_id,
                            existing.configuration.ok_or(AuthError::Forbidden)?,
                        )
                    } else {
                        let channel = draft.target.channel.as_ref().ok_or_else(|| {
                            invalid("supply a draft channel for the selected endpoint")
                        })?;
                        (channel.driver_id, channel.driver_config.clone())
                    };
                check_public_config(&config)?;
                if !grant.matches(&config) {
                    return Err(AuthError::Forbidden.into());
                }
                let target = IsolatedTarget {
                    protocol: draft.protocol,
                    endpoint,
                    source_ip: grant.source_ip,
                    interface: grant.interface.clone(),
                    interface_index: interface(&grant.interface, grant.source_ip)?,
                    draft_id: draft.version.draft_id,
                    draft_revision: u64::try_from(draft.version.revision)?,
                    config,
                    limits,
                };
                (
                    Setup::Isolated(target),
                    driver_id,
                    Exclusive::Endpoint(endpoint),
                    duration_secs,
                )
            }
        };
        if !(1..=self.limits.max_task_secs).contains(&seconds) {
            return Err(invalid("task duration is outside the configured window"));
        }
        let issuer = Issuer::bind(
            Arc::clone(&self.southward),
            driver_id,
            draft.protocol,
            &setup,
        )?;
        Ok(Plan {
            setup,
            issuer,
            duration: Duration::from_secs(u64::from(seconds)),
            exclusive,
        })
    }
}
