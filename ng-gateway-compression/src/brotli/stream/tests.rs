//! Actual quality3/window22 failures, stream bytes and destroy-only cleanup.

use super::BrotliWriter;
use ng_gateway_runtime::admission::ByteBudget;
use std::{
    error::Error,
    io::{self, Read, Write},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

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
fn workspace_quota_refusal_is_returned_and_same_domain_recovers() -> io::Result<()> {
    let root3 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(
        root3
            .checked_add(32 * 1024 * 1024)
            .expect("test quota total"),
    )
    .expect("test budget admission");
    let mut writer = BrotliWriter::new_admitted(io::sink(), &budget)?;
    let occupied = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or(io::ErrorKind::OutOfMemory)?;
    assert!(
        matches!(writer.write_all(b"native allocation is refused"), Err(e) if e.kind() == io::ErrorKind::OutOfMemory)
    );
    assert!(
        matches!(writer.write_all(b"no reentry"), Err(e) if e.kind() == io::ErrorKind::BrokenPipe)
    );
    drop(writer);
    assert_eq!(budget.used_bytes(), occupied.bytes() + root3);
    drop(occupied);
    let mut recovered = BrotliWriter::new_admitted(Vec::new(), &budget)?;
    recovered.write_all(b"same original domain after native refusal")?;
    let output = recovered.finish()?;
    let mut decoded = Vec::new();
    ::brotli::Decompressor::new(output.as_slice(), 4096).read_to_end(&mut decoded)?;
    assert_eq!(decoded, b"same original domain after native refusal");
    assert_eq!(budget.used_bytes(), root3);
    Ok(())
}

#[test]
fn empty_write_does_not_admit_unperformed_work_under_quota_pressure() -> io::Result<()> {
    let budget = ByteBudget::try_new(1024 * 1024)?;
    let baseline = budget.used_bytes();
    let mut writer = BrotliWriter::new_admitted(io::sink(), &budget)?;
    let pressure = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or(io::ErrorKind::OutOfMemory)?;
    assert_eq!(writer.write(&[])?, 0);
    drop(writer);
    assert_eq!(budget.used_bytes(), baseline + pressure.bytes());
    drop(pressure);
    assert_eq!(budget.used_bytes(), baseline);
    Ok(())
}

#[test]
fn second_short_write_admits_full_ring_before_native_expansion() -> io::Result<()> {
    let budget = ByteBudget::try_new(1024 * 1024)?;
    let baseline = budget.used_bytes();
    let mut writer = BrotliWriter::new_admitted(io::sink(), &budget)?;
    writer.write_all(b"a")?;
    // The official encoder replaces its short first ring on this second write,
    // even though the total input is still much smaller than one native block.
    assert!(
        matches!(writer.write_all(b"b"), Err(error) if error.kind() == io::ErrorKind::OutOfMemory)
    );
    assert!(
        matches!(writer.write_all(b"c"), Err(error) if error.kind() == io::ErrorKind::BrokenPipe)
    );
    drop(writer);
    assert_eq!(budget.used_bytes(), baseline);
    Ok(())
}

#[test]
fn one_byte_chunks_preserve_original_profile_bytes_and_recovery() -> io::Result<()> {
    let budget = ByteBudget::try_new(32 * 1024 * 1024)?;
    let baseline = budget.used_bytes();
    let input =
        b"separate short writes retain the original quality-three window-twenty-two profile";
    let mut writer = BrotliWriter::new_admitted(Vec::new(), &budget)?;
    let mut ordinary = ::brotli::CompressorWriter::new(Vec::new(), 32768, 3, 22);
    for byte in input.chunks(1) {
        writer.write_all(byte)?;
        ordinary.write_all(byte)?;
    }
    let output = writer.finish()?;
    assert_eq!(output, ordinary.into_inner());
    let mut decoded = Vec::new();
    ::brotli::Decompressor::new(output.as_slice(), 4096).read_to_end(&mut decoded)?;
    assert_eq!(decoded, input);
    assert_eq!(budget.used_bytes(), baseline);
    Ok(())
}

#[test]
fn streaming_chunks_flush_and_long_history_match_the_ordinary_profile() -> Result<(), Box<dyn Error>>
{
    for bytes in [0, 1, 1023, 16384, 65536, 2 * 1024 * 1024 + 257] {
        let input = noise(bytes);
        let root4 = ByteBudget::control_bytes().expect("test root layout");
        let budget = ByteBudget::try_new(
            root4
                .checked_add(32 * 1024 * 1024)
                .expect("test quota total"),
        )
        .expect("test budget admission");
        let mut admitted = BrotliWriter::new_admitted(Vec::new(), &budget)?;
        let mut ordinary = ::brotli::CompressorWriter::new(Vec::new(), 32768, 3, 22);
        for (index, chunk) in input.chunks(16381).enumerate() {
            admitted.write_all(chunk)?;
            ordinary.write_all(chunk)?;
            if index % 3 == 1 {
                admitted.flush()?;
                ordinary.flush()?;
            }
        }
        let output = admitted.finish()?;
        assert_eq!(output, ordinary.into_inner(), "profile changed for {bytes}");
        let mut decoded = Vec::new();
        ::brotli::Decompressor::new(output.as_slice(), 4096).read_to_end(&mut decoded)?;
        assert_eq!(decoded, input);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    let history = noise(256 * 1024);
    let root5 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(
        root5
            .checked_add(32 * 1024 * 1024)
            .expect("test quota total"),
    )
    .expect("test budget admission");
    let mut writer = BrotliWriter::new_admitted(Vec::new(), &budget)?;
    for _ in 0..40 {
        writer.write_all(&history)?;
    }
    let output = writer.finish()?;
    let mut decoded = Vec::new();
    ::brotli::Decompressor::new(output.as_slice(), 4096).read_to_end(&mut decoded)?;
    assert_eq!(decoded.len(), 40 * history.len());
    assert!(decoded.chunks(history.len()).all(|chunk| chunk == history));
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

struct FencedWriter {
    calls: Arc<AtomicUsize>,
    reject: bool,
}
impl Write for FencedWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let call = self.calls.fetch_add(1, Ordering::AcqRel);
        if self.reject && call > 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(bytes.len().min(3))
    }
    fn flush(&mut self) -> io::Result<()> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

#[test]
fn finish_preserves_the_first_output_error_without_a_drop_retry() -> io::Result<()> {
    let root6 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(
        root6
            .checked_add(32 * 1024 * 1024)
            .expect("test quota total"),
    )
    .expect("test budget admission");
    let calls = Arc::new(AtomicUsize::new(0));
    let mut writer = BrotliWriter::new_admitted(
        FencedWriter {
            calls: Arc::clone(&calls),
            reject: true,
        },
        &budget,
    )?;
    writer.write_all(b"explicit FINISH fails after the first partial callback")?;
    assert!(matches!(writer.finish(), Err(e) if e.kind() == io::ErrorKind::PermissionDenied));
    assert_eq!(
        calls.load(Ordering::Acquire),
        2,
        "FINISH or Drop retried output"
    );
    assert_eq!(budget.used_bytes(), root6);
    Ok(())
}

#[test]
fn abandoned_writer_never_finishes_or_calls_output_during_drop() -> io::Result<()> {
    let root7 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(
        root7
            .checked_add(32 * 1024 * 1024)
            .expect("test quota total"),
    )
    .expect("test budget admission");
    let calls = Arc::new(AtomicUsize::new(0));
    let mut writer = BrotliWriter::new_admitted(
        FencedWriter {
            calls: Arc::clone(&calls),
            reject: false,
        },
        &budget,
    )?;
    writer.write_all(&[b'q'; 4096])?;
    let before = calls.load(Ordering::Acquire);
    assert!(budget.used_bytes() > root7);
    drop(writer);
    assert_eq!(calls.load(Ordering::Acquire), before);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}
