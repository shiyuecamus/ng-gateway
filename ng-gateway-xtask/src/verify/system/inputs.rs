//! Shared application and browser inputs, resolved once for the installed production UI.
use super::cohort::Native;
use crate::{
    package::{native::Target, xsd},
    verify::{abi::digest, execution::RunContext, release::inputs::Inputs},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    process::Command,
};

pub(in crate::verify) struct ContextInputs {
    pub(in crate::verify) source: Inputs,
    pub(in crate::verify) store: PathBuf,
    pub(in crate::verify) ui_tree: String,
    pub(in crate::verify) validator: PathBuf,
    pub(in crate::verify) modbus: PathBuf,
}

impl ContextInputs {
    pub(in crate::verify) fn capture(root: &Path, run: &RunContext) -> AnyhowResult<Self> {
        let source = Inputs::capture(root, run)?;
        let original = &source.external;
        let store = PathBuf::from(
            original["ui_store"]
                .as_str()
                .context("No qualified UI store")?,
        );
        let ui_tree = original["ui_tree"]
            .as_str()
            .context("No qualified UI tree")?
            .to_owned();
        let validator = PathBuf::from(
            original["validator"]["path"]
                .as_str()
                .context("Missing selected validator")?,
        );
        let modbus = PathBuf::from(
            original["modbus_peer"]["path"]
                .as_str()
                .context("Missing selected Modbus reference")?,
        );
        ensure!(
            validator.file_name().is_some_and(|name| name == "xmllint"),
            "Unknown XSD command"
        );
        xsd::validate(
            validator.parent().context("No XSD installation")?,
            Target::host()?,
        )?;
        Ok(Self {
            source,
            store,
            ui_tree,
            validator,
            modbus,
        })
    }

    pub(in crate::verify) fn verify(&self, root: &Path, run: &RunContext) -> AnyhowResult<()> {
        ensure!(
            Self::capture(root, run)?.source == self.source,
            "Changed verification or external inputs"
        );
        Ok(())
    }

    pub(in crate::verify) fn bind(
        &self,
        command: &mut Command,
        native: &Native,
    ) -> AnyhowResult<()> {
        native.verify()?;
        ensure!(
            digest(&self.validator)? == self.source.external["xsd_validator_sha256"]
                && digest(&self.modbus)? == self.source.external["modbus_peer"]["sha256"],
            "Changed system peer"
        );
        command
            .env("NG_TEST_NATIVE_ARTIFACT_DIR", &native.directory)
            .env("NG_UI_ARTIFACT_STORE", &self.store)
            .env("NG_UI_ARTIFACT_TREE", &self.ui_tree)
            .env("NG__GENERAL__ENGINEERING__VALIDATOR_PATH", &self.validator)
            .env("NG_GATEWAY_MODBUS_REFERENCE_PEER", &self.modbus);
        Ok(())
    }

    pub(in crate::verify) fn identify(&self, record: &mut Value) -> AnyhowResult<()> {
        let origin = &self.source.identity;
        let ui = &origin["ui_checkout"];
        ensure!(
            ui["head"] == ui["gitlink"] && ui["clean"] == true,
            "The UI must match the original clean gitlink"
        );
        record["checkout"] = json!({"host":{"head":origin["workspace_head"],"source_sha256":origin["materialized_sha256"]},
            "ui":{"head":ui["head"],"source_sha256":ui["source_sha256"]}});
        record["cargo_lock_sha256"] = self.source.hashes["Cargo.lock"].clone();
        record["toolchain"] = origin["toolchain"].clone();
        record["verifier_sha256"] = origin["verifier_sha256"].clone();
        record["ui_tree"] = json!(self.ui_tree);
        record["xsd_validator_sha256"] = self.source.external["xsd_validator_sha256"].clone();
        record["modbus_peer_sha256"] = self.source.external["modbus_peer"]["sha256"].clone();
        Ok(())
    }
}
