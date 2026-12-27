//! Finite SDK command inputs shared by the CLI and CI receipt verifier.
use super::{archive::Archives, contract::PACKAGES};
use crate::build_artifacts::{is_git_commit, is_sha256};
use anyhow::{ensure, Context, Result as AnyhowResult};
use clap::{Args, Parser};
use std::{
    collections::{BTreeMap, BTreeSet},
    iter,
    str::FromStr,
};

fn path(input: &str) -> Result<String, String> {
    if input.trim().is_empty() || input.starts_with('-') || input.contains(['\r', '\n', '\0']) {
        return Err("Expected a nonempty path".into());
    }
    Ok(input.to_owned())
}

fn commit(input: &str) -> Result<String, String> {
    if !is_git_commit(input) {
        return Err("Expected a complete Git commit".into());
    }
    Ok(input.to_owned())
}

fn digest(input: &str) -> Result<String, String> {
    if !input.strip_prefix("sha256:").is_some_and(is_sha256) {
        return Err("Expected an immutable SHA-256 OCI digest".into());
    }
    Ok(input.to_owned())
}

fn image(input: &str) -> Result<String, String> {
    let (repository, id) = input.split_once('@').ok_or("Missing image digest")?;
    if repository.is_empty()
        || repository.starts_with('-')
        || !repository
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"./_:-".contains(&b))
    {
        return Err("Invalid broker image reference".into());
    }
    digest(id)?;
    Ok(input.to_owned())
}

/// Only the four published crates are eligible for installation.
#[derive(Debug, Clone)]
struct CrateDigest {
    package: String,
    sha256: String,
}

impl FromStr for CrateDigest {
    type Err = String;
    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let (name, sha) = input.split_once('=').ok_or("Expected NAME=SHA256")?;
        if !PACKAGES.contains(&name) || !is_sha256(sha) {
            return Err("Invalid public archive identity".to_owned());
        }
        Ok(Self {
            package: name.into(),
            sha256: sha.into(),
        })
    }
}

/// Private staging inputs, independent of release credentials.
#[derive(Args, Debug)]
pub(crate) struct Stage {
    /// Package and install the actual editable sources in a disposable local registry. Never release eligible.
    #[arg(long, conflicts_with = "packages")]
    pub(super) worktree: bool,
    #[arg(long,value_parser=path)]
    pub(super) packages: Option<String>,
    #[arg(long,value_parser=path)]
    pub(super) host: String,
    #[arg(long,value_parser=path)]
    pub(super) modbus_peer: String,
    #[arg(long,value_parser=path)]
    pub(super) validator: String,
    #[arg(long,value_parser=image)]
    pub(super) broker_image: String,
}

/// An anonymous readback can omit the archive. CI must provide one.
#[derive(Parser, Debug)]
pub(crate) struct Verification {
    #[arg(long,value_parser=commit)]
    pub(crate) commit: String,
    #[arg(long,value_parser=commit)]
    pub(crate) ui_commit: String,
    #[arg(long,value_parser=digest)]
    pub(super) index: String,
    #[arg(long,value_parser=digest)]
    pub(super) amd64: String,
    #[arg(long,value_parser=digest)]
    pub(super) arm64: String,
    #[arg(long = "crate", required = true, value_name = "NAME=SHA256")]
    crates: Vec<CrateDigest>,
    #[arg(long,value_parser=path)]
    pub(super) packages: String,
    #[arg(long,value_parser=path)]
    pub(super) modbus_peer: String,
    #[arg(long,value_parser=path)]
    pub(crate) output: String,
    #[arg(long,value_parser=path)]
    pub(super) local_archive: Option<String>,
}

impl Verification {
    /// Verify the actual immutable archive set, not the last value for a repeated key.
    pub(super) fn archives(&self, checked: &Archives) -> AnyhowResult<()> {
        self.validate()?;
        ensure!(
            self.crates
                .iter()
                .all(|item| checked.checksums.get(&item.package) == Some(&item.sha256)),
            "The four archives differ from the approved checksums"
        );
        Ok(())
    }

    pub(super) fn checksums(&self) -> BTreeMap<String, String> {
        self.crates
            .iter()
            .map(|item| (item.package.clone(), item.sha256.clone()))
            .collect()
    }
    /// Validate the set, not just the cardinality or the last digest for each name.
    fn validate(&self) -> AnyhowResult<()> {
        ensure!(
            self.crates.len() == PACKAGES.len()
                && self
                    .crates
                    .iter()
                    .map(|row| row.package.as_str())
                    .collect::<BTreeSet<_>>()
                    == BTreeSet::from(PACKAGES),
            "Expected four unique SDK crate digests"
        );
        ensure!(
            self.amd64 != self.arm64 && self.amd64 != self.index && self.arm64 != self.index,
            "Repeated OCI index or platform digest"
        );
        Ok(())
    }

    /// Parse CI arguments without invoking an action, including when passed --help.
    pub(crate) fn local(args: &[String]) -> AnyhowResult<Self> {
        let parsed =
            Self::try_parse_from(iter::once("verify").chain(args.iter().map(String::as_str)))
                .context("Invalid SDK verification arguments")?;
        parsed.validate()?;
        ensure!(
            parsed.local_archive.is_some(),
            "SDK qualification requires --local-archive"
        );
        Ok(parsed)
    }

    /// Emit a deterministic invocation after verifying every archive and platform.
    pub(crate) fn arguments(&self) -> AnyhowResult<Vec<String>> {
        self.validate()?;
        let mut args = vec![
            "--commit".into(),
            self.commit.clone(),
            "--ui-commit".into(),
            self.ui_commit.clone(),
            "--index".into(),
            self.index.clone(),
            "--amd64".into(),
            self.amd64.clone(),
            "--arm64".into(),
            self.arm64.clone(),
        ];
        for name in PACKAGES {
            let row = self
                .crates
                .iter()
                .find(|item| item.package == name)
                .context("Missing package")?;
            args.extend(["--crate".to_owned(), format!("{name}={}", row.sha256)]);
        }
        args.extend([
            "--packages".into(),
            self.packages.clone(),
            "--modbus-peer".into(),
            self.modbus_peer.clone(),
            "--output".into(),
            self.output.clone(),
        ]);
        if let Some(path) = &self.local_archive {
            args.extend(["--local-archive".into(), path.clone()]);
        }
        Ok(args)
    }
}

/// Publication is the only action with write authority or a transfer executable.
#[derive(Args, Debug)]
pub(crate) struct Publish {
    #[arg(long,value_parser=path)]
    pub(super) checkout: Option<String>,
    #[arg(long,value_parser=path)]
    pub(super) staged_receipt: String,
    #[arg(long,value_parser=path)]
    pub(super) packages: String,
    #[arg(long,value_parser=path)]
    pub(super) oci_archive: String,
    #[arg(long,value_parser=path)]
    pub(super) output: String,
    #[arg(long,default_value="oras",value_parser=path)]
    pub(super) oras: String,
    #[arg(long)]
    pub(super) verify_only: bool,
}
