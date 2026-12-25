use rings_crypto::ecc::signers;
use rings_crypto::ecc::BoxedPublicKey;
use rings_crypto::ecc::PublicKey;
use rings_crypto::error::CryptoError;
use rings_crypto::lattice::ml_dsa::MlDsa44PublicKey;
use rings_crypto::slh_dsa::SlhDsa128sPublicKey;
use serde::Deserialize;
use serde::Serialize;

use crate::did::Did;
use crate::error::Error;
use crate::error::Result;
use crate::keys::SignatureAlgorithm;
use crate::keys::VerificationPublicKey;

/// An external account identity that can act as a delegator and verify account signatures.
///
/// Rings supports recoverable signatures identified by DID and non-recoverable signatures
/// identified by their verification public key, including both classical Web3/WebAuthn wallet
/// schemes and native post-quantum accounts (`ML-DSA-44`, `SLH-DSA-SHA2-128s`).
#[derive(Deserialize, Serialize, PartialEq, Eq, Debug, Clone)]
pub enum Account {
    /// secp256k1 recoverable account.
    Secp256k1(Did),
    /// secp256r1 account used by Web Crypto implementations.
    Secp256r1(PublicKey<33>),
    /// EIP-191 account.
    EIP191(Did),
    /// Bitcoin BIP-137 account.
    BIP137(Did),
    /// Ed25519 account.
    Ed25519(PublicKey<33>),
    /// BLS12-381 account.
    Bls12381(PublicKey<48>),
    /// NIST FIPS 204 `ML-DSA-44` post-quantum account (`1,312` bytes, heap-boxed).
    MlDsa44(MlDsa44PublicKey),
    /// NIST FIPS 205 `SLH-DSA-SHA2-128s` hash-based post-quantum account (`32` bytes).
    SlhDsaSha2_128s(SlhDsa128sPublicKey),
}

impl TryFrom<(String, String)> for Account {
    type Error = Error;

    fn try_from((account_entity, account_type): (String, String)) -> Result<Self> {
        Self::from_account_parts(&account_entity, &account_type)
    }
}

impl Account {
    /// Parse an `(account_entity, account_type)` pair into a validated [`Account`].
    pub fn from_account_parts(account_entity: &str, account_type: &str) -> Result<Self> {
        match account_type {
            "secp256k1" => Ok(Self::Secp256k1(account_entity.parse()?)),
            "eip191" => Ok(Self::EIP191(account_entity.parse()?)),
            "bip137" => Ok(Self::BIP137(account_entity.parse()?)),
            "secp256r1" => parse_secp256r1_account(account_entity),
            "ed25519" => {
                let public_key = PublicKey::try_from_b58t(account_entity)?;
                signers::ed25519::validate_public_key(public_key)?;
                Ok(Self::Ed25519(public_key))
            }
            "bls12-381" | "bls12381" => {
                let public_key = public_key_from_b58m_exact(account_entity)?;
                signers::bls::validate_public_key(public_key)?;
                Ok(Self::Bls12381(public_key))
            }
            "ml-dsa-44" | "mldsa44" => parse_ml_dsa_44_account(account_entity),
            "slh-dsa-sha2-128s" | "slhdsa128s" => {
                let public_key = public_key_from_b58m_exact(account_entity)?;
                Ok(Self::SlhDsaSha2_128s(public_key))
            }
            _ => Err(Error::UnknownAccount),
        }
    }

    /// Signature algorithm for this account.
    pub const fn algorithm(&self) -> SignatureAlgorithm {
        match self {
            Self::Secp256k1(_) => SignatureAlgorithm::Secp256k1,
            Self::Secp256r1(_) => SignatureAlgorithm::Secp256r1,
            Self::EIP191(_) => SignatureAlgorithm::Eip191,
            Self::BIP137(_) => SignatureAlgorithm::Bip137,
            Self::Ed25519(_) => SignatureAlgorithm::Ed25519,
            Self::Bls12381(_) => SignatureAlgorithm::Bls12381,
            Self::MlDsa44(_) => SignatureAlgorithm::MlDsa44,
            Self::SlhDsaSha2_128s(_) => SignatureAlgorithm::SlhDsaSha2_128s,
        }
    }

    /// Return the explicit [`VerificationPublicKey`] for non-recoverable accounts.
    fn explicit_verification_key(&self) -> Option<VerificationPublicKey> {
        match self {
            Self::Secp256k1(_) | Self::EIP191(_) | Self::BIP137(_) => None,
            Self::Secp256r1(pk) => Some(VerificationPublicKey::Secp256r1(*pk)),
            Self::Ed25519(pk) => Some(VerificationPublicKey::Ed25519(*pk)),
            Self::Bls12381(pk) => Some(VerificationPublicKey::Bls12381(*pk)),
            Self::MlDsa44(pk) => Some(VerificationPublicKey::MlDsa44(pk.clone())),
            Self::SlhDsaSha2_128s(pk) => Some(VerificationPublicKey::SlhDsaSha2_128s(*pk)),
        }
    }

    /// Return the [`Did`] represented by this account.
    pub fn did(&self) -> Did {
        match self {
            Self::Secp256k1(did) | Self::EIP191(did) | Self::BIP137(did) => *did,
            Self::Secp256r1(pk) => VerificationPublicKey::Secp256r1(*pk).did(),
            Self::Ed25519(pk) => VerificationPublicKey::Ed25519(*pk).did(),
            Self::Bls12381(pk) => VerificationPublicKey::Bls12381(*pk).did(),
            Self::MlDsa44(pk) => VerificationPublicKey::MlDsa44(pk.clone()).did(),
            Self::SlhDsaSha2_128s(pk) => VerificationPublicKey::SlhDsaSha2_128s(*pk).did(),
        }
    }

    /// Verify an account signature.
    ///
    /// Post: `false` for a signature that is not its algorithm's length
    /// ([`SignatureAlgorithm::signature_len`]).
    pub fn verify(&self, msg: &[u8], sig: impl AsRef<[u8]>) -> bool {
        let sig = sig.as_ref();
        match self {
            Self::Secp256k1(did) => signers::secp256k1::verify(msg, &(*did).into(), sig),
            Self::EIP191(did) => signers::eip191::verify(msg, &(*did).into(), sig),
            Self::BIP137(did) => signers::bip137::verify(msg, &(*did).into(), sig),
            other => other
                .explicit_verification_key()
                .is_some_and(|key| key.verify(msg, sig)),
        }
    }

    /// Recover or return the verified [`VerificationPublicKey`] for this account.
    ///
    /// Checks that recoverable keys match the claimed DID and that explicit keys verify `sig`
    /// over `msg`, so callers never receive an unverified or DID-mismatched key (#1440).
    pub fn verification_key_from_signature(
        &self,
        msg: &[u8],
        sig: impl AsRef<[u8]>,
    ) -> Result<VerificationPublicKey> {
        let sig = sig.as_ref();
        match self {
            Self::Secp256k1(did) => {
                let recovered = recover_matching_did(*did, signers::secp256k1::recover(msg, sig)?)?;
                Ok(VerificationPublicKey::Secp256k1(recovered))
            }
            Self::EIP191(did) => {
                let recovered = recover_matching_did(*did, signers::eip191::recover(msg, sig)?)?;
                Ok(VerificationPublicKey::Eip191(recovered))
            }
            Self::BIP137(did) => {
                let recovered = recover_matching_did(*did, signers::bip137::recover(msg, sig)?)?;
                Ok(VerificationPublicKey::Bip137(recovered))
            }
            other => {
                other.algorithm().check_signature_len(sig)?;
                let key = other
                    .explicit_verification_key()
                    .ok_or(Error::UnknownAccount)?;
                if !key.verify(msg, sig) {
                    return Err(Error::Crypto(CryptoError::VerifySignatureFailed));
                }
                Ok(key)
            }
        }
    }
}

/// Ensure a recovered secp256k1-family key derives the claimed `expected_did`.
fn recover_matching_did(expected_did: Did, recovered: PublicKey<33>) -> Result<PublicKey<33>> {
    if recovered.address() != expected_did.into() {
        return Err(Error::Crypto(CryptoError::VerifySignatureFailed));
    }
    Ok(recovered)
}

/// Decode and curve-validate a hex-encoded compressed secp256r1 public key.
fn parse_secp256r1_account(account_entity: &str) -> Result<Account> {
    let public_key = PublicKey::from_hex_string(account_entity)?;
    // Validate the SEC1 point lies on P-256 before admitting it into `Account::Secp256r1`.
    match Option::from(public_key.ct_try_into_secp256r1_pubkey()) {
        Some(Ok(_)) => Ok(Account::Secp256r1(public_key)),
        _ => Err(CryptoError::InvalidPublicKey.into()),
    }
}

/// Decode a Base58Check-encoded ML-DSA-44 public key into a heap-boxed carrier.
fn parse_ml_dsa_44_account(account_entity: &str) -> Result<Account> {
    let bytes = rings_crypto::base58_check::decode(account_entity)
        .map_err(|_| CryptoError::PublicKeyBadFormat)?;
    let public_key = BoxedPublicKey::from_exact_u8(&bytes)?;
    Ok(Account::MlDsa44(public_key))
}

/// Decode a Base58Check-encoded public key requiring an exact `SIZE`-byte payload.
fn public_key_from_b58m_exact<const SIZE: usize>(value: &str) -> Result<PublicKey<SIZE>> {
    let bytes =
        rings_crypto::base58_check::decode(value).map_err(|_| CryptoError::PublicKeyBadFormat)?;
    Ok(PublicKey::from_exact_u8(&bytes)?)
}

impl From<Did> for Account {
    fn from(did: Did) -> Self {
        Self::Secp256k1(did)
    }
}

impl From<VerificationPublicKey> for Account {
    fn from(public_key: VerificationPublicKey) -> Self {
        match public_key {
            VerificationPublicKey::Secp256k1(pk) => Self::Secp256k1(pk.address().into()),
            VerificationPublicKey::Eip191(pk) => Self::EIP191(pk.address().into()),
            VerificationPublicKey::Bip137(pk) => Self::BIP137(pk.address().into()),
            VerificationPublicKey::Secp256r1(pk) => Self::Secp256r1(pk),
            VerificationPublicKey::Ed25519(pk) => Self::Ed25519(pk),
            VerificationPublicKey::Bls12381(pk) => Self::Bls12381(pk),
            VerificationPublicKey::MlDsa44(pk) => Self::MlDsa44(pk),
            VerificationPublicKey::SlhDsaSha2_128s(pk) => Self::SlhDsaSha2_128s(pk),
        }
    }
}
