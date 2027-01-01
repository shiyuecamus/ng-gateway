mod build_identity;

use sha2::{Digest, Sha256};
use std::{env, error::Error as StdError, fs, io::ErrorKind as StdErrorKind, path::PathBuf};

fn main() -> Result<(), Box<dyn StdError>> {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?);
    let boot_contract_text = fs::read_to_string(manifest_dir.join("boot-contract"))?;
    if boot_contract_text.trim() != "boot" {
        return Err("SDK API contract must be boot".into());
    }
    let boot_contract = "boot";
    let header = manifest_dir.join("abi/ng_gateway_plugin_v5.h");
    let native_abi_fingerprint: [u8; 32] = Sha256::digest(fs::read(&header)?).into();
    println!("cargo:rerun-if-changed={}", header.display());

    let identity = build_identity::build_identity(&manifest_dir)?;
    println!("cargo:rustc-env=NG_SDK_BUILD_ID={}", identity.id);
    if let Some(selected) = identity.compiler_selection {
        println!("cargo:rustc-env=NG_SDK_PRODUCT_GRAPH_SHA256={selected}");
    }
    for path in identity.inputs {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    for key in identity.environment {
        println!("cargo:rerun-if-env-changed={key}");
    }
    let sdk_version = env::var("CARGO_PKG_VERSION")?;
    let generated = format!(
        "/// Independent plugin contract version.\n\
         pub const SDK_BOOT_CONTRACT: &str = {boot_contract:?};\n\
         /// Exact SDK package version.\n\
         pub const SDK_VERSION: &str = {sdk_version:?};\n\
         /// SDK build provenance for the current artifact cohort.\n\
         pub const SDK_BUILD_ID: &str = {build_id:?};\n\
         /// Fingerprint of the generated C contract.\n\
         pub const NATIVE_ABI_FINGERPRINT: [u8; 32] = {native_abi_fingerprint:?};\n",
        build_id = identity.id,
    );
    let output = PathBuf::from(env::var("OUT_DIR")?).join("sdk_build_identity.rs");
    match fs::read(&output) {
        Ok(existing) if existing == generated.as_bytes() => {}
        Ok(_) => fs::write(output, generated)?,
        Err(error) if error.kind() == StdErrorKind::NotFound => fs::write(output, generated)?,
        Err(error) => return Err(error.into()),
    }
    Ok(())
}
