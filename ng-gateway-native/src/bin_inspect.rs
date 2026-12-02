use goblin::{
    elf::{
        self,
        header::{EM_AARCH64, EM_ARM, EM_X86_64},
    },
    mach, Object,
};
use ng_gateway_models::artifact_platform::{BinaryArch, BinaryOsType};
use std::{ffi::OsStr, fs, path::Path};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BinaryInfo {
    pub os_type: BinaryOsType,
    pub arch: BinaryArch,
}

pub fn inspect_binary(bytes: &[u8]) -> BinaryInfo {
    match Object::parse(bytes) {
        Ok(Object::Elf(elf_obj)) => map_elf(&elf_obj),
        Ok(Object::Mach(mach_obj)) => map_mach(&mach_obj),
        Ok(Object::PE(_)) => BinaryInfo {
            os_type: BinaryOsType::Windows,
            arch: BinaryArch::Unknown,
        },
        _ => BinaryInfo {
            os_type: BinaryOsType::Unknown,
            arch: BinaryArch::Unknown,
        },
    }
}

fn map_elf(elf_obj: &elf::Elf) -> BinaryInfo {
    let arch = match elf_obj.header.e_machine {
        EM_X86_64 => BinaryArch::X86_64,
        EM_AARCH64 => BinaryArch::Arm64,
        EM_ARM => BinaryArch::Arm,
        _ => BinaryArch::Unknown,
    };
    BinaryInfo {
        os_type: BinaryOsType::Linux,
        arch,
    }
}

fn map_mach(mach_obj: &mach::Mach) -> BinaryInfo {
    match mach_obj {
        mach::Mach::Binary(single) => BinaryInfo {
            os_type: BinaryOsType::Mac,
            arch: map_mach_arch(single.header.cputype()),
        },
        mach::Mach::Fat(fat) => {
            // iterate arches and choose priority: Arm64 > Arm
            let mut found_arm64 = false;
            let mut found_arm = false;
            for arch in fat.iter_arches() {
                let arch = match arch {
                    Ok(a) => a,
                    Err(_) => continue,
                };
                match map_mach_arch(arch.cputype()) {
                    BinaryArch::Arm64 => found_arm64 = true,
                    BinaryArch::Arm => found_arm = true,
                    _ => {}
                }
            }
            BinaryInfo {
                os_type: BinaryOsType::Mac,
                arch: if found_arm64 {
                    BinaryArch::Arm64
                } else if found_arm {
                    BinaryArch::Arm
                } else {
                    BinaryArch::Unknown
                },
            }
        }
    }
}

fn map_mach_arch(cpu_type: u32) -> BinaryArch {
    match cpu_type {
        mach::cputype::CPU_TYPE_X86_64 => BinaryArch::X86_64,
        mach::cputype::CPU_TYPE_ARM64 => BinaryArch::Arm64,
        mach::cputype::CPU_TYPE_ARM => BinaryArch::Arm,
        _ => BinaryArch::Unknown,
    }
}

pub fn check_platform_bytes(bytes: &[u8]) -> ng_gateway_sdk::error::DriverResult<()> {
    let info = inspect_binary(bytes);

    let expect_os = BinaryOsType::current();
    let expect_arch = BinaryArch::current();

    if info.os_type != expect_os {
        return Err(ng_gateway_sdk::error::DriverError::ValidationError(
            format!(
                "Driver OS mismatch: binary={:?}, gateway={:?}",
                info.os_type, expect_os
            ),
        ));
    }
    if info.arch != expect_arch {
        return Err(ng_gateway_sdk::error::DriverError::ValidationError(
            format!(
                "Driver CPU arch mismatch: binary={:?}, gateway={:?}",
                info.arch, expect_arch
            ),
        ));
    }

    Ok(())
}

pub fn check_platform_file(path: &Path) -> ng_gateway_sdk::error::DriverResult<()> {
    // Extension gate first to avoid loading clearly incompatible binaries.
    let current_os = BinaryOsType::current();
    let expected_ext = current_os.expected_driver_ext();
    match path.extension().and_then(OsStr::to_str) {
        Some(ext) if expected_ext.is_empty() || ext == expected_ext => {}
        Some(ext) => {
            return Err(ng_gateway_sdk::error::DriverError::ValidationError(
                format!(
                    "Driver file extension mismatch: file ext='{}', expect='{}'",
                    ext, expected_ext
                ),
            ))
        }
        None => {
            return Err(ng_gateway_sdk::error::DriverError::ValidationError(
                "Driver path has no file extension".to_string(),
            ))
        }
    }

    // Read bytes once and validate OS/Arch strictly.
    let bytes = fs::read(path).map_err(|e| {
        ng_gateway_sdk::error::DriverError::LoadError(format!(
            "Failed to read library {}: {}",
            path.display(),
            e
        ))
    })?;
    check_platform_bytes(&bytes)
}
