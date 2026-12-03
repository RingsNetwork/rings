use serde::Deserialize;
use serde::Serialize;

use crate::dht::Did;
use crate::ecc::keys::AccountVerifier;
use crate::ecc::keys::SignatureAlgorithm;
use crate::ecc::keys::VerificationPublicKey;
use crate::ecc::signers::ml_dsa::MlDsa44PublicKey;
use crate::ecc::signers::slh_dsa::SlhDsa128sPublicKey;
use crate::ecc::PublicKey;
use crate::error::Error;
use crate::error::Result;

/// An external account identity that can act as a delegator.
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
        match AccountVerifier::from_account_parts(&account_entity, &account_type)? {
            AccountVerifier::Recoverable {
                algorithm: SignatureAlgorithm::Secp256k1,
                did,
            } => Ok(Account::Secp256k1(did)),
            AccountVerifier::Recoverable {
                algorithm: SignatureAlgorithm::Eip191,
                did,
            } => Ok(Account::EIP191(did)),
            AccountVerifier::Recoverable {
                algorithm: SignatureAlgorithm::Bip137,
                did,
            } => Ok(Account::BIP137(did)),
            AccountVerifier::PublicKey(VerificationPublicKey::Secp256r1(pk)) => {
                Ok(Account::Secp256r1(pk))
            }
            AccountVerifier::PublicKey(VerificationPublicKey::Ed25519(pk)) => {
                Ok(Account::Ed25519(pk))
            }
            AccountVerifier::PublicKey(VerificationPublicKey::Bls12381(pk)) => {
                Ok(Account::Bls12381(pk))
            }
            AccountVerifier::PublicKey(VerificationPublicKey::MlDsa44(pk)) => {
                Ok(Account::MlDsa44(pk))
            }
            AccountVerifier::PublicKey(VerificationPublicKey::SlhDsaSha2_128s(pk)) => {
                Ok(Account::SlhDsaSha2_128s(pk))
            }
            _ => Err(Error::UnknownAccount),
        }
    }
}

impl Account {
    /// Return the [`Did`] represented by this account.
    pub fn did(&self) -> Did {
        self.account_verifier().did()
    }

    /// Return the typed [`AccountVerifier`] for this account.
    pub fn account_verifier(&self) -> AccountVerifier {
        match self {
            Self::Secp256k1(did) => AccountVerifier::Recoverable {
                algorithm: SignatureAlgorithm::Secp256k1,
                did: *did,
            },
            Self::EIP191(did) => AccountVerifier::Recoverable {
                algorithm: SignatureAlgorithm::Eip191,
                did: *did,
            },
            Self::BIP137(did) => AccountVerifier::Recoverable {
                algorithm: SignatureAlgorithm::Bip137,
                did: *did,
            },
            Self::Secp256r1(pk) => {
                AccountVerifier::PublicKey(VerificationPublicKey::Secp256r1(*pk))
            }
            Self::Ed25519(pk) => AccountVerifier::PublicKey(VerificationPublicKey::Ed25519(*pk)),
            Self::Bls12381(pk) => AccountVerifier::PublicKey(VerificationPublicKey::Bls12381(*pk)),
            Self::MlDsa44(pk) => {
                AccountVerifier::PublicKey(VerificationPublicKey::MlDsa44(pk.clone()))
            }
            Self::SlhDsaSha2_128s(pk) => {
                AccountVerifier::PublicKey(VerificationPublicKey::SlhDsaSha2_128s(*pk))
            }
        }
    }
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
