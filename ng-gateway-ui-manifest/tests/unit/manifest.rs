use super::{
    UiContentHash, UiManifestDecoder, UiManifestEntry, UiManifestError, UiManifestHeader,
    UiManifestLimits, UiTreeAccumulator, UiTreeId, UiTreeSummary,
};
use crate::UiJsonCategory;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::error::Error;

fn content(bytes: &[u8]) -> UiContentHash {
    UiContentHash::from(<[u8; 32]>::from(Sha256::digest(bytes)))
}
fn record<T: Serialize>(value: &T) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut out = serde_json::to_vec(value)?;
    out.push(b'\n');
    Ok(out)
}
struct ManifestFixture {
    summary: UiTreeSummary,
    header: Vec<u8>,
    lines: Vec<Vec<u8>>,
}

fn complete(entries: &[UiManifestEntry<'_>]) -> Result<ManifestFixture, Box<dyn Error>> {
    let mut tree = UiTreeAccumulator::default();
    for entry in entries {
        tree.push(*entry)?;
    }
    let summary = tree.finish();
    let header = record(&UiManifestHeader::from(summary))?;
    let lines = entries.iter().map(record).collect::<Result<Vec<_>, _>>()?;
    Ok(ManifestFixture {
        summary,
        header,
        lines,
    })
}

#[test]
fn independent_framing_vector_and_streamed_borrowed_paths_agree() -> Result<(), Box<dyn Error>> {
    let entries = [
        UiManifestEntry {
            path: "assets/app.js",
            bytes: 17,
            sha256: content(b"const value = 1;\n"),
        },
        UiManifestEntry {
            path: "assets/测定.bin",
            bytes: 4,
            sha256: content(&[0, 255, 13, 10]),
        },
        UiManifestEntry {
            path: "empty.txt",
            bytes: 0,
            sha256: content(&[]),
        },
        UiManifestEntry {
            path: "index.html",
            bytes: 14,
            sha256: content(b"<h1>test</h1>\n"),
        },
    ];
    // Lengths are checked against the independent fixture, not inferred from
    // the output of this crate's identity implementation.
    assert_eq!(entries[0].bytes, b"const value = 1;\n".len() as u64);
    assert_eq!(entries[3].bytes, b"<h1>test</h1>\n".len() as u64);
    let ManifestFixture {
        summary,
        header,
        lines,
    } = complete(&entries)?;
    assert_eq!(
        summary.id.to_string(),
        "eca83627d33f488023fca454e118b880f26e200c68f9140f0ee3b338fe09be3f"
    );
    let mut stream = UiManifestDecoder::new(&header, summary.id, UiManifestLimits::default())?;
    for (line, expected) in lines.iter().zip(entries) {
        let actual = stream.entry(line)?;
        assert_eq!(actual, expected);
        let start = line.as_ptr() as usize;
        let pointer = actual.path.as_ptr() as usize;
        assert!(pointer >= start && pointer + actual.path.len() <= start + line.len());
    }
    assert_eq!(stream.finish()?, summary);
    Ok(())
}

#[test]
fn late_digest_mismatch_and_truncated_stream_cannot_finish() -> Result<(), Box<dyn Error>> {
    let original = [UiManifestEntry {
        path: "index.html",
        bytes: 1,
        sha256: content(b"a"),
    }];
    let ManifestFixture {
        summary,
        header,
        lines,
    } = complete(&original)?;
    let stream = UiManifestDecoder::new(&header, summary.id, UiManifestLimits::default())?;
    assert!(matches!(stream.finish(), Err(UiManifestError::Count)));
    let mut stream = UiManifestDecoder::new(&header, summary.id, UiManifestLimits::default())?;
    let changed = UiManifestEntry {
        sha256: content(b"b"),
        ..original[0]
    };
    stream.entry(&record(&changed)?)?;
    assert!(matches!(
        stream.finish(),
        Err(UiManifestError::IdentityMismatch)
    ));
    let mut stream = UiManifestDecoder::new(&header, summary.id, UiManifestLimits::default())?;
    stream.entry(&lines[0])?;
    assert!(matches!(
        stream.entry(&vec![b'x'; 1_000_000]),
        Err(UiManifestError::Limit("file count"))
    ));
    assert_eq!(stream.finish()?, summary);
    Ok(())
}

#[test]
fn rejected_entry_never_advances_order_count_or_total_ownership() -> Result<(), Box<dyn Error>> {
    let entries = [
        UiManifestEntry {
            path: "asset.js",
            bytes: 1,
            sha256: content(b"a"),
        },
        UiManifestEntry {
            path: "index.html",
            bytes: 1,
            sha256: content(b"b"),
        },
    ];
    let ManifestFixture {
        summary,
        header,
        lines,
    } = complete(&entries)?;
    let mut stream = UiManifestDecoder::new(&header, summary.id, UiManifestLimits::default())?;
    stream.entry(&lines[0])?;
    assert!(matches!(
        stream.entry(&lines[0]),
        Err(UiManifestError::Order)
    ));
    let invalid = record(&UiManifestEntry {
        path: "../escape",
        ..entries[1]
    })?;
    assert!(matches!(stream.entry(&invalid), Err(UiManifestError::Path)));
    let excessive = record(&UiManifestEntry {
        bytes: 3,
        ..entries[1]
    })?;
    assert!(matches!(
        stream.entry(&excessive),
        Err(UiManifestError::Limit("content bytes"))
    ));
    stream.entry(&lines[1])?;
    assert_eq!(stream.finish()?, summary);
    Ok(())
}

#[test]
fn bounded_record_and_encoded_total_refuse_before_untrusted_json_decode(
) -> Result<(), Box<dyn Error>> {
    let entry = UiManifestEntry {
        path: "index.html",
        bytes: 0,
        sha256: content(&[]),
    };
    let ManifestFixture {
        summary,
        header,
        lines,
    } = complete(&[entry])?;
    let limits = UiManifestLimits {
        max_path_bytes: 16,
        ..UiManifestLimits::default()
    };
    let mut stream = UiManifestDecoder::new(&header, summary.id, limits)?;
    let oversized = vec![b'x'; limits.entry_line_bytes()? + 1];
    assert!(matches!(
        stream.entry(&oversized),
        Err(UiManifestError::Limit("record bytes"))
    ));
    stream.entry(&lines[0])?;
    assert_eq!(stream.finish()?, summary);
    let limits = UiManifestLimits {
        max_manifest_bytes: header.len() + lines[0].len() - 1,
        ..limits
    };
    let mut stream = UiManifestDecoder::new(&header, summary.id, limits)?;
    assert!(matches!(
        stream.entry(&lines[0]),
        Err(UiManifestError::Limit("encoded bytes"))
    ));
    Ok(())
}

#[test]
fn diagnostics_drop_untrusted_strings_and_preserve_bounded_error_position(
) -> Result<(), Box<dyn Error>> {
    let entry = UiManifestEntry {
        path: "index.html",
        bytes: 0,
        sha256: content(&[]),
    };
    let ManifestFixture {
        summary, header, ..
    } = complete(&[entry])?;
    let mut stream = UiManifestDecoder::new(&header, summary.id, UiManifestLimits::default())?;
    let malicious = format!("{{\"{}\":0}}\n", "UNTRUSTED".repeat(500));
    let error = stream
        .entry(malicious.as_bytes())
        .err()
        .ok_or("malformed data admitted")?;
    assert!(matches!(error,UiManifestError::Json{line:1,column,..} if column>0));
    assert!(error.to_string().len() < 160);
    assert!(!error.to_string().contains("UNTRUSTED"));
    Ok(())
}

#[test]
fn schema_identity_path_and_framing_constraints_fail_closed() -> Result<(), Box<dyn Error>> {
    let entry = UiManifestEntry {
        path: "index.html",
        bytes: 0,
        sha256: content(&[]),
    };
    let ManifestFixture {
        summary,
        header,
        lines,
    } = complete(&[entry])?;
    let wrong: UiTreeId = "0".repeat(64).parse()?;
    assert!(matches!(
        UiManifestDecoder::new(&header, wrong, UiManifestLimits::default()),
        Err(UiManifestError::IdentityMismatch)
    ));
    let old = record(&UiManifestHeader {
        schema: 1,
        ..UiManifestHeader::from(summary)
    })?;
    assert!(matches!(
        UiManifestDecoder::new(&old, summary.id, UiManifestLimits::default()),
        Err(UiManifestError::Schema)
    ));
    assert!(matches!(
        UiManifestDecoder::new(
            &header[..header.len() - 1],
            summary.id,
            UiManifestLimits::default()
        ),
        Err(UiManifestError::Line)
    ));
    assert!("A".repeat(64).parse::<UiTreeId>().is_err());
    for path in [
        "",
        "/absolute",
        "a//b",
        "a/../b",
        ".hidden",
        "a/.env",
        "a:b",
        "a?b",
    ] {
        let mut stream = UiManifestDecoder::new(&header, summary.id, UiManifestLimits::default())?;
        assert!(matches!(
            stream.entry(&record(&UiManifestEntry { path, ..entry })?),
            Err(UiManifestError::Path)
        ));
    }
    // Escapes require serde_json scratch storage and cannot yield the borrowed
    // canonical path required by this format. They fail as data-shape errors
    // before the portable path validator, even for an otherwise valid spelling.
    for path in ["a\\b", "a\"b"] {
        let mut stream = UiManifestDecoder::new(&header, summary.id, UiManifestLimits::default())?;
        assert!(matches!(
            stream.entry(&record(&UiManifestEntry { path, ..entry })?),
            Err(UiManifestError::Json {
                category: UiJsonCategory::Data,
                ..
            })
        ));
    }
    let escaped = String::from_utf8(lines[0].clone())?.replace("index.html", r"\u0069ndex.html");
    let mut stream = UiManifestDecoder::new(&header, summary.id, UiManifestLimits::default())?;
    assert!(matches!(
        stream.entry(escaped.as_bytes()),
        Err(UiManifestError::Json {
            category: UiJsonCategory::Data,
            ..
        })
    ));

    let mut stream = UiManifestDecoder::new(&header, summary.id, UiManifestLimits::default())?;
    let mut extra = lines[0].clone();
    extra.extend_from_slice(b"{}\n");
    assert!(matches!(stream.entry(&extra), Err(UiManifestError::Line)));
    Ok(())
}

#[test]
fn missing_index_and_numeric_overflow_are_not_valid_complete_trees() -> Result<(), Box<dyn Error>> {
    let entry = UiManifestEntry {
        path: "asset.js",
        bytes: 0,
        sha256: content(&[]),
    };
    let ManifestFixture {
        summary,
        header,
        lines,
    } = complete(&[entry])?;
    let mut stream = UiManifestDecoder::new(&header, summary.id, UiManifestLimits::default())?;
    stream.entry(&lines[0])?;
    assert!(matches!(
        stream.finish(),
        Err(UiManifestError::MissingIndex)
    ));
    let mut accumulator = UiTreeAccumulator::default();
    accumulator.push(UiManifestEntry {
        bytes: u64::MAX,
        ..entry
    })?;
    assert!(matches!(
        accumulator.push(UiManifestEntry {
            path: "index.html",
            bytes: 1,
            sha256: content(b"x")
        }),
        Err(UiManifestError::Overflow)
    ));
    accumulator.push(UiManifestEntry {
        path: "index.html",
        bytes: 0,
        sha256: content(&[]),
    })?;
    assert_eq!(accumulator.finish().bytes, u64::MAX);
    Ok(())
}
