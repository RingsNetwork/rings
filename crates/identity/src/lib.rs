//! DID ring arithmetic, post-quantum hybrid delegation verification, domain-separated message
//! signing, and injectable clock/entropy capabilities for the Rings Network.
//!
//! This crate sits directly on `rings-algebra` and `rings-crypto`, below `rings-core`, so
//! standalone services (such as `rings-turn`) can verify accounts, delegations, and signatures
//! without pulling in Chord DHT, Swarm, or WebRTC transport layers.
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

pub mod consts;
pub mod delegation;
pub mod did;
pub mod error;
pub mod keys;
pub mod signing;
pub mod utils;

pub use did::Did;
pub use error::Error;
pub use error::Result;
