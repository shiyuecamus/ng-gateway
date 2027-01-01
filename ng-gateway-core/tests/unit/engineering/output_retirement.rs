use super::{EngineeringService, PageReservation};
use crate::{auth::tests::Fixture, request_input_fixture};
use ng_gateway_domain::{
    authentication::AuthenticationAuthority,
    domain::resource_quota::QuotaAmount,
    error::{engineering::EngineeringError, NGResult},
    ports::engineering::{EngineeringBodyReservation, EngineeringOutput},
    settings::EngineeringSettings,
};
use ng_gateway_runtime::admission::{output::Buffer as OutputBuffer, ByteBudget};
use serde::{Serialize, Serializer};
use std::{
    error::Error as StdError,
    io::Write,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};
use tokio::{runtime::Handle, sync::Semaphore};

/// Actual response serialization retires DTOs before shrinking its logical page credit.
#[test]
fn page_encoding_retains_credits() -> NGResult<()> {
    #[derive(serde::Serialize)]
    struct Envelope<'a, T> {
        code: u16,
        message: &'static str,
        data: &'a T,
    }

    struct ObservedPage {
        /// Logical page credit must remain held through DTO destruction.
        pool: Arc<Semaphore>,
        /// Observe physical DTO retirement independently of native byte aliases.
        drops: Arc<AtomicUsize>,
    }
    impl Serialize for ObservedPage {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.serialize_str("semantic page")
        }
    }
    impl Drop for ObservedPage {
        fn drop(&mut self) {
            assert_eq!(self.pool.available_permits(), 0);
            self.drops.fetch_add(1, Ordering::AcqRel);
        }
    }
    let original = ByteBudget::try_new(64 * 1024 * 1024)?;
    let output = request_input_fixture::output(&original)?;
    let baseline = original.used_bytes();
    let total = PageReservation::pool_capacity(4096, 1)?;
    let pool = Arc::new(Semaphore::new(total));
    let drops = Arc::new(AtomicUsize::new(0));
    let page = EngineeringOutput::new(
        ObservedPage {
            pool: Arc::clone(&pool),
            drops: Arc::clone(&drops),
        },
        Box::new(PageReservation::new(&pool, 4096, "fixture page")?),
    );
    let bytes = output.clone().sync_scope(|| {
        let encoded = page.encode_json(&Envelope {
            code: 0,
            message: "success",
            data: &page.page,
        })?;
        page.into_body(encoded)
    })?;
    assert_eq!(
        bytes.as_ref(),
        br#"{"code":0,"message":"success","data":"semantic page"}"#
    );
    assert_eq!(drops.load(Ordering::Acquire), 1);
    let retained = original.used_bytes();
    assert!(retained > baseline);
    let alias = bytes.clone();
    drop(bytes);
    assert_eq!(original.used_bytes(), retained);
    assert!(PageReservation::new(&pool, 4096, "blocked page").is_err());
    drop(alias);
    assert_eq!(pool.available_permits(), total);
    assert_eq!(original.used_bytes(), baseline);
    drop(output);
    assert_eq!(original.used_bytes(), ByteBudget::control_bytes()?);
    Ok(())
}

#[test]
fn full_size_single_job_output_keeps_payload_credit_until_last_alias_and_recovers() -> NGResult<()>
{
    let payload = 1024;
    let total = PageReservation::pool_capacity(payload, 1)?;
    let pool = Arc::new(Semaphore::new(total));
    let reservation = PageReservation::new(&pool, payload, "fixture output")?;
    assert_eq!(reservation.capacity(), payload);
    assert_eq!(pool.available_permits(), 0);
    let original = ByteBudget::try_new(64 * 1024 * 1024)?;
    let output = request_input_fixture::output(&original)?;
    let mut bytes = OutputBuffer::new(output)?;
    Write::write_all(&mut bytes, &vec![7; payload])?;
    let body = Box::new(reservation).into_body(bytes)?;
    assert_eq!(body.len(), payload);
    let alias = body.clone();
    drop(body);
    assert_eq!(pool.available_permits(), 0);
    assert!(PageReservation::new(&pool, payload, "fixture output").is_err());
    drop(alias);
    assert_eq!(pool.available_permits(), total);
    drop(PageReservation::new(&pool, payload, "fixture output")?);
    assert_eq!(pool.available_permits(), total);
    Ok(())
}

/// Keep the observed page reservation through encoding and the last response alias.
#[tokio::test]
async fn original_page_pool_measures_live_encoded_aliases_and_exact_refusals(
) -> Result<(), Box<dyn StdError>> {
    let auth = Fixture::new().await?;
    let workspace = tempfile::tempdir()?;
    let settings = EngineeringSettings {
        asset_dir: workspace.path().join("assets"),
        max_jobs: 1,
        max_preview_page: 2,
        max_browse_bytes: 4096,
        ..EngineeringSettings::default()
    };
    let service = EngineeringService::new(
        settings,
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let first = service.quota_snapshot()?;
    assert_eq!(first.max_preview_page, QuotaAmount(2));
    assert_eq!(first.max_browse_bytes, QuotaAmount(4096));
    assert_eq!(first.page_output_bytes.used, QuotaAmount(0));

    let reservation = service.reserve_page()?;
    let held = service.quota_snapshot()?;
    assert_eq!(held.page_output_bytes.used, QuotaAmount(4096));
    assert_eq!(held.page_output_bytes.peak, QuotaAmount(4096));
    assert_eq!(held.page_output_bytes.available, QuotaAmount(0));
    assert!(matches!(
        service.reserve_page(),
        Err(EngineeringError::Capacity(
            "retained engineering page bytes"
        ))
    ));

    let original = ByteBudget::try_new(64 * 1024 * 1024)?;
    let output = request_input_fixture::output(&original)?;
    let mut encoded = OutputBuffer::new(output)?;
    Write::write_all(&mut encoded, b"page")?;
    let body = Box::new(reservation).into_body(encoded)?;
    let alias = body.clone();
    drop(body);
    let retained = service.quota_snapshot()?;
    assert_eq!(retained.page_output_bytes.used, QuotaAmount(4));
    assert_eq!(retained.page_output_bytes.available, QuotaAmount(4092));
    assert_eq!(retained.page_output_bytes.peak, QuotaAmount(4096));
    assert!(matches!(
        service.reserve_page(),
        Err(EngineeringError::Capacity(
            "retained engineering page bytes"
        ))
    ));
    drop(alias);
    let recovered = service.quota_snapshot()?;
    assert_eq!(recovered.page_output_bytes.used, QuotaAmount(0));
    assert_eq!(recovered.page_output_bytes.available, QuotaAmount(4096));
    assert_eq!(recovered.page_output_bytes.peak, QuotaAmount(4096));
    assert_eq!(recovered.refused_page_output_bytes, QuotaAmount(2));
    assert_eq!(recovered.refused_page_items, QuotaAmount(0));
    drop(service.reserve_page()?);
    service.shutdown().await?;
    auth.service.stop().await?;
    Ok(())
}

#[test]
fn output_pool_preserves_all_declared_full_payload_jobs_and_rejects_layout_overflow() -> NGResult<()>
{
    let payload = 512;
    let jobs = 3;
    let total = PageReservation::pool_capacity(payload, jobs)?;
    let pool = Arc::new(Semaphore::new(total));
    let original = ByteBudget::try_new(64 * 1024 * 1024)?;
    let output = request_input_fixture::output(&original)?;
    let mut bodies = Vec::new();
    for _ in 0..jobs {
        let mut bytes = OutputBuffer::new(output.clone())?;
        Write::write_all(&mut bytes, &vec![5; payload])?;
        bodies.push(
            Box::new(PageReservation::new(&pool, payload, "fixture outputs")?).into_body(bytes)?,
        );
    }
    assert_eq!(pool.available_permits(), 0);
    assert!(PageReservation::new(&pool, payload, "fixture outputs").is_err());
    drop(bodies);
    assert_eq!(pool.available_permits(), total);
    assert!(PageReservation::pool_capacity(usize::MAX, 1).is_err());
    assert!(PageReservation::pool_capacity(payload, usize::MAX).is_err());
    Ok(())
}
