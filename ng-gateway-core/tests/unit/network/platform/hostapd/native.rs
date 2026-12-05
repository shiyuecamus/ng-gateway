//! Actual Linux datagrams and an independent software peer exercise ownership without a radio.

use super::Client;
use futures::task::AtomicWaker;
use ng_gateway_domain::{
    error::{network::NetworkAdmissionError, NGError},
    settings::NetworkStatusSettings,
    web::input::{RequestInput, RequestOrigin},
};
use ng_gateway_runtime::{
    admission::{
        blocking::BlockingWork,
        future::AdmittedFuture,
        output::{Output, OutputOwner},
        ByteBudget, ByteLease,
    },
    allocation::Shared,
};
use serde_json::Value;
use std::{
    error::Error as StdError,
    fs,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    task::Context,
    time::{Duration, Instant},
};
use tempfile::{Builder as TempDirBuilder, TempDir};
use tokio::time;

/// The genuine test input has one original arrival, data domain and cancellation wake.
#[derive(Debug)]
struct Gate {
    /// The process domain is reused for recovery rather than replaced by a new numeric quota.
    original: ByteBudget,
    /// The operation must account for time spent before the native query starts.
    arrival: Instant,
    /// Cancellation is observed by the actual native socket wait.
    stopped: AtomicBool,
    /// One actual query waiter registers here.
    wake: AtomicWaker,
}

/// The test uses real public ownership contracts, independently of HTTP transport.
#[derive(Debug)]
struct Origin(Arc<Gate>);
impl RequestOrigin for Origin {
    fn allocation_budget(&self) -> &ByteBudget {
        &self.0.original
    }
    fn received_at(&self) -> Instant {
        self.0.arrival
    }
    fn deadline(&self) -> Option<Instant> {
        None
    }
    fn check(&self) -> StdResult<()> {
        if self.0.stopped.load(Ordering::Acquire) {
            Err(StdErrorKind::ConnectionAborted.into())
        } else {
            Ok(())
        }
    }
    fn output_owner(&self) -> StdResult<Output> {
        Output::new(Self(Arc::clone(&self.0)))
    }
}
impl OutputOwner for Origin {
    fn check_output(&self) -> StdResult<()> {
        self.check()
    }
    fn poll_output(&self, context: &mut Context<'_>) -> StdResult<()> {
        self.0.wake.register(context.waker());
        self.check()
    }
    fn allocation_budget(&self) -> &ByteBudget {
        &self.0.original
    }
    fn spawn_blocking(&self, _: BlockingWork) -> StdResult<AdmittedFuture<'static, StdResult<()>>> {
        Err(StdErrorKind::Unsupported.into())
    }
    fn cancel_output(&self) {
        self.0.stopped.store(true, Ordering::Release);
        self.0.wake.wake();
    }
}

/// Keep the exact original test domain alive through each real reply and final receiver drop.
fn input(original: &ByteBudget, arrival: Instant) -> StdResult<(RequestInput<()>, Arc<Gate>)> {
    let gate = Arc::new(Gate {
        original: original.clone(),
        arrival,
        stopped: AtomicBool::new(false),
        wake: AtomicWaker::new(),
    });
    let origin = Shared::try_new(original, || Origin(Arc::clone(&gate)))?;
    let origin = Shared::map(origin, |origin| origin as &dyn RequestOrigin);
    let input = RequestInput::new(origin, || Ok(((), ByteLease::new(original.clone()))))?;
    Ok((input, gate))
}

/// An owned Python peer speaks the documented native commands over real Linux Unix datagrams.
struct Peer {
    /// Only this private directory and its server socket belong to this fixture.
    directory: TempDir,
    /// The exact child is killed/waited before fixture storage can be retired.
    child: Child,
}

impl Peer {
    /// Readiness is written by the bound peer; a local file's existence alone is never completion.
    async fn start(mode: &str, stations: u32, payload: usize) -> Result<Self, Box<dyn StdError>> {
        let directory = TempDirBuilder::new()
            .prefix("ng-hostapd-owner-")
            .tempdir()?;
        let code = r#"
import errno,json,pathlib,socket,sys,time
root=pathlib.Path(sys.argv[1]);mode=sys.argv[2];stations=int(sys.argv[3]);payload=int(sys.argv[4])
server=socket.socket(socket.AF_UNIX,socket.SOCK_DGRAM);server.bind(str(root/'wlan0'));server.settimeout(.05)
(root/'ready').write_text('ready')
requests=[];previous=None;index=0;address=None
while True:
 try:command,address=server.recvfrom(128)
 except socket.timeout:
  if address is not None and (root/'release').exists():break
  continue
 requests.append(command.decode('ascii'))
 (root/'entered').write_text('entered')
 assert command == (b'STA-FIRST' if previous is None else b'STA-NEXT '+previous),(command,previous)
 if mode in ['timeout','partial_timeout'] and (mode=='timeout' or index==1):break
 if mode=='oversize':server.sendto(b'x'*payload,address);break
 if mode=='malformed':server.sendto(b'not-a-station\n',address);break
 if mode=='cycle' and previous is not None:server.sendto(previous+b'\nsignal=-20\n',address);break
 if index>=stations:server.sendto(b'FAIL\n',address);break
 if mode=='slow':time.sleep(.03)
 digits=f'{index:010x}';mac=('02:'+':'.join(digits[i:i+2] for i in range(0,10,2))).encode()
 try:server.sendto(mac+b'\nsignal=-20\n',address)
 except OSError as error:
  if mode!='slow' or error.errno not in [errno.ECONNREFUSED,errno.ENOENT]:raise
  (root/'peer-result.json').write_text(json.dumps({'requests':requests,'stations_sent':index,'abstract_address':address.hex(),'client_address_retired':True}))
  sys.exit(0)
 previous=mac;index+=1
while not (root/'release').exists():time.sleep(.005)
retired=False
try:server.sendto(b'X',address)
except OSError as error:
 assert error.errno in [errno.ECONNREFUSED,errno.ENOENT],error
 retired=True
assert retired,'client abstract address survived its query'
(root/'peer-result.json').write_text(json.dumps({'requests':requests,'stations_sent':index,'abstract_address':address.hex(),'client_address_retired':retired}))
"#;
        let child = Command::new("python3")
            .args(["-c", code])
            .arg(directory.path())
            .arg(mode)
            .arg(stations.to_string())
            .arg(payload.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()?;
        let mut peer = Self { directory, child };
        let deadline = Instant::now() + Duration::from_secs(3);
        while !peer.directory.path().join("ready").exists() {
            if let Some(status) = peer.child.try_wait()? {
                return Err(format!("native peer exited before bind: {status}").into());
            }
            if Instant::now() >= deadline {
                return Err("peer bind deadline".into());
            }
            time::sleep(Duration::from_millis(5)).await;
        }
        Ok(peer)
    }

    /// The concrete bound directory is the only injected production OS boundary.
    fn path(&self) -> Result<&str, Box<dyn StdError>> {
        self.directory
            .path()
            .to_str()
            .ok_or_else(|| "peer path is not UTF-8".into())
    }

    /// Wait for this live peer's actual first command before revoking the original input.
    async fn entered(&self) -> Result<(), Box<dyn StdError>> {
        time::timeout(Duration::from_secs(3), async {
            while !self.directory.path().join("entered").exists() {
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        Ok(())
    }

    /// Independent sendto after query completion proves automatic abstract-address retirement.
    async fn finish(&mut self) -> Result<Value, Box<dyn StdError>> {
        fs::write(self.directory.path().join("release"), b"release")?;
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(status) = self.child.try_wait()? {
                assert!(status.success(), "native peer retirement failed: {status}");
                break;
            }
            if Instant::now() >= deadline {
                return Err("peer retirement deadline".into());
            }
            time::sleep(Duration::from_millis(5)).await;
        }
        Ok(serde_json::from_slice(&fs::read(
            self.directory.path().join("peer-result.json"),
        )?)?)
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        match self.child.try_wait() {
            Ok(Some(_)) => {}
            Ok(None) => {
                if let Err(error) = self.child.kill() {
                    eprintln!("native peer kill failed: {error}");
                }
                if let Err(error) = self.child.wait() {
                    eprintln!("native peer actual wait failed: {error}");
                }
            }
            Err(error) => {
                eprintln!("native peer observation failed: {error}");
                if let Err(kill) = self.child.kill() {
                    eprintln!("native peer termination after failed observation: {kill}");
                }
                if let Err(wait) = self.child.wait() {
                    eprintln!("native peer actual wait after failed observation: {wait}");
                }
            }
        }
    }
}

/// A real independent peer returns all 300 stations, then confirms the client address vanished.
#[tokio::test]
async fn native_enumeration_counts_past_255_and_retires_exact_abstract_address(
) -> Result<(), Box<dyn StdError>> {
    let mut peer = Peer::start("normal", 300, 0).await?;
    let original = ByteBudget::try_new(256 * 1024)?;
    let (context, _gate) = input(&original, Instant::now())?;
    let baseline = original.used_bytes();
    let settings = NetworkStatusSettings {
        timeout_ms: 5000,
        max_response_bytes: 64,
    };
    assert_eq!(
        Client::read_in(&context, "wlan0", settings, peer.path()?).await?,
        Some(300)
    );
    assert_eq!(original.used_bytes(), baseline);
    let result = peer.finish().await?;
    assert_eq!(
        result["requests"]
            .as_array()
            .ok_or("peer request list")?
            .len(),
        301
    );
    assert_eq!(result["client_address_retired"], true);
    Ok(())
}

/// Malformed/repeated/oversized replies never become partial success and always close the socket.
#[tokio::test]
async fn native_bad_replies_refuse_partial_counts_and_retire_on_every_return(
) -> Result<(), Box<dyn StdError>> {
    for mode in ["malformed", "cycle", "oversize"] {
        let mut peer = Peer::start(mode, 300, 1000).await?;
        let original = ByteBudget::try_new(256 * 1024)?;
        let (context, _gate) = input(&original, Instant::now())?;
        let baseline = original.used_bytes();
        let result = Client::read_in(
            &context,
            "wlan0",
            NetworkStatusSettings {
                timeout_ms: 5000,
                max_response_bytes: 64,
            },
            peer.path()?,
        )
        .await;
        if mode == "oversize" {
            assert!(matches!(
                result,
                Err(NGError::NetworkAdmission(NetworkAdmissionError::Capacity(
                    _
                )))
            ));
        } else {
            assert_eq!(result?, None);
        }
        assert_eq!(original.used_bytes(), baseline);
        assert_eq!(peer.finish().await?["client_address_retired"], true);
    }
    Ok(())
}

/// One original deadline spans all replies; neither a late end nor one partial station is success.
#[tokio::test]
async fn native_total_deadline_and_partial_timeout_do_not_renew_per_station(
) -> Result<(), Box<dyn StdError>> {
    for mode in ["timeout", "partial_timeout", "slow"] {
        let mut peer = Peer::start(mode, 300, 0).await?;
        let original = ByteBudget::try_new(256 * 1024)?;
        let (context, _gate) = input(&original, Instant::now())?;
        let result = Client::read_in(
            &context,
            "wlan0",
            NetworkStatusSettings {
                timeout_ms: 180,
                max_response_bytes: 64,
            },
            peer.path()?,
        )
        .await;
        assert!(matches!(
            result,
            Err(NGError::NetworkAdmission(NetworkAdmissionError::Deadline(
                _
            )))
        ));
        assert_eq!(peer.finish().await?["client_address_retired"], true);
    }
    Ok(())
}

/// Revocation wakes a pending actual socket wait; no fresh input domain is created to recover.
#[tokio::test]
async fn native_cancellation_stops_pending_receive_and_releases_original_budget(
) -> Result<(), Box<dyn StdError>> {
    let mut peer = Peer::start("timeout", 300, 0).await?;
    let original = ByteBudget::try_new(256 * 1024)?;
    let (context, gate) = input(&original, Instant::now())?;
    let baseline = original.used_bytes();
    let (result, observed) = tokio::join!(
        Client::read_in(
            &context,
            "wlan0",
            NetworkStatusSettings {
                timeout_ms: 5000,
                max_response_bytes: 64
            },
            peer.path()?
        ),
        async {
            peer.entered().await?;
            gate.stopped.store(true, Ordering::Release);
            gate.wake.wake();
            Ok::<_, Box<dyn StdError>>(())
        }
    );
    observed?;
    assert!(matches!(
        result,
        Err(NGError::NetworkAdmission(
            NetworkAdmissionError::Unavailable(_)
        ))
    ));
    assert_eq!(original.used_bytes(), baseline);
    assert_eq!(peer.finish().await?["client_address_retired"], true);
    Ok(())
}

/// Zero/partial quota is refused before any native command, then the same domain really recovers.
#[tokio::test]
async fn native_receiving_refusal_precedes_send_and_same_domain_recovers(
) -> Result<(), Box<dyn StdError>> {
    let mut peer = Peer::start("normal", 0, 0).await?;
    let original = ByteBudget::try_new(256 * 1024)?;
    let (context, _gate) = input(&original, Instant::now())?;
    let baseline = original.used_bytes();
    let settings = NetworkStatusSettings {
        timeout_ms: 5000,
        max_response_bytes: 4096,
    };
    for headroom in [0, 100] {
        let held = original
            .reserve(original.limit() - original.used_bytes() - headroom)
            .ok_or("pressure admission")?;
        assert!(matches!(
            Client::read_in(&context, "wlan0", settings, peer.path()?).await,
            Err(NGError::NetworkAdmission(NetworkAdmissionError::Capacity(
                _
            )))
        ));
        assert!(!peer.directory.path().join("entered").exists());
        drop(held);
        assert_eq!(original.used_bytes(), baseline);
    }
    assert_eq!(
        Client::read_in(&context, "wlan0", settings, peer.path()?).await?,
        Some(0)
    );
    assert_eq!(peer.finish().await?["client_address_retired"], true);
    Ok(())
}

/// Original arrival expiration and unavailable native sockets remain different outcomes.
#[tokio::test]
async fn native_original_arrival_and_absence_do_not_create_a_new_deadline(
) -> Result<(), Box<dyn StdError>> {
    let peer = Peer::start("normal", 0, 0).await?;
    let original = ByteBudget::try_new(256 * 1024)?;
    let (old, _gate) = input(&original, Instant::now() - Duration::from_secs(2))?;
    assert!(matches!(
        Client::read_in(
            &old,
            "wlan0",
            NetworkStatusSettings {
                timeout_ms: 100,
                max_response_bytes: 64
            },
            peer.path()?
        )
        .await,
        Err(NGError::NetworkAdmission(NetworkAdmissionError::Deadline(
            _
        )))
    ));
    assert!(!peer.directory.path().join("entered").exists());
    let (fresh, _gate) = input(&original, Instant::now())?;
    assert_eq!(
        Client::read_in(
            &fresh,
            "absent",
            NetworkStatusSettings::default(),
            peer.path()?
        )
        .await?,
        None
    );
    Ok(())
}
