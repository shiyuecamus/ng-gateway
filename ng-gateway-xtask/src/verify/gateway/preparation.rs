//! Bind host coverage, C callback ordinals and first use to one preparation identity.
use super::{distribution, number, total, ReferenceProtocol};
use crate::verify::evidence::records;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

const STAGES: [&str; 4] = ["initial", "steady", "reconnect", "reconfigured"];
const FIELDS:&str="event\tphase\tpreparation_id\tconfig_epoch\tsession_epoch\tattempt\tstarted_ns\tfinished_ns\toutcome\thost_allocations\thost_allocated_bytes\timage_allocations\timage_allocated_bytes\tcallbacks";
const MAX: usize = 131_072;
type Allocation = [u64; 2];

fn integer(text: &str) -> AnyhowResult<u64> {
    ensure!(
        text == "0" || !text.starts_with('0'),
        "Noncanonical preparation integer"
    );
    number(text)
}
fn positive(text: &str) -> AnyhowResult<u64> {
    let n = integer(text)?;
    ensure!(n > 0, "Nonpositive preparation identity");
    Ok(n)
}
fn allocation(count: &str, bytes: &str) -> AnyhowResult<Option<Allocation>> {
    if (count, bytes) == ("-", "-") {
        return Ok(None);
    }
    let (n, b) = (integer(count)?, integer(bytes)?);
    ensure!(
        (n == 0) == (b == 0) && n <= b,
        "Invalid preparation allocation"
    );
    Ok(Some([n, b]))
}
fn image(path: &Path) -> AnyhowResult<BTreeMap<u64, Allocation>> {
    let mut observed = BTreeMap::new();
    records(path, |line, text| {
        match line {
            1 => ensure!(
                text == "ng-gateway.foundation.collection-image.v1",
                "Invalid image preparation trace schema"
            ),
            2 => ensure!(
                text == "ordinal\tallocations\tallocated_bytes",
                "Invalid allocation fields"
            ),
            _ => {
                ensure!(
                    line <= MAX + 2 && text.len() < 88,
                    "Excess image allocation rows"
                );
                let fields: Vec<_> = text.split('\t').collect();
                let [id, n, b] = fields.as_slice() else {
                    anyhow::bail!("Missing image fields")
                };
                let id = positive(id)?;
                ensure!(id == line as u64 - 2, "Nonsequential allocator callback");
                observed.insert(id, allocation(n, b)?.context("Missing allocator counters")?);
            }
        }
        Ok(())
    })?;
    ensure!(!observed.is_empty(), "No real image measurements");
    Ok(observed)
}

struct Event {
    stage: usize,
    identity: Option<[u64; 3]>,
    start: u64,
    end: u64,
    result: String,
    host: Option<Allocation>,
    image: Option<Allocation>,
}

#[derive(Default)]
struct Plan {
    host: Option<Event>,
    native: Option<Event>,
    dispatch: Option<Event>,
}

fn read(
    path: &Path,
    candidate: bool,
    mut counters: Option<BTreeMap<u64, Allocation>>,
) -> AnyhowResult<BTreeMap<u64, Plan>> {
    let mut plans = BTreeMap::<u64, Plan>::new();
    let schema = if candidate {
        "ng-gateway.foundation.collection-prepare.v2".to_owned()
    } else {
        ReferenceProtocol::read()?.preparation_schema
    };
    let fields = if candidate {
        format!("{FIELDS}\tcallback_ordinal")
    } else {
        FIELDS.to_owned()
    };
    records(path, |line, text| {
        if line < 3 {
            ensure!(
                text == if line == 1 { &schema } else { &fields },
                "Unexpected preparation trace schema"
            );
            return Ok(());
        }
        ensure!(
            text.len() < 512 && line <= MAX + 2,
            "Oversized preparation trace row"
        );
        let parts: Vec<_> = text.split('\t').collect();
        ensure!(
            parts.len() == if candidate { 15 } else { 14 },
            "Wrong event width"
        );
        let [kind, stage, id, config, session, attempt, start, end, result, hc, hb, ic, ib, calls] =
            &parts[..14]
        else {
            anyhow::bail!("Invalid event")
        };
        let stage = STAGES
            .iter()
            .position(|phase| phase == stage)
            .context("Unknown preparation phase")?;
        let start = integer(start)?;
        let end = integer(end)?;
        ensure!(
            matches!(*result, "ok" | "refused" | "failed")
                && end >= start
                && (*kind == "first_use" || end > start),
            "Invalid preparation outcome or clock"
        );
        let host = allocation(hc, hb)?;
        let mut observed = allocation(ic, ib)?;
        let callback = (*calls != "-").then(|| integer(calls)).transpose()?;
        let ordinal = parts
            .get(14)
            .filter(|v| **v != "-")
            .map(|s| positive(s))
            .transpose()?;
        ensure!(
            ordinal.is_none() || *kind == "native_prepare" && callback == Some(1),
            "Callback ordinal without C entry"
        );
        let plan = plans.entry(positive(id)?).or_default();
        let (slot, identity) = if *kind == "host_coverage" {
            ensure!(
                [*config, *session, *attempt] == ["-"; 3]
                    && observed.is_none()
                    && callback.is_none(),
                "Host plan has a native identity"
            );
            (&mut plan.host, None)
        } else {
            let key = Some([positive(config)?, positive(session)?, positive(attempt)?]);
            match *kind {
                "first_use" => {
                    ensure!(
                        start == end && host.is_none() && observed.is_none() && callback.is_none(),
                        "Invalid first-use observation"
                    );
                    (&mut plan.dispatch, key)
                }
                "native_prepare" => {
                    ensure!(
                        candidate
                            && matches!(callback, Some(0 | 1))
                            && (*result != "ok" || callback == Some(1)),
                        "Invalid native callback count"
                    );
                    if let Some(ref mut images) = counters {
                        if callback == Some(1) {
                            ensure!(observed.is_none(), "Repeated image allocation");
                            observed = Some(
                                images
                                    .remove(&ordinal.context("Missing callback ordinal")?)
                                    .context("Missing or repeated image allocation")?,
                            );
                        }
                    }
                    (&mut plan.native, key)
                }
                _ => anyhow::bail!("Unexpected preparation event"),
            }
        };
        ensure!(
            slot.replace(Event {
                stage,
                identity,
                start,
                end,
                result: result.to_string(),
                host,
                image: observed
            })
            .is_none(),
            "Repeated preparation event"
        );
        Ok(())
    })?;
    ensure!(
        counters.is_none_or(|data| data.is_empty()),
        "Unmatched allocator callbacks"
    );
    Ok(plans)
}

fn summary(rows: &[&Event]) -> AnyhowResult<Value> {
    let mut values = if rows.is_empty() {
        json!({"p50_ns":null,"p95_ns":null,"p99_ns":null,"p100_ns":null})
    } else {
        distribution(rows.iter().map(|row| row.end - row.start).collect())?
    };
    let fields = values.as_object_mut().context("Invalid distribution")?;
    let maximum = fields.remove("p100_ns").context("Missing maximum")?;
    fields.insert("max_ns".to_owned(), maximum);
    values["count"] = json!(rows.len());
    values["allocation"] = json!({"host":null,"image":null});
    for kind in ["host", "image"] {
        let mut count = 0;
        let mut bytes = 0;
        let mut complete = !rows.is_empty();
        for event in rows {
            let Some([n, b]) = (if kind == "host" {
                event.host
            } else {
                event.image
            }) else {
                complete = false;
                break;
            };
            total(&mut count, n)?;
            total(&mut bytes, b)?;
        }
        if complete {
            values["allocation"][kind] = json!({"allocations":count,"allocated_bytes":bytes});
        }
    }
    Ok(values)
}

pub(in crate::verify) fn measure(facts: &Value) -> AnyhowResult<Value> {
    let role = facts["role"].as_str().context("Missing preparation role")?;
    let candidate = role == "candidate";
    let persistent = facts["persistent"]
        .as_bool()
        .context("Missing lifetime policy")?;
    let full = facts["full"]
        .as_bool()
        .context("Missing preparation scope")?;
    let allocations = facts["image"]
        .as_str()
        .map(|s| image(Path::new(s)))
        .transpose()?;
    ensure!(
        (candidate || role == "baseline" && allocations.is_none())
            && (!full || !candidate || allocations.is_some()),
        "Wrong preparation counters"
    );
    let plans = read(
        Path::new(facts["path"].as_str().context("No preparation trace")?),
        candidate,
        allocations,
    )?;
    let mut failures = BTreeMap::<_, usize>::new();
    let mut attempts = BTreeSet::new();
    let mut groups: [Vec<_>; 4] = Default::default();
    let mut complete = true;
    for plan in plans.values() {
        let host = plan.host.as_ref().context("Missing host plan")?;
        if host.result != "ok" {
            ensure!(
                plan.native.is_none() && plan.dispatch.is_none(),
                "Rejected host plan reached dispatch"
            );
            *failures.entry(&host.result).or_default() += 1;
            continue;
        }
        if let Some(native) = &plan.native {
            ensure!(
                native.stage == host.stage && host.end <= native.start,
                "Unbound native phase"
            );
            if native.result != "ok" {
                ensure!(
                    plan.dispatch.is_none(),
                    "Rejected C preparation reached dispatch"
                );
                *failures.entry(&native.result).or_default() += 1;
                continue;
            }
        }
        let first = plan.dispatch.as_ref().context("Missing first use")?;
        let key = first.identity.context("Missing generation")?;
        ensure!(
            first.stage == host.stage && host.end <= first.start && attempts.insert(key),
            "Missing unique first use in original generation"
        );
        if candidate {
            let native = plan.native.as_ref().context("Missing native preparation")?;
            ensure!(
                native.identity == first.identity && native.end <= first.start,
                "Native generation differs from first use"
            );
        }
        if first.result != "ok" {
            *failures.entry(&first.result).or_default() += 1;
            continue;
        }
        complete &= host.host.is_some()
            && plan
                .native
                .as_ref()
                .is_none_or(|r| r.host.is_some() && r.image.is_some());
        groups[host.stage].push((host, plan.native.as_ref(), first, key));
    }
    let mut identity = [None; 4];
    let mut phases = json!({});
    let mut previous = 0;
    for (index, rows) in groups.iter().enumerate() {
        if persistent {
            ensure!(candidate&&rows.len()==usize::from(index!=1),"Persistent Modbus requires a single initial, reconnect and reconfiguration plan and no steady-state preparation");
        } else {
            ensure!(!rows.is_empty(), "Missing preparation phase");
        }
        let mut latest = previous;
        for (host, _, first, [config, session, _]) in rows {
            let pair = (*config, *session);
            ensure!(
                identity[index]
                    .replace(pair)
                    .is_none_or(|prior| prior == pair)
                    && host.start >= previous,
                "Mixed or overlapping generations"
            );
            latest = latest.max(first.end);
        }
        previous = latest;
        let hosts = rows.iter().map(|r| r.0).collect::<Vec<_>>();
        let drivers = rows.iter().filter_map(|r| r.1).collect::<Vec<_>>();
        phases[STAGES[index]] = json!({"config_epoch":identity[index].map(|i|i.0),"session_epoch":identity[index].map(|i|i.1),"host_coverage":summary(&hosts)?,"native_prepare":if candidate{summary(&drivers)?}else{Value::Null}});
    }
    let [Some(start), steady, Some(reconnect), Some(changed)] = identity else {
        anyhow::bail!("Missing generation")
    };
    ensure!(
        (persistent || steady == Some(start))
            && start.0 == reconnect.0
            && reconnect.1 > start.1
            && changed.0 > reconnect.0,
        "Wrong preparation generation transition"
    );
    ensure!(
        !full || (failures.is_empty() && complete),
        "Incomplete allocations or failed preparation"
    );
    Ok(json!({"role":role,"phases":phases,"allocation_complete":complete,"failures":failures}))
}
