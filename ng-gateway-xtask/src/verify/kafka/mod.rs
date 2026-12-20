//! Isolated Kafka and Pulsar owners, pinned broker tools and independent time consumers.
use super::{abi::digest, docker::Engine, execution::RunContext, peer::Peer};
use crate::build_artifacts::is_sha256;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs::{self, Permissions},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::Command,
    thread,
    time::Duration,
};
use uuid::Uuid;

pub(super) mod partitions;
pub(super) mod time;

pub(super) const TOPIC_BYTES: u64 = 512 * 1024 * 1024;
pub(super) const CONSUMER: &str = "/opt/kafka/bin/kafka-console-consumer.sh";

const KAFKA: &str =
    "apache/kafka@sha256:9916d60eca5d599550e2c320230808fda342124ba550bb4ac4ea8591803262a0";
const PULSAR: &str =
    "apachepulsar/pulsar@sha256:c30ad1646e00b2a7c9e89de949a91b6506afc5f1bd3f402a23eefc46990def88";
const STANDALONE_SHA256: &str = "f5e0299572043f2429e2681c0c11ec2ce0bc1f03d06b367fb1c54f232d19c485";
const EXTERNAL: u16 = 39092;
const CPU_LIMIT: u64 = 2;
const MEMORY_LIMIT: u64 = 2 * 1024 * 1024 * 1024;
const LOOPBACK: &str = "127.0.0.1";
const TIME_LABEL: &str = "timestamp-semantics";

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(variant_identifier, rename_all = "lowercase")]
pub(super) enum Broker {
    Kafka,
    Pulsar,
}

impl serde::Serialize for Broker {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(match self {
            Self::Kafka => "kafka",
            Self::Pulsar => "pulsar",
        })
    }
}

impl Broker {
    pub(super) fn release(self) -> &'static str {
        match self {
            Self::Kafka => "4.2.1",
            Self::Pulsar => "4.0.6",
        }
    }

    pub(super) fn image(self) -> &'static str {
        match self {
            Self::Kafka => KAFKA,
            Self::Pulsar => PULSAR,
        }
    }

    fn port(self, host: u16) -> u16 {
        match self {
            Self::Kafka => EXTERNAL,
            Self::Pulsar => host,
        }
    }

    fn endpoint(self, host: u16) -> String {
        let prefix = match self {
            Self::Kafka => "",
            Self::Pulsar => "pulsar://",
        };
        format!("{prefix}{LOOPBACK}:{host}")
    }

    fn options(self, host: u16) -> Vec<String> {
        let mut args = Vec::new();
        match self {
            Self::Kafka => {
                for item in [
                    "KAFKA_NODE_ID=1",
                    "KAFKA_PROCESS_ROLES=broker,controller",
                    &format!("KAFKA_LISTENERS=PLAINTEXT://:9092,CONTROLLER://:9093,EXTERNAL://:{EXTERNAL}"),
                    &format!("KAFKA_ADVERTISED_LISTENERS=PLAINTEXT://localhost:9092,EXTERNAL://{LOOPBACK}:{host}"),
                    "KAFKA_LISTENER_SECURITY_PROTOCOL_MAP=CONTROLLER:PLAINTEXT,PLAINTEXT:PLAINTEXT,EXTERNAL:PLAINTEXT",
                    "KAFKA_CONTROLLER_QUORUM_VOTERS=1@localhost:9093",
                    "KAFKA_CONTROLLER_LISTENER_NAMES=CONTROLLER",
                    "KAFKA_INTER_BROKER_LISTENER_NAME=PLAINTEXT",
                    "KAFKA_OFFSETS_TOPIC_REPLICATION_FACTOR=1",
                    "KAFKA_TRANSACTION_STATE_LOG_REPLICATION_FACTOR=1",
                    "KAFKA_TRANSACTION_STATE_LOG_MIN_ISR=1",
                    "KAFKA_GROUP_INITIAL_REBALANCE_DELAY_MS=0",
                    "KAFKA_NUM_PARTITIONS=1",
                    "KAFKA_LOG_RETENTION_HOURS=1",
                    "KAFKA_HEAP_OPTS=-Xms256m -Xmx768m",
                ] { args.extend(["--env".into(),item.into()]); }
                args.extend(
                    [
                        "--label",
                        "io.ng-gateway.foundation=mapped-json",
                        "--health-cmd",
                        "bash -c 'exec 3<>/dev/tcp/127.0.0.1/9092'",
                        "--health-interval",
                        "2s",
                        "--health-timeout",
                        "3s",
                        "--health-retries",
                        "30",
                        KAFKA,
                    ]
                    .map(str::to_owned),
                );
            }
            Self::Pulsar => {
                args.extend(
                    [
                        "--env",
                        "PULSAR_MEM=-Xms256m -Xmx768m -XX:MaxDirectMemorySize=512m",
                        "--health-cmd",
                        "curl -fsS http://127.0.0.1:8080/admin/v2/brokers/health",
                        "--health-interval",
                        "3s",
                        "--health-retries",
                        "40",
                        PULSAR,
                        "bin/pulsar",
                        "standalone",
                        "--no-functions-worker",
                        "--no-stream-storage",
                    ]
                    .map(str::to_owned),
                );
            }
        }
        args
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    broker: Broker,
    image: String,
    image_id: String,
    container: String,
    host_port: u16,
    owner: String,
    name: String,
}

fn valid_id(id: &str) -> bool {
    Uuid::try_parse(id).is_ok_and(|x| x.get_version_num() == 4 && x.simple().to_string() == id)
}

impl Identity {
    fn selected(&self, broker: Broker, version: &str) -> AnyhowResult<()> {
        ensure!(
            self.broker == broker
                && self.image == broker.image()
                && version == broker.release()
                && self.image_id.strip_prefix("sha256:").is_some_and(is_sha256)
                && self.host_port > 0
                && is_sha256(&self.container)
                && self
                    .name
                    .strip_prefix("ng-reference-")
                    .is_some_and(valid_id)
                && valid_id(&self.owner),
            "Unbound {} broker",
            broker.release()
        );
        Ok(())
    }
    fn check(&self, active: &Value, running: bool) -> AnyhowResult<()> {
        let config = &active["Config"];
        let host = &active["HostConfig"];
        let binding = format!("{}/tcp", self.broker.port(self.host_port));
        let ports = json!([{"HostIp":LOOPBACK,"HostPort":self.host_port.to_string()}]);
        ensure!(
            self.host_port > 0
                && self.image == self.broker.image()
                && self.image_id.strip_prefix("sha256:").is_some_and(is_sha256)
                && is_sha256(&self.container)
                && active["Name"] == format!("/{}", self.name)
                && active["Id"] == self.container
                && active["Image"] == self.image_id
                && config["Image"] == self.image
                && config["Labels"]["ng-gateway.owner"] == self.name
                && config["Labels"]["io.ng-gateway.owner"] == self.owner
                && config["Labels"]["io.ng-gateway.time-fixture"] == TIME_LABEL
                && host["NanoCpus"] == CPU_LIMIT * 1_000_000_000
                && host["Memory"] == MEMORY_LIMIT
                && host["Privileged"] == false
                && host["PidMode"] != "host"
                && host["NetworkMode"] == "bridge"
                && host["PortBindings"] == json!({(binding.as_str()):ports})
                && active["Mounts"]
                    .as_array()
                    .is_some_and(|items| items.iter().all(|m| m["Type"] == "volume"
                        && self.broker == Broker::Kafka
                        && matches!(
                            m["Destination"].as_str(),
                            Some(
                                "/etc/kafka/secrets" | "/mnt/shared/config" | "/var/lib/kafka/data"
                            )
                        )))
                && active["State"]["Running"] == running
                && (!running || active["NetworkSettings"]["Ports"][&binding] == ports),
            "Foreign broker image, container, listener or resource policy"
        );
        Ok(())
    }
}

/// The supplied image's original entry point can consume a validated configuration directly.
fn configure_pulsar(
    engine: &Engine,
    run: &RunContext,
    work: &Path,
    identity: &Identity,
) -> AnyhowResult<()> {
    let file = work.join("standalone.conf");
    let target = format!("{}:/pulsar/conf/standalone.conf", identity.container);
    let name = file.to_str().context("Invalid settings name")?;
    engine.execute(run, &["cp", &target, name], 20)?;
    ensure!(
        file.canonicalize()? == file && digest(&file)? == STANDALONE_SHA256,
        "Unexpected Pulsar standalone configuration"
    );
    let original = fs::read_to_string(&file)?;
    let mut changed = String::new();
    let mut counts = [0, 0];
    for line in original.split_inclusive('\n') {
        match line {
            "brokerServicePort=6650\n" => {
                counts[0] += 1;
                changed.push_str(&format!("brokerServicePort={}\n", identity.host_port));
            }
            "advertisedAddress=\n" => {
                counts[1] += 1;
                changed.push_str("advertisedAddress=127.0.0.1\n");
            }
            _ => changed.push_str(line),
        }
    }
    ensure!(counts == [1, 1], "Ambiguous Pulsar configuration");
    fs::write(&file, &changed)?;
    fs::set_permissions(&file, Permissions::from_mode(0o644))?;
    engine.execute(run, &["cp", name, &target], 20)?;
    let actual = work.join("installed.conf");
    engine.execute(
        run,
        &[
            "cp",
            &target,
            actual.to_str().context("Invalid readback path")?,
        ],
        20,
    )?;
    ensure!(
        fs::read_to_string(actual)? == changed,
        "Changed installed Pulsar configuration"
    );
    Ok(())
}

pub(super) struct Session<'a> {
    engine: &'a Engine,
    identity: Identity,
    started_at: String,
    version: String,
}

impl Session<'_> {
    fn inspect(&self, run: &RunContext) -> AnyhowResult<Value> {
        let details = self
            .engine
            .owned(run, &self.identity.name)?
            .context("Lost verification broker")?;
        self.identity.check(&details, true)?;
        Ok(details)
    }

    fn ready(&self, run: &RunContext) -> AnyhowResult<String> {
        let deadline = run.bounded(Duration::from_secs(match self.identity.broker {
            Broker::Kafka => 80,
            Broker::Pulsar => 120,
        }))?;
        loop {
            deadline.check_active()?;
            let state = self.inspect(&deadline)?;
            match state["State"]["Health"]["Status"].as_str() {
                Some("healthy") => {
                    return Ok(state["State"]["StartedAt"]
                        .as_str()
                        .context("Missing broker start")?
                        .to_owned())
                }
                Some("starting") => thread::sleep(Duration::from_secs(1)),
                _ => anyhow::bail!(
                    "Owned {:?} broker failed health check",
                    self.identity.broker
                ),
            }
        }
    }

    fn version(&self, run: &RunContext) -> AnyhowResult<String> {
        let id = &self.identity.container;
        let version = match self.identity.broker {
            Broker::Kafka => {
                self.engine.execute(
                    run,
                    &[
                        "exec",
                        id,
                        "/opt/kafka/bin/kafka-topics.sh",
                        "--bootstrap-server",
                        "localhost:9092",
                        "--list",
                    ],
                    20,
                )?;
                self.engine.read(
                    run,
                    &["exec", id, "/opt/kafka/bin/kafka-topics.sh", "--version"],
                    15,
                )?
            }
            Broker::Pulsar => self
                .engine
                .read(run, &["exec", id, "bin/pulsar", "version"], 20)?,
        };
        let release = match self.identity.broker {
            Broker::Kafka => version.as_str(),
            Broker::Pulsar => version
                .lines()
                .next()
                .and_then(|line| line.strip_prefix("Current version of pulsar is: "))
                .context("Missing Pulsar release")?,
        };
        ensure!(
            release == self.identity.broker.release(),
            "Unexpected independent broker version"
        );
        Ok(release.to_owned())
    }
}

fn serve<T>(
    engine: &Engine,
    run: &RunContext,
    work: &Path,
    peer: &Peer,
    broker: Broker,
    owner: &str,
    client: impl FnOnce(&Session<'_>) -> AnyhowResult<T>,
) -> AnyhowResult<T> {
    fs::create_dir(work)?;
    let host_port = peer.select_port(work, run)?;
    let name = format!("ng-reference-{}", Uuid::new_v4().simple());
    let mut acquired = None;
    let result = (|| {
        ensure!(
            engine.owned(run, &name)?.is_none(),
            "Reference owner already occupied"
        );
        let (mut spec, log) = engine.command(180)?;
        spec.command()
            .args([
                "create",
                "--name",
                &name,
                "--network",
                "bridge",
                "--label",
                &format!("ng-gateway.owner={name}"),
                "--label",
                &format!("io.ng-gateway.owner={owner}"),
                "--label",
                &format!("io.ng-gateway.time-fixture={TIME_LABEL}"),
                "--cpus",
                &CPU_LIMIT.to_string(),
                "--memory",
                &MEMORY_LIMIT.to_string(),
                "--publish",
                &format!("{LOOPBACK}:{host_port}:{}", broker.port(host_port)),
            ])
            .args(broker.options(host_port));
        let result = spec.run(run, &log, &[])?;
        result.require_success()?;
        let id = fs::read_to_string(result.log.context("Missing container identity")?.path)?
            .trim()
            .to_owned();
        ensure!(is_sha256(&id), "Invalid container identity");
        acquired = Some(id.clone());
        let image_id = engine.read(
            run,
            &["image", "inspect", "--format", "{{.Id}}", broker.image()],
            15,
        )?;
        let identity = Identity {
            broker,
            container: id,
            image: broker.image().into(),
            image_id,
            host_port,
            name: name.clone(),
            owner: owner.to_owned(),
        };
        let actual = engine.owned(run, &name)?.context("Unowned broker")?;
        identity.check(&actual, false)?;
        if broker == Broker::Pulsar {
            configure_pulsar(engine, run, work, &identity)?;
        }
        engine.execute(run, &["start", &identity.container], 30)?;
        let mut session = Session {
            engine,
            identity,
            started_at: String::new(),
            version: String::new(),
        };
        session.started_at = session.ready(run)?;
        session.version = session.version(run)?;
        let outcome = client(&session)?;
        session.inspect(run)?;
        Ok(outcome)
    })();
    match (result, engine.retire(&name, acquired.as_deref())) {
        (value, Ok(())) => value,
        (Ok(_), Err(cleanup)) => Err(cleanup),
        (Err(error), Err(cleanup)) => {
            Err(error).context(format!("Broker retirement failed: {cleanup:#}"))
        }
    }
}

/// The orchestrator chooses topic namespaces independently of the producer and both consumers.
pub(super) struct TimePeers<'a> {
    kafka: &'a Session<'a>,
    pulsar: &'a Session<'a>,
    modbus: String,
    iec104: Option<String>,
}
impl TimePeers<'_> {
    pub(super) fn bind(&self, command: &mut Command) {
        let kafka = &self.kafka.identity;
        let pulsar = &self.pulsar.identity;
        self.kafka.engine.bind(command);
        command
            .env("NG_TIME_BROKER_OWNER", &kafka.owner)
            .env("NG_TIME_KAFKA_CONTAINER", &kafka.container)
            .env("NG_TIME_PULSAR_CONTAINER", &pulsar.container)
            .env(
                "NG_TIME_KAFKA_BOOTSTRAP",
                Broker::Kafka.endpoint(kafka.host_port),
            )
            .env(
                "NG_TIME_PULSAR_URL",
                Broker::Pulsar.endpoint(pulsar.host_port),
            )
            .env("NG_TIME_MODBUS_TOPIC_ID", &self.modbus);
        if let Some(id) = &self.iec104 {
            command.env("NG_TIME_IEC104_TOPIC_ID", id);
        }
    }

    fn receipt(&self, run: &RunContext) -> AnyhowResult<Value> {
        let evidence = |session: &Session<'_>| -> AnyhowResult<Value> {
            let final_start = session.ready(run)?;
            ensure!(
                final_start != session.started_at,
                "Broker never crossed a restart boundary"
            );
            Ok(
                json!({"identity":session.identity,"initial_start":session.started_at,"final_start":final_start,"version":session.version}),
            )
        };
        Ok(
            json!({"kafka":evidence(self.kafka)?,"pulsar":evidence(self.pulsar)?,
            "modbus":self.modbus,"iec104":self.iec104}),
        )
    }
}

pub(super) fn time_peers<T>(
    work: &Path,
    peer: &Peer,
    run: &RunContext,
    include_iec104: bool,
    client: impl FnOnce(&TimePeers<'_>) -> AnyhowResult<T>,
) -> AnyhowResult<(T, Value)> {
    let engine = Engine::local(&work.join("time-engine"), run)?;
    let owner = Uuid::new_v4().simple().to_string();
    serve(
        &engine,
        run,
        &work.join("kafka"),
        peer,
        Broker::Kafka,
        &owner,
        |kafka| {
            serve(
                &engine,
                run,
                &work.join("pulsar"),
                peer,
                Broker::Pulsar,
                &owner,
                |pulsar| {
                    let peers = TimePeers {
                        kafka,
                        pulsar,
                        modbus: Uuid::new_v4().simple().to_string(),
                        iec104: include_iec104.then(|| Uuid::new_v4().simple().to_string()),
                    };
                    let output = client(&peers)?;
                    Ok((output, peers.receipt(run)?))
                },
            )
        },
    )
}
