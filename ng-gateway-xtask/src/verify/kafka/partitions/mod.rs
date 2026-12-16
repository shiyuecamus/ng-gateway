//! Create, interrupt and consume two private Kafka topics through the image's own CLI.
use super::{serve, Broker, Identity, Session, CONSUMER};
use crate::verify::{abi::digest, docker::Engine, execution::RunContext, peer::Peer};
use anyhow::{ensure, Context, Result as AnyhowResult};
use chrono::DateTime;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{fs, path::Path, process::Command};
use uuid::Uuid;

const TOPICS: &str = "/opt/kafka/bin/kafka-topics.sh";
const OFFSETS: &str = "/opt/kafka/bin/kafka-get-offsets.sh";
const BOOTSTRAP: &str = "localhost:9092";
const MAX_RECORDS: usize = 20_000;
pub(in crate::verify) const ROUTES: [&str; 2] = ["a", "b"];

pub(in crate::verify) fn verify(
    broker: &Value,
    image: &Value,
    offsets: &Value,
) -> AnyhowResult<[usize; 2]> {
    let selected = Identity::deserialize(&broker["identity"])?;
    selected.selected(
        Broker::Kafka,
        broker["version"].as_str().context("No Kafka release")?,
    )?;
    let totals = <[usize; 2]>::deserialize(offsets)?;
    ensure!(
        selected.image_id == *image
            && totals.iter().all(|n| (1..=MAX_RECORDS).contains(n))
            && broker["startup"]
                .as_str()
                .is_some_and(|stamp| DateTime::parse_from_rfc3339(stamp).is_ok())
            && broker["topic"]
                .as_str()
                .and_then(|name| name.strip_prefix("foundation-mapped-"))
                .is_some_and(super::valid_id),
        "Wrong Kafka instance, topic or offsets"
    );
    Ok(totals)
}

fn offset(topic: &str, text: &str) -> AnyhowResult<usize> {
    let value = text
        .strip_prefix(topic)
        .and_then(|tail| tail.strip_prefix(":0:"))
        .filter(|tail| !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()))
        .context("Missing independent Kafka partition offset")?;
    let count = value.parse()?;
    ensure!(
        count <= MAX_RECORDS,
        "Kafka partition exceeds the registered record budget"
    );
    Ok(count)
}

fn processed(expected: usize, stderr: &str) -> AnyhowResult<()> {
    let mut totals = stderr
        .lines()
        .filter(|line| line.starts_with("Processed a total of "));
    let summary = format!("Processed a total of {expected} messages");
    ensure!(
        expected > 0 && totals.next() == Some(summary.as_str()) && totals.next().is_none(),
        "Kafka client did not confirm every committed record"
    );
    Ok(())
}

pub(in crate::verify) struct Topics<'a> {
    session: &'a Session<'a>,
    prefix: String,
}

pub(in crate::verify) fn recorded_schedule(broker: &Value) -> AnyhowResult<Value> {
    let identity = Identity::deserialize(&broker["identity"])?;
    identity.selected(
        Broker::Kafka,
        broker["version"]
            .as_str()
            .context("Missing Kafka version")?,
    )?;
    ensure!(
        broker["topic"]
            .as_str()
            .and_then(|s| s.strip_prefix("foundation-mapped-"))
            .is_some_and(super::valid_id),
        "Invalid retained Kafka workload"
    );
    Ok(
        json!({"topic":broker["topic"],"broker":identity.broker.endpoint(identity.host_port),"broker_container":identity.container}),
    )
}

impl Topics<'_> {
    pub(in crate::verify) fn bind(&self, command: &mut Command) {
        self.session.engine.bind(command);
    }

    pub(in crate::verify) fn schedule(&self) -> Value {
        let broker = &self.session.identity;
        json!({"topic":self.prefix,"broker":broker.broker.endpoint(broker.host_port),"broker_container":broker.container})
    }

    pub(in crate::verify) fn identity(&self) -> Value {
        json!({"identity":self.session.identity,"startup":self.session.started_at,"version":self.session.version,"topic":self.prefix})
    }

    fn check(&self, run: &RunContext, paused: bool) -> AnyhowResult<()> {
        let actual = self.session.inspect(run)?;
        ensure!(
            actual["State"]["StartedAt"] == self.session.started_at
                && actual["State"]["Paused"] == paused,
            "Wrong Kafka instance or pause state"
        );
        Ok(())
    }

    fn change(&self, run: &RunContext, topic: &str, create: bool) -> AnyhowResult<()> {
        let mut args = vec![
            "exec",
            &self.session.identity.container,
            TOPICS,
            "--bootstrap-server",
            BOOTSTRAP,
            if create { "--create" } else { "--delete" },
            "--topic",
            topic,
        ];
        if create {
            args.extend(["--partitions", "1", "--replication-factor", "1"]);
        }
        self.session.engine.execute(run, &args, 30)?;
        Ok(())
    }

    fn count(&self, run: &RunContext, topic: &str, timeout: u64) -> AnyhowResult<usize> {
        let result = self.session.engine.read(
            run,
            &[
                "exec",
                &self.session.identity.container,
                OFFSETS,
                "--bootstrap-server",
                BOOTSTRAP,
                "--topic",
                topic,
                "--time",
                "-1",
            ],
            timeout,
        )?;
        offset(topic, &result)
    }

    pub(in crate::verify) fn initial_offset(&self, run: &RunContext) -> AnyhowResult<usize> {
        self.count(run, &format!("{}-a", self.prefix), 10)
    }

    /// A failed client or signal may arrive after Docker applied the pause. Confirm and resume by ID.
    pub(in crate::verify) fn paused<T>(
        &self,
        run: &RunContext,
        observe: impl FnOnce() -> AnyhowResult<T>,
    ) -> AnyhowResult<T> {
        self.check(run, false)?;
        let id = &self.session.identity.container;
        let engine = self.session.engine;
        let result = (|| {
            engine.execute(run, &["pause", id], 10)?;
            self.check(run, true)?;
            let witness = observe()?;
            self.check(run, true)?;
            Ok(witness)
        })();
        let cleanup = (|| -> AnyhowResult<()> {
            let retire = RunContext::teardown();
            let state = self.session.inspect(&retire)?;
            if state["State"]["Paused"] == true {
                engine.execute(&retire, &["unpause", id], 10)?;
            } else {
                ensure!(
                    result.is_err(),
                    "Kafka resumed before the end of the observation"
                );
            }
            self.check(&retire, false)
        })();
        match (result, cleanup) {
            (value, Ok(())) => value,
            (Ok(_), Err(secondary)) => Err(secondary),
            (Err(cause), Err(secondary)) => {
                Err(cause).context(format!("Kafka resume: {secondary:#}"))
            }
        }
    }

    fn consume(&self, run: &RunContext, topic: &str, destination: &Path) -> AnyhowResult<usize> {
        let expected = self.count(run, topic, 30)?;
        ensure!(expected > 0, "Empty Kafka partition");
        let (mut spec, log) = self.session.engine.command(25)?;
        spec.command().args([
            "exec",
            &self.session.identity.container,
            CONSUMER,
            "--bootstrap-server",
            BOOTSTRAP,
            "--topic",
            topic,
            "--from-beginning",
            "--max-messages",
            &expected.to_string(),
            "--timeout-ms",
            "15000",
        ]);
        let result = spec.read_topic(run, &log)?;
        result.require_success()?;
        let rows = result.log.context("Missing Kafka partition")?;
        let stderr = result.stderr.context("No Kafka confirmation")?;
        processed(expected, &fs::read_to_string(&stderr.path)?)?;
        ensure!(
            stderr.sha256 == digest(&stderr.path)?
                && rows.bytes > 0
                && self.count(run, topic, 30)? == expected,
            "Kafka partition changed during consumption"
        );
        fs::hard_link(&rows.path, destination)?;
        ensure!(
            digest(destination)? == rows.sha256,
            "Changed Kafka observation"
        );
        fs::remove_file(rows.path)?;
        Ok(expected)
    }

    pub(in crate::verify) fn read(&self, run: &RunContext, out: &Path) -> AnyhowResult<[usize; 2]> {
        self.check(run, false)?;
        let mut counts = [0; 2];
        for (slot, route) in counts.iter_mut().zip(ROUTES) {
            let topic = format!("{}-{route}", self.prefix);
            *slot = self.consume(run, &topic, &out.join(format!("broker-{route}.jsonl")))?;
        }
        self.check(run, false)?;
        Ok(counts)
    }
}

/// A metric may reuse a healthy isolated broker, never a pair's topic namespace.
pub(in crate::verify) fn mapped<T>(
    work: &Path,
    peer: &Peer,
    run: &RunContext,
    client: impl FnOnce(&Session<'_>) -> AnyhowResult<T>,
) -> AnyhowResult<T> {
    let engine = Engine::local(&work.join("kafka-engine"), run)?;
    serve(
        &engine,
        run,
        &work.join("kafka-peer"),
        peer,
        Broker::Kafka,
        &Uuid::new_v4().simple().to_string(),
        client,
    )
}

impl Session<'_> {
    pub(in crate::verify) fn topics<T>(
        &self,
        run: &RunContext,
        client: impl FnOnce(&Topics<'_>) -> AnyhowResult<T>,
    ) -> AnyhowResult<T> {
        ensure!(
            self.identity.broker == Broker::Kafka,
            "A Kafka broker is required"
        );
        let topics = Topics {
            session: self,
            prefix: format!("foundation-mapped-{}", Uuid::new_v4().simple()),
        };
        topics.check(run, false)?;
        let mut created = Vec::new();
        let result = (|| {
            for tag in ROUTES {
                let topic = format!("{}-{tag}", topics.prefix);
                topics.change(run, &topic, true)?;
                created.push(topic);
            }
            client(&topics)
        })();
        let retire = RunContext::teardown();
        let failures = created
            .iter()
            .filter_map(|name| topics.change(&retire, name, false).err())
            .collect::<Vec<_>>();
        if failures.is_empty() {
            return result;
        }
        let reason = format!("Kafka topic retirement failed: {failures:?}");
        match result {
            Ok(_) => anyhow::bail!(reason),
            Err(error) => Err(error).context(reason),
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/kafka_offsets.rs"]
mod tests;
