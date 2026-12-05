//! Caller-buffer Darwin interface snapshots, admitted before native data can be copied.
//!
//! ABI: the installed Apple `net/if.h`, `net/if_dl.h`, and `net/route.h`.
//! Routing sockaddrs use Apple's four-byte `NEXT_SA` alignment, not `sizeof(long)`.

use libc::{if_msghdr, ifa_msghdr, sockaddr_dl, sockaddr_in, sockaddr_in6};
use ng_gateway_runtime::{admission::ByteBudget, allocation::Buffer};
use nix::libc;
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    mem::{offset_of, size_of},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    ptr, str,
};

#[cfg(test)]
#[path = "../../../../../tests/unit/network/platform/macos/snapshot.rs"]
mod tests;

/// Native snapshot backing keeps its original admission until every borrowed record retires.
pub(super) struct InterfaceSnapshot {
    /// Initialized caller bytes and the exact original-domain reservation.
    bytes: Buffer<u8>,
    /// Native bytes returned by the fill; unused admitted capacity stays retained.
    used: usize,
}

/// Borrowed interface identity and a copied fixed-width MAC from one native link record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Interface<'a> {
    /// Native interface index used by the following address records.
    pub(super) index: u16,
    /// Borrowed native BSD name, validated without a String allocation.
    pub(super) name: &'a str,
    /// A real six-octet link address; absent link addresses remain absent.
    pub(super) mac: Option<[u8; 6]>,
}

/// A fixed-width address record borrows no additional native allocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Address {
    /// Interface identity from the actual Darwin address header.
    pub(super) index: u16,
    /// Complete IPv4 or IPv6 address, in network byte order.
    pub(super) ip: IpAddr,
    /// A compressed native netmask, including a legitimate all-zero mask.
    pub(super) netmask: Option<IpAddr>,
}

/// Only the interface and unicast-address messages used by the existing DTO are projected.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Record<'a> {
    /// An interface link identity.
    Interface(Interface<'a>),
    /// An address belonging to a previously declared interface.
    Address(Address),
}

/// Checked cursor over actual native bytes; it allocates no per-message collection.
pub(super) struct Records<'a> {
    /// Borrow the admitted snapshot without copying any native message.
    bytes: &'a [u8],
    /// Next checked message boundary; failures exhaust the cursor.
    offset: usize,
}

impl InterfaceSnapshot {
    /// Size-query first, admit actual caller capacity, then fill without publishing partial data.
    pub(super) fn read(
        original: &ByteBudget,
        check: impl Fn() -> StdResult<()>,
    ) -> StdResult<Self> {
        Self::read_with(original, check, sysctl_interfaces)
    }

    /// One size-growth race may be retried only after its old caller buffer has retired.
    fn read_with(
        original: &ByteBudget,
        check: impl Fn() -> StdResult<()>,
        mut query: impl FnMut(Option<&mut [u8]>) -> StdResult<usize>,
    ) -> StdResult<Self> {
        for attempt in 0..2 {
            check()?;
            let required = query(None)?;
            check()?;
            let mut bytes = Buffer::try_new(original, required, |_| 0)?;
            if required == 0 {
                return Ok(Self { bytes, used: 0 });
            }
            check()?;
            match query(Some(&mut bytes)) {
                Ok(actual) if actual <= bytes.len() => {
                    check()?;
                    return Ok(Self {
                        bytes,
                        used: actual,
                    });
                }
                Ok(_) => return Err(StdErrorKind::InvalidData.into()),
                Err(error) if error.raw_os_error() == Some(libc::ENOMEM) && attempt == 0 => {
                    drop(bytes);
                }
                Err(error) => return Err(error),
            }
        }
        Err(StdErrorKind::WouldBlock.into())
    }

    /// Iterate while retaining the actual snapshot and its original byte reservation.
    pub(super) fn records(&self) -> Records<'_> {
        Records {
            bytes: &self.bytes[..self.used],
            offset: 0,
        }
    }
}

/// Invoke only the public read operation; no kernel setting or interface is changed.
fn sysctl_interfaces(output: Option<&mut [u8]>) -> StdResult<usize> {
    let mut mib = [
        libc::CTL_NET,
        libc::PF_ROUTE,
        0,
        libc::AF_UNSPEC,
        libc::NET_RT_IFLIST,
        0,
    ];
    let mut length = output.as_ref().map_or(0, |bytes| bytes.len());
    let destination = output.map_or(ptr::null_mut(), |bytes| bytes.as_mut_ptr().cast());
    // SAFETY: the six initialized MIB integers and writable length live through the call.
    // A non-null destination points to exactly `length` initialized, uniquely borrowed bytes.
    // Both new-value arguments are null/zero, so this operation cannot mutate system state.
    let result = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            6,
            destination,
            &mut length,
            ptr::null_mut(),
            0,
        )
    };
    if result == 0 {
        Ok(length)
    } else {
        Err(IoError::last_os_error())
    }
}

impl<'a> Iterator for Records<'a> {
    type Item = StdResult<Record<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        while self.offset < self.bytes.len() {
            let remaining = &self.bytes[self.offset..];
            let decoded = (|| {
                let length = usize::from(read_u16(remaining, 0)?);
                if length < 4 || remaining.get(2).copied() != Some(libc::RTM_VERSION as u8) {
                    return Err(StdErrorKind::InvalidData.into());
                }
                let packet = remaining.get(..length).ok_or(StdErrorKind::InvalidData)?;
                let record = match i32::from(packet[3]) {
                    libc::RTM_IFINFO => Some(interface(packet)?),
                    libc::RTM_NEWADDR => address(packet)?.map(Record::Address),
                    _ => None,
                };
                Ok((length, record))
            })();
            match decoded {
                Ok((length, record)) => {
                    self.offset += length;
                    if let Some(record) = record {
                        return Some(Ok(record));
                    }
                }
                Err(error) => {
                    self.offset = self.bytes.len();
                    return Some(Err(error));
                }
            }
        }
        None
    }
}

/// Copy one native integer only after the exact field range has been checked.
fn read_u16(bytes: &[u8], offset: usize) -> StdResult<u16> {
    let value = bytes
        .get(offset..offset + 2)
        .ok_or(StdErrorKind::InvalidData)?;
    Ok(u16::from_ne_bytes([value[0], value[1]]))
}

/// Native address masks are unsigned bitsets even though the C field is an int.
fn read_u32(bytes: &[u8], offset: usize) -> StdResult<u32> {
    let value = bytes
        .get(offset..offset + 4)
        .ok_or(StdErrorKind::InvalidData)?;
    Ok(u32::from_ne_bytes([value[0], value[1], value[2], value[3]]))
}

/// Walk only the eight installed RTAX slots using Darwin's uint32_t alignment.
fn sockaddrs(bytes: &[u8], header: usize, mask: u32) -> StdResult<[Option<&[u8]>; 8]> {
    if bytes.len() < header || mask & !0xff != 0 {
        return Err(StdErrorKind::InvalidData.into());
    }
    let mut fields = [None; 8];
    let mut offset = header;
    for (index, field) in fields.iter_mut().enumerate() {
        if mask & (1 << index) == 0 {
            continue;
        }
        let length = usize::from(*bytes.get(offset).ok_or(StdErrorKind::InvalidData)?);
        if length == 1 {
            return Err(StdErrorKind::InvalidData.into());
        }
        let stride = length
            .max(1)
            .checked_add(3)
            .ok_or(StdErrorKind::InvalidData)?
            & !3;
        let end = offset
            .checked_add(stride)
            .ok_or(StdErrorKind::InvalidData)?;
        if end > bytes.len() {
            return Err(StdErrorKind::InvalidData.into());
        }
        *field = Some(
            bytes
                .get(offset..offset + length)
                .ok_or(StdErrorKind::InvalidData)?,
        );
        offset = end;
    }
    Ok(fields)
}

/// Decode the installed link header without casting untrusted or unaligned bytes to a C object.
fn interface(bytes: &[u8]) -> StdResult<Record<'_>> {
    let index = read_u16(bytes, offset_of!(if_msghdr, ifm_index))?;
    let fields = sockaddrs(
        bytes,
        size_of::<if_msghdr>(),
        read_u32(bytes, offset_of!(if_msghdr, ifm_addrs))?,
    )?;
    // RTAX_IFP is slot4 in the installed Apple net/route.h ABI.
    let link = fields[4].ok_or(StdErrorKind::InvalidData)?;
    if link.get(1).copied() != Some(libc::AF_LINK as u8)
        || link.len() < offset_of!(sockaddr_dl, sdl_data)
    {
        return Err(StdErrorKind::InvalidData.into());
    }
    let name_length = usize::from(link[offset_of!(sockaddr_dl, sdl_nlen)]);
    let mac_length = usize::from(link[offset_of!(sockaddr_dl, sdl_alen)]);
    let name_start = offset_of!(sockaddr_dl, sdl_data);
    let name_end = name_start + name_length;
    let name = str::from_utf8(
        link.get(name_start..name_end)
            .ok_or(StdErrorKind::InvalidData)?,
    )
    .map_err(|_| StdErrorKind::InvalidData)?;
    let hardware = link
        .get(name_end..name_end + mac_length)
        .ok_or(StdErrorKind::InvalidData)?;
    let mac = if hardware.len() >= 6 {
        Some(
            hardware[..6]
                .try_into()
                .map_err(|_| StdErrorKind::InvalidData)?,
        )
    } else {
        None
    };
    Ok(Record::Interface(Interface { index, name, mac }))
}

/// Preserve both address families and Darwin's short, zero-padded netmask representation.
fn address(bytes: &[u8]) -> StdResult<Option<Address>> {
    let index = read_u16(bytes, offset_of!(ifa_msghdr, ifam_index))?;
    let fields = sockaddrs(
        bytes,
        size_of::<ifa_msghdr>(),
        read_u32(bytes, offset_of!(ifa_msghdr, ifam_addrs))?,
    )?;
    // RTAX_IFA and RTAX_NETMASK are slots5 and2 in the installed Apple ABI.
    let source = fields[5].ok_or(StdErrorKind::InvalidData)?;
    let family = i32::from(*source.get(1).ok_or(StdErrorKind::InvalidData)?);
    let (offset, width) = match family {
        libc::AF_INET => (offset_of!(sockaddr_in, sin_addr), 4),
        libc::AF_INET6 => (offset_of!(sockaddr_in6, sin6_addr), 16),
        _ => return Ok(None),
    };
    let ip = ip_bytes(
        source
            .get(offset..offset + width)
            .ok_or(StdErrorKind::InvalidData)?,
    )?;
    // Darwin's routing ABI embeds the link-local zone in octets2..4. The existing
    // getifaddrs consumer exposes the address without that zone, and the DTO is IpAddr.
    let ip = match ip {
        IpAddr::V6(value) if value.is_unicast_link_local() => {
            let mut octets = value.octets();
            octets[2..4].fill(0);
            IpAddr::V6(Ipv6Addr::from(octets))
        }
        value => value,
    };
    let netmask = fields[2]
        .map(|mask| {
            let mut value = [0; 16];
            if let Some(source) = mask.get(offset..) {
                let count = source.len().min(width);
                value[..count].copy_from_slice(&source[..count]);
            }
            ip_bytes(&value[..width])
        })
        .transpose()?;
    Ok(Some(Address { index, ip, netmask }))
}

/// Addresses are network-order octets; no host-endian integer cast is involved.
fn ip_bytes(bytes: &[u8]) -> StdResult<IpAddr> {
    match bytes.len() {
        4 => Ok(IpAddr::V4(Ipv4Addr::from(
            <[u8; 4]>::try_from(bytes).map_err(|_| StdErrorKind::InvalidData)?,
        ))),
        16 => Ok(IpAddr::V6(Ipv6Addr::from(
            <[u8; 16]>::try_from(bytes).map_err(|_| StdErrorKind::InvalidData)?,
        ))),
        _ => Err(StdErrorKind::InvalidData.into()),
    }
}
