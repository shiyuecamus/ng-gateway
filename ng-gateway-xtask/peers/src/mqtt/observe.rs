//! A trace belongs to one destination, with at most two simultaneous independent connections.
use super::{connection, frame::Packet, marker, Mode};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use bytes::Bytes;
use mqtt_proto::v3::Publish;
use rustix::{
    process::getppid,
    time::{clock_gettime, ClockId},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    fs::File,
    io::Write,
    net::Ipv4Addr,
    process,
    rc::Rc,
    str,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    net::TcpListener,
    select,
    task::JoinSet,
    time::{sleep, timeout},
};

const MAX_CONNECTIONS: usize = 2;
const MAX_PAYLOAD: usize = 64 * 1024;
const MAX_TRACE: usize = 64 * 1024 * 1024;
const BASE_RECORDS: usize = 1024;
const SCALED_RECORDS: usize = 32_768;
const BASE_PENDING: usize = 16;
const SCALED_PENDING: usize = 256;
const TELEMETRY: &str = "v1/gateway/telemetry";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    broker_port: u16,
    client_prefix: String,
    workload: Workload,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, tag = "scope", rename_all = "snake_case")]
enum Workload {
    FanOut { destinations: usize },
    SlowSink,
    Commissioning,
    Stability,
    SparseDirty,
    FixedDirty { changed: usize },
}

#[derive(Clone, Copy)]
struct Limits {
    count: usize,
    delay_ms: u64,
    records: usize,
    pending: usize,
    digest_payload: bool,
    initial_stall: bool,
}

impl Workload {
    fn limits(self) -> AnyhowResult<Limits> {
        let (count, delay_ms, records, pending) = match self {
            Self::FanOut {
                destinations: count @ (1 | 4 | 16),
            } => (count, 0, BASE_RECORDS, BASE_PENDING),
            Self::SlowSink => (2, 500, BASE_RECORDS, BASE_PENDING),
            Self::Commissioning | Self::Stability => (2, 500, SCALED_RECORDS, 64),
            Self::SparseDirty | Self::FixedDirty { changed: 1 } => {
                (1, 0, BASE_RECORDS, SCALED_PENDING)
            }
            Self::FixedDirty { changed: 100 } => (1, 0, SCALED_RECORDS, SCALED_PENDING),
            _ => anyhow::bail!("Unregistered MQTT topology"),
        };
        Ok(Limits {
            count,
            delay_ms,
            records,
            pending,
            digest_payload: matches!(self, Self::Commissioning | Self::Stability),
            initial_stall: matches!(self, Self::Stability),
        })
    }
}

pub(super) fn now() -> AnyhowResult<u64> {
    let elapsed = Duration::try_from(clock_gettime(ClockId::Monotonic))?;
    Ok(u64::try_from(elapsed.as_nanos())?)
}

/// The original prefix includes the topic and packet id. The rest is retained verbatim,
/// so the reader can reconstruct the exact frame without a second payload copy.
pub(super) struct Publication {
    prefix: String,
    original_sha256: [u8; 32],
    sent_ns: u64,
    payload: Bytes,
}

impl Publication {
    pub(super) fn capture(frame: &Packet, publish: Publish) -> AnyhowResult<Self> {
        ensure!(
            &*publish.topic_name == TELEMETRY
                && !publish.dup
                && !publish.retain
                && (1..=MAX_PAYLOAD).contains(&publish.payload.len()),
            "Invalid or oversized telemetry"
        );
        let end = frame
            .original
            .len()
            .checked_sub(publish.payload.len())
            .context("Invalid MQTT body")?;
        ensure!(
            frame.original[end..] == publish.payload[..],
            "Changed MQTT payload"
        );
        str::from_utf8(&publish.payload)?;
        Ok(Self {
            prefix: hex::encode(&frame.original[..end]),
            original_sha256: Sha256::digest(&frame.original).into(),
            sent_ns: now()?,
            payload: publish.payload,
        })
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum Payload<'a> {
    Original(&'a str),
    // A second complete payload would duplicate the independent subscriber
    // stream. Authenticate exact bytes on both sides of every broker route.
    Identity { sha256: String, bytes: usize },
}

#[derive(Serialize)]
struct Receipt<'a> {
    lane: usize,
    connection: u32,
    packet: u16,
    sent_ns: u64,
    broker_ack_ns: u64,
    ack_ns: u64,
    prefix: &'a str,
    puback: String,
    payload: Payload<'a>,
}

struct Trace {
    file: File,
    records: usize,
    bytes: usize,
    digest: Sha256,
    wire: Sha256,
}

pub(super) struct Lane {
    index: usize,
    pub(super) client: String,
    limits: Limits,
    trace: RefCell<Trace>,
    connections: Cell<u32>,
}

impl Lane {
    pub(super) fn pending(&self) -> usize {
        self.limits.pending
    }

    pub(super) async fn delay(&self) {
        if self.index == 1 && self.limits.delay_ms != 0 {
            // Hold only the first telemetry PUBACK on the long-running fixture.
            // Both real subscribers and the ordinary cadence profile are unaffected.
            let delay = if self.limits.initial_stall && self.trace.borrow().records == 0 {
                7_000
            } else {
                self.limits.delay_ms
            };
            sleep(Duration::from_millis(delay)).await;
        }
    }

    pub(super) fn record(
        &self,
        generation: u32,
        id: u16,
        publication: Publication,
        arrival: u64,
        ack: &Packet,
    ) -> AnyhowResult<()> {
        let record = Receipt {
            lane: self.index,
            connection: generation,
            packet: id,
            sent_ns: publication.sent_ns,
            broker_ack_ns: arrival,
            ack_ns: now()?,
            prefix: &publication.prefix,
            puback: hex::encode(&ack.original),
            payload: if self.limits.digest_payload {
                Payload::Identity {
                    sha256: hex::encode(Sha256::digest(&publication.payload)),
                    bytes: publication.payload.len(),
                }
            } else {
                Payload::Original(str::from_utf8(&publication.payload)?)
            },
        };
        let mut line = serde_json::to_vec(&record)?;
        line.push(b'\n');
        let mut trace = self.trace.borrow_mut();
        ensure!(
            trace.records < self.limits.records && line.len() <= MAX_TRACE - trace.bytes,
            "MQTT lane record or byte limit exceeded"
        );
        trace.file.write_all(&line)?;
        trace.digest.update(&line);
        trace.wire.update(publication.original_sha256);
        trace.wire.update(&ack.original);
        trace.records += 1;
        trace.bytes += line.len();
        Ok(())
    }
}

#[derive(Serialize)]
struct Retired {
    client: String,
    connections: u32,
    records: usize,
    bytes: usize,
    sha256: String,
    wire_sha256: String,
}

async fn listen(
    listener: TcpListener,
    lane: Rc<Lane>,
    port: u16,
    stop: &AtomicBool,
) -> AnyhowResult<Retired> {
    let mut workers = JoinSet::new();
    let parent = getppid();
    while !stop.load(Ordering::Acquire) {
        ensure!(getppid() == parent, "Observation owner exited");
        select! {
            biased;
            result=workers.join_next(),if !workers.is_empty()=>result.context("Lost MQTT worker")???,
            incoming=listener.accept()=>{
                let (client,address)=incoming?;
                ensure!(address.ip().is_loopback()&&workers.len()<MAX_CONNECTIONS,"Unexpected MQTT connection");
                let generation=lane.connections.get().checked_add(1).context("Connection counter overflow")?;
                lane.connections.set(generation);
                workers.spawn_local(connection(client,port,generation,Mode::Observe(Rc::clone(&lane))));
            }
            ()=sleep(Duration::from_millis(10))=>{}
        }
    }
    drop(listener);
    timeout(Duration::from_secs(3), async {
        while let Some(worker) = workers.join_next().await {
            worker??;
        }
        Ok::<_, AnyhowError>(())
    })
    .await
    .context("MQTT clients remained connected during retirement")??;
    let lane = Rc::try_unwrap(lane).map_err(|_| anyhow::anyhow!("Outstanding MQTT owner"))?;
    let trace = lane.trace.into_inner();
    trace.file.sync_all()?;
    ensure!(
        usize::try_from(trace.file.metadata()?.len())? == trace.bytes,
        "Changed acknowledgement trace"
    );
    Ok(Retired {
        client: lane.client,
        connections: lane.connections.get(),
        records: trace.records,
        bytes: trace.bytes,
        sha256: hex::encode(trace.digest.finalize()),
        wire_sha256: hex::encode(trace.wire.finalize()),
    })
}

pub(super) async fn monitor(input: Request, stop: Arc<AtomicBool>) -> AnyhowResult<()> {
    let limits = input.workload.limits()?;
    let port = input.broker_port;
    ensure!(
        port > 0
            && input
                .client_prefix
                .strip_prefix("foundation")
                .is_some_and(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())),
        "Invalid MQTT broker or client prefix"
    );
    let mut ports = Vec::with_capacity(limits.count);
    let mut tasks = JoinSet::new();
    for index in 0..limits.count {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        ports.push(listener.local_addr()?.port());
        let lane = Rc::new(Lane {
            index,
            client: format!("{}-{index}", input.client_prefix),
            limits,
            connections: Cell::new(0),
            trace: RefCell::new(Trace {
                file: File::create_new(format!("lane-{index}.jsonl"))?,
                records: 0,
                bytes: 0,
                digest: Sha256::new(),
                wire: Sha256::new(),
            }),
        });
        let cancelled = Arc::clone(&stop);
        tasks.spawn_local(async move {
            Ok::<_, AnyhowError>((index, listen(listener, lane, port, &cancelled).await?))
        });
    }
    let ready = json!({"ports":ports,"pid":process::id(),"broker_port":port,"slow_ack_delay_ms":limits.delay_ms,
        "max_lane_records":limits.records,"max_pending_packets":limits.pending,"client_prefix":input.client_prefix});
    marker("ready.json", &serde_json::to_vec(&ready)?)?;
    let mut lanes = BTreeMap::new();
    while let Some(result) = tasks.join_next().await {
        let (index, trace) = result??;
        lanes.insert(index, trace);
    }
    ensure!(lanes.len() == limits.count, "Unretired MQTT destination");
    println!(
        "{}",
        json!({"pid":process::id(),"broker_port":port,"lanes":lanes.into_values().collect::<Vec<_>>(),"active":tasks.len()})
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_registered_destinations_can_expand_the_pending_table_or_delay_responses(
    ) -> AnyhowResult<()> {
        for destinations in [0, 2, 3, 8, 17] {
            ensure!(
                Workload::FanOut { destinations }.limits().is_err(),
                "Unknown destination count"
            );
        }
        for changed in [0, 2, 10, 101] {
            ensure!(
                Workload::FixedDirty { changed }.limits().is_err(),
                "Unknown change count"
            );
        }
        for workload in [
            Workload::SparseDirty,
            Workload::FixedDirty { changed: 1 },
            Workload::FixedDirty { changed: 100 },
            Workload::SlowSink,
            Workload::FanOut { destinations: 16 },
        ] {
            let limits = workload.limits()?;
            ensure!(
                limits.pending * limits.count * MAX_CONNECTIONS * MAX_PAYLOAD <= 32 * 1024 * 1024,
                "Unbounded pending bytes"
            );
            ensure!(
                (limits.count == 2) == (limits.delay_ms == 500)
                    && (limits.count == 1 || limits.records == 1024 && limits.pending == 16),
                "Wrong fan-out capacity or delay"
            );
        }
        Ok(())
    }
}
