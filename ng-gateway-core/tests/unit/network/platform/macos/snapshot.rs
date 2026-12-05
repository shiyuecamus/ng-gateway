//! Native field equivalence and refusal at the actual caller-buffer boundary.

use super::*;
use network_interface::{Addr, NetworkInterface, NetworkInterfaceConfig};
use nix::libc::{ifa_msghdr, sockaddr_in, sockaddr_in6};
use std::{
    cell::Cell,
    collections::BTreeMap,
    error::Error as StdError,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
};

/// Quota refusal must precede native fill, and releasing pressure restores the same domain.
#[test]
fn snapshot_refuses_before_fill_and_recovers_without_a_fresh_budget() -> StdResult<()> {
    let original = ByteBudget::try_new(8192)?;
    let baseline = original.used_bytes();
    let pressure = original
        .reserve(8192 - baseline)
        .ok_or(StdErrorKind::OutOfMemory)?;
    let fills = Cell::new(0);
    let query = |output: Option<&mut [u8]>| {
        if let Some(output) = output {
            fills.set(fills.get() + 1);
            output.fill(0);
        }
        Ok(1024)
    };
    let error = InterfaceSnapshot::read_with(&original, || Ok(()), query)
        .err()
        .ok_or(StdErrorKind::Other)?;
    assert_eq!(error.kind(), StdErrorKind::OutOfMemory);
    assert_eq!(fills.get(), 0);
    drop(pressure);
    let value = InterfaceSnapshot::read_with(&original, || Ok(()), query)?;
    assert_eq!(fills.get(), 1);
    assert_eq!(original.used_bytes(), baseline + 1024);
    drop(value);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

/// A single native size race retires the first array before its replacement is admitted.
#[test]
fn native_size_race_releases_old_storage_and_never_retries_other_errors() -> StdResult<()> {
    let original = ByteBudget::try_new(4096)?;
    let baseline = original.used_bytes();
    let mut sizes = 0;
    let mut fills = 0;
    let value = InterfaceSnapshot::read_with(
        &original,
        || Ok(()),
        |output| {
            if let Some(output) = output {
                fills += 1;
                assert_eq!(original.used_bytes(), baseline + output.len());
                if fills == 1 {
                    return Err(IoError::from_raw_os_error(libc::ENOMEM));
                }
                return Ok(output.len() - 1);
            }
            assert_eq!(original.used_bytes(), baseline);
            sizes += 1;
            Ok(sizes * 32)
        },
    )?;
    assert_eq!((sizes, fills, value.used), (2, 2, 63));
    assert_eq!(original.used_bytes(), baseline + 64);
    drop(value);
    let mut calls = 0;
    let error = InterfaceSnapshot::read_with(
        &original,
        || Ok(()),
        |_| {
            calls += 1;
            if calls == 1 {
                Ok(32)
            } else {
                Err(StdErrorKind::PermissionDenied.into())
            }
        },
    )
    .err()
    .ok_or(StdErrorKind::Other)?;
    assert_eq!(error.kind(), StdErrorKind::PermissionDenied);
    assert_eq!(calls, 2);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

/// Cancellation after fill and an invalid returned length publish no partial snapshot.
#[test]
fn cancelled_or_oversized_fill_returns_all_snapshot_credit() -> StdResult<()> {
    let original = ByteBudget::try_new(4096)?;
    let baseline = original.used_bytes();
    let checks = Cell::new(0);
    let error = InterfaceSnapshot::read_with(
        &original,
        || {
            checks.set(checks.get() + 1);
            if checks.get() == 4 {
                Err(StdErrorKind::Interrupted.into())
            } else {
                Ok(())
            }
        },
        |_| Ok(32),
    )
    .err()
    .ok_or(StdErrorKind::Other)?;
    assert_eq!(error.kind(), StdErrorKind::Interrupted);
    assert_eq!(original.used_bytes(), baseline);
    let error = InterfaceSnapshot::read_with(
        &original,
        || Ok(()),
        |output| Ok(if output.is_some() { 33 } else { 32 }),
    )
    .err()
    .ok_or(StdErrorKind::Other)?;
    assert_eq!(error.kind(), StdErrorKind::InvalidData);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

/// The independent existing getifaddrs provider checks real names, indices, addresses and masks.
#[test]
fn real_darwin_snapshot_matches_original_system_provider() -> Result<(), Box<dyn StdError>> {
    let original = ByteBudget::try_new(1024 * 1024)?;
    let snapshot = InterfaceSnapshot::read(&original, || Ok(()))?;
    let mut actual = BTreeMap::new();
    for record in snapshot.records() {
        match record? {
            Record::Interface(value) => {
                actual.insert(
                    u32::from(value.index),
                    (value.name.to_owned(), value.mac, Vec::new()),
                );
            }
            Record::Address(value) => actual
                .get_mut(&u32::from(value.index))
                .ok_or("address before its interface")?
                .2
                .push((value.ip, value.netmask)),
        }
    }
    let expected = NetworkInterface::show()?;
    assert!(!expected.is_empty());
    assert_eq!(actual.len(), expected.len());
    for row in expected {
        let (name, mac, mut addresses) =
            actual.remove(&row.index).ok_or("missing interface index")?;
        assert_eq!(name, row.name);
        let mut expected: Vec<_> = row
            .addr
            .into_iter()
            .map(|value| match value {
                Addr::V4(value) => (IpAddr::V4(value.ip), value.netmask.map(IpAddr::V4)),
                Addr::V6(value) => (IpAddr::V6(value.ip), value.netmask.map(IpAddr::V6)),
            })
            .collect();
        addresses.sort_unstable();
        expected.sort_unstable();
        assert_eq!(addresses, expected, "address/mask on {name}");
        if let Some(mac) = mac {
            let mac = format!(
                "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
            );
            assert_eq!(
                Some(mac),
                row.mac_addr,
                "actual six-byte link address on {name}"
            );
        }
    }
    Ok(())
}

/// Every truncated native message and unsupported header is rejected with a fused cursor.
#[test]
fn native_message_boundaries_are_checked_before_field_projection() -> StdResult<()> {
    let original = ByteBudget::try_new(1024 * 1024)?;
    let snapshot = InterfaceSnapshot::read(&original, || Ok(()))?;
    let first = usize::from(read_u16(&snapshot.bytes, 0)?);
    for length in 1..first {
        let mut records = Records {
            bytes: &snapshot.bytes[..length],
            offset: 0,
        };
        assert_eq!(
            records
                .next()
                .ok_or(StdErrorKind::Other)?
                .err()
                .ok_or(StdErrorKind::Other)?
                .kind(),
            StdErrorKind::InvalidData
        );
        assert!(records.next().is_none());
    }
    for (offset, value) in [(0, 0), (1, 0xff), (2, 0xff)] {
        let mut bytes = snapshot.bytes[..first].to_vec();
        bytes[offset] = value;
        let mut records = Records {
            bytes: &bytes,
            offset: 0,
        };
        assert!(records.next().ok_or(StdErrorKind::Other)?.is_err());
        assert!(records.next().is_none());
    }
    Ok(())
}

/// Zero/short masks are legal, while truncated, unknown-slot and one-byte sockaddrs are not.
#[test]
fn darwin_sockaddr_alignment_and_short_masks_are_preserved() -> StdResult<()> {
    let header = size_of::<ifa_msghdr>();
    for (mask_length, prefix) in [(0usize, 0u32), (5, 8), (7, 24), (8, 32)] {
        let stride = (mask_length.max(1) + 3) & !3;
        let mut bytes = vec![0; header + stride + size_of::<sockaddr_in>()];
        bytes[offset_of!(ifa_msghdr, ifam_addrs)..offset_of!(ifa_msghdr, ifam_addrs) + 4]
            .copy_from_slice(&((1u32 << 2) | (1 << 5)).to_ne_bytes());
        bytes[header] = u8::try_from(mask_length).map_err(IoError::other)?;
        if mask_length > 4 {
            bytes[header + 4..header + mask_length].fill(255);
        }
        let source = header + stride;
        bytes[source] = u8::try_from(size_of::<sockaddr_in>()).map_err(IoError::other)?;
        bytes[source + 1] = libc::AF_INET as u8;
        bytes[source + 4..source + 8].copy_from_slice(&[192, 0, 2, 20]);
        let value = address(&bytes)?.ok_or(StdErrorKind::Other)?;
        assert_eq!(value.ip, IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20)));
        assert_eq!(
            value.netmask,
            Some(IpAddr::V4(Ipv4Addr::from(if prefix == 0 {
                0
            } else {
                u32::MAX << (32 - prefix)
            })))
        );
    }
    assert!(sockaddrs(&[1, 0, 0, 0], 0, 1).is_err());
    assert!(sockaddrs(&[8, 0, 0, 0], 0, 1).is_err());
    assert!(sockaddrs(&[], 0, 1 << 8).is_err());
    Ok(())
}

/// Only link-local address zones are removed; global/site-local addresses and masks stay intact.
#[test]
fn routing_link_local_zone_does_not_become_part_of_the_ipv6_address(
) -> Result<(), Box<dyn StdError>> {
    let header = size_of::<ifa_msghdr>();
    let address_offset = offset_of!(sockaddr_in6, sin6_addr);
    for (raw, expected) in [
        ("fe80:1234::20", "fe80::20"),
        ("febf:4321::20", "febf::20"),
        ("fec0:1234::20", "fec0:1234::20"),
        ("2001:db8:1234::20", "2001:db8:1234::20"),
    ] {
        let mut bytes = vec![0; header + size_of::<sockaddr_in6>()];
        let mask = offset_of!(ifa_msghdr, ifam_addrs);
        bytes[mask..mask + 4].copy_from_slice(&(1u32 << 5).to_ne_bytes());
        bytes[header] = u8::try_from(size_of::<sockaddr_in6>())?;
        bytes[header + 1] = libc::AF_INET6 as u8;
        bytes[header + address_offset..header + address_offset + 16]
            .copy_from_slice(&raw.parse::<Ipv6Addr>()?.octets());
        let value = address(&bytes)?.ok_or("missing IPv6 row")?;
        assert_eq!(value.ip, expected.parse::<IpAddr>()?);
        assert!(value.netmask.is_none());
    }
    Ok(())
}
