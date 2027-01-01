//! Application workbook bounds around the fixed public ZIP and calamine readers.

pub mod commissioning;

use crate::{
    error::DriverError,
    ui_schema::{TemplateRow, ValidatedRow},
};
use calamine::{Cell, Data, DataRef, Range, Xlsx};
use quick_xml::{events::Event, Reader as XmlReader};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fmt::Display,
    io::{
        BufReader, Error as IoError, ErrorKind as StdErrorKind, Read, Result as StdResult, Seek,
        SeekFrom,
    },
    mem, str as std_str,
};
use zip::{
    read::{ZipArchive, ZipFileEntry},
    result::ZipError,
};

/// Startup policy for a template workbook's actual input and expansion consumers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct TemplateReadLimits {
    /// Original compressed workbook bytes, before opening its ZIP directory.
    pub max_file_bytes: usize,
    /// Unique central directory entries, including unused parts and directories.
    pub max_entries: usize,
    /// Declared and actual uncompressed bytes across every archive entry.
    pub max_expanded_bytes: u64,
    /// Uncompressed bytes of any single entry, checked before decompression.
    pub max_entry_bytes: u64,
    /// Maximum per-entry uncompressed/compressed ratio, rounded upward.
    pub max_compression_ratio: u64,
    /// Workbook sheet metadata records.
    pub max_sheets: usize,
    /// One-based absolute worksheet row coordinate, including the header.
    pub max_rows: u32,
    /// One-based absolute worksheet column coordinate.
    pub max_columns: u32,
    /// Both visited cells and the eventual dense Range's rectangle.
    pub max_cells: usize,
    /// A cell's decoded UTF-8 string data.
    pub max_cell_bytes: usize,
    /// Fixed cell values plus decoded strings accumulated in one Range.
    pub max_cell_data_bytes: usize,
    /// Owned mapped JSON data, keys and values before another row is published.
    pub max_mapped_bytes: usize,
    /// Conservative schema/enum byte-visits for reading and validating all data rows.
    pub max_validation_work: usize,
    /// Retained field-error records; validation and exact totals continue after this bound.
    pub max_errors: usize,
    /// Retained diagnostic records and owned text, independent of the invalid-row count.
    pub max_error_bytes: usize,
    /// Shared-string records before calamine constructs its string table.
    pub max_shared_strings: usize,
    /// Expanded shared-string XML before its retained table is constructed.
    pub max_shared_string_bytes: u64,
    /// Style/format records before calamine constructs its style tables.
    pub max_styles: usize,
    /// Expanded style XML before its retained tables are constructed.
    pub max_style_bytes: u64,
    /// Start and empty XML elements across all archive XML parts.
    pub max_xml_nodes: usize,
    /// Element nesting in one archive XML part.
    pub max_xml_depth: usize,
    /// One validated UTF-8 XML event, before calamine constructs cell/style data.
    pub max_xml_token_bytes: usize,
}

impl Default for TemplateReadLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: 16 * 1024 * 1024,
            max_entries: 512,
            max_expanded_bytes: 128 * 1024 * 1024,
            max_entry_bytes: 64 * 1024 * 1024,
            max_compression_ratio: 256,
            max_sheets: 64,
            max_rows: 100_001,
            max_columns: 256,
            max_cells: 1_000_000,
            max_cell_bytes: 64 * 1024,
            max_cell_data_bytes: 64 * 1024 * 1024,
            max_mapped_bytes: 64 * 1024 * 1024,
            max_validation_work: 64_000_000,
            max_errors: 50,
            max_error_bytes: 128 * 1024,
            max_shared_strings: 100_000,
            max_shared_string_bytes: 16 * 1024 * 1024,
            max_styles: 4096,
            max_style_bytes: 4 * 1024 * 1024,
            max_xml_nodes: 8_000_000,
            max_xml_depth: 64,
            max_xml_token_bytes: 1024 * 1024,
        }
    }
}

impl TemplateReadLimits {
    /// Capacity floor for bounded application data and its necessary conversion peak.
    /// Opaque library/allocator control blocks and RSS are deliberately not claimed here.
    pub fn capacity_floor(&self) -> Result<usize, DriverError> {
        let overflow =
            || DriverError::ConfigurationError("template capacity arithmetic overflow".into());
        let metadata = self
            .max_shared_string_bytes
            .checked_add(self.max_style_bytes)
            .and_then(|n| n.checked_mul(4))
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(overflow)?;
        let sparse = self
            .max_cells
            .checked_mul(mem::size_of::<(u32, u32)>())
            .and_then(|n| {
                self.max_cell_data_bytes
                    .checked_mul(2)
                    .and_then(|data| n.checked_add(data))
            })
            .ok_or_else(overflow)?;
        let rows = (self.max_rows.saturating_sub(1) as usize).min(self.max_cells);
        let mapped = rows
            .checked_mul(mem::size_of::<TemplateRow>() + mem::size_of::<ValidatedRow>())
            .and_then(|n| {
                self.max_mapped_bytes
                    .checked_mul(4)
                    .and_then(|data| n.checked_add(data))
            })
            .ok_or_else(overflow)?;
        metadata
            .checked_add(sparse.max(mapped))
            .and_then(|n| n.checked_add(self.max_xml_token_bytes))
            .and_then(|n| n.checked_add(self.max_error_bytes))
            .ok_or_else(overflow)
    }

    /// Reject impossible policy without opening a workbook or allocating a Range.
    pub fn validate(&self) -> Result<(), DriverError> {
        if self.max_file_bytes == 0
            || self.max_entries == 0
            || self.max_expanded_bytes == 0
            || self.max_entry_bytes == 0
            || self.max_entry_bytes > self.max_expanded_bytes
            || self.max_compression_ratio == 0
            || self.max_sheets == 0
            || !(1..=1_048_576).contains(&self.max_rows)
            || !(1..=16_384).contains(&self.max_columns)
            || self.max_cells == 0
            || self.max_cell_bytes == 0
            || self.max_cell_data_bytes < self.max_cell_bytes
            || self.max_mapped_bytes == 0
            || self.max_validation_work == 0
            || self.max_errors == 0
            || self.max_error_bytes == 0
            || self.max_shared_strings == 0
            || self.max_shared_string_bytes == 0
            || self.max_styles == 0
            || self.max_style_bytes == 0
            || self.max_xml_nodes == 0
            || self.max_xml_depth == 0
            || self.max_xml_token_bytes == 0
        {
            return Err(DriverError::ConfigurationError(
                "invalid template workbook limits".into(),
            ));
        }
        Ok(())
    }
}

fn limit(resource: &'static str) -> DriverError {
    DriverError::ResourceExhausted {
        resource: resource.into(),
    }
}

fn invalid(message: impl Display) -> DriverError {
    DriverError::ValidationError(format!("invalid workbook: {message}"))
}

fn zip_error(error: ZipError) -> DriverError {
    invalid(format_args!("ZIP: {error}"))
}

/// Count raw records at the public directory offset before trusting the library's
/// deduplicated name view. Only APPNOTE 6.3.10 section 4.3.12 header/skip lengths
/// are read here; ZIP/ZIP64 interpretation and decompression remain in zip-rs.
/// Specification: https://pkware.cachefly.net/webdocs/casestudies/APPNOTE.TXT
fn check_directory<R: Read + Seek, F: FnMut() -> Result<(), DriverError>>(
    source: &mut R,
    directory: u64,
    source_size: u64,
    expected: usize,
    limits: &TemplateReadLimits,
    check: &mut F,
) -> Result<(), DriverError> {
    source.seek(SeekFrom::Start(directory)).map_err(invalid)?;
    let mut count = 0_usize;
    loop {
        check()?;
        let mut header = [0_u8; 46];
        source.read_exact(&mut header[..4]).map_err(invalid)?;
        if &header[..4] != b"PK\x01\x02" {
            if !matches!(&header[..4], b"PK\x05\x06" | b"PK\x06\x06" | b"PK\x05\x05") {
                return Err(invalid("unexpected central directory record"));
            }
            break;
        }
        if count >= limits.max_entries {
            return Err(limit("workbook archive entries"));
        }
        count += 1;
        source.read_exact(&mut header[4..]).map_err(invalid)?;
        let variable = [28_usize, 30, 32]
            .into_iter()
            .try_fold(0_u64, |sum, offset| {
                sum.checked_add(u64::from(u16::from_le_bytes([
                    header[offset],
                    header[offset + 1],
                ])))
            })
            .ok_or_else(|| invalid("ZIP directory length overflow"))?;
        let next = source
            .stream_position()
            .map_err(invalid)?
            .checked_add(variable)
            .filter(|position| *position <= source_size)
            .ok_or_else(|| invalid("truncated ZIP directory record"))?;
        source.seek(SeekFrom::Start(next)).map_err(invalid)?;
    }
    if count != expected {
        return Err(invalid("duplicate or inconsistent ZIP directory entries"));
    }
    Ok(())
}

fn check_entry(entry: &ZipFileEntry<'_>, names: &mut BTreeSet<String>) -> Result<(), DriverError> {
    let name = std_str::from_utf8(entry.name_raw()).map_err(invalid)?;
    if name.is_empty()
        || name.starts_with('/')
        || name.contains(['\\', '\0', ':'])
        || name
            .trim_end_matches('/')
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        || entry.is_symlink()
        || entry.encrypted()
    {
        return Err(invalid("unsafe, encrypted or noncanonical archive path"));
    }
    if !names.insert(name.to_ascii_lowercase()) {
        return Err(invalid("duplicate archive path"));
    }
    Ok(())
}

#[derive(Default)]
struct XmlCounts {
    nodes: usize,
    shared_strings: usize,
    styles: usize,
    sheets: usize,
    literals_only: bool,
}

/// Refuse a dishonest expanded size before another byte reaches an XML/native consumer.
struct EntryRead<R> {
    source: R,
    remaining: u64,
}

impl<R: Read> Read for EntryRead<R> {
    fn read(&mut self, output: &mut [u8]) -> StdResult<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            let mut extra = [0_u8; 1];
            return match self.source.read(&mut extra)? {
                0 => Ok(0),
                _ => Err(IoError::new(
                    StdErrorKind::InvalidData,
                    "ZIP expanded size exceeds its checked declaration",
                )),
            };
        }
        let count = output
            .len()
            .min(usize::try_from(self.remaining).unwrap_or(usize::MAX));
        let read = self.source.read(&mut output[..count])?;
        if read == 0 {
            return Err(IoError::new(
                StdErrorKind::UnexpectedEof,
                "ZIP expanded size is shorter than its declaration",
            ));
        }
        self.remaining -= read as u64;
        Ok(read)
    }
}

impl XmlCounts {
    fn element(
        &mut self,
        name: &[u8],
        shared: bool,
        styles: bool,
        workbook: bool,
        limits: &TemplateReadLimits,
    ) -> Result<(), DriverError> {
        self.nodes = self
            .nodes
            .checked_add(1)
            .ok_or_else(|| limit("workbook XML nodes"))?;
        if self.nodes > limits.max_xml_nodes {
            return Err(limit("workbook XML nodes"));
        }
        let (count, maximum, resource) = if shared && name == b"si" {
            (
                &mut self.shared_strings,
                limits.max_shared_strings,
                "workbook shared strings",
            )
        } else if styles && matches!(name, b"xf" | b"numFmt" | b"font" | b"fill" | b"border") {
            (&mut self.styles, limits.max_styles, "workbook styles")
        } else if workbook && name == b"sheet" {
            (&mut self.sheets, limits.max_sheets, "workbook sheets")
        } else {
            return Ok(());
        };
        *count = count.checked_add(1).ok_or_else(|| limit(resource))?;
        if *count > maximum {
            return Err(limit(resource));
        }
        Ok(())
    }
}

fn check_xml<R: Read, F: FnMut() -> Result<(), DriverError>>(
    source: R,
    name: &str,
    limits: &TemplateReadLimits,
    counts: &mut XmlCounts,
    check: &mut F,
) -> Result<(), DriverError> {
    let mut reader = XmlReader::from_reader(BufReader::new(source));
    reader.config_mut().check_end_names = true;
    let mut buffer = Vec::new();
    let (mut depth, mut roots) = (0_usize, 0_usize);
    let shared = name.ends_with("/sharedstrings.xml");
    let styles = name.ends_with("/styles.xml");
    let workbook = name.ends_with("/workbook.xml");
    loop {
        check()?;
        let event = reader.read_event_into(&mut buffer).map_err(invalid)?;
        if event.as_ref().len() > limits.max_xml_token_bytes {
            return Err(limit("workbook XML token bytes"));
        }
        if !reader.encoding().is_ascii_compatible() {
            return Err(invalid(
                "XML encoding is not supported by the workbook reader",
            ));
        }
        // quick-xml 0.42 exposes validated UTF-8 tokens. No entity is decoded
        // here or fed back to calamine's authoritative cell/model conversion.
        match event {
            Event::Start(ref element) | Event::Empty(ref element) => {
                if depth == 0 {
                    roots += 1;
                }
                if depth >= limits.max_xml_depth {
                    return Err(limit("workbook XML depth"));
                }
                // Reject cached or empty formula elements before any workbook reader can use a
                // stored result. Inspect local names so a namespace prefix cannot change the rule.
                if counts.literals_only
                    && matches!(
                        element.local_name().as_ref(),
                        "f" | "externalReference" | "externalLink"
                    )
                {
                    return Err(invalid(
                        "commissioning sheets accept only literal cells and local data",
                    ));
                }
                counts.element(
                    element.local_name().as_ref().as_bytes(),
                    shared,
                    styles,
                    workbook,
                    limits,
                )?;
                for attribute in element.attributes() {
                    let attribute = attribute.map_err(invalid)?;
                    if counts.literals_only
                        && attribute.key.as_ref() == "TargetMode"
                        && attribute.value.eq_ignore_ascii_case("external")
                    {
                        return Err(invalid("external worksheet relationships are not accepted"));
                    }
                    if shared && attribute.key.as_ref() == "uniqueCount"
                        || styles && attribute.key.as_ref() == "count"
                    {
                        let count = attribute.value.parse::<usize>().map_err(invalid)?;
                        if count
                            > if shared {
                                limits.max_shared_strings
                            } else {
                                limits.max_styles
                            }
                        {
                            return Err(limit(if shared {
                                "workbook shared strings"
                            } else {
                                "workbook styles"
                            }));
                        }
                    }
                }
                if matches!(event, Event::Start(_)) {
                    depth = depth
                        .checked_add(1)
                        .ok_or_else(|| limit("workbook XML depth"))?;
                    if depth > limits.max_xml_depth {
                        return Err(limit("workbook XML depth"));
                    }
                }
            }
            Event::End(_) => {
                depth = depth
                    .checked_sub(1)
                    .ok_or_else(|| invalid("unbalanced XML"))?;
            }
            Event::DocType(_) => return Err(invalid("DTD is not allowed in template parts")),
            Event::Text(text)
                if depth == 0 && !text.as_ref().as_bytes().iter().all(u8::is_ascii_whitespace) =>
            {
                return Err(invalid("text outside the XML document element"));
            }
            Event::GeneralRef(_) if depth == 0 => {
                return Err(invalid("entity outside the XML document element"))
            }
            Event::Eof => {
                if depth != 0 || roots != 1 {
                    return Err(invalid("incomplete XML document"));
                }
                return Ok(());
            }
            _ => {}
        }
        buffer.clear();
    }
}

/// Original schema templates and literal commissioning evidence have distinct cell policies.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Purpose {
    Template,
    Commissioning,
}

/// Check the complete original archive before calamine reads strings, styles or cells.
pub(super) fn preflight<R: Read + Seek, F: FnMut() -> Result<(), DriverError>>(
    source: &mut R,
    limits: &TemplateReadLimits,
    purpose: Purpose,
    check: &mut F,
) -> Result<(), DriverError> {
    limits.validate()?;
    check()?;
    let size = source.seek(SeekFrom::End(0)).map_err(invalid)?;
    if size > limits.max_file_bytes as u64 {
        return Err(limit("workbook file bytes"));
    }
    source.rewind().map_err(invalid)?;
    let archive = ZipArchive::new(&mut *source).map_err(zip_error)?;
    if archive.len() > limits.max_entries {
        return Err(limit("workbook archive entries"));
    }
    let count = archive.len();
    let directory = archive.central_directory_start();
    drop(archive);
    check_directory(source, directory, size, count, limits, check)?;
    source.rewind().map_err(invalid)?;
    let mut archive = ZipArchive::new(&mut *source).map_err(zip_error)?;
    let mut total = 0_u64;
    let mut names = BTreeSet::new();
    for index in 0..archive.len() {
        check()?;
        let entry = archive.by_index_data(index).map_err(zip_error)?;
        check_entry(&entry, &mut names)?;
        let size = entry.size();
        let name = std_str::from_utf8(entry.name_raw())
            .map_err(invalid)?
            .to_ascii_lowercase();
        if purpose == Purpose::Commissioning
            && (name.ends_with(".bin")
                || name.starts_with("xl/externallinks/")
                || name == "xl/connections.xml"
                || name.starts_with("xl/embeddings/"))
        {
            return Err(invalid(
                "embedded workbooks, macros and external data are not accepted",
            ));
        }
        if name.ends_with("/sharedstrings.xml") && size > limits.max_shared_string_bytes {
            return Err(limit("workbook shared-string bytes"));
        }
        if name.ends_with("/styles.xml") && size > limits.max_style_bytes {
            return Err(limit("workbook style bytes"));
        }
        total = total
            .checked_add(size)
            .ok_or_else(|| limit("workbook expanded bytes"))?;
        if size > limits.max_entry_bytes {
            return Err(limit("workbook entry bytes"));
        }
        if total > limits.max_expanded_bytes {
            return Err(limit("workbook expanded bytes"));
        }
        if size
            > entry
                .compressed_size()
                .saturating_mul(limits.max_compression_ratio)
        {
            return Err(limit("workbook compression ratio"));
        }
    }
    let mut counts = XmlCounts {
        literals_only: purpose == Purpose::Commissioning,
        ..XmlCounts::default()
    };
    for index in 0..archive.len() {
        check()?;
        let mut entry = archive.by_index(index).map_err(zip_error)?;
        let name = std_str::from_utf8(entry.name_raw())
            .map_err(invalid)?
            .to_ascii_lowercase();
        let declared_size = entry.size();
        let mut entry = EntryRead {
            source: &mut entry,
            remaining: declared_size,
        };
        let mut prefix = [0_u8; 4];
        let mut read = 0;
        while read < prefix.len() {
            let count = entry.read(&mut prefix[read..]).map_err(invalid)?;
            if count == 0 {
                break;
            }
            read += count;
        }
        if read == 4 && matches!(&prefix, b"PK\x03\x04" | b"PK\x05\x06" | b"PK\x07\x08") {
            return Err(invalid("nested archive is not a template part"));
        }
        let source = prefix[..read].chain(&mut entry);
        if name.ends_with(".xml") || name.ends_with(".rels") {
            check_xml(source, &name, limits, &mut counts, check)?;
        } else {
            let mut source = source;
            let mut block = [0_u8; 16 * 1024];
            while source.read(&mut block).map_err(invalid)? != 0 {
                check()?;
            }
        }
    }
    drop(archive);
    source.rewind().map_err(invalid)?;
    check()
}

/// Bound both sparse work and the resulting dense rectangle before Range construction.
pub(super) fn range<R: Read + Seek, F: FnMut() -> Result<(), DriverError>>(
    workbook: &mut Xlsx<R>,
    name: &str,
    limits: &TemplateReadLimits,
    check: &mut F,
) -> Result<Range<Data>, DriverError> {
    let mut reader = workbook.worksheet_cells_reader(name).map_err(invalid)?;
    let mut cells = Vec::new();
    let mut bytes = 0_usize;
    let mut low = (u32::MAX, u32::MAX);
    let mut high = (0_u32, 0_u32);
    let mut visited = 0_usize;
    while let Some(cell) = reader.next_cell().map_err(invalid)? {
        check()?;
        visited = visited
            .checked_add(1)
            .ok_or_else(|| limit("workbook cells"))?;
        if visited > limits.max_cells {
            return Err(limit("workbook cells"));
        }
        let position = cell.get_position();
        if position.0 >= limits.max_rows {
            return Err(limit("workbook rows"));
        }
        if position.1 >= limits.max_columns {
            return Err(limit("workbook columns"));
        }
        let text = match cell.get_value() {
            DataRef::String(value) | DataRef::DateTimeIso(value) | DataRef::DurationIso(value) => {
                value.len()
            }
            DataRef::SharedString(value) => value.len(),
            _ => 0,
        };
        if text > limits.max_cell_bytes {
            return Err(limit("workbook cell bytes"));
        }
        bytes = bytes
            .checked_add(mem::size_of::<Data>())
            .and_then(|n| n.checked_add(text))
            .ok_or_else(|| limit("workbook cell data bytes"))?;
        if bytes > limits.max_cell_data_bytes {
            return Err(limit("workbook cell data bytes"));
        }
        if matches!(cell.get_value(), DataRef::Empty) {
            continue;
        }
        low = (low.0.min(position.0), low.1.min(position.1));
        high = (high.0.max(position.0), high.1.max(position.1));
        let rectangle = u64::from(high.0 - low.0 + 1) * u64::from(high.1 - low.1 + 1);
        if rectangle > limits.max_cells as u64 {
            return Err(limit("workbook dense cells"));
        }
        cells
            .try_reserve(1)
            .map_err(|_| limit("workbook cell storage"))?;
        cells.push(Cell::new(position, Data::from(cell.get_value().clone())));
    }
    cells.sort_unstable_by_key(Cell::get_position);
    if cells
        .windows(2)
        .any(|pair| pair[0].get_position() == pair[1].get_position())
    {
        return Err(invalid("duplicate worksheet cell"));
    }
    check()?;
    Range::from_sparse(cells).map_err(|_| limit("workbook dense cells"))
}

#[cfg(test)]
#[path = "../../../tests/unit/ui_schema/workbook.rs"]
mod tests;
