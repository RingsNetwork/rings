#![doc = include_str!("../README.md")]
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
// The `dummy` feature selects rings-core's in-memory test transport. Combined with `ffi`, it
// would ship a C library whose nodes cannot reach any peer; the `rings` binary refuses the
// feature on its own (see `bin/rings.rs`).
#[cfg(all(feature = "dummy", feature = "ffi"))]
compile_error!("the `dummy` test transport cannot back the FFI library; build `ffi` without it");

/// Shared protocol constants used by the node runtime.
pub mod consts;
pub mod descriptor;
#[cfg(all(rings_native, feature = "dns"))]
pub mod dns_relay;
pub mod dranking;
pub mod error;
pub mod extension;
pub mod logging;
pub mod mail;
pub mod measure;
#[cfg(all(feature = "node", not(target_family = "wasm")))]
/// Native-node configuration, CLI, and runtime adapters.
pub mod native;
pub mod node;
/// Bounded, privacy-safe operator observability models and exporters.
pub mod observability;
pub mod onion;
pub mod online;
/// Global and per-peer quota tracking for bounded queues and sessions.
mod peer_quota;
pub mod prelude;
pub mod processor;
pub mod provider;
pub mod registration;
pub mod release;
// Documented by its own module docs; an outer doc would make rustdoc resolve the module's
// intra-doc links in this scope instead of its own.
/// Signing horizon classification and in-memory session key ring rotation.
pub(crate) mod horizon;
pub mod remote_endpoint;
mod rpc_dto;
mod rpc_impl;
pub mod seed;
/// Low-level stoppable DHT storage fetch helpers shared across node subsystems.
mod swarm_storage;
/// Synchronous mutex locking helpers with unified poison-error mapping.
mod sync_lock;
mod tasks;
#[cfg(all(test, rings_native))]
mod test_support;
#[cfg(test)]
mod tests;
pub mod util;

pub use node::Node;
pub use node::NodeBuilder;
pub use node::NodeConfig;
pub use node::NodeConfigSerialized;
pub use rpc_dto::peer_info;
pub use rpc_dto::storage_info;
pub use rpc_dto::swarm_info;
