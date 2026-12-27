//! Isolated, hash-locked environments for the independent protocol observers.
use self::melsec::{Lock as MelsecLock, Proof};
use super::{prepare, source::Build, Audience, Reference};
use crate::{
    build_artifacts::is_sha256,
    package::native::Target,
    verify::{
        abi::digest,
        evidence::read_json,
        execution::{CommandSpec, RunContext},
    },
    workspace_root,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fmt::Write as _,
    fs::{self, File},
    io::Read,
    path::{self, Path, PathBuf},
    process::Command,
    time::Duration,
};
use tempfile::Builder as TempBuilder;
use zip::ZipArchive;

mod melsec;
pub(in crate::verify) mod observed;

pub(in crate::verify) const INTERPRETER: &str = "NG_GATEWAY_REFERENCE_PYTHON";
pub(in crate::verify) const PYTHON: &str = "3.13.13";
const ABI: &str = "cp313";
const REQUIREMENTS: &str = "ng-gateway-xtask/verification/system/requirements.txt";
const UI_REQUIREMENTS: &str =
    "ng-gateway-ui/apps/web-antd/tests/e2e/fixtures/broker-time-requirements.txt";
const NESTED: &str =
    "-r ../../../ng-gateway-ui/apps/web-antd/tests/e2e/fixtures/broker-time-requirements.txt";

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
enum Stack {
    Manual,
    Melsec,
    Opcua,
    Mms,
    Broker,
}

impl From<Reference> for Stack {
    fn from(role: Reference) -> Self {
        match role {
            Reference::Cjt188 | Reference::Dlt645 => Self::Manual,
            Reference::Mc => Self::Melsec,
            Reference::OpcuaServer | Reference::OpcuaControl | Reference::OpcuaTime => Self::Opcua,
            Reference::Mms => Self::Mms,
            Reference::Kafka | Reference::Pulsar => Self::Broker,
        }
    }
}

impl Stack {
    fn name(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Melsec => "melsec",
            Self::Opcua => "opcua",
            Self::Mms => "mms",
            Self::Broker => "broker",
        }
    }

    fn load(self, root: &Path) -> AnyhowResult<Option<Lock>> {
        let original: &[u8] = match self {
            Self::Manual | Self::Melsec => return Ok(None),
            Self::Opcua => include_bytes!("../../../../verification/system/locks/opcua.json"),
            Self::Mms => include_bytes!("../../../../verification/system/locks/mms.json"),
            Self::Broker => include_bytes!("../../../../verification/system/locks/broker.json"),
        };
        let path = root
            .join("ng-gateway-xtask/verification/system/locks")
            .join(format!("{}.json", self.name()));
        ensure!(
            path.canonicalize()? == path && fs::read(&path)? == original,
            "Changed independent {} lock",
            self.name()
        );
        let lock: Lock = serde_json::from_slice(original)?;
        ensure!(
            lock.schema_version == 1
                && lock.role == self
                && lock.python == PYTHON
                && lock.abi == ABI
                && !lock.packages.is_empty(),
            "Wrong interpreter or protocol lock"
        );
        Ok(Some(lock))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lock {
    schema_version: u8,
    role: Stack,
    python: String,
    abi: String,
    packages: BTreeMap<String, Package>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Package {
    version: String,
    wheels: BTreeMap<String, Wheel>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wheel {
    name: String,
    url: String,
    sha256: String,
    bytes: u64,
    #[serde(default)]
    modules: BTreeMap<String, String>,
}

impl Wheel {
    fn validate(&self, file: &Path) -> AnyhowResult<()> {
        let stat = file.symlink_metadata()?;
        ensure!(
            stat.is_file()
                && stat.len() == self.bytes
                && file.canonicalize()? == file
                && digest(file)? == self.sha256,
            "Changed or redirected wheel {}",
            self.name
        );
        Ok(())
    }
}

#[derive(Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct Distribution {
    version: String,
    wheel: String,
    sha256: String,
    modules: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct Inputs {
    target: String,
    python: String,
    abi: String,
    files: BTreeMap<String, String>,
    packages: BTreeMap<Stack, BTreeMap<String, Distribution>>,
}

impl Inputs {
    /// Verify the original sources even when a submitted report recomputes every
    /// outer digest. No package receipt grants authority to a substitute script.
    fn verify_programs(audience: Audience, files: &BTreeMap<String, String>) -> AnyhowResult<()> {
        for &role in audience.roles() {
            ensure!(
                files.get(role.script()).is_some_and(|s| s == role.source()),
                "Changed independent peer source {}",
                role.script()
            );
        }
        Ok(())
    }
}

struct Selection {
    inputs: Inputs,
    wheels: BTreeMap<String, Wheel>,
}

fn exact_pins(file: &Path, nested: bool) -> AnyhowResult<BTreeSet<String>> {
    ensure!(
        file.canonicalize()? == file,
        "Redirected reference requirements"
    );
    let mut seen = BTreeSet::new();
    let mut include = false;
    for line in fs::read_to_string(file)?.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line == NESTED {
            ensure!(nested && !include, "Unexpected or repeated UI requirements");
            include = true;
            continue;
        }
        ensure!(
            line.contains("==") && seen.insert(line.to_owned()),
            "Invalid reference pin {line}"
        );
    }
    ensure!(nested == include, "Missing UI requirement include");
    Ok(seen)
}

impl Selection {
    fn load(root: &Path, audience: Audience, target: Target) -> AnyhowResult<Self> {
        let mut files = BTreeMap::new();
        for relative in [REQUIREMENTS, UI_REQUIREMENTS]
            .into_iter()
            .chain(audience.roles().iter().map(|role| role.script()))
        {
            let name = root.join(relative);
            ensure!(
                name.canonicalize()? == name && name.is_file(),
                "Redirected reference source"
            );
            files.insert(relative.to_owned(), digest(&name)?);
        }
        Inputs::verify_programs(audience, &files)?;
        let selected = audience
            .roles()
            .iter()
            .copied()
            .map(Stack::from)
            .collect::<BTreeSet<_>>();
        let mut packages = BTreeMap::new();
        let mut wheels = BTreeMap::new();
        let mut expected = BTreeSet::new();
        let mut brokers = BTreeSet::new();
        MelsecLock::load(root)?;
        files.insert(melsec::LOCK.into(), digest(&root.join(melsec::LOCK))?);
        for stack in [
            Stack::Manual,
            Stack::Melsec,
            Stack::Opcua,
            Stack::Mms,
            Stack::Broker,
        ] {
            let Some(lock) = stack.load(root)? else {
                if selected.contains(&stack) {
                    packages.insert(stack, BTreeMap::new());
                }
                continue;
            };
            let relative = format!(
                "ng-gateway-xtask/verification/system/locks/{}.json",
                stack.name()
            );
            files.insert(relative.clone(), digest(&root.join(&relative))?);
            for (name, mut package) in lock.packages {
                let version = package.version;
                let pin = format!("{name}=={version}");
                if stack == Stack::Broker {
                    brokers.insert(pin);
                } else if matches!(name.as_str(), "asyncua" | "pyasn1") {
                    expected.insert(pin);
                }
                if !selected.contains(&stack) {
                    continue;
                }
                ensure!(
                    !(package.wheels.contains_key("any") && package.wheels.len() != 1),
                    "Ambiguous universal wheel for {name}"
                );
                let wheel = package
                    .wheels
                    .remove(target.triple())
                    .or_else(|| package.wheels.remove("any"))
                    .with_context(|| format!("No reviewed {name} wheel for {}", target.triple()))?;
                ensure!(
                    wheel.name.ends_with(".whl")
                        && !wheel.name.contains('/')
                        && wheel
                            .name
                            .starts_with(&format!("{}-{version}-", name.replace('-', "_")))
                        && is_sha256(&wheel.sha256)
                        && (1..=32 * 1024 * 1024).contains(&wheel.bytes)
                        && wheel
                            .url
                            .starts_with("https://files.pythonhosted.org/packages/")
                        && wheel.url.rsplit('/').next() == Some(wheel.name.as_str()),
                    "Invalid wheel input for {name}"
                );
                let item = Distribution {
                    version,
                    wheel: wheel.name.clone(),
                    sha256: wheel.sha256.clone(),
                    modules: wheel.modules.clone(),
                };
                ensure!(
                    wheels.insert(wheel.name.clone(), wheel).is_none(),
                    "Duplicated wheel input"
                );
                packages.entry(stack).or_default().insert(name, item);
            }
        }
        ensure!(
            exact_pins(&root.join(REQUIREMENTS), true)? == expected
                && exact_pins(&root.join(UI_REQUIREMENTS), false)? == brokers,
            "Direct or nested reference dependencies disagree with the approved locks"
        );
        for &role in audience.roles() {
            if let Some(distribution) = role.distribution() {
                let modules = &packages[&Stack::from(role)]
                    .get(distribution)
                    .context("Missing reference distribution")?
                    .modules;
                ensure!(
                    !modules.is_empty() && modules.values().all(|hash| is_sha256(hash)),
                    "Missing reference module identities"
                );
            }
        }
        Ok(Self {
            inputs: Inputs {
                target: target.triple().into(),
                python: PYTHON.into(),
                abi: ABI.into(),
                files,
                packages,
            },
            wheels,
        })
    }
}

/// Recheck source, requirements and transitive resolution without creating an environment.
pub(in crate::verify) fn registered(
    root: &Path,
    audience: Audience,
    target: Target,
) -> AnyhowResult<Value> {
    let selection = Selection::load(root, audience, target)?;
    Ok(
        json!({"roles":audience.roles(),"inputs":selection.inputs,"wheel_count":selection.wheels.len()}),
    )
}

/// Acquisition is independent from installation. No package resolver participates in selection.
pub(in crate::verify) fn acquire(audience: Audience, output: PathBuf) -> AnyhowResult<()> {
    let root = workspace_root()?.canonicalize()?;
    let selected = Selection::load(&root, audience, Target::host()?)?;
    let run = RunContext::install()?;
    let path = path::absolute(output)?;
    let parent = path.parent().context("No wheelhouse parent")?;
    fs::create_dir_all(parent)?;
    let parent = parent.canonicalize()?;
    let destination = parent.join(path.file_name().context("No wheelhouse name")?);
    ensure!(
        !destination.try_exists()? && !destination.is_symlink(),
        "Wheelhouse already exists"
    );
    let stage = TempBuilder::new()
        .prefix(".reference-wheels-")
        .tempdir_in(&parent)?;
    let mut fetch = Build::new(stage.path(), &run)?;
    let mut files = BTreeMap::new();
    if selected.inputs.packages.contains_key(&Stack::Melsec) {
        MelsecLock::load(&root)?.acquire(&mut fetch, &mut files)?;
    }
    for (name, wheel) in selected.wheels {
        let file = fetch.download(&wheel.url, &name, wheel.bytes)?;
        wheel.validate(&file)?;
        files.insert(name, wheel.sha256);
    }
    fs::create_dir(&destination)?;
    if let Err(error) = prepare::publish(stage.path(), &destination, &files, &run) {
        if let Err(cleanup) = fs::remove_dir(&destination) {
            return Err(error).context(format!("Retire wheelhouse: {cleanup}"));
        }
        return Err(error);
    }
    stage.close()?;
    println!(
        "{}",
        serde_json::to_string(&json!({"audience":audience,"wheels":files}))?
    );
    Ok(())
}

#[derive(Deserialize)]
struct Installed {
    name: String,
    version: String,
}

fn command(program: &Path, work: &Path, seconds: u64) -> AnyhowResult<CommandSpec> {
    let mut spec = CommandSpec::new(program, work, Duration::from_secs(seconds))?;
    spec.command()
        .env_clear()
        .env("HOME", work)
        .env("TMPDIR", work)
        .env("PATH", "/usr/bin:/bin")
        .env("PIP_CONFIG_FILE", "/dev/null")
        .args(["-I", "-B"]);
    Ok(spec)
}

fn make_env(
    build: &mut Build<'_>,
    base: &Path,
    name: &str,
    bootstrap: bool,
) -> AnyhowResult<PathBuf> {
    let dir = build.work.join(name);
    ensure!(
        !dir.try_exists()? && !dir.is_symlink(),
        "Reused reference environment"
    );
    let mut spec = command(base, build.work, 60)?;
    spec.command().args(["-m", "venv"]);
    if !bootstrap {
        spec.command().arg("--without-pip");
    }
    spec.command().arg(&dir);
    build.execute("venv", spec)?;
    let entry = dir.join("bin/python");
    let config = fs::read_to_string(dir.join("pyvenv.cfg"))?;
    ensure!(
        dir.canonicalize()? == dir
            && entry.canonicalize()? == base
            && config
                .lines()
                .filter(|s| s.starts_with("include-system-site-packages"))
                .eq(["include-system-site-packages = false"])
            && config
                .lines()
                .filter(|s| s.starts_with("version = "))
                .eq([format!("version = {PYTHON}")]),
        "Wrong independent virtual environment"
    );
    Ok(entry)
}

fn site(entry: &Path) -> AnyhowResult<PathBuf> {
    let root = entry
        .parent()
        .and_then(Path::parent)
        .context("Missing venv root")?;
    let site = root.join("lib/python3.13/site-packages");
    ensure!(
        site.canonicalize()? == site && site.is_dir(),
        "Foreign Python site"
    );
    Ok(site)
}

fn installed_files(site: &Path) -> AnyhowResult<BTreeSet<PathBuf>> {
    let mut directories = vec![site.to_owned()];
    let mut paths = BTreeSet::new();
    while let Some(dir) = directories.pop() {
        for file in fs::read_dir(dir)? {
            let file = file?;
            let path = file.path();
            let kind = file.file_type()?;
            if kind.is_dir() {
                if path.parent() != Some(site)
                    || !file.file_name().as_encoded_bytes().ends_with(b".dist-info")
                {
                    directories.push(path);
                }
            } else {
                ensure!(
                    kind.is_file()
                        && path.extension().is_none_or(|ext| ext != "pth")
                        && paths.insert(path.strip_prefix(site)?.to_owned()),
                    "Unexpected import or site redirection"
                );
            }
        }
    }
    Ok(paths)
}

/// Compare installed bytes with their reviewed wheel members, including compiled extensions.
fn verify_installation(
    site: &Path,
    wheelhouse: &Path,
    packages: &BTreeMap<String, Distribution>,
) -> AnyhowResult<()> {
    let mut remaining = installed_files(site)?;
    for package in packages.values() {
        let file = wheelhouse.join(&package.wheel);
        ensure!(digest(&file)? == package.sha256, "Changed staged wheel");
        let mut zip = ZipArchive::new(File::open(file)?)?;
        for index in 0..zip.len() {
            let mut entry = zip.by_index(index)?;
            let relative = entry
                .enclosed_name()
                .context("Unsafe wheel entry")?
                .to_owned();
            if entry.is_dir()
                || relative
                    .iter()
                    .next()
                    .is_some_and(|n| n.as_encoded_bytes().ends_with(b".dist-info"))
            {
                continue;
            }
            let installed = site.join(&relative);
            ensure!(
                entry.is_file()
                    && !entry.is_symlink()
                    && remaining.remove(&relative)
                    && installed.canonicalize()? == installed
                    && installed.metadata()?.len() == entry.size(),
                "Missing or redirected installed file {}",
                relative.display()
            );
            let mut expected = Sha256::new();
            let mut block = [0u8; 65536];
            loop {
                let n = entry.read(&mut block)?;
                if n == 0 {
                    break;
                }
                expected.update(&block[..n]);
            }
            ensure!(
                hex::encode(expected.finalize()) == digest(&installed)?,
                "Changed installed module {}",
                relative.display()
            );
        }
        for (name, sha) in &package.modules {
            ensure!(
                digest(&site.join(name))? == *sha,
                "Unrecognized reference module {name}"
            );
        }
    }
    ensure!(
        remaining.is_empty(),
        "Unregistered installed Python modules"
    );
    Ok(())
}

fn install(
    build: &mut Build<'_>,
    pip: &Path,
    entry: &Path,
    stage: &Path,
    stack: Stack,
    packages: &BTreeMap<String, Distribution>,
) -> AnyhowResult<()> {
    let site = site(entry)?;
    ensure!(
        site.read_dir()?.next().is_none(),
        "Reference environment was not empty"
    );
    if packages.is_empty() {
        ensure!(stack == Stack::Manual, "Missing reference lock");
        return Ok(());
    }
    let pins = stage.join(format!("{}.txt", stack.name()));
    let mut data = String::new();
    for (name, item) in packages {
        writeln!(
            data,
            "{name}=={} --hash=sha256:{}",
            item.version, item.sha256
        )?;
    }
    fs::write(&pins, data)?;
    let invoke = |label: &str, args: &[&str], build: &mut Build<'_>| -> AnyhowResult<PathBuf> {
        let mut spec = command(pip, build.work, 90)?;
        spec.command()
            .args([
                "-m",
                "pip",
                "--isolated",
                "--disable-pip-version-check",
                "--no-cache-dir",
                "--python",
            ])
            .arg(entry)
            .args(args);
        if label == "install" {
            spec.command()
                .arg("--find-links")
                .arg(stage)
                .arg("--requirement")
                .arg(&pins);
        }
        build.execute(label, spec)
    };
    invoke(
        "install",
        &[
            "install",
            "--no-compile",
            "--no-index",
            "--no-deps",
            "--require-hashes",
            "--only-binary=:all:",
        ],
        build,
    )?;
    verify_installation(&site, stage, packages)?;
    invoke("check", &["check"], build)?;
    let report = invoke("list", &["list", "--format=json", "--local"], build)?;
    let installed: Vec<Installed> = read_json(&report)?;
    let mut remaining = packages.keys().collect::<BTreeSet<_>>();
    for item in installed {
        let name = item.name.to_ascii_lowercase().replace('_', "-");
        ensure!(
            remaining.remove(&name) && packages[&name].version == item.version,
            "Unregistered installed distribution {name}"
        );
    }
    ensure!(remaining.is_empty(), "Missing required peer distribution");
    Ok(())
}

/// Keep the venv launch path separate from the identity of its base executable.
pub(in crate::verify) struct Runtime {
    root: PathBuf,
    inputs: Inputs,
    base: PathBuf,
    base_sha256: String,
    stage: PathBuf,
    entries: BTreeMap<Stack, PathBuf>,
    audience: Audience,
    steps: Value,
    melsec: Option<Proof>,
}

impl Runtime {
    pub(in crate::verify) fn prepare(
        root: &Path,
        work: &Path,
        run: &RunContext,
        audience: Audience,
    ) -> AnyhowResult<Self> {
        let python = env::var_os(INTERPRETER)
            .map(PathBuf::from)
            .context("Missing explicit base interpreter for independent peers")?;
        let wheels = env::var_os("NG_GATEWAY_REFERENCE_WHEELS")
            .map(PathBuf::from)
            .context("Missing reviewed reference wheelhouse")?;
        Self::create(root, work, run, audience, &python, &wheels)
    }

    fn create(
        root: &Path,
        work: &Path,
        run: &RunContext,
        audience: Audience,
        python: &Path,
        wheels: &Path,
    ) -> AnyhowResult<Self> {
        let Selection {
            inputs,
            wheels: files,
        } = Selection::load(root, audience, Target::host()?)?;
        ensure!(
            python.is_absolute()
                && python.is_file()
                && wheels.is_absolute()
                && wheels.is_dir()
                && wheels.canonicalize()? == wheels,
            "Missing physical reference inputs"
        );
        let base = python.canonicalize()?;
        let base_sha256 = digest(&base)?;
        let mut build = Build::new(work, run)?;
        let stage = work.join("wheels");
        fs::create_dir(&stage)?;
        for (name, wheel) in files {
            let source = wheels.join(&name);
            let copy = stage.join(&name);
            wheel.validate(&source)?;
            fs::copy(&source, &copy)?;
            wheel.validate(&copy)?;
        }
        let mut check = command(&base, work, 10)?;
        check.command().arg("--version");
        let version = fs::read_to_string(build.execute("python-version", check)?)?;
        ensure!(
            version.trim() == format!("Python {PYTHON}"),
            "Independent peers require CPython {PYTHON}"
        );
        let pip = make_env(&mut build, &base, "bootstrap", true)?;
        let mut entries = BTreeMap::new();
        let mut melsec = None;
        for (&stack, packages) in &inputs.packages {
            let entry = make_env(&mut build, &base, stack.name(), false)?;
            if stack == Stack::Melsec {
                ensure!(packages.is_empty(), "Unregistered MC wheels");
                melsec = Some(Proof::build(root, work, wheels, &entry, run)?);
            } else {
                install(&mut build, &pip, &entry, &stage, stack, packages)
                    .with_context(|| format!("Install independent {} stack", stack.name()))?;
            }
            entries.insert(stack, entry);
        }
        let steps = serde_json::to_value(&build.steps)?;
        let runtime = Self {
            root: root.to_owned(),
            inputs,
            base,
            base_sha256,
            stage,
            entries,
            audience,
            steps,
            melsec,
        };
        runtime.verify()?;
        Ok(runtime)
    }

    pub(in crate::verify) fn verify(&self) -> AnyhowResult<()> {
        ensure!(
            Selection::load(&self.root, self.audience, Target::host()?)?.inputs == self.inputs
                && digest(&self.base)? == self.base_sha256,
            "Reference input drift"
        );
        for (&stack, entry) in &self.entries {
            ensure!(
                entry.canonicalize()? == self.base,
                "Changed reference interpreter"
            );
            if stack == Stack::Melsec {
                self.melsec.as_ref().context("Missing MC server")?.verify(
                    &self.root,
                    Target::host()?,
                    entry,
                    &self.base,
                    true,
                )?;
            } else {
                verify_installation(&site(entry)?, &self.stage, &self.inputs.packages[&stack])?;
            }
        }
        Ok(())
    }

    pub(in crate::verify) fn bind(
        &self,
        command: &mut Command,
        roles: &[Reference],
    ) -> AnyhowResult<()> {
        self.verify()?;
        let mut programs = BTreeMap::new();
        for &role in roles {
            ensure!(
                self.audience.roles().contains(&role),
                "Wrong job for {role:?}"
            );
            let script = self.root.join(role.script());
            let entry = &self.entries[&Stack::from(role)];
            command.env(role.interpreter(), entry);
            if let Some(name) = role.script_path_variable() {
                command.env(name, &script);
            }
            let registration = json!({"script":script,"scriptSha256":self.inputs.files[role.script()],
                "entry":entry,"baseSha256":self.base_sha256});
            ensure!(
                programs.insert(role, registration).is_none(),
                "Repeated protocol role"
            );
        }
        command.env(
            "NG_GATEWAY_REFERENCE_BINDINGS",
            serde_json::to_string(&programs)?,
        );
        Ok(())
    }

    pub(in crate::verify) fn proof(&self) -> AnyhowResult<Value> {
        self.verify()?;
        Ok(
            json!({"audience":self.audience,"inputs":self.inputs,"base_sha256":self.base_sha256,
            "entries":self.entries,"provisioning":self.steps,"melsec":self.melsec}),
        )
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/independent_runtime.rs"]
mod tests;
