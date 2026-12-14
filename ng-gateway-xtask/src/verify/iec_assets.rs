//! Verify the bytes embedded by the IEC 61850 SCL and NSD schema loaders.
use super::{
    abi::digest,
    evidence::{read_json, valid_hash},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Component, Path, PathBuf},
};

const ASSETS: &str = "ng-gateway-protocols/iec61850/assets";

fn members(
    base: &Path,
    files: &Value,
    nsd: bool,
    observed: &mut BTreeMap<PathBuf, String>,
) -> AnyhowResult<()> {
    let entries = files.as_object().context("Missing IEC member identities")?;
    ensure!(!entries.is_empty(), "Empty IEC schema profile");
    for (file, entry) in entries {
        let mut parts = Path::new(file).components();
        ensure!(
            matches!(parts.next(), Some(Component::Normal(_))) && parts.next().is_none(),
            "Invalid IEC member {file}"
        );
        let path = base.join(file);
        ensure!(
            path.is_file() && path.canonicalize()? == path,
            "Missing or redirected IEC member {}",
            path.display()
        );
        let sha = if nsd {
            ensure!(
                entry["bytes"].as_u64() == Some(path.metadata()?.len()),
                "Incorrect NSD byte length: {}",
                path.display()
            );
            &entry["sha256"]
        } else {
            entry
        };
        let actual = digest(&path)?;
        ensure!(
            valid_hash(sha) && sha == &actual,
            "IEC schema bytes differ from provenance: {}",
            path.display()
        );
        ensure!(
            observed.insert(path, actual).is_none(),
            "Repeated IEC member {file}"
        );
    }
    Ok(())
}

pub(super) fn verify(root: &Path) -> AnyhowResult<BTreeMap<PathBuf, String>> {
    let base = root.join(ASSETS);
    let mut bound = BTreeMap::new();
    for profile in ["2016", "2017B5", "2017B6"] {
        let nsd = base.join("nsd");
        let directory = nsd.join(profile);
        let source = if profile == "2016" { &nsd } else { &directory };
        let provenance: Value = read_json(&source.join("provenance.json"))?;
        ensure!(
            valid_hash(&provenance["zip_sha256"])
                && provenance["origin"]
                    .as_str()
                    .is_some_and(|uri| uri.starts_with("https://assets.iec.ch/public/tc57/")),
            "Unidentified NSD archive {profile}"
        );
        members(&directory, &provenance["files"], true, &mut bound)?;
    }
    let scl = base.join("scl");
    let provenance: Value = read_json(&scl.join("provenance.json"))?;
    for profile in ["2003", "2007B", "2007B4", "2007C5"] {
        members(
            &scl.join(profile),
            &provenance["profiles"][profile]["files"],
            false,
            &mut bound,
        )?;
    }
    let mut pending = vec![base];
    while let Some(dir) = pending.pop() {
        for item in fs::read_dir(dir)? {
            let item = item?;
            let path = item.path();
            ensure!(
                !item.file_type()?.is_symlink(),
                "Aliased IEC file {}",
                path.display()
            );
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            if path.ends_with("provenance.json") || path == scl.join("LICENSE.txt") {
                continue;
            }
            ensure!(
                bound.contains_key(&path),
                "Unregistered IEC member {}",
                path.display()
            );
        }
    }
    ensure!(
        bound.len() == 59,
        "Incomplete IEC SCL and NSD member inventory"
    );
    Ok(bound)
}

/// The six NSD and 32 SCL schema members must be present in the actual rustc dep-info.
pub(super) fn compiled(
    root: &Path,
    inputs: &Value,
    actual: &BTreeSet<PathBuf>,
) -> AnyhowResult<usize> {
    let files = verify(root)?;
    let mut expected = BTreeSet::new();
    for (path, sha) in files {
        let relative = path
            .strip_prefix(root)?
            .to_str()
            .context("Invalid IEC path")?;
        ensure!(
            inputs[relative] == sha,
            "IEC file was not part of this Release: {relative}"
        );
        let name = path
            .file_name()
            .and_then(|value| value.to_str())
            .context("Invalid IEC member")?;
        if name.ends_with(".xsd") && (relative.contains("/nsd/") || name.starts_with("SCL")) {
            expected.insert(path);
        }
    }
    ensure!(
        expected.len() == 38 && actual == &expected,
        "Embedded IEC files differ from Release inputs: {:?}",
        actual.symmetric_difference(&expected).next()
    );
    Ok(expected.len())
}

#[cfg(test)]
mod tests {
    use super::{compiled, members, verify};
    use crate::workspace_root;
    use anyhow::Result as AnyhowResult;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::{
        collections::{BTreeMap, BTreeSet},
        fs,
    };

    #[test]
    fn shipped_iec_assets_match_their_registered_upstream_bytes() -> AnyhowResult<()> {
        assert_eq!(verify(&workspace_root()?)?.len(), 59);
        Ok(())
    }

    #[test]
    fn byte_changes_missing_files_and_wrong_profile_do_not_reuse_release_identity(
    ) -> AnyhowResult<()> {
        let root = workspace_root()?;
        let files = verify(&root)?;
        let mut inputs = json!({});
        let mut embedded = BTreeSet::new();
        for (path, sha) in &files {
            let rel = path.strip_prefix(&root)?.to_str().expect("asset path");
            inputs[rel] = json!(sha);
            if rel.ends_with(".xsd")
                && !rel.ends_with("IECManifest.xsd")
                && (!rel.ends_with("IECCopyright.xsd") || rel.contains("/nsd/"))
            {
                embedded.insert(path.clone());
            }
        }
        assert_eq!(compiled(&root, &inputs, &embedded)?, 38);
        let file = embedded.first().expect("embedded asset").clone();
        let key = file.strip_prefix(&root)?.to_str().expect("asset member");
        let mut changed = fs::read(&file)?;
        changed[0] ^= 1;
        let original = inputs[key].clone();
        inputs[key] = json!(hex::encode(Sha256::digest(&changed)));
        assert!(compiled(&root, &inputs, &embedded).is_err());
        inputs[key] = original;
        embedded.remove(&file);
        assert!(compiled(&root, &inputs, &embedded).is_err());
        embedded.insert(root.join("ng-gateway-protocols/iec61850/assets/scl/2003/IECManifest.xsd"));
        assert!(compiled(&root, &inputs, &embedded).is_err());
        Ok(())
    }

    #[test]
    fn newline_conversion_breaks_the_published_file_identity() -> AnyhowResult<()> {
        let scratch = tempfile::tempdir()?;
        let base = scratch.path().canonicalize()?;
        let path = base.join("SCL.xsd");
        let original = b"<schema/>\r\n";
        let expected = json!({"SCL.xsd":hex::encode(Sha256::digest(original))});
        fs::write(&path, original)?;
        members(&base, &expected, false, &mut BTreeMap::new())?;
        fs::write(&path, b"<schema/>\n")?;
        assert!(members(&base, &expected, false, &mut BTreeMap::new()).is_err());
        Ok(())
    }
}
