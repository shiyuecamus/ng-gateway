//! Independent native libplctag fixtures. Family flags select data layouts, not hardware qualification.
//! Qualified wire-count and direct-entry changes are pinned separately from the original server.
use futures::future::BoxFuture;
use ng_gateway_test_support::peer::file_sha256;
use rust_ethernet_ip::{
    client::{
        controller::{ControllerPolicy, SymbolicModel},
        operation::{IoAuthority, Operation},
        schema::SchemaLimits,
        selection::{AddressKind, TagSelection},
        write::{WriteLimits, WritePlan},
        ConnectionPolicy, MessagingMode, ReadObservation, ReadTarget,
    },
    error::EtherNetIpError,
    tag_path::TagPath as TagPathTagPath,
    EipClient, EtherNetIpStream, PlcValue, Result as RustEthernetIpResult, RoutePath, TagPath,
};
use rust_ethernet_ip_protocol::{
    cip::ControllerIdentity,
    values::{TextEncoding, ValueCodec},
    Result as RustEthernetIpProtocolResult,
};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    env,
    error::Error,
    fs, future,
    io::{Error as IoError, Result as StdResult},
    net::{SocketAddr, TcpListener},
    path::Path,
    pin::Pin,
    process::Stdio,
    str as std_str,
    sync::{Arc, Mutex},
    task::{ready, Context, Poll},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
    process::{Child, Command},
    time,
};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

struct ReferenceAuthority;
impl IoAuthority for ReferenceAuthority {
    fn check(&self) -> StdResult<()> {
        Ok(())
    }
    fn cancelled(&self) -> BoxFuture<'_, ()> {
        Box::pin(future::pending())
    }
}
fn operation() -> RustEthernetIpResult<Operation> {
    Operation::new(
        Instant::now() + Duration::from_secs(3),
        65535,
        Arc::new(ReferenceAuthority),
    )
}
fn default_codec() -> RustEthernetIpProtocolResult<ValueCodec> {
    ValueCodec::new(TextEncoding::Latin1, 65535)
}
fn controller_policy() -> ControllerPolicy {
    ControllerPolicy {
        model: SymbolicModel::Counted,
        identity: ControllerIdentity {
            vendor_id: 1,
            device_type: 14,
            product_code: 0x1234,
            revision_major: 32,
            revision_minor: 2,
            serial_number: 0x76543210,
        },
    }
}
fn limits() -> WriteLimits {
    WriteLimits {
        value_bytes: 65535,
        working_bytes: 1024 * 1024,
    }
}

async fn observe(
    mut client: EipClient,
    names: &[&str],
    storage: &[u16],
    operation: Operation,
) -> TestResult<(EipClient, Vec<ReadObservation>)> {
    client.set_operation(operation)?;
    let targets: Vec<_> = names
        .iter()
        .map(|name| ReadTarget {
            tag_name: name,
            accepted_types: storage,
            value_bytes: 65535,
            text: storage
                .iter()
                .any(|kind| matches!(kind, 0xD0 | 0xDA | 0xCE)),
            binary: false,
        })
        .collect();
    let observations = client.read_typed_batch(&targets).await?;
    Ok((client, observations))
}

/// Verify all three siblings against an independent builder receipt before starting any of them.
fn binary_for(role: &str, variable: &str) -> TestResult<String> {
    let binary = env::var(variable)?;
    let path = Path::new(&binary);
    let folder = path.parent().ok_or("Missing CIP reference directory")?;
    let receipt = folder.join("cip-reference.json");
    let digest = env::var("NG_EIP_SCALAR_MANIFEST_SHA256")?;
    if file_sha256(&receipt)? != digest || path != folder.join(format!("cip-{role}-peer")) {
        return Err("Incorrect CIP reference binding".into());
    }
    let observed: Value = serde_json::from_slice(&fs::read(&receipt)?)?;
    let variants = observed["variants"].as_object().ok_or("No CIP variants")?;
    if variants.len() != 3
        || observed["commit"] != "7712ed7f1ee05ba0ebfca641b3f5c43da52a66ed"
        || observed["identity"]
            != serde_json::json!({"vendorId":1,"deviceType":14,"productCode":4660,
            "revisionMajor":32,"revisionMinor":2,"serialNumber":1985229328})
    {
        return Err("Unregistered CIP reference set".into());
    }
    let mut distinct = BTreeSet::new();
    for format in ["counted", "direct", "packed"] {
        let member = variants.get(format).ok_or("Missing CIP variant")?;
        let name = format!("cip-{format}-peer");
        let hash = file_sha256(&folder.join(&name))?;
        if member["binary"] != name || member["sha256"] != hash || !distinct.insert(hash) {
            return Err("Changed CIP variant".into());
        }
    }
    if file_sha256(&receipt)? != digest {
        return Err("CIP manifest changed during selection".into());
    }
    Ok(binary)
}

/// Accumulate only bytes the kernel accepted from the attempted direct connection.
struct DirectTrace {
    stream: TcpStream,
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl AsyncRead for DirectTrace {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<StdResult<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for DirectTrace {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<StdResult<usize>> {
        let n = ready!(Pin::new(&mut self.stream).poll_write(cx, buf))?;
        let mut bytes = self
            .bytes
            .lock()
            .map_err(|_| IoError::other("Lost request trace"))?;
        if bytes.len().saturating_add(n) > 4096 {
            return Poll::Ready(Err(IoError::other("Unexpected direct request volume")));
        }
        bytes.extend_from_slice(&buf[..n]);
        Poll::Ready(Ok(n))
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<StdResult<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<StdResult<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// The driver negotiates the Message Router packet size before its only direct Identity query.
#[derive(PartialEq)]
enum Request {
    Register,
    PacketSize,
    Identity,
    Unregister,
}

fn only_direct_request(mut bytes: &[u8]) -> TestResult {
    let mut commands = Vec::new();
    while !bytes.is_empty() {
        let header = bytes.get(..24).ok_or("Truncated encapsulation header")?;
        let command = u16::from_le_bytes([header[0], header[1]]);
        let size = usize::from(u16::from_le_bytes([header[2], header[3]]));
        let payload = bytes
            .get(24..24 + size)
            .ok_or("Truncated encapsulation payload")?;
        let request = match command {
            0x65 if payload == [1, 0, 0, 0] => Request::Register,
            0x6f if payload.len() == 26
                && payload[..4] == [0; 4]
                && payload[6..]
                    == [
                        2, 0, 0, 0, 0, 0, 0xb2, 0, 10, 0, 3, 2, 0x20, 2, 0x24, 1, 1, 0, 4, 0,
                    ] =>
            {
                Request::PacketSize
            }
            0x6f if payload.len() == 22
                && payload[..4] == [0; 4]
                && payload[6..] == [2, 0, 0, 0, 0, 0, 0xb2, 0, 6, 0, 1, 2, 0x20, 1, 0x24, 1] =>
            {
                Request::Identity
            }
            0x66 if payload.is_empty() => Request::Unregister,
            _ => {
                return Err(format!(
                    "Unexpected request {command:#x}, {} bytes. Header {:02x?}",
                    payload.len(),
                    &payload[..payload.len().min(32)]
                )
                .into())
            }
        };
        commands.push(request);
        bytes = &bytes[24 + size..];
    }
    if !matches!(
        commands.as_slice(),
        [Request::Register, Request::PacketSize, Request::Identity]
            | [
                Request::Register,
                Request::PacketSize,
                Request::Identity,
                Request::Unregister
            ]
    ) {
        return Err("A refusal must not retry, change routes or re-register".into());
    }
    Ok(())
}

#[test]
fn replay_or_fallback_after_identity_rejection_is_not_a_single_direct_request() -> TestResult {
    fn packet(code: u16, payload: &[u8]) -> Vec<u8> {
        let mut header = vec![0; 24];
        header[..2].copy_from_slice(&code.to_le_bytes());
        header[2..4].copy_from_slice(&(payload.len() as u16).to_le_bytes());
        header.extend_from_slice(payload);
        header
    }
    let hello = packet(0x65, &[1, 0, 0, 0]);
    let probe = packet(
        0x6f,
        &[
            0, 0, 0, 0, 5, 0, 2, 0, 0, 0, 0, 0, 0xb2, 0, 10, 0, 3, 2, 0x20, 2, 0x24, 1, 1, 0, 4, 0,
        ],
    );
    let read = packet(
        0x6f,
        &[
            0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0xb2, 0, 6, 0, 1, 2, 0x20, 1, 0x24, 1,
        ],
    );
    let original = [hello.as_slice(), &probe, &read].concat();
    assert!(only_direct_request(&[hello.as_slice(), &read].concat()).is_err());
    only_direct_request(&original)?;
    let retry = [original.as_slice(), &read].concat();
    let error = only_direct_request(&retry).expect_err("A replay advanced the test");
    assert!(error.to_string().contains("must not retry"));
    let mut routed = original;
    routed[hello.len() + probe.len() + 24 + 16] = 0x52;
    assert!(only_direct_request(&routed).is_err());
    Ok(())
}

/// Test owner retains the actual native process until connection teardown is observed.
struct NativePeer {
    child: Child,
    stream: Option<TcpStream>,
    endpoint: SocketAddr,
}
impl NativePeer {
    async fn new(
        binary: &str,
        family: &str,
        route: Option<u8>,
        unsigned: bool,
        packed: bool,
    ) -> TestResult<Self> {
        let bound = TcpListener::bind("127.0.0.1:0")?;
        let port = bound.local_addr()?.port();
        drop(bound);
        let mut command = Command::new(binary);
        command
            .arg(format!("--plc={family}"))
            .arg(format!("--port={port}"));
        if let Some(slot) = route {
            command.arg(format!("--path=1,{slot}"));
        }
        let mut tags = vec![
            "Byte:SINT[1]",
            "Word:INT[1]",
            "Count:DINT[1]",
            "Exact:LINT[1]",
            "Rate:REAL[1]",
            "Precise:LREAL[1]",
            "Switch:BOOL[1]",
            "Text:STRING[1]",
        ];
        if unsigned {
            tags.extend([
                "UnsignedByte:USINT[1]",
                "UnsignedWord:UINT[1]",
                "UnsignedCount:UDINT[1]",
                "UnsignedExact:ULINT[1]",
            ]);
        }
        if packed {
            tags.push("Flags:DWORD[2]");
        }
        for tag in tags {
            command.arg(format!("--tag={tag}"));
        }
        let mut child = command
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let stream = time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(status) = child.try_wait()? {
                    return Err::<_, IoError>(IoError::other(format!(
                        "reference peer exited before listening: {status}"
                    )));
                }
                match TcpStream::connect(("127.0.0.1", port)).await {
                    Ok(stream) => return Ok(stream),
                    Err(_) => time::sleep(Duration::from_millis(10)).await,
                }
            }
        })
        .await??;
        Ok(Self {
            child,
            stream: Some(stream),
            endpoint: SocketAddr::from(([127, 0, 0, 1], port)),
        })
    }
    async fn client(
        &mut self,
        route: Option<u8>,
        mode: MessagingMode,
        profile: ValueCodec,
    ) -> TestResult<EipClient> {
        let stream = match self.stream.take() {
            Some(stream) => stream,
            None => TcpStream::connect(self.endpoint).await?,
        };
        Self::admit(stream, route, mode, profile).await
    }

    async fn admit(
        stream: impl EtherNetIpStream + 'static,
        route: Option<u8>,
        mode: MessagingMode,
        profile: ValueCodec,
    ) -> TestResult<EipClient> {
        let mut client = EipClient::connect_with_stream_policy(
            stream,
            ConnectionPolicy {
                route: route.map(|slot| RoutePath::new().add_slot(slot)),
                messaging_mode: mode,
                value_codec: profile,
                schema_limits: SchemaLimits::default(),
            },
            operation()?,
        )
        .await?;
        client.admit_controller(controller_policy()).await?;
        Ok(client)
    }
    async fn stop(mut self) -> TestResult {
        if let Some(status) = self.child.try_wait()? {
            assert!(status.success());
            return Ok(());
        }
        let id = self
            .child
            .id()
            .ok_or("native server lost process ownership")?;
        assert!(Command::new("kill")
            .args(["-INT", &id.to_string()])
            .status()
            .await?
            .success());
        assert!(time::timeout(Duration::from_secs(3), self.child.wait())
            .await??
            .success());
        Ok(())
    }
}

async fn roundtrip(client: EipClient, tag: &str, value: PlcValue) -> TestResult<EipClient> {
    let storage: &[u16] = match &value {
        PlcValue::Bool(_) => &[0xC1],
        PlcValue::Sint(_) => &[0xC2],
        PlcValue::Int(_) => &[0xC3],
        PlcValue::Dint(_) => &[0xC4],
        PlcValue::Lint(_) => &[0xC5],
        PlcValue::Usint(_) => &[0xC6],
        PlcValue::Uint(_) => &[0xC7],
        PlcValue::Udint(_) => &[0xC8, 0xD3],
        PlcValue::Ulint(_) => &[0xC9],
        PlcValue::Real(_) => &[0xCA],
        PlcValue::Lreal(_) => &[0xCB],
        PlcValue::String(_) => &[0xD0, 0xDA, 0xCE, 0x02A0],
        _ => return Err("unsupported reference scalar".into()),
    };
    let logical = TagPath::parse(tag)?;
    let target = TagSelection::try_from((&logical, AddressKind::Atomic))?;
    let written = WritePlan::prepare(client, &target, value.clone(), operation()?, limits())
        .await?
        .dispatch()
        .await?;
    assert_eq!(written.status.status, 0, "{tag}");
    let mut client = written.client;
    client.set_operation(operation()?)?;
    let mut read = client
        .read_typed_batch(&[ReadTarget {
            tag_name: tag,
            accepted_types: storage,
            value_bytes: 65535,
            text: storage
                .iter()
                .any(|kind| matches!(kind, 0xD0 | 0xDA | 0xCE)),
            binary: false,
        }])
        .await?;
    assert_eq!(read.len(), 1);
    let actual = read.remove(0).value.map_err(|error| error.to_string())?;
    assert_eq!(actual, value, "{tag}");
    Ok(client)
}

#[tokio::test]
#[ignore = "requires pinned counted-string native fixture selected by NG_EIP_REFERENCE_PEER"]
async fn independent_native_scalar_formats_and_direct_refusal_without_replay() -> TestResult {
    let binary = binary_for("counted", "NG_EIP_REFERENCE_PEER")?;
    let mode = MessagingMode::UnconnectedSend;
    let profile = default_codec()?;
    for (family, route) in [
        ("ControlLogix", Some(0)),
        ("Omron", None),
        ("Micro800", None),
    ] {
        let mut peer = NativePeer::new(&binary, family, route, false, false).await?;
        let mut client = peer.client(route, mode, profile).await?;
        if route.is_none() {
            let captured = Arc::new(Mutex::new(Vec::new()));
            let stream = DirectTrace {
                stream: TcpStream::connect(peer.endpoint).await?,
                bytes: Arc::clone(&captured),
            };
            let refusal = NativePeer::admit(stream, None, MessagingMode::DirectCip, profile)
                .await
                .err()
                .ok_or("original direct entry unexpectedly qualified")?;
            let native = refusal
                .downcast_ref::<EtherNetIpError>()
                .ok_or("lost original native direct identity status")?;
            assert!(matches!(
                native,
                EtherNetIpError::RemoteReply(reply) if reply.service == 0x81 && reply.status == 8
            ));
            let requests = Arc::try_unwrap(captured)
                .map_err(|_| "Refused connection still owned")?
                .into_inner()
                .map_err(|_| "Lost request trace")?;
            only_direct_request(&requests)?;
            let unchanged = observe(client, &["Byte"], &[0xC2], operation()?).await?;
            assert_eq!(unchanged.1.len(), 1);
            assert_eq!(
                unchanged.1[0]
                    .value
                    .as_ref()
                    .map_err(|error| error.to_string())?,
                &PlcValue::Sint(0)
            );
            client = unchanged.0;
            eprintln!("native {family} fixture: direct Identity entry refused status=8 before tags; explicit UCMM readback remains zero");
        }
        for (tag, value) in [
            ("Byte", PlcValue::Sint(-123)),
            ("Word", PlcValue::Int(-12345)),
            ("Count", PlcValue::Dint(123456789)),
            ("Exact", PlcValue::Lint(9007199254740993)),
            ("Rate", PlcValue::Real(12.75)),
            ("Precise", PlcValue::Lreal(-123.125)),
            ("Switch", PlcValue::Bool(true)),
        ] {
            client = roundtrip(client, tag, value).await?;
        }
        if family == "ControlLogix" {
            // This original C fixture has no Symbol/Template services. The new
            // contract must reject its unqualified structure before any writer.
            // Positive Logix shape/path/write/readback cases use the separate
            // qualified C# reference with actual Symbol and Template objects.
            let logical = TagPath::parse("Text")?;
            let target = TagSelection::try_from((&logical, AddressKind::Atomic))?;
            let failure = WritePlan::prepare(
                client,
                &target,
                PlcValue::String("native".into()),
                operation()?,
                limits(),
            )
            .await
            .err()
            .ok_or("unqualified Logix structure was written")?;
            assert!(!failure.writer_entered);
            assert!(matches!(
                failure.error,
                EtherNetIpError::Unsupported {
                    api: "prepared structure write",
                    reason: "Counted symbolic model does not admit Logix structure writes"
                }
            ));
            drop(failure);
            peer.stop().await?;
            continue;
        }
        for text in [
            "native caf\u{e9}".into(),
            String::new(),
            "\u{ff}\0Z".into(),
            "x".into(),
            "y".repeat(82),
        ] {
            client = roundtrip(client, "Text", PlcValue::String(text)).await?;
        }
        drop(client);
        peer.stop().await?;
        eprintln!("native scalar format/readback and shrink/empty/octet matrix passed fixture={family}; owner closed");
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires native direct-entry and unsigned CLI adapter selected by NG_EIP_DIRECT_REFERENCE_PEER"]
async fn independent_direct_tag_unsigned_extremes_and_explicit_utf8() -> TestResult {
    let binary = binary_for("direct", "NG_EIP_DIRECT_REFERENCE_PEER")?;
    let mode = MessagingMode::DirectCip;
    let profile = ValueCodec::new(TextEncoding::Utf8, 255)?;
    let mut peer = NativePeer::new(&binary, "ControlLogix", Some(0), true, false).await?;
    let mut client = peer.client(None, mode, profile).await?;
    for (tag, value) in [
        ("UnsignedByte", PlcValue::Usint(u8::MAX)),
        ("UnsignedWord", PlcValue::Uint(u16::MAX)),
        ("UnsignedCount", PlcValue::Udint(u32::MAX)),
        ("UnsignedExact", PlcValue::Ulint(u64::MAX)),
        ("Exact", PlcValue::Lint(i64::MIN)),
    ] {
        client = roundtrip(client, tag, value).await?;
    }
    drop(client);
    peer.stop().await?;
    let mut text_peer = NativePeer::new(&binary, "Omron", None, false, false).await?;
    let client = text_peer.client(None, mode, profile).await?;
    let client = roundtrip(
        client,
        "Text",
        PlcValue::String("UTF8 \u{6d4b}\u{8bd5} \u{e9}".into()),
    )
    .await?;
    drop(client);
    text_peer.stop().await?;
    eprintln!("qualified direct-entry fixture passed unsigned maxima, LINT minimum, and counted STRING explicit UTF-8; owners closed");
    Ok(())
}

#[tokio::test]
#[ignore = "requires native DWORD CLI fixture selected by NG_EIP_PACKED_REFERENCE_PEER"]
async fn independent_packed_bool_read_indices_and_wrong_storage_rejection() -> TestResult {
    let binary = binary_for("packed", "NG_EIP_PACKED_REFERENCE_PEER")?;
    let mode = MessagingMode::DirectCip;
    let profile = default_codec()?;
    let mut peer = NativePeer::new(&binary, "ControlLogix", Some(0), true, true).await?;
    let mut client = peer.client(None, mode, profile).await?;
    let fixture: Value = serde_json::from_str(include_str!(
        "fixtures/native-vectors/pycomm3-packed-seed.json"
    ))?;
    let encoded = fixture["request"]
        .as_str()
        .ok_or("missing independent native seed")?;
    let seed = encoded
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            u8::from_str_radix(std_str::from_utf8(pair)?, 16)
                .map_err(Into::<Box<dyn Error + Send + Sync>>::into)
        })
        .collect::<TestResult<Vec<_>>>()?;
    // Fixture setup uses the independent producer's complete request, outside the gateway API.
    let seeded = time::timeout(Duration::from_secs(3), client.send_cip_request(&seed)).await??;
    assert!(seeded.ends_with(&[0xCD, 0, 0, 0]));
    let read = observe(client, &["Flags[0]", "Flags[1]"], &[0xD3], operation()?).await?;
    assert_eq!(read.1.len(), 2);
    for (index, expected) in [(31, true), (32, true), (63, false)] {
        let logical = TagPathTagPath::parse(&format!("Flags[{index}]"))?;
        let address = TagSelection::try_from((&logical, AddressKind::PackedBoolean))?;
        let word = if index < 32 { &read.1[0] } else { &read.1[1] };
        let value = word.value.as_ref().map_err(|error| error.to_string())?;
        assert_eq!(
            address.project(value, word.wire_type)?.as_ref(),
            &PlcValue::Bool(expected)
        );
    }
    client = read.0;
    let logical = TagPathTagPath::parse("UnsignedCount[0]")?;
    let wrong = TagSelection::try_from((&logical, AddressKind::PackedBoolean))?;
    let failure = match WritePlan::prepare(
        client,
        &wrong,
        PlcValue::Bool(true),
        operation()?,
        limits(),
    )
    .await
    {
        Ok(_) => return Err("UDINT accepted as packed DWORD storage".into()),
        Err(failure) => failure,
    };
    assert!(!failure.writer_entered);
    client = failure
        .client
        .ok_or("known complete profile read lost idle native owner")?;
    let unchanged = observe(client, &["UnsignedCount"], &[0xC8], operation()?).await?;
    assert_eq!(
        unchanged.1[0]
            .value
            .as_ref()
            .map_err(|error| error.to_string())?,
        &PlcValue::Udint(0)
    );
    client = unchanged.0;
    // The unchanged native Message Router does not implement RMW: refusal must not trigger a whole-word rewrite.
    let logical = TagPathTagPath::parse("Flags[32]")?;
    let address = TagSelection::try_from((&logical, AddressKind::PackedBoolean))?;
    let refused = WritePlan::prepare(
        client,
        &address,
        PlcValue::Bool(false),
        operation()?,
        limits(),
    )
    .await
    .err()
    .ok_or("unadmitted counted-profile RMW prepared")?;
    assert!(!refused.writer_entered);
    assert!(matches!(
        refused.error,
        EtherNetIpError::Unsupported {
            api: "prepared RMW",
            reason: "Counted scalar model does not admit Logix RMW"
        }
    ));
    let client = refused
        .client
        .ok_or("known-unsent profile refusal lost its quiescent owner")?;
    let unchanged = observe(client, &["Flags[1]"], &[0xD3], operation()?).await?;
    assert_eq!(
        unchanged.1[0]
            .value
            .as_ref()
            .map_err(|error| error.to_string())?,
        &PlcValue::Udint(1)
    );
    drop(unchanged.0);
    peer.stop().await?;
    eprintln!("native DWORD fixture: packed indices31/32/63 read correctly; UDINT refused before writer; RMW denied by the explicit contract before writer with no whole-word fallback; owner closed");
    Ok(())
}
