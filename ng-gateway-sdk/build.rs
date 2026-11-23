mod build_identity;

use std::{env, fs, path::PathBuf};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?);
    let boot_contract_text = fs::read_to_string(manifest_dir.join("boot-contract"))?;
    if boot_contract_text.trim() != "boot" {
        return Err("SDK API contract must be boot".into());
    }
    let boot_contract = "boot";

    let identity = build_identity::build_identity(&manifest_dir)?;
    println!("cargo:rustc-env=NG_SDK_BUILD_ID={}", identity.id);
    for path in identity.inputs {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    for key in build_identity::TRACKED_ENV {
        println!("cargo:rerun-if-env-changed={key}");
    }
    for key in identity.environment {
        println!("cargo:rerun-if-env-changed={key}");
    }
    let sdk_version = env::var("CARGO_PKG_VERSION")?;
    let generated = format!(
        "/// Independent plugin contract version.\n\
         pub const SDK_BOOT_CONTRACT: &str = {boot_contract:?};\n\
         /// NUL-terminated boot contract for the C identity gate.\n\
         pub const SDK_BOOT_CONTRACT_CSTR: &[u8] = b\"boot\\0\";\n\
         /// Exact SDK package version.\n\
         pub const SDK_VERSION: &str = {sdk_version:?};\n\
         /// Shared build provenance fingerprint; this is not a stable Rust ABI.\n\
         pub const SDK_BUILD_ID: &str = {build_id:?};\n\
         /// NUL-terminated static SDK version for the C identity gate.\n\
         pub const SDK_VERSION_CSTR: &[u8] = b\"{sdk_version}\\0\";\n\
         /// NUL-terminated static build identity for the C identity gate.\n\
         pub const SDK_BUILD_ID_CSTR: &[u8] = b\"{build_id}\\0\";\n",
        build_id = identity.id,
    );
    let output = PathBuf::from(env::var("OUT_DIR")?).join("sdk_build_identity.rs");
    match fs::read(&output) {
        Ok(existing) if existing == generated.as_bytes() => {}
        Ok(_) => fs::write(output, generated)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => fs::write(output, generated)?,
        Err(error) => return Err(error.into()),
    }
    Ok(())
}
