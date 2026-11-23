//! Borrowed AP source text becomes complete admitted candidates before native publication.

use super::{
    current::CurrentApFiles, target::ApTarget, PreparedApConfig, AP_ENV_FILE, DNSMASQ_AP_CONF_FILE,
    HOSTAPD_CONF_FILE,
};
use crate::network::capability::ApUsableChannel;
use ng_gateway_error::NGResult;
use ng_gateway_models::{
    domain::network::{ApMode, NetworkCapabilities},
    web::input::RequestInput,
};
use ng_gateway_runtime::{
    admission::{output::Buffer, ByteLease},
    allocation::BackingOwner,
};
use std::{
    fmt,
    io::{self, Write},
};
#[cfg(test)]
#[path = "../../../tests/unit/network/ap_config/update.rs"]
mod tests;

/// Interface text is rendered directly into funded outputs, without an intermediate String.
#[derive(Clone, Copy)]
pub(super) enum Interface<'a> {
    /// Existing physical AP card or an already configured concurrent interface.
    Existing(&'a str),
    /// The original supported virtual interface convention remains valid within IFNAMSIZ.
    Virtual(&'a str),
}

impl fmt::Display for Interface<'_> {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Existing(value) => output.write_str(value),
            Self::Virtual(value) => write!(output, "{value}_ap"),
        }
    }
}

impl Interface<'_> {
    /// Compare rendered native identity without allocating a formatted virtual name.
    pub(super) fn matches(self, name: Option<&str>) -> bool {
        match self {
            Self::Existing(value) => name == Some(value),
            Self::Virtual(value) => name.and_then(|name| name.strip_suffix("_ap")) == Some(value),
        }
    }

    /// The native name also has one unambiguous whitespace-free journal representation.
    pub(super) fn validate(self) -> io::Result<Self> {
        let (name, extra) = match self {
            Self::Existing(value) => (value, 0),
            Self::Virtual(value) => (value, 3),
        };
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.:-".contains(&byte))
            || name
                .len()
                .checked_add(extra)
                .is_none_or(|length| length >= 16)
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(self)
    }
}

/// One source generation supplies target selection, phy query and every output candidate.
pub(in crate::network) struct ApSynchronization<'a> {
    /// Actual original input; preparing another response cannot replace its authority.
    context: &'a RequestInput<()>,
    /// The same configured directory remains borrowed until preparation is complete.
    directory: &'a str,
    /// Actual capability data remains owned by the already admitted native caller.
    caps: &'a NetworkCapabilities,
    /// Required source backing never becomes an uncharged intermediate String.
    environment: BackingOwner<String, ByteLease>,
    /// Required source data shares the same native operation lock as publication.
    hostapd: BackingOwner<String, ByteLease>,
    /// Optional unreadable daemon configuration retains its original skip behavior.
    dnsmasq: Option<BackingOwner<String, ByteLease>>,
}

impl<'a> ApSynchronization<'a> {
    /// Read one complete source snapshot before selecting a physical AP target.
    pub(in crate::network) fn read(
        context: &'a RequestInput<()>,
        directory: &'a str,
        caps: &'a NetworkCapabilities,
    ) -> NGResult<Self> {
        context
            .check()
            .map_err(crate::network::platform::input_failure)?;
        let environment = CurrentApFiles::read_required(context, directory, AP_ENV_FILE, 0)?;
        let hostapd = CurrentApFiles::read_required(context, directory, HOSTAPD_CONF_FILE, 1)?;
        let dnsmasq = CurrentApFiles::read_named(context, directory, DNSMASQ_AP_CONF_FILE)?;
        CurrentApFiles::ensure_clear(context, directory)?;
        Ok(Self {
            context,
            directory,
            caps,
            environment,
            hostapd,
            dnsmasq,
        })
    }

    /// Channel discovery belongs to the selected AP radio, never the first enumerated card.
    pub(in crate::network) fn phy(&self) -> NGResult<&str> {
        ApTarget::select(&self.environment, self.caps).map(|target| target.phy)
    }

    /// Resolve drift from the same stable source/target snapshot without line vectors or copies.
    pub(in crate::network) fn prepare(
        &self,
        channels: &[ApUsableChannel],
    ) -> NGResult<Option<PreparedApConfig>> {
        self.context
            .check()
            .map_err(crate::network::platform::input_failure)?;
        let target = ApTarget::select(&self.environment, self.caps)?;
        let env = &self.environment;
        let conf = &self.hostapd;
        let exclusive = CurrentApFiles::value(env, "AP_EXCLUSIVE", true)
            .is_some_and(|value| value.eq_ignore_ascii_case("true"));
        let runtime_exclusive = self.caps.ap_mode == ApMode::Exclusive;
        let mode_changed = CurrentApFiles::value(env, "AP_MODE", true)
            .and_then(|value| value.parse::<ApMode>().ok())
            != Some(self.caps.ap_mode);
        let identity_changed = mode_changed
            || exclusive != runtime_exclusive
            || !target
                .interface
                .matches(CurrentApFiles::value(env, "AP_IFACE", true))
            || !target
                .interface
                .matches(CurrentApFiles::value(conf, "interface", false))
            || self.dnsmasq.as_ref().is_some_and(|text| {
                !target
                    .interface
                    .matches(CurrentApFiles::value(text, "interface", false))
            });
        let old_channel = CurrentApFiles::value(conf, "channel", false)
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(0);
        let old_hw = CurrentApFiles::value(conf, "hw_mode", false).unwrap_or("g");
        let usable = old_channel > 0 && channels.iter().any(|value| value.channel == old_channel);
        let channel = if usable {
            old_channel
        } else {
            super::select_best_ap_channel(channels)
                .unwrap_or_else(|| super::default_channel_for_bands(&[]))
        };
        let hw = super::hw_mode_for_channel(channel);
        let band_changed = old_hw != hw || old_channel == 0 || !usable;
        if !identity_changed && !band_changed {
            return Ok(None);
        }
        let owner = self
            .context
            .origin()
            .output_owner()
            .map_err(crate::network::platform::input_failure)?;
        let environment = if identity_changed {
            let mut output =
                Buffer::new(owner.clone()).map_err(crate::network::platform::input_failure)?;
            environment(&mut output, env, target.interface, self.caps.ap_mode)
                .map_err(crate::network::platform::input_failure)?;
            Some(output)
        } else {
            None
        };
        let mut hostapd =
            Buffer::new(owner.clone()).map_err(crate::network::platform::input_failure)?;
        hostapd_config(
            &mut hostapd,
            conf,
            target.interface,
            identity_changed,
            hw,
            channel,
        )
        .map_err(crate::network::platform::input_failure)?;
        let dnsmasq = if identity_changed {
            match &self.dnsmasq {
                Some(text) => {
                    let mut output = Buffer::new(owner.clone())
                        .map_err(crate::network::platform::input_failure)?;
                    interface_config(&mut output, text, target.interface)
                        .map_err(crate::network::platform::input_failure)?;
                    Some(output)
                }
                None => None,
            }
        } else {
            None
        };
        self.context
            .check()
            .map_err(crate::network::platform::input_failure)?;
        PreparedApConfig::with_contents(
            owner,
            self.directory,
            [environment, Some(hostapd), dnsmasq],
        )
        .map(Some)
        .map_err(crate::network::platform::input_failure)
    }

    /// A service-changing operation still preadmits a concrete failure/intent owner for a no-op file plan.
    pub(in crate::network) fn prepare_for_service(
        &self,
        channels: &[ApUsableChannel],
    ) -> NGResult<PreparedApConfig> {
        match self.prepare(channels)? {
            Some(value) => Ok(value),
            None => {
                let owner = self
                    .context
                    .origin()
                    .output_owner()
                    .map_err(crate::network::platform::input_failure)?;
                PreparedApConfig::with_contents(owner, self.directory, [None, None, None])
                    .map_err(crate::network::platform::input_failure)
            }
        }
    }
}

/// Read an assignment key while leaving unrelated source bytes untouched.
fn key(line: &str) -> Option<&str> {
    let text = line.trim();
    if text.starts_with('#') {
        return None;
    }
    text.split_once('=').map(|(name, _)| name.trim())
}

/// Preserve the original line terminator when replacing a recognized key.
fn ending(line: &str) -> &'static str {
    if line.ends_with("\r\n") {
        "\r\n"
    } else if line.ends_with('\n') {
        "\n"
    } else {
        ""
    }
}

/// Required absent keys are appended without joining or copying all source lines.
fn append(output: &mut Buffer, line: fmt::Arguments<'_>) -> io::Result<()> {
    if output.as_ref().last().is_some_and(|byte| *byte != b'\n') {
        output.write_all(b"\n")?;
    }
    writeln!(output, "{line}")
}

/// The two mode fields are canonicalized together; all custom data and comments retain bytes.
fn environment(
    output: &mut Buffer,
    text: &str,
    interface: Interface<'_>,
    mode: ApMode,
) -> io::Result<()> {
    let mut present = [false; 3];
    for line in text.split_inclusive('\n') {
        match key(line) {
            Some("AP_IFACE") => {
                write!(output, "AP_IFACE=\"{interface}\"{}", ending(line))?;
                present[0] = true;
            }
            Some("AP_MODE") => {
                write!(output, "AP_MODE=\"{mode}\"{}", ending(line))?;
                present[2] = true;
            }
            Some("AP_EXCLUSIVE") => {
                write!(
                    output,
                    "AP_EXCLUSIVE=\"{}\"{}",
                    mode == ApMode::Exclusive,
                    ending(line)
                )?;
                present[1] = true;
            }
            _ => output.write_all(line.as_bytes())?,
        }
    }
    if !present[0] {
        append(output, format_args!("AP_IFACE=\"{interface}\""))?;
    }
    if !present[1] {
        append(
            output,
            format_args!("AP_EXCLUSIVE=\"{}\"", mode == ApMode::Exclusive),
        )?;
    }
    if !present[2] {
        append(output, format_args!("AP_MODE=\"{mode}\""))?;
    }
    Ok(())
}

/// Both daemon interface selectors use the same native identity, including originally absent keys.
fn interface_config(output: &mut Buffer, text: &str, interface: Interface<'_>) -> io::Result<()> {
    let mut present = false;
    for line in text.split_inclusive('\n') {
        if key(line) == Some("interface") {
            write!(output, "interface={interface}{}", ending(line))?;
            present = true;
        } else {
            output.write_all(line.as_bytes())?;
        }
    }
    if !present {
        append(output, format_args!("interface={interface}"))?;
    }
    Ok(())
}

/// Capability lines describe the selected channel exactly once, after its first occurrence.
fn capabilities(output: &mut Buffer, channel: u32) -> io::Result<()> {
    if super::is_5ghz_channel(channel) {
        append(
            output,
            format_args!("ieee80211n=1\nieee80211ac=1\nwmm_enabled=1"),
        )
    } else {
        append(output, format_args!("ieee80211n=1\nwmm_enabled=0"))
    }
}

/// Update only runtime-owned hostapd fields, without intermediate line vectors or password copies.
fn hostapd_config(
    output: &mut Buffer,
    text: &str,
    interface: Interface<'_>,
    mode_changed: bool,
    hw: &str,
    channel: u32,
) -> io::Result<()> {
    let mut present = [false; 3];
    for line in text.split_inclusive('\n') {
        match key(line) {
            Some("ieee80211n" | "ieee80211ac" | "wmm_enabled") => {}
            Some("interface") if mode_changed => {
                write!(output, "interface={interface}{}", ending(line))?;
                present[0] = true;
            }
            Some("hw_mode") => {
                write!(output, "hw_mode={hw}{}", ending(line))?;
                present[1] = true;
            }
            Some("channel") => {
                write!(output, "channel={channel}{}", ending(line))?;
                if !present[2] {
                    capabilities(output, channel)?;
                }
                present[2] = true;
            }
            _ => output.write_all(line.as_bytes())?,
        }
    }
    if mode_changed && !present[0] {
        append(output, format_args!("interface={interface}"))?;
    }
    if !present[1] {
        append(output, format_args!("hw_mode={hw}"))?;
    }
    if !present[2] {
        append(output, format_args!("channel={channel}"))?;
        capabilities(output, channel)?;
    }
    Ok(())
}
