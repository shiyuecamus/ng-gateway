//! Activate the confirmed ifindex directly, avoiding name-based `ip link` retargeting.

#[cfg(target_os = "linux")]
use super::child;
#[cfg(target_os = "linux")]
use ng_gateway_domain::error::network::{ProbeFault, ProbeReason};
#[cfg(target_os = "linux")]
use ng_gateway_runtime::admission::output::Output;
#[cfg(target_os = "linux")]
use nix::{
    libc,
    sys::socket::{self, AddressFamily, MsgFlags, NetlinkAddr, SockFlag, SockProtocol, SockType},
};
use std::{
    io::{Error as IoError, Result as StdResult},
    os::fd::OwnedFd,
};
#[cfg(target_os = "linux")]
use std::{os::fd::AsRawFd, time::Instant};
use tokio::io::unix::AsyncFd;
#[cfg(target_os = "linux")]
use tokio::io::Interest;

/// One private unicast socket carries exactly one index-addressed link request.
pub(super) struct Link {
    /// The original native callback owns registration and descriptor until the actual reply.
    socket: AsyncFd<OwnedFd>,
}

impl Link {
    /// Open before physical interface creation; no fresh runtime or detached task is created.
    #[cfg(target_os = "linux")]
    pub fn open() -> StdResult<Self> {
        let socket = socket::socket(
            AddressFamily::Netlink,
            SockType::Raw,
            SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
            SockProtocol::NetlinkRoute,
        )?;
        socket::bind(socket.as_raw_fd(), &NetlinkAddr::new(0, 0))?;
        Self::register(socket)
    }

    /// Own a nonblocking descriptor from reactor registration through deregistration and close.
    fn register(socket: OwnedFd) -> StdResult<Self> {
        // SAFETY: The exclusively owned descriptor moves into this private registration and
        // remains open and unchanged until AsyncFd deregisters it before dropping OwnedFd.
        // This adapter exposes no get_mut/into_inner/raw ownership; async_io closures only
        // borrow the same OwnedFd and never close, replace, duplicate, or forget it.
        let socket = unsafe { AsyncFd::register(socket) }.map_err(IoError::from)?;
        Ok(Self { socket })
    }

    /// Wait for the actual kernel ACK under the original business authority and deadline.
    #[cfg(target_os = "linux")]
    pub async fn up(
        &self,
        ifindex: u32,
        owner: &Output,
        deadline: Instant,
    ) -> Result<(), ProbeFault> {
        child::limited(Some(owner), deadline, async {
            let request = request(ifindex)?;
            let length = self
                .socket
                .async_io(Interest::WRITABLE, |socket| {
                    socket::sendto(
                        socket.as_raw_fd(),
                        &request,
                        &NetlinkAddr::new(0, 0),
                        MsgFlags::empty(),
                    )
                    .map_err(IoError::from)
                })
                .await
                .map_err(native)?;
            if length != request.len() {
                return Err(ProbeFault::new(ProbeReason::Native, None));
            }
            let mut reply = [0u8; 8192];
            let (length, sender) = self
                .socket
                .async_io(Interest::READABLE, |socket| {
                    socket::recvfrom::<NetlinkAddr>(socket.as_raw_fd(), &mut reply)
                        .map_err(IoError::from)
                })
                .await
                .map_err(native)?;
            if sender.is_none_or(|sender| sender.pid() != 0 || sender.groups() != 0) {
                return Err(ProbeFault::new(ProbeReason::Identity, None));
            }
            acknowledgement(&reply[..length])
        })
        .await
    }
}

/// Serialize the documented native-endian nlmsghdr + ifinfomsg without casts or unsafe code.
#[cfg(target_os = "linux")]
fn request(ifindex: u32) -> Result<[u8; 32], ProbeFault> {
    let index = i32::try_from(ifindex)
        .ok()
        .filter(|value| *value > 0)
        .ok_or_else(|| ProbeFault::new(ProbeReason::Identity, None))?;
    let mut bytes = [0u8; 32];
    bytes[..4].copy_from_slice(&32u32.to_ne_bytes());
    bytes[4..6].copy_from_slice(&(libc::RTM_NEWLINK).to_ne_bytes());
    bytes[6..8].copy_from_slice(&((libc::NLM_F_REQUEST | libc::NLM_F_ACK) as u16).to_ne_bytes());
    bytes[8..12].copy_from_slice(&1u32.to_ne_bytes());
    bytes[20..24].copy_from_slice(&index.to_ne_bytes());
    bytes[24..28].copy_from_slice(&(libc::IFF_UP as u32).to_ne_bytes());
    // Change only IFF_UP. No name, address, route, or unrelated interface flags are rewritten.
    bytes[28..32].copy_from_slice(&(libc::IFF_UP as u32).to_ne_bytes());
    Ok(bytes)
}

/// A fixed native failure keeps errno without constructing a post-cancellation diagnostic.
#[cfg(target_os = "linux")]
fn native(error: IoError) -> ProbeFault {
    ProbeFault::new(ProbeReason::Native, error.raw_os_error())
}

/// Require the complete matching ACK, including its echoed original request header.
#[cfg(target_os = "linux")]
fn acknowledgement(bytes: &[u8]) -> Result<(), ProbeFault> {
    let invalid = || ProbeFault::new(ProbeReason::Identity, None);
    if bytes.len() < 36 {
        return Err(invalid());
    }
    let word = |offset| {
        bytes
            .get(offset..offset + 4)
            .and_then(|value| value.try_into().ok())
            .map(u32::from_ne_bytes)
    };
    let short = |offset| {
        bytes
            .get(offset..offset + 2)
            .and_then(|value| value.try_into().ok())
            .map(u16::from_ne_bytes)
    };
    if word(0).is_none_or(|length| length < 36 || length as usize > bytes.len())
        || short(4) != Some(libc::NLMSG_ERROR as u16)
        || word(8) != Some(1)
        || short(24) != Some(libc::RTM_NEWLINK)
        || word(28) != Some(1)
    {
        return Err(invalid());
    }
    let error = word(16).ok_or_else(invalid)? as i32;
    if error == 0 {
        Ok(())
    } else if error < 0 {
        Err(ProbeFault::new(ProbeReason::Native, error.checked_neg()))
    } else {
        Err(invalid())
    }
}

#[cfg(test)]
#[path = "../../../../../tests/unit/network/capability/registration.rs"]
mod registration;

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{acknowledgement, request, Link};
    use crate::request_input_fixture;
    use ng_gateway_domain::error::network::{ProbeFault, ProbeReason};
    use ng_gateway_runtime::admission::ByteBudget;
    use nix::{libc, net::if_};
    use std::{
        env,
        error::Error,
        fs,
        num::NonZeroI32,
        time::{Duration, Instant},
    };

    /// The runner must create an isolated two-interface namespace; no user NIC is accepted.
    #[tokio::test]
    #[ignore = "requires the explicitly admitted UC20 private Linux dummy-interface namespace"]
    async fn actual_private_route_ack_activates_confirmed_dummy_index() -> Result<(), Box<dyn Error>>
    {
        assert_eq!(env::var("NG_UC20_PRIVATE_NETNS")?, "1");
        let devices = fs::read_to_string("/proc/net/dev")?;
        let names: Vec<_> = devices
            .lines()
            .filter_map(|line| line.split_once(':').map(|(name, _)| name.trim()))
            .collect();
        assert_eq!(
            names.len(),
            2,
            "only lo and the owned dummy interface may exist"
        );
        assert!(names.contains(&"lo") && names.contains(&"nguc20probe"));
        let ifindex = if_::if_nametoindex("nguc20probe")?;
        let original = ByteBudget::try_new(64 * 1024)?;
        let baseline = original.used_bytes();
        let stage = original.reserve(8192).ok_or("native ACK staging refused")?;
        let owner = request_input_fixture::output(&original)?;
        let link = Link::open()?;
        let result = link
            .up(ifindex, &owner, Instant::now() + Duration::from_secs(2))
            .await;
        assert_eq!(result, Ok(()), "actual private kernel route ACK");
        drop(link);
        drop(owner);
        drop(stage);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    /// Actual byte contracts reject another request, a short reply and positive native errors.
    #[test]
    fn index_request_and_matching_kernel_ack_are_complete() -> Result<(), ProbeFault> {
        let packet = request(41)?;
        assert_eq!(
            i32::from_ne_bytes(
                packet[20..24]
                    .try_into()
                    .map_err(|_| ProbeFault::new(ProbeReason::Identity, None))?
            ),
            41
        );
        let mut reply = [0u8; 52];
        reply[..4].copy_from_slice(&52u32.to_ne_bytes());
        reply[4..6].copy_from_slice(&(libc::NLMSG_ERROR as u16).to_ne_bytes());
        reply[8..12].copy_from_slice(&1u32.to_ne_bytes());
        reply[20..52].copy_from_slice(&packet);
        assert_eq!(acknowledgement(&reply), Ok(()));
        reply[16..20].copy_from_slice(&(-libc::EBUSY).to_ne_bytes());
        assert_eq!(
            acknowledgement(&reply).map_err(|value| value.code.map(NonZeroI32::get)),
            Err(Some(libc::EBUSY))
        );
        reply[28..32].copy_from_slice(&2u32.to_ne_bytes());
        assert_eq!(
            acknowledgement(&reply).map_err(|value| value.reason),
            Err(ProbeReason::Identity)
        );
        assert!(acknowledgement(&reply[..35]).is_err());
        assert!(request(0).is_err());
        Ok(())
    }
}
