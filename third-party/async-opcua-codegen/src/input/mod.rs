//! Parsed schemas owned by explicit source IDs and exact semantic namespace authority.
use crate::{
    error::{CodeGenError, CodeGenErrorKind},
    input::{snapshot::GenerationInputs, source::SourceFormat},
};
use std::collections::BTreeMap;
mod authority;
pub(crate) mod binary_schema;
/// Original caller authority and parser-work limits.
pub mod context;
pub(crate) mod namespaces;
pub(crate) mod nodeset;
/// Immutable captured source bytes and their actual raw-buffer owners.
pub mod snapshot;
/// Exact source format, ID and expected content digest.
pub mod source;
mod xml;
pub(crate) mod xml_schema;

use binary_schema::BinarySchemaInput;
use nodeset::NodeSetInput;
use xml_schema::XmlSchemaInput;

/// Registry separates input identity from namespace resolution; neither can overwrite another.
pub(crate) struct SchemaCache<'a> {
    nodesets: Vec<(&'a str, NodeSetInput)>,
    binary_schemas: Vec<(&'a str, BinarySchemaInput)>,
    xml_schemas: Vec<(&'a str, XmlSchemaInput)>,
    model_sources: &'a BTreeMap<String, String>,
    xml_schema_sources: &'a BTreeMap<String, String>,
}
impl<'a> SchemaCache<'a> {
    /// Parse only the already captured input generation, never open a path.
    pub(crate) fn load(inputs: &'a GenerationInputs) -> Result<Self, CodeGenError> {
        let mut cache = Self {
            nodesets: Vec::new(),
            binary_schemas: Vec::new(),
            xml_schemas: Vec::new(),
            model_sources: &inputs.configuration.model_sources,
            xml_schema_sources: &inputs.configuration.xml_schema_sources,
        };
        for declaration in &inputs.configuration.sources {
            inputs.context.check()?;
            let (_, text) = inputs.source(&declaration.id)?;
            match declaration.format {
                SourceFormat::NodeSet => {
                    let document =
                        xml::document(text, &inputs.context, inputs.limits, declaration.format)?;
                    let native = xml::load(&document, &inputs.context)?;
                    let value = NodeSetInput::from_xml(
                        native,
                        &declaration.path,
                        inputs.limits.namespaces,
                        inputs.limits.namespace_uri_bytes,
                        inputs.context.clone(),
                    )?;
                    cache.nodesets.push((&declaration.id, value));
                }
                SourceFormat::BinarySchema => {
                    let document =
                        xml::document(text, &inputs.context, inputs.limits, declaration.format)?;
                    let native = xml::load(&document, &inputs.context)?;
                    cache.binary_schemas.push((
                        &declaration.id,
                        BinarySchemaInput::from_xml(native, &declaration.path),
                    ));
                }
                SourceFormat::XmlSchema => {
                    let document =
                        xml::document(text, &inputs.context, inputs.limits, declaration.format)?;
                    let native = xml::load(&document, &inputs.context)?;
                    cache.xml_schemas.push((
                        &declaration.id,
                        XmlSchemaInput::from_xml(native, &declaration.path)?,
                    ));
                }
                SourceFormat::NodeIds => {}
            }
        }
        // Resolve every declared semantic authority now, not lazily after emitting some targets.
        for namespace in cache.model_sources.keys() {
            cache.nodeset_by_namespace(namespace)?;
        }
        for namespace in cache.xml_schema_sources.keys() {
            cache.xml_schema_by_namespace(namespace)?;
        }
        for (_, input) in &cache.nodesets {
            cache.nodeset_by_namespace(input.uri())?;
            input.validate(&cache)?;
        }
        for (_, input) in &cache.xml_schemas {
            cache.xml_schema_by_namespace(input.namespace())?;
        }
        inputs.context.check()?;
        Ok(cache)
    }
    /// Select one exact declared nodeset input ID.
    pub(crate) fn nodeset_by_source(&self, id: &str) -> Result<&NodeSetInput, CodeGenError> {
        self.nodesets
            .iter()
            .find(|(key, _)| *key == id)
            .map(|(_, value)| value)
            .ok_or_else(|| {
                CodeGenError::new(CodeGenErrorKind::InputContract(
                    "missing declared nodeset source ID",
                ))
            })
    }
    /// Select one exact declared binary-schema input ID.
    pub(crate) fn binary_schema_by_source(
        &self,
        id: &str,
    ) -> Result<&BinarySchemaInput, CodeGenError> {
        self.binary_schemas
            .iter()
            .find(|(key, _)| *key == id)
            .map(|(_, value)| value)
            .ok_or_else(|| {
                CodeGenError::new(CodeGenErrorKind::InputContract(
                    "missing declared binary-schema source ID",
                ))
            })
    }
    /// Select one exact declared XML-schema input ID.
    pub(crate) fn xml_schema_by_source(&self, id: &str) -> Result<&XmlSchemaInput, CodeGenError> {
        self.xml_schemas
            .iter()
            .find(|(key, _)| *key == id)
            .map(|(_, value)| value)
            .ok_or_else(|| {
                CodeGenError::new(CodeGenErrorKind::InputContract(
                    "missing declared XML-schema source ID",
                ))
            })
    }
    /// A projection cannot silently replace namespace authority; ambiguity needs an explicit choice.
    pub(crate) fn nodeset_by_namespace(
        &self,
        namespace: &str,
    ) -> Result<&NodeSetInput, CodeGenError> {
        if let Some(id) = self.model_sources.get(namespace) {
            let value = self.nodeset_by_source(id)?;
            if value.uri() != namespace {
                return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                    "model authority namespace mismatch",
                )));
            }
            return Ok(value);
        }
        let mut matches = self
            .nodesets
            .iter()
            .filter(|(_, value)| value.uri() == namespace);
        let first = matches.next().ok_or_else(|| {
            CodeGenError::new(CodeGenErrorKind::InputContract(
                "missing model namespace authority",
            ))
        })?;
        if matches.next().is_some() {
            return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                "ambiguous model namespace requires explicit authority",
            )));
        }
        Ok(&first.1)
    }
    /// XML-schema namespace lookup never falls back to a filename or insertion order.
    pub(crate) fn xml_schema_by_namespace(
        &self,
        namespace: &str,
    ) -> Result<&XmlSchemaInput, CodeGenError> {
        if let Some(id) = self.xml_schema_sources.get(namespace) {
            let value = self.xml_schema_by_source(id)?;
            if value.namespace() != namespace {
                return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                    "XML-schema authority namespace mismatch",
                )));
            }
            return Ok(value);
        }
        let mut matches = self
            .xml_schemas
            .iter()
            .filter(|(_, value)| value.namespace() == namespace);
        let first = matches.next().ok_or_else(|| {
            CodeGenError::new(CodeGenErrorKind::InputContract(
                "missing XML-schema namespace authority",
            ))
        })?;
        if matches.next().is_some() {
            return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                "ambiguous XML-schema namespace requires explicit authority",
            )));
        }
        Ok(&first.1)
    }
}
