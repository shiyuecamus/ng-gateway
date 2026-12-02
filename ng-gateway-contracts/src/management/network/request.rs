//! Decode network management input before it becomes a platform command.

use serde::Deserialize;
use std::net::IpAddr;
use validator::{Validate, ValidationError, ValidationErrors};

/// Interface name from an authenticated resource path.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct InterfaceNamePath {
    /// Native system interface name.
    pub name: String,
}

/// Requested wireless device for a status or scan.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct WifiInterfaceQuery {
    /// Explicit wireless interface, or the installed default.
    pub interface: Option<String>,
}

/// Identity of a saved wireless profile in an authenticated path.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct WifiUuidPath {
    /// Connection profile identity.
    pub uuid: String,
}

/// A manually configured interface address and its optional DNS policy.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct StaticIpRequest {
    /// Configured interface address.
    pub ip_address: IpAddr,
    /// Prefix length for the static address.
    pub prefix_length: u8,
    /// Optional default gateway.
    pub gateway: Option<IpAddr>,
    /// Optional DNS servers.
    pub dns: Option<Vec<IpAddr>>,
    /// Optional DNS search list.
    pub search_domains: Option<Vec<String>>,
}

/// Configured addressing mode with its matching input fields.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
pub enum IpConfigRequest {
    /// Obtain automatic addressing and optionally override DNS.
    Dhcp {
        /// Optional DNS servers.
        dns: Option<Vec<IpAddr>>,
        /// Optional DNS search list.
        search_domains: Option<Vec<String>>,
    },
    /// Configure a static address.
    Static(StaticIpRequest),
    /// Disable addressing on the selected interface.
    Disabled {},
}

impl Validate for IpConfigRequest {
    fn validate(&self) -> Result<(), ValidationErrors> {
        if let Self::Static(config) = self {
            if !(1..=32).contains(&config.prefix_length) {
                let mut errors = ValidationErrors::new();
                let mut error = ValidationError::new("range");
                error.message = Some("prefix must be in [1, 32]".into());
                errors.add("prefix_length", error);
                return Err(errors);
            }
        }
        Ok(())
    }
}

/// Apply an addressing mode to the selected interface.
#[derive(Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ConfigureInterfaceRequest {
    /// Requested address and DNS configuration.
    #[validate(nested)]
    pub ip_config: IpConfigRequest,
}

/// A wireless association request or its preflight.
#[derive(Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct WifiConnectRequest {
    /// Requested wireless network.
    #[validate(length(min = 1, max = 32, message = "SSID length must be in [1, 32]"))]
    pub ssid: String,
    /// Optional credential for a protected network.
    pub password: Option<String>,
    /// Optional access point identity.
    pub bssid: Option<String>,
    /// Whether the selected network requires a directed probe.
    pub hidden: Option<bool>,
    /// Explicit wireless interface.
    pub interface_name: Option<String>,
    /// Requested IP configuration, using DHCP when absent.
    #[validate(nested)]
    pub ip_config: Option<IpConfigRequest>,
}

/// Retire an existing wireless association.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct WifiDisconnectRequest {
    /// Explicit wireless interface.
    pub interface_name: Option<String>,
    /// Keep the saved profile from automatically reconnecting.
    #[serde(default)]
    pub disable_autoconnect: bool,
}

/// Partial configuration of the management access point.
#[derive(Deserialize, Validate)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ConfigureApRequest {
    /// New network name when provided.
    #[validate(length(min = 1, max = 32, message = "SSID length must be in [1, 32]"))]
    pub ssid: Option<String>,
    /// New WPA2 credential when provided.
    #[validate(length(min = 8, max = 63, message = "password length must be in [8, 63]"))]
    pub password: Option<String>,
    /// Channel selection, with zero representing automatic selection.
    pub channel: Option<u32>,
    /// Optional regulatory country override.
    #[validate(length(
        min = 2,
        max = 2,
        message = "country code must be exactly 2 characters"
    ))]
    pub country_code: Option<String>,
    /// Restart the access point after applying the change.
    pub restart: Option<bool>,
}
