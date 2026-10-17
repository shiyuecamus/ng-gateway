//! Actual driver against a separately built Snap7 server, not a driver roundtrip.

use super::{Connection, ConnectionConfig};
use ng_proto_s7::{address::Address, planner::ReadStatus, scalar::ReturnCode, value::Value};
use std::{
    error::Error,
    io::{BufRead, BufReader, Read},
    net::TcpListener,
    process::{Child, Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

/// Own this fixture's exact process/container; unrelated services are never touched.
struct Peer {
    child: Child,
    port: u16,
    stdout: BufReader<std::process::ChildStdout>,
    stopped: bool,
}

impl Peer {
    fn start() -> Result<Self, Box<dyn Error + Send + Sync>> {
        let executable = std::env::var("NG_S7_REFERENCE_PEER")?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        drop(listener);
        let mut child = Command::new(executable)
            .arg(port.to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let mut stdout = BufReader::new(child.stdout.take().ok_or("missing peer output")?);
        let mut ready = String::new();
        stdout.read_line(&mut ready)?;
        if ready.trim() != format!("READY {port}") {
            return Err(format!("peer failed to start: {ready}").into());
        }
        Ok(Self {
            child,
            port,
            stdout,
            stopped: false,
        })
    }

    fn stop(&mut self) -> Result<String, Box<dyn Error + Send + Sync>> {
        let signal = if cfg!(target_os = "linux") {
            Command::new("kill")
                .args(["-TERM", &self.child.id().to_string()])
                .status()?
        } else {
            Command::new("docker")
                .args([
                    "stop",
                    "--time",
                    "5",
                    &format!("ng-s7-d2-peer-{}", self.port),
                ])
                .stdout(Stdio::null())
                .status()?
        };
        if !signal.success() {
            return Err("peer shutdown signal failed".into());
        }
        let status = self.child.wait()?;
        self.stopped = true;
        if !status.success() {
            return Err(format!("peer failed owned shutdown: {status}").into());
        }
        let mut output = String::new();
        self.stdout.read_to_string(&mut output)?;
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
#[ignore = "requires NG_S7_REFERENCE_PEER pointing at a freshly built independent Snap7 peer"]
async fn snap7_real_collection_and_actions_preserve_native_memory_and_rejection() -> TestResult {
    let mut peer = Peer::start()?;
    let stream = TcpStream::connect(("127.0.0.1", peer.port)).await?;
    let config = Arc::new(ConnectionConfig {
        preferred_pdu_size: Some(240),
        tsap_dst: 0x0301,
        ..ConnectionConfig::default()
    });
    let (session, owner) = Connection::with_stream(config, stream);
    let owner = owner.spawn();
    let ready = tokio::time::timeout(Duration::from_secs(5), session.wait_for_active()).await?;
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
    let results = session
        .read_addresses_typed(
            &references,
            Instant::now() + Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await?;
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
        crate::control::outcome(report)?,
        ng_gateway_sdk::control::ControlOutcome::ServiceAccepted { .. }
    ));
    let updated = session
        .read_addresses_typed(
            &[&addresses[0], &addresses[2]],
            Instant::now() + Duration::from_secs(3),
            CancellationToken::new(),
        )
        .await?;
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
        crate::control::outcome(rejected)?,
        ng_gateway_sdk::control::ControlOutcome::ProtocolRejected { .. }
    ));
    session.shutdown().await;
    tokio::time::timeout(Duration::from_secs(3), owner).await??;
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
