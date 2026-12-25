//! Identity, delegation, DID, and signing error types.

use thiserror::Error;

use crate::did::Did;

/// Result alias for `rings-identity`.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors produced by DID arithmetic, delegation verification, and signing primitives.
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum Error {
    /// Cryptographic primitive error from `rings-crypto`.
    #[error(transparent)]
    Crypto(#[from] rings_crypto::error::CryptoError),
    /// Unknown account type or unsupported delegator verification key.
    #[error("Unknown account")]
    UnknownAccount,
    /// Postcard serialization failed.
    #[error("Codec serialize error: {0}")]
    CodecSerialize(rings_codec::Error),
    /// The supplied delegatee secret key does not match the delegation's delegatee DID.
    #[error("Delegatee key mismatch: expected {expected}, actual {actual}")]
    DelegateeKeyMismatch {
        /// DID bound inside the delegation.
        expected: Did,
        /// DID derived from the supplied key material.
        actual: Did,
    },
    /// The supplied hybrid KEM key does not match the delegation's KEM commitment digest.
    #[error("Delegatee KEM digest mismatch")]
    DelegateeKemDigestMismatch,
    /// Delegation is not yet valid at the judged instant.
    #[error("Delegation is not yet valid")]
    DelegationNotYetValid,
    /// Delegation has expired at the judged instant.
    #[error("Delegation expired")]
    DelegationExpired,
    /// Base58Check or key-bundle decoding failed.
    #[error("Decode error")]
    Decode,
    /// Base58Check or key-bundle encoding failed.
    #[error("Encode error")]
    Encode,
    /// JSON deserialization failed.
    #[error("Deserialize error: {0}")]
    Deserialize(serde_json::Error),
    /// JSON serialization failed.
    #[error("Serialize error")]
    SerializeError,
    /// Affine DID rotation received a zero scalar.
    #[error("Invalid affine scalar")]
    InvalidAffineScalar,
    /// Malformed hex DID string.
    #[error("Bad hex DID")]
    BadCHexInCache,
    /// Invalid signed payload or message envelope.
    #[error("Invalid message: {0}")]
    InvalidMessage(String),
}

#[cfg(target_family = "wasm")]
impl From<Error> for wasm_bindgen::JsValue {
    fn from(err: Error) -> Self {
        wasm_bindgen::JsValue::from_str(&err.to_string())
    }
}
