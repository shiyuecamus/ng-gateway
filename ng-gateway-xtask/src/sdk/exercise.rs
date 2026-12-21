//! Own the complete, bounded qualification of a selected SDK release.
use super::{
    archive::Archives,
    arguments::Verification,
    contract::Contract,
    installation::guest::Host,
    linux::{Compiler, Site},
    record,
    remote::Remote,
    source,
    staging::Program,
};
use crate::verify::{
    abi::digest, broker::Broker, checkout, docker::Engine, execution::RunContext, peer::Peer,
    peers::NATIVE_BROKER,
};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    fs,
    path::{self, Path},
};
use tempfile::Builder as TempBuilder;

impl Verification {
    /// Both input modes must pass exactly the same OCI reader and runtime observations.
    pub(super) fn qualify(
        &self,
        root: &Path,
        archives: Archives,
        contract: &Contract,
        run: &RunContext,
    ) -> AnyhowResult<()> {
        self.archives(&archives)?;
        let output = path::absolute(&self.output)?;
        ensure!(!output.try_exists()?, "An SDK result already exists");
        let selected = self.selection();
        let local;
        let (archives, source) = if self.local_archive.is_some() {
            local = archives
                .stage()
                .context("Verify Cargo tmp-registry for local SDK consumption")?;
            (&local.archives, Some(&local))
        } else {
            (&archives, None)
        };
        let staged = source.is_some();
        let identity = checkout::current(root)?;
        let modbus = Program::open(&self.modbus_peer).context("Inspect SDK Modbus peer")?;
        let scratch = TempBuilder::new().prefix("ng-sdk-consumption-").tempdir()?;
        let work = scratch.path().canonicalize()?;
        ensure!(
            !work.starts_with(root) && work.read_dir()?.next().is_none(),
            "SDK verification requires an empty private directory outside the checkout"
        );
        let attempt = (|| {
            let engine = Engine::local(&work.join("engine"), run)?;
            Broker::inspect(&work.join("preflight"), NATIVE_BROKER, run)?;
            let peer = Peer::build(root, &work, run)?;
            let archive = match &self.local_archive {
                Some(file) => Path::new(file).canonicalize()?,
                None => {
                    let file = work.join("public.oci.tar");
                    Remote {
                        work: &work,
                        peer: &peer,
                        run,
                        selected: &selected,
                        version: &contract.version,
                    }
                    .download(&file)?;
                    file
                }
            };
            let before = digest(&archive)?;
            let (mut layout, images, documents) = selected.open(&archive, &contract.version)?;
            let compilers = Compiler::resolve(root, &engine, run)?;
            let site = Site {
                root,
                engine: &engine,
                archives,
                contract,
                peer: &peer,
                run,
            };
            let first = compilers.first().context("Missing Docker compiler")?;
            let mut builds = json!({});
            let mut registries = json!({});
            let mut manifests = json!({});
            for compiler in &compilers {
                let arch = compiler.target.architecture()?;
                ensure!(
                    first.raw_index == compiler.raw_index && builds.get(arch).is_none(),
                    "Replaced or repeated compiler descriptor"
                );
                let (results, registry) = site.consume(&work.join(arch), compiler, source)?;
                builds[arch] = results;
                if let Some(data) = registry {
                    registries[arch] = data;
                }
                manifests[arch] = json!(compiler.raw_manifest);
            }
            let mut runs = Vec::new();
            for compiler in &compilers {
                let target = compiler.target;
                let arch = target.architecture()?;
                let host = Host {
                    engine: &engine,
                    peer: &peer,
                    modbus: &modbus,
                    target,
                    image: images
                        .get(&target)
                        .context("No matching installed SDK host")?,
                };
                runs.push(
                    host.exercise(&work.join(arch), &builds[arch], &mut layout, run)
                        .with_context(|| {
                            format!("SDK install, controlled write, restart and rollback on {arch}")
                        })?,
                );
            }
            ensure!(
                digest(&archive)? == before,
                "SDK archive changed during qualification"
            );
            Ok::<Value, AnyhowError>(
                json!({"selection":selected,"version":contract.version,"abi":contract.major,
                "checkout":identity,"modbus_peer_sha256":modbus.hash,"verification_peer_sha256":peer.sha256,
                "local_archive_sha256":staged.then_some(&before),"documents":documents,
                "compiler_index":first.raw_index,"compiler_manifests":manifests,"registries":registries,
                "qualification":{"builds":builds,"runs":runs,"staged":staged}}),
            )
        })();
        let data = match (attempt, scratch.close()) {
            (value, Ok(())) => value?,
            (Err(error), Err(cleanup)) => {
                return Err(error).context(format!("SDK retirement failed: {cleanup}"))
            }
            (_, Err(cleanup)) => return Err(cleanup.into()),
        };
        source::frozen(root, &selected.commit, &selected.ui_commit)?;
        archives.recheck()?;
        modbus.recheck()?;
        ensure!(
            identity == checkout::current(root)?,
            "SDK checkout changed during qualification"
        );
        run.check_active()?;
        fs::create_dir_all(output.parent().context("No SDK receipt parent")?)?;
        fs::create_dir(&output)?;
        record::finish(
            root,
            &output.canonicalize()?,
            &selected,
            &identity,
            staged,
            &data,
        )
    }
}
