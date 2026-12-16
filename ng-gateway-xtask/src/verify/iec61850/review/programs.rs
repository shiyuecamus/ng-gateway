//! Bind compiled Rust programs, C variants and runnable tests to separately selected inputs.
use super::super::{
    build::{Application, DEFAULT},
    libtests::{CORE, DRIVER, PROTOCOL, SUITES},
    matrix::{self, CAPTURE_TEST, CORE_GI, CORE_OVERFLOW, MMS_TEST},
    FIXTURES, UPSTREAM,
};
use crate::verify::{
    abi::digest, evidence::Fingerprint, native_cases::SIGNED, peers::source::Step,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use std::{collections::BTreeMap, path::Path};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Image<'a> {
    pub(super) commit: &'a str,
    pub(super) source_archive_sha256: Fingerprint<'a>,
    pub(super) window: u8,
    pub(super) header_sha256: Fingerprint<'a>,
    #[serde(rename = "library_sha256")]
    _library: Fingerprint<'a>,
    #[serde(rename = "hal_sha256")]
    _hal: Fingerprint<'a>,
    #[serde(rename = "tls")]
    _tls: (),
    pub(super) fixtures: BTreeMap<&'a str, Fingerprint<'a>>,
    pub(super) programs: BTreeMap<&'a str, Fingerprint<'a>>,
    steps: Vec<Step>,
}

impl Image<'_> {
    pub(super) fn matches(&self, files: &BTreeMap<String, String>) -> bool {
        self.programs.len() == files.len()
            && self
                .programs
                .iter()
                .all(|(file, hash)| files.get(*file).map(String::as_str) == Some((*hash).into()))
    }

    pub(super) fn inspect(
        &self,
        root: &Path,
        archive: Fingerprint<'_>,
        default: bool,
    ) -> AnyhowResult<()> {
        let expected: &[Application] = if default {
            &[
                Application::Mms,
                Application::Control,
                Application::Engineering,
                Application::Goose,
            ]
        } else {
            &[Application::Control]
        };
        ensure!(
            self.source_archive_sha256 == archive
                && self.commit == UPSTREAM.commit
                && (self.window == DEFAULT) == default
                && self.programs.len() == expected.len()
                && self.fixtures.len() == expected.len(),
            "Different IEC C build, inventory or archive"
        );
        let mut phases = vec!["configure", "compile-library"];
        for app in expected {
            let file = app.source();
            let actual = self
                .fixtures
                .get(file)
                .context("Missing IEC application input")?;
            ensure!(
                self.programs.contains_key(app.file())
                    && digest(&root.join(FIXTURES).join(file))? == <&str>::from(*actual),
                "Missing or changed IEC application {file}"
            );
            phases.push("compile-peer");
        }
        Step::verify(&self.steps, &phases)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Compiler<'a> {
    #[serde(borrow)]
    driver: Compilation<'a>,
    protocol: Compilation<'a>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Compilation<'a> {
    package: &'a str,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) sdk_build_id: Option<Fingerprint<'a>>,
    #[serde(rename = "cargo_events_sha256")]
    _cargo: Fingerprint<'a>,
    pub(super) terminal_sha256: Fingerprint<'a>,
    members: BTreeMap<&'a str, Executable<'a>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Executable<'a> {
    #[serde(borrow)]
    sha256: Fingerprint<'a>,
    members: Vec<&'a str>,
    ignored: Vec<&'a str>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pure<'a> {
    #[serde(borrow)]
    tests: Vec<&'a str>,
    #[serde(rename = "sha256")]
    _stream: Fingerprint<'a>,
}

pub(super) struct Selected<'a> {
    pub(super) driver: Fingerprint<'a>,
    pub(super) control: Fingerprint<'a>,
    pub(super) mms: Fingerprint<'a>,
    pub(super) core: Fingerprint<'a>,
}

impl Compilation<'_> {
    fn check(&self, owner: &str, targets: &[&str]) -> AnyhowResult<()> {
        ensure!(
            self.package == owner && self.members.len() == targets.len(),
            "Wrong IEC package or target count for {owner}"
        );
        for target in targets {
            let binary = self
                .members
                .get(target)
                .with_context(|| format!("Missing {owner}/{target}"))?;
            ensure!(
                !binary.members.is_empty()
                    && binary.members.windows(2).all(|w| w[0] < w[1])
                    && binary.ignored.windows(2).all(|w| w[0] < w[1])
                    && binary
                        .ignored
                        .iter()
                        .all(|name| binary.members.binary_search(name).is_ok())
                    && binary.members.iter().all(|name| !name.is_empty()),
                "Inconsistent IEC test discovery for {owner}/{target}"
            );
        }
        Ok(())
    }
}

impl<'a> Compiler<'a> {
    pub(super) fn programs(
        &self,
        core: &Compilation<'a>,
        pure: &BTreeMap<&str, Pure<'_>>,
    ) -> AnyhowResult<Selected<'a>> {
        self.driver.check(DRIVER, &["lib"])?;
        ensure!(
            self.driver.sdk_build_id.is_none() && self.protocol.sdk_build_id.is_none(),
            "A standalone protocol program claimed the Core SDK context"
        );
        self.protocol.check(PROTOCOL, &SUITES)?;
        core.check(CORE, &["lib"])?;
        let driver = &self.driver.members["lib"];
        let host = &core.members["lib"];
        matrix::verify_drivers(&driver.ignored.iter().map(|s| s.to_string()).collect())?;
        ensure!(
            [CORE_GI, CORE_OVERFLOW, SIGNED]
                .iter()
                .all(|name| host.ignored.contains(name)),
            "Missing Core IEC obligations"
        );
        ensure!(
            pure.len() == SUITES.len() - 1,
            "Missing or extra IEC protocol executions"
        );
        for target in SUITES {
            let program = &self.protocol.members[target];
            let planned = match target {
                "mms_peer" => Some(MMS_TEST),
                "control" => Some(CAPTURE_TEST),
                _ => None,
            };
            ensure!(
                program.ignored.iter().copied().eq(planned),
                "Substituted ignored tests in {target}"
            );
            if target != "mms_peer" {
                let observed = pure.get(target).context("Missing pure IEC results")?;
                ensure!(
                    !observed.tests.is_empty()
                        && program
                            .members
                            .iter()
                            .filter(|test| !program.ignored.contains(test))
                            .eq(&observed.tests),
                    "Incomplete or replaced pure IEC cases for {target}"
                );
            }
        }
        Ok(Selected {
            driver: driver.sha256,
            control: self.protocol.members["control"].sha256,
            mms: self.protocol.members["mms_peer"].sha256,
            core: host.sha256,
        })
    }
    pub(super) fn terminals(&self) -> [Fingerprint<'a>; 2] {
        [self.driver.terminal_sha256, self.protocol.terminal_sha256]
    }
}
