//! Errors produced by `rings-sphinx` signature validation and loop-shape construction.

use thiserror::Error;

/// Result alias for `rings-sphinx` validation and shape operations.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors returned by `rings-sphinx` configuration and loop-shape checks.
#[derive(Clone, Debug, Eq, PartialEq, Error)]
pub enum Error {
    /// A symbol or backend configuration string failed validation.
    #[error("invalid sphinx configuration: {0}")]
    InvalidConfig(String),
    /// A pipeline has no symbol application or more than the loop admits (#834 D4a).
    #[error("onion pipeline has {symbols} symbol applications; a loop admits 1 to {max_symbols}")]
    LoopSymbolsOutOfBounds {
        /// Number of symbol applications of the pipeline.
        symbols: usize,
        /// Largest number of symbol applications of one loop.
        max_symbols: usize,
    },
    /// Invalid wire or test data.
    #[error("invalid sphinx data")]
    InvalidData,
}
