//! Generation failures retaining input location and operation context.

use std::fmt::Display;
use std::num::ParseFloatError;
use std::num::ParseIntError;
use std::str::ParseBoolError;
use std::sync::Arc;

use thiserror::Error;

#[derive(Error, Debug, Clone)]
/// Semantic failure category before an output batch can be applied.
pub enum CodeGenErrorKind {
    #[error("Failed to load XML: {0}")]
    /// Schema XML cannot be decoded.
    Xml(#[from] opcua_xml::error::XmlError),
    #[error("Missing required field: {0}")]
    /// A required schema field is absent.
    MissingRequiredValue(&'static str),
    #[error("Wrong format on field. Expected {0}, got {1}")]
    /// A schema value has a different format from the required one.
    WrongFormat(String, String),
    #[error("Failed to parse {0} as integer.")]
    /// An integer field cannot be parsed.
    ParseInt(String, ParseIntError),
    #[error("Failed to parse {0} as bool.")]
    /// A boolean field cannot be parsed.
    ParseBool(String, ParseBoolError),
    #[error("Failed to parse {0} as float.")]
    /// A floating point field cannot be parsed.
    ParseFloat(String, ParseFloatError),
    #[error("{0}")]
    /// An explicit generation invariant or input policy was rejected.
    Other(String),
    #[error("Failed to generate code: {0}")]
    /// A Rust syntax tree cannot be parsed or generated.
    Syn(#[from] syn::Error),
    #[error("{0}: {1}")]
    /// An input or artifact I/O operation failed.
    Io(String, #[source] Arc<std::io::Error>),
    /// Strict YAML syntax, schema, or resource-budget validation failed.
    #[error("Invalid generation configuration: {0}")]
    Configuration(#[source] Arc<serde_saphyr::Error>),
    /// The original generation was cancelled before work or publication admission.
    #[error("original generation cancelled")]
    Cancelled,
    /// The original fixed deadline expired.
    #[error("original generation deadline expired")]
    Deadline,
    /// Aggregate raw-byte admission or allocation failed.
    #[error("generation byte quota or allocation refused")]
    Quota,
    /// An explicit source identity or format contract was rejected.
    #[error("input contract rejected: {0}")]
    InputContract(&'static str),
    /// A declared input-work bound was exceeded.
    #[error("input limit exceeded: {0}")]
    InputLimit(&'static str),
    /// Actual captured bytes do not match the recipe's expected source digest.
    #[error("declared source SHA256 mismatch")]
    DigestMismatch,
    /// Structural XML admission failed before native tree loading.
    #[error("XML structural admission failed: {0}")]
    XmlAdmission(#[source] Arc<quick_xml::Error>),
    /// The bounded native XML tree parser rejected the original bytes.
    #[error("XML tree parse failed: {0}")]
    XmlTree(#[source] Arc<roxmltree::Error>),
    /// Strict numeric CSV syntax or identity contract failed at an original record.
    #[error("CSV record {record}: {reason}")]
    Csv {
        /// One-based original record ordinal; zero denotes the table envelope.
        record: usize,
        /// Stable bounded failure category, without echoing source values.
        reason: &'static str,
    },
}
#[derive(Error, Debug, Clone)]
/// A general error type produced by code generation.
pub struct CodeGenError {
    #[source]
    kind: Box<CodeGenErrorKind>,
    context: Option<String>,
    file: Option<String>,
}

impl CodeGenError {
    /// The inner error kind.
    pub fn kind(&self) -> &CodeGenErrorKind {
        &self.kind
    }
    /// Optional context, indicating exactly where this error happened.
    pub fn context(&self) -> Option<&str> {
        self.context.as_deref()
    }
    /// The file that produced this error.
    pub fn file(&self) -> Option<&str> {
        self.file.as_deref()
    }
}

impl Display for CodeGenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Code generation failed: {}", self.kind)?;
        if let Some(context) = &self.context {
            write!(f, ", while {context}")?;
        }
        if let Some(file) = &self.file {
            write!(f, ", while loading file {file}")?;
        }
        Ok(())
    }
}

impl From<ParseIntError> for CodeGenError {
    fn from(value: ParseIntError) -> Self {
        Self::new(CodeGenErrorKind::ParseInt("content".to_owned(), value))
    }
}

impl From<ParseBoolError> for CodeGenError {
    fn from(value: ParseBoolError) -> Self {
        Self::new(CodeGenErrorKind::ParseBool("content".to_owned(), value))
    }
}

impl From<ParseFloatError> for CodeGenError {
    fn from(value: ParseFloatError) -> Self {
        Self::new(CodeGenErrorKind::ParseFloat("content".to_owned(), value))
    }
}

impl From<opcua_xml::error::XmlError> for CodeGenError {
    fn from(value: opcua_xml::error::XmlError) -> Self {
        Self::new(value.into())
    }
}

impl From<syn::Error> for CodeGenError {
    fn from(value: syn::Error) -> Self {
        Self::new(value.into())
    }
}

impl CodeGenError {
    /// Create a code gen error for some IO error.
    pub fn io(msg: &str, e: std::io::Error) -> Self {
        Self::new(CodeGenErrorKind::Io(msg.to_owned(), Arc::new(e)))
    }

    /// Create some general code gen error.
    pub fn other(msg: impl Into<String>) -> Self {
        Self::new(CodeGenErrorKind::Other(msg.into()))
    }

    /// Create a code gen error for a [ParseIntError].
    pub fn parse_int(field: impl Into<String>, error: ParseIntError) -> Self {
        Self::new(CodeGenErrorKind::ParseInt(field.into(), error))
    }

    /// Create a code gen error indicating that a value did not match the expected format.
    pub fn wrong_format(format: impl Into<String>, value: impl Into<String>) -> Self {
        Self::new(CodeGenErrorKind::WrongFormat(format.into(), value.into()))
    }

    /// Create a code gen error indicating that a required value is missing.
    pub fn missing_required_value(name: &'static str) -> Self {
        Self::new(CodeGenErrorKind::MissingRequiredValue(name))
    }

    /// Add context to the code gen error. This should indicate where
    /// the error occured.
    pub fn with_context(mut self, context: impl Into<String>) -> Self {
        self.context = Some(context.into());
        self
    }

    /// Add context of which _file_ caused the code gen error.
    pub fn in_file(mut self, file: impl Into<String>) -> Self {
        self.file = Some(file.into());
        self
    }

    /// Create a new code gen error from a [CodeGenErrorKind].
    pub fn new(kind: CodeGenErrorKind) -> Self {
        Self {
            kind: Box::new(kind),
            context: None,
            file: None,
        }
    }
}

impl From<serde_saphyr::Error> for CodeGenError {
    fn from(error: serde_saphyr::Error) -> Self {
        Self::new(CodeGenErrorKind::Configuration(Arc::new(error)))
    }
}
