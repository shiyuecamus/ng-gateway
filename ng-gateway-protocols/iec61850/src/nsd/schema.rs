//! Exact official schema graphs; format coordinates grant no publication/model authority.
//! Original files, licenses and provenance remain pinned independently for each format.

/// A supported XML grammar is separate from namespace and component coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// The original 2016 grammar has no schema-coordinate root attributes.
    V2016,
    /// The grammar explicitly identifies itself as 2017/B/5.
    V2017B5,
    /// The grammar explicitly identifies itself as 2017/B/6.
    V2017B6,
}

impl Format {
    /// Every admitted format has one fixed, complete, embedded include graph.
    pub const ALL: [Self; 3] = [Self::V2016, Self::V2017B5, Self::V2017B6];

    /// Stable exact grammar identifier; it is not an IEC publication edition.
    pub const fn identifier(self) -> &'static str {
        match self {
            Self::V2016 => "2016",
            Self::V2017B5 => "2017B5",
            Self::V2017B6 => "2017B6",
        }
    }

    /// Borrow the exact original files without runtime schema or include selection.
    pub const fn files(self) -> &'static [(&'static str, &'static [u8])] {
        match self {
            Self::V2016 => FILES_2016,
            Self::V2017B5 => FILES_2017_B5,
            Self::V2017B6 => FILES_2017_B6,
        }
    }
}

/// Exact 2017B6 graph preserves the unmodified published copyright include.
const FILES_2017_B6: &[(&str, &[u8])] = &[
    (
        "NSD.xsd",
        include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/nsd/2017B6/NSD.xsd"
        )),
    ),
    (
        "IECCopyright.xsd",
        include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/nsd/2017B6/IECCopyright.xsd"
        )),
    ),
];

/// Complete local include graph; original embedded copyright declarations remain intact.
const FILES_2016: &[(&str, &[u8])] = &[
    (
        "NSD.xsd",
        include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/nsd/2016/NSD.xsd"
        )),
    ),
    (
        "IECCopyright.xsd",
        include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/nsd/2016/IECCopyright.xsd"
        )),
    ),
];

/// Exact 2017B5 graph preserves both original copyright schema and model schema.
const FILES_2017_B5: &[(&str, &[u8])] = &[
    (
        "NSD.xsd",
        include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/nsd/2017B5/NSD.xsd"
        )),
    ),
    (
        "IECCopyright.xsd",
        include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/nsd/2017B5/IECCopyright.xsd"
        )),
    ),
];
