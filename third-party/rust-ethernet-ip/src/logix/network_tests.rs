//! Scripted TCP fault tests; published vectors provide the separate external oracle.

use super::MetadataLimits;
use crate::{
    control::{FailureStage, PreparedWrite},
    request::{MessagingMode, RequestOptions},
    scalar::{
        read::{
            types::{ReadTarget, ReadTypes},
            ReadPlan,
        },
        text::ScalarProfile,
        ScalarAddress, ScalarType,
    },
    EipClient, PlcValue,
};
use std::{
    error::Error,
    io,
    sync::{
        atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

type TestResult<T = ()> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

/// Mutable fault controls and exact observations of this owned loopback peer.
struct State {
    revision: AtomicU32,
    change_after_write: AtomicBool,
    change_identity_after_write: AtomicBool,
    invalid_length_type: AtomicBool,
    native_kind: AtomicU16,
    text_capacity: AtomicU16,
    reject_reads: AtomicBool,
    oversized_reply: AtomicBool,
    closed_connections: AtomicUsize,
    cancel_after_reply: Mutex<Option<CancellationToken>>,
    request_bodies: Mutex<Vec<usize>>,
    identity_serial: AtomicU32,
    services: Mutex<Vec<u8>>,
    symbol_queries: AtomicUsize,
    definition_queries: AtomicUsize,
    reads: AtomicUsize,
    writes: AtomicUsize,
    write_requests: AtomicUsize,
    reject_writes: AtomicBool,
    value: Mutex<Vec<u8>>,
}

/// Each test owns its listener, sockets, cancellation and confirmed task join.
struct Peer {
    address: String,
    state: Arc<State>,
    cancellation: CancellationToken,
    task: JoinHandle<TestResult>,
}

impl Peer {
    async fn new() -> TestResult<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?.to_string();
        let state = Arc::new(State {
            revision: AtomicU32::new(1),
            change_after_write: AtomicBool::new(false),
            change_identity_after_write: AtomicBool::new(false),
            invalid_length_type: AtomicBool::new(false),
            native_kind: AtomicU16::new(0xA0),
            text_capacity: AtomicU16::new(82),
            reject_reads: AtomicBool::new(false),
            oversized_reply: AtomicBool::new(false),
            closed_connections: AtomicUsize::new(0),
            cancel_after_reply: Mutex::new(None),
            request_bodies: Mutex::new(Vec::new()),
            identity_serial: AtomicU32::new(0x76543210),
            services: Mutex::new(Vec::new()),
            symbol_queries: AtomicUsize::new(0),
            definition_queries: AtomicUsize::new(0),
            reads: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
            write_requests: AtomicUsize::new(0),
            reject_writes: AtomicBool::new(false),
            value: Mutex::new(b"old".to_vec()),
        });
        let cancellation = CancellationToken::new();
        let lifetime = cancellation.clone();
        let shared = Arc::clone(&state);
        let task = tokio::spawn(async move {
            loop {
                let (mut socket, _) = tokio::select! {
                    biased;
                    _ = lifetime.cancelled() => return Ok(()),
                    result = listener.accept() => result?,
                };
                loop {
                    let request = tokio::select! {
                        biased;
                        _ = lifetime.cancelled() => return Ok(()),
                        request = frame(&mut socket) => match request {
                            Ok(request) => request,
                            Err(error) if matches!(error.kind(),io::ErrorKind::UnexpectedEof|io::ErrorKind::ConnectionReset) => { shared.closed_connections.fetch_add(1,Ordering::AcqRel); break; },
                            Err(error) => return Err(error.into()),
                        },
                    };
                    if request[..2] == [0x65, 0] {
                        response(&mut socket, &request, None).await?;
                        continue;
                    }
                    shared
                        .request_bodies
                        .lock()
                        .map_err(|_| invalid("fixture request sizes"))?
                        .push(request.len() - 24);
                    let cip = request
                        .get(40..)
                        .ok_or_else(|| invalid("missing CPF service"))?;
                    let cip = if cip.starts_with(&[0x52, 2, 0x20, 6, 0x24, 1]) {
                        let header = cip
                            .get(..10)
                            .ok_or_else(|| invalid("short fixture UCMM header"))?;
                        let count = usize::from(u16::from_le_bytes([header[8], header[9]]));
                        cip.get(10..10 + count)
                            .ok_or_else(|| invalid("short fixture UCMM body"))?
                    } else {
                        cip
                    };
                    shared
                        .services
                        .lock()
                        .map_err(|_| invalid("fixture service codes"))?
                        .push(cip[0]);
                    let cip = service(&shared, cip)?;
                    response(&mut socket, &request, Some(&cip)).await?;
                    if let Some(cancellation) = shared
                        .cancel_after_reply
                        .lock()
                        .map_err(|_| invalid("fixture cancellation"))?
                        .take()
                    {
                        cancellation.cancel();
                    }
                }
            }
        });
        Ok(Self {
            address,
            state,
            cancellation,
            task,
        })
    }

    async fn connect(&self) -> TestResult<EipClient> {
        self.connect_profile(
            crate::controller::ControllerProfile::Logix5000,
            MessagingMode::DirectCip,
            None,
        )
        .await
    }

    async fn connect_profile(
        &self,
        profile: crate::controller::ControllerProfile,
        mode: MessagingMode,
        slot: Option<u8>,
    ) -> TestResult<EipClient> {
        let mut client = EipClient::connect(&self.address).await?;
        if let Some(slot) = slot {
            client.set_route_path(crate::RoutePath::new().add_slot(slot));
        }
        let client = client
            .qualify_controller(
                contract(profile)?,
                options_mode(mode, MetadataLimits::default())?,
            )
            .await?;
        self.state
            .request_bodies
            .lock()
            .map_err(|_| invalid("fixture body sizes"))?
            .clear();
        self.state
            .services
            .lock()
            .map_err(|_| invalid("fixture service codes"))?
            .clear();
        Ok(client)
    }

    async fn close(self) -> TestResult {
        self.cancellation.cancel();
        self.task.await??;
        Ok(())
    }
}

fn invalid(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

async fn frame(socket: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut header = [0; 24];
    socket.read_exact(&mut header).await?;
    let length = usize::from(u16::from_le_bytes([header[2], header[3]]));
    let mut bytes = header.to_vec();
    bytes.resize(length + 24, 0);
    socket.read_exact(&mut bytes[24..]).await?;
    Ok(bytes)
}

async fn response(socket: &mut TcpStream, request: &[u8], cip: Option<&[u8]>) -> io::Result<()> {
    let mut bytes = request[..24].to_vec();
    bytes[4..8].copy_from_slice(&1u32.to_le_bytes());
    let payload = if let Some(cip) = cip {
        let mut payload = vec![0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0xB2, 0];
        payload.extend_from_slice(&(cip.len() as u16).to_le_bytes());
        payload.extend_from_slice(cip);
        payload
    } else {
        vec![1, 0, 0, 0]
    };
    bytes[2..4].copy_from_slice(&(payload.len() as u16).to_le_bytes());
    bytes.extend_from_slice(&payload);
    socket.write_all(&bytes).await
}

/// Format five independent attributes, including both UINT and UDINT values.
fn revision(state: &State) -> Vec<u8> {
    let mut reply = vec![0x83, 0, 0, 0, 5, 0];
    for (index, attribute) in [1u16, 2, 3, 4, 10].into_iter().enumerate() {
        reply.extend_from_slice(&attribute.to_le_bytes());
        reply.extend_from_slice(&[0, 0]);
        if index < 2 {
            reply.extend_from_slice(&1u16.to_le_bytes());
        } else {
            reply.extend_from_slice(&state.revision.load(Ordering::Acquire).to_le_bytes());
        }
    }
    reply
}

fn definition(state: &State) -> Vec<u8> {
    let mut bytes = Vec::new();
    let length_kind = if state.invalid_length_type.load(Ordering::Acquire) {
        0xC3
    } else {
        0xC4
    };
    for (info, kind, offset) in [
        (0u16, length_kind, 0u32),
        (state.text_capacity.load(Ordering::Acquire), 0x20C2u16, 4),
    ] {
        bytes.extend_from_slice(&info.to_le_bytes());
        bytes.extend_from_slice(&kind.to_le_bytes());
        bytes.extend_from_slice(&offset.to_le_bytes());
    }
    bytes.extend_from_slice(b"STRING;ABCD\0LEN\0DATA\0");
    bytes
}

fn read(state: &State) -> io::Result<Vec<u8>> {
    state.reads.fetch_add(1, Ordering::AcqRel);
    if state.reject_reads.load(Ordering::Acquire) {
        let mut reply = vec![0xCC, 0, 5, 8];
        for word in 1..=8u16 {
            reply.extend_from_slice(&word.to_le_bytes());
        }
        return Ok(reply);
    }
    if state.oversized_reply.load(Ordering::Acquire) {
        let mut reply = vec![0xCC, 0, 0, 0, 0xC4, 0, 17, 0, 0, 0];
        reply.resize(512, 0);
        return Ok(reply);
    }
    match state.native_kind.load(Ordering::Acquire) {
        0xC2 => return Ok(vec![0xCC, 0, 0, 0, 0xC2, 0, 7]),
        0xC4 => return Ok(vec![0xCC, 0, 0, 0, 0xC4, 0, 17, 0, 0, 0]),
        0xD0 => return Ok(vec![0xCC, 0, 0, 0, 0xD0, 0, 1, 0, 0xFF]),
        0xA0 => {}
        _ => return Err(invalid("unsupported native fixture kind")),
    }
    let value = state
        .value
        .lock()
        .map_err(|_| invalid("poisoned fixture value"))?;
    let mut reply = vec![0xCC, 0, 0, 0, 0xA0, 2, 0x34, 0x12];
    reply.extend_from_slice(&(value.len() as i32).to_le_bytes());
    reply.extend_from_slice(&value);
    reply.resize(96, 0);
    if state.text_capacity.load(Ordering::Acquire) > 82 {
        reply[2] = 6;
    }
    Ok(reply)
}

/// Dispatch exact object-scoped services; no product codec generates peer data.
fn service(state: &State, request: &[u8]) -> io::Result<Vec<u8>> {
    match request {
        [1, 2, 0x20, 1, 0x24, 1] => {
            let mut reply = vec![0x81, 0, 0, 0, 1, 0, 14, 0, 0x34, 0x12, 32, 2, 0, 0];
            reply.extend_from_slice(&state.identity_serial.load(Ordering::Acquire).to_le_bytes());
            reply.extend_from_slice(&[3, b'L', b'A', b'B']);
            Ok(reply)
        }
        [3, 3, 0x20, 0xAC, 0x25, 0, 1, 0, 5, 0, 1, 0, 2, 0, 3, 0, 4, 0, 10, 0] => {
            Ok(revision(state))
        }
        [0x55, 3, 0x20, 0x6B, 0x25, 0, 0, 0, 2, 0, 1, 0, 2, 0] => {
            state.symbol_queries.fetch_add(1, Ordering::AcqRel);
            // Template instance 0x2E9 and handle 0x1234 intentionally differ.
            Ok(vec![
                0xD5, 0, 0, 0, 9, 0, 0, 0, 4, 0, b'T', b'e', b'x', b't', 0xE9, 0x82,
            ])
        }
        [3, 3, 0x20, 0x6C, 0x25, 0, 0xE9, 2, 4, 0, 4, 0, 5, 0, 2, 0, 1, 0] => {
            let mut reply = vec![
                0x83, 0, 0, 0, 4, 0, 4, 0, 0, 0, 15, 0, 0, 0, 5, 0, 0, 0, 88, 0, 0, 0, 2, 0, 0, 0,
                2, 0, 1, 0, 0, 0, 0x34, 0x12,
            ];
            let storage = (4 + u32::from(state.text_capacity.load(Ordering::Acquire)) + 3) & !3;
            reply[18..22].copy_from_slice(&storage.to_le_bytes());
            Ok(reply)
        }
        [0x4C, 3, 0x20, 0x6C, 0x25, 0, 0xE9, 2, rest @ ..] if rest.len() == 6 => {
            state.definition_queries.fetch_add(1, Ordering::AcqRel);
            let bytes = definition(state);
            let offset = u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
            let count = usize::from(u16::from_le_bytes([rest[4], rest[5]]));
            let remaining = bytes
                .get(offset..)
                .ok_or_else(|| invalid("wrong Template offset"))?;
            let count = count.min(remaining.len()).min(13);
            if count == 0 {
                return Err(invalid("empty Template request"));
            }
            let mut reply = vec![0xCC, 0, if count < remaining.len() { 6 } else { 0 }, 0];
            reply.extend_from_slice(&remaining[..count]);
            Ok(reply)
        }
        [0x0A, 2, 0x20, 2, 0x24, 1, 2, 0, 6, 0, 12, 0, rest @ ..]
            if rest.len() == 26 && rest[..6] == crate::controller::IDENTITY_REQUEST =>
        {
            let identity = service(state, &rest[..6])?;
            let generation = service(state, &rest[6..])?;
            let mut reply = vec![0x8A, 0, 0, 0, 2, 0, 6, 0];
            reply.extend_from_slice(&(6u16 + identity.len() as u16).to_le_bytes());
            reply.extend_from_slice(&identity);
            reply.extend_from_slice(&generation);
            Ok(reply)
        }
        [0x0A, 2, 0x20, 2, 0x24, 1, 1, 0, 4, 0, 0x4C, ..] => {
            let mut reply = vec![0x8A, 0, 0, 0, 1, 0, 4, 0];
            reply.extend_from_slice(&service(state, &request[10..])?);
            Ok(reply)
        }
        [0x4C, _, 0x91, 4, b'F', b'l', b'a', b'g', 1, 0] => {
            state.reads.fetch_add(1, Ordering::AcqRel);
            Ok(vec![0xCC, 0, 0, 0, 0xC1, 0, 1])
        }
        [0x4C, _, 0x91, ..] => read(state),
        [0x4D, words, 0x91, ..] => {
            state.write_requests.fetch_add(1, Ordering::AcqRel);
            if state.reject_writes.load(Ordering::Acquire) {
                if state
                    .change_identity_after_write
                    .swap(false, Ordering::AcqRel)
                {
                    state.identity_serial.fetch_add(1, Ordering::AcqRel);
                }
                return Ok(vec![0xCD, 0, 5, 0]);
            }
            let data = request
                .get(2 + usize::from(*words) * 2..)
                .ok_or_else(|| invalid("write path"))?;
            if !data.starts_with(&[0xA0, 2, 0x34, 0x12, 1, 0]) || data.len() != 94 {
                return Err(invalid("wrong qualified structure write descriptor/size"));
            }
            let length = i32::from_le_bytes([data[6], data[7], data[8], data[9]]);
            let length = usize::try_from(length)
                .ok()
                .filter(|length| *length <= 82)
                .ok_or_else(|| invalid("write length exceeds actual DATA"))?;
            *state.value.lock().map_err(|_| invalid("fixture value"))? =
                data[10..10 + length].to_vec();
            state.writes.fetch_add(1, Ordering::AcqRel);
            if state
                .change_identity_after_write
                .swap(false, Ordering::AcqRel)
            {
                state.identity_serial.fetch_add(1, Ordering::AcqRel);
            }
            if state.change_after_write.swap(false, Ordering::AcqRel) {
                state.revision.fetch_add(1, Ordering::AcqRel);
            }
            Ok(vec![0xCD, 0, 0, 0])
        }
        _ => Err(invalid(
            "unexpected native request to scripted Template peer",
        )),
    }
}

fn contract(
    profile: crate::controller::ControllerProfile,
) -> crate::Result<crate::controller::ControllerContract> {
    crate::controller::ControllerContract::new(
        profile,
        crate::controller::ControllerIdentity {
            vendor_id: 1,
            device_type: 14,
            product_code: 0x1234,
            revision_major: 32,
            revision_minor: 2,
            serial_number: 0x76543210,
        },
    )
}

fn options(limits: MetadataLimits) -> crate::Result<RequestOptions> {
    options_mode(MessagingMode::DirectCip, limits)
}

fn options_mode(mode: MessagingMode, limits: MetadataLimits) -> crate::Result<RequestOptions> {
    RequestOptions::new(
        Instant::now() + Duration::from_secs(5),
        CancellationToken::new(),
        CancellationToken::new(),
        mode,
        65535,
        ScalarProfile::default(),
        limits,
    )
}

fn text_types() -> ReadTypes {
    ReadTypes::from(ScalarType::String)
        | ReadTypes::from(ScalarType::ShortString)
        | ReadTypes::from(ScalarType::AbbreviatedStructure)
}

async fn read_text(client: EipClient) -> TestResult<(EipClient, String)> {
    let address: ScalarAddress = "Text".parse()?;
    let mut batches = ReadPlan::new(&[ReadTarget::new(&address, text_types())?], 1)?.into_iter();
    let batch = batches
        .next()
        .ok_or_else(|| invalid("missing fixture batch"))?;
    let completion = client
        .read_scalar_batch(&batch, options(MetadataLimits::default())?)
        .await?;
    let observed = completion
        .values
        .into_iter()
        .next()
        .ok_or_else(|| invalid("missing observation"))?;
    let text = match observed.value.map_err(|_| invalid("read service result"))? {
        PlcValue::String(text) => text,
        _ => return Err(invalid("wrong native scalar").into()),
    };
    Ok((completion.client, text))
}

#[tokio::test]
async fn actual_symbol_template_fragments_qualify_read_and_cached_read_without_crc_guessing(
) -> TestResult {
    let peer = Peer::new().await?;
    let client = peer.connect().await?;
    let (client, text) = read_text(client).await?;
    assert_eq!(text, "old");
    assert_eq!(
        peer.state.reads.load(Ordering::Acquire),
        2,
        "discovery must be reread after qualification"
    );
    assert_eq!(peer.state.definition_queries.load(Ordering::Acquire), 3);
    let (client, text) = read_text(client).await?;
    assert_eq!(text, "old");
    assert_eq!(peer.state.symbol_queries.load(Ordering::Acquire), 1);
    assert_eq!(peer.state.definition_queries.load(Ordering::Acquire), 3);
    assert_eq!(peer.state.reads.load(Ordering::Acquire), 3);
    drop(client);
    peer.close().await
}

#[tokio::test]
async fn qualified_structure_write_is_single_attempt_and_has_exact_native_readback() -> TestResult {
    let peer = Peer::new().await?;
    let client = peer.connect().await?;
    let address = "Text".parse()?;
    let prepared = PreparedWrite::new(
        client,
        &address,
        PlcValue::String("new".into()),
        options(MetadataLimits::default())?,
    )
    .await?;
    let completion = prepared.send().await?;
    assert_eq!(completion.status.general_status, 0);
    let (client, text) = read_text(completion.client).await?;
    assert_eq!(text, "new");
    assert_eq!(peer.state.writes.load(Ordering::Acquire), 1);
    drop(client);
    peer.close().await
}

#[tokio::test]
async fn controller_change_after_preparation_is_known_unsent_without_a_control_writer() -> TestResult
{
    let peer = Peer::new().await?;
    let client = peer.connect().await?;
    let address = "Text".parse()?;
    let prepared = PreparedWrite::new(
        client,
        &address,
        PlcValue::String("new".into()),
        options(MetadataLimits::default())?,
    )
    .await?;
    peer.state.revision.store(2, Ordering::Release);
    let failure = prepared
        .send()
        .await
        .err()
        .ok_or_else(|| invalid("stale prepared write was sent"))?;
    assert_eq!(failure.stage, FailureStage::BeforeWriter);
    assert_eq!(peer.state.writes.load(Ordering::Acquire), 0);
    drop(failure);
    peer.close().await
}

#[tokio::test]
async fn controller_change_after_write_is_indeterminate_and_requires_fresh_connection_readback(
) -> TestResult {
    let peer = Peer::new().await?;
    let client = peer.connect().await?;
    let address = "Text".parse()?;
    let prepared = PreparedWrite::new(
        client,
        &address,
        PlcValue::String("changed".into()),
        options(MetadataLimits::default())?,
    )
    .await?;
    peer.state.change_after_write.store(true, Ordering::Release);
    let failure = prepared
        .send()
        .await
        .err()
        .ok_or_else(|| invalid("generation change was accepted"))?;
    assert_eq!(failure.stage, FailureStage::WriterEntered);
    assert!(failure.client.is_none());
    assert_eq!(peer.state.writes.load(Ordering::Acquire), 1);
    drop(failure);
    let (client, text) = read_text(peer.connect().await?).await?;
    assert_eq!(text, "changed");
    assert_eq!(
        peer.state.symbol_queries.load(Ordering::Acquire),
        2,
        "fresh connection must refresh metadata"
    );
    drop(client);
    peer.close().await
}

#[tokio::test]
async fn equal_handle_wrong_members_and_exhausted_metadata_limits_are_rejected_before_writer(
) -> TestResult {
    for fault in 0..4 {
        let peer = Peer::new().await?;
        peer.state
            .invalid_length_type
            .store(fault == 0, Ordering::Release);
        let limits = match fault {
            1 => MetadataLimits {
                max_entries: 1,
                ..MetadataLimits::default()
            },
            2 => MetadataLimits {
                max_exchanges: 2,
                ..MetadataLimits::default()
            },
            3 => MetadataLimits {
                max_exchanges: 8,
                ..MetadataLimits::default()
            },
            _ => MetadataLimits::default(),
        };
        let client = peer.connect().await?;
        let address = "Text".parse()?;
        let failure = PreparedWrite::new(
            client,
            &address,
            PlcValue::String("new".into()),
            options(limits)?,
        )
        .await
        .err()
        .ok_or_else(|| invalid("unqualified or over-budget write prepared"))?;
        assert_eq!(failure.stage, FailureStage::BeforeWriter);
        assert_eq!(peer.state.writes.load(Ordering::Acquire), 0);
        drop(failure);
        peer.close().await?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "Requires the separately qualified, owned loopback C# Symbol/Template peer"]
async fn independent_csharp_symbol_template_paths_and_structure_writes() -> TestResult {
    let supplied = std::env::var("NG_EIP_LOGIX_REFERENCE_ADDR")?;
    let address: std::net::SocketAddr = supplied.parse()?;
    if !address.ip().is_loopback() || address.port() == 0 {
        return Err(invalid("reference peer must be owned loopback").into());
    }
    let mode = match std::env::var("NG_EIP_LOGIX_REFERENCE_MODE").as_deref() {
        Ok("directCip") => MessagingMode::DirectCip,
        Ok("unconnectedSend") => MessagingMode::UnconnectedSend,
        _ => return Err(invalid("explicit reference messaging mode is required").into()),
    };
    let options = || {
        RequestOptions::new(
            Instant::now() + Duration::from_secs(5),
            CancellationToken::new(),
            CancellationToken::new(),
            mode,
            512,
            ScalarProfile::new(crate::scalar::text::TextEncoding::Utf8, 255)?,
            MetadataLimits::default(),
        )
    };
    let contract = crate::controller::ControllerContract::new(
        crate::controller::ControllerProfile::Logix5000,
        crate::controller::ControllerIdentity {
            vendor_id: 1,
            device_type: 14,
            product_code: 55,
            revision_major: 32,
            revision_minor: 11,
            serial_number: 0xCAFE,
        },
    )?;
    let mut client = EipClient::connect(&supplied)
        .await?
        .qualify_controller(contract, options()?)
        .await?;
    if std::env::var("NG_EIP_LOGIX_SCALE_CASE").as_deref() == Ok("1") {
        let addresses = (0..16)
            .map(|index| format!("S{index}").parse())
            .collect::<crate::Result<Vec<ScalarAddress>>>()?;
        let references = addresses
            .iter()
            .map(|address| ReadTarget::new(address, text_types()))
            .collect::<crate::Result<Vec<_>>>()?;
        let mut observed = 0;
        for batch in ReadPlan::new(&references, 50)? {
            let completion = client.read_scalar_batch(&batch, options()?).await?;
            for read in completion.values {
                assert_eq!(
                    read.value.map_err(|_| invalid("scaled read status"))?,
                    PlcValue::String("scale".into())
                );
                observed += 1;
            }
            client = completion.client;
        }
        assert_eq!(observed, 16);
        return Ok(());
    }

    for (name, expected, replacement) in [
        ("tExT", "old", "new-root-\u{6d4b}"),
        ("rOwS[1]", "second", "new-array-\u{8bd5}"),
        ("oUtEr.nEsTeD", "nested", "new-member-\u{e9}"),
        ("Program:mAiN.tExT", "program", "new-program-\u{ff}"),
    ] {
        let target: ScalarAddress = name.parse()?;
        for expected in [expected, replacement] {
            let mut batches =
                ReadPlan::new(&[ReadTarget::new(&target, text_types())?], 1)?.into_iter();
            let batch = batches
                .next()
                .ok_or_else(|| invalid("missing external batch"))?;
            let completion = client.read_scalar_batch(&batch, options()?).await?;
            let observed = completion
                .values
                .into_iter()
                .next()
                .ok_or_else(|| invalid("missing external observation"))?;
            let value = observed
                .value
                .map_err(|_| invalid("external service result"))?;
            assert_eq!(
                value,
                PlcValue::String(expected.into()),
                "native independent readback: {name}"
            );
            client = completion.client;
            if expected != replacement {
                client = PreparedWrite::new(
                    client,
                    &target,
                    PlcValue::String(replacement.into()),
                    options()?,
                )
                .await?
                .send()
                .await?
                .client;
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn numeric_storage_rejects_counted_text_before_text_policy_or_model_work() -> TestResult {
    let peer = Peer::new().await?;
    peer.state.native_kind.store(0xD0, Ordering::Release);
    let client = peer.connect().await?;
    let address: ScalarAddress = "Text".parse()?;
    let batch = ReadPlan::new(&[ReadTarget::new(&address, ScalarType::Dint.into())?], 1)?
        .into_iter()
        .next()
        .ok_or_else(|| invalid("missing numeric batch"))?;
    let options = RequestOptions::new(
        Instant::now() + Duration::from_secs(2),
        CancellationToken::new(),
        CancellationToken::new(),
        MessagingMode::DirectCip,
        512,
        ScalarProfile::new(crate::scalar::text::TextEncoding::Ascii, 1)?,
        MetadataLimits::default(),
    )?;
    let completion = client.read_scalar_batch(&batch, options).await?;
    assert!(matches!(
        completion.values[0].value,
        Err(crate::request::ScalarReadError::TypeMismatch {
            actual: ScalarType::String,
            ..
        })
    ));
    assert_eq!(completion.values[0].source_type, Some(ScalarType::String));
    assert_eq!(peer.state.reads.load(Ordering::Acquire), 1);
    assert_eq!(peer.state.symbol_queries.load(Ordering::Acquire), 0);
    drop(completion);
    peer.close().await?;
    Ok(())
}

#[tokio::test]
async fn cancellation_during_split_read_never_dispatches_the_next_physical_message() -> TestResult {
    let peer = Peer::new().await?;
    peer.state.native_kind.store(0xC4, Ordering::Release);
    let client = peer.connect().await?;
    let cancellation = CancellationToken::new();
    *peer
        .state
        .cancel_after_reply
        .lock()
        .map_err(|_| invalid("fixture cancellation"))? = Some(cancellation.clone());
    let first: ScalarAddress = "First".parse()?;
    let second: ScalarAddress = "Second".parse()?;
    let batch = ReadPlan::new(
        &[
            ReadTarget::new(&first, ScalarType::Dint.into())?,
            ReadTarget::new(&second, ScalarType::Dint.into())?,
        ],
        2,
    )?
    .into_iter()
    .next()
    .ok_or_else(|| invalid("missing split batch"))?;
    let options = RequestOptions::new(
        Instant::now() + Duration::from_secs(2),
        cancellation,
        CancellationToken::new(),
        MessagingMode::DirectCip,
        34,
        ScalarProfile::default(),
        MetadataLimits::default(),
    )?;
    let error = client
        .read_scalar_batch(&batch, options)
        .await
        .err()
        .ok_or_else(|| invalid("cancelled split read published values"))?;
    assert!(matches!(error, crate::error::EtherNetIpError::Cancelled));
    assert_eq!(peer.state.reads.load(Ordering::Acquire), 1);
    peer.close().await?;
    Ok(())
}

#[tokio::test]
async fn datatype_probes_cannot_escape_the_original_metadata_exchange_budget() -> TestResult {
    let peer = Peer::new().await?;
    peer.state.native_kind.store(0xD0, Ordering::Release);
    let client = peer.connect().await?;
    let first: ScalarAddress = "First".parse()?;
    let second: ScalarAddress = "Second".parse()?;
    let batch = ReadPlan::new(
        &[
            ReadTarget::new(&first, text_types())?,
            ReadTarget::new(&second, text_types())?,
        ],
        2,
    )?
    .into_iter()
    .next()
    .ok_or_else(|| invalid("missing probe batch"))?;
    let limits = MetadataLimits {
        max_exchanges: 1,
        ..MetadataLimits::default()
    };
    let error = client
        .read_scalar_batch(&batch, options(limits)?)
        .await
        .err()
        .ok_or_else(|| invalid("probe budget was bypassed"))?;
    assert!(error.to_string().contains("exchange capacity"), "{error}");
    assert_eq!(peer.state.reads.load(Ordering::Acquire), 1);
    assert_eq!(peer.state.symbol_queries.load(Ordering::Acquire), 0);
    peer.close().await?;
    Ok(())
}

#[tokio::test]
async fn refused_datatype_probes_charge_complete_bodies_and_route_before_next_dispatch(
) -> TestResult {
    for (mode, slot, body_bytes) in [
        (MessagingMode::DirectCip, None, 26),
        (MessagingMode::UnconnectedSend, None, 38),
        (MessagingMode::UnconnectedSend, Some(0), 40),
    ] {
        let peer = Peer::new().await?;
        peer.state.reject_reads.store(true, Ordering::Release);
        let client = peer
            .connect_profile(crate::controller::ControllerProfile::Logix5000, mode, slot)
            .await?;
        let first: ScalarAddress = "Text".parse()?;
        let second: ScalarAddress = "Next".parse()?;
        let batch = ReadPlan::new(
            &[
                ReadTarget::new(&first, text_types())?,
                ReadTarget::new(&second, text_types())?,
            ],
            2,
        )?
        .into_iter()
        .next()
        .ok_or_else(|| invalid("missing refusal batch"))?;
        // A full refusal body is36 bytes. Only one exchange fits once CPF,
        // the selected UCMM envelope and a real slot-zero route are included.
        let limits = MetadataLimits {
            max_bytes: body_bytes * 2 + 36,
            ..MetadataLimits::default()
        };
        let options = RequestOptions::new(
            Instant::now() + Duration::from_secs(2),
            CancellationToken::new(),
            CancellationToken::new(),
            mode,
            512,
            ScalarProfile::default(),
            limits,
        )?;
        let error = client
            .read_scalar_batch(&batch, options)
            .await
            .err()
            .ok_or_else(|| invalid("refused probe bytes were bypassed"))?;
        assert!(
            error.to_string().contains("remaining byte capacity"),
            "{error}"
        );
        assert_eq!(peer.state.reads.load(Ordering::Acquire), 1);
        assert_eq!(
            *peer
                .state
                .request_bodies
                .lock()
                .map_err(|_| invalid("fixture request sizes"))?,
            [body_bytes]
        );
        peer.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn identity_mismatch_precedes_all_symbolic_services_and_mode_or_route_cannot_inherit_proof(
) -> TestResult {
    use crate::controller::ControllerProfile;
    let peer = Peer::new().await?;
    let raw = EipClient::connect(&peer.address).await?;
    peer.state
        .identity_serial
        .store(0x76543211, Ordering::Release);
    let error = raw
        .qualify_controller(
            contract(ControllerProfile::Logix5000)?,
            options(MetadataLimits::default())?,
        )
        .await
        .err()
        .ok_or_else(|| invalid("wrong identity qualified"))?;
    assert!(matches!(
        error,
        crate::error::EtherNetIpError::ControllerIdentityMismatch { .. }
    ));
    assert_eq!(peer.state.reads.load(Ordering::Acquire), 0);
    assert_eq!(peer.state.symbol_queries.load(Ordering::Acquire), 0);
    peer.state
        .identity_serial
        .store(0x76543210, Ordering::Release);
    let mut client = peer.connect().await?;
    client.clear_route_path();
    let address: ScalarAddress = "Text".parse()?;
    let batch = ReadPlan::new(&[ReadTarget::new(&address, text_types())?], 1)?
        .into_iter()
        .next()
        .ok_or_else(|| invalid("missing unqualified batch"))?;
    assert!(client
        .read_scalar_batch(&batch, options(MetadataLimits::default())?)
        .await
        .is_err());
    assert_eq!(peer.state.reads.load(Ordering::Acquire), 0);
    let client = peer.connect().await?;
    assert!(client
        .read_scalar_batch(
            &batch,
            options_mode(MessagingMode::UnconnectedSend, MetadataLimits::default())?
        )
        .await
        .is_err());
    assert_eq!(peer.state.reads.load(Ordering::Acquire), 0);
    peer.close().await?;
    Ok(())
}

#[tokio::test]
async fn explicit_counted_scalar_contract_uses_bare_reads_and_refuses_logix_structure_and_rmw_before_io(
) -> TestResult {
    use crate::controller::ControllerProfile;
    let peer = Peer::new().await?;
    peer.state.native_kind.store(0xC4, Ordering::Release);
    let client = peer
        .connect_profile(
            ControllerProfile::CountedScalar,
            MessagingMode::DirectCip,
            None,
        )
        .await?;
    let a: ScalarAddress = "One".parse()?;
    let b: ScalarAddress = "Two".parse()?;
    let batch = ReadPlan::new(
        &[
            ReadTarget::new(&a, ScalarType::Dint.into())?,
            ReadTarget::new(&b, ScalarType::Dint.into())?,
        ],
        2,
    )?
    .into_iter()
    .next()
    .ok_or_else(|| invalid("missing counted batch"))?;
    let result = client
        .read_scalar_batch(&batch, options(MetadataLimits::default())?)
        .await?;
    assert_eq!(result.values.len(), 2);
    for value in result.values {
        assert_eq!(
            value.value.map_err(|_| invalid("counted numeric read"))?,
            PlcValue::Dint(17)
        );
    }
    assert_eq!(
        *peer
            .state
            .services
            .lock()
            .map_err(|_| invalid("fixture services"))?,
        [0x4C, 0x4C]
    );
    peer.state.native_kind.store(0xA0, Ordering::Release);
    let address: ScalarAddress = "Text".parse()?;
    let batch = ReadPlan::new(&[ReadTarget::new(&address, text_types())?], 1)?
        .into_iter()
        .next()
        .ok_or_else(|| invalid("missing structure batch"))?;
    let result = result
        .client
        .read_scalar_batch(&batch, options(MetadataLimits::default())?)
        .await?;
    assert!(matches!(
        result.values[0].value,
        Err(crate::request::ScalarReadError::UnsupportedProfile { .. })
    ));
    assert_eq!(peer.state.symbol_queries.load(Ordering::Acquire), 0);
    assert_eq!(peer.state.definition_queries.load(Ordering::Acquire), 0);
    let before = peer.state.reads.load(Ordering::Acquire);
    let bit: ScalarAddress = "Word.2".parse()?;
    let failure = PreparedWrite::new(
        result.client,
        &bit,
        PlcValue::Bool(true),
        options(MetadataLimits::default())?,
    )
    .await
    .err()
    .ok_or_else(|| invalid("unadmitted RMW prepared"))?;
    assert_eq!(failure.stage, FailureStage::BeforeWriter);
    assert!(failure.client.is_some());
    assert_eq!(peer.state.reads.load(Ordering::Acquire), before);
    assert_eq!(peer.state.writes.load(Ordering::Acquire), 0);
    drop(failure);
    peer.close().await?;
    Ok(())
}

#[tokio::test]
async fn identity_change_before_writer_is_unsent_and_after_writer_is_indeterminate_without_repin(
) -> TestResult {
    for after_write in [false, true] {
        let peer = Peer::new().await?;
        let client = peer.connect().await?;
        let address: ScalarAddress = "Text".parse()?;
        let prepared = PreparedWrite::new(
            client,
            &address,
            PlcValue::String("changed".into()),
            options(MetadataLimits::default())?,
        )
        .await?;
        if after_write {
            peer.state
                .change_identity_after_write
                .store(true, Ordering::Release);
        } else {
            peer.state.identity_serial.fetch_add(1, Ordering::AcqRel);
        }
        let failure = prepared
            .send()
            .await
            .err()
            .ok_or_else(|| invalid("changed identity completed as the original target"))?;
        assert!(matches!(
            failure.error,
            crate::error::EtherNetIpError::ControllerIdentityMismatch { .. }
        ));
        assert_eq!(
            failure.stage,
            if after_write {
                FailureStage::WriterEntered
            } else {
                FailureStage::BeforeWriter
            }
        );
        assert!(failure.client.is_none());
        assert_eq!(
            peer.state.writes.load(Ordering::Acquire),
            usize::from(after_write)
        );
        drop(failure);
        let raw = EipClient::connect(&peer.address).await?;
        assert!(matches!(
            raw.qualify_controller(
                contract(crate::controller::ControllerProfile::Logix5000)?,
                options(MetadataLimits::default())?
            )
            .await,
            Err(crate::error::EtherNetIpError::ControllerIdentityMismatch { .. })
        ));
        peer.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_negative_write_reply_cannot_bypass_the_post_identity_guard_or_disappear_from_evidence(
) -> TestResult {
    let peer = Peer::new().await?;
    let client = peer.connect().await?;
    let address: ScalarAddress = "Text".parse()?;
    let prepared = PreparedWrite::new(
        client,
        &address,
        PlcValue::String("changed".into()),
        options(MetadataLimits::default())?,
    )
    .await?;
    peer.state.reject_writes.store(true, Ordering::Release);
    peer.state
        .change_identity_after_write
        .store(true, Ordering::Release);
    let failure = prepared
        .send()
        .await
        .err()
        .ok_or_else(|| invalid("negative reply bypassed identity guard"))?;
    assert_eq!(failure.stage, FailureStage::WriterEntered);
    assert!(matches!(
        failure.error,
        crate::error::EtherNetIpError::ControllerIdentityMismatch { .. }
    ));
    let observed = failure
        .observed_write_reply
        .as_ref()
        .ok_or_else(|| invalid("matching negative reply was lost"))?;
    assert_eq!((observed.service, observed.general_status), (0xCD, 5));
    assert_eq!(peer.state.write_requests.load(Ordering::Acquire), 1);
    assert_eq!(peer.state.writes.load(Ordering::Acquire), 0);
    assert!(failure.client.is_none());
    drop(failure);
    peer.close().await?;
    Ok(())
}

#[tokio::test]
async fn counted_structure_control_policy_refusal_retains_the_idle_transport_without_vendor_queries(
) -> TestResult {
    let peer = Peer::new().await?;
    let client = peer
        .connect_profile(
            crate::controller::ControllerProfile::CountedScalar,
            MessagingMode::DirectCip,
            None,
        )
        .await?;
    let address: ScalarAddress = "Text".parse()?;
    let failure = PreparedWrite::new(
        client,
        &address,
        PlcValue::String("new".into()),
        options(MetadataLimits::default())?,
    )
    .await
    .err()
    .ok_or_else(|| invalid("unadmitted structure control prepared"))?;
    assert_eq!(failure.stage, FailureStage::BeforeWriter);
    assert!(matches!(
        failure.error,
        crate::error::EtherNetIpError::ControllerContract { .. }
    ));
    assert!(failure.client.is_some());
    assert!(failure.observed_write_reply.is_none());
    assert_eq!(peer.state.symbol_queries.load(Ordering::Acquire), 0);
    assert_eq!(peer.state.definition_queries.load(Ordering::Acquire), 0);
    assert_eq!(peer.state.write_requests.load(Ordering::Acquire), 0);
    drop(failure);
    peer.close().await?;
    Ok(())
}

#[tokio::test]
async fn local_reply_capacity_refuses_only_its_leaf_and_retains_the_healthy_connection(
) -> TestResult {
    let peer = Peer::new().await?;
    let client = peer
        .connect_profile(
            crate::controller::ControllerProfile::CountedScalar,
            MessagingMode::DirectCip,
            None,
        )
        .await?;
    let count: ScalarAddress = "Count".parse()?;
    let flag: ScalarAddress = "Flag".parse()?;
    let batch = ReadPlan::new(
        &[
            ReadTarget::new(&count, ScalarType::Dint.into())?,
            ReadTarget::new(&flag, ScalarType::Bool.into())?,
        ],
        2,
    )?
    .into_iter()
    .next()
    .ok_or_else(|| invalid("missing local admission batch"))?;
    let options = || {
        RequestOptions::new(
            Instant::now() + Duration::from_secs(2),
            CancellationToken::new(),
            CancellationToken::new(),
            MessagingMode::DirectCip,
            25,
            ScalarProfile::default(),
            MetadataLimits::default(),
        )
    };
    let result = client.read_scalar_batch(&batch, options()?).await;
    let completion = match result {
        Ok(completion) => completion,
        Err(error) => {
            return Err(invalid(&format!(
                "local capacity denied whole scope and consumed healthy transport: {error}"
            ))
            .into())
        }
    };
    assert_eq!(completion.values.len(), 2);
    assert!(matches!(
        completion.values[0].value,
        Err(crate::request::ScalarReadError::ResponseCapacity {
            minimum_body_bytes: 26,
            limit: 25
        })
    ));
    assert_eq!(completion.values[0].source_type, None);
    assert_eq!(
        completion.values[1]
            .value
            .as_ref()
            .map_err(|_| invalid("valid Boolean leaf refused"))?,
        &PlcValue::Bool(true)
    );
    assert_eq!(peer.state.reads.load(Ordering::Acquire), 1);
    let batch = ReadPlan::new(&[ReadTarget::new(&flag, ScalarType::Bool.into())?], 1)?
        .into_iter()
        .next()
        .ok_or_else(|| invalid("missing healthy reuse batch"))?;
    let completion = completion
        .client
        .read_scalar_batch(&batch, options()?)
        .await?;
    assert_eq!(
        completion.values[0]
            .value
            .as_ref()
            .map_err(|_| invalid("healthy connection not reusable"))?,
        &PlcValue::Bool(true)
    );
    assert_eq!(peer.state.reads.load(Ordering::Acquire), 2);
    drop(completion);
    peer.close().await?;
    Ok(())
}

#[tokio::test]
async fn cached_unreceivable_structure_does_not_issue_guards_or_poison_a_valid_boolean(
) -> TestResult {
    let peer = Peer::new().await?;
    let client = peer.connect().await?;
    let (client, value) = read_text(client).await?;
    assert_eq!(value, "old");
    peer.state
        .services
        .lock()
        .map_err(|_| invalid("fixture service trace"))?
        .clear();
    let text: ScalarAddress = "Text".parse()?;
    let flag: ScalarAddress = "Flag".parse()?;
    let batch = ReadPlan::new(
        &[
            ReadTarget::new(&text, text_types())?,
            ReadTarget::new(&flag, ScalarType::Bool.into())?,
        ],
        2,
    )?
    .into_iter()
    .next()
    .ok_or_else(|| invalid("missing cached admission batch"))?;
    let options = RequestOptions::new(
        Instant::now() + Duration::from_secs(2),
        CancellationToken::new(),
        CancellationToken::new(),
        MessagingMode::DirectCip,
        25,
        ScalarProfile::default(),
        MetadataLimits::default(),
    )?;
    let result = client.read_scalar_batch(&batch, options).await?;
    assert!(matches!(
        result.values[0].value,
        Err(crate::request::ScalarReadError::ResponseCapacity {
            minimum_body_bytes: 112,
            limit: 25
        })
    ));
    assert_eq!(
        result.values[1]
            .value
            .as_ref()
            .map_err(|_| invalid("valid cached companion refused"))?,
        &PlcValue::Bool(true)
    );
    assert_eq!(
        *peer
            .state
            .services
            .lock()
            .map_err(|_| invalid("fixture service trace"))?,
        [0x4C]
    );
    drop(result);
    peer.close().await?;
    Ok(())
}

#[tokio::test]
async fn a_bounded_bare_read_admits_a_narrower_native_kind_from_an_explicit_storage_set(
) -> TestResult {
    let peer = Peer::new().await?;
    peer.state.native_kind.store(0xC2, Ordering::Release);
    let client = peer
        .connect_profile(
            crate::controller::ControllerProfile::CountedScalar,
            MessagingMode::DirectCip,
            None,
        )
        .await?;
    let address: ScalarAddress = "Word".parse()?;
    let types = crate::scalar::read::types::ReadTypes::from(ScalarType::Sint)
        | crate::scalar::read::types::ReadTypes::from(ScalarType::Lint);
    let batch = ReadPlan::new(&[ReadTarget::new(&address, types)?], 1)?
        .into_iter()
        .next()
        .ok_or_else(|| invalid("missing bounded width batch"))?;
    let options = RequestOptions::new(
        Instant::now() + Duration::from_secs(2),
        CancellationToken::new(),
        CancellationToken::new(),
        MessagingMode::DirectCip,
        23,
        ScalarProfile::default(),
        MetadataLimits::default(),
    )?;
    let result = client.read_scalar_batch(&batch, options).await?;
    assert_eq!(
        result.values[0]
            .value
            .as_ref()
            .map_err(|_| invalid("narrow native kind was overestimated"))?,
        &PlcValue::Sint(7)
    );
    assert_eq!(result.values[0].source_type, Some(ScalarType::Sint));
    assert_eq!(peer.state.reads.load(Ordering::Acquire), 1);
    drop(result);
    peer.close().await?;
    Ok(())
}

#[tokio::test]
async fn an_actually_oversized_frame_still_retires_its_transport_without_publishing_values(
) -> TestResult {
    let peer = Peer::new().await?;
    let client = peer
        .connect_profile(
            crate::controller::ControllerProfile::CountedScalar,
            MessagingMode::DirectCip,
            None,
        )
        .await?;
    peer.state.oversized_reply.store(true, Ordering::Release);
    let address: ScalarAddress = "Count".parse()?;
    let batch = ReadPlan::new(&[ReadTarget::new(&address, ScalarType::Dint.into())?], 1)?
        .into_iter()
        .next()
        .ok_or_else(|| invalid("missing oversized frame batch"))?;
    let options = RequestOptions::new(
        Instant::now() + Duration::from_secs(2),
        CancellationToken::new(),
        CancellationToken::new(),
        MessagingMode::DirectCip,
        34,
        ScalarProfile::default(),
        MetadataLimits::default(),
    )?;
    let error = client
        .read_scalar_batch(&batch, options)
        .await
        .err()
        .ok_or_else(|| invalid("oversized actual frame published values"))?;
    assert!(
        error.to_string().contains("original byte admission"),
        "{error}"
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        while peer.state.closed_connections.load(Ordering::Acquire) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await?;
    assert_eq!(peer.state.reads.load(Ordering::Acquire), 1);
    peer.close().await?;
    Ok(())
}

#[tokio::test]
async fn cached_type_refusal_cannot_leave_a_live_wire_shape_or_overwrite_its_result() -> TestResult
{
    let peer = Peer::new().await?;
    peer.state.native_kind.store(0xD0, Ordering::Release);
    let client = peer
        .connect_profile(
            crate::controller::ControllerProfile::CountedScalar,
            MessagingMode::DirectCip,
            None,
        )
        .await?;
    let (client, _) = read_text(client).await?;
    peer.state
        .services
        .lock()
        .map_err(|_| invalid("fixture service trace"))?
        .clear();
    let text: ScalarAddress = "Text".parse()?;
    let flag: ScalarAddress = "Flag".parse()?;
    let batch = ReadPlan::new(
        &[
            ReadTarget::new(&text, ScalarType::ShortString.into())?,
            ReadTarget::new(&flag, ScalarType::Bool.into())?,
        ],
        2,
    )?
    .into_iter()
    .next()
    .ok_or_else(|| invalid("missing cached type batch"))?;
    let result = client
        .read_scalar_batch(&batch, options(MetadataLimits::default())?)
        .await?;
    assert!(matches!(
        result.values[0].value,
        Err(crate::request::ScalarReadError::TypeMismatch {
            actual: ScalarType::String,
            ..
        })
    ));
    assert_eq!(
        result.values[1]
            .value
            .as_ref()
            .map_err(|_| invalid("valid cached type companion refused"))?,
        &PlcValue::Bool(true)
    );
    assert_eq!(
        *peer
            .state
            .services
            .lock()
            .map_err(|_| invalid("fixture service trace"))?,
        [0x4C]
    );
    drop(result);
    peer.close().await?;
    Ok(())
}

#[tokio::test]
async fn a_large_discovered_template_refuses_its_full_storage_without_losing_valid_companions(
) -> TestResult {
    let peer = Peer::new().await?;
    peer.state.text_capacity.store(600, Ordering::Release);
    let client = peer.connect().await?;
    let text: ScalarAddress = "Text".parse()?;
    let flag: ScalarAddress = "Flag".parse()?;
    let batch = ReadPlan::new(
        &[
            ReadTarget::new(&text, text_types())?,
            ReadTarget::new(&flag, ScalarType::Bool.into())?,
        ],
        2,
    )?
    .into_iter()
    .next()
    .ok_or_else(|| invalid("missing large layout batch"))?;
    let options = || {
        RequestOptions::new(
            Instant::now() + Duration::from_secs(2),
            CancellationToken::new(),
            CancellationToken::new(),
            MessagingMode::DirectCip,
            512,
            ScalarProfile::default(),
            MetadataLimits::default(),
        )
    };
    let result = client.read_scalar_batch(&batch, options()?).await?;
    assert!(matches!(
        result.values[0].value,
        Err(crate::request::ScalarReadError::ResponseCapacity {
            minimum_body_bytes: 628,
            limit: 512
        })
    ));
    assert_eq!(
        result.values[1]
            .value
            .as_ref()
            .map_err(|_| invalid("large layout lost Boolean"))?,
        &PlcValue::Bool(true)
    );
    assert_eq!(
        peer.state.reads.load(Ordering::Acquire),
        2,
        "one partial discovery read and one actual Boolean, no oversized data solicitation"
    );
    assert_eq!(peer.state.symbol_queries.load(Ordering::Acquire), 1);
    let batch = ReadPlan::new(&[ReadTarget::new(&flag, ScalarType::Bool.into())?], 1)?
        .into_iter()
        .next()
        .ok_or_else(|| invalid("missing companion reuse"))?;
    let reused = result.client.read_scalar_batch(&batch, options()?).await?;
    assert_eq!(
        reused.values[0]
            .value
            .as_ref()
            .map_err(|_| invalid("large-layout connection not reusable"))?,
        &PlcValue::Bool(true)
    );
    assert_eq!(peer.state.reads.load(Ordering::Acquire), 3);
    drop(reused);
    peer.close().await?;
    Ok(())
}
