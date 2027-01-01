//! Assemble immutable, role-specific comparison sources in private directories.
use self::{
    catalog::{Change, Contract},
    tree::Git,
};
use super::reference::{self, DirtyBaseline};
use crate::verify::{abi::digest, execution::RunContext};
use anyhow::{ensure, Context, Result as AnyhowResult};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    str,
};

pub(super) mod catalog;
pub(super) mod mms;
pub(super) mod tree;

#[cfg(test)]
#[path = "../../../../tests/unit/frozen_observer.rs"]
mod tests;

/// A staged tree has one measurement method. Neither a caller nor a score can append a patch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Ord, PartialOrd)]
pub(super) enum Overlay {
    Zero,
    ZeroRepair,
    Dirty(DirtyBaseline),
    Preparation,
    Mapping,
    Monitor,
    Snapshot,
    Native,
    Fanout,
}

impl Overlay {
    pub(super) const ALL: [Self; 11] = [
        Self::Zero,
        Self::ZeroRepair,
        Self::Dirty(DirtyBaseline::Original),
        Self::Dirty(DirtyBaseline::NativeWait),
        Self::Dirty(DirtyBaseline::CollectionRepair),
        Self::Preparation,
        Self::Mapping,
        Self::Monitor,
        Self::Snapshot,
        Self::Native,
        Self::Fanout,
    ];

    pub(super) fn hash(self) -> &'static str {
        match self {
            Self::Zero => "e42848416ac95520b09db4c67a8bf3900eb5a9b7086ec5a0562fdb4ba877464d",
            Self::ZeroRepair => "265f3cbe1fb37f0abfd5fde90c1e51fa13106e1661894ca9a2d2c224053daf74",
            Self::Dirty(DirtyBaseline::Original) => reference::OBSERVED,
            Self::Dirty(DirtyBaseline::NativeWait) => reference::NATIVE_WAIT_SOURCE,
            Self::Dirty(DirtyBaseline::CollectionRepair) => reference::COLLECTION_REPAIR_SOURCE,
            Self::Preparation => "f0d8c0688d559fac71b052616889d1585406effe76782941089b934abc61a95a",
            Self::Mapping => "610c511a5e9eb2bf07458e0be278a18c0ceef44d0b416b07ab08aed9619741de",
            Self::Monitor => "c7cfd745e0361ab62556babda574aa198d8efa41cd57fddef835bb8b080dab12",
            Self::Snapshot => "5529ba8a6ee94a4ae331f92766981f3b80e6b23fdb309d14070491e5ecea8214",
            Self::Native => "aab51b47e0b7250fe816c9b0051003183469d5b272a7babc511267735618d422",
            Self::Fanout => "c427f0014ddabaeb9983d61c092a73c891cad676992ff641f33452de92a78445",
        }
    }

    fn changes(self) -> &'static [Change] {
        match self {
            Self::Zero => &[Change::Ingress],
            Self::ZeroRepair => &[Change::Ingress, Change::CollectionRepair],
            Self::Dirty(DirtyBaseline::Original) => &[Change::Ingress, Change::Dirty],
            Self::Dirty(DirtyBaseline::NativeWait) => {
                &[Change::Ingress, Change::Dirty, Change::NativeWait]
            }
            Self::Dirty(DirtyBaseline::CollectionRepair) => {
                &[Change::Ingress, Change::Dirty, Change::CollectionRepair]
            }
            Self::Preparation => &[Change::Preparation],
            Self::Mapping => &[Change::Mapping],
            Self::Monitor => &[Change::Ingress, Change::Websocket],
            Self::Snapshot => &[Change::Ingress, Change::Websocket, Change::Snapshot],
            Self::Native => &[Change::Ingress, Change::Native],
            Self::Fanout => &[Change::Ingress, Change::Fanout],
        }
    }
}

fn boundaries(change: Change) -> &'static [(&'static str, &'static str, &'static str)] {
    match change {
        Change::NativeWait => &reference::NATIVE_FILES,
        Change::CollectionRepair => &reference::COLLECTION_REPAIR_FILES,
        _ => &[],
    }
}

impl Contract {
    fn affected(
        &self,
        git: &Git<'_>,
        dir: &Path,
        change: Change,
    ) -> AnyhowResult<BTreeSet<String>> {
        let raw = git.run(
            dir,
            &["apply", "--no-index", "--numstat", "-z", "-"],
            self.patch(change)?,
        )?;
        let text = str::from_utf8(&raw)?;
        ensure!(text.ends_with('\0'), "Truncated overlay metadata");
        let mut names = BTreeSet::new();
        for item in text.split_terminator('\0') {
            let [added, removed, file] = item
                .split('\t')
                .collect::<Vec<_>>()
                .try_into()
                .map_err(|_| anyhow::anyhow!("Malformed patch path"))?;
            let manifest = matches!(
                change,
                Change::Ingress | Change::Websocket | Change::Snapshot
            ) && matches!(
                file,
                "ng-gateway-bin/Cargo.toml"
                    | "ng-gateway-core/Cargo.toml"
                    | "ng-gateway-web/Cargo.toml"
            );
            ensure!(
                tree::safe(file)
                    && added.parse::<usize>().is_ok()
                    && removed.parse::<usize>().is_ok()
                    && (file.ends_with(".rs") || manifest)
                    && names.insert(file.to_owned()),
                "Invalid source path in baseline observer patch"
            );
        }
        let allowed = boundaries(change);
        ensure!(
            !names.is_empty()
                && (allowed.is_empty()
                    || names.iter().map(String::as_str).collect::<BTreeSet<_>>()
                        == allowed.iter().map(|item| item.0).collect()),
            "Unregistered cancellation patch selection"
        );
        if change == Change::Ingress {
            ensure!(
                names.iter().eq(self.after.keys()),
                "Different common ingress patch boundary"
            );
        }
        Ok(names)
    }

    fn apply(&self, git: &Git<'_>, dir: &Path, change: Change) -> AnyhowResult<()> {
        ensure!(
            dir.canonicalize()? == dir && dir.is_dir() && !dir.join(".git").try_exists()?,
            "Refusing a live checkout"
        );
        for &(name, pre, _) in boundaries(change) {
            ensure!(
                digest(&dir.join(name))? == pre,
                "Incorrect cancellation preimage {name}"
            );
        }
        let patch = self.patch(change)?;
        git.run(dir, &["apply", "--no-index", "--check", "-"], patch)?;
        git.run(dir, &["apply", "--no-index", "-"], patch)?;
        for &(name, _, post) in boundaries(change) {
            ensure!(
                digest(&dir.join(name))? == post,
                "Incorrect cancellation postimage {name}"
            );
        }
        Ok(())
    }

    fn apply_ingress(&self, git: &Git<'_>, dir: &Path) -> AnyhowResult<()> {
        let observer = dir.join(catalog::OBSERVER);
        ensure!(
            !observer.try_exists()? && !observer.is_symlink(),
            "Original observer already exists"
        );
        self.check_fragment(&self.fragment)?;
        let verify =
            |map: &BTreeMap<String, String>| -> AnyhowResult<()> {
                for (file, sha) in map {
                    let path = dir.join(file);
                    ensure!(path.canonicalize()?==path && path.is_file() && digest(&path)?==*sha,
                    "The common ingress overlay differs from its measured preimage or postimage");
                }
                Ok(())
            };
        verify(&self.before)?;
        self.apply(git, dir, Change::Ingress)?;
        verify(&self.after)
    }
}

pub(super) struct Frozen<'a> {
    git: Git<'a>,
    tree: PathBuf,
    pub(super) contract: Contract,
    pub(super) original: BTreeMap<String, String>,
}

impl<'a> Frozen<'a> {
    pub(super) fn open(root: &'a Path, work: &Path, run: &'a RunContext) -> AnyhowResult<Self> {
        ensure!(
            work.canonicalize()? == work && work.is_dir(),
            "Invalid comparison owner"
        );
        let git = Git::new(root, run)?;
        let contract = Contract::read(&git)?;
        contract.verify_inputs(root)?;
        let tree = work.join("original");
        let original = git.export(&tree)?;
        ensure!(
            original
                .get("Cargo.lock")
                .is_some_and(|hash| hash
                    == "481fa7d14929546541593d499fd056a6eeb62f832b3a2cb5a86ed4254ba8066c"),
            "Changed original comparison lock"
        );
        catalog::check_manifest(
            reference::ORIGINAL,
            &catalog::identity(&original)?,
            &original,
        )?;
        Ok(Self {
            git,
            tree,
            contract,
            original,
        })
    }

    /// Materialize immutable siblings with hard links. Patch targets receive separate inodes.
    pub(super) fn materialize(&self, dir: &Path, overlay: Overlay) -> AnyhowResult<Prepared> {
        ensure!(
            !dir.is_symlink()
                && !dir.try_exists()?
                && dir
                    .parent()
                    .is_some_and(|p| p.canonicalize().as_deref().is_ok_and(|v| v == p)),
            "Comparison checkout already exists or has a redirected parent"
        );
        let changes = overlay.changes();
        let mut mutable = BTreeSet::new();
        for &change in changes {
            mutable.extend(self.contract.affected(&self.git, &self.tree, change)?);
        }
        fs::create_dir(dir)?;
        tree::visit(&self.tree, |path, name| {
            let next = dir.join(name);
            fs::create_dir_all(next.parent().context("Missing new observer folder")?)?;
            if mutable.contains(name) {
                fs::copy(path, next)?;
            } else {
                fs::hard_link(path, next)?;
            }
            Ok(())
        })?;
        ensure!(
            tree::inputs(dir)? == self.original,
            "Different materialized measurement baseline"
        );
        for &change in changes {
            if change == Change::Ingress {
                self.contract.apply_ingress(&self.git, dir)?;
            } else {
                self.contract.apply(&self.git, dir, change)?;
            }
        }
        let inputs = tree::inputs(dir)?;
        ensure!(
            self.original.keys().all(|key| inputs.contains_key(key))
                && inputs
                    .iter()
                    .all(|(key, sha)| mutable.contains(key) || self.original.get(key) == Some(sha))
                && mutable.iter().all(|key| inputs.contains_key(key)),
            "Unapproved historical patch boundary"
        );
        let sha256 = catalog::identity(&inputs)?;
        ensure!(
            sha256 == overlay.hash(),
            "Wrong {overlay:?} historical postimage {sha256}"
        );
        let feature = changes
            .contains(&Change::Ingress)
            .then(|| self.contract.feature.clone());
        Ok(Prepared {
            dir: dir.into(),
            inputs,
            sha256,
            feature,
            overlay,
        })
    }
}

pub(super) struct Prepared {
    pub(super) dir: PathBuf,
    pub(super) inputs: BTreeMap<String, String>,
    pub(super) sha256: String,
    pub(super) feature: Option<String>,
    pub(super) overlay: Overlay,
}

impl Prepared {
    pub(super) fn verify(&self) -> AnyhowResult<()> {
        ensure!(
            tree::inputs(&self.dir)? == self.inputs
                && self.sha256 == self.overlay.hash()
                && self.feature.is_some() == self.overlay.changes().contains(&Change::Ingress),
            "Staged source bytes or selected role changed"
        );
        Ok(())
    }
}

impl Prepared {
    pub(super) fn retained(dir: PathBuf, overlay: Overlay) -> AnyhowResult<Self> {
        let inputs = tree::inputs(&dir)?;
        let feature = overlay
            .changes()
            .contains(&Change::Ingress)
            .then(catalog::feature)
            .transpose()?;
        let sha256 = catalog::identity(&inputs)?;
        let prepared = Self {
            dir,
            inputs,
            feature,
            sha256,
            overlay,
        };
        prepared.verify()?;
        Ok(prepared)
    }
}
