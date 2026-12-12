use super::MappingObservation;
use crate::{
    mapping::{control::MappingControl, MappingLimits},
    payload::{compiled::CompiledUplinkPayload, UplinkPayloadConfig},
};
use ng_gateway_sdk::{
    delivery_view::DeliveryView,
    northward::{model::AttributeData, NorthwardData},
};
use std::{
    cell::Cell,
    collections::BTreeMap,
    env,
    fs::{self, File},
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult, Write},
    path::PathBuf,
    process::{self, Command},
};

#[test]
fn measurement_is_lazy_and_preserves_the_encoder_result() -> StdResult<()> {
    const CASE: &str = "NG_CODEC_OBSERVATION_TEST_CASE";
    let Some(case) = env::var_os(CASE) else {
        let exe = env::current_exe()?;
        let root = env::temp_dir().join(format!("gateway-codec-obs-{}", process::id()));
        fs::create_dir(&root)?;
        let result = (|| -> StdResult<()> {
            for case in [
                "disabled",
                "open-failed",
                "write-failed",
                "enabled",
                "encode-failed",
            ] {
                let trace = root.join(case);
                let witness = root.join(format!("{case}.valid"));
                fs::write(&witness, "valid\n")?;
                let mut child = Command::new(&exe);
                child.args(["--exact", "payload::mapping_observer::tests::measurement_is_lazy_and_preserves_the_encoder_result"])
                    .env(CASE, case).env("NG_GATEWAY_IMAGE_OBSERVATION_VALID", &witness)
                    .env_remove("NG_PHASE01_MAPPING_OBSERVATION");
                if case != "disabled" {
                    if case != "open-failed" {
                        File::create_new(&trace)?;
                    }
                    child.env("NG_PHASE01_MAPPING_OBSERVATION", &trace);
                }
                let done = child.output()?;
                assert!(
                    done.status.success(),
                    "{case}: {}",
                    String::from_utf8_lossy(&done.stdout)
                );
                assert_eq!(
                    witness.is_file(),
                    !matches!(case, "open-failed" | "write-failed")
                );
                if matches!(case, "enabled" | "encode-failed") {
                    let raw = fs::read_to_string(trace)?;
                    let rows: Vec<_> = raw
                        .lines()
                        .map(|line| line.split('\t').collect::<Vec<_>>())
                        .collect();
                    assert_eq!(rows.len(), 2);
                    assert_eq!(rows[0][0], "compile");
                    assert_eq!(rows[0][5], "1");
                    assert_eq!((rows[1][0], rows[1][3], rows[1][4]), ("encode", "7", "0"));
                    assert_eq!(rows[1][5], rows[0][2]);
                    assert_eq!(rows[1][8], if case == "enabled" { "3" } else { "0" });
                }
            }
            Ok(())
        })();
        fs::remove_dir_all(root)?;
        return result;
    };
    let case = case.to_str().ok_or(StdErrorKind::InvalidData)?;
    let data = NorthwardData::Attributes(AttributeData::new_client_attributes(
        1,
        "fixture",
        Vec::new(),
    ));
    let config = UplinkPayloadConfig::MappedJson {
        config: BTreeMap::from([("level".into(), "data".into())]),
        limits: MappingLimits::default(),
    };
    let CompiledUplinkPayload::MappedJson { compiled } =
        CompiledUplinkPayload::compile(&config, &MappingControl::default())
            .map_err(IoError::other)?
    else {
        return Err(StdErrorKind::InvalidData.into());
    };
    let evaluated = Cell::new(false);
    let mut sample = MappingObservation::begin(|| {
        evaluated.set(true);
        (7, DeliveryView::from_data(&data), compiled.activation_trace)
    });
    assert_eq!(evaluated.get(), !matches!(case, "disabled" | "open-failed"));
    if case == "write-failed" {
        // Exercise a genuine EBADF while the underlying encoder still succeeds.
        let read_only = File::open(PathBuf::from(
            env::var_os("NG_PHASE01_MAPPING_OBSERVATION").ok_or(StdErrorKind::NotFound)?,
        ))?;
        sample
            .as_mut()
            .ok_or(StdErrorKind::InvalidData)?
            .destination = Box::leak(Box::new(read_only));
    }
    let mut bytes = Vec::new();
    if let Some(sample) = sample {
        let encoded: StdResult<()> = sample.encode(&mut bytes, |output| {
            output.write_all(b"abc")?;
            if case == "encode-failed" {
                return Err(StdErrorKind::InvalidInput.into());
            }
            Ok(())
        });
        if case == "encode-failed" {
            assert!(matches!(encoded, Err(error) if error.kind() == StdErrorKind::InvalidInput));
        } else {
            encoded?;
        }
    } else {
        bytes.write_all(b"abc")?;
    }
    assert_eq!(bytes, b"abc");
    Ok(())
}
