//! The onion privacy layer: its directory, route selection and loop data plane.
//!
//! This module deliberately sits in `rings-node`, not `rings-core`: Chord
//! remains the storage and discovery substrate, while exit policy is an
//! application protocol decision.
//!
//! The data plane runs client-sealed loops of fixed-width Sphinx cells (`circuit`, `sphinx`). A
//! loop evaluates a pipeline over the static signature `Σ` of operation symbols (`signature`):
//! every hop's step interprets the identity symbol `relay`, and each node's Σ-algebra interprets
//! the world-facing symbols it registers, as sessions (`session`) over their worlds (`tcp`,
//! `https`). Route selection places a pipeline on a guard-closed loop (`loop_shape`) whose every
//! position is a node registering that position's symbol at its current process epoch.

use std::borrow::Borrow;
use std::sync::Arc;
use std::sync::RwLock;
use std::time::Duration;

use async_trait::async_trait;
use rings_core::delegation::DelegateeKey;
use rings_core::dht::Did;
use rings_core::domain_tag;
use rings_core::ecc::PublicKey;
use rings_core::ecc::VerificationPublicKey;
use rings_core::error::Error as CoreError;
use rings_core::error::Result as CoreResult;
use rings_core::message::DomainTag;
use rings_core::message::MessageSigner;
use rings_core::message::MessageVerification;
use rings_core::utils::SharedClock;
#[cfg(all(test, not(target_family = "wasm")))]
use rings_core::utils::SystemClock;
use serde::Deserialize;
use serde::Serialize;

use crate::descriptor::heard_elements;
use crate::descriptor::latest_valid_by_key;
use crate::descriptor::sign_descriptor_body;
use crate::descriptor::RegistryElement;
use crate::descriptor::SignedDescriptor;
use crate::descriptor::SignedDescriptorBody;
use crate::error::Error;
use crate::error::Result;
use crate::online::OnlineNodeType;
use crate::registration::DhtRegistrationPublisher;
use crate::registration::LeaseTerms;
use crate::registration::RegistrationContext;
use crate::registration::RegistrationTask;

pub mod circuit;
pub(crate) mod directory;
mod entry_guard;
#[cfg_attr(all(rings_native, not(feature = "exit")), allow(dead_code))]
pub(crate) mod exit_accounting;
mod failure;
#[cfg(all(rings_native, feature = "tun"))]
mod gateway;
#[cfg(any(rings_native, rings_browser))]
#[cfg_attr(all(rings_native, not(feature = "exit")), allow(dead_code))]
pub mod https;
pub(crate) mod invoke_accounting;
pub mod invoke_descriptor;
mod loop_shape;
#[cfg(rings_native)]
pub mod native;
pub mod pipeline;
pub mod proxy;
mod role;
pub mod route;
pub(crate) mod runtime;
pub(crate) mod session;
pub mod signature;
pub(crate) mod sphinx;
pub mod target;
#[cfg(rings_native)]
#[cfg_attr(all(rings_native, not(feature = "exit")), allow(dead_code))]
pub mod tcp;
#[cfg_attr(all(rings_native, not(feature = "exit")), allow(dead_code))]
pub mod udp;

pub use circuit::OnionInvokeBackend;
pub use circuit::OnionInvokeCall;
pub use circuit::OnionInvokeFn;
pub use entry_guard::OnionEntryGuardState;
pub use entry_guard::OnionEntryGuardStorage;
pub(crate) use entry_guard::OnionEntryGuards;
pub use failure::OnionExitFailure;
pub use failure::OnionRouteError;
#[cfg(all(rings_native, feature = "tun"))]
pub use gateway::NativeOnionGatewayConnector;
pub use invoke_descriptor::OnionInvokeDescriptor;
pub use invoke_descriptor::OnionInvokeDescriptorBody;
pub use invoke_descriptor::OnionInvokeDescriptorDecodeReport;
pub use invoke_descriptor::OnionInvokePolicy;
pub(crate) use invoke_descriptor::OnionInvokeRegistration;
pub use invoke_descriptor::ONION_INVOKES_TOPIC;
pub use loop_shape::OnionLoop;
pub(crate) use loop_shape::OnionLoopRelay;
pub use loop_shape::OnionLoopRole;
pub use loop_shape::OnionLoopShape;
pub(crate) use loop_shape::OnionPipelineSymbols;
pub use loop_shape::MAX_ONION_LOOP_HOPS;
pub use loop_shape::MAX_ONION_LOOP_SYMBOLS;
pub use loop_shape::ONION_SEGMENT_RELAYS;
pub use pipeline::OnionInvokeArguments;
pub use pipeline::OnionInvokePipeline;
pub use pipeline::OnionInvokeStage;
pub use pipeline::OnionPipeline;
pub use pipeline::OnionPipelineError;
pub use pipeline::OnionPipelineTerm;
pub use pipeline::OnionValueType;
pub use role::OnionExitOffer;
pub use role::OnionInvokeOffer;
pub use role::OnionRole;
pub(crate) use route::select_onion_route_from_candidates;
pub use route::OnionPipelineRoute;
pub use route::OnionPipelineRouteRequest;
pub use route::OnionRoute;
pub(crate) use route::OnionRouteCandidates;
pub use route::OnionRouteHop;
pub use route::OnionRouteRequest;
pub use runtime::OnionPipelineHandle;
pub use signature::OnionBackendName;
pub use signature::OnionInputType;
pub use signature::OnionInvokeShape;
pub use signature::OnionLatencyClass;
pub use signature::OnionServiceName;
pub use signature::OnionShape;
pub use signature::OnionWidthClass;
pub use signature::ONION_BACKEND_NAME_MAX_BYTES;
pub use sphinx::class::OnionLoopClass;
pub use target::OnionProxyTarget;
pub use target::OnionProxyTargetError;
#[cfg(rings_native)]
pub use udp::NativeOnionUdpSession;
pub use udp::OnionUdpBindConfig;
pub use udp::OnionUdpBindMode;
pub use udp::OnionUdpClientFrame;
pub use udp::OnionUdpPinholeTable;
pub use udp::OnionUdpServerFrame;

/// DHT topic used for application-layer onion exit descriptors.
pub const ONION_EXITS_TOPIC: &str = "onion_exits";

/// Process epoch `e_n` of one node process (#834 D2), drawn afresh at every process start.
///
/// Every symbol a process registers carries its `e_n`: `relay` in the online-node capabilities and
/// every other symbol in its signed descriptor, so a process registers exactly one epoch,
///
/// ```text
/// ∀ f ∈ Σ_n.  epoch(f) = e_n,
/// ```
///
/// and a layer sealed for an earlier process of the same node names an epoch no current
/// registration carries.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub struct OnionProcessEpoch([u8; 16]);

impl OnionProcessEpoch {
    /// Build a process epoch from explicit bytes.
    pub const fn new(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// Return the epoch bytes, the `e` field of the uniform layer (#834 D6″).
    pub(crate) const fn to_bytes(self) -> [u8; 16] {
        self.0
    }

    /// Draw a fresh process epoch from an explicit cryptographic RNG.
    pub fn from_rng(rng: &mut impl rand::RngCore) -> Self {
        let mut bytes = [0_u8; 16];
        rng.fill_bytes(&mut bytes);
        Self(bytes)
    }

    /// Draw a fresh process epoch for one process lifetime.
    pub fn random() -> Self {
        Self::from_rng(&mut rings_core::utils::SystemEntropy)
    }
}

/// The current process epoch `e_n` of this node, shared by the onion admission state, which
/// renews it, and the registrations, which publish it at every heartbeat (#834 D2, L9).
///
/// Law: the epoch changes only by `renew`, to an epoch drawn independently and
/// uniformly, when admission detects a clock rollback beyond `X₀`; every registration published
/// after the renewal names the new epoch, and every layer sealed for the old one is rejected.
#[derive(Clone, Debug)]
pub struct OnionProcessEpochCell(Arc<RwLock<OnionProcessEpoch>>);

impl OnionProcessEpochCell {
    /// A cell holding `epoch`, the epoch drawn at process start.
    pub fn new(epoch: OnionProcessEpoch) -> Self {
        Self(Arc::new(RwLock::new(epoch)))
    }

    /// The current epoch.
    pub fn get(&self) -> OnionProcessEpoch {
        self.0
            .read()
            .map_or_else(|poisoned| *poisoned.into_inner(), |epoch| *epoch)
    }

    /// Replace the current epoch by `epoch`, after an admission reset.
    pub(crate) fn renew(&self, epoch: OnionProcessEpoch) {
        match self.0.write() {
            Ok(mut current) => *current = epoch,
            Err(poisoned) => *poisoned.into_inner() = epoch,
        }
    }
}

/// Default interval in seconds between onion-exit DHT descriptor heartbeats.
const DEFAULT_ONION_EXIT_HEARTBEAT_INTERVAL_SECS: u64 = 30;
/// Default TTL in seconds for published onion-exit DHT descriptors.
const DEFAULT_ONION_EXIT_TTL_SECS: u64 = 90;
/// Message family of the onion-exit descriptor signature.
const ONION_EXIT_DESCRIPTOR_DOMAIN_TAG: DomainTag = domain_tag!("rings-node:onion-exit-descriptor");

/// Default onion-exit registry heartbeat interval in seconds.
pub(crate) const fn default_onion_exit_heartbeat_interval_secs() -> u64 {
    DEFAULT_ONION_EXIT_HEARTBEAT_INTERVAL_SECS
}

/// Default onion-exit registry descriptor TTL in seconds.
pub(crate) const fn default_onion_exit_ttl_secs() -> u64 {
    DEFAULT_ONION_EXIT_TTL_SECS
}

/// Default onion relay advertisement enablement.
pub(crate) const fn default_advertise_onion_relay() -> bool {
    false
}

/// Default onion exit advertisement enablement.
pub(crate) const fn default_advertise_onion_exit() -> bool {
    false
}

/// Default native exit services: the world-facing symbols of the onion signature, in table order.
/// It is only published when onion-exit advertisement is enabled.
pub fn default_onion_exit_services() -> Vec<OnionServiceName> {
    OnionServiceName::world_facing().collect()
}

/// Standard HTTPS onion-exit service set: the single `https` symbol of the onion signature.
pub fn https_onion_exit_services() -> Vec<OnionServiceName> {
    vec![OnionServiceName::https()]
}

/// Default exit policy. It is intentionally closed until the operator configures targets.
pub fn default_onion_exit_policy() -> OnionExitPolicy {
    OnionExitPolicy::default()
}

/// Signed policy fields for an onion exit.
///
/// Unknown fields are refused, so a removed limit (`max_circuits`, `max_streams_per_circuit`)
/// in an old config fails to load rather than leaving the operator's limit unspecified.
#[derive(Clone, Debug, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct OnionExitPolicy {
    /// Target allow-list entries understood by the exit implementation. Empty means closed.
    pub allowed_targets: Vec<OnionExitTarget>,
    /// Target deny-list entries understood by the exit implementation. Deny entries override allows.
    pub denied_targets: Vec<OnionExitTarget>,
    /// Maximum concurrent sessions this exit wants to serve. `0` means unspecified.
    pub max_sessions: u32,
    /// Maximum bytes per minute. `0` means unspecified.
    pub max_bytes_per_minute: u64,
}

/// One entry of an onion exit policy: a pattern over target authorities.
///
/// ```text
/// OnionExitTarget = Any | AnyHost(port) | Authority(host, port)
/// encode:  *:*      *:port          host:port | [ipv6]:port        (canonical, lowercase)
/// matches(Any, t) = ⊤    matches(AnyHost(p), t) = (port(t) = p)
/// matches(Authority(a), t) = (a = t)
/// ```
///
/// Laws: `parse ∘ encode = Ok` on every pattern, `encode ∘ parse` is canonicalisation, and
/// `matches` is monotone in the pattern order `Authority(h, p) ≤ AnyHost(p) ≤ Any`. The port
/// wildcard is how an operator expresses HTTPS-only egress: `https` is a fetch only, so a TLS
/// tunnel is `tcp` restricted to `*:443` (#834 D1′).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct OnionExitTarget(OnionExitTargetPattern);

/// The pattern of an [`OnionExitTarget`]; see its encoding table.
#[derive(Clone, Debug, Eq, PartialEq)]
enum OnionExitTargetPattern {
    /// `*:*`: every target.
    Any,
    /// `*:port`: every host on one port.
    AnyHost(u16),
    /// `host:port`: exactly one canonical authority.
    Authority(OnionProxyTarget),
}

impl OnionExitTarget {
    /// The wildcard host `*` of a pattern.
    const WILDCARD: &'static str = "*";

    /// Parse and canonicalize an exit target pattern: `*`, `*:*`, `*:port` or `host:port`.
    pub fn parse(target: impl AsRef<str>) -> Result<Self> {
        let raw = target.as_ref().trim();
        let invalid = |error: &dyn std::fmt::Display| {
            Error::InvalidConfig(format!(
                "invalid onion exit target {:?}; expected host:port, *:port or *:*: {error}",
                target.as_ref()
            ))
        };
        let pattern = match raw.split_once(':') {
            _ if raw == Self::WILDCARD => OnionExitTargetPattern::Any,
            Some((Self::WILDCARD, Self::WILDCARD)) => OnionExitTargetPattern::Any,
            Some((Self::WILDCARD, port)) => match port.parse::<u16>() {
                Ok(0) => return Err(invalid(&OnionProxyTargetError::ZeroPort)),
                Ok(port) => OnionExitTargetPattern::AnyHost(port),
                Err(_) => return Err(invalid(&OnionProxyTargetError::InvalidPort)),
            },
            _ => OnionExitTargetPattern::Authority(
                OnionProxyTarget::parse_authority(raw).map_err(|error| invalid(&error))?,
            ),
        };
        Ok(Self(pattern))
    }

    /// Return whether `target` falls under this pattern.
    pub fn matches(&self, target: &OnionProxyTarget) -> bool {
        match &self.0 {
            OnionExitTargetPattern::Any => true,
            OnionExitTargetPattern::AnyHost(port) => target.port() == *port,
            OnionExitTargetPattern::Authority(authority) => authority == target,
        }
    }

    /// Return whether this target pattern is a single canonical public IP-literal authority.
    pub fn is_public_ip_literal_authority(&self) -> bool {
        matches!(
            &self.0,
            OnionExitTargetPattern::Authority(target)
                if target::validate_public_ip_literal(target).is_ok()
        )
    }
}

impl std::fmt::Display for OnionExitTarget {
    /// The canonical encoding of the pattern.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            OnionExitTargetPattern::Any => write!(formatter, "*:*"),
            OnionExitTargetPattern::AnyHost(port) => write!(formatter, "*:{port}"),
            OnionExitTargetPattern::Authority(authority) => {
                formatter.write_str(authority.authority().as_str())
            }
        }
    }
}

impl TryFrom<String> for OnionExitTarget {
    type Error = String;

    fn try_from(value: String) -> std::result::Result<Self, Self::Error> {
        Self::parse(&value).map_err(|error| error.to_string())
    }
}

impl From<OnionExitTarget> for String {
    fn from(target: OnionExitTarget) -> Self {
        target.to_string()
    }
}

impl OnionExitPolicy {
    /// Build a policy from raw target strings at configuration or API boundaries.
    pub fn from_target_strings(
        allowed_targets: Vec<String>,
        denied_targets: Vec<String>,
    ) -> Result<Self> {
        Ok(Self {
            allowed_targets: parse_exit_targets(allowed_targets)?,
            denied_targets: parse_exit_targets(denied_targets)?,
            ..Self::default()
        })
    }

    /// Return whether this policy denies every exit target.
    pub fn is_closed(&self) -> bool {
        self.allowed_targets.is_empty()
    }

    /// Validate target lists for an advertised onion exit.
    pub fn validate_targets(&self) -> Result<()> {
        if self.is_closed() {
            return Err(Error::InvalidConfig(
                "advertise_onion_exit requires at least one valid onion_exit_policy allowed target"
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// Validate target lists for a browser onion exit, which can only enforce address-level
    /// public-IP admission on explicit public IP-literal targets.
    pub fn validate_browser_targets(&self) -> Result<()> {
        self.validate_targets()?;
        if let Some(target) = self
            .allowed_targets
            .iter()
            .find(|target| !target.is_public_ip_literal_authority())
        {
            return Err(Error::InvalidConfig(format!(
                "browser HTTPS onion exit policy only supports public IP-literal allowed_targets, got {target}"
            )));
        }
        Ok(())
    }

    /// Return whether `target` is admitted by this policy: some allow entry matches it and no
    /// deny entry does.
    pub fn allows_target(&self, target: &OnionProxyTarget) -> bool {
        !self.is_closed() && !self.denies(target) && self.allows(target)
    }

    /// Return whether this policy can admit an unconnected `onion::udp` socket bound under `mode`.
    ///
    /// Unlike `tcp` and `https`, an `onion::udp` session opens with a synthetic bind-mode authority
    /// (`0.0.0.0:1`, `0.0.0.0:2`, `[::]:1`, or `[::]:2`) and enforces [`Self::allows_target`] on
    /// every inbound and outbound peer datagram. Session open is admitted iff the policy is open
    /// and at least one allowed pattern can match an IP-literal peer of `mode`'s address family
    /// without being shadowed by `denied_targets`.
    pub fn allows_udp_bind(&self, mode: OnionUdpBindMode) -> bool {
        if self.is_closed()
            || self
                .denied_targets
                .iter()
                .any(|denied| matches!(denied.0, OnionExitTargetPattern::Any))
        {
            return false;
        }
        self.allowed_targets.iter().any(|allowed| match &allowed.0 {
            OnionExitTargetPattern::Any => true,
            OnionExitTargetPattern::AnyHost(port) => !self.denied_targets.iter().any(|denied| {
                matches!(
                    denied.0,
                    OnionExitTargetPattern::AnyHost(denied_port) if denied_port == *port
                )
            }),
            OnionExitTargetPattern::Authority(authority) => {
                authority
                    .host()
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_ipv6() == mode.is_ipv6())
                    && !self.denies(authority)
            }
        })
    }

    /// Whether an allow entry matches `target`.
    fn allows(&self, target: &OnionProxyTarget) -> bool {
        self.allowed_targets
            .iter()
            .any(|allowed| allowed.matches(target))
    }

    /// Whether a deny entry matches `target`.
    fn denies(&self, target: &OnionProxyTarget) -> bool {
        self.denied_targets
            .iter()
            .any(|denied| denied.matches(target))
    }
}

/// Parse a list of raw target strings into canonical [`OnionExitTarget`] patterns.
fn parse_exit_targets(targets: Vec<String>) -> Result<Vec<OnionExitTarget>> {
    targets
        .into_iter()
        .map(OnionExitTarget::parse)
        .collect::<Result<Vec<_>>>()
}

/// Descriptor fields covered by the onion-exit signature.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct OnionExitDescriptorBody {
    /// DID of the exit node/account.
    pub did: Did,
    /// Account public key corresponding to `did`.
    pub public_key: VerificationPublicKey,
    /// Delegation public key signing this node's session descriptors.
    pub delegatee_public_key: PublicKey<33>,
    /// Ephemeral post-quantum hybrid KEM public key (`1,217` bytes) for KEM-Sphinx routing (#1404).
    pub kem_public_key: rings_core::crypto::hybrid::kem::Secp256k1MlKem768PublicKey,
    /// Process epoch `e_n` of the registering process, equal to its `relay` registration's.
    pub process_epoch: OnionProcessEpoch,
    /// Runtime family of this exit node.
    pub node_type: OnlineNodeType,
    /// Network identifier.
    pub network_id: u32,
    /// Service this descriptor is willing to expose.
    pub service: OnionServiceName,
    /// Signed exit policy.
    pub policy: OnionExitPolicy,
    /// Process start timestamp in milliseconds since Unix epoch.
    pub started_at_ms: u64,
    /// Freshness window `T` in milliseconds: a reader holds the descriptor live only while it
    /// heard it within `T` (see the lease law of `descriptor`).
    pub fresh_for_ms: u64,
    /// Lease end `ℓ` in milliseconds since Unix epoch.
    pub expires_at_ms: u64,
    /// Node software version.
    pub version: String,
}

impl OnionExitDescriptorBody {
    /// Borrow all signed fields as a serialization view for signing.
    fn body_ref(&self) -> OnionExitDescriptorBodyRef<'_> {
        OnionExitDescriptorBodyRef {
            did: self.did,
            public_key: &self.public_key,
            delegatee_public_key: &self.delegatee_public_key,
            kem_public_key: &self.kem_public_key,
            process_epoch: self.process_epoch,
            node_type: &self.node_type,
            network_id: self.network_id,
            service: &self.service,
            policy: &self.policy,
            started_at_ms: self.started_at_ms,
            fresh_for_ms: self.fresh_for_ms,
            expires_at_ms: self.expires_at_ms,
            version: self.version.as_str(),
        }
    }

    /// Serialize the signed body fields into canonical signing bytes.
    fn signing_data(&self) -> CoreResult<Vec<u8>> {
        self.body_ref().signing_data()
    }
}

impl SignedDescriptorBody for OnionExitDescriptorBody {
    type Descriptor = OnionExitDescriptor;

    const DOMAIN_TAG: DomainTag = ONION_EXIT_DESCRIPTOR_DOMAIN_TAG;

    fn body_did(&self) -> Did {
        self.did
    }

    fn body_public_key(&self) -> &VerificationPublicKey {
        &self.public_key
    }

    fn body_network_id(&self) -> u32 {
        self.network_id
    }

    fn body_signing_data(&self) -> CoreResult<Vec<u8>> {
        self.signing_data()
    }

    fn into_signed_descriptor(self, signature: MessageVerification) -> Self::Descriptor {
        OnionExitDescriptor {
            did: self.did,
            public_key: self.public_key,
            delegatee_public_key: self.delegatee_public_key,
            kem_public_key: self.kem_public_key,
            process_epoch: self.process_epoch,
            node_type: self.node_type,
            network_id: self.network_id,
            service: self.service,
            policy: self.policy,
            started_at_ms: self.started_at_ms,
            heartbeat_at_ms: 0,
            fresh_for_ms: self.fresh_for_ms,
            expires_at_ms: self.expires_at_ms,
            version: self.version,
            signature,
        }
    }
}

/// Borrowed view of [`OnionExitDescriptorBody`] serialized for signing and verification.
#[derive(Serialize)]
struct OnionExitDescriptorBodyRef<'a> {
    /// DID of the exit node/account.
    did: Did,
    /// Account public key corresponding to `did`.
    public_key: &'a VerificationPublicKey,
    /// Delegation public key signing this node's session descriptors.
    delegatee_public_key: &'a PublicKey<33>,
    /// Ephemeral post-quantum hybrid KEM public key for KEM-Sphinx routing (#1404).
    kem_public_key: &'a rings_core::crypto::hybrid::kem::Secp256k1MlKem768PublicKey,
    /// Process epoch `e_n` of the registering process.
    process_epoch: OnionProcessEpoch,
    /// Runtime family of this exit node.
    node_type: &'a OnlineNodeType,
    /// Network identifier.
    network_id: u32,
    /// Service exposed by this descriptor.
    service: &'a OnionServiceName,
    /// Signed exit policy.
    policy: &'a OnionExitPolicy,
    /// Process start timestamp in milliseconds since Unix epoch.
    started_at_ms: u64,
    /// Freshness window `T` in milliseconds.
    fresh_for_ms: u64,
    /// Lease end `ℓ` in milliseconds since Unix epoch.
    expires_at_ms: u64,
    /// Node software version.
    version: &'a str,
}

impl OnionExitDescriptorBodyRef<'_> {
    /// Serialize the borrowed descriptor fields into canonical signing bytes.
    fn signing_data(&self) -> CoreResult<Vec<u8>> {
        rings_codec::serialize(self).map_err(CoreError::CodecSerialize)
    }
}

/// Signed descriptor published by onion exits.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct OnionExitDescriptor {
    /// DID of the exit node/account.
    pub did: Did,
    /// Account public key corresponding to `did`.
    pub public_key: VerificationPublicKey,
    /// Delegation public key signing this node's session descriptors.
    pub delegatee_public_key: PublicKey<33>,
    /// Ephemeral post-quantum hybrid KEM public key (`1,217` bytes) for KEM-Sphinx routing (#1404).
    pub kem_public_key: rings_core::crypto::hybrid::kem::Secp256k1MlKem768PublicKey,
    /// Process epoch `e_n` of the registering process, equal to its `relay` registration's.
    pub process_epoch: OnionProcessEpoch,
    /// Runtime family of this exit node.
    pub node_type: OnlineNodeType,
    /// Network identifier.
    pub network_id: u32,
    /// Service this descriptor is willing to expose.
    pub service: OnionServiceName,
    /// Signed exit policy.
    pub policy: OnionExitPolicy,
    /// Process start timestamp in milliseconds since Unix epoch.
    pub started_at_ms: u64,
    /// When the reader last heard this descriptor, in milliseconds since Unix epoch: the dot of
    /// its element in the fetched registry carrier. Not signed and not encoded (see the lease
    /// law of `descriptor`); `0` until heard.
    #[serde(skip)]
    pub heartbeat_at_ms: u128,
    /// Freshness window `T` in milliseconds.
    pub fresh_for_ms: u64,
    /// Lease end `ℓ` in milliseconds since Unix epoch.
    pub expires_at_ms: u64,
    /// Node software version.
    pub version: String,
    /// Signature covering every descriptor field above except `heartbeat_at_ms`.
    pub signature: MessageVerification,
}

impl OnionExitDescriptor {
    /// Create and sign an onion-exit descriptor.
    pub fn new_signed(
        body: OnionExitDescriptorBody,
        signer: MessageSigner<impl Borrow<DelegateeKey>>,
    ) -> CoreResult<Self> {
        sign_descriptor_body(
            body,
            signer,
            "onion exit descriptor DID/public key/session mismatch",
        )
    }

    /// Borrow the signed descriptor fields for signature verification.
    fn body_ref(&self) -> OnionExitDescriptorBodyRef<'_> {
        let Self {
            did,
            public_key,
            delegatee_public_key,
            kem_public_key,
            process_epoch,
            node_type,
            network_id,
            service,
            policy,
            started_at_ms,
            heartbeat_at_ms: _,
            fresh_for_ms,
            expires_at_ms,
            version,
            signature: _,
        } = self;

        OnionExitDescriptorBodyRef {
            did: *did,
            public_key,
            delegatee_public_key,
            kem_public_key,
            process_epoch: *process_epoch,
            node_type,
            network_id: *network_id,
            service,
            policy,
            started_at_ms: *started_at_ms,
            fresh_for_ms: *fresh_for_ms,
            expires_at_ms: *expires_at_ms,
            version: version.as_str(),
        }
    }

    /// Serialize the signed descriptor fields into canonical signing bytes.
    fn signing_data(&self) -> CoreResult<Vec<u8>> {
        self.body_ref().signing_data()
    }

    /// Return whether this descriptor offers the service named `service`, after service-name
    /// canonicalization: the predicate of the RPC boundary, where the name is still a string.
    /// Typed callers compare [`Self::service`] directly.
    pub fn offers_service(&self, service: &str) -> bool {
        self.service.matches(service)
    }

    /// Verify the descriptor signature and DID/public-key binding.
    pub fn verify_signature(&self, network_id: u32) -> bool {
        self.descriptor_verify_signature(network_id)
    }

    /// Returns whether this descriptor is expired at `now_ms`: its lease ended, or it was not
    /// heard within its freshness window.
    pub fn is_expired_at(&self, now_ms: u128) -> bool {
        self.descriptor_is_expired_at(now_ms)
    }

    /// Returns whether a reader lists this descriptor: it has a valid signature, admissible
    /// lease terms, and is not expired (the lease law of `descriptor`).
    pub fn is_live_at(&self, now_ms: u128, network_id: u32) -> bool {
        self.descriptor_is_live_at(now_ms, network_id)
    }

    /// Select the newest valid onion-exit descriptor per `(DID, service)`.
    ///
    /// Invariant: an exit may publish independent TCP and HTTPS registrations under the same DID.
    /// Preservation: heartbeat ordering is compared only inside each `(DID, service name)` key.
    pub fn latest_valid_by_service_did(
        descriptors: impl IntoIterator<Item = Self>,
        now_ms: u128,
        network_id: u32,
        include_expired: bool,
    ) -> Vec<Self> {
        latest_valid_by_key(
            descriptors,
            Self::registration_key,
            now_ms,
            network_id,
            include_expired,
        )
        .into_values()
        .collect()
    }

    /// Return the key `(DID, service)` of this registration: an exit registers each service it
    /// offers independently.
    pub(crate) fn registration_key(&self) -> (Did, OnionServiceName) {
        (self.did, self.service.clone())
    }
}

impl SignedDescriptor for OnionExitDescriptor {
    type Body = OnionExitDescriptorBody;

    fn descriptor_did(&self) -> Did {
        self.did
    }

    fn descriptor_public_key(&self) -> &VerificationPublicKey {
        &self.public_key
    }

    fn descriptor_network_id(&self) -> u32 {
        self.network_id
    }

    fn descriptor_signature(&self) -> &MessageVerification {
        &self.signature
    }

    fn descriptor_heartbeat_at_ms(&self) -> u128 {
        self.heartbeat_at_ms
    }

    fn descriptor_expires_at_ms(&self) -> u64 {
        self.expires_at_ms
    }

    fn descriptor_fresh_for_ms(&self) -> u64 {
        self.fresh_for_ms
    }

    fn descriptor_signing_data(&self) -> CoreResult<Vec<u8>> {
        self.signing_data()
    }

    fn heard_at(self, heartbeat_at_ms: u128) -> Self {
        Self {
            heartbeat_at_ms,
            ..self
        }
    }
}

impl RegistryElement for OnionExitDescriptor {}

/// Result of decoding one onion-exit registry entry.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct OnionExitDescriptorDecodeReport {
    /// Descriptors that decoded successfully under the total-cutover wire shape.
    pub descriptors: Vec<OnionExitDescriptor>,
    /// Number of registry values explicitly rejected at the decode boundary.
    pub rejected_values: usize,
}

impl OnionExitDescriptorDecodeReport {
    /// Return whether the entry contained values this node could not decode.
    pub const fn has_rejections(&self) -> bool {
        self.rejected_values > 0
    }
}

/// Periodic node-layer registration for onion exit policy.
#[derive(Clone, Debug)]
pub(crate) struct OnionExitRegistration {
    /// Interval between periodic descriptor heartbeats.
    heartbeat_interval: Duration,
    /// Runtime family advertised by this exit node.
    node_type: OnlineNodeType,
    /// Shared cell holding the current process epoch `e_n`.
    process_epoch: OnionProcessEpochCell,
    /// Injected clock used for descriptor timestamps.
    clock: SharedClock,
    /// Process start timestamp in milliseconds since Unix epoch.
    started_at_ms: u64,
    /// Offered exit services and their shared exit policy.
    offer: OnionExitOffer,
    /// Underlying DHT heartbeat publisher for exit descriptors.
    publisher: DhtRegistrationPublisher<Vec<OnionExitDescriptor>>,
}

impl OnionExitRegistration {
    #[cfg(all(test, not(target_family = "wasm")))]
    pub(crate) fn new(
        heartbeat_interval: Duration,
        ttl: Duration,
        node_type: OnlineNodeType,
        offer: OnionExitOffer,
        process_epoch: OnionProcessEpochCell,
    ) -> Self {
        Self::new_with_clock(
            heartbeat_interval,
            ttl,
            node_type,
            offer,
            process_epoch,
            Arc::new(SystemClock),
        )
    }

    /// Construct a periodic exit registration publisher using `clock`.
    pub(crate) fn new_with_clock(
        heartbeat_interval: Duration,
        ttl: Duration,
        node_type: OnlineNodeType,
        offer: OnionExitOffer,
        process_epoch: OnionProcessEpochCell,
        clock: SharedClock,
    ) -> Self {
        let started_at_ms = u64::try_from(clock.now_ms()).unwrap_or(u64::MAX);
        Self {
            heartbeat_interval,
            node_type,
            process_epoch,
            clock,
            started_at_ms,
            offer,
            publisher: DhtRegistrationPublisher::new(ONION_EXITS_TOPIC, heartbeat_interval, ttl),
        }
    }

    /// Build this node's signed onion-exit descriptors under the lease `terms`.
    pub fn descriptors_at(
        &self,
        context: &RegistrationContext<'_>,
        terms: LeaseTerms,
    ) -> Result<Vec<OnionExitDescriptor>> {
        self.offer
            .services()
            .iter()
            .cloned()
            .map(|service| self.descriptor_for_service(context, terms, service))
            .collect()
    }

    /// Build and sign a single [`OnionExitDescriptor`] for `service` under `terms`.
    fn descriptor_for_service(
        &self,
        context: &RegistrationContext<'_>,
        terms: LeaseTerms,
        service: OnionServiceName,
    ) -> Result<OnionExitDescriptor> {
        OnionExitDescriptor::new_signed(
            OnionExitDescriptorBody {
                did: context.did(),
                public_key: context.delegator_verification_pubkey()?,
                delegatee_public_key: context.delegatee_key().delegatee_public_key(),
                kem_public_key: context.onion_kem_public_key(),
                process_epoch: self.process_epoch.get(),
                node_type: self.node_type.clone(),
                network_id: context.network_id(),
                service,
                policy: self.offer.policy().clone(),
                started_at_ms: self.started_at_ms,
                fresh_for_ms: terms.fresh_for_ms,
                expires_at_ms: terms.expires_at_ms,
                version: crate::util::build_version(),
            },
            context.message_signer(),
        )
        .map_err(Error::CoreError)
    }

    /// Publish one heartbeat of this node's signed onion-exit descriptors, returning them as
    /// heard now.
    pub async fn publish_descriptors(
        &self,
        context: &RegistrationContext<'_>,
    ) -> Result<Vec<OnionExitDescriptor>> {
        self.publisher
            .publish_lease(context, self.clock.now_ms(), |terms| {
                self.descriptors_at(context, terms)
            })
            .await
    }

    /// Decode onion-exit descriptors from a DHT entry, each heard at its element's dot.
    pub fn decode_descriptors_from_entry(
        entry: &rings_core::dht::entry::Entry,
    ) -> OnionExitDescriptorDecodeReport {
        let mut report = OnionExitDescriptorDecodeReport::default();
        for (value, heard_at_ms) in heard_elements(entry) {
            match OnionExitDescriptor::from_element(value) {
                Ok(descriptor) => report.descriptors.push(descriptor.heard_at(heard_at_ms)),
                Err(error) => {
                    report.rejected_values = report.rejected_values.saturating_add(1);
                    tracing::debug!(
                        "rejected onion-exit descriptor registry value at schema boundary: {error}"
                    );
                }
            }
        }
        report
    }

    /// Decode onion-exit descriptors from a DHT entry, dropping values rejected at the schema boundary.
    pub fn descriptors_from_entry(
        entry: &rings_core::dht::entry::Entry,
    ) -> Vec<OnionExitDescriptor> {
        let report = Self::decode_descriptors_from_entry(entry);
        if report.has_rejections() {
            tracing::warn!(
                rejected_values = report.rejected_values,
                "ignored unsupported onion-exit descriptor registry values"
            );
        }
        report.descriptors
    }
}

#[cfg_attr(rings_browser, async_trait(?Send))]
#[cfg_attr(rings_native, async_trait)]
impl RegistrationTask for OnionExitRegistration {
    fn name(&self) -> &'static str {
        "onion-exit"
    }

    fn interval(&self) -> Duration {
        self.heartbeat_interval
    }

    async fn register_once(&self, context: &RegistrationContext<'_>) -> Result<()> {
        self.publish_descriptors(context).await.map(|_| ())
    }
}

#[cfg(test)]
pub(crate) mod tests;
