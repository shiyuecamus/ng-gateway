//! Build VirtualMelsecR independently. Its native extensions and Python files never enter a product.
use super::{command, installed_files, site, Build, RunContext, ABI, PYTHON};
use crate::{
    build_artifacts::is_sha256,
    package::native::Target,
    verify::{
        abi::digest,
        evidence::valid_hash,
        execution::CommandSpec,
        peers::source::{extract, verify_file},
        terminal::{ExitPolicy, ProcessFacts, TerminalState},
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use flate2::bufread::GzDecoder;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, BufReader, Read},
    path::{Path, PathBuf},
    time::Duration,
};
use zip::ZipArchive;

pub(super) const LOCK: &str = "ng-gateway-xtask/verification/system/locks/melsec.json";
const LOCKED: &[u8] = include_bytes!("../../../../verification/system/locks/melsec.json");
const PACKAGE: &str = "virtualmelsecr";
const MODULES: [&str; 2] = ["memory", "_protocol_fast"];
const DIRECTIVES: &str = "boundscheck=False,wraparound=False,cdivision=True,initializedcheck=False";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    name: String,
    url: String,
    bytes: u64,
    sha256: String,
}

impl Source {
    fn check(&self, path: &Path) -> AnyhowResult<()> {
        ensure!(
            path.symlink_metadata()?.len() == self.bytes
                && path.file_name().is_some_and(|v| v == self.name.as_str()),
            "Wrong MC input length or name"
        );
        verify_file(path, &self.sha256)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Lock {
    schema_version: u8,
    role: String,
    python: String,
    abi: String,
    version: String,
    commit: String,
    archive: Source,
    cython: Source,
    members: BTreeMap<String, String>,
}

impl Lock {
    pub(super) fn load(root: &Path) -> AnyhowResult<Self> {
        let file = root.join(LOCK);
        ensure!(
            file.canonicalize()? == file && fs::read(file)? == LOCKED,
            "Changed independent melsec lock"
        );
        let lock: Self = serde_json::from_slice(LOCKED)?;
        ensure!(
            lock.schema_version == 1
                && lock.role == "melsec"
                && lock.python == PYTHON
                && lock.abi == ABI
                && lock.commit.len() == 40
                && lock.commit.bytes().all(|b| b.is_ascii_hexdigit())
                && lock.archive.url
                    == format!(
                        "https://codeload.github.com/mokouliszt/VirtualMelsecR/tar.gz/{}",
                        lock.commit
                    )
                && lock.archive.name == format!("VirtualMelsecR-{}.tar.gz", lock.commit)
                && lock
                    .cython
                    .url
                    .starts_with("https://files.pythonhosted.org/packages/")
                && lock.cython.url.rsplit('/').next() == Some(&lock.cython.name)
                && lock.cython.name.ends_with("-py3-none-any.whl")
                && lock.members.values().all(|sha| is_sha256(sha)),
            "Invalid external MC sources"
        );
        Ok(lock)
    }

    pub(super) fn acquire(
        &self,
        build: &mut Build<'_>,
        files: &mut BTreeMap<String, String>,
    ) -> AnyhowResult<()> {
        for object in [&self.archive, &self.cython] {
            let path = build.download(&object.url, &object.name, object.bytes)?;
            object.check(&path)?;
            ensure!(
                files
                    .insert(object.name.clone(), object.sha256.clone())
                    .is_none(),
                "Repeated MC input"
            );
        }
        Ok(())
    }

    fn sources(&self, stage: &Path, work: &Path) -> AnyhowResult<PathBuf> {
        for source in [&self.archive, &self.cython] {
            let from = stage.join(&source.name);
            source.check(&from)?;
            let local = work.join(&source.name);
            fs::copy(from, &local)?;
            source.check(&local)?;
        }
        let tree = work.join("source");
        let mut reader = GzDecoder::new(BufReader::new(File::open(work.join(&self.archive.name))?));
        extract(&mut reader, &tree, Some(&self.commit))?;
        ensure!(
            reader.into_inner().read(&mut [0])? == 0 && tree.read_dir()?.count() == 1,
            "Extra MC source payload"
        );
        let base = tree.join(format!("VirtualMelsecR-{}", self.commit));
        for (name, expected) in &self.members {
            verify_file(&base.join(name), expected)?;
        }
        Ok(base)
    }

    fn modules(&self) -> BTreeMap<String, String> {
        self.members
            .iter()
            .filter(|(key, _)| key.starts_with("virtualmelsecr/") && key.ends_with(".py"))
            .map(|(file, hash)| (file.clone(), hash.clone()))
            .collect()
    }
}

/// Extract only the reviewed translator, without executing a build system or importing it in the PLC.
fn translator(file: &Path, work: &Path) -> AnyhowResult<PathBuf> {
    let dst = work.join("compiler");
    fs::create_dir(&dst)?;
    let mut archive = ZipArchive::new(File::open(file)?)?;
    ensure!(archive.len() < 4096, "Cython file count exceeded");
    let mut budget = 16 * 1024 * 1024u64;
    for index in 0..archive.len() {
        let mut item = archive.by_index(index)?;
        let relative = item
            .enclosed_name()
            .context("Unsafe Cython archive member")?
            .to_owned();
        if item.is_dir() || !(relative.starts_with("Cython") || relative == Path::new("cython.py"))
        {
            continue;
        }
        ensure!(
            item.is_file() && !item.is_symlink() && item.size() <= budget,
            "Invalid Cython source file"
        );
        let path = dst.join(relative);
        fs::create_dir_all(path.parent().context("No compiler directory")?)?;
        let size = item.size();
        ensure!(
            io::copy(
                &mut (&mut item).take(size + 1),
                &mut File::create_new(path)?
            )? == size,
            "Wrong compiler source size"
        );
        budget -= size;
    }
    let path = dst.join("cython.py");
    ensure!(
        path.is_file() && path.canonicalize()? == path,
        "Missing standalone Cython compiler"
    );
    Ok(path)
}

fn extension(target: Target, module: &str) -> String {
    let abi = match target {
        Target::MacArm | Target::MacIntel => "darwin",
        Target::LinuxIntel => "x86_64-linux-gnu",
        Target::LinuxArm => "aarch64-linux-gnu",
    };
    format!("{PACKAGE}/{module}.cpython-313-{abi}.so")
}

/// Source hashes remain portable. Each host reports the two native modules it actually built and loaded.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Proof {
    commit: String,
    version: String,
    archive_sha256: String,
    translator_sha256: String,
    compiler_sha256: String,
    header_sha256: String,
    modules: BTreeMap<String, String>,
    steps: Vec<Value>,
}

impl Proof {
    pub(super) fn build(
        root: &Path,
        work: &Path,
        upstream: &Path,
        entry: &Path,
        run: &RunContext,
    ) -> AnyhowResult<Self> {
        let lock = Lock::load(root)?;
        let dir = work.join("melsec-build");
        fs::create_dir(&dir)?;
        let mut builder = Build::new(&dir, run)?;
        let base = lock.sources(upstream, &dir)?;
        let python = entry.canonicalize()?;
        let include = python
            .parent()
            .and_then(Path::parent)
            .context("No Python installation")?
            .join("include/python3.13");
        let header = include
            .join("Python.h")
            .canonicalize()
            .context("Missing CPython development headers")?;
        let cc = CommandSpec::tool("cc", &dir, Duration::from_secs(15))?
            .command()
            .get_program()
            .to_owned();
        let compiler = PathBuf::from(cc);
        let site = site(entry)?;
        let mut modules = lock.modules();
        fs::create_dir(site.join(PACKAGE))?;
        for (module, hash) in &modules {
            fs::copy(base.join(module), site.join(module))?;
            verify_file(&site.join(module), hash)?;
        }
        let translator = translator(&dir.join(&lock.cython.name), &dir)?;
        let target = Target::host()?;
        let compiler_sha256 = digest(&compiler)?;
        let header_sha256 = digest(&header)?;
        for stem in MODULES {
            let source = base.join(PACKAGE).join(format!("{stem}.pyx"));
            let generated = dir.join(format!("{stem}.c"));
            let mut translate = command(&python, &dir, 90)?;
            translate
                .command()
                .arg(&translator)
                .args(["-3", "-X", DIRECTIVES, "-o"])
                .arg(&generated)
                .arg(&source);
            builder.execute("cython", translate)?;
            let name = extension(target, stem);
            let extension = site.join(&name);
            let mut build = CommandSpec::new(&compiler, &dir, Duration::from_secs(120))?;
            build.command().env("HOME", &dir).env("TMPDIR", &dir).args([
                "-O3",
                "-Wno-unused-function",
                "-fPIC",
            ]);
            if target.linux() {
                build.command().arg("-shared");
            } else {
                build
                    .command()
                    .args(["-bundle", "-undefined", "dynamic_lookup"]);
            }
            build
                .command()
                .arg("-I")
                .arg(&include)
                .arg(&generated)
                .arg("-o")
                .arg(&extension);
            builder.execute("extension", build)?;
            ensure!(
                digest(&compiler)? == compiler_sha256
                    && digest(&header)? == header_sha256
                    && digest(&source)? == lock.members[&format!("{PACKAGE}/{stem}.pyx")],
                "Changed CPython extension build inputs"
            );
            modules.insert(name, digest(&extension)?);
        }
        let proof = Self {
            commit: lock.commit,
            version: lock.version,
            archive_sha256: lock.archive.sha256,
            translator_sha256: lock.cython.sha256,
            compiler_sha256,
            header_sha256,
            modules,
            steps: builder
                .steps
                .iter()
                .map(serde_json::to_value)
                .collect::<Result<_, _>>()?,
        };
        proof.verify(root, target, entry, &python, true)?;
        Ok(proof)
    }

    pub(super) fn verify(
        &self,
        root: &Path,
        target: Target,
        entry: &Path,
        python: &Path,
        local: bool,
    ) -> AnyhowResult<()> {
        let lock = Lock::load(root)?;
        let mut members = lock.modules();
        let prefix = entry
            .parent()
            .and_then(Path::parent)
            .context("No MC interpreter root")?;
        let dir = prefix
            .parent()
            .context("No MC build root")?
            .join("melsec-build");
        let site = prefix.join("lib/python3.13/site-packages");
        ensure!(
            self.commit == lock.commit
                && self.version == lock.version
                && self.archive_sha256 == lock.archive.sha256
                && self.translator_sha256 == lock.cython.sha256
                && is_sha256(&self.compiler_sha256)
                && is_sha256(&self.header_sha256)
                && self.steps.len() == 2 * MODULES.len(),
            "Invalid MC origin or extension set"
        );
        let mut compilers = BTreeSet::new();
        for (stem, [translation, build]) in MODULES.into_iter().zip(self.steps.as_chunks::<2>().0) {
            for (step, task) in [(translation, "cython"), (build, "extension")] {
                ensure!(
                    step["name"] == task
                        && step["state"] == "PASSED"
                        && ProcessFacts::deserialize(step)?.verdict(ExitPolicy::Command)?
                            == TerminalState::Passed
                        && step["cwd"] == json!(dir)
                        && valid_hash(&step["log"]["sha256"])
                        && valid_hash(&step["stderr"]["sha256"]),
                    "Missing MC build invocation {task}"
                );
            }
            let command = Vec::<String>::deserialize(&translation["argv"])?;
            let object = dir.join(format!("{stem}.c"));
            let source = dir
                .join("source")
                .join(format!("VirtualMelsecR-{}", lock.commit))
                .join(PACKAGE)
                .join(format!("{stem}.pyx"));
            ensure!(
                command.len() == 10
                    && Path::new(&command[0]) == python
                    && command[1..3] == ["-I", "-B"]
                    && Path::new(&command[3]) == dir.join("compiler/cython.py")
                    && command[4..7] == ["-3", "-X", DIRECTIVES]
                    && command[7] == "-o"
                    && Path::new(&command[8]) == object
                    && Path::new(&command[9]) == source,
                "Unrelated Cython translation"
            );
            let module = extension(target, stem);
            let hash = self
                .modules
                .get(&module)
                .context("Missing native MC module")?;
            let argv = Vec::<String>::deserialize(&build["argv"])?;
            let options: &[&str] = if target.linux() {
                &["-shared"]
            } else {
                &["-bundle", "-undefined", "dynamic_lookup"]
            };
            let last = 4 + options.len();
            let include = python
                .parent()
                .and_then(Path::parent)
                .context("Missing CPython prefix")?
                .join("include/python3.13");
            ensure!(
                is_sha256(hash)
                    && argv.len() == last + 5
                    && Path::new(&argv[0]).is_absolute()
                    && Path::new(&argv[0]).file_name().is_some_and(|n| n == "cc")
                    && argv[1..4] == ["-O3", "-Wno-unused-function", "-fPIC"]
                    && &argv[4..last] == options
                    && argv[last] == "-I"
                    && Path::new(&argv[last + 1]) == include
                    && Path::new(&argv[last + 2]) == object
                    && argv[last + 3] == "-o"
                    && Path::new(&argv[last + 4]) == site.join(&module),
                "Unbound MC native module build"
            );
            compilers.insert(argv[0].clone());
            members.insert(module, hash.clone());
        }
        ensure!(
            members == self.modules
                && members.values().collect::<BTreeSet<_>>().len() == members.len()
                && compilers.len() == 1,
            "Missing or substituted MC runtime member"
        );
        if local {
            ensure!(
                super::site(entry)? == site
                    && installed_files(&site)?
                        .iter()
                        .map(PathBuf::as_path)
                        .eq(members.keys().map(Path::new)),
                "Unregistered MC interpreter file"
            );
            for (name, sha) in members {
                verify_file(&site.join(name), &sha)?;
            }
        }
        Ok(())
    }

    pub(super) fn loaded(
        &self,
        library: &Path,
        version: &Value,
        paths: &[PathBuf],
        local: bool,
    ) -> AnyhowResult<()> {
        let mut selected = self.modules.keys().collect::<BTreeSet<_>>();
        for item in paths {
            let name = item
                .strip_prefix(library)?
                .to_str()
                .context("Invalid MC module path")?;
            let (key, hash) = self
                .modules
                .get_key_value(name)
                .context("Foreign MC module")?;
            ensure!(selected.remove(key), "Repeated MC module");
            if local {
                verify_file(item, hash)?;
            }
        }
        ensure!(
            selected.is_empty() && version == &self.version,
            "Missing MC interpreter or extension receipt"
        );
        Ok(())
    }
}
