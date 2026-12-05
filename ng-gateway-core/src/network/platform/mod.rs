//! Platform-abstracted network management.
//!
//! Each target OS has its own implementation of [`PlatformNetworkManager`].
//! The correct implementation is selected at compile time via `cfg` attributes,
//! with runtime capability detection for feature availability.

use std::time::Instant;
#[cfg(any(target_os = "linux", all(test, unix)))]
mod autoconnect;
#[cfg(any(target_os = "linux", all(test, unix)))]
pub(super) mod bus;
#[cfg(any(test, target_os = "macos", target_os = "linux"))]
pub(super) mod command_batch;
#[cfg(any(target_os = "linux", all(test, unix)))]
mod hostapd;
#[cfg(any(test, target_os = "macos"))]
mod interface_commands;
#[cfg(any(test, target_os = "linux"))]
mod ipv4_input;
#[cfg(any(target_os = "linux", all(test, unix)))]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(any(test, target_os = "linux"))]
pub mod nm_dbus;
#[cfg(any(target_os = "linux", all(test, unix)))]
mod restore_input;
pub(super) mod settings_data;
#[cfg(any(test, target_os = "linux"))]
mod settings_reply;

#[cfg(target_os = "linux")]
use self::linux::LinuxNetworkManager;
use async_trait::async_trait;
use ng_gateway_domain::{
    domain::network::{
        ApStatus, ConfigureApRequest, ForgetWifiRequest, IpConfig, NetworkCapabilities,
        NetworkInterfaceDetail, NetworkInterfaceSummary, SavedWifiConnection, WifiAccessPoint,
        WifiConnectPreflight, WifiConnectRequest, WifiDisconnectRequest, WifiStaStatus,
    },
    error::{NGError, NGResult},
    lifecycle::StartupContext,
    settings::{
        NetworkBusSettings, NetworkProbeSettings, NetworkServiceSettings, NetworkStatusSettings,
    },
    web::input::RequestInput,
};
#[cfg(any(test, target_os = "macos", target_os = "linux"))]
use ng_gateway_runtime::admission::blocking::BlockingWork;
use ng_gateway_runtime::{admission::ByteBudget, allocation::Shared};

/// Native networking keeps its original typed input until the real host join.
#[cfg(any(test, target_os = "macos", target_os = "linux"))]
pub(super) async fn native_input<T, U, F>(
    request: Shared<RequestInput<T>>,
    make: F,
) -> NGResult<RequestInput<U>>
where
    T: Send + Sync + 'static,
    U: Send + 'static,
    F: FnOnce(&RequestInput<T>) -> NGResult<U> + Send + 'static,
{
    let output = request
        .origin()
        .output_owner()
        .map_err(NGError::network_admission)?;
    let original = request.origin().allocation_budget().clone();
    let (work, result) = BlockingWork::new(&original, move || {
        move || {
            let result = make(&request);
            Ok(request.context().map(|()| result))
        }
    })
    .map_err(NGError::network_admission)?;
    output
        .spawn_blocking(work)
        .map_err(NGError::network_admission)?
        .await
        .map_err(NGError::network_admission)?;
    match result
        .await
        .map_err(NGError::network_admission)?
        .transpose()
    {
        Ok(value) => Ok(value),
        Err(error) => Err(error.into_parts().value),
    }
}

/// Platform-abstracted network management interface.
///
/// # Design
/// - **Linux** (`Full`): implemented via NetworkManager D-Bus API (`zbus`).
///   Supports all operations including AP hotspot management.
/// - **macOS** (`Partial`): implemented via CoreWLAN + SystemConfiguration native APIs.
///   CLI (`networksetup`) retained only for IP configuration writes.
///   Supports interface configuration, Wi-Fi STA connect/disconnect, saved profiles.
///   AP management is not supported (macOS has no accessible AP mode).
///
/// All methods are async to accommodate D-Bus I/O and subprocess execution.
///
/// # Error Handling
/// - Returns `NGResult<T>` with descriptive error context.
/// - Unsupported operations return `NetworkError::PlatformNotSupported`.
#[async_trait]
pub trait PlatformNetworkManager: Send + Sync {
    /// Retire native transport resources after accepted request/native work has joined.
    async fn retire(&self, _deadline: Instant) -> NGResult<()> {
        Ok(())
    }

    // ─── Discovery ───

    /// List all network interfaces with summary info.
    async fn list_interfaces(
        &self,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<Vec<NetworkInterfaceSummary>>>;

    /// Get detailed info for a specific interface by its system name.
    async fn get_interface(
        &self,
        name: &str,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<NetworkInterfaceDetail>>;

    /// Detect platform capabilities (supported features, STA+AP, etc.).
    async fn detect_capabilities(
        &self,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<NetworkCapabilities>>;

    // ─── Interface Configuration ───

    /// Configure IP settings for an interface (DHCP / static).
    async fn configure_interface(
        &self,
        name: &str,
        ip_config: &IpConfig,
        context: &RequestInput<()>,
    ) -> NGResult<()>;

    // ─── Wi-Fi ───

    /// Scan visible access points into the admitted request.
    async fn scan_wifi(
        &self,
        interface_name: Option<&str>,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<Vec<WifiAccessPoint>>>;

    /// Pre-flight check for a Wi-Fi connect operation.
    ///
    /// Returns information about side-effects (AP stop, connection loss) so the
    /// frontend can display an appropriate confirmation dialog before proceeding.
    async fn wifi_connect_preflight(
        &self,
        request: &RequestInput<WifiConnectRequest>,
    ) -> NGResult<RequestInput<WifiConnectPreflight>>;

    /// Connect to a Wi-Fi network as STA.
    /// The admitted request travels intact through native association and its actual join.
    ///
    /// When AP is running in exclusive mode, this will orchestrate: stop AP →
    /// switch to managed mode → connect STA. If the driver actually supports
    /// concurrent STA+AP (detected via probe), AP will be restored on a
    /// virtual interface after STA is connected.
    async fn connect_wifi(
        &self,
        request: Shared<RequestInput<WifiConnectRequest>>,
    ) -> NGResult<RequestInput<WifiStaStatus>>;

    /// Disconnect Wi-Fi STA on the given (or default) interface.
    ///
    /// When `disable_autoconnect` is set, updates the NM connection profile to
    /// prevent automatic reconnection. After disconnection, evaluates whether the
    /// AP hotspot should be restored as a fallback management channel.
    async fn disconnect_wifi(
        &self,
        request: Shared<RequestInput<WifiDisconnectRequest>>,
    ) -> NGResult<()>;

    /// Get current Wi-Fi STA connection status.
    async fn wifi_sta_status(
        &self,
        interface_name: Option<&str>,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<WifiStaStatus>>;

    /// List all saved Wi-Fi connection profiles known to NetworkManager.
    ///
    /// Returns connection metadata including UUID, SSID, autoconnect flag,
    /// security type, IP configuration, and last-connected timestamp.
    async fn list_saved_wifi_connections(
        &self,
        receiving: RequestInput<()>,
    ) -> NGResult<RequestInput<Vec<SavedWifiConnection>>>;

    /// Delete (forget) a saved Wi-Fi connection profile by UUID.
    ///
    /// If the connection is currently active, deactivates it first, then deletes
    /// the profile from NetworkManager. After deletion, evaluates AP restore.
    async fn forget_wifi(&self, request: Shared<RequestInput<ForgetWifiRequest>>) -> NGResult<()>;

    // ─── AP Hotspot ───

    /// Get current AP hotspot status.
    async fn ap_status(&self, context: &RequestInput<()>) -> NGResult<ApStatus>;

    /// Start the AP hotspot service stack.
    ///
    /// In `Exclusive` mode this will disconnect the current STA connection first.
    /// In `Concurrent` / `DedicatedCard` mode this starts AP alongside STA.
    async fn start_ap(&self, context: RequestInput<()>) -> NGResult<ApStatus>;

    /// Stop the AP hotspot service stack.
    ///
    /// On Linux in `Exclusive` mode, if STA was disconnected when AP started, this will
    /// attempt to restore the previous Wi-Fi connection via NetworkManager's `ActivateConnection`.
    async fn stop_ap(&self, context: RequestInput<()>) -> NGResult<ApStatus>;

    /// Update AP hotspot configuration.
    ///
    /// If the AP is running, restarts hostapd to apply changes.
    /// If the AP is stopped, only writes configuration files.
    async fn configure_ap(&self, config: RequestInput<ConfigureApRequest>) -> NGResult<ApStatus>;
}

/// Create the platform-appropriate [`PlatformNetworkManager`] instance.
///
/// This is the single entry point for obtaining a network manager, selected at compile time.
pub async fn create_platform_manager(
    original: ByteBudget,
    startup: &StartupContext,
    probe: &NetworkProbeSettings,
    status: NetworkStatusSettings,
    services: &NetworkServiceSettings,
    bus: NetworkBusSettings,
) -> NGResult<Box<dyn PlatformNetworkManager>> {
    #[cfg(not(target_os = "linux"))]
    drop((original, startup, probe, status, services, bus));
    #[cfg(target_os = "linux")]
    {
        let manager =
            LinuxNetworkManager::new(original, startup, probe, status, services, bus).await?;
        Ok(Box::new(manager))
    }
    #[cfg(target_os = "macos")]
    {
        let manager = macos::MacosNetworkManager;
        Ok(Box::new(manager))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Err(NGError::Error(
            "Network management is not supported on this platform".to_string(),
        ))
    }
}

/// Convert RSSI (dBm) to quality percentage [0-100].
///
/// Handles cross-platform differences: some drivers/platforms report signal
/// as a percentage (0-100) rather than dBm. Values in [0, 100] are treated
/// as already-converted quality; negative values are treated as dBm.
#[cfg(target_os = "macos")]
pub(crate) fn rssi_to_quality(rssi: i32) -> u8 {
    if rssi >= 0 {
        // CoreWLAN may already provide a percentage.
        rssi.min(100) as u8
    } else {
        match rssi {
            r if r >= -30 => 100,
            r if r <= -90 => 0,
            // Keep the bounded intermediate in i32 until after scaling.
            r => ((r + 90) * 100 / 60) as u8,
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod rssi_tests {
    use super::rssi_to_quality;

    /// Preserve dBm endpoints, integer truncation and percentage saturation.
    #[test]
    fn signal_quality_preserves_boundaries_and_intermediate_values() {
        for (rssi, expected) in [
            (i32::MIN, 0),
            (-91, 0),
            (-90, 0),
            (-89, 1),
            (-88, 3),
            (-87, 5),
            (-80, 16),
            (-75, 25),
            (-70, 33),
            (-60, 50),
            (-50, 66),
            (-45, 75),
            (-31, 98),
            (-30, 100),
            (-1, 100),
            (0, 0),
            (1, 1),
            (50, 50),
            (99, 99),
            (100, 100),
            (101, 100),
            (255, 100),
            (256, 100),
            (i32::MAX, 100),
        ] {
            assert_eq!(rssi_to_quality(rssi), expected, "RSSI {rssi}");
        }
    }

    /// Stronger signals cannot reduce quality within either input domain.
    #[test]
    fn signal_quality_is_bounded_and_monotonic_within_each_domain() {
        for range in [-91..=-1, 0..=256] {
            let mut previous = 0;
            for rssi in range {
                let quality = rssi_to_quality(rssi);
                assert!(quality <= 100, "RSSI {rssi}: {quality}");
                assert!(quality >= previous, "RSSI {rssi}: {previous} -> {quality}");
                previous = quality;
            }
        }
    }
}

#[cfg(test)]
mod native_input_tests {
    use super::*;
    use crate::{
        network::{platform::settings_data, receiving::NetworkFields},
        request_input_fixture,
    };
    #[cfg(target_os = "macos")]
    use ::objc2::rc::Retained;
    #[cfg(target_os = "macos")]
    use ::objc2_foundation::NSString;
    use futures::FutureExt;
    use ng_gateway_domain::error::network::NetworkAdmissionError;
    use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
    #[cfg(target_os = "macos")]
    use ng_gateway_runtime::allocation::Buffer;
    #[cfg(target_os = "macos")]
    use objc2_foundation::{ns_string, NSSet};
    #[cfg(target_os = "macos")]
    use std::ptr;
    use std::{
        error::Error as StdError,
        fmt::{Display, Formatter, Result as FmtResult},
        io::{ErrorKind as StdErrorKind, Result as StdResult},
        mem,
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc,
        },
    };

    /// Selecting the best wired row preserves every nested field and admits the real copy first.
    #[test]
    fn selected_interface_copy_refuses_pressure_and_preserves_nested_network_fields(
    ) -> Result<(), Box<dyn StdError>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let root = original.used_bytes();
        let receiving = request_input_fixture::input(&original, || ())?;
        let source: NetworkInterfaceSummary = serde_json::from_value(serde_json::json!({
            "name":"en-fixture", "displayName":"本地 Ethernet", "kind":"ethernet", "linkState":"up",
            "macAddress":"02:00:00:00:00:20", "connectedSsid":"原样", "apSsid":"AP",
            "signalDbm":-60, "signalQuality":50, "speedMbps":1000, "rxBytes":17, "txBytes":19,
            "ipv4":{"addresses":[{"address":"192.0.2.20","prefixLength":24}],
                "gateway":"192.0.2.1","dns":["192.0.2.53"],"searchDomains":["example.test","本地"],"method":"static"},
            "ipv6":{"addresses":[{"address":"2001:db8::20","prefixLength":64}],
                "gateway":"2001:db8::1","dns":["2001:db8::53"],"method":"dhcp"}
        }))?;
        let before = original.used_bytes();
        let pressure = original
            .reserve(original.limit() - before)
            .ok_or("interface pressure")?;
        assert_eq!(
            NetworkFields::receive_interface(&receiving, &source)
                .err()
                .ok_or("unbounded copy")?
                .kind(),
            StdErrorKind::OutOfMemory
        );
        drop(pressure);
        assert_eq!(original.used_bytes(), before);
        let copied = NetworkFields::receive_interface(&receiving, &source)?;
        assert_eq!(
            serde_json::to_value(&*copied)?,
            serde_json::to_value(&source)?
        );
        assert!(original.used_bytes() > before);
        drop(receiving);
        assert_eq!(
            copied.ipv4.as_ref().ok_or("IPv4 absent")?.search_domains,
            ["example.test", "本地"]
        );
        drop(copied);
        assert_eq!(original.used_bytes(), root);
        Ok(())
    }

    fn request(original: &ByteBudget) -> StdResult<RequestInput<WifiConnectRequest>> {
        request_input_fixture::input(original, || WifiConnectRequest {
            ssid: "ssid".into(),
            password: None,
            bssid: None,
            hidden: None,
            interface_name: None,
            ip_config: None,
        })
    }

    #[test]
    fn preflight_preserves_native_wire_fields_and_retains_its_actual_receiver(
    ) -> Result<(), Box<dyn StdError>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let root = original.used_bytes();
        let request = request(&original)?;
        let before = original.used_bytes();
        let received = NetworkFields::preflight(&request, true, true, false, &["first", "第二"])?;
        let bytes = received.ssid.capacity()
            + received.warnings.capacity() * mem::size_of::<String>()
            + received
                .warnings
                .iter()
                .map(String::capacity)
                .sum::<usize>();
        assert_eq!(original.used_bytes(), before + bytes);
        assert_eq!(
            serde_json::to_value(&received)?,
            serde_json::json!({
                "ssid": "ssid", "apWillStop": true,
                "connectionWillBeLost": true, "apCanRestore": false,
                "warnings": ["first", "第二"]
            }),
        );
        drop(request);
        assert!(original.used_bytes() >= root + bytes);
        assert_eq!(received.ssid, "ssid");
        drop(received);
        assert_eq!(original.used_bytes(), root);
        Ok(())
    }

    #[test]
    fn preflight_refuses_zero_quota_and_recovers_without_replacing_the_domain(
    ) -> Result<(), Box<dyn StdError>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let root = original.used_bytes();
        let request = request(&original)?;
        let before = original.used_bytes();
        let pressure = original
            .reserve(original.limit() - before)
            .ok_or("quota fixture")?;
        let error = NetworkFields::preflight(&request, false, false, false, &[])
            .err()
            .ok_or("preflight copied its SSID through exhausted quota")?;
        assert_eq!(error.kind(), StdErrorKind::OutOfMemory);
        assert_eq!(original.used_bytes(), original.limit());
        drop(pressure);
        assert_eq!(original.used_bytes(), before);
        let received = NetworkFields::preflight(&request, false, false, false, &[])?;
        assert!(received
            .origin()
            .allocation_budget()
            .is_same_domain(&original));
        assert!(received.warnings.is_empty());
        drop(received);
        drop(request);
        assert_eq!(original.used_bytes(), root);
        Ok(())
    }

    #[test]
    fn preflight_partial_warning_refusal_returns_all_unpublished_backing(
    ) -> Result<(), Box<dyn StdError>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let root = original.used_bytes();
        let request = request(&original)?;
        let before = original.used_bytes();
        for spare in [
            request.ssid.len(),
            request.ssid.len() + mem::size_of::<String>(),
        ] {
            let pressure = original
                .reserve(original.limit() - before - spare)
                .ok_or("partial quota fixture")?;
            let pressured = original.used_bytes();
            let error = NetworkFields::preflight(&request, true, true, false, &["warning"])
                .err()
                .ok_or("partial warning backing bypassed original quota")?;
            assert_eq!(error.kind(), StdErrorKind::OutOfMemory);
            assert_eq!(original.used_bytes(), pressured);
            drop(pressure);
            assert_eq!(original.used_bytes(), before);
        }
        let received = NetworkFields::preflight(&request, true, true, false, &["warning"])?;
        assert_eq!(received.warnings, ["warning"]);
        drop(received);
        drop(request);
        assert_eq!(original.used_bytes(), root);
        Ok(())
    }

    /// The concrete CoreWLAN scan must refuse an unowned job before scheduling any radio call.
    #[cfg(target_os = "macos")]
    #[test]
    fn scan_requires_original_output() -> Result<(), Box<dyn StdError>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let root = original.used_bytes();
        let request = request_input_fixture::input(&original, || ())?;
        let outcome = macos::MacosNetworkManager
            .scan_wifi(Some("fixture"), request)
            .now_or_never()
            .ok_or("CoreWLAN scan queued without an original output owner")?;
        assert!(matches!(
            outcome,
            Err(NGError::NetworkAdmission(
                NetworkAdmissionError::Unavailable(_)
            ))
        ));
        assert_eq!(original.used_bytes(), root);
        Ok(())
    }

    #[test]
    fn missing_original_output_refuses_before_any_native_callback() -> Result<(), Box<dyn StdError>>
    {
        let original = ByteBudget::try_new(64 * 1024)?;
        let baseline = original.used_bytes();
        let request = request_input_fixture::input(&original, || WifiConnectRequest {
            ssid: String::new(),
            password: None,
            bssid: None,
            hidden: None,
            interface_name: None,
            ip_config: None,
        })?;
        let request = Shared::try_new(&original, move || request)?;
        let invoked = Arc::new(AtomicBool::new(false));
        let native = Arc::clone(&invoked);
        let result = native_input(request, move |_| {
            native.store(true, Ordering::Release);
            Ok(String::new())
        })
        .now_or_never()
        .ok_or("unowned native callback was queued instead of refusing")?;
        assert!(matches!(
            result,
            Err(NGError::NetworkAdmission(
                NetworkAdmissionError::Unavailable(_)
            ))
        ));
        assert!(!invoked.load(Ordering::Acquire));
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn disconnect_input_without_original_output_cannot_start_a_native_callback(
    ) -> Result<(), Box<dyn StdError>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let baseline = original.used_bytes();
        let request = request_input_fixture::input(&original, || WifiDisconnectRequest {
            interface_name: Some("en0".into()),
            disable_autoconnect: true,
        })?;
        let request = Shared::try_new(&original, move || request)?;
        let invoked = Arc::new(AtomicBool::new(false));
        let native = Arc::clone(&invoked);
        let result = native_input(request, move |_| {
            native.store(true, Ordering::Release);
            Ok(())
        })
        .now_or_never()
        .ok_or("disconnect work started without its original native owner")?;
        assert!(matches!(
            result,
            Err(NGError::NetworkAdmission(
                NetworkAdmissionError::Unavailable(_)
            ))
        ));
        assert!(!invoked.load(Ordering::Acquire));
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn native_returned_name_refuses_before_owned_copy_and_retains_actual_receiver(
    ) -> Result<(), Box<dyn StdError>> {
        struct NativeName<'a> {
            value: &'a str,
            calls: &'a AtomicUsize,
        }
        impl Display for NativeName<'_> {
            fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
                self.calls.fetch_add(1, Ordering::AcqRel);
                output.write_str(self.value)
            }
        }
        let original = ByteBudget::try_new(64 * 1024)?;
        let root = original.used_bytes();
        let input = request(&original)?;
        let calls = AtomicUsize::new(0);
        let native = NativeName {
            value: "interface 字<&>",
            calls: &calls,
        };
        let pressure = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or("name pressure fixture")?;
        let used = original.used_bytes();
        let refused = input.derive(|| {
            let mut credit = ByteLease::new(input.origin().allocation_budget().clone());
            let value = settings_data::formatted(&mut credit, format_args!("{native}"))?;
            Ok((value, credit))
        });
        assert!(refused.is_err());
        assert_eq!(
            calls.load(Ordering::Acquire),
            1,
            "only native length observation precedes refusal"
        );
        assert_eq!(original.used_bytes(), used);
        drop(pressure);
        let received = input.derive(|| {
            let mut credit = ByteLease::new(input.origin().allocation_budget().clone());
            let value = settings_data::formatted(&mut credit, format_args!("{native}"))?;
            Ok((value, credit))
        })?;
        assert_eq!(&*received, native.value);
        assert_eq!(calls.load(Ordering::Acquire), 3);
        drop(input);
        assert!(original.used_bytes() > root);
        drop(received);
        assert_eq!(original.used_bytes(), root);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_set_record_receiving_preserves_official_iteration_and_same_domain_recovery(
    ) -> Result<(), Box<dyn StdError>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let before = original.used_bytes();
        let source =
            NSSet::from_slice(&[ns_string!("one"), ns_string!("two"), ns_string!("three")]);
        let expected = source.to_vec();
        let pressure = original
            .reserve(original.limit() - before)
            .ok_or("set pressure fixture")?;
        assert!(Buffer::<Retained<NSString>>::try_with_capacity(&original, source.len()).is_err());
        assert_eq!(source.len(), expected.len());
        drop(pressure);
        let mut received = Buffer::try_with_capacity(&original, source.len())?;
        for value in source.iter() {
            received.try_push_with(|| value)?;
        }
        assert_eq!(received.len(), expected.len());
        for (left, right) in received.iter().zip(&expected) {
            assert!(ptr::eq(&**left, &**right));
        }
        drop(received);
        assert_eq!(original.used_bytes(), before);
        Ok(())
    }
}
