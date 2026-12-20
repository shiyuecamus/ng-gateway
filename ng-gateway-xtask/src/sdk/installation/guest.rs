//! Boot and restore the released Linux image with private Docker storage.
use super::{
    api::{one, Api, Destination},
    Installation,
};
use crate::{
    build_artifacts::is_sha256,
    package::native::Target,
    sdk::{
        consumers::Role,
        oci::{Image, Layout},
        staging::Program,
    },
    verify::{
        abi::digest,
        broker::{Broker, Session},
        docker::Engine,
        execution::{CommandSpec, RunContext, ServiceExit},
        peer::Peer,
        peers::NATIVE_BROKER,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    cell::Cell,
    collections::BTreeSet,
    fs::{self, File},
    io,
    net::Ipv4Addr,
    os::unix::fs::MetadataExt,
    path::Path,
    time::Duration,
};
use tar::{Builder as TarBuilder, EntryType, Header};
use uuid::Uuid;

const IDENTITY: &str = "data/ng-gateway.db.identity/installation.json";
const DATABASE: &str = "data/ng-gateway.db";
/// Copy only a stopped database tree. Never follow a redirection or hard-link a credential.
fn snapshot(root: &Path, dest: &Path) -> AnyhowResult<String> {
    let data = root.join("data");
    ensure!(
        data.symlink_metadata()?.is_dir() && data.canonicalize()? == data,
        "Redirected SDK data directory"
    );
    fs::create_dir(dest)?;
    fs::create_dir(dest.join("data"))?;
    fs::set_permissions(dest.join("data"), data.metadata()?.permissions())?;
    let mut pending = vec![data];
    let mut files = 0;
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let source = entry.path();
            let output = dest.join(source.strip_prefix(root)?);
            let meta = source.symlink_metadata()?;
            files += 1;
            ensure!(
                files <= 1024 && source.canonicalize()? == source,
                "Unexpected SDK snapshot entry"
            );
            if meta.is_dir() {
                fs::create_dir(&output)?;
                fs::set_permissions(&output, meta.permissions())?;
                pending.push(source);
            } else {
                ensure!(
                    meta.is_file() && meta.nlink() == 1 && meta.len() <= 256 * 1024 * 1024,
                    "Invalid SDK snapshot member"
                );
                let mut from = File::open(&source)?;
                let mut copy = File::create_new(&output)?;
                ensure!(
                    io::copy(&mut from, &mut copy)? == meta.len(),
                    "Short SDK snapshot"
                );
                fs::set_permissions(&output, meta.permissions())?;
                copy.sync_all()?;
                ensure!(
                    digest(&source)? == digest(&output)?,
                    "SDK snapshot differs from stopped source"
                );
            }
        }
    }
    ensure!(
        dest.join(DATABASE).is_file() && dest.join(IDENTITY).is_file(),
        "Incomplete SDK snapshot"
    );
    digest(&dest.join(DATABASE))
}

pub(in crate::sdk) struct Host<'a> {
    pub(in crate::sdk) engine: &'a Engine,
    pub(in crate::sdk) peer: &'a Peer,
    pub(in crate::sdk) modbus: &'a Program,
    pub(in crate::sdk) target: Target,
    pub(in crate::sdk) image: &'a Image,
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Boot {
    Initialize,
    Service,
}

pub(super) struct Instance<'a> {
    host: &'a Host<'a>,
    name: String,
    id: String,
    run: &'a RunContext,
}

/// Docker Desktop resolves a private host address. OrbStack can instead synthesize
/// a nonzero address on the local 0/8 network. Only accept the engine's own TCP answer.
fn host_route(answer: &str) -> AnyhowResult<Ipv4Addr> {
    let mut endpoints = BTreeSet::new();
    let mut streams = 0;
    for line in answer.lines() {
        let fields = line.split_whitespace().collect::<Vec<_>>();
        let source = match fields.as_slice() {
            [address, "STREAM", "host.docker.internal"] => {
                streams += 1;
                address
            }
            [address, "DGRAM" | "RAW"] => address,
            _ => anyhow::bail!("Unexpected container host resolution"),
        };
        endpoints.insert(source.parse::<Ipv4Addr>()?);
    }
    let ip = endpoints
        .first()
        .copied()
        .context("No Docker host address")?;
    ensure!(
        streams == 1
            && endpoints.len() == 1
            && !ip.is_unspecified()
            && (ip.is_private()
                || ip.is_link_local()
                || matches!(ip.octets(), [0, _, _, _] | [198, 18 | 19, _, _])),
        "Unexpected container-to-host route"
    );
    Ok(ip)
}

impl Instance<'_> {
    fn inspect(&self) -> AnyhowResult<Value> {
        let info = self
            .host
            .engine
            .owned(self.run, &self.name)?
            .context("Lost SDK reference container")?;
        ensure!(
            info["Id"] == self.id
                && info["Image"] == self.host.image.config
                && info["HostConfig"]["Privileged"] == false,
            "Wrong SDK reference owner or image"
        );
        Ok(info)
    }

    fn terminal(&self) -> AnyhowResult<()> {
        let info = self.inspect()?;
        let state = &info["State"];
        ensure!(
            state["Running"] == false
                && state["Status"] == "exited"
                && state["ExitCode"] == 0
                && state["OOMKilled"] == false
                && state["Error"] == ""
                && info["RestartCount"] == 0,
            "SDK host did not exit cleanly: {state}"
        );
        Ok(())
    }

    fn start(&self) -> AnyhowResult<()> {
        self.host
            .engine
            .execute(self.run, &["start", &self.id], 30)?;
        ensure!(
            self.inspect()?["State"]["Running"] == true,
            "SDK host failed to start"
        );
        Ok(())
    }

    fn stop(&self) -> AnyhowResult<()> {
        self.host
            .engine
            .execute(self.run, &["stop", "--timeout", "12", &self.id], 25)?;
        self.terminal()
    }

    fn exec(&self, args: &[&str]) -> AnyhowResult<String> {
        let mut command = vec!["exec", self.id.as_str()];
        command.extend_from_slice(args);
        self.host.engine.read(self.run, &command, 15)
    }

    fn sha(&self, file: &str) -> AnyhowResult<String> {
        let result = self.exec(&["sha256sum", file])?;
        let (identity, path) = result.split_once("  ").context("Missing host checksum")?;
        ensure!(
            path == file && is_sha256(identity),
            "Wrong SDK checksum target"
        );
        Ok(identity.to_owned())
    }

    fn proxy(&self) -> AnyhowResult<Ipv4Addr> {
        if cfg!(target_os = "linux") {
            return Ok(Ipv4Addr::LOCALHOST);
        }
        let result = self.exec(&["getent", "ahostsv4", "host.docker.internal"])?;
        host_route(&result)
    }

    fn same_host(&self, source: &str, installation: &str) -> AnyhowResult<()> {
        ensure!(
            self.sha("bin/ng-gateway-bin")? == source
                && self.sha(IDENTITY)? == installation
                && self.exec(&["uname", "-m"])? == self.host.target.machine(),
            "SDK host, installation or executing architecture changed"
        );
        Ok(())
    }
}

/// The engine receives no user configuration, host home or arbitrary input mounts.
struct Runtime<'a> {
    host: &'a Host<'a>,
    tag: &'a str,
    port: u16,
    run: &'a RunContext,
}

impl Runtime<'_> {
    fn container<T>(
        &self,
        boot: Boot,
        execute: impl FnOnce(&Instance<'_>) -> AnyhowResult<T>,
    ) -> AnyhowResult<T> {
        let engine = self.host.engine;
        let name = format!("ng-sdk-{}", Uuid::new_v4().simple());
        let mut owned = None;
        let mut volume = None;
        let result = (|| {
            let (mut create, capture) = engine.command(45)?;
            let command = create.command();
            command.args([
                "create",
                "--pull",
                "never",
                "--platform",
                self.host.target.platform()?,
                "--name",
                &name,
                "--label",
                &format!("ng-gateway.owner={name}"),
                "--mount",
                "type=volume,dst=/app/data",
                "--cap-drop=ALL",
                "--security-opt=no-new-privileges",
            ]);
            let network = match boot {
                Boot::Initialize => "none",
                Boot::Service if cfg!(target_os = "linux") => {
                    command.args([
                        "--env",
                        "NG__WEB__HOST=127.0.0.1",
                        "--env",
                        &format!("NG__WEB__PORT={}", self.port),
                    ]);
                    "host"
                }
                Boot::Service => {
                    command.args(["--publish", &format!("127.0.0.1:{}:5678", self.port)]);
                    "bridge"
                }
            };
            command.args(["--network", network, self.tag]);
            if boot == Boot::Initialize {
                command.args([
                    "./bin/ng-gateway-bin",
                    "--init-empty",
                    "--config",
                    "/app/gateway.toml",
                ]);
            }
            let response = create.run(self.run, &capture, &[])?;
            response.require_success()?;
            let id = fs::read_to_string(response.log.context("Missing SDK container ID")?.path)?
                .trim()
                .to_owned();
            ensure!(is_sha256(&id), "Invalid SDK container identity");
            owned = Some(id.clone());
            let instance = Instance {
                host: self.host,
                name: name.clone(),
                id,
                run: self.run,
            };
            let before = instance.inspect()?;
            ensure!(
                before["HostConfig"]["NetworkMode"] == network
                    && before["Config"]["User"] == ""
                    && before["State"]["Status"] == "created",
                "Unexpected SDK network or user"
            );
            let [mount] = before["Mounts"]
                .as_array()
                .context("No SDK data volume")?
                .as_slice()
            else {
                anyhow::bail!("Unregistered SDK mounts")
            };
            ensure!(
                mount["Type"] == "volume"
                    && mount["Driver"] == "local"
                    && mount["RW"] == true
                    && mount["Destination"] == "/app/data",
                "Unexpected SDK mount"
            );
            volume = Some(
                mount["Name"]
                    .as_str()
                    .filter(|v| is_sha256(v))
                    .context("Missing private SDK volume identity")?
                    .to_owned(),
            );
            let outcome = execute(&instance);
            let logs = engine.execute(self.run, &["logs", &instance.id], 20);
            let value = outcome?;
            logs?;
            instance.terminal()?;
            Ok(value)
        })();
        let cleanup = engine.retire(&name, owned.as_deref()).and_then(|()| {
            if let Some(volume) = volume {
                engine.volume_retired(&volume)?;
            }
            Ok(())
        });
        match (result, cleanup) {
            (result, Ok(())) => result,
            (Err(error), Err(cleanup)) => {
                Err(error).context(format!("SDK host cleanup also failed: {cleanup:#}"))
            }
            (_, Err(cleanup)) => Err(cleanup),
        }
    }
}

/// Private Docker storage owns the runtime tree. Never bind a workstation directory
/// over an installation root or allow the daemon to choose a host UID for its members.
impl Instance<'_> {
    fn read(&self, member: &str, path: &Path) -> AnyhowResult<()> {
        ensure!(
            !path.try_exists()?
                && path
                    .parent()
                    .is_some_and(|p| p.canonicalize().is_ok_and(|v| v == p)),
            "Invalid private SDK destination"
        );
        self.host.engine.execute(
            self.run,
            &[
                "cp",
                &format!("{}:/app/{member}", self.id),
                path.to_str().context("Invalid local destination")?,
            ],
            60,
        )?;
        ensure!(
            path.canonicalize()? == path,
            "Unexpected path returned by the SDK host"
        );
        Ok(())
    }

    fn restore(&self, root: &Path) -> AnyhowResult<()> {
        let data = root.join("data");
        let mut tar = TarBuilder::new(Vec::new());
        let mut pending = vec![data.clone()];
        let mut bytes = 0;
        let mut entries = 0;
        while let Some(dir) = pending.pop() {
            ensure!(
                dir.canonicalize()? == dir,
                "Redirected SDK restore directory"
            );
            for member in fs::read_dir(dir)? {
                let member = member?;
                let path = member.path();
                let info = path.symlink_metadata()?;
                entries += 1;
                ensure!(
                    entries <= 1024
                        && path.canonicalize()? == path
                        && (info.is_dir() || info.is_file() && info.nlink() == 1)
                        && info.mode() & 0o022 == 0,
                    "Unexpected restore entry or mode"
                );
                let mut header = Header::new_gnu();
                header.set_uid(0);
                header.set_gid(0);
                header.set_mode(info.mode() & 0o777);
                let name = path.strip_prefix(&data)?;
                if info.is_dir() {
                    header.set_entry_type(EntryType::Directory);
                    header.set_size(0);
                    header.set_cksum();
                    tar.append_data(&mut header, name, io::empty())?;
                    pending.push(path);
                } else {
                    bytes =
                        u64::checked_add(bytes, info.len()).context("SDK restore size overflow")?;
                    ensure!(
                        bytes <= 60 * 1024 * 1024,
                        "SDK snapshot exceeds the process input budget"
                    );
                    header.set_size(info.len());
                    header.set_cksum();
                    tar.append_data(&mut header, name, File::open(&path)?)?;
                }
            }
        }
        let (mut transfer, stem) = self.host.engine.command(90)?;
        transfer
            .command()
            .args(["cp", "-a", "-", &format!("{}:/app/data/", self.id)]);
        transfer
            .run(self.run, &stem, &tar.into_inner()?)?
            .require_success()?;
        let check = root.join("restored.db");
        self.read(DATABASE, &check)?;
        ensure!(
            digest(&check)? == digest(&root.join(DATABASE))?,
            "Database changed during offline restore"
        );
        fs::remove_file(check)?;
        Ok(())
    }

    pub(super) fn database(&self) -> AnyhowResult<(u64, u64)> {
        let reply = self.exec(&["stat", "-c", "%d %i %F", DATABASE])?;
        let mut fields = reply.splitn(3, ' ');
        let device = fields.next().context("No SQLite device")?.parse()?;
        let inode = fields.next().context("No SQLite inode")?.parse()?;
        ensure!(
            inode > 0 && fields.next() == Some("regular file"),
            "Invalid guest database"
        );
        Ok((device, inode))
    }

    fn installed(&self, expected: Option<&[String; 2]>) -> AnyhowResult<()> {
        for (i, role) in ["drivers/custom", "plugins/custom"].into_iter().enumerate() {
            let observed = self.exec(&[
                "find",
                role,
                "-mindepth",
                "1",
                "-maxdepth",
                "1",
                "!",
                "-type",
                "d",
                "-print",
            ])?;
            if let Some(hashes) = expected {
                let path = Path::new(&observed);
                ensure!(
                    path.parent() == Some(Path::new(role))
                        && path.extension().is_some_and(|v| v == "so")
                        && path
                            .file_stem()
                            .and_then(|v| v.to_str())
                            .is_some_and(|v| Uuid::parse_str(v).is_ok())
                        && self.exec(&["stat", "-c", "%F", &observed])? == "regular file"
                        && self.sha(&observed)? == hashes[i],
                    "Missing or foreign installed {role} library"
                );
            } else {
                ensure!(
                    observed.is_empty(),
                    "Rollback retained an external {role} library"
                );
            }
        }
        Ok(())
    }
}

fn clean(api: &Api<'_>) -> AnyhowResult<()> {
    ensure!(
        one(&api.get("/driver/list")?)?["driverType"] == "modbus"
            && one(&api.get("/plugin/list")?)?["pluginType"] == "thingsboard"
            && api.get("/channel/list")? == json!([])
            && api.get("/northward-app/list")? == json!([]),
        "Unexpected reference installation state"
    );
    Ok(())
}

impl Host<'_> {
    pub(in crate::sdk) fn exercise(
        &self,
        base: &Path,
        builds: &Value,
        layout: &mut Layout,
        run: &RunContext,
    ) -> AnyhowResult<Value> {
        self.modbus.recheck()?;
        let root = base.join("installation");
        fs::create_dir(&root)?;
        let mut hashes = [String::new(), String::new()];
        let mut inputs = Vec::new();
        for (i, role) in [Role::Southward, Role::Northward].into_iter().enumerate() {
            let name = format!("lib{}.so", role.package().replace('-', "_"));
            let original = base.join(&name);
            let upload = root.join(&name);
            ensure!(
                original.canonicalize()? == original && original.is_file(),
                "Redirected Linux SDK library"
            );
            hashes[i] = digest(&original)?;
            ensure!(
                builds[role.name()]["module_sha256"] == hashes[i],
                "Other platform or role supplied for SDK installation"
            );
            fs::copy(&original, &upload)?;
            ensure!(digest(&upload)? == hashes[i], "Substituted SDK upload");
            inputs.push((original, upload));
        }
        let broker = Broker::inspect(&root.join("broker"), NATIVE_BROKER, run)?;
        let topic = format!(
            "foundation/sdk/{}/{}",
            self.target.architecture()?,
            Uuid::new_v4().simple()
        );
        let mut report = self
            .engine
            .with_image(run, layout, self.image, &root, |tag, _| {
                broker.serve(run, |session| {
                    session.ready(run)?;
                    let reference =
                        CommandSpec::new(&self.modbus.path, &root, Duration::from_secs(660))?;
                    let (report, retired) = reference.with_service(
                        run,
                        &root.join("reference"),
                        &[],
                        ServiceExit::ReissuedTerm,
                        |owner, _| {
                            let runtime = Runtime {
                                host: self,
                                tag,
                                port: self.peer.select_port(&root, owner)?,
                                run: owner,
                            };
                            runtime.journey(&root, &hashes, &topic, session)
                        },
                    )?;
                    let mut recorded = report;
                    recorded["peer_process"] = json!(retired.facts);
                    recorded["broker_confirmations"] = json!(session.sdk_confirmed(run, &topic)?);
                    Ok(recorded)
                })
            })?;
        report["physical_writes"] = json!(Installation::physical(&root)?);
        self.modbus.recheck()?;
        for ((source, upload), expected) in inputs.into_iter().zip(hashes) {
            ensure!(
                digest(&source)? == expected && digest(&upload)? == expected,
                "Reference library changed during SDK run"
            );
        }
        Ok(report)
    }
}

impl Runtime<'_> {
    fn journey(
        &self,
        work: &Path,
        hashes: &[String; 2],
        topic: &str,
        session: &Session<'_>,
    ) -> AnyhowResult<Value> {
        let port = Installation::reference_port(work, self.run)?;
        let blank = work.join("blank");
        fs::create_dir(&blank)?;
        let init = self.container(Boot::Initialize, |host| {
            self.host
                .engine
                .execute(self.run, &["start", "--attach", &host.id], 90)?;
            host.terminal()?;
            host.read("data", &blank.join("data"))?;
            Ok(host.id.clone())
        })?;
        ensure!(
            blank.join(DATABASE).symlink_metadata()?.is_file(),
            "No database after empty installation"
        );
        let password = format!("Isolated Linux SDK operator {}", Uuid::new_v4());
        let prior = work.join("prior");
        let next = Cell::new(0);
        let (mut entry,identity,source)=self.container(Boot::Service,|host|{
            host.restore(&blank)?;
            host.start()?;
            let proxy=host.proxy()?;
            let api=Api{destination:Destination::Linux{proxy,topic,host},work,endpoint:self.host.peer,next:&next,run:self.run};
            api.ready()?;
            // The first authenticated boot binds the identity directory to the empty database.
            let identity=host.sha(IDENTITY).context("Missing first-boot installation marker")?;
            let secret="data/ng-gateway.db.identity/bootstrap-admin.json";
            let path=work.join(secret);
            fs::create_dir_all(path.parent().context("No disposable credential folder")?)?;
            host.read(secret,&path)?;
            let source=host.sha("bin/ng-gateway-bin")?;
            host.same_host(&source,&identity)?;
            api.rotate(&password)?;
            fs::remove_file(&path)?;
            clean(&api)?;
            host.stop()?;
            let original=work.join("stopped");
            fs::create_dir(&original)?;
            host.read("data",&original.join("data"))?;
            let database=snapshot(&original,&prior)?;
            ensure!(digest(&prior.join(IDENTITY))?==identity,"Wrong pre-installation identity");

            host.start()?;
            api.ready()?;
            host.same_host(&source,&identity)?;
            api.login(&password)?;
            let installed=api.install(port,hashes,session)?;
            host.installed(Some(hashes))?;
            host.stop()?;

            host.start()?;
            api.ready()?;
            host.same_host(&source,&identity)?;
            api.login(&password)?;
            let deliveries=api.replay(&installed,session)?;
            host.installed(Some(hashes))?;
            host.same_host(&source,&identity)?;
            host.stop()?;
            let samples=deliveries.each_ref().map(|row|row.matched);
            let observed=json!({"platform":self.host.target.platform()?,"image_config":self.host.image.config,
                "host_sha256":source,"host_run_id":host.id,"init_run_id":init,"prior_database_sha256":database,
                "installation_sha256":identity,"installed":{"southward":hashes[0],"northward":hashes[1]},
                "driver_duplicate_refused":true,"driver_reference_observed":true,"samples":samples,"deliveries":deliveries,
                "broker_acknowledged":true,"same_sqlite":true,"operation_id":installed.operation.operation_id,"same_operation_on_replay":true});
            Ok((observed,identity,source))
        })?;
        ensure!(
            entry["prior_database_sha256"] == digest(&prior.join(DATABASE))?
                && identity == digest(&prior.join(IDENTITY))?,
            "Restore input changed after the controlled write"
        );
        let rollback = self.container(Boot::Service, |host| {
            host.restore(&prior)?;
            host.start()?;
            let api = Api {
                destination: Destination::Linux {
                    proxy: host.proxy()?,
                    topic,
                    host,
                },
                work,
                endpoint: self.host.peer,
                next: &next,
                run: self.run,
            };
            api.ready()?;
            host.same_host(&source, &identity)?;
            api.login(&password)?;
            clean(&api)?;
            host.installed(None)?;
            host.stop()?;
            Ok(host.id.clone())
        })?;
        entry["rollback_run_id"] = json!(rollback);
        entry["restore_matched_installation"] = json!(true);
        Ok(entry)
    }
}

#[cfg(test)]
mod tests {
    use super::{snapshot, DATABASE, IDENTITY};
    use anyhow::Result as AnyhowResult;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn only_a_single_container_host_stream_can_supply_the_peer_endpoint() {
        for host in ["0.250.250.254", "192.168.65.254"] {
            let reply = format!("{host} STREAM host.docker.internal\n{host} DGRAM\n{host} RAW");
            assert!(super::host_route(&reply).is_ok_and(|ip| ip.to_string() == host));
            for bad in [
                reply.replace(host, "0.0.0.0"),
                reply.replace(host, "8.8.8.8"),
                reply.replace("host.docker.internal", "unrelated"),
                format!("{reply}\n{reply}"),
                format!("{reply}\n172.17.2.4 DGRAM"),
                format!("{host} DGRAM"),
            ] {
                assert!(super::host_route(&bad).is_err(), "{bad}");
            }
        }
    }

    #[test]
    fn prior_installation_is_a_detached_copy_with_no_foreign_members() -> AnyhowResult<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let host = root.join("instance");
        fs::create_dir_all(host.join("data/ng-gateway.db.identity"))?;
        fs::write(host.join(DATABASE), b"old")?;
        assert!(snapshot(&host, &root.join("incomplete")).is_err());
        fs::write(host.join(IDENTITY), b"installation")?;
        let good = root.join("prior");
        snapshot(&host, &good)?;
        fs::write(host.join(DATABASE), b"new")?;
        assert_eq!(fs::read(good.join(DATABASE))?, b"old");
        let link = host.join("data/foreign");
        symlink(good.join(DATABASE), &link)?;
        assert!(snapshot(&host, &root.join("redirect")).is_err());
        fs::remove_file(&link)?;
        fs::hard_link(good.join(DATABASE), &link)?;
        assert!(snapshot(&host, &root.join("shared")).is_err());
        Ok(())
    }
}
