//! Build independent installation examples using the approved archives and no workspace libraries.
use super::{
    archive::{Archives, Worktree},
    arguments::Stage,
    consumers::{self, Consumer, Product, Role, FIXTURES},
    contract::{self, Contract},
    installation::Installation,
    qualification::Trace,
    registry::{Client, Receipt, Staged},
};
use crate::{
    package::native::{ImageKind, Target},
    verify::{
        abi::digest,
        broker::Broker,
        evidence::{read_json, Fingerprint},
        execution::{CommandSpec, RunContext},
        peer::Peer,
        schema_probe::SchemaProbe,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs::{self, File, Permissions},
    io::{self, Write},
    os::unix::fs::PermissionsExt,
    path::{self, Path, PathBuf},
    time::Duration,
};
use tempfile::Builder as TempBuilder;

/// The collection installation exercises its own approved broker release.
pub(crate) const COLLECTION_BROKER: &str =
    "eclipse-mosquitto@sha256:fa12172a051310efe5bcb7a6a11b77bd5faacb82cbacd7742aa758bf024fd8e4";

/// Check the native loader and execution permission before creating resources.
pub(super) struct Program {
    pub(super) path: PathBuf,
    pub(super) hash: String,
}

impl Program {
    pub(super) fn open(path: &str) -> AnyhowResult<Self> {
        let source = path::absolute(path)?;
        ensure!(
            source.symlink_metadata()?.is_file(),
            "Expected a regular executable: {}",
            source.display()
        );
        let path = source.canonicalize()?;
        let mut file = File::open(&path)?;
        ensure!(
            file.metadata()?.permissions().mode() & 0o111 != 0,
            "Missing executable mode on {}",
            path.display()
        );
        Target::host()?.verify(&mut file, ImageKind::Program)?;
        let hash = digest(&path)?;
        Ok(Self { path, hash })
    }

    pub(super) fn recheck(&self) -> AnyhowResult<()> {
        ensure!(
            self.path.canonicalize()? == self.path
                && self.path.is_file()
                && digest(&self.path)? == self.hash,
            "Program changed: {}",
            self.path.display()
        );
        Ok(())
    }
}

impl Product {
    /// Use only the SDK header distributed with the current archive and one independent C host.
    fn budget(
        &mut self,
        root: &Path,
        work: &Path,
        contract: &Contract,
        run: &RunContext,
    ) -> AnyhowResult<()> {
        let dir = work.join("owner");
        fs::create_dir(&dir)?;
        let header = root.join("ng-gateway-sdk").join(&contract.header);
        let src = root.join("ng-gateway-xtask/tests/fixtures/peers/budget_host.c");
        let original = [(header, "sdk.h"), (src, "budget_host.c")];
        let mut hashes = BTreeMap::new();
        for (path, name) in &original {
            ensure!(
                path.canonicalize()? == *path && path.is_file(),
                "Redirected budget input"
            );
            let hash = digest(path)?;
            let copy = dir.join(name);
            File::create_new(&copy)?.write_all(&fs::read(path)?)?;
            ensure!(digest(&copy)? == hash, "Corrupt budget source copy");
            hashes.insert(*name, hash);
        }
        let image = self.image.parent().context("No budget library directory")?;
        let executable = dir.join("check-budget");
        let mut cc = CommandSpec::tool("cc", &dir, Duration::from_secs(90))?;
        cc.command()
            .args([
                "-std=c11",
                "-O2",
                "-Wall",
                "-Wextra",
                "-Werror",
                "budget_host.c",
            ])
            .arg(&self.image)
            .arg(format!("-Wl,-rpath,{}", image.display()))
            .arg("-o")
            .arg(&executable);
        cc.run(run, &dir.join("compile"), &[])?.require_success()?;
        Target::host()?.verify(&mut File::open(&executable)?, ImageKind::Program)?;
        let hash = digest(&executable)?;
        ensure!(
            self.proof["image_sha256"] == digest(&self.image)?,
            "Budget library changed"
        );
        let result = CommandSpec::new(&executable, &dir, Duration::from_secs(30))?.run(
            run,
            &dir.join("execute"),
            &[],
        )?;
        result.require_success()?;
        let trace: Value = read_json(&result.log.context("Missing C budget host output")?.path)?;
        serde_json::from_value::<Trace>(trace.clone())?
            .verify(&fs::read_to_string(dir.join("sdk.h"))?)?;
        for (path, name) in &original {
            ensure!(
                digest(path)? == hashes[name] && digest(&dir.join(name))? == hashes[name],
                "Budget source changed"
            );
        }
        ensure!(
            hash == digest(&executable)? && self.proof["image_sha256"] == digest(&self.image)?,
            "Budget binary changed"
        );
        self.proof["budget"] = json!({"trace":trace,"host_sha256":hash,"source_sha256":hashes["budget_host.c"],"header_sha256":hashes["sdk.h"]});
        Ok(())
    }
}

/// One immutable package set is shared by native Release evidence and semantic analysis.
/// Each actual compiler still receives a fresh lock, cache and work tree.
pub(crate) struct Published {
    root: PathBuf,
    contract: Contract,
    staged: Staged,
    commit: String,
}

impl Published {
    /// Local engineering still consumes actual registry archives and checks
    /// Cargo's dirty markers. It cannot accept prebuilt or committed packages.
    pub(crate) fn engineering_worktree(
        root: &Path,
        directory: &Path,
        head: &str,
        materialized: &str,
        run: &RunContext,
    ) -> AnyhowResult<(Self, Value)> {
        run.check_active()?;
        let input = Worktree::capture(root)?;
        input.verify_source(head, materialized)?;
        let (contract, graph) = contract::check(root, run, true)?;
        fs::create_dir(directory)?;
        let (archives, invocation) = input.package(root, directory, &contract, &graph, run)?;
        let staged = archives.stage()?;
        run.check_active()?;
        Ok((
            Self {
                root: root.to_owned(),
                contract,
                staged,
                commit: head.to_owned(),
            },
            invocation,
        ))
    }

    /// Package only current sources in a new, run-owned Cargo directory.
    pub(crate) fn prepare(
        root: &Path,
        directory: &Path,
        commit: &str,
        run: &RunContext,
    ) -> AnyhowResult<Self> {
        run.check_active()?;
        fs::create_dir(directory)?;
        let (contract, graph) = contract::check(root, run, true).context(
            "Check offline SDK contract and cargo metadata --locked --all-features --offline",
        )?;
        let archives = Archives::package(root, directory, commit, &contract, &graph, run)?;
        run.check_active()?;
        Ok(Self {
            root: root.to_owned(),
            contract,
            staged: archives
                .stage()
                .context("Verify packaged SDK tmp-registry")?,
            commit: commit.to_owned(),
        })
    }

    /// Bind the actual consumed example to the original input manifest of this Release.
    fn sources(&self, consumer: &Consumer, inputs: &Value) -> AnyhowResult<()> {
        for (file, sha) in &consumer.inputs {
            let name = format!("{}/{}/{file}", consumers::FIXTURES, consumer.role.name());
            ensure!(inputs[&name] == *sha, "Unbound external source {name}");
        }
        for path in [
            format!("ng-gateway-sdk/{}", self.contract.header),
            "ng-gateway-xtask/tests/fixtures/peers/budget_host.c".into(),
        ] {
            ensure!(
                inputs[&path] == digest(&self.root.join(&path))?,
                "Replaced SDK budget source {path}"
            );
        }
        consumer.recheck()?;
        self.staged.archives.recheck()
    }

    /// Keep only the selected dynamic library and evidence in the release directory.
    pub(crate) fn budget(
        &self,
        peer: &Peer,
        run: &RunContext,
        release: &Path,
        inputs: &Value,
    ) -> AnyhowResult<Value> {
        let owner = TempBuilder::new().prefix("ng-portable-budget-").tempdir()?;
        let base = owner.path().canonicalize()?;
        let (mut result, registry) = self.staged.serve(
            run,
            peer,
            &base.join("registry"),
            1,
            Client::Local,
            |scope, index| {
                let source = Consumer::resolve(
                    &self.root,
                    &base,
                    Role::Budget,
                    index,
                    &self.staged.archives,
                    scope,
                )?;
                self.sources(&source, inputs)?;
                let mut product = source.build(scope)?;
                product.budget(&self.root, &base, &self.contract, scope)?;
                self.sources(&source, inputs)?;
                let image =
                    release.join(product.image.file_name().context("No budget image name")?);
                let mut file = File::create_new(&image)?;
                io::copy(&mut File::open(&product.image)?, &mut file)?;
                file.set_permissions(Permissions::from_mode(0o500))?;
                file.sync_all()?;
                ensure!(
                    digest(&image)? == product.proof["image_sha256"],
                    "Replaced portable budget image"
                );
                product.proof["image"] = json!(image);
                product.proof["commit"] = json!(self.commit);
                product.proof["archives_sha256"] = json!(self.staged.archives.checksums);
                Ok(product.proof)
            },
        )?;
        result["registry"] = registry;
        owner.close()?;
        Ok(result)
    }

    /// Check the actual external workspace, then lend its original Cargo environment to HIR.
    pub(crate) fn use_sites(
        &self,
        peer: &Peer,
        run: &RunContext,
        inputs: &Value,
        mut inspect: impl FnMut(&RunContext, &Consumer) -> AnyhowResult<Value>,
    ) -> AnyhowResult<Value> {
        let owner = TempBuilder::new().prefix("ng-sdk-use-sites-").tempdir()?;
        let base = owner.path().canonicalize()?;
        let (observed,registry)=self.staged.serve(run,peer,&base.join("registry"),3,Client::Local,|scope,index|{
            let mut cases=BTreeMap::new();
            for role in [Role::Budget,Role::Northward,Role::Southward] {
                let source=Consumer::resolve(&self.root,&base,role,index,&self.staged.archives,scope)?;
                self.sources(&source,inputs)?;
                let mut command=source.tool("cargo",Duration::from_secs(420))?;
                command.command().args(["check","--locked","--all-targets"]);
                let checked=command.run(scope,&source.work.join("check"),&[])?;
                checked.require_success()?;
                self.sources(&source,inputs)?;
                let reports=inspect(scope,&source)?;
                self.sources(&source,inputs)?;
                cases.insert(role.name(),json!({"inputs_sha256":source.inputs,"cargo_lock_sha256":source.lock_sha256,
                    "cargo_check_exit":checked.facts.exit_code,"cargo_check_stdout_sha256":checked.log.context("Missing Cargo stdout")?.sha256,
                    "cargo_check_stderr_sha256":checked.stderr.context("Missing Cargo stderr")?.sha256,"modes":reports}));
            }
            Ok(cases)
        })?;
        owner.close()?;
        Ok(
            json!({"archives_sha256":self.staged.archives.checksums,"registry":registry,"consumers":observed}),
        )
    }
}

/// A staging gate also builds the budget library. Collection needs only the pair
/// whose control and attribute observations are actually read back on the host.
struct ExternalInstall<'a> {
    root: &'a Path,
    base: &'a Path,
    staged: &'a Staged,
    peer: &'a Peer,
    broker: &'a Broker,
    broker_image: &'a str,
    host: Program,
    modbus: Program,
}

impl ExternalInstall<'_> {
    fn run(self, run: &RunContext, budget_contract: Option<&Contract>) -> AnyhowResult<Value> {
        let Self {
            root,
            base,
            staged,
            peer,
            broker,
            broker_image,
            host,
            modbus,
        } = self;
        ensure!(
            host.hash != modbus.hash,
            "The host cannot serve as its own Modbus peer"
        );
        let target = Target::host()?;
        let probe = SchemaProbe::capture(run, &base.join("iec-probe"), &host.path, target)?;
        probe.verify(&host.hash, target)?;
        let roles: &[Role] = if budget_contract.is_some() {
            &Role::ALL
        } else {
            &Role::INSTALLED
        };
        let archives = &staged.archives;
        let (mut built, registry) = staged.serve(
            run,
            peer,
            &base.join("registry"),
            u32::try_from(roles.len())?,
            Client::Local,
            |context, index| {
                let mut built = BTreeMap::new();
                for &role in roles {
                    eprintln!("Resolving independent {} consumer", role.name());
                    let source = Consumer::resolve(root, base, role, index, archives, context)?;
                    let product = source
                        .build(context)
                        .with_context(|| format!("Build {} example", role.name()))?;
                    eprintln!(
                        "Verified {} library and lock {}",
                        role.name(),
                        source.lock_sha256
                    );
                    built.insert(role.name(), (source, product));
                }
                Ok(built)
            },
        )?;
        if let Some(contract) = budget_contract {
            let (_, budget) = built
                .get_mut("budget")
                .context("Missing independent budget consumer")?;
            budget.budget(root, base, contract, run)?;
        }
        let install = Installation::prepare(
            &base.join("gateway"),
            peer,
            &host,
            &modbus,
            [&built["southward"].1, &built["northward"].1],
            run,
        )?;
        eprintln!("Checking both registry libraries with the local reference host");
        let mut business = broker.serve(run, |session| {
            session.ready(run)?;
            install.exercise(session, run)
        })?;
        business["broker_image"] = json!(broker_image);
        business["iec_schema_probe"] = serde_json::to_value(probe)?;
        let mut consumers = BTreeMap::new();
        for (name, (source, product)) in built {
            source.recheck()?;
            ensure!(
                digest(&product.image)? == product.proof["image_sha256"],
                "Consumer library replaced"
            );
            consumers.insert(name, product.proof);
        }
        for original in [host, modbus] {
            original.recheck()?;
        }
        archives.recheck()?;
        run.check_active()?;
        Ok(
            json!({"scope":if budget_contract.is_some(){"local_staging"}else{"collection"},"crates":archives.checksums,"registry":registry,
                "consumers":consumers,"business":business}),
        )
    }
}

impl Published {
    pub(crate) fn collection(
        &self,
        peer: &Peer,
        host: &Path,
        modbus: &Path,
        run: &RunContext,
    ) -> AnyhowResult<Value> {
        let storage = TempBuilder::new()
            .prefix("ng-external-install-")
            .tempdir()?;
        let base = storage.path().canonicalize()?;
        let result = (|| -> AnyhowResult<Value> {
            let broker = Broker::inspect(&base.join("broker"), COLLECTION_BROKER, run)?;
            let select =
                |p: &Path| Program::open(p.to_str().context("Invalid external application input")?);
            let installation = ExternalInstall {
                root: &self.root,
                base: &base,
                staged: &self.staged,
                peer,
                broker: &broker,
                broker_image: COLLECTION_BROKER,
                host: select(host)?,
                modbus: select(modbus)?,
            };
            let mut full = installation.run(run, None)?;
            let mut report = full["business"].take();
            report["consumers"] = full["consumers"].take();
            report["archives"] = full["crates"].take();
            report["registry"] = full["registry"].take();
            Ok(report)
        })();
        match (result, storage.close()) {
            (Ok(report), Ok(())) => {
                run.check_active()?;
                Ok(report)
            }
            (Err(a), Err(b)) => Err(a).context(format!("Retire SDK consumers: {b}")),
            (Err(e), _) => Err(e),
            (_, Err(e)) => Err(e.into()),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InstalledConsumer<'a> {
    #[serde(borrow)]
    inputs_sha256: BTreeMap<&'a str, Fingerprint<'a>>,
    #[serde(borrow)]
    image_sha256: Fingerprint<'a>,
    #[serde(borrow, rename = "lock_sha256")]
    _lock: Fingerprint<'a>,
    #[serde(borrow, rename = "build_log_sha256")]
    _build_log: Fingerprint<'a>,
    #[serde(borrow)]
    admission_sha256: Option<Fingerprint<'a>>,
    package_id: &'a str,
}

/// Collection installs two independently built libraries. The budget program
/// belongs to the separate three-consumer SDK exercise.
pub(crate) fn verify_collection(root: &Path, report: &Value, peer: &str) -> AnyhowResult<()> {
    let contract = Contract::read(root)?;
    let archives = BTreeMap::<String, String>::deserialize(&report["archives"])?;
    Receipt::deserialize(&report["registry"])?.verify(
        contract.version.as_str(),
        &archives,
        peer,
        &Role::INSTALLED,
    )?;
    let consumers = BTreeMap::<Role, InstalledConsumer<'_>>::deserialize(&report["consumers"])?;
    ensure!(
        consumers.len() == Role::INSTALLED.len(),
        "Unexpected SDK installation roles"
    );
    for (role, field) in [
        (Role::Southward, "southward_sha256"),
        (Role::Northward, "northward_sha256"),
    ] {
        let row = consumers
            .get(&role)
            .context("Missing installed SDK library")?;
        ensure!(
            !row.package_id.is_empty()
                && row.admission_sha256.is_some() == (role == Role::Southward)
                && row.image_sha256 == Fingerprint::try_from(&report[field])?
                && row.inputs_sha256.len() == 2,
            "Wrong installed SDK image or admission for {role:?}"
        );
        let source = root.join(FIXTURES).join(role.name());
        for file in ["Cargo.toml", "src/lib.rs"] {
            let expected = digest(&source.join(file))?;
            ensure!(
                row.inputs_sha256
                    .get(file)
                    .is_some_and(|&hash| <&str>::from(hash) == expected),
                "Mismatched {role:?} SDK input {file}"
            );
        }
    }
    Ok(())
}

impl Stage {
    /// Staging is deliberately local. No publication command or credentials enter this invocation.
    pub(super) fn exercise(
        &self,
        root: &Path,
        staged: &Staged,
        contract: &Contract,
        run: &RunContext,
    ) -> AnyhowResult<Value> {
        let storage = TempBuilder::new().prefix("ng-sdk-stage-").tempdir()?;
        let base = storage.path().canonicalize()?;
        let result = (|| -> AnyhowResult<Value> {
            let host = Program::open(&self.host)?;
            let modbus = Program::open(&self.modbus_peer)?;
            ensure!(host.hash != modbus.hash, "Repeated SDK executable");
            let broker = Broker::inspect(&base.join("broker"), &self.broker_image, run)?;
            let peer = Peer::build(root, &base, run)?;
            ExternalInstall {
                root,
                base: &base,
                staged,
                peer: &peer,
                broker: &broker,
                broker_image: &self.broker_image,
                host,
                modbus,
            }
            .run(run, Some(contract))
        })();
        let receipt = match (result, storage.close()) {
            (Ok(receipt), Ok(())) => receipt,
            (Err(error), Ok(())) => return Err(error),
            (Err(error), Err(cleanup)) => {
                return Err(error).context(format!("Cannot retire SDK staging: {cleanup}"))
            }
            (Ok(_), Err(cleanup)) => return Err(cleanup).context("Retire SDK staging"),
        };
        run.check_active()?;
        Ok(receipt)
    }
}
