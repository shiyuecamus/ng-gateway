//! Exercise the same tar and descriptor reader that prepares each Linux SDK installation.
use super::{Layout, Release, Target, CONFIG, INDEX, LAYER, MANIFEST};
use anyhow::{ensure, Result as AnyhowResult};
use flate2::{write::GzEncoder, Compression};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs::File, io::Write, path::Path};
use tar::{Builder, Header};

const RELEASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const UI: &str = "cccccccccccccccccccccccccccccccccccccccc";
const VERSION: &str = "1.2.3";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Change {
    Valid,
    Host,
    Revision,
    Development,
    Ui,
    Version,
    Config,
    Rootfs,
    Duplicate,
    Missing,
    WrongSize,
    Attestation,
    Artifact,
    UnknownRole,
    Platform,
}
fn id(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

fn blob(map: &mut BTreeMap<String, Vec<u8>>, mime: &str, body: Vec<u8>) -> Value {
    let digest = id(&body);
    let size = body.len();
    map.insert(format!("blobs/sha256/{}", &digest[7..]), body);
    json!({"mediaType":mime,"digest":digest,"size":size})
}

fn archive(path: &Path, change: Change) -> AnyhowResult<(String, Vec<String>)> {
    let mut entries = BTreeMap::new();
    let mut rows = Vec::new();
    let mut platforms = Vec::new();
    for arch in ["amd64", "arm64"] {
        let arm = arch == "arm64";
        let mut labels = json!({"org.opencontainers.image.revision":RELEASE,"org.opencontainers.image.version":VERSION,
            "com.ng-gateway.ui.gitlink":UI});
        if arm {
            match change {
                Change::Host => {
                    labels
                        .as_object_mut()
                        .expect("Expected fixture labels")
                        .remove("org.opencontainers.image.revision");
                }
                Change::Development => labels["com.ng-gateway.development"] = json!("d".repeat(64)),
                Change::Revision => {
                    labels["org.opencontainers.image.revision"] = json!("b".repeat(40))
                }
                Change::Ui => labels["com.ng-gateway.ui.gitlink"] = json!("d".repeat(40)),
                Change::Version => labels["org.opencontainers.image.version"] = json!("0.3.0"),
                _ => {}
            }
        }
        let mut contents = Builder::new(Vec::new());
        let mut header = Header::new_gnu();
        header.set_mode(0o755);
        header.set_size(arch.len() as u64);
        header.set_cksum();
        contents.append_data(&mut header, "app/bin/ng-gateway-bin", arch.as_bytes())?;
        let bytes = contents.into_inner()?;
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(&bytes)?;
        let mut layer = blob(&mut entries, LAYER, gz.finish()?);
        let diff = if arm && change == Change::Rootfs {
            id(b"unrelated")
        } else {
            id(&bytes)
        };
        let cfg = blob(
            &mut entries,
            CONFIG,
            serde_json::to_vec(&json!({"architecture":arch,"os":"linux",
            "config":{"Labels":labels,"Cmd":["./bin/ng-gateway-bin","--config","/app/gateway.toml"],"WorkingDir":"/app"},
            "rootfs":{"type":"layers","diff_ids":[diff]}}))?,
        );
        if arm {
            let key = |entry: &Value| {
                format!(
                    "blobs/sha256/{}",
                    &entry["digest"].as_str().expect("Digest")[7..]
                )
            };
            match change {
                Change::Missing => {
                    entries.remove(&key(&layer));
                }
                Change::WrongSize => layer["size"] = json!(0),
                Change::Config => {
                    entries
                        .get_mut(&key(&cfg))
                        .expect("Fixture config")
                        .push(b' ');
                }
                _ => {}
            }
        }
        let mut child = blob(
            &mut entries,
            MANIFEST,
            serde_json::to_vec(
                &json!({"schemaVersion":2,"mediaType":MANIFEST,"config":cfg,"layers":[layer]}),
            )?,
        );
        child["platform"] = json!({"os":"linux","architecture":arch});
        if arm && change == Change::Artifact {
            child["artifactType"] = json!("application/vnd.example.detached");
        }
        if arm && change == Change::UnknownRole {
            child["annotations"] = json!({"vnd.docker.reference.type":"foreign"});
        }
        if arm && change == Change::Platform {
            child["platform"]["os"] = json!("windows");
        }
        if arm && change == Change::Attestation {
            child["annotations"] = json!({"vnd.docker.reference.type":"attestation-manifest","vnd.docker.reference.digest":platforms[0]});
        }
        platforms.push(child["digest"].as_str().expect("Child id").to_owned());
        rows.push(child);
    }
    if change == Change::Duplicate {
        rows.push(rows[0].clone());
    }
    let root = blob(
        &mut entries,
        INDEX,
        serde_json::to_vec(&json!({"schemaVersion":2,"mediaType":INDEX,"manifests":rows}))?,
    );
    let index = root["digest"].as_str().expect("Index id").to_owned();
    entries.insert(
        "index.json".into(),
        serde_json::to_vec(&json!({"schemaVersion":2,"manifests":[root]}))?,
    );
    entries.insert(
        "oci-layout".into(),
        serde_json::to_vec(&json!({"imageLayoutVersion":"1.0.0"}))?,
    );
    let mut output = Builder::new(File::create_new(path)?);
    for (name, bytes) in entries {
        let mut header = Header::new_gnu();
        header.set_mode(0o600);
        header.set_size(bytes.len() as u64);
        header.set_cksum();
        output.append_data(&mut header, name, bytes.as_slice())?;
    }
    output.into_inner()?.sync_all()?;
    Ok((index, platforms))
}

#[test]
fn approved_compressed_layer_must_match_its_uncompressed_rootfs_identity() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    for change in [
        Change::Valid,
        Change::Missing,
        Change::WrongSize,
        Change::Duplicate,
        Change::Config,
        Change::Attestation,
        Change::Artifact,
        Change::UnknownRole,
        Change::Platform,
        Change::Rootfs,
    ] {
        let file = root.join(format!("{change:?}.tar"));
        let (index, _) = archive(&file, change)?;
        let verified =
            Layout::open(&file).and_then(|mut layout| layout.images(&index, &Target::LINUX));
        ensure!(
            verified.is_ok() == (change == Change::Valid),
            "Mismatched acceptance for {change:?}: {:?}",
            verified.err()
        );
    }
    Ok(())
}

/// R044. Mutations have correct outer configuration and manifest digests.
#[test]
fn every_public_linux_configuration_requires_the_exact_deployment_labels() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let expected = Release {
        version: &VERSION.parse()?,
        commit: RELEASE,
        ui: UI,
    };
    for (change, reason) in [
        (Change::Valid, None),
        (Change::Host, Some("revision")),
        (Change::Development, Some("development")),
        (Change::Revision, Some("revision")),
        (Change::Ui, Some("UI gitlink")),
        (Change::Version, Some("wrong version")),
    ] {
        let file = root.join(format!("{change:?}.tar"));
        let (index, children) = archive(&file, change)?;
        let mut layout = Layout::open(&file)?;
        let images = layout.images(&index, &Target::LINUX)?;
        assert_eq!(images[&Target::LinuxIntel].manifest, children[0]);
        assert_eq!(images[&Target::LinuxArm].manifest, children[1]);
        expected.labels(
            Target::LinuxIntel,
            &images[&Target::LinuxIntel].configuration,
        )?;
        let result = expected.labels(Target::LinuxArm, &images[&Target::LinuxArm].configuration);
        if let Some(problem) = reason {
            let message = result.expect_err("Unbound arm64 label").to_string();
            assert!(
                message.contains("linux/arm64") && message.contains(problem),
                "{message}"
            );
        } else {
            result?;
        }
    }
    Ok(())
}
