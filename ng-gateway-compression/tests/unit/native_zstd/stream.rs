//! Actual selected streaming, original-error and destroy-only regressions.

use super::ZstdWriter;
use ng_gateway_runtime::admission::ByteBudget;
use std::{
    error::Error,
    io::{ErrorKind as StdErrorKind, Result as StdResult, Write},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};
use zstd::stream::{self as zstd_stream, write::Encoder};

fn noise(bytes: usize) -> Vec<u8> {
    let mut state = 0x123456789abcdef0u64;
    (0..bytes)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

#[test]
fn streamed_blocks_flush_and_long_history_match_the_ordinary_selected_encoder(
) -> Result<(), Box<dyn Error>> {
    for bytes in [0, 1, 1023, 32768, 128 * 1024, 2 * 1024 * 1024 + 257] {
        let input = noise(bytes);
        let root8 = ByteBudget::control_bytes().expect("test root layout");
        let budget = ByteBudget::try_new(
            root8
                .checked_add(16 * 1024 * 1024)
                .expect("test quota total"),
        )
        .expect("test budget admission");
        let mut admitted = ZstdWriter::new_admitted(Vec::new(), &budget)?;
        let mut ordinary = Encoder::new(Vec::new(), 3)?;
        let reserved = budget.used_bytes();
        assert_eq!(
            reserved,
            ZstdWriter::<Vec<u8>>::allocation_bytes()?
                + ByteBudget::control_bytes().expect("root layout")
        );
        for (index, chunk) in input.chunks(16381).enumerate() {
            admitted.write_all(chunk)?;
            ordinary.write_all(chunk)?;
            if index % 3 == 1 {
                admitted.flush()?;
                ordinary.flush()?;
            }
            assert_eq!(budget.used_bytes(), reserved, "static stream grew");
        }
        let output = admitted.finish()?;
        assert_eq!(
            output,
            ordinary.finish()?,
            "stream profile changed at {bytes}"
        );
        assert_eq!(zstd_stream::decode_all(output.as_slice())?, input);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    // More than one selected window exercises repeated input-buffer recycling.
    let history = noise(256 * 1024);
    let root9 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(
        root9
            .checked_add(16 * 1024 * 1024)
            .expect("test quota total"),
    )
    .expect("test budget admission");
    let mut stream = ZstdWriter::new_admitted(Vec::new(), &budget)?;
    for _ in 0..32 {
        stream.write_all(&history)?;
    }
    let output = stream.finish()?;
    let decoded = zstd_stream::decode_all(output.as_slice())?;
    assert_eq!(decoded.len(), 32 * history.len());
    assert!(decoded.chunks(history.len()).all(|chunk| chunk == history));
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Observe output calls independently of native state and its quota receipts.
struct Calls {
    calls: Arc<AtomicUsize>,
    fail: bool,
}
impl Write for Calls {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        let call = self.calls.fetch_add(1, Ordering::AcqRel);
        if self.fail && call > 0 {
            return Err(StdErrorKind::PermissionDenied.into());
        }
        Ok(bytes.len().min(7))
    }
    fn flush(&mut self) -> StdResult<()> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

#[test]
fn first_writer_error_is_preserved_and_finish_drop_cannot_retry() -> StdResult<()> {
    let root10 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(
        root10
            .checked_add(16 * 1024 * 1024)
            .expect("test quota total"),
    )
    .expect("test budget admission");
    let calls = Arc::new(AtomicUsize::new(0));
    let mut stream = ZstdWriter::new_admitted(
        Calls {
            calls: Arc::clone(&calls),
            fail: true,
        },
        &budget,
    )?;
    stream.write_all(b"the original output callback fails after a partial write")?;
    assert!(matches!(stream.flush(), Err(e) if e.kind() == StdErrorKind::PermissionDenied));
    let failed_calls = calls.load(Ordering::Acquire);
    assert!(failed_calls >= 2);
    assert!(matches!(stream.write(b"no reentry"), Err(e) if e.kind() == StdErrorKind::BrokenPipe));
    assert!(matches!(stream.finish(), Err(e) if e.kind() == StdErrorKind::BrokenPipe));
    assert_eq!(calls.load(Ordering::Acquire), failed_calls);
    assert_eq!(budget.used_bytes(), root10);
    let recovered = ZstdWriter::new_admitted(Vec::new(), &budget)?;
    assert!(!recovered.finish()?.is_empty());
    assert_eq!(budget.used_bytes(), root10);
    Ok(())
}

#[test]
fn drop_skips_zstd_output() -> StdResult<()> {
    let root11 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(
        root11
            .checked_add(16 * 1024 * 1024)
            .expect("test quota total"),
    )
    .expect("test budget admission");
    let calls = Arc::new(AtomicUsize::new(0));
    let mut stream = ZstdWriter::new_admitted(
        Calls {
            calls: Arc::clone(&calls),
            fail: false,
        },
        &budget,
    )?;
    stream.write_all(&[b'q'; 4096])?;
    assert!(budget.used_bytes() > root11);
    let before = calls.load(Ordering::Acquire);
    drop(stream);
    assert_eq!(calls.load(Ordering::Acquire), before);
    assert_eq!(budget.used_bytes(), root11);
    Ok(())
}

#[test]
fn complete_workspace_quota_refusal_recovers_in_the_same_original_domain() -> StdResult<()> {
    let required = ZstdWriter::<Vec<u8>>::allocation_bytes()?;
    let root12 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(
        root12
            .checked_add(required + 4096)
            .expect("test quota total"),
    )
    .expect("test budget admission");
    for available in [0, required - 1] {
        let pressure = budget
            .reserve(budget.limit() - budget.used_bytes() - available)
            .ok_or(StdErrorKind::OutOfMemory)?;
        assert!(
            matches!(ZstdWriter::new_admitted(Vec::new(), &budget), Err(e) if e.kind() == StdErrorKind::OutOfMemory)
        );
        assert_eq!(
            budget.used_bytes(),
            pressure.bytes() + ByteBudget::control_bytes().expect("root layout")
        );
        drop(pressure);
        let mut stream = ZstdWriter::new_admitted(Vec::new(), &budget)?;
        stream.write_all(b"same original domain after quota refusal")?;
        let output = stream.finish()?;
        assert_eq!(
            zstd_stream::decode_all(output.as_slice())?,
            b"same original domain after quota refusal"
        );
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    Ok(())
}
