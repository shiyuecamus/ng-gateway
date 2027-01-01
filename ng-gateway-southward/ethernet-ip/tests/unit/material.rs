use super::*;
use crate::{
    connector::EthernetIpConnector, pool::EipSessionPool, test_support::fixture::connected,
};
use ::anyhow::Result as AnyhowResult;
use ng_gateway_sdk::{
    admission::ByteBudget as SdkBudget,
    engineering,
    installation::InstallationRoot,
    revocation,
    southward::{
        model::ConnectionPolicy,
        types::{CollectionType, ReportType, Status},
    },
    supervision::protocol::Connector,
};
use rust_ethernet_ip::client::MessagingMode;
use std::{
    env,
    time::{Duration, Instant},
};
use tokio::{io::AsyncReadExt, sync::Semaphore, time};
use tokio_util::sync::CancellationToken;

fn channel(pool_size: u8) -> AnyhowResult<EthernetIpChannel> {
    Ok(EthernetIpChannel {
        id: 1,
        name: "host catalog quota".into(),
        driver_id: 1,
        collection_type: CollectionType::Collection,
        report_type: ReportType::Always,
        period: Some(1000),
        status: Status::Enabled,
        connection_policy: ConnectionPolicy::default(),
        config: serde_json::from_value(
            serde_json::json!({"host":"127.0.0.1","poolSize":pool_size,
            "controllerProfile":"logix5000","controllerIdentity":{"vendorId":1,"deviceType":14,"productCode":4660,"revisionMajor":32,"revisionMinor":2,"serialNumber":1985229328}}),
        )?,
    })
}

fn admitted(channel: &EthernetIpChannel, budget: &Arc<Semaphore>) -> AnyhowResult<Prepared> {
    let bytes = channel.config.catalog_capacity_bytes()?;
    let permit = Arc::clone(budget).try_acquire_many_owned(u32::try_from(bytes)?)?;
    let resources: Arc<dyn Resources> = Arc::new(CatalogCapacity::new(channel)?);
    Ok(Prepared::new(resources, Arc::new(permit)))
}

#[tokio::test]
async fn actual_host_quota_survives_close_until_the_last_slot_retires() -> AnyhowResult<()> {
    let channel = channel(1)?;
    let bytes = channel.config.catalog_capacity_bytes()?;
    let budget = Arc::new(Semaphore::new(bytes));
    let prepared = admitted(&channel, &budget)?;
    let policy = CatalogCapacity::check(&prepared, &channel)?;
    assert!(Arc::clone(&budget).try_acquire_owned().is_err());
    let capacity = CatalogCapacity::claim(&prepared, &channel)?;
    assert!(matches!(
        CatalogCapacity::claim(&prepared, &channel),
        Err(DriverError::ResourceExhausted { .. })
    ));
    let (client, mut peer) = connected(MessagingMode::UnconnectedSend).await?;
    let pool = Arc::new(EipSessionPool::new(
        vec![client],
        CancellationToken::new(),
        capacity,
    )?);
    let slot = pool.pick()?;
    let locked = slot.client.lock().await;
    let mut closing = Box::pin(pool.close());
    assert!(time::timeout(Duration::from_millis(20), &mut closing)
        .await
        .is_err());
    assert!(policy.active_pool.load(Ordering::Acquire));
    drop(locked);
    closing.await;
    let mut byte = [0];
    assert_eq!(
        time::timeout(Duration::from_secs(1), peer.read(&mut byte)).await??,
        0
    );
    drop(prepared);
    drop(pool);
    assert_eq!(
        budget.available_permits(),
        0,
        "an escaped slot must retain host admission"
    );
    assert!(policy.active_pool.load(Ordering::Acquire));
    drop(slot);
    assert_eq!(budget.available_permits(), bytes);
    assert!(!policy.active_pool.load(Ordering::Acquire));
    let readmitted = admitted(&channel, &budget)?;
    assert!(CatalogCapacity::claim(&readmitted, &channel).is_ok());
    Ok(())
}

#[tokio::test]
async fn compilation_binds_capacity_policy_without_network_or_business_identity() -> AnyhowResult<()>
{
    let original = channel(2)?;
    let bytes = <EthernetIpConnector as Connector>::preparation_bytes(&original)?;
    let budget = Arc::new(Semaphore::new(bytes));
    let prepared = admitted(&original, &budget)?;
    let mut same = original.clone();
    same.id = 99;
    same.name = "another disposable name".into();
    assert!(prepared.resources().accepts(&same));
    for field in 0..5 {
        let mut changed = original.clone();
        match field {
            0 => changed.config.max_metadata_bytes += 1,
            1 => changed.config.pool_size = 1,
            2 => changed.config.controller_identity.serial_number ^= 1,
            3 => changed.config.host = "another.invalid".into(),
            _ => changed.config.max_response_bytes -= 1,
        }
        assert!(!prepared.resources().accepts(&changed));
        assert!(CatalogCapacity::check(&prepared, &changed).is_err());
    }
    let expired = Context {
        installation_root: InstallationRoot::new(
            &env::current_dir()?,
            &SdkBudget::try_new(65536)?,
        )?,
        channel: Arc::new(original),
        originals: Arc::new(engineering::Unavailable),
        revocations: Arc::new(revocation::Unavailable),
        deadline: Instant::now() - Duration::from_secs(1),
        cancel: CancellationToken::new(),
    };
    assert!(prepared.resources().verify(expired).await.is_err());
    Ok(())
}

#[test]
fn a_slot_count_cannot_expand_the_admitted_pool() -> AnyhowResult<()> {
    let channel = channel(2)?;
    let bytes = channel.config.catalog_capacity_bytes()?;
    let budget = Arc::new(Semaphore::new(bytes));
    let prepared = admitted(&channel, &budget)?;
    let permit = CatalogCapacity::claim(&prepared, &channel)?;
    assert!(permit.check_count(2).is_ok());
    assert!(permit.check_count(1).is_err());
    assert!(permit.check_count(3).is_err());
    drop(permit);
    assert!(CatalogCapacity::claim(&prepared, &channel).is_ok());
    let mut overflow = channel;
    for bytes in [usize::MAX / 2 + 1, usize::MAX] {
        overflow.config.max_metadata_bytes = bytes;
        assert!(overflow.config.catalog_capacity_bytes().is_err());
    }
    Ok(())
}

#[test]
fn channel_generations_share_one_host_byte_limit_before_compilation() -> AnyhowResult<()> {
    let first = channel(1)?;
    let mut next = channel(2)?;
    next.id = 2;
    let first_bytes = first.config.catalog_capacity_bytes()?;
    let next_bytes = next.config.catalog_capacity_bytes()?;
    let budget = Arc::new(Semaphore::new(first_bytes + next_bytes - 1));
    let first_owner = admitted(&first, &budget)?;
    assert!(admitted(&next, &budget).is_err());
    assert_eq!(budget.available_permits(), next_bytes - 1);
    drop(first_owner);
    let next_owner = admitted(&next, &budget)?;
    assert_eq!(budget.available_permits(), first_bytes - 1);
    drop(next_owner);
    assert_eq!(budget.available_permits(), first_bytes + next_bytes - 1);
    Ok(())
}

/// A full cached/model allowance can coexist with its old buffer during resize.
/// The host must refuse that possible peak before a driver can create a native pool.
#[test]
fn catalog_resize_peak_is_reserved_before_any_native_pool() -> AnyhowResult<()> {
    let channel = channel(1)?;
    let peak = channel
        .config
        .max_metadata_bytes
        .checked_mul(2)
        .ok_or_else(|| anyhow::anyhow!("metadata peak overflow"))?;
    let budget = Arc::new(Semaphore::new(peak - 1));
    assert!(
        admitted(&channel, &budget).is_err(),
        "catalog host admission omitted the old/new model-buffer resize peak"
    );
    assert_eq!(budget.available_permits(), peak - 1);

    let bytes = channel.config.catalog_capacity_bytes()?;
    budget.add_permits(bytes - (peak - 1));
    let prepared = admitted(&channel, &budget)?;
    let owner = CatalogCapacity::claim(&prepared, &channel)?;
    drop(prepared);
    assert_eq!(budget.available_permits(), 0);
    drop(owner);
    assert_eq!(budget.available_permits(), bytes);
    Ok(())
}
