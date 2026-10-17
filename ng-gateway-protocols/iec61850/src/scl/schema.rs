//! Immutable IEC XSD assets, with exact profile selection and retained licensing.
//!
//! Assets are unmodified IEC Code Components obtained from pinned public mirrors.
//! `assets/scl/provenance.json` records file SHA-256 values and origin evidence.
//! No online schemaLocation or caller-supplied schema is followed by this library.
//! These bytes are an input to the caller-owned XSD validator, not a validator.

use super::Profile;

/// One trusted local schema file; names are compile-time constants.
pub struct File {
    pub name: &'static str,
    pub bytes: &'static [u8],
}

/// Full normative SCL include graph for one pinned Part 6 format.
pub struct Bundle {
    pub nameplate: &'static str,
    pub files: &'static [File],
    pub license: &'static str,
}

macro_rules! bundle {
    ($directory:literal, $nameplate:literal) => {
        Bundle {
            nameplate: $nameplate,
            files: &[
                File {
                    name: "SCL.xsd",
                    bytes: include_bytes!(concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/assets/scl/",
                        $directory,
                        "/SCL.xsd"
                    )),
                },
                File {
                    name: "SCL_BaseSimpleTypes.xsd",
                    bytes: include_bytes!(concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/assets/scl/",
                        $directory,
                        "/SCL_BaseSimpleTypes.xsd"
                    )),
                },
                File {
                    name: "SCL_BaseTypes.xsd",
                    bytes: include_bytes!(concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/assets/scl/",
                        $directory,
                        "/SCL_BaseTypes.xsd"
                    )),
                },
                File {
                    name: "SCL_Communication.xsd",
                    bytes: include_bytes!(concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/assets/scl/",
                        $directory,
                        "/SCL_Communication.xsd"
                    )),
                },
                File {
                    name: "SCL_DataTypeTemplates.xsd",
                    bytes: include_bytes!(concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/assets/scl/",
                        $directory,
                        "/SCL_DataTypeTemplates.xsd"
                    )),
                },
                File {
                    name: "SCL_Enums.xsd",
                    bytes: include_bytes!(concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/assets/scl/",
                        $directory,
                        "/SCL_Enums.xsd"
                    )),
                },
                File {
                    name: "SCL_IED.xsd",
                    bytes: include_bytes!(concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/assets/scl/",
                        $directory,
                        "/SCL_IED.xsd"
                    )),
                },
                File {
                    name: "SCL_Substation.xsd",
                    bytes: include_bytes!(concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/assets/scl/",
                        $directory,
                        "/SCL_Substation.xsd"
                    )),
                },
            ],
            license: include_str!("../../assets/scl/LICENSE.txt"),
        }
    };
}

static EDITION1: Bundle = bundle!("2003", "IEC 61850-6:2003 / schema 1.7");
static EDITION2: Bundle = bundle!("2007B", "IEC 61850-6:2007B");
static EDITION2_1: Bundle = bundle!("2007B4", "IEC 61850-6:2007B4");
static EDITION2_2: Bundle = bundle!("2007C5", "IEC 61850-6:2007C5");

impl Profile {
    /// Select the exact include graph; unsupported tuples never reach this API.
    pub fn schema(self) -> &'static Bundle {
        match self {
            Self::Edition1 => &EDITION1,
            Self::Edition2 => &EDITION2,
            Self::Edition2_1 => &EDITION2_1,
            Self::Edition2_2 => &EDITION2_2,
        }
    }
}
