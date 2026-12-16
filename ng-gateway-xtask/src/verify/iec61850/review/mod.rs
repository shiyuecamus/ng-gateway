//! Verify the portable inventory independently of the selector and the server's own success marker.
use self::{
    execution::{Case, Driver, Server, Timeline},
    programs::{Compilation, Compiler, Image, Pure, Selected},
};
use super::{
    build::{Application, DEFAULT},
    capture::Capture,
    matrix::{
        Edition, Endpoint, Mode, Setup, Window, CAPTURE_TEST, CORE_GI, CORE_OVERFLOW, DRIVERS,
        MMS_TEST,
    },
    FIXTURES, UPSTREAM,
};
use crate::verify::{
    evidence::Fingerprint,
    execution::Interval,
    native_cases::SIGNED,
    system::cohort::{Native, Proof},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{de::IgnoredAny, Deserialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    iter,
    path::Path,
};

mod execution;
mod programs;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Source<'a> {
    repository: &'a str,
    commit: &'a str,
}

impl Source<'_> {
    fn check(&self) -> AnyhowResult<()> {
        ensure!(
            self.repository == UPSTREAM.repository && self.commit == UPSTREAM.commit,
            "Unexpected IEC source"
        );
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreparedProgram<'a> {
    sha256: Fingerprint<'a>,
    fixture: &'a str,
    fixture_sha256: Fingerprint<'a>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Preparation<'a> {
    version: &'a str,
    source: Source<'a>,
    archive_sha256: Fingerprint<'a>,
    build: Image<'a>,
    programs: BTreeMap<&'a str, PreparedProgram<'a>>,
    startup: Vec<Server<'a>>,
    // The acquisition owner checks all Git operations and the original archive.
    #[serde(rename = "steps")]
    _steps: IgnoredAny,
}

/// Bind all four default applications and the independently terminated association test.
pub(in crate::verify) fn prepared(
    root: &Path,
    record: &Value,
    files: &BTreeMap<String, String>,
) -> AnyhowResult<BTreeMap<String, String>> {
    let prep = Preparation::deserialize(record).context("Invalid IEC preparation receipt")?;
    prep.source.check()?;
    prep.build.inspect(root, prep.archive_sha256, true)?;
    ensure!(
        prep.version == "1.6.1" && prep.build.matches(files) && prep.programs.len() == files.len(),
        "Unregistered IEC 61850 preparation profile"
    );
    let mut fixtures = BTreeMap::new();
    for app in [
        Application::Mms,
        Application::Control,
        Application::Engineering,
        Application::Goose,
    ] {
        let item = prep
            .programs
            .get(app.file())
            .context("Missing IEC application")?;
        let path = format!("{FIXTURES}/{}", app.source());
        ensure!(
            item.fixture == path
                && prep.build.fixtures.get(app.source()) == Some(&item.fixture_sha256)
                && prep.build.programs.get(app.file()) == Some(&item.sha256),
            "Unregistered IEC application {}",
            app.file()
        );
        fixtures.insert(app.file().to_owned(), path);
    }
    Timeline::default().servers(
        &prep.startup,
        &prep.build,
        vec![Endpoint::new(Edition::Ed2, Mode::Association, "PEER_ADDR")],
        None,
    )?;
    Ok(fixtures)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Windows<'a> {
    #[serde(borrow)]
    builds: Vec<Image<'a>>,
    cases: Vec<Driver<'a>>,
}

impl<'a> Windows<'a> {
    fn verify(
        &self,
        program: Fingerprint<'a>,
        original: &Image<'_>,
        timeline: &mut Timeline<'a>,
    ) -> AnyhowResult<()> {
        ensure!(
            self.builds.len() == Window::ALL.len() && original.window == DEFAULT,
            "Missing or repeated IEC build"
        );
        let mut headers = BTreeSet::new();
        let mut programs = BTreeSet::new();
        let mut roles = BTreeMap::new();
        for build in iter::once(original).chain(&self.builds) {
            let control = build
                .programs
                .get(Application::Control.file())
                .context("Missing control program")?;
            ensure!(
                build.commit == UPSTREAM.commit
                    && build.source_archive_sha256 == original.source_archive_sha256
                    && headers.insert(build.header_sha256)
                    && programs.insert(control)
                    && roles.insert(build.window, build).is_none(),
                "A control-window variant reused another build"
            );
        }
        let mut expected = BTreeSet::new();
        for window in Window::ALL {
            for edition in Edition::ALL {
                for &(name, setup) in DRIVERS {
                    if setup == Setup::Window {
                        expected.insert((window, edition, name));
                    }
                }
            }
        }
        ensure!(expected.len() == 12, "Control matrix declaration drift");
        for cell in &self.cases {
            let window = cell.window.context("Missing negotiated window")?;
            let edition = cell.edition.context("Missing negotiated edition")?;
            let name = cell.case.test;
            ensure!(
                expected.remove(&(window, edition, name)),
                "Repeated or unregistered IEC control cell"
            );
            let build = roles
                .get(&window.size())
                .context("No matching IEC control build")?;
            timeline.driver(
                cell,
                (name, Setup::Window),
                (Some(edition), Some(window)),
                build,
                program,
            )?;
        }
        ensure!(expected.is_empty(), "Missing original IEC control window");
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Exchange<'a> {
    phase: &'a str,
    edition: Edition,
    program: &'a str,
    reports: usize,
    #[serde(rename = "stdout_sha256")]
    _stdout: Fingerprint<'a>,
    #[serde(rename = "stderr_sha256")]
    _stderr: Fingerprint<'a>,
    terminal_sha256: Fingerprint<'a>,
    monotonic_ns: Interval,
    #[serde(deserialize_with = "Option::deserialize")]
    classification: Option<Case<'a>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Observed<'a> {
    #[serde(borrow)]
    capture: Exchange<'a>,
    servers: Vec<Server<'a>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditionRun<'a> {
    edition: Edition,
    #[serde(borrow)]
    captures: Vec<Observed<'a>>,
    mms: Driver<'a>,
    drivers: BTreeMap<&'a str, Driver<'a>>,
}

impl<'a> EditionRun<'a> {
    fn verify(
        &self,
        standard: &Image<'_>,
        selected: &Selected<'_>,
        timeline: &mut Timeline<'a>,
    ) -> AnyhowResult<()> {
        let edition = self.edition;
        ensure!(
            self.captures.len() == Capture::ALL.len(),
            "Incomplete C captures"
        );
        for capture in Capture::ALL {
            let name = capture.name();
            let observed = self
                .captures
                .iter()
                .find(|item| item.capture.phase == name)
                .context("Absent MMS capture")?;
            let raw = &observed.capture;
            let mode = capture.service();
            ensure!(
                raw.edition == edition
                    && raw.program == mode.application().file()
                    && raw.reports > 0,
                "Missing live MMS report for {name}"
            );
            timeline.client(raw.terminal_sha256, &raw.monotonic_ns)?;
            let mut span = Interval {
                start: raw.monotonic_ns.start,
                end: raw.monotonic_ns.end,
            };
            if capture == Capture::Control {
                let classification = raw
                    .classification
                    .as_ref()
                    .context("Missing control classification")?;
                ensure!(
                    raw.reports == 4 && span.end <= classification.monotonic_ns.start,
                    "Missing or premature control classification"
                );
                timeline.case(classification, CAPTURE_TEST, selected.control)?;
                span.end = classification.monotonic_ns.end;
            } else {
                ensure!(
                    raw.classification.is_none(),
                    "Control classification on a non-control capture"
                );
            }
            timeline.servers(
                &observed.servers,
                standard,
                vec![Endpoint::new(edition, mode, "CAPTURE_ADDR")],
                Some(&span),
            )?;
        }
        timeline.driver(
            &self.mms,
            (MMS_TEST, Setup::One("PEER_ADDR", Mode::Association)),
            (Some(edition), None),
            standard,
            selected.mms,
        )?;
        let mut required = 0;
        for &(name, setup) in DRIVERS {
            if setup.per_edition() && !(edition == Edition::Ed1 && setup == Setup::TimedReservation)
            {
                required += 1;
                let row = self
                    .drivers
                    .get(name)
                    .with_context(|| format!("Missing IEC behavior {name}"))?;
                timeline.driver(
                    row,
                    (name, setup),
                    (Some(edition), None),
                    standard,
                    selected.driver,
                )?;
            }
        }
        ensure!(
            required == self.drivers.len(),
            "Extra edition-specific IEC outcomes"
        );
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tls<'a> {
    version: &'a str,
    #[serde(rename = "sha256")]
    _program: Fingerprint<'a>,
    case: Case<'a>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Independent<'a> {
    #[serde(borrow)]
    coupled: BTreeMap<&'a str, Driver<'a>>,
    tls: Tls<'a>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation<'a> {
    edition: Edition,
    #[serde(borrow)]
    case: Case<'a>,
    servers: Vec<Server<'a>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Host<'a> {
    cohort: BTreeMap<String, String>,
    native_manifest: Proof,
    #[serde(borrow)]
    build_id: Fingerprint<'a>,
    iec_image_sha256: Fingerprint<'a>,
    signed_material: Case<'a>,
    observations: Vec<Observation<'a>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Run<'a> {
    #[serde(borrow)]
    source: Source<'a>,
    source_archive_sha256: Fingerprint<'a>,
    peer_sha256: Fingerprint<'a>,
    compiler: Compiler<'a>,
    core_build: Compilation<'a>,
    native: Host<'a>,
    c_build: Image<'a>,
    pure: BTreeMap<&'a str, Pure<'a>>,
    editions: Vec<EditionRun<'a>>,
    independent: Independent<'a>,
    windows: Windows<'a>,
}

/// A collection run must use the peer build and native modules verified by the enclosing system test.
pub(in crate::verify) struct Collection<'a> {
    pub(in crate::verify) programs: &'a BTreeMap<String, String>,
    pub(in crate::verify) cohort: BTreeMap<String, String>,
}

pub(in crate::verify) fn verify(
    root: &Path,
    record: &Value,
    peer: &str,
    collection: Option<Collection<'_>>,
) -> AnyhowResult<()> {
    let run = Run::deserialize(record).context("Malformed IEC runtime proof")?;
    run.source.check()?;
    let standard = &run.c_build;
    let native = &run.native;
    ensure!(
        run.core_build.sdk_build_id == Some(native.build_id),
        "Core and Native SDK build identities disagree"
    );
    ensure!(
        <&str>::from(run.peer_sha256) == peer,
        "Different IEC verification peer"
    );
    standard.inspect(root, run.source_archive_sha256, true)?;
    for build in &run.windows.builds {
        build.inspect(root, run.source_archive_sha256, false)?;
    }
    let selected = run.compiler.programs(&run.core_build, &run.pure)?;
    let mut timeline = Timeline::default();
    for key in run
        .compiler
        .terminals()
        .into_iter()
        .chain([run.core_build.terminal_sha256])
    {
        timeline.terminal(key)?;
    }
    run.windows
        .verify(selected.driver, standard, &mut timeline)?;
    let mut editions = Edition::ALL.into_iter().collect::<BTreeSet<_>>();
    for row in &run.editions {
        ensure!(editions.remove(&row.edition), "Duplicate IEC edition");
        row.verify(standard, &selected, &mut timeline)?;
    }
    ensure!(editions.is_empty(), "Incomplete IEC edition set");
    let other = &run.independent;
    let mut assigned = 0;
    for &(name, setup) in DRIVERS {
        match setup {
            Setup::Query
            | Setup::MixedReports
            | Setup::MixedAssociation
            | Setup::MixedPreflight => {
                assigned += 1;
                let row = other
                    .coupled
                    .get(name)
                    .context("Missing mixed or query behavior")?;
                timeline.driver(row, (name, setup), (None, None), standard, selected.driver)?;
            }
            Setup::Tls => {
                timeline.case(&other.tls.case, name, selected.driver)?;
                ensure!(
                    other.tls.version.starts_with("OpenSSL 3."),
                    "Unverified TLS client"
                );
            }
            Setup::Material => timeline.case(&native.signed_material, SIGNED, selected.core)?,
            _ => {}
        }
    }
    ensure!(
        assigned == other.coupled.len(),
        "Unknown cross-edition outcomes"
    );
    let ui = native
        .native_manifest
        .manifest
        .package
        .as_ref()
        .map(|p| p.ui_tree.as_str());
    native
        .native_manifest
        .verify(root, &native.cohort, native.build_id.into(), ui)?;
    ensure!(
        native
            .cohort
            .get(&Native::iec_filename())
            .map(String::as_str)
            == Some(native.iec_image_sha256.into()),
        "Wrong native IEC module"
    );
    if let Some(owned) = collection {
        ensure!(ui.is_some() && native.cohort==owned.cohort && standard.matches(owned.programs) &&
            run.editions.iter().any(|e|e.edition==Edition::Ed2 && e.drivers.contains_key("tests::reference_peer_association_discovery_types_poll_aliases_and_join")),
            "Different native cohort or unbound MMS server");
    }
    let mut expected = Edition::ALL
        .into_iter()
        .flat_map(|ed| [(ed, CORE_GI), (ed, CORE_OVERFLOW)])
        .collect::<BTreeSet<_>>();
    for entry in &native.observations {
        let ed = entry.edition;
        let name = entry.case.test;
        ensure!(
            expected.remove(&(ed, name)),
            "Wrong or repeated Core IEC condition"
        );
        timeline.case(&entry.case, name, selected.core)?;
        let (mode, key) = if name == CORE_GI {
            (Mode::Stream, "CORE_PEER_ADDR")
        } else {
            (Mode::Overflow, "CORE_OVERFLOW_PEER_ADDR")
        };
        timeline.servers(
            &entry.servers,
            standard,
            vec![Endpoint::new(ed, mode, key)],
            Some(&entry.case.monotonic_ns),
        )?;
    }
    ensure!(expected.is_empty(), "Missing independent Core IEC case");
    Ok(())
}

#[cfg(test)]
#[path = "../../../../tests/unit/iec_windows.rs"]
mod tests;
