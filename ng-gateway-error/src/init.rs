use thiserror::Error;

/// Error type for InitContext operations
#[derive(Error, Debug)]
pub enum InitContextError {
    /// A concrete component failure preserves its original source.
    #[error("{stage} initialization failed: {cause}")]
    Component {
        /// Initialization operation whose source failed.
        stage: &'static str,
        /// Original typed failure, without formatting away its identity.
        #[source]
        cause: Box<dyn std::error::Error + Send + Sync>,
    },
    /// Returned when a key is not found in the context
    #[error("key not found: {0}")]
    KeyNotFound(String),
    /// Returned when type conversion fails
    #[error("type mismatch: {0}")]
    TypeMismatch(String),
    /// Returned when a primitive error occurs
    #[error("primitive error: {0}")]
    Primitive(String),
}
