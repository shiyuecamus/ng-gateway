use super::*;
use ::brotli::Decompressor;
use ::zstd::stream::read::Decoder;
use flate2::read::{GzDecoder, ZlibDecoder};
use std::{convert::Infallible, error::Error, io::Read};

/// Reproducible bytes exercise incompressible inputs without ambient randomness.
fn noise(length: usize) -> Vec<u8> {
    let mut state = 0x123456789abcdef0u64;
    (0..length)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

/// Decode through the existing independent public decoder interfaces.
fn decode(format: Compression, input: &[u8]) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut decoded = Vec::new();
    match format {
        Compression::Brotli => {
            Decompressor::new(input, 16384).read_to_end(&mut decoded)?;
        }
        Compression::Gzip => {
            GzDecoder::new(input).read_to_end(&mut decoded)?;
        }
        Compression::Deflate => {
            ZlibDecoder::new(input).read_to_end(&mut decoded)?;
        }
        Compression::Zstd => {
            Decoder::new(input)?.read_to_end(&mut decoded)?;
        }
    }
    Ok(decoded)
}

#[test]
fn four_codecs_round_trip_empty_blocks_noise_and_long_history() -> Result<(), Box<dyn Error>> {
    let mut cases = vec![Vec::new(), b"a".to_vec(), vec![b'x'; 65536]];
    for length in [1023, 1024, 16383, 16384, 16385, 32768, 262144] {
        cases.push(noise(length));
    }
    let mut history = noise(256 * 1024);
    let same = history.clone();
    for _ in 0..15 {
        history.extend_from_slice(&same);
    }
    cases.push(history);
    for input in cases {
        for format in Compression::ALL {
            let root13 = ByteBudget::control_bytes().expect("test root layout");
            let budget = ByteBudget::try_new(
                root13
                    .checked_add(128 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission");
            let output = format.encode(&input, &budget, |_| Ok::<(), Infallible>(()))?;
            assert_eq!(decode(format, output.as_ref())?, input, "{format}");
            assert_eq!(
                budget.used_bytes(),
                output.data.capacity() + ByteBudget::control_bytes().expect("root layout")
            );
            drop(output);
            assert_eq!(
                budget.used_bytes(),
                ByteBudget::control_bytes().expect("root layout")
            );
        }
    }
    Ok(())
}

#[test]
fn every_codec_refuses_workspace_before_construction_and_can_recover() -> Result<(), Box<dyn Error>>
{
    let input = noise(32768);
    for format in Compression::ALL {
        let required = format.workspace_bytes(input.len())?;
        let root14 = ByteBudget::control_bytes().expect("test root layout");
        let budget =
            ByteBudget::try_new(root14.checked_add(required - 1).expect("test quota total"))
                .expect("test budget admission");
        let mut calls = 0;
        let result = format.encode(&input, &budget, |_| {
            calls += 1;
            Ok::<(), Infallible>(())
        });
        assert!(matches!(
            result,
            Err(CompressionFailure::Encoding(EncodingError::Quota(
                "codec workspace"
            )))
        ));
        assert_eq!(
            calls, 1,
            "{format}: state initialization ran before admission"
        );
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        let root15 = ByteBudget::control_bytes().expect("test root layout");
        let recovered = ByteBudget::try_new(
            root15
                .checked_add(128 * 1024 * 1024)
                .expect("test quota total"),
        )
        .expect("test budget admission");
        let output = format.encode(&input, &recovered, |_| Ok::<(), Infallible>(()))?;
        assert_eq!(decode(format, output.as_ref())?, input);
        drop(output);
        assert_eq!(
            recovered.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    Ok(())
}

#[derive(Debug, Error, PartialEq)]
#[error("original deadline generation {0}")]
struct OriginalDeadline(u64);

#[test]
fn original_checkpoint_error_survives_encoding_and_destroys_all_state() -> Result<(), Box<dyn Error>>
{
    let input = noise(262144);
    for format in Compression::ALL {
        let root16 = ByteBudget::control_bytes().expect("test root layout");
        let budget = ByteBudget::try_new(
            root16
                .checked_add(128 * 1024 * 1024)
                .expect("test quota total"),
        )
        .expect("test budget admission");
        let mut calls = 0;
        let result = format.encode(&input, &budget, |_| {
            calls += 1;
            if calls == 5 {
                Err(OriginalDeadline(913))
            } else {
                Ok(())
            }
        });
        assert!(matches!(
            result,
            Err(CompressionFailure::Checkpoint(OriginalDeadline(913)))
        ));
        assert_eq!(calls, 5, "{format}: cleanup performed implicit encoding");
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout"),
            "{format}: partial state escaped"
        );
        let output = format.encode(&input, &budget, |_| Ok::<(), Infallible>(()))?;
        assert_eq!(decode(format, output.as_ref())?, input);
        drop(output);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    Ok(())
}

#[test]
fn output_growth_refusal_preserves_old_backing_and_new_operation_recovers(
) -> Result<(), Box<dyn Error>> {
    let root17 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root17.checked_add(3600).expect("test quota total"))
        .expect("test budget admission");
    let mut output = Encoded {
        data: Vec::new(),
        lease: ByteLease::new(budget.clone()),
    };
    output.append(&[7; 1024], &mut |_| Ok::<(), Infallible>(()))?;
    assert_eq!(
        budget.used_bytes(),
        1024 + ByteBudget::control_bytes().expect("root layout")
    );
    let refused = output.append(&[8; 2048], &mut |_| Ok::<(), Infallible>(()));
    assert!(matches!(
        refused,
        Err(CompressionFailure::Encoding(EncodingError::Quota(
            "old and new output backing"
        )))
    ));
    assert_eq!(output.as_ref(), &[7; 1024]);
    assert_eq!(
        budget.used_bytes(),
        1024 + ByteBudget::control_bytes().expect("root layout")
    );
    drop(output);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    let mut next = Encoded {
        data: Vec::new(),
        lease: ByteLease::new(budget.clone()),
    };
    next.append(&[9; 3072], &mut |_| Ok::<(), Infallible>(()))?;
    assert_eq!(next.as_ref(), &[9; 3072]);
    assert_eq!(
        budget.used_bytes(),
        3072 + ByteBudget::control_bytes().expect("root layout")
    );
    drop(next);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn gzip_metadata_is_deterministic_and_crc_corruption_is_rejected() -> Result<(), Box<dyn Error>> {
    let input = noise(65536);
    let root18 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(
        root18
            .checked_add(4 * 1024 * 1024)
            .expect("test quota total"),
    )
    .expect("test budget admission");
    let first = Compression::Gzip.encode(&input, &budget, |_| Ok::<(), Infallible>(()))?;
    let second = Compression::Gzip.encode(&input, &budget, |_| Ok::<(), Infallible>(()))?;
    assert_eq!(first.as_ref(), second.as_ref());
    assert_eq!(&first.as_ref()[..10], &[31, 139, 8, 0, 0, 0, 0, 0, 4, 255]);
    let mut broken = first.as_ref().to_vec();
    let checksum = broken.len() - 8;
    broken[checksum] ^= 1;
    assert!(decode(Compression::Gzip, &broken).is_err());
    drop(first);
    drop(second);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn known_zstd_input_workspace_covers_tiers_without_universal_large_state(
) -> Result<(), Box<dyn Error>> {
    let small = Compression::Zstd.workspace_bytes(1)?;
    let large = Compression::Zstd.workspace_bytes(32 * 1024 * 1024)?;
    assert!(
        small < large,
        "known small input retained the universal workspace"
    );
    for length in [
        0,
        1,
        255,
        256,
        4095,
        4096,
        16383,
        16384,
        16385,
        131071,
        131072,
        131073,
        262143,
        262144,
        262145,
        1048576,
        32 * 1024 * 1024,
    ] {
        let input = noise(length);
        let root19 = ByteBudget::control_bytes().expect("test root layout");
        let budget = ByteBudget::try_new(
            root19
                .checked_add(128 * 1024 * 1024)
                .expect("test quota total"),
        )
        .expect("test budget admission");
        let encoded = Compression::Zstd.encode(&input, &budget, |_| Ok::<(), Infallible>(()))?;
        assert_eq!(
            decode(Compression::Zstd, encoded.as_ref())?,
            input,
            "length {length}"
        );
        assert_eq!(
            budget.used_bytes(),
            encoded.data.capacity() + ByteBudget::control_bytes().expect("root layout")
        );
        drop(encoded);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    Ok(())
}
