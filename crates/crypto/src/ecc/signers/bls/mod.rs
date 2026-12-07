//! signer of bls
//! A module for signing messages using BLS (Boneh-Lynn-Shacham) and secp256k1-compatible secret key bytes.
//!
//! This module provides functionality for generating private and public keys, signing messages,
//! and verifying signatures using both BLS and secp256k1 cryptographic standards.
//! It integrates the use of random number generation for key creation and provides conversions
//! between different key types.

use std::collections::BTreeSet;

use ark_bls12_381::fr::Fr;
use ark_bls12_381::g2::Config as G2Config;
use ark_bls12_381::Bls12_381;
use ark_bls12_381::G1Projective;
use ark_bls12_381::G2Projective;
use ark_ec::hashing::curve_maps::wb::WBMap;
use ark_ec::hashing::map_to_curve_hasher::MapToCurveBasedHasher;
use ark_ec::hashing::HashToCurve;
use ark_ec::pairing::Pairing;
use ark_ec::PrimeGroup;
use ark_ff::fields::field_hashers::DefaultFieldHasher;
use ark_ff::PrimeField;
use ark_ff::Zero;
use ark_serialize::CanonicalDeserialize;
use ark_serialize::CanonicalSerialize;
use hkdf::Hkdf;
use rand::RngCore;
use zeroize::Zeroizing;

use crate::ecc::PublicKey;
use crate::ecc::SecretKey;
use crate::entropy::SystemEntropy;
use crate::error::CryptoError as Error;
use crate::error::Result;

/// this is from `<https://docs.rs/bls-signatures/latest/src/bls_signatures/signature.rs.html#24>`
const CSUITE: &[u8] = b"BLS_SIG_BLS12381G2_XMD:SHA-256_SSWU_RO_NUL_";
/// HKDF salt used when deriving a BLS12-381 scalar from a [`SecretKey`].
const BLS_KEYGEN_SALT: &[u8] = b"BLS-SIG-KEYGEN-SALT-";
/// HKDF info domain separator for BLS12-381 key derivation.
const BLS_KEYGEN_INFO: &[u8] = b"rings-core:bls12-381:keygen:v1";

/// Adapter over `sha2::Sha256` (0.11) for `ark-ff` 0.6's [`DefaultFieldHasher`], which bounds its
/// hash by `digest` 0.10's `FixedOutputReset`.
#[derive(Clone, Default)]
struct BlsSha256(sha2::Sha256);

impl digest::OutputSizeUser for BlsSha256 {
    type OutputSize = digest::consts::U32;
}

impl digest::Update for BlsSha256 {
    fn update(&mut self, data: &[u8]) {
        sha2::Digest::update(&mut self.0, data);
    }
}

impl digest::Reset for BlsSha256 {
    fn reset(&mut self) {
        sha2::Digest::reset(&mut self.0);
    }
}

impl digest::FixedOutput for BlsSha256 {
    fn finalize_into(self, out: &mut digest::Output<Self>) {
        let digest = sha2::Digest::finalize(self.0);
        out.copy_from_slice(digest.as_slice());
    }
}

impl digest::FixedOutputReset for BlsSha256 {
    fn finalize_into_reset(&mut self, out: &mut digest::Output<Self>) {
        let digest = sha2::Digest::finalize_reset(&mut self.0);
        out.copy_from_slice(digest.as_slice());
    }
}

/// Represents a BLS signature, stored as a 96-byte array.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Signature(pub [u8; 96]);

/// Generate a random BLS secret key from an explicit cryptographic RNG.
pub fn random_sk_with_rng(rng: &mut (impl RngCore + rand::CryptoRng)) -> Result<SecretKey> {
    Ok(SecretKey::random_with_rng(rng))
}

/// this function is used to generate a random secret key
pub fn random_sk() -> Result<SecretKey> {
    random_sk_with_rng(&mut SystemEntropy)
}

/// Deserialize a compressed arkworks group element from a fixed-size byte array.
fn from_compressed<T: CanonicalDeserialize, const S: usize>(a: &[u8; S]) -> Result<T> {
    T::deserialize_compressed(&a[..]).map_err(|_| Error::EccDeserializeFailed)
}

/// Serialize an arkworks group element into a fixed-size compressed byte array.
fn to_compressed<T: CanonicalSerialize, const S: usize>(s: &T) -> Result<[u8; S]> {
    let mut data: Vec<u8> = vec![];
    s.serialize_compressed(&mut data)
        .map_err(|_| Error::EccSerializeFailed)?;
    assert_eq!(s.compressed_size(), S);
    assert_eq!(data.len(), S);
    let ret: [u8; S] = data.try_into().map_err(|_| Error::EccSerializeFailed)?;
    Ok(ret)
}

impl TryFrom<&SecretKey> for Fr {
    type Error = Error;

    fn try_from(sk: &SecretKey) -> Result<Fr> {
        let ikm = sk.ser();
        let hkdf = Hkdf::<sha2::Sha256>::new(Some(BLS_KEYGEN_SALT), ikm.as_slice());
        for counter in 0u8..=u8::MAX {
            let mut okm = Zeroizing::new([0u8; 48]);
            let info = [BLS_KEYGEN_INFO, &[0, counter]].concat();
            hkdf.expand(&info, okm.as_mut_slice())
                .map_err(|_| Error::PrivateKeyBadFormat)?;
            let scalar = Fr::from_be_bytes_mod_order(okm.as_slice());
            if !scalar.is_zero() {
                return Ok(scalar);
            }
        }
        Err(Error::ZeroScalar)
    }
}

impl TryFrom<Fr> for SecretKey {
    type Error = Error;
    fn try_from(sk: Fr) -> Result<SecretKey> {
        let data: [u8; 32] = to_compressed(&sk)?;
        SecretKey::from_bytes(data)
    }
}

impl TryFrom<Signature> for G2Projective {
    type Error = Error;
    fn try_from(s: Signature) -> Result<Self> {
        let point: Self = from_compressed(&s.0)?;
        if point.is_zero() {
            return Err(Error::IdentityElement);
        }
        Ok(point)
    }
}

impl TryFrom<G2Projective> for Signature {
    type Error = Error;
    fn try_from(s: G2Projective) -> Result<Self> {
        if s.is_zero() {
            return Err(Error::IdentityElement);
        }
        Ok(Signature(to_compressed(&s)?))
    }
}

impl TryFrom<G1Projective> for PublicKey<48> {
    type Error = Error;
    fn try_from(p: G1Projective) -> Result<Self> {
        if p.is_zero() {
            return Err(Error::IdentityElement);
        }
        Ok(PublicKey(to_compressed::<G1Projective, 48>(&p)?))
    }
}

impl TryFrom<PublicKey<48>> for G1Projective {
    type Error = Error;
    fn try_from(pk: PublicKey<48>) -> Result<Self> {
        let data: [u8; 48] = pk.0;
        let ret: Self = from_compressed(&data)?;
        if ret.is_zero() {
            return Err(Error::IdentityElement);
        }
        Ok(ret)
    }
}

/// Hashes a message to a 96-byte array using BLS
/// `<https://datatracker.ietf.org/doc/draft-irtf-cfrg-hash-to-curve/>`
pub fn hash_to_curve(msg: &[u8]) -> Result<[u8; 96]> {
    // let swu_map: WBMap<G1Config> = WBMap::new().unwrap();
    let hasher = MapToCurveBasedHasher::<
        G2Projective,
        DefaultFieldHasher<BlsSha256, 128>,
        WBMap<G2Config>,
    >::new(CSUITE)
    .map_err(|_| Error::CurveHasherInitFailed)?;
    let hashed = hasher.hash(msg).map_err(|_| Error::CurveHasherFailed)?;
    let ret: [u8; 96] = to_compressed(&hashed)?;
    Ok(ret)
}

/// Sign hashed message with bls privatekey
pub fn sign_hash(sk: &SecretKey, hashed_msg: &[u8; 96]) -> Result<Signature> {
    let sk: Fr = sk.try_into()?;
    let msg: G2Projective = from_compressed(hashed_msg)?;
    Ok(Signature(to_compressed(&(msg * sk))?))
}

/// Sign message with bls privatekey
/// signature = hash_into_g2(message) * sk
pub fn sign(sk: &SecretKey, msg: &[u8]) -> Result<Signature> {
    let sk: Fr = sk.try_into()?;
    let hashed_msg = hash_to_curve(msg)?;
    let msg: G2Projective = from_compressed(&hashed_msg)?;
    Ok(Signature(to_compressed(&(msg * sk))?))
}

/// Verifies that the signature is the actual aggregated signature of hashes - pubkeys. Calculated by
/// e(g1, signature) == \prod_{i = 0}^n e(pk_i, hash_i).
///
/// Follows RFC 9380 / IETF BLS basic-scheme `CoreAggregateVerify`: all message hashes in a
/// multi-signer aggregate (`hashes.len() > 1`) must be distinct, and identity points in `G1` or
/// `G2` are rejected.
pub fn verify_hash(hashes: &[[u8; 96]], sig: &Signature, pks: &[PublicKey<48>]) -> Result<bool> {
    if hashes.is_empty() || hashes.len() != pks.len() {
        return Err(Error::BlsInputLengthMismatch);
    }
    if hashes.len() > 1 {
        let mut unique = BTreeSet::new();
        for hash in hashes {
            if !unique.insert(hash.as_slice()) {
                return Ok(false);
            }
        }
    }
    let sig: G2Projective = sig.clone().try_into()?;
    let g1 = G1Projective::generator();
    let e1 = Bls12_381::pairing(g1, sig);

    let hashes: Vec<G2Projective> = hashes
        .iter()
        .map(|hash| {
            let point: G2Projective = from_compressed(hash)?;
            if point.is_zero() {
                return Err(Error::IdentityElement);
            }
            Ok(point)
        })
        .collect::<Result<Vec<G2Projective>>>()?;

    let pks: Vec<G1Projective> = pks
        .iter()
        .map(|pk| (*pk).try_into())
        .collect::<Result<Vec<G1Projective>>>()?;

    let mm_out = Bls12_381::multi_miller_loop(pks, hashes);
    if let Some(e2) = Bls12_381::final_exponentiation(mm_out) {
        Ok(e1 == e2)
    } else {
        Ok(false)
    }
}

/// Verifies that the signature is the actual aggregated signature of messages - pubkeys. Calculated by
/// e(g1, signature) == \prod_{i = 0}^n e(pk_i, hash_to_curve(message_i)).
pub fn verify(msgs: &[&[u8]], sig: &Signature, pks: &[PublicKey<48>]) -> Result<bool> {
    if msgs.is_empty() || msgs.len() != pks.len() {
        return Err(Error::BlsInputLengthMismatch);
    }
    let hashes: Vec<[u8; 96]> = msgs
        .iter()
        .map(|msg| hash_to_curve(msg))
        .collect::<Result<Vec<[u8; 96]>>>()?;
    verify_hash(hashes.as_slice(), sig, pks)
}

/// Aggregate signatures by multiplying them together.
///
/// Calculated by `signature = sum_{i = 0}^n signature_i`.
pub fn aggregate(signatures: &[Signature]) -> Result<Signature> {
    signatures
        .iter()
        .map(|sig| sig.clone().try_into())
        .collect::<Result<Vec<G2Projective>>>()?
        .iter()
        .sum::<G2Projective>()
        .try_into()
}

/// Validate that a 48-byte encoded public key is a valid BLS12-381 G1 curve point.
pub fn validate_public_key(pubkey: PublicKey<48>) -> Result<()> {
    let _: G1Projective = pubkey.try_into().map_err(|_| Error::InvalidPublicKey)?;
    Ok(())
}

/// Converts a BLS private key to a BLS public key.
/// Get the public key for this private key. Calculated by pk = g1 * sk.
pub fn public_key(key: &SecretKey) -> Result<PublicKey<48>> {
    let sk: Fr = key.try_into()?;
    let g1 = G1Projective::generator();
    (g1 * sk).try_into()
}

#[cfg(test)]
mod test_bls;
