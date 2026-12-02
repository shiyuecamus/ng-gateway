//! Complete native-source transformations exercise candidate admission before file effects.

use super::*;
use ng_gateway_domain::domain::network::{
    PlatformSupport, StaApCapability, WifiBand, WirelessInterfaceCapability,
};
use ng_gateway_runtime::admission::ByteBudget;
use std::fs;

/// A required malformed source preserves the real native encoding fault, not a fabricated absence.
#[test]
fn required_native_source_failure_is_preserved_before_any_output_or_transaction(
) -> Result<(), Box<dyn std::error::Error>> {
    let original = ByteBudget::try_new(256 * 1024)?;
    let (context, _control) = crate::request_input_fixture::revocable_input(&original, || ())?;
    let directory = tempfile::tempdir()?;
    let path = directory.path().to_str().ok_or("UTF8 path")?;
    fs::write(directory.path().join(AP_ENV_FILE), [0xff, 0xfe])?;
    fs::write(directory.path().join(HOSTAPD_CONF_FILE), "channel=6\n")?;
    let Err(ng_gateway_domain::error::NGError::ApFile(error)) =
        plan(&context, path, &caps(ApMode::Concurrent), &channels())
    else {
        return Err("required source fault was hidden".into());
    };
    assert_eq!(error.file, 0);
    assert_eq!(error.kind, io::ErrorKind::InvalidData);
    assert_eq!(fs::read(directory.path().join(AP_ENV_FILE))?, [0xff, 0xfe]);
    assert!(!directory.path().join(".ap-config.intent").exists());
    fs::remove_file(directory.path().join(AP_ENV_FILE))?;
    let Err(ng_gateway_domain::error::NGError::ApFile(error)) = restore_plan(&context, path) else {
        return Err("missing required source was hidden".into());
    };
    assert_eq!(error.file, 0);
    assert_eq!(error.kind, io::ErrorKind::NotFound);
    assert!(!directory.path().join(".ap-config.intent").exists());
    Ok(())
}

/// Exact native radios and roles make target selection independent of enumeration order.
fn card(
    name: &str,
    phy: &str,
    sta: bool,
    ap: bool,
    concurrent: bool,
) -> WirelessInterfaceCapability {
    let mut modes = Vec::new();
    if sta {
        modes.push("managed".into());
    }
    if ap {
        modes.push("AP".into());
    }
    WirelessInterfaceCapability {
        name: name.into(),
        phy: phy.into(),
        supported_modes: modes,
        supports_sta_ap_concurrent: concurrent,
        supported_bands: vec![WifiBand::Band2_4Ghz, WifiBand::Band5Ghz],
        current_mode: None,
    }
}

/// Hardware-independent fixtures still preserve the real native identity/role invariants.
fn caps(mode: ApMode) -> NetworkCapabilities {
    NetworkCapabilities {
        platform: PlatformSupport::Full,
        os: "linux".into(),
        arch: "aarch64".into(),
        network_manager_available: true,
        network_manager_version: None,
        can_configure_interfaces: true,
        can_scan_wifi: true,
        can_connect_wifi: true,
        can_manage_ap: true,
        ap_mode: mode,
        sta_ap_capability: StaApCapability::SingleCardConcurrent,
        wireless_interfaces: vec![card(
            "wlan0",
            "phy0",
            true,
            true,
            mode == ApMode::Concurrent,
        )],
    }
}

/// Fixtures exercise the same snapshot-to-target-to-candidate pipeline used by the native caller.
fn plan(
    context: &RequestInput<()>,
    directory: &str,
    caps: &NetworkCapabilities,
    channels: &[ApUsableChannel],
) -> NGResult<Option<PreparedApConfig>> {
    ApSynchronization::read(context, directory, caps)?.prepare(channels)
}

/// Post-STA service work retains its specific preaccepted file/intent/failure owner even for a no-op.
fn restore_plan(context: &RequestInput<()>, directory: &str) -> NGResult<PreparedApConfig> {
    let caps = caps(ApMode::Concurrent);
    ApSynchronization::read(context, directory, &caps)?.prepare_for_service(&channels())
}

/// One real native usable channel is borrowed without constructing an extra supported-band list.
fn channels() -> [ApUsableChannel; 1] {
    [ApUsableChannel {
        channel: 149,
        frequency: 5745,
        band: WifiBand::Band5Ghz,
    }]
}

/// Dedicated mode chooses a real AP card and its phy even when the STA is enumerated first.
#[test]
fn dedicated_card_target_phy_and_all_three_interface_fields_share_one_snapshot(
) -> Result<(), Box<dyn std::error::Error>> {
    let original = ByteBudget::try_new(256 * 1024)?;
    let (context, _control) = crate::request_input_fixture::revocable_input(&original, || ())?;
    let directory = tempfile::tempdir()?;
    let path = directory.path().to_str().ok_or("UTF8 path")?;
    fs::write(
        directory.path().join(AP_ENV_FILE),
        "STA_IFACE=wlan0\nAP_IFACE=wlan0\nAP_EXCLUSIVE=true\n",
    )?;
    fs::write(
        directory.path().join(HOSTAPD_CONF_FILE),
        "interface=wlan0\nhw_mode=g\nchannel=6\nssid=preserve\n",
    )?;
    fs::write(
        directory.path().join(DNSMASQ_AP_CONF_FILE),
        "interface=wlan0\ndhcp-option=preserve\n",
    )?;
    let mut capabilities = caps(ApMode::DedicatedCard);
    capabilities.wireless_interfaces = vec![
        card("wlan0", "phy0", true, false, false),
        card("wlan9", "phy9", false, true, false),
    ];
    let snapshot = ApSynchronization::read(&context, path, &capabilities)?;
    assert_eq!(snapshot.phy()?, "phy9");
    let prepared = snapshot
        .prepare(&channels())?
        .ok_or("dedicated drift ignored")?;
    prepared.apply(&context)?.commit()?;
    let env = fs::read_to_string(directory.path().join(AP_ENV_FILE))?;
    assert!(env.contains("AP_IFACE=\"wlan9\"") && env.contains("AP_EXCLUSIVE=\"false\""));
    assert!(!env.contains("wlan0_ap"));
    assert!(env.contains("AP_MODE=\"dedicated_card\""));
    assert!(
        fs::read_to_string(directory.path().join(HOSTAPD_CONF_FILE))?.contains("interface=wlan9")
    );
    assert!(
        fs::read_to_string(directory.path().join(DNSMASQ_AP_CONF_FILE))?
            .contains("interface=wlan9")
    );
    Ok(())
}

/// A configured suitable dedicated card wins; same-phy aliases and STA-only cards never qualify.
#[test]
fn dedicated_selection_is_stable_and_rejects_same_radio_or_missing_ap_role(
) -> Result<(), Box<dyn std::error::Error>> {
    let original = ByteBudget::try_new(256 * 1024)?;
    let (context, _control) = crate::request_input_fixture::revocable_input(&original, || ())?;
    let directory = tempfile::tempdir()?;
    let path = directory.path().to_str().ok_or("UTF8 path")?;
    fs::write(
        directory.path().join(AP_ENV_FILE),
        "STA_IFACE=wlan0\nAP_IFACE=wlan9\nAP_EXCLUSIVE=false\n",
    )?;
    fs::write(
        directory.path().join(HOSTAPD_CONF_FILE),
        "interface=wlan9\nhw_mode=a\nchannel=149\n",
    )?;
    let mut capabilities = caps(ApMode::DedicatedCard);
    capabilities.wireless_interfaces = vec![
        card("wlan0", "phy0", true, false, false),
        card("wlan1", "phy1", false, true, false),
        card("wlan9", "phy9", false, true, false),
    ];
    assert_eq!(
        ApSynchronization::read(&context, path, &capabilities)?.phy()?,
        "phy9"
    );
    capabilities.wireless_interfaces.swap(1, 2);
    assert_eq!(
        ApSynchronization::read(&context, path, &capabilities)?.phy()?,
        "phy9"
    );
    capabilities.wireless_interfaces = vec![
        card("wlan0", "phy0", true, false, false),
        card("wlan9", "phy0", false, true, false),
        card("wlan1", "phy1", true, false, false),
    ];
    assert!(ApSynchronization::read(&context, path, &capabilities)?
        .phy()
        .is_err());
    assert!(!directory.path().join(".ap-config.intent").exists());
    Ok(())
}

/// The snapshot remains the source of target and candidates even if an outside writer changes disk.
#[test]
fn target_query_and_preparation_do_not_reopen_a_different_source_generation(
) -> Result<(), Box<dyn std::error::Error>> {
    let original = ByteBudget::try_new(256 * 1024)?;
    let (context, _control) = crate::request_input_fixture::revocable_input(&original, || ())?;
    let directory = tempfile::tempdir()?;
    let path = directory.path().to_str().ok_or("UTF8 path")?;
    fs::write(
        directory.path().join(AP_ENV_FILE),
        "STA_IFACE=wlan0\nAP_IFACE=wlan0\nAP_EXCLUSIVE=true\n",
    )?;
    fs::write(
        directory.path().join(HOSTAPD_CONF_FILE),
        "interface=wlan0\nhw_mode=g\nchannel=6\nssid=first\n",
    )?;
    let capabilities = caps(ApMode::Concurrent);
    let snapshot = ApSynchronization::read(&context, path, &capabilities)?;
    assert_eq!(snapshot.phy()?, "phy0");
    fs::write(
        directory.path().join(AP_ENV_FILE),
        "STA_IFACE=foreign\nAP_IFACE=foreign\nAP_EXCLUSIVE=false\n",
    )?;
    fs::write(directory.path().join(HOSTAPD_CONF_FILE), "ssid=second\n")?;
    let prepared = snapshot.prepare(&channels())?.ok_or("snapshot lost")?;
    assert!(prepared.files[0]
        .content
        .as_ref()
        .ok_or("env body missing")?
        .as_ref()
        .windows(b"wlan0_ap".len())
        .any(|value| value == b"wlan0_ap"));
    assert!(prepared.files[1]
        .content
        .as_ref()
        .ok_or("hostapd body missing")?
        .as_ref()
        .windows(b"ssid=first".len())
        .any(|value| value == b"ssid=first"));
    // Foreign privileged file mutation is not this caller's operation lock. This case proves
    // one immutable input generation, not permission to publish over that outside mutation.
    assert!(!directory.path().join(".ap-config.intent").exists());
    Ok(())
}

/// All mode/channel targets derive from the same complete source snapshot; custom bytes survive.
#[test]
fn streamed_mode_and_channel_rewrite_preserves_unrelated_credentials_comments_and_fields(
) -> Result<(), Box<dyn std::error::Error>> {
    let original = ByteBudget::try_new(256 * 1024)?;
    let (context, _control) = crate::request_input_fixture::revocable_input(&original, || ())?;
    let directory = tempfile::tempdir()?;
    let path = directory.path().to_str().ok_or("UTF8 path")?;
    let env=b"# retained\r\nSTA_IFACE=\"wlan0\"\r\n AP_IFACE = \"wlan0\"\r\nAP_EXCLUSIVE=\"true\"\r\nCUSTOM=keep\r\n";
    let conf=b"# retained hostapd\r\ninterface=wlan0\r\nssid=unchanged\r\nwpa_passphrase=secret unchanged\r\nhw_mode=g\r\nchannel=36\r\nieee80211ac=0\r\nwmm_enabled=0\r\ncustom_option=keep\r\n";
    let dns = b"# retained dns\ninterface=wlan0\ndhcp-option=keep\n";
    fs::write(directory.path().join(AP_ENV_FILE), env)?;
    fs::write(directory.path().join(HOSTAPD_CONF_FILE), conf)?;
    fs::write(directory.path().join(DNSMASQ_AP_CONF_FILE), dns)?;
    let prepared =
        plan(&context, path, &caps(ApMode::Concurrent), &channels())?.ok_or("drift was ignored")?;
    // Candidate preparation cannot publish or even create a transaction directory entry.
    assert_eq!(fs::read(directory.path().join(AP_ENV_FILE))?, env);
    assert!(!prepared.intent.value.exists());
    prepared.apply(&context)?.commit()?;
    let env = fs::read_to_string(directory.path().join(AP_ENV_FILE))?;
    let conf = fs::read_to_string(directory.path().join(HOSTAPD_CONF_FILE))?;
    let dns = fs::read_to_string(directory.path().join(DNSMASQ_AP_CONF_FILE))?;
    assert!(
        env.contains("AP_IFACE=\"wlan0_ap\"\r\n") && env.contains("AP_EXCLUSIVE=\"false\"\r\n")
    );
    assert!(env.contains("CUSTOM=keep\r\n"));
    assert!(
        conf.contains("wpa_passphrase=secret unchanged\r\n") && conf.contains("ssid=unchanged\r\n")
    );
    assert!(
        conf.contains("interface=wlan0_ap\r\n")
            && conf.contains("channel=149\r\n")
            && conf.contains("hw_mode=a\r\n")
    );
    assert_eq!(conf.matches("ieee80211ac=").count(), 1);
    assert!(conf.contains("ieee80211ac=1\n") && conf.contains("custom_option=keep\r\n"));
    assert!(dns.contains("interface=wlan0_ap\n") && dns.contains("dhcp-option=keep\n"));
    Ok(())
}

/// Missing runtime-owned keys are made coherent rather than silently publishing an incomplete plan.
#[test]
fn rewrite_upserts_required_keys_and_preserves_optional_native_absence(
) -> Result<(), Box<dyn std::error::Error>> {
    let original = ByteBudget::try_new(256 * 1024)?;
    let (context, _control) = crate::request_input_fixture::revocable_input(&original, || ())?;
    let directory = tempfile::tempdir()?;
    let path = directory.path().to_str().ok_or("UTF8 path")?;
    fs::write(
        directory.path().join(AP_ENV_FILE),
        "STA_IFACE=\"wlan0\"\nAP_EXCLUSIVE=true\nuntouched=yes",
    )?;
    fs::write(
        directory.path().join(HOSTAPD_CONF_FILE),
        "ssid=retain\nwpa_passphrase=retain secret",
    )?;
    let prepared =
        plan(&context, path, &caps(ApMode::Concurrent), &channels())?.ok_or("rewrite missing")?;
    assert!(prepared.files[2].content.is_none());
    prepared.apply(&context)?.commit()?;
    let env = fs::read_to_string(directory.path().join(AP_ENV_FILE))?;
    let conf = fs::read_to_string(directory.path().join(HOSTAPD_CONF_FILE))?;
    assert!(env.contains("untouched=yes\nAP_IFACE=\"wlan0_ap\"\n"));
    assert!(
        conf.contains("interface=wlan0_ap\n")
            && conf.contains("hw_mode=a\n")
            && conf.contains("channel=149\n")
    );
    assert!(!directory.path().join(DNSMASQ_AP_CONF_FILE).exists());
    Ok(())
}

/// A coherent existing configuration produces no write plan and no new filesystem names.
#[test]
fn matching_runtime_mode_and_usable_channel_are_a_real_noop(
) -> Result<(), Box<dyn std::error::Error>> {
    let original = ByteBudget::try_new(256 * 1024)?;
    let context = crate::request_input_fixture::input(&original, || ())?;
    let directory = tempfile::tempdir()?;
    let path = directory.path().to_str().ok_or("UTF8 path")?;
    fs::write(
        directory.path().join(AP_ENV_FILE),
        "STA_IFACE=wlan0\nAP_IFACE=wlan0_ap\nAP_EXCLUSIVE=false\nAP_MODE=concurrent\n",
    )?;
    fs::write(
        directory.path().join(HOSTAPD_CONF_FILE),
        "interface=wlan0_ap\nhw_mode=a\nchannel=149\n",
    )?;
    let before = original.used_bytes();
    assert!(plan(&context, path, &caps(ApMode::Concurrent), &channels())?.is_none());
    assert_eq!(original.used_bytes(), before);
    assert_eq!(fs::read_dir(directory.path())?.count(), 2);
    Ok(())
}

/// Candidate admission/refusal cannot alter originals; exactly the same domain later succeeds.
#[test]
fn transformation_zero_and_partial_quota_leave_exact_source_then_same_domain_recovers(
) -> Result<(), Box<dyn std::error::Error>> {
    let original = ByteBudget::try_new(256 * 1024)?;
    let (context, _control) = crate::request_input_fixture::revocable_input(&original, || ())?;
    let directory = tempfile::tempdir()?;
    let path = directory.path().to_str().ok_or("UTF8 path")?;
    let env = b"STA_IFACE=wlan0\nAP_IFACE=wlan0\nAP_EXCLUSIVE=true\n";
    fs::write(directory.path().join(AP_ENV_FILE), env)?;
    fs::write(
        directory.path().join(HOSTAPD_CONF_FILE),
        "interface=wlan0\nhw_mode=g\nchannel=6\nssid=保留\n",
    )?;
    let baseline = original.used_bytes();
    let prepared =
        plan(&context, path, &caps(ApMode::Concurrent), &channels())?.ok_or("candidate absent")?;
    let cost = original.used_bytes() - baseline;
    drop(prepared);
    assert_eq!(original.used_bytes(), baseline);
    for spare in [0, cost / 2] {
        let held = original
            .reserve(original.limit() - original.used_bytes() - spare)
            .ok_or("quota fixture")?;
        let pressured = original.used_bytes();
        assert!(plan(&context, path, &caps(ApMode::Concurrent), &channels()).is_err());
        assert_eq!(original.used_bytes(), pressured);
        assert_eq!(fs::read(directory.path().join(AP_ENV_FILE))?, env);
        assert!(!directory.path().join(".ap-config.intent").exists());
        drop(held);
    }
    drop(plan(
        &context,
        path,
        &caps(ApMode::Concurrent),
        &channels(),
    )?);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

/// Unusable/missing native identity and unreadable optional files never trigger lossy publication.
#[test]
fn invalid_native_identity_refuses_and_optional_invalid_utf8_is_not_overwritten(
) -> Result<(), Box<dyn std::error::Error>> {
    let original = ByteBudget::try_new(256 * 1024)?;
    let (context, _control) = crate::request_input_fixture::revocable_input(&original, || ())?;
    let directory = tempfile::tempdir()?;
    let path = directory.path().to_str().ok_or("UTF8 path")?;
    fs::write(
        directory.path().join(AP_ENV_FILE),
        "STA_IFACE=012345678901234\nAP_IFACE=012345678901234\nAP_EXCLUSIVE=true\n",
    )?;
    fs::write(
        directory.path().join(HOSTAPD_CONF_FILE),
        "interface=wlan0\nchannel=6\n",
    )?;
    let mut long_name = caps(ApMode::Concurrent);
    long_name.wireless_interfaces[0].name = "012345678901234".into();
    assert!(plan(&context, path, &long_name, &channels()).is_err());
    assert!(!directory.path().join(".ap-config.intent").exists());
    fs::write(
        directory.path().join(AP_ENV_FILE),
        "STA_IFACE=wlan0\nAP_IFACE=wlan0\nAP_EXCLUSIVE=true\n",
    )?;
    fs::write(directory.path().join(DNSMASQ_AP_CONF_FILE), [0xff, 0xfe])?;
    let prepared = restore_plan(&context, path)?;
    assert!(prepared.files[2].content.is_none());
    prepared.apply(&context)?.commit()?;
    assert_eq!(
        fs::read(directory.path().join(DNSMASQ_AP_CONF_FILE))?,
        [0xff, 0xfe]
    );
    Ok(())
}
