//! Release acceptance uses its own pinned original rather than a generated version expectation.
use super::{version_output, Manifest, Target};
use anyhow::{Context, Result as AnyhowResult};
use serde_json::{json, Value};

pub(crate) fn approved_validator(target: &str, binary: &str) -> Value {
    let text="/private/owner/payload/xmllint: using libxml version 21504\n   compiled with: Threads Reader Schemas Debug \n";
    json!({"version":"2.15.4","target":target,
        "source_url":"https://download.gnome.org/sources/libxml2/2.15/libxml2-2.15.4.tar.xz",
        "source_sha256":"98087fd181d9070724f3fbc65c7377db03038eb92bd882374daff44940138821",
        "binary_sha256":binary,"license_sha256":"5d4873884a890122a4b9b20ad56ac6f7da1d796a5bfcf04a427970ac96217626",
        "cmake_options":["-DCMAKE_BUILD_TYPE=Release","-DBUILD_SHARED_LIBS=OFF","-DLIBXML2_WITH_TESTS=OFF",
            "-DLIBXML2_WITH_PYTHON=OFF","-DLIBXML2_WITH_ICONV=OFF","-DLIBXML2_WITH_MODULES=OFF",
            "-DCMAKE_C_FLAGS_INIT=\"-fmacro-prefix-map=/private/owner=.\""],
        "toolchain_sha256":null,"actual_native_version_output":text,"target_execution_required":false})
}

/// Portable records have the same byte ceiling and closed shape as installed manifests.
#[test]
fn an_embedded_manifest_cannot_smuggle_a_second_generation() -> AnyhowResult<()> {
    let target = Target::LinuxArm;
    let raw = approved_validator(target.triple(), &"1".repeat(64)).to_string();
    let prefix = raw.strip_prefix('{').context("No JSON object")?;
    for invalid in [
        format!(r#"{{"versi\u006fn":"2.15.4",{prefix}"#),
        format!(r#"{{"extra":true,{prefix}"#),
        format!(r#"{{"$serde_json::private::RawValue":"{{}}",{prefix}"#),
        format!(r#"{{"nested":{{"id":1,"\u0069d":2}},{prefix}"#),
        raw.replace(r#""version":"2.15.4""#, r#""version":1e999"#),
        raw.replace(
            r#""target_execution_required":false"#,
            r#""target_execution_required":null"#,
        ),
        format!("{raw}{{}}"),
        raw[..raw.len() - 1].to_owned(),
    ] {
        assert!(Manifest::packaged(invalid.as_bytes(), target).is_err());
    }
    let mut padded = raw.into_bytes();
    padded.resize(65_536, b' ');
    Manifest::packaged(&padded, target)?;
    padded.push(b' ');
    assert!(
        Manifest::packaged(&padded, target).is_err(),
        "Oversized embedded XSD"
    );
    Ok(())
}

#[test]
fn compiler_source_and_native_version_are_separate_requirements() -> AnyhowResult<()> {
    let target = Target::LinuxArm;
    let good = approved_validator("aarch64-unknown-linux-gnu", &"1".repeat(64));
    let text = good["actual_native_version_output"]
        .as_str()
        .context("Missing native output")?;
    let accepted = |value: &Value| Manifest::packaged(value.to_string().as_bytes(), target).is_ok();
    assert!(accepted(&good));
    for field in ["license_sha256", "source_sha256", "source_url", "target"] {
        let mut row = good.clone();
        row[field] = json!("2".repeat(64));
        assert!(!accepted(&row), "{field}");
    }
    for wrong in [
        text.replace("21504", "215040"),
        text.replace("21504", "21503"),
        text.replace("Schemas", "not-schemas"),
        format!("{text}other"),
    ] {
        assert!(!version_output(&wrong));
        let mut row = good.clone();
        row["actual_native_version_output"] = json!(wrong);
        assert!(!accepted(&row));
    }
    let mut pending = good;
    pending["actual_native_version_output"] = Value::Null;
    pending["target_execution_required"] = json!(true);
    assert!(!accepted(&pending));
    pending["toolchain_sha256"] = json!("not-a-digest");
    pending["cmake_options"]
        .as_array_mut()
        .context("Missing options")?
        .push(json!("-DCMAKE_TOOLCHAIN_FILE=/temporary/cross.cmake"));
    assert!(!accepted(&pending));
    pending["toolchain_sha256"] = json!("2".repeat(64));
    assert!(accepted(&pending));
    let extra = pending["cmake_options"]
        .as_array_mut()
        .and_then(|options| options.last_mut())
        .context("No toolchain option")?;
    *extra = json!("-DOTHER_OPTION=ON");
    assert!(!accepted(&pending));
    Ok(())
}

#[test]
fn the_compiler_remaps_only_the_selected_private_source_root() -> AnyhowResult<()> {
    let target = Target::LinuxArm;
    let good = approved_validator("aarch64-unknown-linux-gnu", &"3".repeat(64));
    let accepts =
        |record: &Value| Manifest::packaged(record.to_string().as_bytes(), target).is_ok();
    let mut unmapped = good.clone();
    unmapped["cmake_options"]
        .as_array_mut()
        .context("No compiler options")?
        .pop();
    assert!(
        !accepts(&unmapped),
        "The private compilation root would change the binary"
    );
    assert!(accepts(&good));
    for arg in [
        "-DCMAKE_C_FLAGS_INIT=\"-fmacro-prefix-map=/private/other=.\"",
        "-DCMAKE_C_FLAGS_INIT=\"-fmacro-prefix-map=../owner=.\"",
        "-DCMAKE_C_FLAGS_INIT=\"-fmacro-prefix-map=/private/owner=../..\"",
        "-DCMAKE_C_FLAGS_INIT=\"-fmacro-prefix-map=/private/owner=.\" -DUNRELATED",
        "-DCMAKE_C_FLAGS_INIT=\"-fmacro-prefix-map=/private/owner=.\" \"-O0\"",
    ] {
        let mut changed = good.clone();
        let mapping = changed["cmake_options"]
            .as_array_mut()
            .and_then(|options| options.last_mut())
            .context("Missing path mapping")?;
        *mapping = json!(arg);
        assert!(!accepts(&changed), "Unexpected CMake override {arg}");
    }
    let mut installed = good.clone();
    let probe = installed["actual_native_version_output"]
        .as_str()
        .context("No native capture")?
        .replace("payload/xmllint", "payload/libexec/xmllint");
    installed["actual_native_version_output"] = json!(probe);
    assert!(accepts(&installed));
    Ok(())
}
