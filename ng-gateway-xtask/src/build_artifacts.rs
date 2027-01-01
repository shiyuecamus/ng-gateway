//! Authenticate one complete Cargo build after its process and event stream terminate.

use crate::{
    build_inputs::BuildInputs, package::version::GatewayVersion, sdk::contract::SdkVersion,
    verify::evidence::decode,
};
use anyhow::{bail, ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
#[cfg(unix)]
use cap_std::fs::OpenOptionsExt;
use cap_std::{
    ambient_authority,
    fs::{Dir, File, OpenOptions},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    array,
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs::File as FsFile,
    io::{BufRead, BufReader, Read, Seek, Write},
    path::{Component, Path, PathBuf},
    process::{Child, Command, Stdio},
};

/// Exact payload selected from the successful invocation, without directory discovery.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ArtifactReceipt {
    /// Single filename relative to the gateway output directory.
    pub(super) filename: String,
    /// SHA-256 of the completed artifact.
    pub(super) sha256: String,
}

impl ArtifactReceipt {
    /// Capture a completed artifact and keep the opened image for publication.
    pub(super) fn capture(dir: &Dir, name: &OsStr) -> AnyhowResult<(Self, File)> {
        let filename = name
            .to_str()
            .context("Invalid artifact filename")?
            .to_owned();
        let mut file = open_regular(dir, name, &read_options())?;
        let sha256 = checksum(&mut file, None, None)?;
        Ok((Self { filename, sha256 }, file))
    }

    /// Copy the same opened image, checking for a write after capture.
    pub(super) fn copy(
        &self,
        mut file: File,
        destination: &mut FsFile,
        build_id: Option<&str>,
    ) -> AnyhowResult<()> {
        file.rewind()?;
        if checksum(&mut file, Some(destination), build_id)? != self.sha256 {
            bail!(
                "Captured build artifact changed before publication: {}",
                self.filename
            );
        }
        Ok(())
    }
}

/// The release checkout and SDK contract name complete Git SHA-1 object IDs.
pub(super) fn is_git_commit(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Match Cargo's lowercase SHA-256 text representation.
pub(super) fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Open a file name without following aliases or blocking on a substituted FIFO.
pub(super) fn read_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    options
}

/// Check the opened descriptor rather than a path-based file type observation.
pub(super) fn open_regular(
    dir: &Dir,
    name: impl AsRef<Path>,
    options: &OpenOptions,
) -> AnyhowResult<File> {
    let name = name.as_ref();
    let file = dir
        .open_with(name, options)
        .with_context(|| format!("Cannot open build file {}", name.display()))?;
    if !file.metadata()?.is_file() {
        bail!("Not a regular build file: {}", name.display());
    }
    Ok(file)
}

/// Development-only inputs, diagnostics and retired runner names that cannot
/// occur in a published Host, driver or plugin. Package and cohort verification
/// share the same streaming check, including partial reads.
const PRIVATE_IMAGE_MARKERS: &[&str] = &[
    "NG_MEASURE_",
    "NG_GATEWAY_MAPPING_DELIVERY_TRACE",
    "NG_GATEWAY_OBSERVATION_STATUS",
    "NG_GATEWAY_IMAGE_OBSERVATION_VALID",
    "NG_GATEWAY_ISOLATED_ABORT_TRIGGER",
    "NG_GATEWAY_TEST_LOCK_TARGET",
    "NG_GATEWAY_TEST_LOCK_BUSY",
    "NG_MONITOR_RETIRED",
    "NGRCB002",
    "NGCOM001",
    "NGOUT003",
    "UA_CHUNK ",
    "UA_SCAN ",
    "audit_probe ",
    "globalThis.gapState",
    "globalThis.longMonitor",
    "globalThis.finishGap",
    "ng_measurement",
    "ng_abort_test",
    "Auth.policy.load",
    "Auth.session.gate-lock",
    "Auth.session.validate",
    "Auth.session.entries-and-release",
    "Core.permission",
    "Core.reserve",
    "Core.reply-channel",
    "Core.registry-lock",
    "Core.registry-spawn-and-release",
    "ALLOCATION_LABELS",
    "NG_COLD64_NULL_ORDINAL",
    "allocation_observation.rs",
    "ng-lifecycle-fault-compiler",
    "ng-mms-receipt-compiler",
    "controlled Release panic after readiness",
    "abort_after_ready",
    "monitor_pause.rs",
    "CommitPause",
    "MetadataCounts",
    "NG__GENERAL__ENGINEERING__VALIDATOR_PATH",
    "libxml2.",
    "xmllint",
];

/// Stream an image through the digest and the optional private publication file.
pub(crate) fn checksum(
    file: &mut impl Read,
    mut destination: Option<&mut FsFile>,
    build_id: Option<&str>,
) -> AnyhowResult<String> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut embedded = build_id.is_none();
    let binding = build_id.unwrap_or_default().as_bytes();
    // Index by the actual initial byte, so adding a marker never depends
    // on also updating a separate character filter.
    let mut markers: [Vec<&[u8]>; 256] = array::from_fn(|_| Vec::new());
    let mut longest = binding.len();
    for marker in PRIVATE_IMAGE_MARKERS {
        let needle = marker.as_bytes();
        let first = needle.first().context("Empty private image marker")?;
        markers[usize::from(*first)].push(needle);
        longest = longest.max(needle.len());
    }
    let overlap = longest.saturating_sub(1);
    let mut tail = 0;
    loop {
        let count = file.read(&mut buffer[tail..])?;
        if count == 0 {
            break;
        }
        let end = tail + count;
        let window = &buffer[..end];
        for (start, byte) in window.iter().enumerate() {
            if !embedded && window[start..].starts_with(binding) {
                embedded = true;
            }
            let candidates = &markers[usize::from(*byte)];
            if !candidates.is_empty()
                && candidates
                    .iter()
                    .any(|marker| window[start..].starts_with(marker))
            {
                bail!("The selected image contains internal measurement or fault injection code");
            }
        }
        hasher.update(&buffer[tail..end]);
        if let Some(output) = destination.as_deref_mut() {
            output.write_all(&buffer[tail..end])?;
        }
        tail = end.min(overlap);
        buffer.copy_within(end - tail..end, 0);
    }
    if !embedded {
        bail!("Selected image does not contain this SDK build identity");
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Build inputs needed only when a release explicitly hands its object to a packager.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PackageInputs {
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) target: Option<String>,
    pub(super) packages: Vec<String>,
    pub(super) ui_tree: String,
    pub(super) ui_embedded: bool,
    pub(super) cargo_lock_sha256: String,
    pub(super) gateway_version: GatewayVersion,
    pub(super) sdk_version: SdkVersion,
}

/// Existing shared SDK manifest format for host and module payloads.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BuildManifest {
    /// One SDK identity emitted by this exact Cargo invocation.
    pub(super) build_id: String,
    /// Completed and verified host/module images.
    pub(super) artifacts: Vec<ArtifactReceipt>,
    /// General development builds cannot supply a package without an explicit handoff.
    pub(super) package: Option<PackageInputs>,
}

impl BuildManifest {
    /// One fixed publication name belongs to the authenticated cohort manifest.
    pub(super) const FILENAME: &str = "ng-plugin-build-manifest.json";

    /// Return the selected gateway executable, including its platform suffix.
    pub(super) fn host_filename(&self) -> AnyhowResult<&str> {
        let mut hosts = self
            .artifacts
            .iter()
            .map(|artifact| artifact.filename.as_str())
            .filter(|name| matches!(*name, "ng-gateway-bin" | "ng-gateway-bin.exe"));
        let host = hosts
            .next()
            .context("Shared build manifest has no gateway host binary")?;
        if hosts.next().is_some() {
            bail!("Shared build manifest has multiple gateway host binaries");
        }
        Ok(host)
    }

    /// Validate identity and keys before any manifest-supplied file names are opened.
    pub(super) fn validate(&self) -> AnyhowResult<()> {
        if !is_sha256(&self.build_id) {
            bail!("Invalid SDK identity in shared build manifest");
        }
        self.host_filename()?;
        let mut names = BTreeSet::new();
        for artifact in &self.artifacts {
            let mut parts = Path::new(&artifact.filename).components();
            if !matches!((parts.next(), parts.next()), (Some(Component::Normal(name)), None) if name == artifact.filename.as_str())
                || artifact.filename == Self::FILENAME
                || !names.insert(&artifact.filename)
                || !is_sha256(&artifact.sha256)
            {
                bail!("Invalid or duplicate artifact in shared build manifest");
            }
        }
        Ok(())
    }

    /// Verify payload bytes against the already checked manifest.
    pub(super) fn verify_payloads(&self, directory: &Dir) -> AnyhowResult<()> {
        for artifact in &self.artifacts {
            let mut file = open_regular(directory, &artifact.filename, &read_options())?;
            if checksum(
                &mut file,
                None,
                self.package.as_ref().map(|_| self.build_id.as_str()),
            )? != artifact.sha256
            {
                bail!("Artifact {} differs from the shared build manifest; rebuild the complete cohort", artifact.filename);
            }
        }
        Ok(())
    }
}

/// Successful build output whose images are all from the same selected invocation.
pub(super) struct BuildOutput {
    /// Authenticated shared SDK manifest.
    pub(super) manifest: BuildManifest,
    /// Canonical host directory containing every receipted payload.
    pub(super) directory: PathBuf,
    /// Open Cargo image descriptors in the same order as the manifest.
    pub(super) images: Vec<File>,
    /// Actual host feature selected by the compiler, independent of CLI intent.
    pub(super) embedded_ui: bool,
}

impl BuildOutput {
    /// Drain all events and reap Cargo before opening or certifying artifact payloads.
    pub(super) fn run(
        command: &mut Command,
        inputs: &BuildInputs,
        packages: &[String],
        cross: bool,
    ) -> AnyhowResult<Self> {
        let mut expected = BTreeMap::new();
        for name in packages {
            let id = inputs.package_ids.get(name).with_context(|| {
                format!("Selected build package is absent from Cargo metadata: {name}")
            })?;
            if expected
                .insert(id.clone(), name == "ng-gateway-bin")
                .is_some()
            {
                bail!("Duplicate selected build package {name}");
            }
        }
        let mut process = BuildProcess(
            command
                .stdout(Stdio::piped())
                .spawn()
                .context("Failed to execute Cargo build")?,
        );
        let stdout = process
            .0
            .stdout
            .take()
            .context("Cargo stdout was not piped")?;
        let mut events = BuildEvents::default();
        let mut first_error = None;
        for line in BufReader::new(stdout).lines() {
            let line = match line {
                Ok(line) => line,
                Err(error) => {
                    first_error.get_or_insert_with(|| AnyhowError::from(error));
                    if let Err(error) = process.0.kill() {
                        eprintln!("Failed to stop unreadable Cargo process: {error}");
                    }
                    break;
                }
            };
            if !line.trim_start().starts_with('{') {
                println!("{line}");
                continue;
            }
            let message: Value = match decode(line.as_bytes()) {
                Ok(message) => message,
                Err(error) => {
                    first_error.get_or_insert(error.context("Malformed Cargo build event"));
                    continue;
                }
            };
            if let Err(error) = events.observe(&message, &expected) {
                // A receipt error must not close Cross stdout while native compilation is alive.
                first_error.get_or_insert(error);
            }
        }
        let status = match process.0.wait() {
            Ok(status) => status,
            Err(error) => {
                return Err(first_error.unwrap_or_else(|| error.into()))
                    .context("Failed to reap Cargo build")
            }
        };
        if let Some(error) = first_error {
            return Err(error).with_context(|| {
                format!("Cargo event stream failed; process exited with {status}")
            });
        }
        if !status.success() {
            bail!("Cargo build failed with {status}");
        }
        events.complete(inputs, &expected, cross)
    }
}

/// An unrelated build script may not substitute an SDK identity, even with the same bytes.
pub(crate) fn sdk_build_id(script: &Value) -> AnyhowResult<Option<&str>> {
    sdk_environment(script, "NG_SDK_BUILD_ID")
}

fn sdk_environment<'a>(script: &'a Value, key: &str) -> AnyhowResult<Option<&'a str>> {
    let mut selected = None;
    for entry in script["env"]
        .as_array()
        .context("Missing SDK build environment")?
    {
        let [name, value] = entry
            .as_array()
            .context("Invalid Cargo environment pair")?
            .as_slice()
        else {
            bail!("Invalid Cargo environment pair")
        };
        if name == key {
            let value = value
                .as_str()
                .filter(|s| is_sha256(s))
                .context("Invalid SDK build identity output")?;
            ensure!(
                selected.replace(value).is_none(),
                "Repeated SDK build identity"
            );
        }
    }
    Ok(selected)
}

/// Parsed event state retains provenance only; payload reads happen after the real exit.
#[derive(Default)]
struct BuildEvents {
    sdk: Option<(String, String, String)>,
    units: BTreeMap<String, BTreeSet<Vec<String>>>,
    paths: BTreeMap<String, PathBuf>,
    finished: Option<bool>,
    embedded_ui: bool,
}

impl BuildEvents {
    /// Bind host and cdylib events to the exact selected Cargo package identities.
    fn observe(&mut self, message: &Value, expected: &BTreeMap<String, bool>) -> AnyhowResult<()> {
        let reason = message["reason"].as_str();
        // Cargo may hand stdout to libtest or a program after its build prefix.
        // Such output cannot contribute more build evidence.
        if self.finished.is_some() {
            ensure!(
                !matches!(
                    reason,
                    Some(
                        "build-finished"
                            | "compiler-artifact"
                            | "compiler-message"
                            | "build-script-executed"
                    )
                ),
                "Cargo evidence after build-finished"
            );
            return Ok(());
        }
        match reason {
            Some("build-script-executed") => {
                let graph = sdk_environment(message, "NG_SDK_PRODUCT_GRAPH_SHA256")?;
                let identity = sdk_build_id(message)?;
                ensure!(
                    identity.is_some() == graph.is_some(),
                    "Incomplete SDK selection evidence"
                );
                if let (Some(id), Some(selection)) = (identity, graph) {
                    let package = message["package_id"]
                        .as_str()
                        .context("Missing SDK build script owner")?;
                    ensure!(
                        self.sdk
                            .replace((package.into(), id.into(), selection.into()))
                            .is_none(),
                        "Repeated SDK build script"
                    );
                }
            }
            Some("compiler-artifact") => {
                let id = message["package_id"]
                    .as_str()
                    .context("Missing Cargo unit identity")?;
                let mut features = Vec::<String>::deserialize(&message["features"])?;
                features.sort_unstable();
                ensure!(
                    !features.windows(2).any(|pair| pair[0] == pair[1]),
                    "Duplicate compiled feature"
                );
                self.units
                    .entry(id.to_owned())
                    .or_default()
                    .insert(features);
                let Some(host) = expected.get(id) else {
                    return Ok(());
                };
                let path = if *host {
                    if message["target"]["name"].as_str() != Some("ng-gateway-bin") {
                        return Ok(());
                    }
                    self.embedded_ui = message["features"]
                        .as_array()
                        .is_some_and(|values| values.iter().any(|value| value == "ui-embedded"));
                    PathBuf::from(
                        message["executable"]
                            .as_str()
                            .context("Cargo omitted selected gateway executable")?,
                    )
                } else {
                    if !message["target"]["crate_types"]
                        .as_array()
                        .is_some_and(|types| {
                            types.iter().any(|kind| kind.as_str() == Some("cdylib"))
                        })
                    {
                        return Ok(());
                    }
                    let files = message["filenames"]
                        .as_array()
                        .context("Cargo omitted selected module filenames")?;
                    let mut libraries = files
                        .iter()
                        .filter_map(Value::as_str)
                        .map(Path::new)
                        .filter(|path| {
                            matches!(
                                path.extension().and_then(|ext| ext.to_str()),
                                Some("so" | "dylib" | "dll")
                            )
                        });
                    let library = libraries
                        .next()
                        .context("Cargo omitted selected module image")?;
                    if libraries.next().is_some() {
                        bail!("Cargo reported multiple images for selected package {id}");
                    }
                    library.to_path_buf()
                };
                if let Some(previous) = self.paths.insert(id.to_owned(), path.clone()) {
                    if previous != path {
                        bail!("Cargo reported conflicting images for selected package {id}");
                    }
                }
            }
            Some("compiler-message") => {
                if let Some(rendered) = message["message"]["rendered"].as_str() {
                    eprint!("{rendered}");
                }
            }
            Some("build-finished") => {
                let success = message["success"]
                    .as_bool()
                    .context("Invalid Cargo build-finished event")?;
                self.finished = Some(success);
            }
            _ => {}
        }
        Ok(())
    }

    /// Certify the complete selected package set and exactly one SDK identity.
    fn complete(
        self,
        inputs: &BuildInputs,
        expected: &BTreeMap<String, bool>,
        cross: bool,
    ) -> AnyhowResult<BuildOutput> {
        if self.finished != Some(true) {
            bail!("Cargo omitted a successful build-finished event");
        }
        let (script, build_id, graph) = self.sdk.context("Missing SDK build identity")?;
        ensure!(
            inputs.package_ids.get("ng-gateway-sdk") == Some(&script),
            "Wrong SDK build script owner"
        );
        ensure!(
            self.units.contains_key(&script)
                && hex::encode(Sha256::digest(serde_json::to_vec(&self.units)?)) == graph,
            "Compiled dependency graph differs from the selected product graph"
        );
        if !self.paths.keys().eq(expected.keys()) {
            bail!("Cargo did not report every selected host/module image");
        }
        let mut paths = BTreeMap::new();
        let mut directory = None;
        for (id, reported) in self.paths {
            let path = inputs.resolve_artifact(&reported, cross)?;
            if expected.get(&id) == Some(&true) {
                directory = path.parent().map(Path::to_path_buf);
            }
            paths.insert(id, path);
        }
        let directory = directory.context("Cargo did not report the selected gateway directory")?;
        let outputs = Dir::open_ambient_dir(&directory, ambient_authority())?;
        let mut artifacts = BTreeMap::new();
        for path in paths.into_values() {
            if path.parent() != Some(directory.as_path()) {
                bail!("Selected build images use different output directories");
            }
            let name = path
                .file_name()
                .context("Missing Cargo artifact filename")?;
            let (receipt, image) = ArtifactReceipt::capture(&outputs, name)
                .with_context(|| format!("Cannot capture build artifact {}", path.display()))?;
            if artifacts
                .insert(receipt.filename.clone(), (receipt, image))
                .is_some()
            {
                bail!("Selected build images have duplicate filenames");
            }
        }
        let (artifacts, images) = artifacts.into_values().unzip();
        let manifest = BuildManifest {
            package: None,
            build_id,
            artifacts,
        };
        manifest.validate()?;
        Ok(BuildOutput {
            embedded_ui: self.embedded_ui,
            manifest,
            directory,
            images,
        })
    }
}

/// Last-resort ownership guard for Cargo after a pipe or process failure.
struct BuildProcess(Child);

impl Drop for BuildProcess {
    fn drop(&mut self) {
        match self.0.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(error) => eprintln!("Failed to inspect build process during cleanup: {error}"),
        }
        if let Err(error) = self.0.kill() {
            eprintln!("Failed to stop build process during cleanup: {error}");
        }
        if let Err(error) = self.0.wait() {
            eprintln!("Failed to reap build process during cleanup: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_cohort::{BuildPublication, CohortKind, PublishedBuild};
    use anyhow::Result as AnyhowResult;
    use std::{
        env, fs,
        io::Result as StdResult,
        os::unix::fs as unix_fs,
        process,
        sync::atomic::{AtomicU64, Ordering},
    };
    #[cfg(unix)]
    use std::{os::unix::fs::PermissionsExt, result::Result as GenericResult};

    static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

    /// Isolated artifact files and exact selected package identities for event regressions.
    struct Fixture {
        inputs: BuildInputs,
        expected: BTreeMap<String, bool>,
    }

    #[test]
    fn refuse_instrumented_images_across_read_boundaries() -> AnyhowResult<()> {
        let root = tempfile::tempdir()?;
        let directory = Dir::open_ambient_dir(root.path(), ambient_authority())?;
        let name = OsStr::new("ng-gateway-bin");
        let mut bytes = vec![0; 1024 * 1024 - 3];
        bytes.extend_from_slice(b"NG_GATEWAY_OBSERVATION_STATUS");
        fs::write(root.path().join(name), &bytes)?;
        assert!(ArtifactReceipt::capture(&directory, name).is_err());
        bytes.truncate(1024 * 1024 - 3);
        bytes.extend_from_slice(b"NG_GATEWAY_REGULAR_OBSERVATION");
        fs::write(root.path().join(name), &bytes)?;
        let (receipt, _) = ArtifactReceipt::capture(&directory, name)?;
        assert_eq!(receipt.sha256, hex::encode(Sha256::digest(&bytes)));
        Ok(())
    }

    /// An artifact can have a valid SHA but belong to another SDK build.
    #[test]
    fn packaging_checks_the_embedded_id_across_read_boundaries() -> AnyhowResult<()> {
        let root = tempfile::tempdir()?;
        let directory = Dir::open_ambient_dir(root.path(), ambient_authority())?;
        let name = OsStr::new("ng-gateway-bin");
        let id = "7".repeat(64);
        let mut bytes = vec![0; 1024 * 1024 - 21];
        bytes.extend_from_slice(id.as_bytes());
        fs::write(root.path().join(name), &bytes)?;
        for (identity, expected) in [(id, true), ("8".repeat(64), false)] {
            let (receipt, image) = ArtifactReceipt::capture(&directory, name)?;
            let mut copy = tempfile::tempfile()?;
            let result = receipt.copy(image, &mut copy, Some(&identity));
            if expected {
                result?;
            } else {
                assert!(result.unwrap_err().to_string().contains("build identity"));
            }
        }
        Ok(())
    }

    impl Fixture {
        /// Create one owned target without changing process-wide Cargo environment.
        fn create() -> AnyhowResult<Self> {
            let root = env::temp_dir().join(format!(
                "ng-xtask-build-events-{}-{}",
                process::id(),
                NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root)?;
            fs::create_dir_all(root.join("aarch64-unknown-linux-gnu/release"))?;
            Ok(Self {
                inputs: BuildInputs {
                    target_directory: root.canonicalize()?,
                    package_ids: BTreeMap::from([
                        ("ng-gateway-bin".to_owned(), "host-id".to_owned()),
                        ("ng-driver-test".to_owned(), "module-id".to_owned()),
                        ("ng-gateway-sdk".to_owned(), "sdk-id".to_owned()),
                    ]),
                },
                expected: BTreeMap::from([
                    ("host-id".to_owned(), true),
                    ("module-id".to_owned(), false),
                ]),
            })
        }

        /// The real shared output directory, distinct from the container's /target mount.
        fn directory(&self) -> PathBuf {
            self.inputs
                .target_directory
                .join("aarch64-unknown-linux-gnu/release")
        }

        /// Write current payloads; stale unrelated files must never enter the receipt.
        fn write_images(&self) -> AnyhowResult<()> {
            for name in [
                "ng-gateway-bin",
                "libng_driver_test.so",
                "libng_driver_stale.so",
            ] {
                fs::write(self.directory().join(name), format!("current {name}"))?;
            }
            Ok(())
        }

        /// Emit genuine Cargo-shaped provenance, SDK identity and completion events.
        fn messages(&self, cross: bool) -> Vec<Value> {
            let directory = if cross {
                PathBuf::from("/target/aarch64-unknown-linux-gnu/release")
            } else {
                self.directory()
            };
            vec![
                // SHA-256 of the independent three-unit fixture, each with no enabled features.
                serde_json::json!({"reason":"build-script-executed","package_id":"sdk-id","env":[
                    ["NG_SDK_BUILD_ID","a".repeat(64)],
                    ["NG_SDK_PRODUCT_GRAPH_SHA256","528baaaf9251a9a2c62ff2e679a8bc28a5f6cdb3b470baa76e3294d0ad9bd17b"]
                ]}),
                serde_json::json!({"reason":"compiler-artifact","package_id":"host-id","features":[],
                    "target":{"name":"ng-gateway-bin","crate_types":["bin"]},
                    "executable":directory.join("ng-gateway-bin"),"filenames":[]}),
                serde_json::json!({"reason":"compiler-artifact","package_id":"module-id","features":[],
                    "target":{"name":"ng_driver_test","crate_types":["cdylib","rlib"]},
                    "executable":null,"filenames":[directory.join("libng_driver_test.so"),directory.join("libng_driver_test.rlib")]}),
                serde_json::json!({"reason":"compiler-artifact","package_id":"sdk-id","features":[],
                    "target":{"name":"ng_gateway_sdk","crate_types":["lib"]}}),
                serde_json::json!({"reason":"build-finished","success":true}),
            ]
        }

        /// Capture the successful event sequence in this fixture.
        fn output(&self) -> AnyhowResult<BuildOutput> {
            self.events(&self.messages(false))?
                .complete(&self.inputs, &self.expected, false)
        }

        /// Run publication while holding the same lock as the build command.
        fn publish(&self) -> AnyhowResult<PublishedBuild> {
            BuildPublication::begin(&self.inputs.target_directory)?
                .publish(self.output()?, CohortKind::Full)
        }

        /// Read the selected full cohort through the production resolver.
        fn selected(&self) -> AnyhowResult<PublishedBuild> {
            PublishedBuild::current(
                &self.inputs.target_directory,
                "release",
                Some("aarch64-unknown-linux-gnu"),
                CohortKind::Full,
            )
        }

        /// Parse events without opening their still-pending payload paths.
        fn events(&self, messages: &[Value]) -> AnyhowResult<BuildEvents> {
            let mut events = BuildEvents::default();
            for message in messages {
                events.observe(message, &self.expected)?;
            }
            Ok(events)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            if let Err(error) = fs::remove_dir_all(&self.inputs.target_directory) {
                eprintln!("Failed to remove artifact test directory: {error}");
            }
        }
    }

    /// No-op capture preserves the object, selector and their directories.
    #[test]
    fn unchanged_cohort_preserves_file_and_parent_metadata() -> AnyhowResult<()> {
        let fixture = Fixture::create()?;
        fixture.write_images()?;
        let initial = fixture.publish()?;
        let parent = initial
            .directory
            .parent()
            .context("Missing objects directory")?;
        let slot = parent.parent().context("Missing selection directory")?;
        let observed = [
            slot.to_path_buf(),
            slot.join("CURRENT"),
            parent.to_path_buf(),
            initial.directory.clone(),
            initial.directory.join(BuildManifest::FILENAME),
            initial.directory.join("ng-gateway-bin"),
        ];
        let before = observed
            .iter()
            .map(|path| fs::metadata(path)?.modified())
            .collect::<StdResult<Vec<_>>>()?;
        // The next Cargo invocation may replace its output with identical bytes.
        let gateway = fixture.directory().join("ng-gateway-bin");
        let replacement = gateway.with_extension("next");
        fs::copy(&gateway, &replacement)?;
        fs::rename(replacement, gateway)?;
        let repeat = fixture.publish()?;
        assert_eq!(repeat.directory, initial.directory);
        assert_eq!(fixture.selected()?.directory, repeat.directory);
        for (path, stamp) in observed.iter().zip(before) {
            assert_eq!(fs::metadata(path)?.modified()?, stamp, "{}", path.display());
        }
        assert!(!fixture.directory().join(BuildManifest::FILENAME).exists());
        #[cfg(unix)]
        {
            let mode = |name| {
                fs::metadata(initial.directory.join(name))
                    .map(|meta| meta.permissions().mode() & 0o7777)
            };
            assert_eq!(mode(BuildManifest::FILENAME)?, 0o644);
            assert_eq!(mode("ng-gateway-bin")?, 0o755);
        }
        Ok(())
    }

    /// A payload change selects a new object while the first result stays usable.
    #[test]
    fn changed_payload_preserves_the_previous_cohort() -> AnyhowResult<()> {
        let fixture = Fixture::create()?;
        fixture.write_images()?;
        let first = fixture.publish()?;
        let handoff = fixture.inputs.target_directory.join("first");
        first.write_path(&handoff)?;
        let first_path = fs::read(&handoff)?;
        assert_eq!(
            String::from_utf8(first_path.clone())?.trim_end(),
            first.directory.to_str().context("Fixture path")?
        );
        fs::write(fixture.directory().join("ng-gateway-bin"), b"changed")?;
        let second = fixture.publish()?;
        assert_ne!(second.directory, first.directory);
        assert_eq!(second.manifest.build_id, first.manifest.build_id);
        assert_eq!(fixture.selected()?.directory, second.directory);
        assert!(second.write_path(&handoff).is_err());
        assert_eq!(fs::read(&handoff)?, first_path);
        assert_eq!(
            fs::read(first.directory.join("ng-gateway-bin"))?,
            b"current ng-gateway-bin"
        );
        assert_eq!(
            fs::read(second.directory.join("ng-gateway-bin"))?,
            b"changed"
        );
        Ok(())
    }

    #[test]
    fn sdk_identity_requires_the_selected_build_script_without_duplicate_keys() -> AnyhowResult<()>
    {
        let fixture = Fixture::create()?;
        fixture.write_images()?;
        let original = fixture.messages(false);
        let verify = |events: &[Value]| {
            fixture
                .events(events)?
                .complete(&fixture.inputs, &fixture.expected, false)
        };
        verify(&original)?;
        let mut tested = original.clone();
        tested.push(serde_json::json!({"type":"test","event":"ok","name":"real"}));
        verify(&tested)?;
        let mut wrong = original.clone();
        wrong[0]["package_id"] = Value::String("module-id".into());
        let mut repeated = original.clone();
        let id = &original[0]["env"][0];
        repeated[0]["env"] = serde_json::json!([id, id]);
        let mut late = original.clone();
        late.swap(0, 4);
        let mut accepted = Vec::new();
        for (case, input) in [
            ("wrong producer", wrong),
            ("duplicate identity", repeated),
            ("late evidence", late),
        ] {
            if verify(&input).is_ok() {
                accepted.push(case);
            }
        }
        assert!(accepted.is_empty(), "Invalid SDK provenance: {accepted:?}");
        Ok(())
    }

    #[test]
    fn real_compiler_units_must_match_the_selected_sdk_graph() -> AnyhowResult<()> {
        let fixture = Fixture::create()?;
        fixture.write_images()?;
        let original = fixture.messages(false);
        let verify = |events: &[Value]| {
            fixture
                .events(events)?
                .complete(&fixture.inputs, &fixture.expected, false)
        };
        verify(&original)?;
        let mut extra = original.clone();
        let mut foreign = original[3].clone();
        foreign["package_id"] = Value::from("unexpected-tool-id");
        extra.insert(3, foreign.clone());
        let mut substitution = original.clone();
        substitution[3] = foreign;
        let mut features = original.clone();
        features[2]["features"] = serde_json::json!(["other-feature"]);
        let mut missing = original.clone();
        missing[0]["env"]
            .as_array_mut()
            .context("missing fixture")?
            .pop();
        let mut duplicate = original.clone();
        duplicate[0]["env"]
            .as_array_mut()
            .context("missing fixture")?
            .push(original[0]["env"][1].clone());
        for changed in [extra, substitution, features, missing, duplicate] {
            assert!(verify(&changed).is_err());
        }
        Ok(())
    }

    /// A host-only build cannot replace the full cohort for the same Cargo profile.
    #[test]
    fn host_only_selection_keeps_full_cohort() -> AnyhowResult<()> {
        let fixture = Fixture::create()?;
        fixture.write_images()?;
        let full = fixture.publish()?;
        let publisher = BuildPublication::begin(&fixture.inputs.target_directory)?;
        let expected = BTreeMap::from([("host-id".to_owned(), true)]);
        let mut events = BuildEvents::default();
        for message in fixture.messages(false) {
            events.observe(&message, &expected)?;
        }
        let host = publisher.publish(
            events.complete(&fixture.inputs, &expected, false)?,
            CohortKind::Host,
        )?;
        let selected = PublishedBuild::current(
            &fixture.inputs.target_directory,
            "release",
            Some("aarch64-unknown-linux-gnu"),
            CohortKind::Host,
        )?;
        assert_eq!(selected.directory, host.directory);
        assert_eq!(selected.manifest.artifacts.len(), 1);
        assert_eq!(fixture.selected()?.directory, full.directory);
        Ok(())
    }

    /// An image modified after its capture cannot move the current selection.
    #[test]
    fn changed_open_image_cannot_commit_a_cohort() -> AnyhowResult<()> {
        let fixture = Fixture::create()?;
        fixture.write_images()?;
        let initial = fixture.publish()?;
        let publisher = BuildPublication::begin(&fixture.inputs.target_directory)?;
        fs::write(fixture.directory().join("ng-gateway-bin"), b"captured")?;
        let output = fixture.output()?;
        fs::write(
            fixture.directory().join("ng-gateway-bin"),
            b"changed while open",
        )?;
        let error = publisher
            .publish(output, CohortKind::Full)
            .err()
            .context("Changed payload was published")?;
        assert!(error
            .to_string()
            .contains("Captured build artifact changed"));
        assert_eq!(fixture.selected()?.directory, initial.directory);
        let objects = initial
            .directory
            .parent()
            .context("Missing objects directory")?;
        assert_eq!(fs::read_dir(objects)?.count(), 1);
        Ok(())
    }

    /// An invalid selected manifest and a competing producer both fail closed.
    #[test]
    fn selected_cohort_and_writer_reject_invalid_state() -> AnyhowResult<()> {
        let fixture = Fixture::create()?;
        fixture.write_images()?;
        let initial = fixture.publish()?;
        let publisher = BuildPublication::begin(&fixture.inputs.target_directory)?;
        let conflict = BuildPublication::begin(&fixture.inputs.target_directory)
            .err()
            .context("Second build acquired the target")?;
        assert!(conflict.to_string().contains("Another xtask build"));
        drop(publisher);
        assert_eq!(fixture.publish()?.directory, initial.directory);
        let path = initial.directory.join(BuildManifest::FILENAME);
        fs::remove_file(&path)?;
        fs::create_dir(&path)?;
        fs::write(path.join("keep"), b"preserve")?;
        assert!(fixture.selected().is_err());
        assert!(fixture.publish().is_err());
        assert_eq!(fs::read(path.join("keep"))?, b"preserve");
        Ok(())
    }

    /// Container and native filenames resolve to the same exact completed cohort.
    #[test]
    fn native_and_cross_receipts_include_every_selected_package_and_no_stale_file(
    ) -> AnyhowResult<()> {
        let fixture = Fixture::create()?;
        // Receiving events is valid before any payload has been created.
        let pending = fixture.events(&fixture.messages(true))?;
        fixture.write_images()?;
        for events in [pending, fixture.events(&fixture.messages(false))?] {
            let output = events.complete(&fixture.inputs, &fixture.expected, true)?;
            assert_eq!(output.directory, fixture.directory());
            assert_eq!(
                output
                    .manifest
                    .artifacts
                    .iter()
                    .map(|item| item.filename.as_str())
                    .collect::<Vec<_>>(),
                ["libng_driver_test.so", "ng-gateway-bin"]
            );
            output.manifest.validate()?;
            let directory = Dir::open_ambient_dir(&output.directory, ambient_authority())?;
            output.manifest.verify_payloads(&directory)?;
        }
        Ok(())
    }

    /// A successful process alone cannot certify a partial, mixed or unfinished event stream.
    #[test]
    fn incomplete_events_missing_images_and_mixed_sdk_never_produce_manifest() -> AnyhowResult<()> {
        let fixture = Fixture::create()?;
        fixture.write_images()?;
        let original = fixture.messages(true);
        for index in 0..original.len() {
            let mut messages = original.clone();
            messages.remove(index);
            assert!(fixture
                .events(&messages)?
                .complete(&fixture.inputs, &fixture.expected, true)
                .is_err());
        }
        let mut failed = original.clone();
        failed[4]["success"] = Value::Bool(false);
        assert!(fixture
            .events(&failed)?
            .complete(&fixture.inputs, &fixture.expected, true)
            .is_err());
        let mut mixed = original.clone();
        mixed.insert(1, serde_json::json!({"reason":"build-script-executed","package_id":"sdk-id","env":[["NG_SDK_BUILD_ID","b".repeat(64)]]}));
        assert!(fixture
            .events(&mixed)
            .and_then(|events| events.complete(&fixture.inputs, &fixture.expected, true))
            .is_err());
        let mut conflicting = original.clone();
        let mut other = original[2].clone();
        other["filenames"] =
            serde_json::json!(["/target/aarch64-unknown-linux-gnu/release/libng_driver_other.so"]);
        conflicting.insert(3, other);
        assert!(fixture.events(&conflicting).is_err());
        fs::remove_file(fixture.directory().join("libng_driver_test.so"))?;
        assert!(fixture
            .events(&original)?
            .complete(&fixture.inputs, &fixture.expected, true)
            .is_err());
        Ok(())
    }

    /// A marker can straddle any short read, including the first or last byte.
    #[test]
    fn measurement_markers_remain_forbidden_across_physical_read_boundaries() -> AnyhowResult<()> {
        let identity = "7".repeat(64);
        for marker in [
            "NG_MEASURE_IEC104_GAP_GATE",
            "NG_GATEWAY_OBSERVATION_STATUS",
            "NG_GATEWAY_MAPPING_DELIVERY_TRACE",
            "NG_GATEWAY_ISOLATED_ABORT_TRIGGER",
            "NG_MONITOR_RETIRED",
            "NGRCB002",
            "UA_CHUNK app=",
            "UA_SCAN app=",
            "audit_probe monitor",
            "globalThis.gapState",
            "globalThis.longMonitor",
            "globalThis.finishGap",
            "NG_GATEWAY_IMAGE_OBSERVATION_VALID",
            "NG_GATEWAY_TEST_LOCK_TARGET",
            "NG_GATEWAY_TEST_LOCK_BUSY",
            "controlled Release panic after readiness",
            "ng_measurement",
            "ng_abort_test",
            "Auth.policy.load",
            "Auth.session.gate-lock",
            "Auth.session.validate",
            "Auth.session.entries-and-release",
            "Core.permission",
            "Core.reserve",
            "Core.reply-channel",
            "Core.registry-lock",
            "Core.registry-spawn-and-release",
            "ALLOCATION_LABELS",
            "NG_COLD64_NULL_ORDINAL",
            "allocation_observation.rs",
            "NGOUT003",
            "NGCOM001",
            "ng-lifecycle-fault-compiler",
            "ng-mms-receipt-compiler",
            "abort_after_ready",
            "CommitPause",
            "MetadataCounts",
            "monitor_pause.rs",
            "NG__GENERAL__ENGINEERING__VALIDATOR_PATH",
            "libxml2.dylib",
            "xmllint",
        ] {
            for at in [1, marker.len() / 2, marker.len() - 1] {
                let prefix = format!("{identity}{}", &marker[..at]);
                let mut parts = prefix.as_bytes().chain(&marker.as_bytes()[at..]);
                let Err(error) = checksum(&mut parts, None, Some(&identity)) else {
                    anyhow::bail!("accepted private image marker {marker} split at {at}");
                };
                assert!(error.to_string().contains("internal measurement"));
            }
        }
        let normal = format!("NG_GATEWAY_BUILD_CONTEXT {identity} UA server");
        let mut parts = normal.as_bytes().take(17).chain(&normal.as_bytes()[17..]);
        assert_eq!(
            checksum(&mut parts, None, Some(&identity))?,
            hex::encode(Sha256::digest(normal.as_bytes()))
        );
        Ok(())
    }

    #[test]
    fn artifact_paths_reject_escape_wrong_mount_and_native_container_paths() -> AnyhowResult<()> {
        let fixture = Fixture::create()?;
        fixture.write_images()?;
        for (reported, cross) in [
            ("/target/../outside.so", true),
            (
                "/target-other/aarch64-unknown-linux-gnu/release/libng_driver_test.so",
                true,
            ),
            (
                "/target/aarch64-unknown-linux-gnu/release/libng_driver_test.so",
                false,
            ),
            ("relative/libng_driver_test.so", false),
        ] {
            assert!(fixture
                .inputs
                .resolve_artifact(Path::new(reported), cross)
                .is_err());
        }
        #[cfg(unix)]
        {
            let outside = Fixture::create()?;
            outside.write_images()?;
            let escape = fixture.directory().join("escape.so");
            unix_fs::symlink(outside.directory().join("libng_driver_test.so"), &escape)?;
            assert!(fixture.inputs.resolve_artifact(&escape, false).is_err());
        }
        Ok(())
    }

    /// Failed compilation and malformed receipts still drain and reap the actual child.
    #[cfg(unix)]
    #[test]
    fn process_failure_and_receipt_error_preserve_first_error_after_real_exit() -> AnyhowResult<()>
    {
        let fixture = Fixture::create()?;
        let packages = ["ng-gateway-bin".to_owned(), "ng-driver-test".to_owned()];
        for invalid_receipt in [false, true] {
            let mut messages = fixture.messages(true);
            if invalid_receipt {
                messages[0]["env"] = serde_json::json!([["NG_SDK_BUILD_ID", 17]]);
            }
            let encoded = messages
                .iter()
                .map(serde_json::to_string)
                .collect::<GenericResult<Vec<_>, _>>()?
                .join("\n");
            let marker = fixture.inputs.target_directory.join(if invalid_receipt {
                "receipt-exited"
            } else {
                "failed-exited"
            });
            let mut command = Command::new("/bin/sh");
            command.args(["-c", "printf '%s\n' \"$BUILD_EVENTS\"; printf done > \"$EXIT_MARKER\"; exit \"$EXIT_CODE\""])
                .env("BUILD_EVENTS", encoded).env("EXIT_MARKER", &marker)
                .env("EXIT_CODE", if invalid_receipt { "0" } else { "23" });
            let error = match BuildOutput::run(&mut command, &fixture.inputs, &packages, true) {
                Ok(_) => bail!("Incomplete child unexpectedly produced a build receipt"),
                Err(error) => error,
            };
            assert_eq!(fs::read_to_string(marker)?, "done");
            let rendered = format!("{error:#}");
            assert!(
                rendered.contains(if invalid_receipt {
                    "Invalid SDK build identity"
                } else {
                    "Cargo build failed"
                }),
                "{rendered}"
            );
        }
        Ok(())
    }
}
