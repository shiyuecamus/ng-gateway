use std::error::Error as StdError;
use thiserror::Error;

/// Failure to initialize an application component.
#[derive(Error, Debug)]
pub enum InitContextError {
    /// A concrete component failure preserves its original source.
    #[error("{stage} initialization failed: {cause}")]
    Component {
        /// Initialization operation whose source failed.
        stage: &'static str,
        /// Original typed failure, without formatting away its identity.
        #[source]
        cause: Box<dyn StdError + Send + Sync>,
    },
    /// A bundled artifact could not be prepared during initialization.
    #[error("primitive error: {0}")]
    Primitive(String),
}
