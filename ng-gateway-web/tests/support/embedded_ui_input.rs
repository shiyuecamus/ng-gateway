use super::EmbeddedUiInput;
use ng_gateway_ui_artifact::{UiArtifactStore, UiBuildLimits};
#[cfg(unix)]
use std::os::unix::fs as unix_fs;
use std::{error::Error, fs};

#[test]
fn missing_created_changed_and_removed_selection_have_exact_inputs() -> Result<(), Box<dyn Error>> {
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
fn invalid_input_never_becomes_unavailable_or_replaces_prior_object() -> Result<(), Box<dyn Error>>
{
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
    unix_fs::symlink(initial.directory.join("index.html"), &pointer)?;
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
    let later = UiArtifactStore::new(selected.clone(), UiBuildLimits::default())?.publish(&dist)?;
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
