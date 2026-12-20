//! Bootstrap the exact libxml2 validator for the selected payload.
use self::source::SOURCE_SHA256;
use crate::{
    build_artifacts::is_sha256,
    package::{
        directory,
        native::{ImageKind, Target},
        regular, write_file,
    },
    verify::{
        abi::digest,
        evidence::bounded_bytes,
        execution::{CommandSpec, RunContext},
        terminal::TerminalState,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use clap::Args;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    fmt::{Display, Formatter, Result as FmtResult},
    fs::{self, File, Permissions},
    io::Read,
    os::unix::fs::PermissionsExt,
    path::{Component, Path, PathBuf},
    time::Duration,
};
use tempfile::Builder;

mod publication;
mod source;

/// The libxml2 source layout and its numeric runtime ABI are two encodings of one release.
struct XsdRelease {
    major: u16,
    minor: u16,
    patch: u16,
}
const RELEASE: XsdRelease = XsdRelease {
    major: 2,
    minor: 15,
    patch: 4,
};
const COPYRIGHT_SHA256: &str = "5d4873884a890122a4b9b20ad56ac6f7da1d796a5bfcf04a427970ac96217626";

impl Display for XsdRelease {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl XsdRelease {
    fn folder(&self) -> String {
        format!("libxml2-{self}")
    }
    fn archive(&self) -> String {
        format!("{}.tar.xz", self.folder())
    }
    fn url(&self) -> String {
        format!(
            "https://download.gnome.org/sources/libxml2/{}.{}/{}",
            self.major,
            self.minor,
            self.archive()
        )
    }

    fn probed_program<'a>(&self, raw: &'a str) -> Option<&'a Path> {
        let mut lines = raw.lines();
        let (program, number) = lines.next()?.rsplit_once(": using libxml version ")?;
        let options = lines.next()?.trim().strip_prefix("compiled with: ")?;
        let version = format!("{}{:02}{:02}", self.major, self.minor, self.patch);
        let binary = Path::new(program);
        (lines.next().is_none()
            && binary.file_name().is_some_and(|file| file == BINARY)
            && number == version
            && options
                .split_whitespace()
                .any(|feature| feature == "Schemas"))
        .then_some(binary)
    }
}

/// Match the isolated download and the installed validator to the same GNOME release.
pub(crate) fn verify_source(url: &str, digest: &str) -> AnyhowResult<()> {
    ensure!(
        url == RELEASE.url() && digest == SOURCE_SHA256,
        "Incorrect XSD release source URL or SHA-256"
    );
    Ok(())
}

pub(crate) fn version_output(raw: &str) -> bool {
    RELEASE.probed_program(raw).is_some()
}

const BINARY: &str = "xmllint";
const COPYRIGHT: &str = "libxml2-Copyright";
const RECEIPT: &str = "xsd-validator-manifest.json";
/// Installed and archived validators have the same manifest byte limit.
pub(crate) const MANIFEST_LIMIT: u64 = 64 * 1024;
const CHECKSUMS: &str = "xsd-validator-payload.sha256";
const FILES: [&str; 4] = [BINARY, COPYRIGHT, CHECKSUMS, RECEIPT];
const FLAGS: [&str; 6] = [
    "-DCMAKE_BUILD_TYPE=Release",
    "-DBUILD_SHARED_LIBS=OFF",
    "-DLIBXML2_WITH_TESTS=OFF",
    "-DLIBXML2_WITH_PYTHON=OFF",
    "-DLIBXML2_WITH_ICONV=OFF",
    "-DLIBXML2_WITH_MODULES=OFF",
];

// libxml2 records __FILE__ in XPath diagnostics. Keep the original relative
// source name and prevent a random private directory from changing the ELF.
const MAP_PREFIX: &str = "-DCMAKE_C_FLAGS_INIT=\"-fmacro-prefix-map=";
const MAP_SUFFIX: &str = "=.\"";

fn source_mapping(work: &Path) -> AnyhowResult<String> {
    let path = work.to_str().context("Invalid XSD compilation path")?;
    // This argument is a quoted compiler word in both CMake and the generated
    // build files. It may contain spaces but cannot introduce expansions.
    ensure!(
        work.is_absolute()
            && work.file_name().is_some()
            && work
                .components()
                .all(|p| matches!(p, Component::RootDir | Component::Normal(_)))
            && !path.chars().any(char::is_control)
            && !path.contains(['"', '\\', '$', '`', '#', ';', '=']),
        "Invalid XSD compiler prefix"
    );
    Ok(format!("{MAP_PREFIX}{path}{MAP_SUFFIX}"))
}

/// Shared source and cross-compiler inputs for the standalone and packaged builds.
#[derive(Args)]
pub(crate) struct Options {
    /// An explicit file always takes precedence over cache and download.
    #[arg(long)]
    source_archive: Option<PathBuf>,
    /// Cache only the immutable source archive.
    #[arg(long)]
    cache_dir: Option<PathBuf>,
    /// Required when targeting a different platform.
    #[arg(long)]
    cmake_toolchain: Option<PathBuf>,
    /// Number of native compiler jobs.
    #[arg(long,default_value_t=2,value_parser=clap::value_parser!(u8).range(1..=16))]
    jobs: u8,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Manifest {
    pub(crate) version: String,
    pub(crate) target: Target,
    source_url: String,
    pub(crate) source_sha256: String,
    pub(crate) binary_sha256: String,
    pub(crate) license_sha256: String,
    cmake_options: Vec<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    toolchain_sha256: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    actual_native_version_output: Option<String>,
    target_execution_required: bool,
}

impl Manifest {
    /// Closed fields and scalar-only options let Serde reject duplicates without an intermediate map.
    fn decode(bytes: &[u8]) -> AnyhowResult<Self> {
        ensure!(
            bytes.len() as u64 <= MANIFEST_LIMIT,
            "Oversized validator manifest"
        );
        ensure!(
            bytes.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'{'),
            "Expected a named XSD validator manifest"
        );
        serde_json::from_slice(bytes).context("Decode XSD validator manifest")
    }

    pub(crate) fn read(path: &Path) -> AnyhowResult<Self> {
        let file = path.join(RECEIPT);
        Self::decode(&bounded_bytes(&file, MANIFEST_LIMIT)?)
            .with_context(|| format!("Read {}", file.display()))
    }

    /// Return the authenticated build facts for independent package approval and execution checks.
    pub(crate) fn packaged(bytes: &[u8], target: Target) -> AnyhowResult<Self> {
        let manifest = Self::decode(bytes)?;
        manifest.authenticate(target)?;
        Ok(manifest)
    }

    /// Performance measurements execute on the target and cannot use a pending cross build.
    pub(crate) fn executed(&self, target: Target) -> AnyhowResult<&str> {
        self.authenticate(target)?;
        ensure!(
            !self.target_execution_required,
            "Missing native XSD runtime proof"
        );
        Ok(&self.binary_sha256)
    }

    fn options(&self) -> AnyhowResult<(&Path, Option<&Path>)> {
        ensure!(
            self.cmake_options.starts_with(&FLAGS.map(str::to_owned)),
            "Unregistered libxml2 build options"
        );
        let (mapping, extra) = self.cmake_options[FLAGS.len()..]
            .split_first()
            .context("Missing XSD source mapping")?;
        let root = mapping
            .strip_prefix(MAP_PREFIX)
            .and_then(|s| s.strip_suffix(MAP_SUFFIX))
            .map(Path::new)
            .context("Invalid XSD source mapping")?;
        ensure!(
            *mapping == source_mapping(root)?,
            "Changed XSD compiler prefix"
        );
        match (&self.toolchain_sha256, extra) {
            (None, []) => Ok((root, None)),
            (Some(hash), [flag]) if is_sha256(hash) => {
                let path = Path::new(
                    flag.strip_prefix("-DCMAKE_TOOLCHAIN_FILE=")
                        .context("Wrong XSD toolchain argument")?,
                );
                ensure!(
                    path.is_absolute()
                        && path.file_name().is_some()
                        && path
                            .components()
                            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
                        && !flag.contains(['\r', '\n', '\0']),
                    "Invalid XSD toolchain location"
                );
                Ok((root, Some(path)))
            }
            _ => anyhow::bail!("Unmatched CMake toolchain, checksum or unregistered build option"),
        }
    }

    fn authenticate(&self, target: Target) -> AnyhowResult<Option<&Path>> {
        let (work, toolchain) = self.options()?;
        verify_source(&self.source_url, &self.source_sha256)?;
        ensure!(
            self.version == RELEASE.to_string()
                && self.target == target
                && self.license_sha256 == COPYRIGHT_SHA256
                && is_sha256(&self.binary_sha256),
            "Incorrect XSD release, source, license or build target"
        );
        match (
            self.target_execution_required,
            self.actual_native_version_output.as_deref(),
        ) {
            (false, Some(version)) => {
                let program = RELEASE
                    .probed_program(version)
                    .context("Incorrect XSD runtime version")?;
                let payload = work.join("payload");
                ensure!(
                    program == payload.join(BINARY)
                        || program == payload.join("libexec").join(BINARY),
                    "XSD probe belongs to a different private build"
                );
            }
            (true, None) => ensure!(
                toolchain.is_some(),
                "No cross build for deferred target verification"
            ),
            _ => anyhow::bail!("Conflicting XSD execution evidence"),
        }
        Ok(toolchain)
    }
}

impl Options {
    /// Build outside the live files. Publication records a pending generation
    /// and puts the manifest last under the output directory lock.
    pub(super) fn install(
        self,
        run: &RunContext,
        target: Target,
        output: &Path,
    ) -> AnyhowResult<()> {
        let output = directory(output)?;
        let work = Builder::new()
            .prefix(".validator-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(&output)?;
        let prepared = work.path().join("payload");
        let result = (|| -> AnyhowResult<_> {
            fs::create_dir(&prepared)?;
            self.prepare(run, target, work.path(), &prepared, &output.join("build"))?;
            run.check_active()?;
            publication::install(&prepared, &output, target)?;
            digest(&output.join(BINARY))
        })();
        let sha256 = super::retired(result, work.close())?;
        println!(
            "{}",
            json!({"target":target.triple(),"binary":output.join(BINARY),"sha256":sha256})
        );
        Ok(())
    }

    /// Use one immutable input snapshot and one compiler identity for the entire build.
    pub(super) fn prepare(
        &self,
        run: &RunContext,
        target: Target,
        work: &Path,
        prepared: &Path,
        cache: &Path,
    ) -> AnyhowResult<()> {
        ensure!(
            target.native() || self.cmake_toolchain.is_some(),
            "Cross-target XSD builds require an explicit --cmake-toolchain"
        );
        let toolchain = self
            .cmake_toolchain
            .as_deref()
            .map(|p| -> AnyhowResult<PathBuf> {
                regular(p)?;
                Ok(p.canonicalize()?)
            })
            .transpose()?;
        let toolchain_sha256 = toolchain.as_deref().map(digest).transpose()?;
        let source = self.source(run, work, cache)?;
        let build = work.join("cmake");
        let mut options = FLAGS.map(str::to_owned).to_vec();
        options.push(source_mapping(work)?);
        if let Some(path) = &toolchain {
            options.push(format!(
                "-DCMAKE_TOOLCHAIN_FILE={}",
                path.to_str().context("Invalid toolchain path")?
            ));
        }
        let mut configure = CommandSpec::tool("cmake", work, Duration::from_secs(180))?;
        configure.inherit(&["CC", "CXX", "AR", "SDKROOT", "MACOSX_DEPLOYMENT_TARGET"]);
        configure
            .command()
            .arg("-S")
            .arg(&source)
            .arg("-B")
            .arg(&build)
            .args(&options);
        configure
            .run(run, &work.join("configure"), &[])?
            .require_success()?;
        let mut compiler = CommandSpec::tool("cmake", work, Duration::from_secs(1800))?;
        compiler.inherit(&["CC", "CXX", "AR", "SDKROOT", "MACOSX_DEPLOYMENT_TARGET"]);
        compiler.command().arg("--build").arg(&build).args([
            "--target",
            BINARY,
            "-j",
            &self.jobs.to_string(),
        ]);
        compiler
            .run(run, &work.join("compile"), &[])?
            .require_success()?;
        ensure!(
            toolchain_sha256 == toolchain.as_deref().map(digest).transpose()?,
            "Changed XSD CMake toolchain"
        );
        let executable = prepared.join(BINARY);
        let mut compiled = regular(&build.join(BINARY))?;
        target.verify(&mut compiled, ImageKind::Program)?;
        write_file(&executable, compiled, 0o755)?;
        let license = prepared.join(COPYRIGHT);
        write_file(&license, regular(&source.join("Copyright"))?, 0o644)?;
        let binary_sha256 = digest(&executable)?;
        let version = if target.native() {
            Some(probe(run, work, &executable)?)
        } else {
            None
        };
        ensure!(
            digest(&executable)? == binary_sha256,
            "XSD binary replaced during probe"
        );
        let manifest = Manifest {
            version: RELEASE.to_string(),
            target,
            source_url: RELEASE.url(),
            source_sha256: SOURCE_SHA256.into(),
            binary_sha256,
            license_sha256: digest(&license)?,
            cmake_options: options,
            toolchain_sha256,
            actual_native_version_output: version,
            target_execution_required: !target.native(),
        };
        let mut encoded = serde_json::to_vec_pretty(&manifest)?;
        encoded.push(b'\n');
        write_file(&prepared.join(RECEIPT), encoded.as_slice(), 0o644)?;
        let checks = checksums(prepared)?;
        write_file(&prepared.join(CHECKSUMS), checks.as_bytes(), 0o644)?;
        File::open(prepared)?.sync_all()?;
        validate(prepared, target)?;
        Ok(())
    }
}

/// The deployed consumer expects program, license and manifest in this order.
fn checksums(path: &Path) -> AnyhowResult<String> {
    let mut checks = String::new();
    for name in [BINARY, COPYRIGHT, RECEIPT] {
        regular(&path.join(name))?;
        checks.push_str(&format!("{}  {name}\n", digest(&path.join(name))?));
    }
    Ok(checks)
}

/// Read a completely assembled generation independently of the manifest producer.
pub(crate) fn validate(path: &Path, target: Target) -> AnyhowResult<Manifest> {
    let manifest = Manifest::read(path)?;
    let selected_toolchain = manifest.authenticate(target)?;
    if manifest.target_execution_required {
        ensure!(
            !target.native(),
            "A native validator cannot defer target execution"
        );
        let toolchain = selected_toolchain.context("No original cross compiler input")?;
        regular(toolchain)?;
        ensure!(
            toolchain.canonicalize()? == toolchain
                && manifest.toolchain_sha256.as_ref() == Some(&digest(toolchain)?),
            "Replaced XSD cross toolchain"
        );
    }
    let executable = path.join(BINARY);
    target.verify(&mut regular(&executable)?, ImageKind::Program)?;
    ensure!(
        regular(&path.join(CHECKSUMS))?.metadata()?.len() <= 1024,
        "Oversized XSD checksums"
    );
    let mut control = String::new();
    regular(&path.join(CHECKSUMS))?
        .take(1024)
        .read_to_string(&mut control)?;
    ensure!(
        manifest.binary_sha256 == digest(&executable)?
            && manifest.license_sha256 == digest(&path.join(COPYRIGHT))?
            && control == checksums(path)?,
        "Invalid XSD validator generation"
    );
    Ok(manifest)
}

/// Demonstrate local schema resolution and a specific validation refusal on the same binary.
pub(crate) fn probe(run: &RunContext, work: &Path, binary: &Path) -> AnyhowResult<String> {
    let mut inspect = CommandSpec::new(binary, work, Duration::from_secs(10))?;
    inspect.limit_output(65536)?;
    inspect.command().arg("--version");
    let result = inspect.run(run, &work.join("version"), &[])?;
    result.require_success()?;
    let mut version = fs::read_to_string(work.join("version.stdout"))?;
    version.push_str(&fs::read_to_string(work.join("version.stderr"))?);
    ensure!(version_output(&version), "Unexpected xmllint version");
    write_file(&work.join("part.xsd"), br#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"><xs:element name="sample" type="xs:unsignedShort"/></xs:schema>"#.as_slice(),0o600)?;
    write_file(&work.join("root.xsd"), br#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"><xs:include schemaLocation="part.xsd"/></xs:schema>"#.as_slice(),0o600)?;
    for (role, xml, code) in [
        ("valid", "<sample> 65535 </sample>", 0),
        ("refused", "<sample>65536</sample>", 3),
    ] {
        let mut spec = CommandSpec::new(binary, work, Duration::from_secs(10))?;
        spec.limit_output(65536)?;
        spec.command().args([
            "--nonet",
            "--nocatalogs",
            "--noout",
            "--schema",
            "root.xsd",
            "-",
        ]);
        let observed = spec.run(run, &work.join(role), xml.as_bytes())?;
        let diagnostic = fs::read_to_string(work.join(format!("{role}.stderr")))?;
        ensure!(
            observed.facts.exit_code == Some(code)
                && ((code == 0
                    && observed.state == TerminalState::Passed
                    && diagnostic.contains("validates"))
                    || (code == 3
                        && observed.state == TerminalState::Failed
                        && diagnostic.contains("fails to validate")
                        && diagnostic.contains("unsignedShort"))),
            "Unexpected XSD {role} exit {:?}: {diagnostic}",
            observed.facts.exit_code
        );
    }
    Ok(version)
}

#[cfg(test)]
#[path = "../../../tests/unit/validator_identity.rs"]
pub(crate) mod tests;
