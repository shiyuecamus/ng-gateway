use super::*;
use crate::tls::{
    crypto::{Compiled, ManagedState},
    store::Store,
};
use ::tempfile::TempDir;
use ng_gateway_domain::domain::resource_quota::web_tls::WebTlsQuotaPolicy;
use ng_gateway_runtime::execution::ProcessMemory;
use std::{
    error::Error as StdError,
    panic as std_panic,
    path::Path,
    result::Result as GenericResult,
    sync::{
        atomic::{AtomicBool, Ordering},
        Condvar,
    },
    thread,
};
use tokio::{task, time};
use tokio_util::sync::CancellationToken;

#[path = "native_peer/mod.rs"]
mod native_peer;

/// Evidence from a completed renewal before the TLS owner processes the result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RenewalOutcome {
    Candidate,
    Unchanged,
    Invalid(&'static str),
    Failed,
}

impl From<&Result<Option<Compiled>>> for RenewalOutcome {
    fn from(result: &Result<Option<Compiled>>) -> Self {
        match result {
            Ok(Some(_)) => Self::Candidate,
            Ok(None) => Self::Unchanged,
            Err(Error::Invalid(reason)) => Self::Invalid(reason),
            Err(_) => Self::Failed,
        }
    }
}

pub(super) struct NativeGate {
    entered: AtomicBool,
    open: StdMutex<bool>,
    changed: Condvar,
}
impl NativeGate {
    pub(super) fn wait(&self) -> Result<()> {
        self.entered.store(true, Ordering::Release);
        let mut open = self
            .open
            .lock()
            .map_err(|_| Error::Invalid("test native gate"))?;
        while !*open {
            open = self
                .changed
                .wait(open)
                .map_err(|_| Error::Invalid("test native gate"))?;
        }
        Ok(())
    }
    fn release(&self) -> Result<()> {
        *self
            .open
            .lock()
            .map_err(|_| Error::Invalid("test native gate"))? = true;
        self.changed.notify_all();
        Ok(())
    }
}
fn attach_native_gate(control: &Control, gate: &Arc<NativeGate>) -> Result<()> {
    let gate = Arc::clone(gate);
    control
        .before_native
        .set(Arc::new(move || gate.wait()))
        .map_err(|_| Error::Invalid("TLS native checkpoint already attached"))
}

/// Release an artificial native hold even when a fixture assertion unwinds.
struct NativeGateRelease<'a>(&'a NativeGate);

impl Drop for NativeGateRelease<'_> {
    fn drop(&mut self) {
        let mut open = match self.0.open.lock() {
            Ok(open) => open,
            Err(poisoned) => poisoned.into_inner(),
        };
        *open = true;
        self.0.changed.notify_all();
    }
}

/// Fixture unwind must retire the actual blocked worker before runtime teardown.
#[test]
fn native_gate_unwind_releases_the_actual_blocked_worker() -> GenericResult<(), Box<dyn StdError>> {
    let gate = Arc::new(NativeGate {
        entered: AtomicBool::new(false),
        open: StdMutex::new(false),
        changed: Condvar::new(),
    });
    let child_gate = Arc::clone(&gate);
    let worker = thread::spawn(move || child_gate.wait());
    let entered_deadline = Instant::now() + Duration::from_secs(5);
    while !gate.entered.load(Ordering::Acquire) && Instant::now() < entered_deadline {
        thread::sleep(Duration::from_millis(1));
    }
    let entered = gate.entered.load(Ordering::Acquire);
    let unwound = std_panic::catch_unwind(|| {
        let _release = NativeGateRelease(&gate);
        panic!("intentional fixture assertion unwind");
    });
    let retired_deadline = Instant::now() + Duration::from_secs(5);
    while !worker.is_finished() && Instant::now() < retired_deadline {
        thread::sleep(Duration::from_millis(1));
    }
    let retired_after_unwind = worker.is_finished();
    // Explicit fallback keeps a broken guard regression bounded before joining.
    gate.release()?;
    worker
        .join()
        .map_err(|_| "native fixture worker panicked")??;
    assert!(entered, "actual worker never reached its native hold");
    assert!(unwound.is_err());
    assert!(
        retired_after_unwind,
        "fixture unwind stranded the actual worker"
    );
    Ok(())
}

fn setup() -> GenericResult<(TempDir, WebTls, StartupContext), Box<dyn StdError>> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().canonicalize()?.join("pki");
    let p: WebTls = serde_json::from_value(
        serde_json::json!({"mode":"managed","store":path,"dns_names":["localhost"],"ip_addresses":["127.0.0.1"]}),
    )?;
    p.validate(5678)?;
    let startup = StartupContext {
        deadline: Instant::now() + Duration::from_secs(30),
        cancellation: Cancellation::from(CancellationToken::new()),
    };
    Ok((temp, p, startup))
}

#[tokio::test]
async fn actual_preparation_retains_the_store_lock_until_real_retirement(
) -> GenericResult<(), Box<dyn StdError>> {
    let (_temp, p, startup) = setup()?;
    let owner = TlsOwner::new(
        &p,
        &startup,
        &ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?,
    )?
    .ok_or("missing owner")?;
    let config = owner.prepare().await?;
    let WebTls::Managed(policy) = &p else {
        return Err("managed".into());
    };
    let ctx = owner.control.context(startup.deadline);
    assert!(matches!(
        Store::open(
            Path::new(&policy.store),
            policy.pem_limits.max_encoded_bytes,
            &ctx
        ),
        Err(Error::Busy)
    ));
    owner.stop().await?;
    assert!(!startup.cancellation.is_cancelled());
    let live = Context {
        deadline: startup.deadline,
        cancel: Cancellation::from(CancellationToken::new()),
        process: startup.cancellation.clone(),
    };
    let _reopened = Store::open(
        Path::new(&policy.store),
        policy.pem_limits.max_encoded_bytes,
        &live,
    )?;
    drop(config);
    Ok(())
}

#[tokio::test]
async fn lost_prepare_and_stop_waiters_do_not_release_the_actual_blocking_work(
) -> GenericResult<(), Box<dyn StdError>> {
    let (_temp, p, startup) = setup()?;
    let owner = Arc::new(
        TlsOwner::new(
            &p,
            &startup,
            &ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?,
        )?
        .ok_or("owner")?,
    );
    let gate = Arc::new(NativeGate {
        entered: AtomicBool::new(false),
        open: StdMutex::new(false),
        changed: Condvar::new(),
    });
    let _release = NativeGateRelease(&gate);
    attach_native_gate(&owner.control, &gate)?;
    let waiter = Arc::clone(&owner);
    let waiter = tokio::spawn(async move { waiter.prepare().await });
    time::timeout(Duration::from_secs(5), async {
        while !gate.entered.load(Ordering::Acquire) {
            task::yield_now().await;
        }
    })
    .await?;
    waiter.abort();
    let _cancelled = waiter.await;
    assert!(owner.control.work.used_bytes() >= owner.control.work_limits.max_work_bytes);
    assert_eq!(
        owner.control.retained.used_bytes(),
        owner.control.work_limits.identity_bytes
            + ByteBudget::category_control_bytes().expect("category layout")
    );
    assert!(time::timeout(Duration::from_millis(10), owner.stop())
        .await
        .is_err());
    assert_eq!(
        owner.control.retained.used_bytes(),
        owner.control.work_limits.identity_bytes
            + ByteBudget::category_control_bytes().expect("category layout")
    );
    gate.release()?;
    let first = owner
        .stop()
        .await
        .expect_err("initial cancellation must remain a failure");
    let repeated = owner
        .stop()
        .await
        .expect_err("repeated wait must not become green");
    assert_eq!(first.to_string(), repeated.to_string());
    assert_eq!(
        owner.control.retained.used_bytes(),
        ByteBudget::category_control_bytes().expect("category layout")
    );
    assert!(!startup.cancellation.is_cancelled());
    Ok(())
}

#[tokio::test]
async fn last_server_configuration_owner_keeps_the_original_retained_credit(
) -> GenericResult<(), Box<dyn StdError>> {
    let (_temp, p, startup) = setup()?;
    let owner = TlsOwner::new(
        &p,
        &startup,
        &ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?,
    )?
    .ok_or("owner")?;
    let config = owner.prepare().await?;
    let observation = owner.quota_source();
    let policy = WebTlsQuotaPolicy::from(&p);
    let sample = observation.sample_tls().ok_or("published TLS quotas")?;
    assert!(sample.has_policy(&policy));
    assert!(sample.pem.accepting && sample.work.accepting);
    assert_eq!(sample.pem.footprint.certificates.0, 2);
    assert!(sample.pem.footprint.fits(policy.pem));
    assert_eq!(sample.pem.owner_id, sample.work.owner_id);
    let budget = owner.control.retained.clone();
    let charged = budget.used_bytes();
    assert_eq!(sample.work.retained_backing.used.0, charged as u64);
    assert!(charged > ByteBudget::category_control_bytes().expect("category layout"));
    owner.stop().await?;
    drop(owner);
    assert!(
        !observation
            .sample_tls()
            .ok_or("retired TLS observation")?
            .work
            .accepting
    );
    assert_eq!(budget.used_bytes(), charged);
    drop(config);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::category_control_bytes().expect("category layout")
    );
    Ok(())
}

#[test]
fn last_real_native_signer_holds_identity_and_signer_credit_after_key_retirement(
) -> GenericResult<(), Box<dyn StdError>> {
    let (_temp, p, startup) = setup()?;
    let WebTls::Managed(mut policy) = p else {
        return Err("managed".into());
    };
    policy.work_limits.signer_bytes = 4096;
    let stop = Cancellation::from(CancellationToken::new());
    let context = Context {
        deadline: startup.deadline,
        cancel: stop.clone(),
        process: startup.cancellation.clone(),
    };
    let root81 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root81.checked_add(8192 + 4096).expect("test quota total"))
        .expect("test budget admission");
    let lease = budget.reserve(8192).ok_or("identity admission")?;
    let (_state, compiled) = ManagedState::open(&policy, &context)?;
    let counter_charge = shared_bytes::<TlsCounters>()?;
    let counter_budget = ByteBudget::try_new(root81 + counter_charge)?;
    let counters = Arc::new(TlsCounters::new(
        counter_budget
            .reserve(counter_charge)
            .ok_or("observation charge")?,
    ));
    let active = Active::new(
        compiled,
        lease,
        stop.clone(),
        startup.cancellation.clone(),
        counters,
    );
    let key = Arc::clone(&active.key);
    let signer = key
        .key
        .choose_scheme(&[SignatureScheme::ECDSA_NISTP256_SHA256])
        .ok_or("native signer")?;
    assert_eq!(budget.used_bytes(), 12288 + root81);
    assert!(key
        .key
        .choose_scheme(&[SignatureScheme::ECDSA_NISTP256_SHA256])
        .is_none());
    assert!(!signer.sign(b"original-signing-operation")?.is_empty());
    drop(active);
    drop(key);
    assert_eq!(budget.used_bytes(), 12288 + root81);
    stop.cancel();
    assert!(signer.sign(b"retired-owner-must-not-sign").is_err());
    assert_eq!(budget.used_bytes(), 12288 + root81);
    assert!(!startup.cancellation.is_cancelled());
    drop(signer);
    assert_eq!(budget.used_bytes(), root81);
    Ok(())
}

#[tokio::test]
async fn dropping_the_last_owner_cancels_but_retains_the_real_child_until_exit(
) -> GenericResult<(), Box<dyn StdError>> {
    let (_temp, p, startup) = setup()?;
    let owner = Arc::new(
        TlsOwner::new(
            &p,
            &startup,
            &ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?,
        )?
        .ok_or("owner")?,
    );
    let control = Arc::clone(&owner.control);
    let gate = Arc::new(NativeGate {
        entered: AtomicBool::new(false),
        open: StdMutex::new(false),
        changed: Condvar::new(),
    });
    let _release = NativeGateRelease(&gate);
    attach_native_gate(&control, &gate)?;
    let waiter = Arc::clone(&owner);
    let waiter = tokio::spawn(async move { waiter.prepare().await });
    time::timeout(Duration::from_secs(5), async {
        while !gate.entered.load(Ordering::Acquire) {
            task::yield_now().await;
        }
    })
    .await?;
    waiter.abort();
    let _cancelled = waiter.await;
    drop(owner);
    assert!(control.stop.is_cancelled());
    assert!(!startup.cancellation.is_cancelled());
    assert_eq!(
        control.retained.used_bytes(),
        control.work_limits.identity_bytes
            + ByteBudget::category_control_bytes().expect("category layout")
    );
    assert!(control.work.used_bytes() >= control.work_limits.max_work_bytes);
    gate.release()?;
    time::timeout(Duration::from_secs(5), async {
        loop {
            let reported = control.ready.lock().map_err(|_| "ready")?.is_some();
            if control.retained.used_bytes()
                == ByteBudget::category_control_bytes().expect("category layout")
                && control.work.used_bytes() < control.work_limits.max_work_bytes
                && reported
            {
                break;
            }
            task::yield_now().await;
        }
        Ok::<(), Box<dyn StdError>>(())
    })
    .await??;
    assert!(
        matches!(control.ready.lock().map_err(|_| "ready")?.as_ref(), Some(Err(error)) if matches!(error.as_ref(), Error::Cancelled))
    );
    Ok(())
}

/// The configured retained ceiling includes its root and cannot gain implicit bytes.
#[test]
fn retained_total_ceiling_includes_root_before_identity_admission(
) -> GenericResult<(), Box<dyn StdError>> {
    let (_temp, policy, startup) = setup()?;
    let memory = ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?;
    let before_owner = memory.usage().0;
    let owner = TlsOwner::new(&policy, &startup, &memory)?.ok_or("missing TLS owner")?;
    let budget = &owner.control.retained;
    assert_eq!(budget.limit(), owner.control.work_limits.max_retained_bytes);
    let root = ByteBudget::category_control_bytes()?;
    assert_eq!(budget.used_bytes(), root);
    let parent_before_pressure = memory.usage().0;
    assert!(parent_before_pressure >= before_owner + root);
    let payload = budget.limit() - root;
    let pressure = budget.reserve(payload).ok_or("remaining retained quota")?;
    assert_eq!(budget.used_bytes(), budget.limit());
    assert_eq!(memory.usage().0, parent_before_pressure + payload);
    assert!(budget.reserve(1).is_none());
    drop(pressure);
    assert_eq!(budget.used_bytes(), root);
    assert_eq!(memory.usage().0, parent_before_pressure);
    drop(owner);
    assert_eq!(memory.usage().0, before_owner);
    Ok(())
}
