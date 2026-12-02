//! Negative controls and native transport cases exercise the actual allocation/retirement boundary.

use super::{
    frame::Frame,
    transport::{BusSocket, Control, Io, Life},
    NativeBus,
};
use async_trait::async_trait;
use ng_gateway_domain::{lifecycle::StartupContext, settings::NetworkBusSettings};
use ng_gateway_runtime::{
    admission::ByteBudget,
    allocation::Shared,
    cancellation::{Authority, Cancellation},
};
#[cfg(target_os = "linux")]
use std::os::linux::net::SocketAddrExt;
use std::{
    error::Error,
    io,
    os::fd::{AsFd, OwnedFd},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
};
use zbus::{
    connection::socket::{ReadHalf, Socket, WriteHalf},
    wire::Endian,
    Address, Message,
};

/// Independent fixed-header producer never sends the advertised body.
fn header(body: u32, fields: u32, big: bool) -> [u8; 16] {
    let mut header = [0; 16];
    header[..4].copy_from_slice(&[if big { b'B' } else { b'l' }, 2, 0, 1]);
    header[4..8].copy_from_slice(&if big {
        body.to_be_bytes()
    } else {
        body.to_le_bytes()
    });
    header[8..12].copy_from_slice(&if big {
        1u32.to_be_bytes()
    } else {
        1u32.to_le_bytes()
    });
    header[12..].copy_from_slice(&if big {
        fields.to_be_bytes()
    } else {
        fields.to_le_bytes()
    });
    header
}

/// Record every receiver extent and split headers at arbitrary real read boundaries.
#[derive(Debug)]
struct Spy {
    bytes: Vec<u8>,
    offset: usize,
    chunk: usize,
    requests: Arc<Mutex<Vec<usize>>>,
}

#[async_trait]
impl ReadHalf for Spy {
    async fn recvmsg(&mut self, buffer: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
        self.requests
            .lock()
            .map_err(|_| io::ErrorKind::Other)?
            .push(buffer.len());
        let read = (self.bytes.len() - self.offset)
            .min(buffer.len())
            .min(self.chunk);
        buffer[..read].copy_from_slice(&self.bytes[self.offset..self.offset + read]);
        self.offset += read;
        Ok((read, Vec::new()))
    }
}

/// The selected library's negative control allocates/requests the declared body before EOF.
#[tokio::test]
async fn default_receiver_negative_control_reaches_declared_body_allocation(
) -> Result<(), Box<dyn Error>> {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut reader = Spy {
        bytes: header(2 * 1024 * 1024, 0, false).to_vec(),
        offset: 0,
        chunk: 16,
        requests: Arc::clone(&requests),
    };
    assert!(reader
        .receive_message(0, &mut Vec::new(), &mut Vec::new())
        .await
        .is_err());
    assert!(requests
        .lock()
        .map_err(|_| "poison")?
        .contains(&(2 * 1024 * 1024)));
    Ok(())
}

/// Both endiannesses and every fixed-header split refuse before the body allocation boundary.
#[tokio::test]
async fn declared_oversize_is_refused_before_any_body_receive() -> Result<(), Box<dyn Error>> {
    for big in [false, true] {
        for chunk in 1..=16 {
            for (body, fields) in [
                (2 * 1024 * 1024, 0),
                (0, 2 * 1024 * 1024),
                (u32::MAX, u32::MAX),
            ] {
                let requests = Arc::new(Mutex::new(Vec::new()));
                let reader = Spy {
                    bytes: header(body, fields, big).to_vec(),
                    offset: 0,
                    chunk,
                    requests: Arc::clone(&requests),
                };
                let mut gate = Frame::new(reader, 256, 4);
                gate.begin(&[], 0)?;
                assert!(gate
                    .receive_message(0, &mut Vec::new(), &mut Vec::new())
                    .await
                    .is_err());
                assert!(requests
                    .lock()
                    .map_err(|_| "poison")?
                    .iter()
                    .all(|size| *size <= 16));
            }
        }
    }
    Ok(())
}

/// Authentication prefixes cannot bypass the gate, including a whole already-buffered header.
#[tokio::test]
async fn buffered_and_partial_headers_share_the_preallocation_limit() -> Result<(), Box<dyn Error>>
{
    let bytes = header(2 * 1024 * 1024, 0, false);
    for prefix in 0..=16 {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reader = Spy {
            bytes: bytes[prefix..].to_vec(),
            offset: 0,
            chunk: 3,
            requests: Arc::clone(&requests),
        };
        let mut gate = Frame::new(reader, 256, 4);
        let mut buffered = bytes[..prefix].to_vec();
        let result = match gate.begin(&buffered, 0) {
            Ok(()) => gate
                .receive_message(0, &mut buffered, &mut Vec::new())
                .await
                .map(|_| ()),
            Err(error) => Err(error.into()),
        };
        assert!(result.is_err());
        assert!(requests
            .lock()
            .map_err(|_| "poison")?
            .iter()
            .all(|size| *size <= 16));
    }
    Ok(())
}

/// Exact-limit valid frames, including coalesced buffered frames, still use the native decoder.
#[tokio::test]
async fn complete_frames_at_limit_and_coalesced_prefixes_decode() -> Result<(), Box<dyn Error>> {
    for endian in [Endian::Little, Endian::Big] {
        let message = Message::signal("/org/nggateway/Test", "org.nggateway.Test", "Changed")
            .endian(endian)
            .build(&("payload", 42u32))?;
        let bytes = message.data().to_vec();
        for prefix in 0..=bytes.len() {
            let requests = Arc::new(Mutex::new(Vec::new()));
            let reader = Spy {
                bytes: bytes[prefix..].to_vec(),
                offset: 0,
                chunk: 7,
                requests,
            };
            let mut gate = Frame::new(reader, bytes.len(), 4);
            let mut buffered = bytes[..prefix].to_vec();
            gate.begin(&buffered, 0)?;
            let result = gate
                .receive_message(17, &mut buffered, &mut Vec::new())
                .await?;
            assert_eq!(result.body().deserialize::<(&str, u32)>()?, ("payload", 42));
        }
        let mut buffered = bytes.repeat(2);
        let reader = Spy {
            bytes: Vec::new(),
            offset: 0,
            chunk: 7,
            requests: Arc::new(Mutex::new(Vec::new())),
        };
        let mut gate = Frame::new(reader, bytes.len(), 4);
        for _ in 0..2 {
            gate.begin(&buffered, 0)?;
            let result = gate
                .receive_message(17, &mut buffered, &mut Vec::new())
                .await?;
            assert_eq!(result.body().deserialize::<(&str, u32)>()?, ("payload", 42));
        }
        assert!(buffered.is_empty());
    }
    Ok(())
}

/// Construct the actual socket/half owners with one visible original-domain reservation.
fn socket(
    settings: NetworkBusSettings,
    original: &ByteBudget,
) -> Result<(BusSocket, Control, UnixStream), Box<dyn Error>> {
    let (stream, peer) = UnixStream::pair()?;
    let reservation = original.reserve(65_536).ok_or("reservation")?;
    let io = Shared::try_new(original, move || Io {
        stream,
        _capacity: reservation,
    })?;
    let life = Shared::try_new(original, Life::new)?;
    let control = Control {
        io: Mutex::new(Some(io.clone())),
        life: life.clone(),
    };
    Ok((BusSocket { io, life, settings }, control, peer))
}

/// An unterminated authentication command cannot grow the library's buffer past its admission.
#[tokio::test]
async fn authentication_cumulative_limit_refuses_the_next_read() -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(1024 * 1024)?;
    let (socket, control, mut peer) = socket(
        NetworkBusSettings {
            max_auth_bytes: 256,
            ..NetworkBusSettings::default()
        },
        &original,
    )?;
    let (mut reader, mut writer) = socket.split().take();
    peer.write_all(&[b'x'; 512]).await?;
    let mut buffer = [0; 1024];
    for _ in 0..256 {
        assert_eq!(reader.recvmsg(&mut buffer).await?.0, 1);
    }
    assert_eq!(
        reader
            .recvmsg(&mut buffer)
            .await
            .err()
            .ok_or("authentication limit missing")?
            .kind(),
        io::ErrorKind::InvalidData
    );
    control.close()?;
    writer.close().await?;
    drop(reader);
    control
        .life
        .wait(Instant::now() + Duration::from_secs(1))
        .await?;
    Ok(())
}

/// Descriptor-bearing messages remain supported and FD pressure fails without leaking native FDs.
#[tokio::test]
async fn native_fd_roundtrip_and_descriptor_limit() -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(1024 * 1024)?;
    let settings = NetworkBusSettings {
        max_message_fds: 1,
        ..NetworkBusSettings::default()
    };
    let (left, left_control, left_peer) = socket(
        NetworkBusSettings {
            max_message_fds: 64,
            ..settings
        },
        &original,
    )?;
    let reservation = original.reserve(65_536).ok_or("reservation")?;
    let right_io = Shared::try_new(&original, || Io {
        stream: left_peer,
        _capacity: reservation,
    })?;
    let right_life = Shared::try_new(&original, Life::new)?;
    let right = BusSocket {
        io: right_io.clone(),
        life: right_life.clone(),
        settings,
    };
    let right_control = Control {
        io: Mutex::new(Some(right_io)),
        life: right_life,
    };
    let (left_reader, mut left_writer) = left.split().take();
    let (mut right_reader, mut right_writer) = right.split().take();
    let file = std::fs::File::open("/dev/null")?;
    let second = file.try_clone()?;
    let third = file.try_clone()?;
    let message = Message::signal("/org/nggateway/Test", "org.nggateway.Test", "Changed")
        .build(&(zbus::wire::Fd::from(file.as_fd()),))?;
    left_writer.send_message(&message).await?;
    let result = right_reader
        .receive_message(1, &mut Vec::new(), &mut Vec::new())
        .await?;
    assert_eq!(result.data().fds().len(), 1);
    let message =
        Message::signal("/org/nggateway/Test", "org.nggateway.Test", "Changed").build(&(
            zbus::wire::Fd::from(second.as_fd()),
            zbus::wire::Fd::from(third.as_fd()),
            zbus::wire::Fd::from(file.as_fd()),
        ))?;
    left_writer.send_message(&message).await?;
    assert!(right_reader
        .receive_message(2, &mut Vec::new(), &mut Vec::new())
        .await
        .is_err());
    left_control.close()?;
    right_control.close()?;
    left_writer.close().await?;
    right_writer.close().await?;
    drop((left_reader, right_reader));
    left_control
        .life
        .wait(Instant::now() + Duration::from_secs(1))
        .await?;
    right_control
        .life
        .wait(Instant::now() + Duration::from_secs(1))
        .await?;
    Ok(())
}

/// Logical close/control drop alone cannot certify reader retirement or release its reservation.
#[tokio::test]
async fn socket_retirement_follows_actual_half_release() -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(1024 * 1024)?;
    let baseline = original.used_bytes();
    let (socket, control, mut peer) = socket(NetworkBusSettings::default(), &original)?;
    let (reader, mut writer) = socket.split().take();
    control.close()?;
    writer.close().await?;
    assert!(control.life.wait(Instant::now()).await.is_err());
    assert!(original.used_bytes() >= baseline + 65_536);
    let mut bytes = [0];
    assert_eq!(peer.read(&mut bytes).await?, 0);
    drop(reader);
    control.life.wait(Instant::now()).await?;
    drop((writer, control));
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

/// A cancelled real handshake retires both actual halves before returning the original error.
#[tokio::test]
async fn cancelled_startup_handshake_closes_the_real_socket() -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(64 * 1024 * 1024)?;
    let authority = Authority::new(original.clone())?;
    let startup = StartupContext {
        deadline: Instant::now() + Duration::from_secs(3),
        cancellation: Cancellation::from(authority.clone()),
    };
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("bus.sock");
    let listener = UnixListener::bind(&path)?;
    let address = Address::new(zbus::address::Transport::Unix(
        zbus::address::transport::Unix::new(zbus::address::transport::UnixSocket::File(path)),
    ));
    let baseline = original.used_bytes();
    let peer = async {
        let (mut stream, _) = listener.accept().await?;
        let mut bytes = [0; 512];
        assert!(stream.read(&mut bytes).await? > 0);
        authority.cancel();
        assert_eq!(stream.read(&mut bytes).await?, 0);
        Ok::<_, io::Error>(())
    };
    let (result, peer) = tokio::join!(
        NativeBus::connect(&original, &startup, NetworkBusSettings::default(), address),
        peer
    );
    peer?;
    assert!(result.is_err());
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

/// The earlier original startup deadline bounds a peer that accepts but never authenticates.
#[tokio::test]
async fn original_startup_deadline_bounds_a_silent_handshake() -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(64 * 1024 * 1024)?;
    let authority = Authority::new(original.clone())?;
    let startup = StartupContext {
        deadline: Instant::now() + Duration::from_millis(100),
        cancellation: Cancellation::from(authority),
    };
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("bus.sock");
    let listener = UnixListener::bind(&path)?;
    let address = Address::new(zbus::address::Transport::Unix(
        zbus::address::transport::Unix::new(zbus::address::transport::UnixSocket::File(path)),
    ));
    let baseline = original.used_bytes();
    let peer = async {
        let (mut stream, _) = listener.accept().await?;
        let mut bytes = [0; 512];
        while stream.read(&mut bytes).await? != 0 {}
        Ok::<_, io::Error>(())
    };
    let (result, peer) = tokio::join!(
        NativeBus::connect(&original, &startup, NetworkBusSettings::default(), address),
        peer
    );
    peer?;
    assert!(
        matches!(result, Err(ng_gateway_domain::error::NGError::IoError(error)) if error.kind() == io::ErrorKind::TimedOut)
    );
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

/// An actual Unix peer that sends only an oversize fixed header cannot force a body receive.
#[tokio::test]
async fn native_socket_oversize_and_truncated_frames_fail() -> Result<(), Box<dyn Error>> {
    for bytes in [
        header(2 * 1024 * 1024, 0, false).to_vec(),
        header(0, 0, false)[..9].to_vec(),
        vec![0; 16],
    ] {
        let original = ByteBudget::try_new(1024 * 1024)?;
        let (socket, control, mut peer) = socket(
            NetworkBusSettings {
                max_message_bytes: 256,
                ..NetworkBusSettings::default()
            },
            &original,
        )?;
        let (mut reader, mut writer) = socket.split().take();
        peer.write_all(&bytes).await?;
        peer.shutdown().await?;
        assert!(reader
            .receive_message(1, &mut Vec::new(), &mut Vec::new())
            .await
            .is_err());
        control.close()?;
        writer.close().await?;
        drop(reader);
        control
            .life
            .wait(Instant::now() + Duration::from_secs(1))
            .await?;
    }
    Ok(())
}

/// Linux kernel ancillary truncation refuses the read and closes every delivered duplicate FD.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn native_kernel_fd_truncation_retires_all_received_descriptors() -> Result<(), Box<dyn Error>>
{
    for maximum in [1, 2, 63, 64] {
        let original = ByteBudget::try_new(1024 * 1024)?;
        let (socket, control, peer) = socket(
            NetworkBusSettings {
                max_message_fds: maximum,
                ..NetworkBusSettings::default()
            },
            &original,
        )?;
        let (mut reader, mut writer) = socket.split().take();
        let file = std::fs::File::open("/dev/null")?;
        let fds = [file.as_fd(); 72];
        let mut storage = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(72))];
        let mut ancillary = rustix::net::SendAncillaryBuffer::new(&mut storage);
        assert!(ancillary.push(rustix::net::SendAncillaryMessage::ScmRights(
            &fds[..maximum + 8]
        )));
        let before = std::fs::read_dir("/proc/self/fd")?.count();
        let bytes = header(0, 0, false);
        assert_eq!(
            rustix::net::sendmsg(
                &peer,
                &[io::IoSlice::new(&bytes)],
                &mut ancillary,
                rustix::net::SendFlags::NOSIGNAL
            )?,
            16
        );
        let Err(zbus::Error::InputOutput(error)) = reader
            .receive_message(1, &mut Vec::new(), &mut Vec::new())
            .await
        else {
            return Err("expected native ancillary truncation".into());
        };
        assert!(error.to_string().contains("ancillary data was truncated"));
        assert_eq!(std::fs::read_dir("/proc/self/fd")?.count(), before);
        control.close()?;
        writer.close().await?;
        drop(reader);
        control
            .life
            .wait(Instant::now() + Duration::from_secs(1))
            .await?;
    }
    Ok(())
}

/// A real Linux abstract endpoint connects and retires under the same original cancellation.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn native_abstract_system_bus_endpoint_keeps_original_startup_ownership(
) -> Result<(), Box<dyn Error>> {
    let original = ByteBudget::try_new(64 * 1024 * 1024)?;
    let authority = Authority::new(original.clone())?;
    let startup = StartupContext {
        deadline: Instant::now() + Duration::from_secs(3),
        cancellation: Cancellation::from(authority.clone()),
    };
    let name = format!(
        "ng-UC20-bus-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    );
    let socket_address = std::os::unix::net::SocketAddr::from_abstract_name(&name)?;
    let listener = UnixListener::bind_addr(&socket_address.into())?;
    let address = Address::new(zbus::address::Transport::Unix(
        zbus::address::transport::Unix::new(zbus::address::transport::UnixSocket::Abstract(
            name.into(),
        )),
    ));
    let baseline = original.used_bytes();
    let peer = async {
        let (mut stream, _) = listener.accept().await?;
        let mut bytes = [0; 512];
        assert!(stream.read(&mut bytes).await? > 0);
        authority.cancel();
        while stream.read(&mut bytes).await? != 0 {}
        Ok::<_, io::Error>(())
    };
    let (result, peer) = tokio::join!(
        NativeBus::connect(&original, &startup, NetworkBusSettings::default(), address),
        peer
    );
    peer?;
    assert!(result.is_err());
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

/// Real authentication/Hello and a retained public Connection clone cannot retain the socket.
#[tokio::test]
#[ignore = "requires the specifically admitted private Gio systemd job peer"]
async fn private_bus_authentication_and_actual_socket_retirement() -> Result<(), Box<dyn Error>> {
    let address = std::env::var("NG_UC20_AP_SERVICE_PEER_ADDRESS")?;
    if !address.starts_with("unix:path=") || !address.contains("ng-UC20-AP-service-") {
        return Err("private bus required".into());
    }
    let original = ByteBudget::try_new(64 * 1024 * 1024)?;
    let authority = Authority::new(original.clone())?;
    let startup = StartupContext {
        deadline: Instant::now() + Duration::from_secs(5),
        cancellation: Cancellation::from(authority),
    };
    let connection = NativeBus::connect(
        &original,
        &startup,
        NetworkBusSettings::default(),
        Address::try_from(address.as_str())?,
    )
    .await?;
    let retained = connection.connection.clone();
    let reply = retained
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "ListNames",
            &(),
        )
        .await?;
    assert!(!reply.body().deserialize::<Vec<&str>>()?.is_empty());
    connection
        .retire(Instant::now() + Duration::from_secs(2))
        .await?;
    assert!(retained
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "ListNames",
            &()
        )
        .await
        .is_err());
    connection
        .retire(Instant::now() + Duration::from_secs(20))
        .await?;
    let baseline = original.used_bytes();
    let wrong_guid = Address::try_from(address.as_str())?
        .set_guid(zbus::Guid::try_from("00000000000000000000000000000000")?)?;
    assert!(NativeBus::connect(
        &original,
        &startup,
        NetworkBusSettings::default(),
        wrong_guid
    )
    .await
    .is_err());
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}
