//! One private server per endpoint. Monitor child streams through the shared process owner.
use super::{
    build::{Application, Images},
    matrix::{Endpoint, Mode},
};
use crate::verify::{
    abi::digest,
    execution::{CommandSpec, RunContext, ServiceExit},
    peer::Peer,
    receipts,
    terminal::ExitPolicy,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, VecDeque},
    fs::{self, File},
    io::{BufRead, BufReader, Read},
    path::Path,
    thread,
    time::Duration,
};

const EVENTS: usize = 1_024;
const TAIL_LINES: usize = 24;
const LINE_CHARS: usize = 2_048;
const READY: Duration = Duration::from_secs(5);

#[derive(Deserialize, Serialize, Debug, PartialEq, Eq)]
pub(super) enum Event {
    Start(u64),
    Health(u64),
    Done(u64),
}

#[derive(Default)]
struct Observed {
    events: Vec<Event>,
    tail: VecDeque<String>,
    ready: usize,
}

impl Observed {
    fn line(&mut self, line: &str, stdout: bool) -> AnyhowResult<()> {
        if stdout {
            if line == "READY" {
                self.ready += 1;
            }
            let (key, value) = line.split_once(' ').unwrap_or((line, ""));
            let event = match key {
                "CO_WAIT_START" => Some(Event::Start(value.parse()?)),
                "RCB_GET" => Some(Event::Health(value.parse()?)),
                "CO_WAIT_DONE" => Some(Event::Done(value.parse()?)),
                _ => None,
            };
            if let Some(event) = event {
                ensure!(
                    self.events.len() < EVENTS,
                    "IEC control evidence exceeded its event bound"
                );
                self.events.push(event);
            }
        }
        if self.tail.len() == TAIL_LINES {
            self.tail.pop_front();
        }
        let from = line
            .char_indices()
            .rev()
            .nth(LINE_CHARS - 1)
            .map_or(0, |(index, _)| index);
        self.tail.push_back(line[from..].into());
        Ok(())
    }

    fn read(path: &Path, stdout: bool) -> AnyhowResult<Self> {
        let mut stream = BufReader::new(File::open(path)?);
        let mut observed = Self::default();
        let mut line = String::new();
        loop {
            line.clear();
            let read = (&mut stream).take(1024 * 1024 + 1).read_line(&mut line)?;
            if read == 0 {
                break;
            }
            ensure!(
                read <= 1024 * 1024 && line.ends_with('\n'),
                "Truncated IEC output"
            );
            observed.line(line.trim_end(), stdout)?;
        }
        Ok(observed)
    }

    /// The association must receive an RCB Get during this precise delayed operation.
    fn delayed(events: &[Event]) -> AnyhowResult<()> {
        let mut start = None;
        let mut health = None;
        let mut end = None;
        for event in events {
            match *event {
                Event::Start(t) => {
                    ensure!(
                        start.replace(t).is_none() && end.is_none(),
                        "Repeated delayed control"
                    );
                }
                Event::Health(t) if start.is_some() && end.is_none() => {
                    health = Some(t);
                }
                Event::Done(t) => {
                    ensure!(
                        end.replace(t).is_none()
                            && start
                                .zip(health)
                                .is_some_and(|(from, get)| from <= get && get <= t),
                        "No RCB health exchange inside the delayed control"
                    );
                }
                Event::Health(_) => {}
            }
        }
        ensure!(end.is_some(), "No original delayed-control completion");
        Ok(())
    }
}

fn ready(path: &Path, scope: &RunContext) -> AnyhowResult<()> {
    let start = scope.bounded(READY)?;
    loop {
        start.check_active()?;
        if path.try_exists()? {
            let mut line = String::new();
            BufReader::new(File::open(path)?)
                .take(128)
                .read_line(&mut line)?;
            if line.ends_with('\n') {
                ensure!(
                    line.trim_end() == "READY",
                    "Wrong independent IEC startup line"
                );
                return Ok(());
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
}

pub(super) struct Hosts<'a> {
    pub(super) images: &'a Images,
    pub(super) peer: &'a Peer,
    pub(super) dir: &'a Path,
}

pub(super) type Environment = BTreeMap<String, String>;

impl Hosts<'_> {
    pub(super) fn serve<T>(
        &self,
        scope: &RunContext,
        endpoints: &[Endpoint],
        env: Environment,
        consume: impl FnOnce(&RunContext, Environment) -> AnyhowResult<T>,
    ) -> AnyhowResult<(T, Vec<Value>)> {
        let Some((selected, rest)) = endpoints.split_first() else {
            return Ok((consume(scope, env)?, Vec::new()));
        };
        ensure!(endpoints.len() <= 3, "Unexpected peer fan-out");
        let folder = self.dir.join(format!("server-{}", endpoints.len()));
        fs::create_dir(&folder)?;
        let port = self.peer.select_port(&folder, scope)?;
        let address = format!("127.0.0.1:{port}");
        ensure!(
            !env.values().any(|value| value == &address),
            "IEC server endpoint reused"
        );
        let kind = selected.mode.application();
        let program = self.images.select(kind)?;
        let args = selected.mode.command(selected.edition, port);
        let stem = folder.join("process");
        let out = stem.with_extension("stdout");
        let err = stem.with_extension("stderr");
        let mut command = CommandSpec::new(&program, &folder, Duration::from_secs(240))?;
        command.service_grace(Duration::from_secs(5))?;
        command.command().args(&args);
        let observed =
            command.with_service(scope, &stem, &[], ServiceExit::Success, |child, pid| {
                ready(&out, child)?;
                let mut env = env;
                ensure!(
                    env.insert(selected.key.clone(), address).is_none(),
                    "Duplicate IEC test endpoint"
                );
                if let Some(name) = &selected.pid {
                    ensure!(
                        env.insert(name.clone(), pid.to_string()).is_none(),
                        "Repeated service PID"
                    );
                }
                let (outcome, servers) = self.serve(child, rest, env, consume)?;
                Ok((outcome, servers, pid))
            });
        let ((result, mut servers, pid), terminal) = observed.with_context(|| {
            let diagnostics = |file: &Path| match Observed::read(file, false) {
                Ok(stream) => stream.tail.into_iter().collect::<Vec<_>>().join("\n"),
                Err(error) => format!("Unrecoverable stream: {error:#}"),
            };
            format!(
                "IEC {:?} {:?} stdout [{}] stderr [{}]",
                selected.edition,
                selected.mode,
                diagnostics(&out),
                diagnostics(&err)
            )
        })?;
        receipts::terminal(
            &folder.join("terminal.json"),
            &serde_json::to_value(&terminal)?,
        )?;
        terminal.confirmed_exit(Path::new("process"), ExitPolicy::Service)?;
        let (output, diagnostics) = terminal.original_logs(&stem)?;
        ensure!(
            terminal.cwd == folder
                && terminal
                    .argv
                    .first()
                    .is_some_and(|p| Path::new(p) == program)
                && terminal.argv.iter().skip(1).eq(&args),
            "Observed IEC peer used a different invocation"
        );
        let stdout = Observed::read(&out, true)?;
        let stderr = Observed::read(&err, false)?;
        ensure!(
            stdout.ready == 1 && self.images.select(kind)? == program,
            "Lost or duplicated IEC startup"
        );
        if matches!(kind, Application::Mms) {
            ensure!(
                stderr.tail.iter().any(|l| l == "SHUTDOWN_AFTER_STOP"),
                "MMS stop marker missing"
            );
        }
        if selected.mode == Mode::Delayed {
            Observed::delayed(&stdout.events)?;
        }
        servers.push(
            json!({"binding":selected.key,"pid":pid,"port":port,"program":kind.file(),"image_sha256":digest(&program)?,"terminal":terminal.facts,"arguments":args,
            "monotonic_ns":terminal.monotonic_ns,"events":stdout.events,"terminal_sha256":digest(&folder.join("terminal.json"))?,
            "stdout_sha256":output.sha256,"stderr_sha256":diagnostics.sha256}),
        );
        Ok((result, servers))
    }
}

pub(super) fn validate_events(mode: Mode, events: &[Event]) -> AnyhowResult<()> {
    ensure!(events.len() <= EVENTS, "IEC event overflow");
    if mode == Mode::Delayed {
        Observed::delayed(events)?;
    } else {
        ensure!(events.is_empty(), "Control events on a foreign fixture");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Observed, EVENTS, LINE_CHARS, TAIL_LINES};
    use anyhow::Result as AnyhowResult;

    #[test]
    fn a_health_read_outside_the_original_wait_is_not_an_interleaving() -> AnyhowResult<()> {
        for (lines, ok) in [
            (["CO_WAIT_START 1", "RCB_GET 2", "CO_WAIT_DONE 3"], true),
            (["RCB_GET 1", "CO_WAIT_START 2", "CO_WAIT_DONE 3"], false),
            (["CO_WAIT_START 1", "CO_WAIT_DONE 2", "RCB_GET 3"], false),
            (["CO_WAIT_START 1", "RCB_GET 2", "CO_WAIT_DONE 1"], false),
            (["CO_WAIT_START 1", "RCB_GET 2", "CO_WAIT_START 3"], false),
        ] {
            let mut observed = Observed::default();
            for line in lines {
                observed.line(line, true)?;
            }
            assert_eq!(Observed::delayed(&observed.events).is_ok(), ok);
        }
        Ok(())
    }

    #[test]
    fn truncating_diagnostics_must_never_truncate_evidence() -> AnyhowResult<()> {
        let mut capture = Observed::default();
        for _ in 0..EVENTS {
            capture.line("RCB_GET 10", true)?;
        }
        assert!(capture.line("CO_WAIT_DONE 11", true).is_err());
        for _ in 0..TAIL_LINES + 1 {
            capture.line(&"界".repeat(LINE_CHARS + 3), false)?;
        }
        assert_eq!(capture.events.len(), EVENTS);
        assert_eq!(capture.tail.len(), TAIL_LINES);
        assert!(capture
            .tail
            .iter()
            .all(|line| line.chars().count() == LINE_CHARS));
        Ok(())
    }
}
