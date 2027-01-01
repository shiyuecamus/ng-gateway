//! Verify public IEC SCL reader fixtures before running the browser journeys.
//! Only identities, verdicts and diagnostic digests leave the private directories.
use super::Native;
use crate::{
    build_artifacts::is_sha256,
    verify::{
        evidence::{bounded_bytes, decode},
        execution::RunContext,
        peers::source::{verify_file, Build},
        schema_probe::Assessment,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs::Permissions, os::unix::fs::PermissionsExt, path::Path};
use tempfile::Builder;

const FILE: &str = "ng-gateway-xtask/verification/system/locks/iec-scl-v1.json";
const LOCK: &[u8] = include_bytes!("../../../verification/system/locks/iec-scl-v1.json");
const APPROVED: &str = "8807a586c0cea8f19f131d1e9837d9e66fa8135ca91c7be7e2c4d925cf2e9acb";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    license: String,
    evidence: String,
    sha256: String,
    scope: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Original {
    source: String,
    bytes: u64,
    sha256: String,
    dialect: String,
    jaxp_pass: Vec<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    jaxp_rejected_at_line: Option<u32>,
}

impl Original {
    /// The pinned JAXP run locates the two invalid documents in their own
    /// edition. The worker reports the parent content model and 1-based
    /// same-name sibling positions, not SAX line numbers. Cross-edition
    /// failures can have multiple causes, so they attest rejection only.
    fn rejected_content(&self, name: &str, dialect: &str) -> AnyhowResult<Option<&'static str>> {
        if self.dialect != dialect {
            return Ok(None);
        }
        match (name, dialect, self.jaxp_rejected_at_line) {
            // SCL_IED.xsd: tServices excludes ClientServices (JAXP 2.4.a).
            ("hat/test3.scd", "2003", Some(18296)) => {
                Ok(Some("cvc-complex-type.2.4 Services/1/3/1"))
            }
            // SCL_DataTypeTemplates.xsd: tLNodeType needs a DO (JAXP 2.4.b).
            ("hat/test8.icd", "2003", Some(840)) => {
                Ok(Some("cvc-complex-type.2.4 LNodeType/1/1/10"))
            }
            (_, _, None) => Ok(None),
            _ => anyhow::bail!("No reviewed SCL rejection for {name}/{dialect}"),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registration {
    version: u32,
    runtime: String,
    runner_sha256: String,
    scl_provenance_sha256: String,
    roots: [String; 4],
    sources: BTreeMap<String, Source>,
    files: BTreeMap<String, Original>,
}

impl Registration {
    /// An edited fixture, expected verdict or schema graph requires a fresh independent review.
    fn load(root: &Path) -> AnyhowResult<Self> {
        let path = root.join(FILE);
        ensure!(
            path.canonicalize()? == path
                && bounded_bytes(&path, 64 * 1024)? == LOCK
                && hex::encode(Sha256::digest(LOCK)) == APPROVED,
            "Changed public SCL registration"
        );
        let policy: Self = decode(LOCK)?;
        ensure!(
            policy.version == 1
                && !policy.runtime.is_empty()
                && is_sha256(&policy.runner_sha256)
                && policy.roots == ["2003", "2007B", "2007B4", "2007C5"],
            "Unrecognized JAXP assessment policy"
        );
        let schemas = root.join("ng-gateway-protocols/iec61850/assets/scl");
        let original = bounded_bytes(&schemas.join("provenance.json"), 64 * 1024)?;
        ensure!(
            hex::encode(Sha256::digest(&original)) == policy.scl_provenance_sha256,
            "SCL schema provenance differs from the independent JAXP run"
        );
        let provenance: Value = decode(original.as_slice())?;
        for dialect in &policy.roots {
            let files = provenance["profiles"][dialect]["files"]
                .as_object()
                .context("Missing SCL graph")?;
            ensure!(
                files.contains_key("SCL.xsd"),
                "Missing SCL root for {dialect}"
            );
            for (name, sha) in files.iter().filter(|(file, _)| file.ends_with(".xsd")) {
                verify_file(
                    &schemas.join(dialect).join(name),
                    sha.as_str().context("Invalid SCL member digest")?,
                )?;
            }
        }
        for (name, file) in &policy.files {
            let (owner, leaf) = name.split_once('/').context("Unassigned SCL input")?;
            let source = policy.sources.get(owner).context("Missing SCL source")?;
            let prefix = source
                .evidence
                .strip_suffix("/LICENSE")
                .context("Missing repository license")?;
            ensure!(
                source.license == "Apache-2.0"
                    && !source.scope.is_empty()
                    && is_sha256(&source.sha256)
                    && file.source.starts_with(&format!("{prefix}/"))
                    && file.source.ends_with(&format!("/{leaf}"))
                    && (1..=2 * 1024 * 1024).contains(&file.bytes)
                    && is_sha256(&file.sha256)
                    && policy.roots.contains(&file.dialect)
                    && match file.jaxp_rejected_at_line {
                        None => file.jaxp_pass.as_slice() == [file.dialect.as_str()],
                        Some(line) => line > 0 && file.jaxp_pass.is_empty(),
                    },
                "Invalid source or independent outcome for {name}"
            );
        }
        Ok(policy)
    }

    /// Download once per original and pass those exact bytes to all four invocations.
    fn exercise(&self, run: &RunContext, work: &Path, host: &Native) -> AnyhowResult<Report> {
        let mut build = Build::new(work, run)?;
        host.verify()?;
        let name = host.proof.manifest.host_filename()?;
        let program = host.directory.join(name);
        let mut report = Report {
            version: self.version,
            lock_sha256: APPROVED.into(),
            host_sha256: host
                .files
                .get(name)
                .context("Missing Gateway digest")?
                .clone(),
            licenses: BTreeMap::new(),
            originals: BTreeMap::new(),
        };
        for (owner, source) in &self.sources {
            let path = build.download(&source.evidence, &format!("{owner}-LICENSE"), 64 * 1024)?;
            let hash = hex::encode(Sha256::digest(bounded_bytes(&path, 64 * 1024)?));
            ensure!(hash == source.sha256, "Changed license for {owner}");
            report.licenses.insert(owner.clone(), hash);
        }
        for (index, (key, file)) in self.files.iter().enumerate() {
            let path = build
                .download(&file.source, &format!("input-{index}"), file.bytes)
                .with_context(|| format!("Acquire public SCL input {key}"))?;
            let bytes = bounded_bytes(&path, file.bytes)?;
            ensure!(
                bytes.len() as u64 == file.bytes
                    && hex::encode(Sha256::digest(&bytes)) == file.sha256,
                "Changed public SCL input {key}"
            );
            let mut assessments = BTreeMap::new();
            for dialect in &self.roots {
                let stem = work.join(format!("scl-{index}-{dialect}"));
                let result = Assessment::capture(run, &stem, &program, dialect, &bytes)
                    .with_context(|| format!("SCL worker failed for {key}/{dialect}"))?;
                assessments.insert(dialect.clone(), result);
            }
            report.originals.insert(key.clone(), assessments);
        }
        host.verify()?;
        Ok(report)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    version: u32,
    lock_sha256: String,
    host_sha256: String,
    licenses: BTreeMap<String, String>,
    originals: BTreeMap<String, BTreeMap<String, Assessment>>,
}

/// Remove the inputs before the first UI request, including on download or worker failure.
pub(super) fn capture(
    root: &Path,
    run: &RunContext,
    work: &Path,
    host: &Native,
) -> AnyhowResult<Value> {
    let policy = Registration::load(root)?;
    let private = Builder::new()
        .prefix("scl-originals-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(work)?;
    let result = policy.exercise(run, private.path(), host);
    let report = match (result, private.close()) {
        (Ok(report), Ok(())) => report,
        (Ok(_), Err(error)) => return Err(error).context("Retire public SCL inputs"),
        (Err(error), Ok(())) => return Err(error),
        (Err(error), Err(cleanup)) => {
            return Err(error).context(format!("SCL cleanup failed: {cleanup}"))
        }
    };
    let value = serde_json::to_value(report)?;
    review(
        root,
        &value,
        host.files
            .get(host.proof.manifest.host_filename()?)
            .context("Missing Gateway host")?,
    )?;
    Ok(value)
}

/// The JAXP pass lists are exhaustive. Two originals are invalid under every registered edition.
pub(in crate::verify) fn review(root: &Path, value: &Value, host: &str) -> AnyhowResult<()> {
    let policy = Registration::load(root)?;
    let report = Report::deserialize(value).context("Missing public SCL assessments")?;
    ensure!(
        report.version == policy.version
            && report.lock_sha256 == APPROVED
            && is_sha256(host)
            && report.host_sha256 == host
            && report.licenses.keys().eq(policy.sources.keys())
            && report.originals.keys().eq(policy.files.keys()),
        "Changed SCL sources, host or assessment inventory"
    );
    for (key, source) in &policy.sources {
        ensure!(
            report.licenses.get(key) == Some(&source.sha256),
            "Mismatched {key} license"
        );
    }
    for (key, file) in &policy.files {
        let results = report.originals.get(key).context("Missing SCL original")?;
        ensure!(
            results.len() == policy.roots.len(),
            "Incomplete SCL matrix for {key}"
        );
        for dialect in &policy.roots {
            let assessment = results
                .get(dialect)
                .with_context(|| format!("Missing {key}/{dialect}"))?;
            let (code, marker) = if file.jaxp_pass.contains(dialect) {
                (0, 'V')
            } else {
                (3, 'R')
            };
            assessment
                .result
                .check(&file.sha256, code, marker)
                .with_context(|| format!("Independent JAXP verdict differs for {key}/{dialect}"))?;
            assessment
                .check_diagnostic(file.rejected_content(key, dialect)?)
                .with_context(|| format!("Invalid SCL rejection evidence for {key}/{dialect}"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{review, Registration, APPROVED, FILE};
    use crate::workspace_root;
    use anyhow::{Context, Result as AnyhowResult};
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use std::{collections::BTreeMap, fs};

    #[test]
    fn every_public_scl_original_requires_all_four_independent_verdicts() -> AnyhowResult<()> {
        let root = workspace_root()?.canonicalize()?;
        let policy = Registration::load(&root)?;
        let host = "a".repeat(64);
        let mut raw = json!({
            "version":1, "host_sha256":host, "lock_sha256":APPROVED, "originals":{},
            "licenses":policy.sources.iter().map(|(k,v)|(k,&v.sha256)).collect::<BTreeMap<_,_>>()
        });
        for (name, file) in &policy.files {
            let accepted = match name.as_str() {
                "hat/test10.cid" | "nbnl/RTI-SCL-v1.1.scd" => Some("2007B"),
                "hat/test2.cid" | "hat/test4.scd" | "hat/test6.cid" | "hat/test7.icd"
                | "hat/test9.cid" => Some("2003"),
                "hat/test5.scd" => Some("2007B4"),
                "hat/test3.scd" | "hat/test8.icd" => None,
                _ => anyhow::bail!("Unknown SCL test coordinate"),
            };
            for dialect in ["2003", "2007B", "2007B4", "2007C5"] {
                let (code, marker) = if Some(dialect) == accepted {
                    (0, 'V')
                } else {
                    (3, 'R')
                };
                let reason = match (name.as_str(), dialect, code) {
                    (_, _, 0) => "",
                    ("hat/test3.scd", "2003", _) => "cvc-complex-type.2.4 Services/1/3/1",
                    ("hat/test8.icd", "2003", _) => "cvc-complex-type.2.4 LNodeType/1/1/10",
                    _ => "other profile",
                };
                raw["originals"][name][dialect] = json!({
                    "result":{"code":code,"marker":marker,"input_sha256":file.sha256},
                    "diagnostic_sha256":hex::encode(Sha256::digest(reason)),
                });
            }
        }
        review(&root, &raw, &host)?;
        for (original, false_cause) in [
            ("hat/test3.scd", "cvc-complex-type.2.4 LNodeType/1/1/10"),
            ("hat/test8.icd", "cvc-complex-type.2.4 Services/1/3/1"),
            ("hat/test3.scd", "cvc-complex-type.2.4 Services/1/2/1"),
            ("hat/test8.icd", "cvc-complex-type.2.4 LNodeType/1/1/9"),
            ("hat/test3.scd", "cvc-complex-type.4 Services/1/3/1"),
            ("hat/test8.icd", "cvc-complex-type.2.4 DOType/1/1/10"),
            ("hat/test8.icd", ""),
            ("hat/test2.cid", "not silent"),
        ] {
            let mut changed = raw.clone();
            changed["originals"][original]["2003"]["diagnostic_sha256"] =
                json!(hex::encode(Sha256::digest(false_cause)));
            assert!(
                review(&root, &changed, &host).is_err(),
                "{original} {false_cause}"
            );
        }
        for (field, replacement) in [
            (
                "/originals/hat~1test8.icd/2003/diagnostic_sha256",
                Value::Null,
            ),
            (
                "/originals/hat~1test8.icd/2007B/diagnostic_sha256",
                json!(""),
            ),
            (
                "/originals/hat~1test8.icd/2007B4/diagnostic_sha256",
                json!(hex::encode(Sha256::digest(b""))),
            ),
            ("/host_sha256", json!("b".repeat(64))),
            ("/lock_sha256", json!("c".repeat(64))),
            ("/licenses/hat", json!("d".repeat(64))),
            ("/version", json!(2)),
            ("/originals/hat~1test10.cid/2007B/result/code", json!(3)),
            ("/originals/hat~1test8.icd/2003/result/code", json!(80)),
            ("/originals/hat~1test3.scd/2003/result/marker", json!("V")),
            (
                "/originals/hat~1test5.scd/2007B4/result/input_sha256",
                json!("a".repeat(64)),
            ),
            (
                "/originals/hat~1test4.scd",
                raw["originals"]["hat/test6.cid"].clone(),
            ),
            ("/originals/nbnl~1RTI-SCL-v1.1.scd/2007B", Value::Null),
        ] {
            let mut changed = raw.clone();
            *changed
                .pointer_mut(field)
                .context("No such SCL coordinate")? = replacement;
            assert!(review(&root, &changed, &host).is_err(), "{field}");
        }
        let results = raw["originals"]["hat/test2.cid"]
            .as_object_mut()
            .context("No profiles")?;
        let replaced = results.remove("2007C5").context("No C5 outcome")?;
        results.insert("2007C6".into(), replaced);
        assert!(review(&root, &raw, &host).is_err());
        Ok(())
    }

    #[test]
    fn changing_the_checkout_cannot_approve_another_expected_edition() -> AnyhowResult<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let path = root.join(FILE);
        fs::create_dir_all(path.parent().context("Missing test lock parent")?)?;
        let mut policy: Value = serde_json::from_slice(super::LOCK)?;
        policy["files"]["hat/test8.icd"]["jaxp_pass"] = json!(["2003"]);
        fs::write(path, serde_json::to_vec(&policy)?)?;
        assert!(Registration::load(&root).is_err_and(|error| error
            .to_string()
            .contains("Changed public SCL registration")));
        Ok(())
    }
}
