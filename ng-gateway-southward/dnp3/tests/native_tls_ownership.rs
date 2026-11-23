//! Observe the root-selected DNP3 TLS task and its client identity with an independent peer.

use dnp3::{
    app::{ConnectStrategy, Listener, MaybeAsync},
    link::{EndpointAddress, LinkErrorMode},
    master::{control::OwnedMaster, MasterBuilder, MasterChannelConfig},
    tcp::{
        tls::{MinTlsVersion, TlsClientConfig},
        ClientState, ConnectOptions, EndpointList,
    },
};
use std::{
    env,
    error::Error,
    io::{self, Read, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{sync::oneshot, time::timeout};

type TestResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

/// Report the native handshake outcome through a single bounded slot.
struct AttemptOutcome(Option<oneshot::Sender<ClientState>>);

impl Listener<ClientState> for AttemptOutcome {
    fn update(&mut self, state: ClientState) -> MaybeAsync<()> {
        if matches!(state, ClientState::Connected | ClientState::Shutdown) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(state);
            }
        }
        MaybeAsync::ready(())
    }
}

/// Let the external observer sample the owned process at a stable lifetime boundary.
fn checkpoint(phase: &str) -> io::Result<()> {
    {
        let mut output = io::stdout().lock();
        writeln!(output, "NG_DNP3_TLS {phase} 0")?;
        output.flush()?;
    }
    io::stdin().read_exact(&mut [0])
}

/// Keep the actual client's material path identifiable in the allocator call stacks.
#[inline(never)]
fn traced_dnp3_identity(directory: &Path, minimum: MinTlsVersion) -> TestResult<TlsClientConfig> {
    let config = TlsClientConfig::full_pki(
        Some("localhost".into()),
        &directory.join("authority.pem"),
        &directory.join("client.pem"),
        &directory.join("client.key"),
        None,
        minimum,
    )?;
    Ok(std::hint::black_box(config))
}

/// Join the original native task after the independently verified TLS outcome.
#[tokio::test]
#[ignore = "requires the disposable loopback OpenSSL peer and lifetime observer"]
async fn native_dnp3_tls_geometry_releases_signer_at_join() -> TestResult<()> {
    let directory =
        PathBuf::from(env::var_os("NG_DNP3_TLS_FIXTURE").ok_or("TLS fixture directory")?);
    let endpoint: SocketAddr = env::var("NG_DNP3_TLS_ENDPOINT")?.parse()?;
    if !endpoint.ip().is_loopback() || endpoint.port() == 0 {
        return Err("expected the owned loopback peer".into());
    }
    let minimum = match env::var("NG_DNP3_TLS_VERSION")?.as_str() {
        "12" => MinTlsVersion::V12,
        "13" => MinTlsVersion::V13,
        _ => return Err("invalid fixture protocol version".into()),
    };
    let expect_refusal = env::var_os("NG_DNP3_TLS_EXPECT_REFUSAL").is_some();

    checkpoint("before-material")?;
    let config = traced_dnp3_identity(&directory, minimum)?;
    checkpoint("prepared")?;
    let (mut builder, channel) =
        MasterBuilder::new(MasterChannelConfig::new(EndpointAddress::try_new(1)?));
    builder.enable();
    let (sender, receiver) = oneshot::channel();
    let mut options = ConnectOptions::default();
    options.set_connect_timeout(Duration::from_secs(4));
    let task = builder.into_tls(
        LinkErrorMode::Close,
        EndpointList::single(endpoint.to_string())
            .into_connect_handler_with_options(ConnectStrategy::default(), options),
        Box::new(AttemptOutcome(Some(sender))),
        config,
    );
    checkpoint("before-peer")?;
    let mut owner = OwnedMaster::spawn_task(channel, task, tracing::Span::none());
    let outcome = async {
        let state = timeout(Duration::from_secs(12), receiver).await??;
        let connected = matches!(state, ClientState::Connected);
        if connected == expect_refusal {
            return Err("unexpected native TLS attempt result".into());
        }
        checkpoint(if connected { "connected" } else { "refused" })?;
        Ok::<bool, Box<dyn Error + Send + Sync>>(connected)
    }
    .await;
    if matches!(&outcome, Ok(false)) {
        timeout(Duration::from_secs(8), owner.wait_closed()).await??;
    } else {
        timeout(Duration::from_secs(8), owner.shutdown()).await??;
    }
    outcome?;
    checkpoint("joined")?;
    drop(owner);
    checkpoint("released")?;
    Ok(())
}
