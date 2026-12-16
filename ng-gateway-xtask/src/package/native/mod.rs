//! Closed packaging target set and bounded checks of the loader-visible image.
use anyhow::{ensure, Context, Result as AnyhowResult};
use clap::{builder::PossibleValue, ValueEnum};
use goblin::{
    elf::{
        dynamic::{DF_1_PIE, DT_FLAGS_1, DT_NULL},
        header::{ELFOSABI_LINUX, ELFOSABI_NONE, EM_AARCH64, EM_X86_64, ET_DYN, ET_EXEC},
        program_header::{PF_X, PT_DYNAMIC, PT_INTERP, PT_LOAD},
    },
    elf64::{
        header::Header,
        program_header::{ProgramHeader, SIZEOF_PHDR},
    },
    mach::{
        constants::VM_PROT_EXECUTE,
        cputype::{CPU_TYPE_ARM64, CPU_TYPE_X86_64},
        header::{Header64, MH_DYLIB, MH_EXECUTE, MH_MAGIC_64, SIZEOF_HEADER_64},
        load_command::{
            BuildVersionCommand, DylibCommand, EntryPointCommand, LoadCommandHeader,
            SegmentCommand64, LC_BUILD_VERSION, LC_ID_DYLIB, LC_MAIN, LC_SEGMENT_64,
            LC_VERSION_MIN_MACOSX, PLATFORM_MACOS, SIZEOF_ENTRY_POINT_COMMAND, SIZEOF_SECTION_64,
            SIZEOF_SEGMENT_COMMAND_64,
        },
    },
};
use scroll::{Pread, LE};
use serde::{de::Error as DeserializeError, Deserialize, Deserializer, Serialize, Serializer};
use std::{
    env::consts::{ARCH, OS},
    io::{Read, Seek, SeekFrom},
};

/// No implicit host selection and no fat or unregistered target combinations.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) enum Target {
    MacArm,
    MacIntel,
    LinuxArm,
    LinuxIntel,
}

impl Serialize for Target {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.triple())
    }
}

impl<'de> Deserialize<'de> for Target {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        let triple = String::deserialize(input)?;
        Self::from_str(&triple, false).map_err(DeserializeError::custom)
    }
}

/// A PIE executable and a plugin can both be ET_DYN.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ImageKind {
    Program,
    Library,
}

/// Bound the amount of object metadata read independently of the image's size.
const TABLE_LIMIT: u64 = 1024 * 1024;

impl ValueEnum for Target {
    fn value_variants<'a>() -> &'a [Self] {
        &Self::ALL
    }
    fn to_possible_value(&self) -> Option<PossibleValue> {
        Some(PossibleValue::new(self.triple()))
    }
}

impl Target {
    /// Supported build, loader and packaging destinations.
    pub(crate) const ALL: [Self; 4] = [
        Self::MacArm,
        Self::MacIntel,
        Self::LinuxArm,
        Self::LinuxIntel,
    ];

    /// Only the two independently installed Linux targets belong to an OCI index.
    pub(crate) const LINUX: [Self; 2] = [Self::LinuxIntel, Self::LinuxArm];

    pub(crate) fn platform(self) -> AnyhowResult<&'static str> {
        match self {
            Self::LinuxArm => Ok("linux/arm64"),
            Self::LinuxIntel => Ok("linux/amd64"),
            Self::MacArm | Self::MacIntel => {
                anyhow::bail!("Linux installation on another platform")
            }
        }
    }

    /// Debian, OCI and Homebrew use the distribution spelling of an architecture.
    pub(crate) const fn package_arch(self) -> &'static str {
        match self {
            Self::MacArm | Self::LinuxArm => "arm64",
            Self::MacIntel | Self::LinuxIntel => "amd64",
        }
    }

    pub(crate) fn architecture(self) -> AnyhowResult<&'static str> {
        ensure!(self.linux(), "Missing Linux architecture");
        Ok(self.package_arch())
    }

    pub(crate) fn machine(self) -> &'static str {
        match self {
            Self::LinuxArm => "aarch64",
            Self::MacArm => "arm64",
            Self::LinuxIntel | Self::MacIntel => "x86_64",
        }
    }

    /// Select the unique Cargo host from the original verbose compiler output.
    pub(crate) fn compiler_host(version: &str) -> AnyhowResult<Self> {
        let mut hosts = version
            .lines()
            .filter_map(|line| line.strip_prefix("host: "));
        let triple = hosts.next().context("No compiler host")?;
        ensure!(hosts.next().is_none(), "Ambiguous compiler host");
        Self::ALL
            .into_iter()
            .find(|t| t.triple() == triple)
            .context("Unsupported compiler host")
    }

    /// Require exactly one supported native loader for a host-side program.
    pub(crate) fn host() -> AnyhowResult<Self> {
        Self::ALL
            .into_iter()
            .find(|target| target.native())
            .context("No supported native loader")
    }

    /// The exact Cargo target name, also used as the platform evidence key.
    pub(crate) const fn triple(self) -> &'static str {
        match self {
            Self::MacArm => "aarch64-apple-darwin",
            Self::MacIntel => "x86_64-apple-darwin",
            Self::LinuxArm => "aarch64-unknown-linux-gnu",
            Self::LinuxIntel => "x86_64-unknown-linux-gnu",
        }
    }

    /// Select the correct loader and dynamic library suffix.
    pub(crate) const fn linux(self) -> bool {
        matches!(self, Self::LinuxArm | Self::LinuxIntel)
    }

    /// A cross build must provide independent execution evidence on the requested target.
    pub(crate) fn native(self) -> bool {
        matches!(
            (self, OS, ARCH),
            (Self::MacArm, "macos", "aarch64")
                | (Self::MacIntel, "macos", "x86_64")
                | (Self::LinuxArm, "linux", "aarch64")
                | (Self::LinuxIntel, "linux", "x86_64")
        )
    }

    /// Check the same opened file that the caller will hash and copy.
    pub(crate) fn verify(self, file: &mut (impl Read + Seek), kind: ImageKind) -> AnyhowResult<()> {
        let len = file.seek(SeekFrom::End(0))?;
        ensure!(len >= 64, "Truncated {} image", self.triple());
        file.rewind()?;
        let mut header = [0; 64];
        file.read_exact(&mut header)?;
        match self {
            Self::LinuxArm => elf(file, len, &header, EM_AARCH64, kind),
            Self::LinuxIntel => elf(file, len, &header, EM_X86_64, kind),
            Self::MacArm => mach(file, len, &header, CPU_TYPE_ARM64, kind),
            Self::MacIntel => mach(file, len, &header, CPU_TYPE_X86_64, kind),
        }
        .with_context(|| format!("Invalid {kind:?} image for {}", self.triple()))?;
        file.rewind()?;
        Ok(())
    }
}

/// Reject wraparound, sparse out-of-file claims and oversized metadata before allocating.
fn region(
    file: &mut (impl Read + Seek),
    len: u64,
    offset: u64,
    size: u64,
) -> AnyhowResult<Vec<u8>> {
    ensure!(
        (1..=TABLE_LIMIT).contains(&size) && offset.checked_add(size).is_some_and(|n| n <= len),
        "Invalid native metadata range"
    );
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = vec![0; usize::try_from(size)?];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// An executable must enter a file-backed executable load segment. Shared
/// libraries need a dynamic table but cannot masquerade as a loadable PIE.
fn elf(
    file: &mut (impl Read + Seek),
    len: u64,
    bytes: &[u8],
    machine: u16,
    kind: ImageKind,
) -> AnyhowResult<()> {
    ensure!(
        bytes.starts_with(b"\x7fELF\x02\x01\x01")
            && matches!(bytes[7], ELFOSABI_LINUX | ELFOSABI_NONE),
        "Expected a 64-bit little-endian ELF image"
    );
    let header = Header::parse(bytes)?;
    ensure!(
        header.e_machine == machine
            && header.e_version == 1
            && header.e_ehsize == 64
            && header.e_phoff >= 64
            && header.e_phentsize as usize == SIZEOF_PHDR
            && header.e_phnum != 0,
        "ELF target or program header layout mismatch"
    );
    let table = region(
        file,
        len,
        header.e_phoff,
        u64::from(header.e_phnum) * SIZEOF_PHDR as u64,
    )?;
    let mut entry = false;
    let mut code = false;
    let mut dynamic = false;
    let mut interpreter = false;
    let mut pie = false;
    for bytes in table.as_chunks::<SIZEOF_PHDR>().0 {
        let p: ProgramHeader = bytes.pread_with(0, LE)?;
        ensure!(
            p.p_offset
                .checked_add(p.p_filesz)
                .is_some_and(|end| end <= len),
            "ELF segment exceeds file"
        );
        match p.p_type {
            PT_LOAD => {
                ensure!(
                    p.p_filesz <= p.p_memsz
                        && p.p_vaddr.checked_add(p.p_memsz).is_some()
                        && (p.p_align <= 1
                            || (p.p_align.is_power_of_two()
                                && p.p_vaddr % p.p_align == p.p_offset % p.p_align)),
                    "Invalid ELF mapping"
                );
                if p.p_flags & PF_X != 0 && p.p_filesz != 0 {
                    code = true;
                    entry |= header
                        .e_entry
                        .checked_sub(p.p_vaddr)
                        .is_some_and(|relative| relative < p.p_filesz);
                }
            }
            PT_INTERP => {
                ensure!(
                    !interpreter && (2..=4096).contains(&p.p_filesz),
                    "Invalid ELF interpreter"
                );
                let data = region(file, len, p.p_offset, p.p_filesz)?;
                ensure!(
                    data[0] == b'/'
                        && data.last() == Some(&0)
                        && !data[..data.len() - 1].contains(&0),
                    "Invalid ELF interpreter path"
                );
                interpreter = true;
            }
            PT_DYNAMIC => {
                ensure!(
                    !dynamic && p.p_filesz.is_multiple_of(16),
                    "Invalid ELF dynamic table"
                );
                let data = region(file, len, p.p_offset, p.p_filesz)?;
                let mut terminated = false;
                for pair in data.as_chunks::<16>().0 {
                    let tag = pair.pread_with::<u64>(0, LE)?;
                    if tag == DT_NULL {
                        terminated = true;
                        break;
                    }
                    if tag == DT_FLAGS_1 {
                        pie |= pair.pread_with::<u64>(8, LE)? & DF_1_PIE != 0;
                    }
                }
                ensure!(terminated, "Incomplete ELF dynamic entries");
                dynamic = true;
            }
            _ => {}
        }
    }
    let valid = match kind {
        ImageKind::Program => {
            entry
                && header.e_entry != 0
                && (header.e_type == ET_EXEC
                    || (header.e_type == ET_DYN && dynamic && (interpreter || pie)))
        }
        ImageKind::Library => {
            header.e_type == ET_DYN && header.e_entry == 0 && dynamic && !interpreter && !pie
        }
    };
    ensure!(code && valid, "ELF role or entry point mismatch");
    Ok(())
}

/// Load commands must fill exactly the declared table and describe a thin macOS image.
fn mach(
    file: &mut (impl Read + Seek),
    len: u64,
    bytes: &[u8],
    cpu: u32,
    kind: ImageKind,
) -> AnyhowResult<()> {
    let header: Header64 = bytes.pread_with(0, LE)?;
    ensure!(
        header.magic == MH_MAGIC_64
            && header.cputype == cpu
            && header.ncmds > 0
            && header.ncmds <= header.sizeofcmds / 8,
        "Mach-O target or load-command count mismatch"
    );
    let table = region(
        file,
        len,
        SIZEOF_HEADER_64 as u64,
        u64::from(header.sizeofcmds),
    )?;
    let mut rest = table.as_slice();
    let mut mac = false;
    let mut code = None;
    let mut entry = None;
    let mut library = false;
    for _ in 0..header.ncmds {
        let cmd: LoadCommandHeader = rest.pread_with(0, LE)?;
        let size = cmd.cmdsize as usize;
        ensure!(
            size >= 8 && size.is_multiple_of(8) && size <= rest.len(),
            "Invalid Mach-O load command"
        );
        let (raw, next) = rest.split_at(size);
        rest = next;
        match cmd.cmd {
            LC_SEGMENT_64 => {
                let segment: SegmentCommand64 = raw.pread_with(0, LE)?;
                let end = segment
                    .fileoff
                    .checked_add(segment.filesize)
                    .context("Mach-O segment overflow")?;
                ensure!(
                    SIZEOF_SEGMENT_COMMAND_64 + (segment.nsects as usize) * SIZEOF_SECTION_64
                        == size
                        && end <= len
                        && segment.filesize <= segment.vmsize,
                    "Invalid Mach-O segment layout"
                );
                if segment.initprot & VM_PROT_EXECUTE != 0
                    && segment.filesize > 0
                    && segment.name()? == "__TEXT"
                {
                    ensure!(
                        code.replace(segment.fileoff..end).is_none(),
                        "Duplicate Mach-O text"
                    );
                }
            }
            LC_BUILD_VERSION => {
                let build: BuildVersionCommand = raw.pread_with(0, LE)?;
                ensure!(
                    build.platform == PLATFORM_MACOS
                        && !mac
                        && 24 + build.ntools as usize * 8 == size,
                    "Invalid Mach-O build platform"
                );
                mac = true;
            }
            LC_VERSION_MIN_MACOSX => {
                ensure!(!mac && size == 16, "Invalid macOS deployment command");
                mac = true;
            }
            LC_MAIN => {
                let main: EntryPointCommand = raw.pread_with(0, LE)?;
                ensure!(
                    size == SIZEOF_ENTRY_POINT_COMMAND && entry.replace(main.entryoff).is_none(),
                    "Invalid Mach-O entry"
                );
            }
            LC_ID_DYLIB => {
                let id: DylibCommand = raw.pread_with(0, LE)?;
                let name = id.dylib.name as usize;
                ensure!(
                    !library
                        && name >= 24
                        && name < size
                        && raw[name] != 0
                        && raw[name..].contains(&0),
                    "Invalid Mach-O library identity"
                );
                library = true;
            }
            _ => {}
        }
    }
    let text = code.context("Missing executable Mach-O text")?;
    let valid = match kind {
        ImageKind::Program => {
            header.filetype == MH_EXECUTE
                && !library
                && entry.is_some_and(|offset| {
                    offset >= u64::from(header.sizeofcmds) + SIZEOF_HEADER_64 as u64
                        && text.contains(&offset)
                })
        }
        ImageKind::Library => header.filetype == MH_DYLIB && library && entry.is_none(),
    };
    ensure!(
        valid && rest.is_empty() && mac,
        "Mach-O role, platform or load commands mismatch"
    );
    Ok(())
}

#[cfg(test)]
#[path = "../../../tests/unit/package_formats.rs"]
mod tests;
