//! Linux distribution managers and a locally exported OCI image on the selected architecture.
use super::{
    filenames,
    payload::{self, Payload},
    Artifact, GatewayVersion, Package,
};
use crate::{
    build_artifacts::is_sha256,
    package::native::Target,
    sdk::oci::{Image, Layout},
    verify::{
        abi::digest,
        docker::{Engine, Guest, LoadedImage},
        evidence::{bounded_bytes, decode, valid_hash},
        execution::{self, ProcessOutcome, RunContext},
        schema_probe::LINUX_PAIR,
        terminal::{ExitPolicy, TerminalState},
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use ng_gateway_ui_artifact::{UiArtifactStore, UiBuildLimits};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::Write,
    path::Path,
    thread::{self, Builder as ThreadBuilder},
    time::{Duration, Instant},
};
use toml_edit::{value, DocumentMut, Item, Table};
use uuid::Uuid;

const DEB_PACKAGES: &[&[&str]] = &[
    &["apt-get", "-o", "APT::Update::Error-Mode=any", "update"],
    &[
        "env",
        "DEBIAN_FRONTEND=noninteractive",
        "apt-get",
        "install",
        "-y",
        "--no-install-recommends",
        "ca-certificates",
        "util-linux",
        "curl",
        "bash",
        "coreutils",
        "systemd",
    ],
];
const RPM_PACKAGES: &[&[&str]] = &[&[
    "dnf",
    "-y",
    "install",
    "--setopt=install_weak_deps=False",
    "ca-certificates",
    "util-linux",
    "curl-minimal",
    "bash",
    "coreutils",
    "rpm",
    "systemd",
]];

fn distro(kind: Artifact, target: Target) -> AnyhowResult<(&'static str, &'static str)> {
    // Official Ubuntu 24.04 and Fedora 44 platform manifests. Never select a moving tag.
    let base = match (kind, target) {
        (Artifact::Deb, Target::LinuxArm) => {
            "ubuntu@sha256:0441d7a15b4d567b3e581c598cea45bd2f38cb2834c3b706550c8bebf075064f"
        }
        (Artifact::Deb, Target::LinuxIntel) => {
            "ubuntu@sha256:b7521181b30c566b297c6b60a0a59124213353c05552c67c76285ffef2866486"
        }
        (Artifact::Rpm, Target::LinuxArm) => {
            "fedora@sha256:4388ba9b8c96a9c1af4026220ac17ea7a577c1352cc8855409e4615b9f1843f9"
        }
        (Artifact::Rpm, Target::LinuxIntel) => {
            "fedora@sha256:b189269dfee735c54ebcd3b4e43ff2dc0d4a4b07855468970217c9df57968eb0"
        }
        _ => anyhow::bail!("Unregistered distribution target"),
    };
    let arch = if kind == Artifact::Deb {
        target.architecture()?
    } else {
        target.machine()
    };
    Ok((base, arch))
}

fn archive(kind: Artifact) -> &'static str {
    if kind == Artifact::Deb {
        "/tmp/gateway.deb"
    } else {
        "/tmp/gateway.rpm"
    }
}

fn guest_digest(guest: &Guest<'_>, path: &str) -> AnyhowResult<String> {
    let text = guest.exec(&["sha256sum", "--", path], 30)?;
    let hash = text
        .strip_suffix(&format!("  {path}"))
        .context("Unexpected guest checksum")?;
    ensure!(is_sha256(hash), "Invalid guest SHA-256");
    Ok(hash.to_owned())
}

fn scripts(root: &Path, guest: &Guest<'_>, kind: Artifact) -> AnyhowResult<Value> {
    let mut result = json!({});
    let input = archive(kind);
    let deb = kind == Artifact::Deb;
    if deb {
        guest.exec(&["dpkg-deb", "--control", input, "/tmp/controls"], 20)?;
    }
    let hooks = if deb {
        [
            ("postinst", "postinstall"),
            ("prerm", "preremove"),
            ("postrm", "postremove"),
        ]
        .as_slice()
    } else {
        [
            ("PREIN", "preremove"),
            ("POSTTRANS", "postinstall"),
            ("PREUN", "preremove"),
            ("POSTUN", "postremove"),
        ]
        .as_slice()
    };
    for (label, name) in hooks {
        let source = root.join(format!("deploy/linux/scripts/hooks/{name}.sh"));
        let wanted = fs::read_to_string(&source)?;
        if deb {
            ensure!(
                guest_digest(guest, &format!("/tmp/controls/{label}"))? == digest(&source)?,
                "Replaced Debian {label}"
            );
        } else {
            let actual =
                guest.exec(&["rpm", "-qp", "--qf", &format!("%{{{label}}}"), input], 15)?;
            let (_, body) = wanted.split_once('\n').context("No RPM scriptlet source")?;
            let setup = if *label == "PREIN" {
                "set -- --stop-gateway"
            } else {
                ""
            };
            let expected=format!(
                "#!/bin/sh\n[ -n \"${{BASH_VERSION:-}}\" ] || exec /bin/bash \"$0\" \"$@\"\n{setup}\n{body}"
            );
            ensure!(actual == expected.trim_end(), "Replaced RPM {label}");
        }
        result[*label] = json!(digest(&source)?);
    }
    Ok(result)
}

fn database(guest: &Guest<'_>, dir: &str) -> AnyhowResult<[u64; 2]> {
    let raw = guest.exec(
        &["stat", "-c", "%d %i", &format!("{dir}/data/ng-gateway.db")],
        10,
    )?;
    let parts = raw
        .split_whitespace()
        .map(str::parse::<u64>)
        .collect::<Result<Vec<_>, _>>()?;
    parts
        .try_into()
        .map_err(|_| anyhow::anyhow!("No unique installed SQLite file"))
}

/// The guest's timeout owns the foreground Gateway and returns its actual status after TERM.
/// The worker thread owns only the Docker client and its bounded capture.
fn boot(
    guest: &Guest<'_>,
    directory: &str,
    binary: &str,
    role: &str,
    index: &str,
) -> AnyhowResult<Value> {
    let (mut command, output) = guest.engine.command(60)?;
    command.command().args([
        "exec",
        "--workdir",
        directory,
        "--env",
        "RUST_LOG=warn",
        guest.id,
        "timeout",
        "--preserve-status",
        "--kill-after=12s",
        "30s",
        binary,
        "--config",
        "/tmp/qualification.toml",
    ]);
    let owner = guest.run;
    thread::scope(|scope| -> AnyhowResult<Value> {
        let start = Instant::now();
        let monitor = ThreadBuilder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn_scoped(scope, move || command.run(owner, &output, &[]))?;
        let sample = (|| -> AnyhowResult<String> {
            loop {
                guest.run.check_active()?;
                ensure!(
                    !monitor.is_finished() && start.elapsed() < Duration::from_secs(22),
                    "Installed service readiness deadline"
                );
                let (mut curl, stem) = guest.engine.command(4)?;
                curl.command().args([
                    "exec",
                    guest.id,
                    "curl",
                    "-q",
                    "--silent",
                    "--show-error",
                    "--noproxy",
                    "*",
                    "--max-time",
                    "2",
                    "--output",
                    "/dev/null",
                    "--write-out",
                    "%{response_code}",
                    "http://127.0.0.1:18189/health/ready",
                ]);
                let result = curl.run(owner, &stem, &[])?;
                if result.facts.exit_code == Some(0) {
                    result.require_success()?;
                    let status =
                        fs::read_to_string(result.log.context("No readiness result")?.path)?;
                    if status == "200" {
                        break;
                    }
                    ensure!(status == "503", "Unexpected readiness status {status}");
                } else if result.state != TerminalState::Failed || result.facts.exit_code != Some(7)
                {
                    result.require_success()?;
                }
                thread::sleep(Duration::from_millis(200));
            }
            let body = guest.engine.execute(
                owner,
                &[
                    "exec",
                    guest.id,
                    "curl",
                    "-q",
                    "--fail",
                    "--silent",
                    "--show-error",
                    "--noproxy",
                    "*",
                    "--max-time",
                    "3",
                    "http://127.0.0.1:18189/index.html",
                ],
                5,
            )?;
            let sha = body.log.context("No installed index")?.sha256;
            ensure!(sha == index, "Installed Gateway served a different UI");
            Ok(sha)
        })();
        let outcome = monitor
            .join()
            .map_err(|_| anyhow::anyhow!("Guest foreground monitor panicked"))??;
        outcome.require_success()?;
        let html = sample?;
        ensure!(
            start.elapsed() >= Duration::from_secs(30),
            "Guest process exited before controlled stop"
        );
        let db = database(guest, directory)?;
        Ok(
            json!({"role":role,"container":guest.id,"index_sha256":html,"ready":200,"exit_code":outcome.facts.exit_code,"database":db,
            "configuration_sha256":guest_digest(guest,"/tmp/qualification.toml")?,
            "log_sha256":outcome.log.context("Missing service output")?.sha256}),
        )
    })
}

/// The package must pass inside its disconnected container too. The ordinary
/// health endpoint deliberately stays ready on an engineering-only failure.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GuestWorker {
    pub(super) container: String,
    before_sha256: String,
    after_sha256: String,
    accepted: Assessment,
    rejected: Assessment,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Assessment {
    input_sha256: String,
    process: ProcessOutcome,
}

impl GuestWorker {
    fn executable(kind: Artifact) -> &'static str {
        if kind == Artifact::Runtime {
            "/app/ng-gateway-bin"
        } else {
            "/opt/ng-gateway/bin/ng-gateway-bin"
        }
    }

    /// The independently selected package policy mirrors the configured host
    /// ceilings. A timed-out Docker client must not leave an unbounded worker.
    fn arguments<'a>(id: &'a str, kind: Artifact, length: &'a str) -> [&'a str; 23] {
        [
            "exec",
            "--interactive",
            id,
            "/usr/bin/env",
            "-i",
            "/usr/bin/timeout",
            "--kill-after=2s",
            "8s",
            "/usr/bin/prlimit",
            "--as=268435456:268435456",
            "--cpu=9:9",
            "--core=0:0",
            "--fsize=0:0",
            "--nofile=64:64",
            "--nproc=1:1",
            "--",
            Self::executable(kind),
            "--iec-xsd-v1",
            LINUX_PAIR.profile,
            length,
            "16777216",
            "134217728",
            "16384",
        ]
    }

    fn capture(
        guest: &Guest<'_>,
        work: &Path,
        kind: Artifact,
        expected_host: &str,
        config: &DocumentMut,
    ) -> AnyhowResult<Self> {
        let policy = config
            .get("general")
            .and_then(|value| value.get("engineering"))
            .context("Missing installed IEC policy")?;
        let limit = |key: &str| policy.get(key).and_then(Item::as_integer);
        ensure!(
            policy.get("prlimit_path").and_then(Item::as_str) == Some("/usr/bin/prlimit")
                && limit("validator_address_space_bytes") == Some(268435456)
                && limit("validator_timeout_ms") == Some(8000)
                && limit("max_input_bytes") == Some(16777216)
                && limit("validator_heap_bytes") == Some(134217728)
                && limit("max_diagnostic_bytes") == Some(16384),
            "Installed IEC resource policy differs from the package probe"
        );
        let binary = Self::executable(kind);
        let identity = || -> AnyhowResult<String> {
            ensure!(
                guest.exec(&["readlink", "-e", binary], 10)? == binary,
                "Redirected installed IEC program"
            );
            let hash = guest_digest(guest, binary)?;
            ensure!(
                hash == expected_host,
                "Installed IEC program differs from the payload"
            );
            Ok(hash)
        };
        let assess = |stem: &str, xml: &str| -> AnyhowResult<Assessment> {
            let (mut spec, _) = guest.engine.command(15)?;
            spec.limit_output(16_384)?;
            spec.command()
                .args(Self::arguments(guest.id, kind, &xml.len().to_string()));
            let path = work.join(stem);
            let process = spec.run(guest.run, &path, xml.as_bytes())?;
            let (_, diagnostics) = process.original_logs(&path)?;
            let detail = String::from_utf8(bounded_bytes(&diagnostics.path, 16_384)?)?;
            ensure!(
                detail
                    == if xml == LINUX_PAIR.invalid {
                        LINUX_PAIR.rejection
                    } else {
                        ""
                    },
                "Invalid installed IEC diagnostics"
            );
            Ok(Assessment {
                input_sha256: hex::encode(Sha256::digest(xml)),
                process,
            })
        };
        let probe = Self {
            container: guest.id.to_owned(),
            before_sha256: identity()?,
            accepted: assess("iec-accepted", LINUX_PAIR.valid)?,
            rejected: assess("iec-rejected", LINUX_PAIR.invalid)?,
            after_sha256: identity()?,
        };
        probe.verify(kind, expected_host)?;
        Ok(probe)
    }

    /// Replay the original exit, marker and exact rule at the tested location.
    pub(super) fn verify(&self, kind: Artifact, expected_host: &str) -> AnyhowResult<()> {
        let first = &self.accepted.process;
        let last = &self.rejected.process;
        ensure!(
            kind != Artifact::Homebrew
                && is_sha256(&self.container)
                && is_sha256(expected_host)
                && self.before_sha256 == expected_host
                && self.after_sha256 == expected_host
                && first.monotonic_ns.end <= last.monotonic_ns.start
                && first.cwd == last.cwd
                && first.argv.get(..3) == last.argv.get(..3),
            "Unbound installed IEC process pair"
        );
        for (assessment, stem, xml, marker) in [
            (&self.accepted, "iec-accepted", LINUX_PAIR.valid, b"V"),
            (&self.rejected, "iec-rejected", LINUX_PAIR.invalid, b"R"),
        ] {
            let process = &assessment.process;
            let [docker, flag, endpoint, args @ ..] = process.argv.as_slice() else {
                anyhow::bail!("Missing installed IEC command")
            };
            ensure!(
                Path::new(docker).is_absolute()
                    && Path::new(docker)
                        .file_name()
                        .is_some_and(|name| name == "docker")
                    && flag == "--host"
                    && endpoint.starts_with("unix:///")
                    && args == Self::arguments(&self.container, kind, &xml.len().to_string())
                    && assessment.input_sha256 == hex::encode(Sha256::digest(xml)),
                "Changed IEC sample, limits, host or container"
            );
            if marker == b"V" {
                process.confirmed_exit(Path::new(stem), ExitPolicy::Command)?;
            } else {
                process.confirmed_refusal(Path::new(stem), 3)?;
            }
            let stdout = process.log.as_ref().context("Missing IEC verdict")?;
            let stderr = process.stderr.as_ref().context("Missing IEC diagnostics")?;
            let expected = if marker == b"V" {
                ""
            } else {
                LINUX_PAIR.rejection
            };
            ensure!(
                stdout.bytes == 1
                    && stdout.sha256 == hex::encode(Sha256::digest(marker))
                    && stderr.bytes == expected.len() as u64
                    && stderr.sha256 == hex::encode(Sha256::digest(expected)),
                "Invalid IEC verdict or diagnostics"
            );
        }
        Ok(())
    }
}

fn application(
    guest: &Guest<'_>,
    work: &Path,
    base: &Path,
    kind: Artifact,
    index: &str,
) -> AnyhowResult<Value> {
    let runtime = kind == Artifact::Runtime;
    let directory = if runtime {
        "/app"
    } else {
        "/var/lib/ng-gateway"
    };
    let binary = GuestWorker::executable(kind);
    let binary_version = guest.exec(&[binary, "--version"], 15)?;
    let mut config = fs::read_to_string(base.join("gateway.toml"))?.parse::<DocumentMut>()?;
    ensure!(
        config["web"]["ui"]["enabled"].as_bool() == Some(true)
            && config["web"]["ui"]["mode"].as_str()
                == Some(if runtime { "filesystem" } else { "embedded" }),
        "Wrong installed UI source"
    );
    config["web"]["host"] = value("127.0.0.1");
    config["web"]["port"] = value(18189);
    config["web"]["tls"] = Item::Table(Table::new());
    config["web"]["tls"]["mode"] = value("disabled");
    let selected = base.join(if runtime {
        "ng-gateway-bin"
    } else {
        payload::BOOT
    });
    let worker = GuestWorker::capture(guest, work, kind, &digest(&selected)?, &config)?;
    let private = work.join("qualification.toml");
    File::create_new(&private)?.write_all(config.to_string().as_bytes())?;
    guest.write(&private, "/tmp/qualification.toml")?;
    guest.engine.execute(
        guest.run,
        &[
            "exec",
            "--workdir",
            directory,
            guest.id,
            binary,
            "--init-empty",
            "--config",
            "/tmp/qualification.toml",
        ],
        60,
    )?;
    let original = database(guest, directory)?;
    let mut sessions = Vec::new();
    for role in ["installed", "reopened"] {
        let result = boot(guest, directory, binary, role, index)?;
        ensure!(
            result["database"] == json!(original)
                && result["configuration_sha256"] == digest(&private)?,
            "Database or configuration changed during restart"
        );
        sessions.push(result);
    }
    Ok(
        json!({"sessions":sessions,"binary_version":binary_version.trim_end(),"guest_worker":worker}),
    )
}

fn inspect_meta(guest: &Guest<'_>, kind: Artifact) -> AnyhowResult<(String, String)> {
    let file = archive(kind);
    if kind == Artifact::Deb {
        Ok((
            guest.exec(
                &[
                    "dpkg-deb",
                    "--field",
                    file,
                    "Package",
                    "Version",
                    "Architecture",
                ],
                20,
            )?,
            guest.exec(&["dpkg-deb", "--field", file, "Depends"], 20)?,
        ))
    } else {
        Ok((
            guest.exec(
                &[
                    "rpm",
                    "-qp",
                    "--qf",
                    "%{NAME} %{VERSION}-%{RELEASE} %{ARCH}",
                    file,
                ],
                20,
            )?,
            guest.exec(&["rpm", "-qp", "--requires", file], 20)?,
        ))
    }
}

fn install(guest: &Guest<'_>, kind: Artifact) -> AnyhowResult<()> {
    let file = archive(kind);
    if kind == Artifact::Deb {
        guest.exec(&["dpkg", "--install", file], 90)?;
    } else {
        guest.exec(&["rpm", "-U", "--replacepkgs", file], 90)?;
    }
    guest.exec(
        &[
            "bash",
            "/opt/ng-gateway/scripts/verify-builtin.sh",
            "--runtime",
        ],
        30,
    )?;
    Ok(())
}

struct Linux<'a> {
    version: &'a GatewayVersion,
    root: &'a Path,
    target: Target,
    work: &'a Path,
    engine: &'a Engine,
    tree: &'a str,
    index: &'a str,
    run: &'a RunContext,
}
impl Linux<'_> {
    fn distribution(&self, kind: Artifact) -> AnyhowResult<Package> {
        let Self {
            root,
            target,
            work,
            engine,
            tree,
            index,
            run,
            version,
        } = *self;
        let filename = filenames(target, version)
            .remove(&kind)
            .context("Missing distribution format")?;
        let file = work.join("linux-packages").join(&filename);
        ensure!(file.symlink_metadata()?.is_file(), "Missing Linux package");
        let sha256 = digest(&file)?;
        let deb = kind == Artifact::Deb;
        let dir = work.join(if deb { "deb" } else { "rpm" });
        fs::create_dir(&dir)?;
        let (base, _) = distro(kind, target)?;
        let deps = if deb { DEB_PACKAGES } else { RPM_PACKAGES };
        let (payload, validation) =
            engine.isolated(run, target.platform()?, base, deps, |guest| {
                let remote = archive(kind);
                guest.write(&file, remote)?;
                ensure!(
                    guest_digest(guest, remote)? == sha256,
                    "Guest received another package"
                );
                let (identity, requires) = inspect_meta(guest, kind)?;
                let hooks = scripts(root, guest, kind)?;
                install(guest, kind)?;
                let extracted = dir.join("installed");
                guest.read("/opt/ng-gateway", &extracted)?;
                let service = if deb {
                    "/lib/systemd/system/ng-gateway.service"
                } else {
                    "/usr/lib/systemd/system/ng-gateway.service"
                };
                let unit = guest_digest(guest, service)?;
                ensure!(
                    unit == digest(&root.join("deploy/linux/systemd/ng-gateway.service"))?,
                    "Package service changed"
                );
                let payload = Payload::inspect(
                    root,
                    &extracted,
                    kind,
                    target,
                    tree,
                    &dir.join("schema-probe"),
                    guest.run,
                )?;
                let actual = "/var/lib/ng-gateway/config/gateway.toml";
                let config = guest_digest(guest, actual)?;
                let startup = application(guest, &dir, &extracted, kind, index)?;
                let prior = database(guest, "/var/lib/ng-gateway")?;
                install(guest, kind)?;
                let after = dir.join("reinstalled");
                guest.read("/opt/ng-gateway", &after)?;
                payload.unchanged(&after, kind)?;
                ensure!(
                    guest_digest(guest, actual)? == config
                        && database(guest, "/var/lib/ng-gateway")? == prior,
                    "Reinstall replaced configuration or changed database owner"
                );
                if deb {
                    guest.exec(&["dpkg", "--remove", "ng-gateway"], 90)?;
                } else {
                    guest.exec(&["rpm", "-e", "ng-gateway"], 90)?;
                }
                guest.exec(
                    &["test", "!", "-e", "/opt/ng-gateway/bin/ng-gateway-bin"],
                    10,
                )?;
                guest.exec(&["test", "!", "-e", service], 10)?;
                ensure!(
                    guest_digest(guest, actual)? == config
                        && database(guest, "/var/lib/ng-gateway")? == prior,
                    "Ordinary removal failed to preserve the installation"
                );
                if deb {
                    guest.exec(&["dpkg", "--purge", "ng-gateway"], 90)?;
                    guest.exec(&["test", "!", "-e", "/var/lib/ng-gateway"], 10)?;
                }
                Ok((
                    payload,
                    json!({"startup":startup,"metadata":identity,"dependencies":requires,
            "installer":base,"hooks":hooks,"configuration_sha256":config,"unit_sha256":unit,
            "install_count":2,"preserved_database":prior,"removed":true,"purged":deb}),
                ))
            })?;
        ensure!(
            digest(&file)? == sha256,
            "Package changed during actual installation"
        );
        Ok(Package {
            format: kind,
            filename,
            sha256,
            bytes: file.metadata()?.len(),
            payload,
            validation,
        })
    }
}

pub(super) fn verify_package(
    root: &Path,
    package: &Package,
    target: Target,
    release: &GatewayVersion,
) -> AnyhowResult<()> {
    let data = &package.validation;
    let deb = package.format == Artifact::Deb;
    let (base, arch) = distro(package.format, target)?;
    let metadata = data["metadata"]
        .as_str()
        .context("Missing package identity")?;
    let dependencies = data["dependencies"]
        .as_str()
        .context("Missing runtime dependencies")?;
    let hooks = data["hooks"]
        .as_object()
        .context("Missing actual install scripts")?;
    let version = release.linux();
    let expected = if deb {
        ensure!(
            metadata.lines().count() == 3
                && metadata.lines().collect::<BTreeSet<_>>()
                    == [
                        "Package: ng-gateway",
                        &format!("Version: {version}"),
                        &format!("Architecture: {arch}")
                    ]
                    .into_iter()
                    .collect(),
            "Wrong Debian release identity"
        );
        ["postinst", "prerm", "postrm"].as_slice()
    } else {
        ensure!(
            metadata == format!("ng-gateway {version}-1 {arch}"),
            "Wrong RPM release identity"
        );
        ["PREIN", "POSTTRANS", "PREUN", "POSTUN"].as_slice()
    };
    ensure!(
        hooks.len() == expected.len(),
        "Unexpected package scriptlets"
    );
    for &key in expected {
        let role = match key {
            "PREIN" | "PREUN" | "prerm" => "preremove",
            "POSTUN" | "postrm" => "postremove",
            _ => "postinstall",
        };
        ensure!(
            data["hooks"][key]
                == digest(&root.join(format!("deploy/linux/scripts/hooks/{role}.sh")))?,
            "Wrong {key} hook"
        );
    }
    let deps = dependencies
        .split([',', '\n'])
        .map(str::trim)
        .collect::<BTreeSet<_>>();
    ensure!(
        deps.contains("ca-certificates")
            && deps.contains("util-linux")
            && (deb || deps.contains("bash") && deps.contains("systemd"))
            && data["installer"] == base
            && valid_hash(&data["configuration_sha256"])
            && data["unit_sha256"]
                == digest(&root.join("deploy/linux/systemd/ng-gateway.service"))?
            && data["install_count"] == 2
            && data["preserved_database"] == data["startup"]["sessions"][1]["database"]
            && data["removed"] == true
            && data["purged"] == deb,
        "Incomplete package installation, preservation or removal"
    );
    Ok(())
}

impl Linux<'_> {
    fn runtime(&self) -> AnyhowResult<Package> {
        let Self {
            root,
            work,
            engine,
            tree,
            index,
            run,
            ..
        } = *self;
        let arch = self.target.platform()?;
        let filename = filenames(self.target, self.version)
            .remove(&Artifact::Runtime)
            .context("Missing runtime archive name")?;
        let path = work.join(&filename);
        let builder = format!("ng-qualification-{}", Uuid::new_v4().simple());
        let buildx = engine.buildx(run)?;
        let ui = Engine::ui_context(work, &root.join("ng-gateway-web/ui-dist"), tree)?;
        let metadata = work.join("runtime-build.json");
        let output = format!(
            "type=oci,oci-mediatypes=true,compression=gzip,dest={}",
            path.display()
        );
        let build = (|| -> AnyhowResult<()> {
            engine.execute(
                run,
                &[
                    "buildx",
                    "create",
                    "--driver",
                    "docker-container",
                    "--name",
                    &builder,
                ],
                90,
            )?;
            engine.execute(
                run,
                &[
                    "buildx",
                    "build",
                    "--builder",
                    &builder,
                    "--platform",
                    arch,
                    "--target",
                    "runtime",
                    "--progress",
                    "plain",
                    "--provenance=false",
                    "--build-context",
                    &ui,
                    "--build-arg",
                    &format!("GATEWAY_VERSION={}", self.version),
                    "--build-arg",
                    &format!("CARGO_BUILD_JOBS={}", execution::build_jobs()),
                    "--file",
                    root.join("deploy/docker/gateway.Dockerfile")
                        .to_str()
                        .context("Invalid Dockerfile path")?,
                    "--output",
                    &output,
                    "--metadata-file",
                    metadata.to_str().context("Invalid metadata path")?,
                    root.to_str().context("Invalid package root")?,
                ],
                9000,
            )?;
            Ok(())
        })();
        let cleanup = RunContext::teardown();
        let retired = engine.execute(&cleanup, &["buildx", "rm", "--force", &builder], 90);
        if let Err(error) = build {
            return match retired {
                Err(removal) => Err(error).context(format!("Builder cleanup: {removal:#}")),
                Ok(_) => Err(error),
            };
        }
        retired?;
        let original = fs::read_to_string(&metadata)?;
        let produced: Value = decode(original.as_bytes())?;
        let source = produced["containerimage.digest"]
            .as_str()
            .context("Missing runtime image digest")?;
        let mut layout = Layout::open(&path)?;
        let image = layout
            .images(source, &[self.target])?
            .remove(&self.target)
            .context("Runtime image missing")?;
        image.runtime(self.version)?;
        let sha256 = digest(&path)?;
        let originals = Originals {
            index: if source == image.manifest {
                None
            } else {
                Some(layout.document(source)?)
            },
            manifest: layout.document(&image.manifest)?,
            config: layout.document(&image.config)?,
            metadata: original,
        };
        engine.with_image(run,&mut layout,&image,work,|tag,loaded|{
            engine.isolated(run,arch,tag,&[],|guest|{
                let actual=work.join("runtime-image");
                guest.read("/app",&actual)?;
                let checked=UiArtifactStore::new(actual.join("ui"),UiBuildLimits::from_environment()?)?
                    .current()?.context("No runtime UI")?;
                ensure!(checked.id.to_string()==tree,"Runtime OCI used a different UI");
                let payload=Payload::inspect(root,&actual,Artifact::Runtime,self.target,tree,&work.join("runtime-schema-probe"),run)?;
                let startup=application(guest,work,&actual,Artifact::Runtime,index)?;
                payload.unchanged(&actual,Artifact::Runtime)?;
                Ok(Package{format:Artifact::Runtime,filename,sha256,bytes:path.metadata()?.len(),payload,
                    validation:json!({"startup":startup,"index":source,"manifest":image.manifest,
                        "configuration":image.config,"loaded":loaded.id,"layers":image.layers,"platform":arch,
                        "inspection":loaded,"originals":originals,
                        "ui_tree":tree,"buildx_sha256":buildx,"metadata_sha256":digest(&metadata)?})})
            })
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Originals {
    #[serde(deserialize_with = "Option::deserialize")]
    index: Option<String>,
    manifest: String,
    config: String,
    metadata: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Runtime {
    index: String,
    manifest: String,
    configuration: String,
    loaded: String,
    layers: Vec<String>,
    platform: String,
    inspection: LoadedImage,
    originals: Originals,
    metadata_sha256: String,
    buildx_sha256: String,
    ui_tree: String,
    startup: Value,
}

pub(super) fn verify_runtime(
    package: &Package,
    target: Target,
    version: &GatewayVersion,
) -> AnyhowResult<()> {
    let data = Runtime::deserialize(&package.validation)?;
    let originals = &data.originals;
    let build: Value = decode(originals.metadata.as_bytes())?;
    ensure!(
        package.format == Artifact::Runtime
            && data.platform == target.platform()?
            && is_sha256(&data.ui_tree)
            && data.startup.is_object()
            && is_sha256(&data.buildx_sha256)
            && data.metadata_sha256 == hex::encode(Sha256::digest(originals.metadata.as_bytes()))
            && build["containerimage.digest"] == data.index
            && build
                .get("containerimage.config.digest")
                .is_none_or(|v| v == &data.configuration),
        "Different platform, engine, or runtime exporter result"
    );
    let image = Image::replay(
        &data.index,
        originals.index.as_deref(),
        &originals.manifest,
        &originals.config,
        target,
    )?;
    image.runtime(version)?;
    ensure!(
        image.manifest == data.manifest
            && image.config == data.configuration
            && data.inspection.id == data.loaded
            && image.layers == data.layers,
        "Different runtime manifest, configuration, layers or application role"
    );
    data.inspection.check(&image)
}

pub(super) fn capture(
    root: &Path,
    work: &Path,
    target: Target,
    tree: &str,
    index: &str,
    run: &RunContext,
    version: &GatewayVersion,
) -> AnyhowResult<Vec<Package>> {
    let engine = Engine::local(&work.join("engine"), run)?;
    let selected = Linux {
        version,
        root,
        work,
        target,
        tree,
        index,
        run,
        engine: &engine,
    };
    let mut spec = super::packager(root, work)?;
    spec.command()
        .args([
            "deploy/linux/scripts/packaging/package.sh",
            "--format",
            "both",
        ])
        .env("TARGET_TRIPLE", target.triple())
        .env("PKG_VERSION", version.to_string())
        .env("OUT_DIR", work.join("linux-packages"));
    spec.run(run, &work.join("packages"), &[])?
        .require_success()?;
    ensure!(
        work.join("linux-packages").read_dir()?.count() == 2,
        "Unexpected Linux output directory"
    );
    Ok(vec![
        selected.distribution(Artifact::Deb)?,
        selected.distribution(Artifact::Rpm)?,
        selected.runtime()?,
    ])
}
