//! Registered local commissioning workload. Historical performance coordinates stay immutable.
use self::{
    images::{Images, Inputs},
    oracle::Measurement,
};
use super::staging::catalog;
use crate::{
    verify::{
        abi::digest,
        evidence::{bounded_bytes, decode},
        execution::{CommandSpec, RunContext, ServiceExit},
        peer::Peer,
        receipts,
    },
    workspace_root,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use clap::{Args, ValueEnum};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    env, fs,
    net::{Ipv4Addr, TcpListener},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    thread,
    time::Duration,
};
use tempfile::Builder;
use uuid::Uuid;

mod delivery;
pub(in crate::verify) mod events;
pub(in crate::verify) mod images;
mod oracle;
mod resources;
pub(in crate::verify) mod stability;
mod trace;

const CHANNELS: usize = 10;
const WIDTH: usize = 1000;
const PAIRS: usize = 5;
const REGISTRY: &str = "ng-gateway-xtask/verification/performance/commissioning.json";

#[derive(Clone, Copy)]
struct Coordinate {
    events: usize,
    devices: usize,
    period_ms: u64,
}

impl Coordinate {
    fn points(self) -> usize {
        self.devices * WIDTH * CHANNELS
    }
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, ValueEnum)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Off,
    Observe,
    Compare,
    Publish,
    Control,
    Slow,
    Polling,
    Mixed,
}

impl Mode {
    fn event_count(self) -> usize {
        match self {
            Self::Polling => 0,
            Self::Mixed => CHANNELS / 2,
            _ => CHANNELS,
        }
    }
}

/// Each invocation selects one registered cadence and interference contract.
#[derive(Args)]
pub(crate) struct Options {
    /// Same-verifier peer directory. Include Modbus for polling or mixed trials.
    #[arg(long)]
    peers: PathBuf,
    /// One hundred milliseconds or one second.
    #[arg(long,value_parser=["100","1000"])]
    period_ms: String,
    /// Interference applied to the candidate member of each pair.
    #[arg(long, value_enum)]
    mode: Mode,
    /// A single diagnostic run never establishes the paired result.
    #[arg(long)]
    probe: bool,
    /// Run only one baseline and candidate as a diagnostic. Never sufficient for acceptance.
    #[arg(long, conflicts_with = "probe")]
    diagnostic_pair: bool,
}

fn registered(root: &Path, period: &str, profile: Mode) -> AnyhowResult<Coordinate> {
    let base = catalog::policy(root)?;
    ensure!(
        base["observation"]["warmup_seconds"] == 5
            && base["observation"]["measurement_seconds"] == 20
            && base["comparison"]["minimum_pairs"] == PAIRS
            && base["comparison"]["throughput_retained_percent_minimum"] == 95,
        "Incompatible engineering measurement contract"
    );
    let input = bounded_bytes(&root.join(REGISTRY), 8192)?;
    ensure!(
        catalog::hash(&input) == "daa16d585f65a133ea460e18ebd7ac1982f8cf766b6da989e73f32d936cbf6db",
        "Unreviewed commissioning coordinates"
    );
    let registry: Value = decode(input.as_slice())?;
    let events = profile.event_count();
    let config = match period {
        "100" => Coordinate {
            events,
            period_ms: 100,
            devices: 1,
        },
        "1000" => Coordinate {
            events,
            period_ms: 1000,
            devices: 10,
        },
        _ => anyhow::bail!("Unknown commissioning period"),
    };
    let entry = json!({"channels":CHANNELS,"devices_per_channel":config.devices,"points_per_device":WIDTH,"period_ms":config.period_ms,"steady_rounds":20000/config.period_ms});
    ensure!(
        registry["coordinates"]
            .as_array()
            .is_some_and(|items| items.contains(&entry))
            && registry["steady_samples"] == config.points() * 20000 / config.period_ms as usize,
        "Inconsistent independent schedule"
    );
    Ok(config)
}

/// Initialize the real empty installation for a single measured run, pin the
/// database inode and keep its terminal trace independent of the client.
struct TrialHost {
    db: fs::Metadata,
    host: CommandSpec,
}

impl TrialHost {
    fn initialize(
        run: &RunContext,
        dir: &Path,
        images: &Images<'_>,
        port: u16,
        owner: &str,
    ) -> AnyhowResult<Self> {
        let mut installation = Self::initialize_host(
            run,
            dir,
            images.inputs,
            &images.host,
            port,
            owner,
            Duration::from_secs(400),
        )?;
        installation
            .host
            .command()
            .env("NG_MEASURE_COMMISSIONING_SAMPLES", dir.join("host.bin"))
            .env(
                "NG_GATEWAY_OBSERVATION_STATUS",
                dir.join("host-observation.status"),
            );
        Ok(installation)
    }

    fn initialize_host(
        run: &RunContext,
        dir: &Path,
        inputs: &Inputs,
        binary: &Path,
        port: u16,
        owner: &str,
        timeout: Duration,
    ) -> AnyhowResult<Self> {
        fs::write(dir.join(".verification-installation"), owner)?;
        let config = dir.join("gateway.toml");
        let settings = format!(
            r#"[general]
runtime_dir = {}
[general.engineering]
validator_path = {}
[web]
host = "127.0.0.1"
port = {port}
workers = 2
[web.ui]
enabled = true
mode = "filesystem"
filesystem_root = {}
[web.authentication]
request_timeout_ms = 15000
"#,
            json!(dir),
            json!(inputs.validator),
            json!(inputs.store)
        );
        fs::write(&config, settings)?;
        let mut init = CommandSpec::new(binary, dir, Duration::from_secs(60))?;
        init.command()
            .args(["--init-empty", "--config"])
            .arg(&config);
        init.private_output()?;
        init.run(run, &dir.join("install"), &[])?
            .require_success()?;
        let db = dir.join("data/ng-gateway.db").symlink_metadata()?;
        ensure!(
            db.is_file(),
            "An empty installation must produce its original database"
        );
        let mut host = CommandSpec::new(binary, dir, timeout)?;
        host.service_grace(Duration::from_secs(30))?;
        host.command().arg("--config").arg(&config);
        Ok(Self { db, host })
    }
}

fn install(dir: &Path, path: &Path, expected: &str) -> AnyhowResult<()> {
    let file = dir.join(path.file_name().context("Missing driver image")?);
    fs::copy(path, &file)?;
    ensure!(
        digest(&file)? == expected && digest(path)? == expected,
        "Changed installed image"
    );
    Ok(())
}

struct Bench<'a> {
    root: &'a Path,
    work: &'a Path,
    images: &'a Images<'a>,
    client: &'a Peer,
    config: Coordinate,
    profile: Mode,
}

/// Keep the parent service under observation even if a nested service fails.
fn station<T>(
    command: CommandSpec,
    run: &RunContext,
    dir: &Path,
    stem: &str,
    execute: impl FnOnce(&RunContext) -> AnyhowResult<T>,
) -> AnyhowResult<(T, Value)> {
    let (result, record) = command
        .with_service(
            run,
            &dir.join(stem),
            &[],
            ServiceExit::Success,
            |parent, _| {
                let startup = parent.bounded(Duration::from_secs(5))?;
                let log = dir.join(format!("{stem}.stdout"));
                loop {
                    startup.check_active()?;
                    if fs::metadata(&log).is_ok_and(|m| m.len() >= 6) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                execute(parent)
            },
        )
        .with_context(|| {
            let file = dir.join(format!("{stem}.stderr"));
            let bytes = bounded_bytes(&file, 4096).unwrap_or_default();
            format!(
                "Controlled {stem} endpoint: {}",
                String::from_utf8_lossy(&bytes)
            )
        })?;
    Ok((result, serde_json::to_value(record.facts)?))
}

impl Bench<'_> {
    fn endpoints<T>(
        &self,
        run: &RunContext,
        dir: &Path,
        ports: &[u16; CHANNELS],
        execute: impl FnOnce(&RunContext) -> AnyhowResult<T>,
    ) -> AnyhowResult<(T, Value)> {
        let (events, polled) = ports.split_at(self.config.events);
        let period = self.config.period_ms.to_string();
        let polling = |scope: &RunContext| -> AnyhowResult<(T, Value)> {
            if polled.is_empty() {
                return Ok((execute(scope)?, Value::Null));
            }
            let peer = self
                .images
                .inputs
                .polling
                .as_ref()
                .context("Missing authenticated polling station")?;
            let mut service = CommandSpec::new(&peer.file, dir, Duration::from_secs(420))?;
            service
                .command()
                .args(["--scheduled", &period])
                .args(polled.iter().map(u16::to_string));
            station(service, scope, dir, "poll", execute)
        };
        let ((result, poll), iec104) = if let Some((first, others)) = events.split_first() {
            let mut service =
                CommandSpec::new(&self.images.inputs.station, dir, Duration::from_secs(420))?;
            service
                .command()
                .arg(first.to_string())
                .arg(&period)
                .args(others.iter().map(u16::to_string));
            station(service, run, dir, "station", polling)?
        } else {
            (polling(run)?, Value::Null)
        };
        Ok((result, json!({"iec104":iec104,"modbus":poll})))
    }

    fn trial(&self, run: &RunContext, mode: Mode) -> AnyhowResult<Measurement> {
        run.check_active()?;
        self.images.recheck(run, self.client)?;
        let owner = Uuid::new_v4().simple().to_string();
        let dir = self.work.join(&owner);
        fs::create_dir(&dir)?;
        let result = if self.profile == Mode::Slow {
            delivery::serve(run, &dir, self.client, self.config, |scope, routes| {
                self.execute(scope, mode, &owner, &dir, Some(routes))
            })
        } else {
            self.execute(run, mode, &owner, &dir, None)
        };
        let cleanup = fs::remove_dir_all(dir);
        let checked = self.images.recheck(run, self.client);
        let mut result = result;
        if let Err(error) = cleanup {
            result = Err(error).context(format!(
                "Trial retirement failed; original verdict: {:?}",
                result.as_ref().err()
            ));
        }
        if let Err(error) = checked {
            result = Err(error).context(format!(
                "Input drift after trial; original verdict: {:?}",
                result.as_ref().err()
            ));
        }
        result
    }

    fn execute(
        &self,
        run: &RunContext,
        mode: Mode,
        owner: &str,
        dir: &Path,
        routes: Option<&delivery::Destination>,
    ) -> AnyhowResult<Measurement> {
        let port = self.client.select_port(dir, run)?;
        let listeners = (0..CHANNELS)
            .map(|_| TcpListener::bind((Ipv4Addr::LOCALHOST, 0)))
            .collect::<std::io::Result<Vec<_>>>()?;
        let ports: [u16; CHANNELS] = listeners
            .iter()
            .map(|v| v.local_addr().map(|a| a.port()))
            .collect::<std::io::Result<Vec<_>>>()?
            .try_into()
            .map_err(|_| anyhow::anyhow!("Missing station"))?;
        ensure!(
            !ports.contains(&port) && ports.into_iter().collect::<BTreeSet<_>>().len() == CHANNELS,
            "Station port clash"
        );
        let images = self.images;
        let TrialHost { db, mut host } = TrialHost::initialize(run, dir, images, port, owner)?;
        if self.config.events > 0 {
            install(dir, &images.driver, &images.products["ng_driver_iec104"].1)?;
        }
        let polling = if self.config.events < CHANNELS {
            let (path, expected) = &images.products["ng_driver_modbus"];
            install(dir, path, expected)?;
            Some(expected)
        } else {
            None
        };
        let routes = routes.map(|route| route.install(dir, images)).transpose()?;
        if routes.is_some() {
            host.command()
                .env("NG_MEASURE_COMMISSIONING_HANDOFF", dir.join("handoff.bin"));
        }
        let mut client = self.client.command(dir, Duration::from_secs(360))?;
        client.command().arg("commissioning-load");
        let input = serde_json::to_vec(&json!({"device":db.dev(),"inode":db.ino(),"owner":owner,
            "period_ms":self.config.period_ms,"ports":ports,"mode":mode,"profile":self.profile,"polling_sha256":polling,"routes":routes,"driver_sha256":images.identity["driver"]}))?;
        drop(listeners);
        let ((resources, server), independent) = self.endpoints(run, dir, &ports, |parent| {
            host.with_service(
                parent,
                &dir.join("host"),
                &[],
                ServiceExit::Success,
                |scope, pid| {
                    resources::measure(scope, self.root, dir, pid, client, &input, self.config)
                },
            )
        })?;
        let mut result = oracle::verify(
            dir,
            self.config,
            &ports,
            mode,
            self.profile == Mode::Control,
        )?;
        result.facts["processes"] =
            json!({"host":server.facts,"stations":independent,"resources":resources});
        Ok(result)
    }
}

fn validate_work(mode: Mode, row: &mut Measurement, config: Coordinate) -> AnyhowResult<()> {
    let client = &row.facts["client"];
    let expected = config.devices * WIDTH;
    let covered = client["verification"].as_array().is_some_and(|rows| {
        rows.len() == CHANNELS
            && rows[config.events..].iter().all(Value::is_null)
            && rows[..config.events].iter().all(|proof| {
                proof["activated"] == true
                    && proof["expected"] == expected
                    && proof["observed"] == expected
                    && proof["qualified"] == expected
                    && proof["gaps"] == "0"
                    && proof["state"] == "complete"
            })
    });
    let progress = &client["observation"];
    let mut operation_ok = match mode {
        Mode::Observe | Mode::Slow | Mode::Mixed => {
            progress["phase"] == "completed"
                && progress["entries"] == WIDTH
                && progress["gaps"] == 0
        }
        Mode::Off => progress.is_null() && client["interaction"].is_null(),
        Mode::Compare | Mode::Publish => true,
        Mode::Polling => progress.is_null() && row.facts["operator_reads"]["queries"] == 100,
        Mode::Control => {
            progress.is_null()
                && client["interaction"].is_null()
                && row.facts["control"]["operations"] == 20000 / config.period_ms - 1
        }
    };
    if matches!(mode, Mode::Compare | Mode::Publish) {
        let start = client["origin_ns"]
            .as_u64()
            .context("Missing workload origin")?;
        let activity = &client["interaction"];
        operation_ok = activity["start_ns"]
            .as_u64()
            .is_some_and(|at| at >= start + 5_000_000_000)
            && activity["end_ns"]
                .as_u64()
                .is_some_and(|at| at < start + 25_000_000_000);
    }
    row.facts["commissioning_proof_channels"] = json!(config.events);
    row.facts["ordinary_polling_channels"] = json!(CHANNELS - config.events);
    row.facts["all_first_samples_verified"] = json!(covered && row.valid);
    row.facts["interference_verified"] = json!(operation_ok);
    row.valid &= operation_ok && covered;
    Ok(())
}

impl Options {
    pub(in crate::verify) fn run(self) -> AnyhowResult<()> {
        ensure!(
            self.probe || self.mode != Mode::Off,
            "The paired candidate must exercise an interference path"
        );
        let root = workspace_root()?.canonicalize()?;
        let config = registered(&root, &self.period_ms, self.mode)?;
        let (label, measurement) = match self.mode {
            Mode::Polling => ("modbus", "modbus_tcp_polling"),
            Mode::Mixed => ("mixed", "iec104_spontaneous_and_modbus_tcp_polling"),
            _ => ("iec104", "iec104_spontaneous"),
        };
        let name = format!(
            "commissioning-{label}-{}-{}-{}",
            self.period_ms,
            self.mode
                .to_possible_value()
                .context("Unexpected mode")?
                .get_name(),
            if self.probe {
                "probe"
            } else if self.diagnostic_pair {
                "diagnostic-pair"
            } else {
                "pairs"
            }
        );
        let location = root.join("target").join(name);
        fs::create_dir_all(&location)?;
        let path = location.join("current-results.json");
        receipts::check_destination(&path)?;
        let scratch = Builder::new().prefix("ng-commissioning-").tempdir()?;
        let work = scratch.path().canonicalize()?;
        let run = RunContext::install()?;
        let mut report = json!({"measurement":measurement,"event_channels":config.events,"polled_channels":CHANNELS-config.events,"command":env::args().collect::<Vec<_>>(),
             "diagnostic":self.probe||self.diagnostic_pair,"single_pair":self.diagnostic_pair,"qualification":false,"northward_measured":false,
             "throughput_basis":"steady samples / union of intervals between first request or emitted frame and final commit in each complete round",
             "throughput_scope":"observed service includes endpoint work and staggered channel phases, excludes scheduled idle outside those intervals","paired_passed":false,"all_trials_valid":false,
             "period_ms":config.period_ms,"points":config.points(),"registry":digest(&root.join(REGISTRY))?,
             "duration_s":20,"trials":[],"pairs":[]});
        let measured = (|| -> AnyhowResult<()> {
            if config.events < CHANNELS {
                let variant = bounded_bytes(
                    &root.join(
                        "ng-gateway-xtask/verification/performance/commissioning-polling.json",
                    ),
                    4096,
                )?;
                let identity = catalog::hash(&variant);
                ensure!(
                    identity == "9b50993682fc550bdff57f06a715b16418f10c92d1f15cee61e17fc70c54c8b6",
                    "Unreviewed polling coordinates"
                );
                let policy: Value = decode(&variant[..])?;
                ensure!(
                    policy["base_sha256"] == report["registry"]
                        && policy["steady_samples"] == 2_000_000
                        && policy["schedules"]
                            .as_array()
                            .is_some_and(|rows| rows.iter().any(|row| {
                                row["profile"] == json!(self.mode)
                                    && row["spontaneous_channels"] == config.events
                                    && row["polled_channels"] == CHANNELS - config.events
                            })),
                    "Incompatible polling schedule"
                );
                report["polling_policy_sha256"] = json!(identity);
            }
            if self.mode == Mode::Control {
                let variant = bounded_bytes(
                    &root.join(
                        "ng-gateway-xtask/verification/performance/commissioning-control.json",
                    ),
                    4096,
                )?;
                let identity = catalog::hash(&variant);
                ensure!(
                    identity == "2fa96418e53e3e19550aafb3a727dad9fe76da1e9ce3a91737f9a814ccebd54a",
                    "Unreviewed controlled station workload"
                );
                let policy: Value = decode(variant.as_slice())?;
                ensure!(
                    policy["base_sha256"] == report["registry"]
                        && policy["expected"][self.period_ms.as_str()]
                            == 20000 / config.period_ms - 1,
                    "Incompatible control schedule"
                );
                report["control_policy_sha256"] = json!(identity);
            }
            if self.mode == Mode::Slow {
                let bytes = bounded_bytes(
                    &root.join(
                        "ng-gateway-xtask/verification/performance/commissioning-delivery.json",
                    ),
                    4096,
                )?;
                let identity = catalog::hash(&bytes);
                ensure!(
                    identity == "26c5f1f92757627c92495008b45126f96d966fcaeb51d32d00087e729bf2f995",
                    "Unapproved concurrent broker input"
                );
                let variant: Value = decode(bytes.as_slice())?;
                ensure!(
                    variant["base_sha256"] == report["registry"]
                        && variant["raw_subscriber_bytes"]
                            == crate::verify::execution::SUBSCRIBER_BYTES,
                    "Incompatible broker scope"
                );
                report["delivery_policy_sha256"] = json!(identity);
                report["northward_measured"] = json!(true);
            }
            let inputs = Inputs::capture(&root, &self.peers.canonicalize()?, &run)?;
            ensure!(
                config.events == CHANNELS || inputs.polling.is_some(),
                "Prepare the Modbus reference in the same verifier directory"
            );
            report["inputs_before_build"] = serde_json::to_value(&inputs)?;
            let built = Peer::build(&root, &work, &run);
            let checked = inputs.recheck(&run);
            report["inputs_after_peer"] = json!(checked.is_ok());
            let peer = built?;
            checked?;
            report["client_sha256"] = json!(digest(peer.verified()?)?);
            let built = Images::build(&inputs, &work, &run);
            let checked = inputs.recheck(&run);
            report["inputs_after_assembly"] = json!(checked.is_ok());
            let images = built?;
            checked?;
            peer.verified()?;
            report["images"] = images.identity.clone();
            let bench = Bench {
                root: &root,
                work: &work,
                images: &images,
                client: &peer,
                config,
                profile: self.mode,
            };
            let mut all = true;
            let mut all_trials = true;
            for pair in 0..if self.probe || self.diagnostic_pair {
                1
            } else {
                PAIRS
            } {
                let mut order = if self.probe {
                    vec![self.mode]
                } else {
                    vec![Mode::Off, self.mode]
                };
                if !self.probe && pair % 2 == 1 {
                    order.reverse();
                }
                let mut counts = [None, None];
                let mut confirmations = [None, None];
                let mut pair_valid = true;
                for mode in order {
                    run.check_active()?;
                    eprintln!(
                        "{label} period={} ms, pair={}, mode={mode:?}",
                        config.period_ms,
                        pair + 1
                    );
                    let attempt = bench.trial(&run, mode).and_then(|mut row| {
                        validate_work(mode, &mut row, config)?;
                        Ok(row)
                    });
                    let trial = match attempt {
                        Ok(mut row) => {
                            if self.mode == Mode::Slow {
                                confirmations[usize::from(mode != Mode::Off)] = row.broker;
                                row.valid &= row.broker.is_some_and(delivery::Acks::complete);
                            }
                            counts[usize::from(mode != Mode::Off)] =
                                Some((row.points, row.commit_p99, row.rate));
                            pair_valid &= row.valid;
                            json!({"pair":pair+1,"mode":mode,"valid":row.valid,"steady_samples":row.points,
                                "commit_p99_ns":row.commit_p99,"observations":row.facts})
                        }
                        Err(cause) => {
                            pair_valid = false;
                            json!({"pair":pair+1,"mode":mode,"valid":false,"error":format!("{cause:#}")})
                        }
                    };
                    eprintln!(
                        "valid={}, steady={}, missing={}, first={}, interaction={}, error={}",
                        trial["valid"],
                        trial["steady_samples"],
                        trial["observations"]["missing"],
                        trial["observations"]["all_first_samples_verified"],
                        trial["observations"]["interference_verified"],
                        trial["error"]
                    );
                    report["trials"]
                        .as_array_mut()
                        .context("Missing attempts")?
                        .push(trial);
                    run.check_active()?;
                    if !pair_valid {
                        // Input drift invalidates all subsequent members, even if the workload also failed.
                        images.recheck(&run, &peer)?;
                    }
                }
                all_trials &= pair_valid;
                if !self.probe {
                    let mut pairing = if let [Some((base, b99, base_rate)), Some((candidate, c99, candidate_rate))] =
                        counts
                    {
                        let rates = candidate_rate.zip(base_rate);
                        pair_valid &= rates.is_some_and(|(c, b)| c.retained(b));
                        json!({"index":pair+1,"valid":pair_valid,"base_samples":base,"candidate_samples":candidate,
                            "sample_completion_ratio":(base>0).then(||candidate as f64/base as f64),
                            "active_burst_throughput_retained":rates.map(|(c,b)|c.retention(b)),
                            "commit_p99_ratio":(b99>0).then(||c99 as f64/b99 as f64)})
                    } else {
                        json!({"index":pair+1,"valid":false})
                    };
                    if self.mode == Mode::Slow {
                        let applied = delivery::retention(confirmations);
                        pair_valid &= applied.valid;
                        pairing["broker"] = serde_json::to_value(applied)?;
                        pairing["valid"] = json!(pair_valid);
                    }
                    report["pairs"]
                        .as_array_mut()
                        .context("Missing pairs")?
                        .push(pairing);
                }
                all &= pair_valid;
            }
            images.recheck(&run, &peer)?;
            report["inputs_after_measurement"] = json!(true);
            report["all_trials_valid"] = json!(all_trials);
            ensure!(all, "Failed measurement. See {}", path.display());
            report["paired_passed"] = json!(!self.probe && !self.diagnostic_pair);
            Ok(())
        })();
        let retired = scratch.close();
        if let Err(cause) = &measured {
            report["error"] = json!(format!("{cause:#}"));
        }
        if let Err(cause) = &retired {
            report["paired_passed"] = json!(false);
            report["retirement_error"] = json!(cause.to_string());
        }
        receipts::terminal(&path, &report)?;
        println!("{}", path.display());
        retired?;
        measured
    }
}
