//! Post-quantum hybrid KEM-DEM (`Secp256k1MlKem768` + `HKDF-SHA256` + `ChaCha20-Poly1305`) sealed
//! envelope (#928, #1410).

use chacha20poly1305::aead::Aead;
use chacha20poly1305::aead::AeadCore;
use chacha20poly1305::aead::KeyInit;
use chacha20poly1305::aead::Payload;
use chacha20poly1305::ChaCha20Poly1305;
use chacha20poly1305::Key;
use chacha20poly1305::Nonce;
use hkdf::Hkdf;
use rand::CryptoRng;
use rand::RngCore;
use serde::Deserialize;
use serde::Serialize;
use sha2::Sha256;
use zeroize::Zeroizing;

use super::Secp256k1MlKem768Ciphertext;
use super::Secp256k1MlKem768PublicKey;
use super::Secp256k1MlKem768SecretKey;
use crate::entropy::SystemEntropy;
use crate::error::CryptoError as Error;
use crate::error::Result;

/// Format version byte for [`KemAeadCiphertext`].
pub const KEM_AEAD_VERSION: u8 = 1;

/// Symmetric key byte length for `ChaCha20-Poly1305` (`32` bytes).
const KEM_AEAD_KEY_LEN: usize = 32;

/// Nonce byte length for `ChaCha20-Poly1305` (`12` bytes).
pub const KEM_AEAD_NONCE_LEN: usize = 12;

/// Domain-separation tag passed into [`Secp256k1MlKem768PublicKey::encapsulate_with_rng`].
const KEM_AEAD_KEM_DOMAIN: &[u8] = b"rings-core:kem-aead:kem:v1";

/// `HKDF-SHA256` salt separating `KemAeadCiphertext` DEM key derivation.
const KEM_AEAD_HKDF_SALT: &[u8] = b"rings-core:kem-aead:hkdf:v1";

/// `HKDF-SHA256` info label deriving the `32`-byte `ChaCha20-Poly1305` content key.
const KEM_AEAD_HKDF_INFO: &[u8] = b"rings-core:kem-aead:chacha20poly1305:v1";

/// Post-quantum hybrid `Secp256k1MlKem768` + `ChaCha20-Poly1305` ciphertext envelope.
///
/// Postcard binary overhead beyond `plaintext.len()` (for messages whose sealed payload length
/// `plaintext.len() + 16` lies in `[2^14, 2^21 - 1]`):
/// - `version`: `1` byte
/// - `kem_capsule`: `33` (`PublicKey<33>`) + `2 + 1,088` (`MlKem768Ciphertext`) = `1,123` bytes
/// - `nonce`: `12` bytes
/// - `ciphertext`: `3`-byte varint + `16`-byte `Poly1305` tag = `19` bytes
///
/// Total = `1,155` bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KemAeadCiphertext {
    /// Envelope wire format version ([`KEM_AEAD_VERSION`]).
    pub version: u8,
    /// Hybrid `Secp256k1MlKem768` encapsulation capsule (`1,121` raw bytes).
    pub kem_capsule: Secp256k1MlKem768Ciphertext,
    /// Random `96`-bit `ChaCha20-Poly1305` nonce (`12` bytes).
    pub nonce: [u8; KEM_AEAD_NONCE_LEN],
    /// AEAD ciphertext with appended `16`-byte `Poly1305` authentication tag.
    pub ciphertext: Vec<u8>,
}

/// Canonical associated-data transcript binding `(version, kem_capsule, aad)` into `Poly1305`.
#[derive(Serialize)]
struct KemAeadTranscript<'a> {
    /// Envelope format version.
    version: u8,
    /// Encapsulated hybrid KEM ciphertext capsule.
    kem_capsule: &'a Secp256k1MlKem768Ciphertext,
    /// Caller-supplied external associated data.
    aad: &'a [u8],
}

/// Serialize the domain-bound AEAD associated-data transcript.
fn kem_aead_associated_data(
    kem_capsule: &Secp256k1MlKem768Ciphertext,
    aad: &[u8],
) -> Result<Vec<u8>> {
    rings_codec::serialize(&KemAeadTranscript {
        version: KEM_AEAD_VERSION,
        kem_capsule,
        aad,
    })
    .map_err(Error::CodecSerialize)
}

/// Derive the `32`-byte `ChaCha20-Poly1305` content key from `shared_secret` and `aad`.
fn derive_kem_aead_key(
    shared_secret: &[u8; 32],
    aad: &[u8],
    encrypting: bool,
) -> Result<Zeroizing<[u8; KEM_AEAD_KEY_LEN]>> {
    let mut key = Zeroizing::new([0u8; KEM_AEAD_KEY_LEN]);
    Hkdf::<Sha256>::new(Some(KEM_AEAD_HKDF_SALT), shared_secret)
        .expand_multi_info(&[KEM_AEAD_HKDF_INFO, aad], key.as_mut_slice())
        .map_err(|_| {
            if encrypting {
                Error::MessageEncryptionFailed("KEM-AEAD key derivation failed".to_string())
            } else {
                Error::MessageDecryptionFailed("KEM-AEAD key derivation failed".to_string())
            }
        })?;
    Ok(key)
}

/// Seal `plaintext` to `recipient` using `Secp256k1MlKem768` + `ChaCha20-Poly1305` with an
/// explicit cryptographically secure `rng` for fresh KEM randomness and the AEAD nonce.
pub fn encrypt_kem_aead_with_rng(
    plaintext: &[u8],
    aad: &[u8],
    recipient: &Secp256k1MlKem768PublicKey,
    rng: &mut (impl RngCore + CryptoRng),
) -> Result<KemAeadCiphertext> {
    let (kem_capsule, shared_secret) = recipient.encapsulate_with_rng(KEM_AEAD_KEM_DOMAIN, rng)?;
    let key = derive_kem_aead_key(&shared_secret, aad, true)?;
    let nonce: [u8; KEM_AEAD_NONCE_LEN] = ChaCha20Poly1305::generate_nonce(&mut *rng).into();
    let associated_data = kem_aead_associated_data(&kem_capsule, aad)?;
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key.as_slice()));
    let ciphertext = cipher
        .encrypt(Nonce::from_slice(&nonce), Payload {
            msg: plaintext,
            aad: associated_data.as_slice(),
        })
        .map_err(|_| Error::MessageEncryptionFailed("KEM-AEAD seal failed".to_string()))?;
    Ok(KemAeadCiphertext {
        version: KEM_AEAD_VERSION,
        kem_capsule,
        nonce,
        ciphertext,
    })
}

/// Seal `plaintext` to `recipient` using [`SystemEntropy`].
pub fn encrypt_kem_aead(
    plaintext: &[u8],
    aad: &[u8],
    recipient: &Secp256k1MlKem768PublicKey,
) -> Result<KemAeadCiphertext> {
    encrypt_kem_aead_with_rng(plaintext, aad, recipient, &mut SystemEntropy)
}

/// Open `sealed` with `recipient_secret` and verify `aad`.
pub fn decrypt_kem_aead(
    sealed: &KemAeadCiphertext,
    aad: &[u8],
    recipient_secret: &Secp256k1MlKem768SecretKey,
) -> Result<Vec<u8>> {
    if sealed.version != KEM_AEAD_VERSION {
        return Err(Error::MessageDecryptionFailed(format!(
            "unsupported KEM-AEAD version {}",
            sealed.version
        )));
    }
    let shared_secret = recipient_secret
        .decapsulate(KEM_AEAD_KEM_DOMAIN, &sealed.kem_capsule)
        .map_err(|_| Error::MessageDecryptionFailed("KEM-AEAD decapsulation failed".to_string()))?;
    let key = derive_kem_aead_key(&shared_secret, aad, false)?;
    let associated_data = kem_aead_associated_data(&sealed.kem_capsule, aad)?;
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key.as_slice()));
    cipher
        .decrypt(Nonce::from_slice(&sealed.nonce), Payload {
            msg: sealed.ciphertext.as_slice(),
            aad: associated_data.as_slice(),
        })
        .map_err(|_| Error::MessageDecryptionFailed("KEM-AEAD open failed".to_string()))
}

#[cfg(test)]
mod tests {
    use rand::rngs::StdRng;
    use rand::SeedableRng;

    use super::*;

    #[test]
    fn test_kem_aead_sequential_seals_refresh_nonce_and_capsule() {
        let mut rng = StdRng::seed_from_u64(203);
        let recipient_sk = Secp256k1MlKem768SecretKey::random_with_rng(&mut rng).expect("keygen");
        let recipient_pk = recipient_sk.public_key().expect("pubkey");
        let message = b"same recipient and payload, fresh encapsulation and nonce";
        let aad = b"kem-aead nonce regression";

        let mut first =
            encrypt_kem_aead_with_rng(message, aad, &recipient_pk, &mut rng).expect("first seal");
        let second =
            encrypt_kem_aead_with_rng(message, aad, &recipient_pk, &mut rng).expect("second seal");
        assert_ne!(first.nonce, second.nonce);
        assert_ne!(first.kem_capsule, second.kem_capsule);
        for sealed in [&first, &second] {
            assert_eq!(
                decrypt_kem_aead(sealed, aad, &recipient_sk).expect("open"),
                message
            );
        }

        first.nonce[0] ^= 0x01;
        assert!(decrypt_kem_aead(&first, aad, &recipient_sk).is_err());
    }

    #[test]
    fn test_kem_aead_roundtrip_and_tamper_rejection() {
        let recipient_sk = Secp256k1MlKem768SecretKey::random().expect("keygen");
        let recipient_pk = recipient_sk.public_key().expect("pubkey");
        let other_sk = Secp256k1MlKem768SecretKey::random().expect("other keygen");
        let msg = b"post-quantum sealed mail payload";
        let aad = b"rings-node:mail:0x1111111111111111111111111111111111111111";

        let sealed = encrypt_kem_aead(msg, aad, &recipient_pk).expect("seal");
        let opened = decrypt_kem_aead(&sealed, aad, &recipient_sk).expect("open");
        assert_eq!(opened, msg);

        assert!(decrypt_kem_aead(&sealed, aad, &other_sk).is_err());
        assert!(decrypt_kem_aead(&sealed, b"wrong-aad", &recipient_sk).is_err());

        let mut bad_version = sealed.clone();
        bad_version.version = 2;
        assert!(decrypt_kem_aead(&bad_version, aad, &recipient_sk).is_err());

        let mut bad_ct = sealed;
        if let Some(byte) = bad_ct.ciphertext.first_mut() {
            *byte ^= 0x01;
        }
        assert!(decrypt_kem_aead(&bad_ct, aad, &recipient_sk).is_err());
    }
}
