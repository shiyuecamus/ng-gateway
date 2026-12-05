use super::{
    store::{Purpose, RecordId, Stamp, Step, Store},
    *,
};
use ::tempfile::TempDir;
use std::{
    env,
    error::Error as StdError,
    fs::{self, Permissions},
    io::Error as IoError,
    os::unix::fs::{symlink, PermissionsExt},
    path::{Path, PathBuf},
    process::{self, Command},
    result::Result as GenericResult,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

impl Store {
    pub(super) fn fail_at(&mut self, expected: Step) {
        self.checkpoint = Some(Box::new(move |observed| {
            if expected != observed {
                return Ok(());
            }
            Err(Error::Io(IoError::other(
                "injected private-store IO failure",
            )))
        }));
    }

    fn exit_at(&mut self, expected: Step) {
        self.checkpoint = Some(Box::new(move |observed| {
            if expected == observed {
                process::exit(77);
            }
            Ok(())
        }));
    }
}

fn context() -> Context {
    Context {
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: CancellationToken::new().into(),
        process: CancellationToken::new().into(),
    }
}
fn location() -> GenericResult<(TempDir, PathBuf), Box<dyn StdError>> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().canonicalize()?.join("pki");
    Ok((temp, path))
}
fn leaf(authority: RecordId, previous: RecordId, generation: u64) -> Stamp {
    Stamp {
        purpose: Purpose::Identity,
        generation,
        previous,
        authority,
        policy: RecordId([7; 32]),
    }
}
fn id(store: &Store, purpose: Purpose, ctx: &Context) -> Result<Option<RecordId>> {
    let mut out = vec![0; 8192];
    Ok(store
        .read_into(purpose, false, &mut out, ctx)?
        .map(|r| r.id))
}

#[test]
fn single_record_is_complete_and_committed_authority_is_never_replaced(
) -> GenericResult<(), Box<dyn StdError>> {
    let (_temp, path) = location()?;
    let ctx = context();
    let mut store = Store::open(&path, 4096, &ctx)?;
    let authority = store.publish(
        Stamp::authority(),
        b"original-authority-and-private-key",
        &ctx,
    )?;
    let before = fs::read(path.join("authority.record"))?;
    assert!(matches!(
        store.publish(Stamp::authority(), b"different-authority", &ctx),
        Err(Error::Conflict)
    ));
    assert_eq!(fs::read(path.join("authority.record"))?, before);
    let mut bytes = vec![0; 8192];
    let record = store
        .read_into(Purpose::Authority, false, &mut bytes, &ctx)?
        .ok_or("missing authority")?;
    assert_eq!(record.payload, b"original-authority-and-private-key");
    assert_eq!(record.id, authority);
    Ok(())
}

#[test]
fn leaf_transition_binds_actual_authority_policy_predecessor_and_generation(
) -> GenericResult<(), Box<dyn StdError>> {
    let (_temp, path) = location()?;
    let ctx = context();
    let mut store = Store::open(&path, 4096, &ctx)?;
    let authority = store.publish(Stamp::authority(), b"CA", &ctx)?;
    let first = store.publish(leaf(authority, RecordId::ZERO, 1), b"old-leaf-key", &ctx)?;
    for bad in [
        leaf(RecordId([9; 32]), first, 2),
        leaf(authority, RecordId::ZERO, 2),
        leaf(authority, first, 3),
    ] {
        assert!(matches!(
            store.publish(bad, b"not-admitted", &ctx),
            Err(Error::Conflict)
        ));
        assert_eq!(id(&store, Purpose::Identity, &ctx)?, Some(first));
    }
    let second = store.publish(leaf(authority, first, 2), b"new-leaf-key", &ctx)?;
    assert_ne!(first, second);
    assert!(matches!(
        store.publish(leaf(authority, first, 2), b"late-old-worker", &ctx),
        Err(Error::Conflict)
    ));
    assert_eq!(id(&store, Purpose::Identity, &ctx)?, Some(second));
    Ok(())
}

#[test]
fn failed_publication_preserves_old_or_reports_actual_uncertain_new_record(
) -> GenericResult<(), Box<dyn StdError>> {
    for step in [
        Step::Opened,
        Step::HeaderWritten,
        Step::PayloadWritten,
        Step::FileSynced,
        Step::Admitted,
        Step::Published,
        Step::DirectorySynced,
    ] {
        let (_temp, path) = location()?;
        let ctx = context();
        let mut store = Store::open(&path, 4096, &ctx)?;
        let authority = store.publish(Stamp::authority(), b"CA", &ctx)?;
        let first = store.publish(leaf(authority, RecordId::ZERO, 1), b"old", &ctx)?;
        store.fail_at(step);
        let result = store.publish(leaf(authority, first, 2), b"new", &ctx);
        assert!(result.is_err());
        drop(store);
        let mut recovered = Store::open(&path, 4096, &ctx)?;
        let current = id(&recovered, Purpose::Identity, &ctx)?.ok_or("missing current")?;
        if matches!(step, Step::Published | Step::DirectorySynced) {
            assert!(matches!(result,Err(Error::CommitUncertain{id,..})if id==current));
            assert_ne!(current, first);
        } else {
            assert_eq!(current, first);
        }
        let final_id = recovered.publish(leaf(authority, first, 2), b"new", &ctx)?;
        assert_eq!(id(&recovered, Purpose::Identity, &ctx)?, Some(final_id));
        assert_eq!(id(&recovered, Purpose::Authority, &ctx)?, Some(authority));
    }
    Ok(())
}

#[test]
fn complete_authority_draft_is_recovered_exactly_without_regeneration(
) -> GenericResult<(), Box<dyn StdError>> {
    let (_temp, path) = location()?;
    let ctx = context();
    let mut store = Store::open(&path, 4096, &ctx)?;
    store.fail_at(Step::FileSynced);
    assert!(store
        .publish(Stamp::authority(), b"one-original-authority", &ctx)
        .is_err());
    drop(store);
    let mut recovered = Store::open(&path, 4096, &ctx)?;
    let mut out = vec![0; 8192];
    let pending = recovered
        .read_into(Purpose::Authority, true, &mut out, &ctx)?
        .ok_or("missing draft")?;
    assert_eq!(pending.payload, b"one-original-authority");
    let expected = pending.id;
    assert!(recovered
        .publish(Stamp::authority(), b"replacement-authority", &ctx)
        .is_err());
    let actual = recovered.publish(pending.stamp, pending.payload, &ctx)?;
    assert_eq!(actual, expected);
    assert_eq!(id(&recovered, Purpose::Authority, &ctx)?, Some(expected));
    Ok(())
}

#[test]
fn interrupted_authority_link_commit_recovers_same_inode_and_identity(
) -> GenericResult<(), Box<dyn StdError>> {
    let (_temp, path) = location()?;
    let ctx = context();
    let mut store = Store::open(&path, 4096, &ctx)?;
    store.fail_at(Step::Published);
    let expected = match store.publish(Stamp::authority(), b"original", &ctx) {
        Err(Error::CommitUncertain { id, .. }) => id,
        _ => return Err("missing uncertain outcome".into()),
    };
    drop(store);
    let store = Store::open(&path, 4096, &ctx)?;
    assert_eq!(id(&store, Purpose::Authority, &ctx)?, Some(expected));
    assert!(!path.join("authority.pending").exists());
    Ok(())
}

#[test]
fn incomplete_owned_unpublished_draft_is_distinct_from_committed_identity(
) -> GenericResult<(), Box<dyn StdError>> {
    let (_temp, path) = location()?;
    let ctx = context();
    let mut store = Store::open(&path, 4096, &ctx)?;
    store.fail_at(Step::HeaderWritten);
    assert!(store
        .publish(Stamp::authority(), b"uncommitted", &ctx)
        .is_err());
    drop(store);
    let mut store = Store::open(&path, 4096, &ctx)?;
    assert!(!path.join("authority.pending").exists());
    assert!(id(&store, Purpose::Authority, &ctx)?.is_none());
    let published = store.publish(Stamp::authority(), b"initial-published", &ctx)?;
    assert_eq!(id(&store, Purpose::Authority, &ctx)?, Some(published));
    Ok(())
}

#[test]
fn original_cancellation_and_deadline_deny_new_io_without_creating_a_store(
) -> GenericResult<(), Box<dyn StdError>> {
    let (_temp, path) = location()?;
    let ctx = context();
    ctx.cancel.cancel();
    assert!(matches!(
        Store::open(&path, 4096, &ctx),
        Err(Error::Cancelled)
    ));
    assert!(!path.exists());
    let mut expired = context();
    expired.deadline = Instant::now();
    assert!(matches!(
        Store::open(&path, 4096, &expired),
        Err(Error::Deadline)
    ));
    assert!(!path.exists());
    Ok(())
}

#[test]
fn unsafe_modes_symlinks_unknown_entries_and_lock_replacement_fail_closed(
) -> GenericResult<(), Box<dyn StdError>> {
    for attack in ["mode", "symlink", "unknown", "lock"] {
        let (_temp, path) = location()?;
        let ctx = context();
        let mut store = Store::open(&path, 4096, &ctx)?;
        let authority = store.publish(Stamp::authority(), b"CA", &ctx)?;
        let before = fs::read(path.join("authority.record"))?;
        match attack {
            "mode" => {
                fs::set_permissions(path.join("authority.record"), Permissions::from_mode(0o644))?
            }
            "symlink" => {
                fs::remove_file(path.join("identity.record")).ok();
                symlink(path.join("authority.record"), path.join("identity.record"))?;
            }
            "unknown" => fs::write(path.join("foreign.key"), b"foreign-original")?,
            _ => {
                fs::rename(path.join("store.lock"), path.join("old.lock"))?;
                fs::write(path.join("store.lock"), b"")?;
            }
        }
        assert!(store
            .publish(leaf(authority, RecordId::ZERO, 1), b"leaf", &ctx)
            .is_err());
        assert_eq!(fs::read(path.join("authority.record"))?, before);
    }
    Ok(())
}

#[test]
fn directory_replacement_cannot_redirect_original_store_publication(
) -> GenericResult<(), Box<dyn StdError>> {
    let (_temp, path) = location()?;
    let ctx = context();
    let mut store = Store::open(&path, 4096, &ctx)?;
    let old = path.with_file_name("original");
    fs::rename(&path, &old)?;
    fs::create_dir(&path)?;
    fs::set_permissions(&path, Permissions::from_mode(0o700))?;
    assert!(store
        .publish(Stamp::authority(), b"must-not-publish", &ctx)
        .is_err());
    assert!(!path.join("authority.record").exists());
    assert!(!old.join("authority.record").exists());
    Ok(())
}

#[test]
fn corrupted_current_record_is_not_overwritten_or_returned_as_valid(
) -> GenericResult<(), Box<dyn StdError>> {
    let (_temp, path) = location()?;
    let ctx = context();
    let mut store = Store::open(&path, 4096, &ctx)?;
    store.publish(Stamp::authority(), b"original", &ctx)?;
    let mut bad = fs::read(path.join("authority.record"))?;
    let last = bad.len() - 1;
    bad[last] ^= 1;
    fs::write(path.join("authority.record"), &bad)?;
    let mut output = vec![0x55; 8192];
    assert!(store
        .read_into(Purpose::Authority, false, &mut output, &ctx)
        .is_err());
    assert!(output.iter().all(|b| *b == 0));
    assert!(store
        .publish(Stamp::authority(), b"new-authority", &ctx)
        .is_err());
    assert_eq!(fs::read(path.join("authority.record"))?, bad);
    Ok(())
}

#[test]
fn excess_payload_is_refused_without_mutation_and_valid_retry_recovers(
) -> GenericResult<(), Box<dyn StdError>> {
    let (_temp, path) = location()?;
    let ctx = context();
    let mut store = Store::open(&path, 16, &ctx)?;
    assert!(store.publish(Stamp::authority(), &[0; 17], &ctx).is_err());
    assert!(!path.join("authority.pending").exists());
    let expected = store.publish(Stamp::authority(), &[1; 16], &ctx)?;
    assert_eq!(id(&store, Purpose::Authority, &ctx)?, Some(expected));
    Ok(())
}

#[test]
fn second_actual_owner_is_denied_until_the_first_store_exits(
) -> GenericResult<(), Box<dyn StdError>> {
    let (_temp, path) = location()?;
    let ctx = context();
    let store = Store::open(&path, 4096, &ctx)?;
    assert!(matches!(Store::open(&path, 4096, &ctx), Err(Error::Busy)));
    drop(store);
    let _new = Store::open(&path, 4096, &ctx)?;
    Ok(())
}

#[test]
fn real_process_crashes_preserve_the_actual_committed_generation(
) -> GenericResult<(), Box<dyn StdError>> {
    for index in 0..7 {
        let (_temp, path) = location()?;
        let ctx = context();
        let mut store = Store::open(&path, 4096, &ctx)?;
        let authority = store.publish(Stamp::authority(), b"CA", &ctx)?;
        let first = store.publish(leaf(authority, RecordId::ZERO, 1), b"old", &ctx)?;
        drop(store);
        let output = Command::new(env::current_exe()?)
            .args([
                "tls::store_tests::crash_child_probe",
                "--exact",
                "--ignored",
                "--nocapture",
            ])
            .env("PKI_STORE_CRASH_PATH", &path)
            .env("PKI_STORE_CRASH_STEP", index.to_string())
            .output()?;
        assert_eq!(output.status.code(), Some(77));
        let mut store = Store::open(&path, 4096, &ctx)?;
        let current = id(&store, Purpose::Identity, &ctx)?.ok_or("current absent")?;
        if index < 5 {
            assert_eq!(current, first);
        } else {
            assert_ne!(current, first);
        }
        let latest = store.publish(leaf(authority, first, 2), b"new", &ctx)?;
        assert_eq!(id(&store, Purpose::Identity, &ctx)?, Some(latest));
        assert_eq!(id(&store, Purpose::Authority, &ctx)?, Some(authority));
    }
    Ok(())
}
#[test]
#[ignore = "Invoked by real process crash parent, which requires exit77"]
fn crash_child_probe() -> GenericResult<(), Box<dyn StdError>> {
    let path = env::var_os("PKI_STORE_CRASH_PATH").ok_or("explicit path")?;
    let index = env::var("PKI_STORE_CRASH_STEP")?.parse::<usize>()?;
    let ctx = context();
    let mut store = Store::open(Path::new(&path), 4096, &ctx)?;
    let authority = id(&store, Purpose::Authority, &ctx)?.ok_or("authority")?;
    let previous = id(&store, Purpose::Identity, &ctx)?.ok_or("previous")?;
    let steps = [
        Step::Opened,
        Step::HeaderWritten,
        Step::PayloadWritten,
        Step::FileSynced,
        Step::Admitted,
        Step::Published,
        Step::DirectorySynced,
    ];
    store.exit_at(*steps.get(index).ok_or("step")?);
    store.publish(leaf(authority, previous, 2), b"new", &ctx)?;
    Err("child did not crash at required stage".into())
}

#[test]
fn record_metadata_corruption_is_detected_with_the_original_payload_unchanged(
) -> GenericResult<(), Box<dyn StdError>> {
    for offset in [23, 24, 56, 88] {
        let (_temp, path) = location()?;
        let ctx = context();
        let mut store = Store::open(&path, 4096, &ctx)?;
        let authority = store.publish(Stamp::authority(), b"CA", &ctx)?;
        let first = store.publish(leaf(authority, RecordId::ZERO, 1), b"old", &ctx)?;
        store.publish(leaf(authority, first, 2), b"new", &ctx)?;
        let file = path.join("identity.record");
        let mut damaged = fs::read(&file)?;
        damaged[offset] ^= 1;
        fs::write(&file, &damaged)?;
        let mut destination = vec![0x77; 8192];
        assert!(store
            .read_into(Purpose::Identity, false, &mut destination, &ctx)
            .is_err());
        assert!(destination.iter().all(|byte| *byte == 0));
        assert!(store
            .publish(
                leaf(authority, first, 3),
                b"must-not-replace-corruption",
                &ctx
            )
            .is_err());
        assert_eq!(fs::read(&file)?, damaged);
    }
    Ok(())
}

#[test]
fn external_hard_links_are_rejected_without_deleting_the_original_material(
) -> GenericResult<(), Box<dyn StdError>> {
    for target in ["authority.record", "identity.record", "identity.pending"] {
        let (_temp, path) = location()?;
        let ctx = context();
        let mut store = Store::open(&path, 4096, &ctx)?;
        let authority = store.publish(Stamp::authority(), b"CA", &ctx)?;
        let previous = store.publish(leaf(authority, RecordId::ZERO, 1), b"old", &ctx)?;
        let file = path.join(target);
        if target == "identity.pending" {
            let current = fs::read(path.join("identity.record"))?;
            fs::write(&file, &current)?;
            fs::set_permissions(&file, Permissions::from_mode(0o600))?;
        }
        let original = fs::read(&file)?;
        let alias = path.with_file_name("external-alias");
        fs::hard_link(&file, &alias)?;
        assert!(store
            .publish(leaf(authority, previous, 2), b"new", &ctx)
            .is_err());
        assert_eq!(fs::read(&file)?, original);
        assert_eq!(fs::read(&alias)?, original);
    }
    Ok(())
}

#[test]
fn retained_owner_marker_rejects_replacement_and_mutation() -> GenericResult<(), Box<dyn StdError>>
{
    for replace in [false, true] {
        let (_temp, path) = location()?;
        let ctx = context();
        let mut store = Store::open(&path, 4096, &ctx)?;
        let owner = path.join("OWNER");
        let original = fs::read(&owner)?;
        if replace {
            fs::remove_file(&owner)?;
            fs::write(&owner, &original)?;
            fs::set_permissions(&owner, Permissions::from_mode(0o600))?;
        } else {
            fs::write(&owner, b"changed-owner")?;
        }
        let before = fs::read(&owner)?;
        assert!(store
            .publish(Stamp::authority(), b"not-admitted", &ctx)
            .is_err());
        assert!(!path.join("authority.record").exists());
        assert_eq!(fs::read(&owner)?, before);
    }
    Ok(())
}

#[test]
fn overflowing_store_extent_is_rejected_before_any_filesystem_mutation(
) -> GenericResult<(), Box<dyn StdError>> {
    let (_temp, path) = location()?;
    assert!(Store::open(&path, usize::MAX, &context()).is_err());
    assert!(!path.exists());
    Ok(())
}

#[test]
fn every_partial_witness_prefix_recovers_only_the_exact_complete_authority(
) -> GenericResult<(), Box<dyn StdError>> {
    let witness_size = b"NG-WEB-PKI-AUTHORITY-1\n".len() + 32;
    for length in 1..=witness_size {
        let (_temp, path) = location()?;
        let ctx = context();
        let mut store = Store::open(&path, 4096, &ctx)?;
        store.fail_at(Step::Admitted);
        assert!(store
            .publish(Stamp::authority(), b"original-complete-authority", &ctx)
            .is_err());
        let witness = fs::read(path.join("store.lock"))?;
        let original = fs::read(path.join("authority.pending"))?;
        assert_eq!(witness.len(), witness_size);
        drop(store);
        fs::write(path.join("store.lock"), &witness[..length])?;
        let mut store = Store::open(&path, 4096, &ctx)?;
        let mut output = vec![0; 8192];
        let pending = store
            .read_into(Purpose::Authority, true, &mut output, &ctx)?
            .ok_or("pending")?;
        let expected = pending.id;
        assert_eq!(pending.payload, b"original-complete-authority");
        assert_eq!(fs::read(path.join("store.lock"))?, witness);
        assert!(store
            .publish(Stamp::authority(), b"different-authority", &ctx)
            .is_err());
        assert_eq!(fs::read(path.join("authority.pending"))?, original);
        assert_eq!(
            store.publish(pending.stamp, pending.payload, &ctx)?,
            expected
        );
        assert_eq!(fs::read(path.join("authority.record"))?, original);
    }
    Ok(())
}

#[test]
fn orphan_mismatched_and_missing_authority_witnesses_fail_without_replacement(
) -> GenericResult<(), Box<dyn StdError>> {
    for case in ["orphan", "mismatch", "empty"] {
        let (_temp, path) = location()?;
        let ctx = context();
        let mut store = Store::open(&path, 4096, &ctx)?;
        store.publish(Stamp::authority(), b"original", &ctx)?;
        drop(store);
        let mut witness = fs::read(path.join("store.lock"))?;
        match case {
            "orphan" => {
                fs::remove_file(path.join("authority.record"))?;
                witness.truncate(1);
            }
            "mismatch" => {
                let last = witness.len() - 1;
                witness[last] ^= 1;
            }
            _ => witness.clear(),
        }
        fs::write(path.join("store.lock"), &witness)?;
        assert!(Store::open(&path, 4096, &ctx).is_err());
        assert_eq!(fs::read(path.join("store.lock"))?, witness);
        assert!(!path.join("authority.pending").exists());
    }
    Ok(())
}

#[test]
fn actual_second_process_is_denied_until_the_original_file_owner_retires(
) -> GenericResult<(), Box<dyn StdError>> {
    let (_temp, path) = location()?;
    let ctx = context();
    let mut store = Store::open(&path, 4096, &ctx)?;
    store.publish(Stamp::authority(), b"original", &ctx)?;
    let original = fs::read(path.join("authority.record"))?;
    let mut owner = Some(store);
    for busy in [true, false] {
        if !busy {
            drop(owner.take());
        }
        let output = Command::new(env::current_exe()?)
            .args([
                "tls::store_tests::ownership_child_probe",
                "--exact",
                "--ignored",
                "--nocapture",
            ])
            .env("PKI_STORE_OWNERSHIP_PATH", &path)
            .env("PKI_STORE_EXPECT_BUSY", if busy { "true" } else { "false" })
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read(path.join("authority.record"))?, original);
    }
    Ok(())
}

#[test]
#[ignore = "Invoked by actual cross-process ownership parent"]
fn ownership_child_probe() -> GenericResult<(), Box<dyn StdError>> {
    let path = env::var_os("PKI_STORE_OWNERSHIP_PATH").ok_or("path")?;
    let busy = env::var("PKI_STORE_EXPECT_BUSY")? == "true";
    let ctx = context();
    let result = Store::open(Path::new(&path), 4096, &ctx);
    if busy {
        assert!(matches!(result, Err(Error::Busy)));
    } else {
        let store = result?;
        assert!(id(&store, Purpose::Authority, &ctx)?.is_some());
    }
    Ok(())
}

#[test]
fn actual_authority_process_crashes_recover_original_draft_and_witness(
) -> GenericResult<(), Box<dyn StdError>> {
    for index in 0..9 {
        let (_temp, path) = location()?;
        let ctx = context();
        drop(Store::open(&path, 4096, &ctx)?);
        let output = Command::new(env::current_exe()?)
            .args([
                "tls::store_tests::authority_crash_child_probe",
                "--exact",
                "--ignored",
                "--nocapture",
            ])
            .env("PKI_STORE_AUTHORITY_CRASH_PATH", &path)
            .env("PKI_STORE_CRASH_STEP", index.to_string())
            .output()?;
        assert_eq!(
            output.status.code(),
            Some(77),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut store = Store::open(&path, 4096, &ctx)?;
        let published = store.publish(Stamp::authority(), b"one-original-authority", &ctx)?;
        assert_eq!(id(&store, Purpose::Authority, &ctx)?, Some(published));
        let mut output = vec![0; 8192];
        let record = store
            .read_into(Purpose::Authority, false, &mut output, &ctx)?
            .ok_or("authority")?;
        assert_eq!(record.payload, b"one-original-authority");
        assert!(!path.join("authority.pending").exists());
    }
    Ok(())
}

#[test]
#[ignore = "Invoked by actual authority crash parent, which requires exit77"]
fn authority_crash_child_probe() -> GenericResult<(), Box<dyn StdError>> {
    let path = env::var_os("PKI_STORE_AUTHORITY_CRASH_PATH").ok_or("path")?;
    let index = env::var("PKI_STORE_CRASH_STEP")?.parse::<usize>()?;
    let ctx = context();
    let mut store = Store::open(Path::new(&path), 4096, &ctx)?;
    let steps = [
        Step::Opened,
        Step::HeaderWritten,
        Step::PayloadWritten,
        Step::FileSynced,
        Step::WitnessWritten,
        Step::WitnessSynced,
        Step::Admitted,
        Step::Published,
        Step::DirectorySynced,
    ];
    store.exit_at(*steps.get(index).ok_or("step")?);
    store.publish(Stamp::authority(), b"one-original-authority", &ctx)?;
    Err("child did not crash at required stage".into())
}
