//! One retained Web TLS identity owner, independent of transport request handlers.

mod crypto;
mod quota;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod store;
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
compile_error!("Web TLS identity storage requires the declared macOS or Linux backend");

use arc_swap::ArcSwap;
use ng_gateway_domain::{
    domain::resource_quota::web_tls::{WebTlsQuotaMode, WebTlsQuotaSource},
    lifecycle::StartupContext,
    settings::{ManagedTls, TlsWorkLimits, WebTls},
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    cancellation::Cancellation,
};
use quota::{IdentityObservation, TlsCounters, TlsQuota};
use rustls::{
    pki_types::SubjectPublicKeyInfoDer,
    server::{ClientHello, ResolvesServerCert},
    sign::{CertifiedKey, Signer, SigningKey},
    ServerConfig, SignatureAlgorithm, SignatureScheme,
};
use std::{
    alloc::Layout,
    fmt, io,
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use thiserror::Error;
use tokio::{
    sync::{Mutex, Notify},
    task::JoinHandle,
};
use tracing::warn;

pub(super) type Result<T> = std::result::Result<T, Error>;
#[derive(Debug, Error)]
pub(super) enum Error {
    #[error("TLS identity IO failed: {0}")]
    Io(#[from] io::Error),
    #[error("TLS material rejected: {0}")]
    Material(#[from] ng_gateway_pki::pem::Error),
    #[error("TLS original complete PEM exceeds encoded byte admission")]
    PemEncodedLimit,
    #[error("TLS native configuration failed: {0}")]
    Rustls(#[from] rustls::Error),
    #[error("TLS certificate generation failed: {0}")]
    Rcgen(#[from] rcgen::Error),
    #[error("TLS identity state rejected: {0}")]
    Invalid(&'static str),
    #[error("another owner holds this identity store")]
    Busy,
    #[error("TLS identity predecessor changed")]
    Conflict,
    #[error("TLS original operation cancelled")]
    Cancelled,
    #[error("TLS original deadline expired")]
    Deadline,
    #[error("TLS identity resource admission rejected")]
    Capacity,
    #[error("TLS certificate chain exceeds the retained identity reservation")]
    IdentityCapacity,
    #[error("TLS real worker failed: {0}")]
    Worker(String),
    #[error("TLS identity commit durability is uncertain: {id:?}: {source}")]
    CommitUncertain {
        id: store::RecordId,
        source: Box<Error>,
    },
}

#[derive(Clone)]
pub(super) struct Context {
    deadline: Instant,
    cancel: Cancellation,
    process: Cancellation,
}
impl Context {
    fn check(&self) -> Result<()> {
        if self.cancel.is_cancelled() || self.process.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if Instant::now() >= self.deadline {
            return Err(Error::Deadline);
        }
        Ok(())
    }
}

struct Accounting {
    identity: ByteLease,
    signer_bytes: usize,
    stop: Cancellation,
    process: Cancellation,
    counters: Arc<TlsCounters>,
}
struct AdmittedKey {
    inner: Arc<dyn SigningKey>,
    account: Arc<Accounting>,
}
impl fmt::Debug for AdmittedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdmittedKey").finish_non_exhaustive()
    }
}
impl SigningKey for AdmittedKey {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        // Reserve before the vetted native signer or its wrapper can allocate.
        if self.account.stop.is_cancelled() || self.account.process.is_cancelled() {
            return None;
        }
        let lease = self
            .account
            .counters
            .reserve_signer(self.account.identity.budget(), self.account.signer_bytes)?;
        let signer = self.inner.choose_scheme(offered)?;
        Some(Box::new(AdmittedSigner {
            inner: signer,
            account: Arc::clone(&self.account),
            _lease: lease,
        }))
    }
    fn public_key(&self) -> Option<SubjectPublicKeyInfoDer<'_>> {
        self.inner.public_key()
    }
    fn algorithm(&self) -> SignatureAlgorithm {
        self.inner.algorithm()
    }
}
struct AdmittedSigner {
    inner: Box<dyn Signer>,
    account: Arc<Accounting>,
    _lease: ByteLease,
}
impl fmt::Debug for AdmittedSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdmittedSigner").finish_non_exhaustive()
    }
}
impl Signer for AdmittedSigner {
    fn sign(&self, message: &[u8]) -> std::result::Result<Vec<u8>, rustls::Error> {
        if self.account.stop.is_cancelled() || self.account.process.is_cancelled() {
            return Err(rustls::Error::General("TLS identity owner retired".into()));
        }
        self.inner.sign(message)
    }
    fn scheme(&self) -> SignatureScheme {
        self.inner.scheme()
    }
}
struct Active {
    key: Arc<CertifiedKey>,
    starts: i64,
    expires: i64,
}
impl Active {
    fn new(
        mut compiled: crypto::Compiled,
        lease: ByteLease,
        stop: Cancellation,
        process: Cancellation,
        counters: Arc<TlsCounters>,
    ) -> Self {
        compiled.key.key = Arc::new(AdmittedKey {
            inner: Arc::clone(&compiled.key.key),
            account: Arc::new(Accounting {
                identity: lease,
                signer_bytes: compiled.signer_bytes,
                stop,
                process,
                counters,
            }),
        });
        Self {
            key: Arc::new(compiled.key),
            starts: compiled.starts,
            expires: compiled.expires,
        }
    }
}
struct Resolver {
    active: ArcSwap<Active>,
}
impl fmt::Debug for Resolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Resolver").finish_non_exhaustive()
    }
}
impl ResolvesServerCert for Resolver {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let now =
            i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs()).ok()?;
        let active = self.active.load();
        if now < active.starts || now >= active.expires {
            return None;
        }
        Some(Arc::clone(&active.key))
    }
}

struct Control {
    policy: WebTls,
    startup: StartupContext,
    stop: Cancellation,
    work: ByteBudget,
    retained: ByteBudget,
    work_limits: TlsWorkLimits,
    quota: Arc<TlsQuota>,
    ready: StdMutex<Option<std::result::Result<Arc<ServerConfig>, Arc<Error>>>>,
    changed: Notify,
    _lease: ByteLease,
    #[cfg(test)]
    native_gate: StdMutex<Option<Arc<owner_tests::NativeGate>>>,
    #[cfg(test)]
    renewal_pause: StdMutex<Option<owner_tests::RenewalPause>>,
}
struct Task {
    handle: Option<JoinHandle<std::result::Result<(), Arc<Error>>>>,
    terminal: Option<std::result::Result<(), Arc<Error>>>,
}

/// The component owns the real supervisor and every admitted blocking child through retirement.
pub(crate) struct TlsOwner {
    control: Arc<Control>,
    task: Mutex<Task>,
}
impl TlsOwner {
    pub(crate) fn new(
        policy: &WebTls,
        startup: &StartupContext,
    ) -> std::result::Result<Option<Self>, Arc<Error>> {
        let (limits, mode) = match policy {
            WebTls::Disabled => return Ok(None),
            WebTls::Provided(p) => (p.work_limits, WebTlsQuotaMode::Provided),
            WebTls::Managed(p) => (p.work_limits, WebTlsQuotaMode::Managed),
        };
        let mut policy_bytes = std::mem::size_of::<WebTls>();
        match policy {
            WebTls::Provided(p) => {
                policy_bytes = policy_bytes
                    .saturating_add(p.certificate.len())
                    .saturating_add(p.private_key.len());
            }
            WebTls::Managed(p) => {
                policy_bytes = policy_bytes
                    .saturating_add(p.store.len())
                    .saturating_add(p.dns_names.capacity() * std::mem::size_of::<String>())
                    .saturating_add(p.ip_addresses.capacity() * std::mem::size_of::<String>());
                for name in p.dns_names.iter().chain(&p.ip_addresses) {
                    policy_bytes = policy_bytes.saturating_add(name.len());
                }
            }
            WebTls::Disabled => {}
        }
        let descriptor = shared_bytes::<Control>()?
            .checked_add(policy_bytes)
            .and_then(|n| n.checked_add(64 * 1024))
            .ok_or_else(|| Arc::new(Error::Capacity))?;
        let observation_bytes = shared_bytes::<TlsQuota>()?;
        let counters_bytes = shared_bytes::<TlsCounters>()?;
        let work_limit = limits
            .max_work_bytes
            .checked_add(64 * 1024)
            .and_then(|n| n.checked_add(descriptor))
            .and_then(|n| n.checked_add(observation_bytes))
            .and_then(|n| n.checked_add(counters_bytes))
            .ok_or_else(|| Arc::new(Error::Capacity))?;
        let work = ByteBudget::try_new(work_limit).map_err(|_| Arc::new(Error::Capacity))?;
        let lease = work
            .reserve(descriptor)
            .ok_or_else(|| Arc::new(Error::Capacity))?;
        let stop =
            Cancellation::scope(None, work.clone()).map_err(|_| Arc::new(Error::Capacity))?;
        let retained = ByteBudget::try_new(limits.max_retained_bytes)
            .map_err(|_| Arc::new(Error::Capacity))?;
        let observation = work
            .reserve(observation_bytes)
            .ok_or_else(|| Arc::new(Error::Capacity))?;
        let counters = work
            .reserve(counters_bytes)
            .ok_or_else(|| Arc::new(Error::Capacity))?;
        let quota = Arc::new(TlsQuota::new(
            mode,
            policy.into(),
            work.clone(),
            retained.clone(),
            stop.clone(),
            startup.cancellation.clone(),
            (observation, counters),
        ));
        let control = Control {
            policy: policy.clone(),
            startup: startup.clone(),
            stop,
            work,
            retained,
            work_limits: limits,
            quota,
            ready: StdMutex::new(None),
            changed: Notify::new(),
            _lease: lease,
            #[cfg(test)]
            native_gate: StdMutex::new(None),
            #[cfg(test)]
            renewal_pause: StdMutex::new(None),
        };
        Ok(Some(Self {
            control: Arc::new(control),
            task: Mutex::new(Task {
                handle: None,
                terminal: None,
            }),
        }))
    }
    pub(crate) fn quota_source(&self) -> Arc<dyn WebTlsQuotaSource> {
        Arc::clone(&self.control.quota) as Arc<dyn WebTlsQuotaSource>
    }

    pub(crate) async fn prepare(&self) -> std::result::Result<Arc<ServerConfig>, Arc<Error>> {
        self.control
            .context(self.control.startup.deadline)
            .check()
            .map_err(Arc::new)?;
        {
            let mut task = self.task.lock().await;
            if task.handle.is_none() && task.terminal.is_none() {
                let control = Arc::clone(&self.control);
                task.handle = Some(tokio::spawn(async move { control.run().await }));
            }
        }
        loop {
            let changed = self.control.changed.notified();
            if let Some(result) = self
                .control
                .ready
                .lock()
                .map_err(|_| Arc::new(Error::Invalid("TLS ready state poisoned")))?
                .as_ref()
            {
                self.control
                    .context(self.control.startup.deadline)
                    .check()
                    .map_err(Arc::new)?;
                return result.clone();
            }
            tokio::select! {biased;
                _=self.control.startup.cancellation.cancelled()=>return Err(Arc::new(Error::Cancelled)),
                _=self.control.stop.cancelled()=>return Err(Arc::new(Error::Cancelled)),
                _=tokio::time::sleep_until(self.control.startup.deadline.into())=>return Err(Arc::new(Error::Deadline)),
                _=changed=>{},
            }
        }
    }
    pub(crate) fn cancel_stop(&self) {
        self.control.stop.cancel();
    }
    pub(crate) async fn stop(&self) -> std::result::Result<(), Arc<Error>> {
        self.cancel_stop();
        let mut task = self.task.lock().await;
        if let Some(result) = &task.terminal {
            return result.clone();
        }
        let result = match task.handle.as_mut() {
            Some(handle) => match handle.await {
                Ok(result) => result,
                Err(error) => Err(Arc::new(Error::Worker(error.to_string()))),
            },
            None => Ok(()),
        };
        task.handle = None;
        task.terminal = Some(result.clone());
        result
    }
}
fn shared_bytes<T>() -> std::result::Result<usize, Arc<Error>> {
    Ok(Layout::new::<[usize; 2]>()
        .extend(Layout::new::<T>())
        .map_err(|_| Arc::new(Error::Capacity))?
        .0
        .pad_to_align()
        .size())
}

impl Drop for TlsOwner {
    fn drop(&mut self) {
        self.control.stop.cancel();
    }
}
impl Control {
    fn context(&self, deadline: Instant) -> Context {
        Context {
            deadline,
            cancel: self.stop.clone(),
            process: self.startup.cancellation.clone(),
        }
    }
    fn publish_ready(
        &self,
        result: std::result::Result<Arc<ServerConfig>, Arc<Error>>,
    ) -> std::result::Result<(), Arc<Error>> {
        let mut ready = self
            .ready
            .lock()
            .map_err(|_| Arc::new(Error::Invalid("TLS ready state poisoned")))?;
        *ready = Some(result);
        drop(ready);
        self.changed.notify_waiters();
        Ok(())
    }
    async fn run(self: Arc<Self>) -> std::result::Result<(), Arc<Error>> {
        let result = self.run_owned().await;
        if let Err(error) = &result {
            self.quota.counters.record_material_failure(error);
            if let Err(reporting) = self.publish_ready(Err(Arc::clone(error))) {
                warn!(error=%reporting,"TLS failure publication failed; original worker error retained");
            }
        }
        result
    }
    async fn run_owned(&self) -> std::result::Result<(), Arc<Error>> {
        let work = self
            .quota
            .counters
            .reserve_work(&self.work, self.work_limits.max_work_bytes)
            .ok_or_else(|| Arc::new(Error::Capacity))?;
        let retained = self
            .quota
            .counters
            .reserve_identity(&self.retained, self.work_limits.identity_bytes)
            .ok_or_else(|| Arc::new(Error::Capacity))?;
        let deadline = match &self.policy {
            WebTls::Managed(p) => Instant::now()
                .checked_add(Duration::from_millis(p.operation_timeout_ms))
                .ok_or_else(|| Arc::new(Error::Deadline))?
                .min(self.startup.deadline),
            _ => self.startup.deadline,
        };
        let policy = self.policy.clone();
        let ctx = self.context(deadline);
        #[cfg(test)]
        let gate = self
            .native_gate
            .lock()
            .map_err(|_| Arc::new(Error::Invalid("TLS test gate state")))?
            .clone();
        let initialized = tokio::task::spawn_blocking(move || -> Result<_> {
            let _work = work;
            #[cfg(test)]
            if let Some(gate) = gate {
                gate.wait()?;
            }
            ctx.check()?;
            let (state, compiled) = match policy {
                WebTls::Provided(p) => Ok((None, crypto::provided(&p, &ctx)?)),
                WebTls::Managed(p) => {
                    let (state, compiled) = crypto::ManagedState::open(&p, &ctx)?;
                    Ok((Some(state), compiled))
                }
                WebTls::Disabled => Err(Error::Invalid("disabled TLS owner activated")),
            }?;
            Ok((state, compiled, retained))
        })
        .await
        .map_err(|error| Arc::new(Error::Worker(error.to_string())))?
        .map_err(Arc::new)?;
        self.context(deadline).check().map_err(Arc::new)?;
        let (mut managed, compiled, retained) = initialized;
        let witness = IdentityObservation::from(&compiled);
        let resolver = Arc::new(Resolver {
            active: ArcSwap::from_pointee(Active::new(
                compiled,
                retained,
                self.stop.clone(),
                self.startup.cancellation.clone(),
                Arc::clone(&self.quota.counters),
            )),
        });
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = Arc::new(
            ServerConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
                .map_err(|e| Arc::new(Error::Rustls(e)))?
                .with_no_client_auth()
                .with_cert_resolver(Arc::clone(&resolver) as Arc<dyn ResolvesServerCert>),
        );
        self.quota.install(witness, || {}).map_err(Arc::new)?;
        self.publish_ready(Ok(config))?;
        if let Some(state) = &mut managed {
            state.mark_published();
        }
        loop {
            let policy = match &self.policy {
                WebTls::Managed(p) => Some(p),
                _ => None,
            };
            if let Some(p) = policy {
                tokio::select! {biased;_=self.stop.cancelled()=>break,_=self.startup.cancellation.cancelled()=>break,_=tokio::time::sleep(Duration::from_millis(p.check_interval_ms))=>{}}
                let Some(state) = managed.take() else {
                    return Err(Arc::new(Error::Invalid(
                        "managed worker lost its store owner",
                    )));
                };
                let Some(work) = self
                    .quota
                    .counters
                    .reserve_work(&self.work, self.work_limits.max_work_bytes)
                else {
                    managed = Some(state);
                    warn!("TLS renewal work admission refused; current generation retained");
                    continue;
                };
                let Some(retained) = self
                    .quota
                    .counters
                    .reserve_identity(&self.retained, self.work_limits.identity_bytes)
                else {
                    managed = Some(state);
                    drop(work);
                    warn!("TLS renewal identity admission refused; current generation retained");
                    continue;
                };
                let p: ManagedTls = p.clone();
                let deadline = Instant::now()
                    .checked_add(Duration::from_millis(p.operation_timeout_ms))
                    .ok_or_else(|| Arc::new(Error::Deadline))?;
                let ctx = self.context(deadline);
                let result = tokio::task::spawn_blocking(move || {
                    let _work = work;
                    let (state, result) = state.renew(&p, &ctx);
                    (state, result, retained)
                })
                .await
                .map_err(|error| Arc::new(Error::Worker(error.to_string())))?;
                let (state, result, retained) = result;
                let state = managed.insert(state);
                #[cfg(test)]
                {
                    let outcome = owner_tests::RenewalOutcome::from(&result);
                    let pause = {
                        let mut slot = self
                            .renewal_pause
                            .lock()
                            .map_err(|_| Arc::new(Error::Invalid("test renewal pause")))?;
                        if slot.as_ref().is_some_and(|pause| {
                            !pause.candidate_only
                                || outcome == owner_tests::RenewalOutcome::Candidate
                        }) {
                            slot.take()
                        } else {
                            None
                        }
                    };
                    if let Some(pause) = pause {
                        let _ = pause.reached.send((deadline, outcome));
                        let _ = tokio::time::timeout(Duration::from_secs(8), pause.resume).await;
                    }
                }
                match result {
                    Ok(Some(compiled)) => {
                        if self.stop.is_cancelled() || self.startup.cancellation.is_cancelled() {
                            drop(retained);
                            break;
                        }
                        if let Err(error) = self.context(deadline).check() {
                            drop(retained);
                            warn!(error=%error,"TLS late renewal was not published to the resolver");
                            continue;
                        }
                        let witness = IdentityObservation::from(&compiled);
                        let active = Arc::new(Active::new(
                            compiled,
                            retained,
                            self.stop.clone(),
                            self.startup.cancellation.clone(),
                            Arc::clone(&self.quota.counters),
                        ));
                        self.quota
                            .install(witness, || {
                                resolver.active.store(active);
                            })
                            .map_err(Arc::new)?;
                        state.mark_published();
                    }
                    Ok(None) => drop(retained),
                    Err(error) => {
                        drop(retained);
                        self.quota.counters.record_material_failure(&error);
                        warn!(error=%error,"TLS renewal failed; last valid generation retained");
                    }
                }
            } else {
                tokio::select! {biased;_=self.stop.cancelled()=>break,_=self.startup.cancellation.cancelled()=>break}
            }
        }
        if let Some(state) = managed {
            state.retire().map_err(Arc::new)?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/unit/tls/owner/mod.rs"]
mod owner_tests;
#[cfg(test)]
#[path = "../../tests/unit/tls/store.rs"]
mod store_tests;
