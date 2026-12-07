//! ed25519 sign algorithm using ed25519_dalek
use ed25519_dalek::Signer;

use crate::ecc::domain_separated_address;
use crate::ecc::PublicKey;
use crate::ecc::PublicKeyAddress;
use crate::error::Result;

/// Derive the domain-separated Rings address for an Ed25519 public key.
pub fn address(pubkey: &PublicKey<33>) -> PublicKeyAddress {
    domain_separated_address("ed25519", &pubkey.0)
}

/// Validate that a 33-byte encoded public key is a valid Ed25519 verifying key.
pub fn validate_public_key(pubkey: PublicKey<33>) -> Result<()> {
    let _: ed25519_dalek::VerifyingKey = pubkey.try_into()?;
    Ok(())
}

/// Derive an Ed25519 public key from a 32-byte seed.
pub fn public_key(seed: &[u8; 32]) -> Result<PublicKey<33>> {
    let secret = ed25519_dalek::SigningKey::from_bytes(seed);
    let public = ed25519_dalek::VerifyingKey::from(&secret);
    Ok(public.into())
}

/// Sign raw message bytes with an Ed25519 seed.
pub fn sign(seed: &[u8; 32], msg: &[u8]) -> Result<[u8; 64]> {
    let secret = ed25519_dalek::SigningKey::from_bytes(seed);
    Ok(secret.sign(msg).to_bytes())
}

/// ref <https://www.rfc-editor.org/rfc/rfc8709>
pub fn verify(
    msg: &[u8],
    expected_address: &PublicKeyAddress,
    sig: impl AsRef<[u8]>,
    pubkey: &PublicKey<33>,
) -> bool {
    if address(pubkey) != *expected_address {
        return false;
    }
    // The one length gate: any signature other than 64 bytes is refused here.
    let sig_data = match <[u8; 64]>::try_from(sig.as_ref()) {
        Ok(sig_data) => sig_data,
        Err(_) => return false,
    };
    if let Ok(p) = TryInto::<ed25519_dalek::VerifyingKey>::try_into(*pubkey) {
        let s = ed25519_dalek::Signature::from_bytes(&sig_data);
        match p.verify_strict(msg, &s) {
            Ok(()) => true,
            Err(_) => false,
        }
    } else {
        false
    }
}

#[cfg(test)]
mod test_ed25519;
