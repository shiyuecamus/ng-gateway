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
        "build_support.rs",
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
                "build_support.rs",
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
mod tests {
    use super::*;

    /// Preserve domain framing and lowercase output across digest representation changes.
    #[test]
    fn fingerprint_matches_independent_utf8_binary_vector() {
        let fields = BTreeMap::from([
            ("binary".to_owned(), vec![0, 255, 10]),
            ("name".to_owned(), "Ω:source".as_bytes().to_vec()),
        ]);
        // Independently derived with Python hashlib and explicit eight-byte big-endian lengths.
        assert_eq!(
            fingerprint(&fields),
            "f218a0601a1f0c1e2219dc2b951d37000b6c53714109b933c0f8a2eda30e17be"
        );
    }

    /// Local package declarations gather arbitrary include roots and reject misspelled contracts.
    #[test]
    fn local_custom_inputs_bind_exact_files_environment_and_mandatory_paths() -> BuildResult<()> {
        let root = tempfile::tempdir()?;
        let output = tempfile::tempdir()?;
        fs::create_dir_all(root.path().join("native/include"))?;
        let header = root.path().join("native/include/custom.h");
        fs::write(&header, b"native-v1")?;
        let declaration =
            serde_json::json!({"inputs":["native/include"],"env":["EXACT_CUSTOM_CC"]});
        let collect = |declaration: &Value, value: Option<String>| {
            let mut fields = BTreeMap::new();
            let mut watched = BTreeSet::new();
            let mut environment = BTreeSet::new();
            CustomInputs {
                root: root.path(),
                declaration,
                scope: "local-fixture",
                output: output.path(),
            }
            .collect(&mut fields, &mut watched, &mut environment, &mut |_| {
                Ok(value.clone())
            })?;
            Ok::<_, Box<dyn std::error::Error>>((fields, watched, environment))
        };
        let (first, watched, environment) = collect(&declaration, None)?;
        assert!(watched.contains(&header) && watched.contains(&root.path().join("native/include")));
        assert!(environment.contains("EXACT_CUSTOM_CC"));
        let (changed_environment, _, _) = collect(&declaration, Some("different-compiler".into()))?;
        assert_ne!(fingerprint(&first), fingerprint(&changed_environment));
        fs::write(&header, b"native-v2")?;
        assert_ne!(
            fingerprint(&first),
            fingerprint(&collect(&declaration, None)?.0)
        );
        for invalid in [
            serde_json::json!({"inputs":["missing"],"env":[]}),
            serde_json::json!({"inputs":[],"env":[],"environ":[]}),
            serde_json::json!({"inputs":[]}),
            serde_json::json!({"inputs":["native/include","native/include"],"env":[]}),
            serde_json::json!({"inputs":["../escape"],"env":[]}),
        ] {
            assert!(collect(&invalid, None).is_err());
        }
        fs::remove_file(&header)?;
        assert_ne!(
            fingerprint(&first),
            fingerprint(&collect(&declaration, None)?.0)
        );
        Ok(())
    }

    /// Global input absence, empty content and changed values each produce a distinct cohort.
    #[test]
    fn declared_environment_preserves_absence_and_order_without_logging_values() -> BuildResult<()>
    {
        let declarations = serde_json::json!(["CUSTOM_NATIVE_FLAGS", "CC"]);
        let mut rows = Vec::new();
        for value in [None, Some(String::new()), Some("-DCHANGED=1".into())] {
            let mut fields = BTreeMap::new();
            let mut watched = BTreeSet::new();
            collect_environment(&declarations, &mut fields, &mut watched, &mut |_| {
                Ok(value.clone())
            })?;
            assert_eq!(
                watched,
                BTreeSet::from(["CC".to_owned(), "CUSTOM_NATIVE_FLAGS".to_owned()])
            );
            let mut reordered = BTreeMap::new();
            collect_environment(
                &serde_json::json!(["CC", "CUSTOM_NATIVE_FLAGS"]),
                &mut reordered,
                &mut BTreeSet::new(),
                &mut |_| Ok(value.clone()),
            )?;
            assert_eq!(fields, reordered);
            rows.push(fingerprint(&fields));
        }
        assert_ne!(rows[0], rows[1]);
        assert_ne!(rows[1], rows[2]);
        for declaration in [
            Value::Null,
            serde_json::json!(["CC", "CC"]),
            serde_json::json!(["OUT_DIR"]),
            serde_json::json!(["CARGO_FEATURE_FAKE"]),
            serde_json::json!(["DEP_FAKE"]),
            serde_json::json!(["BAD\nNAME"]),
            serde_json::json!(["1BAD"]),
        ] {
            let mut fields = BTreeMap::new();
            let mut watched = BTreeSet::new();
            let result =
                collect_environment(&declaration, &mut fields, &mut watched, &mut |_| Ok(None));
            assert!(result.is_err());
            assert!(fields.is_empty() && watched.is_empty());
        }
        Ok(())
    }

    /// Neither parent symlinks nor lexical escapes may hide external native inputs.
    #[cfg(unix)]
    #[test]
    fn declared_input_parent_symlinks_escapes_and_output_files_fail_before_read() -> BuildResult<()>
    {
        let root = tempfile::tempdir()?;
        let external = tempfile::tempdir()?;
        let output = tempfile::tempdir()?;
        fs::write(external.path().join("header.h"), b"outside")?;
        std::os::unix::fs::symlink(external.path(), root.path().join("native"))?;
        for path in [
            root.path().join("native/header.h"),
            root.path().join("../header.h"),
        ] {
            let mut fields = BTreeMap::new();
            let mut watched = BTreeSet::new();
            assert!(collect_input(
                root.path(),
                &path,
                "fixture",
                output.path(),
                &mut fields,
                &mut watched
            )
            .is_err());
            assert!(fields.is_empty() && watched.is_empty());
        }
        let output_file = output.path().join("generated.h");
        fs::write(&output_file, b"output")?;
        let mut fields = BTreeMap::new();
        let mut watched = BTreeSet::new();
        assert!(collect_input(
            output.path(),
            &output_file,
            "fixture",
            output.path(),
            &mut fields,
            &mut watched
        )
        .is_err());
        assert!(fields.is_empty() && watched.is_empty());
        fs::create_dir(root.path().join("ordinary"))?;
        let input = root.path().join("ordinary/header.h");
        fs::write(&input, b"native-original")?;
        collect_input(
            root.path(),
            &input,
            "fixture",
            output.path(),
            &mut fields,
            &mut watched,
        )?;
        let initial = fingerprint(&fields);
        fs::write(&input, b"native-change")?;
        let mut changed = BTreeMap::new();
        collect_input(
            root.path(),
            &input,
            "fixture",
            output.path(),
            &mut changed,
            &mut watched,
        )?;
        assert_ne!(initial, fingerprint(&changed));
        assert!(watched.contains(&input));
        Ok(())
    }

    #[test]
    fn identity_is_order_independent_but_distinguishes_build_conditions() {
        let baseline = BTreeMap::from([
            ("source/sdk".to_owned(), b"source-v1".to_vec()),
            ("lock".to_owned(), b"lock-v1".to_vec()),
            ("rustc".to_owned(), b"rustc-v1".to_vec()),
            ("target".to_owned(), b"aarch64-linux".to_vec()),
            ("features/serde".to_owned(), b"derive,rc".to_vec()),
            ("flags".to_owned(), b"panic=unwind".to_vec()),
        ]);
        let original = fingerprint(&baseline);
        let reordered = baseline
            .iter()
            .rev()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        assert_eq!(original, fingerprint(&reordered));
        for key in baseline.keys() {
            let mut changed = baseline.clone();
            changed.insert(key.clone(), b"different".to_vec());
            assert_ne!(original, fingerprint(&changed), "identity ignored {key}");
        }
    }

    #[test]
    fn embedded_include_graph_changes_are_hashed_and_watched() -> BuildResult<()> {
        let directory = tempfile::tempdir()?;
        let assets = directory.path().join("assets/nsd/2017B5");
        fs::create_dir_all(&assets)?;
        let schema = assets.join("NSD.xsd");
        let include = assets.join("IECCopyright.xsd");
        fs::write(&schema, b"schema-v1")?;
        fs::write(&include, b"include-v1")?;
        let mut baseline = BTreeMap::new();
        let mut watched = BTreeSet::new();
        collect_sources(
            directory.path(),
            &directory.path().join("assets"),
            "protocol",
            &mut baseline,
            &mut watched,
        )?;
        assert!(watched.contains(&schema) && watched.contains(&include));
        let initial = fingerprint(&baseline);
        fs::write(&include, b"include-v2")?;
        let mut changed = BTreeMap::new();
        collect_sources(
            directory.path(),
            &directory.path().join("assets"),
            "protocol",
            &mut changed,
            &mut watched,
        )?;
        assert_ne!(fingerprint(&changed), initial);
        fs::remove_file(&include)?;
        changed.clear();
        collect_sources(
            directory.path(),
            &directory.path().join("assets"),
            "protocol",
            &mut changed,
            &mut watched,
        )?;
        assert_ne!(fingerprint(&changed), initial);
        assert!(!changed.contains_key("package/protocol/assets/nsd/2017B5/IECCopyright.xsd"));
        Ok(())
    }

    #[test]
    fn absent_optional_roots_are_covered_by_existing_parent_and_never_emitted() -> BuildResult<()> {
        let directory = tempfile::tempdir()?;
        let output = tempfile::tempdir()?;
        let mut fields = BTreeMap::new();
        let mut watched = BTreeSet::new();
        watch_directory(directory.path(), output.path(), &mut watched)?;
        let assets = directory.path().join("assets");
        collect_sources(
            directory.path(),
            &assets,
            "package",
            &mut fields,
            &mut watched,
        )?;
        assert_eq!(watched, BTreeSet::from([directory.path().to_path_buf()]));
        let absent = fingerprint(&fields);
        fs::create_dir(&assets)?;
        fs::write(assets.join("schema.xsd"), b"original")?;
        collect_sources(
            directory.path(),
            &assets,
            "package",
            &mut fields,
            &mut watched,
        )?;
        assert_ne!(absent, fingerprint(&fields));
        fs::remove_dir_all(&assets)?;
        fields.clear();
        watched.clear();
        watch_directory(directory.path(), output.path(), &mut watched)?;
        collect_sources(
            directory.path(),
            &assets,
            "package",
            &mut fields,
            &mut watched,
        )?;
        assert_eq!(absent, fingerprint(&fields));
        assert!(watched.iter().all(|path| path.exists()));
        Ok(())
    }

    #[test]
    fn output_roots_and_missing_mandatory_inputs_fail_closed() -> BuildResult<()> {
        let directory = tempfile::tempdir()?;
        let output = directory.path().join("target/build/output");
        fs::create_dir_all(&output)?;
        let mut watched = BTreeSet::new();
        let error = watch_directory(directory.path(), &output, &mut watched)
            .err()
            .ok_or("output-containing root was accepted")?;
        assert!(error.to_string().contains("Cargo output must be outside"));
        assert!(watched.is_empty());
        let mut fields = BTreeMap::new();
        let result = collect_input(
            directory.path(),
            &directory.path().join("missing"),
            "workspace",
            &output,
            &mut fields,
            &mut watched,
        );
        assert!(result.is_err());
        assert!(fields.is_empty() && watched.is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_optional_roots_and_direct_inputs_are_rejected() -> BuildResult<()> {
        let directory = tempfile::tempdir()?;
        let external = tempfile::tempdir()?;
        let output = tempfile::tempdir()?;
        let mut watched = BTreeSet::new();
        let mut fields = BTreeMap::new();
        fs::write(external.path().join("schema.xsd"), b"schema")?;
        let assets = directory.path().join("assets");
        std::os::unix::fs::symlink(external.path(), &assets)?;
        assert!(collect_sources(
            directory.path(),
            &assets,
            "package",
            &mut fields,
            &mut watched
        )
        .is_err());
        let support = directory.path().join("build_support.rs");
        std::os::unix::fs::symlink(external.path().join("schema.xsd"), &support)?;
        assert!(collect_input(
            directory.path(),
            &support,
            "package",
            output.path(),
            &mut fields,
            &mut watched
        )
        .is_err());
        assert!(fields.is_empty() && watched.is_empty());
        Ok(())
    }
}
