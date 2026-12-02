//! Network management module.
//!
//! Provides cross-platform network interface enumeration, Wi-Fi scanning/connection,
//! AP hotspot management, and DNS configuration.
//!
//! # Architecture
//! - [`PlatformNetworkManager`] trait abstracts platform differences.
//! - The installed network port exposes a facade for HTTP handlers.
//! - [`ap_config`] renders hostapd / dnsmasq configuration files.
//! - [`ap_manager`] controls AP systemd services via D-Bus.
//! - Linux wireless capability detection parses kernel reports.
//! - Platform implementations live under [`platform`].

#[cfg(any(test, target_os = "linux"))]
pub mod ap_config;
#[cfg(any(test, target_os = "linux"))]
pub mod ap_manager;
#[cfg(any(test, target_os = "linux"))]
pub mod capability;
pub mod platform;
mod receiving;
pub mod service;
pub mod types;
