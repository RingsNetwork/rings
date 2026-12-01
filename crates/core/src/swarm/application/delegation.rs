//! Protocols whose admission, or whose replay, the application delegated, as data core reads.
//!
//! ```text
//!   app:  Swarm::set_admission_delegation(proto, MessageLimit)   -- at protocol install / replace
//!         Swarm::set_replay_delegation(proto, ReplayWindow)       -- the same, for replay (#1081)
//!   core: delegates(proto) = proto ∈ protocols                    -- on admission
//! ```
//!
//! Core consults no application code on its admission path: the application registers in
//! advance the canonical [`ProtocolId`] that names a namespace, and core matches it in exact
//! `O(log N)`. Delegation is trusted local configuration.

use std::collections::BTreeSet;
use std::sync::PoisonError;
use std::sync::RwLock;

use crate::message::ProtocolId;

/// The protocol identifiers whose application payloads delegate one decision: their admission's
/// message limit, or their replay window.
#[derive(Default)]
pub(crate) struct DelegatedNamespaces {
    /// Registered protocol identifiers that delegate this decision.
    protocols: RwLock<BTreeSet<ProtocolId>>,
}

impl DelegatedNamespaces {
    /// Record whether payloads tagged with `proto` delegate the decision to their protocol
    /// (`delegated`) or leave it to core.
    pub(crate) fn set(&self, proto: ProtocolId, delegated: bool) {
        let mut protocols = self
            .protocols
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        match delegated {
            true => protocols.insert(proto),
            false => protocols.remove(&proto),
        };
    }

    /// Whether `proto` belongs to a delegating protocol.
    pub(crate) fn delegates(&self, proto: &ProtocolId) -> bool {
        self.protocols
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(proto)
    }
}

#[cfg(test)]
mod tests {
    use super::DelegatedNamespaces;
    use crate::message::ProtocolId;

    #[test]
    fn test_a_payload_delegates_exactly_while_its_protocol_is_registered() {
        let namespaces = DelegatedNamespaces::default();
        let proto = ProtocolId::from_namespace("alpha").unwrap();
        let other = ProtocolId::from_namespace("beta").unwrap();
        assert!(!namespaces.delegates(&proto));
        namespaces.set(proto.clone(), true);
        assert!(namespaces.delegates(&proto));
        assert!(!namespaces.delegates(&other));
        namespaces.set(proto.clone(), false);
        assert!(!namespaces.delegates(&proto));
    }
}
