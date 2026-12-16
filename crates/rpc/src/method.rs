//! Rpc methods and their authorization classes.

use jsonrpc_core::Call;
use jsonrpc_core::Request;

use super::error::Error;
use super::error::Result;

/// supported methods.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Method {
    /// Connect peer with remote jsonrpc server url
    ConnectPeerViaHttp,
    /// Connect peer with remote peer's did
    ConnectWithDid,
    /// Connect peers from a seed file
    ConnectWithSeed,
    /// List all connected peers
    ListPeers,
    /// Create offer for manually handshake
    CreateOffer,
    /// Answer offer for manually handshake
    AnswerOffer,
    /// Accept Answer for manually handshake
    AcceptAnswer,
    /// Disconnect a peer
    Disconnect,
    /// SendBackendMessage
    SendBackendMessage,
    /// Send an E2E public-key handshake request
    SendE2eHandshake,
    /// Send an encrypted E2E message stream
    SendE2eMessage,
    /// Append data to topic
    PublishMessageToTopic,
    /// Fetch data of topic
    FetchTopicMessages,
    /// Register service
    RegisterService,
    /// Lookup service
    LookupService,
    /// Lookup online-node registry descriptors
    LookupOnlineNodes,
    /// Lookup application-layer onion exit descriptors
    LookupOnionExits,
    /// Retrieve Node info
    NodeInfo,
    /// Retrieve local measurement counters for a peer
    PeerMeasurement,
    /// Retrieve local measurement counters for connected peers
    ListPeerMeasurements,
    /// Retrieve Node DID
    NodeDid,
}

impl Method {
    /// Return method's name as `&str`
    pub fn as_str(&self) -> &str {
        match self {
            Method::ConnectPeerViaHttp => "connectPeerViaHttp",
            Method::ConnectWithDid => "connectWithDid",
            Method::ConnectWithSeed => "connectWithSeed",
            Method::ListPeers => "listPeers",
            Method::CreateOffer => "createOffer",
            Method::AnswerOffer => "answerOffer",
            Method::Disconnect => "disconnect",
            Method::AcceptAnswer => "acceptAnswer",
            Method::SendBackendMessage => "sendBackendMessage",
            Method::SendE2eHandshake => "sendE2eHandshake",
            Method::SendE2eMessage => "sendE2eMessage",
            Method::PublishMessageToTopic => "publishMessageToTopic",
            Method::FetchTopicMessages => "fetchTopicMessages",
            Method::RegisterService => "registerService",
            Method::LookupService => "lookupService",
            Method::LookupOnlineNodes => "lookupOnlineNodes",
            Method::LookupOnionExits => "lookupOnionExits",
            Method::NodeInfo => "nodeInfo",
            Method::PeerMeasurement => "peerMeasurement",
            Method::ListPeerMeasurements => "listPeerMeasurements",
            Method::NodeDid => "nodeDid",
        }
    }

    /// Return the single canonical exposure and credential classification for this method.
    ///
    /// Both [`Self::authorization_class`] and [`Self::is_external_allowed`] are pure projections
    /// of this classification, preventing listener allowlists and credential policies from
    /// diverging.
    pub const fn surface(&self) -> RpcSurface {
        match self {
            Method::NodeDid | Method::AnswerOffer | Method::AcceptAnswer => {
                RpcSurface::PublicExternal
            }
            Method::LookupOnlineNodes | Method::LookupOnionExits | Method::NodeInfo => {
                RpcSurface::GatedExternal
            }
            Method::ConnectPeerViaHttp
            | Method::ConnectWithDid
            | Method::ConnectWithSeed
            | Method::ListPeers
            | Method::CreateOffer
            | Method::Disconnect
            | Method::SendBackendMessage
            | Method::SendE2eHandshake
            | Method::SendE2eMessage
            | Method::PublishMessageToTopic
            | Method::FetchTopicMessages
            | Method::RegisterService
            | Method::LookupService
            | Method::PeerMeasurement
            | Method::ListPeerMeasurements => RpcSurface::InternalOnly,
        }
    }

    /// Return whether this method is exposed on the external RPC handler surface.
    pub const fn is_external_allowed(&self) -> bool {
        matches!(
            self.surface(),
            RpcSurface::PublicExternal | RpcSurface::GatedExternal
        )
    }

    /// Return the credential class of this method.
    ///
    /// Only the HTTP handshake (`nodeDid`, `answerOffer`, and `acceptAnswer`) is `Public`: `nodeDid`
    /// identifies the peer to dial, `answerOffer` is guarded by its signed payload, and
    /// `acceptAnswer` is guarded by a live pending `transport_id` and its signed payload. Every
    /// other method reads node status, reads a registry, or controls the node, and is `Gated`.
    pub const fn authorization_class(&self) -> AuthorizationClass {
        match self.surface() {
            RpcSurface::PublicExternal => AuthorizationClass::Public,
            RpcSurface::GatedExternal | RpcSurface::InternalOnly => AuthorizationClass::Gated,
        }
    }
}

/// Canonical exposure and credential surface for a [`Method`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcSurface {
    /// Exposed on the external listener without a Bearer credential (HTTP handshake).
    PublicExternal,
    /// Exposed on the external listener, requiring a Bearer credential.
    GatedExternal,
    /// Exposed only on the internal listener, requiring a Bearer credential.
    InternalOnly,
}

/// Maximum number of JSON-RPC calls admitted in an unauthenticated `Public` batch request.
pub const MAX_PUBLIC_BATCH_CALLS: usize = 8;

/// Maximum number of JSON-RPC calls admitted in any single HTTP batch request.
pub const MAX_JSONRPC_BATCH_CALLS: usize = 64;

/// The credential a listener must demand before executing a method.
///
/// The classes form the two-element chain `Public < Gated`, hence a join-semilattice with bottom
/// `⊥ = Public` and top `⊤ = Gated`; `Ord` is that order. A request is classified by the join
/// of its calls, so one gated call gates a whole batch, and a listener combines its own floor
/// with the request class by the same join, so a floor of `⊤` absorbs every method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AuthorizationClass {
    /// Executed for any caller that presents a well-formed request; the method's own protocol
    /// checks are its guard.
    Public,
    /// Executed only for a caller that presents the listener's Bearer credential.
    Gated,
}

impl AuthorizationClass {
    /// Return the least upper bound `self ⊔ other`.
    pub fn join(self, other: Self) -> Self {
        self.max(other)
    }

    /// Return whether a caller that did (`true`) or did not (`false`) present the listener
    /// credential satisfies this class: `⊥` is satisfied by every caller, `⊤` only by an
    /// authenticated one.
    pub fn satisfied_by(self, authenticated: bool) -> bool {
        match self {
            Self::Public => true,
            Self::Gated => authenticated,
        }
    }

    /// Return the class of one call.
    ///
    /// A call that names a known method takes that method's class. A call that cannot be
    /// classified, because it is malformed or names an unknown method, is `⊤`: nothing it could
    /// execute is known to be public.
    pub fn of_call(call: &Call) -> Self {
        let method = match call {
            Call::MethodCall(call) => call.method.as_str(),
            Call::Notification(notification) => notification.method.as_str(),
            Call::Invalid { .. } => return Self::Gated,
        };
        Method::try_from(method).map_or(Self::Gated, |method| method.authorization_class())
    }

    /// Return the class of a whole request: `⊔ { of_call(c) | c ∈ calls }`, bounded to at most
    /// [`MAX_PUBLIC_BATCH_CALLS`] calls for unauthenticated callers.
    ///
    /// The join over the empty batch is `⊥`, since such a request executes nothing; batches above
    /// [`MAX_PUBLIC_BATCH_CALLS`] are `⊤` (`Gated`) to prevent unauthenticated batch amplification.
    pub fn of_request(request: &Request) -> Self {
        match request {
            Request::Single(call) => Self::of_call(call),
            Request::Batch(calls) => {
                if calls.len() > MAX_PUBLIC_BATCH_CALLS {
                    return Self::Gated;
                }
                calls
                    .iter()
                    .map(Self::of_call)
                    .fold(Self::Public, Self::join)
            }
        }
    }
}

impl std::fmt::Display for Method {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl TryFrom<&str> for Method {
    type Error = crate::error::Error;

    fn try_from(value: &str) -> Result<Self> {
        Ok(match value {
            "connectPeerViaHttp" => Self::ConnectPeerViaHttp,
            "connectWithDid" => Self::ConnectWithDid,
            "connectWithSeed" => Self::ConnectWithSeed,
            "listPeers" => Self::ListPeers,
            "createOffer" => Self::CreateOffer,
            "answerOffer" => Self::AnswerOffer,
            "disconnect" => Self::Disconnect,
            "acceptAnswer" => Self::AcceptAnswer,
            "sendBackendMessage" => Self::SendBackendMessage,
            "sendE2eHandshake" => Self::SendE2eHandshake,
            "sendE2eMessage" => Self::SendE2eMessage,
            "publishMessageToTopic" => Method::PublishMessageToTopic,
            "fetchTopicMessages" => Method::FetchTopicMessages,
            "registerService" => Method::RegisterService,
            "lookupService" => Method::LookupService,
            "lookupOnlineNodes" => Method::LookupOnlineNodes,
            "lookupOnionExits" => Method::LookupOnionExits,
            "nodeInfo" => Method::NodeInfo,
            "peerMeasurement" => Method::PeerMeasurement,
            "listPeerMeasurements" => Method::ListPeerMeasurements,
            "nodeDid" => Method::NodeDid,
            _ => return Err(Error::InvalidMethod),
        })
    }
}

#[cfg(test)]
mod tests {
    use jsonrpc_core::Id;
    use jsonrpc_core::MethodCall;
    use jsonrpc_core::Params;
    use jsonrpc_core::Version;

    use super::AuthorizationClass;
    use super::Call;
    use super::Method;
    use super::Request;

    /// Every variant is named without a wildcard, so a new `Method` must be classified here
    /// before the crate compiles again.
    fn expected_class(method: &Method) -> AuthorizationClass {
        match method {
            Method::NodeDid | Method::AnswerOffer | Method::AcceptAnswer => {
                AuthorizationClass::Public
            }
            Method::ConnectPeerViaHttp
            | Method::ConnectWithDid
            | Method::ConnectWithSeed
            | Method::ListPeers
            | Method::CreateOffer
            | Method::Disconnect
            | Method::SendBackendMessage
            | Method::SendE2eHandshake
            | Method::SendE2eMessage
            | Method::PublishMessageToTopic
            | Method::FetchTopicMessages
            | Method::RegisterService
            | Method::LookupService
            | Method::LookupOnlineNodes
            | Method::LookupOnionExits
            | Method::NodeInfo
            | Method::PeerMeasurement
            | Method::ListPeerMeasurements => AuthorizationClass::Gated,
        }
    }

    const EVERY_METHOD: [Method; 21] = [
        Method::ConnectPeerViaHttp,
        Method::ConnectWithDid,
        Method::ConnectWithSeed,
        Method::ListPeers,
        Method::CreateOffer,
        Method::AnswerOffer,
        Method::AcceptAnswer,
        Method::Disconnect,
        Method::SendBackendMessage,
        Method::SendE2eHandshake,
        Method::SendE2eMessage,
        Method::PublishMessageToTopic,
        Method::FetchTopicMessages,
        Method::RegisterService,
        Method::LookupService,
        Method::LookupOnlineNodes,
        Method::LookupOnionExits,
        Method::NodeInfo,
        Method::PeerMeasurement,
        Method::ListPeerMeasurements,
        Method::NodeDid,
    ];

    fn call(method: &str) -> Call {
        Call::MethodCall(MethodCall {
            jsonrpc: Some(Version::V2),
            method: method.to_string(),
            params: Params::None,
            id: Id::Num(1),
        })
    }

    #[test]
    fn only_the_handshake_methods_are_public() {
        for method in EVERY_METHOD {
            assert_eq!(
                method.authorization_class(),
                expected_class(&method),
                "{}",
                method.as_str()
            );
        }
    }

    #[test]
    fn classes_form_a_chain_with_public_at_the_bottom() {
        assert!(AuthorizationClass::Public < AuthorizationClass::Gated);
        assert!(AuthorizationClass::Public.satisfied_by(false));
        assert!(!AuthorizationClass::Gated.satisfied_by(false));
        assert!(AuthorizationClass::Gated.satisfied_by(true));
        assert_eq!(
            AuthorizationClass::Public.join(AuthorizationClass::Gated),
            AuthorizationClass::Gated
        );
        assert_eq!(
            AuthorizationClass::Public.join(AuthorizationClass::Public),
            AuthorizationClass::Public
        );
    }

    #[test]
    fn a_request_takes_the_join_of_its_calls() {
        let public = Request::Batch(vec![call("nodeDid"), call("answerOffer")]);
        let mixed = Request::Batch(vec![call("nodeDid"), call("nodeInfo")]);
        let unknown = Request::Single(call("notAMethod"));
        let invalid = Request::Single(Call::Invalid { id: Id::Null });
        let empty = Request::Batch(Vec::new());
        assert_eq!(
            AuthorizationClass::of_request(&public),
            AuthorizationClass::Public
        );
        assert_eq!(
            AuthorizationClass::of_request(&mixed),
            AuthorizationClass::Gated
        );
        assert_eq!(
            AuthorizationClass::of_request(&unknown),
            AuthorizationClass::Gated
        );
        assert_eq!(
            AuthorizationClass::of_request(&invalid),
            AuthorizationClass::Gated
        );
        assert_eq!(
            AuthorizationClass::of_request(&empty),
            AuthorizationClass::Public
        );
        let oversized = Request::Batch(
            (0..=super::MAX_PUBLIC_BATCH_CALLS)
                .map(|_| call("nodeDid"))
                .collect(),
        );
        assert_eq!(
            AuthorizationClass::of_request(&oversized),
            AuthorizationClass::Gated
        );
    }
}
