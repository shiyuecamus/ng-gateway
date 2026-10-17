//! Version-qualified control codes; no implicit fallback between editions.

use crate::error::Error;

/// The two admitted native editions; unsupported security editions are never aliased.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version {
    V1997,
    V2007,
}

/// A native service identity independent of gateway metadata and configured labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Function {
    Read,
    ReadNext,
    Reread,
    Write,
    BroadcastTime,
    WriteAddress,
    BaudRate,
    Password,
    ClearMaximum,
    ReadAddress,
    Freeze,
    ClearMeter,
    ClearEvents,
}

impl Function {
    /// Exact request function bits for the selected edition.
    pub fn code(self, version: Version) -> Result<u8, Error> {
        let code = match (version, self) {
            (Version::V1997, Self::Read) => 1,
            (Version::V1997, Self::ReadNext) => 2,
            (Version::V1997, Self::Reread) => 3,
            (Version::V1997, Self::Write) => 4,
            (_, Self::BroadcastTime) => 8,
            (Version::V1997, Self::WriteAddress) => 0x0a,
            (Version::V1997, Self::BaudRate) => 0x0c,
            (Version::V1997, Self::Password) => 0x0f,
            (Version::V1997, Self::ClearMaximum) => 0x10,
            (Version::V2007, Self::Read) => 0x11,
            (Version::V2007, Self::ReadNext) => 0x12,
            (Version::V2007, Self::ReadAddress) => 0x13,
            (Version::V2007, Self::Write) => 0x14,
            (Version::V2007, Self::WriteAddress) => 0x15,
            (Version::V2007, Self::Freeze) => 0x16,
            (Version::V2007, Self::BaudRate) => 0x17,
            (Version::V2007, Self::Password) => 0x18,
            (Version::V2007, Self::ClearMaximum) => 0x19,
            (Version::V2007, Self::ClearMeter) => 0x1a,
            (Version::V2007, Self::ClearEvents) => 0x1b,
            _ => {
                return Err(Error::Unsupported {
                    service: "service in selected edition",
                })
            }
        };
        Ok(code)
    }
}

/// Exact original control byte. Its interpretation always requires an edition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Control(pub u8);

impl Control {
    /// Resolve native function bits only in the original edition.
    pub fn function(self, version: Version) -> Result<Function, Error> {
        let code = self.0 & 0x1f;
        let function = match (version, code) {
            (Version::V1997, 0x01) | (Version::V2007, 0x11) => Function::Read,
            (Version::V1997, 0x02) | (Version::V2007, 0x12) => Function::ReadNext,
            (Version::V1997, 0x03) => Function::Reread,
            (Version::V1997, 0x04) | (Version::V2007, 0x14) => Function::Write,
            (_, 0x08) => Function::BroadcastTime,
            (Version::V1997, 0x0a) | (Version::V2007, 0x15) => Function::WriteAddress,
            (Version::V1997, 0x0c) | (Version::V2007, 0x17) => Function::BaudRate,
            (Version::V1997, 0x0f) | (Version::V2007, 0x18) => Function::Password,
            (Version::V1997, 0x10) | (Version::V2007, 0x19) => Function::ClearMaximum,
            (Version::V2007, 0x13) => Function::ReadAddress,
            (Version::V2007, 0x16) => Function::Freeze,
            (Version::V2007, 0x1a) => Function::ClearMeter,
            (Version::V2007, 0x1b) => Function::ClearEvents,
            _ => {
                return Err(Error::Field {
                    field: "edition control code",
                    value: u64::from(self.0),
                })
            }
        };
        Ok(function)
    }
    /// D7 identifies a slave response.
    pub fn is_response(self) -> bool {
        self.0 & 0x80 != 0
    }
    /// D6 identifies one exact error information word.
    pub fn is_exception(self) -> bool {
        self.0 & 0x40 != 0
    }
    /// D5 requires an explicit subsequent read request.
    pub fn has_more(self) -> bool {
        self.0 & 0x20 != 0
    }
}
