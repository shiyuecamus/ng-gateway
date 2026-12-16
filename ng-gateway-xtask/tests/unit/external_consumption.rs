//! Synthetic substitutions differ from genuine anonymous registry consumption.
use super::{Archives, Consumer, Role, EXTERNAL, PACKAGES};
use crate::verify::abi::digest;
use anyhow::Result as AnyhowResult;
use std::{collections::BTreeMap, fs, os::unix::fs::symlink};

const INDEX: &str = "sparse+http://127.0.0.1:29167/";

/// The original, the staged source and the external lock are three independent obligations.
#[test]
fn later_source_and_lock_replacements_cannot_reuse_a_consumer() -> AnyhowResult<()> {
    for role in [Role::Southward, Role::Northward, Role::Budget] {
        let owner = tempfile::tempdir()?;
        let root = owner.path().canonicalize()?;
        let fixture = root.join("fixture");
        let work = root.join(role.name());
        let name = "src/lib.rs";
        for dir in [&fixture, &work] {
            fs::create_dir_all(dir.join("src"))?;
            fs::write(dir.join(name), "pub struct Installed;")?;
        }
        let lock = work.join("Cargo.lock");
        fs::write(&lock, "version = 4")?;
        let inputs = BTreeMap::from([(name.to_owned(), digest(&fixture.join(name))?)]);
        let consumer = Consumer {
            role,
            fixture: fixture.clone(),
            work: work.clone(),
            staged: inputs.clone(),
            inputs,
            lock_sha256: digest(&lock)?,
        };
        consumer.recheck()?;
        for path in [fixture.join(name), work.join(name), lock] {
            let bytes = fs::read(&path)?;
            fs::write(&path, "changed after Cargo")?;
            assert!(consumer.recheck().is_err(), "{role:?} {}", path.display());
            fs::write(&path, bytes)?;
            consumer.recheck()?;
        }
        fs::remove_file(work.join(name))?;
        symlink(fixture.join(name), work.join(name))?;
        assert!(consumer.recheck().is_err());
    }
    Ok(())
}

#[test]
fn every_public_crate_requires_the_anonymous_source_and_digest() -> AnyhowResult<()> {
    let fixture = tempfile::tempdir()?;
    let archives = Archives {
        directory: fixture.path().canonicalize()?,
        version: "0.5.0".parse()?,
        checksums: PACKAGES
            .into_iter()
            .enumerate()
            .map(|(n, p)| (p.to_owned(), format!("{:064x}", n + 1)))
            .collect(),
        dependencies: BTreeMap::new(),
    };
    for role in [Role::Budget, Role::Northward, Role::Southward] {
        let mut lock = format!(
            "version = 4\n[[package]]\nname={:?}\nversion=\"0.1.0\"\n",
            role.package()
        );
        for (name, sha) in &archives.checksums {
            lock.push_str(&format!("[[package]]\nname={name:?}\nversion=\"0.5.0\"\nsource={INDEX:?}\nchecksum={sha:?}\n"));
        }
        role.verify_lock(archives.version.as_str(), &archives.checksums, INDEX, &lock)?;
        role.verify_lock(
            archives.version.as_str(),
            &archives.checksums,
            INDEX,
            &lock.replace(INDEX, &format!("registry+{INDEX}")),
        )?;
        for swap in [
            lock.replacen(INDEX, EXTERNAL, 1),
            lock.replacen(INDEX, "git+https://example.invalid/sdk", 1),
            lock.replacen("0.5.0", "0.4.0", 1),
            lock.replace("ng-gateway-error", "ng-gateway-sdk"),
            lock.replace("ng-gateway-plugin-wire", "not-from-the-stage"),
            lock.replace(&archives.checksums["ng-gateway-models"], &"f".repeat(64)),
            lock.replacen(&format!("source={INDEX:?}\n"), "", 1),
        ] {
            assert!(role
                .verify_lock(archives.version.as_str(), &archives.checksums, INDEX, &swap)
                .is_err());
        }
    }
    Ok(())
}

#[test]
fn an_alternate_manifest_or_renamed_local_edge_cannot_substitute_for_the_example(
) -> AnyhowResult<()> {
    let manifest = r#"[package]
name = "foundation-sdk-budget-consumer"
version = "0.1.0"
[workspace]
[lib]
crate-type=["cdylib"]
[dependencies]
ng-gateway-sdk = "=0.5.0"
"#;
    assert!(Role::Budget
        .manifest(manifest, "0.5.0", true)?
        .contains("foundation"));
    for input in [
        manifest.replace("=0.5.0", "^0.5.0"),
        format!("{manifest}other={{ package=\"ng-gateway-sdk\",version=\"=0.5.0\" }}\n"),
        format!("{manifest}[patch.crates-io]\nother={{path=\"../helper\"}}"),
        format!("{manifest}other={{path=\"../private\"}}\n"),
    ] {
        assert!(Role::Budget.manifest(&input, "0.5.0", true).is_err());
    }
    Ok(())
}
