//! Use one monotonic domain for the harness, its nested services and each client.
//! PIDs and ports are exclusive only while the corresponding services coexist.
use super::{
    super::{
        matrix::{Edition, Endpoint, Setup, Window},
        service::{validate_events, Event},
    },
    programs::Image,
};
use crate::verify::{
    evidence::Fingerprint,
    execution::Interval,
    terminal::{ExitPolicy, ProcessFacts, TerminalState},
};
use anyhow::{ensure, Result as AnyhowResult};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Case<'a> {
    pub(super) test: &'a str,
    artifact_sha256: Fingerprint<'a>,
    state: TerminalState,
    exit_code: i32,
    terminal_sha256: Fingerprint<'a>,
    #[serde(rename = "stdout_sha256")]
    _stdout: Fingerprint<'a>,
    pub(super) monotonic_ns: Interval,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Server<'a> {
    binding: &'a str,
    port: u16,
    pid: u32,
    program: &'a str,
    image_sha256: Fingerprint<'a>,
    terminal_sha256: Fingerprint<'a>,
    #[serde(rename = "stdout_sha256")]
    _stdout: Fingerprint<'a>,
    #[serde(rename = "stderr_sha256")]
    _stderr: Fingerprint<'a>,
    terminal: ProcessFacts,
    arguments: Vec<&'a str>,
    events: Vec<Event>,
    monotonic_ns: Interval,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Driver<'a> {
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) edition: Option<Edition>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) window: Option<Window>,
    #[serde(borrow)]
    pub(super) case: Case<'a>,
    servers: Vec<Server<'a>>,
}

#[derive(Default)]
pub(super) struct Timeline<'a> {
    terminals: BTreeSet<Fingerprint<'a>>,
    clients: BTreeMap<u64, u64>,
}

impl<'a> Timeline<'a> {
    pub(super) fn terminal(&mut self, key: Fingerprint<'a>) -> AnyhowResult<()> {
        ensure!(
            self.terminals.insert(key),
            "Reused original IEC process terminal"
        );
        Ok(())
    }

    pub(super) fn client(&mut self, key: Fingerprint<'a>, span: &Interval) -> AnyhowResult<()> {
        self.terminal(key)?;
        ensure!(
            span.start < span.end
                && self
                    .clients
                    .range(..span.end)
                    .next_back()
                    .is_none_or(|(_, end)| *end <= span.start),
            "Invalid or overlapping IEC client interval"
        );
        self.clients.insert(span.start, span.end);
        Ok(())
    }

    pub(super) fn case(
        &mut self,
        case: &Case<'a>,
        name: &str,
        program: Fingerprint<'_>,
    ) -> AnyhowResult<()> {
        ensure!(
            case.test == name
                && case.artifact_sha256 == program
                && case.state == TerminalState::Passed
                && case.exit_code == 0,
            "Missing or failed IEC case {name}"
        );
        self.client(case.terminal_sha256, &case.monotonic_ns)
    }

    pub(super) fn servers(
        &mut self,
        actual: &[Server<'a>],
        build: &Image<'_>,
        expected: Vec<Endpoint>,
        client: Option<&Interval>,
    ) -> AnyhowResult<()> {
        ensure!(
            actual.len() == expected.len(),
            "Incomplete IEC reference cohort"
        );
        let mut ports = BTreeSet::new();
        let mut processes = BTreeSet::new();
        let mut enclosing = client;
        // The recursive launcher waits for the innermost server first.
        for (entry, endpoint) in actual.iter().zip(expected.into_iter().rev()) {
            let program = endpoint.mode.application().file();
            let port = entry.port;
            let span = &entry.monotonic_ns;
            ensure!(
                entry.binding == endpoint.key
                    && port != 0
                    && ports.insert(port)
                    && entry.pid != 0
                    && processes.insert(entry.pid)
                    && entry.program == program
                    && build.programs.get(program) == Some(&entry.image_sha256)
                    && entry.terminal.verdict(ExitPolicy::Service)? == TerminalState::Passed
                    && entry.arguments == endpoint.mode.command(endpoint.edition, port)
                    && span.start < span.end
                    && enclosing
                        .is_none_or(|inner| span.start <= inner.start && inner.end <= span.end),
                "Wrong edition, lifetime, process or image for {}",
                endpoint.key
            );
            self.terminal(entry.terminal_sha256)?;
            validate_events(endpoint.mode, &entry.events)?;
            enclosing = Some(span);
        }
        Ok(())
    }

    pub(super) fn driver(
        &mut self,
        row: &Driver<'a>,
        role: (&str, Setup),
        coordinate: (Option<Edition>, Option<Window>),
        build: &Image<'_>,
        program: Fingerprint<'_>,
    ) -> AnyhowResult<()> {
        let (name, setup) = role;
        let (edition, window) = coordinate;
        ensure!(
            (row.edition, row.window) == coordinate,
            "Wrong IEC window or edition for {name}"
        );
        self.case(&row.case, name, program)?;
        self.servers(
            &row.servers,
            build,
            setup.endpoints(edition, window)?,
            Some(&row.case.monotonic_ns),
        )
    }
}
