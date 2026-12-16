//! Pinned native and managed references retain distinct source, wire and consumer contracts.
use super::{
    abi::digest,
    evidence::{read_json, valid_hash},
    execution::{CommandSpec, ProcessOutcome, RunContext, ServiceExit},
    peer::Peer,
    peers::source::{verify_file, Build, Pin},
    receipts,
    terminal::ExitPolicy,
};
use crate::package::native::{ImageKind, Target};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, Permissions},
    io::{self, Seek},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

pub(super) mod logix;

const FIXTURES: &str = "ng-gateway-southward/ethernet-ip/tests/fixtures";
const NATIVE_SPEC: &str = "22b68c81b1f158317217c1f69cbd603b0bc9cda6b67d66b598cc5df210668323";
const NATIVE: Pin = Pin {
    repository: "https://github.com/libplctag/libplctag.git",
    commit: "7712ed7f1ee05ba0ebfca641b3f5c43da52a66ed",
};
const LISTENER_BUILD: &str = "f00627e1523c3ed5a6012dda6fde8191dd25ba1276d783b2b32fcddfc18b75c8";
const LOOPBACK: &str = "96d0af91e0f3f7388c5c00f51a983872b315130d210638e6d8c069cc233b7739";
const SOCKET: &str = "65f5ea8c1196f69282faa97a0b28ac45306ebb8a5b8858d23a116458615a2d82";
const CIP: &str = "src/tools/ab_server/cip.c";
const MAIN: &str = "src/tools/ab_server/main.c";
const LICENSES: [(&str, &str); 2] = [
    (
        "LICENSE-1.MPL",
        "fab3dd6bdab226f1c08630b1dd917e11fcb4ec5e1e020e2c16f83a0a13863e85",
    ),
    (
        "LICENSE-2.LGPL",
        "0170f1600cc25d391210ddd5ce027c3916c88245cc3a110b2892cbdfd068a151",
    ),
];
const SCALAR_MANIFEST: &str = "cip-reference.json";

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub(super) enum Format {
    Counted,
    Direct,
    Packed,
}

impl Format {
    pub(super) const ALL: [Self; 3] = [Self::Counted, Self::Direct, Self::Packed];

    pub(super) fn variable(self) -> &'static str {
        match self {
            Self::Counted => "NG_EIP_REFERENCE_PEER",
            Self::Direct => "NG_EIP_DIRECT_REFERENCE_PEER",
            Self::Packed => "NG_EIP_PACKED_REFERENCE_PEER",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Counted => "counted",
            Self::Direct => "direct",
            Self::Packed => "packed",
        }
    }

    fn patches(self) -> &'static [&'static str] {
        match self {
            Self::Counted => &["counted.patch", "identity.patch"],
            Self::Direct => &["direct.patch", "identity.patch", "direct-identity.patch"],
            Self::Packed => &["packed.patch", "identity.patch", "direct-identity.patch"],
        }
    }

    /// Pinned postimages are independent of the patcher. Direct and packed differ in main.c.
    fn postimages(self) -> BTreeMap<&'static str, &'static str> {
        let cip = match self {
            Self::Counted => "f062c71ca5649601c782d1faba2fa261f748625240065738d77c3caff2c935f6",
            Self::Direct | Self::Packed => {
                "48e60d3d1d8b5d6c388ec686e93e5d4e4727d9459bac60e593f43dead44daf00"
            }
        };
        let main = match self {
            Self::Counted => "df88dc7a81eaaabcbedd7521e6a8e053e478177268dee15901900caf38d450fa",
            Self::Direct => "af6ed5f21770232be8ebfd15a70c30db91e105fcb8229aa4f03f08fab4e9b02b",
            Self::Packed => "ad63db5b853e61f95039a2f11786a23e6e3853a4a7e829d33225bb3891ada8f8",
        };
        BTreeMap::from([(CIP, cip), (MAIN, main)])
    }

    pub(in crate::verify) fn filename(self) -> String {
        format!("cip-{}-peer", self.label())
    }
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Controller {
    vendor_id: u16,
    device_type: u16,
    product_code: u16,
    revision_major: u8,
    revision_minor: u8,
    serial_number: u32,
}

const IDENTITY: Controller = Controller {
    vendor_id: 1,
    device_type: 14,
    product_code: 0x1234,
    revision_major: 32,
    revision_minor: 2,
    serial_number: 0x76543210,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Specification {
    commit: String,
    identity: Controller,
    patches: BTreeMap<String, String>,
    original_files: BTreeMap<String, String>,
    scope: String,
}

impl Specification {
    fn open(dir: &Path) -> AnyhowResult<Self> {
        let path = dir.join("qualification.json");
        verify_file(&path, NATIVE_SPEC)?;
        let spec: Self = read_json(&path)?;
        let patches = Format::ALL
            .into_iter()
            .flat_map(Format::patches)
            .copied()
            .collect::<BTreeSet<_>>();
        ensure!(
            spec.commit == NATIVE.commit
                && spec.identity == IDENTITY
                && spec
                    .patches
                    .keys()
                    .map(String::as_str)
                    .collect::<BTreeSet<_>>()
                    == patches
                && spec
                    .original_files
                    .keys()
                    .map(String::as_str)
                    .collect::<BTreeSet<_>>()
                    == BTreeSet::from([MAIN, CIP]),
            "Unsupported scalar source or controller identity"
        );
        for (name, digest) in &spec.patches {
            verify_file(&dir.join(name), digest)?;
        }
        Ok(spec)
    }

    fn original(&self, tree: &Path) -> AnyhowResult<()> {
        for (name, sha) in &self.original_files {
            verify_file(&tree.join(name), sha)?;
        }
        for (name, sha) in LICENSES {
            verify_file(&tree.join(name), sha)?;
        }
        Ok(())
    }
}

fn copy_file(source: &Path, destination: &Path, executable: bool) -> AnyhowResult<String> {
    ensure!(
        source.is_file() && source.canonicalize()? == source,
        "Unexpected reference binary or asset"
    );
    let original = digest(source)?;
    let mut input = File::open(source)?;
    if executable {
        Target::host()?.verify(&mut input, ImageKind::Program)?;
        input.rewind()?;
    }
    let mut output = File::create_new(destination)?;
    ensure!(
        io::copy(&mut input, &mut output)? == input.metadata()?.len(),
        "Incomplete reference file"
    );
    output.set_permissions(Permissions::from_mode(if executable {
        0o500
    } else {
        0o400
    }))?;
    output.sync_all()?;
    verify_file(source, &original)?;
    verify_file(destination, &original)?;
    Ok(original)
}

#[derive(Serialize)]
struct Variant {
    binary: String,
    sha256: String,
    source_files: BTreeMap<&'static str, &'static str>,
    licenses: BTreeMap<&'static str, &'static str>,
    patches: &'static [&'static str],
}

/// The consumer receives the manifest digest from the builder, separately from the directory.
pub(super) struct Scalars {
    directory: PathBuf,
    pub(super) manifest_sha256: String,
}

impl Scalars {
    pub(super) fn open(directory: PathBuf, manifest_sha256: String) -> AnyhowResult<Self> {
        let set = Self {
            directory,
            manifest_sha256,
        };
        set.verify()?;
        Ok(set)
    }

    pub(super) fn verify(&self) -> AnyhowResult<()> {
        let index = self.directory.join(SCALAR_MANIFEST);
        verify_file(&index, &self.manifest_sha256)?;
        let manifest: Value = read_json(&index)?;
        let programs = Self::programs(&manifest)?;
        for (binary, sha) in programs {
            let file = self.directory.join(binary);
            verify_file(&file, &sha)?;
            ensure!(
                file.metadata()?.permissions().mode() & 0o111 != 0,
                "Non-executable scalar peer"
            );
        }
        verify_file(&index, &self.manifest_sha256)
    }

    /// A startup observation belongs to the corresponding format, listener and readiness probe.
    pub(super) fn programs(manifest: &Value) -> AnyhowResult<BTreeMap<String, String>> {
        let startup = manifest["startup"]
            .as_object()
            .context("Missing scalar startup observations")?;
        let entries = manifest["variants"]
            .as_object()
            .context("Missing scalar references")?;
        ensure!(
            manifest["commit"] == NATIVE.commit
                && manifest["loopback_header_sha256"] == LOOPBACK
                && manifest["listener_build_sha256"] == LISTENER_BUILD
                && manifest["socket_source_sha256"] == SOCKET
                && manifest["fixture_spec_sha256"] == NATIVE_SPEC
                && manifest["identity"] == json!(IDENTITY)
                && startup.len() == Format::ALL.len()
                && entries.len() == Format::ALL.len()
                && valid_hash(&manifest["archive_sha256"]),
            "Foreign or partial scalar qualification"
        );
        let mut outputs = BTreeSet::new();
        let mut programs = BTreeMap::new();
        for format in Format::ALL {
            let entry = entries
                .get(format.label())
                .context("Missing required scalar variant")?;
            let sha = entry["sha256"].as_str().context("Missing scalar digest")?;
            ensure!(
                entry["binary"] == format.filename()
                    && entry["patches"] == json!(format.patches())
                    && entry["source_files"] == json!(format.postimages())
                    && entry["licenses"] == json!(BTreeMap::from(LICENSES))
                    && outputs.insert(sha),
                "Substituted scalar variant"
            );
            let record = startup
                .get(format.label())
                .context("Missing scalar startup")?;
            let port = u16::deserialize(&record["port"])?;
            let client = ProcessOutcome::deserialize(&record["connect"])?;
            let server = ProcessOutcome::deserialize(&record["retirement"])?;
            client.confirmed_exit(Path::new("observe"), ExitPolicy::Command)?;
            server.confirmed_exit(Path::new("reference"), ExitPolicy::Reference)?;
            let ready = format!("{port}\n");
            let actual = client.log.as_ref().context("Missing readiness log")?;
            let [program, args @ ..] = server.argv.as_slice() else {
                anyhow::bail!("Missing scalar listener");
            };
            let endpoint = format!("--port={port}");
            let file = format.filename();
            ensure!(
                port != 0
                    && valid_hash(&entry["sha256"])
                    && Path::new(program).is_absolute()
                    && Path::new(program)
                        .file_name()
                        .is_some_and(|n| n == file.as_str())
                    && args
                        == [
                            "--plc=ControlLogix",
                            "--path=1,0",
                            endpoint.as_str(),
                            "--tag=Counter:DINT[1]"
                        ]
                    && matches!(client.argv.as_slice(), [tool, mode] if mode == "reference-ready"
                        && Path::new(tool).file_name().is_some_and(|n| n == "ng-gateway-verification-peer"))
                    && actual.bytes == ready.len() as u64
                    && actual.sha256 == hex::encode(Sha256::digest(ready)),
                "Unbound scalar reference startup for {}",
                format.label()
            );
            programs.insert(file, sha.to_owned());
        }
        Ok(programs)
    }

    pub(super) fn bind(&self, command: &mut Command) -> AnyhowResult<()> {
        self.verify()?;
        command.env("NG_EIP_SCALAR_MANIFEST_SHA256", &self.manifest_sha256);
        for format in Format::ALL {
            command.env(format.variable(), self.directory.join(format.filename()));
        }
        Ok(())
    }
}

pub(super) fn scalars(
    root: &Path,
    work: &Path,
    output: &Path,
    peer: &Peer,
    run: &RunContext,
) -> AnyhowResult<Scalars> {
    let fixture = root.join(FIXTURES).join("cip-scalar-reference");
    let spec = Specification::open(&fixture)?;
    let cmake_guard = fixture.join("loopback.cmake");
    verify_file(&cmake_guard, LISTENER_BUILD)?;
    let guard = fixture.join("loopback.h");
    verify_file(&guard, LOOPBACK)?;
    let path = guard.to_str().context("Non-Unicode loopback header")?;
    let flags = format!("-DCMAKE_PROJECT_INCLUDE={}", cmake_guard.display());
    let mut build = Build::new(work, run)?;
    let source = build.fetch(NATIVE)?;
    spec.original(source.original())?;
    let mut variants = BTreeMap::new();
    let mut startup = BTreeMap::new();
    let version = build.tool(
        work,
        "cmake-version",
        "cmake",
        &["--version"],
        Duration::from_secs(15),
    )?;
    let cmake = fs::read_to_string(version)?;
    for format in Format::ALL {
        let folder = work.join(format.label());
        fs::create_dir(&folder)?;
        let tree = folder.join("source");
        source.stage(&tree)?;
        spec.original(&tree)?;
        for &patch in format.patches() {
            build.apply(
                &tree,
                &fixture.join(patch),
                spec.patches.get(patch).context("Unpinned scalar patch")?,
            )?;
        }
        let postimages = format.postimages();
        let check = || -> AnyhowResult<()> {
            verify_file(&guard, LOOPBACK)?;
            verify_file(&cmake_guard, LISTENER_BUILD)?;
            verify_file(&tree.join("src/tools/ab_server/socket.c"), SOCKET)?;
            for (name, sha) in &postimages {
                verify_file(&tree.join(name), sha)?;
            }
            for (name, sha) in LICENSES {
                verify_file(&tree.join(name), sha)?;
            }
            Ok(())
        };
        check()?;
        build.tool(
            &folder,
            "configure",
            "cmake",
            &[
                "-G",
                "Unix Makefiles",
                "-S",
                "source",
                "-B",
                "build",
                "-DCMAKE_BUILD_TYPE=MinSizeRel",
                "-DBUILD_EXAMPLES=OFF",
                "-DBUILD_TESTS=ON",
                "-DCMAKE_EXPORT_COMPILE_COMMANDS=ON",
                &flags,
            ],
            Duration::from_secs(120),
        )?;
        build.tool(
            &folder,
            "build",
            "cmake",
            &[
                "--build",
                "build",
                "--target",
                "ab_server",
                "--parallel",
                "1",
            ],
            Duration::from_secs(240),
        )?;
        check()?;
        let compile: Vec<Value> = read_json(&folder.join("build/compile_commands.json"))?;
        let mut socket = compile
            .iter()
            .filter(|command| command["file"] == json!(tree.join("src/tools/ab_server/socket.c")));
        let arguments = socket
            .next()
            .and_then(|row| row["command"].as_str())
            .context("Missing compiled listener")?;
        ensure!(
            socket.next().is_none()
                && (arguments.contains(&format!("-include \"{path}\" "))
                    || arguments.contains(&format!("-include {path} "))),
            "Scalar listener did not use the private loopback include"
        );
        let dep = folder.join("build/src/tools/ab_server/CMakeFiles/ab_server.dir/socket.c.o.d");
        ensure!(
            fs::read_to_string(dep)?
                .replace("\\ ", " ")
                .lines()
                .any(|line| line
                    .trim()
                    .trim_end_matches('\\')
                    .trim()
                    .split(' ')
                    .any(|name| name == path)
                    || line.trim().trim_end_matches('\\').trim() == path),
            "Compiled scalar listener did not consume loopback header"
        );
        let binary = format.filename();
        let sha256 = copy_file(
            &folder.join("build/bin_dist/ab_server"),
            &output.join(&binary),
            true,
        )?;
        let dir = folder.join("startup");
        fs::create_dir(&dir)?;
        let port = peer.select_port(&dir, run)?;
        let mut spec = CommandSpec::new(&output.join(&binary), &dir, Duration::from_secs(15))?;
        spec.command()
            .args(["--plc=ControlLogix", "--path=1,0"])
            .arg(format!("--port={port}"))
            .arg("--tag=Counter:DINT[1]");
        // The upstream process installs SIGINT only. A bounded startup probe retires it with SIGTERM.
        let (connection, retired) = spec.with_service(
            run,
            &dir.join("reference"),
            &[],
            ServiceExit::ReissuedTerm,
            |scope, _| {
                let mut probe = peer.command(&dir, Duration::from_secs(8))?;
                probe.command().arg("reference-ready");
                let result = probe.run(scope, &dir.join("observe"), &[])?;
                result.require_success()?;
                ensure!(
                    read_json::<u16>(
                        &result
                            .log
                            .as_ref()
                            .context("Missing listener readiness")?
                            .path
                    )? == port,
                    "Mismatched scalar listener"
                );
                Ok(result)
            },
        )?;
        startup.insert(
            format,
            json!({"port":port,"connect":connection,"retirement":retired}),
        );
        variants.insert(
            format,
            Variant {
                binary,
                sha256,
                source_files: postimages,
                licenses: BTreeMap::from(LICENSES),
                patches: format.patches(),
            },
        );
    }
    source.recheck(&mut build)?;
    spec.original(source.original())?;
    Specification::open(&fixture)?;
    let index = output.join(SCALAR_MANIFEST);
    receipts::terminal(
        &index,
        &json!({"commit":source.pin.commit,"archive_sha256":source.sha256,
        "listener_build_sha256":LISTENER_BUILD,"loopback_header_sha256":LOOPBACK,"socket_source_sha256":SOCKET,"fixture_spec_sha256":NATIVE_SPEC,"identity":spec.identity,"toolchain":cmake.trim(),"original_files":spec.original_files,
        "patches":spec.patches,"variants":variants,"startup":startup,"scope":spec.scope,"steps":build.steps}),
    )?;
    Scalars::open(output.to_owned(), digest(&index)?)
}
