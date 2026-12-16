//! Actual driver against a separately built Snap7 server, not a driver roundtrip.

use super::{Connection, ConnectionConfig};
use crate::control;
use ng_gateway_sdk::control::ControlOutcome;
use ng_proto_s7::{address::Address, planner::ReadStatus, scalar::ReturnCode, value::Value};
use std::{
    env::{self, VarError},
    error::Error,
    io::{BufRead, BufReader, Read, Write},
    net::{IpAddr, Ipv4Addr, TcpListener},
    process::{Child, ChildStdout, Command, Stdio},
    ptr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{net::TcpStream, time};
use tokio_util::sync::CancellationToken;
use tracing::{subscriber, Level};

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

/// Own this fixture's exact process/container; unrelated services are never touched.
struct Peer {
    child: Child,
    port: u16,
    host: IpAddr,
    stdout: BufReader<ChildStdout>,
    stopped: bool,
}

impl Peer {
    fn start() -> Result<Self, Box<dyn Error + Send + Sync>> {
        let executable = env::var("NG_S7_REFERENCE_PEER")?;
        let host = match env::var("NG_S7_PEER_HOST") {
            Ok(host) => host.parse()?,
            Err(VarError::NotPresent) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            Err(error) => return Err(error.into()),
        };
        if host != IpAddr::V4(Ipv4Addr::LOCALHOST) {
            return Err("The owned Snap7 peer only listens on IPv4 loopback".into());
        }
        let listener = TcpListener::bind((host, 0))?;
        let port = listener.local_addr()?.port();
        drop(listener);
        let mut child = Command::new(executable)
            .arg(port.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let mut stdout = BufReader::new(child.stdout.take().ok_or("missing peer output")?);
        let mut identity = String::new();
        stdout.read_line(&mut identity)?;
        if !identity.starts_with("NATIVE_IDENTITY ") {
            return Err(format!("missing independent Snap7 identity: {identity}").into());
        }
        print!("{identity}");
        let mut ready = String::new();
        stdout.read_line(&mut ready)?;
        if ready.trim() != format!("READY {port}") {
            return Err(format!("peer failed to start: {ready}").into());
        }
        Ok(Self {
            child,
            port,
            host,
            stdout,
            stopped: false,
        })
    }

    fn stop(&mut self) -> Result<String, Box<dyn Error + Send + Sync>> {
        self.child
            .stdin
            .take()
            .ok_or("missing Snap7 supervisor input")?
            .write_all(b"stop\n")?;
        let mut output = String::new();
        self.stdout.read_to_string(&mut output)?;
        let status = self.child.wait()?;
        self.stopped = true;
        if !status.success() {
            return Err(format!("peer failed owned shutdown: {status}").into());
        }
        if let Some(terminal) = output
            .lines()
            .find(|line| line.starts_with("NATIVE_TERMINAL "))
        {
            println!("{terminal}");
        } else {
            return Err("missing independent Snap7 terminal observation".into());
        }
        Ok(output)
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        if !self.stopped {
            if let Err(error) = self.stop() {
                eprintln!("S7 reference cleanup failed: {error}");
            }
        }
    }
}

/// Requires the SHA-pinned independently compiled peer and fails if it is absent.
#[tokio::test]
#[ignore = "requires NG_S7_REFERENCE_PEER pointing at a supervised independent Snap7 peer"]
async fn snap7_real_collection_and_actions_preserve_native_memory_and_rejection() -> TestResult {
    let diagnostics = tracing_subscriber::fmt()
        .with_test_writer()
        .with_max_level(Level::WARN);
    let _diagnostics = subscriber::set_default(diagnostics.finish());
    let mut peer = Peer::start()?;
    let stream = TcpStream::connect((peer.host, peer.port)).await?;
    let config = Arc::new(ConnectionConfig {
        preferred_pdu_size: Some(240),
        preferred_amq_caller: Some(2),
        tsap_dst: 0x0301,
        // The pinned ResourceLess Snap7 fixture supports one item per request.
        maximum_items_per_request: 1,
        ..ConnectionConfig::default()
    });
    let (session, owner) = Connection::with_stream(config, stream);
    let owner = owner.spawn();
    let ready = time::timeout(Duration::from_secs(5), session.wait_for_active()).await?;
    if !ready {
        return Err("real Snap7 association did not become active".into());
    }
    let addresses: Vec<Address> = [
        "DB1.DBW0",
        "DB1.REAL4",
        "DB1.DBX8.3",
        "DB1.DATETIME16",
        "DB1.DTL32",
        "DB1.STRING64",
        "DB1.WSTRING512",
        "DB99.DBW0",
    ]
    .into_iter()
    .map(str::parse)
    .collect::<Result<_, _>>()?;
    let references: Vec<_> = addresses.iter().collect();
    let observed = session
        .read_addresses_typed(
            &references,
            Instant::now() + Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await?;
    let results: Vec<_> = observed.iter().collect();
    assert_eq!(results.len(), addresses.len());
    assert_eq!(results[0].item.value, Some(Value::Word(0x1234)));
    assert_eq!(results[1].item.value, Some(Value::Real(12.5)));
    assert_eq!(results[2].item.value, Some(Value::Bit(true)));
    assert!(matches!(results[3].item.value, Some(Value::DateTime(_))));
    assert!(
        matches!(results[4].item.value, Some(Value::DateTimeLong(value)) if value.and_utc().timestamp_subsec_nanos() == 123_456_789)
    );
    assert_eq!(results[5].item.value, Some(Value::String("abc".into())));
    assert_eq!(results[6].item.value, Some(Value::WString("😀".into())));
    assert!(matches!(
        results[7].item.status,
        ReadStatus::Peer(
            ReturnCode::ObjectNotAvailable
                | ReturnCode::AddressOutOfRange
                | ReturnCode::ObjectDoesNotExist
        )
    ));
    assert!(results[7].item.value.is_none());
    let aliases = session
        .read_addresses_typed(
            &[&addresses[0]; 21],
            Instant::now() + Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await?;
    let first = aliases
        .iter()
        .next()
        .ok_or("missing Snap7 alias observation")?;
    assert_eq!(aliases.iter().len(), 21);
    assert_eq!(first.item.value, Some(Value::Word(0x1234)));
    assert!(first.received_at.is_some());
    assert!(aliases.iter().all(|alias| ptr::eq(first, alias)));
    let writes = session.prepare_write_addresses_typed(&[
        (&addresses[0], Value::Word(0xabcd)),
        (&addresses[2], Value::Bit(false)),
    ])?;
    let report = session
        .send_prepared_writes(
            writes,
            Instant::now() + Duration::from_secs(3),
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(
        control::outcome(report)?,
        ControlOutcome::ServiceAccepted { .. }
    ));
    let readback = session
        .read_addresses_typed(
            &[&addresses[0], &addresses[2]],
            Instant::now() + Duration::from_secs(3),
            CancellationToken::new(),
        )
        .await?;
    let updated: Vec<_> = readback.iter().collect();
    assert_eq!(updated[0].item.value, Some(Value::Word(0xabcd)));
    assert_eq!(updated[1].item.value, Some(Value::Bit(false)));
    let rejected = session.prepare_write_addresses_typed(&[(&addresses[7], Value::Word(1))])?;
    let rejected = session
        .send_prepared_writes(
            rejected,
            Instant::now() + Duration::from_secs(3),
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(
        control::outcome(rejected)?,
        ControlOutcome::ProtocolRejected { .. }
    ));
    session.shutdown().await;
    time::timeout(Duration::from_secs(3), owner).await??;
    let output = peer.stop()?;
    let final_memory = output
        .lines()
        .find_map(|line| line.strip_prefix("FINAL "))
        .ok_or("missing independent final memory")?;
    assert_eq!(&final_memory[..4], "abcd");
    assert_eq!(&final_memory[16..18], "00");
    println!("Independent Snap7 collection, split STRING/WSTRING, native writes, rejection, readback and owner shutdown PASS");
    Ok(())
}
