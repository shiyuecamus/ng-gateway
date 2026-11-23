use std::path::Path;
use std::path::PathBuf;

use opcua_xml::schema::opc_binary_schema::TypeDictionary;

/// A binary schema, meaning a schema file on the legacy .bsd format.
///
/// Note that this format is deprecated.
pub struct BinarySchemaInput {
    xml: TypeDictionary,
    path: PathBuf,
}

impl BinarySchemaInput {
    pub(super) fn from_xml(xml: TypeDictionary, path: &Path) -> Self {
        Self {
            xml,
            path: path.to_owned(),
        }
    }

    /// The parsed type dictionary XML.
    pub fn xml(&self) -> &TypeDictionary {
        &self.xml
    }

    /// The original path the file was found on.
    pub fn path(&self) -> &Path {
        &self.path
    }
}
