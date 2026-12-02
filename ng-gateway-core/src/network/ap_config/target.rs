//! Native AP target identity, physical-radio independence and actual channel-query ownership.

use super::{current::CurrentApFiles, update::Interface};
use ng_gateway_domain::{
    domain::network::{ApMode, NetworkCapabilities},
    error::{
        network::{ApFileFault, ApFileStage},
        NGResult,
    },
};
use std::io;

/// One selected interface and its actual phy remain borrowed from the same input snapshot.
pub(super) struct ApTarget<'a> {
    /// Display writes an existing or virtual name directly into admitted candidate bytes.
    pub(super) interface: Interface<'a>,
    /// Only this physical radio may supply AP channel availability.
    pub(super) phy: &'a str,
}

impl<'a> ApTarget<'a> {
    /// A second interface on the same phy is never a second independent wireless card.
    pub(super) fn select(env: &'a str, caps: &'a NetworkCapabilities) -> NGResult<Self> {
        if !caps.can_manage_ap || caps.ap_mode == ApMode::Unavailable {
            return Err(unusable());
        }
        let sta_name = CurrentApFiles::value(env, "STA_IFACE", true).ok_or_else(unusable)?;
        Interface::Existing(sta_name)
            .validate()
            .map_err(|_| unusable())?;
        let sta = caps
            .wireless_interfaces
            .iter()
            .find(|value| value.name == sta_name && value.supports_sta() && !value.phy.is_empty())
            .ok_or_else(unusable)?;
        let configured = CurrentApFiles::value(env, "AP_IFACE", true);
        let (interface, phy) = match caps.ap_mode {
            ApMode::DedicatedCard => {
                let suitable =
                    |value: &&ng_gateway_domain::domain::network::WirelessInterfaceCapability| {
                        value.name != sta.name
                            && !value.phy.is_empty()
                            && value.phy != sta.phy
                            && value.supports_ap()
                    };
                let preferred = caps
                    .wireless_interfaces
                    .iter()
                    .filter(suitable)
                    .find(|value| Some(value.name.as_str()) == configured);
                let selected = preferred
                    .or_else(|| {
                        caps.wireless_interfaces
                            .iter()
                            .filter(suitable)
                            .min_by(|left, right| left.name.cmp(&right.name))
                    })
                    .ok_or_else(unusable)?;
                (
                    Interface::Existing(selected.name.as_str()),
                    selected.phy.as_str(),
                )
            }
            ApMode::Concurrent => {
                if !sta.supports_ap() || !sta.supports_sta_ap_concurrent {
                    return Err(unusable());
                }
                let existing = configured.filter(|name| *name != sta_name).filter(|name| {
                    caps.wireless_interfaces
                        .iter()
                        .find(|value| value.name == *name)
                        .is_none_or(|value| value.phy == sta.phy && value.supports_ap())
                });
                (
                    existing.map_or(Interface::Virtual(sta_name), Interface::Existing),
                    sta.phy.as_str(),
                )
            }
            ApMode::Exclusive => {
                if !sta.supports_ap() {
                    return Err(unusable());
                }
                (Interface::Existing(sta_name), sta.phy.as_str())
            }
            ApMode::Unavailable => return Err(unusable()),
        };
        let interface = interface
            .validate()
            .map_err(|error| ApFileFault::new(0, ApFileStage::Prepare, &error))?;
        Ok(Self { interface, phy })
    }
}

/// Inconsistent native identity is an operation failure, never fabricated hardware success.
fn unusable() -> ng_gateway_domain::error::NGError {
    ApFileFault::new(0, ApFileStage::Prepare, &io::ErrorKind::Unsupported.into()).into()
}
