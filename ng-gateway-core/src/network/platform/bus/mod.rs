//! One original-domain native bus connection with preallocation wire admission and socket retirement.
#![forbid(unsafe_code)]

mod frame;
#[cfg(test)]
#[path = "../../../../tests/unit/network/platform/bus.rs"]
mod tests;
mod transport;

use ng_gateway_domain::{
    error::{network::NetworkError, NGError, NGResult},
    lifecycle::StartupContext,
    settings::NetworkBusSettings,
};
use ng_gateway_runtime::{admission::ByteBudget, allocation::Shared};
#[cfg(target_os = "linux")]
use std::os::{
    linux::net::SocketAddrExt,
    unix::{ffi::OsStrExt, net::SocketAddr},
};
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    mem,
    num::NonZeroUsize,
    ops::Deref,
    os::fd::OwnedFd,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::{net::UnixStream, time};
use transport::{BusSocket, Control, Io, Life};
use zbus::{
    address::{transport::UnixSocket, Transport},
    connection::Builder,
    Address, Connection, Error as ZbusError,
};

/// The shared Linux owner retains the close authority independently of zbus Connection clones.
pub(in crate::network) struct NativeBus {
    connection: Connection,
    control: Control,
    settings: NetworkBusSettings,
    stop_deadline: OnceLock<Instant>,
    close_failure: OnceLock<StdErrorKind>,
}

impl NativeBus {
    /// Connect/authenticate once within the actual startup witnesses, before network activation.
    pub(in crate::network) async fn connect(
        original: &ByteBudget,
        startup: &StartupContext,
        settings: NetworkBusSettings,
        address: Address,
    ) -> NGResult<Self> {
        startup.check()?;
        settings.validate()?;
        let deadline = startup
            .deadline
            .min(Instant::now() + Duration::from_millis(settings.connect_timeout_ms));
        let stream = tokio::select! {
            biased;
            _ = startup.cancellation.cancelled() => return Err(NGError::from(IoError::from(StdErrorKind::ConnectionAborted))),
            result = time::timeout_at(deadline.into(), connect(&address)) => result.map_err(|_| IoError::from(StdErrorKind::TimedOut))??,
        };
        // This is a reserved receiving-capacity envelope, not exact opaque-library usage or RSS.
        // Native task cells, filtered queues and concurrent NM method calls retain separate gates.
        let slots = settings
            .max_queued_messages
            .checked_add(2)
            .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
        let capacity = settings
            .max_message_bytes
            .checked_mul(slots)
            .and_then(|n| {
                settings
                    .max_auth_bytes
                    .checked_mul(2)
                    .and_then(|auth| n.checked_add(auth))
            })
            .and_then(|n| {
                settings
                    .max_message_fds
                    .checked_mul(slots - 1)?
                    .checked_add(Io::descriptor_capacity(settings.max_message_fds))?
                    .checked_mul(mem::size_of::<OwnedFd>())?
                    .checked_add(n)
            })
            .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
        let reservation = original
            .reserve(capacity)
            .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
        let io = Shared::try_new(original, move || Io {
            stream,
            _capacity: reservation,
        })?;
        let life = Shared::try_new(original, Life::new)?;
        let control = Control {
            io: Mutex::new(Some(io.clone())),
            life: life.clone(),
        };
        let maximum = NonZeroUsize::new(settings.max_queued_messages)
            .ok_or_else(|| IoError::from(StdErrorKind::InvalidInput))?;
        let result = {
            let builder = Builder::socket(BusSocket { io, life, settings }).max_queued(maximum);
            tokio::select! {
                biased;
                _ = startup.cancellation.cancelled() => Err(NGError::from(IoError::from(StdErrorKind::ConnectionAborted))),
                result = time::timeout_at(deadline.into(), builder.build()) => match result {
                    Ok(result) => result.map_err(bus_error),
                    Err(_) => Err(IoError::from(StdErrorKind::TimedOut).into()),
                },
            }
        };
        let connection = match result {
            Ok(connection) => connection,
            Err(primary) => {
                let close = control.close();
                let retired = control
                    .life
                    .wait(deadline + Duration::from_millis(settings.shutdown_timeout_ms))
                    .await;
                return match (close, retired) {
                    (Ok(()), Ok(())) => Err(primary),
                    (close, retired) => Err(NetworkError::DBusError(format!("Native bus startup failed: {primary}; socket close={close:?}; retirement={retired:?}")).into()),
                };
            }
        };
        let owner = Self {
            connection,
            control,
            settings,
            stop_deadline: OnceLock::new(),
            close_failure: OnceLock::new(),
        };
        let admission = startup.check().and_then(|()| {
            if address.guid().is_some_and(|expected| {
                expected.as_str() != owner.connection.server_guid().as_str()
            }) {
                Err(NetworkError::DBusError(
                    "Native bus authenticated GUID differs from its address".into(),
                )
                .into())
            } else {
                Ok(())
            }
        });
        if let Err(primary) = admission {
            let retired = owner
                .retire(deadline + Duration::from_millis(settings.shutdown_timeout_ms))
                .await;
            return match retired {
                Ok(()) => Err(primary),
                Err(cleanup) => Err(NetworkError::DBusError(format!(
                    "Native bus admission failed: {primary}; socket retirement failed: {cleanup}"
                ))
                .into()),
            };
        }
        Ok(owner)
    }

    /// Repeated/cancelled waits share the first deadline; retain failures after actual FD release.
    pub(super) async fn retire(&self, deadline: Instant) -> NGResult<()> {
        let deadline = *self.stop_deadline.get_or_init(|| {
            deadline.min(Instant::now() + Duration::from_millis(self.settings.shutdown_timeout_ms))
        });
        if let Err(error) = self.control.close() {
            self.close_failure.get_or_init(|| error.kind());
        }
        let closed = time::timeout_at(deadline.into(), self.connection.clone().close()).await;
        match closed {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                self.close_failure.get_or_init(|| StdErrorKind::Other);
            }
            Err(_) => {
                self.close_failure.get_or_init(|| StdErrorKind::TimedOut);
            }
        }
        let retired = self.control.life.wait(deadline).await;
        if let Err(error) = retired {
            self.close_failure.get_or_init(|| error.kind());
        }
        match self.close_failure.get() {
            Some(kind) => Err(IoError::from(*kind).into()),
            None => Ok(()),
        }
    }
}

impl Deref for NativeBus {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.connection
    }
}

impl Drop for NativeBus {
    fn drop(&mut self) {
        if let Err(error) = self.control.close() {
            tracing::error!(kind = ?error.kind(), "Native bus fallback socket shutdown failed");
        }
    }
}

/// System-bus connections use local Unix endpoints; helper transports have no unsupervised fallback.
async fn connect(address: &Address) -> StdResult<UnixStream> {
    match address.transport() {
        Transport::Unix(unix) => match unix.path() {
            UnixSocket::File(path) => UnixStream::connect(path).await,
            #[cfg(target_os = "linux")]
            UnixSocket::Abstract(name) => {
                let address = SocketAddr::from_abstract_name(name.as_bytes())?;
                UnixStream::connect_addr(&address.into()).await
            }
            _ => Err(IoError::new(
                StdErrorKind::Unsupported,
                "native system bus requires a local Unix client endpoint",
            )),
        },
        _ => Err(IoError::new(
            StdErrorKind::Unsupported,
            "native system bus requires a local Unix client endpoint",
        )),
    }
}

/// Keep native library diagnostics bounded by the transport before business error projection.
fn bus_error(error: ZbusError) -> NGError {
    NetworkError::DBusError(format!("Native bus connection failed: {error}")).into()
}
