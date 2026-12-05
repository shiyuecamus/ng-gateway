//! One read-only hostapd enumeration owns its original deadline, complete reply and socket.

use super::settings_data;
use ng_gateway_domain::{
    error::{NGError, NGResult},
    settings::NetworkStatusSettings,
    web::input::RequestInput,
};
use ng_gateway_runtime::admission::{output::Output, ByteLease};
#[cfg(target_os = "linux")]
use std::os::{
    linux::net::SocketAddrExt,
    unix::net::{SocketAddr, UnixDatagram as StdDatagram},
};
use std::{
    future::poll_fn,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    mem,
    path::Path,
    str as std_str,
    task::Poll,
    time::{Duration, Instant},
};
use tokio::{net::UnixDatagram, time};
#[cfg(target_os = "linux")]
use uuid::Uuid;
#[cfg(all(test, target_os = "linux"))]
#[path = "../../../../tests/unit/network/platform/hostapd/native.rs"]
mod native_tests;

/// The existing hostapd service publishes one per-interface local control socket here.
const CONTROL_DIRECTORY: &str = "/var/run/hostapd";
/// Canonical Ethernet addresses occupy exactly seventeen ASCII bytes on this control protocol.
const MAC_BYTES: usize = 17;
/// STA-NEXT and its address have fixed command storage; no station text is retained.
const NEXT_PREFIX: &[u8; 9] = b"STA-NEXT ";

/// Already accepted native status work keeps all receiving backing until the socket is retired.
pub(super) struct Client<'a> {
    /// The actual request/startup origin is never replaced by a fresh numeric budget or arrival.
    context: &'a RequestInput<()>,
    /// Native cancellation and any earlier business deadline remain observable during every wait.
    owner: Output,
    /// One deadline covers all stations; individual datagrams cannot renew it.
    deadline: Instant,
    /// A typed owned socket closes the Linux abstract address without filesystem cleanup races.
    socket: UnixDatagram,
    /// One overflow sentinel distinguishes a complete maximum-size reply from truncation.
    response: Vec<u8>,
    /// Retire every native/data field before returning its original receiving admission.
    _credit: ByteLease,
}

impl<'a> Client<'a> {
    /// Query only the requested interface; native absence is distinct from refusal or interruption.
    pub(super) async fn read(
        context: &'a RequestInput<()>,
        interface: &str,
        settings: NetworkStatusSettings,
    ) -> NGResult<Option<u32>> {
        Self::read_in(context, interface, settings, CONTROL_DIRECTORY).await
    }

    /// The real directory is injectable only at this internal OS boundary for software peers.
    async fn read_in(
        context: &'a RequestInput<()>,
        interface: &str,
        settings: NetworkStatusSettings,
        directory: &str,
    ) -> NGResult<Option<u32>> {
        context.check().map_err(NGError::network_admission)?;
        settings.validate()?;
        if interface.is_empty()
            || interface.contains('/')
            || interface.contains('\0')
            || interface.len() >= 16
        {
            return Ok(None);
        }
        let owner = context
            .origin()
            .output_owner()
            .map_err(NGError::network_admission)?;
        owner.check_output().map_err(NGError::network_admission)?;
        let original = context.origin().allocation_budget();
        if !original.is_same_domain(owner.allocation_budget()) {
            return Err(NGError::network_admission(
                StdErrorKind::InvalidInput.into(),
            ));
        }
        let deadline = context
            .origin()
            .received_at()
            .checked_add(Duration::from_millis(settings.timeout_ms))
            .ok_or(NGError::DataAdmission)?;
        let deadline = context
            .origin()
            .deadline()
            .map_or(deadline, |earlier| earlier.min(deadline));
        let mut credit = ByteLease::new(original.clone());
        let length = settings
            .max_response_bytes
            .checked_add(1)
            .ok_or(NGError::DataAdmission)?;
        let fixed = mem::size_of::<Self>()
            .checked_add(37 + 32 + MAC_BYTES + NEXT_PREFIX.len() + MAC_BYTES)
            .and_then(|value| value.checked_add(length))
            .ok_or(NGError::DataAdmission)?;
        if !credit.grow(fixed) {
            return Err(NGError::network_admission(StdErrorKind::OutOfMemory.into()));
        }
        let path = settings_data::formatted(&mut credit, format_args!("{directory}/{interface}"))
            .map_err(NGError::network_admission)?;
        // The native path representation and syscall overlap are accepted before physical work.
        if !credit.grow(path.len().checked_mul(2).ok_or(NGError::DataAdmission)?) {
            return Err(NGError::network_admission(StdErrorKind::OutOfMemory.into()));
        }
        let mut response = Vec::new();
        response
            .try_reserve_exact(length)
            .map_err(|_| NGError::network_admission(StdErrorKind::OutOfMemory.into()))?;
        if response.capacity() != length {
            return Err(NGError::DataAdmission);
        }
        response.resize(length, 0);
        context.check().map_err(NGError::network_admission)?;
        owner.check_output().map_err(NGError::network_admission)?;
        if Instant::now() >= deadline {
            return Err(NGError::network_admission(StdErrorKind::TimedOut.into()));
        }
        let connected = Self::connect(Path::new(&path));
        context.check().map_err(NGError::network_admission)?;
        owner.check_output().map_err(NGError::network_admission)?;
        if Instant::now() >= deadline {
            return Err(NGError::network_admission(StdErrorKind::TimedOut.into()));
        }
        let socket = match connected {
            Ok(socket) => socket,
            Err(error) => {
                context.check().map_err(NGError::network_admission)?;
                owner.check_output().map_err(NGError::network_admission)?;
                if matches!(
                    error.kind(),
                    StdErrorKind::OutOfMemory
                        | StdErrorKind::WouldBlock
                        | StdErrorKind::TimedOut
                        | StdErrorKind::ConnectionAborted
                        | StdErrorKind::BrokenPipe
                ) {
                    return Err(NGError::network_admission(error));
                }
                return Ok(None);
            }
        };
        // Path bytes are no longer needed by the connected socket. Retire them before moving
        // their admission into the client, whose final credit field must outlive all its data.
        drop(path);
        let mut client = Self {
            context,
            owner,
            deadline,
            socket,
            response,
            _credit: credit,
        };
        let owner = client.owner.clone();
        let observed = tokio::select! {
            biased;
            stopped = poll_fn(|cx| match owner.poll_output(cx) {
                Ok(()) => Poll::Pending, Err(error) => Poll::Ready(error),
            }) => Err(stopped),
            () = time::sleep_until(client.deadline.into()) => Err(StdErrorKind::TimedOut.into()),
            value = client.enumerate() => value,
        };
        client.check().map_err(NGError::network_admission)?;
        match observed {
            Ok(count) => Ok(Some(count)),
            Err(error)
                if matches!(
                    error.kind(),
                    StdErrorKind::TimedOut
                        | StdErrorKind::ConnectionAborted
                        | StdErrorKind::BrokenPipe
                        | StdErrorKind::OutOfMemory
                        | StdErrorKind::WouldBlock
                ) =>
            {
                Err(NGError::network_admission(error))
            }
            Err(_) => Ok(None),
        }
    }

    /// Linux abstract addresses retire with OwnedFd; no fixed path or unrelated file is unlinked.
    #[cfg(target_os = "linux")]
    fn connect(path: &Path) -> StdResult<UnixDatagram> {
        let mut encoded = [0u8; 32];
        Uuid::new_v4().simple().encode_lower(&mut encoded);
        let mut name = [0u8; 37];
        name[..5].copy_from_slice(b"nggw-");
        name[5..].copy_from_slice(&encoded);
        let address = SocketAddr::from_abstract_name(name)?;
        let socket = StdDatagram::bind_addr(&address)?;
        socket.set_nonblocking(true)?;
        socket.connect(path)?;
        UnixDatagram::from_std(socket)
    }

    /// Non-Linux hosts compile this Linux adapter for shared tests, without claiming OS support.
    #[cfg(not(target_os = "linux"))]
    fn connect(_: &Path) -> StdResult<UnixDatagram> {
        Err(StdErrorKind::Unsupported.into())
    }

    /// A command is one complete datagram; no partial send can advance the station iterator.
    async fn send(&self, command: &[u8]) -> StdResult<()> {
        loop {
            self.check()?;
            match self.socket.send(command).await {
                Ok(length) if length == command.len() => return Ok(()),
                Ok(_) => return Err(StdErrorKind::WriteZero.into()),
                Err(error) if error.kind() == StdErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
    }

    /// The same authority and fixed original deadline fence even continuously ready datagrams.
    fn check(&self) -> StdResult<()> {
        self.context.check()?;
        self.owner.check_output()?;
        if Instant::now() >= self.deadline {
            return Err(StdErrorKind::TimedOut.into());
        }
        Ok(())
    }

    /// Count through the real end marker, never an arbitrary 255-station success cap.
    async fn enumerate(&mut self) -> StdResult<u32> {
        self.send(b"STA-FIRST").await?;
        let mut count = 0u32;
        let mut previous = None;
        let mut next = [0u8; NEXT_PREFIX.len() + MAC_BYTES];
        next[..NEXT_PREFIX.len()].copy_from_slice(NEXT_PREFIX);
        loop {
            self.check()?;
            let length = match self.socket.recv(&mut self.response).await {
                Ok(length) => length,
                Err(error) if error.kind() == StdErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            self.check()?;
            if length == self.response.len() {
                return Err(StdErrorKind::OutOfMemory.into());
            }
            let text = std_str::from_utf8(&self.response[..length])
                .map_err(|_| StdErrorKind::InvalidData)?;
            if text.trim_end() == "FAIL" {
                return Ok(count);
            }
            let mac = Self::station(text).ok_or(StdErrorKind::InvalidData)?;
            if previous == Some(mac) {
                return Err(StdErrorKind::InvalidData.into());
            }
            previous = Some(mac);
            count = count.checked_add(1).ok_or(StdErrorKind::OutOfMemory)?;
            next[NEXT_PREFIX.len()..].copy_from_slice(&mac);
            self.send(&next).await?;
        }
    }

    /// Require an exact MAC line so arbitrary response text cannot become another command.
    fn station(text: &str) -> Option<[u8; MAC_BYTES]> {
        let line = text.lines().next()?.as_bytes();
        if line.len() != MAC_BYTES
            || !line.iter().enumerate().all(|(index, byte)| {
                if index % 3 == 2 {
                    *byte == b':'
                } else {
                    byte.is_ascii_hexdigit()
                }
            })
        {
            return None;
        }
        line.try_into().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Malformed/duplicate data cannot authorize a follow-up native command or a partial count.
    #[test]
    fn station_line_accepts_exact_native_addresses_only() {
        assert_eq!(
            Client::station("02:00:ab:CD:ee:01\nsignal=-20\n"),
            Some(*b"02:00:ab:CD:ee:01")
        );
        for text in [
            "",
            "FAIL\n",
            "UNKNOWN COMMAND\n",
            "02:00:00:00:00:001",
            "02:00:00:00:00:0z",
            "02:00:00:00:00:01 STA-NEXT x",
        ] {
            assert_eq!(Client::station(text), None);
        }
    }
}
