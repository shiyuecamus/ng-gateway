//! Original networksetup/netsh argument sequences, admitted before any command runs.

use ng_gateway_models::{domain::network::IpConfig, web::input::RequestInput};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::Buffer,
};
use std::{fmt, io, net::Ipv4Addr};

/// One interface change owns all of its argument records and text before effects.
pub(super) struct InterfaceCommands {
    commands: Buffer<Arguments>,
    context: RequestInput<()>,
}

/// Argument text retires before its actual character-backing receipt.
struct Text {
    value: String,
    _credit: ByteLease,
}

pub(super) struct Arguments {
    values: Buffer<Text>,
}

impl Text {
    fn new(original: &ByteBudget, value: fmt::Arguments<'_>) -> io::Result<Self> {
        struct Count(usize);
        impl fmt::Write for Count {
            fn write_str(&mut self, value: &str) -> fmt::Result {
                self.0 = self.0.checked_add(value.len()).ok_or(fmt::Error)?;
                Ok(())
            }
        }
        let mut count = Count(0);
        fmt::write(&mut count, value).map_err(|_| io::ErrorKind::OutOfMemory)?;
        let credit = original
            .reserve(count.0)
            .ok_or(io::ErrorKind::OutOfMemory)?;
        let mut text = String::new();
        text.try_reserve_exact(count.0)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        if text.capacity() != count.0 {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        fmt::write(&mut text, value).map_err(|_| io::ErrorKind::InvalidData)?;
        Ok(Self {
            value: text,
            _credit: credit,
        })
    }
}

impl Arguments {
    fn new(original: &ByteBudget, count: usize) -> io::Result<Self> {
        Ok(Self {
            values: Buffer::try_with_capacity(original, count)?,
        })
    }

    fn text(&mut self, original: &ByteBudget, value: &str) -> io::Result<()> {
        self.formatted(original, format_args!("{value}"))
    }

    fn formatted(&mut self, original: &ByteBudget, value: fmt::Arguments<'_>) -> io::Result<()> {
        let text = Text::new(original, value)?;
        self.values.try_push_with(move || text)
    }

    pub(super) fn len(&self) -> usize {
        self.values.len()
    }

    pub(super) fn strings(&self) -> impl Iterator<Item = &str> {
        self.values.iter().map(|value| value.value.as_str())
    }
}

/// Match the existing release-profile IPv4 mask projection without allocating a String.
struct Netmask(u8);

impl fmt::Display for Netmask {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mask = if self.0 >= 32 {
            u32::MAX
        } else {
            u32::MAX.wrapping_shl(32 - u32::from(self.0))
        };
        fmt::Display::fmt(&Ipv4Addr::from(mask), output)
    }
}

impl InterfaceCommands {
    fn new(context: &RequestInput<()>, count: usize) -> io::Result<Self> {
        context.check()?;
        Ok(Self {
            commands: Buffer::try_with_capacity(context.origin().allocation_budget(), count)?,
            context: context.context(),
        })
    }

    fn push(&mut self, value: Arguments) -> io::Result<()> {
        self.commands.try_push_with(move || value)
    }

    /// Preserve networksetup's DHCP/static DNS and optional search-domain behavior.
    #[cfg(any(test, target_os = "macos"))]
    pub(super) fn macos(
        context: &RequestInput<()>,
        name: &str,
        config: &IpConfig,
    ) -> io::Result<Self> {
        let original = context.origin().allocation_budget();
        let (count, dns, domains) = match config {
            IpConfig::Dhcp {
                dns,
                search_domains,
            } => (
                2 + usize::from(search_domains.is_some()),
                Some(dns.as_deref().unwrap_or_default()),
                search_domains.as_deref(),
            ),
            IpConfig::Static { config } => (
                1 + usize::from(config.dns.is_some())
                    + usize::from(config.search_domains.is_some()),
                config.dns.as_deref(),
                config.search_domains.as_deref(),
            ),
            IpConfig::Disabled => (1, None, None),
        };
        let mut result = Self::new(context, count)?;
        match config {
            IpConfig::Dhcp { .. } => {
                let mut args = Arguments::new(original, 2)?;
                args.text(original, "-setdhcp")?;
                args.text(original, name)?;
                result.push(args)?;
            }
            IpConfig::Static { config } => {
                let mut args = Arguments::new(original, 5)?;
                args.text(original, "-setmanual")?;
                args.text(original, name)?;
                args.formatted(original, format_args!("{}", config.ip_address))?;
                args.formatted(original, format_args!("{}", Netmask(config.prefix_length)))?;
                if let Some(gateway) = config.gateway {
                    args.formatted(original, format_args!("{gateway}"))?;
                } else {
                    args.text(original, "0.0.0.0")?;
                }
                result.push(args)?;
            }
            IpConfig::Disabled => {
                let mut args = Arguments::new(original, 2)?;
                args.text(original, "-setv4off")?;
                args.text(original, name)?;
                result.push(args)?;
            }
        }
        if let Some(servers) = dns {
            let count = servers
                .len()
                .max(1)
                .checked_add(2)
                .ok_or(io::ErrorKind::OutOfMemory)?;
            let mut args = Arguments::new(original, count)?;
            args.text(original, "-setdnsservers")?;
            args.text(original, name)?;
            if servers.is_empty() {
                args.text(original, "Empty")?;
            }
            for address in servers {
                args.formatted(original, format_args!("{address}"))?;
            }
            result.push(args)?;
        }
        if let Some(domains) = domains {
            let count = domains
                .len()
                .max(1)
                .checked_add(2)
                .ok_or(io::ErrorKind::OutOfMemory)?;
            let mut args = Arguments::new(original, count)?;
            args.text(original, "-setsearchdomains")?;
            args.text(original, name)?;
            if domains.is_empty() {
                args.text(original, "Empty")?;
            }
            for domain in domains {
                args.text(original, domain)?;
            }
            result.push(args)?;
        }
        context.check()?;
        Ok(result)
    }

    /// Preserve netsh's native distinction between DHCP and static DNS omission.
    #[cfg(any(test, target_os = "windows"))]
    pub(super) fn windows(
        context: &RequestInput<()>,
        name: &str,
        config: &IpConfig,
    ) -> io::Result<Self> {
        let original = context.origin().allocation_budget();
        let dns = match config {
            IpConfig::Dhcp { dns, .. } => Some(dns.as_deref().unwrap_or_default()),
            IpConfig::Static { config } => {
                config.dns.as_deref().filter(|servers| !servers.is_empty())
            }
            IpConfig::Disabled => None,
        };
        let count = dns
            .map_or(0, |servers| servers.len().max(1))
            .checked_add(1)
            .ok_or(io::ErrorKind::OutOfMemory)?;
        let mut result = Self::new(context, count)?;
        let arg_count = match config {
            IpConfig::Dhcp { .. } => 6,
            IpConfig::Static { config } => 8 + usize::from(config.gateway.is_some()),
            IpConfig::Disabled => 5,
        };
        let mut args = Arguments::new(original, arg_count)?;
        args.text(original, "interface")?;
        if !matches!(config, IpConfig::Disabled) {
            args.text(original, "ipv4")?;
        }
        args.text(original, "set")?;
        args.text(
            original,
            if matches!(config, IpConfig::Disabled) {
                "interface"
            } else {
                "address"
            },
        )?;
        args.formatted(original, format_args!("name={name}"))?;
        match config {
            IpConfig::Dhcp { .. } => args.text(original, "source=dhcp")?,
            IpConfig::Static { config } => {
                args.text(original, "source=static")?;
                args.formatted(original, format_args!("address={}", config.ip_address))?;
                args.formatted(
                    original,
                    format_args!("mask={}", Netmask(config.prefix_length)),
                )?;
                if let Some(gateway) = config.gateway {
                    args.formatted(original, format_args!("gateway={gateway}"))?;
                }
            }
            IpConfig::Disabled => args.text(original, "admin=disabled")?,
        }
        result.push(args)?;
        if let Some(servers) = dns {
            let mut args = Arguments::new(original, if servers.is_empty() { 6 } else { 7 })?;
            for value in ["interface", "ipv4", "set", "dnsservers"] {
                args.text(original, value)?;
            }
            args.formatted(original, format_args!("name={name}"))?;
            if let Some(first) = servers.first() {
                args.formatted(original, format_args!("static={first}"))?;
                args.text(original, "primary")?;
            } else {
                args.text(original, "source=dhcp")?;
            }
            result.push(args)?;
            for address in servers.iter().skip(1) {
                let mut args = Arguments::new(original, 6)?;
                for value in ["interface", "ipv4", "add", "dnsservers"] {
                    args.text(original, value)?;
                }
                args.formatted(original, format_args!("name={name}"))?;
                args.formatted(original, format_args!("address={address}"))?;
                result.push(args)?;
            }
        }
        context.check()?;
        Ok(result)
    }

    /// Only actual macOS/Windows command batches need a copied original context.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    pub(super) fn context(&self) -> RequestInput<()> {
        self.context.context()
    }

    #[cfg(any(test, target_os = "macos"))]
    pub(super) fn forget(
        context: &RequestInput<()>,
        interface: &str,
        ssid: &str,
    ) -> io::Result<Self> {
        let original = context.origin().allocation_budget();
        let mut result = Self::new(context, 1)?;
        let mut args = Arguments::new(original, 3)?;
        args.text(original, "-removepreferredwirelessnetwork")?;
        args.text(original, interface)?;
        args.text(original, ssid)?;
        result.push(args)?;
        context.check()?;
        Ok(result)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &Arguments> {
        self.commands.iter()
    }

    /// One bounded reference array is admitted before the first command executes.
    pub(super) fn views(&self) -> io::Result<Buffer<&str>> {
        let count = self.commands.iter().map(Arguments::len).max().unwrap_or(0);
        Buffer::try_new(self.context.origin().allocation_budget(), count, |_| "")
    }
}

#[cfg(test)]
mod native_input_tests {
    use super::*;
    use ng_gateway_models::domain::network::StaticIpConfig;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn context(original: &ByteBudget) -> io::Result<RequestInput<()>> {
        crate::request_input_fixture::input(original, || ())
    }

    #[test]
    fn exact_saved_profile_helper_caller_keeps_original_argument_bytes() -> TestResult {
        let original = ByteBudget::try_new(64 * 1024)?;
        let root = original.used_bytes();
        let context = context(&original)?;
        let commands = InterfaceCommands::forget(&context, "en0", "office 文字")?;
        assert_eq!(
            rows(&commands),
            expected(&[&["-removepreferredwirelessnetwork", "en0", "office 文字"],])
        );
        drop(commands);
        drop(context);
        assert_eq!(original.used_bytes(), root);
        Ok(())
    }

    fn rows(value: &InterfaceCommands) -> Vec<Vec<String>> {
        value
            .iter()
            .map(|args| args.strings().map(str::to_owned).collect())
            .collect()
    }

    fn expected(rows: &[&[&str]]) -> Vec<Vec<String>> {
        rows.iter()
            .map(|row| row.iter().map(|word| (*word).to_owned()).collect())
            .collect()
    }

    fn static_config() -> Result<StaticIpConfig, Box<dyn std::error::Error>> {
        Ok(StaticIpConfig {
            ip_address: "192.0.2.8".parse()?,
            prefix_length: 24,
            gateway: None,
            dns: None,
            search_domains: None,
        })
    }

    #[test]
    fn macos_original_dhcp_default_and_ordered_dns_search_arguments() -> TestResult {
        let original = ByteBudget::try_new(64 * 1024)?;
        let context = context(&original)?;
        let default = IpConfig::Dhcp {
            dns: None,
            search_domains: None,
        };
        assert_eq!(
            rows(&InterfaceCommands::macos(&context, "Wi-Fi", &default)?),
            expected(&[
                &["-setdhcp", "Wi-Fi"],
                &["-setdnsservers", "Wi-Fi", "Empty"],
            ])
        );
        let full = IpConfig::Dhcp {
            dns: Some(vec!["8.8.8.8".parse()?, "2001:db8::1".parse()?]),
            search_domains: Some(vec!["corp.local".into(), "办公室".into()]),
        };
        assert_eq!(
            rows(&InterfaceCommands::macos(&context, "Wi-Fi", &full)?),
            expected(&[
                &["-setdhcp", "Wi-Fi"],
                &["-setdnsservers", "Wi-Fi", "8.8.8.8", "2001:db8::1"],
                &["-setsearchdomains", "Wi-Fi", "corp.local", "办公室"],
            ])
        );
        Ok(())
    }

    #[test]
    fn macos_original_static_omission_empty_gateway_and_disabled_arguments() -> TestResult {
        let original = ByteBudget::try_new(64 * 1024)?;
        let context = context(&original)?;
        let mut config = static_config()?;
        assert_eq!(
            rows(&InterfaceCommands::macos(
                &context,
                "svc",
                &IpConfig::Static {
                    config: config.clone()
                }
            )?),
            expected(&[&["-setmanual", "svc", "192.0.2.8", "255.255.255.0", "0.0.0.0"],])
        );
        config.gateway = Some("192.0.2.1".parse()?);
        config.dns = Some(Vec::new());
        config.search_domains = Some(Vec::new());
        assert_eq!(
            rows(&InterfaceCommands::macos(
                &context,
                "svc",
                &IpConfig::Static { config }
            )?),
            expected(&[
                &[
                    "-setmanual",
                    "svc",
                    "192.0.2.8",
                    "255.255.255.0",
                    "192.0.2.1"
                ],
                &["-setdnsservers", "svc", "Empty"],
                &["-setsearchdomains", "svc", "Empty"],
            ])
        );
        assert_eq!(
            rows(&InterfaceCommands::macos(
                &context,
                "svc",
                &IpConfig::Disabled
            )?),
            expected(&[&["-setv4off", "svc"],])
        );
        Ok(())
    }

    #[test]
    fn windows_original_dhcp_dns_order_ignores_search_domains() -> TestResult {
        let original = ByteBudget::try_new(64 * 1024)?;
        let context = context(&original)?;
        for dns in [None, Some(Vec::new())] {
            let config = IpConfig::Dhcp {
                dns,
                search_domains: Some(vec!["ignored".into()]),
            };
            assert_eq!(
                rows(&InterfaceCommands::windows(
                    &context,
                    "Ethernet 2",
                    &config
                )?),
                expected(&[
                    &[
                        "interface",
                        "ipv4",
                        "set",
                        "address",
                        "name=Ethernet 2",
                        "source=dhcp"
                    ],
                    &[
                        "interface",
                        "ipv4",
                        "set",
                        "dnsservers",
                        "name=Ethernet 2",
                        "source=dhcp"
                    ],
                ])
            );
        }
        let config = IpConfig::Dhcp {
            dns: Some(vec!["8.8.8.8".parse()?, "1.1.1.1".parse()?]),
            search_domains: None,
        };
        assert_eq!(
            rows(&InterfaceCommands::windows(&context, "eth", &config)?),
            expected(&[
                &[
                    "interface",
                    "ipv4",
                    "set",
                    "address",
                    "name=eth",
                    "source=dhcp"
                ],
                &[
                    "interface",
                    "ipv4",
                    "set",
                    "dnsservers",
                    "name=eth",
                    "static=8.8.8.8",
                    "primary"
                ],
                &[
                    "interface",
                    "ipv4",
                    "add",
                    "dnsservers",
                    "name=eth",
                    "address=1.1.1.1"
                ],
            ])
        );
        Ok(())
    }

    #[test]
    fn windows_original_static_dns_absence_and_disabled_adapter_semantics() -> TestResult {
        let original = ByteBudget::try_new(64 * 1024)?;
        let context = context(&original)?;
        for dns in [None, Some(Vec::new())] {
            let mut config = static_config()?;
            config.dns = dns;
            assert_eq!(
                rows(&InterfaceCommands::windows(
                    &context,
                    "eth",
                    &IpConfig::Static { config }
                )?),
                expected(&[&[
                    "interface",
                    "ipv4",
                    "set",
                    "address",
                    "name=eth",
                    "source=static",
                    "address=192.0.2.8",
                    "mask=255.255.255.0"
                ],])
            );
        }
        let mut config = static_config()?;
        config.gateway = Some("192.0.2.1".parse()?);
        config.dns = Some(vec!["8.8.8.8".parse()?]);
        assert_eq!(
            rows(&InterfaceCommands::windows(
                &context,
                "eth",
                &IpConfig::Static { config }
            )?),
            expected(&[
                &[
                    "interface",
                    "ipv4",
                    "set",
                    "address",
                    "name=eth",
                    "source=static",
                    "address=192.0.2.8",
                    "mask=255.255.255.0",
                    "gateway=192.0.2.1"
                ],
                &[
                    "interface",
                    "ipv4",
                    "set",
                    "dnsservers",
                    "name=eth",
                    "static=8.8.8.8",
                    "primary"
                ],
            ])
        );
        assert_eq!(
            rows(&InterfaceCommands::windows(
                &context,
                "eth",
                &IpConfig::Disabled
            )?),
            expected(&[&[
                "interface",
                "set",
                "interface",
                "name=eth",
                "admin=disabled"
            ],])
        );
        Ok(())
    }

    #[test]
    fn command_arguments_refuse_zero_and_partial_quota_without_unpublished_leaks() -> TestResult {
        let original = ByteBudget::try_new(64 * 1024)?;
        let root = original.used_bytes();
        let context = context(&original)?;
        let before = original.used_bytes();
        let config = IpConfig::Dhcp {
            dns: None,
            search_domains: None,
        };
        for make in [InterfaceCommands::macos, InterfaceCommands::windows] {
            let complete = make(&context, "name", &config)?;
            let cost = original.used_bytes() - before;
            assert!(cost > 1);
            drop(complete);
            assert_eq!(original.used_bytes(), before);
            for spare in [0, cost - 1] {
                let pressure = original
                    .reserve(original.limit() - before - spare)
                    .ok_or("quota fixture")?;
                let pressured = original.used_bytes();
                let error = make(&context, "name", &config)
                    .err()
                    .ok_or("unfunded command data was published")?;
                assert_eq!(error.kind(), io::ErrorKind::OutOfMemory);
                assert_eq!(original.used_bytes(), pressured);
                drop(pressure);
            }
            let recovered = make(&context, "name", &config)?;
            drop(recovered);
            assert_eq!(original.used_bytes(), before);
        }
        drop(context);
        assert_eq!(original.used_bytes(), root);
        Ok(())
    }

    #[test]
    fn command_data_and_reusable_views_keep_the_original_receipt_until_retirement() -> TestResult {
        let original = ByteBudget::try_new(64 * 1024)?;
        let root = original.used_bytes();
        let context = context(&original)?;
        let commands = InterfaceCommands::macos(
            &context,
            "svc",
            &IpConfig::Dhcp {
                dns: None,
                search_domains: None,
            },
        )?;
        let mut views = commands.views()?;
        for command in commands.iter() {
            for (slot, value) in views.iter_mut().zip(command.strings()) {
                *slot = value;
            }
            assert_eq!(
                &views[..command.len()],
                command.strings().collect::<Vec<_>>()
            );
        }
        drop(context);
        assert!(original.used_bytes() > root);
        drop(views);
        drop(commands);
        assert_eq!(original.used_bytes(), root);
        Ok(())
    }
}
