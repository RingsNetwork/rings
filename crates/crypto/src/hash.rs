//! Cryptographic hash functions and domain-separated address derivation.

use crate::types::PublicKeyAddress;

/// Compute the Keccak-256 hash of input bytes.
pub fn keccak256(bytes: &[u8]) -> [u8; 32] {
    use tiny_keccak::Hasher;
    use tiny_keccak::Keccak;
    let mut output = [0u8; 32];
    let mut hasher = Keccak::v256();
    hasher.update(bytes);
    hasher.finalize(&mut output);
    output
}

/// Build the domain-separated public-key transcript `algorithm || 0x00 || raw_bytes`.
pub fn public_key_transcript(algorithm: &str, raw_bytes: &[u8]) -> Vec<u8> {
    let mut transcript = algorithm.as_bytes().to_vec();
    transcript.push(0);
    transcript.extend_from_slice(raw_bytes);
    transcript
}

/// Derive a 20-byte [`PublicKeyAddress`] from a domain-separated public-key
/// transcript `algorithm || 0x00 || raw_bytes`.
pub fn domain_separated_address(algorithm: &str, raw_bytes: &[u8]) -> PublicKeyAddress {
    PublicKeyAddress::from_slice(&keccak256(&public_key_transcript(algorithm, raw_bytes))[12..])
}
