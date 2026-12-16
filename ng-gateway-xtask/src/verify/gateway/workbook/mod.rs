//! Validate the physical Excel import independently of the workload writer and driver schemas.
use crate::verify::{
    abi::digest,
    cargo::BenchProgram,
    evidence::{read_json, valid_hash},
    execution::{CommandSpec, RunContext},
    terminal::{ExitPolicy, ProcessFacts, TerminalState},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use quick_xml::{events::Event, Reader};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{BufReader, Read, Write},
    os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};
use zip::{CompressionMethod, DateTime, ZipArchive};

/// Uncompressed hashes of the five invariant parts of the original import, including the hidden sheet.
const MEMBERS: [(&str, &str); 6] = [
    (
        "[Content_Types].xml",
        "7f57845cef1cee4cc3cb1763ff4a33e0343cf583dc921466f1959051be1ca726",
    ),
    (
        "_rels/.rels",
        "fc5715a86467973c771fed6cf49203ed48734dcbd0f24088be6bbb6e290cd7b5",
    ),
    (
        "xl/workbook.xml",
        "1c072f5ba9e59179e9412884c5e4e7480ff4dd549ac98e60d33d2616a14629c5",
    ),
    (
        "xl/_rels/workbook.xml.rels",
        "4ba410c248f448feaa0db1d20ab1026d13625101996636af24ac6d9333ca6995",
    ),
    ("xl/worksheets/sheet1.xml", ""),
    (
        "xl/worksheets/sheet2.xml",
        "b64627e58524ab5bfe0bf019749aec984d77f5c6b4452793874c2f6214ba3e02",
    ),
];

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(in crate::verify) enum Input {
    Dense { points: u32 },
    NamedSingle {},
    Snapshot {},
}

impl Input {
    /// Derive physical boundaries separately from the writer's layout arithmetic.
    pub(super) fn layout(self) -> AnyhowResult<(u32, u32)> {
        match self {
            Self::Dense { points: 100000 } => Ok((10, 10000)),
            Self::Dense {
                points: points @ (1 | 100 | 1000 | 10000),
            } => Ok((1, points)),
            Self::Dense { .. } => anyhow::bail!("Unapproved dense workload"),
            Self::NamedSingle {} => Ok((1, 1)),
            Self::Snapshot {} => Ok((1, 100)),
        }
    }

    fn path(self, channel: u32) -> String {
        match self {
            Self::Dense { points } => format!("dense-{points}-{channel}.xlsx"),
            Self::NamedSingle {} => "named-single-1.xlsx".into(),
            Self::Snapshot {} => "snapshot-1.xlsx".into(),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Workbook {
    input: Input,
    channel: u32,
    point_rows: u32,
    path: String,
    bytes: u64,
    sha256: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema_version: u8,
    files: Vec<Workbook>,
}

struct Sheet<R> {
    xml: Reader<BufReader<R>>,
    event: Vec<u8>,
}

impl<R: Read> Sheet<R> {
    fn open(&mut self, tag: &str) -> AnyhowResult<()> {
        self.event.clear();
        ensure!(
            matches!(self.xml.read_event_into(&mut self.event)?,Event::Start(ref item) if item.as_ref()==tag),
            "Unexpected opening element; expected {tag}"
        );
        Ok(())
    }

    fn close(&mut self, name: &str) -> AnyhowResult<()> {
        self.event.clear();
        ensure!(
            matches!(self.xml.read_event_into(&mut self.event)?,Event::End(ref tag) if tag.as_ref()==name),
            "Unexpected end of {name}"
        );
        Ok(())
    }

    fn value(&mut self, cell: &str, expected: &str, numeric: bool) -> AnyhowResult<()> {
        if numeric {
            self.open(&format!("c r=\"{cell}\""))?;
            self.open("v")?;
        } else {
            self.open(&format!("c r=\"{cell}\" t=\"inlineStr\""))?;
            self.open("is")?;
            self.open("t")?;
        }
        self.event.clear();
        ensure!(
            matches!(self.xml.read_event_into(&mut self.event)?,Event::Text(ref text) if text.as_ref()==expected),
            "Wrong value at {cell}; expected {expected}"
        );
        if numeric {
            self.close("v")?;
        } else {
            self.close("t")?;
            self.close("is")?;
        }
        self.close("c")
    }

    fn check_row(&mut self, number: u32, values: [&str; 11]) -> AnyhowResult<()> {
        self.open(&format!("row r=\"{number}\""))?;
        for (column, expected) in ('A'..='K').zip(values) {
            self.value(
                &format!("{column}{number}"),
                expected,
                number != 1 && matches!(column, 'C' | 'J' | 'K'),
            )?;
        }
        self.close("row")
    }

    fn check(&mut self, book: &Workbook) -> AnyhowResult<()> {
        self.open(
            r#"worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main""#,
        )?;
        self.open("sheetData")?;
        self.check_row(
            1,
            [
                "Device Name",
                "Device Type",
                "Slave ID",
                "Name",
                "Key",
                "Type",
                "Data Type",
                "Access Mode",
                "Function Code",
                "Address",
                "Quantity",
            ],
        )?;
        let mut slave = 1;
        let mut address = 0;
        for point in 0..book.point_rows {
            if address == 1000 {
                slave += 1;
                address = 0;
            }
            let (device, key) = match book.input {
                Input::Dense { .. } => (
                    format!("Modbus reference {}/{slave}", book.channel),
                    format!("p{}-{}-{address}", book.channel, slave - 1),
                ),
                Input::NamedSingle {} => ("slow-sink-meter".into(), "slow-sink-register".into()),
                Input::Snapshot {} => {
                    let device = if point < 50 {
                        "snapshot-first"
                    } else {
                        "snapshot-second"
                    };
                    let key = match point {
                        0 | 50 => "slow-sink-register".into(),
                        _ => format!("register-{point}"),
                    };
                    (device.into(), key)
                }
            };
            self.check_row(
                point + 2,
                [
                    &device,
                    "libmodbus",
                    &slave.to_string(),
                    &format!("Register {address}"),
                    &key,
                    "Telemetry",
                    "UInt16",
                    "Read",
                    "Read Holding Registers",
                    &address.to_string(),
                    "1",
                ],
            )?;
            address += 1;
        }
        self.close("sheetData")?;
        self.close("worksheet")?;
        self.event.clear();
        ensure!(
            matches!(self.xml.read_event_into(&mut self.event)?, Event::Eof),
            "Trailing worksheet data"
        );
        Ok(())
    }
}

/// A normal ZIP32 workbook has no preamble, hidden duplicate entries, central-directory
/// padding, data descriptors or archive comment. Bound the directory before allocating it.
fn table_end(file: &File, bytes: u64) -> AnyhowResult<u64> {
    let mut end = [0; 22];
    let pos = bytes.checked_sub(22).context("Truncated workbook")?;
    file.read_exact_at(&mut end, pos)?;
    ensure!(
        end[..12] == [80, 75, 5, 6, 0, 0, 0, 0, 6, 0, 6, 0] && end[20..] == [0, 0],
        "Unexpected ZIP member count or comment"
    );
    let central = u64::from(u32::from_le_bytes(end[16..20].try_into()?));
    let length = u64::from(u32::from_le_bytes(end[12..16].try_into()?));
    ensure!(
        central + length == pos
            && length
                == MEMBERS
                    .iter()
                    .map(|(name, _)| 46 + name.len() as u64)
                    .sum::<u64>(),
        "Unsupported workbook directory"
    );
    Ok(central)
}

impl Workbook {
    fn max_bytes(&self) -> u64 {
        16384 + 128 * u64::from(self.point_rows)
    }

    fn verify(&self, base: &Path) -> AnyhowResult<()> {
        let path = base.join(&self.path);
        let input = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)?;
        let metadata = input.metadata()?;
        ensure!(
            metadata.is_file()
                && metadata.nlink() == 1
                && metadata.len() == self.bytes
                && self.bytes <= self.max_bytes()
                && path.canonicalize()? == path
                && digest(&path)? == self.sha256,
            "Replaced workbook {}",
            self.path
        );
        let start = table_end(&input, self.bytes)?;
        let mut zip = ZipArchive::new(input.try_clone()?)?;
        ensure!(
            zip.len() == 6 && zip.offset() == 0 && zip.central_directory_start() == start,
            "Unexpected workbook envelope"
        );
        let mut local = 0;
        let mut central = start;
        for (index, (name, expected)) in MEMBERS.iter().enumerate() {
            let mut entry = zip.by_index(index)?;
            let name_len = name.len() as u64;
            let mut head = vec![0; 30 + name.len()];
            input.read_exact_at(&mut head, local)?;
            let data = local + 30 + name_len;
            let size = entry.size();
            let compressed = entry.compressed_size();
            let ceiling = if expected.is_empty() {
                4096 + u64::from(self.point_rows) * 768
            } else {
                2048
            };
            ensure!(
                entry.name_raw() == name.as_bytes()
                    && entry.enclosed_name().as_deref() == Some(Path::new(name))
                    && entry.header_start() == local
                    && entry.central_header_start() == central
                    && entry.data_start() == Some(data)
                    && entry.is_file()
                    && !entry.encrypted()
                    && entry.compression() == CompressionMethod::Deflated
                    && entry.last_modified()
                        == Some(DateTime::from_date_and_time(1980, 1, 1, 0, 0, 0)?)
                    && entry.comment().is_empty()
                    && size > 0
                    && size <= ceiling
                    && compressed > 0
                    && compressed <= self.bytes
                    && head[..4] == [80, 75, 3, 4]
                    && head[6..10] == [0, 0, 8, 0]
                    && head[10..14] == [0, 0, 33, 0]
                    && head[14..18] == entry.crc32().to_le_bytes()
                    && head[18..22] == (compressed as u32).to_le_bytes()
                    && head[22..26] == (size as u32).to_le_bytes()
                    && head[26..28] == (name_len as u16).to_le_bytes()
                    && head[28..30] == [0, 0]
                    && head[30..] == *name.as_bytes(),
                "Wrong workbook member: {name}"
            );
            local = data + compressed;
            central += 46 + name_len;
            let mut bounded = (&mut entry).take(size + 1);
            if expected.is_empty() {
                let mut sheet = Sheet {
                    xml: Reader::from_reader(BufReader::new(&mut bounded)),
                    event: Vec::with_capacity(128),
                };
                sheet
                    .check(self)
                    .with_context(|| format!("Physical rows of {}", self.path))?;
            } else {
                let mut bytes = Vec::with_capacity(size as usize);
                bounded.read_to_end(&mut bytes)?;
                ensure!(
                    hex::encode(Sha256::digest(&bytes)) == *expected,
                    "Changed workbook XML: {name}"
                );
            }
            ensure!(
                bounded.limit() == 1,
                "Incorrect expanded member length: {name}"
            );
        }
        let after = path.symlink_metadata()?;
        ensure!(
            local == start
                && central + 22 == self.bytes
                && after.is_file()
                && (after.dev(), after.ino(), after.len())
                    == (metadata.dev(), metadata.ino(), metadata.len())
                && digest(&path)? == self.sha256,
            "Workbook changed during read"
        );
        Ok(())
    }
}

/// All physically different input forms registered for the standalone engineering check.
pub(in crate::verify) fn complete_set() -> BTreeSet<Input> {
    [1, 100, 1_000, 10_000, 100_000]
        .into_iter()
        .map(|points| Input::Dense { points })
        .chain([Input::NamedSingle {}, Input::Snapshot {}])
        .collect()
}

fn coordinates(requested: &BTreeSet<Input>) -> AnyhowResult<Vec<(Input, u32, u32)>> {
    ensure!(
        !requested.is_empty() && requested.len() <= 7,
        "Invalid workload selection"
    );
    let mut expected = Vec::new();
    for &kind in requested {
        let (channels, rows) = kind.layout()?;
        expected.extend((1..=channels).map(|channel| (kind, channel, rows)));
    }
    Ok(expected)
}

fn request(requested: &BTreeSet<Input>) -> AnyhowResult<Vec<u8>> {
    #[derive(Serialize)]
    struct Request<'a> {
        schema_version: u8,
        inputs: &'a BTreeSet<Input>,
    }
    Ok(serde_json::to_vec(&Request {
        schema_version: 1,
        inputs: requested,
    })?)
}

impl Manifest {
    fn sha256(&self) -> AnyhowResult<String> {
        let mut bytes = serde_json::to_vec(self)?;
        bytes.push(b'\n');
        Ok(hex::encode(Sha256::digest(&bytes)))
    }
}

/// Original workbook identities indexed by the registered input and channel.
pub(in crate::verify) struct Originals(BTreeMap<(Input, u32), String>);

impl Originals {
    pub(super) fn identity(&self, input: Input, channel: u32) -> AnyhowResult<&str> {
        self.0
            .get(&(input, channel))
            .map(String::as_str)
            .context("No workbook for physical channel")
    }
}

/// Replay the producer's terminal and the complete physical inventory without trusting local paths.
pub(in crate::verify) fn verify_record(
    proof: &Value,
    requested: &BTreeSet<Input>,
    toolchain: &str,
) -> AnyhowResult<Originals> {
    let generator = &proof["generator"];
    let expected = coordinates(requested)?;
    let manifest = Manifest {
        schema_version: 1,
        files: Vec::<Workbook>::deserialize(&proof["files"])?,
    };
    ensure!(
        manifest.files.len() == expected.len()
            && manifest.sha256()? == proof["manifest_sha256"]
            && generator["stdout_sha256"] == proof["manifest_sha256"]
            && generator["program"] == BenchProgram::GatewayWorkload.name()
            && generator["toolchain"] == toolchain
            && !toolchain.trim().is_empty()
            && generator["feature"] == "modbus"
            && generator["profile"] == "release"
            && generator["request_sha256"] == hex::encode(Sha256::digest(request(requested)?))
            && valid_hash(&generator["executable_sha256"])
            && valid_hash(&generator["events_sha256"])
            && ProcessFacts::deserialize(&generator["terminal"])?.verdict(ExitPolicy::Command)?
                == TerminalState::Passed,
        "Mismatched workload build, selection or terminal"
    );
    for (file, (kind, channel, rows)) in manifest.files.iter().zip(expected) {
        ensure!(
            file.input == kind
                && file.channel == channel
                && file.point_rows == rows
                && file.path == kind.path(channel)
                && (1..=file.max_bytes()).contains(&file.bytes)
                && valid_hash(&json!(file.sha256)),
            "Incorrect workbook coordinate or digest"
        );
    }
    Ok(Originals(
        manifest
            .files
            .into_iter()
            .map(|f| ((f.input, f.channel), f.sha256))
            .collect(),
    ))
}

/// The verified source selection, retained outside all measured windows.
pub(in crate::verify) struct Batch {
    pub(in crate::verify) proof: Value,
    base: PathBuf,
    files: BTreeMap<(Input, u32), Workbook>,
}

impl Batch {
    fn open(base: &Path, requested: &BTreeSet<Input>) -> AnyhowResult<Self> {
        ensure!(
            base.canonicalize()? == base && base.is_dir() && (1..=7).contains(&requested.len()),
            "Invalid batch directory or input count"
        );
        let expected = coordinates(requested)?;
        let index = base.join("manifest.json");
        let meta = index.symlink_metadata()?;
        ensure!(
            meta.is_file() && meta.nlink() == 1 && meta.len() <= 16384,
            "Invalid batch index"
        );
        let original = digest(&index)?;
        let manifest: Manifest = read_json(&index)?;
        ensure!(
            manifest.schema_version == 1 && manifest.files.len() == expected.len(),
            "Incomplete workload batch"
        );
        let mut files = BTreeMap::new();
        let mut names = BTreeSet::from([String::from("manifest.json")]);
        for (file, (key, channel, rows)) in manifest.files.into_iter().zip(expected) {
            ensure!(
                file.input == key
                    && file.channel == channel
                    && file.path == key.path(channel)
                    && rows == file.point_rows
                    && names.insert(file.path.clone()),
                "Unknown, duplicate or misordered workbook"
            );
            file.verify(base)?;
            files.insert((key, channel), file);
        }
        for item in fs::read_dir(base)? {
            let item = item?;
            ensure!(
                item.file_type()?.is_file()
                    && names.remove(item.file_name().to_str().context("Invalid workbook path")?),
                "Unregistered workload output"
            );
        }
        ensure!(
            names.is_empty() && original == digest(&index)?,
            "Workbook list changed during validation"
        );
        let proof = json!({"manifest_sha256":original,"files":files.values().collect::<Vec<_>>()});
        Ok(Self {
            base: base.to_owned(),
            proof,
            files,
        })
    }

    pub(super) fn retained(
        base: &Path,
        inputs: &BTreeSet<Input>,
        expected: &Value,
        toolchain: &str,
    ) -> AnyhowResult<Self> {
        verify_record(expected, inputs, toolchain)?;
        let mut batch = Self::open(base, inputs)?;
        batch.proof["generator"] = expected["generator"].clone();
        ensure!(
            batch.proof == *expected,
            "Original workbook identities changed"
        );
        Ok(batch)
    }

    /// Check the original bytes again before and after either host is allowed to use them.
    pub(in crate::verify) fn channels(&self, input: Input) -> AnyhowResult<Vec<Value>> {
        let (channels, _) = input.layout()?;
        let mut selected = Vec::new();
        for number in 1..=channels {
            let file = self
                .files
                .get(&(input, number))
                .context("Unregistered workload key")?;
            let path = self.base.join(&file.path);
            ensure!(
                path.is_file() && path.canonicalize()? == path && digest(&path)? == file.sha256,
                "Input changed between paired hosts"
            );
            selected.push(json!({"channel":number,"point_rows":file.point_rows,"path":path,"sha256":file.sha256}));
        }
        Ok(selected)
    }

    /// Build one explicitly selected graph and consume its product before another graph can replace it.
    pub(in crate::verify) fn generate(
        root: &Path,
        target: &Path,
        dir: &Path,
        requested: &BTreeSet<Input>,
        toolchain: &str,
        run: &RunContext,
    ) -> AnyhowResult<Self> {
        ensure!(
            !toolchain.is_empty() && (1..=7).contains(&requested.len()),
            "Invalid workbook feature or selection"
        );
        for input in requested {
            input.layout()?;
        }
        fs::create_dir(dir)?;
        let program = BenchProgram::GatewayWorkload;
        let product = program.build(root, target, dir, run)?;
        let tool = product.executable;
        let data = request(requested)?;
        let request = dir.join("request.json");
        File::create_new(&request)?.write_all(&data)?;
        let base = dir.join("workbooks");
        let mut generator = CommandSpec::new(&tool, dir, Duration::from_secs(120))?;
        generator.limit_output(64 * 1024)?;
        generator
            .command()
            .arg("--request")
            .arg(&request)
            .arg("--out-dir")
            .arg(&base);
        let produced = generator.run(run, &dir.join("produce"), &[])?;
        produced.require_success()?;
        let mut batch = Self::open(&base, requested)?;
        ensure!(
            digest(&tool)? == product.sha256
                && fs::read(&request)? == data
                && digest(&dir.join("build.stdout"))? == product.events_sha256
                && produced
                    .log
                    .as_ref()
                    .is_some_and(|output| batch.proof["manifest_sha256"] == output.sha256),
            "Workload input or producer changed during execution"
        );
        batch.proof["generator"] = json!({"program":program.name(),"feature":"modbus","profile":"release","toolchain":toolchain,
            "executable_sha256":product.sha256,"events_sha256":product.events_sha256,
            "request_sha256":digest(&request)?,"stdout_sha256":batch.proof["manifest_sha256"],"terminal":produced.facts});
        verify_record(&batch.proof, requested, toolchain)?;
        Ok(batch)
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/physical_workbook.rs"]
pub(in crate::verify) mod tests;
