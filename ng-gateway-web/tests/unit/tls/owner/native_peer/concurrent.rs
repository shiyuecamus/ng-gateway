//! Observe native signing from concurrent Actix HTTPS workers sharing one admitted identity.

use super::*;
use ::actix_web::rt;
use ::rustls::Error as RustlsError;
use actix_web::{web, App, HttpResponse, HttpServer};
use ng_gateway_domain::settings::Web;
use ng_gateway_runtime::execution::ProcessMemory;
use std::{
    collections::HashSet,
    env,
    net::Ipv4Addr,
    result::Result as GenericResult,
    sync::{Condvar, OnceLock},
    thread::ThreadId,
};
use tokio::time;

type TestResult<T> = GenericResult<T, Box<dyn StdError>>;
const WAVE_DEADLINE: Duration = Duration::from_secs(15);

#[derive(Debug, Default)]
struct Wave {
    generation: usize,
    workers: HashSet<ThreadId>,
}

/// Synchronize the first native operation on each worker without changing its signer.
#[derive(Debug, Default)]
struct SigningGate {
    wave: StdMutex<Wave>,
    marker: Notify,
    released: Condvar,
}

impl SigningGate {
    fn enter(&self) -> GenericResult<(), RustlsError> {
        let failed = || RustlsError::General("concurrent signer fixture gate failed".into());
        let mut wave = self.wave.lock().map_err(|_| failed())?;
        if !wave.workers.insert(thread::current().id()) {
            return Err(failed());
        }
        let generation = wave.generation;
        self.marker.notify_one();
        let (_wave, waited) = self
            .released
            .wait_timeout_while(wave, WAVE_DEADLINE, |wave| wave.generation == generation)
            .map_err(|_| failed())?;
        if waited.timed_out() {
            return Err(failed());
        }
        Ok(())
    }

    async fn await_workers(&self, expected: usize) -> Result<()> {
        loop {
            let changed = self.marker.notified();
            let arrived = self
                .wave
                .lock()
                .map_err(|_| Error::Invalid("TLS fixture wave poisoned"))?
                .workers
                .len();
            if arrived == expected {
                return Ok(());
            }
            if arrived > expected {
                return Err(Error::Invalid("extra TLS fixture worker"));
            }
            changed.await;
        }
    }

    fn advance(&self) -> Result<()> {
        let mut wave = self
            .wave
            .lock()
            .map_err(|_| Error::Invalid("TLS fixture wave poisoned"))?;
        wave.generation += 1;
        wave.workers.clear();
        drop(wave);
        self.released.notify_all();
        Ok(())
    }
}

/// Hold the identity selected by the real resolver and delegate every admission decision.
#[derive(Debug)]
struct WitnessResolver {
    original: Arc<dyn ResolvesServerCert>,
    identity: OnceLock<(Arc<CertifiedKey>, Arc<CertifiedKey>)>,
    gate: Arc<SigningGate>,
}

impl ResolvesServerCert for WitnessResolver {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let selected = self.original.resolve(hello)?;
        let (original, observed) = self.identity.get_or_init(|| {
            let mut observed = selected.as_ref().clone();
            observed.key = Arc::new(WitnessKey {
                original: Arc::clone(&selected.key),
                gate: Arc::clone(&self.gate),
            });
            (Arc::clone(&selected), Arc::new(observed))
        });
        Arc::ptr_eq(original, &selected).then(|| Arc::clone(observed))
    }
}

/// Wrap only the synchronization point after the actual key has admitted the signer.
#[derive(Debug)]
struct WitnessKey {
    original: Arc<dyn SigningKey>,
    gate: Arc<SigningGate>,
}

impl SigningKey for WitnessKey {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        let original = self.original.choose_scheme(offered)?;
        Some(Box::new(WitnessSigner {
            original,
            gate: Arc::clone(&self.gate),
        }))
    }

    fn public_key(&self) -> Option<SubjectPublicKeyInfoDer<'_>> {
        self.original.public_key()
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        self.original.algorithm()
    }
}

/// Keep the original signer and its original quota lease until the handshake releases it.
#[derive(Debug)]
struct WitnessSigner {
    original: Box<dyn Signer>,
    gate: Arc<SigningGate>,
}

impl Signer for WitnessSigner {
    fn sign(&self, message: &[u8]) -> GenericResult<Vec<u8>, RustlsError> {
        self.gate.enter()?;
        self.original.sign(message)
    }

    fn scheme(&self) -> SignatureScheme {
        self.original.scheme()
    }
}

/// Exercise cold and warm handshake waves with the actual application TLS identity and listener.
#[actix_web::test]
#[ignore = "requires the disposable OpenSSL HTTPS peers and lifetime observer"]
async fn concurrent_workers_release_their_shared_rsa_identity_after_the_last_signer(
) -> TestResult<()> {
    let WebTls::Provided(policy) = fixture_policy()? else {
        return Err("expected a provided RSA identity".into());
    };
    let workers = match env::var("NG_WEB_TLS_WORKERS")?.as_str() {
        "four" => 4,
        "auto" => Web::default().workers,
        _ => return Err("invalid fixture worker policy".into()),
    };
    if !(2..=16).contains(&workers) {
        return Err("concurrent witness requires 2 to 16 local workers".into());
    }
    let identity_bytes = policy.work_limits.identity_bytes;
    let owner = TlsOwner::new(
        &WebTls::Provided(policy),
        &fixture_startup(),
        &ProcessMemory::with_limits(512 * 1024 * 1024, 64 * 1024 * 1024)?,
    )?
    .ok_or("TLS owner")?;
    let budget = owner.control.retained.clone();
    let root = ByteBudget::control_bytes()?;
    let installed = root + identity_bytes;
    assert_eq!(budget.used_bytes(), root);
    checkpoint("before-prepare", root)?;
    let config = owner.prepare().await?;
    let quota = owner
        .quota_source()
        .sample_tls()
        .ok_or("TLS quota witness")?;
    let reservation = usize::try_from(quota.work.effective_signer_bytes.0)?;
    assert_eq!(budget.used_bytes(), installed);
    checkpoint("prepared", installed)?;
    checkpoint("workers", workers)?;

    let gate = Arc::new(SigningGate::default());
    let resolver = Arc::new(WitnessResolver {
        original: Arc::clone(&config.cert_resolver),
        identity: OnceLock::new(),
        gate: Arc::clone(&gate),
    });
    let mut observed = config.as_ref().clone();
    observed.cert_resolver = Arc::clone(&resolver) as Arc<dyn ResolvesServerCert>;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = usize::from(listener.local_addr()?.port());
    let server = HttpServer::new(|| {
        App::new().route(
            "/",
            web::get().to(|| async { HttpResponse::Ok().body("shared RSA witness") }),
        )
    })
    .disable_signals()
    .workers(workers)
    .listen_rustls_0_23(listener, observed)?
    .run();
    let handle = server.handle();
    let server = rt::spawn(server);
    let waves = async {
        for (listen, admitted, drained) in [
            ("cold-listen", "cold-admitted", "cold-drained"),
            ("warm-listen", "warm-admitted", "warm-drained"),
        ] {
            checkpoint(listen, port)?;
            time::timeout(WAVE_DEADLINE, gate.await_workers(workers)).await??;
            assert_eq!(budget.used_bytes(), installed + workers * reservation);
            checkpoint(admitted, budget.used_bytes())?;
            gate.advance()?;
            time::timeout(WAVE_DEADLINE, async {
                while budget.used_bytes() != installed {
                    time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await?;
            checkpoint(drained, budget.used_bytes())?;
        }
        Ok::<(), Box<dyn StdError>>(())
    }
    .await;
    gate.advance()?;
    time::timeout(WAVE_DEADLINE, async {
        handle.stop(waves.is_ok()).await;
        server.await
    })
    .await???;
    waves?;

    let (selected, _) = resolver.identity.get().ok_or("no selected TLS identity")?;
    assert_eq!(selected.key.algorithm(), SignatureAlgorithm::RSA);
    let last = selected
        .key
        .choose_scheme(&[SignatureScheme::RSA_PSS_SHA256])
        .ok_or("last native signer")?;
    drop(resolver);
    owner.stop().await?;
    drop(owner);
    assert_eq!(budget.used_bytes(), installed + reservation);
    checkpoint("config-and-signer", budget.used_bytes())?;
    drop(config);
    assert!(last.sign(b"retired owner witness").is_err());
    assert_eq!(budget.used_bytes(), installed + reservation);
    checkpoint("last-signer", budget.used_bytes())?;
    drop(last);
    assert_eq!(budget.used_bytes(), root);
    checkpoint("released", budget.used_bytes())?;
    Ok(())
}
