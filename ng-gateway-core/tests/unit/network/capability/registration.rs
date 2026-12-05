use super::Link;
use nix::sys::socket::{recv, MsgFlags};
use std::{
    error::Error,
    io::{Error as IoError, Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    time::Duration,
};
use tokio::{io::Interest, time::timeout};

/// The reactor borrows the original descriptor for readiness and relinquishes it on owner drop.
#[tokio::test]
async fn registration_owns_descriptor() -> Result<(), Box<dyn Error>> {
    let (socket, mut peer) = UnixStream::pair()?;
    peer.set_read_timeout(Some(Duration::from_secs(3)))?;
    socket.set_nonblocking(true)?;
    let descriptor = socket.as_raw_fd();
    let link = Link::register(socket.into())?;
    assert_eq!(link.socket.as_raw_fd(), descriptor);

    peer.write_all(b"x")?;
    let mut byte = [0];
    let received = timeout(
        Duration::from_secs(3),
        link.socket.async_io(Interest::READABLE, |original| {
            recv(original.as_raw_fd(), &mut byte, MsgFlags::empty()).map_err(IoError::from)
        }),
    )
    .await??;
    assert_eq!(received, 1);
    assert_eq!(&byte, b"x");

    drop(link);
    assert_eq!(peer.read(&mut byte)?, 0);
    Ok(())
}
