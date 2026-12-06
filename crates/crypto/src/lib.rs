#![deny(missing_docs)]
#![deny(clippy::missing_docs_in_private_items)]
#![cfg_attr(
    test,
    allow(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::missing_docs_in_private_items,
        clippy::panic,
        clippy::unwrap_used
    )
)]

//! Pure cryptographic primitives for Rings.
//!
//! This crate separates Rings' cryptographic layer from the DHT, transport, and
//! storage runtime in `rings-core`:
//!
//! - [`ecc`] provides classical elliptic-curve groups, prime-order carriers,
//!   ElGamal group and AEAD encryption, and classical signature schemes
//!   (`secp256k1`, `eip191`, `bip137`, `ed25519`, `secp256r1`, `bls`).
//! - [`lattice`] provides algebraic cyclotomic ring and free-module carriers
//!   together with NIST post-quantum lattice primitives (`ML-KEM-768` hybrid
//!   KEM-AEAD, `ML-DSA-44`, and `secp256k1` + `ML-DSA-44` hybrid signatures).
//! - [`slh_dsa`] provides NIST FIPS 205 stateless hash-based signatures
//!   (`SLH-DSA-SHA2-128s`).
//! - [`entropy`] provides the [`entropy::SystemEntropy`] CSPRNG adapter and an
//!   optional `entropy-override` hook for deterministic simulation replay.
//! - [`base58_check`] provides checked Base58 decoding without upstream panics.
//! - [`error`] defines [`error::CryptoError`] and [`error::Result`].

/// Base58Check encoding and decoding helpers.
pub mod base58_check;
/// Classical elliptic-curve cryptography, ElGamal, and classical signers.
pub mod ecc;
/// Cryptographic entropy source and deterministic simulation override seam.
pub mod entropy;
/// Cryptographic error taxonomy.
pub mod error;
/// Algebraic module-lattice abstractions and post-quantum lattice primitives.
pub mod lattice;
/// NIST FIPS 205 stateless hash-based signature scheme (`SLH-DSA-SHA2-128s`).
pub mod slh_dsa;
