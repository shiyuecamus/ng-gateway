//! Retained format and reset behavior without private allocator instrumentation.

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};
use std::io::{self, Read, Write};

#[test]
fn selected_raw_and_zlib_profiles_complete_and_reset() -> io::Result<()> {
    for zlib_header in [false, true] {
        let mut encoder = Compress::new(Compression::fast(), zlib_header);
        let mut decoder = Decompress::new(zlib_header);
        for source in [
            b"first stream".as_slice(),
            b"reset stream with different bytes",
            b"",
        ] {
            let mut encoded = Vec::with_capacity(8192);
            let status = encoder
                .compress_vec(source, &mut encoded, FlushCompress::Finish)
                .map_err(io::Error::other)?;
            assert_eq!(status, Status::StreamEnd);
            let mut decoded = Vec::with_capacity(8192);
            let status = decoder
                .decompress_vec(&encoded, &mut decoded, FlushDecompress::Finish)
                .map_err(io::Error::other)?;
            assert_eq!(status, Status::StreamEnd);
            assert_eq!(decoded, source);
            encoder.reset();
            decoder.reset(zlib_header);
        }
    }
    Ok(())
}

#[test]
fn default_fast_gzip_header_and_selected_output_remain_valid() -> io::Result<()> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(b"original representation")?;
    let encoded = encoder.finish()?;
    assert_eq!(&encoded[..10], &[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 4, 255]);
    let mut decoded = Vec::new();
    flate2::read::GzDecoder::new(encoded.as_slice()).read_to_end(&mut decoded)?;
    assert_eq!(decoded, b"original representation");
    Ok(())
}
