//! Transparent MQTT 3.1.1 observation. A connection never shares its packet table with a reconnect.
mod frame;
mod observe;
mod replay;

use self::{
    frame::Packet,
    observe::{Lane, Publication},
};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use rustix::process::getppid;
use serde::Deserialize;
use serde_json::json;
use signal_hook::{
    consts::{SIGINT, SIGTERM},
    flag,
};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    fs::{self, File},
    io::{self, Read, Write},
    net::Ipv4Addr,
    path::Path,
    process,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::BufReader,
    net::{TcpListener, TcpStream},
    runtime::Builder,
    select,
    task::{JoinSet, LocalSet},
    time::{sleep, timeout},
};

const MAX_CONNECTIONS: usize = 4;
const MAX_PENDING: usize = 128;
const SEEN: &str = "publish-seen";
const RELEASE: &str = "release-puback";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    broker_port: u16,
}

enum Mode {
    Hold(Rc<Signals>),
    Observe(Rc<Lane>),
}

enum Submission {
    Auxiliary,
    Hold,
    Record(Publication),
}

/// QoS 1 responses must arrive in the order of their corresponding publications.
/// Do not release an identifier while the real PUBACK is still being delayed or forwarded.
#[derive(Default)]
struct Pending(RefCell<VecDeque<(u16, Submission)>>);

impl Pending {
    fn reserve(&self, id: u16, entry: Submission, limit: usize) -> AnyhowResult<()> {
        let mut queue = self.0.borrow_mut();
        ensure!(
            queue.len() < limit && !queue.iter().any(|(key, _)| *key == id),
            "Repeated or excessive in-flight MQTT identifier {id}"
        );
        queue.push_back((id, entry));
        Ok(())
    }

    fn head(&self, id: u16) -> AnyhowResult<bool> {
        let queue = self.0.borrow();
        let (first, submission) = queue.front().context("Replayed or unowned PUBACK")?;
        ensure!(*first == id, "Wrong connection or out-of-order PUBACK");
        Ok(!matches!(submission, Submission::Auxiliary))
    }

    fn forwarded(&self, id: u16) -> AnyhowResult<Submission> {
        let mut queue = self.0.borrow_mut();
        let (first, entry) = queue.pop_front().context("Missing original publication")?;
        ensure!(first == id, "Changed MQTT packet during delivery");
        Ok(entry)
    }
}

impl Mode {
    fn reserve(&self, pending: &Pending, frame: &Packet) -> AnyhowResult<()> {
        let Some((id, publish)) = frame.publish()? else {
            return Ok(());
        };
        let telemetry = publish.topic_name.ends_with("/telemetry");
        let limit = match self {
            Self::Hold(_) => MAX_PENDING,
            Self::Observe(lane) => lane.pending(),
        };
        let entry = match self {
            _ if !telemetry => Submission::Auxiliary,
            Self::Hold(_) => Submission::Hold,
            Self::Observe(_) => Submission::Record(Publication::capture(frame, publish)?),
        };
        pending.reserve(id, entry, limit)
    }
}

#[derive(Default)]
struct Signals {
    held: Cell<u32>,
    forwarded: Cell<u32>,
    first: Cell<Option<(u32, u16)>>,
}

fn marker(path: &str, bytes: &[u8]) -> AnyhowResult<()> {
    let tmp = format!("{path}.pending");
    let mut file = File::create_new(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::hard_link(&tmp, path)?;
    fs::remove_file(tmp)?;
    Ok(())
}

impl Signals {
    async fn hold(&self, connection: u32, id: u16) -> AnyhowResult<()> {
        if self.first.get().is_none() {
            ensure!(
                !Path::new(RELEASE).try_exists()?,
                "Premature PUBACK release"
            );
            self.first.set(Some((connection, id)));
            marker(SEEN, &id.to_be_bytes())?;
        }
        self.held.set(
            self.held
                .get()
                .checked_add(1)
                .context("PUBACK counter overflow")?,
        );
        timeout(Duration::from_secs(12), async {
            while !Path::new(RELEASE).is_file() {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .context("Original PUBACK not released")?;
        ensure!(
            fs::symlink_metadata(RELEASE)?.is_file(),
            "Redirected release marker"
        );
        Ok(())
    }
}

/// Each half owns at most one in-progress frame. The pending table belongs only to this socket.
async fn connection(
    mut client: TcpStream,
    port: u16,
    generation: u32,
    mode: Mode,
) -> AnyhowResult<()> {
    let mut broker = timeout(
        Duration::from_secs(5),
        TcpStream::connect((Ipv4Addr::LOCALHOST, port)),
    )
    .await??;
    client.set_nodelay(true)?;
    broker.set_nodelay(true)?;
    let (client_read, mut to_client) = client.split();
    let (broker_read, mut to_broker) = broker.split();
    let mut from_client = BufReader::new(client_read);
    let mut from_broker = BufReader::new(broker_read);
    let pending = Pending::default();
    let send = async {
        if let Mode::Observe(lane) = &mode {
            let first = timeout(Duration::from_secs(5), Packet::read(&mut from_client))
                .await??
                .context("No observed MQTT CONNECT")?;
            first.require_client(&lane.client)?;
            first.write(&mut to_broker).await?;
        }
        while let Some(frame) = Packet::read(&mut from_client).await? {
            mode.reserve(&pending, &frame)?;
            frame.write(&mut to_broker).await?;
        }
        Ok::<_, AnyhowError>(())
    };
    let receive = async {
        while let Some(frame) = Packet::read(&mut from_broker).await? {
            let Some(id) = frame.ack()? else {
                frame.write(&mut to_client).await?;
                continue;
            };
            let arrival = observe::now()?;
            if pending.head(id)? {
                match &mode {
                    Mode::Hold(signals) => signals.hold(generation, id).await?,
                    Mode::Observe(lane) => lane.delay().await,
                }
            }
            frame.write(&mut to_client).await?;
            match (&mode, pending.forwarded(id)?) {
                (_, Submission::Auxiliary) => {}
                (Mode::Hold(signals), Submission::Hold) => {
                    signals.forwarded.set(
                        signals
                            .forwarded
                            .get()
                            .checked_add(1)
                            .context("ACK overflow")?,
                    );
                }
                (Mode::Observe(lane), Submission::Record(publication)) => {
                    lane.record(generation, id, publication, arrival, &frame)?;
                }
                _ => anyhow::bail!("Wrong MQTT publication owner"),
            }
        }
        Ok::<_, AnyhowError>(())
    };
    select! {result=send=>result?,result=receive=>result?}
    ensure!(
        pending
            .0
            .borrow()
            .iter()
            .all(|(_, entry)| matches!(entry, Submission::Auxiliary)),
        "Connection closed with unconfirmed telemetry"
    );
    Ok(())
}

async fn monitor(port: u16, stop: &AtomicBool) -> AnyhowResult<()> {
    let parent = getppid();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let ready =
        json!({"port":listener.local_addr()?.port(),"pid":process::id(),"broker_port":port});
    marker("ready.json", &serde_json::to_vec(&ready)?)?;
    let mut workers = JoinSet::new();
    let signals = Rc::new(Signals::default());
    let mut generation = 0u32;
    while !stop.load(Ordering::Acquire) {
        ensure!(getppid() == parent, "MQTT fixture coordinator exited");
        select! {
            biased;
            outcome=workers.join_next(),if !workers.is_empty()=>outcome.context("Missing relay task")???,
            incoming=listener.accept()=>{
                let (client,address)=incoming?;
                ensure!(address.ip().is_loopback() && workers.len()<MAX_CONNECTIONS,"Unexpected relay client");
                generation=generation.checked_add(1).context("Invalid connection generation")?;
                workers.spawn_local(connection(client,port,generation,Mode::Hold(Rc::clone(&signals))));
            }
            ()=sleep(Duration::from_millis(10))=>{}
        }
    }
    drop(listener);
    timeout(Duration::from_secs(3), async {
        while let Some(outcome) = workers.join_next().await {
            outcome??;
        }
        Ok::<_, AnyhowError>(())
    })
    .await
    .context("Relay sockets remained active after shutdown")??;
    let (connection, id) = signals
        .first
        .get()
        .context("No original telemetry PUBACK was held")?;
    ensure!(
        signals.held.get() == signals.forwarded.get(),
        "Pending PUBACK remains"
    );
    println!(
        "{}",
        json!({"pid":process::id(),"connections":generation,"active":workers.len(),
        "held":signals.held.get(),"forwarded":signals.forwarded.get(),"connection":connection,"packet":id,"broker_port":port})
    );
    Ok(())
}

pub(super) enum Role {
    Hold,
    Observe,
    Replay,
}

pub(super) fn serve(role: Role) -> AnyhowResult<()> {
    let stop = Arc::new(AtomicBool::new(false));
    for sig in [SIGINT, SIGTERM] {
        flag::register(sig, Arc::clone(&stop))?;
    }
    let mut data = Vec::new();
    io::stdin().take(1025).read_to_end(&mut data)?;
    ensure!(data.len() <= 1024, "Oversized MQTT control request");
    let runtime = Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?;
    let local = LocalSet::new();
    if matches!(role, Role::Observe) {
        return local.block_on(
            &runtime,
            observe::monitor(serde_json::from_slice(&data)?, stop),
        );
    }
    let input: Input = serde_json::from_slice(&data)?;
    ensure!(
        input.broker_port != 0
            && !Path::new(SEEN).try_exists()?
            && !Path::new(RELEASE).try_exists()?,
        "Stale relay markers or invalid broker"
    );
    if matches!(role, Role::Replay) {
        return local.block_on(&runtime, replay::run(input.broker_port));
    }
    local.block_on(&runtime, monitor(input.broker_port, &stop))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_ids_cannot_cross_sockets_overtake_or_repeat() -> AnyhowResult<()> {
        let pending = Pending::default();
        let reconnected = Pending::default();
        pending.reserve(1, Submission::Hold, 2)?;
        pending.reserve(2, Submission::Auxiliary, 2)?;
        ensure!(pending.head(1)?, "Expected telemetry");
        ensure!(
            pending.head(2).is_err() && reconnected.head(1).is_err(),
            "Foreign ACK"
        );
        ensure!(
            pending.reserve(1, Submission::Hold, 3).is_err()
                && pending.reserve(3, Submission::Hold, 2).is_err(),
            "Released delayed identifier early"
        );
        reconnected.reserve(1, Submission::Hold, 2)?;
        pending.forwarded(1)?;
        ensure!(
            pending.head(1).is_err() && reconnected.head(1)?,
            "ACK reuse"
        );
        ensure!(!pending.head(2)?, "Auxiliary frame counted as telemetry");
        pending.forwarded(2)?;
        pending.reserve(1, Submission::Hold, 2)?;
        Ok(())
    }
}
