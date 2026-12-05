//! Wireless hardware capability detection.
//!
//! Parses `iw phy <phy> info` output to determine:
//! - Supported interface modes (managed, AP, monitor, etc.)
//! - STA + AP concurrency (valid interface combinations)
//! - Supported frequency bands (2.4 GHz / 5 GHz / 6 GHz)
//!
//! Borrowed `PhyInfo` parsing is shared by Linux and cross-platform behavioral tests.
//! Linux reads complete admitted `iw`/sysfs data and retains one accepted native owner
//! for any required temporary-AP creation, activation, cleanup and durable uncertainty.
//! Native absence is distinct from quota, cancellation and uncertain physical effects.

#[cfg(any(target_os = "linux", all(test, unix)))]
use crate::network::capability::probe::Probe;
#[cfg(any(target_os = "linux", all(test, unix)))]
use ng_gateway_domain::settings::NetworkProbeSettings;
#[cfg(any(test, target_os = "linux"))]
use nix::libc;
#[cfg(any(test, target_os = "linux"))]
use std::{io::ErrorKind as StdErrorKind, str as std_str};
mod data;
#[cfg(any(target_os = "linux", all(test, unix)))]
mod probe;

use self::data::PhyInfo;
use crate::network::platform::{command_batch, settings_data};
use ng_gateway_domain::{
    domain::network::{ApMode, StaApCapability, WifiBand, WirelessInterfaceCapability},
    error::{NGError, NGResult},
    web::input::RequestInput,
};
use ng_gateway_runtime::{admission::ByteLease, allocation::Buffer};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::{fs::OpenOptions, io::Read, path::Path};
#[cfg(any(target_os = "linux", all(test, unix)))]
use tracing::debug;
use tracing::warn;

/// Fixed tokens in the kernel wireless capability report.
mod iw_tokens {
    pub const SUPPORTED_MODES_HEADER: &str = "Supported interface modes:";
    pub const VALID_COMBOS_HEADER: &str = "valid interface combinations:";
    pub const COMBOS_NOT_SUPPORTED: &str = "interface combinations are not supported";
    pub const MODE_AP: &str = "AP";
    pub const MODE_MANAGED: &str = "managed";
    pub const BULLET_PREFIX: &str = "* ";
}

/// Detect wireless capabilities for a given phy by running `iw phy <phy> info`.
///
/// When `iw phy info` reports AP in supported modes but `interface combinations
/// are not supported` (common with Realtek drivers), we probe concurrent
/// capability by creating a temporary virtual AP interface. This is the only
/// reliable way to detect STA+AP concurrency for these drivers.
///
/// Returns `None` for a failed read-only query or missing `iw`. Admission/stop refusals and
/// uncertain temporary-interface effects remain typed errors and never become negative capability.
#[cfg(any(target_os = "linux", all(test, unix)))]
pub async fn detect_phy_capabilities(
    receiving: &RequestInput<()>,
    iface_name: &str,
    phy_name: &str,
    probe_settings: &NetworkProbeSettings,
) -> NGResult<Option<WirelessInterfaceCapability>> {
    let owner = receiving
        .origin()
        .output_owner()
        .map_err(NGError::network_admission)?;
    let output =
        match command_batch::read_child(receiving, &owner, "iw", &["phy", phy_name, "info"], &[])
            .await
        {
            Ok(output) => output,
            Err(
                error @ (NGError::NetworkAdmission(_)
                | NGError::DataAdmission
                | NGError::ServiceUnavailable),
            ) => return Err(error),
            Err(error) => {
                warn!(%error, phy = phy_name, "iw phy info failed");
                return Ok(None);
            }
        };
    let stdout = command_batch::lossy_text(receiving, output.as_ref())?;
    let mut cap = PhyInfo::from(stdout.as_str()).receive(receiving, iface_name, phy_name)?;

    if !cap.supports_sta_ap_concurrent && cap.supports_ap() && has_no_combinations_section(&stdout)
    {
        debug!(
            phy = phy_name,
            iface = iface_name,
            "No interface combinations advertised — probing virtual AP support"
        );
        cap.supports_sta_ap_concurrent =
            Probe::prepare(receiving, probe_settings, iface_name, phy_name)?
                .run()
                .await?;
        if cap.supports_sta_ap_concurrent {
            debug!(
                phy = phy_name,
                "Virtual AP probe succeeded — concurrent STA+AP confirmed"
            );
        } else {
            debug!(
                phy = phy_name,
                "Virtual AP probe failed — exclusive mode only"
            );
        }
    }

    receiving.check().map_err(NGError::network_admission)?;
    Ok(Some(cap))
}

/// Check if the iw output explicitly lacks a `valid interface combinations` section.
fn has_no_combinations_section(iw_output: &str) -> bool {
    for line in iw_output.lines() {
        let trimmed = line.trim();
        if trimmed == iw_tokens::COMBOS_NOT_SUPPORTED {
            return true;
        }
        if trimmed.starts_with(iw_tokens::VALID_COMBOS_HEADER) {
            return false;
        }
    }
    true
}

/// Resolve a complete sysfs phy name inside the existing native caller, before owned copying.
#[cfg(any(test, target_os = "linux"))]
pub fn resolve_phy_name(
    receiving: &RequestInput<()>,
    iface_name: &str,
) -> NGResult<Option<String>> {
    if iface_name.is_empty()
        || (iface_name.contains('/') || iface_name.contains('\0'))
        || matches!(iface_name, "." | "..")
    {
        return Ok(None);
    }
    let path = receiving
        .derive(|| {
            let mut credit = ByteLease::new(receiving.origin().allocation_budget().clone());
            let value = settings_data::formatted(
                &mut credit,
                format_args!("/sys/class/net/{iface_name}/phy80211/name"),
            )?;
            Ok((value, credit))
        })
        .map_err(NGError::network_admission)?
        .into_parts()
        .value;
    read_phy_name(receiving, Path::new(&path))
}

/// Sysfs metadata length is not an EOF contract; read complete data through bounded owned growth.
#[cfg(any(test, target_os = "linux"))]
fn read_phy_name(receiving: &RequestInput<()>, path: &Path) -> NGResult<Option<String>> {
    receiving.check().map_err(NGError::network_admission)?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(_) => return Ok(None),
    };
    match file.metadata() {
        Ok(metadata) if metadata.is_file() => {}
        _ => return Ok(None),
    }
    let original = receiving.origin().allocation_budget();
    let _staging = original
        .reserve(8192)
        .ok_or_else(|| NGError::network_admission(StdErrorKind::OutOfMemory.into()))?;
    let mut stage = [0u8; 8192];
    let mut bytes = Buffer::default();
    loop {
        receiving.check().map_err(NGError::network_admission)?;
        let count = match file.read(&mut stage) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == StdErrorKind::Interrupted => continue,
            Err(_) => return Ok(None),
        };
        let needed = bytes
            .len()
            .checked_add(count)
            .ok_or(NGError::DataAdmission)?;
        if needed > bytes.capacity() {
            let next = bytes
                .capacity()
                .checked_mul(2)
                .ok_or(NGError::DataAdmission)?
                .max(needed);
            bytes
                .try_grow_capacity(original, next)
                .map_err(NGError::network_admission)?;
        }
        for value in &stage[..count] {
            bytes
                .try_push_with(|| *value)
                .map_err(NGError::network_admission)?;
        }
    }
    let value = match std_str::from_utf8(&bytes) {
        Ok(value) => value.trim(),
        Err(_) => return Ok(None),
    };
    if value.is_empty() {
        return Ok(None);
    }
    Ok(Some(data::text(receiving, value)?))
}

/// Extract frequency in MHz from a line like `* 2412.0 MHz [1] (20.0 dBm)`.
fn extract_frequency(line: &str) -> Option<u32> {
    let after_star = line.strip_prefix(iw_tokens::BULLET_PREFIX)?.trim();
    let mhz_part = after_star.split_whitespace().next()?;
    // Handle "2412.0" or "2412"
    let int_part = mhz_part.split('.').next()?;
    int_part.parse::<u32>().ok()
}

/// A Wi-Fi channel usable for AP mode (non-DFS, not disabled).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApUsableChannel {
    pub channel: u32,
    pub frequency: u32,
    pub band: WifiBand,
}

/// Extract the channel number from a frequency line like `* 5180.0 MHz [36] (20.0 dBm)`.
fn extract_channel_number(line: &str) -> Option<u32> {
    let open = line.find('[')?;
    let close = line.find(']')?;
    if close <= open + 1 {
        return None;
    }
    line[open + 1..close].parse::<u32>().ok()
}

/// Query the kernel for AP-usable channels by running `iw phy <phy> info`.
///
/// Returns an empty Vec if `iw` is not available or the command fails.
#[cfg(any(test, target_os = "linux"))]
pub async fn detect_ap_usable_channels(
    receiving: &RequestInput<()>,
    phy_name: &str,
) -> NGResult<Vec<ApUsableChannel>> {
    let owner = receiving
        .origin()
        .output_owner()
        .map_err(NGError::network_admission)?;
    let output =
        match command_batch::read_child(receiving, &owner, "iw", &["phy", phy_name, "info"], &[])
            .await
        {
            Ok(output) => output,
            Err(
                error @ (NGError::NetworkAdmission(_)
                | NGError::DataAdmission
                | NGError::ServiceUnavailable),
            ) => return Err(error),
            Err(error) => {
                warn!(%error, phy = phy_name, "Failed to query phy info for AP channels");
                return Ok(Vec::new());
            }
        };
    let stdout = command_batch::lossy_text(receiving, output.as_ref())?;
    PhyInfo::from(stdout.as_str()).channels(receiving)
}

/// Aggregate per-interface capabilities into a single `StaApCapability` for the platform.
///
/// Some drivers (especially Realtek) report AP in `Supported interface modes` but omit
/// `valid interface combinations`, causing `supports_sta_ap_concurrent` to be false.
/// We treat those as `Unknown` rather than `NotSupported` so that the AP management
/// UI remains available — the user can still run AP in exclusive mode.
pub fn aggregate_sta_ap_capability(interfaces: &[WirelessInterfaceCapability]) -> StaApCapability {
    if interfaces.is_empty() {
        return StaApCapability::NotSupported;
    }

    // If any single card supports concurrent STA + AP, that's the best case.
    if interfaces.iter().any(|value| {
        value.supports_sta_ap_concurrent
            && value.supports_ap()
            && value.supports_sta()
            && !value.phy.is_empty()
    }) {
        return StaApCapability::SingleCardConcurrent;
    }

    // Independent physical radios and actual STA/AP roles are required for dual-card operation.
    if interfaces.iter().any(|sta| {
        sta.supports_sta()
            && !sta.phy.is_empty()
            && interfaces
                .iter()
                .any(|ap| ap.supports_ap() && !ap.phy.is_empty() && ap.phy != sta.phy)
    }) {
        return StaApCapability::DualCard;
    }

    // Single card with AP in supported modes but no `valid interface combinations`
    // reported — the driver likely supports AP but doesn't advertise concurrency.
    let supports_ap_mode = interfaces
        .iter()
        .any(WirelessInterfaceCapability::supports_ap);
    if supports_ap_mode {
        return StaApCapability::Unknown;
    }

    StaApCapability::NotSupported
}

/// Derive the high-level [`ApMode`] from raw hardware capabilities.
///
/// This translates the low-level `StaApCapability` + per-interface mode info
/// into a single actionable enum that drives both UI behavior and backend logic.
pub fn determine_ap_mode(
    interfaces: &[WirelessInterfaceCapability],
    sta_ap: StaApCapability,
) -> ApMode {
    match sta_ap {
        StaApCapability::SingleCardConcurrent => ApMode::Concurrent,
        StaApCapability::DualCard => ApMode::DedicatedCard,
        StaApCapability::Unknown => {
            if interfaces
                .iter()
                .any(WirelessInterfaceCapability::supports_ap)
            {
                ApMode::Exclusive
            } else {
                ApMode::Unavailable
            }
        }
        StaApCapability::NotSupported => ApMode::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request_input_fixture;
    use ng_gateway_domain::error::network::NetworkAdmissionError;
    use ng_gateway_runtime::admission::ByteBudget;
    use std::{error::Error as StdError, fs, io::Result as StdResult};

    /// An actual typed receiver keeps the original fixture data domain alive through the result.
    fn input() -> StdResult<RequestInput<()>> {
        let original = ByteBudget::try_new(256 * 1024)?;
        request_input_fixture::input(&original, || ())
    }

    /// Independent alternatives, shared-group capacity, total and exact interface types all matter.
    #[test]
    fn combination_constraints_admit_both_roles_only_within_one_feasible_alternative() {
        for (body, expected) in [
            ("* #{ managed } <= 1, #{ AP } <= 1, total <= 2, #channels <= 1", true),
            ("* #{ managed } <= 1, total <= 1, #channels <= 1\n * #{ AP } <= 1, total <= 1, #channels <= 1", false),
            ("* #{ managed, AP } <= 1, total <= 2, #channels <= 1", false),
            ("* #{ managed, AP } <= 2, total <= 2, #channels <= 1", true),
            ("* #{ managed } <= 1, #{ AP/VLAN } <= 1, total <= 2, #channels <= 1", false),
            ("* #{ managed } <= 1, #{ AP } <= 1, total <= 1, #channels <= 1", false),
            ("* #{ managed } <= 1, #{ AP } <= 1, total <= 2, #channels <= 0", false),
            ("* #{ managed } <= 1, #{ AP } <= 1, total <= 2", false),
            ("* #{ managed } <= 1, #{ AP } <= 65536, total <= 2, #channels <= 1", false),
            ("* #{ AP } <= 1, total <= 1, #channels <= 1\n * #{ managed } <= 1, #{ AP, P2P-GO } <= 1, total <= 2, #channels <= 1", true),
        ] {
            let document = format!("valid interface combinations:\n {body}\n Band 1:\n");
            assert_eq!(PhyInfo::from(document.as_str()).sta_ap_concurrent(), expected, "{body}");
        }
    }

    /// A large mode section preserves every ordered field and all advertised bands without a cutoff.
    #[test]
    fn full_phy_projection_receives_all_modes_bands_names_and_releases_with_actual_context(
    ) -> Result<(), Box<dyn StdError>> {
        let original = ByteBudget::try_new(512 * 1024)?;
        let baseline = original.used_bytes();
        let receiving = request_input_fixture::input(&original, || ())?;
        let mut document = String::from("Supported interface modes:\n * managed\n * AP\n");
        for index in 0..256 {
            document.push_str(&format!(" * vendor-mode-{index}\n"));
        }
        document.push_str(
            "Band 1:\n * 2412.0 MHz [1]\nBand 2:\n * 5180 MHz [36]\nBand 3:\n * 5955 MHz [1]\n",
        );
        let value = PhyInfo::from(document.as_str()).receive(&receiving, "无线 wlan0", "phy20")?;
        assert_eq!(value.name, "无线 wlan0");
        assert_eq!(value.phy, "phy20");
        assert_eq!(value.supported_modes.len(), 258);
        assert_eq!(value.supported_modes[257], "vendor-mode-255");
        assert_eq!(
            value.supported_bands,
            vec![WifiBand::Band2_4Ghz, WifiBand::Band5Ghz, WifiBand::Band6Ghz]
        );
        assert!(!value.supports_sta_ap_concurrent);
        assert!(original.used_bytes() > baseline);
        drop(document);
        assert_eq!(value.supported_modes[0], "managed");
        drop(value);
        drop(receiving);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    /// Quota refusal does not turn into empty modes or missing hardware; original-domain retry works.
    #[test]
    fn phy_projection_refuses_zero_and_partial_quota_without_truncating_then_recovers(
    ) -> Result<(), Box<dyn StdError>> {
        let original = ByteBudget::try_new(256 * 1024)?;
        let baseline = original.used_bytes();
        for spare in [0, 8] {
            let receiving = request_input_fixture::input(&original, || ())?;
            let pressure = original
                .reserve(original.limit() - original.used_bytes() - spare)
                .ok_or("phy pressure")?;
            assert!(matches!(
                PhyInfo::from(SAMPLE_IW_OUTPUT).receive(&receiving, "wlan0", "phy0"),
                Err(NGError::NetworkAdmission(NetworkAdmissionError::Capacity(
                    _
                )))
            ));
            drop(pressure);
            drop(receiving);
            assert_eq!(original.used_bytes(), baseline);
        }
        let receiving = request_input_fixture::input(&original, || ())?;
        let value = PhyInfo::from(SAMPLE_IW_OUTPUT).receive(&receiving, "wlan0", "phy0")?;
        assert_eq!(value.supported_modes.len(), 5);
        assert!(value.supports_sta_ap_concurrent);
        drop(value);
        drop(receiving);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    /// Sysfs-like data is read to real EOF, keeps complete text, and distinguishes native absence.
    #[test]
    fn phy_file_complete_data_invalid_utf8_and_same_domain_pressure_recovery(
    ) -> Result<(), Box<dyn StdError>> {
        let original = ByteBudget::try_new(256 * 1024)?;
        let baseline = original.used_bytes();
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("name");
        let expected = "phy".repeat(6000);
        fs::write(&path, format!(" \n{expected}\n "))?;
        let receiving = request_input_fixture::input(&original, || ())?;
        let pressure = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or("file pressure")?;
        assert!(matches!(
            read_phy_name(&receiving, &path),
            Err(NGError::NetworkAdmission(NetworkAdmissionError::Capacity(
                _
            )))
        ));
        drop(pressure);
        let value = read_phy_name(&receiving, &path)?.ok_or("phy file unexpectedly absent")?;
        assert_eq!(value, expected);
        drop(value);
        drop(receiving);
        assert_eq!(original.used_bytes(), baseline);
        for (bytes, present) in [
            (b"phy9\n".as_slice(), true),
            (b"\xff".as_slice(), false),
            (b" \n".as_slice(), false),
        ] {
            fs::write(&path, bytes)?;
            let receiving = request_input_fixture::input(&original, || ())?;
            assert_eq!(read_phy_name(&receiving, &path)?.is_some(), present);
        }
        let receiving = request_input_fixture::input(&original, || ())?;
        assert!(read_phy_name(&receiving, &directory.path().join("missing"))?.is_none());
        assert!(read_phy_name(&receiving, directory.path())?.is_none());
        drop(receiving);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    const SAMPLE_IW_OUTPUT: &str = r#"
Wiphy phy0
    max # scan SSIDs: 4
    Supported interface modes:
         * IBSS
         * managed
         * AP
         * AP/VLAN
         * monitor
    valid interface combinations:
         * #{ managed } <= 1, #{ AP } <= 1,
           total <= 2, #channels <= 1
    Band 1:
        * 2412.0 MHz [1] (20.0 dBm)
        * 2417.0 MHz [2] (20.0 dBm)
        * 2462.0 MHz [11] (20.0 dBm)
    Band 2:
        * 5180.0 MHz [36] (23.0 dBm)
        * 5200.0 MHz [40] (23.0 dBm)
"#;

    #[test]
    fn test_parse_supported_modes() -> Result<(), Box<dyn StdError>> {
        let receiving = input()?;
        let modes = PhyInfo::from(SAMPLE_IW_OUTPUT).modes(&receiving)?;
        assert!(modes.contains(&"managed".to_string()));
        assert!(modes.contains(&"AP".to_string()));
        assert!(modes.contains(&"monitor".to_string()));
        Ok(())
    }

    #[test]
    fn parse_sta_ap_concurrency() {
        assert!(PhyInfo::from(SAMPLE_IW_OUTPUT).sta_ap_concurrent());
    }

    #[test]
    fn test_parse_supported_bands() -> Result<(), Box<dyn StdError>> {
        let receiving = input()?;
        let bands = PhyInfo::from(SAMPLE_IW_OUTPUT).bands(&receiving)?;
        assert!(bands.contains(&WifiBand::Band2_4Ghz));
        assert!(bands.contains(&WifiBand::Band5Ghz));
        assert!(!bands.contains(&WifiBand::Band6Ghz));
        Ok(())
    }

    #[test]
    fn test_no_concurrent() {
        let output = r#"
    valid interface combinations:
         * #{ managed } <= 1,
           total <= 1, #channels <= 1
"#;
        assert!(!PhyInfo::from(output).sta_ap_concurrent());
    }

    #[test]
    fn reject_incompatible_interface_combinations() -> Result<(), Box<dyn StdError>> {
        let receiving = input()?;
        let output = r#"
	Supported interface modes:
		 * managed
		 * AP
		 * AP/VLAN
		 * monitor
		 * P2P-client
		 * P2P-GO
	interface combinations are not supported
"#;
        assert!(!PhyInfo::from(output).sta_ap_concurrent());
        let modes = PhyInfo::from(output).modes(&receiving)?;
        assert!(modes.contains(&"AP".to_string()));
        assert!(modes.contains(&"managed".to_string()));
        Ok(())
    }

    #[test]
    fn missing_combinations_disable_concurrency() {
        let output = r#"
	Supported interface modes:
		 * managed
		 * AP
	Supported commands:
		 * start_ap
"#;
        assert!(!PhyInfo::from(output).sta_ap_concurrent());
    }

    #[test]
    fn recognize_missing_combinations() {
        let with_explicit = "\tinterface combinations are not supported\n";
        assert!(has_no_combinations_section(with_explicit));

        let with_valid = "\tvalid interface combinations:\n\t\t* #{ managed } <= 1\n";
        assert!(!has_no_combinations_section(with_valid));

        let neither = "\tSupported interface modes:\n\t\t* managed\n";
        assert!(has_no_combinations_section(neither));
    }

    #[test]
    fn single_card_concurrency_unknown() {
        // Realtek-style driver: supports AP mode but no `valid interface combinations`.
        let iface = WirelessInterfaceCapability {
            name: "wlP2p33s0".to_string(),
            phy: "phy0".to_string(),
            supported_modes: vec![
                "managed".to_string(),
                "AP".to_string(),
                "monitor".to_string(),
            ],
            supports_sta_ap_concurrent: false,
            supported_bands: vec![WifiBand::Band2_4Ghz, WifiBand::Band5Ghz],
            current_mode: None,
        };
        assert_eq!(
            aggregate_sta_ap_capability(&[iface]),
            StaApCapability::Unknown,
        );
    }

    #[test]
    fn card_without_ap_unsupported() {
        // Card that only supports managed mode — truly not AP capable.
        let iface = WirelessInterfaceCapability {
            name: "wlan0".to_string(),
            phy: "phy0".to_string(),
            supported_modes: vec!["managed".to_string()],
            supports_sta_ap_concurrent: false,
            supported_bands: vec![WifiBand::Band2_4Ghz],
            current_mode: None,
        };
        assert_eq!(
            aggregate_sta_ap_capability(&[iface]),
            StaApCapability::NotSupported,
        );
    }

    /// Independent radios and native roles, rather than two interface names, authorize dual-card.
    #[test]
    fn dual_card_requires_distinct_phy_with_sta_and_exact_ap_roles() {
        let card = |name: &str, phy: &str, modes: &[&str]| WirelessInterfaceCapability {
            name: name.into(),
            phy: phy.into(),
            supported_modes: modes.iter().map(|value| (*value).to_string()).collect(),
            supports_sta_ap_concurrent: false,
            supported_bands: vec![WifiBand::Band2_4Ghz],
            current_mode: None,
        };
        let aliased = [
            card("wlan0", "phy0", &["managed", "AP"]),
            card("wlan0_ap", "phy0", &["AP"]),
        ];
        assert_eq!(
            aggregate_sta_ap_capability(&aliased),
            StaApCapability::Unknown
        );
        let sta_only = [
            card("wlan0", "phy0", &["managed"]),
            card("wlan1", "phy1", &["managed"]),
        ];
        assert_eq!(
            aggregate_sta_ap_capability(&sta_only),
            StaApCapability::NotSupported
        );
        let ap_vlan = [
            card("wlan0", "phy0", &["managed"]),
            card("wlan1", "phy1", &["AP/VLAN"]),
        ];
        assert_eq!(
            aggregate_sta_ap_capability(&ap_vlan),
            StaApCapability::NotSupported
        );
        let independent = [
            card("wlan0", "phy0", &["managed"]),
            card("wlan1", "phy1", &["AP"]),
        ];
        assert_eq!(
            aggregate_sta_ap_capability(&independent),
            StaApCapability::DualCard
        );
        assert_eq!(
            determine_ap_mode(&independent, aggregate_sta_ap_capability(&independent)),
            ApMode::DedicatedCard
        );
    }

    #[test]
    fn select_concurrent_ap_mode() {
        let iface = WirelessInterfaceCapability {
            name: "wlan0".to_string(),
            phy: "phy0".to_string(),
            supported_modes: vec!["managed".to_string(), "AP".to_string()],
            supports_sta_ap_concurrent: true,
            supported_bands: vec![WifiBand::Band2_4Ghz],
            current_mode: None,
        };
        assert_eq!(
            determine_ap_mode(&[iface], StaApCapability::SingleCardConcurrent),
            ApMode::Concurrent,
        );
    }

    #[test]
    fn select_exclusive_ap_mode() {
        let iface = WirelessInterfaceCapability {
            name: "wlP2p33s0".to_string(),
            phy: "phy0".to_string(),
            supported_modes: vec!["managed".to_string(), "AP".to_string()],
            supports_sta_ap_concurrent: false,
            supported_bands: vec![WifiBand::Band2_4Ghz, WifiBand::Band5Ghz],
            current_mode: None,
        };
        assert_eq!(
            determine_ap_mode(&[iface], StaApCapability::Unknown),
            ApMode::Exclusive,
        );
    }

    #[test]
    fn select_unavailable_ap_mode() {
        assert_eq!(
            determine_ap_mode(&[], StaApCapability::NotSupported),
            ApMode::Unavailable,
        );
    }

    // ─── AP usable channel parsing tests ───

    const SAMPLE_IW_WITH_DFS: &str = r#"
    Band 1:
        * 2412.0 MHz [1] (20.0 dBm)
        * 2437.0 MHz [6] (20.0 dBm)
        * 2462.0 MHz [11] (20.0 dBm)
    Band 2:
        * 5180.0 MHz [36] (23.0 dBm) (no IR, radar detection)
        * 5200.0 MHz [40] (23.0 dBm) (no IR, radar detection)
        * 5240.0 MHz [48] (23.0 dBm) (no IR, radar detection)
        * 5745.0 MHz [149] (30.0 dBm)
        * 5765.0 MHz [153] (30.0 dBm)
        * 5785.0 MHz [157] (30.0 dBm)
        * 5805.0 MHz [161] (30.0 dBm)
        * 5825.0 MHz [165] (30.0 dBm)
"#;

    #[test]
    fn filter_dfs_ap_channels() -> Result<(), Box<dyn StdError>> {
        let receiving = input()?;
        let channels = PhyInfo::from(SAMPLE_IW_WITH_DFS).channels(&receiving)?;
        let ch_nums: Vec<u32> = channels.iter().map(|c| c.channel).collect();

        // DFS channels 36, 40, 48 should be filtered out.
        assert!(!ch_nums.contains(&36));
        assert!(!ch_nums.contains(&40));
        assert!(!ch_nums.contains(&48));

        // Non-DFS channels should be present.
        assert!(ch_nums.contains(&1));
        assert!(ch_nums.contains(&6));
        assert!(ch_nums.contains(&149));
        assert!(ch_nums.contains(&165));
        Ok(())
    }

    #[test]
    fn assign_ap_channel_bands() -> Result<(), Box<dyn StdError>> {
        let receiving = input()?;
        let channels = PhyInfo::from(SAMPLE_IW_WITH_DFS).channels(&receiving)?;
        let ch6 = channels
            .iter()
            .find(|c| c.channel == 6)
            .ok_or("channel6 omitted")?;
        assert_eq!(ch6.band, WifiBand::Band2_4Ghz);
        assert_eq!(ch6.frequency, 2437);

        let ch149 = channels
            .iter()
            .find(|c| c.channel == 149)
            .ok_or("channel149 omitted")?;
        assert_eq!(ch149.band, WifiBand::Band5Ghz);
        assert_eq!(ch149.frequency, 5745);
        Ok(())
    }

    #[test]
    fn all_dfs_channels_filtered() -> Result<(), Box<dyn StdError>> {
        let receiving = input()?;
        let output = r#"
    Band 2:
        * 5180.0 MHz [36] (23.0 dBm) (no IR, radar detection)
        * 5200.0 MHz [40] (23.0 dBm) (no IR, radar detection)
"#;
        let channels = PhyInfo::from(output).channels(&receiving)?;
        assert!(channels.is_empty());
        Ok(())
    }

    #[test]
    fn exclude_disabled_ap_channels() -> Result<(), Box<dyn StdError>> {
        let receiving = input()?;
        let output = r#"
    Band 1:
        * 2412.0 MHz [1] (20.0 dBm)
        * 2484.0 MHz [14] (disabled)
"#;
        let channels = PhyInfo::from(output).channels(&receiving)?;
        assert_eq!(channels.len(), 1);
        assert_eq!(channels[0].channel, 1);
        Ok(())
    }

    #[test]
    fn test_extract_channel_number() {
        assert_eq!(
            extract_channel_number("* 5745.0 MHz [149] (30.0 dBm)"),
            Some(149)
        );
        assert_eq!(
            extract_channel_number("* 2412.0 MHz [1] (20.0 dBm)"),
            Some(1)
        );
        assert_eq!(extract_channel_number("no brackets here"), None);
    }
}
