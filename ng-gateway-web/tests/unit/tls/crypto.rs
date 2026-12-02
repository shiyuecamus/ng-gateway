use super::*;
use ng_gateway_domain::settings::WebTls;
use ng_gateway_runtime::cancellation::Cancellation;
use std::{error::Error as StdError, time::Instant};
use tokio_util::sync::CancellationToken;

fn setup() -> std::result::Result<(tempfile::TempDir, ManagedTls, Context), Box<dyn StdError>> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().canonicalize()?.join("pki");
    let policy: WebTls = serde_json::from_value(
        serde_json::json!({"mode":"managed","store":path,"dns_names":["localhost"],"ip_addresses":["127.0.0.1"],"leaf_valid_seconds":120,"renew_before_seconds":60,"check_interval_ms":1000}),
    )?;
    policy.validate(5678)?;
    let WebTls::Managed(p) = policy else {
        return Err("expected managed policy".into());
    };
    let context = Context {
        deadline: Instant::now() + std::time::Duration::from_secs(30),
        cancel: Cancellation::from(CancellationToken::new()),
        process: Cancellation::from(CancellationToken::new()),
    };
    Ok((temp, p, context))
}
fn file_hash(
    path: impl AsRef<std::path::Path>,
) -> std::result::Result<[u8; 32], Box<dyn StdError>> {
    Ok(Sha256::digest(std::fs::read(path)?).into())
}

#[test]
fn managed_bootstrap_and_reload_keep_exact_committed_authority_and_leaf(
) -> std::result::Result<(), Box<dyn StdError>> {
    let (_temp, p, ctx) = setup()?;
    let (state, compiled) = ManagedState::open(&p, &ctx)?;
    let leaf = compiled.key.cert[0].as_ref().to_vec();
    let authority = file_hash(std::path::Path::new(&p.store).join("authority.record"))?;
    drop(state);
    let (_state, reloaded) = ManagedState::open(&p, &ctx)?;
    assert_eq!(reloaded.key.cert[0].as_ref(), leaf);
    assert_eq!(
        file_hash(std::path::Path::new(&p.store).join("authority.record"))?,
        authority
    );
    Ok(())
}

#[test]
fn renewal_changes_leaf_once_under_the_same_committed_authority(
) -> std::result::Result<(), Box<dyn StdError>> {
    let (_temp, p, ctx) = setup()?;
    let (mut state, old) = ManagedState::open(&p, &ctx)?;
    state.mark_published();
    let before = state.authority;
    state.expires = now()?;
    let (state, result) = state.renew(&p, &ctx);
    let renewed = result?.ok_or("renewal absent")?;
    assert_ne!(old.key.cert[0].as_ref(), renewed.key.cert[0].as_ref());
    assert_eq!(state.authority, before);
    assert_eq!(state.generation, 2);
    Ok(())
}

/// A renewed chain that cannot transfer to the retained identity must stay uncommitted.
#[test]
fn renewal_without_retained_certificate_capacity_keeps_the_committed_generation(
) -> std::result::Result<(), Box<dyn StdError>> {
    let (_temp, mut policy, context) = setup()?;
    let (mut state, _) = ManagedState::open(&policy, &context)?;
    state.mark_published();
    let current = state.current;
    let path = std::path::Path::new(&policy.store).join("identity.record");
    let committed = file_hash(&path)?;

    policy.dns_names.push("renewed.localhost".into());
    policy.work_limits.identity_bytes = 1;
    let (state, result) = state.renew(&policy, &context);
    assert!(matches!(result, Err(Error::IdentityCapacity)));
    assert_eq!(state.current, current);
    assert_eq!(state.generation, 1);
    assert_eq!(file_hash(path)?, committed);
    assert!(!std::path::Path::new(&policy.store)
        .join("identity.pending")
        .exists());
    Ok(())
}

#[test]
fn uncertain_leaf_commit_is_reconciled_without_issuing_another_key(
) -> std::result::Result<(), Box<dyn StdError>> {
    let (_temp, p, ctx) = setup()?;
    let (mut state, _) = ManagedState::open(&p, &ctx)?;
    state.mark_published();
    state.expires = now()?;
    state.store.fault = Some(super::super::store::Step::Published);
    let (mut state, result) = state.renew(&p, &ctx);
    assert!(matches!(result, Err(Error::CommitUncertain { .. })));
    let selected = file_hash(std::path::Path::new(&p.store).join("identity.record"))?;
    state.store.fault = None;
    let (mut state, result) = state.renew(&p, &ctx);
    assert!(result?.is_some());
    assert_eq!(state.generation, 2);
    state.mark_published();
    let (state, result) = state.renew(&p, &ctx);
    assert!(result?.is_none());
    assert_eq!(state.generation, 2);
    assert_eq!(
        file_hash(std::path::Path::new(&p.store).join("identity.record"))?,
        selected
    );
    Ok(())
}

#[test]
fn changed_name_policy_rotates_the_leaf_without_rekeying_the_authority(
) -> std::result::Result<(), Box<dyn StdError>> {
    let (_temp, mut p, ctx) = setup()?;
    let (state, old) = ManagedState::open(&p, &ctx)?;
    let authority = state.authority;
    drop(state);
    p.dns_names.push("gateway.local".into());
    let (state, new) = ManagedState::open(&p, &ctx)?;
    assert_eq!(state.authority, authority);
    assert_eq!(state.generation, 2);
    assert_ne!(old.key.cert[0].as_ref(), new.key.cert[0].as_ref());
    Ok(())
}

#[test]
fn corrupted_committed_authority_cannot_be_replaced_by_bootstrap_or_renewal(
) -> std::result::Result<(), Box<dyn StdError>> {
    let (_temp, p, ctx) = setup()?;
    let (state, _) = ManagedState::open(&p, &ctx)?;
    drop(state);
    let path = std::path::Path::new(&p.store).join("authority.record");
    let mut bytes = std::fs::read(&path)?;
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    std::fs::write(&path, &bytes)?;
    assert!(ManagedState::open(&p, &ctx).is_err());
    assert_eq!(std::fs::read(&path)?, bytes);
    Ok(())
}

#[test]
fn revoked_original_context_cannot_publish_a_renewal_or_rekey_material(
) -> std::result::Result<(), Box<dyn StdError>> {
    let (_temp, p, ctx) = setup()?;
    let (mut state, _) = ManagedState::open(&p, &ctx)?;
    state.mark_published();
    let path = std::path::Path::new(&p.store).join("identity.record");
    let before = file_hash(&path)?;
    state.expires = now()?;
    ctx.cancel.cancel();
    let (_state, result) = state.renew(&p, &ctx);
    assert!(matches!(result, Err(Error::Cancelled)));
    assert_eq!(file_hash(&path)?, before);
    Ok(())
}

#[test]
fn leaf_lifetime_is_capped_by_the_original_authority_without_repeated_renewal(
) -> std::result::Result<(), Box<dyn StdError>> {
    let (_temp, mut p, ctx) = setup()?;
    p.authority_valid_seconds = 40;
    p.leaf_valid_seconds = 10;
    p.renew_before_seconds = 4;
    WebTls::Managed(p.clone()).validate(5678)?;
    let (state, _) = ManagedState::open(&p, &ctx)?;
    let authority_id = state.authority;
    drop(state);
    p.authority_valid_seconds = 600;
    p.leaf_valid_seconds = 120;
    p.renew_before_seconds = 60;
    WebTls::Managed(p.clone()).validate(5678)?;
    let (mut state, compiled) = ManagedState::open(&p, &ctx)?;
    assert_eq!(state.authority, authority_id);
    state.mark_published();
    let (_, leaf) =
        parse_x509_certificate(compiled.key.cert[0].as_ref()).map_err(|_| "leaf parse")?;
    let (_, authority) =
        parse_x509_certificate(compiled.key.cert[1].as_ref()).map_err(|_| "authority parse")?;
    assert_eq!(leaf.validity().not_after, authority.validity().not_after);
    assert!(compiled.expires - now()? < p.renew_before_seconds as i64);
    let before = file_hash(std::path::Path::new(&p.store).join("identity.record"))?;
    let (state, result) = state.renew(&p, &ctx);
    assert!(result?.is_none());
    assert_eq!(state.generation, 2);
    drop(state);
    let (state, _) = ManagedState::open(&p, &ctx)?;
    assert_eq!(state.generation, 2);
    assert_eq!(
        file_hash(std::path::Path::new(&p.store).join("identity.record"))?,
        before
    );
    Ok(())
}

#[test]
fn missing_original_authority_never_creates_a_replacement_even_when_the_leaf_is_missing(
) -> std::result::Result<(), Box<dyn StdError>> {
    for delete_leaf in [false, true] {
        let (_temp, p, ctx) = setup()?;
        let (state, _) = ManagedState::open(&p, &ctx)?;
        drop(state);
        let path = std::path::Path::new(&p.store);
        let witness = std::fs::read(path.join("store.lock"))?;
        let original_leaf = std::fs::read(path.join("identity.record"))?;
        std::fs::remove_file(path.join("authority.record"))?;
        if delete_leaf {
            std::fs::remove_file(path.join("identity.record"))?;
        }
        assert!(ManagedState::open(&p, &ctx).is_err());
        assert!(!path.join("authority.record").exists());
        assert!(!path.join("authority.pending").exists());
        assert_eq!(std::fs::read(path.join("store.lock"))?, witness);
        if !delete_leaf {
            assert_eq!(std::fs::read(path.join("identity.record"))?, original_leaf);
        }
    }
    Ok(())
}
