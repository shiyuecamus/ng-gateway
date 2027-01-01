//! Strict, bounded exchange with the independent runtime drivers.
use super::receipts::SUMMARY_LIMIT;
use crate::build_artifacts;
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use ng_gateway_ui_manifest::{UiManifestDecoder, UiManifestLimits, UiTreeId, UiTreeSummary};
use serde::{
    de::{
        value::MapDeserializer, DeserializeOwned, Error as SerdeError, IgnoredAny, MapAccess,
        SeqAccess, Visitor,
    },
    Deserialize, Deserializer, Serialize,
};
use serde_json::{Map, Number, Value};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    fmt::{Formatter, Result as FmtResult},
    fs::{File, Metadata, OpenOptions},
    io::{copy, BufRead, BufReader, BufWriter, Read, Result as StdResult, Take, Write},
    iter,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Component, Path},
    str::from_utf8,
};

/// Stream original Cargo prefixes and complete sealed JSON into the same digest algorithm.
#[derive(Default)]
pub(crate) struct Transcript(Sha256);

impl Write for Transcript {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

impl Transcript {
    /// Digest the established compact JSON projection without buffering a second serialized tree.
    pub(super) fn compact(value: &impl Serialize) -> AnyhowResult<String> {
        let mut hash = Self::default();
        {
            let mut writer = BufWriter::new(&mut hash);
            serde_json::to_writer(&mut writer, value)?;
            writer.flush()?;
        }
        Ok(hash.finish())
    }

    pub(crate) fn finish(self) -> String {
        hex::encode(self.0.finalize())
    }
}

/// Preserve field uniqueness even for diagnostic and dynamically keyed reports.
struct Unique(Value);

struct UniqueVisitor;

/// Reader-backed JSON never borrows input strings. With arbitrary_precision,
/// serde_json can still supply its own static key for a numeric token.
#[derive(Deserialize)]
#[serde(transparent)]
struct Member<'a>(#[serde(borrow)] Cow<'a, str>);

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        input.deserialize_any(UniqueVisitor)
    }
}
impl<'de> Visitor<'de> for UniqueVisitor {
    type Value = Unique;
    fn expecting(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str("JSON with unique object members")
    }
    fn visit_bool<E>(self, value: bool) -> Result<Unique, E> {
        Ok(Unique(Value::Bool(value)))
    }
    fn visit_i64<E>(self, value: i64) -> Result<Unique, E> {
        Ok(Unique(value.into()))
    }
    fn visit_u64<E>(self, value: u64) -> Result<Unique, E> {
        Ok(Unique(value.into()))
    }
    fn visit_f64<E>(self, value: f64) -> Result<Unique, E> {
        Ok(Unique(value.into()))
    }
    fn visit_str<E>(self, value: &str) -> Result<Unique, E> {
        Ok(Unique(value.into()))
    }
    fn visit_unit<E>(self) -> Result<Unique, E> {
        Ok(Unique(Value::Null))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut values: A) -> Result<Unique, A::Error> {
        let mut array = Vec::new();
        while let Some(Unique(item)) = values.next_element()? {
            array.push(item);
        }
        Ok(Unique(Value::Array(array)))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut values: A) -> Result<Unique, A::Error> {
        let mut map = Map::new();
        while let Some(Member(field)) = values.next_key()? {
            let key = match field {
                Cow::Borrowed(tag) => {
                    let token = values.next_value::<String>()?;
                    if !map.is_empty() || values.next_key::<IgnoredAny>()?.is_some() {
                        return Err(A::Error::custom("Ambiguous JSON number"));
                    }
                    // Let Number authenticate the codec's key and literal. No
                    // input-supplied member can enter this branch.
                    let entry = iter::once((tag, token));
                    let number = Number::deserialize(MapDeserializer::<_, A::Error>::new(entry))?;
                    if !number.as_f64().is_some_and(f64::is_finite) {
                        return Err(A::Error::custom("Non-finite JSON number"));
                    }
                    return Ok(Unique(Value::Number(number)));
                }
                Cow::Owned(key) => key,
            };
            // A later typed decoding step must not reinterpret an actual object
            // as one of serde_json's in-band number or raw-value representations.
            if matches!(
                key.as_str(),
                "$serde_json::private::Number" | "$serde_json::private::RawValue"
            ) {
                return Err(A::Error::custom("Reserved JSON member in evidence"));
            }
            if map.contains_key(&key) {
                return Err(A::Error::custom(format!("Duplicate input field: {key}")));
            }
            map.insert(key, values.next_value::<Unique>()?.0);
        }
        Ok(Unique(Value::Object(map)))
    }
}

/// Borrow a canonical digest without retaining the entire report.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub(crate) struct Fingerprint<'a>(&'a str);

impl<'a, 'de: 'a> Deserialize<'de> for Fingerprint<'a> {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        let text = <&'de str>::deserialize(input)?;
        if !build_artifacts::is_sha256(text) {
            return Err(D::Error::custom("Missing canonical SHA-256"));
        }
        Ok(Self(text))
    }
}

impl<'a> From<Fingerprint<'a>> for &'a str {
    fn from(value: Fingerprint<'a>) -> Self {
        value.0
    }
}

impl<'a> TryFrom<&'a Value> for Fingerprint<'a> {
    type Error = AnyhowError;
    fn try_from(value: &'a Value) -> AnyhowResult<Self> {
        Self::deserialize(value).context("Missing canonical SHA-256")
    }
}

pub(crate) fn valid_hash(value: &Value) -> bool {
    value.as_str().is_some_and(build_artifacts::is_sha256)
}

/// Retain the unique-key visitor's own tree when the consumer needs a JSON document.
pub(super) fn decode_value(stream: impl Read) -> AnyhowResult<Value> {
    let Unique(value) = serde_json::from_reader(stream)?;
    Ok(value)
}

pub(crate) fn decode<T: DeserializeOwned>(stream: impl Read) -> AnyhowResult<T> {
    Ok(serde_json::from_value(decode_value(stream)?)?)
}

pub(super) const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ROW: u64 = 1024 * 1024;

/// Open a canonical artifact without traversing redirected parents. Darwin
/// can enforce the entire path in the same syscall as the descriptor pin.
pub(crate) fn open_input(path: &Path, limit: u64) -> AnyhowResult<(File, Metadata)> {
    ensure!(
        path.is_absolute()
            && !path
                .components()
                .any(|part| matches!(part, Component::ParentDir)),
        "Noncanonical artifact {}",
        path.display()
    );
    #[cfg(target_os = "macos")]
    let links = libc::O_NOFOLLOW_ANY;
    #[cfg(not(target_os = "macos"))]
    let links = {
        ensure!(
            path.canonicalize()? == path,
            "Redirected input {}",
            path.display()
        );
        libc::O_NOFOLLOW
    };
    open_regular(path, limit, links)
}

/// Ordinary local files may live below a system temporary-directory alias.
fn open_regular(path: &Path, limit: u64, links: i32) -> AnyhowResult<(File, Metadata)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(links | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("Open evidence {}", path.display()))?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= limit,
        "Oversized or non-regular evidence: {}",
        path.display()
    );
    Ok((file, metadata))
}

/// Reject a same-length replacement as well as an in-place write during streaming.
pub(crate) fn unchanged(path: &Path, before: &Metadata) -> AnyhowResult<()> {
    let after = path.symlink_metadata()?;
    let identity = |m: &Metadata| {
        (
            m.dev(),
            m.ino(),
            m.len(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
        )
    };
    ensure!(
        after.is_file() && identity(before) == identity(&after),
        "Evidence changed during read: {}",
        path.display()
    );
    Ok(())
}

/// A single bounded descriptor supplies both the decoder (or archive copy)
/// and the digest. Read-ahead is hashed in blocks, outside the JSON visitor.
pub(crate) struct ObservedInput<'a> {
    path: &'a Path,
    file: Take<File>,
    before: Metadata,
    hash: Transcript,
}

/// The file observed during local assembly. A downstream signer must still
/// reopen it and check both the content and physical identity.
pub(crate) struct Original {
    pub(crate) sha256: String,
    pub(crate) metadata: Metadata,
}

impl<'a> ObservedInput<'a> {
    pub(crate) fn open(path: &'a Path, limit: u64) -> AnyhowResult<Self> {
        let (file, before) = open_input(path, limit)?;
        let bound = before
            .len()
            .checked_add(1)
            .context("Unbounded input length")?;
        Ok(Self {
            path,
            file: file.take(bound),
            before,
            hash: Transcript::default(),
        })
    }

    pub(crate) fn finish(self) -> AnyhowResult<Original> {
        ensure!(
            self.file.limit() == 1,
            "Short or extended input {}",
            self.path.display()
        );
        unchanged(self.path, &self.before)?;
        Ok(Original {
            sha256: self.hash.finish(),
            metadata: self.before,
        })
    }

    /// Reader decoding enforces EOF, the original byte limit and nested key uniqueness.
    pub(crate) fn json(path: &'a Path, limit: u64) -> AnyhowResult<(Value, Original)> {
        let mut stream = Self::open(path, limit)?;
        let data = decode_value(BufReader::new(&mut stream))
            .with_context(|| format!("Decode {}", path.display()))?;
        Ok((data, stream.finish()?))
    }
}

impl Read for ObservedInput<'_> {
    fn read(&mut self, buf: &mut [u8]) -> StdResult<usize> {
        let read = self.file.read(buf)?;
        self.hash.write_all(&buf[..read])?;
        Ok(read)
    }
}

impl Original {
    pub(super) fn recheck(&self, path: &Path) -> AnyhowResult<()> {
        ensure!(
            path.canonicalize()? == path
                && regular_digest(path, self.metadata.len())? == self.sha256,
            "Changed original {}",
            path.display()
        );
        unchanged(path, &self.metadata)
    }
}

/// Pin a regular file and hash exactly the bytes present at open, even during replay.
pub(crate) fn regular_digest(path: &Path, limit: u64) -> AnyhowResult<String> {
    let (file, metadata) = open_regular(path, limit, libc::O_NOFOLLOW)?;
    let mut hash = Transcript::default();
    let count = copy(&mut file.take(metadata.len()), &mut hash)?;
    unchanged(path, &metadata)?;
    ensure!(
        count == metadata.len(),
        "Truncated original {}",
        path.display()
    );
    Ok(hash.finish())
}

/// Snapshot a small original once when approval and decoding must see the same bytes.
pub(crate) fn bounded_bytes(path: &Path, limit: u64) -> AnyhowResult<Vec<u8>> {
    let (mut file, metadata) = open_regular(path, limit, libc::O_NOFOLLOW)?;
    let mut bytes = vec![0; usize::try_from(metadata.len())?];
    file.read_exact(&mut bytes)?;
    unchanged(path, &metadata)?;
    Ok(bytes)
}

/// Original manifest lines bind the portable file inventory to the externally selected UI.
#[derive(Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct UiManifest(String);

impl UiManifest {
    pub(super) fn read(store: &Path, tree: UiTreeId) -> AnyhowResult<Self> {
        let path = store.join(format!("manifests/{tree}.jsonl"));
        ensure!(
            path.canonicalize()? == path,
            "Redirected selected UI manifest"
        );
        let limit = UiManifestLimits::default().max_manifest_bytes as u64;
        let (file, metadata) = open_input(&path, limit)?;
        let mut lines = String::new();
        file.take(metadata.len() + 1).read_to_string(&mut lines)?;
        ensure!(
            lines.len() as u64 == metadata.len(),
            "Incomplete selected UI manifest"
        );
        unchanged(&path, &metadata)?;
        Ok(Self(lines))
    }

    /// Reconstruct the independent verify-ui transcript from the selected object.
    pub(super) fn transcript(summary: UiTreeSummary) -> String {
        format!(
            "UI {} verified: {} files, {} content bytes\n",
            summary.id, summary.files, summary.bytes
        )
    }

    pub(super) fn verify(&self, expected: UiTreeId) -> AnyhowResult<UiTreeSummary> {
        let mut lines = self.0.split_inclusive('\n');
        let mut decoder = UiManifestDecoder::new(
            lines.next().context("Missing UI manifest")?.as_bytes(),
            expected,
            UiManifestLimits::default(),
        )?;
        for line in lines {
            decoder.entry(line.as_bytes())?;
        }
        let summary = decoder.finish()?;
        ensure!(summary.id == expected, "Substituted UI tree");
        Ok(summary)
    }
}

/// Authenticate the exact bytes to be decoded. The seal comes from a different job.
pub(super) fn read_sealed_summary(path: &Path, expected: &str) -> AnyhowResult<Value> {
    ensure!(
        build_artifacts::is_sha256(expected) && path.canonicalize()? == path,
        "Invalid qualification identity or path"
    );
    let (mut file, metadata) = open_input(path, SUMMARY_LIMIT)?;
    let mut original = vec![0; usize::try_from(metadata.len())?];
    file.read_exact(&mut original)?;
    ensure!(
        hex::encode(Sha256::digest(&original)) == expected,
        "{} differs from its workflow output",
        path.display()
    );
    let record = decode_value(original.as_slice())
        .with_context(|| format!("Decode authenticated artifact {}", path.display()))?;
    unchanged(path, &metadata)?;
    Ok(record)
}

pub(crate) fn read_json<T: DeserializeOwned>(path: &Path) -> AnyhowResult<T> {
    let (stream, metadata) = open_regular(path, MAX_BYTES, libc::O_NOFOLLOW)?;
    let result = decode(BufReader::new(stream.take(metadata.len() + 1)))
        .with_context(|| format!("Decode {}", path.display()))?;
    unchanged(path, &metadata)?;
    Ok(result)
}

/// Never allocate a whole trace. Enforce a bound on a growing file and each individual record.
pub(crate) fn records(
    path: &Path,
    visit: impl FnMut(usize, &str) -> AnyhowResult<()>,
) -> AnyhowResult<()> {
    bounded_records(path, MAX_BYTES, MAX_ROW, visit)
}

pub(super) fn bounded_records(
    path: &Path,
    byte_limit: u64,
    row_limit: u64,
    mut visit: impl FnMut(usize, &str) -> AnyhowResult<()>,
) -> AnyhowResult<()> {
    let (file, metadata) = open_regular(path, byte_limit, libc::O_NOFOLLOW)?;
    let mut stream = BufReader::new(file);
    let mut row = Vec::new();
    let (mut line, mut bytes) = (0, 0u64);
    loop {
        row.clear();
        let n = (&mut stream)
            .take(row_limit + 1)
            .read_until(b'\n', &mut row)?;
        if n == 0 {
            break;
        }
        line += 1;
        bytes += n as u64;
        ensure!(
            bytes <= byte_limit && n as u64 <= row_limit && row.pop() == Some(b'\n'),
            "Incomplete or oversized observation {}:{line}",
            path.display()
        );
        visit(line, from_utf8(&row)?).with_context(|| format!("{}:{line}", path.display()))?;
    }
    ensure!(
        bytes == metadata.len(),
        "Trace changed while being consumed: {}",
        path.display()
    );
    unchanged(path, &metadata)
}

#[cfg(test)]
mod tests {
    use super::{bounded_records, decode, read_json, ObservedInput, Transcript, MAX_BYTES};
    use anyhow::Result as AnyhowResult;
    use serde_json::Value;
    use sha2::{Digest, Sha256};
    use std::{
        fs::{self, OpenOptions},
        io::{self, Read, Write},
        os::unix::fs::symlink,
        process::Command,
    };

    /// Feature unification must not turn durations into maps or allow a record
    /// to impersonate a scalar through a serializer's internal representation.
    #[test]
    fn decimal_durations_and_literal_object_keys_stay_distinct() -> AnyhowResult<()> {
        let raw = br#"{"elapsed_seconds":0.010328541,"count":18446744073709551615,"series":[1.25,3e-4,-2.875]}"#;
        let sample: Value = decode(raw.as_slice())?;
        assert_eq!(sample["elapsed_seconds"].as_f64(), Some(0.010328541));
        assert_eq!(sample["count"].as_u64(), Some(u64::MAX));
        assert_eq!(sample["series"][0].as_f64(), Some(1.25));
        assert_eq!(sample["series"][1].as_f64(), Some(0.0003));
        assert_eq!(sample["series"][2].as_f64(), Some(-2.875));
        assert_eq!(decode::<f64>(b"1.25".as_slice())?, 1.25);
        assert!(decode::<u64>(b"18446744073709551616".as_slice()).is_err());
        assert!(decode::<f64>(b"1e999".as_slice()).is_err());
        for invalid in [
            r#"{"nested":{"sample":1.25,"samp\u006ce":3.0}}"#,
            r#"{"$serde_json::private::Number":"1.25"}"#,
            r#"{"duration":{"\u0024serde_json::private::Number":"0.1"}}"#,
            r#"{"$serde_json::private::RawValue":"true"}"#,
            r#"{"samples":[1.0,{"value":1,"value":2}]}"#,
        ] {
            assert!(
                decode::<Value>(invalid.as_bytes()).is_err(),
                "Accepted {invalid}"
            );
        }
        Ok(())
    }

    /// Raw originals may differ in spacing and key order. Only compact Gate
    /// projections are signed in the local serializer's canonical order.
    #[test]
    fn the_decoder_and_signature_observe_the_same_complete_bytes() -> AnyhowResult<()> {
        let owner = tempfile::tempdir()?;
        let root = owner.path().canonicalize()?;
        let file = root.join("report.json");
        let raw = br#" { "z":18446744073709551615, "a":"\u0061", "n":0.125, "b":[0,null] } "#;
        fs::write(&file, raw)?;
        let (row, original) = ObservedInput::json(&file, raw.len() as u64)?;
        assert_eq!(original.metadata.len(), raw.len() as u64);
        assert_eq!(original.sha256, hex::encode(Sha256::digest(raw)));
        let compact = serde_json::to_vec(&row)?;
        assert_ne!(compact, raw);
        assert_eq!(
            Transcript::compact(&row)?,
            hex::encode(Sha256::digest(compact))
        );
        let fixed = br#"{"coverage":"complete","detail":null,"values":[0,18446744073709551615]}"#;
        let reference: Value = decode(fixed.as_slice())?;
        assert_eq!(
            Transcript::compact(&reference)?,
            hex::encode(Sha256::digest(fixed))
        );
        original.recheck(&file)?;
        assert!(ObservedInput::json(&file, raw.len() as u64 - 1).is_err());
        let other = root.join("other");
        fs::write(&other, raw)?;
        fs::rename(&other, &file)?;
        assert!(
            original.recheck(&file).is_err(),
            "Identical bytes in a different file"
        );
        let (_, observed) = ObservedInput::json(&file, MAX_BYTES)?;
        let mut replaced = *raw;
        let key = replaced
            .iter_mut()
            .find(|byte| **byte == b'z')
            .expect("Fixture key z");
        *key = b'x';
        fs::write(&file, replaced)?;
        assert!(observed.recheck(&file).is_err());
        let (_, observed) = ObservedInput::json(&file, MAX_BYTES)?;
        OpenOptions::new()
            .append(true)
            .open(&file)?
            .write_all(b" ")?;
        assert!(observed.recheck(&file).is_err());
        let mut input = ObservedInput::open(&file, MAX_BYTES)?;
        let mut prefix = [0; 3];
        input.read_exact(&mut prefix)?;
        assert!(
            input.finish().is_err(),
            "A valid prefix is not a complete observation"
        );
        let mut input = ObservedInput::open(&file, MAX_BYTES)?;
        OpenOptions::new().write(true).open(&file)?.set_len(2)?;
        io::copy(&mut input, &mut io::sink())?;
        assert!(input.finish().is_err());
        for invalid in [
            "{}[]",
            "null true",
            "{",
            "",
            r#"{"child":[{"a":1,"\u0061":2}]}"#,
            r#"{"$serde_json::private::RawValue":"[]"}"#,
        ] {
            fs::write(&file, invalid)?;
            assert!(ObservedInput::json(&file, MAX_BYTES).is_err(), "{invalid}");
        }
        let alias = root.join("redirect");
        symlink(&root, &alias)?;
        fs::write(&file, b"{}")?;
        assert!(ObservedInput::json(&alias.join("report.json"), MAX_BYTES).is_err());
        let fifo = root.join("pipe");
        assert!(Command::new("mkfifo").arg(&fifo).status()?.success());
        assert!(ObservedInput::json(&fifo, MAX_BYTES).is_err());
        owner.close()?;
        Ok(())
    }

    /// A path alias cannot attest the bytes of a different job.
    #[test]
    fn redirected_result_and_incomplete_rows_are_rejected() -> AnyhowResult<()> {
        let root = tempfile::tempdir()?;
        let file = root.path().join("source.json");
        let redirected = root.path().join("terminal.json");
        fs::write(&file, b"{\"passed\":true}\n")?;
        symlink(&file, &redirected)?;
        assert!(read_json::<Value>(&file)?["passed"] == true);
        assert!(read_json::<Value>(&redirected).is_err());
        assert!(bounded_records(&redirected, 128, 32, |_, _| Ok(())).is_err());
        for original in [b"123456789\n".as_slice(), b"12345678", b"\xff\n"] {
            fs::write(&file, original)?;
            assert!(bounded_records(&file, 128, 8, |_, _| Ok(())).is_err());
        }
        fs::write(&file, b"{\"a\":1,\"a\":2}")?;
        assert!(read_json::<Value>(&file).is_err());
        fs::write(&file, b"1234567\n")?;
        bounded_records(&file, 8, 8, |n, row| {
            assert_eq!((n, row), (1, "1234567"));
            Ok(())
        })?;
        Ok(())
    }
}
