//! Verify the declared notification and reporting populations against original
//! C stack callbacks. The gateway has no write access to these transcripts.
use super::{
    monitor::{audit, HealthRead},
    sampling::Schedule,
    Client, Family,
};
use crate::verify::{abi::digest, evidence::bounded_bytes};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Serialize;
use serde_json::{json, Value};
use std::{collections::HashSet, path::Path, str};

pub(super) const WAVES: [char; 6] = ['s', 'b', 'a', 'q', 'r', 'o'];

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Issue {
    pub requested: u64,
    pub begin: u64,
    pub applied: u64,
}

pub(super) struct Timeline {
    pub health: Vec<HealthRead>,
    pub issued: [Issue; 6],
    pub sampling: Option<Schedule>,
    pub before: u64,
    pub after: u64,
    pub report: Value,
}

pub(super) fn values<const N: usize>(record: &str) -> AnyhowResult<[u64; N]> {
    let mut fields = record.split_ascii_whitespace();
    let mut numbers = [0; N];
    for word in &mut numbers {
        *word = fields.next().context("Missing station counter")?.parse()?;
    }
    ensure!(fields.next().is_none(), "Extra station field");
    Ok(numbers)
}

pub(super) fn records<'a>(text: &'a str, prefix: &'static str) -> impl Iterator<Item = &'a str> {
    text.lines()
        .filter_map(move |line| line.strip_prefix(prefix))
}

pub(super) fn one<'a>(text: &'a str, prefix: &'static str) -> AnyhowResult<&'a str> {
    let mut rows = records(text, prefix);
    let first = rows
        .next()
        .with_context(|| format!("No {prefix} statement"))?;
    ensure!(rows.next().is_none(), "Repeated {prefix} statement");
    Ok(first)
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
struct Subscription {
    opened: u64,
    removed: u64,
    active: u64,
    complete: u64,
    subscriptions: u64,
    generation: u64,
    read: u64,
    browse: u64,
    write: u64,
    call: u64,
    publish: u64,
    republish: u64,
    faults: u64,
    changes: u64,
    failure: u64,
}

impl Subscription {
    fn counters(record: &str) -> AnyhowResult<(u64, Self)> {
        let [at, opened, removed, active, complete, subscriptions, generation, read, browse, write, call, publish, republish, faults, changes, failure] =
            values(record)?;
        ensure!(
            [write, call, republish, faults, changes, failure] == [0; 6],
            "Unexpected UA operation or error"
        );
        Ok((
            at,
            Self {
                opened,
                removed,
                active,
                complete,
                subscriptions,
                generation,
                read,
                browse,
                write,
                call,
                publish,
                republish,
                faults,
                changes,
                failure,
            },
        ))
    }
}

struct Evidence {
    before: u64,
    after: u64,
    namespace: Option<u64>,
    report: Value,
}

fn ua(text: &str, lane: usize, width: usize, restart: bool, port: u16) -> AnyhowResult<Evidence> {
    let [socket, index, ns, count, generation] = values(one(text, "READY ")?)?;
    ensure!(
        socket == u64::from(port)
            && index == lane as u64
            && count == width as u64
            && generation == u64::from(restart)
            && ns > 0,
        "Wrong UA server identity"
    );
    let mut slots = HashSet::with_capacity(width);
    let mut ids = HashSet::with_capacity(width);
    let mut handles = HashSet::with_capacity(width);
    let mut subscriptions = HashSet::new();
    for published in records(text, "PUBLISHING ") {
        let [sid, ms] = values(published)?;
        ensure!(
            ms == 100 && sid != 0 && subscriptions.insert(sid),
            "Wrong publishing interval"
        );
    }
    for row in records(text, "ITEM ") {
        let [slot, sid, item, handle, ms, queue, discard] = values(row)?;
        ensure!(
            slot < count
                && slots.insert(slot)
                && subscriptions.contains(&sid)
                && item > 0
                && ids.insert((sid, item))
                && handles.insert((sid, handle))
                && ms == 100
                && queue == 4
                && discard == 1,
            "Incorrect UA item identity, sampling or queue"
        );
    }
    ensure!(slots.len() == width, "Missing UA monitored items");
    let (_, registered) = Subscription::counters(one(text, "FACT registered ")?)?;
    let (_, stopped) = Subscription::counters(one(text, "FACT stopped ")?)?;
    ensure!(
        registered.active == count
            && registered.opened == count
            && registered.removed == 0
            && registered.complete == 1
            && registered.generation == 1
            && registered.subscriptions == subscriptions.len() as u64
            && stopped.active == 0
            && stopped.removed == count
            && stopped.opened == count
            && stopped.generation == 1
            && stopped.complete == 1,
        "Invalid monitored item lifetime"
    );
    let states = records(text, "FACT state ")
        .map(Subscription::counters)
        .collect::<AnyhowResult<Vec<_>>>()?;
    let ((before, first), (after, last)) = match states.as_slice() {
        [(_, fresh), a, b]
            if !restart && fresh.opened == 0 && fresh.read == 0 && fresh.browse == 0 =>
        {
            (*a, *b)
        }
        [single] if restart => (*single, *single),
        _ => anyhow::bail!("Unexpected number of UA service boundaries"),
    };
    let mut comparable = first;
    comparable.publish = last.publish;
    ensure!(
        first.active == count
            && first.generation == 1
            && first.removed == 0
            && comparable == last
            && (restart || last.publish > first.publish),
        "Unexpected service traffic during UA observation"
    );
    Ok(Evidence {
        before,
        after,
        namespace: Some(ns),
        report: json!({
            "namespace_index":ns,"revised_sampling_ms":100,"publishing_ms":100,
            "requested_sampling_ms":75,"queue":4,"registered":registered,
            "before":first,"after":last,"retired":stopped
        }),
    })
}

#[derive(Clone, Copy, Debug, Serialize)]
struct Reports {
    connected: u64,
    disconnected: u64,
    active: u64,
    enabled: u64,
    disabled: u64,
    generated: u64,
    gi: u64,
    configured: u64,
    health: u64,
    updates: u64,
}

impl Reports {
    fn counters(record: &str) -> AnyhowResult<(u64, Self)> {
        let [at, connected, disconnected, active, enabled, disabled, generated, gi, overflow, configured, health, updates, errors] =
            values(record)?;
        ensure!(errors == 0 && overflow == 0, "MMS report error or overflow");
        Ok((
            at,
            Self {
                connected,
                disconnected,
                active,
                enabled,
                disabled,
                generated,
                gi,
                configured,
                health,
                updates,
            },
        ))
    }
}

fn mms(text: &str, lane: usize, width: usize, restart: bool) -> AnyhowResult<Evidence> {
    let [port, index, edition, count, sources] = values(one(text, "READY ")?)?;
    ensure!(
        (1025..=65535).contains(&port)
            && index == lane as u64
            && edition == u64::from(restart)
            && count == width as u64
            && sources == count / 250,
        "Unexpected MMS station declaration"
    );
    let states = records(text, "COUNT state ")
        .map(Reports::counters)
        .collect::<AnyhowResult<Vec<_>>>()?;
    let reads = records(text, "READS state ")
        .map(values::<1>)
        .collect::<AnyhowResult<Vec<_>>>()?;
    let ((before, first), (after, last)) = match (states.as_slice(), reads.as_slice()) {
        ([(_, fresh), a, b], [[0], [prior], [current]])
            if !restart && fresh.connected == 0 && prior == current =>
        {
            (*a, *b)
        }
        ([single], [_]) if restart => (*single, *single),
        _ => anyhow::bail!("Unscheduled MMS data access or missing boundary"),
    };
    let (_, stopped) = Reports::counters(one(text, "COUNT stopped ")?)?;
    for state in [first, last, stopped] {
        ensure!(
            state.connected == 1
                && state.enabled == sources
                && state.gi == sources
                && state.configured == first.configured,
            "Wrong MMS association or RCB activation count"
        );
    }
    ensure!(
        first.active == 1
            && last.active == 1
            && last.disabled == 0
            && last.disconnected == 0
            && stopped.active == 0
            && stopped.disabled == sources
            && stopped.disconnected == 1,
        "Invalid RCB retirement"
    );
    if !restart {
        let delta = if lane == 0 { 104 } else { 0 };
        ensure!(
            last.updates.checked_sub(first.updates) == Some(count + delta)
                && last.generated > first.generated,
            "RCB event issuance differs from registered population"
        );
    }
    let mut members = 0;
    for line in records(text, "MEMBER ") {
        let [ordinal, enabled, gi, reports] = values(line)?;
        ensure!(
            ordinal == members && enabled == 1 && gi == 1 && reports >= if restart { 1 } else { 2 },
            "Missing or repeated URCB"
        );
        members += 1;
    }
    ensure!(
        members == sources,
        "Incomplete report control block coverage"
    );
    Ok(Evidence {
        before,
        after,
        namespace: None,
        report: json!({
            "sources":sources,"before":first,"after":last,"retired":stopped,"data_accesses":reads
        }),
    })
}

fn issued(
    text: &str,
    lane: usize,
    proof: &Client,
    width: usize,
    restart: bool,
) -> AnyhowResult<[Issue; 6]> {
    let mut result = [Issue::default(); 6];
    let mut cursor = 0;
    let mut initial = false;
    for entry in records(text, "ISSUED ") {
        let (name, detail) = entry.split_once(' ').context("No issue identity")?;
        let mut name = name.chars();
        let op = name.next().context("Missing event")?;
        ensure!(name.next().is_none(), "Ambiguous event");
        let [begin, end, count] = match proof.protocol {
            Family::Opcua => values(detail)?,
            Family::Iec61850 => {
                let [b, e, n, wall] = values(detail)?;
                ensure!(wall > 0, "Missing IED source timestamp");
                [b, e, n]
            }
        };
        ensure!(begin > 0 && end >= begin, "Backwards issue clock");
        if op == 'i' && proof.protocol == Family::Iec61850 && cursor == 0 && !initial {
            ensure!(count == width as u64, "Incomplete initialization");
            initial = true;
            continue;
        }
        ensure!(
            !restart && WAVES.get(cursor) == Some(&op),
            "Wrong notification order"
        );
        let (expected, first, last) = proof.bursts[cursor];
        let needed = match op {
            'a' => width,
            'b' if lane == 0 => 100,
            _ if lane == 0 => 1,
            _ => 0,
        };
        ensure!(
            expected == op && begin >= first && end < last && count == needed as u64,
            "Incorrect or missing station stimulus"
        );
        result[cursor] = Issue {
            requested: first,
            begin,
            applied: end,
        };
        cursor += 1;
    }
    ensure!(
        cursor == if restart { 0 } else { 6 } && initial == (proof.protocol == Family::Iec61850),
        "Incomplete issuer transcript"
    );
    Ok(result)
}

/// A publisher cost is a diagnostic. It never replaces any part of the
/// measured interval from the first source write to the final host commit.
#[derive(Serialize)]
struct ReportCost {
    cpu_ns: u64,
    wall_ns: u64,
    major_faults: u64,
    minor_faults: u64,
    voluntary_switches: u64,
    involuntary_switches: u64,
}

impl ReportCost {
    fn read(text: &str, lane: usize, wave: Issue) -> AnyhowResult<Self> {
        let [owner, start, end, cpu_ns, major_faults, minor_faults, voluntary_switches, involuntary_switches] =
            values(one(text, "COST ")?)?;
        ensure!(
            owner == lane as u64
                && start == wave.begin
                && end == wave.applied
                && end > start
                && cpu_ns > 0,
            "Missing or substituted IEC 61850 update cost on lane {lane}"
        );
        Ok(Self {
            cpu_ns,
            wall_ns: end - start,
            major_faults,
            minor_faults,
            voluntary_switches,
            involuntary_switches,
        })
    }
}

impl Timeline {
    pub fn load(dir: &Path, lane: usize, width: usize, proof: &Client) -> AnyhowResult<Self> {
        let channel = &proof.channels[lane];
        let mut prior = None;
        let mut timeline = None;
        let mut health = Vec::new();
        let mut output = Vec::new();
        for epoch in 0..=usize::from(lane == 0) {
            let restart = epoch == 1;
            let name = format!("station-{lane}-{epoch}");
            let log = dir.join(format!("{name}.log"));
            let raw = bounded_bytes(&log, 4 * 1024 * 1024)?;
            let text = str::from_utf8(&raw)?;
            ensure!(text.ends_with('\n'), "Incomplete event station output");
            let evidence = match proof.protocol {
                Family::Opcua => ua(text, lane, width, restart, channel.port)?,
                Family::Iec61850 => mms(text, lane, width, restart)?,
            };
            let waves = issued(text, lane, proof, width, restart)?;
            let cost = if proof.protocol == Family::Iec61850 && !restart {
                Some(ReportCost::read(text, lane, waves[2])?)
            } else {
                ensure!(
                    records(text, "COST ").next().is_none(),
                    "Unexpected report update cost"
                );
                None
            };
            let sampling = match proof.protocol {
                Family::Opcua => Some(Schedule::read(
                    text,
                    lane,
                    evidence.before,
                    (!restart).then_some(&waves),
                )?),
                Family::Iec61850 => None,
            };
            if restart {
                ensure!(
                    evidence.before > proof.sealed_ns
                        && (proof.protocol == Family::Iec61850 || prior != evidence.namespace),
                    "Missing separate reconnect or namespace revision"
                );
            } else {
                ensure!(
                    evidence.before < proof.quiet_ns
                        && evidence.after > proof.bursts[5].2
                        && evidence.after <= proof.sealed_ns,
                    "Misaligned sender boundaries"
                );
                prior = evidence.namespace;
            }
            let wire = if proof.protocol == Family::Iec61850 {
                let path = dir.join(format!("{name}.wire"));
                let bytes = bounded_bytes(&path, 1024 * 1024)?;
                if restart {
                    ensure!(bytes.is_empty(), "Unexpected restarted audit")
                }
                let sweep = audit(&bytes, lane, width, channel.previewed_ns)?;
                if !restart {
                    health = sweep.reads;
                }
                sweep.proof
            } else {
                Value::Null
            };
            output.push(json!({"epoch":epoch,"log_sha256":digest(&log)?,"counts":evidence.report,
                "issued_ns":waves.map(|w|w.begin),"source_updated_ns":waves.map(|w|w.applied),
                "sampling":sampling,"full_change_cost":cost,"before_ns":evidence.before,"after_ns":evidence.after,"wire":wire}));
            if !restart {
                timeline = Some((waves, evidence.before, evidence.after, sampling));
            }
        }
        let (issued, before, after, sampling) = timeline.context("Missing initial station")?;
        Ok(Self {
            health,
            issued,
            sampling,
            before,
            after,
            report: Value::Array(output),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn publisher_cpu_is_bound_to_one_real_update_without_discounting_wall_time() -> AnyhowResult<()>
    {
        let burst = Issue {
            requested: 4000,
            begin: 100,
            applied: 140,
        };
        let line = "COST 3 100 140 21 2 33 4 5\n";
        let cost = ReportCost::read(line, 3, burst)?;
        assert_eq!(cost.wall_ns, 40);
        assert_eq!(cost.cpu_ns, 21);
        for invalid in [
            String::new(),
            line.repeat(2),
            line.replace("COST 3", "COST 7"),
            line.replace("140", "139"),
            line.replace("21", "0"),
            line.replace("21", "-1"),
        ] {
            assert!(ReportCost::read(&invalid, 3, burst).is_err());
        }
        Ok(())
    }

    const LIVE: &str = concat!(
        "READY 4840 0 2 2 0\n",
        "FACT state 11 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n",
        "PUBLISHING 5 100\n",
        "ITEM 0 5 42 1001 100 4 1\n",
        "ITEM 1 5 43 1002 100 4 1\n",
        "FACT registered 19 2 0 2 1 1 1 3 0 0 0 8 0 0 0 0\n",
        "FACT state 21 2 0 2 1 1 1 3 0 0 0 10 0 0 0 0\n",
        "FACT state 95 2 0 2 1 1 1 3 0 0 0 15 0 0 0 0\n",
        "FACT stopped 110 2 2 0 1 1 1 3 0 0 0 16 0 0 0 0\n",
    );

    #[test]
    fn a_complete_count_does_not_hide_revised_queues_observer_reads_or_repeated_handles(
    ) -> AnyhowResult<()> {
        let original = ua(LIVE, 0, 2, false, 4840)?;
        assert_eq!(
            (original.before, original.after, original.namespace),
            (21, 95, Some(2))
        );
        for (from, to) in [
            ("ITEM 1 5 43", "ITEM 0 5 43"),
            ("ITEM 1 5 43", "ITEM 1 5 42"),
            ("1002 100 4 1", "1001 100 4 1"),
            ("1002 100 4 1", "1002 500 4 1"),
            ("1002 100 4 1", "1002 100 1 1"),
            ("1002 100 4 1", "1002 100 4 0"),
            ("1 3 0 0 0 15", "1 4 0 0 0 15"),
            ("1 3 0 0 0 15", "1 3 1 0 0 15"),
            ("1 3 0 0 0 15", "1 3 0 1 0 15"),
            ("1 3 0 0 0 15", "1 3 0 0 1 15"),
            ("stopped 110 2 2", "stopped 110 2 1"),
        ] {
            let changed = LIVE.replacen(from, to, 1);
            assert_ne!(changed, LIVE);
            assert!(ua(&changed, 0, 2, false, 4840).is_err(), "accepted {to}");
        }
        Ok(())
    }
}
