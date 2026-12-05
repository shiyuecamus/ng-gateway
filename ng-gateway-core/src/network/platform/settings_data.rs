//! Actual data receiving for saved-connection results and restore fingerprints.

use ng_gateway_domain::domain::network::SavedWifiConnection;
#[cfg(any(test, target_os = "macos"))]
use ng_gateway_domain::domain::network::{IpConfig, IpMethod, Ipv4Config, StaticIpConfig};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{BackingOwner, Buffer},
};
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
use std::{alloc::Layout, net::IpAddr};
use std::{
    fmt::{self, Arguments, Result as FmtResult, Write},
    io::{ErrorKind as StdErrorKind, Result as StdResult},
};
#[cfg(any(test, target_os = "linux"))]
use std::{
    fmt::{Display, Formatter},
    net::Ipv4Addr,
    path::{Path, PathBuf},
};
#[cfg(any(test, target_os = "linux"))]
use zbus::Array;

/// Stream a native SSID with the same replacement characters as UTF-8 lossy decoding.
#[cfg(any(test, target_os = "linux"))]
pub(super) struct SsidBytes<'a>(pub(super) &'a [u8]);
#[cfg(any(test, target_os = "linux"))]
impl Display for SsidBytes<'_> {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        for chunk in self.0.utf8_chunks() {
            output.write_str(chunk.valid())?;
            if !chunk.invalid().is_empty() {
                output.write_str("\u{fffd}")?;
            }
        }
        Ok(())
    }
}

/// Retain the full native filename, including non-UTF-8 launch-directory components.
#[cfg(any(test, target_os = "linux"))]
pub(in crate::network) fn path(credit: &mut ByteLease, value: &Path) -> StdResult<PathBuf> {
    let bytes = value.as_os_str().len();
    if !credit.grow(bytes) {
        return Err(StdErrorKind::OutOfMemory.into());
    }
    let mut path = PathBuf::new();
    path.try_reserve_exact(bytes)
        .map_err(|_| StdErrorKind::OutOfMemory)?;
    if path.capacity() != bytes {
        return Err(StdErrorKind::OutOfMemory.into());
    }
    path.push(value);
    Ok(path)
}

/// Exact text is admitted before its physical String is created.
pub(in crate::network) fn text(credit: &mut ByteLease, value: &str) -> StdResult<String> {
    if !credit.grow(value.len()) {
        return Err(StdErrorKind::OutOfMemory.into());
    }
    let mut result = String::new();
    result
        .try_reserve_exact(value.len())
        .map_err(|_| StdErrorKind::OutOfMemory)?;
    if result.capacity() != value.len() {
        return Err(StdErrorKind::OutOfMemory.into());
    }
    result.push_str(value);
    Ok(result)
}

/// Native Display is counted without building an intermediate String.
pub(in crate::network) fn formatted(
    credit: &mut ByteLease,
    value: Arguments<'_>,
) -> StdResult<String> {
    struct Count(usize);
    impl Write for Count {
        fn write_str(&mut self, value: &str) -> FmtResult {
            self.0 = self.0.checked_add(value.len()).ok_or(fmt::Error)?;
            Ok(())
        }
    }
    let mut count = Count(0);
    fmt::write(&mut count, value).map_err(|_| StdErrorKind::OutOfMemory)?;
    if !credit.grow(count.0) {
        return Err(StdErrorKind::OutOfMemory.into());
    }
    let mut result = String::new();
    result
        .try_reserve_exact(count.0)
        .map_err(|_| StdErrorKind::OutOfMemory)?;
    if result.capacity() != count.0 {
        return Err(StdErrorKind::OutOfMemory.into());
    }
    fmt::write(&mut result, value).map_err(|_| StdErrorKind::InvalidData)?;
    Ok(result)
}

/// Fingerprint data carries an independent original receipt beyond its native map.
#[cfg(any(test, target_os = "linux"))]
#[derive(Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub(super) struct Ipv4Fingerprint {
    pub(super) method: String,
    pub(super) address: Option<String>,
    pub(super) prefix: Option<u8>,
    pub(super) gateway: Option<String>,
}

#[cfg(any(test, target_os = "linux"))]
impl Ipv4Fingerprint {
    pub(super) fn receive(
        original: &ByteBudget,
        method: &str,
        address: Option<(IpAddr, u8)>,
        gateway: Option<&str>,
    ) -> StdResult<BackingOwner<Self, ByteLease>> {
        let mut credit = ByteLease::new(original.clone());
        let method = text(&mut credit, method)?;
        let (address, prefix) = match address {
            Some((address, prefix)) => (
                Some(formatted(&mut credit, format_args!("{address}"))?),
                Some(prefix),
            ),
            None => (None, None),
        };
        let gateway = gateway.map(|value| text(&mut credit, value)).transpose()?;
        Ok(BackingOwner::new(
            Self {
                method,
                address,
                prefix,
                gateway,
            },
            credit,
        ))
    }
}

/// Rows and their copied fields retain distinct original receipts until a real receiver takes them.
pub(super) struct SavedConnections {
    values: Buffer<SavedWifiConnection>,
    fields: ByteLease,
}

impl SavedConnections {
    pub(super) fn new(original: &ByteBudget) -> Self {
        Self {
            values: Buffer::default(),
            fields: ByteLease::new(original.clone()),
        }
    }

    pub(super) fn reserve_row(&mut self) -> StdResult<()> {
        if self.values.len() == self.values.capacity() {
            let next = self
                .values
                .capacity()
                .checked_mul(2)
                .ok_or(StdErrorKind::OutOfMemory)?
                .max(4);
            self.values.try_grow_capacity(self.fields.budget(), next)?;
        }
        Ok(())
    }

    pub(in crate::network) fn text(&mut self, value: &str) -> StdResult<String> {
        text(&mut self.fields, value)
    }

    pub(in crate::network) fn formatted(&mut self, value: Arguments<'_>) -> StdResult<String> {
        formatted(&mut self.fields, value)
    }

    #[cfg(any(test, target_os = "linux"))]
    pub(super) fn lossy(&mut self, bytes: &[u8]) -> StdResult<String> {
        self.formatted(format_args!("{}", SsidBytes(bytes)))
    }

    #[cfg(any(test, target_os = "macos"))]
    pub(super) fn addresses(&mut self, values: &[IpAddr]) -> StdResult<Vec<IpAddr>> {
        let bytes = Layout::array::<IpAddr>(values.len())
            .map_err(|_| StdErrorKind::OutOfMemory)?
            .size();
        if !self.fields.grow(bytes) {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        let mut result = Vec::new();
        result
            .try_reserve_exact(values.len())
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if result.capacity() != values.len() {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        result.extend_from_slice(values);
        Ok(result)
    }

    #[cfg(any(test, target_os = "macos"))]
    pub(super) fn domains(&mut self, values: &[String]) -> StdResult<Vec<String>> {
        let bytes = Layout::array::<String>(values.len())
            .map_err(|_| StdErrorKind::OutOfMemory)?
            .size();
        if !self.fields.grow(bytes) {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        let mut result = Vec::new();
        result
            .try_reserve_exact(values.len())
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if result.capacity() != values.len() {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        for value in values {
            result.push(self.text(value)?);
        }
        Ok(result)
    }

    #[cfg(any(test, target_os = "macos"))]
    pub(super) fn ipv4(&mut self, value: &Ipv4Config) -> StdResult<IpConfig> {
        match value.method {
            IpMethod::Static if value.addresses.is_empty() => Ok(IpConfig::Dhcp {
                dns: None,
                search_domains: None,
            }),
            IpMethod::Disabled => Ok(IpConfig::Disabled),
            _ => {
                let dns = if value.dns.is_empty() {
                    None
                } else {
                    Some(self.addresses(&value.dns)?)
                };
                let search_domains = if value.search_domains.is_empty() {
                    None
                } else {
                    Some(self.domains(&value.search_domains)?)
                };
                Ok(match (value.method, value.addresses.first()) {
                    (IpMethod::Static, Some(address)) => IpConfig::Static {
                        config: StaticIpConfig {
                            ip_address: address.address,
                            prefix_length: address.prefix_length,
                            gateway: value.gateway,
                            dns,
                            search_domains,
                        },
                    },
                    _ => IpConfig::Dhcp {
                        dns,
                        search_domains,
                    },
                })
            }
        }
    }

    #[cfg(any(test, target_os = "linux"))]
    pub(super) fn native_ssid(&mut self, values: &Array<'_>) -> StdResult<String> {
        let mut bytes = Buffer::try_with_capacity(self.fields.budget(), values.len())?;
        for value in values
            .iter()
            .filter_map(|value| value.downcast_ref::<u8>().ok())
        {
            bytes.try_push_with(|| value)?;
        }
        self.lossy(&bytes)
    }

    #[cfg(any(test, target_os = "linux"))]
    pub(super) fn native_dns(&mut self, values: &Array<'_>) -> StdResult<Vec<IpAddr>> {
        let count = values
            .iter()
            .filter(|value| value.downcast_ref::<u32>().is_ok())
            .count();
        let bytes = Layout::array::<IpAddr>(count)
            .map_err(|_| StdErrorKind::OutOfMemory)?
            .size();
        if !self.fields.grow(bytes) {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        let mut result = Vec::new();
        result
            .try_reserve_exact(count)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if result.capacity() != count {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        for value in values
            .iter()
            .filter_map(|value| value.downcast_ref::<u32>().ok())
        {
            // Preserve the original NM settings interpretation exactly on every endian host.
            result.push(IpAddr::V4(Ipv4Addr::from(u32::from_ne_bytes(
                value.to_ne_bytes(),
            ))));
        }
        Ok(result)
    }

    #[cfg(any(test, target_os = "linux"))]
    pub(super) fn native_domains(&mut self, values: &Array<'_>) -> StdResult<Vec<String>> {
        let count = values
            .iter()
            .filter(|value| value.downcast_ref::<&str>().is_ok())
            .count();
        let bytes = Layout::array::<String>(count)
            .map_err(|_| StdErrorKind::OutOfMemory)?
            .size();
        if !self.fields.grow(bytes) {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        let mut result = Vec::new();
        result
            .try_reserve_exact(count)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if result.capacity() != count {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        for value in values
            .iter()
            .filter_map(|value| value.downcast_ref::<&str>().ok())
        {
            result.push(self.text(value)?);
        }
        Ok(result)
    }

    #[cfg(any(test, target_os = "linux"))]
    pub(super) fn sort_linux(&mut self) {
        self.values.sort_by(|a, b| {
            b.is_active
                .cmp(&a.is_active)
                .then(b.last_connected.cmp(&a.last_connected))
        });
    }

    pub(super) fn push(&mut self, value: SavedWifiConnection) -> StdResult<()> {
        self.values.try_push_with(move || value)
    }

    pub(super) fn finish(self, receiving: &DataLease) -> StdResult<Vec<SavedWifiConnection>> {
        let values = self.values.transfer(receiving)?;
        BackingOwner::new(values, self.fields).transfer(receiving)
    }
}

#[cfg(test)]
mod native_input_tests {
    use super::*;
    use ::zbus::Array;
    use ng_gateway_domain::domain::network::{Ipv4AddressInfo, WifiSecurity};
    use std::{
        error::Error as StdError,
        io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
        net::Ipv4Addr,
    };

    #[test]
    fn fingerprint_has_independent_exact_data_lifetime_and_same_domain_recovery() -> StdResult<()> {
        let original = ByteBudget::try_new(4096)?;
        let before = original.used_bytes();
        let address = "192.0.2.17".parse().map_err(IoError::other)?;
        let value =
            Ipv4Fingerprint::receive(&original, "manual", Some((address, 24)), Some("192.0.2.1"))?;
        assert_eq!(value.address.as_deref(), Some("192.0.2.17"));
        assert_eq!(value.prefix, Some(24));
        let held = original.used_bytes() - before;
        assert!(held > 0);
        drop(value);
        assert_eq!(original.used_bytes(), before);
        for spare in [0, 7] {
            let pressure = original
                .reserve(original.limit() - before - spare)
                .ok_or(StdErrorKind::OutOfMemory)?;
            let used = original.used_bytes();
            assert!(Ipv4Fingerprint::receive(
                &original,
                "manual",
                Some((address, 24)),
                Some("192.0.2.1")
            )
            .is_err());
            assert_eq!(original.used_bytes(), used);
            drop(pressure);
        }
        let value = Ipv4Fingerprint::receive(&original, "auto", None, None)?;
        assert_eq!(value.method, "auto");
        drop(value);
        assert_eq!(original.used_bytes(), before);
        Ok(())
    }

    #[test]
    fn saved_rows_transfer_actual_array_and_text_receipts_to_final_receiver() -> StdResult<()> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let before = original.used_bytes();
        let receiver = DataLease::from(ByteLease::new(original.clone()));
        let mut result = SavedConnections::new(&original);
        result.reserve_row()?;
        let ssid = result.lossy(b"office \xff\xfe")?;
        assert_eq!(ssid, String::from_utf8_lossy(b"office \xff\xfe"));
        let uuid = result.text("uuid-first")?;
        result.push(SavedWifiConnection {
            uuid,
            ssid,
            is_active: false,
            autoconnect: true,
            security: WifiSecurity::Open,
            ip_config: IpConfig::Dhcp {
                dns: None,
                search_domains: None,
            },
            last_connected: None,
        })?;
        result.reserve_row()?;
        let ssid = result.text("active")?;
        let uuid = result.text("uuid-second")?;
        result.push(SavedWifiConnection {
            uuid,
            ssid,
            is_active: true,
            autoconnect: true,
            security: WifiSecurity::Unknown,
            ip_config: IpConfig::Disabled,
            last_connected: Some(17),
        })?;
        result.sort_linux();
        let values = result.finish(&receiver)?;
        assert_eq!(values[0].uuid, "uuid-second");
        let retained = original.used_bytes();
        assert!(retained > before);
        assert!(receiver.bytes() > 0);
        drop(values);
        assert_eq!(original.used_bytes(), retained);
        drop(receiver);
        assert_eq!(original.used_bytes(), before);
        Ok(())
    }

    #[test]
    fn saved_row_refusal_does_not_publish_or_lose_partial_receiving_credit() -> StdResult<()> {
        let original = ByteBudget::try_new(8192)?;
        let before = original.used_bytes();
        let pressure = original
            .reserve(original.limit() - before)
            .ok_or(StdErrorKind::OutOfMemory)?;
        let used = original.used_bytes();
        let mut values = SavedConnections::new(&original);
        assert!(values.reserve_row().is_err());
        assert!(values.text("unpublished").is_err());
        assert_eq!(original.used_bytes(), used);
        drop(values);
        drop(pressure);
        let mut values = SavedConnections::new(&original);
        values.reserve_row()?;
        assert_eq!(values.text("recovered")?, "recovered");
        drop(values);
        assert_eq!(original.used_bytes(), before);
        Ok(())
    }

    #[test]
    fn networkmanager_settings_keep_values() -> Result<(), Box<dyn StdError>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let before = original.used_bytes();
        let mut result = SavedConnections::new(&original);
        let bytes = Array::from(vec![0x61u8, 0xff, 0x62]);
        assert_eq!(
            result.native_ssid(&bytes)?,
            String::from_utf8_lossy(&[0x61, 0xff, 0x62])
        );
        let dns = Array::from(vec![0x01020304u32, 0x08080808]);
        assert_eq!(
            result.native_dns(&dns)?,
            vec![
                IpAddr::V4(Ipv4Addr::from(0x01020304u32)),
                IpAddr::V4(Ipv4Addr::from(0x08080808u32))
            ]
        );
        let domains = Array::from(vec!["corp.local", "office 字"]);
        assert_eq!(
            result.native_domains(&domains)?,
            vec!["corp.local", "office 字"]
        );
        drop(result);
        assert_eq!(original.used_bytes(), before);
        Ok(())
    }

    #[test]
    fn mac_static_without_address_and_disabled_keep_original_default_fields(
    ) -> Result<(), Box<dyn StdError>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let mut result = SavedConnections::new(&original);
        let mut value = Ipv4Config {
            addresses: Vec::new(),
            gateway: None,
            dns: vec!["192.0.2.53".parse()?],
            search_domains: vec!["corp.local".into()],
            method: IpMethod::Static,
        };
        assert!(matches!(
            result.ipv4(&value)?,
            IpConfig::Dhcp {
                dns: None,
                search_domains: None
            }
        ));
        value.method = IpMethod::Disabled;
        assert!(matches!(result.ipv4(&value)?, IpConfig::Disabled));
        value.method = IpMethod::Static;
        value.addresses.push(Ipv4AddressInfo {
            address: "192.0.2.17".parse()?,
            prefix_length: 24,
        });
        let config = result.ipv4(&value)?;
        assert!(
            matches!(config, IpConfig::Static { config } if config.dns.as_ref().is_some_and(|dns| dns.len() == 1) && config.search_domains.as_ref().is_some_and(|domains| domains == &["corp.local"]))
        );
        Ok(())
    }

    #[test]
    fn foreign_receiver_refuses_buffer_transfer_without_losing_original_credit() -> StdResult<()> {
        let original = ByteBudget::try_new(4096)?;
        let foreign = ByteBudget::try_new(4096)?;
        let before = original.used_bytes();
        let receiving = DataLease::from(ByteLease::new(foreign.clone()));
        let buffer = Buffer::try_new(&original, 4, |index| index as u64)?;
        assert!(buffer
            .transfer(&receiving)
            .is_err_and(|error| error.kind() == StdErrorKind::InvalidInput));
        assert_eq!(original.used_bytes(), before);
        assert_eq!(receiving.bytes(), 0);
        Ok(())
    }
}
