//! Bind every live IEC 61850 case to its exact edition, executable, reference and operating mode.
use self::{
    build::{Application, Images, Variant},
    capture::Capture,
    libtests::{Binary, Compiled},
    matrix::{Edition, Endpoint, Mode, Setup, Window, CORE_GI, CORE_OVERFLOW, DRIVERS, MMS_TEST},
    service::{Environment, Hosts},
};
use super::{
    abi::digest,
    execution::{storage::Scratch, CommandSpec, RunContext},
    native_cases::SIGNED,
    peer::Peer,
    peers::{
        self,
        prepare::References,
        source::{Build, GitArchive, Pin},
    },
    system::cohort::Native,
    terminal,
};
use crate::workspace_root;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

mod build;
mod capture;
mod libtests;
mod matrix;
pub(super) mod review;
mod service;

pub(super) const UPSTREAM: Pin = Pin {
    repository: "https://github.com/mz-automation/libiec61850.git",
    commit: "a13961110b8238d2d8ea577c1fb7592ba3017ad8",
};
const MBED_TLS: Pin = Pin {
    repository: "https://github.com/Mbed-TLS/mbedtls.git",
    commit: "2ca6c285a0dd3f33982dd57299012dacab1ff206",
};
const MBED_LICENSE: &str = "9b405ef4c89342f5eae1dd828882f931747f71001cfba7d114801039b52ad09b";
const FIXTURES: &str = "ng-gateway-protocols/iec61850/tests/fixtures";
const MMS: &str = "mms-peer";
const CONTROL: &str = "control_peer_driver";
const ENGINEERING: &str = "engineering_peer_driver";

struct Lab<'a> {
    root: &'a Path,
    dir: &'a Path,
    run: &'a RunContext,
    peer: &'a Peer,
    compiled: &'a Compiled,
}

pub(super) fn openssl(dir: &Path, run: &RunContext) -> AnyhowResult<(PathBuf, String)> {
    let path = PathBuf::from(
        env::var_os("NG_IEC61850_OPENSSL")
            .context("Select the OpenSSL 3 executable for the independent IEC handshake")?,
    );
    ensure!(
        path.is_absolute() && path.is_file(),
        "Invalid OpenSSL selection"
    );
    let program = path.canonicalize()?;
    let sha = digest(&program)?;
    let mut spec = CommandSpec::new(&program, dir, Duration::from_secs(15))?;
    spec.command().arg("version");
    let observed = spec.run(run, &dir.join("openssl"), &[])?;
    observed.require_success()?;
    let text = terminal::log(&observed.log.context("Missing OpenSSL identity")?.path)?;
    ensure!(
        text.starts_with("OpenSSL 3.") && digest(&program)? == sha,
        "Invalid independent OpenSSL version"
    );
    Ok((program, text.trim().to_owned()))
}

fn selected_editions(setup: Setup) -> impl Iterator<Item = Edition> {
    Edition::ALL.into_iter().filter(move |ed| {
        setup.per_edition() && !(setup == Setup::TimedReservation && *ed == Edition::Ed1)
    })
}

impl Lab<'_> {
    fn case(
        &self,
        hosts: &Hosts<'_>,
        runner: &Binary,
        name: &str,
        setup: Setup,
        edition: Option<Edition>,
    ) -> AnyhowResult<Value> {
        let dir = hosts.dir;
        fs::create_dir(dir)?;
        let window = hosts.images.window;
        let endpoints = setup.endpoints(edition, window)?;
        let mut env = Environment::new();
        if let Some(ed) = edition {
            env.insert("NG_IEC61850_PEER_EDITION".into(), ed.label().into());
        }
        if let Some(selected) = window {
            env.insert(
                "NG_IEC61850_WINDOW_MATRIX_SIZE".into(),
                selected.size().to_string(),
            );
        }
        let (result, servers) = hosts
            .serve(self.run, &endpoints, env, |scope, env| {
                let mut spec = runner.command(
                    self.root,
                    name,
                    Duration::from_secs(if window.is_some() { 30 } else { 120 }),
                )?;
                spec.command().envs(env);
                if setup == Setup::Query {
                    spec.command().env(
                        "NG_IEC61850_ENGINEERING_PEER_BIN",
                        hosts.images.select(Application::Engineering)?,
                    );
                }
                let status = spec.run(scope, &dir.join("libtest"), &[])?;
                runner.observed(dir, name, status)
            })
            .with_context(|| format!("IEC case {name} edition {edition:?} window {window:?}"))?;
        Ok(json!({"edition":edition,"window":window,"case":result,"servers":servers}))
    }

    fn edition(&self, images: &Images, edition: Edition) -> AnyhowResult<Value> {
        ensure!(images.window.is_none(), "Expected the default IEC build");
        let dir = self.dir.join(edition.label());
        fs::create_dir(&dir)?;
        let scope = self.run.bounded(Duration::from_secs(240))?;
        let mut captures = Vec::new();
        for capture in Capture::ALL {
            let hosts = Hosts {
                images,
                peer: self.peer,
                dir: &dir.join(capture.name()),
            };
            captures.push(capture.exercise(
                self.root,
                &hosts,
                edition,
                &self.compiled.protocol["control"],
                &scope,
            )?);
        }
        let protocol = self.case(
            &Hosts {
                images,
                peer: self.peer,
                dir: &dir.join("mms"),
            },
            &self.compiled.protocol["mms_peer"],
            MMS_TEST,
            Setup::One("PEER_ADDR", Mode::Association),
            Some(edition),
        )?;
        let mut drivers = BTreeMap::new();
        for (i, &(name, setup)) in DRIVERS.iter().enumerate() {
            if !selected_editions(setup).any(|ed| ed == edition) {
                continue;
            }
            scope.check_active()?;
            let hosts = Hosts {
                images,
                peer: self.peer,
                dir: &dir.join(format!("driver-{i}")),
            };
            let case = self.case(&hosts, &self.compiled.driver, name, setup, Some(edition))?;
            ensure!(
                drivers.insert(name, case).is_none(),
                "Repeated driver coordinate"
            );
        }
        scope.check_active()?;
        Ok(json!({"edition":edition,"captures":captures,"mms":protocol,"drivers":drivers}))
    }

    fn windows(&self, source: &GitArchive) -> AnyhowResult<Value> {
        let mut cells = Vec::new();
        let mut keys = BTreeSet::new();
        let mut builds = Vec::new();
        for window in Window::ALL {
            let dir = self.dir.join(format!("window-{}", window.size()));
            fs::create_dir(&dir)?;
            let images = build::compile(
                self.root,
                &dir,
                source,
                Variant::Restricted(window),
                self.run,
            )?;
            for edition in Edition::ALL {
                for (i, &(name, kind)) in DRIVERS
                    .iter()
                    .enumerate()
                    .filter(|(_, (_, kind))| *kind == Setup::Window)
                {
                    let folder = dir.join(format!("{}-{i}", edition.label()));
                    let hosts = Hosts {
                        images: &images,
                        peer: self.peer,
                        dir: &folder,
                    };
                    ensure!(
                        keys.insert((edition, window, name)),
                        "Repeated control window"
                    );
                    cells.push(self.case(
                        &hosts,
                        &self.compiled.driver,
                        name,
                        kind,
                        Some(edition),
                    )?);
                }
            }
            builds.push(images.proof);
        }
        ensure!(
            cells.len() == 12 && keys.len() == cells.len(),
            "Incomplete IEC control windows"
        );
        Ok(json!({"builds":builds,"cases":cells}))
    }

    fn mixed(&self, images: &Images) -> AnyhowResult<Value> {
        let mut cases = BTreeMap::new();
        for (i, &(name, setup)) in DRIVERS.iter().enumerate() {
            if !matches!(
                setup,
                Setup::MixedAssociation
                    | Setup::MixedPreflight
                    | Setup::MixedReports
                    | Setup::Query
            ) {
                continue;
            }
            let dir = self.dir.join(format!("independent-{i}"));
            let hosts = Hosts {
                images,
                peer: self.peer,
                dir: &dir,
            };
            let record = self.case(&hosts, &self.compiled.driver, name, setup, None)?;
            ensure!(
                cases.insert(name, record).is_none(),
                "Repeated mixed or query coordinate"
            );
        }
        let (tls, _) = DRIVERS
            .iter()
            .find(|(_, setup)| *setup == Setup::Tls)
            .context("Missing TLS selection")?;
        let (openssl, version) = openssl(self.dir, self.run)?;
        let sha = digest(&openssl)?;
        let dir = self.dir.join("tls");
        fs::create_dir(&dir)?;
        let mut spec = self
            .compiled
            .driver
            .command(self.root, tls, Duration::from_secs(120))?;
        spec.command()
            .env("NG_IEC61850_OPENSSL", &openssl)
            .env("TMPDIR", &dir);
        let result = spec.run(self.run, &dir.join("libtest"), &[])?;
        let confirmed = self.compiled.driver.observed(&dir, tls, result)?;
        ensure!(digest(&openssl)? == sha, "Changed OpenSSL helper");
        Ok(json!({"coupled":cases,"tls":{"version":version,"sha256":sha,"case":confirmed}}))
    }

    fn native(&self, images: &Images, host: &Native, core: &Binary) -> AnyhowResult<Value> {
        let image = host.iec_library()?;
        let directory = self.dir.join("signed-material");
        fs::create_dir(&directory)?;
        let mut client = core.command(self.root, SIGNED, Duration::from_secs(120))?;
        client
            .command()
            .env("NG_TEST_IEC61850_IMAGE", &image)
            .env("NG_GATEWAY_BUILD_CONTEXT", &host.context);
        let signed = peers::signed_material(
            self.root,
            &directory,
            self.run,
            &self.compiled.driver.path,
            client,
        )?;
        let signed = core.observed(&directory, SIGNED, signed)?;
        let mut observations = Vec::new();
        for edition in Edition::ALL {
            for (name, mode, key) in [
                (CORE_GI, Mode::Stream, "CORE_PEER_ADDR"),
                (CORE_OVERFLOW, Mode::Overflow, "CORE_OVERFLOW_PEER_ADDR"),
            ] {
                let folder = self.dir.join(format!("core-{}-{key}", edition.label()));
                fs::create_dir(&folder)?;
                let hosts = Hosts {
                    images,
                    peer: self.peer,
                    dir: &folder,
                };
                let endpoint = Endpoint::new(edition, mode, key);
                let (case, servers) =
                    hosts.serve(self.run, &[endpoint], Environment::new(), |scope, env| {
                        let mut command =
                            core.command(self.root, name, Duration::from_secs(120))?;
                        command
                            .command()
                            .envs(env)
                            .env("NG_GATEWAY_BUILD_CONTEXT", &host.context)
                            .env("NG_IEC61850_NATIVE_PATH", &image)
                            .env("NG_IEC61850_PEER_EDITION", edition.label());
                        let status = command.run(scope, &folder.join("libtest"), &[])?;
                        core.observed(&folder, name, status)
                    })?;
                ensure!(
                    host.iec_library()? == image,
                    "IEC module changed after load"
                );
                observations.push(json!({"edition":edition,"case":case,"servers":servers}));
            }
        }
        host.verify()?;
        Ok(
            json!({"cohort":host.files,"native_manifest":host.proof,"build_id":host.build_id,"iec_image_sha256":digest(&image)?,
            "signed_material":signed,"observations":observations}),
        )
    }
}

pub(super) enum Basis<'a> {
    Isolated(&'a Path),
    Collection {
        refs: &'a References,
        host: &'a Native,
        peer: &'a Peer,
    },
}

pub(super) fn qualify(
    root: &Path,
    basis: Basis<'_>,
    dir: &Path,
    cache: &Path,
    run: &RunContext,
) -> AnyhowResult<Value> {
    let mut origin = Build::new(dir, run)?;
    let owned;
    let (archive, peer) = match basis {
        Basis::Isolated(source) => {
            ensure!(
                source.is_absolute()
                    && source.canonicalize()? == source
                    && !source.starts_with(root)
                    && !root.starts_with(source)
                    && !dir.starts_with(source),
                "The pinned IEC checkout must be canonical and external"
            );
            owned = Peer::build(root, dir, run)?;
            (origin.archive(source, UPSTREAM)?, &owned)
        }
        Basis::Collection { peer, .. } => (origin.fetch(UPSTREAM)?, peer),
    };
    let compiled = Compiled::acquire(root, dir, cache, run)?;
    let lab = Lab {
        root,
        dir,
        run,
        peer,
        compiled: &compiled,
    };
    let images = match basis {
        Basis::Isolated(_) => {
            let default = dir.join("default");
            fs::create_dir(&default)?;
            build::compile(root, &default, &archive, Variant::Default, run)?
        }
        Basis::Collection { refs, .. } => Images::prepared(refs, &archive)?,
    };
    let pure = compiled.protocol_tests(root, dir, run)?;
    let mut editions = Vec::new();
    for ed in Edition::ALL {
        editions.push(lab.edition(&images, ed)?);
    }
    let selected = lab.mixed(&images)?;
    let windows = lab.windows(&archive)?;
    let temporary;
    let host = match basis {
        Basis::Isolated(_) => {
            temporary = Native::build(root, cache, &dir.join("native-build"), None, run)?;
            &temporary
        }
        Basis::Collection { host, .. } => host,
    };
    host.verify()?;
    let (core, core_compiler) = Compiled::core(root, dir, cache, host, run)?;
    let native = lab.native(&images, host, &core)?;
    compiled.driver.check()?;
    for test in compiled.protocol.values() {
        test.check()?;
    }
    core.check()?;
    archive.recheck(&mut origin)?;
    peer.verified()?;
    let result = json!({"source":archive.pin,"source_archive_sha256":archive.sha256,"peer_sha256":peer.sha256,
        "compiler":compiled.proof,"core_build":core_compiler,"native":native,"c_build":images.proof,"pure":pure,
        "editions":editions,"independent":selected,"windows":windows});
    review::verify(root, &result, &peer.sha256, None)?;
    Ok(result)
}

pub(super) fn run(source: PathBuf) -> AnyhowResult<()> {
    let root = workspace_root()?;
    let target = env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), PathBuf::from);
    let run = RunContext::install()?;
    let scratch = Scratch::new(&target)?;
    let measured = qualify(
        &root,
        Basis::Isolated(&source),
        &scratch.capture("iec61850")?,
        &target,
        &run,
    );
    let retired = scratch.close();
    match (measured, retired) {
        (Ok(record), Ok(())) => {
            run.check_active()?;
            println!("{record}");
            Ok(())
        }
        (Err(primary), Err(cleanup)) => {
            Err(primary).context(format!("Retire IEC scope: {cleanup:#}"))
        }
        (Err(primary), _) => Err(primary),
        (_, Err(cleanup)) => Err(cleanup),
    }
}

/// Prepare the native collection endpoints once. Independent window builds are never published here.
pub(super) fn prepare(
    root: &Path,
    work: &Path,
    out: &Path,
    peer: &Peer,
    run: &RunContext,
) -> AnyhowResult<Value> {
    let mut origin = Build::new(work, run)?;
    let archive = origin.fetch(UPSTREAM)?;
    let dir = work.join("default");
    fs::create_dir(&dir)?;
    let images = build::compile(root, &dir, &archive, Variant::Default, run)?;
    let hosts = Hosts {
        images: &images,
        peer,
        dir: &dir,
    };
    let (_, servers) = hosts.serve(
        run,
        &[Endpoint::new(Edition::Ed2, Mode::Association, "PEER_ADDR")],
        Environment::new(),
        |owner, _| owner.check_active(),
    )?;
    let mut programs = json!({});
    for app in [
        Application::Mms,
        Application::Control,
        Application::Engineering,
        Application::Goose,
    ] {
        let file = images.select(app)?;
        let target = out.join(app.file());
        ensure!(
            !target.try_exists()? && !target.is_symlink(),
            "IEC destination occupied"
        );
        fs::copy(&file, &target)?;
        let sha = digest(&target)?;
        ensure!(
            images.hashes[app.file()] == sha && images.select(app)? == file,
            "Changed IEC reference copy"
        );
        programs[app.file()] = json!({"sha256":sha,"fixture":format!("{FIXTURES}/{}",app.source()),
            "fixture_sha256":images.proof["fixtures"][app.source()]});
    }
    archive.recheck(&mut origin)?;
    Ok(
        json!({"source":archive.pin,"version":"1.6.1","archive_sha256":archive.sha256,"programs":programs,
        "build":images.proof,"startup":servers,"steps":origin.steps}),
    )
}

/// Preserve the pinned clean origin for UI provenance checks. The TLS provider is staged
/// only into a separate build tree, never into that checkout.
pub(super) struct BrowserReference {
    source: GitArchive,
    provider: GitArchive,
    images: Images,
    openssl: PathBuf,
    openssl_sha256: String,
}

impl BrowserReference {
    pub(super) fn prepare(root: &Path, dir: &Path, run: &RunContext) -> AnyhowResult<Self> {
        fs::create_dir(dir)?;
        let (openssl, _) = openssl(dir, run)?;
        let openssl_sha256 = digest(&openssl)?;
        let mut original = Build::new(dir, run)?;
        let source = original.fetch(UPSTREAM)?;
        let tls = dir.join("provider");
        fs::create_dir(&tls)?;
        let mut provider_build = Build::new(&tls, run)?;
        let provider = provider_build.fetch(MBED_TLS)?;
        let folder = dir.join("native-tls");
        fs::create_dir(&folder)?;
        let images = build::compile(root, &folder, &source, Variant::Tls(&provider), run)?;
        provider.recheck(&mut provider_build)?;
        source.recheck(&mut original)?;
        Ok(Self {
            source,
            provider,
            images,
            openssl,
            openssl_sha256,
        })
    }

    pub(super) fn bind(&self, command: &mut Command) -> AnyhowResult<()> {
        ensure!(
            digest(&self.openssl)? == self.openssl_sha256,
            "Different TLS tool"
        );
        command
            .env("NG_IEC61850_OPENSSL", &self.openssl)
            .env(
                "NG_IEC61850_NATIVE_TLS_PEER",
                self.images.select(Application::Engineering)?,
            )
            .env("NG_IEC61850_PEER_SOURCE", self.source.original());
        Ok(())
    }

    pub(super) fn confirm(&self, dir: &Path, run: &RunContext) -> AnyhowResult<Value> {
        fs::create_dir(dir)?;
        let mut work = Build::new(dir, run)?;
        self.provider.recheck(&mut work)?;
        self.source.recheck(&mut work)?;
        self.images.select(Application::Engineering)?;
        ensure!(
            digest(&self.openssl)? == self.openssl_sha256,
            "Replaced TLS tool"
        );
        Ok(
            json!({"source":self.source.pin,"build":self.images.proof,"openssl_sha256":self.openssl_sha256}),
        )
    }
}
