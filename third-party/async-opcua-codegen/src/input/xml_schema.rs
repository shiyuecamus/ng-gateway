use std::path::Path;
use std::path::PathBuf;

use opcua_xml::schema::xml_schema::XmlSchema;

use crate::error::CodeGenError;

/// Parsed XML schema (.xsd) file input.
pub struct XmlSchemaInput {
    xml: XmlSchema,
    namespace: String,
    path: PathBuf,
}

impl XmlSchemaInput {
    /// The parsed XML file.
    pub fn xml(&self) -> &XmlSchema {
        &self.xml
    }

    /// The namespace this XSD file targets.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Relative path to the file this was loaded from.
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn from_xml(xml: XmlSchema, path: &Path) -> Result<Self, CodeGenError> {
        Ok(Self {
            namespace: xml
                .target_namespace
                .clone()
                .ok_or_else(|| CodeGenError::missing_required_value("targetNamespace"))?,
            xml,
            path: path.to_owned(),
        })
    }
}
