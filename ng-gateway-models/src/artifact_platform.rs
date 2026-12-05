//! Stable native artifact target identifiers.

use serde_repr::{Deserialize_repr, Serialize_repr};

/// The stable operating-system tag recorded for a native image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(i16)]
pub enum BinaryOsType {
    /// Windows image.
    Windows = 0,
    /// Linux ELF image.
    Linux = 1,
    /// Darwin Mach-O image.
    Mac = 2,
    /// The image format could not be identified.
    Unknown = 3,
}

impl BinaryOsType {
    /// Identify the target this code was compiled for.
    pub fn current() -> Self {
        if cfg!(target_os = "windows") {
            BinaryOsType::Windows
        } else if cfg!(target_os = "linux") {
            BinaryOsType::Linux
        } else if cfg!(target_os = "macos") {
            BinaryOsType::Mac
        } else {
            BinaryOsType::Unknown
        }
    }

    /// Return the conventional extension for an image built for this operating system.
    pub fn expected_driver_ext(&self) -> &str {
        match self {
            BinaryOsType::Windows => "dll",
            BinaryOsType::Linux => "so",
            BinaryOsType::Mac => "dylib",
            BinaryOsType::Unknown => "",
        }
    }
}

/// The stable processor-architecture tag recorded for a native image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(i16)]
pub enum BinaryArch {
    /// 64-bit x86.
    X86_64 = 0,
    /// 64-bit Arm.
    Arm64 = 1,
    /// 32-bit Arm.
    Arm = 2,
    /// The machine type could not be identified.
    Unknown = 3,
}

impl BinaryArch {
    /// Identify the target this code was compiled for.
    pub fn current() -> Self {
        if cfg!(target_arch = "x86_64") {
            BinaryArch::X86_64
        } else if cfg!(target_arch = "aarch64") {
            BinaryArch::Arm64
        } else if cfg!(target_arch = "arm") {
            BinaryArch::Arm
        } else {
            BinaryArch::Unknown
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{BinaryArch, BinaryOsType};
    use serde_json::Error;

    #[test]
    fn target_wire_values() -> Result<(), Error> {
        for (wire, target) in [
            BinaryOsType::Windows,
            BinaryOsType::Linux,
            BinaryOsType::Mac,
            BinaryOsType::Unknown,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(serde_json::to_value(target)?, serde_json::json!(wire));
            assert_eq!(
                serde_json::from_str::<BinaryOsType>(&wire.to_string())?,
                target
            );
        }
        for (wire, target) in [
            BinaryArch::X86_64,
            BinaryArch::Arm64,
            BinaryArch::Arm,
            BinaryArch::Unknown,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(serde_json::to_value(target)?, serde_json::json!(wire));
            assert_eq!(
                serde_json::from_str::<BinaryArch>(&wire.to_string())?,
                target
            );
        }
        Ok(())
    }
}
