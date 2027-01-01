//! Exercise real native module publication, admission and interruption in private installations.
use super::retention;
use crate::{
    build_artifacts::is_sha256,
    verify::{
        abi::digest,
        evidence::read_json,
        execution::{CommandSpec, ProcessOutcome, RunContext, ServiceExit},
        peer::Peer,
        terminal::ExitPolicy,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env::consts,
    fs::{self, DirBuilder, File, Permissions},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    thread,
    time::Duration,
};
use uuid::Uuid;

const SMALL_PROFILE: &str = r#"[web.template_import]
max_jobs=1
capacity_bytes=16777216
max_export_bytes=2097152
[web.template_import.limits]
max_file_bytes=4194304
max_expanded_bytes=16777216
max_entry_bytes=8388608
max_xml_token_bytes=262144
max_rows=1024
max_columns=64
max_cells=20000
max_cell_data_bytes=1048576
max_mapped_bytes=2097152
max_shared_string_bytes=262144
max_style_bytes=131072
max_xml_nodes=60000
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Step {
    Register,
    Remove,
    Interrupt,
    Reconcile,
    Retain,
    Reopen,
}

impl Step {
    fn name(self) -> &'static str {
        match self {
            Self::Register => "register",
            Self::Remove => "remove",
            Self::Interrupt => "interrupt",
            Self::Reconcile => "reconcile",
            Self::Retain => "retain",
            Self::Reopen => "reopen",
        }
    }
}

pub(super) struct Products {
    pub(super) host: PathBuf,
    driver: PathBuf,
    plugin: PathBuf,
    hashes: BTreeMap<&'static str, String>,
}

impl Products {
    pub(super) fn open(dir: &Path) -> AnyhowResult<Self> {
        let host = dir.join("ng-gateway-bin");
        let library = |name: &str| dir.join(format!("lib{name}{}", consts::DLL_SUFFIX));
        let driver = library("ng_driver_modbus");
        let plugin = library("ng_plugin_thingsboard");
        let files = [
            ("host", &host),
            ("image", &driver),
            ("thingsboard", &plugin),
        ];
        let mut hashes = BTreeMap::new();
        for (role, file) in files {
            ensure!(
                file.canonicalize()? == *file && file.is_file(),
                "Wrong native lifecycle input"
            );
            hashes.insert(role, digest(file)?);
        }
        Ok(Self {
            host,
            driver,
            plugin,
            hashes,
        })
    }

    fn verify(&self) -> AnyhowResult<()> {
        ensure!(
            digest(&self.host)? == self.hashes["host"]
                && digest(&self.driver)? == self.hashes["image"]
                && digest(&self.plugin)? == self.hashes["thingsboard"],
            "Changed native lifecycle products"
        );
        Ok(())
    }
}

struct Lab<'a> {
    work: PathBuf,
    owner: String,
    config: PathBuf,
    config_sha: String,
    file: (u64, u64),
    products: &'a Products,
    peer: &'a Peer,
    run: RunContext,
    profile: Option<u16>,
    processes: BTreeMap<Step, Value>,
}

impl<'a> Lab<'a> {
    fn prepare(
        work: &Path,
        products: &'a Products,
        peer: &'a Peer,
        run: &RunContext,
        profile: Option<u16>,
    ) -> AnyhowResult<Self> {
        let budget = run.bounded(Duration::from_secs(if profile.is_none() {
            600
        } else {
            180
        }))?;
        let owner = Uuid::new_v4().simple().to_string();
        let work = work.join(&owner);
        DirBuilder::new().mode(0o700).create(&work)?;
        fs::write(work.join(".verification-installation"), owner.as_bytes())?;
        for source in [&products.driver, &products.plugin] {
            let local = work.join(source.file_name().context("Unnamed native module")?);
            fs::copy(source, &local)?;
            fs::set_permissions(&local, Permissions::from_mode(0o500))?;
            ensure!(
                digest(source)? == digest(&local)?,
                "Changed native image copy"
            );
        }
        let port = peer.select_port(&work, &budget)?;
        let config = work.join("gateway.toml");
        let runtime=profile.map(|mib|format!("[general.runtime]\nmanaged_bytes={}\nstorage_bytes=67108864\nworker_threads=4\nmax_blocking_threads=8\ncpu_threads=2\nmax_plugin_runtimes=1\nplugin_worker_threads=1\nplugin_max_blocking_threads=2\n[general.native_libraries]\nmax_concurrent_loads=2\n",u64::from(mib)*1024*1024)).unwrap_or_default();
        let workers = if profile.is_some() {
            "workers=2\nworker_max_blocking_threads=2\n"
        } else {
            ""
        };
        let template = if profile == Some(64) {
            SMALL_PROFILE
        } else {
            ""
        };
        fs::write(&config,format!("[general]\nruntime_dir={}\n{runtime}[web]\nhost=\"127.0.0.1\"\nport={port}\n{workers}[web.ui]\nenabled=false\n{template}[db.sqlite]\ntimeout=15000\n",
            serde_json::to_string(&work)?))?;
        let config_sha = digest(&config)?;
        let mut command = CommandSpec::new(&products.host, &work, Duration::from_secs(60))?;
        command
            .command()
            .args(["--init-empty", "--config"])
            .arg(&config);
        command
            .run(&budget, &work.join("bootstrap"), &[])?
            .require_success()?;
        let database = work.join("data/ng-gateway.db");
        let meta = database.symlink_metadata()?;
        ensure!(
            meta.is_file() && database.canonicalize()? == database,
            "Unexpected installation location"
        );
        Ok(Self {
            work,
            owner,
            config,
            config_sha,
            file: (meta.dev(), meta.ino()),
            products,
            peer,
            run: budget,
            profile,
            processes: BTreeMap::new(),
        })
    }

    fn host(&self) -> AnyhowResult<CommandSpec> {
        self.products.verify()?;
        ensure!(
            digest(&self.config)? == self.config_sha,
            "Changed native fixture configuration"
        );
        let mut spec = CommandSpec::new(&self.products.host, &self.work, Duration::from_secs(300))?;
        spec.command().arg("--config").arg(&self.config);
        spec.service_grace(Duration::from_secs(65))?;
        Ok(spec)
    }

    fn input(&self, step: Step) -> AnyhowResult<Vec<u8>> {
        Ok(serde_json::to_vec(
            &json!({"device":self.file.0,"inode":self.file.1,"action":step,
            "owner":self.owner,"managed_mib":self.profile,
            "images":{"driver":self.products.hashes["image"],"plugin":self.products.hashes["thingsboard"]}}),
        )?)
    }

    fn application(&self) -> AnyhowResult<CommandSpec> {
        let mut command = self.peer.command(&self.work, Duration::from_secs(180))?;
        command.command().arg("native-installation");
        command.limit_output(4 * 1024 * 1024)?;
        Ok(command)
    }

    fn record(
        &mut self,
        step: Step,
        host: &ProcessOutcome,
        observer: &ProcessOutcome,
    ) -> AnyhowResult<()> {
        let database = self.work.join("data/ng-gateway.db");
        let info = database.symlink_metadata()?;
        ensure!(
            info.is_file()
                && (info.dev(), info.ino()) == self.file
                && digest(&self.config)? == self.config_sha,
            "Replaced native installation or database"
        );
        let item = json!({"host":host,"observer":observer});
        ensure!(
            self.processes.insert(step, item).is_none(),
            "Duplicate native lifecycle phase"
        );
        self.products.verify()
    }

    fn exercise(&mut self, step: Step) -> AnyhowResult<Value> {
        let command = self.host()?;
        let input = self.input(step)?;
        let actor = self.application()?;
        let (outcome, host) = command.with_service(
            &self.run,
            &self.work.join(format!("host-{}", step.name())),
            &[],
            ServiceExit::Success,
            |scope, _| {
                let response = actor.run(scope, &self.work.join(step.name()), &input)?;
                response
                    .require_success()
                    .with_context(|| format!("Native installation {step:?}"))?;
                Ok(response)
            },
        )?;
        let observed = read_json(
            &outcome
                .log
                .as_ref()
                .context("Missing installation observation")?
                .path,
        )?;
        self.record(step, &host, &outcome)?;
        Ok(observed)
    }

    fn interrupt(&mut self) -> AnyhowResult<Value> {
        let step = Step::Interrupt;
        let release = self.work.join("release-db");
        let start = self.work.join("begin-upload");
        let marker = self.work.join("precommit.json");
        let host = self.host()?;
        let ((intent, terminal), observer) = self.application()?.with_service(
            &self.run,
            &self.work.join(step.name()),
            &self.input(step)?,
            ServiceExit::RetirementFile(&release, Duration::from_secs(10)),
            |guard, _| {
                host.with_service(
                    guard,
                    &self.work.join("host-interrupt"),
                    &[],
                    ServiceExit::InterruptedSubmission,
                    |scope, _| {
                        File::create_new(&start)?;
                        let deadline = scope.bounded(Duration::from_secs(65))?;
                        while !marker.try_exists()? {
                            deadline.check_active()?;
                            thread::sleep(Duration::from_millis(10));
                        }
                        let intent: Value = read_json(&marker)?;
                        let folder = self.work.join("drivers/custom");
                        let target =
                            folder.join(intent["target"].as_str().context("Missing pending file")?);
                        ensure!(
                            intent["phase"] == "submitting"
                                && intent["digest"] == self.products.hashes["image"]
                                && target.parent() == Some(&folder)
                                && target.canonicalize()? == target
                                && digest(&target)? == self.products.hashes["image"],
                            "Registration not at the confirmed submission boundary"
                        );
                        deadline.check_active()?;
                        Ok(intent)
                    },
                )
            },
        )?;
        let actual: Value =
            read_json(&observer.log.as_ref().context("Missing lock terminal")?.path)?;
        ensure!(
            actual == intent && read_json::<Value>(&marker)? == intent,
            "Changed submission during interruption"
        );
        self.record(step, &terminal, &observer)?;
        Ok(intent)
    }

    fn facts(&self) -> Value {
        json!({"database_device":self.file.0,"database_inode":self.file.1,"configuration_sha256":self.config_sha,
            "processes":self.processes,"managed_mib":self.profile,
            "products":self.products.hashes,"peer_sha256":self.peer.sha256})
    }

    fn registration(mut self) -> AnyhowResult<Value> {
        let mut installed = self.exercise(Step::Register)?;
        let removed = self.exercise(Step::Remove)?;
        for role in ["driver", "plugin"] {
            let before = &mut installed["registrations"][role];
            ensure!(
                before["row"] == removed[role]
                    && before["row"]["id"].as_i64().is_some_and(|id| id > 0),
                "Changed registration on reopen"
            );
            before["reopened_and_removed"] = json!(true);
        }
        let pending = self.interrupt()?;
        let mut last = self.exercise(Step::Reconcile)?;
        installed["authorization_storage"]["reopened_engineering"] = last["engineering"].take();
        ensure!(
            pending == last["intent"]
                && last["present_in_catalogue"] == false
                && Intent::deserialize(&pending)?.role == Role::Driver
                && pending["installation"]
                    == installed["registrations"]["driver"]["intent"]["installation"],
            "Interrupted registration changed"
        );
        installed["registrations"]["driver"]["interrupted_submission"] = json!({
            "operation":pending["operation"],"phase":pending["phase"],"digest":pending["digest"],
            "exit_signal":"SIGKILL","retained_after_restart":true,"reissued":false});
        installed["terminal"] = self.facts();
        verify_registration(&installed)?;
        Ok(installed)
    }

    fn retention(mut self) -> AnyhowResult<Value> {
        let mut result = self.exercise(Step::Retain)?;
        let mut after = self.exercise(Step::Reopen)?;
        ensure!(
            result["registered"] == after["registered"],
            "Installed row changed across capacity recovery"
        );
        result["after_restart"] = after["reopened"].take();
        result["terminal"] = self.facts();
        for (name, source) in [
            ("driver", &self.products.driver),
            ("plugin", &self.products.plugin),
        ] {
            result["sizes"][name] = json!(source.metadata()?.len());
        }
        retention::verify(&result)?;
        Ok(result)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Invocation {
    host: ProcessOutcome,
    observer: ProcessOutcome,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Binaries {
    host: String,
    pub(super) image: String,
    pub(super) thingsboard: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Terminal {
    database_device: u64,
    database_inode: u64,
    configuration_sha256: String,
    peer_sha256: String,
    pub(super) products: Binaries,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) managed_mib: Option<u16>,
    processes: BTreeMap<Step, Invocation>,
}

impl Terminal {
    pub(super) fn verify(&self, expected: &[Step]) -> AnyhowResult<()> {
        ensure!(
            self.database_inode != 0
                && [
                    &self.configuration_sha256,
                    &self.peer_sha256,
                    &self.products.host,
                    &self.products.image,
                    &self.products.thingsboard,
                ]
                .into_iter()
                .all(|s| is_sha256(s))
                && self.processes.len() == expected.len(),
            "Missing registration terminal"
        );
        let mut previous = None;
        let mut origin = None;
        for &step in expected {
            let pair = self
                .processes
                .get(&step)
                .with_context(|| format!("Missing native installation {step:?}"))?;
            let policy = if step == Step::Interrupt {
                ExitPolicy::InterruptedSubmission
            } else {
                ExitPolicy::Service
            };
            let stem = format!("host-{}", step.name());
            pair.host
                .confirmed_exit(Path::new(&stem), policy)
                .with_context(|| format!("Invalid {step:?} host retirement"))?;
            pair.observer
                .confirmed_exit(Path::new(step.name()), ExitPolicy::Command)
                .with_context(|| format!("Invalid {step:?} observer retirement"))?;
            // Only the interrupted upload holds SQLite from the observer while the host is killed.
            let (outer, inner) = if step == Step::Interrupt {
                (&pair.observer.monotonic_ns, &pair.host.monotonic_ns)
            } else {
                (&pair.host.monotonic_ns, &pair.observer.monotonic_ns)
            };
            ensure!(
                outer.start <= inner.start
                    && inner.end <= outer.end
                    && previous.is_none_or(|end| end <= outer.start),
                "Unrelated installation interval at {step:?}"
            );
            previous = Some(outer.end);
            let dir = &pair.host.cwd;
            let scope = (dir, &pair.host.argv, &pair.observer.argv);
            ensure!(
                origin.is_none_or(|identity| identity == scope)
                    && pair.observer.cwd == *dir
                    && [&pair.host, &pair.observer].into_iter().all(|p| p
                        .log
                        .as_ref()
                        .is_some_and(|log| log.path.parent() == Some(dir.as_path())))
                    && matches!(pair.host.argv.as_slice(), [exe, option, file]
                if Path::new(exe).ends_with("ng-gateway-bin") && option == "--config"
                    && Path::new(file) == dir.join("gateway.toml"))
                    && matches!(pair.observer.argv.as_slice(), [exe, role]
                    if Path::new(exe).ends_with("ng-gateway-verification-peer") && role == "native-installation"),
                "Different native installation command at {step:?}"
            );
            origin = Some(scope);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(variant_identifier, rename_all = "lowercase")]
pub(super) enum Role {
    Driver,
    Plugin,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Installed<'a> {
    id: i64,
    path: &'a str,
    sha256: &'a str,
}

impl<'a> Installed<'a> {
    /// The persisted custom path is relative to the installation, even during replay.
    pub(super) fn verify(&self, role: Role, digest: &str) -> AnyhowResult<(&'a str, Uuid)> {
        let folder = match role {
            Role::Driver => "./drivers/custom/",
            Role::Plugin => "./plugins/custom/",
        };
        let name = self
            .path
            .strip_prefix(folder)
            .context("Wrong installation directory")?;
        let (stem, extension) = name
            .rsplit_once('.')
            .context("Missing native image suffix")?;
        let id = Uuid::parse_str(stem)?;
        ensure!(
            self.id > 0
                && self.sha256 == digest
                && matches!(extension, "dylib" | "so" | "dll")
                && id.get_version_num() == 4
                && id.hyphenated().encode_lower(&mut Uuid::encode_buffer()) == stem,
            "Unrelated native registration"
        );
        Ok((name, id))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Engineering {
    owner: Uuid,
    ready: bool,
    accepting: bool,
    store: bool,
    scl: bool,
    nsd: bool,
    goose: bool,
}

impl Engineering {
    fn verify(&self) -> AnyhowResult<()> {
        ensure!(
            self.owner.get_version_num() == 4
                && self.ready
                && self.accepting
                && self.store
                && self.scl
                && self.nsd
                && self.goose,
            "Unavailable installed IEC schema worker"
        );
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Authorization<'a> {
    engineering: Engineering,
    reopened_engineering: Engineering,
    case: &'a str,
    before_http: u16,
    identity_during_fault_http: u16,
    failure_http: u16,
    restored_http: u16,
    sqlite_error: &'a str,
    same_catalogue: bool,
    original_policy_revision: i64,
    policy_revision: i64,
    restored_policy_revision: i64,
    database_device: u64,
    database_inode: u64,
}

impl Authorization<'_> {
    fn verify(&self, terminal: &Terminal) -> AnyhowResult<()> {
        self.engineering.verify()?;
        self.reopened_engineering.verify()?;
        ensure!(
            self.engineering.owner != self.reopened_engineering.owner,
            "Reused IEC engineering observation across restart"
        );
        ensure!(
            self.case == "installed-authorization-storage-recovers"
                && self.before_http == 200
                && self.identity_during_fault_http == 200
                && self.failure_http == 503
                && self.restored_http == 200
                && self.sqlite_error == "invalid_policy_text"
                && self.same_catalogue
                && self.database_device == terminal.database_device
                && self.database_inode == terminal.database_inode
                && self.original_policy_revision >= 0
                && self.original_policy_revision < self.policy_revision
                && self.policy_revision < self.restored_policy_revision,
            "Missing authorization recovery on the installed database"
        );
        Ok(())
    }
}

#[derive(Deserialize, Eq, PartialEq)]
#[serde(variant_identifier, rename_all = "snake_case")]
enum Phase {
    Prepared,
    Submitting,
    RolledBack,
    Unconfirmed,
}

/// Only the projection checked against the independent SQLite row participates in acceptance.
#[derive(Deserialize)]
struct Intent<'a> {
    format: u8,
    installation: Uuid,
    operation: Uuid,
    role: Role,
    target: &'a str,
    digest: &'a str,
    bytes: u64,
    phase: Phase,
    #[serde(deserialize_with = "Option::deserialize")]
    writer_operation: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registration<'a> {
    #[serde(borrow)]
    row: Installed<'a>,
    duplicate_http: u16,
    disconnected: bool,
    committed_slots: u8,
    reopened_and_removed: bool,
    #[serde(borrow)]
    intent: Intent<'a>,
    #[serde(borrow)]
    interrupted_submission: Option<Interruption<'a>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Interruption<'a> {
    operation: Uuid,
    phase: Phase,
    digest: &'a str,
    exit_signal: &'a str,
    retained_after_restart: bool,
    reissued: bool,
}

impl Registration<'_> {
    fn verify(&self, role: Role, sha: &str, slots: u8) -> AnyhowResult<()> {
        let (file, operation) = self.row.verify(role, sha)?;
        let journal = &self.intent;
        ensure!(
            self.duplicate_http == 409
                && self.reopened_and_removed
                && self.disconnected
                && self.committed_slots == slots
                && journal.role == role
                && journal.phase == Phase::Submitting
                && journal.digest == sha
                && journal.format == 1
                && journal.bytes > 0
                && journal.target == file
                && journal.operation == operation
                && !journal.installation.is_nil()
                && journal.writer_operation.is_none(),
            "Missing native registration activation"
        );
        Ok(())
    }
}

fn verify_registration(report: &Value) -> AnyhowResult<()> {
    let terminal = Terminal::deserialize(&report["terminal"])?;
    terminal.verify(&[
        Step::Register,
        Step::Remove,
        Step::Interrupt,
        Step::Reconcile,
    ])?;
    ensure!(
        terminal.managed_mib.is_none(),
        "Unexpected registration profile"
    );
    Authorization::deserialize(&report["authorization_storage"])?.verify(&terminal)?;
    let rows = report["registrations"]
        .as_object()
        .context("Missing native registrations")?;
    ensure!(rows.len() == 2, "Unexpected registration role");
    let driver = Registration::deserialize(rows.get("driver").context("Missing driver")?)?;
    let plugin = rows.get("plugin").context("Missing plugin")?;
    ensure!(
        plugin.get("interrupted_submission").is_none(),
        "Unexpected plugin interruption"
    );
    let plugin = Registration::deserialize(plugin)?;
    driver.verify(Role::Driver, &terminal.products.image, 1)?;
    plugin.verify(Role::Plugin, &terminal.products.thingsboard, 2)?;
    let fault = driver
        .interrupted_submission
        .context("Missing interrupted registration")?;
    ensure!(
        driver.intent.installation == plugin.intent.installation
            && driver.intent.operation != plugin.intent.operation
            && fault.operation.get_version_num() == 4
            && fault.operation != driver.intent.operation
            && fault.operation != plugin.intent.operation
            && fault.digest == terminal.products.image
            && fault.phase == Phase::Submitting
            && fault.exit_signal == "SIGKILL"
            && fault.retained_after_restart
            && !fault.reissued,
        "Unconfirmed operation was replayed, substituted or lost"
    );
    Ok(())
}

fn summary_hash(data: &Value) -> AnyhowResult<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(data)?)))
}

pub(super) fn exercise(
    work: &Path,
    products: &Products,
    peer: &Peer,
    run: &RunContext,
) -> AnyhowResult<Value> {
    fs::create_dir(work)?;
    let details = Lab::prepare(work, products, peer, run, None)?.registration()?;
    let mut profiles = Vec::new();
    for mib in [64, 512] {
        let measurement = Lab::prepare(work, products, peer, run, Some(mib))?.retention()?;
        profiles.push(json!({"managed_mib":mib,"sha256":summary_hash(&measurement)?,"observation":measurement}));
    }
    products.verify()?;
    Ok(
        json!({"sha256":summary_hash(&details)?,"products":products.hashes,"profiles":profiles,"observation":details}),
    )
}

pub(in crate::verify) fn verify(proof: &Value) -> AnyhowResult<()> {
    let details = &proof["observation"];
    ensure!(
        proof["sha256"] == summary_hash(details)?
            && details["terminal"]["products"] == proof["products"],
        "Different installation inputs"
    );
    verify_registration(details)?;
    let profiles = proof["profiles"]
        .as_array()
        .context("Missing runtime profile observations")?;
    ensure!(profiles.len() == 2, "Incomplete runtime pair");
    for (record, mib) in profiles.iter().zip([64, 512]) {
        let observation = &record["observation"];
        ensure!(
            record["sha256"] == summary_hash(observation)?
                && record["managed_mib"] == mib
                && observation["managed_mib"] == mib
                && observation["terminal"]["products"] == proof["products"],
            "Substituted retained runtime"
        );
        retention::verify(observation)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    //! Bind the two committed images and the interrupted operation to the same installation.
    use super::verify_registration;
    use anyhow::{Context, Result as AnyhowResult};
    use serde_json::{json, Value};
    use uuid::Uuid;

    fn report() -> Value {
        let sha = "a".repeat(64);
        let mut processes = json!({});
        for (index, step) in ["register", "remove", "interrupt", "reconcile"]
            .into_iter()
            .enumerate()
        {
            let interrupted = step == "interrupt";
            for (role, host) in [("host", true), ("observer", false)] {
                let killed = host && interrupted;
                let stem = if host {
                    format!("host-{step}")
                } else {
                    step.to_owned()
                };
                let log = |extension| json!({"path":format!("/lab/{stem}.{extension}"),"sha256":sha,"bytes":100});
                let nested = host == interrupted;
                let start = 10 * index as u64 + u64::from(nested);
                let duration = if nested { 1 } else { 3 };
                let args = if host {
                    json!(["/bin/ng-gateway-bin", "--config", "/lab/gateway.toml"])
                } else {
                    json!(["/bin/ng-gateway-verification-peer", "native-installation"])
                };
                processes[step][role] = json!({
                    "cwd":"/lab","argv":args,"state":if killed {"FAILED"} else {"PASSED"},
                    "at_utc":"2026-12-17T12:22:00Z","free_bytes_at_start":null,"minimum_free_bytes":null,
                    "monotonic_ns":{"start":start*1_000_000_000,"end":(start+duration)*1_000_000_000},
                    "elapsed_seconds":duration,"exit_code":if killed {-libc::SIGKILL} else {0},
                    "termination_signal":killed.then_some(libc::SIGKILL),"external_signal":null,"term_sent":host&&!killed,
                    "kill_sent":killed,"environment_stop":null,"cleanup_error":null,"runner_error":null,
                    "unretired_group_members_after_leader_exit":[],"log":log("stdout"),"stderr":log("stderr")
                });
            }
        }
        let site = Uuid::new_v4();
        let mut registrations = json!({});
        let driver = "b".repeat(64);
        let plugin = "c".repeat(64);
        for (role, digest, slots) in [("driver", &driver, 1), ("plugin", &plugin, 2)] {
            let operation = Uuid::new_v4();
            let target = format!("{operation}.so");
            registrations[role] = json!({
            "row":{"id":1,"sha256":digest,"path":format!("./{role}s/custom/{target}")},
            "duplicate_http":409,"disconnected":true,"committed_slots":slots,"reopened_and_removed":true,
            "intent":{"format":1,"installation":site,"operation":operation,"phase":"submitting","role":role,
                "target":target,"digest":digest,"bytes":200,"temporary":format!("ng-{role}-abc.so"),
                "file":{"device":1,"inode":slots+100},"parent":{"device":1,"inode":slots+200},"writer_operation":null}});
        }
        registrations["driver"]["interrupted_submission"] = json!({"operation":Uuid::new_v4(),"phase":"submitting",
        "digest":driver,"exit_signal":"SIGKILL","retained_after_restart":true,"reissued":false});
        let engineering = || {
            json!({"owner":Uuid::new_v4(),"ready":true,"accepting":true,
            "store":true,"scl":true,"nsd":true,"goose":true})
        };
        json!({"terminal":{"products":{"host":sha,"image":driver,"thingsboard":plugin},"processes":processes,
        "database_device":1,"database_inode":9,"configuration_sha256":sha,"peer_sha256":sha,"managed_mib":null},
        "authorization_storage":{"case":"installed-authorization-storage-recovers","original_policy_revision":3,
            "engineering":engineering(),"reopened_engineering":engineering(),
            "policy_revision":4,"restored_policy_revision":5,"same_catalogue":true,"before_http":200,
            "identity_during_fault_http":200,"failure_http":503,"restored_http":200,
            "database_device":1,"database_inode":9,"sqlite_error":"invalid_policy_text"},
        "registrations":registrations})
    }

    #[test]
    fn release_and_reconciliation_must_refer_to_the_observed_installation() -> AnyhowResult<()> {
        let original = report();
        verify_registration(&original)?;
        let mut changed = original.clone();
        changed["registrations"]["plugin"]["interrupted_submission"] = json!(null);
        assert!(verify_registration(&changed).is_err());
        let mut accepted = Vec::new();
        for (key, value) in [
            ("/authorization_storage/engineering/ready", json!(false)),
            (
                "/authorization_storage/reopened_engineering/scl",
                json!(false),
            ),
            (
                "/authorization_storage/reopened_engineering/nsd",
                json!(false),
            ),
            (
                "/authorization_storage/reopened_engineering/goose",
                json!(false),
            ),
            (
                "/authorization_storage/reopened_engineering",
                original["authorization_storage"]["engineering"].clone(),
            ),
            ("/registrations/driver/row/id", json!(-1)),
            (
                "/registrations/driver/row/path",
                original["registrations"]["plugin"]["row"]["path"].clone(),
            ),
            ("/registrations/driver/intent/role", json!("plugin")),
            (
                "/registrations/plugin/intent/installation",
                json!(Uuid::new_v4()),
            ),
            (
                "/registrations/driver/interrupted_submission/operation",
                original["registrations"]["driver"]["intent"]["operation"].clone(),
            ),
            (
                "/authorization_storage/restored_policy_revision",
                json!("5"),
            ),
            (
                "/authorization_storage/identity_during_fault_http",
                json!(503),
            ),
            (
                "/terminal/processes/remove/observer/cwd",
                json!("/other-lab"),
            ),
            (
                "/terminal/processes/remove/observer/monotonic_ns",
                json!({"start":5_000_000_000u64,"end":6_000_000_000u64}),
            ),
            (
                "/terminal/processes/interrupt/observer",
                original["terminal"]["processes"]["register"]["observer"].clone(),
            ),
        ] {
            let mut altered = original.clone();
            *altered
                .pointer_mut(key)
                .context("Missing registration field")? = value;
            if verify_registration(&altered).is_ok() {
                accepted.push(key);
            }
        }
        assert!(
            accepted.is_empty(),
            "Accepted foreign installation evidence {accepted:?}"
        );
        Ok(())
    }
}
