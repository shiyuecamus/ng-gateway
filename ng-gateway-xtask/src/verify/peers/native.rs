//! Build independently implemented IEC 104, OpenDNP3 and Snap7 protocol endpoints.
use super::source::{verify_file, Build, Pin};
use crate::{
    package::native::{ImageKind, Target},
    verify::{
        abi::digest,
        evidence::decode,
        execution::{CommandSpec, RunContext, ServiceExit},
        peer::Peer,
        terminal,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    thread,
    time::Duration,
};
use zip::ZipArchive;

pub(super) const IEC104: Pin = Pin {
    repository: "https://github.com/mz-automation/lib60870.git",
    commit: "7a388e3e133999e1ca77ba7521d55d074b7cd2bc",
};
pub(super) const DNP3: Pin = Pin {
    repository: "https://github.com/dnp3/opendnp3.git",
    commit: "26b4c01e4839bbbda8866655e086471c4917ee53",
};
pub(super) const S7_URL: &str =
    "https://downloads.sourceforge.net/project/snap7/1.4.2/snap7-full-1.4.2.7z";
pub(super) const S7_HASH: &str = "1f4270cde8684957770a10a1d311c226e670d9589c69841a9012e818f7b9f80e";
pub(super) const S7_LICENSE: &str =
    "ea7d049c7705dc13afc202dd18e1827f3484f8212fd3fa7b82fc4a0c363432c9";
pub(super) const IEC104_LICENSE: &str =
    "8ceb4b9ee5adedde47b31e975c1d90c73ad27b6b165a1dcd80c7c545eb65b903";
pub(super) const DNP3_LICENSE: &str =
    "cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30";
pub(super) const DNP3_FIXTURE: &str = "ng-gateway-southward/dnp3/tests/fixtures/reference_peer.cpp";
pub(super) const S7_FIXTURE: &str = "ng-gateway-southward/s7/tests/fixtures/snap7_peer.c";
const SHORT: Duration = Duration::from_secs(15);
const COMPILE: Duration = Duration::from_secs(180);

fn one_library(dir: &Path, name: &str) -> AnyhowResult<PathBuf> {
    let mut directories = vec![dir.to_owned()];
    let mut library = None;
    while let Some(folder) = directories.pop() {
        for item in fs::read_dir(folder)? {
            let entry = item?;
            if entry.file_type()?.is_dir() {
                directories.push(entry.path());
            } else if entry.file_name().to_string_lossy().ends_with(name) {
                ensure!(
                    entry.file_type()?.is_file() && library.replace(entry.path()).is_none(),
                    "Ambiguous reference library {name}"
                );
            }
        }
    }
    library.with_context(|| format!("No reference library {name}"))
}

fn compiler(build: &mut Build<'_>, tool: &str) -> AnyhowResult<String> {
    let output = build.tool(build.work, "version", tool, &["--version"], SHORT)?;
    Ok(terminal::log(&output)?.trim().to_owned())
}

fn verify_program(path: &Path) -> AnyhowResult<String> {
    ensure!(
        path.is_file() && path.canonicalize()? == path,
        "Redirected reference executable"
    );
    Target::host()?.verify(&mut File::open(path)?, ImageKind::Program)?;
    digest(path)
}

pub(super) fn iec104(
    root: &Path,
    work: &Path,
    out: &Path,
    peer: &Peer,
    run: &RunContext,
) -> AnyhowResult<Value> {
    let mut build = Build::new(work, run)?;
    let archive = build.fetch(IEC104)?;
    let tree = work.join("source");
    archive.stage(&tree)?;
    let license = IEC104_LICENSE;
    verify_file(&tree.join("COPYING"), license)?;
    let version = compiler(&mut build, "cc")?;
    build.tool(
        work,
        "configure",
        "cmake",
        &[
            "-S",
            "source/lib60870-C",
            "-B",
            "build",
            "-DCMAKE_POLICY_VERSION_MINIMUM=3.5",
            "-DBUILD_EXAMPLES=OFF",
            "-DBUILD_TESTS=OFF",
        ],
        COMPILE,
    )?;
    build.tool(
        work,
        "compile-lib60870",
        "cmake",
        &["--build", "build", "--parallel", "1"],
        COMPILE,
    )?;
    let library = one_library(&work.join("build"), "60870.a")?;
    let original = digest(&library)?;
    let source = tree.join("lib60870-C");
    let mut programs = json!({});
    for name in ["reference_peer", "interrogation_peer", "cadence_peer"] {
        let dir = work.join(name);
        fs::create_dir(&dir)?;
        let application = format!("iec104-{name}");
        let exe = out.join(&application);
        let fixture = format!("ng-gateway-protocols/iec104/tests/fixtures/{name}.c");
        let input = root.join(&fixture);
        let fixture_sha = digest(&input)?;
        let mut cc = CommandSpec::tool("cc", &dir, COMPILE)?;
        cc.command().args(["-std=c11", "-O2"]);
        for folder in ["src/inc/api", "src/hal/inc", "config"] {
            cc.command().arg("-I").arg(source.join(folder));
        }
        cc.command()
            .arg(&input)
            .arg(&library)
            .arg("-lpthread")
            .arg("-o")
            .arg(&exe);
        build.execute("compile-iec104", cc)?;
        let sha = verify_program(&exe)?;
        let address = peer.select_port(&dir, run)?;
        let stem = dir.join("startup");
        let mut command = CommandSpec::new(&exe, &dir, SHORT)?;
        command.command().arg(address.to_string()).arg("1");
        let (_, terminal) =
            command.with_service(run, &stem, &[], ServiceExit::Success, |owner, _| {
                let until = owner.bounded(Duration::from_secs(5))?;
                loop {
                    until.check_active()?;
                    let path = stem.with_extension("stdout");
                    if path.try_exists()? {
                        let mut first = Vec::new();
                        File::open(path)?.take(6).read_to_end(&mut first)?;
                        if first == b"ready\n" {
                            break;
                        }
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Ok(())
            })?;
        verify_file(&input, &fixture_sha)?;
        verify_file(&exe, &sha)?;
        programs[application] =
            json!({"sha256":sha,"fixture":fixture,"fixture_sha256":fixture_sha,"startup":terminal});
    }
    archive.recheck(&mut build)?;
    verify_file(&library, &original)?;
    Ok(
        json!({"programs":programs,"source":archive.pin,"version":"2.4.1","license_sha256":license,
        "archive_sha256":archive.sha256,"library_sha256":original,"compiler":version,"steps":build.steps}),
    )
}

pub(super) fn check_headers(headers: &Value) -> AnyhowResult<()> {
    ensure!(
        headers
            .as_object()
            .is_some_and(|items| items.len() == HEADERS.len()),
        "Wrong number of OpenDNP3 dependency archives"
    );
    for dependency in &HEADERS {
        let item = &headers[dependency.package];
        ensure!(
            item["source"] == dependency.url() && item["sha256"] == dependency.sha256,
            "Unregistered OpenDNP3 header {}",
            dependency.package
        );
    }
    Ok(())
}

struct Dependency {
    package: &'static str,
    org: &'static str,
    revision: &'static str,
    sha256: &'static str,
}

const HEADERS: [Dependency; 3] = [
    Dependency {
        package: "asio",
        org: "chriskohlhoff",
        revision: "asio-1-16-0",
        sha256: "18883c350558eadf91218ae5ce9a8f8f85099c2f036c1c8579fb639092e928c5",
    },
    Dependency {
        package: "exe4cpp",
        org: "automatak",
        revision: "fb878a4de598ba9d6e4338afebf83f96e03af1b8",
        sha256: "2a8a2c7d9982f54858b92c03cff91ef433907472039f8e61ff7c9f9b3d48db6c",
    },
    Dependency {
        package: "ser4cpp",
        org: "automatak",
        revision: "3c449734dc530a8f465eb0982de29165cc4e23d5",
        sha256: "5a78f83de2d70bdf4be2ab607bc4416c6866ce64a257a8f19948cf5746762f6e",
    },
];

impl Dependency {
    fn url(&self) -> String {
        format!(
            "https://github.com/{}/{}/archive/{}.zip",
            self.org, self.package, self.revision
        )
    }

    fn unpack(&self, tree: &Path, build: &mut Build<'_>) -> AnyhowResult<PathBuf> {
        let description = tree.join("deps").join(format!("{}.cmake", self.package));
        let declaration = fs::read_to_string(description)?;
        let url = self.url();
        ensure!(
            declaration
                .lines()
                .filter_map(|line| line.trim().strip_prefix("URL "))
                .map(str::trim)
                .eq([url.as_str()]),
            "Different upstream DNP3 dependency"
        );
        let source = build.download(&url, &format!("{}.zip", self.package), 32 * 1024 * 1024)?;
        verify_file(&source, self.sha256)?;
        let folder = format!("{}-{}", self.package, self.revision);
        let mut zip = ZipArchive::new(File::open(&source)?)?;
        ensure!(
            (1..=4096).contains(&zip.len()),
            "Unexpected DNP3 archive size"
        );
        let mut names = BTreeSet::new();
        let mut bytes = 0_u64;
        for i in 0..zip.len() {
            let member = zip.by_index(i)?;
            let name = member
                .enclosed_name()
                .context("Invalid DNP3 dependency path")?;
            ensure!(
                name.starts_with(&folder)
                    && !member.is_symlink()
                    && names.insert(name.to_string_lossy().to_lowercase()),
                "Misdirected or repeated DNP3 dependency member"
            );
            let file = build.work.join(&name);
            if member.is_dir() {
                ensure!(member.size() == 0, "Nonempty archive directory");
                fs::create_dir_all(file)?;
            } else {
                ensure!(member.is_file(), "Invalid ZIP type");
                bytes = bytes
                    .checked_add(member.size())
                    .context("Unbounded C++ archive")?;
                ensure!(
                    bytes <= 32 * 1024 * 1024,
                    "DNP3 dependency exceeded its budget"
                );
                fs::create_dir_all(file.parent().context("Missing include directory")?)?;
                let mut output = File::create_new(file)?;
                let size = member.size();
                ensure!(
                    io::copy(&mut member.take(size + 1), &mut output)? == size,
                    "Truncated dependency"
                );
            }
        }
        verify_file(&source, self.sha256)?;
        Ok(build.work.join(folder))
    }
}

pub(super) fn dnp3(
    root: &Path,
    work: &Path,
    out: &Path,
    peer: &Peer,
    run: &RunContext,
) -> AnyhowResult<Value> {
    let mut build = Build::new(work, run)?;
    let archive = build.fetch(DNP3)?;
    let tree = work.join("source");
    archive.stage(&tree)?;
    let license = DNP3_LICENSE;
    verify_file(&tree.join("LICENSE"), license)?;
    let version = compiler(&mut build, "c++")?;
    let mut configure = CommandSpec::tool("cmake", work, COMPILE)?;
    configure.command().args([
        "-S",
        "source",
        "-B",
        "build",
        "-DCMAKE_BUILD_TYPE=Release",
        "-DDNP3_STATIC_LIBS=ON",
        "-DCMAKE_POLICY_VERSION_MINIMUM=3.5",
        "-DDNP3_EXAMPLES=OFF",
        "-DDNP3_TESTS=OFF",
    ]);
    let mut headers = json!({});
    for dependency in &HEADERS {
        let unpacked = dependency.unpack(&tree, &mut build)?;
        configure.command().arg(format!(
            "-DFETCHCONTENT_SOURCE_DIR_{}={}",
            dependency.package.to_uppercase(),
            unpacked.display()
        ));
        headers[dependency.package] = json!({"source":dependency.url(),"sha256":dependency.sha256});
    }
    build.execute("configure", configure)?;
    build.tool(
        work,
        "compile-opendnp3",
        "cmake",
        &[
            "--build",
            "build",
            "--target",
            "opendnp3",
            "--parallel",
            "1",
        ],
        Duration::from_secs(900),
    )?;
    let library = one_library(&work.join("build"), "libopendnp3.a")?;
    let library_sha = digest(&library)?;
    let fixture = DNP3_FIXTURE;
    let source = root.join(fixture);
    let fixture_sha = digest(&source)?;
    let exe = out.join("opendnp3-peer");
    let mut command = CommandSpec::tool("c++", work, COMPILE)?;
    command
        .command()
        .args(["-std=c++14", "-O2", "-I"])
        .arg(tree.join("cpp/lib/include"))
        .arg(&source)
        .arg(&library)
        .args(["-lpthread", "-o"])
        .arg(&exe);
    build.execute("link-peer", command)?;
    let hash = verify_program(&exe)?;
    let selected = peer.select_port(work, run)?;
    let mut probe = CommandSpec::new(&exe, work, SHORT)?;
    probe.command().arg(selected.to_string());
    let status = probe.run(run, &work.join("preflight"), b"stop\n")?;
    status.require_success()?;
    let output = terminal::log(&status.log.as_ref().context("Missing DNP3 response")?.path)?;
    let events = output
        .lines()
        .map(|line| decode::<Value>(line.as_bytes()))
        .collect::<AnyhowResult<Vec<_>>>()?;
    ensure!(
        events
            .iter()
            .filter(|row| row["library"] == "OpenDNP3-3.1.2" && row["port"] == selected)
            .count()
            == 1
            && events
                .last()
                .is_some_and(|last| last["stage"] == "closed" && last["active"] == 0),
        "DNP3 preflight did not retire the selected listener"
    );
    archive.recheck(&mut build)?;
    verify_file(&library, &library_sha)?;
    verify_file(&exe, &hash)?;
    verify_file(&source, &fixture_sha)?;
    Ok(
        json!({"programs":{"opendnp3-peer":{"sha256":hash,"fixture":fixture,"fixture_sha256":fixture_sha,"startup":status}},
        "headers":headers,"compiler":version,"library_sha256":library_sha,"version":"3.1.2","license_sha256":license,
        "source":archive.pin,"archive_sha256":archive.sha256,"steps":build.steps}),
    )
}

pub(super) fn s7_library(target: Target) -> &'static str {
    if !target.linux() {
        "libsnap7.dylib"
    } else {
        "libsnap7.so"
    }
}

pub(super) fn s7(
    root: &Path,
    work: &Path,
    out: &Path,
    peer: &Peer,
    run: &RunContext,
) -> AnyhowResult<Value> {
    let mut build = Build::new(work, run)?;
    let archive = build.download(S7_URL, "snap7.7z", 32 * 1024 * 1024)?;
    verify_file(&archive, S7_HASH)?;
    let tar = if cfg!(target_os = "macos") {
        "tar"
    } else {
        "bsdtar"
    };
    let reader = compiler(&mut build, tar)?;
    ensure!(
        reader.starts_with("bsdtar "),
        "Expected libarchive for the pinned Snap7 archive"
    );
    build.tool(
        work,
        "extract-snap7",
        tar,
        &[
            "-xf",
            "snap7.7z",
            "snap7-full-1.4.2/src",
            "snap7-full-1.4.2/examples/plain-c/snap7.h",
            "snap7-full-1.4.2/lgpl-3.0.txt",
        ],
        COMPILE,
    )?;
    let tree = work.join("snap7-full-1.4.2");
    verify_file(&tree.join("lgpl-3.0.txt"), S7_LICENSE)?;
    let mut units = BTreeSet::new();
    let mut includes = Vec::new();
    for name in ["core", "sys", "lib"] {
        let dir = tree.join("src").join(name);
        ensure!(dir.canonicalize()? == dir, "Redirected Snap7 source root");
        for item in dir.read_dir()? {
            let item = item?;
            let path = item.path();
            // The pinned source archive contains one empty IDE history directory.
            if name == "core" && item.file_name() == "__history" {
                ensure!(
                    item.file_type()?.is_dir() && path.read_dir()?.next().is_none(),
                    "Unexpected Snap7 history payload"
                );
                continue;
            }
            ensure!(
                item.file_type()?.is_file(),
                "Unexpected Snap7 member {}",
                path.display()
            );
            if path.extension().is_some_and(|ext| ext == "cpp") {
                units.insert(path);
            }
        }
        includes.push(dir);
    }
    ensure!(units.len() == 12, "Wrong Snap7 translation unit selection");
    let libname = s7_library(Target::host()?);
    let library = out.join(libname);
    let version = compiler(&mut build, "c++")?;
    let mut cpp = CommandSpec::tool("c++", work, COMPILE)?;
    let args = cpp.command().args(["-std=c++11", "-O2", "-fPIC"]);
    if cfg!(target_os = "macos") {
        args.arg("-dynamiclib")
            .arg(format!("-Wl,-install_name,@rpath/{libname}"));
    } else {
        args.arg("-shared").arg(format!("-Wl,-soname,{libname}"));
    }
    for dir in &includes {
        args.arg("-I").arg(dir);
    }
    args.args(&units).args(["-lpthread", "-o"]).arg(&library);
    build.execute("compile-snap7", cpp)?;
    Target::host()?.verify(&mut File::open(&library)?, ImageKind::Library)?;
    let library_sha = digest(&library)?;
    let fixture = S7_FIXTURE;
    let source = root.join(fixture);
    let sha = digest(&source)?;
    let exe = out.join("snap7-peer");
    let mut cc = CommandSpec::tool("cc", work, COMPILE)?;
    let search = if cfg!(target_os = "macos") {
        "@loader_path"
    } else {
        "$ORIGIN"
    };
    cc.command()
        .args(["-std=c11", "-O2", "-I"])
        .arg(tree.join("examples/plain-c"))
        .arg(&source)
        .arg("-L")
        .arg(out)
        .arg("-lsnap7")
        .arg(format!("-Wl,-rpath,{search}"))
        .args(["-ldl", "-o"])
        .arg(&exe);
    build.execute("link-snap7", cc)?;
    let hash = verify_program(&exe)?;
    let selected = peer.select_port(work, run)?;
    let mut probe = CommandSpec::new(&exe, work, SHORT)?;
    probe.command().arg(selected.to_string());
    let terminal = probe.run(run, &work.join("preflight"), b"stop\n")?;
    terminal.require_success()?;
    let log = terminal::log(
        &terminal
            .log
            .as_ref()
            .context("No Snap7 readiness stream")?
            .path,
    )?;
    let mut lines = log.lines();
    let image = lines
        .next()
        .and_then(|line| line.strip_prefix("NATIVE_IDENTITY Snap7 image="))
        .context("Missing Snap7 identity")?;
    ensure!(
        Path::new(image).canonicalize()? == library
            && lines.next() == Some(format!("READY {selected}").as_str())
            && lines.next_back() == Some("NATIVE_TERMINAL server_stopped=true"),
        "Unexpected Snap7 loader or retirement"
    );
    verify_file(&library, &library_sha)?;
    verify_file(&source, &sha)?;
    verify_file(&exe, &hash)?;
    verify_file(&archive, S7_HASH)?;
    Ok(
        json!({"programs":{"snap7-peer":{"sha256":hash,"fixture":fixture,"fixture_sha256":sha,"startup":terminal,"loaded_sha256":library_sha}},
        "archive_sha256":S7_HASH,"source":S7_URL,"version":"1.4.2","license_sha256":S7_LICENSE,
        "extractor":reader,"compiler":version,"library_sha256":library_sha,"steps":build.steps}),
    )
}
