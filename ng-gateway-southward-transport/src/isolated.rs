//! Bind to the exact lab interface and source before connecting. A failed
//! binding never falls back to default routing, name resolution or a second peer.

use ng_gateway_models::commissioning::Protocol;
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::commissioning::{Context, IsolatedTarget},
};
use socket2::SockRef;
use std::{
    io::{Error as IoError, Result as StdResult},
    net::SocketAddr,
    num::NonZeroU32,
};
use tokio::{
    net::{TcpSocket, TcpStream},
    time,
};

/// Fail before transport allocation on any protocol, destination or scope mismatch.
pub fn validate(
    target: &IsolatedTarget,
    protocol: Protocol,
    remote: SocketAddr,
) -> DriverResult<()> {
    if target.protocol != protocol
        || remote != target.endpoint
        || remote.port() == 0
        || target.interface_index == 0
        || target.interface.is_empty()
        || target.source_ip.is_ipv4() != remote.is_ipv4()
        || target.source_ip.is_loopback() != remote.ip().is_loopback()
        || [target.source_ip, remote.ip()]
            .into_iter()
            .any(|ip| ip.is_unspecified() || ip.is_multicast())
    {
        return Err(DriverError::ValidationError(
            "endpoint not in the isolated commissioning scope".into(),
        ));
    }
    target.limits.validate()
}

/// The supported OSes expose IP_BOUND_IF or SO_BINDTOIFINDEX through socket2.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn bind(socket: &TcpSocket, target: &IsolatedTarget) -> StdResult<()> {
    let interface = NonZeroU32::new(target.interface_index)
        .ok_or_else(|| IoError::other("missing engineering interface"))?;
    let selected = SockRef::from(socket);
    let bound = if target.endpoint.is_ipv4() {
        selected.bind_device_by_index_v4(Some(interface))?;
        selected.device_index_v4()?
    } else {
        selected.bind_device_by_index_v6(Some(interface))?;
        selected.device_index_v6()?
    };
    if bound != Some(interface) {
        return Err(IoError::other("engineering interface changed"));
    }
    socket.bind(SocketAddr::new(target.source_ip, 0))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn bind(_: &TcpSocket, _: &IsolatedTarget) -> StdResult<()> {
    Err(IoError::other(
        "isolated engineering interfaces are unavailable",
    ))
}

fn failure(error: IoError) -> DriverError {
    DriverError::SessionError(format!("isolated endpoint: {error}"))
}

/// Issue exactly one connection attempt to the validated address with the original deadline.
pub async fn connect(target: &IsolatedTarget, context: &Context) -> DriverResult<TcpStream> {
    context.remaining()?;
    let socket = if target.endpoint.is_ipv4() {
        TcpSocket::new_v4()
    } else {
        TcpSocket::new_v6()
    }
    .map_err(failure)?;
    bind(&socket, target).map_err(failure)?;
    let remaining = context.remaining()?;
    let stream = tokio::select! {
        biased;
        _=context.cancel.cancelled()=>return Err(DriverError::ServiceUnavailable),
        _=time::sleep_until(context.deadline.into())=>return Err(DriverError::Timeout(remaining)),
        result=socket.connect(target.endpoint)=>result.map_err(failure)?,
    };
    if stream.local_addr().map_err(failure)?.ip() != target.source_ip
        || stream.peer_addr().map_err(failure)? != target.endpoint
    {
        return Err(DriverError::SessionError(
            "unexpected commissioning endpoint".into(),
        ));
    }
    Ok(stream)
}
