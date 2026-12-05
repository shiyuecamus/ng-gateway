//! Original-domain ownership for the existing Stored log-download ZIP profile.
//! Fixed headers follow APPNOTE; timestamps/descriptors/end helpers use exact ZIP9 APIs.
#![forbid(unsafe_code)]

use crc32fast::Hasher;
use ng_gateway_runtime::{
    admission::{output::Output, ByteBudget},
    allocation::Buffer,
};
use std::{
    fs::File,
    io::{Error, ErrorKind as StdErrorKind, Read, Result as StdResult, Write},
    mem,
    path::PathBuf,
};
use zip::{
    unstable::format::{
        blocks::{Zip32CentralDirectoryEnd, Zip64CentralDirectoryEndLocator},
        data_descriptor::ZipDataDescriptorBlock,
    },
    DateTime,
};

struct Entry {
    name: String,
    path: PathBuf,
    index: usize,
    offset: u64,
    size: u32,
    crc: u32,
}

/// The only retained directory array is allocated before any file/output factory.
pub(super) struct Stored {
    entries: Buffer<Entry>,
    read: Buffer<u8>,
    stamp: DateTime,
}

impl Stored {
    pub(super) fn prepare(
        original: &ByteBudget,
        inputs: Vec<(String, PathBuf)>,
        stamp: DateTime,
    ) -> StdResult<Self> {
        let mut entries = Buffer::try_with_capacity(original, inputs.len())?;
        for (index, (name, path)) in inputs.into_iter().enumerate() {
            entries.try_push_with(|| Entry {
                name,
                path,
                index,
                offset: 0,
                size: 0,
                crc: 0,
            })?;
        }
        for entry in entries.iter() {
            if entry.name.is_empty()
                || entry.name.contains(['/', '\\', '\0'])
                || entry.name.contains("..")
                || entry.name.len() > u16::MAX as usize
            {
                return Err(StdErrorKind::InvalidInput.into());
            }
        }
        entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        if entries.windows(2).any(|pair| pair[0].name == pair[1].name) {
            return Err(StdErrorKind::InvalidInput.into());
        }
        entries.sort_unstable_by_key(|entry| entry.index);
        let read = Buffer::try_new(original, 128 * 1024, |_| 0)?;
        Ok(Self {
            entries,
            read,
            stamp,
        })
    }

    pub(super) fn write_to<W: Write>(mut self, output: &mut W, owner: &Output) -> StdResult<()> {
        let mut output = Positioned {
            output,
            position: 0,
        };
        for entry in self.entries.iter_mut() {
            owner.check_output()?;
            let path = mem::take(&mut entry.path);
            let mut file = File::open(&path)?;
            drop(path);
            entry.offset = output.position;
            local(&mut output, &entry.name, self.stamp)?;
            let mut crc = Hasher::new();
            loop {
                owner.check_output()?;
                let count = file.read(&mut self.read)?;
                if count == 0 {
                    break;
                }
                let next = u64::from(entry.size)
                    .checked_add(count as u64)
                    .ok_or(StdErrorKind::Other)?;
                // Match the existing Stored options: large_file(false), no silent per-file widening.
                if next >= u64::from(u32::MAX) {
                    return Err(StdErrorKind::Other.into());
                }
                crc.update(&self.read[..count]);
                output.write_all(&self.read[..count])?;
                entry.size = next as u32;
            }
            entry.crc = crc.finalize();
            ZipDataDescriptorBlock {
                crc32: entry.crc,
                compressed_size: entry.size,
                uncompressed_size: entry.size,
            }
            .write(&mut output)?;
        }
        let start = output.position;
        for entry in self.entries.iter() {
            owner.check_output()?;
            central(&mut output, entry, self.stamp)?;
        }
        let size = output
            .position
            .checked_sub(start)
            .ok_or(StdErrorKind::InvalidData)?;
        end(&mut output, self.entries.len() as u64, start, size)?;
        // No custom Drop, finalization, flush or publication runs on an error path.
        Ok(())
    }
}

struct Positioned<'a, W> {
    output: &'a mut W,
    position: u64,
}
impl<W: Write> Write for Positioned<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        self.position
            .checked_add(bytes.len() as u64)
            .ok_or(StdErrorKind::InvalidData)?;
        let count = self.output.write(bytes)?;
        self.position += count as u64;
        Ok(count)
    }
    fn flush(&mut self) -> StdResult<()> {
        self.output.flush()
    }
}

fn flags(name: &str) -> u16 {
    8 | if name.is_ascii() { 0 } else { 1 << 11 }
}
fn u16_at(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}
fn u32_at(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}
fn u64_at(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn local<W: Write>(output: &mut W, name: &str, stamp: DateTime) -> StdResult<()> {
    let mut block = [0u8; 30];
    block[..4].copy_from_slice(b"PK\x03\x04");
    u16_at(&mut block, 4, 10);
    u16_at(&mut block, 6, flags(name));
    u16_at(&mut block, 10, stamp.timepart());
    u16_at(&mut block, 12, stamp.datepart());
    u16_at(
        &mut block,
        26,
        u16::try_from(name.len()).map_err(|_| StdErrorKind::InvalidInput)?,
    );
    output.write_all(&block)?;
    output.write_all(name.as_bytes())
}

fn central<W: Write>(output: &mut W, entry: &Entry, stamp: DateTime) -> StdResult<()> {
    let wide = entry.offset >= u64::from(u32::MAX);
    let version = if wide { 45 } else { 10 };
    let mut block = [0u8; 46];
    block[..4].copy_from_slice(b"PK\x01\x02");
    u16_at(&mut block, 4, (3 << 8) | version);
    u16_at(&mut block, 6, version);
    u16_at(&mut block, 8, flags(&entry.name));
    u16_at(&mut block, 12, stamp.timepart());
    u16_at(&mut block, 14, stamp.datepart());
    u32_at(&mut block, 16, entry.crc);
    u32_at(&mut block, 20, entry.size);
    u32_at(&mut block, 24, entry.size);
    u16_at(
        &mut block,
        28,
        u16::try_from(entry.name.len()).map_err(|_| StdErrorKind::InvalidInput)?,
    );
    u16_at(&mut block, 30, if wide { 12 } else { 0 });
    u32_at(&mut block, 38, 0o100644 << 16);
    u32_at(&mut block, 42, entry.offset.min(u64::from(u32::MAX)) as u32);
    output.write_all(&block)?;
    output.write_all(entry.name.as_bytes())?;
    if wide {
        let mut extra = [0u8; 12];
        u16_at(&mut extra, 0, 1);
        u16_at(&mut extra, 2, 8);
        u64_at(&mut extra, 4, entry.offset);
        output.write_all(&extra)?;
    }
    Ok(())
}

// Explicit completion is the only path that can publish directory/end records.
fn end<W: Write>(output: &mut W, count: u64, start: u64, size: u64) -> StdResult<()> {
    let wide = count > u64::from(u16::MAX) || start.max(size) > u64::from(u32::MAX);
    if wide {
        let mut block = [0u8; 56];
        block[..4].copy_from_slice(b"PK\x06\x06");
        u64_at(&mut block, 4, 44);
        u16_at(&mut block, 12, 45);
        u16_at(&mut block, 14, 45);
        u64_at(&mut block, 24, count);
        u64_at(&mut block, 32, count);
        u64_at(&mut block, 40, size);
        u64_at(&mut block, 48, start);
        output.write_all(&block)?;
        Zip64CentralDirectoryEndLocator {
            disk_with_central_directory: 0,
            end_of_central_directory_offset: start
                .checked_add(size)
                .ok_or(StdErrorKind::InvalidData)?,
            number_of_disks: 1,
        }
        .write(output)
        .map_err(Error::from)?;
    }
    Zip32CentralDirectoryEnd {
        disk_number: 0,
        disk_with_central_directory: 0,
        number_of_files_on_this_disk: count.min(u64::from(u16::MAX)) as u16,
        number_of_files: count.min(u64::from(u16::MAX)) as u16,
        central_directory_size: if wide { u32::MAX } else { size as u32 },
        central_directory_offset: start.min(u64::from(u32::MAX)) as u32,
        zip_file_comment: Box::new([]),
    }
    .write(output)
    .map_err(Error::from)
}

#[cfg(test)]
mod tests {
    use super::{super::tests::FixtureOutput, *};
    use std::{
        error::Error,
        fs,
        io::{
            Cursor, Error as IoError, ErrorKind as StdErrorKind, Result as StdResult, Seek,
            SeekFrom,
        },
        mem::size_of,
        path::Path,
    };
    use zip::{
        write::{SimpleFileOptions, ZipWriter},
        CompressionMethod, ZipArchive,
    };

    fn inputs(path: &Path) -> StdResult<Vec<(String, PathBuf)>> {
        let mut entries = Vec::new();
        for (name, bytes) in [
            ("z.log", b"hello\n".as_slice()),
            ("日志.log", "日志\n".as_bytes()),
            ("a.log", b"".as_slice()),
        ] {
            let file = path.join(name);
            fs::write(&file, bytes)?;
            entries.push((name.to_owned(), file));
        }
        Ok(entries)
    }

    #[test]
    fn owned_directory_preserves_original_wire_and_exact_backing_credit(
    ) -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let owner = Output::new(FixtureOutput(original.clone()))?;
        let baseline = original.used_bytes();
        let stamp = DateTime::from_date_and_time(2026, 10, 28, 12, 34, 56)?;
        let entries = inputs(directory.path())?;
        let old_vector_bytes = entries.capacity() * size_of::<(String, PathBuf)>();
        let old_payload_bytes: usize = entries
            .iter()
            .map(|(name, path)| name.capacity() + path.capacity())
            .sum();
        let count = entries.len();
        let mut expected = Vec::new();
        let mut official = ZipWriter::new_stream(&mut expected);
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .last_modified_time(stamp);
        for (name, path) in &entries {
            official.start_file(name, options)?;
            official.write_all(&fs::read(path)?)?;
        }
        official.finish()?;
        let archive = Stored::prepare(&original, entries, stamp)?;
        assert_eq!(
            original.used_bytes() - baseline,
            count * size_of::<Entry>() + 128 * 1024
        );
        assert_eq!(archive.entries[0].name, "z.log");
        println!("STORED_LAYOUT entry={} n={} old_vec={} old_nested={} new_directory={} constructor_overlap={}", size_of::<Entry>(), count, old_vector_bytes, old_payload_bytes, count * size_of::<Entry>(), old_vector_bytes + old_payload_bytes + count * size_of::<Entry>());
        let mut actual = Vec::new();
        archive.write_to(&mut actual, &owner)?;
        assert_eq!(actual, expected);
        assert_eq!(original.used_bytes(), baseline);
        let mut reader = ZipArchive::new(Cursor::new(actual))?;
        assert_eq!(&*reader.by_index(1)?.name()?, "日志.log");
        drop(owner);
        assert_eq!(original.used_bytes(), 24);
        Ok(())
    }

    #[test]
    fn directory_refuses_before_missing_file_and_recovers_after_invalid_names(
    ) -> Result<(), Box<dyn Error>> {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let baseline = original.used_bytes();
        let missing = PathBuf::from("missing-directory-admission-witness");
        let entries: Vec<_> = (0..10_000)
            .map(|index| (format!("{index:05}.log"), missing.clone()))
            .collect();
        let fill = original
            .reserve(original.limit() - original.used_bytes() - 640 * 1024)
            .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
        let full = original.used_bytes();
        assert!(Stored::prepare(&original, entries, DateTime::default())
            .is_err_and(|error| error.kind() == StdErrorKind::OutOfMemory));
        assert_eq!(original.used_bytes(), full);
        drop(fill);
        for name in ["../a.log", "a/b.log", "a\\b.log", "a\0.log", ""] {
            assert!(Stored::prepare(
                &original,
                vec![(name.to_owned(), missing.clone())],
                DateTime::default()
            )
            .is_err_and(|error| error.kind() == StdErrorKind::InvalidInput));
            assert_eq!(original.used_bytes(), baseline);
        }
        assert!(Stored::prepare(
            &original,
            vec![
                ("same.log".to_owned(), missing.clone()),
                ("same.log".to_owned(), missing)
            ],
            DateTime::default()
        )
        .is_err_and(|error| error.kind() == StdErrorKind::InvalidInput));
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn missing_later_file_never_publishes_directory_from_drop() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let first = directory.path().join("first.log");
        fs::write(&first, b"data")?;
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let owner = Output::new(FixtureOutput(original.clone()))?;
        let baseline = original.used_bytes();
        let archive = Stored::prepare(
            &original,
            vec![
                ("first.log".to_owned(), first),
                ("last.log".to_owned(), directory.path().join("removed.log")),
            ],
            DateTime::default(),
        )?;
        let mut bytes = Vec::new();
        assert!(archive
            .write_to(&mut bytes, &owner)
            .is_err_and(|error| error.kind() == StdErrorKind::NotFound));
        assert!(!bytes
            .windows(4)
            .any(|word| word == b"PK\x01\x02" || word == b"PK\x05\x06"));
        assert_eq!(original.used_bytes(), baseline);
        let empty = Stored::prepare(&original, Vec::new(), DateTime::default())?;
        let mut recovered = Vec::new();
        empty.write_to(&mut recovered, &owner)?;
        assert!(ZipArchive::new(Cursor::new(recovered))?.is_empty());
        drop(owner);
        assert_eq!(original.used_bytes(), 24);
        Ok(())
    }

    /// A virtual zero prefix tests real ZIP64 central offsets without a multi-GiB file.
    struct Prefix {
        prefix: u64,
        suffix: Cursor<Vec<u8>>,
        position: u64,
    }
    impl Read for Prefix {
        fn read(&mut self, bytes: &mut [u8]) -> StdResult<usize> {
            if self.position < self.prefix {
                let count = ((self.prefix - self.position).min(bytes.len() as u64)) as usize;
                bytes[..count].fill(0);
                self.position += count as u64;
                return Ok(count);
            }
            self.suffix.set_position(self.position - self.prefix);
            let count = self.suffix.read(bytes)?;
            self.position += count as u64;
            Ok(count)
        }
    }
    impl Seek for Prefix {
        fn seek(&mut self, from: SeekFrom) -> StdResult<u64> {
            let next = match from {
                SeekFrom::Start(value) => i128::from(value),
                SeekFrom::Current(value) => i128::from(self.position) + i128::from(value),
                SeekFrom::End(value) => {
                    i128::from(self.prefix)
                        + self.suffix.get_ref().len() as i128
                        + i128::from(value)
                }
            };
            self.position = u64::try_from(next).map_err(|_| StdErrorKind::InvalidInput)?;
            Ok(self.position)
        }
    }

    #[test]
    fn real_reader_resolves_zip64_entry_offset_and_count_without_large_input(
    ) -> Result<(), Box<dyn Error>> {
        let prefix = 1u64 << 32;
        let entry = Entry {
            name: "offset.log".to_owned(),
            path: PathBuf::new(),
            index: 0,
            offset: prefix,
            size: 0,
            crc: 0,
        };
        let stamp = DateTime::default();
        let mut bytes = Vec::new();
        local(&mut bytes, &entry.name, stamp)?;
        ZipDataDescriptorBlock {
            crc32: 0,
            compressed_size: 0,
            uncompressed_size: 0,
        }
        .write(&mut bytes)?;
        let start = prefix + bytes.len() as u64;
        central(&mut bytes, &entry, stamp)?;
        let size = prefix + bytes.len() as u64 - start;
        end(&mut bytes, 1, start, size)?;
        let mut reader = ZipArchive::new(Prefix {
            prefix,
            suffix: Cursor::new(bytes),
            position: 0,
        })?;
        let mut file = reader.by_index(0)?;
        assert_eq!(&*file.name()?, "offset.log");
        let mut output = Vec::new();
        file.read_to_end(&mut output)?;
        assert!(output.is_empty());
        let mut footer = Vec::new();
        end(&mut footer, 65_536, 0, 0)?;
        assert!(footer.starts_with(b"PK\x06\x06"));
        Ok(())
    }
}
