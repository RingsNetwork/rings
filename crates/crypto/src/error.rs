//! Cryptographic error taxonomy shared by `rings-crypto` and `rings-core`.

/// Errors returned by cryptographic operations in `rings-crypto`.
#[derive(thiserror::Error, Debug)]
#[non_exhaustive]
pub enum CryptoError {
    /// The BLS aggregate verifier received different numbers of hashes and public keys.
    #[error("BLS hash and public key counts differ")]
    BlsInputLengthMismatch,

    /// Serialize affine failed.
    #[error("Serialize affine failed")]
    EccSerializeFailed,

    /// Deserialize affine failed.
    #[error("desrialize affine failed")]
    EccDeserializeFailed,

    /// Failed to initialize curve hasher.
    #[error("Failed to initialize Curve hasher")]
    CurveHasherInitFailed,

    /// Failed to hash data into curve.
    #[error("Failed to hash data into cruve")]
    CurveHasherFailed,

    /// Ed25519/EdDSA pubkey bad format.
    #[error("Ed25519/EdDSA pubkey bad format")]
    EdDSAPublicKeyBadFormat,

    /// Secp256k1/ECDSA pubkey bad format.
    #[error("Secp256k1/ECDSA pubkey bad format")]
    ECDSAPublicKeyBadFormat,

    /// Failed to lift encoded plaintext into a secp256k1 point.
    #[error("Failed to lift encoded plaintext into a secp256k1 point")]
    Secp256k1PointLiftFailed,

    /// Secp256r1/ECDSA error.
    #[error("Secp256r1/ECDSA Error: {0}")]
    ECDSAError(#[from] ecdsa::Error),

    /// ECDSA or EdDSA pubkey bad format.
    #[error("ECDSA or EdDSA pubkey bad format")]
    PublicKeyBadFormat,

    /// Private key bad format.
    #[error("private bad format")]
    PrivateKeyBadFormat,

    /// Invalid public key.
    #[error("InvalidPublicKey")]
    InvalidPublicKey,

    /// A group element is the identity where `G \ {O}` is required.
    #[error("group element is the identity")]
    IdentityElement,

    /// A scalar is zero where `Z_n^*` is required.
    #[error("scalar is zero")]
    ZeroScalar,

    /// Encode a byte vector into a base58-check string, adding 4 bytes checksum.
    #[error("Encode a byte vector into a base58-check string, adds 4 bytes checksum")]
    Encode,

    /// Decode a base58-check string into a byte vector.
    #[error("Decode base58-encoded with 4 bytes checksum string into a byte vector")]
    Decode,

    /// Invalid hexadecimal string.
    #[error("Invalid hexadecimal id in directory cache")]
    BadHexInCache(#[from] hex::FromHexError),

    /// Slice conversion error when decoding fixed-length byte arrays.
    #[error("Invalid hexadecimal id in directory cache")]
    BadArrayInCache(#[from] std::array::TryFromSliceError),

    /// Codec serialization error.
    #[error("Codec serialization error")]
    CodecSerialize(#[source] rings_codec::Error),

    /// Codec deserialization error.
    #[error("Codec deserialization error")]
    CodecDeserialize(#[source] rings_codec::Error),

    /// Failed to verify message signature.
    #[error("Failed on verify message signature")]
    VerifySignatureFailed,

    /// ECDSA invalid recovery ID.
    #[error("ECDSA Invalid recover Id {0}")]
    InvalidRecoverId(u8),

    /// A signature is not the exact length its algorithm's signatures have.
    #[error("A {algorithm} signature has {expected} bytes, not {actual}")]
    InvalidSignatureLength {
        /// The signature algorithm.
        algorithm: &'static str,
        /// The length its signatures have.
        expected: usize,
        /// The length received.
        actual: usize,
    },

    /// Signature encoding is valid but not in its canonical form.
    #[error("Signature is not canonical")]
    NonCanonicalSignature,

    /// Message encryption failed.
    #[error("Message encryption failed")]
    MessageEncryptionFailed(String),

    /// Message decryption failed.
    #[error("Message decryption failed")]
    MessageDecryptionFailed(String),

    /// An ElGamal AEAD envelope carries the wrong number of wrapped-key blocks.
    #[error("ElGamal AEAD wrapped-key block count mismatch: expected {expected}, actual {actual}")]
    AeadWrappedKeyBlockCount {
        /// Number of blocks required to encode the fixed-size AEAD key.
        expected: usize,
        /// Number of blocks supplied by the envelope.
        actual: usize,
    },
}

/// Convenience result alias for `rings-crypto`.
pub type Result<T> = std::result::Result<T, CryptoError>;
