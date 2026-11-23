//! Explicit cancellation discards output; successful and ordinary Drop completion stay supported.

use flate2::{read, write, Compression};
use std::{
    io::{self, Read, Write},
    sync::{Arc, Mutex},
};

#[derive(Debug, Default)]
struct Trace {
    bytes: Vec<u8>,
    writes: usize,
    flushes: usize,
    drops: usize,
    fail: bool,
}

#[derive(Debug)]
struct Sink(Arc<Mutex<Trace>>);
impl Write for Sink {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut trace = self.0.lock().map_err(|_| io::ErrorKind::Other)?;
        trace.writes += 1;
        if trace.fail {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        trace.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.lock().map_err(|_| io::ErrorKind::Other)?.flushes += 1;
        Ok(())
    }
}
impl Drop for Sink {
    fn drop(&mut self) {
        self.0.lock().expect("owned output trace").drops += 1;
    }
}

fn snapshot(trace: &Arc<Mutex<Trace>>) -> io::Result<(Vec<u8>, usize, usize)> {
    let trace = trace.lock().map_err(|_| io::ErrorKind::Other)?;
    Ok((trace.bytes.clone(), trace.writes, trace.flushes))
}

#[test]
fn abort_discards_pending_gzip_without_writing_or_flushing() -> io::Result<()> {
    let trace = Arc::new(Mutex::new(Trace::default()));
    let mut encoder = write::GzEncoder::new(Sink(Arc::clone(&trace)), Compression::fast());
    encoder.write_all(&[b'x'; 4096])?;
    let before = snapshot(&trace)?;
    encoder.abort();
    assert_eq!(snapshot(&trace)?, before);
    assert_eq!(trace.lock().expect("owned output trace").drops, 1);
    Ok(())
}

#[test]
fn abort_discards_pending_zlib_without_writing_or_flushing() -> io::Result<()> {
    let trace = Arc::new(Mutex::new(Trace::default()));
    let mut encoder = write::ZlibEncoder::new(Sink(Arc::clone(&trace)), Compression::fast());
    encoder.write_all(&[b'x'; 4096])?;
    let before = snapshot(&trace)?;
    encoder.abort();
    assert_eq!(snapshot(&trace)?, before);
    assert_eq!(trace.lock().expect("owned output trace").drops, 1);
    Ok(())
}

#[test]
fn consumed_finish_preserves_the_first_error_without_drop_retry() -> io::Result<()> {
    for gzip in [false, true] {
        let trace = Arc::new(Mutex::new(Trace::default()));
        let result = if gzip {
            let mut encoder = write::GzEncoder::new(Sink(Arc::clone(&trace)), Compression::fast());
            encoder.write_all(&[b'x'; 4096])?;
            trace.lock().expect("owned output trace").fail = true;
            encoder.finish()
        } else {
            let mut encoder =
                write::ZlibEncoder::new(Sink(Arc::clone(&trace)), Compression::fast());
            encoder.write_all(&[b'x'; 4096])?;
            trace.lock().expect("owned output trace").fail = true;
            encoder.finish()
        };
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::PermissionDenied));
        let trace = trace.lock().expect("owned output trace");
        assert_eq!(trace.drops, 1);
        // Gzip already wrote its header before the refusal; zlib buffered everything.
        assert_eq!(trace.writes, if gzip { 2 } else { 1 });
    }
    Ok(())
}

#[test]
fn explicit_finish_and_ordinary_drop_preserve_supported_formats() -> io::Result<()> {
    let source = [b'x'; 4096];
    for gzip in [false, true] {
        for finish in [false, true] {
            let trace = Arc::new(Mutex::new(Trace::default()));
            if gzip {
                let mut encoder =
                    write::GzEncoder::new(Sink(Arc::clone(&trace)), Compression::fast());
                encoder.write_all(&source)?;
                if finish {
                    drop(encoder.finish()?);
                } else {
                    drop(encoder);
                }
            } else {
                let mut encoder =
                    write::ZlibEncoder::new(Sink(Arc::clone(&trace)), Compression::fast());
                encoder.write_all(&source)?;
                if finish {
                    drop(encoder.finish()?);
                } else {
                    drop(encoder);
                }
            }
            let bytes = snapshot(&trace)?.0;
            let mut decoded = Vec::new();
            if gzip {
                read::GzDecoder::new(bytes.as_slice()).read_to_end(&mut decoded)?;
            } else {
                read::ZlibDecoder::new(bytes.as_slice()).read_to_end(&mut decoded)?;
            }
            assert_eq!(decoded, source);
        }
    }
    Ok(())
}

fn encoded_source(gzip: bool, source: &[u8]) -> io::Result<Vec<u8>> {
    if gzip {
        let mut encoder = write::GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(source)?;
        encoder.finish()
    } else {
        let mut encoder = write::ZlibEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(source)?;
        encoder.finish()
    }
}

#[test]
fn decoder_abort_discards_pending_output_without_writing_or_flushing() -> io::Result<()> {
    for gzip in [false, true] {
        let encoded = encoded_source(gzip, &[b'x'; 4096])?;
        let trace = Arc::new(Mutex::new(Trace::default()));
        if gzip {
            let mut decoder = write::GzDecoder::new(Sink(Arc::clone(&trace)));
            decoder.write_all(&encoded)?;
            let before = snapshot(&trace)?;
            decoder.abort();
            assert_eq!(snapshot(&trace)?, before);
        } else {
            let mut decoder = write::ZlibDecoder::new(Sink(Arc::clone(&trace)));
            decoder.write_all(&encoded)?;
            let before = snapshot(&trace)?;
            decoder.abort();
            assert_eq!(snapshot(&trace)?, before);
        }
        assert_eq!(trace.lock().expect("owned output trace").drops, 1);
    }
    Ok(())
}

#[test]
fn decoder_consumed_finish_preserves_first_io_error_without_drop_retry() -> io::Result<()> {
    for gzip in [false, true] {
        let encoded = encoded_source(gzip, &[b'x'; 4096])?;
        let trace = Arc::new(Mutex::new(Trace::default()));
        let before;
        let result = if gzip {
            let mut decoder = write::GzDecoder::new(Sink(Arc::clone(&trace)));
            decoder.write_all(&encoded)?;
            before = trace.lock().expect("owned output trace").writes;
            trace.lock().expect("owned output trace").fail = true;
            decoder.finish()
        } else {
            let mut decoder = write::ZlibDecoder::new(Sink(Arc::clone(&trace)));
            decoder.write_all(&encoded)?;
            before = trace.lock().expect("owned output trace").writes;
            trace.lock().expect("owned output trace").fail = true;
            decoder.finish()
        };
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::PermissionDenied));
        let trace = trace.lock().expect("owned output trace");
        assert_eq!(trace.writes, before + 1);
        assert_eq!(trace.drops, 1);
    }
    Ok(())
}

#[test]
fn complete_decoder_repeated_finish_is_valid_but_truncated_eof_is_rejected() -> io::Result<()> {
    for gzip in [false, true] {
        let encoded = encoded_source(gzip, b"complete member")?;
        for truncated in [false, true] {
            let input = if truncated {
                &encoded[..encoded.len() - 1]
            } else {
                &encoded[..]
            };
            if gzip {
                let mut decoder = write::GzDecoder::new(Vec::new());
                decoder.write_all(input)?;
                if truncated {
                    assert!(decoder.finish().is_err());
                } else {
                    decoder.try_finish()?;
                    decoder.try_finish()?;
                    assert_eq!(decoder.finish()?, b"complete member");
                }
            } else {
                let mut decoder = write::ZlibDecoder::new(Vec::new());
                decoder.write_all(input)?;
                if truncated {
                    assert!(
                        matches!(decoder.finish(), Err(error) if error.kind() == io::ErrorKind::UnexpectedEof)
                    );
                } else {
                    decoder.try_finish()?;
                    decoder.try_finish()?;
                    assert_eq!(decoder.finish()?, b"complete member");
                }
            }
        }
    }
    Ok(())
}

#[test]
fn gzip_crc_error_and_header_field_limit_remain_enforced() -> io::Result<()> {
    let mut corrupted = encoded_source(true, b"checksum source")?;
    let crc_at = corrupted.len() - 8;
    corrupted[crc_at] ^= 1;
    let mut decoder = write::GzDecoder::new(Vec::new());
    decoder.write_all(&corrupted)?;
    assert!(decoder.finish().is_err());
    for length in [65535, 65536] {
        let encoder = flate2::GzBuilder::new()
            .filename(vec![b'n'; length])
            .write(Vec::new(), Compression::fast());
        let encoded = encoder.finish()?;
        let mut decoder = write::GzDecoder::new(Vec::new());
        if length == 65535 {
            decoder.write_all(&encoded)?;
            assert!(decoder.finish()?.is_empty());
        } else {
            assert!(
                matches!(decoder.write_all(&encoded), Err(error) if error.kind() == io::ErrorKind::InvalidInput)
            );
            decoder.abort();
        }
    }
    Ok(())
}

#[test]
fn consumed_flush_finish_preserves_first_error_without_drop_retry() -> io::Result<()> {
    let trace = Arc::new(Mutex::new(Trace::default()));
    let mut encoder = write::ZlibEncoder::new(Sink(Arc::clone(&trace)), Compression::fast());
    encoder.write_all(&[b'x'; 4096])?;
    let before = trace.lock().expect("owned output trace").writes;
    trace.lock().expect("owned output trace").fail = true;
    assert!(
        matches!(encoder.flush_finish(), Err(error) if error.kind() == io::ErrorKind::PermissionDenied)
    );
    let trace = trace.lock().expect("owned output trace");
    assert_eq!(trace.writes, before + 1);
    assert_eq!(trace.drops, 1);
    Ok(())
}

#[test]
fn complete_high_level_zlib_decoder_can_finish_and_reset() -> io::Result<()> {
    let first = encoded_source(false, b"first complete member")?;
    let second = encoded_source(false, b"second complete member")?;
    let mut decoder = write::ZlibDecoder::new(Vec::new());
    decoder.write_all(&first)?;
    decoder.try_finish()?;
    decoder.try_finish()?;
    assert_eq!(decoder.reset(Vec::new())?, b"first complete member");
    decoder.write_all(&second)?;
    assert_eq!(decoder.finish()?, b"second complete member");
    Ok(())
}
