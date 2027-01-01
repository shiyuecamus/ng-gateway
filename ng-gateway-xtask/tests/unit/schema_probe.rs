//! A re-encoded platform report cannot swap the host, target or a profile's observation.
use super::{Assessment, Observation, Profile, SchemaProbe, Target, SAMPLES};
use anyhow::{Context, Result as AnyhowResult};
use serde_json::json;
use sha2::{Digest, Sha256};

impl SchemaProbe {
    pub(crate) fn example(host_sha256: &str, target: Target) -> Self {
        Self {
            target,
            host_sha256: host_sha256.into(),
            cases: SAMPLES
                .iter()
                .map(|sample| Profile {
                    profile: sample.profile.into(),
                    accepted: Assessment {
                        result: Observation {
                            input_sha256: hex::encode(Sha256::digest(sample.valid)),
                            code: 0,
                            marker: 'V',
                        },
                        diagnostic_sha256: hex::encode(Sha256::digest(b"")),
                    },
                    rejected: Assessment {
                        result: Observation {
                            input_sha256: hex::encode(Sha256::digest(sample.invalid)),
                            code: 3,
                            marker: 'R',
                        },
                        diagnostic_sha256: hex::encode(Sha256::digest(sample.rejection)),
                    },
                })
                .collect(),
        }
    }
}

#[test]
fn a_rewritten_envelope_does_not_authorize_substitutions() -> AnyhowResult<()> {
    let target = Target::LinuxArm;
    let host = "a".repeat(64);
    let expected = SchemaProbe::example(&host, target);
    expected.verify(&host, target)?;
    let original = serde_json::to_value(&expected)?;
    for (field, replacement) in [
        ("/target", json!(Target::LinuxIntel)),
        ("/host_sha256", json!("b".repeat(64))),
        ("/cases/1", original["cases"][0].clone()),
        (
            "/cases/5/accepted/result/input_sha256",
            json!("c".repeat(64)),
        ),
        ("/cases/6/rejected/result/marker", json!("V")),
        ("/cases/3/accepted/result/code", json!(3)),
        ("/cases/2/rejected/result/code", json!(80)),
        (
            "/cases/4/rejected",
            original["cases"][4]["accepted"].clone(),
        ),
        ("/cases", json!([])),
    ] {
        let mut changed = original.clone();
        *changed.pointer_mut(field).context("No such probe field")? = replacement;
        let decoded: SchemaProbe = serde_json::from_value(changed)?;
        assert!(decoded.verify(&host, target).is_err(), "{field}");
    }
    for reason in [
        "cvc-complex-type.4 Header/1/1 @uuid",
        "cvc-complex-type.4 Header/1/2 @id",
        "cvc-complex-type.4 IED/1/1 @id",
        "cvc-attribute.4 Header/1/1 @id",
        "cvc-complex-type.4 Header/1/1",
        "",
    ] {
        let mut changed = original.clone();
        changed["cases"][3]["rejected"]["diagnostic_sha256"] =
            json!(hex::encode(Sha256::digest(reason)));
        let decoded: SchemaProbe = serde_json::from_value(changed)?;
        assert!(decoded.verify(&host, target).is_err(), "{reason}");
    }
    let mut changed = original;
    changed["cases"][0]["extra"] = json!(true);
    assert!(serde_json::from_value::<SchemaProbe>(changed).is_err());
    Ok(())
}
