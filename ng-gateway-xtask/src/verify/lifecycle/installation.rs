//! Exercise real native module publication, admission and interruption in private installations.
use super::retention;
use crate::{
    build_artifacts::is_sha256,
    verify::{
        abi::digest,
        evidence::read_json,
        execution::{CommandSpec, ProcessOutcome, RunContext, ServiceExit},
        peer::Peer,
        system,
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
        validator: &Path,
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
        fs::write(&config,format!("[general]\nruntime_dir={}\n[general.engineering]\nvalidator_path={}\n{runtime}[web]\nhost=\"127.0.0.1\"\nport={port}\n{workers}[web.ui]\nenabled=false\n{template}[db.sqlite]\ntimeout=15000\n",
            serde_json::to_string(&work)?,serde_json::to_string(validator)?))?;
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
        let last = self.exercise(Step::Reconcile)?;
        ensure!(
            pending == last["intent"] && last["present_in_catalogue"] == false,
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

fn number(value: &Value) -> AnyhowResult<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str()?.parse().ok())
        .context("Invalid admission counter")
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
            ensure!(
                matches!(pair.host.argv.as_slice(), [exe, option, file]
                if Path::new(exe).ends_with("ng-gateway-bin") && option == "--config"
                    && Path::new(file).ends_with("gateway.toml"))
                    && matches!(pair.observer.argv.as_slice(), [exe, role]
                    if Path::new(exe).ends_with("ng-gateway-verification-peer") && role == "native-installation"),
                "Different native installation command at {step:?}"
            );
        }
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
    let auth = system::installation(report)?;
    ensure!(
        terminal.managed_mib.is_none()
            && auth["database_device"] == terminal.database_device
            && auth["database_inode"] == terminal.database_inode
            && number(&auth["original_policy_revision"])? < number(&auth["policy_revision"])?,
        "Unrelated policy storage or revision"
    );
    for (role, sha, slots) in [
        ("driver", &terminal.products.image, 1),
        ("plugin", &terminal.products.thingsboard, 2),
    ] {
        let evidence = &report["registrations"][role];
        ensure!(
            evidence["row"]["sha256"] == *sha
                && evidence["row"]["id"].is_i64()
                && evidence["disconnected"] == true
                && evidence["committed_slots"] == slots
                && evidence["intent"]["phase"] == "submitting"
                && evidence["intent"]["digest"] == *sha,
            "Missing native registration activation"
        );
    }
    ensure!(
        report["registrations"]["driver"]["interrupted_submission"]["digest"]
            == terminal.products.image,
        "Interrupted native product changed"
    );
    Ok(())
}

fn summary_hash(data: &Value) -> AnyhowResult<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(data)?)))
}

pub(super) fn exercise(
    work: &Path,
    products: &Products,
    validator: &Path,
    peer: &Peer,
    run: &RunContext,
) -> AnyhowResult<Value> {
    fs::create_dir(work)?;
    let details = Lab::prepare(work, products, validator, peer, run, None)?.registration()?;
    let mut profiles = Vec::new();
    for mib in [64, 512] {
        let measurement =
            Lab::prepare(work, products, validator, peer, run, Some(mib))?.retention()?;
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
