//! Exact, closed set of supported IEC schema versions.
use ng_proto_iec61850::{nsd::schema::Format, scl::Profile};
use std::str::FromStr;

/// Exact IEC format, never an arbitrary path or URI.
#[derive(Clone, Copy, Debug)]
pub enum Dialect {
    /// System configuration language.
    Scl(Profile),
    /// Namespace or service definition.
    Nsd(Format),
}

impl FromStr for Dialect {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        [
            Profile::Edition1,
            Profile::Edition2,
            Profile::Edition2_1,
            Profile::Edition2_2,
        ]
        .into_iter()
        .find(|profile| profile.identifier() == value)
        .map(Self::Scl)
        .or_else(|| {
            Format::ALL
                .into_iter()
                .find(|format| format.identifier() == value)
                .map(Self::Nsd)
        })
        .ok_or("unknown IEC schema dialect")
    }
}

impl Dialect {
    /// The profile selector passed on the private worker command line.
    pub fn identifier(self) -> &'static str {
        match self {
            Self::Scl(profile) => profile.identifier(),
            Self::Nsd(format) => format.identifier(),
        }
    }
}
