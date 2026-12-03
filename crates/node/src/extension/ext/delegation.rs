//! Namespaces that delegate their admission (#888) or their replay (#1081).
//!
//! A [`Protocol`](super::Protocol) that admits its own direct-edge traffic, per sending
//! neighbour, before its own processing declares it through
//! [`Protocol::delegates_admission`](super::Protocol::delegates_admission), and one that guards
//! its own replay through [`Protocol::delegates_replay`](super::Protocol::delegates_replay). The
//! registry publishes both declarations into core when the protocol is installed, under the same
//! write lock that installs its handler, keyed directly by canonical
//! [`ProtocolId`](rings_core::message::ProtocolId). Core matches `AppMessage::proto` on its own
//! admission path; no node code runs there (#935).

use rings_core::message::MessageLimit;
use rings_core::message::ProtocolId;
use rings_core::message::ReplayWindow;
use rings_core::swarm::Swarm;

use crate::error::Error;
use crate::error::Result;

/// What a protocol delegates, read once at its registration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Delegation {
    /// [`Protocol::delegates_admission`](super::Protocol::delegates_admission).
    pub(crate) admission: bool,
    /// [`Protocol::delegates_replay`](super::Protocol::delegates_replay).
    pub(crate) replay: bool,
}

impl Delegation {
    /// The declarations of `protocol`.
    pub(crate) fn of(protocol: &impl super::Protocol) -> Self {
        Self {
            admission: protocol.delegates_admission(),
            replay: protocol.delegates_replay(),
        }
    }
}

/// Publish a batch of declarations into `swarm`.
///
/// Pre: the caller holds the handler table's write lock and inserts the batch's handlers right
/// after, so at admission time a namespace delegates exactly while a delegating protocol owns
/// it.
pub(crate) fn publish<'a>(
    swarm: &Swarm,
    declarations: impl IntoIterator<Item = (&'a str, Delegation)>,
) -> Result<()> {
    for (namespace, delegation) in declarations {
        let proto = ProtocolId::from_namespace(namespace)
            .map_err(|err| Error::ExtensionError(err.to_string()))?;
        let limit = match delegation.admission {
            true => MessageLimit::Delegated,
            false => MessageLimit::Enforced,
        };
        let window = match delegation.replay {
            true => ReplayWindow::Link,
            false => ReplayWindow::Durable,
        };
        swarm.set_admission_delegation(proto.clone(), limit);
        swarm.set_replay_delegation(proto, window);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use rings_core::message::ProtocolId;

    #[test]
    fn test_protocol_id_from_namespace_is_canonical_and_exact() {
        let delegating = ProtocolId::from_namespace("delegating").expect("valid");
        let other = ProtocolId::from_namespace("delegating-not").expect("valid");
        let shorter = ProtocolId::from_namespace("delegate").expect("valid");
        assert_ne!(delegating, other);
        assert_ne!(delegating, shorter);
        assert_eq!(
            ProtocolId::from_namespace("e2e").expect("builtin e2e"),
            ProtocolId::E2E
        );
        assert!(ProtocolId::from_namespace("").is_err());
    }
}
