//! A missing observer or a request to instrument another profile must fail.
use super::*;
use crate::workspace_root;
use std::path::PathBuf;

// The immediately preceding pair already has bounded write diagnostics.
const BEFORE_IMPORTS: &str = "b8766f7249b97924a2e9b835d306372f61320b4988df1e141a8cac1b889d6ce0";
const MEASURED_BEFORE_IMPORTS: &str =
    "602cab823931ca737043ebfc0dd9011be981373a3c221c9a3fbc2323aa7f8a2c";

// Reconstruct the older originals by undoing just the bounded diagnostic
// change. No receive, activation or shutdown byte may differ.
const PRIOR_PRODUCTION: &str = "1430d25d4a2c38cdbeb2cebba8026e8caf952d116a1570bc4090769d88ea3b7d";
const PRIOR_MEASURED: &str = "82b1b878a1e9cbbde87c13b07d2c80d744faf0ec1625bc231bfbe65552f3b74b";

fn verify_session_predecessor(
    directory: &Path,
    before_imports: &str,
    previous: &str,
) -> AnyhowResult<()> {
    let mut body = fs::read_to_string(directory.join("session/mod.rs"))?;
    // The same path-only inverse must recover both byte-exact, already
    // reviewed originals before checking the earlier diagnostic migration.
    for (current, prior, occurrences) in [
        ("        budget, error, Link, PendingWrite, Purpose, RequestDeadlines, SessionPayload, WriteStep,\n        Writer,", "        budget, error, Link, PendingWrite, RequestDeadlines, SessionPayload, WriteStep, Writer,", 1),
        ("    observation::Signal,\n", "", 1),
        ("    control::{self as sdk_control, ControlOutcome},", "    control::ControlOutcome,", 1),
        ("    ptr,\n", "", 1),
        ("Purpose::Acquisition(", "crate::association::Purpose::Acquisition(", 1),
        ("Signal::poll(", "crate::observation::Signal::poll(", 1),
        ("sdk_control::DIAGNOSTIC_BYTES", "ng_gateway_sdk::control::DIAGNOSTIC_BYTES", 1),
        ("sdk_control::control_diagnostic(", "ng_gateway_sdk::control::control_diagnostic(", 3),
        ("ptr::eq(", "std::ptr::eq(", 1),
    ] {
        assert_eq!(body.matches(current).count(), occurrences);
        body = body.replace(current, prior);
    }
    assert_eq!(catalog::hash(body.as_bytes()), before_imports);
    for (current, prior) in [
        (
            "        unconfirmed, ControlJob, Job, Live, MmsCatalog, MmsHandle, ReportEngineering,\n        ReportFieldEngineering,",
            "        ControlJob, Job, Live, MmsCatalog, MmsHandle, ReportEngineering, ReportFieldEngineering,",
        ),
        (
            r#"            self.finish(Ok(unconfirmed(format_args!(
                "IEC parameter request may have reached the peer: {cause}"
            ))));"#,
            r#"            self.finish(Ok(ControlOutcome::SentWithoutConfirmation {
                reason: format!("IEC parameter request may have reached the peer: {cause}"),
            }));"#,
        ),
    ] {
        assert_eq!(body.matches(current).count(), 1);
        body = body.replacen(current, prior, 1);
    }
    assert_eq!(catalog::hash(body.as_bytes()), previous);
    Ok(())
}

fn arguments() -> Vec<String> {
    [
        "--crate-name",
        "ng_driver_iec61850",
        "--crate-type",
        "cdylib",
        "--crate-type",
        "rlib",
        "--emit=dep-info,metadata,link",
        "-C",
        "opt-level=s",
        "--cfg",
        "ng_measurement",
        "--out-dir",
        "/lab/target/measurement/deps",
        "ng-gateway-southward/iec61850/src/lib.rs",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

#[test]
fn measurement_requires_the_registered_driver_and_compiler_tail() -> AnyhowResult<()> {
    let root = Path::new("/lab");
    let original = arguments();
    let selected = MMS.validate(root, &original)?;
    assert_eq!(selected, original.len() - 1);
    for (index, substitute) in [
        (1, "ng_driver_iec104"),
        (3, "bin"),
        (6, "--emit=dep-info,metadata"),
        (8, "opt-level=3"),
        (10, "ng_abort_test"),
        (12, "/lab/target/release/deps"),
        (13, "other/lib.rs"),
    ] {
        let mut changed = original.clone();
        changed[index] = substitute.to_owned();
        assert!(
            MMS.validate(root, &changed).is_err(),
            "{index} {substitute}"
        );
    }
    for tail in [
        vec!["--test"],
        vec!["--cfg", "ng_abort_test"],
        vec!["--cfg=test"],
        vec!["--out-dir", "/tmp"],
        vec!["-Copt-level=3"],
        vec!["@args"],
        vec!["x.rs"],
    ] {
        let mut changed = original.clone();
        changed.extend(tail.iter().map(|item| item.to_string()));
        assert!(MMS.validate(root, &changed).is_err(), "{tail:?}");
    }
    Ok(())
}

#[test]
fn observer_is_complete_only_in_the_isolated_source() -> AnyhowResult<()> {
    let root = workspace_root()?.canonicalize()?;
    let product = root.join(MMS.source);
    let originals = inventory(&product)?;
    verify_session_predecessor(&product, BEFORE_IMPORTS, PRIOR_PRODUCTION)?;
    let expected = measured(originals.clone())?;
    let run = RunContext::install()?;
    let git = Git::new(&root, &run)?;
    let patch = bounded_bytes(&root.join(PATCH), 32 * 1024)?;
    assert_eq!(catalog::hash(&patch), PATCH_SHA);
    let owner = tempfile::tempdir()?;
    let dir = owner.path().canonicalize()?;
    for name in originals.keys() {
        let dst = dir.join(name);
        fs::create_dir_all(dst.parent().context("test module")?)?;
        fs::copy(product.join(name), dst)?;
    }
    git.run(&dir, &["apply", "--no-index", "--check", "-"], &patch)?;
    git.run(&dir, &["apply", "--no-index", "-"], &patch)?;
    verify_session_predecessor(&dir, MEASURED_BEFORE_IMPORTS, PRIOR_MEASURED)?;
    assert_eq!(inventory(&dir)?, expected);
    for outdated in [
        PRIOR_PRODUCTION,
        PRIOR_MEASURED,
        BEFORE_IMPORTS,
        MEASURED_BEFORE_IMPORTS,
    ] {
        let mut wrong = originals.clone();
        wrong.insert("session/mod.rs".into(), outdated.into());
        assert!(measured(wrong).is_err());
    }
    assert!(measured(expected.clone()).is_err());
    let mut altered = originals.clone();
    altered.insert(OBSERVER.into(), OBSERVER_SHA.into());
    assert!(measured(altered).is_err());
    for (name, _, _) in BOUNDARIES {
        let mut wrong = originals.clone();
        wrong.insert(name.into(), "b".repeat(64));
        assert!(measured(wrong).is_err());
    }
    let mut args = arguments();
    args[12] = root.join("target/measurement/deps").display().to_string();
    args[13] = root
        .join("target")
        .join(MMS.stage)
        .join("src/lib.rs")
        .display()
        .to_string();
    let verifier = "a".repeat(64);
    let mut witness = Observation {
        original_sha256: catalog::identity(&originals)?,
        measured_sha256: catalog::identity(&expected)?,
        patch_sha256: PATCH_SHA.into(),
        verifier_sha256: verifier.clone(),
        arguments: args,
    };
    witness.verify(&root, &verifier)?;
    let mut substituted = expected.clone();
    substituted.insert("session/mod.rs".into(), MEASURED_BEFORE_IMPORTS.into());
    witness.measured_sha256 = catalog::identity(&substituted)?;
    assert!(witness.verify(&root, &verifier).is_err());
    witness.measured_sha256 = catalog::identity(&expected)?;
    witness.verify(&root, &verifier)?;
    witness.arguments[13] = PathBuf::from(MMS.source)
        .join("lib.rs")
        .display()
        .to_string();
    assert!(witness.verify(&root, &verifier).is_err());
    assert_eq!(inventory(&product)?, originals);
    owner.close()?;
    Ok(())
}
