/// A wrap `Result` contains custom errors.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors enum mapping global custom errors.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The incoming method name is not part of the Rings JSON-RPC surface.
    #[error("Invalid method.")]
    InvalidMethod,
}
