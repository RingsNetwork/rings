//! A bunch of wrap errors.
use rings_core::dht::Did;
use rings_core::message::PeerWireVersion;
use rings_core::message::WireVersionMismatch;

use crate::onion::OnionProxyTargetError;
use crate::onion::OnionRouteError;
use crate::prelude::rings_core;

/// Bounded onion/relay queue whose admission failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OnionQueueKind {
    /// Terminal relay-control sends.
    RelayControl,
    /// Onion data-plane sends.
    CircuitData,
}

impl OnionQueueKind {
    /// Build the closed admission error for this queue kind.
    pub(crate) const fn admission(self, peer: Did, reason: OnionQueueAdmissionReason) -> Error {
        Error::OnionQueueAdmission {
            queue: self,
            peer,
            reason,
        }
    }
}

/// Algebraic reason a bounded onion/relay queue rejected one item.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OnionQueueAdmissionReason {
    /// The queue-wide bound was reached.
    GlobalFull,
    /// One peer reached its isolated share.
    PeerFull,
    /// A resource counter could not represent its successor.
    CounterOverflow,
    /// The peer has no up link, so nothing may be queued for it.
    LinkDown,
}

impl OnionQueueAdmissionReason {
    /// Whether the refusal is a bound, which a later completion lifts: `GlobalFull` or
    /// `PeerFull`.
    pub const fn is_full(self) -> bool {
        matches!(self, Self::GlobalFull | Self::PeerFull)
    }
}

/// A wrap `Result` contains custom errors.
pub type Result<T> = std::result::Result<T, Error>;

/// The stable JSON-RPC code of [`Error::IncompatibleWireVersion`], which a client matches.
pub const INCOMPATIBLE_WIRE_VERSION_CODE: u32 = 210;

/// Errors enum mapping global custom errors.
/// The error type can be expressed in decimal, where the high decs represent
/// the error category and the low decs represent the error type.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
#[repr(u32)]
pub enum Error {
    /// Connecting to a remote JSON-RPC server failed.
    #[error("Connect remote rpc server failed: {0}.")]
    RemoteRpcError(String) = 100,
    /// A remote JSON-RPC error did not match a known local variant.
    #[error("Unknown rpc error.")]
    UnknownRpcError = 101,
    /// The internal JSON-RPC dispatcher returned an error.
    #[error("Internal rpc services error: {0}.")]
    InternalRpcError(#[from] jsonrpc_core::Error) = 102,
    /// UUID parsing or formatting failed.
    #[error("Uuid error: {0}")]
    UuidError(#[from] uuid::Error) = 103,
    /// The requested connection does not exist in the local swarm.
    #[error("Connection not found.")]
    ConnectionNotFound = 203,
    /// Opening a new connection through the core swarm failed.
    #[error("Create connection error: {0}.")]
    NewConnectionError(rings_core::error::Error) = 204,
    /// Closing an existing connection through the core swarm failed.
    #[error("Close connection error: {0}.")]
    CloseConnectionError(rings_core::error::Error) = 205,
    /// The supplied connection identifier is malformed or unknown.
    #[error("Invalid connection id.")]
    InvalidConnectionId = 206,
    /// Creating WebRTC offer data failed.
    #[error("Create offer info failed: {0}.")]
    CreateOffer(rings_core::error::Error) = 207,
    /// Creating WebRTC answer data failed.
    #[error("Answer offer info failed: {0}.")]
    AnswerOffer(rings_core::error::Error) = 208,
    /// Accepting WebRTC answer data failed.
    #[error("Accept answer info failed: {0}.")]
    AcceptAnswer(rings_core::error::Error) = 209,
    /// A handshake met a node of another wire version (#1104); over JSON-RPC its data is
    /// `{"ours": n, "theirs": m}`, with `theirs` null for a peer before wire versioning.
    #[error("Incompatible wire version: {0}.")]
    IncompatibleWireVersion(WireVersionMismatch) = INCOMPATIBLE_WIRE_VERSION_CODE,
    /// Decoding structured data failed.
    #[error("Decode error.")]
    DecodeError = 300,
    /// Encoding structured data failed.
    #[error("Encode error.")]
    EncodeError = 301,
    /// Compiling a WASM artifact failed.
    #[error("WASM compile error: {0}")]
    WasmCompileError(String) = 400,
    /// Acquiring the WASM backend-message lock failed.
    #[error("BackendMessage RwLock Error")]
    WasmBackendMessageRwLockError = 401,
    /// Instantiating a WASM module failed.
    #[error("WASM instantiation error.")]
    WasmInstantiationError = 402,
    /// Resolving a required WASM export failed.
    #[error("WASM export error.")]
    WasmExportError = 403,
    /// Executing WASM code returned a runtime error.
    #[error("WASM runtime error: {0}")]
    WasmRuntimeError(String) = 404,
    /// Acquiring the WASM global memory lock failed.
    #[error("WASM global memory mutex error.")]
    WasmGlobalMemoryLockError = 405,
    /// Loading a WASM input file failed.
    #[error("WASM failed to load file.")]
    WasmFailedToLoadFile = 406,
    /// Parsing or validating a DID failed.
    #[error("Invalid did: {0}")]
    InvalidDid(String) = 500,
    /// The requested JSON-RPC method is not supported.
    #[error("Invalid method.")]
    InvalidMethod = 501,
    /// A core internal operation failed.
    #[error("Internal error: {0}.")]
    InternalError(rings_core::error::Error) = 502,
    /// The caller is not authorized to perform the requested action.
    #[error("No Permission")]
    NoPermission = 504,
    /// Connecting to a peer failed.
    #[error("Connect error, {0}")]
    ConnectError(rings_core::error::Error) = 600,
    /// Sending a peer message failed.
    #[error("Send message error: {0}")]
    SendMessage(rings_core::error::Error) = 601,
    /// Applying a DHT entry action failed.
    #[error("entry action error: {0}")]
    EntryError(rings_core::error::Error) = 603,
    /// Registering a service descriptor failed.
    #[error("service register action error: {0}")]
    ServiceRegisterError(rings_core::error::Error) = 604,
    /// JavaScript host code returned an error.
    #[error("JsError: {0}")]
    JsError(String) = 700,
    /// A protocol message failed validation.
    #[error("Invalid message")]
    InvalidMessage = 800,
    /// An HTTP proxy request failed validation.
    #[error("Invalid http request: {0}")]
    HttpRequestError(String) = 801,
    /// Input data failed semantic validation.
    #[error("Invalid data")]
    InvalidData = 802,
    /// A service name or service descriptor is invalid.
    #[error("Invalid service")]
    InvalidService = 803,
    /// A network address is invalid.
    #[error("Invalid address")]
    InvalidAddress = 804,
    /// Authentication payload data is invalid.
    #[error("Invalid auth data")]
    InvalidAuthData = 805,
    /// Request headers are missing required values or contain invalid values.
    #[error("invalid headers")]
    InvalidHeaders = 806,
    /// Persistent or cache storage returned an error.
    #[error("Storage Error: {0}")]
    Storage(rings_core::error::Error) = 807,
    /// Swarm state management returned an error.
    #[error("Swarm Error: {0}")]
    Swarm(rings_core::error::Error) = 808,
    /// The requested logging level is not supported.
    #[error("Invalid logging level: {0}")]
    InvalidLoggingLevel(String) = 809,
    /// The configured local UDP port range is invalid.
    #[error("Invalid local UDP port range: {0}")]
    InvalidUdpPortRange(#[from] rings_transport::network_config::UdpPortRangeError) = 810,
    /// Only one side of the local UDP port range was configured.
    #[error("Both udp_port_min and udp_port_max must be set together: min={min:?}, max={max:?}")]
    IncompleteUdpPortRange {
        /// Configured lower UDP port bound.
        min: Option<u16>,
        /// Configured upper UDP port bound.
        max: Option<u16>,
    } = 811,
    /// The node configuration is structurally invalid.
    #[error("Invalid configuration: {0}")]
    InvalidConfig(String) = 812,
    /// An onion exit offers a service this node's runtime cannot interpret: a browser runtime
    /// has `fetch` but no sockets, so it interprets `https` only.
    #[error("this node's onion runtime cannot interpret the offered exit service {service:?}")]
    UninterpretableOnionService {
        /// The first offered service the runtime cannot interpret.
        service: crate::onion::OnionServiceName,
    } = 813,
    /// Opening browser IndexedDB-backed provider storage failed.
    #[error("Open browser storage \"{name}\" failed: {source}")]
    BrowserStorageOpen {
        /// IndexedDB database and object-store name requested by the browser provider.
        name: String,
        /// Storage backend error returned while opening the database.
        source: rings_core::error::Error,
    } = 814,
    /// A periodic registration task observed a cooperative stop request.
    #[error("registration task stopped")]
    RegistrationStopped = 815,
    /// Loading or explicitly flushing local peer measurements failed.
    #[error("Measurement runtime error: {0}")]
    MeasurementRuntime(#[from] crate::measure::MeasureRuntimeError) = 816,
    /// A handshake was accepted but the swarm did not admit the peer within the dial's window.
    #[cfg(rings_native)]
    #[error("peer {peer} was not admitted within the handshake admission window")]
    AdmissionTimedOut {
        /// Peer the handshake was accepted with.
        peer: Did,
    } = 817,
    /// The endpoint answered as a DID other than the one the handshake was pinned to; no offer
    /// was created.
    #[error("handshake pinned to {expected} but the endpoint answered as {actual}")]
    HandshakePeerMismatch {
        /// DID the handshake was pinned to.
        expected: Did,
        /// DID the endpoint answered as.
        actual: Did,
    } = 818,
    /// A handshake was refused because the peer's slot is owned by another attempt: a handshake
    /// in flight, whichever side started it.
    #[error("a handshake with {peer} is already in flight")]
    HandshakeInFlight {
        /// The peer whose slot is owned.
        peer: Did,
    } = 819,
    /// A seed entry failed validation.
    #[error(transparent)]
    SeedPeer(#[from] crate::seed::SeedPeerError) = 820,
    /// The node configuration file is not a valid config document: malformed YAML, a missing
    /// or unknown key, or a value of the wrong type.
    #[error("Parse config file {} failed", path.display())]
    ConfigParse {
        /// Config file that was read.
        path: std::path::PathBuf,
        /// The parser's error, with the key and source location, reported as this error's
        /// source rather than in its message. Boxed as in [`Error::SerdeYamlError`].
        source: Box<serde_saphyr::Error>,
    } = 821,
    /// Writing the node configuration to its file failed while serializing it.
    #[error("Serialize config file {} failed", path.display())]
    ConfigSerialize {
        /// Config file that was written.
        path: std::path::PathBuf,
        /// The serializer's error, including any I/O error of the write, reported as this
        /// error's source.
        source: serde_saphyr::ser::Error,
    } = 822,
    /// Another open browser node holds the exclusive Web Lock for this storage namespace (#1055):
    /// one storage namespace has one writer in the origin, so this open refuses before opening
    /// any IndexedDB database instead of interleaving with it.
    #[error("Browser storage \"{0}\" is held by another open node")]
    BrowserStorageLocked(String) = 823,
    /// A browser `storage_name` is empty or contains path separators or control characters, which
    /// could alias another namespace's sub-store Web Lock (`rings-node/<storage_name>/<substore>`).
    #[error(
        "Invalid browser storage name \"{0}\": must be a non-empty single namespace segment \
         without '/', '\\', or control characters"
    )]
    InvalidBrowserStorageName(String) = 824,
    /// Creating a file on disk failed.
    #[error("Create File Error: {0}")]
    CreateFileError(String) = 900,
    /// Opening a file on disk failed.
    #[error("Open File Error: {0}")]
    OpenFileError(String) = 901,
    /// Acquiring a synchronization lock failed.
    #[error("Acquire lock failed")]
    Lock = 902,
    /// The process home directory could not be resolved.
    #[error("Cannot find home directory")]
    HomeDirError = 903,
    /// The parent directory of a path could not be resolved.
    #[error("Cannot find parent directory")]
    ParentDirError = 904,
    /// A filesystem path cannot be represented as UTF-8.
    #[error("Path is not valid UTF-8: {0}")]
    PathUtf8Error(String) = 905,
    /// JSON serialization or deserialization failed.
    #[error("Serde json error: {0}")]
    SerdeJsonError(#[from] serde_json::Error) = 1000,
    /// YAML deserialization failed. Boxed: the parser's error carries its source location and
    /// snippet, and would otherwise make every `Result` of this crate as large.
    #[error("Serde yaml error: {0}")]
    SerdeYamlError(Box<serde_saphyr::Error>) = 1001,
    /// Cryptographic verification failed.
    #[error("verify error: {0}")]
    VerifyError(String) = 1002,
    /// The node's own delegation is past its signing horizon (#1063): it expires at
    /// `expires_at_ms`, and every frame that carries it is refused from `horizon_ms` on, so the
    /// node can send nothing until it restarts with a fresh delegatee key.
    #[error(
        "the node's delegation reached its signing horizon at {horizon_ms} ms (it expires at \
         {expires_at_ms} ms): the node can send nothing; restart it with a fresh delegatee key"
    )]
    DelegationHorizonReached {
        /// The delegation's expiry, in Unix epoch milliseconds.
        expires_at_ms: u128,
        /// The first instant at which no frame leaves, in Unix epoch milliseconds.
        horizon_ms: u128,
    } = 1003,
    /// A rings-core operation returned an error.
    #[error("Core error: {0}")]
    CoreError(#[from] rings_core::error::Error) = 1102,
    /// An external signer returned an error.
    #[error("External singer error: {0}")]
    ExternalError(String) = 1202,
    /// An FFI string contained an interior nul byte.
    #[error("An error indicating that an interior nul byte was found: {0}")]
    FFINulError(#[from] std::ffi::NulError) = 1203,
    /// Converting an FFI C string to UTF-8 failed.
    #[error("Failed to convert CStr to String: {0}")]
    FFICStrError(#[from] std::str::Utf8Error) = 1204,
    /// An FFI pointer argument was null.
    #[error("An error indicating that a ptr is null")]
    FFINulPtrError = 1205,
    /// Converting owned FFI bytes to UTF-8 failed.
    #[error("Failed to convert bytes to String: {0}")]
    FFIFromUtf8Error(#[from] std::string::FromUtf8Error) = 1206,
    /// A protocol backend returned an error.
    #[error("Extend Backend Error {0}")]
    BackendError(String) = 1501,
    /// An extension runtime returned an error.
    #[error("Extension error: {0}")]
    ExtensionError(String) = 1502,
    /// Owned detached work produced no result: it never started or ended without publishing.
    #[error("Detached task failed: {0}")]
    DetachedTask(#[from] rings_runtime::DetachedError) = 1503,
    /// Work could not be scheduled because no async runtime is current.
    #[error(transparent)]
    RuntimeUnavailable(#[from] rings_runtime::RuntimeUnavailable) = 1504,
    /// The runtime could not run a timer.
    #[error("Timer error: {0}")]
    Timer(#[from] rings_runtime::TimerError) = 1505,
    /// A closed node is still shared, so its stores are not yet released
    /// ([`Provider::close`](crate::provider::Provider::close)): they are once its last clone
    /// drops, which `released` witnesses.
    #[error(
        "The node is closed but still shared: its stores are released when its last clone drops"
    )]
    ProviderStillShared {
        /// Resolves once every store of the node is released.
        released: crate::release::StoresReleased,
    } = 1506,
    /// Session-keyed E2E protocol handshake, framing, or AEAD failure.
    #[error("E2E error: {0}")]
    E2e(#[from] crate::extension::protocols::e2e::E2eError) = 1507,
    /// Onion route construction or validation failed.
    #[error("Onion route error: {0}")]
    OnionRouteError(OnionRouteError) = 1601,
    /// Onion proxy I/O failed.
    #[error("Onion proxy IO error: {0}")]
    OnionProxyIoError(String) = 1602,
    /// A local onion proxy request did not complete before its deadline.
    #[error("Onion proxy request timed out")]
    OnionProxyRequestTimedOut = 1603,
    /// A bounded onion or relay send queue rejected one item.
    #[error("{queue:?} queue rejected peer {peer}: {reason:?}")]
    OnionQueueAdmission {
        /// Queue whose bound was reached.
        queue: OnionQueueKind,
        /// Peer whose item was rejected.
        peer: Did,
        /// Exact admission relation that failed.
        reason: OnionQueueAdmissionReason,
    } = 1604,
    /// An onion proxy authority failed closed parsing.
    #[error("Invalid onion proxy target: {0}")]
    OnionProxyTarget(#[from] OnionProxyTargetError) = 1605,
    /// Runtime DNS resolution of an admitted onion target failed.
    #[error("Failed to resolve onion target {authority:?}: {source}")]
    OnionTargetResolve {
        /// Canonical target authority.
        authority: String,
        /// Resolver I/O failure.
        source: std::io::Error,
    } = 1606,
    /// Runtime DNS resolution returned no addresses.
    #[error("Onion target {authority:?} resolved no addresses")]
    OnionTargetResolvedEmpty {
        /// Canonical target authority.
        authority: String,
    } = 1607,
    /// A remote JSON-RPC URL failed the public-network egress policy.
    #[error("Unsafe remote RPC target: {0}")]
    UnsafeRemoteRpcTarget(String) = 1608,
}

impl Error {
    /// Whether this is an overlay send refused before any of its frames could be accepted, so
    /// sending the payload again cannot duplicate it (`rings_core::error::Error::is_refused_before_acceptance`).
    pub(crate) fn is_send_refused_before_acceptance(&self) -> bool {
        matches!(self, Self::SendMessage(error) if error.is_refused_before_acceptance())
    }

    /// Returns the raw `repr(u32)` discriminant of this error variant.
    fn discriminant(&self) -> u32 {
        // SAFETY: Because `Self` is marked `repr(u32)`, its layout is a `repr(C)` `union`
        // between `repr(C)` structs, each of which has the `u32` discriminant as its first
        // field, so we can read the discriminant without offsetting the pointer.
        // This code is copy from
        // ref: https://doc.rust-lang.org/std/mem/fn.discriminant.html
        // And we modify it from [u8] to [u32], this is work because
        // repr(C) is equivalent to one of repr(u*) (see the next section) for
        // fieldless enums.
        // ref: https://doc.rust-lang.org/nomicon/other-reprs.html
        unsafe { *<*const _>::from(self).cast::<u32>() }
    }

    /// Returns the stable numeric error code for JSON-RPC error conversion.
    pub fn code(&self) -> u32 {
        self.discriminant()
    }

    /// The structured data a JSON-RPC caller matches beside the code: both wire versions of an
    /// [`Self::IncompatibleWireVersion`], none for any other error.
    fn data(&self) -> Option<serde_json::Value> {
        match self {
            Self::IncompatibleWireVersion(mismatch) => Some(serde_json::json!({
                "ours": mismatch.ours,
                "theirs": mismatch.theirs.number(),
            })),
            _ => None,
        }
    }

    /// `error` as this layer reports it: the core's refusal of a peer of another wire version
    /// as [`Self::IncompatibleWireVersion`], any other error through `otherwise`.
    pub(crate) fn from_core_or(
        error: rings_core::error::Error,
        otherwise: impl FnOnce(rings_core::error::Error) -> Self,
    ) -> Self {
        match error {
            rings_core::error::Error::IncompatibleWireVersion(mismatch) => {
                Self::IncompatibleWireVersion(mismatch)
            }
            error => otherwise(error),
        }
    }

    /// The refusal a remote node returned for this node's wire version, as this node states it:
    /// the remote's `ours` is this node's `theirs`. `None` for any other remote error.
    fn remote_wire_refusal(error: &jsonrpc_core::Error) -> Option<Self> {
        let code = jsonrpc_core::ErrorCode::ServerError(INCOMPATIBLE_WIRE_VERSION_CODE.into());
        if error.code != code {
            return None;
        }
        let theirs = error.data.as_ref()?.get("ours")?.as_u64()?;
        let theirs = u16::try_from(theirs).ok()?;
        Some(Self::IncompatibleWireVersion(
            PeerWireVersion::Versioned(theirs).mismatch(),
        ))
    }
}

impl From<Error> for jsonrpc_core::Error {
    fn from(e: Error) -> Self {
        Self {
            code: jsonrpc_core::ErrorCode::ServerError(e.code().into()),
            message: e.to_string(),
            data: e.data(),
        }
    }
}

impl From<serde_saphyr::Error> for Error {
    /// Box the parser's error into [`Error::SerdeYamlError`].
    fn from(error: serde_saphyr::Error) -> Self {
        Error::SerdeYamlError(Box::new(error))
    }
}

impl From<rings_rpc::jsonrpc::RpcError> for Error {
    /// A remote node's JSON-RPC call failed: transport, decoding or an error the node returned.
    /// The remote's refusal of this node's wire version is that refusal, as this node states it
    /// ([`Error::IncompatibleWireVersion`]).
    fn from(error: rings_rpc::jsonrpc::RpcError) -> Self {
        if let rings_rpc::jsonrpc::RpcError::JsonClientError(remote) = &error {
            if let Some(refusal) = Error::remote_wire_refusal(remote) {
                return refusal;
            }
        }
        Error::RemoteRpcError(error.to_string())
    }
}

impl From<rings_rpc::error::Error> for Error {
    fn from(e: rings_rpc::error::Error) -> Self {
        match e {
            rings_rpc::error::Error::InvalidMethod => Error::InvalidMethod,
            rings_rpc::error::Error::RpcError(v) => Error::RemoteRpcError(v.to_string()),
            rings_rpc::error::Error::InvalidSignature => Error::InvalidData,
            rings_rpc::error::Error::InvalidHeaders => Error::InvalidHeaders,
            _ => Error::UnknownRpcError,
        }
    }
}

#[cfg(all(feature = "browser", target_family = "wasm"))]
impl From<Error> for wasm_bindgen::JsValue {
    fn from(err: Error) -> Self {
        wasm_bindgen::JsValue::from_str(&err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_error_code() {
        let err = Error::RemoteRpcError("Test".to_string());
        assert_eq!(err.code(), 100);
    }

    #[test]
    fn test_browser_storage_locked_error_code() {
        let err = Error::BrowserStorageLocked("rings-node".to_string());
        assert_eq!(err.code(), 823);
        assert_eq!(
            err.to_string(),
            "Browser storage \"rings-node\" is held by another open node"
        );
    }
}
