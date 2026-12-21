//! Verify physical Modbus progress and the two distinct source cutoffs from original peer replies.
use super::{field, positive, ROUTES};
use crate::verify::{
    evidence::{bounded_records, decode},
    execution::RunContext,
    gateway,
    kafka::partitions::Topics,
    peers::modbus::VERSION,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::Path,
    thread,
    time::{Duration, Instant},
};

const READ_LIMIT: u32 = gateway::HOLDING_REGISTERS_PER_READ;
const BOUNDARIES: usize = 12;
const LINE: u64 = 512;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Reply {
    function: u8,
    address: u32,
    quantity_or_value: u32,
    unit: u8,
    reads: usize,
    writes: u32,
    at_ns: u64,
}

impl Reply {
    fn end(self, points: u32) -> AnyhowResult<u32> {
        let end = self
            .address
            .checked_add(self.quantity_or_value)
            .context("Register overflow")?;
        ensure!(
            self.function == 3
                && self.unit == 1
                && self.writes == 0
                && self.reads > 0
                && self.at_ns > 0
                && (1..=READ_LIMIT).contains(&self.quantity_or_value)
                && end <= points,
            "The independent Modbus frame sequence changed its holding-register range"
        );
        Ok(end)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Connection {
    active: u32,
    reads: usize,
    writes: u32,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Record {
    Read(Reply),
    State(Connection),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RangeCut {
    pub(super) first_read: usize,
    pub(super) last_read: usize,
    first_request_ms: u64,
    next_scan_ms: u64,
    pub(super) confirmed_timestamp_ms: u64,
    acknowledged_operations: String,
}

impl RangeCut {
    pub(super) fn both(facts: &Value) -> AnyhowResult<BTreeMap<String, Self>> {
        ensure!(
            facts
                .as_object()
                .is_some_and(|map| map.len() == ROUTES.len()
                    && ROUTES.iter().all(|&route| facts[route].is_object())),
            "Missing one of the two physical input cutoffs"
        );
        let cuts = BTreeMap::<String, Self>::deserialize(facts)?;
        let mut last = 0;
        for (route, cut) in &cuts {
            ensure!(
                cut.first_read > last
                    && cut.first_read <= cut.last_read
                    && cut.first_request_ms > 0
                    && (cut.first_request_ms..=cut.next_scan_ms)
                        .contains(&cut.confirmed_timestamp_ms)
                    && cut
                        .acknowledged_operations
                        .bytes()
                        .all(|n| n.is_ascii_digit())
                    && cut
                        .acknowledged_operations
                        .parse::<u64>()
                        .is_ok_and(|v| v > 0),
                "Invalid physical cutoff on Kafka route {route}"
            );
            last = cut.last_read;
        }
        Ok(cuts)
    }
}

pub(super) struct Scans {
    reads: Vec<Reply>,
    points: u32,
    pub(super) complete: u64,
}

impl Scans {
    pub(super) fn load(path: &Path, points: u32) -> AnyhowResult<Self> {
        ensure!(
            (1..=1000).contains(&points),
            "Unknown physical mapping scale"
        );
        let mut reads = Vec::<Reply>::new();
        let mut ranges = vec![0i64; points as usize + 1];
        let mut stopped = false;
        bounded_records(path, 16 * 1024 * 1024 - 1, LINE, |i, raw| {
            if i == 1 {
                let first: Value = decode(raw.as_bytes())?;
                ensure!(
                    first["mode"] == "tcp"
                        && first["library"] == VERSION
                        && first["port"]
                            .as_u64()
                            .is_some_and(|p| (1..=65535).contains(&p)),
                    "Unregistered independent Modbus library or transport"
                );
                return Ok(());
            }
            match decode::<Record>(raw.as_bytes())? {
                Record::State(status) => {
                    ensure!(
                        status.writes == 0 && status.reads == reads.len(),
                        "Unrelated peer counters"
                    );
                    stopped = status.active == 0;
                }
                Record::Read(row) => {
                    let end = row.end(points)?;
                    ensure!(
                        row.reads == reads.len() + 1
                            && reads.last().is_none_or(|old| row.at_ns > old.at_ns),
                        "Missing or reordered physical read"
                    );
                    ranges[row.address as usize] += 1;
                    ranges[end as usize] -= 1;
                    reads.push(row);
                    stopped = false;
                }
            }
            Ok(())
        })?;
        ensure!(stopped && !reads.is_empty(), "No retired physical input");
        let mut active = 0;
        let complete = ranges[..points as usize]
            .iter()
            .map(|n| {
                active += *n;
                active
            })
            .min()
            .context("No register range")?;
        Ok(Self {
            reads,
            points,
            complete: u64::try_from(complete)?,
        })
    }

    pub(super) fn coverage(&self, publications: u64) -> AnyhowResult<Value> {
        ensure!(self.complete>=publications,"Independent Modbus coverage has {} complete scans for {publications} physical observations",self.complete);
        Ok(
            json!({"reads":self.reads.len(),"complete_scans":self.complete,"physical_observations":publications}),
        )
    }

    pub(super) fn final_scans(
        &self,
        cuts: &BTreeMap<String, RangeCut>,
        sample: &Value,
    ) -> AnyhowResult<()> {
        ensure!(
            cuts.get("b")
                .is_some_and(|cut| cut.last_read == self.reads.len()),
            "The peer served another physical read after the final input fence"
        );
        for route in ROUTES {
            let cut = cuts.get(route).context("Missing physical fence")?;
            let mut next = 0;
            for row in self
                .reads
                .get(
                    cut.first_read
                        .checked_sub(1)
                        .context("Invalid physical cut")?..cut.last_read,
                )
                .context("Out-of-range physical scan")?
            {
                ensure!(
                    row.address == next,
                    "Independent route {route} final scan has a hole"
                );
                next = row.end(self.points)?;
            }
            ensure!(
                next == self.points,
                "Final physical scan is missing registers"
            );
            let mut confirmed = 0u64;
            for item in sample["observed_revisions"][route]
                .as_array()
                .context("Missing observed mapping fragments")?
            {
                if item["physical_observation"] == true
                    && field(item, "timestamp_ms")? == cut.confirmed_timestamp_ms
                {
                    confirmed = confirmed
                        .checked_add(positive(item, "points")?)
                        .context("Invalid physical total")?;
                }
            }
            ensure!(
                confirmed == u64::from(self.points),
                "Kafka route {route} lacks its complete terminal input"
            );
            if let Some(coverage) = sample.get("delivery_coverage") {
                ensure!(coverage["routes"][route]["final_source_timestamp_ms"]==cut.confirmed_timestamp_ms,
                    "Kafka route {route} acknowledged an earlier publication before retiring its source");
            }
        }
        Ok(())
    }

    pub(super) fn verify_pause(&self, witness: &Witness) -> AnyhowResult<()> {
        witness.verify()?;
        for &(first, last, time) in &witness.scans {
            let mut next = 0;
            let frame = self
                .reads
                .get(first.checked_sub(1).context("Missing scan start")?..last)
                .context("Pause outside the peer stream")?;
            for row in frame {
                ensure!(row.address == next, "Gap in physical replies during pause");
                next = row.end(self.points)?;
            }
            ensure!(
                next == self.points && frame.last().is_some_and(|row| row.at_ns == time),
                "Changed peer clock or pause evidence"
            );
        }
        Ok(())
    }
}

#[derive(Default)]
struct Pause {
    first: Option<usize>,
    last: Option<(usize, u64)>,
    next: u32,
    scans: Vec<(usize, usize, u64)>,
}
impl Pause {
    fn complete(&self) -> bool {
        self.scans.len() == BOUNDARIES
    }

    fn push(&mut self, reply: Reply, points: u32) -> AnyhowResult<()> {
        let end = reply.end(points)?;
        ensure!(self.last.is_none_or(|(n,time)|n.checked_add(1)==Some(reply.reads)&&time<reply.at_ns),
            "Physical Modbus replies did not advance during the pause");
        self.last = Some((reply.reads, reply.at_ns));
        if self.first.is_none() {
            // The first observed line can belong to a scan that started before the pause.
            if reply.address != 0 {
                return Ok(());
            }
            self.first = Some(reply.reads);
        }
        ensure!(reply.address == self.next, "Gap in live physical scan");
        self.next = end;
        if end == points {
            let first = self.first.take().context("Missing physical scan start")?;
            self.scans.push((first, reply.reads, reply.at_ns));
            self.next = 0;
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::verify) struct Witness {
    initial_broker_offset: usize,
    physical_scan_boundaries: usize,
    first_read: usize,
    last_read: usize,
    pause_ns: u64,
    scans: Vec<(usize, usize, u64)>,
}

impl Witness {
    /// The observed stall precedes the final route-A cutoff and cannot consume route B.
    pub(super) fn verify_switch(&self, offset: usize, cut: &RangeCut) -> AnyhowResult<()> {
        self.verify()?;
        ensure!(
            self.initial_broker_offset <= offset && self.last_read < cut.first_read,
            "Kafka pause crossed the independent switch boundary"
        );
        Ok(())
    }

    pub(in crate::verify) fn verify(&self) -> AnyhowResult<()> {
        ensure!(
            self.initial_broker_offset > 0
                && self.physical_scan_boundaries == BOUNDARIES
                && self.pause_ns > 0
                && self.scans.len() == BOUNDARIES
                && self.scans.first().is_some_and(|s| s.0 == self.first_read)
                && self.scans.last().is_some_and(|s| s.1 == self.last_read)
                && self
                    .scans
                    .iter()
                    .all(|&(first, last, t)| first > 0 && last >= first && t > 0)
                && self
                    .scans
                    .windows(2)
                    .all(|p| p[0].1.checked_add(1) == Some(p[1].0) && p[0].2 < p[1].2),
            "Incomplete physical scan progress during Kafka pause"
        );
        Ok(())
    }

    pub(super) fn observe(
        scope: &RunContext,
        topics: &Topics<'_>,
        output: &Path,
        points: u32,
        finished: impl Fn() -> bool,
    ) -> AnyhowResult<Self> {
        let deadline = scope.bounded(Duration::from_secs(60))?;
        let allocation = output.join("mapping-allocations.tsv");
        let initial_broker_offset = loop {
            ensure!(!finished(), "Workload retired before the broker stall");
            deadline
                .check_active()
                .context("No active mapping route before the broker stall")?;
            if allocation.try_exists()? && fs::symlink_metadata(&allocation)?.len() > 0 {
                let count = topics.initial_offset(&deadline)?;
                if count > 0 {
                    break count;
                }
            }
            thread::sleep(Duration::from_millis(50));
        };
        let path = output.join("channel-1-peer.jsonl");
        ensure!(
            path.canonicalize()? == path && path.is_file(),
            "Redirected Modbus peer"
        );
        let mut stream = BufReader::new(File::open(path)?);
        let (pause, started) = topics.paused(scope, || {
            let started = Instant::now();
            let end = stream.seek(SeekFrom::End(0))?;
            let mut partial = false;
            if end != 0 {
                stream.seek(SeekFrom::End(-1))?;
                let mut last = [0u8];
                stream.read_exact(&mut last)?;
                partial = last[0] != b'\n';
            }
            let mut pause = Pause::default();
            let limit = scope.bounded(Duration::from_secs(10))?;
            let mut line = Vec::new();
            while !pause.complete() {
                ensure!(!finished(), "Workload exited during Kafka pause");
                limit
                    .check_active()
                    .context("The source stalled with the isolated broker")?;
                line.clear();
                let offset = stream.stream_position()?;
                let size = (&mut stream).take(LINE).read_until(b'\n', &mut line)?;
                if !line.ends_with(b"\n") {
                    ensure!(size < LINE as usize, "Oversized independent Modbus reply");
                    stream.seek(SeekFrom::Start(offset))?;
                    thread::sleep(Duration::from_millis(20));
                    continue;
                }
                if partial {
                    partial = false;
                    continue;
                }
                if let Record::Read(reply) = decode(line.as_slice())? {
                    pause.push(reply, points)?;
                }
            }
            Ok((pause, started))
        })?;
        let record = Self {
            initial_broker_offset,
            physical_scan_boundaries: pause.scans.len(),
            first_read: pause.scans.first().context("No first paused read")?.0,
            last_read: pause.scans.last().context("No final paused read")?.1,
            pause_ns: u64::try_from(started.elapsed().as_nanos())?,
            scans: pause.scans,
        };
        record.verify()?;
        Ok(record)
    }
}

#[cfg(test)]
#[path = "../../../../../tests/unit/mapped_physical.rs"]
mod tests;
