//! Each external consumer owns its source tree, registry cache, lock and compiler output.
use super::{archive::Archives, contract::PACKAGES};
use crate::{
    build_artifacts::is_sha256,
    package::native::{ImageKind, Target},
    verify::{
        abi::digest,
        cargo, cases,
        evidence::read_json,
        execution::{build_jobs, CommandSpec, RunContext},
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    env::{self, consts},
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};
use toml_edit::{DocumentMut, InlineTable, Item};

pub(super) const FIXTURES: &str = "ng-gateway-xtask/tests/fixtures/policy/AR005/sdk_installation";
pub(super) const ADMISSION: &str =
    "admission::one_plan_owns_one_exact_charge_until_the_last_reference";
pub(super) const EXTERNAL: &str = "registry+https://github.com/rust-lang/crates.io-index";

#[derive(
    Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub(super) enum Role {
    Southward,
    Northward,
    Budget,
}

impl Role {
    pub(super) const ALL: [Self; 3] = [Self::Southward, Self::Northward, Self::Budget];
    pub(super) const INSTALLED: [Self; 2] = [Self::Southward, Self::Northward];
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Southward => "southward",
            Self::Northward => "northward",
            Self::Budget => "budget",
        }
    }

    pub(super) fn package(self) -> String {
        format!("foundation-sdk-{}-consumer", self.name())
    }

    /// A public example stays usable as documented outside the staging service.
    pub(super) fn manifest(
        self,
        original: &str,
        version: &str,
        staged: bool,
    ) -> AnyhowResult<String> {
        let mut document = original.parse::<DocumentMut>()?;
        let package = document
            .get("package")
            .context("Missing consumer package")?;
        let declarations = document.get("workspace").and_then(Item::as_table_like);
        ensure!(
            package.get("name").and_then(Item::as_str) == Some(&self.package())
                && package.get("version").and_then(Item::as_str) == Some("0.1.0")
                && declarations.is_some_and(|d| d.is_empty())
                && document.iter().all(|(key, _)| matches!(
                    key,
                    "package" | "workspace" | "lib" | "dependencies" | "profile"
                ))
                && document
                    .get("lib")
                    .and_then(|l| l.get("crate-type"))
                    .and_then(Item::as_array)
                    .is_some_and(|types| types.len() == 1
                        && types.get(0).and_then(|v| v.as_str()) == Some("cdylib")),
            "Unexpected standalone SDK consumer manifest"
        );
        let deps = document
            .get_mut("dependencies")
            .and_then(Item::as_table_like_mut)
            .context("Missing consumer dependencies")?;
        let mut expected = BTreeSet::from(["ng-gateway-sdk"]);
        if self == Self::Southward {
            expected.insert("ng-gateway-models");
        }
        let required = format!("={version}");
        for (name, dep) in deps.iter_mut() {
            let key = name.get();
            if expected.remove(key) {
                ensure!(
                    dep.as_str() == Some(&required),
                    "Unapproved direct SDK source"
                );
                if !staged {
                    continue;
                }
                let mut selected = InlineTable::new();
                selected.insert("version", required.clone().into());
                selected.insert("registry", "foundation".into());
                *dep = Item::Value(selected.into());
            } else {
                let actual = dep.get("package").and_then(Item::as_str).unwrap_or(key);
                ensure!(
                    !PACKAGES.contains(&actual)
                        && !PACKAGES.contains(&key)
                        && (dep.is_str()
                            || dep.as_table_like().is_some_and(|d| d.iter().all(
                                |(k, _)| matches!(
                                    k,
                                    "version" | "package" | "features" | "default-features"
                                )
                            ))),
                    "Unexpected external source for {key}"
                );
            }
        }
        ensure!(expected.is_empty(), "Missing exact SDK dependency");
        Ok(if staged {
            document.to_string()
        } else {
            original.to_owned()
        })
    }
}

impl Role {
    /// Every public and third-party node must have one independently resolved source.
    pub(super) fn verify_lock(
        self,
        version_expected: &str,
        checksums: &BTreeMap<String, String>,
        index: &str,
        text: &str,
    ) -> AnyhowResult<()> {
        let lock = text.parse::<DocumentMut>()?;
        ensure!(
            lock.get("version").and_then(Item::as_integer) == Some(4)
                && lock.iter().all(|(k, _)| matches!(k, "version" | "package")),
            "Unexpected external Cargo lock format"
        );
        let packages = lock
            .get("package")
            .and_then(Item::as_array_of_tables)
            .context("Missing external lock nodes")?;
        let mut owner = false;
        let mut public = BTreeSet::new();
        let mut nodes = BTreeSet::new();
        let alternate = format!("registry+{index}");
        for package in packages.iter() {
            let word = |key: &str| package.get(key).and_then(Item::as_str);
            let name = word("name").context("Missing external package name")?;
            let version = word("version").context("Missing external package version")?;
            ensure!(
                nodes.insert((name, version)),
                "Duplicate external package {name}"
            );
            if name == self.package() {
                ensure!(
                    !owner
                        && version == "0.1.0"
                        && !package.contains_key("source")
                        && !package.contains_key("checksum"),
                    "Wrong consumer package identity"
                );
                owner = true;
                continue;
            }
            let source = word("source").context("Unexpected path in external lock")?;
            let checksum = word("checksum")
                .filter(|s| is_sha256(s))
                .context("Missing external checksum")?;
            if PACKAGES.contains(&name) {
                ensure!(
                    public.insert(name)
                        && version == version_expected
                        && checksums.get(name).is_some_and(|h| h == checksum)
                        && (source == index || (index != EXTERNAL && source == alternate)),
                    "Wrong external {} resolution for {name}",
                    self.name()
                );
            } else {
                ensure!(
                    source == EXTERNAL && !name.starts_with("ng-gateway-"),
                    "Unexpected third-party source for {name}"
                );
            }
        }
        ensure!(
            owner && public == BTreeSet::from(PACKAGES),
            "Incomplete SDK installation lock"
        );
        Ok(())
    }
}

/// The external lock and the original examples remain bound until after the last consumer.
pub(crate) struct Consumer {
    pub(super) role: Role,
    pub(crate) work: PathBuf,
    pub(crate) inputs: BTreeMap<String, String>,
    pub(super) lock_sha256: String,
    fixture: PathBuf,
    staged: BTreeMap<String, String>,
}

/// The distributed source and the registry-selected compilation have distinct manifests.
#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct ConsumerInputs {
    pub(super) release: BTreeMap<String, String>,
    pub(super) compiled: BTreeMap<String, String>,
}

impl Consumer {
    /// Copy only registered, Git-deliverable source. Cargo has no opportunity to discover
    /// an undeclared build script, source replacement or a developer's config in the copy.
    pub(super) fn prepare(
        root: &Path,
        base: &Path,
        role: Role,
        index: Option<&str>,
        archives: &Archives,
        run: &RunContext,
    ) -> AnyhowResult<Self> {
        let fixture = root.join(FIXTURES).join(role.name());
        let work = base.join(role.name());
        ensure!(
            base.canonicalize()? == base && !base.starts_with(root),
            "Consumer must be outside the workspace"
        );
        fs::create_dir(&work)?;
        for dir in ["src", ".cargo", "cargo-home", "target", "home"] {
            fs::create_dir(work.join(dir))?;
        }
        for path in work.ancestors().skip(1) {
            for name in [".cargo/config.toml", ".cargo/config"] {
                ensure!(
                    !path.join(name).try_exists()?,
                    "Uncontrolled parent Cargo configuration"
                );
            }
        }
        let declared: Value =
            read_json(&root.join("ng-gateway-xtask/verification/fixture-cases.json"))?;
        let key = format!("AR005/sdk_installation/{}", role.name());
        ensure!(
            declared["schema_version"] == 1
                && declared["policy_cases"][key] == json!({"kind":"cargo"}),
            "Missing SDK installation fixture"
        );
        let mut git = CommandSpec::tool("git", root, Duration::from_secs(30))?;
        git.command()
            .args([
                "ls-files",
                "--cached",
                "--others",
                "--exclude-standard",
                "-z",
                "--",
            ])
            .arg(&fixture);
        let listed = git.run(run, &work.join("fixture-files"), &[])?;
        listed.require_success()?;
        let inventory = fs::read_to_string(listed.log.context("Missing fixture inventory")?.path)?;
        let paths = inventory
            .split_terminator('\0')
            .map(|name| root.join(name))
            .collect::<BTreeSet<_>>();
        ensure!(
            paths == BTreeSet::from([fixture.join("Cargo.toml"), fixture.join("src/lib.rs")]),
            "SDK fixture membership changed"
        );
        let mut inputs = BTreeMap::new();
        let mut staged = BTreeMap::new();
        for path in paths {
            ensure!(
                path.canonicalize()? == path && path.is_file(),
                "Redirected SDK fixture"
            );
            let name = path
                .strip_prefix(&fixture)?
                .to_str()
                .context("Non UTF-8 consumer source")?
                .to_owned();
            let before = digest(&path)?;
            let original = fs::read_to_string(&path)?;
            let bytes = if name == "Cargo.toml" {
                role.manifest(&original, archives.version.as_str(), index.is_some())?
            } else {
                original
            };
            let copy = work.join(&name);
            File::create_new(&copy)?.write_all(bytes.as_bytes())?;
            let after = digest(&copy)?;
            ensure!(
                before == digest(&path)? && (name == "Cargo.toml" || before == after),
                "Fixture changed during staging"
            );
            inputs.insert(name.clone(), before);
            staged.insert(name, after);
        }
        if let Some(index) = index {
            let config = work.join(".cargo/config.toml");
            File::create_new(&config)?.write_all(
                format!(
                    "[registries.foundation]\nindex = {}\n",
                    serde_json::to_string(index)?
                )
                .as_bytes(),
            )?;
            staged.insert(".cargo/config.toml".to_owned(), digest(&config)?);
        }
        Ok(Self {
            work,
            fixture,
            role,
            inputs,
            staged,
            lock_sha256: String::new(),
        })
    }

    pub(super) fn resolve(
        root: &Path,
        base: &Path,
        role: Role,
        index: &str,
        archives: &Archives,
        run: &RunContext,
    ) -> AnyhowResult<Self> {
        let mut result = Self::prepare(root, base, role, Some(index), archives, run)?;
        let mut command = result.tool("cargo", Duration::from_secs(240))?;
        command.command().arg("generate-lockfile");
        command
            .run(run, &result.work.join("resolution"), &[])?
            .require_success()?;
        let lock = result.work.join("Cargo.lock");
        result.lock_sha256 = digest(&lock)?;
        role.verify_lock(
            archives.version.as_str(),
            &archives.checksums,
            index,
            &fs::read_to_string(&lock)?,
        )?;
        result.recheck()?;
        Ok(result)
    }

    pub(super) fn binding(&self) -> ConsumerInputs {
        let compiled = self
            .staged
            .iter()
            .filter(|(key, _)| self.inputs.contains_key(*key))
            .map(|(key, hash)| (key.clone(), hash.clone()))
            .collect();
        ConsumerInputs {
            release: self.inputs.clone(),
            compiled,
        }
    }

    /// The rustup toolchain is read-only. No default Cargo cache, token, flags or target is inherited.
    pub(crate) fn tool(
        &self,
        program: impl AsRef<Path>,
        timeout: Duration,
    ) -> AnyhowResult<CommandSpec> {
        let path = program.as_ref();
        let mut spec = if path.is_absolute() {
            CommandSpec::new(path, &self.work, timeout)?
        } else {
            ensure!(
                path == Path::new("cargo"),
                "Unregistered SDK consumer compiler"
            );
            CommandSpec::tool("cargo", &self.work, timeout)?
        };
        let rustup = env::var_os("RUSTUP_HOME")
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".rustup")))
            .context("Missing rustup home")?;
        spec.command()
            .env("HOME", self.work.join("home"))
            .env("RUSTUP_HOME", rustup)
            .env("RUSTUP_TOOLCHAIN", env!("CARGO_PKG_RUST_VERSION"))
            .env("CARGO_HOME", self.work.join("cargo-home"))
            .env("CARGO_TARGET_DIR", self.work.join("target"))
            .env("CARGO_BUILD_JOBS", build_jobs());
        Ok(spec)
    }

    /// Revalidate both sides of the staged edit, even for semantic-only consumers.
    pub(super) fn recheck(&self) -> AnyhowResult<()> {
        for (base, expected) in [(&self.fixture, &self.inputs), (&self.work, &self.staged)] {
            for (file, hash) in expected {
                let path = base.join(file);
                ensure!(
                    path.canonicalize()? == path && path.is_file() && digest(&path)? == *hash,
                    "Changed consumer input {file}"
                );
            }
        }
        let lock = self.work.join("Cargo.lock");
        ensure!(
            lock.canonicalize()? == lock && lock.is_file() && digest(&lock)? == self.lock_sha256,
            "External consumer lock changed"
        );
        Ok(())
    }

    /// Bind the captured dynamic library to the exact package, manifest and source being tested.
    pub(super) fn build(&self, run: &RunContext) -> AnyhowResult<Product> {
        self.recheck()?;
        let mut metadata = self.tool("cargo", Duration::from_secs(60))?;
        metadata.command().args([
            "metadata",
            "--locked",
            "--offline",
            "--no-deps",
            "--format-version=1",
        ]);
        let description = metadata.run(run, &self.work.join("metadata"), &[])?;
        description.require_success()?;
        let graph: Value = read_json(&description.log.context("Missing consumer metadata")?.path)?;
        let manifest = self.work.join("Cargo.toml");
        let package = &graph["packages"][0];
        let target = self.work.join("target");
        ensure!(
            graph["workspace_root"] == json!(self.work)
                && graph["target_directory"] == json!(target)
                && graph["packages"]
                    .as_array()
                    .is_some_and(|items| items.len() == 1)
                && package["name"] == self.role.package()
                && package["id"].is_string()
                && package["manifest_path"] == json!(manifest)
                && package["source"].is_null()
                && graph["workspace_members"] == json!([package["id"]]),
            "Unexpected SDK consumer graph"
        );
        let mut builder = self.tool("cargo", Duration::from_secs(600))?;
        builder.command().args([
            "build",
            "--release",
            "--locked",
            "--message-format=json-render-diagnostics",
        ]);
        let built = builder.run(run, &self.work.join("build"), &[])?;
        built.require_success()?;
        let log = built.log.context("Missing consumer build log")?;
        let events = cargo::events(&log.path)?;
        let mut matching = events.iter().filter(|event| {
            event["reason"] == "compiler-artifact" && event["package_id"] == package["id"]
        });
        let row = matching.next().context("Missing consumer library event")?;
        let name = self.role.package().replace('-', "_");
        let image = target
            .join("release")
            .join(format!("lib{name}{}", consts::DLL_SUFFIX));
        ensure!(
            matching.next().is_none()
                && row["target"]["name"] == name
                && row["target"]["src_path"] == json!(self.work.join("src/lib.rs"))
                && row["manifest_path"] == json!(manifest)
                && row["target"]["crate_types"] == json!(["cdylib"])
                && row["target"]["kind"] == json!(["cdylib"])
                && row["profile"]["test"] == false
                && row["fresh"] == false
                && row["filenames"] == json!([image])
                && image.canonicalize()? == image,
            "Unrelated SDK consumer artifact"
        );
        Target::host()?.verify(&mut File::open(&image)?, ImageKind::Library)?;
        let sha256 = digest(&image)?;
        let mut proof = json!({"inputs_sha256":self.inputs,"image_sha256":sha256,"lock_sha256":self.lock_sha256,
            "build_log_sha256":log.sha256,"package_id":package["id"]});
        if self.role == Role::Southward {
            let mut test = self.tool("cargo", Duration::from_secs(600))?;
            test.command().args([
                "test",
                "--offline",
                "--locked",
                "--release",
                "--lib",
                ADMISSION,
                "--",
                "--exact",
                "--test-threads=1",
            ]);
            let outcome = test.run(run, &self.work.join("plan-admission"), &[])?;
            outcome.require_success()?;
            let output = outcome.log.context("Missing admission output")?;
            ensure!(
                cases::passed(&fs::read_to_string(&output.path)?, ADMISSION),
                "Missing exact plan admission observation"
            );
            proof["admission_sha256"] = json!(output.sha256);
        }
        self.recheck()?;
        ensure!(digest(&image)? == sha256, "SDK consumer image changed");
        Ok(Product { image, proof })
    }
}

pub(super) struct Product {
    pub(super) image: PathBuf,
    pub(super) proof: Value,
}

#[cfg(test)]
#[path = "../../../tests/unit/external_consumption.rs"]
mod tests;
