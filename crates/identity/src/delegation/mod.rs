#![deny(missing_docs)]
//! Delegated signing identities in Rings Network
//!
//! A delegator authorizes a generated delegatee key for a bounded period without giving this
//! program access to the delegator's private key. The signed delegation binds the delegatee DID,
//! delegator, creation time, and lifetime.
//!
//! In our terminology:
//! - The authorizing identity is represented by [`Account`].
//! - The authorized signing key is [`DelegateeKey`].
//! - The signed authorization is [`Delegation`].
//!
//! The following is an example to build a [`DelegateeKey`] in Rust and use it to sign a message.
//! It is not necessary to expose the delegator private key to Rings. The caller may sign
//! `delegator_entity`, `delegator_type`, and the generated proof externally.
//! ```
//! use rings_crypto::ecc::SecretKey;
//! use rings_identity::delegation::DelegationBuilder;
//! use rings_identity::did::Did;
//!
//! let user_secret_key = SecretKey::random();
//! let user_secret_key_did: Did = user_secret_key.address().into();
//! let delegator_type = "secp256k1".to_string();
//! let delegator_entity = user_secret_key_did.to_string();
//!
//! let builder = DelegationBuilder::new(delegator_entity, delegator_type);
//! let unsigned_proof = builder.unsigned_proof().unwrap();
//! let delegator_signature = user_secret_key.sign(&unsigned_proof).unwrap().to_vec();
//! let delegatee_key = builder
//!     .set_delegator_signature(delegator_signature)
//!     .build()
//!     .unwrap();
//!
//! assert_eq!(delegatee_key.delegator_did(), user_secret_key_did);
//! assert!(delegatee_key
//!     .delegation()
//!     .verify_delegator_authorization()
//!     .is_ok());
//!
//! let msg = "hello world".as_bytes();
//! let msg_sig = delegatee_key.sign(msg).unwrap();
//! let delegation = delegatee_key.delegation();
//! assert_eq!(delegation.delegator_did(), user_secret_key_did);
//! assert!(delegation.verify(msg, msg_sig).is_ok());
//! ```
//!
//! [`DelegationBuilder`] and [`DelegateeKey`] are exported to WebAssembly environments.

/// External account identity representation.
mod account;
/// Builder for assembling a [`DelegateeKey`] from an external signature.
mod builder;
/// Canonical delegation digest computation.
mod digest;
/// Delegation payload, verification, and authorization types.
mod model;
/// Post-quantum hybrid session delegation (`HybridDelegation`, `HybridDelegateeKey`).
pub mod pq;
/// Verified delegatee signing and decryption key.
mod signing_key;

pub use account::Account;
pub use builder::DelegationBuilder;
pub use digest::DelegationDigest;
pub use model::Delegation;
pub use model::DelegatorAuthorization;
pub use model::EstablishedDelegation;
pub use pq::compute_delegatee_did;
pub use pq::compute_session_keys_digest;
pub use pq::hybrid_delegatee_did;
pub use pq::HybridDelegateeKey;
pub use pq::HybridDelegation;
pub use pq::HybridDelegationBuilder;
pub use signing_key::DelegateeKey;

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod test_delegation;
#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod test_pq;
