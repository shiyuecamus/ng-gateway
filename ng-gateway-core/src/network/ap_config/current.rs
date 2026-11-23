//! Current AP file bytes retained in the original domain before parsing.

use super::{FundedPath, AP_ENV_FILE, HOSTAPD_CONF_FILE};
use ng_gateway_error::{NGError, NGResult};
use ng_gateway_models::{
    domain::network::{ApMode, ApStatus, ConfigureApRequest, WifiBand, WifiSecurity},
    web::input::RequestInput,
};
use ng_gateway_runtime::{admission::ByteLease, allocation::BackingOwner};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::{
    fs::{self, OpenOptions},
    io::{self, Read},
    net::IpAddr,
    path::Path,
};

/// Current hostapd/env text and its actual original-domain backing.
pub(in crate::network) struct CurrentApFiles {
    pub(super) hostapd: BackingOwner<String, ByteLease>,
    pub(super) environment: BackingOwner<String, ByteLease>,
}

impl CurrentApFiles {
    /// Explicit modes must agree with the legacy flag; old files retain their caller's mode.
    pub(super) fn mode(&self, fallback: ApMode) -> io::Result<ApMode> {
        let Some(value) = Self::value(&self.environment, "AP_MODE", true) else {
            return Ok(fallback);
        };
        let mode = value.parse::<ApMode>()?;
        if mode == ApMode::Unavailable {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if let Some(value) = Self::value(&self.environment, "AP_EXCLUSIVE", true) {
            let exclusive = if value.eq_ignore_ascii_case("true") {
                true
            } else if value.eq_ignore_ascii_case("false") {
                false
            } else {
                return Err(io::ErrorKind::InvalidData.into());
            };
            if exclusive != (mode == ApMode::Exclusive) {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        Ok(mode)
    }

    /// Copy only actual status fields before publication, retaining the original receiving credit.
    pub(in crate::network) fn status(
        &self,
        context: &RequestInput<()>,
        mode: ApMode,
        restore_failed: bool,
    ) -> io::Result<RequestInput<ApStatus>> {
        let mode = self.mode(mode)?;
        let original = context.origin().allocation_budget();
        if !self.hostapd.retained().is_admitted_by(original)
            || !self.environment.retained().is_admitted_by(original)
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        context.derive(|| {
            let mut credit = ByteLease::new(context.origin().allocation_budget().clone());
            let conf = |key| Self::value(&self.hostapd, key, false);
            let env = |key| Self::value(&self.environment, key, true);
            let ssid = conf("ssid")
                .map(|value| Self::copy(&mut credit, value))
                .transpose()?;
            let interface_name = conf("interface")
                .map(|value| Self::copy(&mut credit, value))
                .transpose()?;
            let channel = conf("channel").and_then(|value| value.parse::<u32>().ok());
            let frequency = channel.and_then(|channel| match channel {
                14 => Some(2484),
                1..=13 => channel.checked_mul(5)?.checked_add(2407),
                _ => channel.checked_mul(5)?.checked_add(5000),
            });
            let band = match conf("hw_mode") {
                Some("a") => WifiBand::Band5Ghz,
                _ => WifiBand::Band2_4Ghz,
            };
            let security = match (conf("wpa"), conf("wpa_key_mgmt")) {
                (Some("2"), Some("SAE")) => WifiSecurity::Wpa3Sae,
                (Some("2" | "3"), _) => WifiSecurity::Wpa2Psk,
                (Some("1"), _) => WifiSecurity::WpaPsk,
                (None | Some("0"), _) => WifiSecurity::Open,
                _ => WifiSecurity::Unknown,
            };
            let value = ApStatus {
                active: true,
                interface_name,
                ssid,
                band: Some(band),
                channel,
                frequency,
                security: Some(security),
                connected_clients: None,
                ip_address: env("AP_IP").and_then(|value| value.parse::<IpAddr>().ok()),
                prefix_length: env("AP_PREFIX").and_then(|value| value.parse::<u8>().ok()),
                ap_mode: mode,
                sta_will_disconnect: mode == ApMode::Exclusive,
                sta_restore_failed: restore_failed,
            };
            Ok((value, credit))
        })
    }

    pub(super) fn value<'a>(text: &'a str, key: &str, shell: bool) -> Option<&'a str> {
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((name, value)) = line.split_once('=') {
                if name.trim() == key {
                    let value = value.trim();
                    return Some(if shell {
                        value.trim_matches('"')
                    } else {
                        value
                    });
                }
            }
        }
        None
    }

    fn copy(credit: &mut ByteLease, text: &str) -> io::Result<String> {
        if !credit.grow(text.len()) {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        let mut value = String::new();
        value
            .try_reserve_exact(text.len())
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        if value.capacity() != text.len() {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        value.push_str(text);
        Ok(value)
    }

    /// Borrow one stable source snapshot and original user input through candidate rendering.
    pub(in crate::network) fn rendering<'a>(
        &'a self,
        context: &RequestInput<()>,
        config: &'a ConfigureApRequest,
    ) -> io::Result<RequestInput<super::ApRenderContext<'a>>> {
        context.check()?;
        let original = context.origin().allocation_budget();
        if !self.hostapd.retained().is_admitted_by(original)
            || !self.environment.retained().is_admitted_by(original)
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let conf = |key| Self::value(&self.hostapd, key, false);
        let env = |key| Self::value(&self.environment, key, true);
        let sta = env("STA_IFACE").unwrap_or("wlan0");
        let value = super::ApRenderContext {
            interface: env("AP_IFACE").unwrap_or("wlan0_ap"),
            ssid: config
                .ssid
                .as_deref()
                .unwrap_or_else(|| conf("ssid").unwrap_or_default()),
            password: config
                .password
                .as_deref()
                .unwrap_or_else(|| conf("wpa_passphrase").unwrap_or_default()),
            channel: config.channel.unwrap_or_else(|| {
                conf("channel")
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(6)
            }),
            ip: env("AP_IP").unwrap_or("10.47.0.1"),
            prefix_length: env("AP_PREFIX")
                .and_then(|value| value.parse().ok())
                .unwrap_or(24),
            dhcp_range_start: env("AP_DHCP_START").unwrap_or("10.47.0.10"),
            dhcp_range_end: env("AP_DHCP_END").unwrap_or("10.47.0.200"),
            dhcp_lease_time: "12h",
            sta_iface: sta,
            uplink_iface: env("UPLINK_IFACE").unwrap_or(sta),
            mode: self.mode(
                if env("AP_EXCLUSIVE").is_some_and(|value| value.eq_ignore_ascii_case("true")) {
                    ApMode::Exclusive
                } else {
                    ApMode::Concurrent
                },
            )?,
            country_code: config
                .country_code
                .as_deref()
                .unwrap_or_else(|| conf("country_code").unwrap_or(super::DEFAULT_COUNTRY_CODE)),
        };
        context.check()?;
        Ok(context.context().map(|()| value))
    }

    pub(in crate::network) fn read(context: &RequestInput<()>, directory: &str) -> NGResult<Self> {
        Self::ensure_clear(context, directory)?;
        let original = context.origin().allocation_budget();
        let hostapd = FundedPath::new(original, directory, Some(HOSTAPD_CONF_FILE))
            .map_err(crate::network::platform::input_failure)?;
        let environment = FundedPath::new(original, directory, Some(AP_ENV_FILE))
            .map_err(crate::network::platform::input_failure)?;
        Ok(Self {
            hostapd: Self::read_file(context, &hostapd.value)?,
            environment: Self::read_file(context, &environment.value)?,
        })
    }

    /// Read only the existing restore environment, with the same funded path/file boundary.
    pub(in crate::network) fn read_environment(
        context: &RequestInput<()>,
        directory: &str,
    ) -> NGResult<BackingOwner<String, ByteLease>> {
        Self::ensure_clear(context, directory)?;
        let path = FundedPath::new(
            context.origin().allocation_budget(),
            directory,
            Some(AP_ENV_FILE),
        )
        .map_err(crate::network::platform::input_failure)?;
        Self::read_file(context, &path.value)
    }

    fn empty(context: &RequestInput<()>) -> BackingOwner<String, ByteLease> {
        BackingOwner::new(
            String::new(),
            ByteLease::new(context.origin().allocation_budget().clone()),
        )
    }

    /// A fixed pending intent is not an invitation to replay or read a mixed generation.
    pub(super) fn ensure_clear(context: &RequestInput<()>, directory: &str) -> NGResult<()> {
        context
            .check()
            .map_err(crate::network::platform::input_failure)?;
        let path = FundedPath::new(
            context.origin().allocation_budget(),
            directory,
            Some(".ap-config.intent"),
        )
        .map_err(crate::network::platform::input_failure)?;
        match fs::symlink_metadata(&path.value) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Ok(_) => Err(ng_gateway_error::network::ApFileFault::new(
                3,
                ng_gateway_error::network::ApFileStage::Pending,
                &io::ErrorKind::AlreadyExists.into(),
            )
            .into()),
            Err(error) => Err(ng_gateway_error::network::ApFileFault::new(
                3,
                ng_gateway_error::network::ApFileStage::Prepare,
                &error,
            )
            .into()),
        }
    }

    /// Optional native text preserves the original skip policy for absent/unreadable optional files.
    pub(super) fn read_named(
        context: &RequestInput<()>,
        directory: &str,
        name: &str,
    ) -> NGResult<Option<BackingOwner<String, ByteLease>>> {
        Self::ensure_clear(context, directory)?;
        let path = FundedPath::new(context.origin().allocation_budget(), directory, Some(name))
            .map_err(crate::network::platform::input_failure)?;
        Self::read_optional(context, &path.value, None)
    }

    /// Required readers preserve the original empty-default behavior for native absence.
    fn read_file(
        context: &RequestInput<()>,
        path: &Path,
    ) -> NGResult<BackingOwner<String, ByteLease>> {
        Self::read_optional(context, path, None)
            .map(|value| value.unwrap_or_else(|| Self::empty(context)))
    }

    /// Mutation inputs preserve their original native I/O/encoding failure before any file effect.
    pub(super) fn read_required(
        context: &RequestInput<()>,
        directory: &str,
        name: &str,
        role: u8,
    ) -> NGResult<BackingOwner<String, ByteLease>> {
        Self::ensure_clear(context, directory)?;
        let path = FundedPath::new(context.origin().allocation_budget(), directory, Some(name))
            .map_err(crate::network::platform::input_failure)?;
        Self::read_optional(context, &path.value, Some(role))?.ok_or_else(|| {
            ng_gateway_error::network::ApFileFault::new(
                role,
                ng_gateway_error::network::ApFileStage::Prepare,
                &io::ErrorKind::NotFound.into(),
            )
            .into()
        })
    }

    fn read_optional(
        context: &RequestInput<()>,
        path: &Path,
        required: Option<u8>,
    ) -> NGResult<Option<BackingOwner<String, ByteLease>>> {
        context
            .check()
            .map_err(crate::network::platform::input_failure)?;
        let unavailable = |error: io::Error| match required {
            Some(role) => Err(ng_gateway_error::network::ApFileFault::new(
                role,
                ng_gateway_error::network::ApFileStage::Prepare,
                &error,
            )
            .into()),
            None => Ok(None),
        };
        // Follow existing regular-file symlinks, preserving the original supported input.
        let inspected = match fs::metadata(path) {
            Ok(value) => value,
            Err(error) => return unavailable(error),
        };
        if !inspected.is_file() {
            return if required.is_some() {
                unavailable(io::ErrorKind::InvalidInput.into())
            } else {
                Err(NGError::ServiceUnavailable)
            };
        }
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        options.custom_flags(nix::libc::O_NONBLOCK);
        let mut file = match options.open(path) {
            Ok(file) => file,
            Err(error) => return unavailable(error),
        };
        let metadata = match file.metadata() {
            Ok(value) => value,
            Err(error) => return unavailable(error),
        };
        if !metadata.is_file() {
            return if required.is_some() {
                unavailable(io::ErrorKind::InvalidInput.into())
            } else {
                Err(NGError::ServiceUnavailable)
            };
        }
        let length = usize::try_from(metadata.len()).map_err(|_| NGError::DataAdmission)?;
        let credit = context
            .origin()
            .allocation_budget()
            .reserve(length)
            .ok_or(NGError::DataAdmission)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(length)
            .map_err(|_| NGError::DataAdmission)?;
        if bytes.capacity() != length {
            return Err(NGError::DataAdmission);
        }
        bytes.resize(length, 0);
        let mut filled = 0;
        while filled < length {
            context
                .check()
                .map_err(crate::network::platform::input_failure)?;
            match file.read(&mut bytes[filled..]) {
                Ok(0) => break,
                Ok(count) => filled += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    drop(bytes);
                    drop(credit);
                    return unavailable(error);
                }
            }
        }
        if filled == length {
            let mut extra = [0u8; 1];
            loop {
                context
                    .check()
                    .map_err(crate::network::platform::input_failure)?;
                match file.read(&mut extra) {
                    Ok(0) => break,
                    Ok(_) => return Err(NGError::DataAdmission),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        drop(bytes);
                        drop(credit);
                        return unavailable(error);
                    }
                }
            }
        }
        bytes.truncate(filled);
        match String::from_utf8(bytes) {
            Ok(text) => Ok(Some(BackingOwner::new(text, credit))),
            Err(error) => {
                drop(error);
                drop(credit);
                unavailable(io::ErrorKind::InvalidData.into())
            }
        }
    }
}

#[cfg(test)]
mod native_input_tests {
    use super::*;
    use ng_gateway_runtime::admission::ByteBudget;

    fn context(original: &ByteBudget) -> io::Result<RequestInput<()>> {
        crate::request_input_fixture::input(original, || ())
    }

    /// The persisted physical/virtual mode survives configure and status even when fallback differs.
    #[test]
    fn explicit_native_mode_survives_rendering_and_status_without_reinterpreting_false(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(256 * 1024)?;
        let (context, _control) = crate::request_input_fixture::revocable_input(&original, || ())?;
        let directory = tempfile::tempdir()?;
        let path = directory.path().to_str().ok_or("UTF8 fixture")?;
        let request = no_overrides();
        for (mode, exclusive, iface) in [
            (ApMode::Concurrent, false, "wlan0_ap"),
            (ApMode::DedicatedCard, false, "wlan9"),
            (ApMode::Exclusive, true, "wlan0"),
        ] {
            fs::write(
                directory.path().join(HOSTAPD_CONF_FILE),
                format!("interface={iface}\nssid=retained\nchannel=6\n"),
            )?;
            fs::write(
                directory.path().join(AP_ENV_FILE),
                format!(
                    "AP_MODE={mode}\nAP_EXCLUSIVE={exclusive}\nAP_IFACE={iface}\nSTA_IFACE=wlan0\n"
                ),
            )?;
            let files = CurrentApFiles::read(&context, path)?;
            let view = files.rendering(&context, &request)?;
            assert_eq!(view.mode, mode);
            assert_eq!(view.interface, iface);
            let fallback = if mode == ApMode::Exclusive {
                ApMode::Concurrent
            } else {
                ApMode::Exclusive
            };
            let status = files.status(&context, fallback, false)?;
            assert_eq!(status.ap_mode, mode);
            assert_eq!(status.sta_will_disconnect, exclusive);
            let prepared = super::super::PreparedApConfig::receive(&view, path)?;
            let env = prepared.files[0]
                .content
                .as_ref()
                .ok_or("environment candidate")?;
            let text = std::str::from_utf8(env.as_ref())?;
            assert!(text.contains(&format!("AP_MODE=\"{mode}\"")));
            assert!(text.contains(&format!("AP_EXCLUSIVE=\"{exclusive}\"")));
        }
        Ok(())
    }

    /// Invalid or conflicting explicit modes fail before publication and release original credit.
    #[test]
    fn invalid_explicit_mode_cannot_be_rendered_or_reported_as_success(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(256 * 1024)?;
        let context = context(&original)?;
        let directory = tempfile::tempdir()?;
        let path = directory.path().to_str().ok_or("UTF8 fixture")?;
        let request = no_overrides();
        fs::write(directory.path().join(HOSTAPD_CONF_FILE), "ssid=retained\n")?;
        for env in [
            "AP_MODE=unavailable\n",
            "AP_MODE=unknown\n",
            "AP_MODE=\n",
            "AP_MODE=dedicated_card\nAP_EXCLUSIVE=true\n",
            "AP_MODE=exclusive\nAP_EXCLUSIVE=false\n",
            "AP_MODE=concurrent\nAP_EXCLUSIVE=invalid\n",
        ] {
            fs::write(directory.path().join(AP_ENV_FILE), env)?;
            let before = original.used_bytes();
            let files = CurrentApFiles::read(&context, path)?;
            assert_eq!(
                files
                    .rendering(&context, &request)
                    .err()
                    .ok_or("mode rendered")?
                    .kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(
                files
                    .status(&context, ApMode::Concurrent, false)
                    .err()
                    .ok_or("mode reported")?
                    .kind(),
                io::ErrorKind::InvalidData
            );
            drop(files);
            assert_eq!(original.used_bytes(), before);
            assert_eq!(fs::read_to_string(directory.path().join(AP_ENV_FILE))?, env);
            assert!(!directory.path().join(".ap-config.intent").exists());
        }
        Ok(())
    }

    /// A no-override request preserves every original file/default field.
    fn no_overrides() -> ConfigureApRequest {
        ConfigureApRequest {
            ssid: None,
            password: None,
            channel: None,
            country_code: None,
            restart: None,
        }
    }

    #[test]
    fn native_current_file_and_first_key_quote_trim_parsing_are_preserved(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let root = original.used_bytes();
        let context = context(&original)?;
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join(HOSTAPD_CONF_FILE), "# ignored\n ssid = first 字 \nssid=second\nwpa_passphrase=secret\nchannel=44\ncountry_code=US\n")?;
        fs::write(directory.path().join(AP_ENV_FILE), " AP_IFACE = \"wlan9\" \nAP_IP=\"192.0.2.1\"\nAP_PREFIX=23\nAP_DHCP_START=192.0.2.3\nAP_DHCP_END=192.0.2.99\nSTA_IFACE=\"station\"\nAP_EXCLUSIVE=TrUe\n")?;
        let files =
            CurrentApFiles::read(&context, directory.path().to_str().ok_or("fixture UTF-8")?)?;
        let config = no_overrides();
        let values = files.rendering(&context, &config)?;
        assert_eq!(values.ssid, "first 字");
        assert_eq!(values.password, "secret");
        assert_eq!(values.channel, 44);
        assert_eq!(values.country_code, "US");
        assert_eq!(values.interface, "wlan9");
        assert_eq!(values.ip, "192.0.2.1");
        assert_eq!(values.prefix_length, 23);
        assert_eq!(values.dhcp_range_start, "192.0.2.3");
        assert_eq!(values.dhcp_range_end, "192.0.2.99");
        assert_eq!(values.sta_iface, "station");
        assert_eq!(values.uplink_iface, "station");
        assert_eq!(values.mode, ApMode::Exclusive);
        assert_eq!(values.dhcp_lease_time, "12h");
        drop(values);
        drop(files);
        drop(context);
        assert_eq!(original.used_bytes(), root);
        Ok(())
    }

    #[test]
    fn missing_invalid_utf8_and_invalid_numeric_native_defaults_are_preserved(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let context = context(&original)?;
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join(HOSTAPD_CONF_FILE), [0xff, 0xfe])?;
        let files =
            CurrentApFiles::read(&context, directory.path().to_str().ok_or("fixture UTF-8")?)?;
        assert!(files.hostapd.is_empty() && files.environment.is_empty());
        let config = no_overrides();
        let defaults = files.rendering(&context, &config)?;
        assert!(defaults.ssid.is_empty() && defaults.password.is_empty());
        assert_eq!((defaults.channel, defaults.prefix_length), (6, 24));
        assert_eq!(defaults.country_code, "CN");
        assert_eq!(defaults.interface, "wlan0_ap");
        assert_eq!(defaults.ip, "10.47.0.1");
        assert_eq!(defaults.dhcp_range_start, "10.47.0.10");
        assert_eq!(defaults.dhcp_range_end, "10.47.0.200");
        assert_eq!(defaults.sta_iface, "wlan0");
        assert_eq!(defaults.uplink_iface, "wlan0");
        assert_eq!(defaults.mode, ApMode::Concurrent);
        fs::write(
            directory.path().join(HOSTAPD_CONF_FILE),
            "channel=invalid\n",
        )?;
        fs::write(directory.path().join(AP_ENV_FILE), "AP_PREFIX=999\n")?;
        let files =
            CurrentApFiles::read(&context, directory.path().to_str().ok_or("fixture UTF-8")?)?;
        let config = no_overrides();
        let values = files.rendering(&context, &config)?;
        assert_eq!((values.channel, values.prefix_length), (6, 24));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn original_regular_file_symlink_is_accepted_and_backing_follows_its_receiver(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let context = context(&original)?;
        let directory = tempfile::tempdir()?;
        let target = directory.path().join("target");
        let alias = directory.path().join("alias");
        fs::write(&target, b"ssid=value\n")?;
        std::os::unix::fs::symlink(&target, &alias)?;
        let before = original.used_bytes();
        let value = CurrentApFiles::read_file(&context, &alias)?;
        assert_eq!(&**value, "ssid=value\n");
        assert_eq!(original.used_bytes(), before + value.capacity());
        drop(value);
        assert_eq!(original.used_bytes(), before);
        Ok(())
    }

    #[test]
    fn file_payload_quota_refusal_precedes_allocation_and_same_domain_recovers(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let context = context(&original)?;
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("source");
        fs::write(&path, b"ssid=retained\n")?;
        let before = original.used_bytes();
        let pressure = original
            .reserve(original.limit() - before)
            .ok_or("quota fixture")?;
        assert!(matches!(
            CurrentApFiles::read_file(&context, &path),
            Err(NGError::DataAdmission)
        ));
        assert_eq!(original.used_bytes(), original.limit());
        drop(pressure);
        let value = CurrentApFiles::read_file(&context, &path)?;
        assert_eq!(&**value, "ssid=retained\n");
        drop(value);
        assert_eq!(original.used_bytes(), before);
        Ok(())
    }

    #[test]
    fn borrowed_fields_survive_zero_headroom_and_overrides_reuse_actual_input(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let context = context(&original)?;
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join(HOSTAPD_CONF_FILE),
            "ssid=abcdef\nwpa_passphrase=private\n",
        )?;
        let files =
            CurrentApFiles::read(&context, directory.path().to_str().ok_or("UTF8 fixture")?)?;
        let request = no_overrides();
        let before = original.used_bytes();
        let pressure = original
            .reserve(original.limit() - before)
            .ok_or("pressure")?;
        let view = files.rendering(&context, &request)?;
        assert_eq!(view.ssid, "abcdef");
        assert_eq!(view.password, "private");
        assert_eq!(original.used_bytes(), original.limit());
        drop(view);
        drop(pressure);
        assert_eq!(original.used_bytes(), before);
        let override_config = ConfigureApRequest {
            ssid: Some("override".into()),
            password: Some("override password".into()),
            country_code: Some("US".into()),
            ..no_overrides()
        };
        let view = files.rendering(&context, &override_config)?;
        assert_eq!(view.ssid, "override");
        assert_eq!(view.password, "override password");
        assert_eq!(view.country_code, "US");
        assert_eq!(original.used_bytes(), before);
        Ok(())
    }

    /// A request view borrows its override and one captured file generation until render completes.
    #[test]
    fn rendering_borrows_one_source_generation_and_actual_override_storage(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(128 * 1024)?;
        let (context, _control) = crate::request_input_fixture::revocable_input(&original, || ())?;
        let directory = tempfile::tempdir()?;
        let path = directory.path().to_str().ok_or("UTF8 path")?;
        fs::write(
            directory.path().join(HOSTAPD_CONF_FILE),
            "ssid=first\nwpa_passphrase=first secret\nchannel=6\n",
        )?;
        fs::write(
            directory.path().join(AP_ENV_FILE),
            "STA_IFACE=wlan0\nAP_IFACE=wlan0_ap\n",
        )?;
        let files = CurrentApFiles::read(&context, path)?;
        fs::write(
            directory.path().join(HOSTAPD_CONF_FILE),
            "ssid=second\nchannel=44\n",
        )?;
        let config = ConfigureApRequest {
            country_code: Some("US".into()),
            ..no_overrides()
        };
        let before = original.used_bytes();
        let render = files.rendering(&context, &config)?;
        assert_eq!(render.ssid, "first");
        assert_eq!(render.password, "first secret");
        assert_eq!(render.channel, 6);
        assert_eq!(
            render.country_code.as_ptr(),
            config
                .country_code
                .as_ref()
                .ok_or("override absent")?
                .as_ptr()
        );
        assert_eq!(original.used_bytes(), before);
        let prepared = super::super::PreparedApConfig::receive(&render, path)?;
        drop(render);
        drop(files);
        let body = prepared.files[1]
            .content
            .as_ref()
            .ok_or("candidate missing")?;
        let text = std::str::from_utf8(body.as_ref())?;
        assert!(text.contains("ssid=first\n") && text.contains("country_code=US\n"));
        // An outside writer is not this operation's lock. Capturing one input generation does
        // not grant permission to publish over that outside mutation.
        assert!(
            fs::read_to_string(directory.path().join(HOSTAPD_CONF_FILE))?.contains("ssid=second")
        );
        Ok(())
    }

    #[test]
    fn nonregular_current_input_is_refused_before_a_read() -> Result<(), Box<dyn std::error::Error>>
    {
        let original = ByteBudget::try_new(64 * 1024)?;
        let context = context(&original)?;
        let directory = tempfile::tempdir()?;
        assert!(matches!(
            CurrentApFiles::read_file(&context, directory.path()),
            Err(NGError::ServiceUnavailable)
        ));
        Ok(())
    }

    /// Native file parsing preserves all status fields and charges only the actual owned strings.
    #[test]
    fn status_projection_preserves_native_fields_and_retains_actual_receiving_backing(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(128 * 1024)?;
        let root = original.used_bytes();
        let context = context(&original)?;
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join(HOSTAPD_CONF_FILE), "# ignored\n ssid = first 字 \nssid=second\ninterface = wlan0_ap\nhw_mode=a\nchannel=44\nwpa=2\nwpa_key_mgmt=SAE\n")?;
        fs::write(
            directory.path().join(AP_ENV_FILE),
            "AP_IP = \"2001:db8::1\"\nAP_PREFIX=\"64\"\n",
        )?;
        let files = CurrentApFiles::read(
            &context,
            directory.path().to_str().ok_or("non-UTF8 fixture")?,
        )?;
        let status = files.status(&context, ApMode::Exclusive, true)?;
        assert_eq!(status.ssid.as_deref(), Some("first 字"));
        assert_eq!(status.interface_name.as_deref(), Some("wlan0_ap"));
        assert_eq!(status.channel, Some(44));
        assert_eq!(status.frequency, Some(5220));
        assert_eq!(status.band, Some(WifiBand::Band5Ghz));
        assert_eq!(status.security, Some(WifiSecurity::Wpa3Sae));
        assert_eq!(status.ip_address, Some("2001:db8::1".parse()?));
        assert_eq!(status.prefix_length, Some(64));
        assert!(status.active && status.sta_will_disconnect && status.sta_restore_failed);
        assert_eq!(status.connected_clients, None);
        drop(files);
        drop(context);
        assert!(original.used_bytes() > root);
        assert_eq!(status.ssid.as_deref(), Some("first 字"));
        drop(status);
        assert_eq!(original.used_bytes(), root);
        Ok(())
    }

    /// Security/default semantics remain native, and overflowing frequency arithmetic is unknown.
    #[test]
    fn status_security_defaults_and_numeric_overflow_do_not_allocate_intermediates(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(128 * 1024)?;
        let context = context(&original)?;
        let directory = tempfile::tempdir()?;
        let path = directory.path().to_str().ok_or("non-UTF8 fixture")?;
        for (text, expected) in [
            ("", WifiSecurity::Open),
            ("wpa=0", WifiSecurity::Open),
            ("wpa=1", WifiSecurity::WpaPsk),
            ("wpa=2", WifiSecurity::Wpa2Psk),
            ("wpa=3", WifiSecurity::Wpa2Psk),
            ("wpa=2\nwpa_key_mgmt=SAE", WifiSecurity::Wpa3Sae),
            ("wpa=invalid", WifiSecurity::Unknown),
        ] {
            fs::write(directory.path().join(HOSTAPD_CONF_FILE), text)?;
            let files = CurrentApFiles::read(&context, path)?;
            let status = files.status(&context, ApMode::Concurrent, false)?;
            assert_eq!(status.security, Some(expected));
            assert_eq!(status.band, Some(WifiBand::Band2_4Ghz));
            assert_eq!(status.interface_name, None);
        }
        fs::write(
            directory.path().join(HOSTAPD_CONF_FILE),
            "channel=4294967295\nssid=\n",
        )?;
        fs::write(
            directory.path().join(AP_ENV_FILE),
            "AP_IP=not-an-ip\nAP_PREFIX=256\n",
        )?;
        let status =
            CurrentApFiles::read(&context, path)?.status(&context, ApMode::Unavailable, false)?;
        assert_eq!(status.ssid.as_deref(), Some(""));
        assert_eq!(status.channel, Some(u32::MAX));
        assert_eq!(status.frequency, None);
        assert_eq!(status.ip_address, None);
        assert_eq!(status.prefix_length, None);
        Ok(())
    }

    /// Zero/partial quota and a foreign domain cannot publish a partial status or replace origin.
    #[test]
    fn status_field_receiving_refuses_pressure_then_recovers_in_the_original_domain(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(128 * 1024)?;
        let context = context(&original)?;
        let directory = tempfile::tempdir()?;
        fs::write(
            directory.path().join(HOSTAPD_CONF_FILE),
            "ssid=complete status 名称\ninterface=wlan0_ap\n",
        )?;
        let files = CurrentApFiles::read(
            &context,
            directory.path().to_str().ok_or("non-UTF8 fixture")?,
        )?;
        let baseline = original.used_bytes();
        for headroom in [0, 5, "complete status 名称".len() + 4] {
            let held = original
                .reserve(original.limit() - original.used_bytes() - headroom)
                .ok_or("pressure admission")?;
            let pressured = original.used_bytes();
            assert!(files
                .status(&context, ApMode::Concurrent, false)
                .is_err_and(|error| error.kind() == io::ErrorKind::OutOfMemory));
            assert_eq!(original.used_bytes(), pressured);
            drop(held);
            assert_eq!(original.used_bytes(), baseline);
        }
        let foreign = ByteBudget::try_new(128 * 1024)?;
        let other = crate::request_input_fixture::input(&foreign, || ())?;
        assert!(files
            .status(&other, ApMode::Concurrent, false)
            .is_err_and(|error| error.kind() == io::ErrorKind::InvalidInput));
        let status = files.status(&context, ApMode::Concurrent, false)?;
        assert_eq!(status.ssid.as_deref(), Some("complete status 名称"));
        Ok(())
    }
}
