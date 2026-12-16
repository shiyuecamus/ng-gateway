//! Recompute throughput from counts and elapsed nanoseconds. Never round before a decision.
use super::{
    acquisition::Workload as Host,
    attempts::PAIRS,
    matrix::Coordinate,
    mqtt::Workload as Broker,
    reference::{Scope, Shape},
    Role, SECOND,
};
use crate::verify::{evidence::read_json, Comparison};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{cmp::Ordering, fs, path::Path};
use toml_edit::DocumentMut;

/// The approved coordinate selects the counters. Current fixed input always
/// requires real confirmations. Only the frozen read-only importer can supply
/// the historical comparison without that obligation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Metric {
    Ingress,
    Accepted,
    SlowSink,
    Changes(Shape),
    ArchivedChanges,
    Preparation,
}

impl From<Coordinate> for Metric {
    fn from(key: Coordinate) -> Self {
        match key {
            Coordinate::Host(Host::Zero(_)) => Self::Ingress,
            Coordinate::Host(Host::Preparation) => Self::Preparation,
            Coordinate::Broker(Broker::SlowSink) => Self::SlowSink,
            Coordinate::Broker(Broker::Dirty(shape)) => Self::Changes(shape),
            Coordinate::Host(Host::Native | Host::Monitor(_) | Host::Snapshot)
            | Coordinate::Mapping(_)
            | Coordinate::Broker(Broker::FanOut(_)) => Self::Accepted,
        }
    }
}

impl Metric {
    pub(super) fn confirmations(self) -> Option<Shape> {
        match self {
            Self::Changes(shape) if shape.scope == Scope::FixedDirty => Some(shape),
            _ => None,
        }
    }
    fn marker(self) -> &'static str {
        match self {
            Self::Ingress | Self::Preparation => "matching_thermal_observations",
            _ => "thermal_match",
        }
    }
}

#[derive(Clone, Copy)]
enum Counter {
    Accepted,
    Slow,
    Confirmed,
}

/// Compare borrowed windows. Only the producer takes ownership of the original
/// measurements, while replay checks the recorded decisions without cloning them.
pub(super) struct Decision {
    pub(super) summary: Value,
    metric: Metric,
    thermal: Vec<Option<bool>>,
}

impl Decision {
    pub(super) fn publish(mut self, mut trials: Value) -> AnyhowResult<Value> {
        let rows = trials
            .as_array_mut()
            .context("Missing paired measurements")?;
        ensure!(
            rows.len() == self.thermal.len(),
            "Changed number of thermal decisions"
        );
        for (row, observed) in rows.iter_mut().zip(self.thermal) {
            if let Some(value) = observed {
                row[self.metric.marker()] = json!(value);
            }
        }
        self.summary["pairs"] = trials;
        Ok(self.summary)
    }

    pub(super) fn review(&self, row: &Value) -> AnyhowResult<()> {
        let trials = row["pairs"]
            .as_array()
            .context("Missing thermal observations")?;
        ensure!(
            trials.len() == self.thermal.len()
                && trials
                    .iter()
                    .zip(&self.thermal)
                    .all(|(pair, value)| value.is_some_and(|v| pair[self.metric.marker()] == v)),
            "Different or failed thermal match"
        );
        for (field, observed) in self.summary.as_object().context("Missing comparison")? {
            ensure!(
                row.get(field) == Some(observed),
                "Changed {:?} field {field} after recomputation",
                self.metric
            );
        }
        Ok(())
    }
}

const ROLES: [Role; 2] = [Role::Baseline, Role::Candidate];
const MINIMUM_PERCENT: u64 = 95;
const OPTIMIZATION_PERCENT: u64 = 110;
const HISTORICAL_MAXIMUM_PERCENT: u64 = 105;

#[derive(Clone, Copy)]
struct Rate {
    amount: u128,
    duration: u128,
}

impl Rate {
    fn sample(count: &Value, duration: &Value) -> AnyhowResult<Self> {
        let amount = count.as_u64().context("Invalid observation count")?.into();
        let duration = duration
            .as_u64()
            .filter(|d| *d > 0)
            .context("Invalid observed duration")?
            .into();
        Ok(Self { amount, duration })
    }

    fn midpoint(self, other: Self) -> AnyhowResult<Self> {
        let amount = (self.amount * other.duration)
            .checked_add(other.amount * self.duration)
            .context("Rate numerator overflow")?;
        let duration = (self.duration * other.duration)
            .checked_mul(2)
            .context("Rate denominator overflow")?;
        Ok(Self { amount, duration })
    }

    fn value(self) -> f64 {
        self.amount as f64 / self.duration as f64
    }

    /// Compare positive rational numbers by quotient and remainder. This also handles
    /// even-sized subsets where the cross product of two medians would exceed u128.
    fn compare(self, other: Self) -> Ordering {
        let (mut a, mut b, mut c, mut d) =
            (self.amount, self.duration, other.amount, other.duration);
        let mut inverse = false;
        loop {
            let mut order = (a / b).cmp(&(c / d));
            if order == Ordering::Equal {
                let (left, right) = (a % b, c % d);
                if left != 0 && right != 0 {
                    (a, b, c, d) = (b, left, d, right);
                    inverse = !inverse;
                    continue;
                }
                order = left.cmp(&right);
            }
            return if inverse { order.reverse() } else { order };
        }
    }

    fn times(self, n: u64) -> AnyhowResult<Self> {
        Ok(Self {
            amount: self
                .amount
                .checked_mul(u128::from(n))
                .context("Scaled rate overflow")?,
            duration: self.duration,
        })
    }

    fn median(mut rows: Vec<Self>) -> AnyhowResult<Self> {
        ensure!(!rows.is_empty(), "Empty observations");
        rows.sort_unstable_by(|a, b| a.compare(*b));
        let mid = rows.len() / 2;
        if rows.len().is_multiple_of(2) {
            rows[mid - 1].midpoint(rows[mid])
        } else {
            Ok(rows[mid])
        }
    }
}

fn temperature(row: &Value, zero: bool) -> Option<&str> {
    if zero {
        if row["state"] != "OBSERVED" {
            return None;
        }
    } else if row["state"] != "PASSED" {
        return None;
    }
    if row.get("exit_code").is_some_and(|v| v != 0) {
        return None;
    }
    let edges = &row[if zero { "process" } else { "resources" }];
    let first = edges["start"]["thermal_state"]
        .as_str()
        .filter(|s| !s.is_empty())?;
    (edges["end"]["thermal_state"] == first).then_some(first)
}

pub(crate) fn validate_policy(policy: &Value, zero: bool) -> AnyhowResult<()> {
    ensure!(policy["minimum_pairs"]==5&&policy["throughput_retained_percent_minimum"]==95&&(!zero||(policy["historical_zero_rules_ingress_p99_ratio_percent_maximum"]==105&&policy["zero_rules_ingress_p99_optimization_target_percent"]==110)),
        "Zero-rule policy differs from the approved 5 pairs, 95% throughput, and 105%/110% latency limits");
    Ok(())
}

fn retained(base: Rate, candidate: Rate, floor: u64) -> AnyhowResult<bool> {
    Ok(base.amount > 0 && candidate.times(100)?.compare(base.times(floor)?) != Ordering::Less)
}

fn common(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

fn ratio(rates: &[Rate; 2]) -> AnyhowResult<Option<f64>> {
    let [base, current] = *rates;
    if base.amount == 0 {
        return Ok(None);
    }
    let shared_count = common(base.amount, current.amount);
    let shared_duration = common(base.duration, current.duration);
    let numerator = (current.amount / shared_count)
        .checked_mul(base.duration / shared_duration)
        .context("Rate ratio overflow")?;
    let denominator = (base.amount / shared_count)
        .checked_mul(current.duration / shared_duration)
        .context("Rate ratio overflow")?;
    Ok(Some(numerator as f64 / denominator as f64))
}

fn medians(samples: &[[Rate; 2]]) -> AnyhowResult<[Rate; 2]> {
    let one = |i: usize| Rate::median(samples.iter().map(|row| row[i]).collect());
    Ok([one(0)?, one(1)?])
}

fn thresholds(root: &Path, shape: Shape) -> AnyhowResult<u64> {
    let tolerance: Value = read_json(
        &root.join("ng-gateway-xtask/verification/performance/mqtt-confirmation-tolerance.json"),
    )?;
    ensure!(
        tolerance
            == json!({"sdk_version":"0.3.0","points":1000,"changed":100,"minimum_retained_percent":90}),
        "Unapproved MQTT tolerance"
    );
    let manifest = root.join("ng-gateway-sdk/Cargo.toml");
    ensure!(
        manifest.canonicalize()? == manifest && manifest.is_file(),
        "Untrusted SDK version source"
    );
    let version = fs::read_to_string(manifest)?.parse::<DocumentMut>()?;
    let version = version
        .get("package")
        .and_then(|p| p.get("version"))
        .and_then(|v| v.as_str())
        .context("Missing SDK version")?;
    Ok(
        if version == "0.3.0"
            && shape.scope == Scope::FixedDirty
            && shape.points == 1000
            && shape.changed == 100
        {
            90
        } else {
            MINIMUM_PERCENT
        },
    )
}

fn samples(rows: &[&Value], counter: Counter) -> AnyhowResult<Vec<[Rate; 2]>> {
    rows.iter()
        .map(|pair| {
            let read = |role: Role| {
                let row = &pair["results"][role.name()];
                let count = match counter {
                    Counter::Accepted => &row["accepted_points"],
                    Counter::Slow => &row["destinations"][1]["accepted"],
                    Counter::Confirmed => &row["confirmed_dirty_points"],
                };
                Rate::sample(count, &row["window_ns"])
            };
            Ok([read(Role::Baseline)?, read(Role::Candidate)?])
        })
        .collect()
}

fn zero_rates(frames: &Value) -> AnyhowResult<([Rate; 2], [Rate; 2])> {
    let role = |key: &str| {
        let data = frames[key]
            .as_array()
            .context("Missing ingress measurements")?;
        let rates = data
            .iter()
            .map(|row| Rate::sample(&row["accepted"], &row["duration_ns"]))
            .collect::<AnyhowResult<Vec<_>>>()?;
        let latency = data
            .iter()
            .map(|row| Rate::sample(&row["p99_ns"], &json!(1)))
            .collect::<AnyhowResult<Vec<_>>>()?;
        Ok::<_, AnyhowError>((Rate::median(rates)?, Rate::median(latency)?))
    };
    let (a, b) = role("baseline")?;
    let (c, d) = role("candidate")?;
    ensure!(
        [a, b, c, d].iter().all(|s| s.amount > 0),
        "Zero-rule observations have no measurable throughput or ingress p99"
    );
    Ok(([a, c], [b, d]))
}

pub(super) fn decision(frames: &Value, policy: &Value, report: &Value) -> AnyhowResult<()> {
    let result = zero(&json!({"frames":frames,"policy":policy}))?;
    ensure!(
        result[0] == *report,
        "Final zero-rule decision differs from its verified raw observations"
    );
    Ok(())
}

pub(in crate::verify) fn zero(facts: &Value) -> AnyhowResult<Value> {
    validate_policy(&facts["policy"], true)?;
    let frames = &facts["frames"];
    ensure!(
        frames["baseline"]
            .as_array()
            .zip(frames["candidate"].as_array())
            .is_some_and(|(a, b)| a.len() == b.len() && a.len() >= PAIRS),
        "Too few independent zero-rule comparison pairs"
    );
    let (rates, p99) = zero_rates(frames)?;
    ensure!(
        retained(rates[0], rates[1], MINIMUM_PERCENT)?,
        "Zero-rule measured throughput is below its hard minimum"
    );
    let meets = p99[1]
        .times(100)?
        .compare(p99[0].times(OPTIMIZATION_PERCENT)?)
        != Ordering::Greater;
    let report = json!({"state":"pair_evidence_verified","throughput_ratio":ratio(&rates)?,"ingress_p99":{
        "baseline_ns":p99[0].value(),"candidate_ns":p99[1].value(),"absolute_delta_ns":(p99[1].value()-p99[0].value()).abs(),"ratio":ratio(&p99)?,
        "optimization_target_percent":OPTIMIZATION_PERCENT,"target_status":if meets{"target_met"}else{"target_exceeded"},
        "tracking_status":if meets{"not_required"}else{"deviation_recorded"}}});

    let baseline = rates[0].times(SECOND)?.value();
    let candidate = rates[1].times(SECOND)?.value();
    if let Some(observed) = facts.get("historical") {
        let state = if p99[1]
            .times(100)?
            .compare(p99[0].times(HISTORICAL_MAXIMUM_PERCENT)?)
            == Ordering::Greater
        {
            "THRESHOLD_FAILED"
        } else {
            "PASSED"
        };
        ensure!(
            observed["terminal"] == state
                && observed["throughput_ratio"] == report["throughput_ratio"]
                && observed["ingress_p99_ratio"] == report["ingress_p99"]["ratio"]
                && observed["baseline_medians"]
                    == json!({"points_per_second":baseline,"ingress_p99_ns":p99[0].value()})
                && observed["candidate_medians"]
                    == json!({"points_per_second":candidate,"ingress_p99_ns":p99[1].value()}),
            "Historical Modbus terminal or summary differs from the original paired observations"
        );
        return Ok(json!({"terminal":state,"summary":report}));
    }
    Ok(
        json!([report,{"baseline":baseline,"candidate":candidate},{"baseline":p99[0].value(),"candidate":p99[1].value()}]),
    )
}

fn zero_summary(rows: &[&Value], observed: usize, policy: &Value) -> AnyhowResult<Value> {
    let mut report = json!({"observed_pairs":observed,"thermally_matched_pairs":rows.len(),"pair_medians":{},"comparison":{}});
    if rows.is_empty() {
        return Ok(report);
    }
    let mut frames = json!({});
    for role in ROLES {
        frames[role.name()] = json!(rows
            .iter()
            .map(|row| &row["measured"][role.name()]["ingress"])
            .collect::<Vec<_>>());
    }
    let (rates, p99) = zero_rates(&frames)?;
    for (index, role) in ROLES.iter().enumerate() {
        report["pair_medians"][role.name()] = json!({"median_points_per_second":rates[index].times(SECOND)?.value(),"median_ingress_p99_ns":p99[index].value()});
    }
    report["comparison"] = json!({"throughput_ratio":ratio(&rates)?,"ingress_p99_ratio":ratio(&p99)?,"ingress_p99_delta_ns":p99[1].value()-p99[0].value(),
        "meets_minimum_throughput":(rows.len()>=PAIRS).then_some(retained(rates[0],rates[1],MINIMUM_PERCENT)?),
        "meets_ingress_p99_target":(rows.len()>=PAIRS).then_some(p99[1].times(100)?.compare(p99[0].times(OPTIMIZATION_PERCENT)?)!=Ordering::Greater)});
    if report["comparison"]["meets_minimum_throughput"] == true {
        report["zero_rules"] = zero(&json!({"frames":frames,"policy":policy}))?[0].take();
    }
    Ok(report)
}

pub(super) fn compare(
    root: &Path,
    metric: Metric,
    policy: &Value,
    pairs: &[Value],
) -> AnyhowResult<Decision> {
    let zero = metric == Metric::Ingress;
    validate_policy(policy, zero)?;
    if metric == Metric::Preparation {
        return preparation(pairs);
    }
    let group = if zero { "measured" } else { "results" };
    let mut thermal = Vec::with_capacity(pairs.len());
    let mut observed = 0;
    let mut matched = Vec::new();
    for (i, row) in pairs.iter().enumerate() {
        let order = Role::order(i + 1);
        ensure!(
            row["pair"] == i + 1
                && row["order"] == json!(order)
                && row[group]
                    .as_object()
                    .is_some_and(|s| s.len() == ROLES.len()
                        && ROLES.iter().all(|&side| s.contains_key(side.name()))),
            "Unmatched or out-of-order comparison pair {}",
            i + 1
        );
        let states = ROLES.map(|side| temperature(&row[group][side.name()], zero));
        let qualified = states[0].is_some() && states[0] == states[1];
        let present = !zero
            || ROLES
                .iter()
                .all(|side| row[group][side.name()]["state"] == "OBSERVED");
        observed += usize::from(present);
        thermal.push(present.then_some(qualified));
        if qualified {
            matched.push(row);
        }
    }
    let summary = if zero {
        zero_summary(&matched, observed, policy)?
    } else {
        let enough = matched.len() >= PAIRS;
        let rates = samples(&matched, Counter::Accepted)?;
        let host = (!rates.is_empty()).then(|| medians(&rates)).transpose()?;
        let meets = if let Some([a, b]) = host {
            retained(a, b, MINIMUM_PERCENT)?
        } else {
            false
        };
        let mut complete = enough && meets;
        let mut value = json!({"thermally_matched_pairs":matched.len(),"throughput_ratio":host.as_ref().map(ratio).transpose()?.flatten(),"meets_minimum_throughput":meets});
        if metric == Metric::SlowSink {
            let rates = samples(&matched, Counter::Slow)?;
            let rate = (!rates.is_empty()).then(|| medians(&rates)).transpose()?;
            value["slow_throughput_ratio"] = json!(rate.as_ref().map(ratio).transpose()?.flatten());
            complete &= if let Some([a, b]) = rate {
                retained(a, b, MINIMUM_PERCENT)?
            } else {
                false
            };
        }
        if matches!(metric, Metric::Changes(_) | Metric::ArchivedChanges) {
            let rates = samples(&matched, Counter::Confirmed)?;
            let rate = (!rates.is_empty()).then(|| medians(&rates)).transpose()?;
            let confirmed = rate.as_ref().map(ratio).transpose()?.flatten();
            value["confirmed_throughput_ratio"] = json!(confirmed);
            if let Some(shape) = metric.confirmations() {
                let floor = thresholds(root, shape)?;
                let mut supported = 0;
                for [a, b] in &rates {
                    supported += usize::from(retained(*a, *b, floor)?);
                }
                let verdict = match rate {
                    Some([a, b]) if enough && a.amount > 0 => {
                        if retained(a, b, MINIMUM_PERCENT)? {
                            "target_met"
                        } else if !retained(a, b, floor)? {
                            "below_minimum"
                        } else if supported * 2 <= rates.len() {
                            "insufficient_pair_support"
                        } else {
                            "within_release_tolerance"
                        }
                    }
                    _ => "insufficient_evidence",
                };
                let ok = matches!(verdict, "target_met" | "within_release_tolerance");
                value["mqtt_confirmation_policy"] = json!({"target_percent":MINIMUM_PERCENT,"minimum_percent":floor,"matched_pairs":rates.len(),"pairs_at_minimum":supported,"verdict":verdict});
                value["meets_minimum_confirmed_throughput"] = json!(ok);
                complete &= ok;
            }
        }
        value["complete"] = json!(complete);
        value
    };
    Ok(Decision {
        summary,
        metric,
        thermal,
    })
}

fn preparation(rows: &[Value]) -> AnyhowResult<Decision> {
    let mut thermal = Vec::with_capacity(rows.len());
    let mut rates = Vec::new();
    let mut no_failed_plans = true;
    let mut allocations = true;
    for (i, row) in rows.iter().enumerate() {
        let order = Role::order(i + 1);
        ensure!(
            row["pair"] == i + 1 && row["order"] == json!(order),
            "Invalid preparation order"
        );
        let mut samples = Vec::new();
        let mut temperatures = Vec::new();
        for role in ROLES {
            let record = &row["results"][role.name()];
            ensure!(record["role"] == role.name(), "Wrong preparation role");
            let edges = record["thermal_observations"]
                .as_array()
                .context("Missing preparation temperature")?;
            ensure!(edges.len() == 2, "Expected thermal endpoints");
            temperatures.extend(
                edges
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty()),
            );
            no_failed_plans &= record["failures"] == json!({});
            allocations &= record["allocation_complete"] == true;
            let throughput = &record["throughput"];
            samples.push(Rate::sample(
                &throughput["accepted_samples"],
                &throughput["window_ns"],
            )?);
        }
        let matched = temperatures.len() == 4 && temperatures.windows(2).all(|w| w[0] == w[1]);
        thermal.push(Some(matched));
        if matched {
            rates.push([samples[0], samples[1]]);
        }
    }
    let enough = rates.len() >= PAIRS;
    let centers = (!rates.is_empty()).then(|| medians(&rates)).transpose()?;
    let passes = if let Some([a, b]) = centers {
        retained(a, b, MINIMUM_PERCENT)?
    } else {
        false
    };
    Ok(Decision {
        metric: Metric::Preparation,
        thermal,
        summary: json!({"minimum_pairs_met":enough,"thermally_matched_pairs":rates.len(),
        "throughput_ratio":centers.as_ref().map(ratio).transpose()?.flatten(),"meets_minimum_throughput":passes,
        "zero_failed_phases":no_failed_plans,"allocator_counters_complete":allocations,
        "complete":enough&&passes&&no_failed_plans&&allocations}),
    })
}

pub(in crate::verify) fn lifecycle(facts: &Value) -> AnyhowResult<Value> {
    super::method::verify_guard(&facts["method"])?;
    validate_policy(&facts["policy"], true)?;
    let mut centers = json!({});
    let mut reference = Rate {
        amount: 0,
        duration: 1,
    };
    for (cohort, windows) in [
        ("foundation-cancellation-evaluation", 5),
        ("lifecycle-registered-preflight", 4),
    ] {
        let rows = facts["method"]["original_cohorts"][cohort]["original_points_per_second"]
            .as_array()
            .context("Missing historical windows")?;
        ensure!(rows.len() == windows, "Wrong original cohort");
        let center = Rate::median(
            rows.iter()
                .map(|r| Rate::sample(r, &json!(1)))
                .collect::<AnyhowResult<Vec<_>>>()?,
        )?;
        ensure!(center.amount > 0, "No historical reference");
        centers[cohort] = json!(center.value());
        if center.compare(reference) == Ordering::Greater {
            reference = center;
        }
    }
    let mut samples = Vec::new();
    for pair in facts["scale"]["pairs"]
        .as_array()
        .context("No lifecycle measurement")?
    {
        if pair["matching_thermal_observations"] != true {
            continue;
        }
        let ingress = &pair["measured"]["candidate"]["ingress"];
        samples.push(Rate::sample(&ingress["accepted"], &ingress["duration_ns"])?.times(SECOND)?);
    }
    let meets = if samples.len() >= PAIRS {
        Some(retained(
            reference,
            Rate::median(samples)?,
            MINIMUM_PERCENT,
        )?)
    } else {
        None
    };
    let combined =
        meets.map(|ok| ok && facts["scale"]["comparison"]["meets_minimum_throughput"] == true);
    Ok(
        json!({"combined":combined,"original_rate_guard":{"original_cohort_medians_points_per_second":centers,"reference_points_per_second":reference.value(),"minimum_candidate_points_per_second":reference.times(MINIMUM_PERCENT)?.value()/100.0,"meets_minimum":meets}}),
    )
}

pub(super) fn limited(
    suite: Comparison,
    shape: Shape,
    rounds: &[Value],
    limit: &Value,
) -> AnyhowResult<Value> {
    let expected = match (shape.points, shape.changed) {
        (10000, 1) => 3,
        (100000, 1) => 1,
        (100000, 100) => 0,
        _ => anyhow::bail!("Unapproved candidate-only coordinate"),
    };
    ensure!(
        matches!(suite, Comparison::Foundation | Comparison::Lifecycle)
            && shape.scope == Scope::FixedDirty
            && rounds.len() == PAIRS
            && limit["original_valid_pairs"] == expected
            && limit["points"] == shape.points
            && limit["changed"] == shape.changed,
        "Historical limitation is not applicable"
    );
    let mut valid = Vec::new();
    for (i, round) in rounds.iter().enumerate() {
        ensure!(
            round["round"] == i + 1
                && round["order"] == json!(["candidate"])
                && round["results"]
                    .as_object()
                    .is_some_and(|items| items.len() == 1 && items.contains_key("candidate")),
            "Unexpected candidate-only ordering"
        );
        let actual = &round["results"]["candidate"];
        if temperature(actual, false).is_some() {
            valid.push(actual);
        }
    }
    let mut summary = Value::Null;
    if !valid.is_empty() {
        summary = json!({});
        for (key, field) in [
            ("committed_points_per_second", "accepted_points"),
            ("mqtt_confirmed_points_per_second", "confirmed_dirty_points"),
            ("subsequent_value_replacements", "superseded_ids"),
            ("ending_rss_bytes", "rss_bytes"),
            ("ending_threads", "threads"),
            ("ending_file_descriptors", "open_file_descriptors"),
        ] {
            let mut values = Vec::new();
            for row in &valid {
                let value = match field {
                    "accepted_points" | "confirmed_dirty_points" => {
                        Rate::sample(&row[field], &row["window_ns"])?
                    }
                    "superseded_ids" => {
                        let n = if let Some(rows) = row[field].as_array() {
                            rows.len() as u64
                        } else {
                            row["replacement_count"]
                                .as_u64()
                                .context("No replacement count")?
                        };
                        Rate::sample(&json!(n), &json!(1))?
                    }
                    _ => Rate::sample(&row["resources"]["end"][field], &json!(1))?,
                };
                values.push(value);
            }
            let center = Rate::median(values)?;
            summary[key] = if field.ends_with("points") {
                json!(center.times(SECOND)?.value())
            } else if center.amount.is_multiple_of(center.duration) {
                json!(center.amount / center.duration)
            } else {
                json!(center.value())
            };
        }
    }
    let mut subset = limit["original_pair_subset"].clone();
    ensure!(subset.is_object(), "No historical subset");
    subset["valid_pairs"] = json!(expected);
    Ok(
        json!({"baseline_status":"limited","original_valid_pairs":expected,"thermally_matched_pairs":expected,
        "original_failure":limit["original_failure"],"original_pair_subset":subset,"throughput_ratio":null,
        "confirmed_throughput_ratio":null,"successful_candidate_rounds":valid.len(),
        "candidate_medians":summary,"complete":valid.len()==rounds.len()&&valid.len()>=PAIRS}),
    )
}

#[cfg(test)]
mod tests {
    use super::{compare, ratio, retained, Metric, Rate};
    use anyhow::{Context, Result as AnyhowResult};
    use serde_json::json;
    use std::path::Path;
    #[test]
    fn identical_windows_preserve_boundary_decisions() -> AnyhowResult<()> {
        let measure = |amount| Rate {
            amount,
            duration: 1_000_000_000,
        };
        assert_eq!(ratio(&[measure(10000), measure(9000)])?, Some(0.9));
        assert!(retained(measure(10000), measure(9500), 95)?);
        assert!(!retained(
            measure(10_000_000_000_000_000),
            measure(9_499_999_999_999_999),
            95
        )?);
        Ok(())
    }
    #[test]
    fn rejected_and_unmatched_runs_do_not_supply_windows() -> AnyhowResult<()> {
        let good = json!({"state":"PASSED","accepted_points":1,"window_ns":3,"resources":{"start":{"thermal_state":"ok"},"end":{"thermal_state":"ok"}}});
        let mut input = json!({"metric":"accepted","policy":{"minimum_pairs":5,"throughput_retained_percent_minimum":95},
            "pairs":[{"pair":1,"order":["baseline","candidate"],"results":{"baseline":good,"candidate":good}}]});
        let here = Path::new(".");
        let measured = |value: &serde_json::Value| -> AnyhowResult<serde_json::Value> {
            Ok(compare(
                here,
                Metric::Accepted,
                &value["policy"],
                value["pairs"].as_array().context("Missing pairs")?,
            )?
            .summary)
        };
        assert_eq!(measured(&input)?["thermally_matched_pairs"], 1);
        input["pairs"][0]["results"]["candidate"]["resources"]["end"]["thermal_state"] =
            json!("hot");
        assert_eq!(measured(&input)?["thermally_matched_pairs"], 0);
        input["pairs"][0]["results"]["candidate"] = good;
        input["pairs"][0]["results"]["baseline"]["exit_code"] = json!(1);
        assert_eq!(measured(&input)?["thermally_matched_pairs"], 0);
        input["pairs"][0]["pair"] = json!(2);
        assert!(measured(&input).is_err());
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/confirmation_policy.rs"]
mod confirmations;
