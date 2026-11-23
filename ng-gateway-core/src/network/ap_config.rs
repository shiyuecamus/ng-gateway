//! AP configuration file renderer.
//!
//! Generates three configuration files consumed by the systemd-managed AP services:
//! - `ap-env` — shell variables sourced by `ng-gateway-ap-setup.service`
//! - `hostapd.conf` — hostapd main configuration
//! - `dnsmasq-ap.conf` — dnsmasq DHCP/DNS for AP clients
//!
//! All files are written to `/var/lib/ng-gateway/ap/` (or a configurable base directory).

pub(super) mod current;
mod target;
#[cfg(unix)]
pub(super) mod transaction;
pub(super) mod update;

use crate::network::capability::ApUsableChannel;
use ng_gateway_error::{network::ApChangeFailure, NGResult};
use ng_gateway_models::{
    domain::network::{ApMode, WifiBand},
    web::input::RequestInput,
};
use ng_gateway_runtime::admission::{
    output::{Buffer, Output},
    ByteBudget, ByteLease,
};
#[cfg(all(test, unix))]
use ng_gateway_runtime::allocation::Shared;
#[cfg(all(test, unix))]
use std::path::Path;
use std::{io, path::PathBuf};

/// Default configuration directory for AP files.
pub const AP_CONFIG_DIR: &str = "/var/lib/ng-gateway/ap";

/// Configuration file names.
pub const AP_ENV_FILE: &str = "ap-env";
pub const HOSTAPD_CONF_FILE: &str = "hostapd.conf";
pub const DNSMASQ_AP_CONF_FILE: &str = "dnsmasq-ap.conf";

/// Default Wi-Fi regulatory country code.
///
/// Required by hostapd (`country_code` + `ieee80211d=1`) to set the correct
/// regulatory domain. Without it the kernel stays in "world" mode where all
/// frequencies are marked `PASSIVE-SCAN` and the AP may not broadcast beacons,
/// making the hotspot invisible to nearby devices.
pub const DEFAULT_COUNTRY_CODE: &str = "CN";

/// Borrowed AP rendering fields remain inside the one accepted native operation.
pub struct ApRenderContext<'a> {
    /// Exact native AP interface selected by the existing configuration.
    pub interface: &'a str,
    /// User override or borrowed original SSID, without another owned intermediate.
    pub ssid: &'a str,
    /// Credentials never need a second String or diagnostic copy.
    pub password: &'a str,
    /// Explicit channel; zero retains the documented static first-boot fallback.
    pub channel: u32,
    /// Existing management address is borrowed from the original snapshot.
    pub ip: &'a str,
    /// Parsed native prefix keeps the existing fallback semantics.
    pub prefix_length: u8,
    /// Existing DHCP lower bound.
    pub dhcp_range_start: &'a str,
    /// Existing DHCP upper bound.
    pub dhcp_range_end: &'a str,
    /// Native lease duration.
    pub dhcp_lease_time: &'a str,
    /// Configured management STA, preserved during the entire operation lock.
    pub sta_iface: &'a str,
    /// Original uplink falls back to the configured STA.
    pub uplink_iface: &'a str,
    /// File and script consumers share one explicit physical/virtual operating mode.
    pub mode: ApMode,
    /// Country override or borrowed/default native regulatory code.
    pub country_code: &'a str,
}

/// Determine the 802.11 hw_mode for hostapd based on the channel number.
///
/// - Channels 1–14 → `g` (2.4 GHz, 802.11b/g/n)
/// - Channels 32–177 → `a` (5 GHz, 802.11a/n/ac)
/// - Channel 0 (auto) is resolved to a concrete channel before this is called.
pub fn hw_mode_for_channel(channel: u32) -> &'static str {
    if channel <= 14 {
        "g"
    } else {
        "a"
    }
}

/// Pick a sensible default channel when the user specifies `0` (auto).
///
/// This is the **static fallback** used when runtime channel availability data
/// is not available (e.g. during `init-network.sh` first boot before the Rust
/// process runs). Always returns 2.4 GHz channel 6 for maximum compatibility.
///
/// Prefer [`select_best_ap_channel`] when runtime `iw phy info` data is available.
pub fn default_channel_for_bands(_bands: &[WifiBand]) -> u32 {
    6
}

/// Select the best AP channel from a list of kernel-verified usable channels.
///
/// Selection strategy (in priority order):
/// 1. **Non-DFS 5 GHz** (channels 149-165) — highest throughput, least interference.
///    Among candidates, prefer channel 149 (widest availability).
/// 2. **Non-DFS 5 GHz** (channels 36-48) — good throughput, but DFS in many regions.
///    Only reached if the kernel confirms these are non-DFS for the current regulatory domain.
/// 3. **2.4 GHz channel 6** — universal fallback, minimal overlap with channels 1 and 11.
/// 4. **Any 2.4 GHz** — if channel 6 is somehow not in the list.
///
/// Returns `None` if the usable channel list is empty (caller should fall back to
/// [`default_channel_for_bands`]).
pub fn select_best_ap_channel(usable_channels: &[ApUsableChannel]) -> Option<u32> {
    if usable_channels.is_empty() {
        return None;
    }

    // Borrow candidates directly; selecting one channel requires no receiving array.
    if let Some(channel) = usable_channels
        .iter()
        .filter(|channel| channel.band == WifiBand::Band5Ghz && channel.channel >= 149)
        .map(|channel| channel.channel)
        .min()
    {
        return Some(channel);
    }
    if let Some(channel) = usable_channels
        .iter()
        .filter(|channel| channel.band == WifiBand::Band5Ghz && channel.channel <= 48)
        .map(|channel| channel.channel)
        .min()
    {
        return Some(channel);
    }
    if usable_channels.iter().any(|channel| channel.channel == 6) {
        return Some(6);
    }
    for preferred in [1, 11] {
        if usable_channels
            .iter()
            .any(|channel| channel.band == WifiBand::Band2_4Ghz && channel.channel == preferred)
        {
            return Some(preferred);
        }
    }
    if let Some(channel) = usable_channels
        .iter()
        .filter(|channel| channel.band == WifiBand::Band2_4Ghz)
        .map(|channel| channel.channel)
        .min()
    {
        return Some(channel);
    }

    None
}

/// Check whether a channel number falls in the 5 GHz range.
pub fn is_5ghz_channel(channel: u32) -> bool {
    channel >= 32
}

/// A file path and its actual native backing retire together.
struct FundedPath {
    value: PathBuf,
    _credit: ByteLease,
}

impl FundedPath {
    fn new(original: &ByteBudget, directory: &str, name: Option<&str>) -> io::Result<Self> {
        let capacity = directory
            .len()
            .checked_add(name.map_or(0, |name| name.len() + 1))
            .ok_or(io::ErrorKind::OutOfMemory)?;
        let credit = original
            .reserve(capacity)
            .ok_or(io::ErrorKind::OutOfMemory)?;
        let mut value = PathBuf::new();
        value
            .try_reserve_exact(capacity)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        if value.capacity() != capacity {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        value.push(directory);
        if let Some(name) = name {
            value.push(name);
        }
        Ok(Self {
            value,
            _credit: credit,
        })
    }
}

/// One candidate and its unique preimage/staging names are owned before effects.
struct ApFile {
    /// Stable daemon-consumed target selected by this candidate.
    path: FundedPath,
    /// Unique complete staging body; another transaction's path is never reused.
    temporary: FundedPath,
    /// Unique exact original inode retained until explicit commit or restoration.
    backup: FundedPath,
    /// An unchanged optional daemon file is absent from the publication mask.
    content: Option<Buffer>,
}

/// Complete candidate data, native paths and failure storage are admitted before mutation.
pub struct PreparedApConfig {
    /// Native scope for all target, staging, preimage and durable intent paths.
    directory: FundedPath,
    /// One unresolved mutation fences new file reads and publication attempts.
    intent: FundedPath,
    /// Transaction identity is a small copied value, never heap-shared.
    nonce: uuid::Uuid,
    /// At most the three canonical AP daemon files can be selected.
    files: [ApFile; 3],
    /// Original authority fences every new business effect without renewing its clock.
    owner: Output,
    /// Complete original/cleanup/reload evidence is admitted before any file mutation.
    failure: ApChangeFailure,
    /// Local native publication fault injection is absent from production targets.
    #[cfg(test)]
    fail_after_publish: Option<u8>,
    /// Fault-injection control is absent from every production target.
    #[cfg(test)]
    cancel_after_publish: Option<(u8, crate::request_input_fixture::InputControl)>,
    /// Native path/syscall overlap stays admitted through every target/staging retirement.
    _native: ByteLease,
}

impl PreparedApConfig {
    /// The candidate's original authority and process domain cannot be renewed by another input.
    pub(in crate::network) fn check_input(&self, context: &RequestInput<()>) -> NGResult<()> {
        context
            .check()
            .and_then(|()| self.owner.check_output())
            .map_err(crate::network::platform::input_failure)?;
        if !context
            .origin()
            .allocation_budget()
            .is_same_domain(self.owner.allocation_budget())
        {
            return Err(crate::network::platform::input_failure(
                io::ErrorKind::InvalidInput.into(),
            ));
        }
        Ok(())
    }
    /// Receive the actual renderer without reconstructing its original authority.
    pub fn receive(ctx: &RequestInput<ApRenderContext<'_>>, config_dir: &str) -> NGResult<Self> {
        ctx.check()
            .map_err(crate::network::platform::input_failure)?;
        let owner = ctx
            .origin()
            .output_owner()
            .map_err(crate::network::platform::input_failure)?;
        Self::render(ctx, owner, config_dir).map_err(crate::network::platform::input_failure)
    }

    /// Render all three bodies before any destination or transaction file is created.
    fn render(ctx: &ApRenderContext<'_>, owner: Output, config_dir: &str) -> io::Result<Self> {
        let mut env = Buffer::new(owner.clone())?;
        let mut hostapd = Buffer::new(owner.clone())?;
        let mut dnsmasq = Buffer::new(owner.clone())?;
        render_ap_env(ctx, &mut env)?;
        render_hostapd_conf(ctx, &mut hostapd)?;
        render_dnsmasq_conf(ctx, &mut dnsmasq)?;
        Self::with_contents(owner, config_dir, [Some(env), Some(hostapd), Some(dnsmasq)])
    }

    /// A real renderer or transformation transfers its already admitted complete candidate bodies.
    fn with_contents(
        owner: Output,
        config_dir: &str,
        content: [Option<Buffer>; 3],
    ) -> io::Result<Self> {
        owner.check_output()?;
        if content
            .iter()
            .flatten()
            .any(|value| !Output::ptr_eq(value.owner(), &owner))
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let original = owner.allocation_budget();
        let directory = FundedPath::new(original, config_dir, None)?;
        let intent = FundedPath::new(original, config_dir, Some(".ap-config.intent"))?;
        let nonce = uuid::Uuid::new_v4();
        let mut encoded = [0u8; 32];
        let token = nonce.simple().encode_lower(&mut encoded);
        let unique = |index, suffix| -> io::Result<FundedPath> {
            let mut credit = ByteLease::new(original.clone());
            let name = crate::network::platform::settings_data::formatted(
                &mut credit,
                format_args!(".ngg-ap-{token}-{index}.{suffix}"),
            )?;
            let path = FundedPath::new(original, config_dir, Some(&name));
            drop(name);
            drop(credit);
            path
        };
        let [env, hostapd, dnsmasq] = content;
        let files = [
            ApFile {
                path: FundedPath::new(original, config_dir, Some(AP_ENV_FILE))?,
                temporary: unique(0, "new")?,
                backup: unique(0, "old")?,
                content: env,
            },
            ApFile {
                path: FundedPath::new(original, config_dir, Some(HOSTAPD_CONF_FILE))?,
                temporary: unique(1, "new")?,
                backup: unique(1, "old")?,
                content: hostapd,
            },
            ApFile {
                path: FundedPath::new(original, config_dir, Some(DNSMASQ_AP_CONF_FILE))?,
                temporary: unique(2, "new")?,
                backup: unique(2, "old")?,
                content: dnsmasq,
            },
        ];
        let copies = files
            .iter()
            .try_fold(
                directory.value.as_os_str().len() + intent.value.as_os_str().len(),
                |total, file| {
                    total
                        .checked_add(file.path.value.as_os_str().len())?
                        .checked_add(file.temporary.value.as_os_str().len())?
                        .checked_add(file.backup.value.as_os_str().len())
                },
            )
            .and_then(|value| value.checked_mul(2))
            .and_then(|value| value.checked_add(256))
            .ok_or(io::ErrorKind::OutOfMemory)?;
        let native = original.reserve(copies).ok_or(io::ErrorKind::OutOfMemory)?;
        let failure = ApChangeFailure::reserve(original)?;
        Ok(Self {
            directory,
            intent,
            nonce,
            files,
            owner,
            failure,
            #[cfg(test)]
            fail_after_publish: None,
            #[cfg(test)]
            cancel_after_publish: None,
            _native: native,
        })
    }

    /// The actual native callback owns this transaction and every possible recovery operation.
    #[cfg(unix)]
    pub(in crate::network) fn apply<'a>(
        &'a self,
        context: &'a RequestInput<()>,
    ) -> NGResult<transaction::Applied<'a>> {
        transaction::Applied::begin(self, context)
    }

    /// Existing host registration keeps the real file work alive through actual join.
    #[cfg(all(test, unix))]
    pub async fn write(self, context: RequestInput<()>) -> NGResult<()> {
        let original = context.origin().allocation_budget().clone();
        let input = Shared::try_new(&original, move || context.map(|()| self))
            .map_err(crate::network::platform::input_failure)?;
        let completed = crate::network::platform::native_input(input, |input| {
            let context = input.context();
            let applied = input.apply(&context)?;
            if let Err(primary) = input.check_input(&context) {
                return Err(applied.fail(primary));
            }
            applied.commit()
        })
        .await?;
        drop(completed);
        Ok(())
    }
}

/// Render `ap-env` — shell variables sourced by the setup service.
fn render_ap_env(ctx: &ApRenderContext<'_>, output: &mut impl io::Write) -> io::Result<()> {
    write!(
        output,
        r#"# Auto-generated by ng-gateway — do not edit manually.
# Sourced by ng-gateway-ap-setup.service.

AP_IFACE="{iface}"
STA_IFACE="{sta_iface}"
UPLINK_IFACE="{uplink_iface}"
AP_MODE="{mode}"
AP_EXCLUSIVE="{exclusive}"
AP_IP="{ip}"
AP_PREFIX="{prefix}"
AP_DHCP_START="{dhcp_start}"
AP_DHCP_END="{dhcp_end}"
"#,
        iface = ctx.interface,
        sta_iface = ctx.sta_iface,
        uplink_iface = ctx.uplink_iface,
        mode = ctx.mode,
        exclusive = ctx.mode == ApMode::Exclusive,
        ip = ctx.ip,
        prefix = ctx.prefix_length,
        dhcp_start = ctx.dhcp_range_start,
        dhcp_end = ctx.dhcp_range_end,
    )
}

/// Render `hostapd.conf`.
///
/// Automatically selects `hw_mode` based on the channel:
/// - 2.4 GHz (ch 1–14): `hw_mode=g` with 802.11n (HT)
/// - 5 GHz (ch 36–177): `hw_mode=a` with 802.11n (HT) + 802.11ac (VHT)
///
/// Channel zero retains the explicit static first-boot fallback; runtime synchronization selects
/// from the actual target phy before AP startup.
fn render_hostapd_conf(ctx: &ApRenderContext<'_>, output: &mut impl io::Write) -> io::Result<()> {
    let channel = if ctx.channel == 0 {
        default_channel_for_bands(&[])
    } else {
        ctx.channel
    };
    let hw_mode = hw_mode_for_channel(channel);

    // Build band-specific 802.11 capability lines.
    let band_capabilities = if is_5ghz_channel(channel) {
        // 5 GHz: enable 802.11n (HT) and 802.11ac (VHT) for better throughput.
        // WMM is required for 802.11n/ac operation.
        "ieee80211n=1\nieee80211ac=1\nwmm_enabled=1"
    } else {
        // 2.4 GHz: enable 802.11n (HT) for better throughput.
        // WMM disabled to maximise compatibility with low-end IoT clients.
        "ieee80211n=1\nwmm_enabled=0"
    };

    write!(
        output,
        r#"# Auto-generated by ng-gateway — do not edit manually.
interface={iface}
driver=nl80211
ssid={ssid}
country_code={country}
ieee80211d=1
hw_mode={hw_mode}
channel={channel}
{band_capabilities}
macaddr_acl=0
auth_algs=1
ignore_broadcast_ssid=0
wpa=2
wpa_passphrase={password}
wpa_key_mgmt=WPA-PSK
ap_isolate=1
rsn_pairwise=CCMP

# Control interface for status queries
ctrl_interface=/var/run/hostapd
ctrl_interface_group=0
"#,
        iface = ctx.interface,
        ssid = ctx.ssid,
        country = ctx.country_code,
        hw_mode = hw_mode,
        channel = channel,
        band_capabilities = band_capabilities,
        password = ctx.password,
    )
}

/// Render `dnsmasq-ap.conf`.
///
/// Uses `bind-dynamic` + `listen-address` to ensure dnsmasq only listens on
/// the AP interface address. `bind-dynamic` (vs `bind-interfaces`) avoids
/// conflicts with `systemd-resolved` (127.0.0.53:53) and allows the AP
/// interface to appear after dnsmasq starts.
fn render_dnsmasq_conf(ctx: &ApRenderContext<'_>, output: &mut impl io::Write) -> io::Result<()> {
    write!(
        output,
        r#"# Auto-generated by ng-gateway — do not edit manually.
# DHCP + DNS for AP clients only.

interface={iface}
bind-dynamic
listen-address={ip}
dhcp-range={start},{end},{lease}
dhcp-option=6,{ip}

# Prevent dnsmasq from reading the host's /etc/resolv.conf
no-resolv
# Forward DNS queries to well-known public resolvers
server=8.8.8.8
server=1.1.1.1
"#,
        iface = ctx.interface,
        ip = ctx.ip,
        start = ctx.dhcp_range_start,
        end = ctx.dhcp_range_end,
        lease = ctx.dhcp_lease_time,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn rendered(
        render: impl FnOnce(&ApRenderContext<'_>, &mut Vec<u8>) -> io::Result<()>,
        ctx: &ApRenderContext<'_>,
    ) -> String {
        let mut bytes = Vec::new();
        render(ctx, &mut bytes).expect("AP native text fixture render");
        String::from_utf8(bytes).expect("AP fixture output is UTF-8")
    }

    pub(super) fn test_ctx() -> ApRenderContext<'static> {
        ApRenderContext {
            interface: "wlan0_ap",
            ssid: "NG-Gateway-ABCD",
            password: "ng-gateway",
            channel: 6,
            ip: "10.47.0.1",
            prefix_length: 24,
            dhcp_range_start: "10.47.0.10",
            dhcp_range_end: "10.47.0.200",
            dhcp_lease_time: "12h",
            sta_iface: "wlan0",
            uplink_iface: "wlan0",
            mode: ApMode::Concurrent,
            country_code: DEFAULT_COUNTRY_CODE,
        }
    }

    #[test]
    fn test_render_hostapd_2g_channel() {
        let conf = rendered(render_hostapd_conf, &test_ctx());
        assert!(conf.contains("interface=wlan0_ap"));
        assert!(conf.contains("ssid=NG-Gateway-ABCD"));
        assert!(conf.contains("hw_mode=g"));
        assert!(conf.contains("channel=6"));
        assert!(conf.contains("ieee80211n=1"));
        assert!(!conf.contains("ieee80211ac=1"));
        assert!(conf.contains("wmm_enabled=0"));
        assert!(conf.contains("wpa_passphrase=ng-gateway"));
        assert!(conf.contains("country_code=CN"));
    }

    #[test]
    fn test_render_hostapd_5g_channel() {
        let mut ctx = test_ctx();
        ctx.channel = 36;
        let conf = rendered(render_hostapd_conf, &ctx);
        assert!(conf.contains("hw_mode=a"));
        assert!(conf.contains("channel=36"));
        assert!(conf.contains("ieee80211n=1"));
        assert!(conf.contains("ieee80211ac=1"));
        assert!(conf.contains("wmm_enabled=1"));
    }

    #[test]
    fn test_render_hostapd_auto_channel_fallback_2g() {
        let mut ctx = test_ctx();
        ctx.channel = 0;
        let conf = rendered(render_hostapd_conf, &ctx);
        assert!(conf.contains("hw_mode=g"));
        assert!(conf.contains("channel=6"));
    }

    #[test]
    fn test_render_hostapd_auto_channel_2g_only() {
        let mut ctx = test_ctx();
        ctx.channel = 0;
        let conf = rendered(render_hostapd_conf, &ctx);
        assert!(conf.contains("hw_mode=g"));
        assert!(conf.contains("channel=6"));
    }

    #[test]
    fn test_render_dnsmasq_conf() {
        let conf = rendered(render_dnsmasq_conf, &test_ctx());
        assert!(conf.contains("interface=wlan0_ap"));
        assert!(conf.contains("dhcp-range=10.47.0.10,10.47.0.200,12h"));
        assert!(conf.contains("bind-dynamic"));
        assert!(conf.contains("listen-address=10.47.0.1"));
    }

    #[test]
    fn test_render_ap_env() {
        let env = rendered(render_ap_env, &test_ctx());
        assert!(env.contains("AP_IFACE=\"wlan0_ap\""));
        assert!(env.contains("AP_IP=\"10.47.0.1\""));
        assert!(env.contains("STA_IFACE=\"wlan0\""));
        assert!(env.contains("UPLINK_IFACE=\"wlan0\""));
        assert!(env.contains("AP_EXCLUSIVE=\"false\""));
        assert!(!env.contains("DEFER_NM_HANDOFF"));
    }

    #[test]
    fn test_render_ap_env_exclusive() {
        let mut ctx = test_ctx();
        ctx.mode = ApMode::Exclusive;
        ctx.interface = "wlP2p33s0";
        ctx.sta_iface = "wlP2p33s0";
        let env = rendered(render_ap_env, &ctx);
        assert!(env.contains("AP_EXCLUSIVE=\"true\""));
        assert!(env.contains("AP_IFACE=\"wlP2p33s0\""));
        assert!(!env.contains("DEFER_NM_HANDOFF"));
    }

    #[test]
    fn test_hw_mode_for_channel() {
        assert_eq!(hw_mode_for_channel(1), "g");
        assert_eq!(hw_mode_for_channel(6), "g");
        assert_eq!(hw_mode_for_channel(13), "g");
        assert_eq!(hw_mode_for_channel(14), "g");
        assert_eq!(hw_mode_for_channel(36), "a");
        assert_eq!(hw_mode_for_channel(149), "a");
        assert_eq!(hw_mode_for_channel(165), "a");
    }

    #[test]
    fn test_default_channel_for_bands() {
        assert_eq!(default_channel_for_bands(&[WifiBand::Band2_4Ghz]), 6);
        assert_eq!(default_channel_for_bands(&[WifiBand::Band5Ghz]), 6);
        assert_eq!(
            default_channel_for_bands(&[WifiBand::Band2_4Ghz, WifiBand::Band5Ghz]),
            6
        );
        assert_eq!(default_channel_for_bands(&[]), 6);
    }

    fn ch(channel: u32, frequency: u32, band: WifiBand) -> ApUsableChannel {
        ApUsableChannel {
            channel,
            frequency,
            band,
        }
    }

    #[test]
    fn test_select_best_prefers_unii3_5ghz() {
        let channels = vec![
            ch(6, 2437, WifiBand::Band2_4Ghz),
            ch(36, 5180, WifiBand::Band5Ghz),
            ch(149, 5745, WifiBand::Band5Ghz),
            ch(153, 5765, WifiBand::Band5Ghz),
        ];
        assert_eq!(select_best_ap_channel(&channels), Some(149));
    }

    #[test]
    fn test_select_best_falls_back_to_unii1() {
        let channels = vec![
            ch(1, 2412, WifiBand::Band2_4Ghz),
            ch(6, 2437, WifiBand::Band2_4Ghz),
            ch(36, 5180, WifiBand::Band5Ghz),
            ch(40, 5200, WifiBand::Band5Ghz),
        ];
        assert_eq!(select_best_ap_channel(&channels), Some(36));
    }

    #[test]
    fn test_select_best_falls_back_to_2g_ch6() {
        let channels = vec![
            ch(1, 2412, WifiBand::Band2_4Ghz),
            ch(6, 2437, WifiBand::Band2_4Ghz),
            ch(11, 2462, WifiBand::Band2_4Ghz),
        ];
        assert_eq!(select_best_ap_channel(&channels), Some(6));
    }

    #[test]
    fn test_select_best_2g_without_ch6() {
        let channels = vec![
            ch(1, 2412, WifiBand::Band2_4Ghz),
            ch(11, 2462, WifiBand::Band2_4Ghz),
        ];
        assert_eq!(select_best_ap_channel(&channels), Some(1));
    }

    #[test]
    fn test_select_best_empty() {
        assert_eq!(select_best_ap_channel(&[]), None);
    }
}

#[cfg(all(test, unix))]
#[path = "../../tests/unit/network/ap_config/native.rs"]
mod native_input_tests;
