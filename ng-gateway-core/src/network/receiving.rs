//! Admit network results in the original request receiver or host cache.

use ng_gateway_domain::{
    domain::network::{
        Ipv4Config, Ipv6Config, NetworkCapabilities, NetworkInterfaceSummary, WifiConnectPreflight,
        WifiConnectRequest, WirelessInterfaceCapability,
    },
    web::input::RequestInput,
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::BackingOwner,
};
use std::{
    alloc::Layout,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
};

/// Receiving text and vector capacity follows the actual request's shared data receipt.
pub(super) struct NetworkFields(ByteLease);

impl NetworkFields {
    /// Admit an actual response copy into its original request's receiving data receipt.
    pub(super) fn receive_capabilities<T>(
        input: &RequestInput<T>,
        value: &NetworkCapabilities,
    ) -> StdResult<RequestInput<NetworkCapabilities>> {
        input.derive(|| {
            let mut fields =
                NetworkFields(ByteLease::new(input.origin().allocation_budget().clone()));
            let value = fields.capabilities(value)?;
            Ok((value, fields.0))
        })
    }

    /// A cache receives independent data credit from the same domain, without retaining a request.
    /// Its backing and charge retire together, independently of response copies and HTTP authority.
    pub(super) fn cache_capabilities(
        value: &NetworkCapabilities,
        original: &ByteBudget,
    ) -> StdResult<BackingOwner<NetworkCapabilities, ByteLease>> {
        let mut fields = NetworkFields(ByteLease::new(original.clone()));
        let value = fields.capabilities(value)?;
        Ok(BackingOwner::new(value, fields.0))
    }

    /// Copy an actually selected interface into its receiving request before allocation.
    pub(super) fn receive_interface<T>(
        input: &RequestInput<T>,
        value: &NetworkInterfaceSummary,
    ) -> StdResult<RequestInput<NetworkInterfaceSummary>> {
        input.derive(|| {
            let mut fields =
                NetworkFields(ByteLease::new(input.origin().allocation_budget().clone()));
            let name = fields.text(&value.name)?;
            let display_name = fields.optional_text(value.display_name.as_deref())?;
            let mac_address = fields.optional_text(value.mac_address.as_deref())?;
            let connected_ssid = fields.optional_text(value.connected_ssid.as_deref())?;
            let ap_ssid = fields.optional_text(value.ap_ssid.as_deref())?;
            let ipv4 = value
                .ipv4
                .as_ref()
                .map(|value| fields.ipv4(value))
                .transpose()?;
            let ipv6 = value
                .ipv6
                .as_ref()
                .map(|value| fields.ipv6(value))
                .transpose()?;
            Ok((
                NetworkInterfaceSummary {
                    name,
                    display_name,
                    kind: value.kind,
                    link_state: value.link_state,
                    mac_address,
                    ipv4,
                    ipv6,
                    wifi_mode: value.wifi_mode,
                    connected_ssid,
                    ap_ssid,
                    signal_dbm: value.signal_dbm,
                    signal_quality: value.signal_quality,
                    speed_mbps: value.speed_mbps,
                    rx_bytes: value.rx_bytes,
                    tx_bytes: value.tx_bytes,
                },
                fields.0,
            ))
        })
    }

    /// Admit the actual SSID, warning records and warning text before copying.
    pub(super) fn preflight(
        request: &RequestInput<WifiConnectRequest>,
        ap_will_stop: bool,
        connection_will_be_lost: bool,
        ap_can_restore: bool,
        warnings: &[&str],
    ) -> StdResult<RequestInput<WifiConnectPreflight>> {
        request.derive(|| {
            let mut credit = ByteLease::new(request.origin().allocation_budget().clone());
            if !credit.grow(request.ssid.len()) {
                return Err(StdErrorKind::OutOfMemory.into());
            }
            let mut ssid = String::new();
            ssid.try_reserve_exact(request.ssid.len())
                .map_err(|_| StdErrorKind::OutOfMemory)?;
            if ssid.capacity() != request.ssid.len() {
                return Err(StdErrorKind::OutOfMemory.into());
            }
            ssid.push_str(&request.ssid);

            let bytes = Layout::array::<String>(warnings.len())
                .map_err(|_| StdErrorKind::OutOfMemory)?
                .size();
            if !credit.grow(bytes) {
                return Err(StdErrorKind::OutOfMemory.into());
            }
            let mut received = Vec::new();
            received
                .try_reserve_exact(warnings.len())
                .map_err(|_| StdErrorKind::OutOfMemory)?;
            if received.capacity() != warnings.len() {
                return Err(StdErrorKind::OutOfMemory.into());
            }
            for text in warnings {
                if !credit.grow(text.len()) {
                    return Err(StdErrorKind::OutOfMemory.into());
                }
                let mut warning = String::new();
                warning
                    .try_reserve_exact(text.len())
                    .map_err(|_| StdErrorKind::OutOfMemory)?;
                if warning.capacity() != text.len() {
                    return Err(StdErrorKind::OutOfMemory.into());
                }
                warning.push_str(text);
                received.push(warning);
            }
            Ok((
                WifiConnectPreflight {
                    ssid,
                    ap_will_stop,
                    connection_will_be_lost,
                    ap_can_restore,
                    warnings: received,
                },
                credit,
            ))
        })
    }

    /// Copy the complete capability payload while admitting each receiving allocation first.
    fn capabilities(&mut self, value: &NetworkCapabilities) -> StdResult<NetworkCapabilities> {
        let os = self.text(&value.os)?;
        let arch = self.text(&value.arch)?;
        let network_manager_version =
            self.optional_text(value.network_manager_version.as_deref())?;
        let mut wireless_interfaces = self.vector(value.wireless_interfaces.len())?;
        for interface in &value.wireless_interfaces {
            let name = self.text(&interface.name)?;
            let phy = self.text(&interface.phy)?;
            let mut supported_modes = self.vector(interface.supported_modes.len())?;
            for mode in &interface.supported_modes {
                supported_modes.push(self.text(mode)?);
            }
            let mut supported_bands = self.vector(interface.supported_bands.len())?;
            supported_bands.extend_from_slice(&interface.supported_bands);
            wireless_interfaces.push(WirelessInterfaceCapability {
                name,
                phy,
                supported_modes,
                supports_sta_ap_concurrent: interface.supports_sta_ap_concurrent,
                supported_bands,
                current_mode: interface.current_mode,
            });
        }
        Ok(NetworkCapabilities {
            platform: value.platform,
            os,
            arch,
            network_manager_available: value.network_manager_available,
            network_manager_version,
            can_configure_interfaces: value.can_configure_interfaces,
            can_scan_wifi: value.can_scan_wifi,
            can_connect_wifi: value.can_connect_wifi,
            can_manage_ap: value.can_manage_ap,
            ap_mode: value.ap_mode,
            sta_ap_capability: value.sta_ap_capability,
            wireless_interfaces,
        })
    }

    /// Reserve copied text before its String can allocate.
    fn text(&mut self, value: &str) -> StdResult<String> {
        if !self.0.grow(value.len()) {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        let mut text = String::new();
        text.try_reserve_exact(value.len())
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if text.capacity() != value.len() {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        text.push_str(value);
        Ok(text)
    }

    /// Preserve absent fields without allocating a replacement.
    fn optional_text(&mut self, value: Option<&str>) -> StdResult<Option<String>> {
        value.map(|value| self.text(value)).transpose()
    }

    /// Admit the full receiving vector capacity before any element can move into it.
    fn vector<T>(&mut self, count: usize) -> StdResult<Vec<T>> {
        let bytes = Layout::array::<T>(count)
            .map_err(|_| StdErrorKind::OutOfMemory)?
            .size();
        if !self.0.grow(bytes) {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        let mut values = Vec::new();
        values
            .try_reserve_exact(count)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if values.capacity() != count {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        Ok(values)
    }

    /// Preserve IPv4 address, DNS, search-domain and method fields in one receiver.
    fn ipv4(&mut self, value: &Ipv4Config) -> StdResult<Ipv4Config> {
        let mut addresses = self.vector(value.addresses.len())?;
        addresses.extend(value.addresses.iter().cloned());
        let mut dns = self.vector(value.dns.len())?;
        dns.extend_from_slice(&value.dns);
        let mut search_domains = self.vector(value.search_domains.len())?;
        for value in &value.search_domains {
            search_domains.push(self.text(value)?);
        }
        Ok(Ipv4Config {
            addresses,
            gateway: value.gateway,
            dns,
            search_domains,
            method: value.method,
        })
    }

    /// Preserve IPv6 address, DNS and method fields without an unadmitted Vec clone.
    fn ipv6(&mut self, value: &Ipv6Config) -> StdResult<Ipv6Config> {
        let mut addresses = self.vector(value.addresses.len())?;
        addresses.extend(value.addresses.iter().cloned());
        let mut dns = self.vector(value.dns.len())?;
        dns.extend_from_slice(&value.dns);
        Ok(Ipv6Config {
            addresses,
            gateway: value.gateway,
            dns,
            method: value.method,
        })
    }
}
