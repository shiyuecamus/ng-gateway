//! Bind the controlled panic to an isolated build of the same ordinary
//! Gateway source. Neither a feature nor a rustc flag arms the product.

use crate::{
    isolated_compiler::{ABORT, RECEIPT},
    verify::{
        evidence::{bounded_bytes, decode, regular_digest},
        execution::CommandSpec,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{env, fs, path::Path};
use tempfile::TempDir;

const FIXTURE: &str = "ng-gateway-xtask/tests/fixtures/abort_after_ready.rs";
const FIXTURE_SHA: &str = "792034d24d9913a402cc6d616c512f6fdb806efde55688e3ed9e86c6b4a5bb1b";
const MODULE: &str = "abort_after_ready.rs";

fn assembled(ordinary: &str) -> AnyhowResult<String> {
    const START: &str = "#![forbid(unsafe_code)]\n";
    // The runtime ownership test also constructs a ProcessDeadline. Require
    // the final handoff to serve, which belongs to the ordinary entry only.
    const BOUNDARY: &str = concat!(
        "    let deadline = Arc::new(ProcessDeadline::new(&settings.general)?);\n",
        "    with_process_deadline(deadline, |deadline| serve(settings, host_build, deadline))\n}",
    );
    ensure!(
        ordinary.starts_with(START)
            && ordinary.matches(BOUNDARY).count() == 1
            && !ordinary.contains("abort_after_ready")
            && !ordinary.contains("ng_abort_test")
            && !ordinary.contains("NG_GATEWAY_ISOLATED_ABORT_TRIGGER"),
        "Missing or ambiguous lifecycle admission boundary"
    );
    Ok(ordinary
        .replacen(START, &format!("{START}mod abort_after_ready;\n"), 1)
        .replacen(
            BOUNDARY,
            &format!("    abort_after_ready::arm()?;\n{BOUNDARY}"),
            1,
        ))
}

fn source(root: &Path) -> AnyhowResult<String> {
    let path = root.join(ABORT.source).join(ABORT.entry);
    ensure!(path.canonicalize()? == path, "Redirected Gateway input");
    Ok(String::from_utf8(bounded_bytes(&path, 128 * 1024)?)?)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FaultInput {
    original_sha256: String,
    staged_sha256: String,
    module_sha256: String,
    verifier_sha256: String,
    arguments: Vec<String>,
}

impl FaultInput {
    pub(super) fn verify(&self, root: &Path) -> AnyhowResult<()> {
        let original = source(root)?;
        let staged = assembled(&original)?;
        let index = ABORT.validate(root, &self.arguments)?;
        let expected = root
            .join("target")
            .join(ABORT.stage)
            .join("src")
            .join(ABORT.entry);
        ensure!(
            Path::new(&self.arguments[index]) == expected
                && self.original_sha256 == hex::encode(Sha256::digest(original.as_bytes()))
                && self.staged_sha256 == hex::encode(Sha256::digest(staged.as_bytes()))
                && self.module_sha256 == FIXTURE_SHA
                && regular_digest(&root.join(FIXTURE), 8192)? == FIXTURE_SHA
                && self.verifier_sha256 == regular_digest(&env::current_exe()?, u64::MAX)?,
            "Unbound lifecycle compiler or source"
        );
        Ok(())
    }
}

/// The compiler can only see a private main module and the fixed panic fixture.
pub(super) struct Staged {
    private: TempDir,
    original_sha256: String,
}
impl Staged {
    pub(super) fn prepare(root: &Path, command: &mut CommandSpec) -> AnyhowResult<Self> {
        let original = source(root)?;
        let staged = assembled(&original)?;
        let module = root.join(FIXTURE);
        ensure!(
            module.canonicalize()? == module && regular_digest(&module, 8192)? == FIXTURE_SHA,
            "Invalid lifecycle fixture"
        );
        let verifier = env::current_exe()?.canonicalize()?;
        let private = ABORT.prepare(
            root,
            &verifier,
            &regular_digest(&verifier, u64::MAX)?,
            command.command(),
        )?;
        let src = private.path().join("src");
        fs::write(src.join(ABORT.entry), staged)?;
        fs::copy(module, src.join(MODULE))?;
        ensure!(
            regular_digest(&src.join(MODULE), 8192)? == FIXTURE_SHA,
            "Changed lifecycle fixture"
        );
        Ok(Self {
            private,
            original_sha256: hex::encode(Sha256::digest(original.as_bytes())),
        })
    }

    pub(super) fn finish(self, root: &Path) -> AnyhowResult<FaultInput> {
        let dir = self.private.path();
        let src = dir.join("src");
        ensure!(
            fs::read_dir(&src)?.count() == 2,
            "Unexpected lifecycle input"
        );
        let proof = FaultInput {
            original_sha256: self.original_sha256,
            staged_sha256: regular_digest(&src.join(ABORT.entry), 128 * 1024)?,
            module_sha256: regular_digest(&src.join(MODULE), 8192)?,
            verifier_sha256: regular_digest(&dir.join(ABORT.program), u64::MAX)?,
            arguments: decode(bounded_bytes(&dir.join(RECEIPT), 128 * 1024)?.as_slice())
                .context("Missing lifecycle compiler arguments")?,
        };
        proof.verify(root)?;
        self.private.close()?;
        Ok(proof)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::workspace_root;
    use serde_json::{json, Value};

    /// Model an actual final binary invocation, never a library unit.
    pub(in crate::verify::lifecycle) fn example() -> AnyhowResult<Value> {
        let root = workspace_root()?.canonicalize()?;
        let ordinary = source(&root)?;
        let staged = assembled(&ordinary)?;
        let program = env::current_exe()?;
        Ok(json!({
          "original_sha256":hex::encode(Sha256::digest(ordinary.as_bytes())),
          "staged_sha256":hex::encode(Sha256::digest(staged.as_bytes())),
          "module_sha256":FIXTURE_SHA,
          "verifier_sha256":regular_digest(&program,u64::MAX)?,
          "arguments":["--crate-name","ng_gateway_bin","--crate-type","bin",
           "--emit=dep-info,link","-C","opt-level=s","-C","panic=abort","--out-dir",
           root.join("target/fault-injection/deps"),root.join("target/lifecycle-fault-input/src/main.rs")]
        }))
    }

    #[test]
    fn a_private_lifecycle_entry_cannot_become_a_release_or_another_program() -> AnyhowResult<()> {
        let root = workspace_root()?.canonicalize()?;
        let original = source(&root)?;
        let copy = assembled(&original)?;
        assert_eq!(copy.matches("abort_after_ready::arm()?;").count(), 1);
        assert!(assembled(&copy).is_err());
        assert!(assembled(&format!("{original}\n{original}")).is_err());
        assert!(assembled(
            &original.replace("serve(settings, host_build, deadline)", "unrelated()")
        )
        .is_err());
        assert!(assembled(&original.replace("ProcessDeadline::new", "another")).is_err());
        assert_eq!(
            copy.replace("mod abort_after_ready;\n", "")
                .replace("    abort_after_ready::arm()?;\n", ""),
            original
        );
        let expected = example()?;
        let input = FaultInput::deserialize(&expected)?;
        input.verify(&root)?;
        for (index, value) in [
            (1, json!("other_host")),
            (3, json!("rlib")),
            (4, json!("--emit=metadata")),
            (6, json!("opt-level=0")),
            (8, json!("panic=unwind")),
            (10, json!(root.join("target/release/deps"))),
            (11, json!(root.join("ng-gateway-bin/src/main.rs"))),
        ] {
            let mut changed = expected.clone();
            changed["arguments"][index] = value;
            assert!(
                FaultInput::deserialize(&changed)?.verify(&root).is_err(),
                "{index}"
            );
        }
        for extra in [
            "--test",
            "--cfg=ng_abort_test",
            "-Cpanic=unwind",
            "--out-dir=other",
            "@file",
            "another.rs",
        ] {
            let mut args = input.arguments.clone();
            args.push(extra.to_owned());
            assert!(ABORT.validate(&root, &args).is_err(), "{extra}");
        }
        Ok(())
    }
}
