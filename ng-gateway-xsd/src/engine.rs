//! In-memory IEC rule sets. The schema comes solely from the parent-selected
//! dialect. Neither instance hints nor the current directory supply documents.
use crate::{dialect::Dialect, wire};
use iri_string::{spec::UriSpec, validate::iri_reference};
use ng_proto_iec61850::{
    nsd::Limits as NsdLimits,
    scl::{
        encoding::{Error as EncodingError, NormalizedXml},
        Limits as SclLimits,
    },
};
use percent_encoding::{utf8_percent_encode, AsciiSet, CONTROLS};
use std::{borrow::Cow, collections::BTreeSet, str};
use xsd_schema::{
    parser::frames::ComplexContentResult,
    types::{
        facets::PatternFacet,
        value::{XmlAtomicValue, XmlValueKind},
    },
    validation::{
        drive_quick_xml_with_bytes, AttributeView, DoctypeView, DriveWithError, EndElementInfo,
        EndElementValues, SchemaInfo, SchemaValidator, SchemaValidity, ValidationError,
        ValidationEventHandler, ValidationFlags, ValidationSink, ValidationSubject,
        ValidationWarning,
    },
    xml::{ParseLimits, XmlDeclaration},
    RegexCompat, SchemaError, SchemaLoader, SchemaResult, SchemaSet, SchemaSetBuilder, TypeKey,
    XmlTypeCode, XsdVersion,
};

/// A private hierarchical URI keeps even identity normalization off the filesystem.
const PREFIX: &str = "iec://bundle/";

impl Dialect {
    fn root(self) -> &'static str {
        match self {
            Self::Scl(_) => "iec://bundle/SCL.xsd",
            Self::Nsd(_) => "iec://bundle/NSD.xsd",
        }
    }

    fn members(self) -> impl Iterator<Item = (&'static str, &'static [u8])> {
        let (scl, nsd) = match self {
            Self::Scl(profile) => (profile.schema().files, &[][..]),
            Self::Nsd(format) => (&[][..], format.files()),
        };
        scl.iter()
            .map(|file| (file.name, file.bytes))
            .chain(nsd.iter().copied())
    }

    fn embedded(self, uri: &str) -> Option<&'static [u8]> {
        let name = uri.strip_prefix(PREFIX)?;
        self.members()
            .find_map(|(file, bytes)| (name == file).then_some(bytes))
    }

    /// Mirror the parser's structural limits. The XSD reader counts attributes
    /// and text as nodes, so use the event bound as well as the document size.
    fn limits(self, maximum: usize) -> ParseLimits {
        let scl = SclLimits::default();
        let (depth, elements) = match self {
            Self::Scl(_) => (scl.max_xml_depth, scl.max_xml_nodes),
            Self::Nsd(_) => {
                let nsd = NsdLimits::default();
                (nsd.max_depth, nsd.max_nodes)
            }
        };
        let token = scl.max_token_bytes.min(maximum);
        let attributes = scl.max_attributes_per_node;
        // The protocol counts markup events and attributes separately.
        let nodes = scl
            .max_events
            .saturating_add(elements.saturating_mul(attributes));
        ParseLimits::none()
            .with_max_depth(depth)
            .with_max_name_bytes(token)
            .with_max_attributes(attributes)
            .with_max_namespace_declarations(attributes)
            .with_max_namespaces_in_scope(depth * attributes)
            .with_max_namespace_uri_bytes(token)
            .with_max_attribute_value_bytes(token)
            .with_max_text_bytes(token)
            .with_max_nodes(maximum.min(nodes))
    }
}

impl SchemaLoader for Dialect {
    fn load(&self, location: &str) -> SchemaResult<String> {
        let bytes = self
            .embedded(location)
            .ok_or_else(|| SchemaError::resolution("member outside the embedded IEC schema"))?;
        str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| SchemaError::resolution("invalid embedded schema encoding"))
    }

    fn can_load(&self, location: &str) -> bool {
        self.embedded(location).is_some()
    }
}

/// A compiled, single-owner XSD 1.0 graph. Sharing a mutable engine across
/// threads or across validation requests is deliberately unnecessary.
pub struct Schema {
    dialect: Dialect,
    set: SchemaSet,
}

impl TryFrom<Dialect> for Schema {
    type Error = SchemaError;

    fn try_from(dialect: Dialect) -> SchemaResult<Self> {
        let compiled = SchemaSetBuilder::with_loader(Box::new(dialect))
            .add("", dialect.root())?
            .compile()?;
        // Resolver failures can otherwise be non-fatal. Require a bijection
        // with the approved names, including each transitive include.
        let expected: BTreeSet<_> = dialect.members().map(|(name, _)| name).collect();
        let documents = &compiled.schema_set().documents;
        let actual: BTreeSet<_> = documents
            .iter()
            .filter_map(|doc| doc.base_uri.strip_prefix(PREFIX))
            .collect();
        if !compiled.directive_failures().is_empty()
            || actual != expected
            || actual.len() != documents.len()
            || expected.len() != dialect.members().count()
        {
            return Err(SchemaError::resolution(
                "incomplete or substituted IEC schema graph",
            ));
        }
        let mut set = compiled.into_schema_set();
        if matches!(dialect, Dialect::Scl(_)) {
            // XSD 1.0 Part 2, Appendix F defines \d as \p{Nd}. Use the same
            // ICU categories for letters and digits after strict 1.0 parsing.
            // Literal ranges such as [7-9] retain their original meaning.
            // Address values carry attributes. Their restrictions live on
            // simpleContent, outside the arena of standalone simple types.
            let arenas = set.arenas.entries_mut();
            let simple = arenas.simple_types.values_mut().map(|ty| &mut ty.facets);
            let content =
                arenas
                    .complex_types
                    .values_mut()
                    .filter_map(|ty| match &mut ty.content {
                        ComplexContentResult::Simple(body) => Some(&mut body.facets),
                        _ => None,
                    });
            for facets in simple.chain(content) {
                for pattern in facets.patterns.iter_mut().flatten() {
                    if pattern.value.contains(r"\p{L") || pattern.value.contains(r"\d") {
                        *pattern = PatternFacet::new(
                            pattern.value.clone(),
                            pattern.source.clone(),
                            XsdVersion::V1_1,
                            RegexCompat::Strict,
                        )
                        .map_err(|_| {
                            SchemaError::resolution("invalid IEC Unicode category pattern")
                        })?;
                    }
                }
            }
        }
        Ok(Self { dialect, set })
    }
}

/// Only an explicit instance violation is a rejection. A failed assessment
/// cannot supply evidence for a negative conformance vector.
#[derive(Debug, PartialEq, Eq)]
pub enum Assessment {
    /// The complete document satisfied the selected schema.
    Valid,
    /// The first failed rule and a structural location, without raw values.
    Rejected(String),
    /// An internal or resource failure prevented a reliable verdict.
    Unavailable,
}

#[derive(Default)]
struct Diagnostics {
    first: Option<String>,
}

impl Diagnostics {
    fn field_name(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|v| v.is_ascii_alphanumeric() || matches!(v, b'_' | b'-' | b'.'))
    }
}

impl ValidationSink for &mut Diagnostics {
    fn on_error(&mut self, error: ValidationError) {
        if self.first.is_none() {
            // Never echo the instance value, a URI, or the upstream message.
            // A short XML field name and ordinal positions locate the error.
            let mut detail = error.constraint.to_owned();
            if let Some(subject) = error.subject() {
                let name = subject.name().local_name();
                if Diagnostics::field_name(name) {
                    detail.push(' ');
                    if matches!(subject, ValidationSubject::Attribute(_)) {
                        detail.push('@');
                    }
                    detail.push_str(name);
                }
            }
            if let Some(path) = error.instance_path() {
                for position in path.steps().filter_map(|step| step.position()) {
                    detail.push('/');
                    detail.push_str(&position.to_string());
                }
            }
            // For a required but absent attribute XSD reports the element,
            // not an attribute node. The pinned engine names the declaration
            // from its schema table only in this one diagnostic. Do not copy
            // the message, and never infer the missing field from the input.
            if error.constraint == "cvc-complex-type.4" {
                if let Some(name) = error
                    .message
                    .strip_prefix("Required attribute '")
                    .and_then(|text| text.strip_suffix("' is missing"))
                    .filter(|name| Diagnostics::field_name(name))
                {
                    detail.push_str(" @");
                    detail.push_str(name);
                }
            }
            self.first = Some(detail);
        }
    }

    fn on_warning(&mut self, _: ValidationWarning) {
        // Warnings are advisory; a positive root assessment is still mandatory.
    }
}

/// XSD 1.0 anyURI applies XLink escaping *without* repairing existing %
/// escapes. A lax extension can also select the built-in type via xsi:type.
/// Both relative references and absolute URIs are data, never loader input.
const XLINK: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'<')
    .add(b'>')
    .add(b'{')
    .add(b'}')
    .add(b'|')
    .add(b'\\')
    .add(b'^')
    .add(b'`');

struct InstancePolicy {
    uri: TypeKey,
}

fn validate_uri(value: &str) -> Result<(), &'static str> {
    let uri: Cow<'_, str> = utf8_percent_encode(value, XLINK).into();
    iri_reference::<UriSpec>(&uri).map_err(|_| "cvc-datatype-valid.1.2.1 anyURI")
}

impl ValidationEventHandler for InstancePolicy {
    type Error = &'static str;

    fn after_attribute(
        &mut self,
        view: AttributeView<'_>,
        info: &SchemaInfo,
    ) -> Result<(), Self::Error> {
        if info.schema_type == Some(self.uri) {
            validate_uri(info.normalized_value.as_deref().unwrap_or(view.value))?;
        }
        Ok(())
    }

    fn wants_typed_values(&self) -> bool {
        true
    }

    fn after_end_element_values(
        &mut self,
        _: &EndElementInfo,
        values: EndElementValues<'_>,
        _: usize,
    ) -> Result<(), Self::Error> {
        // Check only the resolved type, after the engine joins text, character
        // references and CDATA and applies whitespace normalization.
        if let Some(XmlValueKind::Atomic(XmlAtomicValue::AnyUri(value))) =
            values.typed_value.map(|typed| &typed.value)
        {
            validate_uri(value)?;
        }
        Ok(())
    }

    fn on_doctype(&mut self, _: DoctypeView<'_>) -> Result<(), Self::Error> {
        Err("forbidden XML document type")
    }

    fn on_xml_declaration(&mut self, declaration: &XmlDeclaration) -> Result<(), Self::Error> {
        if declaration.version != "1.0"
            || declaration
                .encoding
                .as_deref()
                .is_some_and(|v| !v.eq_ignore_ascii_case("UTF-8"))
        {
            return Err("unsupported XML declaration");
        }
        Ok(())
    }
}

impl Schema {
    /// Check exactly the input bytes under the requested ceiling. UTF-16
    /// transcoding is temporary; source identity always belongs to the caller.
    pub fn assess(&self, original: &[u8], maximum: usize) -> Assessment {
        if original.len() > maximum || maximum > wire::MAX_INPUT_BYTES {
            return Assessment::Unavailable;
        }
        let normalized;
        let xml = match self.dialect {
            Dialect::Scl(_) => {
                normalized = match NormalizedXml::new(original, maximum) {
                    Ok(xml) => xml,
                    Err(EncodingError::Capacity(_)) => return Assessment::Unavailable,
                    Err(EncodingError::Invalid(_)) => {
                        return Assessment::Rejected("invalid SCL encoding".into())
                    }
                };
                normalized.bytes()
            }
            Dialect::Nsd(_) => original,
        };
        let validator = SchemaValidator::new(
            &self.set,
            ValidationFlags::default() | ValidationFlags::BUILD_PSVI_TYPED_VALUES,
        );
        let Some(uri) = self
            .set
            .get_built_in_simple_type_by_code(XmlTypeCode::AnyUri)
        else {
            return Assessment::Unavailable;
        };
        let mut policy = InstancePolicy {
            uri: TypeKey::Simple(uri),
        };
        let mut diagnostics = Diagnostics::default();
        let result = {
            let mut runtime = validator.start_run(&mut diagnostics);
            runtime.set_parse_limits(self.dialect.limits(maximum));
            let outcome = drive_quick_xml_with_bytes(xml, &mut runtime, &self.set, &mut policy);
            // The hook-driven API leaves finalization to its caller. Only a
            // completed run can attest document-wide identity constraints.
            if outcome.is_ok() && runtime.end_validation().is_err() {
                return Assessment::Unavailable;
            }
            outcome
        };
        match result {
            Ok(outcome) => match (outcome.root_validity, diagnostics.first) {
                (Some(SchemaValidity::Valid), None) => Assessment::Valid,
                (_, Some(reason)) => Assessment::Rejected(reason),
                _ => Assessment::Unavailable,
            },
            Err(DriveWithError::Hook(reason)) => Assessment::Rejected(reason.into()),
            Err(DriveWithError::NotWellFormed(_)) => Assessment::Rejected("malformed XML".into()),
            Err(_) => Assessment::Unavailable,
        }
    }
}
