use crate::{PublicationStep, UiArtifactError, UiArtifactStore, UiBuildLimits};
use ng_gateway_ui_manifest::{UiManifestDecoder, UiManifestLimits};
use std::{
    error::Error,
    fs::{self, File, FileTimes, OpenOptions},
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    path::{Path, PathBuf},
    time::{Duration, UNIX_EPOCH},
};
#[cfg(unix)]
use std::{os::unix::fs as unix_fs, process::Command};

fn fail_at(expected: PublicationStep) -> impl FnMut(PublicationStep) -> StdResult<()> {
    move |observed| {
        if expected == observed {
            return Err(IoError::other(
                "injected publication synchronization failure",
            ));
        }
        Ok(())
    }
}

fn source(directory: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let root = directory.join("dist");
    fs::create_dir(&root)?;
    fs::create_dir(root.join("assets"))?;
    fs::write(root.join("index.html"), b"<h1>test</h1>\n")?;
    fs::write(root.join("assets/app.js"), b"const value = 1;\n")?;
    Ok(root)
}

#[test]
fn complete_snapshot_noop_and_same_length_change_preserve_exact_identity(
) -> Result<(), Box<dyn Error>> {
    let temporary = tempfile::tempdir()?;
    let input = source(temporary.path())?;
    let store_root = temporary.path().join("ui-dist");
    let store = UiArtifactStore::new(store_root.clone(), UiBuildLimits::default())?;
    assert!(store.current()?.is_none());
    let first = store.publish(&input)?;
    assert_eq!(first.files, 2);
    assert_eq!(
        fs::read(first.directory.join("assets/app.js"))?,
        b"const value = 1;\n"
    );
    let stamp = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    File::open(store_root.join("CURRENT"))?.set_times(FileTimes::new().set_modified(stamp))?;
    let pointer_mtime = fs::metadata(store_root.join("CURRENT"))?.modified()?;
    let objects_mtime = fs::metadata(store_root.join("objects"))?.modified()?;
    let second = store.publish(&input)?;
    assert_eq!(first.id, second.id);
    assert_eq!(
        fs::metadata(store_root.join("CURRENT"))?.modified()?,
        pointer_mtime
    );
    assert_eq!(
        fs::metadata(store_root.join("objects"))?.modified()?,
        objects_mtime
    );
    fs::write(input.join("assets/app.js"), b"const value = 2;\n")?;
    let changed = store.publish(&input)?;
    assert_ne!(first.id, changed.id);
    assert_eq!(
        fs::read(first.directory.join("assets/app.js"))?,
        b"const value = 1;\n"
    );
    assert_eq!(
        fs::read(changed.directory.join("assets/app.js"))?,
        b"const value = 2;\n"
    );
    Ok(())
}

#[test]
fn rejected_publication_keeps_previous_selection_and_can_recover() -> Result<(), Box<dyn Error>> {
    let temporary = tempfile::tempdir()?;
    let input = source(temporary.path())?;
    let root = temporary.path().join("ui-dist");
    let store = UiArtifactStore::new(root.clone(), UiBuildLimits::default())?;
    let first = store.publish(&input)?;
    let limited = UiArtifactStore::new(
        root.clone(),
        UiBuildLimits {
            max_asset_bytes: 2,
            ..UiBuildLimits::default()
        },
    )?;
    assert!(matches!(
        limited.publish(&input),
        Err(UiArtifactError::Limit {
            resource: "asset bytes",
            ..
        })
    ));
    assert_eq!(
        store.current()?.ok_or("selection disappeared")?.id,
        first.id
    );
    fs::remove_file(input.join("index.html"))?;
    assert!(matches!(
        store.publish(&input),
        Err(UiArtifactError::Invalid { .. })
    ));
    assert_eq!(
        store.current()?.ok_or("selection disappeared")?.id,
        first.id
    );
    fs::write(input.join("index.html"), b"<h1>recovered</h1>\n")?;
    let recovered = store.publish(&input)?;
    assert_ne!(first.id, recovered.id);
    Ok(())
}

#[test]
fn hidden_input_is_not_published_and_hidden_sealed_data_is_not_silently_ignored(
) -> Result<(), Box<dyn Error>> {
    let temporary = tempfile::tempdir()?;
    let input = source(temporary.path())?;
    fs::write(input.join(".env"), b"not public fixture")?;
    let store = UiArtifactStore::new(temporary.path().join("ui-dist"), UiBuildLimits::default())?;
    let artifact = store.publish(&input)?;
    assert_eq!(artifact.files, 2);
    assert!(!artifact.directory.join(".env").exists());
    fs::write(artifact.directory.join(".unexpected"), b"not allowed")?;
    assert!(matches!(
        store.current(),
        Err(UiArtifactError::Invalid { .. })
    ));
    Ok(())
}

#[test]
fn corrupted_objects_are_detected_and_never_overwritten() -> Result<(), Box<dyn Error>> {
    let temporary = tempfile::tempdir()?;
    let input = source(temporary.path())?;
    let store = UiArtifactStore::new(temporary.path().join("ui-dist"), UiBuildLimits::default())?;
    let artifact = store.publish(&input)?;
    fs::write(artifact.directory.join("index.html"), b"corrupted")?;
    assert!(matches!(store.current(), Err(UiArtifactError::Corrupt(_))));
    assert!(matches!(
        store.publish(&input),
        Err(UiArtifactError::Corrupt(_))
    ));
    assert_eq!(
        fs::read(artifact.directory.join("index.html"))?,
        b"corrupted"
    );
    Ok(())
}

#[test]
fn unowned_directory_invalid_pointer_and_nested_output_are_rejected() -> Result<(), Box<dyn Error>>
{
    let temporary = tempfile::tempdir()?;
    let input = source(temporary.path())?;
    let other = temporary.path().join("user-directory");
    fs::create_dir(&other)?;
    fs::write(other.join("existing-data"), b"preserve")?;
    let store = UiArtifactStore::new(other.clone(), UiBuildLimits::default())?;
    assert!(matches!(
        store.publish(&input),
        Err(UiArtifactError::Invalid { .. })
    ));
    assert_eq!(fs::read(other.join("existing-data"))?, b"preserve");
    let nested = UiArtifactStore::new(input.join("nested-store"), UiBuildLimits::default())?;
    assert!(matches!(
        nested.publish(&input),
        Err(UiArtifactError::Invalid { .. })
    ));
    assert!(!input.join("nested-store").exists());
    let root = temporary.path().join("ui-dist");
    let store = UiArtifactStore::new(root.clone(), UiBuildLimits::default())?;
    store.publish(&input)?;
    fs::write(root.join("CURRENT"), b"../outside\n")?;
    assert!(matches!(
        store.current(),
        Err(UiArtifactError::InvalidPointer)
    ));
    Ok(())
}

#[cfg(unix)]
#[test]
fn symlink_escape_never_becomes_public() -> Result<(), Box<dyn Error>> {
    let temporary = tempfile::tempdir()?;
    let input = source(temporary.path())?;
    let outside = temporary.path().join("outside.js");
    fs::write(&outside, b"outside fixture")?;
    unix_fs::symlink(&outside, input.join("leak.js"))?;
    let store = UiArtifactStore::new(temporary.path().join("ui-dist"), UiBuildLimits::default())?;
    assert!(matches!(
        store.publish(&input),
        Err(UiArtifactError::Invalid { .. })
    ));
    assert!(store.current()?.is_none());
    Ok(())
}

#[test]
fn framed_tree_matches_independent_python_binary_utf8_and_empty_file_vector(
) -> Result<(), Box<dyn Error>> {
    let temporary = tempfile::tempdir()?;
    let input = source(temporary.path())?;
    fs::write(input.join("assets/测定.bin"), [0, 255, 13, 10])?;
    fs::write(input.join("empty.txt"), [])?;
    let artifact =
        UiArtifactStore::new(temporary.path().join("ui-dist"), UiBuildLimits::default())?
            .publish(&input)?;
    assert_eq!(artifact.files, 4);
    assert_eq!(
        artifact.id.to_string(),
        "eca83627d33f488023fca454e118b880f26e200c68f9140f0ee3b338fe09be3f"
    );
    Ok(())
}

#[test]
fn object_failure_preserves_selection_and_visible_commit_uncertainty_recovers(
) -> Result<(), Box<dyn Error>> {
    let temporary = tempfile::tempdir()?;
    let input = source(temporary.path())?;
    let store = UiArtifactStore::new(temporary.path().join("ui-dist"), UiBuildLimits::default())?;
    let first = store.publish(&input)?;
    fs::write(input.join("index.html"), b"second complete version")?;
    let failed = store.publish_with(&input, fail_at(PublicationStep::ObjectInstalled));
    assert!(
        matches!(failed, Err(UiArtifactError::Io(ref cause)) if cause.kind() == StdErrorKind::Other)
    );
    assert_eq!(
        store.current()?.ok_or("old selection missing")?.id,
        first.id
    );
    let error = store
        .publish_with(&input, fail_at(PublicationStep::SelectionReplaced))
        .err()
        .ok_or("expected uncertain commit")?;
    let UiArtifactError::CommitUncertain { id, source } = error else {
        return Err("incorrect publication failure semantics".into());
    };
    assert_eq!(source.kind(), StdErrorKind::Other);
    assert_eq!(
        source.to_string(),
        "injected publication synchronization failure"
    );
    assert_ne!(id, first.id);
    assert_eq!(store.current()?.ok_or("visible selection missing")?.id, id);
    let recovered = store.publish(&input)?;
    assert_eq!(recovered.id, id);
    assert_eq!(
        fs::read(first.directory.join("index.html"))?,
        b"<h1>test</h1>\n"
    );
    assert_eq!(
        fs::read(recovered.directory.join("index.html"))?,
        b"second complete version"
    );
    Ok(())
}

#[test]
fn active_publisher_denies_before_selection_and_releases_for_recovery() -> Result<(), Box<dyn Error>>
{
    let temporary = tempfile::tempdir()?;
    let input = source(temporary.path())?;
    let root = temporary.path().join("ui-dist");
    let store = UiArtifactStore::new(root.clone(), UiBuildLimits::default())?;
    let first = store.publish(&input)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.join(".publish.lock"))?;
    lock.try_lock()?;
    fs::write(input.join("index.html"), b"new complete version")?;
    assert!(matches!(store.publish(&input), Err(UiArtifactError::Busy)));
    assert_eq!(
        store.current()?.ok_or("old selection missing")?.id,
        first.id
    );
    drop(lock);
    assert_ne!(store.publish(&input)?.id, first.id);
    Ok(())
}

#[test]
fn malformed_or_oversized_control_files_are_bounded_and_never_adopted() -> Result<(), Box<dyn Error>>
{
    let temporary = tempfile::tempdir()?;
    let input = source(temporary.path())?;
    let root = temporary.path().join("ui-dist");
    let store = UiArtifactStore::new(root.clone(), UiBuildLimits::default())?;
    let first = store.publish(&input)?;
    let pointer = fs::read(root.join("CURRENT"))?;
    for contents in [
        vec![b'a'; 1_000_000],
        vec![255; 64],
        vec![b'a'; 63],
        vec![b'A'; 64],
    ] {
        fs::write(root.join("CURRENT"), contents)?;
        assert!(matches!(
            store.current(),
            Err(UiArtifactError::InvalidPointer)
        ));
    }
    fs::write(root.join("CURRENT"), pointer)?;
    fs::write(root.join("OWNER"), vec![b'x'; 1_000_000])?;
    assert!(matches!(
        store.current(),
        Err(UiArtifactError::Invalid { .. })
    ));
    fs::write(root.join("OWNER"), crate::STORE_OWNER)?;
    assert_eq!(store.current()?.ok_or("selection missing")?.id, first.id);
    Ok(())
}

#[cfg(unix)]
#[test]
fn io_admission_rejects_replaced_leaf_parent_fifo_and_store_lock_symlinks(
) -> Result<(), Box<dyn Error>> {
    let temporary = tempfile::tempdir()?;
    let input = source(temporary.path())?;
    let outside = temporary.path().join("outside");
    fs::create_dir(&outside)?;
    fs::write(outside.join("payload.js"), b"private fixture")?;
    let capability = UiArtifactStore::open_directory(&input)?;
    // These replacements model the window between directory discovery and
    // actual open; production reopens every component with the same helper.
    unix_fs::symlink(outside.join("payload.js"), input.join("leaf.js"))?;
    unix_fs::symlink(&outside, input.join("alias"))?;
    for key in ["leaf.js", "alias/payload.js"] {
        assert!(UiArtifactStore::open_regular(
            &capability,
            Path::new(key),
            &UiArtifactStore::read_options()
        )
        .is_err());
    }
    fs::remove_file(input.join("leaf.js"))?;
    fs::remove_file(input.join("alias"))?;
    let fifo = input.join("fifo");
    assert!(Command::new("mkfifo").arg(&fifo).status()?.success());
    assert!(matches!(
        UiArtifactStore::open_regular(
            &capability,
            Path::new("fifo"),
            &UiArtifactStore::read_options()
        ),
        Err(UiArtifactError::Invalid { .. })
    ));
    fs::remove_file(fifo)?;
    let root = temporary.path().join("ui-dist");
    let store = UiArtifactStore::new(root.clone(), UiBuildLimits::default())?;
    let first = store.publish(&input)?;
    fs::remove_file(root.join(".publish.lock"))?;
    unix_fs::symlink(outside.join("payload.js"), root.join(".publish.lock"))?;
    assert!(store.publish(&input).is_err());
    assert_eq!(fs::read(outside.join("payload.js"))?, b"private fixture");
    assert_eq!(store.current()?.ok_or("selection missing")?.id, first.id);
    Ok(())
}

#[test]
fn manifest_is_complete_external_to_public_tree_and_noop_keeps_its_timestamp(
) -> Result<(), Box<dyn Error>> {
    let temporary = tempfile::tempdir()?;
    let input = source(temporary.path())?;
    let root = temporary.path().join("ui-dist");
    let store = UiArtifactStore::new(root.clone(), UiBuildLimits::default())?;
    let first = store.publish(&input)?;
    let manifest = root.join("manifests").join(format!("{}.jsonl", first.id));
    assert!(manifest.is_file());
    assert!(!first.directory.join("manifests").exists());
    assert_eq!(fs::read(root.join("OWNER"))?, crate::STORE_OWNER);
    let bytes = fs::read(&manifest)?;
    let mut lines = bytes.split_inclusive(|b| *b == b'\n');
    let limits = UiManifestLimits::default();
    let mut decoder =
        UiManifestDecoder::new(lines.next().ok_or("header missing")?, first.id, limits)?;
    let mut observed = 0;
    for line in lines {
        decoder.entry(line)?;
        observed += 1;
    }
    let summary = decoder.finish()?;
    assert_eq!(observed, first.files);
    assert_eq!(summary.files, first.files as u64);
    assert_eq!(summary.bytes, first.content_bytes);
    File::open(&manifest)?.set_times(
        FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
    )?;
    let before = fs::metadata(&manifest)?.modified()?;
    assert_eq!(store.publish(&input)?.id, first.id);
    assert_eq!(fs::metadata(&manifest)?.modified()?, before);
    Ok(())
}

#[test]
fn missing_manifest_never_becomes_a_readable_object_and_publication_can_finish_it(
) -> Result<(), Box<dyn Error>> {
    let temporary = tempfile::tempdir()?;
    let input = source(temporary.path())?;
    let root = temporary.path().join("ui-dist");
    let store = UiArtifactStore::new(root.clone(), UiBuildLimits::default())?;
    let first = store.publish(&input)?;
    fs::remove_file(root.join("manifests").join(format!("{}.jsonl", first.id)))?;
    assert!(
        matches!(store.current(),Err(UiArtifactError::Io(ref error)) if error.kind()==StdErrorKind::NotFound)
    );
    assert_eq!(store.publish(&input)?.id, first.id);
    assert_eq!(
        store.current()?.ok_or("completed selection missing")?.id,
        first.id
    );
    Ok(())
}

#[test]
fn malformed_manifest_is_not_overwritten_or_treated_as_unavailable() -> Result<(), Box<dyn Error>> {
    let temporary = tempfile::tempdir()?;
    let input = source(temporary.path())?;
    let root = temporary.path().join("ui-dist");
    let store = UiArtifactStore::new(root.clone(), UiBuildLimits::default())?;
    let first = store.publish(&input)?;
    let manifest = root.join("manifests").join(format!("{}.jsonl", first.id));
    let mut corrupted = fs::read(&manifest)?;
    corrupted.extend_from_slice(b"{}\n");
    fs::write(&manifest, &corrupted)?;
    assert!(matches!(store.current(), Err(UiArtifactError::Manifest(_))));
    assert!(matches!(
        store.publish(&input),
        Err(UiArtifactError::Manifest(_))
    ));
    assert_eq!(fs::read(&manifest)?, corrupted);
    assert_eq!(
        fs::read_to_string(root.join("CURRENT"))?.trim(),
        first.id.to_string()
    );
    Ok(())
}

#[test]
fn manifest_quota_refusal_keeps_old_selection_and_retained_payload_recovers(
) -> Result<(), Box<dyn Error>> {
    let temporary = tempfile::tempdir()?;
    let input = source(temporary.path())?;
    let root = temporary.path().join("ui-dist");
    let store = UiArtifactStore::new(root.clone(), UiBuildLimits::default())?;
    let first = store.publish(&input)?;
    fs::write(input.join("index.html"), b"next complete public version")?;
    let limited = UiArtifactStore::new(
        root.clone(),
        UiBuildLimits {
            max_manifest_bytes: 1,
            ..UiBuildLimits::default()
        },
    )?;
    assert!(matches!(
        limited.publish(&input),
        Err(UiArtifactError::Limit {
            resource: "manifest bytes",
            ..
        })
    ));
    assert_eq!(
        store.current()?.ok_or("old selection missing")?.id,
        first.id
    );
    let next = store.publish(&input)?;
    assert_ne!(next.id, first.id);
    assert_eq!(
        fs::read(next.directory.join("index.html"))?,
        b"next complete public version"
    );
    Ok(())
}

#[test]
fn failure_after_manifest_install_keeps_old_selection_then_recovers_without_overwrite(
) -> Result<(), Box<dyn Error>> {
    let temporary = tempfile::tempdir()?;
    let input = source(temporary.path())?;
    let root = temporary.path().join("ui-dist");
    let store = UiArtifactStore::new(root.clone(), UiBuildLimits::default())?;
    let first = store.publish(&input)?;
    fs::write(input.join("index.html"), b"later fully hashed version")?;
    assert!(matches!(
        store.publish_with(&input, fail_at(PublicationStep::ManifestInstalled)),
        Err(UiArtifactError::Io(_))
    ));
    assert_eq!(
        store.current()?.ok_or("old selection missing")?.id,
        first.id
    );
    let retained: Vec<_> = fs::read_dir(root.join("manifests"))?.collect::<Result<_, _>>()?;
    assert_eq!(retained.len(), 2);
    let before: Vec<_> = retained
        .iter()
        .map(|entry| Ok((entry.path(), fs::read(entry.path())?)))
        .collect::<Result<_, IoError>>()?;
    let next = store.publish(&input)?;
    assert_ne!(next.id, first.id);
    for (path, bytes) in before {
        assert_eq!(fs::read(path)?, bytes);
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn old_store_marker_and_manifest_symlinks_are_rejected_before_consumption(
) -> Result<(), Box<dyn Error>> {
    let temporary = tempfile::tempdir()?;
    let input = source(temporary.path())?;
    let root = temporary.path().join("ui-dist");
    let store = UiArtifactStore::new(root.clone(), UiBuildLimits::default())?;
    let first = store.publish(&input)?;
    fs::write(root.join("OWNER"), b"NG_GATEWAY_PUBLIC_UI_STORE_V1\n")?;
    assert!(matches!(
        store.current(),
        Err(UiArtifactError::Invalid { .. })
    ));
    assert!(matches!(
        store.publish(&input),
        Err(UiArtifactError::Invalid { .. })
    ));
    fs::write(root.join("OWNER"), crate::STORE_OWNER)?;
    let manifest = root.join("manifests").join(format!("{}.jsonl", first.id));
    let outside = temporary.path().join("outside-manifest");
    let original = fs::read(&manifest)?;
    fs::write(&outside, &original)?;
    fs::remove_file(&manifest)?;
    unix_fs::symlink(&outside, &manifest)?;
    assert!(store.current().is_err());
    assert!(store.publish(&input).is_err());
    assert_eq!(fs::read(outside)?, original);
    Ok(())
}

#[test]
fn readonly_verification_does_not_consume_publisher_resync_failure() -> Result<(), Box<dyn Error>> {
    let temporary = tempfile::tempdir()?;
    let input = source(temporary.path())?;
    let root = temporary.path().join("ui-dist");
    let store = UiArtifactStore::new(root.clone(), UiBuildLimits::default())?;
    let first = store.publish(&input)?;
    let pointer = fs::read(root.join("CURRENT"))?;
    let resync = fail_at(PublicationStep::ManifestResync);
    assert_eq!(
        store.current()?.ok_or("selected object missing")?.id,
        first.id
    );
    assert_eq!(store.object(first.id)?.id, first.id);
    assert!(matches!(
        store.publish_with(&input, resync),
        Err(UiArtifactError::Io(_))
    ));
    assert_eq!(fs::read(root.join("CURRENT"))?, pointer);
    assert_eq!(
        store.current()?.ok_or("old selection missing")?.id,
        first.id
    );
    assert_eq!(store.publish(&input)?.id, first.id);
    Ok(())
}
