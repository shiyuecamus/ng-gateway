//! Distinct event contract for software IEC 61850 reports and OPC UA subscriptions.
//! The fixed-cadence IEC 104 / Modbus acceptance gates never use these event totals.

mod build;
mod monitor;
mod relay;
mod samples;
mod sampling;
mod source;

use self::{build::Issuer, source::Timeline};
use super::{
    images::{frozen::Assembly, DriverInput},
    install, registered,
    resources::{self, Snapshot},
    Images, Inputs, Mode, TrialHost, PAIRS,
};
use crate::{
    verify::{
        abi::digest,
        evidence::{bounded_bytes, decode, read_json},
        execution::{RunContext, ServiceExit},
        peer::Peer,
        receipts,
    },
    workspace_root,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use chrono::DateTime;
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    env,
    fs::{self, File},
    os::unix::{fs::MetadataExt, net::UnixDatagram},
    path::{Path, PathBuf},
    thread,
    time::Duration,
};
use tempfile::Builder;
use uuid::Uuid;

const REGISTRY_DIR: &str = "ng-gateway-xtask/verification/performance/commissioning-events";
const REGISTRY_SHA256: &str = "f1d1ad6e5840234a43d847aa370b779c5cd817f597fe806c93829cab8c0844a4";
const PHASES: [&str; 5] = ["start", "installed", "from", "until", "closing"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Family {
    Opcua,
    Iec61850,
}

impl Family {
    fn driver_input(self) -> DriverInput {
        match self {
            Self::Opcua => DriverInput::Workspace,
            Self::Iec61850 => DriverInput::MmsReceipts,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Opcua => "opcua",
            Self::Iec61850 => "iec61850",
        }
    }

    fn coordinates(self, points: usize) -> AnyhowResult<(usize, usize)> {
        match (self, points) {
            (_, 1000) => Ok((1, 1000)),
            (_, 10000) => Ok((10, 1000)),
            (Self::Opcua, 100000) => Ok((10, 10000)),
            (Self::Iec61850, 100000) => Ok((25, 4000)),
            _ => anyhow::bail!("Unknown event population"),
        }
    }
}

#[derive(Args)]
pub(crate) struct Options {
    /// Reference generation prepared by the current verifier.
    #[arg(long)]
    peers: PathBuf,
    /// The independent publisher to build. No network address can be supplied.
    #[arg(long, value_enum)]
    protocol: Family,
    /// Exactly 1000, 10000 or 100000 registered points.
    #[arg(long)]
    points: usize,
    /// Optional unmodified reference Git checkout at the exact approved commit.
    #[arg(long)]
    checkout: Option<PathBuf>,
    /// Independently approved receipt digest for a harness-only remeasurement.
    #[arg(long)]
    assembly: Option<Assembly>,
    /// Single observation run with an independent source.
    #[arg(long)]
    probe: bool,
    /// One diagnostic pair in the same software installation generation.
    #[arg(long, conflicts_with = "probe")]
    diagnostic_pair: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Installed {
    channel: i32,
    first_device: i32,
    port: u16,
    change: Uuid,
    run: Uuid,
    qualified: usize,
    origin: Value,
    opened_ns: u64,
    staged_ns: u64,
    previewed_ns: u64,
    activated_ns: u64,
    verified_ns: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Client {
    protocol: Family,
    points: usize,
    observe: bool,
    channels: Vec<Installed>,
    quiet_ns: u64,
    bursts: [(char, u64, u64); 6],
    sealed_ns: u64,
    snapshot: Value,
    accounting: [Value; 5],
}

impl Client {
    fn validate(&self, selected: &Options, observe: bool) -> AnyhowResult<usize> {
        let (lanes, width) = selected.protocol.coordinates(selected.points)?;
        ensure!(
            self.protocol == selected.protocol
                && self.points == selected.points
                && observe == self.observe
                && self.channels.len() == lanes,
            "Changed event contract"
        );
        let mut seen = HashSet::new();
        let mut ports = HashSet::new();
        let mut channels = HashSet::new();
        let mut previous = 0;
        for node in &self.channels {
            ensure!(
                node.channel > 0
                    && node.first_device > 0
                    && channels.insert(node.channel)
                    && node.port > 1024
                    && ports.insert(node.port)
                    && !node.change.is_nil()
                    && !node.run.is_nil()
                    && seen.insert(node.change)
                    && seen.insert(node.run)
                    && node.qualified == width,
                "Invalid registration identity or incomplete first observations"
            );
            let series = [
                previous,
                node.opened_ns,
                node.staged_ns,
                node.previewed_ns,
                node.activated_ns,
                node.verified_ns,
            ];
            ensure!(
                series.windows(2).all(|v| v[0] < v[1]),
                "Invalid activation timing"
            );
            match self.protocol {
                Family::Iec61850 => ensure!(
                    node.origin["report_sources"] == width / 250
                        && node.origin["asset"]
                            .as_str()
                            .is_some_and(|value| value.len() == 64),
                    "Unidentified RCB origin"
                ),
                Family::Opcua => ensure!(
                    node.origin["entries"] == width
                        && node.origin["namespace_uri"] == "urn:ng:changes",
                    "Unknown subscription population"
                ),
            }
            previous = node.verified_ns;
        }
        for capture in &self.accounting {
            let memory = &capture["memory"];
            ensure!(
                memory["managed_bytes_limit"] == "536870912"
                    && memory["driver_model_bytes_limit"] == "536870912"
                    && capture["southward"]["stagingUsedBytes"].is_string(),
                "Resource ceilings changed or missing process snapshot"
            );
        }
        ensure!(
            self.quiet_ns > previous
                && self.bursts[0]
                    .1
                    .checked_sub(self.quiet_ns)
                    .is_some_and(|elapsed| elapsed >= 850_000_000),
            "Missing no-event boundary"
        );
        let mut cursor = self.quiet_ns;
        for (i, &(name, begin, end)) in self.bursts.iter().enumerate() {
            let delay = [800, 900, 3200, 900, 900, 1000][i] * 1_000_000;
            ensure!(name == source::WAVES[i], "Wrong signal {name} at index {i}");
            ensure!(
                begin > cursor,
                "Non-increasing signal boundary at {name}: {begin} after {cursor}"
            );
            ensure!(
                end.checked_sub(begin)
                    .is_some_and(|elapsed| elapsed >= delay),
                "Insufficient settling for {name}: {begin}..{end}, required {delay} ns"
            );
            cursor = end;
        }
        ensure!(self.sealed_ns > cursor, "Unsealed observation");
        if !observe {
            ensure!(self.snapshot.is_null(), "Observation in control run");
            return Ok(width);
        }
        let sample = &self.snapshot["last"];
        let metadata = &sample["acquisition"];
        let expected = match self.protocol {
            Family::Iec61850 => {
                ensure!(metadata["kind"] == "mms_report", "Wrong acquisition kind");
                width
            }
            Family::Opcua => {
                ensure!(
                    metadata["kind"] == "opcua_subscription"
                        && metadata["requested_sampling_ms"].as_f64() == Some(75.0)
                        && metadata["revised_sampling_ms"].as_f64() == Some(100.0)
                        && metadata["requested_publishing_ms"].as_f64() == Some(100.0)
                        && metadata["revised_publishing_ms"].as_f64() == Some(100.0)
                        && metadata["requested_queue_size"] == 4
                        && metadata["revised_queue_size"] == 4
                        && metadata["discard_oldest"] == true,
                    "Unproven revised subscription settings"
                );
                1000
            }
        };
        let received = sample["received_ms"]
            .as_str()
            .context("Missing receipt")?
            .parse::<i64>()?;
        let source = DateTime::parse_from_rfc3339(
            sample["source_time"].as_str().context("Lost source time")?,
        )?;
        ensure!(
            self.snapshot["entries"] == expected
                && sample["value_present"] == true
                && sample["value"] == 5
                && sample["quality"]["validity"] == "good"
                && received
                    .checked_sub(source.timestamp_millis())
                    .is_some_and(|ms| ms >= 59_000),
            "Stale source timestamp lost or source no longer bound"
        );
        Ok(width)
    }
}

fn await_mark(dir: &Path, name: &str, run: &RunContext) -> AnyhowResult<()> {
    let file = dir.join(name);
    while !file.try_exists()? {
        run.check_active()?;
        thread::sleep(Duration::from_millis(10));
    }
    ensure!(
        file.canonicalize()? == file && file.is_file() && file.metadata()?.len() == 0,
        "Replaced measurement checkpoint"
    );
    Ok(())
}

struct Trial<'a> {
    options: &'a Options,
    run: &'a RunContext,
    client: &'a Peer,
    source: &'a Issuer,
    images: &'a Images<'a>,
    work: &'a Path,
    root: &'a Path,
}

struct EventTiming {
    full_change_ns: u64,
    observations: Value,
}

struct Findings {
    expected: usize,
    complete: usize,
    below_threshold: usize,
}

impl Findings {
    fn accepted(&self) -> bool {
        self.complete == self.expected
    }
    fn rate_met(&self) -> bool {
        self.below_threshold == 0
    }
}

impl Trial<'_> {
    fn series(&self, report: &mut Value) -> AnyhowResult<Findings> {
        let subjects = if self.options.probe {
            1
        } else if self.options.diagnostic_pair {
            2
        } else {
            2 * PAIRS
        };
        let mut summary = Findings {
            expected: subjects,
            complete: 0,
            below_threshold: 0,
        };
        report["expected_trials"] = json!(subjects);
        for pair in 0..subjects.div_ceil(2) {
            let order = match (self.options.probe, pair % 2) {
                (true, _) => &[true][..],
                (false, 0) => &[false, true],
                (false, _) => &[true, false],
            };
            let mut side = [None; 2];
            for &observe in order {
                self.run.check_active()?;
                let mode = if observe { "observe" } else { "off" };
                eprintln!(
                    "{} events {} pair={} mode={mode}",
                    self.options.protocol.name(),
                    self.options.points,
                    pair + 1
                );
                let result = self.perform(observe);
                let failed = result.is_err();
                let row = match result {
                    Ok(EventTiming {
                        full_change_ns,
                        observations,
                    }) => {
                        side[usize::from(observe)] = Some(full_change_ns);
                        summary.complete += 1;
                        json!({"pair":pair+1,"mode":mode,"valid":true,"observations":observations})
                    }
                    Err(error) => {
                        json!({"pair":pair+1,"mode":mode,"valid":false,"error":format!("{error:#}")})
                    }
                };
                eprintln!(
                    "valid={}, observed={}, error={}",
                    !failed, row["observations"]["events"], row["error"]
                );
                report["trials"]
                    .as_array_mut()
                    .context("No event trials")?
                    .push(row);
                if failed {
                    self.images.recheck(self.run, self.client)?;
                    ensure!(
                        digest(&self.source.image)? == self.source.sha256,
                        "Changed independent event issuer"
                    );
                }
            }
            if self.options.probe {
                break;
            }
            let [Some(base), Some(candidate)] = side else {
                report["pairs"]
                    .as_array_mut()
                    .context("No event pairs")?
                    .push(json!({"index":pair+1,"valid":false}));
                break;
            };
            let (ratio, passed) = retention(base, candidate)?;
            summary.below_threshold += usize::from(!passed);
            report["pairs"]
                .as_array_mut()
                .context("No event pairs")?
                .push(json!({
                    "index":pair+1,"valid":passed,"full_change_retained":ratio,
                    "base_ns":base,"candidate_ns":candidate
                }));
        }
        report["valid_trials"] = json!(summary.complete);
        report["below_threshold"] = json!(summary.below_threshold);
        Ok(summary)
    }
    fn perform(&self, observe: bool) -> AnyhowResult<EventTiming> {
        let owner = Uuid::new_v4().simple().to_string();
        let dir = self.work.join(&owner);
        fs::create_dir(&dir)?;
        let mut outcome = self.execute(observe, &dir, &owner);
        if outcome.is_err() {
            if let Ok(error) = bounded_bytes(&dir.join("client.stderr"), 16384) {
                outcome = outcome.context(
                    String::from_utf8_lossy(&error)
                        .chars()
                        .take(1400)
                        .collect::<String>(),
                );
            }
        }
        let before = outcome.as_ref().err().map(|reason| format!("{reason:#}"));
        fs::remove_dir_all(&dir)
            .with_context(|| format!("Cannot retire trial, prior error {before:?}"))?;
        self.images.recheck(self.run, self.client)?;
        ensure!(
            digest(&self.source.image)? == self.source.sha256,
            "Independent issuer changed during trial"
        );
        outcome
    }

    fn execute(&self, observe: bool, dir: &Path, owner: &str) -> AnyhowResult<EventTiming> {
        let protocol = self.options.protocol;
        let port = self.client.select_port(dir, self.run)?;
        let TrialHost { db, host } =
            TrialHost::initialize(self.run, dir, self.images, port, owner)?;
        let (path, driver_sha256) = &self.images.products[match protocol {
            Family::Iec61850 => "ng_driver_iec61850",
            Family::Opcua => "ng_driver_opcua",
        }];
        install(dir, path, driver_sha256)?;
        self.source.install(dir)?;
        let mut client = self.client.command(dir, Duration::from_secs(500))?;
        client.command().arg("commissioning-events");
        let request = serde_json::to_vec(&json!({
            "device":db.dev(),"inode":db.ino(),"owner":owner,"driver_sha256":driver_sha256,
            "protocol":protocol,"points":self.options.points,"observe":observe,"station_sha256":self.source.sha256
        }))?;
        let ((resources, host_exit), actor) = client.with_service(
            self.run,
            &dir.join("client"),
            &request,
            ServiceExit::RetirementFile(&dir.join("retire-events"), Duration::from_secs(40)),
            |parent, _| {
                host.with_service(
                    parent,
                    &dir.join("host"),
                    &[],
                    ServiceExit::Success,
                    |scope, pid| {
                        let window = scope.bounded(Duration::from_secs(350))?;
                        let mut samples = Vec::with_capacity(PHASES.len());
                        for stage in PHASES {
                            await_mark(dir, &format!("sample-{stage}"), &window)?;
                            let signal = if stage == "from" && protocol == Family::Iec61850 {
                                let path = self.work.join("report-start");
                                let socket = UnixDatagram::unbound()?;
                                socket.set_nonblocking(true)?;
                                socket.connect(&path)?;
                                Some((path, socket))
                            } else {
                                None
                            };
                            let mut reading = resources::sample(
                                &window,
                                self.root,
                                &dir.join(format!("resources-{stage}")),
                                pid,
                            )?;
                            if let Some((path, signal)) = signal {
                                let sent = signal.send(&reading.complete_ns.to_le_bytes())?;
                                ensure!(sent == 8, "Incomplete local report release");
                                fs::remove_file(path)?;
                            } else {
                                File::create_new(dir.join(format!("sampled-{stage}")))?;
                            }
                            reading.stage = Some(stage);
                            samples.push(reading);
                        }
                        await_mark(dir, "events-complete", &window)?;
                        Ok(samples)
                    },
                )
            },
        )?;
        let original = actor.log.context("No event transcript")?;
        let report: Value = read_json(&original.path)?;
        ensure!(
            digest(&original.path)? == original.sha256,
            "Replaced event result"
        );
        let client = Client::deserialize(&report)?;
        check_resources(&resources, &client)?;
        let width = client.validate(self.options, observe)?;
        let timelines = (0..client.channels.len())
            .map(|lane| {
                Timeline::load(dir, lane, width, &client)
                    .with_context(|| format!("Controller {lane}"))
            })
            .collect::<AnyhowResult<Vec<_>>>()?;
        let EventTiming {
            full_change_ns,
            observations: mut result,
        } = samples::reconcile(dir, &client, width, &timelines)?;
        result["resources"] = json!(resources);
        result["processes"] = json!({"host":host_exit.facts,"client":actor.facts});
        result["client"] = report;
        result["sources"] = Value::Array(
            timelines
                .into_iter()
                .map(|timeline| timeline.report)
                .collect(),
        );
        Ok(EventTiming {
            full_change_ns,
            observations: result,
        })
    }
}

/// Bound notification latency independently of service rate. Never drop, retry,
/// subtract time from or realign an out-of-window observation.
fn check_report_release(complete: u64, received: Option<u64>, command: u64) -> AnyhowResult<()> {
    ensure!(
        received == Some(complete),
        "Mismatched independent resource clock"
    );
    let delay = command
        .checked_sub(complete)
        .context("Reversed report trigger")?;
    ensure!(
        (1..5_000_000).contains(&delay),
        "Incomparable IEC trigger after resource sampling: {delay} ns"
    );
    Ok(())
}

fn check_resources(samples: &[Snapshot], client: &Client) -> AnyhowResult<()> {
    ensure!(
        samples.len() == PHASES.len(),
        "Incomplete event resource samples"
    );
    resources::check_history(samples)?;
    for (i, (phase, capture)) in PHASES.iter().zip(samples).enumerate() {
        let from = client.accounting[i]["end"]
            .as_u64()
            .context("Missing quota checkpoint")?;
        let next = match *phase {
            "start" => client.channels[0].opened_ns,
            "installed" => client.quiet_ns,
            "from" => {
                let command = client.bursts[2].1;
                if client.protocol == Family::Iec61850 {
                    check_report_release(
                        capture.complete_ns,
                        client.accounting[i]["sample_complete_ns"].as_u64(),
                        command,
                    )?;
                }
                command
            }
            "until" => client.bursts[3].1,
            "closing" => u64::MAX,
            _ => anyhow::bail!("Unexpected resource phase"),
        };
        ensure!(
            capture.stage == Some(*phase) && capture.at_ns >= from && capture.complete_ns < next,
            "Invalid resource timing for {phase}"
        );
    }
    Ok(())
}

/// Keep independent input hashes outside the operator-selected paths.
fn policy(root: &Path, options: &Options) -> AnyhowResult<Value> {
    let (channels, width) = options.protocol.coordinates(options.points)?;
    registered(root, "100", Mode::Observe)?;
    let content = bounded_bytes(&root.join(REGISTRY_DIR).join("workloads.json"), 8192)?;
    ensure!(
        hex::encode(Sha256::digest(&content)) == REGISTRY_SHA256,
        "Unapproved event registry"
    );
    let details: Value = decode(content.as_slice())?;
    ensure!(
        details["cadence_contract_sha256"] == digest(&root.join(super::REGISTRY))?
            && details["pairs"] == PAIRS
            && details["minimum_full_change_retained_percent"] == 95,
        "Unapproved event workload"
    );
    let selected = &details["profiles"][options.protocol.name()];
    ensure!(
        selected["stations_and_points"]
            .as_array()
            .is_some_and(|items| items.contains(&json!([channels, width]))),
        "Unregistered station shape"
    );
    let fixture = selected["fixture"]
        .as_str()
        .context("Missing event fixture")?;
    ensure!(
        digest(&root.join(REGISTRY_DIR).join(fixture))? == selected["fixture_sha256"],
        "Changed event publisher source"
    );
    Ok(selected.clone())
}

fn retention(base: u64, candidate: u64) -> AnyhowResult<(f64, bool)> {
    ensure!(base > 0 && candidate > 0, "No clock sample for full change");
    Ok((
        base as f64 / candidate as f64,
        u128::from(base) * 100 >= u128::from(candidate) * 95,
    ))
}

impl Options {
    pub(in crate::verify) fn run(self) -> AnyhowResult<()> {
        let root = workspace_root()?.canonicalize()?;
        let selected = policy(&root, &self)?;
        let suffix = if self.probe {
            "probe"
        } else if self.diagnostic_pair {
            "diagnostic-pair"
        } else {
            "pairs"
        };
        let name = format!(
            "commissioning-{}-{}-events-{suffix}",
            self.protocol.name(),
            self.points
        );
        let folder = root.join("target").join(name);
        fs::create_dir_all(&folder)?;
        let path = folder.join("current-results.json");
        receipts::check_destination(&path)?;
        let scratch = Builder::new().prefix("ng-events-").tempdir()?;
        let work = scratch.path().canonicalize()?;
        let run = RunContext::install()?;
        let mut report = json!({
            "measurement":"registered_stimuli","protocol":self.protocol,"points":self.points,
            "command":env::args().collect::<Vec<_>>(),"qualification":false,
            "diagnostic":self.diagnostic_pair||self.probe,"paired_passed":false,
            "registry":REGISTRY_SHA256,"policy":selected,"all_trials_valid":false,
            "trials":[],"pairs":[],"northward_measured":false
        });
        let measured = (|| -> AnyhowResult<()> {
            let inputs = Inputs::capture(&root, &self.peers.canonicalize()?, &run)?;
            report["inputs_before_build"] = serde_json::to_value(&inputs)?;
            let source =
                Issuer::build(&run, &root, &work, self.protocol, self.checkout.as_deref())?;
            let peer = Peer::build(&root, &work, &run)?;
            inputs.recheck(&run)?;
            ensure!(
                source.proof["repository"]["commit"] == selected["commit"]
                    && source.proof["fixture_sha256"] == selected["fixture_sha256"],
                "Mismatched reference implementation"
            );
            report["issuer"] = source.proof.clone();
            report["client_sha256"] = json!(digest(peer.verified()?)?);
            report["inputs_after_peer"] = json!(true);
            let driver_input = self.protocol.driver_input();
            let images = match &self.assembly {
                Some(assembly) => assembly.open(&inputs, &mut report, driver_input)?,
                None => Images::build(&inputs, &work, &run, driver_input)?,
            };
            images.recheck(&run, &peer)?;
            report["inputs_after_assembly"] = json!(true);
            report["images"] = images.identity.clone();
            let trial = Trial {
                options: &self,
                run: &run,
                client: &peer,
                source: &source,
                images: &images,
                work: &work,
                root: &root,
            };
            let findings = trial.series(&mut report)?;
            images.recheck(&run, &peer)?;
            if let Some(assembly) = &self.assembly {
                assembly.recheck(&inputs, &report["assembly_origin"])?;
            }
            report["inputs_after_measurement"] = json!(true);
            report["all_trials_valid"] = json!(findings.accepted());
            ensure!(
                findings.accepted(),
                "Invalid event transcript: {}",
                path.display()
            );
            ensure!(
                findings.rate_met(),
                "Full-change service rate below registered criterion: {}",
                path.display()
            );
            report["paired_passed"] = json!(!self.probe && !self.diagnostic_pair);
            Ok(())
        })();
        let retired = scratch.close();
        if let Err(reason) = &measured {
            report["error"] = json!(format!("{reason:#}"));
        }
        if let Err(reason) = &retired {
            report["paired_passed"] = json!(false);
            report["retirement_error"] = json!(reason.to_string());
        }
        receipts::terminal(&path, &report)?;
        println!("{}", path.display());
        retired?;
        measured
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_trigger_is_bound_to_the_sampler_not_the_actor_poll() -> AnyhowResult<()> {
        let sample = 3_000_000_000;
        for delay in [
            0,
            5_000_000,
            6_216_000,
            10_183_000,
            100_000_000,
            105_000_000,
        ] {
            assert!(check_report_release(sample, Some(sample), sample + delay).is_err());
        }
        assert!(check_report_release(sample, Some(sample), sample - 1).is_err());
        assert!(check_report_release(sample, None, sample + 50_000).is_err());
        assert!(check_report_release(sample, Some(sample - 1), sample + 50_000).is_err());
        check_report_release(sample, Some(sample), sample + 1)?;
        check_report_release(sample, Some(sample), sample + 4_999_999)
    }

    #[test]
    fn fixed_population_does_not_override_a_slower_full_change() -> AnyhowResult<()> {
        assert_eq!(retention(95, 100)?, (0.95, true));
        assert!(!retention(94, 100)?.1);
        assert!(retention(0, 100).is_err());
        assert_eq!(Family::Opcua.driver_input(), DriverInput::Workspace);
        assert_eq!(Family::Iec61850.driver_input(), DriverInput::MmsReceipts);
        assert_eq!(Family::Opcua.coordinates(100000)?, (10, 10000));
        assert_eq!(Family::Iec61850.coordinates(100000)?, (25, 4000));
        assert!(Family::Opcua.coordinates(99999).is_err());
        Ok(())
    }
}
