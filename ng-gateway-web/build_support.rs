//! Select one verified immutable public UI tree for compile-time embedding.

use ng_gateway_ui_artifact::{UiArtifact, UiArtifactStore, UiBuildLimits};
use std::{
    env,
    error::Error,
    fs, io,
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
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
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
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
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
                io::Error::new(
                    io::ErrorKind::InvalidInput,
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
    println!("cargo:rerun-if-changed=build_support.rs");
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
        Err(env::VarError::NotPresent) => None,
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
mod tests {
    use super::EmbeddedUiInput;
    use ng_gateway_ui_artifact::{UiArtifactStore, UiBuildLimits};
    use std::{error::Error, fs};

    #[test]
    fn missing_created_changed_and_removed_selection_have_exact_inputs(
    ) -> Result<(), Box<dyn Error>> {
        let temporary = tempfile::tempdir()?;
        let package = temporary.path().join("package");
        let output = temporary.path().join("output");
        let dist = temporary.path().join("dist");
        fs::create_dir(&package)?;
        fs::create_dir(&output)?;
        fs::create_dir(&dist)?;
        assert!(matches!(
            EmbeddedUiInput::resolve(
                &package,
                &output,
                &package.join("ui-dist"),
                None,
                UiBuildLimits::default()
            )?,
            EmbeddedUiInput::Unavailable(_)
        ));
        fs::write(dist.join("index.html"), b"first UI")?;
        let store = UiArtifactStore::new(package.join("ui-dist"), UiBuildLimits::default())?;
        let initial = store.publish(&dist)?;
        let EmbeddedUiInput::Verified(first) = EmbeddedUiInput::resolve(
            &package,
            &output,
            &package.join("ui-dist"),
            None,
            UiBuildLimits::default(),
        )?
        else {
            return Err("verified UI missing".into());
        };
        assert_eq!(first.id, initial.id);
        let before = fs::metadata(package.join("ui-dist/CURRENT"))?.modified()?;
        let EmbeddedUiInput::Verified(repeat) = EmbeddedUiInput::resolve(
            &package,
            &output,
            &package.join("ui-dist"),
            None,
            UiBuildLimits::default(),
        )?
        else {
            return Err("verified UI missing".into());
        };
        assert_eq!(repeat.id, initial.id);
        assert_eq!(
            fs::metadata(package.join("ui-dist/CURRENT"))?.modified()?,
            before
        );
        fs::write(dist.join("index.html"), b"other UI")?;
        let changed = store.publish(&dist)?;
        let EmbeddedUiInput::Verified(next) = EmbeddedUiInput::resolve(
            &package,
            &output,
            &package.join("ui-dist"),
            None,
            UiBuildLimits::default(),
        )?
        else {
            return Err("verified UI missing".into());
        };
        assert_ne!(next.id, first.id);
        assert_eq!(next.id, changed.id);
        fs::remove_file(package.join("ui-dist/CURRENT"))?;
        assert!(matches!(
            EmbeddedUiInput::resolve(
                &package,
                &output,
                &package.join("ui-dist"),
                None,
                UiBuildLimits::default()
            )?,
            EmbeddedUiInput::Unavailable(_)
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn invalid_input_never_becomes_unavailable_or_replaces_prior_object(
    ) -> Result<(), Box<dyn Error>> {
        let temporary = tempfile::tempdir()?;
        let package = temporary.path().join("package");
        let output = temporary.path().join("output");
        let dist = temporary.path().join("dist");
        fs::create_dir(&package)?;
        fs::create_dir(&output)?;
        fs::create_dir(&dist)?;
        fs::write(dist.join("index.html"), b"valid UI")?;
        let store = UiArtifactStore::new(package.join("ui-dist"), UiBuildLimits::default())?;
        let initial = store.publish(&dist)?;
        let pointer = package.join("ui-dist/CURRENT");
        fs::remove_file(&pointer)?;
        std::os::unix::fs::symlink(initial.directory.join("index.html"), &pointer)?;
        assert!(EmbeddedUiInput::resolve(
            &package,
            &output,
            &package.join("ui-dist"),
            None,
            UiBuildLimits::default()
        )
        .is_err());
        assert_eq!(fs::read(initial.directory.join("index.html"))?, b"valid UI");
        assert!(EmbeddedUiInput::resolve(
            &package,
            &package,
            &package.join("ui-dist"),
            None,
            UiBuildLimits::default()
        )
        .is_err());
        Ok(())
    }

    #[test]
    fn same_length_mutation_beyond_multiple_buffers_is_observed() -> Result<(), Box<dyn Error>> {
        let temporary = tempfile::tempdir()?;
        let package = temporary.path().join("package");
        let output = temporary.path().join("output");
        let dist = temporary.path().join("dist");
        fs::create_dir(&package)?;
        fs::create_dir(&output)?;
        fs::create_dir(&dist)?;
        let mut data = vec![b'a'; 150_000];
        fs::write(dist.join("index.html"), &data)?;
        let store = UiArtifactStore::new(package.join("ui-dist"), UiBuildLimits::default())?;
        let initial = store.publish(&dist)?;
        data[140_000] = b'b';
        fs::write(dist.join("index.html"), &data)?;
        store.publish(&dist)?;
        let EmbeddedUiInput::Verified(changed) = EmbeddedUiInput::resolve(
            &package,
            &output,
            &package.join("ui-dist"),
            None,
            UiBuildLimits::default(),
        )?
        else {
            return Err("verified UI missing".into());
        };
        assert_ne!(initial.id, changed.id);
        assert_eq!(fs::read(changed.directory.join("index.html"))?, data);
        Ok(())
    }

    #[test]
    fn explicit_store_is_the_actual_compile_input() -> Result<(), Box<dyn Error>> {
        let temporary = tempfile::tempdir()?;
        let package = temporary.path().join("package");
        let output = temporary.path().join("output");
        let dist = temporary.path().join("dist");
        fs::create_dir(&package)?;
        fs::create_dir(&output)?;
        fs::create_dir(&dist)?;
        fs::write(dist.join("index.html"), b"explicit store bytes")?;
        let selected = temporary.path().join("different-store");
        let artifact =
            UiArtifactStore::new(selected.clone(), UiBuildLimits::default())?.publish(&dist)?;
        let binding = artifact.id.to_string();
        fs::write(dist.join("index.html"), b"later selected generation")?;
        let later =
            UiArtifactStore::new(selected.clone(), UiBuildLimits::default())?.publish(&dist)?;
        assert_ne!(later.id, artifact.id);
        let EmbeddedUiInput::Verified(actual) = EmbeddedUiInput::resolve(
            &package,
            &output,
            &selected,
            Some(&binding),
            UiBuildLimits::default(),
        )?
        else {
            return Err("explicit store was not selected".into());
        };
        assert_eq!(actual.id, artifact.id);
        assert_eq!(actual.directory, artifact.directory);
        assert_eq!(
            fs::read(actual.directory.join("index.html"))?,
            b"explicit store bytes"
        );
        let EmbeddedUiInput::Verified(current) =
            EmbeddedUiInput::resolve(&package, &output, &selected, None, UiBuildLimits::default())?
        else {
            return Err("direct Cargo current selection missing".into());
        };
        assert_eq!(current.id, later.id);
        assert!(EmbeddedUiInput::resolve(
            &package,
            &output,
            &selected,
            Some("not-an-identity"),
            UiBuildLimits::default()
        )
        .is_err());
        assert!(!package.join("ui-dist").exists());
        Ok(())
    }
}
