//! Verify the actual Homebrew archive and exercise an isolated installation twice.
use super::{filenames, payload::Payload, Artifact, GatewayVersion, Package};
use crate::{
    package::native::Target,
    verify::{
        abi::digest,
        execution::{CommandSpec, RunContext, ServiceExit},
        peer::Peer,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use flate2::bufread::GzDecoder;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs::{self, File, Permissions},
    io::{self, BufReader, Read, Write},
    os::unix::fs::{symlink, MetadataExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    thread,
    time::{Duration, Instant},
};
use tar::Archive;
use toml_edit::{value, DocumentMut, Table};

const MAX_BYTES: u64 = 1024 * 1024 * 1024;

/// Extract only ordinary single-root members into a new, private directory.
fn expand(file: &Path, work: &Path, name: &str) -> AnyhowResult<PathBuf> {
    let meta = file.symlink_metadata()?;
    ensure!(
        meta.is_file() && meta.len() > 0 && meta.len() <= MAX_BYTES,
        "Invalid tarball size"
    );
    let dest = work.join("unpacked");
    fs::create_dir(&dest)?;
    let input = BufReader::new(File::open(file)?);
    let decoder = GzDecoder::new(input);
    let mut archive = Archive::new(decoder.take(MAX_BYTES + 1));
    let mut seen = BTreeSet::new();
    let mut bytes = 0u64;
    for entry in archive.entries()? {
        let mut entry = entry?;
        let relative = entry.path()?.into_owned();
        let mut components = relative.components();
        ensure!(
            components.next() == Some(Component::Normal(name.as_ref()))
                && components.all(|c| matches!(c, Component::Normal(_)))
                && seen.len() < 128
                && seen.insert(
                    relative
                        .to_str()
                        .context("Invalid package path")?
                        .trim_end_matches('/')
                        .to_lowercase()
                )
                && entry.link_name_bytes().is_none(),
            "Unexpected, repeated or linked package entry"
        );
        let path = dest.join(&relative);
        let mode = entry.header().mode()?;
        if entry.header().entry_type().is_dir() {
            ensure!(
                entry.size() == 0 && mode & 0o7022 == 0,
                "Unsafe package directory"
            );
            fs::create_dir_all(&path)?;
        } else {
            let len = entry.size();
            bytes = bytes
                .checked_add(len)
                .context("Excessive package content")?;
            ensure!(
                entry.header().entry_type().is_file()
                    && (1..=MAX_BYTES / 2).contains(&len)
                    && bytes <= MAX_BYTES
                    && matches!(mode, 0o644 | 0o755),
                "Unexpected package entry or mode"
            );
            fs::create_dir_all(path.parent().context("Missing member parent")?)?;
            let mut output = File::create_new(&path)?;
            ensure!(
                io::copy(&mut entry, &mut output)? == len,
                "Truncated package file"
            );
            output.set_permissions(Permissions::from_mode(mode))?;
        }
    }
    let mut input = archive.into_inner();
    let mut tail = Vec::new();
    (&mut input).take(1024 * 1024 + 1).read_to_end(&mut tail)?;
    let mut after = [0; 1];
    ensure!(
        input.limit() > 0
            && (512..=1024 * 1024).contains(&tail.len())
            && tail.len().is_multiple_of(512)
            && tail.iter().all(|&b| b == 0)
            && input.into_inner().into_inner().read(&mut after)? == 0,
        "Invalid tarball trailer"
    );
    let root = dest.join(name);
    for dir in [
        "data",
        "certs",
        "pki/own",
        "pki/private",
        "bin",
        "drivers/builtin",
        "plugins/builtin",
        "libexec",
    ] {
        ensure!(root.join(dir).is_dir(), "Missing Homebrew directory {dir}");
    }
    Ok(root)
}

/// Use the same relative runtime layout and original validator as the installed formula.
fn configure(
    root: &Path,
    package: &Path,
    work: &Path,
    port: u16,
    run: &RunContext,
) -> AnyhowResult<PathBuf> {
    for leaf in [
        "data",
        "certs",
        "pki/own",
        "pki/private",
        "drivers",
        "plugins",
    ] {
        fs::create_dir_all(work.join(leaf))?;
    }
    for relative in ["drivers/builtin", "plugins/builtin"] {
        symlink(package.join(relative), work.join(relative))?;
    }
    let mut verify = CommandSpec::tool("bash", work, Duration::from_secs(40))?;
    verify
        .command()
        .arg(package.join("libexec/verify-builtin.sh"))
        .arg("--runtime")
        .arg(package)
        .arg(work);
    verify
        .run(run, &work.join("runtime"), &[])?
        .require_success()?;
    let mut render = CommandSpec::tool("ruby", work, Duration::from_secs(15))?;
    render
        .command()
        .arg("-r")
        .arg(root.join("deploy/homebrew/scripts/gateway_config.rb"))
        .args([
            "-e",
            "print NgGatewayHomebrewConfig.render(File.read(ARGV.fetch(0)), ARGV.fetch(1))",
        ])
        .arg(package.join("gateway.toml"))
        .arg(package.join("libexec/xmllint"));
    let template = render.run(run, &work.join("render"), &[])?;
    template.require_success()?;
    let mut config = fs::read_to_string(template.log.context("Missing Homebrew config")?.path)?
        .parse::<DocumentMut>()?;
    ensure!(
        config["general"]["runtime_dir"].as_str() == Some(".")
            && config["general"]["engineering"]["validator_path"].as_str()
                == package.join("libexec/xmllint").to_str()
            && config["web"]["ui"]["mode"].as_str() == Some("embedded"),
        "Wrong packaged defaults"
    );
    config["web"]["host"] = value("127.0.0.1");
    config["web"]["port"] = value(i64::from(port));
    config["web"]["tls"] = toml_edit::Item::Table(Table::new());
    config["web"]["tls"]["mode"] = value("disabled");
    let path = work.join("gateway.toml");
    File::create_new(&path)?.write_all(config.to_string().as_bytes())?;
    Ok(path)
}

fn fetch(
    run: &RunContext,
    peer: &Peer,
    work: &Path,
    path: &str,
    stem: &Path,
) -> AnyhowResult<(u16, Vec<u8>)> {
    let mut spec = peer.command(work, Duration::from_secs(16))?;
    spec.command().arg("gateway-http");
    let input = json!({"method":"GET","path":path});
    let result = spec.run(run, stem, &serde_json::to_vec(&input)?)?;
    result.require_success()?;
    let bytes = fs::read(result.log.context("Missing loopback response")?.path)?;
    let end = bytes
        .iter()
        .position(|&b| b == b'\n')
        .context("No HTTP status")?;
    Ok((
        std::str::from_utf8(&bytes[..end])?.parse()?,
        bytes[end + 1..].to_vec(),
    ))
}

fn exercise(
    root: &Path,
    package: &Path,
    work: &Path,
    index: &str,
    run: &RunContext,
) -> AnyhowResult<Value> {
    fs::create_dir(work)?;
    let mut probe = CommandSpec::new(
        &package.join("bin/ng-gateway-bin"),
        work,
        Duration::from_secs(15),
    )?;
    probe.command().arg("--version");
    let observed = probe.run(run, &work.join("product-version"), &[])?;
    observed.require_success()?;
    let binary_version = fs::read_to_string(observed.log.context("No Homebrew version")?.path)?;
    let peer = Peer::build(root, work, run)?;
    let selected = peer.select_port(work, run)?;
    let config = configure(root, package, work, selected, run)?;
    let configured = digest(&config)?;
    let launch = |init: bool| -> AnyhowResult<CommandSpec> {
        let mut host = CommandSpec::new(
            &package.join("bin/ng-gateway-bin"),
            work,
            Duration::from_secs(75),
        )?;
        host.command()
            .env("HOME", work)
            .env("RUST_LOG", "warn")
            .arg("--config")
            .arg(&config);
        if init {
            host.command().arg("--init-empty");
        }
        Ok(host)
    };
    launch(true)?
        .run(run, &work.join("init"), &[])?
        .require_success()?;
    let database = work.join("data/ng-gateway.db");
    let identity = |path: &Path| -> AnyhowResult<(u64, u64)> {
        let meta = path.symlink_metadata()?;
        ensure!(
            meta.is_file() && meta.len() > 0 && path.canonicalize()? == path,
            "Unsafe or empty database"
        );
        Ok((meta.dev(), meta.ino()))
    };
    let original = identity(&database)?;
    let mut sessions = Vec::new();
    for role in ["installed", "reopened"] {
        let (html, outcome) = launch(false)?.with_service(
            run,
            &work.join(role),
            &[],
            ServiceExit::Success,
            |scope, _| {
                let start = Instant::now();
                for count in 0..200 {
                    let (status, _) = fetch(
                        scope,
                        &peer,
                        work,
                        "/health/ready",
                        &work.join(format!("{role}-ready-{count}")),
                    )?;
                    if status == 200 {
                        let (code, html) = fetch(
                            scope,
                            &peer,
                            work,
                            "/index.html",
                            &work.join(format!("{role}-ui")),
                        )?;
                        let hash = hex::encode(Sha256::digest(&html));
                        ensure!(
                            code == 200 && hash == index,
                            "Package served the wrong embedded UI"
                        );
                        return Ok(hash);
                    }
                    ensure!(
                        matches!(status, 0 | 503) && start.elapsed() < Duration::from_secs(40),
                        "Installed host did not become ready: {status}"
                    );
                    thread::sleep(Duration::from_millis(120));
                }
                anyhow::bail!("Readiness request budget exhausted")
            },
        )?;
        ensure!(
            identity(&database)? == original && configured == digest(&config)?,
            "Database or configuration replaced"
        );
        sessions.push(
            json!({"role":role,"ready":200,"index_sha256":html,"exit_code":outcome.facts.exit_code,
            "log_sha256":outcome.log.context("Missing Gateway log")?.sha256,
            "configuration_sha256":configured,"database":original}),
        );
    }
    Ok(
        json!({"sessions":sessions,"peer_sha256":peer.sha256,"binary_version":binary_version.trim_end()}),
    )
}

pub(super) fn capture(
    root: &Path,
    work: &Path,
    target: Target,
    tree: &str,
    index: &str,
    run: &RunContext,
    version: &GatewayVersion,
) -> AnyhowResult<Package> {
    let out = work.join("tarballs");
    ensure!(!target.linux(), "Homebrew requires Darwin");
    let arch = target.package_arch();
    let mut spec = super::packager(root, work)?;
    spec.command()
        .arg("deploy/homebrew/scripts/package-tarball.sh")
        .env("VERSION", version.to_string())
        .env("OUT_DIR", &out)
        .env("WITHOUT_UI", "1")
        .env("TARGET_TRIPLE", target.triple())
        .env("ARCH", arch);
    spec.run(run, &work.join("package"), &[])?
        .require_success()?;
    let filename = filenames(target, version)
        .remove(&Artifact::Homebrew)
        .context("Missing Homebrew archive")?;
    let stem = filename
        .strip_suffix(".tar.gz")
        .context("Wrong Homebrew suffix")?;
    let archive = out.join(&filename);
    let check = out.join(format!("{filename}.sha256"));
    let sha256 = digest(&archive)?;
    ensure!(
        out.read_dir()?.count() == 2
            && check.symlink_metadata()?.is_file()
            && fs::read_to_string(&check)? == format!("{sha256}\n"),
        "Unexpected Homebrew archive or checksum"
    );
    let unpacked = expand(&archive, work, stem)?;
    let payload = Payload::inspect(
        root,
        &unpacked,
        Artifact::Homebrew,
        target,
        tree,
        &work.join("validator"),
        run,
    )?;
    let test = exercise(root, &unpacked, &work.join("first-install"), index, run)?;
    payload.unchanged(&unpacked, Artifact::Homebrew)?;
    ensure!(
        digest(&archive)? == sha256,
        "Homebrew archive changed during installation"
    );
    Ok(Package {
        format: Artifact::Homebrew,
        filename,
        sha256,
        bytes: archive.metadata()?.len(),
        payload,
        validation: json!({"startup":test,"checksum_sha256":digest(&check)?}),
    })
}
