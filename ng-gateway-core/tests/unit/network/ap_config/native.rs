//! Actual temporary files exercise the admitted renderer, exact publication and rollback owner.

use super::*;
use futures::FutureExt;
use ng_gateway_domain::error::{network::ApFileStage, NGError};
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
};

/// A real input and output fixture share one original data domain without inventing HTTP arrival.
fn input(original: &ByteBudget) -> io::Result<RequestInput<()>> {
    crate::request_input_fixture::input(original, || ())
}

/// Every renderer must supply complete data for all three original targets.
fn content(file: &ApFile) -> io::Result<&[u8]> {
    file.content
        .as_ref()
        .map(AsRef::as_ref)
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

/// The prepared native owner keeps original bytes/inodes and restores them in one explicit scope.
#[test]
fn temporary_backup_write_restore_keeps_the_original_file_bytes(
) -> Result<(), Box<dyn std::error::Error>> {
    let original = ByteBudget::try_new(128 * 1024)?;
    let context = input(&original)?;
    let output = crate::request_input_fixture::output(&original)?;
    let directory = tempfile::tempdir()?;
    let prepared = PreparedApConfig::render(
        &super::tests::test_ctx(),
        output,
        directory.path().to_str().ok_or("UTF8 path")?,
    )?;
    let old = [b"old-env".as_slice(), b"old-hostapd", b"old-dnsmasq"];
    let mut inodes = [0u64; 3];
    for (index, (file, bytes)) in prepared.files.iter().zip(old).enumerate() {
        fs::write(&file.path.value, bytes)?;
        inodes[index] = fs::metadata(&file.path.value)?.ino();
    }
    let mut applied = prepared.apply(&context)?;
    for (file, bytes) in prepared.files.iter().zip(old) {
        assert_eq!(fs::read(&file.backup.value)?, bytes);
        assert_eq!(fs::read(&file.path.value)?, content(file)?);
    }
    let report = applied.restore();
    assert!(report.complete(), "{report:?}");
    for (index, (file, bytes)) in prepared.files.iter().zip(old).enumerate() {
        assert_eq!(fs::read(&file.path.value)?, bytes);
        assert_eq!(fs::metadata(&file.path.value)?.ino(), inodes[index]);
        assert!(!file.backup.value.exists());
    }
    assert!(!prepared.intent.value.exists());
    Ok(())
}

/// A staging collision cannot cause partial target publication or remove another owner's path.
#[test]
fn partial_temporary_write_can_restore_with_no_new_original_quota(
) -> Result<(), Box<dyn std::error::Error>> {
    let original = ByteBudget::try_new(128 * 1024)?;
    let context = input(&original)?;
    let output = crate::request_input_fixture::output(&original)?;
    let directory = tempfile::tempdir()?;
    let prepared = PreparedApConfig::render(
        &super::tests::test_ctx(),
        output,
        directory.path().to_str().ok_or("UTF8 path")?,
    )?;
    for file in &prepared.files {
        fs::write(&file.path.value, b"original")?;
    }
    fs::create_dir(&prepared.files[1].temporary.value)?;
    let held = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or("pressure admission")?;
    let error = prepared
        .apply(&context)
        .err()
        .ok_or("stage collision was ignored")?;
    let NGError::ApChange(error) = error else {
        return Err("original failure tree missing".into());
    };
    let evidence = error.evidence().ok_or("failure not recorded")?;
    assert!(matches!(evidence.primary,NGError::ApFile(fault) if fault.stage==ApFileStage::Stage));
    assert!(!evidence.recovery_pending);
    for file in &prepared.files {
        assert_eq!(fs::read(&file.path.value)?, b"original");
    }
    assert!(prepared.files[1].temporary.value.is_dir());
    assert!(!prepared.files[0].temporary.value.exists());
    assert_eq!(original.used_bytes(), original.limit());
    drop(held);
    Ok(())
}

/// Original absence is real rollback state: newly published files must be removed, never retained.
#[test]
fn absent_original_backups_do_not_create_or_delete_files_during_restore(
) -> Result<(), Box<dyn std::error::Error>> {
    let original = ByteBudget::try_new(128 * 1024)?;
    let context = input(&original)?;
    let directory = tempfile::tempdir()?;
    let prepared = PreparedApConfig::render(
        &super::tests::test_ctx(),
        crate::request_input_fixture::output(&original)?,
        directory.path().to_str().ok_or("UTF8 path")?,
    )?;
    let mut applied = prepared.apply(&context)?;
    for file in &prepared.files {
        assert!(file.path.value.exists());
        assert!(!file.backup.value.exists());
    }
    assert!(applied.restore().complete());
    for file in &prepared.files {
        assert!(!file.path.value.exists());
        assert!(!file.backup.value.exists());
        assert!(!file.temporary.value.exists());
    }
    assert!(!prepared.intent.value.exists());
    Ok(())
}

/// Actual native publication failure is compensated with already admitted paths and error storage.
#[test]
fn first_published_file_is_really_restored_under_complete_quota_pressure(
) -> Result<(), Box<dyn std::error::Error>> {
    let original = ByteBudget::try_new(128 * 1024)?;
    let context = input(&original)?;
    let directory = tempfile::tempdir()?;
    let mut prepared = PreparedApConfig::render(
        &super::tests::test_ctx(),
        crate::request_input_fixture::output(&original)?,
        directory.path().to_str().ok_or("UTF8 path")?,
    )?;
    for file in &prepared.files {
        fs::write(&file.path.value, b"before")?;
    }
    prepared.fail_after_publish = Some(0);
    let held = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or("pressure admission")?;
    let Err(NGError::ApChange(error)) = prepared.apply(&context) else {
        return Err("partial publication did not preserve failure".into());
    };
    let evidence = error.evidence().ok_or("failure evidence absent")?;
    assert!(matches!(evidence.primary,NGError::ApFile(value) if value.stage==ApFileStage::Publish));
    assert!(evidence.restore.iter().all(Option::is_none));
    assert!(!evidence.recovery_pending);
    for file in &prepared.files {
        assert_eq!(fs::read(&file.path.value)?, b"before");
    }
    assert_eq!(original.used_bytes(), original.limit());
    drop(held);
    Ok(())
}

/// One independently replaced target cannot be overwritten by rollback; other originals recover.
#[test]
fn replaced_target_keeps_both_original_failure_and_each_recovery_outcome(
) -> Result<(), Box<dyn std::error::Error>> {
    let original = ByteBudget::try_new(128 * 1024)?;
    let context = input(&original)?;
    let directory = tempfile::tempdir()?;
    let prepared = PreparedApConfig::render(
        &super::tests::test_ctx(),
        crate::request_input_fixture::output(&original)?,
        directory.path().to_str().ok_or("UTF8 path")?,
    )?;
    for file in &prepared.files {
        fs::write(&file.path.value, b"original")?;
    }
    let applied = prepared.apply(&context)?;
    let foreign = directory.path().join("foreign");
    fs::write(&foreign, b"preserve foreign")?;
    fs::rename(&foreign, &prepared.files[0].path.value)?;
    let primary = NGError::Timeout(std::time::Duration::from_secs(1));
    let NGError::ApChange(error) = applied.fail(primary) else {
        return Err("primary tree lost".into());
    };
    let evidence = error.evidence().ok_or("failure absent")?;
    assert!(matches!(evidence.primary, NGError::Timeout(_)));
    assert!(
        evidence.restore[0].is_some()
            && evidence.restore[1].is_none()
            && evidence.restore[2].is_none()
    );
    assert!(evidence.recovery_pending);
    assert_eq!(
        fs::read(&prepared.files[0].path.value)?,
        b"preserve foreign"
    );
    assert_eq!(fs::read(&prepared.files[0].backup.value)?, b"original");
    assert_eq!(fs::read(&prepared.files[1].path.value)?, b"original");
    assert!(prepared.intent.value.exists());
    assert!(
        matches!(prepared.apply(&context),Err(NGError::ApFile(value)) if value.stage==ApFileStage::Pending)
    );
    assert!(
        matches!(current::CurrentApFiles::read(&context,directory.path().to_str().ok_or("UTF8 path")?),Err(NGError::ApFile(value)) if value.stage==ApFileStage::Pending)
    );
    Ok(())
}

/// Successful commit retires only unique transaction-owned files and keeps secret files private.
#[test]
fn prepared_native_file_body_writes_only_the_owned_temporary_fixture(
) -> Result<(), Box<dyn std::error::Error>> {
    let original = ByteBudget::try_new(128 * 1024)?;
    let context = input(&original)?;
    let directory = tempfile::tempdir()?;
    let prepared = PreparedApConfig::render(
        &super::tests::test_ctx(),
        crate::request_input_fixture::output(&original)?,
        directory.path().to_str().ok_or("UTF8 path")?,
    )?;
    prepared.apply(&context)?.commit()?;
    for file in &prepared.files {
        assert_eq!(fs::read(&file.path.value)?, content(file)?);
        assert_eq!(
            fs::metadata(&file.path.value)?.permissions().mode() & 0o777,
            0o600
        );
        assert!(!file.temporary.value.exists());
        assert!(!file.backup.value.exists());
    }
    assert!(!prepared.intent.value.exists());
    Ok(())
}

/// Original symlink identity survives failed publication without changing its referent.
#[test]
fn native_symlink_original_is_restored_as_the_same_symlink(
) -> Result<(), Box<dyn std::error::Error>> {
    let original = ByteBudget::try_new(128 * 1024)?;
    let context = input(&original)?;
    let directory = tempfile::tempdir()?;
    let prepared = PreparedApConfig::render(
        &super::tests::test_ctx(),
        crate::request_input_fixture::output(&original)?,
        directory.path().to_str().ok_or("UTF8 path")?,
    )?;
    let target = directory.path().join("referent");
    fs::write(&target, b"retain target")?;
    std::os::unix::fs::symlink(&target, &prepared.files[0].path.value)?;
    let inode = fs::symlink_metadata(&prepared.files[0].path.value)?.ino();
    let mut applied = prepared.apply(&context)?;
    assert!(applied.restore().complete());
    assert_eq!(
        fs::symlink_metadata(&prepared.files[0].path.value)?.ino(),
        inode
    );
    assert_eq!(fs::read_link(&prepared.files[0].path.value)?, target);
    assert_eq!(fs::read(&target)?, b"retain target");
    Ok(())
}

/// An abandoned file generation is explicitly fenced across another candidate/request.
#[test]
fn abandoned_native_owner_keeps_durable_intent_and_originals_without_replay(
) -> Result<(), Box<dyn std::error::Error>> {
    let original = ByteBudget::try_new(128 * 1024)?;
    let context = input(&original)?;
    let directory = tempfile::tempdir()?;
    let path = directory.path().to_str().ok_or("UTF8 path")?;
    let prepared = PreparedApConfig::render(
        &super::tests::test_ctx(),
        crate::request_input_fixture::output(&original)?,
        path,
    )?;
    for file in &prepared.files {
        fs::write(&file.path.value, b"original")?;
    }
    drop(prepared.apply(&context)?);
    assert!(prepared.intent.value.exists());
    let next = PreparedApConfig::render(
        &super::tests::test_ctx(),
        crate::request_input_fixture::output(&original)?,
        path,
    )?;
    assert!(
        matches!(next.apply(&context),Err(NGError::ApFile(value)) if value.stage==ApFileStage::Pending)
    );
    for file in &prepared.files {
        assert_eq!(fs::read(&file.backup.value)?, b"original");
    }
    Ok(())
}

/// Renderer argument/path behavior remains complete, while staging names are unique per owner.
#[test]
fn admitted_render_preserves_native_text_and_exact_path_join_semantics(
) -> Result<(), Box<dyn std::error::Error>> {
    let original = ByteBudget::try_new(128 * 1024)?;
    let output = crate::request_input_fixture::output(&original)?;
    let ctx = super::tests::test_ctx();
    for directory in ["", ".", "relative/path", "/tmp/example/"] {
        let prepared = PreparedApConfig::render(&ctx, output.clone(), directory)?;
        for (index, (file, name)) in prepared
            .files
            .iter()
            .zip([AP_ENV_FILE, HOSTAPD_CONF_FILE, DNSMASQ_AP_CONF_FILE])
            .enumerate()
        {
            assert_eq!(file.path.value, Path::new(directory).join(name));
            assert_eq!(file.temporary.value.parent(), Some(Path::new(directory)));
            assert!(file
                .temporary
                .value
                .file_name()
                .and_then(|value| value.to_str())
                .is_some_and(|value| value.starts_with(".ngg-ap-")
                    && value.ends_with(&format!("-{index}.new"))));
            assert_ne!(file.temporary.value, file.backup.value);
        }
        let mut expected = Vec::new();
        render_ap_env(&ctx, &mut expected)?;
        assert_eq!(content(&prepared.files[0])?, expected);
        expected.clear();
        render_hostapd_conf(&ctx, &mut expected)?;
        assert_eq!(content(&prepared.files[1])?, expected);
        expected.clear();
        render_dnsmasq_conf(&ctx, &mut expected)?;
        assert_eq!(content(&prepared.files[2])?, expected);
    }
    Ok(())
}

/// Zero and partial admission fail before directory creation and recover in the same domain.
#[test]
fn render_zero_and_partial_refusal_leave_no_files_or_unpublished_credit(
) -> Result<(), Box<dyn std::error::Error>> {
    let original = ByteBudget::try_new(128 * 1024)?;
    let output = crate::request_input_fixture::output(&original)?;
    let before = original.used_bytes();
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("not-created");
    let text = path.to_str().ok_or("UTF8 path")?;
    let ctx = super::tests::test_ctx();
    let prepared = PreparedApConfig::render(&ctx, output.clone(), text)?;
    let cost = original.used_bytes() - before;
    drop(prepared);
    assert_eq!(original.used_bytes(), before);
    for spare in [0, cost - 1] {
        let held = original
            .reserve(original.limit() - before - spare)
            .ok_or("pressure")?;
        let pressured = original.used_bytes();
        assert!(PreparedApConfig::render(&ctx, output.clone(), text)
            .is_err_and(|error| error.kind() == io::ErrorKind::OutOfMemory));
        assert_eq!(original.used_bytes(), pressured);
        assert!(!path.exists());
        drop(held);
    }
    drop(PreparedApConfig::render(&ctx, output.clone(), text)?);
    assert_eq!(original.used_bytes(), before);
    Ok(())
}

/// The old requestless native fixture still refuses before any real host work or directory write.
#[test]
fn missing_original_native_authority_refuses_before_directory_creation(
) -> Result<(), Box<dyn std::error::Error>> {
    let original = ByteBudget::try_new(128 * 1024)?;
    let context = input(&original)?;
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("must-not-exist");
    let prepared = PreparedApConfig::render(
        &super::tests::test_ctx(),
        crate::request_input_fixture::output(&original)?,
        path.to_str().ok_or("UTF8 path")?,
    )?;
    let result = prepared
        .write(context)
        .now_or_never()
        .ok_or("unregistered native work queued")?;
    assert!(matches!(
        result,
        Err(NGError::NetworkAdmission(
            ng_gateway_domain::error::network::NetworkAdmissionError::Unavailable(_)
        ))
    ));
    assert!(!path.exists());
    Ok(())
}

/// File restoration and service recovery preserve separate complete typed failures.
#[tokio::test]
async fn primary_service_error_and_reload_failure_keep_original_types(
) -> Result<(), Box<dyn std::error::Error>> {
    let original = ByteBudget::try_new(128 * 1024)?;
    let context = input(&original)?;
    let directory = tempfile::tempdir()?;
    let prepared = PreparedApConfig::render(
        &super::tests::test_ctx(),
        crate::request_input_fixture::output(&original)?,
        directory.path().to_str().ok_or("UTF8 path")?,
    )?;
    for file in &prepared.files {
        fs::write(&file.path.value, b"before")?;
    }
    let applied = prepared.apply(&context)?;
    let error = applied
        .fail_after(NGError::Timeout(std::time::Duration::from_secs(1)), async {
            Err(NGError::ServiceUnavailable)
        })
        .await;
    let NGError::ApChange(error) = error else {
        return Err("compound failure absent".into());
    };
    let evidence = error.evidence().ok_or("evidence absent")?;
    assert!(matches!(evidence.primary, NGError::Timeout(_)));
    assert!(matches!(evidence.reload, Some(NGError::ServiceUnavailable)));
    assert!(!evidence.recovery_pending);
    for file in &prepared.files {
        assert_eq!(fs::read(&file.path.value)?, b"before");
    }
    Ok(())
}

/// Revoked business authority cannot start a file effect and cannot revoke accepted restoration.
#[test]
fn cancellation_before_and_after_first_publication_never_leaves_partial_files(
) -> Result<(), Box<dyn std::error::Error>> {
    for after in [false, true] {
        let original = ByteBudget::try_new(256 * 1024)?;
        let (context, control) = crate::request_input_fixture::revocable_input(&original, || ())?;
        let directory = tempfile::tempdir()?;
        let owner = context.origin().output_owner()?;
        let mut prepared = PreparedApConfig::render(
            &super::tests::test_ctx(),
            owner,
            directory.path().to_str().ok_or("UTF8 path")?,
        )?;
        for file in &prepared.files {
            fs::write(&file.path.value, b"retain before")?;
        }
        if after {
            prepared.cancel_after_publish = Some((0, control));
        } else {
            control.cancel();
        }
        let held = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or("pressure admission")?;
        let error = prepared
            .apply(&context)
            .err()
            .ok_or("cancelled mutation was accepted")?;
        if after {
            let NGError::ApChange(error) = error else {
                return Err("primary cancellation tree lost".into());
            };
            let evidence = error.evidence().ok_or("evidence absent")?;
            assert!(matches!(
                evidence.primary,
                NGError::NetworkAdmission(
                    ng_gateway_domain::error::network::NetworkAdmissionError::Unavailable(_)
                )
            ));
            assert!(!evidence.recovery_pending);
        } else {
            assert!(matches!(
                error,
                NGError::NetworkAdmission(
                    ng_gateway_domain::error::network::NetworkAdmissionError::Unavailable(_)
                )
            ));
        }
        for file in &prepared.files {
            assert_eq!(fs::read(&file.path.value)?, b"retain before");
        }
        assert!(!prepared.intent.value.exists());
        drop(held);
    }
    Ok(())
}
