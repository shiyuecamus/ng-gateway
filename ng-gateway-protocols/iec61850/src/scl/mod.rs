//! Bounded SCL ingestion and semantic compilation for published Part 6 formats.
//!
//! Parsing and template compilation are separate from XSD/NSD validation. A
//! compiled model is engineering evidence, not permission to activate a driver or
//! proof of an IED's ACSI/MMS edition. Callers own schema validation, assets,
//! platform policy, conflict review and desired/applied configuration publication.
//!
//! XML rules are cross-checked against W3C XML 1.0 and Namespaces in XML 1.0.
//! SCL shapes are cross-checked against IEC Code Components (2003/1.7, 2007B,
//! 2007B4, 2007C5) and independent model generators. No protocol implementation
//! source is copied and no IO, runtime or system clock is used here.

mod bindings;
mod cardinality;
mod compile;
pub mod encoding;
pub mod error;
pub mod schema;
mod templates;

use crate::{
    engineering::Model,
    scl::compile::Compiler,
    xml::{Dialect, Document as XmlDocument, Limits as XmlLimits, Node},
};
use error::{Error, SclNode};

/// Published Part 6 format; this is not an ACSI/MMS device edition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    /// Edition 1 XML omits the Part 6 version attributes.
    Edition1,
    /// Version 2007, revision B, without a release attribute.
    Edition2,
    /// Version 2007, revision B, release 4.
    Edition2_1,
    /// Version 2007, revision C, release 5.
    Edition2_2,
}

impl Profile {
    /// The committed source profile identifier for this exact schema.
    pub const fn identifier(self) -> &'static str {
        match self {
            Self::Edition1 => "2003",
            Self::Edition2 => "2007B",
            Self::Edition2_1 => "2007B4",
            Self::Edition2_2 => "2007C5",
        }
    }
}

impl TryFrom<&Node<'_>> for Profile {
    type Error = Error;

    fn try_from(root: &Node<'_>) -> Result<Self, Self::Error> {
        let release = root
            .attribute("release")
            .map(|value| {
                value
                    .trim()
                    .parse::<u32>()
                    .map_err(|_| root.invalid("invalid SCL release integer"))
            })
            .transpose()?;
        match (
            root.attribute("version"),
            root.attribute("revision"),
            release,
        ) {
            (None, None, None) => Ok(Self::Edition1),
            (Some("2007"), Some("B"), None) => Ok(Self::Edition2),
            (Some("2007"), Some("B"), Some(4)) => Ok(Self::Edition2_1),
            (Some("2007"), Some("C"), Some(5)) => Ok(Self::Edition2_2),
            _ => Err(root.unsupported("version/revision/release tuple")),
        }
    }
}

/// Independent input, parsing, retained-model and expansion quotas.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Bytes of the original UTF-8 asset, checked before tokenization.
    pub max_input_bytes: usize,
    /// XML tokens, including comments, whitespace and ignored private content.
    pub max_events: usize,
    /// All XML elements, including ignored extensions.
    pub max_xml_nodes: usize,
    /// Nesting of XML elements; configured values cannot exceed 512.
    pub max_xml_depth: usize,
    /// One token's raw bytes, including names, attributes or text.
    pub max_token_bytes: usize,
    /// All attributes of one element, including namespace declarations.
    pub max_attributes_per_node: usize,
    /// Total decoded attribute/text and resolved namespace bytes, including ignored content.
    pub max_decoded_bytes: usize,
    /// Upper bound on active namespace candidates visited by all name resolutions.
    pub max_namespace_work: usize,
    /// Semantic lookup/relationship work, separate from retained-node quotas.
    pub max_reference_work: usize,
    /// Semantic nodes produced by all server instances.
    pub max_model_nodes: usize,
    /// Logical retained node/string bytes, not a process RSS promise.
    pub max_model_bytes: usize,
    /// Template recursion depth; configured values cannot exceed 64.
    pub max_type_depth: usize,
    /// Known conceptual instances including established array cardinalities.
    /// Unknown extents stay compact and cannot admit runtime element selections.
    pub max_expanded_elements: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_input_bytes: 16 * 1024 * 1024,
            max_events: 1_000_000,
            max_xml_nodes: 250_000,
            max_xml_depth: 128,
            max_token_bytes: 64 * 1024,
            max_attributes_per_node: 64,
            max_decoded_bytes: 16 * 1024 * 1024,
            max_namespace_work: 8_000_000,
            max_reference_work: 8_000_000,
            max_model_nodes: 250_000,
            max_model_bytes: 64 * 1024 * 1024,
            max_type_depth: 32,
            max_expanded_elements: 1_000_000,
        }
    }
}

impl Limits {
    fn validate(self) -> Result<(), Error> {
        if self.max_xml_depth == 0 || self.max_xml_depth > 512 {
            return Err(Error::InvalidLimits("XML depth must be in 1..=512"));
        }
        if self.max_type_depth == 0 || self.max_type_depth > 64 {
            return Err(Error::InvalidLimits("type depth must be in 1..=64"));
        }
        Ok(())
    }
}

impl From<Limits> for XmlLimits {
    /// Move only parser obligations across the XML/SCL semantic boundary.
    fn from(value: Limits) -> Self {
        Self {
            max_input_bytes: value.max_input_bytes,
            max_events: value.max_events,
            max_work: value.max_events.saturating_add(value.max_namespace_work),
            max_xml_nodes: value.max_xml_nodes,
            max_xml_depth: value.max_xml_depth,
            max_token_bytes: value.max_token_bytes,
            max_attributes_per_node: value.max_attributes_per_node,
            max_decoded_bytes: value.max_decoded_bytes,
            max_namespace_work: value.max_namespace_work,
            max_allocation_bytes: value.max_model_bytes,
        }
    }
}

/// A bounded, namespace-aware document borrowing only its caller-owned asset.
/// Its public API cannot mutate parsed XML after profile recognition.
pub struct Document<'a> {
    xml: XmlDocument<'a>,
    profile: Profile,
    limits: Limits,
}

impl<'a> Document<'a> {
    /// Tokenize XML 1.0 UTF-8 without any DTD, entity declarations or IO.
    /// Unknown schema versions are rejected; no newest-version fallback exists.
    pub fn parse(input: &'a [u8], limits: Limits) -> Result<Self, Error> {
        limits.validate()?;
        let xml = XmlDocument::parse(
            input,
            Dialect {
                namespace: "http://www.iec.ch/61850/2003/SCL",
                root: "SCL",
                normalized_strings: &["Val", "EnumVal", "P"],
            },
            limits.into(),
            &mut || Ok(()),
        )?;
        let profile = Profile::try_from(xml.root())?;
        Ok(Self {
            xml,
            profile,
            limits,
        })
    }

    /// Part 6 format declared by this document, independent of device protocols.
    pub fn profile(&self) -> Profile {
        self.profile
    }

    /// Resolve templates and instance references into one immutable model.
    /// The complete document is checked before any model is returned.
    pub fn compile(&self) -> Result<Model, Error> {
        Compiler::new(&self.xml, self.profile, self.limits).compile()
    }
}
