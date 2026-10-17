//! Independent native libplctag fixtures. Family flags select data layouts, not hardware qualification.
//! Qualified wire-count and direct-entry changes are pinned separately from the original server.
#[path = "support/native.rs"]
mod native;
use native::{execute_native_control, read_physical};
use rust_ethernet_ip::{
    request::{MessagingMode, RequestOptions},
    scalar::{
        read::types::ReadTypes,
        text::{ScalarProfile, TextEncoding},
        ScalarType,
    },
    EipClient, PlcValue, RoutePath,
};
use std::{
    error::Error,
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    net::TcpStream,
    process::{Child, Command},
};
use tokio_util::sync::CancellationToken;

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

fn options(
    mode: MessagingMode,
    profile: ScalarProfile,
) -> rust_ethernet_ip::Result<RequestOptions> {
    RequestOptions::new(
        Instant::now() + Duration::from_secs(3),
        CancellationToken::new(),
        CancellationToken::new(),
        mode,
        65535,
        profile,
        rust_ethernet_ip::logix::MetadataLimits::default(),
    )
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
        profile: ScalarProfile,
    ) -> TestResult<EipClient> {
        let stream = match self.stream.take() {
            Some(stream) => stream,
            None => TcpStream::connect(self.endpoint).await?,
        };
        Ok(EipClient::connect_with_stream(
            stream,
            route.map(|slot| RoutePath::new().add_slot(slot)),
            native::controller_contract(
                rust_ethernet_ip::controller::ControllerProfile::CountedScalar,
            )?,
            options(mode, profile)?,
        )
        .await?)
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

async fn roundtrip(
    client: EipClient,
    tag: &str,
    value: PlcValue,
    mode: MessagingMode,
    profile: ScalarProfile,
) -> TestResult<EipClient> {
    let storage: ReadTypes = match &value {
        PlcValue::Bool(_) => ScalarType::Bool.into(),
        PlcValue::Sint(_) => ScalarType::Sint.into(),
        PlcValue::Int(_) => ScalarType::Int.into(),
        PlcValue::Dint(_) => ScalarType::Dint.into(),
        PlcValue::Lint(_) => ScalarType::Lint.into(),
        PlcValue::Usint(_) => ScalarType::Usint.into(),
        PlcValue::Uint(_) => ScalarType::Uint.into(),
        PlcValue::Udint(_) => {
            ReadTypes::from(ScalarType::Udint) | ReadTypes::from(ScalarType::Dword)
        }
        PlcValue::Ulint(_) => ScalarType::Ulint.into(),
        PlcValue::Real(_) => ScalarType::Real.into(),
        PlcValue::Lreal(_) => ScalarType::Lreal.into(),
        PlcValue::String(_) => {
            ReadTypes::from(ScalarType::String)
                | ReadTypes::from(ScalarType::ShortString)
                | ReadTypes::from(ScalarType::AbbreviatedStructure)
        }
        _ => return Err("unsupported reference scalar".into()),
    };
    let written =
        execute_native_control(client, tag, value.clone(), options(mode, profile)?).await?;
    assert_eq!(written.status.general_status, 0, "{tag}");
    let read = read_physical(written.client, &[tag], storage, options(mode, profile)?).await?;
    assert_eq!(read.values.len(), 1);
    let actual = read
        .values
        .into_iter()
        .next()
        .ok_or("missing native scalar")?
        .value
        .map_err(|error| error.to_string())?;
    assert_eq!(actual, value, "{tag}");
    Ok(read.client)
}

#[tokio::test]
#[ignore = "requires pinned counted-string native fixture selected by NG_EIP_REFERENCE_PEER"]
async fn independent_native_scalar_formats_and_direct_refusal_without_replay() -> TestResult {
    let binary = std::env::var("NG_EIP_REFERENCE_PEER")?;
    let mode = MessagingMode::UnconnectedSend;
    let profile = ScalarProfile::default();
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
                rust_ethernet_ip::error::EtherNetIpError::ServiceRejected {
                    service: 0x81,
                    general_status: 8,
                    ..
                }
            ));
            let unchanged = read_physical(
                client,
                &["Byte"],
                ScalarType::Sint.into(),
                options(mode, profile)?,
            )
            .await?;
            assert_eq!(unchanged.values.len(), 1);
            assert_eq!(
                unchanged.values[0]
                    .value
                    .as_ref()
                    .map_err(|error| error.to_string())?,
                &PlcValue::Sint(0)
            );
            client = unchanged.client;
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
            client = roundtrip(client, tag, value, mode, profile).await?;
        }
        if family == "ControlLogix" {
            // This original C fixture has no Symbol/Template services. The new
            // contract must reject its unqualified structure before any writer.
            // Positive Logix shape/path/write/readback cases use the separate
            // qualified C# reference with actual Symbol and Template objects.
            let failure = execute_native_control(
                client,
                "Text",
                PlcValue::String("native".into()),
                options(mode, profile)?,
            )
            .await
            .err()
            .ok_or("unqualified Logix structure was written")?;
            assert_eq!(
                failure.stage,
                rust_ethernet_ip::control::FailureStage::BeforeWriter
            );
            assert!(matches!(
                failure.error,
                rust_ethernet_ip::error::EtherNetIpError::ControllerContract { .. }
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
            client = roundtrip(client, "Text", PlcValue::String(text), mode, profile).await?;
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
    let profile = ScalarProfile::new(TextEncoding::Utf8, 255)?;
    let mut peer = NativePeer::new(&binary, "ControlLogix", Some(0), true, false).await?;
    let mut client = peer.client(None, mode, profile).await?;
    for (tag, value) in [
        ("UnsignedByte", PlcValue::Usint(u8::MAX)),
        ("UnsignedWord", PlcValue::Uint(u16::MAX)),
        ("UnsignedCount", PlcValue::Udint(u32::MAX)),
        ("UnsignedExact", PlcValue::Ulint(u64::MAX)),
        ("Exact", PlcValue::Lint(i64::MIN)),
    ] {
        client = roundtrip(client, tag, value, mode, profile).await?;
    }
    drop(client);
    peer.stop().await?;
    let mut text_peer = NativePeer::new(&binary, "Omron", None, false, false).await?;
    let client = text_peer.client(None, mode, profile).await?;
    let client = roundtrip(
        client,
        "Text",
        PlcValue::String("UTF8 \u{6d4b}\u{8bd5} \u{e9}".into()),
        mode,
        profile,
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
    let profile = ScalarProfile::default();
    let mut peer = NativePeer::new(&binary, "ControlLogix", Some(0), true, true).await?;
    let mut client = peer.client(None, mode, profile).await?;
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../third-party/rust-ethernet-ip/tests/fixtures/pycomm3-packed-seed.json"
    ))?;
    let encoded = fixture["request"]
        .as_str()
        .ok_or("missing independent native seed")?;
    let seed = encoded
        .as_bytes()
        .chunks_exact(2)
        .map(|pair| {
            u8::from_str_radix(std::str::from_utf8(pair)?, 16)
                .map_err(Into::<Box<dyn Error + Send + Sync>>::into)
        })
        .collect::<TestResult<Vec<_>>>()?;
    // Fixture setup uses the independent producer's complete request, outside the gateway API.
    let seeded =
        tokio::time::timeout(Duration::from_secs(3), client.send_cip_request(&seed)).await??;
    assert!(seeded.ends_with(&[0xCD, 0, 0, 0]));
    let read = read_physical(
        client,
        &["Flags[0]", "Flags[1]"],
        ScalarType::Dword.into(),
        options(mode, profile)?,
    )
    .await?;
    assert_eq!(read.values.len(), 2);
    for (index, expected) in [(31, true), (32, true), (63, false)] {
        let logical = rust_ethernet_ip::tag_path::TagPath::parse(&format!("Flags[{index}]"))?;
        let address = rust_ethernet_ip::scalar::ScalarAddress::try_from((
            &logical,
            rust_ethernet_ip::scalar::AddressKind::PackedBooleanElement,
        ))?;
        let word = if index < 32 {
            &read.values[0]
        } else {
            &read.values[1]
        };
        let value = word.value.as_ref().map_err(|error| error.to_string())?;
        assert_eq!(
            address.project(value, word.source_type)?.as_ref(),
            &PlcValue::Bool(expected)
        );
    }
    client = read.client;
    let logical = rust_ethernet_ip::tag_path::TagPath::parse("UnsignedCount[0]")?;
    let wrong = rust_ethernet_ip::scalar::ScalarAddress::try_from((
        &logical,
        rust_ethernet_ip::scalar::AddressKind::PackedBooleanElement,
    ))?;
    let failure = match rust_ethernet_ip::control::PreparedWrite::new(
        client,
        &wrong,
        PlcValue::Bool(true),
        options(mode, profile)?,
    )
    .await
    {
        Ok(_) => return Err("UDINT accepted as packed DWORD storage".into()),
        Err(failure) => failure,
    };
    assert_eq!(
        failure.stage,
        rust_ethernet_ip::control::FailureStage::BeforeWriter
    );
    client = failure
        .client
        .ok_or("known complete profile read lost idle native owner")?;
    let unchanged = read_physical(
        client,
        &["UnsignedCount"],
        ScalarType::Udint.into(),
        options(mode, profile)?,
    )
    .await?;
    assert_eq!(
        unchanged.values[0]
            .value
            .as_ref()
            .map_err(|error| error.to_string())?,
        &PlcValue::Udint(0)
    );
    client = unchanged.client;
    // The unchanged native Message Router does not implement RMW: refusal must not trigger a whole-word rewrite.
    let logical = rust_ethernet_ip::tag_path::TagPath::parse("Flags[32]")?;
    let address = rust_ethernet_ip::scalar::ScalarAddress::try_from((
        &logical,
        rust_ethernet_ip::scalar::AddressKind::PackedBooleanElement,
    ))?;
    let refused = rust_ethernet_ip::control::PreparedWrite::new(
        client,
        &address,
        PlcValue::Bool(false),
        options(mode, profile)?,
    )
    .await
    .err()
    .ok_or("unadmitted counted-profile RMW prepared")?;
    assert_eq!(
        refused.stage,
        rust_ethernet_ip::control::FailureStage::BeforeWriter
    );
    assert!(matches!(
        refused.error,
        rust_ethernet_ip::error::EtherNetIpError::ControllerContract { .. }
    ));
    let client = refused
        .client
        .ok_or("known-unsent profile refusal lost its quiescent owner")?;
    let unchanged = read_physical(
        client,
        &["Flags[1]"],
        ScalarType::Dword.into(),
        options(mode, profile)?,
    )
    .await?;
    assert_eq!(
        unchanged.values[0]
            .value
            .as_ref()
            .map_err(|error| error.to_string())?,
        &PlcValue::Udint(1)
    );
    drop(unchanged.client);
    peer.stop().await?;
    eprintln!("native DWORD fixture: packed indices31/32/63 read correctly; UDINT refused before writer; RMW denied by the explicit contract before writer with no whole-word fallback; owner closed");
    Ok(())
}
