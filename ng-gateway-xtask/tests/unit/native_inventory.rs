//! The independent opened-file identities must agree with the original Cargo handoff.
use super::{BuildManifest, Kind, Opened, Proof, Target};
use crate::{
    build_artifacts::{ArtifactReceipt, PackageInputs},
    package::version::GatewayVersion,
    sdk::contract::Contract,
    verify::abi::digest,
    workspace_root,
};
use anyhow::{Context, Result as AnyhowResult};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

#[test]
fn named_products_require_their_actual_platform_and_independent_files() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let target = Target::host()?;
    let (names, packages) = Kind::Full.members(target)?;
    let tree = "2".repeat(64);
    let package = PackageInputs {
        target: None,
        packages: packages.into_iter().collect(),
        ui_tree: tree.clone(),
        ui_embedded: true,
        cargo_lock_sha256: digest(&root.join("Cargo.lock"))?,
        gateway_version: GatewayVersion::declared(&root)?,
        sdk_version: Contract::read(&root)?.version,
    };
    let mut inventory = BTreeMap::new();
    let mut opened = BTreeMap::new();
    let mut artifacts = Vec::new();
    for (i, name) in names.keys().enumerate() {
        let sha = format!("{:064x}", if i == 1 { 0 } else { i });
        artifacts.push(ArtifactReceipt {
            filename: name.clone(),
            sha256: sha.clone(),
        });
        inventory.insert(name.clone(), sha.clone());
        opened.insert(
            name.clone(),
            Opened {
                device: 1,
                inode: i as u64 + 1,
                length: 256,
                sha256: sha,
            },
        );
    }
    let manifest = BuildManifest {
        build_id: "a".repeat(64),
        artifacts,
        package: Some(package),
    };
    let id = hex::encode(Sha256::digest(serde_json::to_vec_pretty(&manifest)?));
    inventory.insert(BuildManifest::FILENAME.into(), id);
    let mut proof = Proof {
        platform: target.triple().to_owned(),
        manifest,
        files: opened,
    };
    let check = |proof: &Proof, files: &BTreeMap<String, String>| {
        proof.verify(&root, files, &proof.manifest.build_id, Some(&tree))
    };
    check(&proof, &inventory)?;
    let mut same = inventory.clone();
    for digest in same.values_mut() {
        *digest = "7".repeat(64);
    }
    assert!(check(&proof, &same).is_err());
    let mut extra = inventory.clone();
    extra.insert("undeclared".into(), "5".repeat(64));
    assert!(check(&proof, &extra).is_err());
    let mut swap = inventory.clone();
    let s7 = names
        .keys()
        .find(|name| name.starts_with("libng_driver_s7."))
        .context("S7 entry")?;
    let hash = swap.remove(s7).context("S7 hash")?;
    assert!(check(&proof, &swap).is_err());
    swap.insert(
        format!(
            "libng_driver_s7.{}",
            if target.linux() { "dylib" } else { "so" }
        ),
        hash,
    );
    assert!(check(&proof, &swap).is_err());
    proof
        .files
        .values_mut()
        .nth(1)
        .context("No second native file")?
        .inode = 1;
    assert!(check(&proof, &inventory).is_err());
    Ok(())
}
