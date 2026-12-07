//! Sign and verify message with curve secp256r1 and ECDSA
//! This module support WebCrypto API
//! ref: <https://developer.mozilla.org/en-US/docs/Web/API/Web_Crypto_API>
//! To use this signature, message should be wrapped with prefix
//!
//! ```js
//! function messageWithPrefixToBytes(msg) {
//!     const prefix = "\x19Rings Signed Message:\n" + msg.length;
//!     const encoder = new TextEncoder();
//!
//!     const prefixBytes = encoder.encode(prefix);
//!     const msgBytes = encoder.encode(msg);
//!
//!     const combined = new Uint8Array(prefixBytes.length + msgBytes.length);
//!     combined.set(prefixBytes);
//!     combined.set(msgBytes, prefixBytes.length);
//!
//!     return combined;
//! }
//! ```
//!
//! And you can sign message with API of webcrypto like:
//!
//! ```js
//! let keyPair = await window.crypto.subtle.generateKey(
//! {
//!   name: "ECDSA",
//!   namedCurve: "P-256",
//! },
//!   true,
//!   ["sign", "verify"],
//! );
//!
//! let signature = await window.crypto.subtle.sign(
//!   {
//!    name: "ECDSA",
//!    hash: { name: "SHA-256" },
//!    namedCurve: "P-256"
//!   },
//!   keyPair.privateKey,
//!   encoded,
//! );
//! ```
//!
//! And verify your signature in rings network.

use ecdsa::signature::hazmat::PrehashVerifier;
use elliptic_curve::FieldBytes;
use p256;
use sha2::Digest;
use sha2::Sha256;
use subtle::CtOption;

use crate::ecc::domain_separated_address;
use crate::ecc::PublicKey;
use crate::ecc::PublicKeyAddress;
use crate::ecc::SecretKey;
use crate::error::CryptoError as Error;
use crate::error::Result;

/// Derive the domain-separated Rings address for a secp256r1 public key.
pub fn address(pubkey: &PublicKey<33>) -> PublicKeyAddress {
    domain_separated_address("secp256r1", &pubkey.0)
}

/// Derive the compressed 33-byte secp256r1 public key corresponding to `secret_key`.
pub fn public_key(secret_key: &SecretKey) -> Result<PublicKey<33>> {
    let sk_bytes: FieldBytes<p256::NistP256> = secret_key.into();
    let signing_key = ecdsa::SigningKey::<p256::NistP256>::from_bytes(&sk_bytes)?;
    let encoded = signing_key.verifying_key().to_sec1_point(false);
    let uncompressed = encoded
        .as_bytes()
        .get(1..)
        .ok_or(Error::PublicKeyBadFormat)?;
    PublicKey::from_u8(uncompressed)
}

/// sign function with `hash` data. Recover is no needed.
pub fn sign(sec: &SecretKey, hash: &[u8; 32]) -> Result<[u8; 64]> {
    let sk_bytes: FieldBytes<p256::NistP256> = sec.into();
    let sk = ecdsa::SigningKey::<p256::NistP256>::from_bytes(&sk_bytes)?;
    let (sig, _rid) = sk.sign_prehash_recoverable(hash);
    normalize_signature(sig.to_bytes())
}

/// Return the low-S canonical form of a raw 64-byte secp256r1 ECDSA signature.
pub fn normalize_signature(sig: impl AsRef<[u8]>) -> Result<[u8; 64]> {
    let signature = ecdsa::Signature::<p256::NistP256>::from_slice(sig.as_ref())?.normalize_s();
    let bytes = signature.to_bytes();
    let mut sig_bytes = [0u8; 64];
    sig_bytes.copy_from_slice(bytes.as_slice());
    Ok(sig_bytes)
}

/// Prefix a message with the Rings secp256r1 signing domain string.
pub fn magic_prefix(msg: &[u8]) -> Vec<u8> {
    let mut prefix_msg = format!("\x19Rings Signed Message:\n{}", msg.len()).into_bytes();
    prefix_msg.extend_from_slice(msg);
    prefix_msg.to_vec()
}

/// Hash a Rings-prefixed message with SHA-256.
pub fn hash(msg: &[u8]) -> [u8; 32] {
    let prefix_msg = magic_prefix(msg);
    let hash = Sha256::digest(prefix_msg);
    hash.into()
}

/// Verify message signed by secp256r1
pub fn verify(
    msg: &[u8],
    expected_address: &PublicKeyAddress,
    sig: impl AsRef<[u8]>,
    pubkey: &PublicKey<33>,
) -> bool {
    if address(pubkey) != *expected_address {
        return false;
    }
    let ct_pk: CtOption<Result<ecdsa::VerifyingKey<p256::NistP256>>> =
        (*pubkey).ct_try_into_secp256r1_pubkey();
    if !bool::from(ct_pk.is_some()) {
        return false;
    }
    let msg_hash = hash(msg);
    // The one length gate: `from_slice` refuses any signature other than 64 bytes.
    let signature = match ecdsa::Signature::<p256::NistP256>::from_slice(sig.as_ref()) {
        Ok(signature) if !super::ecdsa_signature_s_is_high(&signature) => signature,
        Ok(_) | Err(_) => return false,
    };
    let res: Result<()> = ct_pk.unwrap().and_then(|pk| {
        pk.verify_prehash(&msg_hash, &signature)
            .map_err(Error::ECDSAError)
    });
    res.is_ok()
}

#[cfg(test)]
mod test_secp256r1;
