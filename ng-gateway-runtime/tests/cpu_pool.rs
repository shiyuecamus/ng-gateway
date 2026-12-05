//! CPU count, cancellation, byte ownership and native thread retirement.

use ng_gateway_runtime::{admission::ByteBudget, cpu::CpuPool};
use std::{
    error::Error,
    io::{Error as IoError, ErrorKind as StdErrorKind},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};
use tokio::{
    runtime::Handle,
    sync::{mpsc as sync_mpsc, oneshot},
    time::timeout,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_waiter_cannot_release_an_executing_cpu_job() -> Result<(), Box<dyn Error>> {
    let budget = ByteBudget::try_new(512 * 1024)?;
    let baseline = budget.used_bytes();
    let pool = CpuPool::start(&Handle::current(), &budget, 1).await?;
    let (started, start) = oneshot::channel();
    let (release, gate) = mpsc::sync_channel(1);
    let result = pool.submit(|| {
        move || {
            started
                .send(thread::current().id())
                .map_err(|_| StdErrorKind::BrokenPipe)?;
            gate.recv_timeout(Duration::from_secs(10))
                .map_err(IoError::other)?;
            Ok(())
        }
    })?;
    let worker = start.await?;
    assert_ne!(worker, thread::current().id());
    let held = budget.used_bytes();
    drop(result);
    let constructed = AtomicBool::new(false);
    let refusal = pool.submit(|| {
        constructed.store(true, Ordering::Release);
        || Ok(())
    });
    assert!(matches!(refusal, Err(error) if error.kind() == StdErrorKind::WouldBlock));
    assert!(!constructed.load(Ordering::Acquire));
    assert!(budget.used_bytes() >= held);
    assert!(timeout(Duration::from_millis(20), pool.shutdown())
        .await
        .is_err());
    assert!(
        matches!(pool.submit(|| || Ok(())), Err(error) if error.kind() == StdErrorKind::BrokenPipe)
    );
    release.send(())?;
    timeout(Duration::from_secs(5), pool.shutdown()).await??;
    drop(pool);
    assert_eq!(budget.used_bytes(), baseline);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pool_runs_on_its_configured_native_threads() -> Result<(), Box<dyn Error>> {
    let budget = ByteBudget::try_new(512 * 1024)?;
    let pool = CpuPool::start(&Handle::current(), &budget, 2).await?;
    let (started, mut entered) = sync_mpsc::channel(2);
    let mut releases = Vec::new();
    let mut jobs = Vec::new();
    for _ in 0..2 {
        let started = started.clone();
        let (release, gate) = mpsc::sync_channel(1);
        releases.push(release);
        jobs.push(pool.submit(|| {
            move || {
                started
                    .try_send(thread::current().id())
                    .map_err(IoError::other)?;
                gate.recv_timeout(Duration::from_secs(10))
                    .map_err(IoError::other)
            }
        })?);
    }
    let first = timeout(Duration::from_secs(5), entered.recv())
        .await?
        .ok_or("missing first worker")?;
    let second = timeout(Duration::from_secs(5), entered.recv())
        .await?
        .ok_or("missing second worker")?;
    assert_ne!(first, second);
    for release in releases {
        release.send(())?;
    }
    for job in jobs {
        job.await?;
    }
    pool.shutdown().await?;
    Ok(())
}
