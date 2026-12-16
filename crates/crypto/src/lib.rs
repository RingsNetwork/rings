#![deny(missing_docs)]
#![deny(clippy::missing_docs_in_private_items)]
#![cfg_attr(
    test,
    allow(
        clippy::allow_attributes,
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
//! storage runtime in `rings-core`, with strict internal layering:
//!
//! - [`types`] and [`hash`] provide algorithm-neutral key-byte containers
//!   ([`types::PublicKey`], [`types::BoxedPublicKey`], [`types::PublicKeyAddress`],
//!   [`types::HashStr`]) and hash/address helpers ([`hash::keccak256`],
//!   [`hash::domain_separated_address`]).
//! - [`ecc`] provides classical elliptic-curve groups, prime-order carriers,
//!   ElGamal group and AEAD encryption, and classical signature schemes
//!   (`secp256k1`, `eip191`, `bip137`, `ed25519`, `secp256r1`, `bls`).
//! - [`lattice`] provides algebraic cyclotomic ring and free-module carriers
//!   (including FIPS 203/204 NTT domains) together with pure NIST FIPS 204
//!   `ML-DSA-44` signatures, with zero dependency on [`ecc`].
//! - [`slh_dsa`] provides NIST FIPS 205 stateless hash-based signatures
//!   (`SLH-DSA-SHA2-128s`), with zero dependency on [`ecc`] or [`lattice`].
//! - [`hybrid`] composes [`ecc`] and [`lattice`] into post-quantum hybrid
//!   schemes (`Secp256k1MlKem768` KEM-AEAD and `Secp256k1MlDsa44` signatures).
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
/// Cryptographic hash functions and domain-separated address derivation.
pub mod hash;
/// Hybrid classical (`ecc`) + post-quantum (`lattice`) combiners.
pub mod hybrid;
/// Algebraic module-lattice abstractions and pure post-quantum lattice primitives.
pub mod lattice;
/// NIST FIPS 205 stateless hash-based signature scheme (`SLH-DSA-SHA2-128s`).
pub mod slh_dsa;
/// Algorithm-neutral public-key byte containers and address/digest wrappers.
pub mod types;
