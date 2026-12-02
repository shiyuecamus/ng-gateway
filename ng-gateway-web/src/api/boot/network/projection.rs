//! Serialize admitted network observations without copying their retained rows or strings.

use ng_gateway_contracts::management::{connection::DecimalU64, network::response as wire};
use ng_gateway_domain::domain::network as model;
use serde::{ser::SerializeSeq, Serialize, Serializer};

/// Own the observation until transport has serialized its private view.
pub(super) struct NetworkBody<T>(pub T);

impl<T: Project> Serialize for NetworkBody<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.project().serialize(serializer)
    }
}

trait Project {
    type View<'a>: Serialize
    where
        Self: 'a;

    fn project(&self) -> Self::View<'_>;
}

/// Borrow the retained rows and emit them one at a time to the response writer.
struct Rows<'a, T>(&'a [T]);

impl<T: Project> Serialize for Rows<'_, T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut sequence = serializer.serialize_seq(Some(self.0.len()))?;
        for row in self.0 {
            sequence.serialize_element(&row.project())?;
        }
        sequence.end()
    }
}

impl<T: Project> Project for Vec<T> {
    type View<'a>
        = Rows<'a, T>
    where
        T: 'a;

    fn project(&self) -> Self::View<'_> {
        Rows(self)
    }
}

impl Project for model::InterfaceKind {
    type View<'a> = wire::InterfaceKind;

    fn project(&self) -> Self::View<'_> {
        match self {
            Self::Ethernet => wire::InterfaceKind::Ethernet,
            Self::Wifi => wire::InterfaceKind::Wifi,
            Self::Loopback => wire::InterfaceKind::Loopback,
            Self::Bridge => wire::InterfaceKind::Bridge,
            Self::Vlan => wire::InterfaceKind::Vlan,
            Self::Virtual => wire::InterfaceKind::Virtual,
            Self::Unknown => wire::InterfaceKind::Unknown,
        }
    }
}

impl Project for model::IpMethod {
    type View<'a> = wire::IpMethod;

    fn project(&self) -> Self::View<'_> {
        match self {
            Self::Dhcp => wire::IpMethod::Dhcp,
            Self::Static => wire::IpMethod::Static,
            Self::Disabled => wire::IpMethod::Disabled,
        }
    }
}

impl Project for model::LinkState {
    type View<'a> = wire::LinkState;

    fn project(&self) -> Self::View<'_> {
        match self {
            Self::Up => wire::LinkState::Up,
            Self::Down => wire::LinkState::Down,
            Self::Dormant => wire::LinkState::Dormant,
            Self::Unknown => wire::LinkState::Unknown,
        }
    }
}

impl Project for model::WifiSecurity {
    type View<'a> = wire::WifiSecurity;

    fn project(&self) -> Self::View<'_> {
        match self {
            Self::Open => wire::WifiSecurity::Open,
            Self::Wep => wire::WifiSecurity::Wep,
            Self::WpaPsk => wire::WifiSecurity::WpaPsk,
            Self::Wpa2Psk => wire::WifiSecurity::Wpa2Psk,
            Self::Wpa3Sae => wire::WifiSecurity::Wpa3Sae,
            Self::WpaEnterprise => wire::WifiSecurity::WpaEnterprise,
            Self::Wpa2Enterprise => wire::WifiSecurity::Wpa2Enterprise,
            Self::Unknown => wire::WifiSecurity::Unknown,
        }
    }
}

impl Project for model::WifiBand {
    type View<'a> = wire::WifiBand;

    fn project(&self) -> Self::View<'_> {
        match self {
            Self::Band2_4Ghz => wire::WifiBand::Band2_4Ghz,
            Self::Band5Ghz => wire::WifiBand::Band5Ghz,
            Self::Band6Ghz => wire::WifiBand::Band6Ghz,
            Self::Unknown => wire::WifiBand::Unknown,
        }
    }
}

impl Project for model::WifiMode {
    type View<'a> = wire::WifiMode;

    fn project(&self) -> Self::View<'_> {
        match self {
            Self::Station => wire::WifiMode::Station,
            Self::Ap => wire::WifiMode::Ap,
            Self::AdHoc => wire::WifiMode::AdHoc,
            Self::Unknown => wire::WifiMode::Unknown,
        }
    }
}

impl Project for model::StaApCapability {
    type View<'a> = wire::StaApCapability;

    fn project(&self) -> Self::View<'_> {
        match self {
            Self::SingleCardConcurrent => wire::StaApCapability::SingleCardConcurrent,
            Self::DualCard => wire::StaApCapability::DualCard,
            Self::NotSupported => wire::StaApCapability::NotSupported,
            Self::Unknown => wire::StaApCapability::Unknown,
        }
    }
}

impl Project for model::ApMode {
    type View<'a> = wire::ApMode;

    fn project(&self) -> Self::View<'_> {
        match self {
            Self::Concurrent => wire::ApMode::Concurrent,
            Self::DedicatedCard => wire::ApMode::DedicatedCard,
            Self::Exclusive => wire::ApMode::Exclusive,
            Self::Unavailable => wire::ApMode::Unavailable,
        }
    }
}

impl Project for model::PlatformSupport {
    type View<'a> = wire::PlatformSupport;

    fn project(&self) -> Self::View<'_> {
        match self {
            Self::Full => wire::PlatformSupport::Full,
            Self::Partial => wire::PlatformSupport::Partial,
            Self::ReadOnly => wire::PlatformSupport::ReadOnly,
            Self::Unavailable => wire::PlatformSupport::Unavailable,
        }
    }
}

impl Project for model::WifiScanStatus {
    type View<'a> = wire::WifiScanStatus;

    fn project(&self) -> Self::View<'_> {
        match self {
            Self::Ready => wire::WifiScanStatus::Ready,
            Self::PermissionRequired => wire::WifiScanStatus::PermissionRequired,
            Self::PlatformRestricted => wire::WifiScanStatus::PlatformRestricted,
            Self::UnsupportedContext => wire::WifiScanStatus::UnsupportedContext,
            Self::Failed => wire::WifiScanStatus::Failed,
        }
    }
}

impl Project for model::Ipv4AddressInfo {
    type View<'a> = wire::IpAddressView;

    fn project(&self) -> Self::View<'_> {
        wire::IpAddressView {
            address: self.address,
            prefix_length: self.prefix_length,
        }
    }
}

impl Project for model::Ipv6AddressInfo {
    type View<'a> = wire::IpAddressView;

    fn project(&self) -> Self::View<'_> {
        wire::IpAddressView {
            address: self.address,
            prefix_length: self.prefix_length,
        }
    }
}

impl Project for model::Ipv4Config {
    type View<'a> = wire::Ipv4Config<'a, Rows<'a, model::Ipv4AddressInfo>>;

    fn project(&self) -> Self::View<'_> {
        wire::Ipv4Config {
            addresses: self.addresses.project(),
            gateway: self.gateway,
            dns: self.dns.as_slice(),
            search_domains: self.search_domains.as_slice(),
            method: self.method.project(),
        }
    }
}

impl Project for model::Ipv6Config {
    type View<'a> = wire::Ipv6Config<'a, Rows<'a, model::Ipv6AddressInfo>>;

    fn project(&self) -> Self::View<'_> {
        wire::Ipv6Config {
            addresses: self.addresses.project(),
            gateway: self.gateway,
            dns: self.dns.as_slice(),
            method: self.method.project(),
        }
    }
}

impl Project for model::NetworkInterfaceSummary {
    type View<'a> = wire::NetworkInterfaceSummary<
        'a,
        <model::Ipv4Config as Project>::View<'a>,
        <model::Ipv6Config as Project>::View<'a>,
    >;

    fn project(&self) -> Self::View<'_> {
        wire::NetworkInterfaceSummary {
            name: &self.name,
            display_name: self.display_name.as_deref(),
            kind: self.kind.project(),
            link_state: self.link_state.project(),
            mac_address: self.mac_address.as_deref(),
            ipv4: self.ipv4.as_ref().map(Project::project),
            ipv6: self.ipv6.as_ref().map(Project::project),
            wifi_mode: self.wifi_mode.as_ref().map(Project::project),
            connected_ssid: self.connected_ssid.as_deref(),
            ap_ssid: self.ap_ssid.as_deref(),
            signal_dbm: self.signal_dbm,
            signal_quality: self.signal_quality,
            speed_mbps: self.speed_mbps,
            rx_bytes: self.rx_bytes.map(DecimalU64),
            tx_bytes: self.tx_bytes.map(DecimalU64),
        }
    }
}

impl Project for model::NetworkInterfaceDetail {
    type View<'a> =
        wire::NetworkInterfaceDetail<'a, <model::NetworkInterfaceSummary as Project>::View<'a>>;

    fn project(&self) -> Self::View<'_> {
        wire::NetworkInterfaceDetail {
            summary: self.summary.project(),
            nm_connection_uuid: self.nm_connection_uuid.as_deref(),
            mtu: self.mtu,
            driver: self.driver.as_deref(),
            firmware_version: self.firmware_version.as_deref(),
            rx_packets: self.rx_packets.map(DecimalU64),
            tx_packets: self.tx_packets.map(DecimalU64),
            rx_errors: self.rx_errors.map(DecimalU64),
            tx_errors: self.tx_errors.map(DecimalU64),
        }
    }
}

impl Project for model::WifiAccessPoint {
    type View<'a> = wire::WifiAccessPoint<'a>;

    fn project(&self) -> Self::View<'_> {
        wire::WifiAccessPoint {
            ssid: &self.ssid,
            bssid: &self.bssid,
            security: self.security.project(),
            band: self.band.project(),
            channel: self.channel,
            frequency: self.frequency,
            signal_dbm: self.signal_dbm,
            signal_quality: self.signal_quality,
            max_bitrate_kbps: self.max_bitrate_kbps,
            is_connected: self.is_connected,
        }
    }
}

impl Project for model::WifiScanResult {
    type View<'a> = wire::WifiScanResult<'a, Rows<'a, model::WifiAccessPoint>>;

    fn project(&self) -> Self::View<'_> {
        wire::WifiScanResult {
            access_points: self.access_points.project(),
            status: self.status.project(),
            message: self.message.as_deref(),
        }
    }
}

impl Project for model::WifiStaStatus {
    type View<'a> = wire::WifiStaStatus<'a>;

    fn project(&self) -> Self::View<'_> {
        wire::WifiStaStatus {
            connected: self.connected,
            interface_name: self.interface_name.as_deref(),
            ssid: self.ssid.as_deref(),
            bssid: self.bssid.as_deref(),
            security: self.security.as_ref().map(Project::project),
            band: self.band.as_ref().map(Project::project),
            channel: self.channel,
            frequency: self.frequency,
            signal_dbm: self.signal_dbm,
            signal_quality: self.signal_quality,
            ip_address: self.ip_address,
            gateway: self.gateway,
            dns: self.dns.as_slice(),
            speed_mbps: self.speed_mbps,
            connected_secs: self.connected_secs.map(DecimalU64),
        }
    }
}

impl Project for model::SavedWifiConnection {
    type View<'a> = wire::SavedWifiConnection<'a>;

    fn project(&self) -> Self::View<'_> {
        wire::SavedWifiConnection {
            uuid: &self.uuid,
            ssid: &self.ssid,
            is_active: self.is_active,
            autoconnect: self.autoconnect,
            security: self.security.project(),
            ip_config: self.ip_config.project(),
            last_connected: self.last_connected.map(DecimalU64),
        }
    }
}

impl Project for model::WifiConnectPreflight {
    type View<'a> = wire::WifiConnectPreflight<'a>;

    fn project(&self) -> Self::View<'_> {
        wire::WifiConnectPreflight {
            ssid: &self.ssid,
            ap_will_stop: self.ap_will_stop,
            connection_will_be_lost: self.connection_will_be_lost,
            ap_can_restore: self.ap_can_restore,
            warnings: self.warnings.as_slice(),
        }
    }
}

impl Project for model::ApStatus {
    type View<'a> = wire::ApStatus<'a>;

    fn project(&self) -> Self::View<'_> {
        wire::ApStatus {
            active: self.active,
            interface_name: self.interface_name.as_deref(),
            ssid: self.ssid.as_deref(),
            band: self.band.as_ref().map(Project::project),
            channel: self.channel,
            frequency: self.frequency,
            security: self.security.as_ref().map(Project::project),
            connected_clients: self.connected_clients,
            ip_address: self.ip_address,
            prefix_length: self.prefix_length,
            ap_mode: self.ap_mode.project(),
            sta_will_disconnect: self.sta_will_disconnect,
            sta_restore_failed: self.sta_restore_failed,
        }
    }
}

impl Project for model::NetworkCapabilities {
    type View<'a> = wire::NetworkCapabilities<'a, Rows<'a, model::WirelessInterfaceCapability>>;

    fn project(&self) -> Self::View<'_> {
        wire::NetworkCapabilities {
            platform: self.platform.project(),
            os: &self.os,
            arch: &self.arch,
            network_manager_available: self.network_manager_available,
            network_manager_version: self.network_manager_version.as_deref(),
            can_configure_interfaces: self.can_configure_interfaces,
            can_scan_wifi: self.can_scan_wifi,
            can_connect_wifi: self.can_connect_wifi,
            can_manage_ap: self.can_manage_ap,
            ap_mode: self.ap_mode.project(),
            sta_ap_capability: self.sta_ap_capability.project(),
            wireless_interfaces: self.wireless_interfaces.project(),
        }
    }
}

impl Project for model::WirelessInterfaceCapability {
    type View<'a> = wire::WirelessInterfaceCapability<'a, Rows<'a, model::WifiBand>>;

    fn project(&self) -> Self::View<'_> {
        wire::WirelessInterfaceCapability {
            name: &self.name,
            phy: &self.phy,
            supported_modes: self.supported_modes.as_slice(),
            supports_sta_ap_concurrent: self.supports_sta_ap_concurrent,
            supported_bands: self.supported_bands.project(),
            current_mode: self.current_mode.as_ref().map(Project::project),
        }
    }
}

impl Project for model::WiredStatus {
    type View<'a> = wire::WiredStatus<
        <model::NetworkInterfaceSummary as Project>::View<'a>,
        Rows<'a, model::NetworkInterfaceSummary>,
    >;

    fn project(&self) -> Self::View<'_> {
        wire::WiredStatus {
            available: self.available,
            interface: self.interface.as_ref().map(Project::project),
            all_interfaces: self.all_interfaces.project(),
        }
    }
}

impl Project for model::IpConfig {
    type View<'a> = wire::IpConfigView<'a>;

    fn project(&self) -> Self::View<'_> {
        match self {
            Self::Dhcp {
                dns,
                search_domains,
            } => wire::IpConfigView::Dhcp {
                dns: dns.as_deref(),
                search_domains: search_domains.as_deref(),
            },
            Self::Static { config } => wire::IpConfigView::Static(wire::StaticIpView {
                ip_address: config.ip_address,
                prefix_length: config.prefix_length,
                gateway: config.gateway,
                dns: config.dns.as_deref(),
                search_domains: config.search_domains.as_deref(),
            }),
            Self::Disabled => wire::IpConfigView::Disabled,
        }
    }
}
