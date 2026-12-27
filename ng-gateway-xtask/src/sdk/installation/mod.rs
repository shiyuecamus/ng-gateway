//! Local reference Gateway and independent Modbus peer, both owned by a single staging run.
use self::{
    api::{number, Api, Destination},
    journey::Installed,
};
use super::{consumers::Product, staging::Program};
use crate::verify::{
    abi::digest,
    broker::Session,
    evidence::{decode, read_json, records},
    execution::{CommandSpec, RunContext, ServiceExit},
    peer::Peer,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    cell::Cell,
    env::consts,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

mod api;
mod configuration;
pub(super) mod guest;
mod journey;

const TOPIC: &str = "foundation/reference/native-batch";

/// No address, database or installed module is borrowed from an existing Gateway.
pub(super) struct Installation<'a> {
    work: PathBuf,
    endpoint: &'a Peer,
    host: &'a Program,
    modbus: &'a Program,
    validator: &'a Program,
    modules: [PathBuf; 2],
    hashes: [String; 2],
    next: Cell<u32>,
}

impl<'a> Installation<'a> {
    /// Isolate installation files from the Cargo cache and configure an empty application root.
    pub(super) fn prepare(
        work: &Path,
        endpoint: &'a Peer,
        host: &'a Program,
        modbus: &'a Program,
        validator: &'a Program,
        products: [&Product; 2],
        run: &RunContext,
    ) -> AnyhowResult<Self> {
        fs::create_dir(work)?;
        for program in [host, modbus, validator] {
            program.recheck()?;
        }
        let selected = endpoint.select_port(work, run)?;
        let config=format!("[general]\nruntime_dir = {}\n[general.engineering]\nvalidator_path = {}\n[web]\nhost = \"127.0.0.1\"\nport = {selected}\n[web.ui]\nenabled = false\n",
            serde_json::to_string(work)?,serde_json::to_string(&validator.path)?);
        File::create_new(work.join("gateway.toml"))?.write_all(config.as_bytes())?;
        let modules = ["southward", "northward"].map(|name| {
            work.join(format!(
                "libfoundation_sdk_{name}_consumer{}",
                consts::DLL_SUFFIX
            ))
        });
        let mut hashes = [String::new(), String::new()];
        for (i, product) in products.into_iter().enumerate() {
            ensure!(
                modules[i].file_name() == product.image.file_name(),
                "Wrong registry module"
            );
            let mut out = File::create_new(&modules[i])?;
            io::copy(&mut File::open(&product.image)?, &mut out)?;
            out.sync_all()?;
            hashes[i] = digest(&modules[i])?;
            ensure!(
                product.proof["image_sha256"] == hashes[i],
                "Substituted SDK library"
            );
        }
        Ok(Self {
            work: work.to_owned(),
            endpoint,
            host,
            modbus,
            validator,
            modules,
            hashes,
            next: Cell::new(0),
        })
    }

    fn gateway(&self, init: bool) -> AnyhowResult<CommandSpec> {
        self.host.recheck()?;
        self.validator.recheck()?;
        let mut spec = CommandSpec::new(
            &self.host.path,
            &self.work,
            Duration::from_secs(if init { 60 } else { 300 }),
        )?;
        if init {
            spec.command().arg("--init-empty");
        }
        spec.command()
            .arg("--config")
            .arg(self.work.join("gateway.toml"))
            .env("HOME", &self.work);
        Ok(spec)
    }

    /// The C peer writes its complete ready record only after the loopback listener is bound.
    fn reference_port(work: &Path, run: &RunContext) -> AnyhowResult<u16> {
        let start = Instant::now();
        let path = work.join("reference.stdout");
        loop {
            run.check_active()?;
            let mut bytes = Vec::new();
            File::open(&path)?.take(1024).read_to_end(&mut bytes)?;
            if let Some(end) = bytes.iter().position(|b| *b == b'\n') {
                let row: Value = decode(&bytes[..end])?;
                let port: u16 = serde_json::from_value(row["port"].clone())?;
                ensure!(
                    row["mode"] == "tcp" && row["library"] == "3.2.0" && port != 0,
                    "Wrong reference peer"
                );
                return Ok(port);
            }
            ensure!(
                bytes.len() < 1024 && start.elapsed() < Duration::from_secs(5),
                "No timely Modbus readiness"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn stored(&self, installed: &Installed, run: &RunContext) -> AnyhowResult<()> {
        let mut query = self.endpoint.command(&self.work, Duration::from_secs(5))?;
        query.command().arg("inspect-point");
        let request = json!({"device":installed.device,"inode":installed.inode,"point":number(&installed.point["id"])?});
        let raw = query.run(
            run,
            &self.work.join("stored"),
            &serde_json::to_vec(&request)?,
        )?;
        raw.require_success()?;
        let stored: Value = read_json(&raw.log.context("Missing SQLite readback")?.path)?;
        ensure!(
            stored
                == json!({"unit":"kPa","min_value":-13.25,"max_value":1024.5,"driver_config":{"address":11}}),
            "Stored point differs from its independently registered form"
        );
        Ok(())
    }

    /// Check the terminal physical trace after both sessions and all retries have stopped.
    fn physical(work: &Path) -> AnyhowResult<u64> {
        let mut writes = 0u64;
        let mut reads = 0;
        let mut last = None;
        records(&work.join("reference.stdout"), |_, line| {
            let row: Value = decode(line.as_bytes())?;
            if let Some(code) = row.get("function") {
                ensure!(row["unit"] == 1, "Unexpected Modbus unit");
                if code == 6 {
                    ensure!(
                        row["address"] == 11 && row["quantityOrValue"] == 542,
                        "Wrong physical write"
                    );
                    writes += 1;
                } else {
                    ensure!(code == 3, "Unexpected physical operation");
                    reads += 1;
                }
                ensure!(
                    row["writes"] == writes && row["reads"] == reads,
                    "Physical sequence gap"
                );
            }
            last = Some(row);
            Ok(())
        })?;
        ensure!(
            writes == 1 && reads > 0 && last.is_some_and(|row| row["active"] == 0),
            "Missing physical reads, duplicate write or leaked Modbus client ({reads}/{writes})"
        );
        Ok(writes)
    }

    fn api<'b>(&'b self, run: &'b RunContext) -> Api<'b> {
        Api {
            destination: Destination::Host,
            work: &self.work,
            next: &self.next,
            endpoint: self.endpoint,
            run,
        }
    }

    pub(super) fn exercise(&self, broker: &Session<'_>, run: &RunContext) -> AnyhowResult<Value> {
        let peer = CommandSpec::new(&self.modbus.path, &self.work, Duration::from_secs(660))?;
        let (samples, terminal) = peer.with_service(
            run,
            &self.work.join("reference"),
            &[],
            ServiceExit::ReissuedTerm,
            |owner, _| {
                let port = Self::reference_port(&self.work, owner)?;
                self.gateway(true)?
                    .run(owner, &self.work.join("init"), &[])?
                    .require_success()?;
                let password = format!("Disposable SDK operator {}", Uuid::new_v4());
                let (installed, _) = self.gateway(false)?.with_service(
                    owner,
                    &self.work.join("initial"),
                    &[],
                    ServiceExit::Success,
                    |scope, _| {
                        let api = self.api(scope);
                        api.ready()?;
                        api.rotate(&password)?;
                        api.install(port, &self.hashes, broker)
                    },
                )?;
                self.stored(&installed, owner)?;
                let (observed, _) = self.gateway(false)?.with_service(
                    owner,
                    &self.work.join("restart"),
                    &[],
                    ServiceExit::Success,
                    |scope, _| {
                        let api = self.api(scope);
                        api.ready()?;
                        api.login(&password)?;
                        let deliveries = api.replay(&installed, broker)?;
                        let scopes = api.attributes(&installed, broker)?;
                        Ok(json!({"initial":deliveries[0].matched,"after_write":deliveries[1].matched,
                        "after_restart":deliveries[2].matched,"attribute_scopes":scopes,"deliveries":deliveries}))
                    },
                )?;
                Ok(observed)
            },
        )?;
        let writes = Self::physical(&self.work)?;
        for (path, expected) in self.modules.iter().zip(&self.hashes) {
            ensure!(digest(path)? == *expected, "SDK upload changed");
        }
        let broker_confirmations = broker.sdk_confirmed(run, TOPIC)?;
        Ok(
            json!({"host_sha256":self.host.hash,"southward_sha256":self.hashes[0],"northward_sha256":self.hashes[1],
            "peer_sha256":self.modbus.hash,"reference_exit":terminal.facts.exit_code,
            "physical_writes":writes,"readback_samples":samples,"same_sqlite_file":true,
            "same_operation_on_replay":true,"broker_acknowledged":true,"broker_confirmations":broker_confirmations}),
        )
    }
}
