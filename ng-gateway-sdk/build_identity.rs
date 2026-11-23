#[path = "build_environment.rs"]
mod build_environment;

use build_environment::EnvironmentNames;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs, io,
    path::{Path, PathBuf},
    process::Command,
};

type BuildResult<T> = Result<T, Box<dyn std::error::Error>>;

pub const TRACKED_ENV: &[&str] = &[
    "NG_GATEWAY_BUILD_CONTEXT",
    "NG_GATEWAY_BUILD_ROOT",
    "RUSTC",
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "RUSTFLAGS",
    "CARGO_ENCODED_RUSTFLAGS",
    "CARGO_BUILD_RUSTFLAGS",
    "CARGO_BUILD_TARGET",
    "CARGO_INCREMENTAL",
    "CARGO_PROFILE_DEV_LTO",
    "CARGO_PROFILE_DEV_PANIC",
    "CARGO_PROFILE_DEV_CODEGEN_UNITS",
    "CARGO_PROFILE_RELEASE_LTO",
    "CARGO_PROFILE_RELEASE_PANIC",
    "CARGO_PROFILE_RELEASE_CODEGEN_UNITS",
];

pub struct BuildIdentity {
    pub id: String,
    pub inputs: Vec<PathBuf>,
    /// Exact global names whose values participated in this cohort fingerprint.
    pub environment: Vec<String>,
}

/// Hash length-delimited, ordered inputs rather than ambiguous concatenated values.
pub fn fingerprint(inputs: &BTreeMap<String, Vec<u8>>) -> String {
    let mut hash = Sha256::new();
    hash.update(b"ng-gateway-plugin-boot\0");
    for (name, bytes) in inputs {
        hash.update((name.len() as u64).to_be_bytes());
        hash.update(name.as_bytes());
        hash.update((bytes.len() as u64).to_be_bytes());
        hash.update(bytes);
    }
    hex::encode(hash.finalize())
}

/// Derive one SDK identity shared by every consumer in a Cargo build.
///
/// The fingerprint rejects unrelated build inputs. It does not make Rust trait
/// objects a stable ABI; production host and plugins must be built together.
pub fn build_identity(manifest_dir: &Path) -> BuildResult<BuildIdentity> {
    let cargo = env::var("CARGO")?;
    let build_root = match env::var_os("NG_GATEWAY_BUILD_ROOT") {
        Some(root) => PathBuf::from(root),
        None => manifest_dir.to_path_buf(),
    };
    let mut command = Command::new(cargo);
    command.current_dir(&build_root).args([
        "metadata",
        "--format-version=1",
        "--locked",
        "--filter-platform",
        &env::var("TARGET")?,
    ]);
    let context = match env::var("NG_GATEWAY_BUILD_CONTEXT") {
        Ok(text) => serde_json::from_str::<Value>(&text)?,
        Err(env::VarError::NotPresent) => Value::Null,
        Err(error) => return Err(error.into()),
    };
    if !context.is_null() {
        let arguments = context
            .get("cargo_args")
            .and_then(Value::as_array)
            .ok_or("NG_GATEWAY_BUILD_CONTEXT must contain cargo_args")?;
        let mut arguments = arguments.iter();
        while let Some(argument) = arguments.next() {
            let argument = argument.as_str().ok_or("cargo_args must be strings")?;
            if matches!(argument, "--features" | "-F" | "--config") {
                let value = arguments
                    .next()
                    .and_then(Value::as_str)
                    .ok_or("missing Cargo option value")?;
                command.args([
                    if argument == "-F" {
                        "--features"
                    } else {
                        argument
                    },
                    value,
                ]);
            } else if argument.starts_with("--features=")
                || argument.starts_with("--config=")
                || matches!(
                    argument,
                    "--all-features" | "--no-default-features" | "--offline" | "--frozen"
                )
            {
                command.arg(argument);
            }
        }
    }
    let metadata = command.output()?;
    if !metadata.status.success() {
        return Err(format!(
            "Cannot derive plugin build identity from the locked workspace: {}. Build external plugins in the host workspace or set NG_GATEWAY_BUILD_ROOT to its build workspace.",
            String::from_utf8_lossy(&metadata.stderr)
        ).into());
    }
    let metadata: Value = serde_json::from_slice(&metadata.stdout)?;
    let root = PathBuf::from(
        metadata["workspace_root"]
            .as_str()
            .ok_or("Cargo metadata omitted workspace_root")?,
    );
    let mut fields = BTreeMap::new();
    let mut watched = BTreeSet::new();
    let mut environment = BTreeSet::new();
    let output = fs::canonicalize(env::var_os("OUT_DIR").ok_or("missing OUT_DIR")?)?;
    watch_directory(manifest_dir, &output, &mut watched)?;
    fields.insert("build-context".into(), serde_json::to_vec(&context)?);
    // An external plugin may point metadata discovery at a host workspace.
    // Always fingerprint the SDK actually being compiled, so that override
    // cannot accidentally substitute another SDK checkout's source identity.
    for relative in [
        "Cargo.toml",
        "build.rs",
        "build_identity.rs",
        "build_environment.rs",
        "boot-contract",
    ] {
        let path = manifest_dir.join(relative);
        collect_input(
            manifest_dir,
            &path,
            "compiled-sdk",
            &output,
            &mut fields,
            &mut watched,
        )?;
    }
    collect_sources(
        manifest_dir,
        &manifest_dir.join("src"),
        "compiled-sdk",
        &mut fields,
        &mut watched,
    )?;

    let rustc_path = env::var("RUSTC")?;
    let rustc = Command::new(&rustc_path).arg("-vV").output()?;
    if !rustc.status.success() {
        return Err("rustc -vV failed while deriving plugin build identity".into());
    }
    fields.insert("rustc".into(), rustc.stdout);
    watched.insert(PathBuf::from(rustc_path));
    for (key, value) in env::vars_os() {
        let Some(key) = key.to_str() else {
            continue;
        };
        if matches!(key, "TARGET" | "HOST" | "PROFILE" | "OPT_LEVEL" | "DEBUG")
            || key.starts_with("CARGO_CFG_")
            || key.starts_with("CARGO_FEATURE_")
            || key.starts_with("CARGO_PROFILE_")
            || key.starts_with("CARGO_TARGET_")
            || TRACKED_ENV.contains(&key)
        {
            // Workspace, compiler and output locations are not build semantics.
            if !matches!(key, "NG_GATEWAY_BUILD_ROOT" | "RUSTC" | "CARGO_TARGET_DIR") {
                println!("cargo:rerun-if-env-changed={key}");
                // The parsed, normalized JSON is already fingerprinted as
                // build-context. Key order and whitespace are not build inputs.
                if key != "NG_GATEWAY_BUILD_CONTEXT" {
                    let value = value
                        .into_string()
                        .map_err(|_| format!("Build environment input {key} is not Unicode"))?;
                    fields.insert(format!("env/{key}"), value.into_bytes());
                }
            }
        }
    }

    let inputs = metadata["metadata"]["ng-plugin-build"]["inputs"]
        .as_array()
        .ok_or("workspace.metadata.ng-plugin-build.inputs is required")?;
    if inputs.is_empty() {
        return Err("plugin build input roots must not be empty".into());
    }
    let mut input_roots = BTreeSet::new();
    for input in inputs {
        let relative = input
            .as_str()
            .ok_or("plugin build input root must be a string")?;
        let path = Path::new(relative);
        if path.as_os_str().is_empty()
            || path
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
            || !input_roots.insert(relative)
        {
            return Err("plugin build input roots must be distinct relative paths".into());
        }
        collect_input(
            &root,
            &root.join(path),
            "workspace",
            &output,
            &mut fields,
            &mut watched,
        )?;
    }
    if !input_roots.contains("Cargo.lock") || !input_roots.contains("Cargo.toml") {
        return Err("plugin build input roots must include Cargo.lock and Cargo.toml".into());
    }
    collect_environment(
        &metadata["metadata"]["ng-plugin-build"]["env"],
        &mut fields,
        &mut environment,
        &mut environment_value,
    )?;

    let packages = metadata["packages"]
        .as_array()
        .ok_or("Cargo metadata omitted packages")?;
    let mut package_names = BTreeMap::new();
    for package in packages {
        let id = package["id"].as_str().ok_or("package without id")?;
        let name = package["name"].as_str().ok_or("package without name")?;
        let version = package["version"]
            .as_str()
            .ok_or("package without version")?;
        let source = package["source"].as_str().unwrap_or("workspace");
        let identity = format!("{name}@{version}#{source}");
        package_names.insert(id, identity.clone());
        if package["source"].is_null() {
            let manifest = PathBuf::from(
                package["manifest_path"]
                    .as_str()
                    .ok_or("package without manifest")?,
            );
            let package_root = manifest.parent().ok_or("manifest without parent")?;
            watch_directory(package_root, &output, &mut watched)?;
            for relative in [
                "Cargo.toml",
                "build.rs",
                "build_environment.rs",
                "boot-contract",
            ] {
                let path = package_root.join(relative);
                match fs::symlink_metadata(&path) {
                    Ok(_) => collect_input(
                        package_root,
                        &path,
                        &identity,
                        &output,
                        &mut fields,
                        &mut watched,
                    )?,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
            collect_sources(
                package_root,
                &package_root.join("src"),
                &identity,
                &mut fields,
                &mut watched,
            )?;
            // Embedded schema/include graphs are runtime interpretation inputs,
            // even though their bytes live outside Rust's source directory.
            let assets = package_root.join("assets");
            collect_sources(package_root, &assets, &identity, &mut fields, &mut watched)?;
            if let Some(custom) = package["metadata"].get("ng-plugin-build") {
                CustomInputs {
                    root: package_root,
                    declaration: custom,
                    scope: &identity,
                    output: &output,
                }
                .collect(
                    &mut fields,
                    &mut watched,
                    &mut environment,
                    &mut environment_value,
                )?;
            }
        }
    }
    for node in metadata["resolve"]["nodes"]
        .as_array()
        .ok_or("Cargo metadata omitted resolved feature graph")?
    {
        let id = node["id"].as_str().ok_or("resolve node without id")?;
        let name = package_names.get(id).ok_or("unknown resolved package")?;
        fields.insert(
            format!("features/{name}"),
            serde_json::to_vec(&node["features"])?,
        );
    }
    Ok(BuildIdentity {
        id: fingerprint(&fields),
        inputs: watched.into_iter().collect(),
        environment: environment.into_iter().collect(),
    })
}

fn collect_sources(
    root: &Path,
    path: &Path,
    package: &str,
    fields: &mut BTreeMap<String, Vec<u8>>,
    watched: &mut BTreeSet<PathBuf>,
) -> BuildResult<()> {
    validate_input_path(root, path)?;
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(format!(
                "Plugin build input must not be a symlink: {}",
                path.display()
            )
            .into());
        }
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            return Err(format!("Plugin source root is not a directory: {}", path.display()).into())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    watched.insert(path.to_path_buf());
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            return Err(format!(
                "Plugin build input must not be a symlink: {}",
                path.display()
            )
            .into());
        }
        if kind.is_dir() {
            collect_sources(root, &path, package, fields, watched)?;
        } else if kind.is_file() {
            let relative = path
                .strip_prefix(root)?
                .to_string_lossy()
                .replace('\\', "/");
            fields.insert(format!("package/{package}/{relative}"), fs::read(&path)?);
            watched.insert(path);
        } else {
            return Err(format!(
                "Plugin build input must be a regular file or directory: {}",
                path.display()
            )
            .into());
        }
    }
    Ok(())
}

/// An existing parent detects new and removed optional files without watching absent paths.
fn watch_directory(path: &Path, output: &Path, watched: &mut BTreeSet<PathBuf>) -> BuildResult<()> {
    let canonical = fs::canonicalize(path)?;
    let output = fs::canonicalize(output)?;
    if output.starts_with(&canonical) {
        return Err(format!(
            "Cargo output must be outside plugin input root: {}",
            path.display()
        )
        .into());
    }
    watched.insert(path.to_path_buf());
    Ok(())
}

/// Declared workspace inputs are mandatory; absence cannot silently weaken the fingerprint.
fn collect_input(
    root: &Path,
    path: &Path,
    scope: &str,
    output: &Path,
    fields: &mut BTreeMap<String, Vec<u8>>,
    watched: &mut BTreeSet<PathBuf>,
) -> BuildResult<()> {
    validate_input_path(root, path)?;
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "Plugin build input must not be a symlink: {}",
            path.display()
        )
        .into());
    }
    if metadata.is_dir() {
        watch_directory(path, output, watched)?;
        collect_sources(root, path, scope, fields, watched)?;
    } else if metadata.is_file() {
        if fs::canonicalize(path)?.starts_with(fs::canonicalize(output)?) {
            return Err("Plugin build input must not be inside Cargo output".into());
        }
        let relative = path
            .strip_prefix(root)?
            .to_string_lossy()
            .replace('\\', "/");
        fields.insert(format!("package/{scope}/{relative}"), fs::read(path)?);
        watched.insert(path.to_path_buf());
    } else {
        return Err(format!(
            "Plugin build input is not a regular file or directory: {}",
            path.display()
        )
        .into());
    }
    Ok(())
}

/// Reject lexical escapes and every symlink below the declared original root before reading bytes.
fn validate_input_path(root: &Path, path: &Path) -> BuildResult<()> {
    let relative = path.strip_prefix(root)?;
    let mut current = root.to_path_buf();
    for part in relative.components() {
        if !matches!(part, std::path::Component::Normal(_)) {
            return Err("Plugin build input must stay inside its original root".into());
        }
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(format!(
                    "Plugin build input must not traverse a symlink: {}",
                    current.display()
                )
                .into());
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// Explicit global inputs preserve missing versus empty values without writing values to Cargo logs.
fn collect_environment(
    declaration: &Value,
    fields: &mut BTreeMap<String, Vec<u8>>,
    watched: &mut BTreeSet<String>,
    read: &mut dyn FnMut(&str) -> BuildResult<Option<String>>,
) -> BuildResult<()> {
    for name in EnvironmentNames::try_from(declaration)? {
        fields.insert(
            format!("custom-env/{name}"),
            serde_json::to_vec(&read(name)?)?,
        );
        watched.insert(name.to_owned());
    }
    Ok(())
}

/// Exact local build declarations are rooted in one package and one Cargo output boundary.
struct CustomInputs<'a> {
    root: &'a Path,
    declaration: &'a Value,
    scope: &'a str,
    output: &'a Path,
}

impl CustomInputs<'_> {
    /// Collect every custom root and environment name before the build identity is released.
    fn collect(
        self,
        fields: &mut BTreeMap<String, Vec<u8>>,
        watched: &mut BTreeSet<PathBuf>,
        environment: &mut BTreeSet<String>,
        read: &mut dyn FnMut(&str) -> BuildResult<Option<String>>,
    ) -> BuildResult<()> {
        let table = self
            .declaration
            .as_object()
            .ok_or("local ng-plugin-build must be a table")?;
        if table
            .keys()
            .any(|key| !matches!(key.as_str(), "inputs" | "env"))
        {
            return Err("local ng-plugin-build contains an unknown input declaration".into());
        }
        let declared = self.declaration["inputs"]
            .as_array()
            .ok_or("local ng-plugin-build.inputs must be an explicit array")?;
        let mut names = BTreeSet::new();
        for input in declared {
            let name = input
                .as_str()
                .ok_or("local build input must be a relative path")?;
            let relative = Path::new(name);
            if relative.as_os_str().is_empty()
                || relative
                    .components()
                    .any(|part| !matches!(part, std::path::Component::Normal(_)))
                || !names.insert(name)
            {
                return Err("local build inputs must be distinct relative paths".into());
            }
        }
        for name in names {
            collect_input(
                self.root,
                &self.root.join(name),
                self.scope,
                self.output,
                fields,
                watched,
            )?;
        }
        collect_environment(&self.declaration["env"], fields, environment, read)
    }
}

/// Non-Unicode process input cannot be silently normalized into a different build identity.
fn environment_value(name: &str) -> BuildResult<Option<String>> {
    match env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => {
            Err(format!("Build environment input {name} is not Unicode").into())
        }
    }
}

#[cfg(test)]
#[path = "tests/support/sdk_build_identity.rs"]
mod tests;
