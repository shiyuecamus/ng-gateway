//! systemd notifications come from the process supervisor after real owner confirmations.

#[cfg(unix)]
use std::os::unix::{ffi::OsStrExt, net::UnixDatagram};
#[cfg(target_os = "linux")]
use std::os::{linux::net::SocketAddrExt, unix::net::SocketAddr};
use std::{
    env,
    ffi::OsStr,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    path::Path,
    process,
    time::Duration,
};

pub(super) struct ServiceNotifier {
    #[cfg(unix)]
    socket: Option<UnixDatagram>,
    timeout: Option<Duration>,
}

impl ServiceNotifier {
    pub(super) fn from_environment() -> StdResult<Self> {
        Self::new(
            env::var_os("NOTIFY_SOCKET").as_deref(),
            env::var_os("WATCHDOG_USEC").as_deref(),
            env::var_os("WATCHDOG_PID").as_deref(),
        )
    }

    fn new(address: Option<&OsStr>, usec: Option<&OsStr>, pid: Option<&OsStr>) -> StdResult<Self> {
        #[cfg(unix)]
        let socket = address
            .map(|address| -> StdResult<UnixDatagram> {
                let socket = UnixDatagram::unbound()?;
                socket.set_nonblocking(true)?;
                let bytes = address.as_bytes();
                if bytes.first() == Some(&b'@') {
                    #[cfg(target_os = "linux")]
                    {
                        socket.connect_addr(&SocketAddr::from_abstract_name(&bytes[1..])?)?;
                    }
                    #[cfg(not(target_os = "linux"))]
                    return Err(StdErrorKind::Unsupported.into());
                } else {
                    let path = Path::new(address);
                    if !path.is_absolute() {
                        return Err(StdErrorKind::InvalidInput.into());
                    }
                    socket.connect(path)?;
                }
                Ok(socket)
            })
            .transpose()?;
        let enabled = if address.is_none() || usec.is_none() {
            false
        } else if let Some(pid) = pid {
            pid.to_str()
                .and_then(|value| value.parse::<u32>().ok())
                .ok_or(StdErrorKind::InvalidInput)?
                == process::id()
        } else {
            true
        };
        let timeout = if address.is_some() && enabled {
            usec.map(|text| {
                let micros = text
                    .to_str()
                    .and_then(|value| value.parse::<u64>().ok())
                    .ok_or(StdErrorKind::InvalidInput)?;
                Ok::<_, IoError>(Duration::from_micros(micros))
            })
            .transpose()?
            .filter(|duration| !duration.is_zero())
        } else {
            None
        };
        Ok(Self {
            #[cfg(unix)]
            socket,
            timeout,
        })
    }

    pub(super) fn validity(&self) -> Duration {
        self.timeout.unwrap_or(Duration::from_secs(30))
    }

    pub(super) fn interval(&self) -> Duration {
        (self.validity() / 2).clamp(Duration::from_micros(1), Duration::from_secs(5))
    }

    fn send(&self, payload: &[u8]) -> StdResult<()> {
        #[cfg(unix)]
        if let Some(socket) = &self.socket {
            if socket.send(payload)? != payload.len() {
                return Err(StdErrorKind::WriteZero.into());
            }
        }
        Ok(())
    }

    pub(super) fn ready(&self) -> StdResult<()> {
        self.send(b"READY=1")
    }

    pub(super) fn stopping(&self) -> StdResult<()> {
        self.send(b"STOPPING=1")
    }

    pub(super) fn watchdog(&self) -> StdResult<()> {
        if self.timeout.is_some() {
            self.send(b"WATCHDOG=1")
        } else {
            Ok(())
        }
    }
}
