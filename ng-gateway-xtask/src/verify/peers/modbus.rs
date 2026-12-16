//! Build both libmodbus applications from one verified static library.
use super::source::{extract, verify_file, Build};
use crate::{
    package::native::{ImageKind, Target},
    verify::{
        abi::digest,
        evidence::decode,
        execution::{CommandSpec, RunContext, ServiceExit},
    },
};
use anyhow::{ensure, Result as AnyhowResult};
use flate2::bufread::GzDecoder;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    fs::{self, File},
    io::{BufReader, Read},
    path::Path,
    thread,
    time::Duration,
};

pub(in crate::verify) const VERSION: &str = "3.2.0";
pub(super) const ARCHIVE: &str = "72239f319b9b8483e3d393c5a60865d734fcff18a8abbb2486e389834a2f6ef1";
pub(super) const LICENSE: &str = "dc626520dcd53a22f727af3ee42c770e56c97a64fe3adb063799d8ab032fe551";
pub(in crate::verify) const DRIVER: &str = "modbus-driver-peer";

pub(super) const HOST_SOURCE: &str = "ng-gateway-xtask/tests/fixtures/peers/modbus_tcp.c";
pub(super) const DRIVER_SOURCE: &str =
    "ng-gateway-southward/modbus/tests/fixtures/reference_peer.c";

pub(super) fn release_url() -> String {
    format!("https://github.com/stephane/libmodbus/releases/download/v{VERSION}/libmodbus-{VERSION}.tar.gz")
}

pub(super) fn gateway() -> String {
    format!("libmodbus-{VERSION}-peer")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Startup {
    library: String,
    mode: String,
    port: u16,
    fixture: Option<String>,
}

/// Neither port choice nor protocol messages are inferred from the executable's name.
fn preflight(file: &Path, dir: &Path, driver: bool, run: &RunContext) -> AnyhowResult<Value> {
    let mut command = CommandSpec::new(file, dir, Duration::from_secs(15))?;
    command.limit_output(4096)?;
    let path = dir.join("ready.stdout");
    let (port, terminal) = command.with_service(
        run,
        &dir.join("ready"),
        &[],
        ServiceExit::ReissuedTerm,
        |scope, _| {
            let until = scope.bounded(Duration::from_secs(5))?;
            loop {
                until.check_active()?;
                if path.try_exists()? {
                    let mut data = Vec::new();
                    File::open(&path)?.take(4097).read_to_end(&mut data)?;
                    ensure!(data.len() <= 4096, "Excessive Modbus readiness");
                    if data.ends_with(b"\n") {
                        let row: Startup = decode(data.as_slice())?;
                        ensure!(
                            row.port > 0
                                && row.library == VERSION
                                && row.mode == "tcp"
                                && row.fixture.as_deref()
                                    == driver.then_some("modbus-driver-reference"),
                            "Incorrect Modbus reference role"
                        );
                        return Ok(row.port);
                    }
                }
                thread::sleep(Duration::from_millis(10));
            }
        },
    )?;
    Ok(json!({"port":port,"library":VERSION,"termination":terminal}))
}

pub(super) fn prepare(
    root: &Path,
    work: &Path,
    output: &Path,
    run: &RunContext,
) -> AnyhowResult<Value> {
    let mut build = Build::new(work, run)?;
    let package = format!("libmodbus-{VERSION}");
    let url = release_url();
    let archive = build.download(&url, "libmodbus.tar.gz", 8 * 1024 * 1024)?;
    verify_file(&archive, ARCHIVE)?;
    let unpacked = work.join("extracted");
    let mut reader = GzDecoder::new(BufReader::new(File::open(&archive)?));
    extract(&mut reader, &unpacked, None)?;
    ensure!(
        reader.into_inner().read(&mut [0])? == 0 && unpacked.read_dir()?.count() == 1,
        "Additional Modbus archive payload"
    );
    let tree = unpacked.join(&package);
    verify_file(&tree.join("COPYING.LESSER"), LICENSE)?;
    let mut configure = CommandSpec::new(&tree.join("configure"), &tree, Duration::from_secs(180))?;
    configure
        .command()
        .args(["--disable-shared", "--enable-static"]);
    build.execute("configure", configure)?;
    build.tool(
        &tree,
        "compile-library",
        "make",
        &["-C", "src", "-j", "1"],
        Duration::from_secs(240),
    )?;
    let include = tree.join("src");
    let library = include.join(".libs/libmodbus.a");
    let before = digest(&library)?;
    let compiler = build.tool(
        work,
        "cc-version",
        "cc",
        &["--version"],
        Duration::from_secs(15),
    )?;
    let mut programs = json!({});
    let host = gateway();
    for (name, relative) in [(host.as_str(), HOST_SOURCE), (DRIVER, DRIVER_SOURCE)] {
        let source = root.join(relative);
        let sha = digest(&source)?;
        verify_file(&source, &sha)?;
        let dir = work.join(name);
        fs::create_dir(&dir)?;
        let binary = output.join(name);
        ensure!(
            !binary.try_exists()? && !binary.is_symlink(),
            "Modbus destination already in use"
        );
        let mut compiler = CommandSpec::tool("cc", &dir, Duration::from_secs(120))?;
        compiler
            .command()
            .args(["-std=c11", "-O2", "-I"])
            .arg(&include)
            .arg(&source)
            .arg(&library)
            .arg("-o")
            .arg(&binary);
        build.execute("compile-application", compiler)?;
        verify_file(&source, &sha)?;
        let image = digest(&binary)?;
        Target::host()?.verify(&mut File::open(&binary)?, ImageKind::Program)?;
        let proof = preflight(&binary, &dir, name == DRIVER, run)?;
        verify_file(&binary, &image)?;
        programs[name] =
            json!({"sha256":image,"fixture":relative,"fixture_sha256":sha,"startup":proof});
    }
    verify_file(&library, &before)?;
    verify_file(&archive, ARCHIVE)?;
    verify_file(&tree.join("COPYING.LESSER"), LICENSE)?;
    Ok(
        json!({"programs":programs,"source":url,"archive_sha256":ARCHIVE,"version":VERSION,"license_sha256":LICENSE,
        "library_sha256":before,"compiler":fs::read_to_string(compiler)?.trim(),"steps":build.steps}),
    )
}
