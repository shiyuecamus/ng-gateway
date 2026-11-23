//! Independent native libplctag fixtures. Family flags select data layouts, not hardware qualification.
//! Qualified wire-count and direct-entry changes are pinned separately from the original server.
use futures::future::BoxFuture;
use rust_ethernet_ip::{
    client::{
        controller::{ControllerPolicy, SymbolicModel},
        operation::{IoAuthority, Operation},
        schema::SchemaLimits,
        selection::{AddressKind, TagSelection},
        write::{WriteLimits, WritePlan},
        ConnectionPolicy, MessagingMode, ReadTarget,
    },
    EipClient, PlcValue, RoutePath,
};
use rust_ethernet_ip_protocol::{
    cip::ControllerIdentity,
    values::{TextEncoding, ValueCodec},
};
use std::{
    error::Error,
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    net::TcpStream,
    process::{Child, Command},
};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

struct ReferenceAuthority;
impl IoAuthority for ReferenceAuthority {
    fn check(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn cancelled(&self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::pending())
    }
}
fn operation() -> rust_ethernet_ip::Result<Operation> {
    Operation::new(
        Instant::now() + Duration::from_secs(3),
        65535,
        Arc::new(ReferenceAuthority),
    )
}
fn default_codec() -> rust_ethernet_ip_protocol::Result<ValueCodec> {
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
) -> TestResult<(EipClient, Vec<rust_ethernet_ip::client::ReadObservation>)> {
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

/// Test owner retains the actual native process until connection teardown is observed.
struct NativePeer {
    child: Child,
    stream: Option<TcpStream>,
    endpoint: std::net::SocketAddr,
}
impl NativePeer {
    async fn new(
        binary: &str,
        family: &str,
        route: Option<u8>,
        unsigned: bool,
        packed: bool,
    ) -> TestResult<Self> {
        let bound = std::net::TcpListener::bind("127.0.0.1:0")?;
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
        let stream = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(status) = child.try_wait()? {
                    return Err::<_, std::io::Error>(std::io::Error::other(format!(
                        "reference peer exited before listening: {status}"
                    )));
                }
                match TcpStream::connect(("127.0.0.1", port)).await {
                    Ok(stream) => return Ok(stream),
                    Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            }
        })
        .await??;
        Ok(Self {
            child,
            stream: Some(stream),
            endpoint: std::net::SocketAddr::from(([127, 0, 0, 1], port)),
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
        assert!(
            tokio::time::timeout(Duration::from_secs(3), self.child.wait())
                .await??
                .success()
        );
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
    let logical = rust_ethernet_ip::TagPath::parse(tag)?;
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
    let binary = std::env::var("NG_EIP_REFERENCE_PEER")?;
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
            let refusal = peer
                .client(None, MessagingMode::DirectCip, profile)
                .await
                .err()
                .ok_or("original direct entry unexpectedly qualified")?;
            let native = refusal
                .downcast_ref::<rust_ethernet_ip::error::EtherNetIpError>()
                .ok_or("lost original native direct identity status")?;
            assert!(matches!(
                native,
                rust_ethernet_ip::error::EtherNetIpError::RemoteReply(reply) if reply.service == 0x81 && reply.status == 8
            ));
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
            let logical = rust_ethernet_ip::TagPath::parse("Text")?;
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
                rust_ethernet_ip::error::EtherNetIpError::Unsupported {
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
    let binary = std::env::var("NG_EIP_DIRECT_REFERENCE_PEER")?;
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
    let binary = std::env::var("NG_EIP_PACKED_REFERENCE_PEER")?;
    let mode = MessagingMode::DirectCip;
    let profile = default_codec()?;
    let mut peer = NativePeer::new(&binary, "ControlLogix", Some(0), true, true).await?;
    let mut client = peer.client(None, mode, profile).await?;
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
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
            u8::from_str_radix(std::str::from_utf8(pair)?, 16)
                .map_err(Into::<Box<dyn Error + Send + Sync>>::into)
        })
        .collect::<TestResult<Vec<_>>>()?;
    // Fixture setup uses the independent producer's complete request, outside the gateway API.
    let seeded =
        tokio::time::timeout(Duration::from_secs(3), client.send_cip_request(&seed)).await??;
    assert!(seeded.ends_with(&[0xCD, 0, 0, 0]));
    let read = observe(client, &["Flags[0]", "Flags[1]"], &[0xD3], operation()?).await?;
    assert_eq!(read.1.len(), 2);
    for (index, expected) in [(31, true), (32, true), (63, false)] {
        let logical = rust_ethernet_ip::tag_path::TagPath::parse(&format!("Flags[{index}]"))?;
        let address = TagSelection::try_from((&logical, AddressKind::PackedBoolean))?;
        let word = if index < 32 { &read.1[0] } else { &read.1[1] };
        let value = word.value.as_ref().map_err(|error| error.to_string())?;
        assert_eq!(
            address.project(value, word.wire_type)?.as_ref(),
            &PlcValue::Bool(expected)
        );
    }
    client = read.0;
    let logical = rust_ethernet_ip::tag_path::TagPath::parse("UnsignedCount[0]")?;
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
    let logical = rust_ethernet_ip::tag_path::TagPath::parse("Flags[32]")?;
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
        rust_ethernet_ip::error::EtherNetIpError::Unsupported {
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
