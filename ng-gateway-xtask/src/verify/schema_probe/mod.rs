//! Exercise the installed host's private IEC schema protocol on the target.
use super::{
    abi::digest,
    evidence::bounded_bytes,
    execution::{CommandSpec, RunContext},
    terminal::TerminalState,
};
use crate::{
    build_artifacts::is_sha256,
    package::native::{ImageKind, Target},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    path::Path,
    time::Duration,
};

/// Independent of the host's profile table, XML parser and startup probes.
/// Every SCL header needs an id. NS versions are whitespace-collapsed integers
/// restricted to 2002..=2099. Inputs differ by one constraint per pair.
pub(super) struct Sample {
    pub(super) profile: &'static str,
    pub(super) valid: &'static str,
    pub(super) invalid: &'static str,
    pub(super) rejection: &'static str,
}

pub(super) const SAMPLES: [Sample; 7] = [
    Sample {
        profile: "2003",
        valid: "<SCL xmlns='http://www.iec.ch/61850/2003/SCL'><Header id='edition-one'/></SCL>",
        invalid: "<SCL xmlns='http://www.iec.ch/61850/2003/SCL'><Header/></SCL>",
        rejection: "cvc-complex-type.4 Header/1/1 @id",
    },
    Sample {
        profile: "2007B",
        valid: "<SCL xmlns='http://www.iec.ch/61850/2003/SCL' version='2007' revision='B'><Header id='edition-two'/></SCL>",
        invalid: "<SCL xmlns='http://www.iec.ch/61850/2003/SCL' version='2007' revision='B'><Header/></SCL>",
        rejection: "cvc-complex-type.4 Header/1/1 @id",
    },
    Sample {
        profile: "2007B4",
        valid: "<SCL xmlns='http://www.iec.ch/61850/2003/SCL' version='2007' revision='B' release='4'><Header id='issue-four'/></SCL>",
        invalid: "<SCL xmlns='http://www.iec.ch/61850/2003/SCL' version='2007' revision='B' release='4'><Header/></SCL>",
        rejection: "cvc-complex-type.4 Header/1/1 @id",
    },
    Sample {
        profile: "2007C5",
        valid: "<SCL xmlns='http://www.iec.ch/61850/2003/SCL' version='2007' revision='C' release='5'><Header id='issue-five' uuid='9839f03b-c34f-4c97-82b3-b5f2345fdd39'/></SCL>",
        invalid: "<SCL xmlns='http://www.iec.ch/61850/2003/SCL' version='2007' revision='C' release='5'><Header uuid='9839f03b-c34f-4c97-82b3-b5f2345fdd39'/></SCL>",
        rejection: "cvc-complex-type.4 Header/1/1 @id",
    },
    Sample {
        profile: "2016",
        valid: "<NS xmlns='http://www.iec.ch/61850/2016/NSD' id='original' version=' 2002 '/>",
        invalid: "<NS xmlns='http://www.iec.ch/61850/2016/NSD' id='original' version=' 2001 '/>",
        rejection: "cvc-minInclusive-valid @version/1",
    },
    Sample {
        profile: "2017B5",
        valid: "<NS xmlns='http://www.iec.ch/61850/2016/NSD' nsdVersion='2017' nsdRevision='B' nsdRelease='5' id='fixed' version=' 2099 ' namespaceType=' basic '/>",
        invalid: "<NS xmlns='http://www.iec.ch/61850/2016/NSD' nsdVersion='2017' nsdRevision='B' nsdRelease='5' id='fixed' version=' 2100 ' namespaceType=' basic '/>",
        rejection: "cvc-maxInclusive-valid @version/1",
    },
    LINUX_PAIR,
];

/// Unlike an out-of-facet year, 65536 is outside the value space
/// of xs:unsignedShort itself. Both service and package use this pair.
pub(super) const LINUX_PAIR: Sample =     Sample {
        profile: "2017B6",
        valid: "<NS xmlns='http://www.iec.ch/61850/2016/NSD' nsdVersion='2017' nsdRevision='B' nsdRelease='6' id='draft' version=' 2007 ' publicationStage=' draftIS '/>",
        invalid: "<NS xmlns='http://www.iec.ch/61850/2016/NSD' nsdVersion='2017' nsdRevision='B' nsdRelease='6' id='draft' version=' 65536 ' publicationStage=' draftIS '/>",
        rejection: "cvc-datatype-valid @version/1",
    };

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Observation {
    input_sha256: String,
    code: i32,
    marker: char,
}

/// Bind the result to the bounded diagnostic without storing any instance
/// text. Only compare a specific cause when independently established.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Assessment {
    pub(super) result: Observation,
    diagnostic_sha256: String,
}

impl Assessment {
    pub(super) fn check_diagnostic(&self, expected: Option<&str>) -> AnyhowResult<()> {
        let empty = hex::encode(Sha256::digest(b""));
        ensure!(
            is_sha256(&self.diagnostic_sha256)
                && (self.result.code == 0) == (self.diagnostic_sha256 == empty)
                && expected.is_none_or(|reason| {
                    self.diagnostic_sha256 == hex::encode(Sha256::digest(reason))
                }),
            "Schema diagnostic does not match the independent assessment"
        );
        Ok(())
    }

    /// Feed a single immutable original to the selected host through stdin.
    pub(super) fn capture(
        run: &RunContext,
        stem: &Path,
        host: &Path,
        profile: &str,
        xml: &[u8],
    ) -> AnyhowResult<Self> {
        let work = stem.parent().context("Missing schema probe directory")?;
        let mut command = CommandSpec::new(host, work, Duration::from_secs(10))?;
        command.limit_output(16_384)?;
        command
            .command()
            .env_clear()
            .args(["--iec-xsd-v1", profile])
            .arg(xml.len().to_string())
            .args(["16777216", "134217728", "16384"]);
        let observed = command.run(run, stem, xml)?;
        let (stdout, stderr) = observed.original_logs(stem)?;
        let code = observed
            .facts
            .exit_code
            .context("Missing schema probe exit code")?;
        ensure!(
            matches!(
                (observed.state, code),
                (TerminalState::Passed, 0) | (TerminalState::Failed, 3)
            ) && stdout.bytes == 1
                && stderr.bytes < 16_384
                && (code == 0) == (stderr.bytes == 0),
            "Unexpected {profile} outcome {:?}, exit {code}, stdout {} and stderr {} bytes",
            observed.state,
            stdout.bytes,
            stderr.bytes
        );
        let detail = String::from_utf8(bounded_bytes(&stderr.path, 16_384)?)?;
        ensure!(
            !detail.chars().any(char::is_control) && (code == 0 || !detail.trim().is_empty()),
            "Invalid {profile} worker diagnostics"
        );
        let marker = String::from_utf8(bounded_bytes(&stdout.path, 1)?)?.parse::<char>()?;
        Ok(Self {
            result: Observation {
                input_sha256: hex::encode(Sha256::digest(xml)),
                code,
                marker,
            },
            diagnostic_sha256: hex::encode(Sha256::digest(detail)),
        })
    }
}

impl Sample {
    pub(super) fn verify(&self, accepted: &Assessment, rejected: &Assessment) -> AnyhowResult<()> {
        accepted
            .result
            .check(&hex::encode(Sha256::digest(self.valid)), 0, 'V')
            .with_context(|| format!("{} positive probe", self.profile))?;
        rejected
            .result
            .check(&hex::encode(Sha256::digest(self.invalid)), 3, 'R')
            .with_context(|| format!("{} negative probe", self.profile))?;
        accepted.check_diagnostic(None)?;
        rejected
            .check_diagnostic(Some(self.rejection))
            .with_context(|| format!("Expected {} rejection for {}", self.rejection, self.profile))
    }
}

impl Observation {
    pub(super) fn check(&self, sha256: &str, code: i32, marker: char) -> AnyhowResult<()> {
        ensure!(
            self.input_sha256 == sha256 && self.code == code && self.marker == marker,
            "Expected schema result {marker}/{code} for {sha256}, got {self:?}"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Profile {
    profile: String,
    accepted: Assessment,
    rejected: Assessment,
}

/// Both the installed bytes and the behavior of each embedded schema must match.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct SchemaProbe {
    host_sha256: String,
    target: Target,
    cases: Vec<Profile>,
}

impl SchemaProbe {
    /// Each original runs in its own process.
    pub(crate) const EXECUTIONS: u64 = (SAMPLES.len() * 2) as u64;

    pub(crate) fn host_sha256(&self) -> &str {
        &self.host_sha256
    }

    /// Execute the target program in an empty directory, without a Gateway configuration.
    pub(crate) fn capture(
        run: &RunContext,
        work: &Path,
        host: &Path,
        target: Target,
    ) -> AnyhowResult<Self> {
        ensure!(
            target.native(),
            "Schema probe must run on the selected target"
        );
        ensure!(
            host.symlink_metadata()?.is_file() && host.canonicalize()? == host,
            "Invalid host path"
        );
        target.verify(&mut File::open(host)?, ImageKind::Program)?;
        let host_sha256 = digest(host)?;
        fs::create_dir(work)?;
        let mut cases = Vec::with_capacity(SAMPLES.len());
        for Sample {
            profile,
            valid,
            invalid,
            ..
        } in SAMPLES
        {
            let observe = |role: &str, xml: &str| {
                let stem = work.join(format!("{profile}-{role}"));
                Assessment::capture(run, &stem, host, profile, xml.as_bytes())
                    .with_context(|| format!("{profile} {role} probe"))
            };
            cases.push(Profile {
                profile: profile.to_owned(),
                accepted: observe("accepted", valid)?,
                rejected: observe("rejected", invalid)?,
            });
        }
        let record = Self {
            host_sha256,
            target,
            cases,
        };
        record.verify(&digest(host)?, target)?;
        Ok(record)
    }

    /// Recheck the original sample identities and results even after outer hashes are refreshed.
    pub(crate) fn verify(&self, host_sha256: &str, target: Target) -> AnyhowResult<()> {
        ensure!(
            self.target == target && is_sha256(host_sha256) && self.host_sha256() == host_sha256,
            "Schema execution does not match the selected Gateway on {}",
            target.triple()
        );
        ensure!(
            self.cases.len() == SAMPLES.len(),
            "Incomplete schema probes"
        );
        for (case, sample) in self.cases.iter().zip(SAMPLES) {
            ensure!(
                case.profile == sample.profile,
                "Expected schema {}, got {}",
                sample.profile,
                case.profile
            );
            sample.verify(&case.accepted, &case.rejected)?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/schema_probe.rs"]
mod tests;
