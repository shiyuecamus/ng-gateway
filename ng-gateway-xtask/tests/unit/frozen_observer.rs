//! The historical method is read from the approved trees. No old launcher is executed.
use super::{
    catalog::{self, Change, Contract},
    tree::{baseline_file, Git},
    Frozen, Overlay,
};
use crate::{
    verify::{
        abi::digest,
        execution::RunContext,
        gateway::reference::{self, DirtyBaseline},
    },
    workspace_root,
};
use anyhow::{Context, Result as AnyhowResult};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};
use toml_edit::DocumentMut;

fn workspace() -> AnyhowResult<PathBuf> {
    Ok(workspace_root()?.canonicalize()?)
}

fn files(
    dir: &Path,
    expected: &BTreeMap<String, String>,
) -> AnyhowResult<BTreeMap<String, String>> {
    expected
        .keys()
        .map(|key| Ok((key.clone(), digest(&dir.join(key))?)))
        .collect()
}

/// R004 / R092 / R093 / R094 / R095 / R096. Bind both named historical trees, never a current tool of the same name.
#[test]
fn approved_tree_and_overlay_are_independent_of_live_observer_paths() -> AnyhowResult<()> {
    let root = workspace()?;
    let owner = tempfile::tempdir()?;
    let base = owner.path().canonicalize()?;
    let run = RunContext::install()?;
    let git = Git::new(&root, &run)?;
    let contract = Contract::read(&git)?;
    assert_eq!(
        contract.approval_sha256,
        "a01be93b8bc2a21c0b53674115f28c642d973e4ca2091afcd5739d469e302cc6"
    );
    let candidate = base.join("candidate");
    fs::create_dir(&candidate)?;
    let other = git.run(
        &root,
        &[
            "clone",
            "--quiet",
            "--shared",
            "--no-checkout",
            root.to_str().context("UTF-8 local path")?,
            candidate.to_str().context("UTF-8 destination")?,
        ],
        &[],
    )?;
    assert!(other.is_empty());
    for name in [
        catalog::OBSERVER,
        "ng-gateway-bin/src/main.rs",
        reference::COLLECTION_REPAIR_PATCH,
    ] {
        let file = candidate.join(name);
        fs::create_dir_all(file.parent().context("Missing candidate folder")?)?;
        fs::write(file, b"unrelated candidate instrumentation")?;
    }
    let history = Git::new(&candidate, &run)?;
    let original = Contract::read(&history)?;
    assert_eq!(original.registry, contract.registry);
    assert_eq!(
        original.patch(Change::CollectionRepair)?,
        contract.patch(Change::CollectionRepair)?
    );
    let mut wrong = contract.registry.clone();
    wrong["baseline_reference"]["observer_sources"]["sparse_dirty"] =
        wrong["baseline_reference"]["observer_sources"]["mapped_json"].clone();
    assert!(contract.check_recipe(&wrong).is_err_and(|e| e
        .to_string()
        .contains("historical baseline observer selection")));
    let mut wrong = contract.registry.clone();
    wrong["fixed_dirty_baseline_limits"]["frozen_candidate_commit"] = json!("0".repeat(40));
    assert!(contract
        .check_recipe(&wrong)
        .is_err_and(|e| e.to_string().contains("frozen performance decision")));
    let mut bad = contract.fragment.clone();
    bad.push(b'\n');
    assert!(contract
        .check_fragment(&bad)
        .is_err_and(|e| e.to_string().contains("measured preimage or postimage")));
    let path = contract.tool_path("admit-workbooks.mjs")?;
    let bytes = git.blob(catalog::TOOLS, &path)?;
    let map = BTreeMap::from([(path.clone(), catalog::hash(&bytes))]);
    assert_eq!(
        contract.recorded_runner(&git, "admit-workbooks.mjs", &map)?,
        root.join(&path)
    );
    let different = BTreeMap::from([(path, catalog::hash(&[bytes, b"\n".to_vec()].concat()))]);
    assert!(contract
        .recorded_runner(&git, "admit-workbooks.mjs", &different)
        .is_err_and(|e| e
            .to_string()
            .contains("original admit-workbooks.mjs input changed")));
    assert!(contract
        .recorded_runner(&git, "../admit-workbooks.mjs", &map)
        .is_err());
    assert!(
        catalog::check_manifest(&"a".repeat(64), &"b".repeat(64), &BTreeMap::new())
            .is_err_and(|e| e.to_string().contains("sampling source identity"))
    );
    let observation = base.join("ingress");
    fs::create_dir(&observation)?;
    for key in contract.before.keys() {
        let file = observation.join(key);
        fs::create_dir_all(file.parent().context("No input parent")?)?;
        fs::write(file, git.blob(reference::REVISION, key)?)?;
    }
    contract.apply_ingress(&history, &observation)?;
    assert_eq!(files(&observation, &contract.after)?, contract.after);
    assert_eq!(
        digest(&observation.join(catalog::OBSERVER))?,
        "74862c08cad9b90763b0df26e0395fd96ee7aaa45a328346f6ddbfdc7783e449"
    );
    let (_, flag) = contract
        .feature
        .split_once('/')
        .context("Missing scoped feature")?;
    let binary = fs::read_to_string(observation.join("ng-gateway-bin/Cargo.toml"))?
        .parse::<DocumentMut>()?;
    let core = fs::read_to_string(observation.join("ng-gateway-core/Cargo.toml"))?
        .parse::<DocumentMut>()?;
    assert_eq!(
        binary["features"][flag][0].as_str(),
        Some(format!("ng-gateway-core/{flag}").as_str())
    );
    assert!(core["features"][flag]
        .as_array()
        .is_some_and(|a| a.is_empty()));
    owner.close()?;
    Ok(())
}

/// R099 / R100. Neither an extra insertion site nor an existing observer permits a write.
#[test]
fn ambiguous_or_occupied_observer_preserves_existing_bytes() -> AnyhowResult<()> {
    let root = workspace()?;
    let run = RunContext::install()?;
    let git = Git::new(&root, &run)?;
    let contract = Contract::read(&git)?;
    for existing in [true, false] {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().canonicalize()?;
        let output = dir.join(catalog::OBSERVER);
        for key in contract.before.keys() {
            let file = dir.join(key);
            fs::create_dir_all(file.parent().context("No parent")?)?;
            fs::write(file, git.blob(reference::REVISION, key)?)?;
        }
        if existing {
            fs::write(&output, b"existing probe")?;
        } else {
            let name = dir.join("ng-gateway-core/src/southward/ingress/collection.rs");
            let needle = "        self.commit_batches(&runtime, batches, None)?;";
            let text = fs::read_to_string(&name)?;
            assert_eq!(text.matches(needle).count(), 1);
            fs::write(
                name,
                text.replacen(needle, &format!("{needle}\n{needle}"), 1),
            )?;
        }
        let before = files(&dir, &contract.before)?;
        let error = contract
            .apply_ingress(&git, &dir)
            .expect_err("Unexpected replacement");
        if existing {
            assert!(error.to_string().contains("already exists"));
            assert_eq!(fs::read(output)?, b"existing probe");
        } else {
            assert!(error.to_string().contains("measured preimage or postimage"));
            assert!(!output.try_exists()?);
        }
        assert_eq!(before, files(&dir, &contract.before)?);
        temp.close()?;
    }
    Ok(())
}

/// R063. The observed dirty images have disjoint approved boundaries, including independently pinned hashes.
#[test]
fn actual_git_overlays_change_exactly_the_registered_sources() -> AnyhowResult<()> {
    let root = workspace()?;
    let temp = tempfile::tempdir()?;
    let work = temp.path().canonicalize()?;
    let run = RunContext::install()?;
    let frozen = Frozen::open(&root, &work, &run)?;
    assert_eq!(frozen.original.len(), 3847);
    assert!(baseline_file("ng-gateway-sdk/boot-contract"));
    let mut observed = None;
    for (i, overlay) in Overlay::ALL.into_iter().enumerate() {
        let stage = work.join(format!("stage-{i}"));
        let prepared = frozen.materialize(&stage, overlay)?;
        prepared.verify()?;
        assert_eq!(prepared.sha256, overlay.hash());
        if let Overlay::Dirty(kind) = overlay {
            if kind == DirtyBaseline::Original {
                observed = Some(prepared.inputs.clone());
            } else {
                let baseline = observed.as_ref().context("No unmodified dirty input")?;
                let names = prepared
                    .inputs
                    .iter()
                    .filter(|(k, v)| baseline.get(*k) != Some(*v))
                    .map(|(k, _)| k.as_str())
                    .collect::<BTreeSet<_>>();
                let allowed = if kind == DirtyBaseline::NativeWait {
                    reference::NATIVE_FILES.as_slice()
                } else {
                    reference::COLLECTION_REPAIR_FILES.as_slice()
                };
                assert_eq!(names, allowed.iter().map(|spec| spec.0).collect());
                for &(key, pre, post) in allowed {
                    assert_eq!(&baseline[key], pre);
                    assert_eq!(&prepared.inputs[key], post);
                }
            }
        }
        assert!(!stage.join("deploy/env/.env").try_exists()?);
        assert!(!stage
            .join("scripts")
            .read_dir()?
            .any(|item| item.is_ok_and(|file| file.path().extension().is_some_and(|s| s == "py"))));
        fs::remove_dir_all(stage)?;
    }
    temp.close()?;
    Ok(())
}
