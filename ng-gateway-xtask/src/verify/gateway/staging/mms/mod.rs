//! One-way driver instrumentation owned by the commissioning verifier.
//! Only the private driver source directory is materialized. The three
//! reviewed edits cannot be extended by a caller, a report or a build flag.
use super::{
    catalog,
    tree::{self, Git},
};
use crate::{
    isolated_compiler::{MMS, RECEIPT},
    verify::{
        evidence::{bounded_bytes, decode, regular_digest},
        execution::{CommandSpec, RunContext},
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, path::Path};
use tempfile::TempDir;

const PATCH: &str =
    "ng-gateway-xtask/verification/performance/commissioning-events/mms-receipts.patch";
const PATCH_SHA: &str = "36b59f7347e1319315233abd783cff128735a6c60184b89bd131979427763a46";
const OBSERVER: &str = "receive_trace.rs";
const OBSERVER_SHA: &str = "4187584c9c4705aef270cee344a89047dd52d1430277b4e859169b752f57be59";
const BOUNDARIES: [(&str, &str, &str); 3] = [
    (
        "lib.rs",
        "25054c0585970e459267542b5aff17f6c058a3e930fae58507dd2eed24c7c108",
        "ccda23f4899cba3baf8f587ab0adf24fdb4f37c9f04e71d40dd9a83841dd502c",
    ),
    (
        "association.rs",
        "6d63a59cc63cb2c8d9ca4b9cafc1a1be3815e2e52f94f862e7a67749d8037825",
        "071f1c3870027bb310cce437ef18ccd8803956539a876be26c7a4fe15f100b86",
    ),
    (
        "session/mod.rs",
        // Only import bindings changed. The assembly test reverses the same
        // edits in both images and checks both earlier reviewed pairs.
        "b9991cade559d8f1624480c42a2f20e5ff738116181a6588300b2e6fabad76a2",
        "aa56e211507ce3781214bcd4166b87796d4491c960735fe65b304792685183c0",
    ),
];

type Inputs = BTreeMap<String, String>;

fn inventory(source: &Path) -> AnyhowResult<Inputs> {
    let mut files = Inputs::new();
    tree::visit(source, |path, name| {
        ensure!(
            files.len() < 256
                && files
                    .insert(name.to_owned(), regular_digest(path, 4 * 1024 * 1024)?)
                    .is_none(),
            "Invalid IEC driver input {name}"
        );
        Ok(())
    })?;
    Ok(files)
}

fn measured(mut files: Inputs) -> AnyhowResult<Inputs> {
    for (name, original, instrumented) in BOUNDARIES {
        let input = files
            .get_mut(name)
            .with_context(|| format!("Missing IEC {name}"))?;
        ensure!(input == original, "Unreviewed IEC measurement input {name}");
        *input = instrumented.to_owned();
    }
    ensure!(
        files
            .insert(OBSERVER.to_owned(), OBSERVER_SHA.to_owned())
            .is_none(),
        "Receipt recorder already exists in product"
    );
    Ok(files)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::verify::gateway) struct Observation {
    original_sha256: String,
    measured_sha256: String,
    patch_sha256: String,
    verifier_sha256: String,
    arguments: Vec<String>,
}

impl Observation {
    pub(in crate::verify::gateway) fn verify(
        &self,
        root: &Path,
        verifier: &str,
    ) -> AnyhowResult<()> {
        let original = inventory(&root.join(MMS.source))?;
        let index = MMS.validate(root, &self.arguments)?;
        ensure!(
            self.verifier_sha256 == verifier
                && self.patch_sha256 == PATCH_SHA
                && regular_digest(&root.join(PATCH), 32 * 1024)? == PATCH_SHA
                && self.original_sha256 == catalog::identity(&original)?
                && self.measured_sha256 == catalog::identity(&measured(original)?)?
                && Path::new(&self.arguments[index])
                    == root.join("target").join(MMS.stage).join("src/lib.rs"),
            "Unbound IEC measurement inputs"
        );
        Ok(())
    }
}

pub(in crate::verify::gateway) struct Staged {
    private: TempDir,
    original: Inputs,
}

impl Staged {
    /// A stable compiler path makes the SDK input reproducible. Exclusive
    /// creation rejects another owner; TempDir retires only this invocation.
    pub(in crate::verify::gateway) fn prepare(
        root: &Path,
        verifier: &Path,
        verifier_sha: &str,
        run: &RunContext,
        command: &mut CommandSpec,
    ) -> AnyhowResult<Self> {
        let source = root.join(MMS.source);
        let original = inventory(&source)?;
        let expected = measured(original.clone())?;
        let patch = bounded_bytes(&root.join(PATCH), 32 * 1024)?;
        ensure!(
            catalog::hash(&patch) == PATCH_SHA,
            "Changed IEC receipt patch"
        );
        let private = MMS.prepare(root, verifier, verifier_sha, command.command())?;
        let directory = private.path().join("src");
        for name in original.keys() {
            let next = directory.join(name);
            fs::create_dir_all(next.parent().context("Missing IEC module path")?)?;
            fs::copy(source.join(name), next)?;
        }
        ensure!(
            inventory(&directory)? == original,
            "Modified staged IEC input"
        );
        let git = Git::new(root, run)?;
        git.run(&directory, &["apply", "--no-index", "--check", "-"], &patch)?;
        git.run(&directory, &["apply", "--no-index", "-"], &patch)?;
        ensure!(
            inventory(&directory)? == expected,
            "Modified IEC receipt observer"
        );
        Ok(Self { private, original })
    }

    pub(in crate::verify::gateway) fn finish(
        self,
        root: &Path,
        verifier: &str,
    ) -> AnyhowResult<Observation> {
        let directory = self.private.path();
        let receipt = Observation {
            original_sha256: catalog::identity(&self.original)?,
            measured_sha256: catalog::identity(&inventory(&directory.join("src"))?)?,
            patch_sha256: PATCH_SHA.into(),
            verifier_sha256: regular_digest(&directory.join(MMS.program), u64::MAX)?,
            arguments: decode(bounded_bytes(&directory.join(RECEIPT), 128 * 1024)?.as_slice())?,
        };
        receipt.verify(root, verifier)?;
        self.private.close()?;
        Ok(receipt)
    }
}

#[cfg(test)]
#[path = "../../../../../tests/unit/mms_observer.rs"]
mod tests;
