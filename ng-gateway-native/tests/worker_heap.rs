//! Exercise real Rust allocation and process termination in disposable children.
use ng_gateway_native::engineering_heap::WorkerAllocator;
use std::{alloc::System, env, error::Error, hint::black_box, process::Command};

#[global_allocator]
static HEAP: WorkerAllocator<System> = WorkerAllocator::new(System);
const MIB: usize = 1024 * 1024;
const ROLE: &str = "NG_TEST_WORKER_HEAP_ROLE";

#[test]
fn process_heap_charges_live_growth_and_releases_only_owned_bytes() -> Result<(), Box<dyn Error>> {
    if let Ok(role) = env::var(ROLE) {
        HEAP.activate(8 * MIB);
        let mut first = vec![0u8; 5 * MIB];
        black_box(&mut first);
        match role.as_str() {
            "grow" => first.try_reserve_exact(5 * MIB)?,
            "overlap" => {
                let second = vec![0u8; 5 * MIB];
                black_box((&first, &second));
            }
            "shrink" => {
                first.truncate(64);
                first.shrink_to_fit();
                let second = vec![0u8; 5 * MIB];
                black_box((&first, &second));
            }
            "reuse" => {
                drop(first);
                for _ in 0..8 {
                    let mut next = Vec::<u8>::new();
                    next.try_reserve_exact(5 * MIB)?;
                    black_box(&next);
                }
            }
            "rearm" => HEAP.select_host(),
            _ => return Err("unregistered worker test".into()),
        }
        return Ok(());
    }
    for (role, expected) in [
        ("grow", 80),
        ("overlap", 80),
        ("reuse", 0),
        ("shrink", 0),
        ("rearm", 83),
    ] {
        let out = Command::new(env::current_exe()?)
            .env_clear()
            .env(ROLE, role)
            .args([
                "--exact",
                "process_heap_charges_live_growth_and_releases_only_owned_bytes",
                "--test-threads=1",
            ])
            .output()?;
        assert_eq!(out.status.code(), Some(expected), "{role}: {out:?}");
        if expected == 0 {
            assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
        }
    }
    Ok(())
}
