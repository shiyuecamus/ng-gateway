//! Produce one deterministic batch of role-independent Modbus import workbooks.
#![forbid(unsafe_code)]

use anyhow::{ensure, Context, Result as AnyhowResult};
use clap::Parser;
use rustix::fs::{renameat_with, RenameFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs::{File, OpenOptions, Permissions},
    io::{self, BufWriter, ErrorKind as StdErrorKind, Read, Result as StdResult, Seek, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{self, Component, Path, PathBuf},
};
use tempfile::Builder;
use zip::{write::SimpleFileOptions, CompressionMethod, DateTime, ZipWriter};

const REQUEST_LIMIT: u64 = 4096;
const MAX_CHANNEL_POINTS: u32 = 10_000;
const SHEET: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const RELATIONS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const DOCUMENT: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const HEADINGS: [&str; 11] = [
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
];

#[derive(Parser)]
#[command(about = "Generate a registered offline workload in a new private directory")]
struct Arguments {
    #[arg(long)]
    request: PathBuf,
    #[arg(long)]
    out_dir: PathBuf,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Input {
    Dense { points: u32 },
    NamedSingle {},
    Snapshot {},
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    schema_version: u8,
    inputs: Vec<Input>,
}

#[derive(Serialize)]
struct Workbook {
    input: Input,
    channel: u32,
    point_rows: u32,
    path: String,
    bytes: u64,
    sha256: String,
}

#[derive(Serialize)]
struct Manifest {
    schema_version: u8,
    files: Vec<Workbook>,
}

fn location(path: &Path) -> AnyhowResult<PathBuf> {
    let resolved = path::absolute(path)?;
    ensure!(
        resolved
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_))),
        "Non-local file selection"
    );
    let parent = resolved.parent().context("No workload parent")?;
    ensure!(
        parent.is_dir() && parent.canonicalize()? == parent,
        "Redirected workload parent"
    );
    Ok(resolved)
}

impl Request {
    fn read(path: &Path) -> AnyhowResult<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(location(path)?)?;
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && (1..=REQUEST_LIMIT).contains(&meta.len()),
            "Invalid workload request size"
        );
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.take(REQUEST_LIMIT + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 == meta.len(), "Workload request changed");
        let request: Self = serde_json::from_slice(&bytes)?;
        let mut unique = BTreeSet::new();
        ensure!(
            request.schema_version == 1 && (1..=7).contains(&request.inputs.len()),
            "Invalid workload request"
        );
        for item in request.inputs {
            ensure!(
                !matches!(item,Input::Dense{points} if !matches!(points,1|100|1000|10000|100000))
                    && unique.insert(item),
                "Unregistered or repeated workload: {item:?}"
            );
        }
        Ok(Self {
            schema_version: 1,
            inputs: unique.into_iter().collect(),
        })
    }

    /// Never expose a partially written batch. The final name must still be free after generation.
    fn publish(&self, destination: &Path) -> AnyhowResult<Manifest> {
        let path = location(destination)?;
        let parent = path.parent().context("Missing workload parent")?;
        let name = path.file_name().context("Missing workload folder name")?;
        ensure!(
            matches!(path.symlink_metadata(),Err(error) if error.kind()==StdErrorKind::NotFound),
            "Workload destination already exists"
        );
        let owner = File::open(parent)?;
        let staging = Builder::new()
            .prefix(".modbus-batch-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(parent)?;
        let mut manifest = Manifest {
            schema_version: 1,
            files: Vec::with_capacity(16),
        };
        for &item in &self.inputs {
            let count = item.points();
            for channel in 1..=count.div_ceil(MAX_CHANNEL_POINTS) {
                manifest.files.push(item.write(staging.path(), channel)?);
            }
        }
        let mut index = File::create_new(staging.path().join("manifest.json"))?;
        serde_json::to_writer(&mut index, &manifest)?;
        index.write_all(b"\n")?;
        index.set_permissions(Permissions::from_mode(0o400))?;
        index.sync_all()?;
        File::open(staging.path())?.sync_all()?;
        let before = owner.metadata()?;
        let now = parent.symlink_metadata()?;
        ensure!(
            (before.dev(), before.ino()) == (now.dev(), now.ino()),
            "Workload parent changed"
        );
        renameat_with(
            &owner,
            staging.path().file_name().context("No staging name")?,
            &owner,
            name,
            RenameFlags::NOREPLACE,
        )?;
        let _published = staging.keep();
        owner.sync_all()?;
        Ok(manifest)
    }
}

fn main() -> AnyhowResult<()> {
    let arguments = Arguments::parse();
    let request = Request::read(&arguments.request)?;
    let manifest = request.publish(&arguments.out_dir)?;
    println!("{}", serde_json::to_string(&manifest)?);
    Ok(())
}

enum Cell<'a> {
    Text(&'a str),
    Number(u32),
}

/// Only a single row of values is retained, even at the largest registered scale.
fn row(output: &mut impl Write, number: u32, cells: &[Cell<'_>]) -> StdResult<()> {
    write!(output, r#"<row r="{number}">"#)?;
    for (letter, value) in ('A'..='K').zip(cells) {
        write!(output, r#"<c r="{letter}{number}""#)?;
        match value {
            Cell::Text(text) => {
                output.write_all(b" t=\"inlineStr\"><is><t>")?;
                let mut rest = *text;
                while let Some(at) = rest.find(['&', '<', '>']) {
                    output.write_all(&rest.as_bytes()[..at])?;
                    output.write_all(match rest.as_bytes()[at] {
                        b'&' => b"&amp;",
                        b'<' => b"&lt;",
                        _ => b"&gt;",
                    })?;
                    rest = &rest[at + 1..];
                }
                output.write_all(rest.as_bytes())?;
                output.write_all(b"</t></is></c>")?;
            }
            Cell::Number(value) => write!(output, "><v>{value}</v></c>")?,
        }
    }
    output.write_all(b"</row>")
}

impl Input {
    fn points(self) -> u32 {
        match self {
            Self::Dense { points } => points,
            Self::NamedSingle {} => 1,
            Self::Snapshot {} => 100,
        }
    }

    fn fill(self, output: &mut impl Write, channel: u32) -> StdResult<()> {
        write!(output, r#"<worksheet xmlns="{SHEET}"><sheetData>"#)?;
        row(output, 1, &HEADINGS.map(Cell::Text))?;
        for point in 0..self.points().min(MAX_CHANNEL_POINTS) {
            let slave = point / 1000 + 1;
            let address = point % 1000;
            let (device, key) = match self {
                Self::Dense { .. } => (
                    format!("Modbus reference {channel}/{slave}"),
                    format!("p{channel}-{}-{address}", slave - 1),
                ),
                Self::NamedSingle {} => (
                    "slow-sink-meter".to_owned(),
                    "slow-sink-register".to_owned(),
                ),
                Self::Snapshot {} => {
                    let name = if address < 50 {
                        "snapshot-first"
                    } else {
                        "snapshot-second"
                    };
                    let key = if matches!(address, 0 | 50) {
                        "slow-sink-register".to_owned()
                    } else {
                        format!("register-{address}")
                    };
                    (name.to_owned(), key)
                }
            };
            row(
                output,
                point + 2,
                &[
                    Cell::Text(&device),
                    Cell::Text("libmodbus"),
                    Cell::Number(slave),
                    Cell::Text(&format!("Register {address}")),
                    Cell::Text(&key),
                    Cell::Text("Telemetry"),
                    Cell::Text("UInt16"),
                    Cell::Text("Read"),
                    Cell::Text("Read Holding Registers"),
                    Cell::Number(address),
                    Cell::Number(1),
                ],
            )?;
        }
        output.write_all(b"</sheetData></worksheet>")
    }

    fn write(self, root: &Path, channel: u32) -> AnyhowResult<Workbook> {
        let path = match self {
            Self::Dense { points } => format!("dense-{points}-{channel}.xlsx"),
            Self::NamedSingle {} => "named-single-1.xlsx".into(),
            Self::Snapshot {} => "snapshot-1.xlsx".into(),
        };
        let destination = root.join(&path);
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .read(true)
            .mode(0o600)
            .open(&destination)?;
        {
            let mut zip = ZipWriter::new(BufWriter::with_capacity(64 * 1024, &mut file));
            let options = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .compression_level(Some(6))
                .unix_permissions(0o600)
                .last_modified_time(DateTime::from_date_and_time(1980, 1, 1, 0, 0, 0)?);
            zip.start_file("[Content_Types].xml", options)?;
            zip.write_all(concat!(
                r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">"#,
                r#"<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>"#,
                r#"<Default Extension="xml" ContentType="application/xml"/>"#,
                r#"<Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>"#,
                r#"<Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>"#,
                r#"<Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>"#,
                "</Types>").as_bytes())?;
            zip.start_file("_rels/.rels", options)?;
            write!(
                zip,
                r#"<Relationships xmlns="{RELATIONS}"><Relationship Id="rId1" Type="{DOCUMENT}/officeDocument" Target="xl/workbook.xml"/></Relationships>"#
            )?;
            zip.start_file("xl/workbook.xml", options)?;
            write!(
                zip,
                r#"<workbook xmlns="{SHEET}" xmlns:r="{DOCUMENT}"><sheets><sheet name="Device Points" sheetId="1" r:id="rId1"/><sheet name="__meta__" sheetId="2" state="hidden" r:id="rId2"/></sheets></workbook>"#
            )?;
            zip.start_file("xl/_rels/workbook.xml.rels", options)?;
            write!(
                zip,
                r#"<Relationships xmlns="{RELATIONS}"><Relationship Id="rId1" Type="{DOCUMENT}/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="{DOCUMENT}/worksheet" Target="worksheets/sheet2.xml"/></Relationships>"#
            )?;
            zip.start_file("xl/worksheets/sheet1.xml", options)?;
            {
                let mut out = BufWriter::with_capacity(64 * 1024, &mut zip);
                self.fill(&mut out, channel)?;
                out.flush()?;
            }
            zip.start_file("xl/worksheets/sheet2.xml", options)?;
            write!(zip, r#"<worksheet xmlns="{SHEET}"><sheetData>"#)?;
            for (i, pair) in [
                ["key", "value"],
                ["driver_type", "modbus"],
                ["boot_contract", "boot"],
                ["entity", "device-points"],
                ["locale", "en-US"],
            ]
            .into_iter()
            .enumerate()
            {
                row(&mut zip, u32::try_from(i + 1)?, &pair.map(Cell::Text))?;
            }
            zip.write_all(b"</sheetData></worksheet>")?;
            zip.finish()?.flush()?;
        }
        file.set_permissions(Permissions::from_mode(0o400))?;
        file.sync_all()?;
        file.rewind()?;
        let mut hash = Sha256::new();
        let mut buffer = [0; 64 * 1024];
        let mut bytes = 0u64;
        loop {
            let size = file.read(&mut buffer)?;
            if size == 0 {
                break;
            }
            hash.update(&buffer[..size]);
            bytes += size as u64;
        }
        ensure!(
            bytes == file.metadata()?.len()
                && destination.symlink_metadata()?.ino() == file.metadata()?.ino(),
            "Output changed"
        );
        Ok(Workbook {
            input: self,
            channel,
            point_rows: self.points().min(MAX_CHANNEL_POINTS),
            path,
            bytes,
            sha256: hex::encode(hash.finalize()),
        })
    }
}

#[cfg(test)]
#[path = "../../tests/unit/workload.rs"]
mod tests;
