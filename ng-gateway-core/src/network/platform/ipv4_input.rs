//! Actual NetworkManager IPv4 argument backing in the original request domain.

use ng_gateway_domain::{domain::network::IpConfig, web::input::RequestInput};
use ng_gateway_runtime::admission::ByteLease;
use std::{
    alloc::Layout,
    fmt::{self, Arguments, Result as FmtResult, Write},
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    net::IpAddr,
};

/// Strings outlive native borrowed values; the same original receipt follows moved arrays.
pub(super) struct Ipv4Input {
    pub(super) addr_str: Option<String>,
    pub(super) gw_str: Option<String>,
    pub(super) context: RequestInput<()>,
}

impl Ipv4Input {
    pub(super) fn receive(context: &RequestInput<()>, config: &IpConfig) -> StdResult<Self> {
        context
            .derive(|| {
                let mut credit = ByteLease::new(context.origin().allocation_budget().clone());
                let (addr_str, gw_str) = match config {
                    IpConfig::Static { config } => (
                        Some(Self::formatted(
                            &mut credit,
                            format_args!("{}", config.ip_address),
                        )?),
                        config
                            .gateway
                            .map(|value| Self::formatted(&mut credit, format_args!("{value}")))
                            .transpose()?,
                    ),
                    _ => (None, None),
                };
                Ok((
                    Self {
                        addr_str,
                        gw_str,
                        context: context.context(),
                    },
                    credit,
                ))
            })
            .map(|value| value.into_parts().value)
    }

    fn formatted(credit: &mut ByteLease, value: Arguments<'_>) -> StdResult<String> {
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
        let mut text = String::new();
        text.try_reserve_exact(count.0)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if text.capacity() != count.0 {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        fmt::write(&mut text, value).map_err(|_| StdErrorKind::InvalidData)?;
        Ok(text)
    }

    /// Preserve native address/key formatting without an unadmitted intermediate String.
    pub(super) fn text(context: &RequestInput<()>, value: Arguments<'_>) -> StdResult<String> {
        context
            .derive(|| {
                let mut credit = ByteLease::new(context.origin().allocation_budget().clone());
                let text = Self::formatted(&mut credit, value)?;
                Ok((text, credit))
            })
            .map(|value| value.into_parts().value)
    }

    /// NetworkManager ipv4.dns keeps native-endian u32 records and skips IPv6 entries.
    pub(super) fn dns(&self, addresses: &[IpAddr]) -> StdResult<Vec<u32>> {
        self.context
            .derive(|| {
                let count = addresses.iter().filter(|value| value.is_ipv4()).count();
                let bytes = Layout::array::<u32>(count)
                    .map_err(|_| StdErrorKind::OutOfMemory)?
                    .size();
                let credit = self
                    .context
                    .origin()
                    .allocation_budget()
                    .reserve(bytes)
                    .ok_or(StdErrorKind::OutOfMemory)?;
                let mut values = Vec::new();
                values
                    .try_reserve_exact(count)
                    .map_err(|_| StdErrorKind::OutOfMemory)?;
                if values.capacity() != count {
                    return Err(StdErrorKind::OutOfMemory.into());
                }
                for address in addresses {
                    if let IpAddr::V4(address) = address {
                        values.push(u32::from_ne_bytes(address.octets()));
                    }
                }
                Ok((values, credit))
            })
            .map(|value| value.into_parts().value)
    }

    /// Admit actual borrowed domain records before the native value takes their array.
    pub(super) fn domains<'a>(&self, domains: &'a [String]) -> StdResult<Vec<&'a str>> {
        self.context
            .derive(|| {
                let bytes = Layout::array::<&str>(domains.len())
                    .map_err(|_| StdErrorKind::OutOfMemory)?
                    .size();
                let credit: ByteLease = self
                    .context
                    .origin()
                    .allocation_budget()
                    .reserve(bytes)
                    .ok_or(StdErrorKind::OutOfMemory)?;
                let mut values = Vec::new();
                values
                    .try_reserve_exact(domains.len())
                    .map_err(|_| StdErrorKind::OutOfMemory)?;
                if values.capacity() != domains.len() {
                    return Err(StdErrorKind::OutOfMemory.into());
                }
                values.extend(domains.iter().map(String::as_str));
                Ok((values, credit))
            })
            .map(|value| value.into_parts().value)
    }
}

#[cfg(test)]
mod native_input_tests {
    use super::*;
    use crate::request_input_fixture;
    use ng_gateway_domain::domain::network::StaticIpConfig;
    use ng_gateway_runtime::admission::ByteBudget;
    use std::{
        error::Error as StdError,
        io::{ErrorKind as StdErrorKind, Result as StdResult},
    };

    fn context(original: &ByteBudget) -> StdResult<RequestInput<()>> {
        request_input_fixture::input(original, || ())
    }

    #[test]
    fn address_gateway_partial_refusal_returns_unpublished_credit() -> Result<(), Box<dyn StdError>>
    {
        let original = ByteBudget::try_new(64 * 1024)?;
        let root = original.used_bytes();
        let context = context(&original)?;
        let before = original.used_bytes();
        let config = IpConfig::Static {
            config: StaticIpConfig {
                ip_address: "192.0.2.8".parse()?,
                prefix_length: 24,
                gateway: Some("192.0.2.1".parse()?),
                dns: None,
                search_domains: None,
            },
        };
        let pressure = original
            .reserve(original.limit() - before - "192.0.2.8".len())
            .ok_or("partial quota fixture")?;
        let pressured = original.used_bytes();
        let error = Ipv4Input::receive(&context, &config)
            .err()
            .ok_or("gateway copy bypassed remaining quota")?;
        assert_eq!(error.kind(), StdErrorKind::OutOfMemory);
        assert_eq!(original.used_bytes(), pressured);
        drop(pressure);
        let input = Ipv4Input::receive(&context, &config)?;
        drop(context);
        assert!(original.used_bytes() > root);
        drop(input);
        assert_eq!(original.used_bytes(), root);
        Ok(())
    }

    #[test]
    fn native_ip_strings_and_dns_endianness_filtering_and_order_are_preserved(
    ) -> Result<(), Box<dyn StdError>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let context = context(&original)?;
        let config = IpConfig::Static {
            config: StaticIpConfig {
                ip_address: "2001:db8::8".parse()?,
                prefix_length: 24,
                gateway: Some("192.0.2.1".parse()?),
                dns: None,
                search_domains: None,
            },
        };
        let input = Ipv4Input::receive(&context, &config)?;
        assert_eq!(input.addr_str.as_deref(), Some("2001:db8::8"));
        assert_eq!(input.gw_str.as_deref(), Some("192.0.2.1"));
        let values = input.dns(&["8.8.8.8".parse()?, "::1".parse()?, "192.0.2.9".parse()?])?;
        assert_eq!(
            values,
            [
                u32::from_ne_bytes([8, 8, 8, 8]),
                u32::from_ne_bytes([192, 0, 2, 9])
            ]
        );
        let domains = vec!["first.local".into(), "办公室".into()];
        assert_eq!(input.domains(&domains)?, ["first.local", "办公室"]);
        Ok(())
    }

    #[test]
    fn derived_dns_and_domain_backing_refuse_before_copy_and_recover_same_domain(
    ) -> Result<(), Box<dyn StdError>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let root = original.used_bytes();
        let context = context(&original)?;
        let input = Ipv4Input::receive(&context, &IpConfig::Disabled)?;
        let before = original.used_bytes();
        let pressure = original
            .reserve(original.limit() - before)
            .ok_or("quota fixture")?;
        assert_eq!(
            input
                .dns(&["8.8.8.8".parse()?])
                .err()
                .ok_or("DNS quota bypass")?
                .kind(),
            StdErrorKind::OutOfMemory
        );
        assert_eq!(
            input
                .domains(&["domain".into()])
                .err()
                .ok_or("domain quota bypass")?
                .kind(),
            StdErrorKind::OutOfMemory
        );
        assert_eq!(original.used_bytes(), original.limit());
        drop(pressure);
        let values = input.dns(&["1.1.1.1".parse()?])?;
        assert_eq!(values, [u32::from_ne_bytes([1, 1, 1, 1])]);
        drop(values);
        drop(context);
        assert!(original.used_bytes() > root);
        drop(input);
        assert_eq!(original.used_bytes(), root);
        Ok(())
    }

    #[test]
    fn native_address_projection_refuses_zero_quota_without_entering_format_allocation(
    ) -> Result<(), Box<dyn StdError>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let context = context(&original)?;
        let before = original.used_bytes();
        let pressure = original
            .reserve(original.limit() - before)
            .ok_or("quota fixture")?;
        let error = Ipv4Input::text(&context, format_args!("{}", "192.0.2.8"))
            .err()
            .ok_or("address copied without credit")?;
        assert_eq!(error.kind(), StdErrorKind::OutOfMemory);
        assert_eq!(original.used_bytes(), original.limit());
        drop(pressure);
        assert_eq!(
            Ipv4Input::text(&context, format_args!("{}", "192.0.2.8"))?,
            "192.0.2.8"
        );
        Ok(())
    }
}
