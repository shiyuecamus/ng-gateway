//! Select one verified immutable public UI tree for compile-time embedding.

use env::VarError;
use ng_gateway_ui_artifact::{UiArtifact, UiArtifactStore, UiBuildLimits};
use std::{
    env,
    error::Error,
    fs,
    io::{Error as IoError, ErrorKind as StdErrorKind},
    path::{Path, PathBuf},
};

const BUILD_ENVIRONMENT: [&str; 6] = [
    "NG_UI_BUILD_MAX_ENTRIES",
    "NG_UI_BUILD_MAX_ASSET_BYTES",
    "NG_UI_BUILD_MAX_CONTENT_BYTES",
    "NG_UI_BUILD_MAX_PATH_BYTES",
    "NG_UI_BUILD_MAX_DEPTH",
    "NG_UI_BUILD_MAX_MANIFEST_BYTES",
];

enum EmbeddedUiInput {
    Verified(UiArtifact),
    Unavailable(PathBuf),
}

impl EmbeddedUiInput {
    fn resolve(
        package: &Path,
        output: &Path,
        input: &Path,
        selected: Option<&str>,
        limits: UiBuildLimits,
    ) -> Result<Self, Box<dyn Error>> {
        let package = fs::canonicalize(package)?;
        let output = fs::canonicalize(output)?;
        if output.starts_with(&package) {
            return Err(IoError::new(
                StdErrorKind::InvalidInput,
                "UI Cargo outputs must be outside the watched package",
            )
            .into());
        }
        let store = UiArtifactStore::new(input.to_path_buf(), limits)?;
        let artifact = match selected {
            Some("unavailable") => None,
            Some(identity) => Some(store.object(identity.parse()?)?),
            None => store.current()?,
        };
        if let Some(artifact) = artifact {
            return Ok(Self::Verified(artifact));
        }
        let empty = output.join("ui-unavailable");
        fs::create_dir_all(&empty)?;
        if fs::read_dir(&empty)?.next().is_some() {
            return Err(IoError::new(
                StdErrorKind::InvalidData,
                "unavailable UI input directory is not empty",
            )
            .into());
        }
        Ok(Self::Unavailable(empty))
    }

    fn export(self) -> Result<(), Box<dyn Error>> {
        let (directory, identity) = match self {
            Self::Verified(artifact) => (artifact.directory, artifact.id.to_string()),
            Self::Unavailable(directory) => (directory, "unavailable".to_owned()),
        };
        let directory = directory
            .to_str()
            .filter(|path| !path.contains(['\r', '\n']))
            .ok_or_else(|| {
                IoError::new(
                    StdErrorKind::InvalidInput,
                    "UI compile input path must be newline-free UTF-8",
                )
            })?;
        println!("cargo:rustc-env=NG_EMBEDDED_UI_DIR={directory}");
        println!("cargo:rustc-env=NG_EMBEDDED_UI_TREE={identity}");
        Ok(())
    }
}

/// Bind the validated current object; no ZIP or runtime decompression is involved.
pub fn run() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=embed_ui/mod.rs");
    if env::var_os("CARGO_FEATURE_UI_EMBEDDED").is_none() {
        return Ok(());
    }
    println!("cargo:rerun-if-env-changed=NG_UI_ARTIFACT_STORE");
    println!("cargo:rerun-if-env-changed=NG_UI_ARTIFACT_TREE");
    for key in BUILD_ENVIRONMENT {
        println!("cargo:rerun-if-env-changed={key}");
    }
    let package = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?);
    let output = PathBuf::from(env::var("OUT_DIR")?);
    // The existing parent detects first creation and removal as well as source
    // corruption. Immutable object names prevent hash/include_bytes generation races.
    println!(
        "cargo:rerun-if-changed={}",
        fs::canonicalize(&package)?.display()
    );
    let input = env::var_os("NG_UI_ARTIFACT_STORE")
        .map(PathBuf::from)
        .unwrap_or_else(|| package.join("ui-dist"));
    let input = if input.is_absolute() {
        input
    } else {
        package
            .parent()
            .ok_or("Web package has no workspace parent")?
            .join(input)
    };
    if !input.starts_with(&package) {
        // A missing external selection remains an unavailable input, and Cargo
        // will retry it until its producer has published a complete store.
        println!("cargo:rerun-if-changed={}", input.display());
    }
    let selected = match env::var("NG_UI_ARTIFACT_TREE") {
        Ok(value) => Some(value),
        Err(VarError::NotPresent) => None,
        Err(error) => return Err(error.into()),
    };
    EmbeddedUiInput::resolve(
        &package,
        &output,
        &input,
        selected.as_deref(),
        UiBuildLimits::from_environment()?,
    )?
    .export()
}

#[cfg(test)]
#[path = "../tests/support/embedded_ui_input.rs"]
mod tests;
