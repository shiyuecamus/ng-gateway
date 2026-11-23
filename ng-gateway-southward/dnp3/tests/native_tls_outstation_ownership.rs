//! Observe the joined accept and session owners of the root-selected DNP3 TLS server.

use dnp3::{
    app::{Listener, MaybeAsync},
    link::{EndpointAddress, LinkErrorMode},
    outstation::{
        database::EventBufferConfig, ConnectionState, DefaultControlHandler, Feature,
        OutstationApplication, OutstationConfig, OutstationInformation,
    },
    tcp::{
        tls::{MinTlsVersion, TlsServerConfig},
        AddressFilter, Server,
    },
};
use std::{
    env,
    error::Error,
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{net::TcpListener, sync::oneshot, task::JoinSet, time::timeout};

type TestResult<T> = Result<T, Box<dyn Error + Send + Sync>>;
const DEADLINE: Duration = Duration::from_secs(12);

struct Application;
impl OutstationApplication for Application {}

struct Information;
impl OutstationInformation for Information {}

/// Hold the original physical connection at its asynchronous disconnection callback.
struct DisconnectGate {
    entered: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

/// Observe the original session notification without spawning an additional task.
struct ConnectionWitness {
    connected: Option<oneshot::Sender<()>>,
    disconnect: Option<DisconnectGate>,
}

impl Listener<ConnectionState> for ConnectionWitness {
    fn update(&mut self, state: ConnectionState) -> MaybeAsync<()> {
        match state {
            ConnectionState::Connected => {
                if let Some(sender) = self.connected.take() {
                    let _ = sender.send(());
                }
                MaybeAsync::ready(())
            }
            ConnectionState::Disconnected => match self.disconnect.take() {
                Some(gate) => MaybeAsync::asynchronous(async move {
                    let _ = gate.entered.send(());
                    let _ = gate.release.await;
                }),
                None => MaybeAsync::ready(()),
            },
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Joined {
    Acceptor,
    Outstation,
}

/// Synchronize the isolated process with the independent peer and allocator observer.
fn checkpoint(phase: &str, value: usize) -> io::Result<()> {
    {
        let mut output = io::stdout().lock();
        writeln!(output, "NG_DNP3_OUTSTATION {phase} {value}")?;
        output.flush()?;
    }
    io::stdin().read_exact(&mut [0])
}

/// Attribute actual SFIO and provider imports to the native server configuration path.
#[inline(never)]
fn traced_outstation_identity(
    directory: &Path,
    minimum: MinTlsVersion,
) -> TestResult<TlsServerConfig> {
    let config = TlsServerConfig::full_pki(
        Some("dnp3-peer.localhost".into()),
        &directory.join("authority.pem"),
        &directory.join("server.pem"),
        &directory.join("server.key"),
        None,
        minimum,
    )?;
    Ok(std::hint::black_box(config))
}

/// Join the original accept task, then let the held Outstation connection retire.
#[tokio::test]
#[ignore = "requires the independently authenticated loopback TLS peer and allocation observer"]
async fn native_tls_outstation_connection_survives_accept_join_until_session_retirement(
) -> TestResult<()> {
    let fixtures =
        PathBuf::from(env::var_os("NG_DNP3_OUTSTATION_FIXTURE").ok_or("TLS fixture path")?);
    let minimum = match env::var("NG_DNP3_OUTSTATION_VERSION")?.as_str() {
        "12" => MinTlsVersion::V12,
        "13" => MinTlsVersion::V13,
        _ => return Err("unsupported fixture TLS version".into()),
    };
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let addr = listener.local_addr()?;
    checkpoint("before-material", 0)?;
    let identity = traced_outstation_identity(&fixtures, minimum)?;
    checkpoint("prepared", 0)?;

    let mut server = Server::new_tls_server(LinkErrorMode::Close, addr, identity);
    let mut config = OutstationConfig::new(
        EndpointAddress::try_new(2)?,
        EndpointAddress::try_new(1)?,
        EventBufferConfig::all_types(8),
    );
    config.features.unsolicited = Feature::Disabled;
    config.keep_alive_timeout = None;
    let (connected_tx, connected) = oneshot::channel();
    let (entered, disconnected) = oneshot::channel();
    let (release, retire) = oneshot::channel();
    let (station, task) = server.add_outstation_task(
        config,
        Box::new(Application),
        Box::new(Information),
        DefaultControlHandler::create(),
        Box::new(ConnectionWitness {
            connected: Some(connected_tx),
            disconnect: Some(DisconnectGate {
                entered,
                release: retire,
            }),
        }),
        AddressFilter::Exact(IpAddr::V4(Ipv4Addr::LOCALHOST)),
    )?;
    drop(station);
    let (handle, accept) = server.into_task(listener);
    checkpoint("ready", usize::from(addr.port()))?;

    let mut owners = JoinSet::new();
    owners.spawn(async move {
        accept.run().await;
        Joined::Acceptor
    });
    owners.spawn(async move {
        task.run().await;
        Joined::Outstation
    });
    timeout(DEADLINE, connected).await??;
    checkpoint("connected", 0)?;
    drop(handle);
    assert_eq!(
        timeout(DEADLINE, owners.join_next())
            .await?
            .ok_or("accept task")??,
        Joined::Acceptor
    );
    timeout(DEADLINE, disconnected).await??;
    checkpoint("accept-joined", 0)?;

    release
        .send(())
        .map_err(|_| "disconnect callback ended early")?;
    assert_eq!(
        timeout(DEADLINE, owners.join_next())
            .await?
            .ok_or("outstation task")??,
        Joined::Outstation
    );
    assert!(owners.is_empty());
    checkpoint("outstation-joined", 0)?;
    Ok(())
}
