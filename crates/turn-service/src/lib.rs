#![doc = include_str!("../README.md")]
#![deny(missing_docs)]
#![deny(clippy::missing_docs_in_private_items)]
#![cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
#![cfg_attr(
    test,
    allow(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::missing_docs_in_private_items,
        clippy::panic,
        clippy::unwrap_used
    )
)]

use std::borrow::Borrow;
use std::collections::BTreeMap;
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rings_core::delegation::DelegateeKey;
use rings_core::dht::Did;
use rings_core::domain_tag;
use rings_core::ecc::keccak256;
use rings_core::ecc::kem::Secp256k1MlKem768Ciphertext;
use rings_core::ecc::kem::Secp256k1MlKem768PublicKey;
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
use rings_core::ecc::kem::Secp256k1MlKem768SecretKey;
use rings_core::ecc::prime_order::NonIdentityPoint;
use rings_core::ecc::PublicKey;
use rings_core::ecc::Secp256k1;
use rings_core::ecc::VerificationPublicKey;
use rings_core::message::DomainTag;
use rings_core::message::MessageSigner;
use rings_core::message::MessageVerification;
use rings_core::message::SigningDomain;
use rings_network_policy::validate_public_url_host;
use rings_node::descriptor::heard_descriptors;
use rings_node::descriptor::latest_valid_by_did;
use rings_node::descriptor::latest_valid_by_key;
use rings_node::descriptor::sign_descriptor_body;
use rings_node::descriptor::RegistryElement;
use rings_node::descriptor::SignedDescriptor;
use rings_node::descriptor::SignedDescriptorBody;
use rings_node::error::Error;
use rings_node::error::Result;
use rings_node::node::LocalRpcMethod;
use rings_node::node::LookupRegistryResponse;
use rings_node::node::Node;
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
use rings_node::node::NodeBuilder;
use rings_node::node::OnionEligibleStage;
use rings_node::node::OnionInvokeRpcRequest;
use rings_node::node::OnionInvokeRpcResponse;
use rings_node::onion::OnionBackendName;
use rings_node::onion::OnionInputType;
use rings_node::onion::OnionInvokeOffer;
use rings_node::onion::OnionInvokePolicy;
use rings_node::onion::OnionInvokeShape;
use rings_node::onion::OnionInvokeStage;
use rings_node::onion::OnionLatencyClass;
use rings_node::onion::OnionPipelineHandle;
use rings_node::onion::OnionPipelineRoute;
use rings_node::onion::OnionProcessEpoch;
use rings_node::onion::OnionRouteError;
use rings_node::onion::OnionWidthClass;
use rings_node::prelude::entry;
use rings_node::processor::Processor;
use rings_node::processor::ProcessorBuilder;
use rings_node::provider::Provider;
use rings_node::registration::validate_schedule;
use rings_node::registration::DhtRegistrationPublisher;
use rings_node::registration::LeaseTerms;
use rings_node::registration::RegistrationContext;
use rings_node::registration::RegistrationTask;
use rings_node::registration::TimingKeys;
use rings_turn::extract_turn_server_kem_pubkey;
use rings_turn::format_turn_server_url;
use rings_turn::IssuedTurnTicket;
use rings_turn::PendingTurnKemClient;
use serde::Deserialize;
use serde::Serialize;
use url::Url;

#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
pub mod onion_udp_relay;
#[cfg(all(
    test,
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
mod test_bridge_model;
#[cfg(all(test, not(target_family = "wasm")))]
mod test_wire_goldens;
#[cfg(all(
    test,
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
mod tests_phase_b;

#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
pub use onion_udp_relay::OnionUdpRelayBackend;
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
pub use onion_udp_relay::OnionUdpRelayFactory;

/// Global DHT registry topic on which TURN service hosts publish [`TurnServiceDescriptor`]s.
pub const TURN_SERVICES_TOPIC: &str = "turn_services";

/// Canonical open `invoke` backend name for anonymous TURN session-ticket issuance (#1292).
pub const TURN_TICKET_INVOKE_BACKEND: &str = "turn.ticket";

/// Closed `invoke` shape (`invoke<4096,1024,500ms>`) used by [`TURN_TICKET_INVOKE_BACKEND`] (#1403).
pub const TURN_TICKET_INVOKE_SHAPE: OnionInvokeShape = OnionInvokeShape::new(
    OnionInputType::Fixed(OnionWidthClass::KiB4),
    OnionWidthClass::KiB1,
    OnionLatencyClass::Ms500,
);

/// Default ticket reservation TTL requested by clients (`60,000 ms`).
pub const DEFAULT_TURN_TICKET_TTL_MS: u64 = 60_000;

/// Default maximum concurrent `turn.ticket` invocations admitted per TURN node.
pub const DEFAULT_TURN_TICKET_MAX_CONCURRENT: u32 = 16;

/// Default maximum `turn.ticket` invocations per minute admitted per TURN node.
pub const DEFAULT_TURN_TICKET_MAX_INVOCATIONS_PER_MINUTE: u64 = 120;

/// Message family of the TURN service descriptor signature.
pub const TURN_SERVICE_DESCRIPTOR_DOMAIN_TAG: DomainTag =
    domain_tag!("rings-turn:service-descriptor");

/// Default heartbeat interval for TURN service descriptor republication.
pub const DEFAULT_TURN_SERVICE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// Default freshness window (TTL) for TURN service descriptors (three heartbeats).
pub const DEFAULT_TURN_SERVICE_TTL: Duration = Duration::from_secs(90);

/// Fixed 2-byte big-endian length header preceding fixed-width `turn.ticket` payloads.
const FIXED_FRAME_LEN_HEADER_BYTES: usize = 2;

/// Return the default [`OnionInvokePolicy`] advertised and enforced for `turn.ticket`.
pub const fn default_turn_ticket_invoke_policy() -> OnionInvokePolicy {
    OnionInvokePolicy {
        max_concurrent: DEFAULT_TURN_TICKET_MAX_CONCURRENT,
        max_invocations_per_minute: DEFAULT_TURN_TICKET_MAX_INVOCATIONS_PER_MINUTE,
    }
}

/// Build an [`OnionInvokeOffer`] registering [`TURN_TICKET_INVOKE_BACKEND`] at
/// [`TURN_TICKET_INVOKE_SHAPE`] under `policy`.
pub fn turn_ticket_invoke_offer(policy: OnionInvokePolicy) -> Result<OnionInvokeOffer> {
    let backend = OnionBackendName::parse(TURN_TICKET_INVOKE_BACKEND)?;
    OnionInvokeOffer::new([(TURN_TICKET_INVOKE_SHAPE, backend, policy)])
}

/// Validate and canonicalize a publicly routable `turn://` or `turns://` base URL together with
/// its post-quantum `server_kem_pubkey`.
///
/// Rejects userinfo (`@`), paths (`/`), fragments (`#`), port `0`, unsupported query parameters,
/// and any host that is loopback, RFC 1918 private, link-local, IPv6 ULA, unspecified, CGNAT,
/// documentation/benchmarking, multicast, or a local/single-label domain name.
pub fn validate_turn_service_endpoint(
    turn_url: &str,
    server_kem_pubkey: &Secp256k1MlKem768PublicKey,
) -> Result<String> {
    let trimmed = turn_url.trim();
    let Some((raw_scheme, rest)) = trimmed.split_once("://") else {
        return Err(Error::InvalidConfig(format!(
            "turn_url must start with turn:// or turns://, got {trimmed:?}"
        )));
    };
    let scheme = if raw_scheme.eq_ignore_ascii_case("turn") {
        "turn"
    } else if raw_scheme.eq_ignore_ascii_case("turns") {
        "turns"
    } else {
        return Err(Error::InvalidConfig(format!(
            "turn_url scheme must be turn or turns, got {raw_scheme:?}"
        )));
    };

    if rest.contains(['@', '/', '#']) || rest.chars().any(char::is_whitespace) {
        return Err(Error::InvalidConfig(format!(
            "turn_url must carry a bare host[:port] authority without userinfo, path, or fragment, got {trimmed:?}"
        )));
    }

    let (authority, query_opt) = match rest.split_once('?') {
        Some((auth, q)) => (auth, Some(q)),
        None => (rest, None),
    };
    if authority.is_empty() || authority.ends_with(":0") {
        return Err(Error::InvalidConfig(format!(
            "turn_url authority must be non-empty with a non-zero port, got {trimmed:?}"
        )));
    }

    let canonical_query = match query_opt {
        None => String::new(),
        Some(q) if q.eq_ignore_ascii_case("transport=udp") => "?transport=udp".to_string(),
        Some(q) if q.eq_ignore_ascii_case("transport=tcp") => "?transport=tcp".to_string(),
        Some(other) => {
            return Err(Error::InvalidConfig(format!(
                "unsupported turn_url query {other:?}; only transport=udp or transport=tcp is permitted"
            )));
        }
    };

    let synthetic_http = format!("http://{authority}");
    let parsed_http = Url::parse(&synthetic_http).map_err(|e| {
        Error::InvalidConfig(format!("invalid turn_url authority {authority:?}: {e}"))
    })?;
    if !parsed_http.username().is_empty()
        || parsed_http.password().is_some()
        || parsed_http.path() != "/"
        || parsed_http.query().is_some()
        || parsed_http.fragment().is_some()
        || parsed_http.port() == Some(0)
    {
        return Err(Error::InvalidConfig(format!(
            "invalid turn_url authority {authority:?}"
        )));
    }
    validate_public_url_host(&parsed_http).map_err(|err| {
        Error::InvalidConfig(format!("turn_url host is not publicly routable: {err}"))
    })?;

    let canonical_host = parsed_http
        .host_str()
        .ok_or_else(|| Error::InvalidConfig(format!("turn_url missing host in {trimmed:?}")))?;
    let canonical_authority = match authority_explicit_port(authority) {
        Some(port) => {
            if port == 0 {
                return Err(Error::InvalidConfig(
                    "turn_url port must be non-zero".to_string(),
                ));
            }
            format!("{canonical_host}:{port}")
        }
        None => canonical_host.to_string(),
    };
    let canonical_url = format!("{scheme}://{canonical_authority}{canonical_query}");

    let formatted = format_turn_server_url(&canonical_url, server_kem_pubkey)
        .map_err(|e| Error::InvalidConfig(format!("invalid TURN server_kem_pubkey: {e}")))?;
    if extract_turn_server_kem_pubkey(&formatted).as_ref() != Some(server_kem_pubkey) {
        return Err(Error::InvalidConfig(
            "failed to round-trip TURN server_kem_pubkey in turn_url".to_string(),
        ));
    }
    Ok(canonical_url)
}

/// Parse an explicit port suffix from a URL authority string (supporting bracketed IPv6 literals).
fn authority_explicit_port(authority: &str) -> Option<u16> {
    let port_str = if let Some(rest) = authority.strip_prefix('[') {
        let (_, after_bracket) = rest.split_once(']')?;
        after_bracket.strip_prefix(':')?
    } else {
        let (_, port_part) = authority.rsplit_once(':')?;
        port_part
    };
    port_str.parse::<u16>().ok()
}

/// Descriptor fields covered by the [`TurnServiceDescriptor`] signature (#1292).
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct TurnServiceDescriptorBody {
    /// DID of the node hosting or bridging this TURN service.
    pub did: Did,
    /// Account public key corresponding to `did`.
    pub public_key: VerificationPublicKey,
    /// Session delegatee public key of the process publishing this descriptor, matching the
    /// signing delegation and Sphinx hop key `pk_i`.
    pub delegatee_public_key: PublicKey<33>,
    /// Process epoch `e_n` of the publishing node process, matching its `relay` and `turn.ticket`
    /// `invoke` registrations.
    pub process_epoch: OnionProcessEpoch,
    /// Overlay network identifier.
    pub network_id: u32,
    /// Connectable public TURN listener URL (`turn://host:port` or `turns://host:port`).
    pub turn_url: String,
    /// Post-quantum hybrid `Secp256k1MlKem768PublicKey` (`1,217` bytes) of the TURN server for
    /// control-plane ticket encapsulation (#1403).
    pub server_kem_pubkey: Secp256k1MlKem768PublicKey,
    /// Freshness window `T` in milliseconds.
    pub fresh_for_ms: u64,
    /// Signed lease expiration `ℓ` in Unix epoch milliseconds.
    pub expires_at_ms: u64,
}

/// Signed DHT lease descriptor advertising a TURN relay service on [`TURN_SERVICES_TOPIC`].
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct TurnServiceDescriptor {
    /// Signed descriptor payload.
    pub body: TurnServiceDescriptorBody,
    /// Unsigned carrier dot timestamp `τ*` recorded when read from the DHT.
    #[serde(default, skip)]
    pub heartbeat_at_ms: u128,
    /// Signature binding `body` to the node's delegation and overlay.
    pub signature: MessageVerification,
}

impl RegistryElement for TurnServiceDescriptor {}

impl SignedDescriptorBody for TurnServiceDescriptorBody {
    type Descriptor = TurnServiceDescriptor;

    const DOMAIN_TAG: DomainTag = TURN_SERVICE_DESCRIPTOR_DOMAIN_TAG;

    fn body_did(&self) -> Did {
        self.did
    }

    fn body_public_key(&self) -> &VerificationPublicKey {
        &self.public_key
    }

    fn body_network_id(&self) -> u32 {
        self.network_id
    }

    fn body_signing_data(&self) -> rings_core::error::Result<Vec<u8>> {
        rings_codec::serialize(self).map_err(rings_core::error::Error::CodecSerialize)
    }

    fn into_signed_descriptor(self, signature: MessageVerification) -> Self::Descriptor {
        TurnServiceDescriptor {
            body: self,
            heartbeat_at_ms: 0,
            signature,
        }
    }
}

impl SignedDescriptor for TurnServiceDescriptor {
    type Body = TurnServiceDescriptorBody;

    fn descriptor_did(&self) -> Did {
        self.body.did
    }

    fn descriptor_public_key(&self) -> &VerificationPublicKey {
        &self.body.public_key
    }

    fn descriptor_network_id(&self) -> u32 {
        self.body.network_id
    }

    fn descriptor_signature(&self) -> &MessageVerification {
        &self.signature
    }

    fn descriptor_heartbeat_at_ms(&self) -> u128 {
        self.heartbeat_at_ms
    }

    fn descriptor_expires_at_ms(&self) -> u64 {
        self.body.expires_at_ms
    }

    fn descriptor_fresh_for_ms(&self) -> u64 {
        self.body.fresh_for_ms
    }

    fn descriptor_signing_data(&self) -> rings_core::error::Result<Vec<u8>> {
        self.body.body_signing_data()
    }

    fn heard_at(mut self, heartbeat_at_ms: u128) -> Self {
        self.heartbeat_at_ms = heartbeat_at_ms;
        self
    }

    fn descriptor_verify_signature_at(&self, network_id: u32, at_ms: u128) -> bool {
        if self.body.network_id != network_id {
            return false;
        }
        if NonIdentityPoint::<Secp256k1>::try_from(self.body.delegatee_public_key).is_err() {
            return false;
        }
        if Did::from(self.body.delegatee_public_key.address())
            != self.signature.delegation.delegatee_did()
        {
            return false;
        }
        let did = self.body.did;
        if self.body.public_key.did() != did || self.signature.delegation.delegator_did() != did {
            return false;
        }
        let Ok(delegator_pk) = self.signature.delegation.delegator_verification_pubkey() else {
            return false;
        };
        if delegator_pk != self.body.public_key {
            return false;
        }
        let Ok(data) = self.descriptor_signing_data() else {
            return false;
        };
        let domain = SigningDomain::new(TURN_SERVICE_DESCRIPTOR_DOMAIN_TAG, network_id);
        self.signature.verify_at(domain, &data, at_ms)
    }
}

impl TurnServiceDescriptor {
    /// Sign `body` with `signer`, enforcing DID, account key, delegatee session key, and overlay
    /// binding.
    pub fn new_signed(
        body: TurnServiceDescriptorBody,
        signer: MessageSigner<impl Borrow<DelegateeKey>>,
    ) -> rings_core::error::Result<Self> {
        let _ = NonIdentityPoint::<Secp256k1>::try_from(body.delegatee_public_key)?;
        let expected_delegatee = Did::from(body.delegatee_public_key.address());
        let signed = sign_descriptor_body(
            body,
            signer,
            "turn service descriptor DID does not match signer delegation",
        )?;
        if signed.signature.delegation.delegatee_did() != expected_delegatee {
            return Err(rings_core::error::Error::InvalidMessage(
                "turn service descriptor delegatee_public_key does not match signer session key"
                    .to_string(),
            ));
        }
        Ok(signed)
    }

    /// Return `true` iff `turn_url` is a valid publicly routable TURN endpoint and
    /// `server_kem_pubkey` round-trips cleanly.
    pub fn has_valid_endpoint(&self) -> bool {
        validate_turn_service_endpoint(&self.body.turn_url, &self.body.server_kem_pubkey).is_ok()
    }

    /// Format this descriptor as a `?kem=`-annotated TURN ICE server template URL ready for
    /// [`rings_turn::TurnTicketMinter::issue_ice_servers`].
    pub fn ice_server_base_url(&self) -> Result<String> {
        let canonical =
            validate_turn_service_endpoint(&self.body.turn_url, &self.body.server_kem_pubkey)?;
        format_turn_server_url(&canonical, &self.body.server_kem_pubkey)
            .map_err(|e| Error::InvalidConfig(e.to_string()))
    }

    /// Select the newest cryptographically valid [`TurnServiceDescriptor`] per `(DID, process_epoch)`
    /// first, and then retain only publicly routable endpoints.
    ///
    /// Deduplicating before endpoint filtering guarantees that a newer lease carrying a revoked or
    /// invalid endpoint supersedes and suppresses an older valid lease for that process rather than
    /// falling back to stale state, while keying by `(did, process_epoch)` allows multiple daemon
    /// processes sharing one account [`Did`] to coexist without overwriting one another.
    pub fn latest_valid_by_process(
        descriptors: impl IntoIterator<Item = Self>,
        now_ms: u128,
        network_id: u32,
        include_expired: bool,
    ) -> Vec<Self> {
        latest_valid_by_key(
            descriptors,
            |descriptor| (descriptor.body.did, descriptor.body.process_epoch),
            now_ms,
            network_id,
            include_expired,
        )
        .into_values()
        .filter(TurnServiceDescriptor::has_valid_endpoint)
        .collect()
    }

    /// Select the newest cryptographically valid [`TurnServiceDescriptor`] per [`Did`] first, and
    /// then retain only publicly routable endpoints.
    pub fn latest_valid_by_did(
        descriptors: impl IntoIterator<Item = Self>,
        now_ms: u128,
        network_id: u32,
        include_expired: bool,
    ) -> Vec<Self> {
        latest_valid_by_did(descriptors, now_ms, network_id, include_expired)
            .into_iter()
            .filter(TurnServiceDescriptor::has_valid_endpoint)
            .collect()
    }
}

/// Validated configuration for announcing a node's TURN relay service in the DHT (#1292, #1403).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TurnServiceOffer {
    /// Canonicalized public TURN listener URL.
    turn_url: String,
    /// TURN server's `Secp256k1MlKem768PublicKey` (`1,217` bytes) for control-plane encapsulation.
    server_kem_pubkey: Secp256k1MlKem768PublicKey,
    /// Interval between DHT lease republication heartbeats.
    heartbeat_interval: Duration,
    /// Freshness window (TTL) advertised for each published descriptor.
    ttl: Duration,
}

impl TurnServiceOffer {
    /// Construct a [`TurnServiceOffer`] with default heartbeat (`30s`) and TTL (`90s`).
    pub fn new(
        turn_url: impl AsRef<str>,
        server_kem_pubkey: Secp256k1MlKem768PublicKey,
    ) -> Result<Self> {
        Self::with_schedule(
            turn_url,
            server_kem_pubkey,
            DEFAULT_TURN_SERVICE_HEARTBEAT_INTERVAL,
            DEFAULT_TURN_SERVICE_TTL,
        )
    }

    /// Construct a [`TurnServiceOffer`] with custom lease heartbeat and TTL schedule.
    pub fn with_schedule(
        turn_url: impl AsRef<str>,
        server_kem_pubkey: Secp256k1MlKem768PublicKey,
        heartbeat_interval: Duration,
        ttl: Duration,
    ) -> Result<Self> {
        let canonical_url = validate_turn_service_endpoint(turn_url.as_ref(), &server_kem_pubkey)?;
        validate_schedule(
            &TimingKeys {
                heartbeat_interval: "turn_service.heartbeat_interval",
                ttl: "turn_service.ttl",
                enabled_by: None,
            },
            heartbeat_interval,
            ttl,
        )?;
        Ok(Self {
            turn_url: canonical_url,
            server_kem_pubkey,
            heartbeat_interval,
            ttl,
        })
    }

    /// Return the canonicalized `turn_url` (`turn://host:port` or `turns://host:port`).
    pub fn turn_url(&self) -> &str {
        &self.turn_url
    }

    /// Borrow the TURN server's `Secp256k1MlKem768PublicKey`.
    pub const fn server_kem_pubkey(&self) -> &Secp256k1MlKem768PublicKey {
        &self.server_kem_pubkey
    }

    /// Return the descriptor republication heartbeat interval.
    pub const fn heartbeat_interval(&self) -> Duration {
        self.heartbeat_interval
    }

    /// Return the descriptor freshness window (TTL).
    pub const fn ttl(&self) -> Duration {
        self.ttl
    }
}

/// Periodic DHT registration task publishing a node's [`TurnServiceDescriptor`] onto
/// [`TURN_SERVICES_TOPIC`] (#1292).
#[derive(Clone, Debug)]
pub struct TurnServiceRegistration {
    /// Validated TURN service offer being advertised.
    offer: TurnServiceOffer,
    /// Underlying DHT registration publisher managing periodic heartbeats.
    publisher: DhtRegistrationPublisher<[TurnServiceDescriptor; 1]>,
}

impl TurnServiceRegistration {
    /// Construct a new [`TurnServiceRegistration`] for `offer`.
    pub fn new(offer: TurnServiceOffer) -> Self {
        Self {
            publisher: DhtRegistrationPublisher::new(
                TURN_SERVICES_TOPIC.to_string(),
                offer.heartbeat_interval,
                offer.ttl,
            ),
            offer,
        }
    }

    /// Decode all well-formed [`TurnServiceDescriptor`]s from a DHT [`entry::Entry`].
    pub fn descriptors_from_entry(entry: &entry::Entry) -> Vec<TurnServiceDescriptor> {
        heard_descriptors(entry)
    }

    /// Sign a [`TurnServiceDescriptor`] for `context` under `terms`.
    pub fn descriptor_at(
        &self,
        context: &RegistrationContext<'_>,
        terms: LeaseTerms,
    ) -> Result<TurnServiceDescriptor> {
        let body = TurnServiceDescriptorBody {
            did: context.did(),
            public_key: context.delegator_verification_pubkey()?,
            delegatee_public_key: context.delegatee_key().delegatee_public_key(),
            process_epoch: context.onion_process_epoch(),
            network_id: context.network_id(),
            turn_url: self.offer.turn_url.clone(),
            server_kem_pubkey: self.offer.server_kem_pubkey.clone(),
            fresh_for_ms: terms.fresh_for_ms,
            expires_at_ms: terms.expires_at_ms,
        };
        TurnServiceDescriptor::new_signed(body, context.message_signer()).map_err(Error::CoreError)
    }
}

#[cfg_attr(all(feature = "browser", target_family = "wasm"), async_trait(?Send))]
#[cfg_attr(not(all(feature = "browser", target_family = "wasm")), async_trait)]
impl RegistrationTask for TurnServiceRegistration {
    fn name(&self) -> &'static str {
        "turn-service"
    }

    fn interval(&self) -> Duration {
        self.offer.heartbeat_interval
    }

    async fn register_once(&self, context: &RegistrationContext<'_>) -> Result<()> {
        self.publisher
            .publish_lease(context, context.now_ms(), |terms| {
                self.descriptor_at(context, terms)
                    .map(|descriptor| [descriptor])
            })
            .await
            .map(drop)
    }
}

/// Attach a [`TurnServiceRegistration`] for `offer` onto `builder` via `rings-node`'s generic
/// [`ProcessorBuilder::register_task`] hook.
pub fn announce_turn_service(
    builder: ProcessorBuilder,
    offer: TurnServiceOffer,
) -> ProcessorBuilder {
    builder.register_task(Arc::new(TurnServiceRegistration::new(offer)))
}

/// List signed, publicly routable [`TurnServiceDescriptor`]s from [`TURN_SERVICES_TOPIC`],
/// deduplicated per `(did, process_epoch)` with supersession applied before endpoint filtering.
pub async fn lookup_turn_services(
    processor: &Processor,
    include_expired: bool,
) -> Result<Vec<TurnServiceDescriptor>> {
    let Some(entry) = processor.fetch_topic_entry(TURN_SERVICES_TOPIC).await? else {
        return Ok(Vec::new());
    };
    Ok(TurnServiceDescriptor::latest_valid_by_process(
        TurnServiceRegistration::descriptors_from_entry(&entry),
        processor.clock().now_ms(),
        processor.swarm.network_id(),
        include_expired,
    ))
}

/// Decode and validate [`TurnServiceDescriptor`]s from a generic `rings-node`
/// [`LookupRegistryResponse`] (`lookupRegistry` local/FFI/WASM RPC).
pub fn decode_turn_services_from_registry_response(
    response: &LookupRegistryResponse,
    include_expired: bool,
) -> Result<Vec<TurnServiceDescriptor>> {
    if response.topic != TURN_SERVICES_TOPIC {
        return Err(Error::InvalidConfig(format!(
            "expected registry topic {TURN_SERVICES_TOPIC:?}, got {:?}",
            response.topic
        )));
    }
    let decoded = response.elements.iter().filter_map(|elem| {
        let raw = base64::decode(elem.data_base64.as_str()).ok()?;
        TurnServiceDescriptor::from_element(raw.as_slice())
            .ok()
            .map(|desc| desc.heard_at(elem.heartbeat_at_ms))
    });
    Ok(TurnServiceDescriptor::latest_valid_by_process(
        decoded,
        response.now_ms,
        response.network_id,
        include_expired,
    ))
}

/// List live, publicly routable [`TurnServiceDescriptor`]s via [`Node::lookup_registry_raw`].
pub async fn lookup_turn_services_via_provider(
    node: &Node,
    include_expired: bool,
) -> Result<Vec<TurnServiceDescriptor>> {
    let raw = node.lookup_registry_raw(TURN_SERVICES_TOPIC).await?;
    decode_turn_services_from_registry_response(&raw, include_expired)
}

/// Request payload sent inside the `16384`-byte carried input of [`TURN_TICKET_INVOKE_SHAPE`] to
/// [`TURN_TICKET_INVOKE_BACKEND`] (#1292, #1403).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnTicketRequest {
    /// `1,121`-byte `Secp256k1MlKem768` ciphertext encapsulated to the TURN server.
    pub kem_capsule: Secp256k1MlKem768Ciphertext,
    /// Requested unclaimed reservation TTL in milliseconds (clamped to server `max_reservation_ttl`).
    pub ttl_ms: u64,
}

/// Closed rejection reasons returned inside [`TurnTicketOutcome::Rejected`] (#1292).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TurnTicketRejection {
    /// Request was malformed, carried an invalid KEM capsule, or had zero TTL.
    InvalidRequest,
    /// Server reservation cap (`max_reservations`) reached.
    CapacityReached,
    /// Underlying TURN ticket issuance failed.
    InternalError,
}

/// Response payload returned inside the `1024`-byte output of [`TURN_TICKET_INVOKE_SHAPE`] (#1292, #1403).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TurnTicketOutcome {
    /// Successfully reserved an unlinkable session slot and sealed a [`rings_turn::StatelessTurnTicket`].
    Issued {
        /// Control-plane grant carrying the `90`-byte symmetric AEAD ticket and KDF salt.
        grant: IssuedTurnTicket,
        /// Keccak-256 fingerprint of the issuing TURN server's `Secp256k1MlKem768PublicKey`.
        server_kem_fingerprint: [u8; 32],
    },
    /// Reservation request was refused by the TURN server.
    Rejected(TurnTicketRejection),
}

/// Serialize `value` with a 2-byte big-endian length prefix and zero-pad it to `exact_width`.
fn encode_fixed_frame<T: Serialize>(value: &T, exact_width: usize) -> Result<Vec<u8>> {
    let payload = rings_codec::serialize(value)
        .map_err(|e| Error::CoreError(rings_core::error::Error::CodecSerialize(e)))?;
    let max_payload = exact_width.saturating_sub(FIXED_FRAME_LEN_HEADER_BYTES);
    if payload.len() > max_payload || payload.len() > usize::from(u16::MAX) {
        return Err(Error::InvalidConfig(format!(
            "turn.ticket frame payload ({} bytes) exceeds {max_payload}-byte slot",
            payload.len()
        )));
    }
    let len_u16 = u16::try_from(payload.len()).unwrap_or(0);
    let mut out = vec![0_u8; exact_width];
    if let Some(head) = out.get_mut(..FIXED_FRAME_LEN_HEADER_BYTES) {
        head.copy_from_slice(&len_u16.to_be_bytes());
    }
    if let Some(body) =
        out.get_mut(FIXED_FRAME_LEN_HEADER_BYTES..FIXED_FRAME_LEN_HEADER_BYTES + payload.len())
    {
        body.copy_from_slice(&payload);
    }
    Ok(out)
}

/// Validate exact frame width and zero padding, then deserialize the length-prefixed payload.
fn decode_fixed_frame<T: for<'de> Deserialize<'de>>(frame: &[u8], exact_width: usize) -> Result<T> {
    if frame.len() != exact_width {
        return Err(Error::InvalidConfig(format!(
            "expected {exact_width}-byte turn.ticket frame, got {} bytes",
            frame.len()
        )));
    }
    let Some(&[b0, b1]) = frame.get(..FIXED_FRAME_LEN_HEADER_BYTES) else {
        return Err(Error::InvalidConfig(
            "turn.ticket frame shorter than length header".to_string(),
        ));
    };
    let payload_len = usize::from(u16::from_be_bytes([b0, b1]));
    let payload_end = FIXED_FRAME_LEN_HEADER_BYTES
        .checked_add(payload_len)
        .ok_or_else(|| Error::InvalidConfig("turn.ticket frame length overflow".to_string()))?;
    let Some(payload) = frame.get(FIXED_FRAME_LEN_HEADER_BYTES..payload_end) else {
        return Err(Error::InvalidConfig(
            "turn.ticket frame length exceeds fixed width".to_string(),
        ));
    };
    let Some(padding) = frame.get(payload_end..) else {
        return Err(Error::InvalidConfig(
            "turn.ticket frame missing trailing slice".to_string(),
        ));
    };
    if padding.iter().any(|&b| b != 0) {
        return Err(Error::InvalidConfig(
            "non-zero trailing padding in turn.ticket frame".to_string(),
        ));
    }
    rings_codec::deserialize(payload)
        .map_err(|e| Error::CoreError(rings_core::error::Error::CodecDeserialize(e)))
}

/// Encode a [`TurnTicketRequest`] into the canonical `16384`-byte input frame of
/// [`TURN_TICKET_INVOKE_SHAPE`].
pub fn encode_turn_ticket_request(request: &TurnTicketRequest) -> Result<Vec<u8>> {
    encode_fixed_frame(request, TURN_TICKET_INVOKE_SHAPE.input().bytes())
}

/// Decode a [`TurnTicketRequest`] from a canonical `16384`-byte input frame.
pub fn decode_turn_ticket_request(bytes: &[u8]) -> Result<TurnTicketRequest> {
    decode_fixed_frame(bytes, TURN_TICKET_INVOKE_SHAPE.input().bytes())
}

/// Encode a [`TurnTicketOutcome`] into the canonical `1024`-byte output frame of
/// [`TURN_TICKET_INVOKE_SHAPE`].
pub fn encode_turn_ticket_outcome(outcome: &TurnTicketOutcome) -> Result<Vec<u8>> {
    encode_fixed_frame(outcome, TURN_TICKET_INVOKE_SHAPE.output_bytes())
}

/// Decode a [`TurnTicketOutcome`] from a canonical `1024`-byte output frame.
pub fn decode_turn_ticket_outcome(bytes: &[u8]) -> Result<TurnTicketOutcome> {
    decode_fixed_frame(bytes, TURN_TICKET_INVOKE_SHAPE.output_bytes())
}

/// Ready-to-use unlinkable TURN ICE server credentials acquired anonymously over `turn.ticket`
/// (#1292, #1403).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcquiredTurnTicket {
    /// Complete standard ICE server URL (`turn://tkt-...:<pass>@host:port`) ready for WebRTC.
    pub ice_url: String,
    /// Ticket expiration timestamp in Unix epoch milliseconds.
    pub expires_at_ms: u128,
    /// Overlay [`Did`] of the TURN service node that issued the ticket.
    pub turn_did: Did,
    /// Process epoch of the TURN service process that issued the ticket.
    pub turn_process_epoch: OnionProcessEpoch,
    /// `Secp256k1MlKem768PublicKey` of the issuing TURN server.
    pub server_kem_pubkey: Secp256k1MlKem768PublicKey,
}

impl std::fmt::Debug for AcquiredTurnTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redacted_url = redact_ice_url_password(&self.ice_url);
        f.debug_struct("AcquiredTurnTicket")
            .field("ice_url", &redacted_url)
            .field("expires_at_ms", &self.expires_at_ms)
            .field("turn_did", &self.turn_did)
            .field("turn_process_epoch", &self.turn_process_epoch)
            .field("server_kem_pubkey", &self.server_kem_pubkey)
            .finish()
    }
}

impl AcquiredTurnTicket {
    /// Convert [`Self::ice_url`] into a W3C WebRTC `RTCIceServer` dictionary projection.
    pub fn to_webrtc_ice_server(&self) -> Result<WebrtcIceServerJson> {
        let parsed: rings_transport::ice_server::IceServer = self
            .ice_url
            .parse()
            .map_err(|e| Error::InvalidConfig(format!("invalid TURN ticket ICE URL: {e}")))?;
        Ok(WebrtcIceServerJson::from(parsed))
    }
}

/// W3C WebRTC `RTCIceServer`-compatible JSON projection (`{ urls, username?, credential? }`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebrtcIceServerJson {
    /// Canonical STUN/TURN URI list (`stun:…`, `turn:…`, `turns:…`).
    pub urls: Vec<String>,
    /// Optional authentication username (`tkt-…` or identity claim).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// Optional authentication password / credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
}

impl std::fmt::Debug for WebrtcIceServerJson {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebrtcIceServerJson")
            .field("urls", &self.urls)
            .field("username", &self.username)
            .field(
                "credential",
                &self.credential.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl From<rings_transport::ice_server::IceServer> for WebrtcIceServerJson {
    fn from(server: rings_transport::ice_server::IceServer) -> Self {
        Self {
            urls: server.urls,
            username: (!server.username.is_empty()).then_some(server.username),
            credential: (!server.credential.is_empty()).then_some(server.credential),
        }
    }
}

/// Signed `;`-delimited ICE server specification together with W3C WebRTC `RTCIceServer` objects.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedIceServersOutput {
    /// Semicolon-delimited signed ICE server specification (`turn://<username>:<credential>@host:port`).
    pub ice_servers: String,
    /// Parsed W3C WebRTC `RTCIceServer` dictionary list ready for `RTCPeerConnection`.
    pub webrtc_ice_servers: Vec<WebrtcIceServerJson>,
}

impl std::fmt::Debug for SignedIceServersOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignedIceServersOutput")
            .field("ice_servers", &"<redacted>")
            .field("webrtc_ice_servers", &self.webrtc_ice_servers)
            .finish()
    }
}

/// Exchange every `?kem=<base58check>` TURN template in `spec` via `minter` using `delegatee_key`
/// at `now_ms`, failing closed if the delegation has reached its signing horizon or if any ICE/TURN
/// entry is malformed.
pub fn issue_ice_servers_with_delegatee_key(
    spec: &str,
    minter: &dyn rings_turn::TurnTicketMinter,
    delegatee_key: &DelegateeKey,
    now_ms: u128,
) -> Result<SignedIceServersOutput> {
    rings_node::processor::DelegationHorizon::of(&delegatee_key.delegation())
        .admitted_at(now_ms)?;
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Ok(SignedIceServersOutput {
            ice_servers: String::new(),
            webrtc_ice_servers: Vec::new(),
        });
    }
    let signed = minter
        .issue_ice_servers(delegatee_key, trimmed)
        .map_err(Error::CoreError)?;
    let parsed = rings_transport::ice_server::parse_ice_servers_strict(&signed)
        .map_err(|e| Error::InvalidConfig(e.to_string()))?;
    let webrtc_ice_servers = parsed.into_iter().map(WebrtcIceServerJson::from).collect();
    Ok(SignedIceServersOutput {
        ice_servers: signed,
        webrtc_ice_servers,
    })
}

/// Operator helper minting direct [`rings_turn::StatelessTurnTicket`] credentials from a server
/// [`rings_turn::TurnTicketKeyring`] across every bare `turn://` / `turns://` entry in `spec`.
pub fn mint_ice_servers_with_ticket_keyring(
    spec: &str,
    keyring: &rings_turn::TurnTicketKeyring,
    subject: rings_turn::TurnTicketSubject,
    expires_at_ms: u64,
) -> Result<SignedIceServersOutput> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Ok(SignedIceServersOutput {
            ice_servers: String::new(),
            webrtc_ice_servers: Vec::new(),
        });
    }
    for entry in trimmed.split(';') {
        let entry = entry.trim();
        if rings_turn::has_legacy_turn_pubkey_query_param(entry) {
            return Err(Error::InvalidConfig(format!(
                "legacy classical ?pubkey= TURN query parameter is unsupported in '{entry}'"
            )));
        }
        if rings_turn::has_turn_kem_query_param(entry)
            && extract_turn_server_kem_pubkey(entry).is_none()
        {
            return Err(Error::InvalidConfig(format!(
                "invalid TURN server ?kem= public key in '{entry}'"
            )));
        }
    }
    let (_ticket, creds) = keyring
        .mint_credentials(subject, expires_at_ms)
        .map_err(Error::CoreError)?;
    let signed = creds.apply_to_ice_servers(trimmed);
    let parsed = rings_transport::ice_server::parse_ice_servers_strict(&signed)
        .map_err(|e| Error::InvalidConfig(e.to_string()))?;
    let webrtc_ice_servers = parsed.into_iter().map(WebrtcIceServerJson::from).collect();
    Ok(SignedIceServersOutput {
        ice_servers: signed,
        webrtc_ice_servers,
    })
}

/// Replace the password component of a TURN ICE URL with `<redacted>` for safe debug output.
fn redact_ice_url_password(ice_url: &str) -> String {
    let Some((scheme, rest)) = ice_url.split_once("://") else {
        return "<redacted>".to_string();
    };
    let Some((userinfo, host_part)) = rest.rsplit_once('@') else {
        return ice_url.to_string();
    };
    let Some((user, _pass)) = userinfo.split_once(':') else {
        return ice_url.to_string();
    };
    format!("{scheme}://{user}:<redacted>@{host_part}")
}

/// Build the 1-stage Kleisli [`rings_node::onion::OnionInvokePipeline`] for `turn.ticket`.
pub fn turn_ticket_pipeline() -> Result<rings_node::onion::OnionInvokePipeline> {
    let backend = OnionBackendName::parse(TURN_TICKET_INVOKE_BACKEND)?;
    let stage = OnionInvokeStage::new(TURN_TICKET_INVOKE_SHAPE, backend, Vec::new())?;
    Ok(stage.into_pipeline())
}

/// Verify a `turn.ticket` response against `turn_descriptor` and derive ready-to-use TURN ICE credentials.
fn verify_and_build_acquired_ticket(
    pending_kem: &PendingTurnKemClient,
    turn_descriptor: &TurnServiceDescriptor,
    outcome: TurnTicketOutcome,
    now_ms: u128,
) -> Result<AcquiredTurnTicket> {
    let canonical_turn_url = validate_turn_service_endpoint(
        &turn_descriptor.body.turn_url,
        &turn_descriptor.body.server_kem_pubkey,
    )?;
    match outcome {
        TurnTicketOutcome::Issued {
            grant,
            server_kem_fingerprint,
        } => {
            let expected_fp = keccak256(&turn_descriptor.body.server_kem_pubkey.to_bytes());
            if server_kem_fingerprint != expected_fp {
                return Err(Error::InvalidConfig(
                    "turn.ticket response server_kem_fingerprint does not match signed TurnServiceDescriptor"
                        .to_string(),
                ));
            }
            if now_ms > u128::from(grant.expires_at_ms) {
                return Err(Error::CoreError(
                    rings_core::error::Error::DelegationExpired,
                ));
            }
            let creds = pending_kem
                .into_turn_credentials(&grant)
                .map_err(Error::CoreError)?;
            let ice_url = creds.apply_to_ice_server_url(&canonical_turn_url);
            Ok(AcquiredTurnTicket {
                ice_url,
                expires_at_ms: u128::from(grant.expires_at_ms),
                turn_did: turn_descriptor.body.did,
                turn_process_epoch: turn_descriptor.body.process_epoch,
                server_kem_pubkey: turn_descriptor.body.server_kem_pubkey.clone(),
            })
        }
        TurnTicketOutcome::Rejected(TurnTicketRejection::CapacityReached) => Err(
            Error::RemoteRpcError("TURN server ticket reservation capacity reached".to_string()),
        ),
        TurnTicketOutcome::Rejected(TurnTicketRejection::InvalidRequest) => Err(
            Error::InvalidConfig("TURN server rejected ticket request as invalid".to_string()),
        ),
        TurnTicketOutcome::Rejected(TurnTicketRejection::InternalError) => Err(
            Error::RemoteRpcError("TURN server failed to reserve ticket session".to_string()),
        ),
    }
}

/// Client-side state for an in-flight `turn.ticket` request prepared for `rings-node`'s generic
/// `"onionInvoke"` RPC (`librings_node` FFI or `rings-node` browser WASM).
pub struct PendingTurnTicketAttempt {
    /// Ephemeral client KEM state retaining `ss_turn` for `HKDF-SHA256` password derivation.
    pending_kem: PendingTurnKemClient,
    /// Candidate validated TURN service descriptors sharing the encapsulated `server_kem_pubkey`,
    /// keyed by `(did, process_epoch)`.
    services: BTreeMap<(Did, OnionProcessEpoch), TurnServiceDescriptor>,
}

impl std::fmt::Debug for PendingTurnTicketAttempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingTurnTicketAttempt")
            .field("pending_kem", &self.pending_kem)
            .field("candidate_count", &self.services.len())
            .finish()
    }
}

impl PendingTurnTicketAttempt {
    /// Verify an [`OnionInvokeRpcResponse`] returned by `rings-node`'s `"onionInvoke"` primitive
    /// against the signed [`TurnServiceDescriptor`] of `(stage_did, stage_process_epoch)` and
    /// derive the ready [`AcquiredTurnTicket`].
    pub fn complete(
        self,
        response: &OnionInvokeRpcResponse,
        now_ms: u128,
    ) -> Result<AcquiredTurnTicket> {
        let key = (response.stage_did, response.stage_process_epoch);
        let turn_descriptor = self.services.get(&key).ok_or_else(|| {
            Error::InvalidConfig(
                "selected onionInvoke stage (did, process_epoch) missing from validated TurnServiceDescriptors"
                    .to_string(),
            )
        })?;
        if turn_descriptor.body.delegatee_public_key != response.stage_delegatee_public_key {
            return Err(Error::InvalidConfig(
                "selected onionInvoke stage delegatee_public_key does not match TurnServiceDescriptor"
                    .to_string(),
            ));
        }
        let output_bytes = base64::decode(response.output_base64.as_str())
            .map_err(|e| Error::InvalidConfig(format!("invalid output_base64: {e}")))?;
        let outcome = decode_turn_ticket_outcome(&output_bytes)?;
        verify_and_build_acquired_ticket(&self.pending_kem, turn_descriptor, outcome, now_ms)
    }
}

/// Prepare a generic `rings-node` [`OnionInvokeRpcRequest`] (for C FFI `rings_node_request` or
/// browser WASM `provider.onionInvoke`) from validated [`TurnServiceDescriptor`]s.
pub fn prepare_turn_ticket_onion_invoke(
    services: impl IntoIterator<Item = TurnServiceDescriptor>,
    exclude_did: Option<Did>,
    ttl: Duration,
    target_did: Option<Did>,
) -> Result<(PendingTurnTicketAttempt, OnionInvokeRpcRequest)> {
    let ttl_ms = u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX);
    if ttl_ms == 0 {
        return Err(Error::InvalidConfig(
            "TURN ticket TTL must be greater than zero".to_string(),
        ));
    }
    let all_candidates: BTreeMap<(Did, OnionProcessEpoch), TurnServiceDescriptor> = services
        .into_iter()
        .filter(|desc| exclude_did.is_none_or(|local| desc.body.did != local))
        .filter(|desc| target_did.is_none_or(|wanted| desc.body.did == wanted))
        .filter(TurnServiceDescriptor::has_valid_endpoint)
        .map(|desc| ((desc.body.did, desc.body.process_epoch), desc))
        .collect();
    let Some(selected_kem_pk) = all_candidates
        .values()
        .max_by_key(|desc| (desc.body.expires_at_ms, desc.heartbeat_at_ms))
        .map(|desc| desc.body.server_kem_pubkey.clone())
    else {
        return Err(Error::OnionRouteError(OnionRouteError::NoLiveSymbol {
            shape: TURN_TICKET_INVOKE_SHAPE.to_string(),
            backend: TURN_TICKET_INVOKE_BACKEND.to_string(),
        }));
    };
    let service_map: BTreeMap<(Did, OnionProcessEpoch), TurnServiceDescriptor> = all_candidates
        .into_iter()
        .filter(|(_, desc)| desc.body.server_kem_pubkey == selected_kem_pk)
        .collect();

    let (pending_kem, kem_capsule) =
        PendingTurnKemClient::encapsulate_capsule(&selected_kem_pk).map_err(Error::CoreError)?;
    let request = TurnTicketRequest {
        kem_capsule,
        ttl_ms,
    };
    let input_bytes = encode_turn_ticket_request(&request)?;
    let eligible_stages: Vec<OnionEligibleStage> = service_map
        .values()
        .map(|desc| OnionEligibleStage {
            did: desc.body.did,
            process_epoch: Some(desc.body.process_epoch),
            delegatee_public_key: Some(desc.body.delegatee_public_key),
        })
        .collect();
    let backend = OnionBackendName::parse(TURN_TICKET_INVOKE_BACKEND)?;
    let rpc_request = OnionInvokeRpcRequest {
        shape: TURN_TICKET_INVOKE_SHAPE,
        backend,
        constants_base64: None,
        input_base64: base64::encode(&input_bytes),
        eligible_dids: None,
        eligible_stages: Some(eligible_stages),
        timeout_ms: None,
    };
    Ok((
        PendingTurnTicketAttempt {
            pending_kem,
            services: service_map,
        },
        rpc_request,
    ))
}

/// Acquire an unlinkable [`AcquiredTurnTicket`] (`turn://tkt-…:<pass>@host:port`) over an
/// already-selected [`OnionPipelineRoute`] and validated [`TurnServiceDescriptor`].
pub async fn acquire_turn_ticket_over_route(
    pipeline_handle: &OnionPipelineHandle,
    route: &OnionPipelineRoute,
    turn_descriptor: &TurnServiceDescriptor,
    ttl: Duration,
    now_ms: u128,
) -> Result<AcquiredTurnTicket> {
    acquire_turn_ticket_over_route_with_now(pipeline_handle, route, turn_descriptor, ttl, {
        let started_ms = rings_core::utils::get_epoch_ms();
        move || now_ms.saturating_add(rings_core::utils::get_epoch_ms().saturating_sub(started_ms))
    })
    .await
}

/// Acquire and verify a TURN ticket over `route`, sampling the arrival timestamp via `sample_now_ms`.
async fn acquire_turn_ticket_over_route_with_now(
    pipeline_handle: &OnionPipelineHandle,
    route: &OnionPipelineRoute,
    turn_descriptor: &TurnServiceDescriptor,
    ttl: Duration,
    sample_now_ms: impl FnOnce() -> u128,
) -> Result<AcquiredTurnTicket> {
    let _ = validate_turn_service_endpoint(
        &turn_descriptor.body.turn_url,
        &turn_descriptor.body.server_kem_pubkey,
    )?;
    let ttl_ms = u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX);
    if ttl_ms == 0 {
        return Err(Error::InvalidConfig(
            "TURN ticket TTL must be greater than zero".to_string(),
        ));
    }

    let (pending_kem, kem_capsule) =
        PendingTurnKemClient::encapsulate_capsule(&turn_descriptor.body.server_kem_pubkey)
            .map_err(Error::CoreError)?;
    let request = TurnTicketRequest {
        kem_capsule,
        ttl_ms,
    };
    let input_bytes = encode_turn_ticket_request(&request)?;
    let pipeline = turn_ticket_pipeline()?;
    let output_bytes = pipeline_handle
        .invoke_pipeline_over_route(route, &pipeline, &input_bytes)
        .await?;
    let outcome = decode_turn_ticket_outcome(&output_bytes)?;
    let arrived_at_ms = sample_now_ms();
    verify_and_build_acquired_ticket(&pending_kem, turn_descriptor, outcome, arrived_at_ms)
}

/// Discover a live TURN service from the DHT (optionally pinned to `target_did`), build a
/// guard-closed Sphinx `invoke` loop matched by `(did, process_epoch, delegatee_public_key)` to its
/// `turn.ticket` backend, and return a ready `turn://tkt-…:<pass>@host:port`
/// [`AcquiredTurnTicket`].
pub async fn acquire_turn_ticket(
    processor: &Processor,
    pipeline_handle: &OnionPipelineHandle,
    ttl: Duration,
    target_did: Option<Did>,
) -> Result<AcquiredTurnTicket> {
    let local_did = processor.did();
    let services: BTreeMap<(Did, OnionProcessEpoch), TurnServiceDescriptor> =
        lookup_turn_services(processor, false)
            .await?
            .into_iter()
            .filter(|desc| desc.body.did != local_did)
            .filter(|desc| target_did.is_none_or(|wanted| desc.body.did == wanted))
            .map(|desc| ((desc.body.did, desc.body.process_epoch), desc))
            .collect();
    if services.is_empty() {
        return Err(Error::OnionRouteError(OnionRouteError::NoLiveSymbol {
            shape: TURN_TICKET_INVOKE_SHAPE.to_string(),
            backend: TURN_TICKET_INVOKE_BACKEND.to_string(),
        }));
    }

    let pipeline = turn_ticket_pipeline()?;
    let route = processor
        .build_onion_pipeline_route_filtered(&pipeline, |desc| {
            services
                .get(&(desc.did, desc.process_epoch))
                .is_some_and(|turn_desc| {
                    turn_desc.body.delegatee_public_key == desc.delegatee_public_key
                })
        })
        .await?;
    let stage_desc = route.descriptors().first().ok_or_else(|| {
        Error::InvalidConfig("selected turn.ticket route had no stage descriptor".to_string())
    })?;
    let turn_descriptor = services
        .get(&(stage_desc.did, stage_desc.process_epoch))
        .ok_or_else(|| {
            Error::InvalidConfig(
                "selected turn.ticket stage (did, process_epoch) missing from validated TURN service set"
                    .to_string(),
            )
        })?;

    let clock = processor.clock();
    acquire_turn_ticket_over_route_with_now(
        pipeline_handle,
        &route,
        turn_descriptor,
        ttl,
        move || clock.now_ms(),
    )
    .await
}

/// Cross-platform helper acquiring an [`AcquiredTurnTicket`] directly through [`Node`]'s generic
/// `lookup_registry_raw` + `onion_invoke_raw` primitives (identical on native and browser WASM).
pub async fn request_turn_ticket(
    node: &Node,
    ttl: Duration,
    target_did: Option<Did>,
) -> Result<AcquiredTurnTicket> {
    let registry = node.lookup_registry_raw(TURN_SERVICES_TOPIC).await?;
    let services = decode_turn_services_from_registry_response(&registry, false)?;
    let (pending, invoke_req) =
        prepare_turn_ticket_onion_invoke(services, Some(node.did()), ttl, target_did)?;
    let invoke_resp = node.onion_invoke_raw(invoke_req).await?;
    pending.complete(&invoke_resp, node.clock().now_ms())
}

/// Query live (or optionally expired) signed [`TurnServiceDescriptor`]s from a running Rings node
/// daemon over its authenticated internal HTTP JSON-RPC endpoint (`lookupRegistry` on
/// [`TURN_SERVICES_TOPIC`]).
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
pub async fn lookup_turn_services_via_rpc(
    client: &rings_rpc::jsonrpc::Client,
    include_expired: bool,
) -> Result<Vec<TurnServiceDescriptor>> {
    let registry: LookupRegistryResponse = client
        .call_raw_method(
            "lookupRegistry",
            &serde_json::json!({ "topic": TURN_SERVICES_TOPIC }),
        )
        .await
        .map_err(|e| Error::RemoteRpcError(e.to_string()))?;
    decode_turn_services_from_registry_response(&registry, include_expired)
}

/// Anonymously acquire a single-use [`AcquiredTurnTicket`] (`turn://tkt-…:<pass>@host:port`) over
/// a guard-closed Sphinx `invoke` loop via a running Rings node daemon's authenticated internal
/// HTTP JSON-RPC endpoint (`nodeDid` + `lookupRegistry` + `onionInvoke`).
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
pub async fn request_turn_ticket_via_rpc(
    client: &rings_rpc::jsonrpc::Client,
    ttl: Duration,
    target_did: Option<Did>,
) -> Result<AcquiredTurnTicket> {
    request_turn_ticket_via_rpc_with_now(client, ttl, target_did, rings_core::utils::get_epoch_ms)
        .await
}

/// Variant of [`request_turn_ticket_via_rpc`] sampling post-invocation freshness time from
/// `sample_now_ms` (allowing deterministic simulated-clock testing).
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
pub async fn request_turn_ticket_via_rpc_with_now(
    client: &rings_rpc::jsonrpc::Client,
    ttl: Duration,
    target_did: Option<Did>,
    sample_now_ms: impl FnOnce() -> u128,
) -> Result<AcquiredTurnTicket> {
    let node_did_resp = client
        .node_did(&rings_rpc::protos::rings_node::NodeDidRequest {})
        .await
        .map_err(|e| Error::RemoteRpcError(e.to_string()))?;
    let local_did = Did::from_str(node_did_resp.did.trim())?;
    let services = lookup_turn_services_via_rpc(client, false).await?;
    let (pending, invoke_req) =
        prepare_turn_ticket_onion_invoke(services, Some(local_did), ttl, target_did)?;
    let invoke_resp: OnionInvokeRpcResponse = client
        .call_raw_method("onionInvoke", &invoke_req)
        .await
        .map_err(|e| Error::RemoteRpcError(e.to_string()))?;
    pending.complete(&invoke_resp, sample_now_ms())
}

/// Local RPC handler implementing `"lookupTurnServices"`.
struct LookupTurnServicesRpc {
    /// Weak reference to the provider's processor used to query the DHT.
    provider_processor: std::sync::Weak<Processor>,
}

#[cfg_attr(all(feature = "browser", target_family = "wasm"), async_trait(?Send))]
#[cfg_attr(not(all(feature = "browser", target_family = "wasm")), async_trait)]
impl LocalRpcMethod for LookupTurnServicesRpc {
    async fn call(&self, params: serde_json::Value) -> Result<serde_json::Value> {
        let processor = self
            .provider_processor
            .upgrade()
            .ok_or(Error::RegistrationStopped)?;
        let include_expired = params
            .get("include_expired")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let services = lookup_turn_services(&processor, include_expired).await?;
        Ok(serde_json::to_value(services)?)
    }
}

/// Local RPC handler implementing `"requestTurnTicket"`.
struct RequestTurnTicketRpc {
    /// Weak reference to the processor used for service discovery and clock access.
    processor: std::sync::Weak<Processor>,
    /// Onion pipeline handle used to invoke `turn.ticket` over a Sphinx loop.
    pipeline: OnionPipelineHandle,
}

#[cfg_attr(all(feature = "browser", target_family = "wasm"), async_trait(?Send))]
#[cfg_attr(not(all(feature = "browser", target_family = "wasm")), async_trait)]
impl LocalRpcMethod for RequestTurnTicketRpc {
    async fn call(&self, params: serde_json::Value) -> Result<serde_json::Value> {
        let processor = self.processor.upgrade().ok_or(Error::RegistrationStopped)?;
        let ttl_ms = params
            .get("ttl_ms")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(DEFAULT_TURN_TICKET_TTL_MS);
        let target_did = match params.get("target_did").and_then(serde_json::Value::as_str) {
            Some(raw) if !raw.trim().is_empty() => Some(Did::from_str(raw.trim())?),
            _ => None,
        };
        let acquired = acquire_turn_ticket(
            &processor,
            &self.pipeline,
            Duration::from_millis(ttl_ms),
            target_did,
        )
        .await?;
        Ok(serde_json::to_value(acquired)?)
    }
}

/// Register `"lookupTurnServices"` and `"requestTurnTicket"` directly on an `Arc<Node>` via
/// [`Node::register_local_rpc_method`].
pub fn install_turn_client_rpc_on_node(node: &Arc<Node>) -> Result<()> {
    let pipeline = node.onion_pipeline()?;
    let weak = Arc::downgrade(node);
    node.register_local_rpc_method("lookupTurnServices", LookupTurnServicesRpc {
        provider_processor: weak.clone(),
    })?;
    node.register_local_rpc_method("requestTurnTicket", RequestTurnTicketRpc {
        processor: weak,
        pipeline,
    })
}

/// Optional convenience helper registering `"lookupTurnServices"` and `"requestTurnTicket"` on an
/// in-process [`Provider`] via [`Node::register_local_rpc_method`].
///
/// External C FFI (`librings_node`) and `rings-node` WASM callers that link only `rings-node` can
/// instead invoke `rings-node`'s built-in `"lookupRegistry"` (`topic: "turn_services"`) and
/// `"onionInvoke"` primitives directly (paired with [`decode_turn_services_from_registry_response`]
/// and [`prepare_turn_ticket_onion_invoke`]).
pub fn install_turn_client_rpc(provider: &Provider) -> Result<()> {
    install_turn_client_rpc_on_node(provider.node())
}

/// Browser WASM binding to list live, validated [`TurnServiceDescriptor`]s from a [`Provider`].
#[cfg(all(feature = "browser", target_family = "wasm"))]
#[wasm_bindgen::prelude::wasm_bindgen(js_name = "lookupTurnServices")]
pub fn wasm_lookup_turn_services(
    provider: &Provider,
    include_expired: Option<bool>,
) -> js_sys::Promise {
    let provider = provider.clone();
    let include_expired = include_expired.unwrap_or(false);
    wasm_bindgen_futures::future_to_promise(async move {
        let services = lookup_turn_services_via_provider(&provider, include_expired)
            .await
            .map_err(|e| wasm_bindgen::JsError::new(&e.to_string()))?;
        Ok(serde_wasm_bindgen::to_value(&services)
            .map_err(|e| wasm_bindgen::JsError::new(&e.to_string()))?)
    })
}

/// Browser WASM binding to anonymously acquire a `turn://tkt-…:<pass>@host:port`
/// [`AcquiredTurnTicket`] over a guard-closed Sphinx `invoke` loop.
#[cfg(all(feature = "browser", target_family = "wasm"))]
#[wasm_bindgen::prelude::wasm_bindgen(js_name = "requestTurnTicket")]
pub fn wasm_request_turn_ticket(
    provider: &Provider,
    ttl_ms: Option<u64>,
    target_did: Option<String>,
) -> js_sys::Promise {
    let provider = provider.clone();
    wasm_bindgen_futures::future_to_promise(async move {
        let parsed_did = match target_did.as_deref() {
            Some(raw) if !raw.trim().is_empty() => Some(
                Did::from_str(raw.trim())
                    .map_err(|e| wasm_bindgen::JsError::new(&e.to_string()))?,
            ),
            _ => None,
        };
        let ttl = Duration::from_millis(ttl_ms.unwrap_or(DEFAULT_TURN_TICKET_TTL_MS));
        let acquired = request_turn_ticket(&provider, ttl, parsed_did)
            .await
            .map_err(|e| wasm_bindgen::JsError::new(&e.to_string()))?;
        Ok(serde_wasm_bindgen::to_value(&acquired)
            .map_err(|e| wasm_bindgen::JsError::new(&e.to_string()))?)
    })
}

/// Native `turn.ticket` [`rings_node::onion::OnionInvokeBackend`] backed by a local
/// [`rings_turn::TurnServer`] (#1292).
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
#[derive(Clone)]
pub struct TurnTicketInvokeBackend {
    /// Local TURN server instance that reserves and signs ticket sessions.
    server: Arc<rings_turn::TurnServer>,
}

#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
impl TurnTicketInvokeBackend {
    /// Wrap a running [`rings_turn::TurnServer`] as an [`rings_node::onion::OnionInvokeBackend`].
    pub const fn new(server: Arc<rings_turn::TurnServer>) -> Self {
        Self { server }
    }
}

#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
#[async_trait]
impl rings_node::onion::OnionInvokeBackend for TurnTicketInvokeBackend {
    async fn invoke(&self, call: rings_node::onion::OnionInvokeCall) -> Result<Vec<u8>> {
        if call.shape != TURN_TICKET_INVOKE_SHAPE
            || call.backend.as_str() != TURN_TICKET_INVOKE_BACKEND
        {
            return Err(Error::InvalidConfig(
                "unexpected shape or backend routed to TurnTicketInvokeBackend".to_string(),
            ));
        }
        let outcome = match decode_turn_ticket_request(&call.input) {
            Err(_) => TurnTicketOutcome::Rejected(TurnTicketRejection::InvalidRequest),
            Ok(req) if req.ttl_ms == 0 => {
                TurnTicketOutcome::Rejected(TurnTicketRejection::InvalidRequest)
            }
            Ok(req) => {
                match self
                    .server
                    .reserve_exit_session(&req.kem_capsule, Duration::from_millis(req.ttl_ms))
                    .await
                {
                    Ok(res) => TurnTicketOutcome::Issued {
                        grant: res.grant,
                        server_kem_fingerprint: keccak256(&res.server_kem_pubkey.to_bytes()),
                    },
                    Err(
                        rings_turn::TurnError::InvalidReservationTtl
                        | rings_turn::TurnError::Core(_),
                    ) => TurnTicketOutcome::Rejected(TurnTicketRejection::InvalidRequest),
                    Err(
                        rings_turn::TurnError::ReservationCapacityReached { .. }
                        | rings_turn::TurnError::AllocationCapacityReached { .. },
                    ) => TurnTicketOutcome::Rejected(TurnTicketRejection::CapacityReached),
                    Err(_) => TurnTicketOutcome::Rejected(TurnTicketRejection::InternalError),
                }
            }
        };
        encode_turn_ticket_outcome(&outcome)
    }
}

/// Register [`TurnTicketInvokeBackend`] on `pipeline_handle` under [`TURN_TICKET_INVOKE_SHAPE`]
/// and [`TURN_TICKET_INVOKE_BACKEND`].
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
pub fn register_turn_ticket_invoke_backend(
    pipeline_handle: &OnionPipelineHandle,
    policy: OnionInvokePolicy,
    server: Arc<rings_turn::TurnServer>,
) -> Result<()> {
    let backend = OnionBackendName::parse(TURN_TICKET_INVOKE_BACKEND)?;
    pipeline_handle.register_invoke(
        TURN_TICKET_INVOKE_SHAPE,
        backend,
        policy,
        TurnTicketInvokeBackend::new(server),
    )
}

/// Native YAML configuration (`turn_service:`) for hosting a [`rings_turn::TurnServer`],
/// announcing its [`TurnServiceDescriptor`] in the DHT, and serving `turn.ticket` over onion
/// `invoke` (#1292).
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TurnServiceConfig {
    /// Local UDP/TCP socket address the TURN server listens on.
    #[serde(default = "default_turn_listen_addr")]
    pub listen_addr: SocketAddr,
    /// Public IPv4/IPv6 address advertised in `XOR-RELAYED-ADDRESS`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_ip: Option<std::net::IpAddr>,
    /// Optional public IPv4/IPv6 address advertised for the TURN listener.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advertised_ip: Option<std::net::IpAddr>,
    /// Optional explicit public `turn://host:port` or `turns://host:port` URL published in
    /// [`TurnServiceDescriptor`]. Defaults to `turn://<advertised_addr>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_url: Option<String>,
    /// Optional local IP bound when allocating relay UDP sockets (defaults to `listen_addr.ip()`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_bind_ip: Option<std::net::IpAddr>,
    /// Optional inclusive lower bound for allocated relay UDP ports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_port: Option<u16>,
    /// Optional inclusive upper bound for allocated relay UDP ports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_port: Option<u16>,
    /// TURN authentication realm advertised in 401/438 challenges.
    #[serde(default = "default_turn_realm")]
    pub realm: String,
    /// Optional hex-encoded 96-byte `Secp256k1MlKem768SecretKey` seed for TURN control-plane
    /// ticket encapsulation (#1403). When omitted, a fresh hybrid KEM keypair is generated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_kem_key: Option<String>,
    /// Optional hex-encoded 32-byte `ChaCha20-Poly1305` symmetric key for sealing
    /// [`rings_turn::StatelessTurnTicket`]s (#1403). When omitted, a fresh random key is generated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket_key: Option<String>,
    /// Allow relaying to loopback, link-local, or private peer addresses (`false` by default).
    #[serde(default)]
    pub allow_private_peers: bool,
    /// Maximum concurrent TURN nonce challenges tracked in memory.
    #[serde(default = "default_turn_max_nonces")]
    pub max_nonces: usize,
    /// Maximum concurrent TURN relay allocations.
    #[serde(default = "default_turn_max_allocations")]
    pub max_allocations: usize,
    /// Maximum concurrent unclaimed `SessionTicket` reservations.
    #[serde(default = "default_turn_max_reservations")]
    pub max_reservations: usize,
    /// Maximum lifetime in seconds of an unclaimed `SessionTicket` reservation (`60s` default).
    #[serde(default = "default_turn_max_reservation_ttl_secs")]
    pub max_reservation_ttl_secs: u64,
    /// Maximum active peer IP permissions per TURN allocation.
    #[serde(default = "default_turn_max_permissions_per_allocation")]
    pub max_permissions_per_allocation: usize,
    /// ChannelBind timeout in seconds (`0` uses the RFC 5766 default of `600s`).
    #[serde(default)]
    pub channel_bind_timeout_secs: u64,
    /// Optional allowlist of delegator DIDs for non-ticket TURN authentication: `None` allows any
    /// valid live delegation or account signature, whereas `Some(vec![])` enters ticket-only mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_dids: Option<Vec<Did>>,
    /// Descriptor heartbeat interval in seconds.
    #[serde(default = "default_turn_heartbeat_interval_secs")]
    pub heartbeat_interval_secs: u64,
    /// Descriptor freshness window (TTL) in seconds.
    #[serde(default = "default_turn_ttl_secs")]
    pub ttl_secs: u64,
    /// Whether to register and advertise the `turn.ticket` onion `invoke` backend (`true` by default).
    #[serde(default = "default_turn_issue_tickets")]
    pub issue_tickets: bool,
    /// Quota policy for the `turn.ticket` onion `invoke` backend.
    #[serde(default = "default_turn_ticket_invoke_policy")]
    pub ticket_invoke_policy: OnionInvokePolicy,
    /// Opt-in Phase B multi-hop mode: route each TURN allocation's UDP datagrams through a
    /// dedicated guard-closed `onion::udp` session (`false` by default).
    #[serde(default)]
    pub multi_hop_onion_udp: bool,
}

#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
impl std::fmt::Debug for TurnServiceConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnServiceConfig")
            .field("listen_addr", &self.listen_addr)
            .field("public_ip", &self.public_ip)
            .field("advertised_ip", &self.advertised_ip)
            .field("turn_url", &self.turn_url)
            .field("relay_bind_ip", &self.relay_bind_ip)
            .field("min_port", &self.min_port)
            .field("max_port", &self.max_port)
            .field("realm", &self.realm)
            .field(
                "server_kem_key",
                &self.server_kem_key.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "ticket_key",
                &self.ticket_key.as_ref().map(|_| "<redacted>"),
            )
            .field("allow_private_peers", &self.allow_private_peers)
            .field("max_nonces", &self.max_nonces)
            .field("max_allocations", &self.max_allocations)
            .field("max_reservations", &self.max_reservations)
            .field("max_reservation_ttl_secs", &self.max_reservation_ttl_secs)
            .field(
                "max_permissions_per_allocation",
                &self.max_permissions_per_allocation,
            )
            .field("channel_bind_timeout_secs", &self.channel_bind_timeout_secs)
            .field("allow_dids", &self.allow_dids)
            .field("heartbeat_interval_secs", &self.heartbeat_interval_secs)
            .field("ttl_secs", &self.ttl_secs)
            .field("issue_tickets", &self.issue_tickets)
            .field("ticket_invoke_policy", &self.ticket_invoke_policy)
            .field("multi_hop_onion_udp", &self.multi_hop_onion_udp)
            .finish()
    }
}

/// Default TURN listener socket address (`0.0.0.0:3478`).
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
const fn default_turn_listen_addr() -> SocketAddr {
    SocketAddr::new(
        std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
        rings_turn::DEFAULT_TURN_PORT,
    )
}

/// Default TURN authentication realm.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
fn default_turn_realm() -> String {
    rings_turn::DEFAULT_TURN_REALM.to_string()
}

/// Default maximum number of active STUN/TURN authentication nonces.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
const fn default_turn_max_nonces() -> usize {
    rings_turn::DEFAULT_MAX_NONCES
}

/// Default maximum number of concurrent TURN allocations.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
const fn default_turn_max_allocations() -> usize {
    rings_turn::DEFAULT_MAX_ALLOCATIONS
}

/// Default maximum number of pending TURN ticket reservations.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
const fn default_turn_max_reservations() -> usize {
    rings_turn::DEFAULT_MAX_RESERVATIONS
}

/// Default maximum reservation TTL in seconds for issued TURN tickets.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
const fn default_turn_max_reservation_ttl_secs() -> u64 {
    rings_turn::DEFAULT_MAX_RESERVATION_TTL.as_secs()
}

/// Default maximum number of peer permissions per TURN allocation.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
const fn default_turn_max_permissions_per_allocation() -> usize {
    rings_turn::DEFAULT_MAX_PERMISSIONS_PER_ALLOCATION
}

/// Default DHT registration heartbeat interval in seconds.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
const fn default_turn_heartbeat_interval_secs() -> u64 {
    30
}

/// Default DHT descriptor TTL in seconds.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
const fn default_turn_ttl_secs() -> u64 {
    90
}

/// Default setting for whether the TURN service issues anonymous tickets over `turn.ticket`.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
const fn default_turn_issue_tickets() -> bool {
    true
}

#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
impl Default for TurnServiceConfig {
    fn default() -> Self {
        Self {
            listen_addr: default_turn_listen_addr(),
            public_ip: None,
            advertised_ip: None,
            turn_url: None,
            relay_bind_ip: None,
            min_port: None,
            max_port: None,
            realm: default_turn_realm(),
            server_kem_key: None,
            ticket_key: None,
            allow_private_peers: false,
            max_nonces: default_turn_max_nonces(),
            max_allocations: default_turn_max_allocations(),
            max_reservations: default_turn_max_reservations(),
            max_reservation_ttl_secs: default_turn_max_reservation_ttl_secs(),
            max_permissions_per_allocation: default_turn_max_permissions_per_allocation(),
            channel_bind_timeout_secs: 0,
            allow_dids: None,
            heartbeat_interval_secs: default_turn_heartbeat_interval_secs(),
            ttl_secs: default_turn_ttl_secs(),
            issue_tickets: default_turn_issue_tickets(),
            ticket_invoke_policy: default_turn_ticket_invoke_policy(),
            multi_hop_onion_udp: false,
        }
    }
}

#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
impl TurnServiceConfig {
    /// Return the [`OnionInvokeOffer`] advertised when `self.issue_tickets` is enabled,
    /// validating that `advertise_onion_relay` is enabled on the node.
    pub fn onion_invoke_offer(
        &self,
        advertise_onion_relay: bool,
    ) -> Result<Option<OnionInvokeOffer>> {
        if !self.issue_tickets {
            return Ok(None);
        }
        if !advertise_onion_relay {
            return Err(Error::InvalidConfig(
                "turn_service.issue_tickets requires advertise_onion_relay: true".to_string(),
            ));
        }
        if self.max_reservations == 0 {
            return Err(Error::InvalidConfig(
                "turn_service.max_reservations must be > 0 when issue_tickets is enabled"
                    .to_string(),
            ));
        }
        if self.max_reservation_ttl_secs == 0 {
            return Err(Error::InvalidConfig(
                "turn_service.max_reservation_ttl_secs must be > 0 when issue_tickets is enabled"
                    .to_string(),
            ));
        }
        turn_ticket_invoke_offer(self.ticket_invoke_policy).map(Some)
    }

    /// Build a [`rings_turn::TurnServerConfig`] driven by `clock`.
    pub fn to_turn_server_config(
        &self,
        clock: rings_core::utils::SharedClock,
    ) -> Result<rings_turn::TurnServerConfig> {
        use std::net::IpAddr;
        use std::net::Ipv4Addr;
        use std::net::Ipv6Addr;

        let server_kem_key = match self.server_kem_key.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim().trim_start_matches("0x").trim_start_matches("0X");
                let seed_bytes = zeroize::Zeroizing::new(hex::decode(trimmed).map_err(|e| {
                    Error::InvalidConfig(format!("invalid turn_service.server_kem_key hex: {e}"))
                })?);
                Secp256k1MlKem768SecretKey::from_seed_slice(&seed_bytes).map_err(|e| {
                    Error::InvalidConfig(format!("invalid turn_service.server_kem_key seed: {e}"))
                })?
            }
            None => Secp256k1MlKem768SecretKey::random().map_err(Error::CoreError)?,
        };
        let ticket_keyring = match self.ticket_key.as_deref() {
            Some(raw) => rings_turn::TurnTicketKeyring::from_hex_key(0, raw).map_err(|e| {
                Error::InvalidConfig(format!("invalid turn_service.ticket_key: {e}"))
            })?,
            None => rings_turn::TurnTicketKeyring::random(),
        };

        let bind_ip = self.relay_bind_ip.unwrap_or_else(|| self.listen_addr.ip());
        let relay_ip = self.public_ip.unwrap_or(match bind_ip {
            ip if !ip.is_unspecified() => ip,
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        });
        if let Some(advertised_ip) = self.advertised_ip {
            if advertised_ip.is_ipv4() != self.listen_addr.ip().is_ipv4() {
                return Err(Error::InvalidConfig(format!(
                    "turn_service.advertised_ip ({advertised_ip}) must match address family of listen_addr ({})",
                    self.listen_addr.ip()
                )));
            }
        }
        let advertised_ip = self.advertised_ip.or_else(|| {
            self.public_ip
                .filter(|ip| ip.is_ipv4() == self.listen_addr.ip().is_ipv4())
        });

        let relay = match (self.min_port, self.max_port) {
            (None, None) => rings_turn::RelayAddressConfig::Static { relay_ip, bind_ip },
            (Some(min_port), Some(max_port)) => rings_turn::RelayAddressConfig::Range {
                relay_ip,
                bind_ip,
                min_port,
                max_port,
                max_retries: rings_turn::DEFAULT_PORT_RANGE_MAX_RETRIES,
            },
            (Some(_), None) | (None, Some(_)) => {
                return Err(Error::InvalidConfig(
                    "turn_service.min_port and turn_service.max_port must be set together"
                        .to_string(),
                ));
            }
        };
        relay
            .validate()
            .map_err(|e| Error::InvalidConfig(format!("turn_service: {e}")))?;

        let peer_policy = if self.allow_private_peers {
            rings_turn::RelayPeerPolicy::AllowLocalAndPrivate
        } else {
            rings_turn::RelayPeerPolicy::PublicOnly
        };
        let admission = match &self.allow_dids {
            None => rings_turn::TurnAdmissionPolicy::AllowAnyDelegation,
            Some(dids) => rings_turn::TurnAdmissionPolicy::allowlist(dids.iter().copied()),
        };

        Ok(rings_turn::TurnServerConfig {
            listen_addr: self.listen_addr,
            advertised_ip,
            realm: self.realm.clone(),
            server_kem_key,
            ticket_keyring,
            relay,
            peer_policy,
            max_nonces: self.max_nonces.max(1),
            max_allocations: self.max_allocations.max(1),
            max_reservations: self.max_reservations,
            max_reservation_ttl: Duration::from_secs(self.max_reservation_ttl_secs),
            max_permissions_per_allocation: self.max_permissions_per_allocation.max(1),
            channel_bind_timeout: Duration::from_secs(self.channel_bind_timeout_secs),
            admission,
            clock,
            custom_relay_factory: None,
        })
    }

    /// Build the validated [`TurnServiceOffer`] for a started [`rings_turn::TurnServer`].
    pub fn service_offer(&self, server: &rings_turn::TurnServer) -> Result<TurnServiceOffer> {
        let url = self
            .turn_url
            .clone()
            .unwrap_or_else(|| format!("turn://{}", server.advertised_addr()));
        TurnServiceOffer::with_schedule(
            url,
            server.server_kem_pubkey().clone(),
            Duration::from_secs(self.heartbeat_interval_secs),
            Duration::from_secs(self.ttl_secs),
        )
    }
}

/// Top-level YAML configuration combining a `rings-node` native [`rings_node::native::config::Config`]
/// with a [`TurnServiceConfig`] for the standalone `rings-turn-service` daemon.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TurnServiceDaemonConfig {
    /// Underlying `rings-node` native configuration (`network_id`, key, seeds, onion relay, etc.).
    pub node: rings_node::native::config::Config,
    /// TURN relay server and overlay announcement configuration.
    pub turn_service: TurnServiceConfig,
}

#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
impl TurnServiceDaemonConfig {
    /// Validate and derive a [`ProcessorBuilder`] (plus its [`rings_core::utils::SharedClock`])
    /// with the `turn.ticket` [`OnionInvokeOffer`] merged into `onion_role` when
    /// `turn_service.issue_tickets` is enabled.
    pub fn to_processor_builder(
        &self,
    ) -> Result<(ProcessorBuilder, rings_core::utils::SharedClock)> {
        let invoke_offer = self
            .turn_service
            .onion_invoke_offer(self.node.advertise_onion_relay)?;
        let pc: rings_node::processor::ProcessorConfig = self.node.clone().try_into()?;
        let clock = pc.clock().clone();
        let mut builder = ProcessorBuilder::from_config(&pc)?;
        if let Some(turn_invoke) = invoke_offer {
            builder = apply_turn_invoke_offer_to_builder(builder, turn_invoke)?;
        }
        Ok((builder, clock))
    }
}

/// Merge `turn_invoke` into the builder's configured onion role, requiring relay advertisement.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
fn apply_turn_invoke_offer_to_builder(
    builder: ProcessorBuilder,
    turn_invoke: OnionInvokeOffer,
) -> Result<ProcessorBuilder> {
    let role = match builder.configured_onion_role().clone() {
        rings_node::onion::OnionRole::Client => {
            return Err(Error::InvalidConfig(
                "turn_service.issue_tickets requires advertise_onion_relay: true".to_string(),
            ));
        }
        rings_node::onion::OnionRole::Relay => rings_node::onion::OnionRole::Invoke(turn_invoke),
        rings_node::onion::OnionRole::Exit(exit_offer) => rings_node::onion::OnionRole::Both {
            exit: exit_offer,
            invoke: turn_invoke,
        },
        rings_node::onion::OnionRole::Invoke(existing) => {
            rings_node::onion::OnionRole::Invoke(merge_invoke_offers(&existing, &turn_invoke)?)
        }
        rings_node::onion::OnionRole::Both { exit, invoke } => rings_node::onion::OnionRole::Both {
            exit,
            invoke: merge_invoke_offers(&invoke, &turn_invoke)?,
        },
    };
    Ok(builder.onion_role(role))
}

/// Combine two [`OnionInvokeOffer`] tables into a single validated offer.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
fn merge_invoke_offers(
    first: &OnionInvokeOffer,
    second: &OnionInvokeOffer,
) -> Result<OnionInvokeOffer> {
    let mut entries = Vec::new();
    for ((shape, backend), &policy) in first.entries().chain(second.entries()) {
        entries.push((*shape, backend.clone(), policy));
    }
    OnionInvokeOffer::new(entries)
}

/// Native daemon lifecycle hooks wiring TURN server registration, ticket issuance, and onion UDP relaying.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
struct TurnDaemonHooks {
    /// Running TURN relay server managed alongside the daemon.
    turn_server: Arc<rings_turn::TurnServer>,
    /// Validated TURN service offer published to the DHT.
    offer: TurnServiceOffer,
    /// Optional `turn.ticket` invoke offer merged into the node's onion role.
    turn_invoke: Option<OnionInvokeOffer>,
    /// Policy governing ticket issuance invocations.
    ticket_invoke_policy: OnionInvokePolicy,
    /// Optional multi-hop onion UDP relay factory bound once the processor starts.
    onion_udp_factory: Option<Arc<OnionUdpRelayFactory>>,
}

#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
#[async_trait]
impl rings_node::native::daemon::NativeDaemonHooks for TurnDaemonHooks {
    fn configure_builder(&mut self, mut builder: NodeBuilder) -> anyhow::Result<NodeBuilder> {
        if let Some(ref turn_invoke) = self.turn_invoke {
            builder = apply_turn_invoke_offer_to_builder(builder, turn_invoke.clone())?;
        }
        Ok(announce_turn_service(builder, self.offer.clone()))
    }

    async fn configure_node(&mut self, node: &Arc<Node>) -> anyhow::Result<()> {
        if let Some(ref factory) = self.onion_udp_factory {
            factory.attach_node(node)?;
        }
        if self.turn_invoke.is_some() {
            let pipeline = node.onion_pipeline()?;
            register_turn_ticket_invoke_backend(
                &pipeline,
                self.ticket_invoke_policy,
                Arc::clone(&self.turn_server),
            )?;
        }
        install_turn_client_rpc_on_node(node)?;
        self.turn_server.resume();
        tracing::info!(
            did = %node.did(),
            turn_listen = %self.turn_server.local_addr(),
            turn_advertised = %self.turn_server.advertised_addr(),
            issue_tickets = self.turn_invoke.is_some(),
            multi_hop_onion_udp = self.onion_udp_factory.is_some(),
            "rings-turn-service attached to native foreground daemon"
        );
        Ok(())
    }

    async fn shutdown(&mut self) -> anyhow::Result<()> {
        let result = self
            .turn_server
            .close()
            .await
            .map_err(|e| anyhow::anyhow!("closing TurnServer failed: {e}"));
        if let Some(factory) = self.onion_udp_factory.take() {
            factory.detach_provider();
        }
        result
    }
}

/// Start [`rings_turn::TurnServer`] and run a full foreground Rings node daemon (persistent
/// [`rings_node::native::stores::NodeStores`] including authoritative replay storage,
/// [`rings_node::native::bootstrap::BootstrapSupervisor`], internal/external HTTP JSON-RPC
/// signaling endpoints, delegation renewal/horizon supervision, [`TurnServiceDescriptor`]
/// announcement, and `turn.ticket` onion `invoke` serving) until `SIGINT`/`SIGTERM`.
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
pub async fn run_turn_service_daemon(
    options: rings_node::native::daemon::NativeNodeRunOptions,
    turn_service: TurnServiceConfig,
) -> anyhow::Result<()> {
    use anyhow::Context;

    let turn_invoke = turn_service
        .onion_invoke_offer(options.config.advertise_onion_relay)
        .context("validating turn_service onion invoke configuration")?;
    let pc = rings_node::processor::ProcessorConfig::try_from(options.config.clone())
        .context("validating node configuration")?;
    let mut server_cfg = turn_service
        .to_turn_server_config(pc.clock().clone())
        .context("building TurnServerConfig")?;
    let onion_udp_factory = if turn_service.multi_hop_onion_udp {
        let factory = OnionUdpRelayFactory::deferred(
            rings_node::onion::OnionLoopClass::DEFAULT,
            server_cfg.peer_policy,
        );
        server_cfg.custom_relay_factory =
            Some(Arc::clone(&factory) as Arc<dyn rings_turn::TurnDatagramRelayFactory>);
        Some(factory)
    } else {
        None
    };
    let turn_server = Arc::new(if onion_udp_factory.is_some() {
        rings_turn::TurnServer::start_paused(server_cfg)
            .await
            .context("starting paused TurnServer")?
    } else {
        rings_turn::TurnServer::start(server_cfg)
            .await
            .context("starting TurnServer")?
    });
    let offer = match turn_service.service_offer(&turn_server) {
        Ok(offer) => offer,
        Err(err) => {
            let _ = turn_server.close().await;
            return Err(err.into());
        }
    };

    let server_cleanup = Arc::clone(&turn_server);
    let hooks = TurnDaemonHooks {
        turn_server,
        offer,
        turn_invoke,
        ticket_invoke_policy: turn_service.ticket_invoke_policy,
        onion_udp_factory,
    };
    let run_res = rings_node::native::daemon::run_foreground_node(options, hooks).await;
    let close_res = server_cleanup.close().await;
    match (run_res, close_res) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(err), _) => Err(err),
        (Ok(()), Err(err)) => Err(anyhow::anyhow!("closing TurnServer failed: {err}")),
    }
}

#[cfg(all(
    test,
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
mod tests {
    use std::net::IpAddr;
    use std::net::Ipv4Addr;
    use std::sync::Arc;

    use rings_core::ecc::SecretKey;
    use rings_core::swarm::OfferReply;
    use rings_core::utils::ManualClock;
    use rings_node::onion::OnionRole;
    use rings_node::processor::ProcessorConfig;
    use rings_test_support::with_hang_guard;
    use rings_turn::RelayAddressConfig;
    use rings_turn::TurnAdmissionPolicy;
    use rings_turn::TurnServer;
    use rings_turn::TurnServerConfig;
    use rings_turn::TurnTicketAuthority;
    use rings_turn::TurnTicketKeyring;
    use rings_turn::TurnTicketMinter;
    use rings_turn::TurnTicketSubject;

    use super::*;

    fn registry_entry<D: RegistryElement>(
        topic: &str,
        descriptors: Vec<D>,
    ) -> Result<entry::Entry> {
        let data = descriptors
            .into_iter()
            .map(|descriptor| descriptor.to_element().map_err(Error::CoreError))
            .collect::<Result<Vec<_>>>()?;
        Ok(entry::Entry::new(
            entry::Entry::gen_did(topic)?,
            data,
            entry::EntryKind::Data,
        ))
    }

    async fn signal_edge(first: &Processor, second: &Processor) -> Result<()> {
        let res = async {
            let (attempt, offer) = first.swarm.offer_connection(second.did()).await?;
            match second.swarm.answer_offer(offer).await? {
                OfferReply::Answer(answer) => first.swarm.accept_answer_for(attempt, answer).await,
                OfferReply::CounterOffer(counter_offer) => {
                    let answer = first
                        .swarm
                        .answer_offer(counter_offer)
                        .await?
                        .answer()
                        .ok_or(rings_core::error::Error::AlreadyConnected)?;
                    second.swarm.accept_answer(answer).await
                }
            }
        }
        .await;
        match res {
            Ok(())
            | Err(
                rings_core::error::Error::AlreadyConnected
                | rings_core::error::Error::ConnectionAttemptSuperseded { .. },
            ) => {}
            Err(other) => return Err(Error::CoreError(other)),
        }
        with_hang_guard(
            "await mutual peer admission",
            Duration::from_secs(30),
            async {
                while !first.swarm.peer_dids().contains(&second.did())
                    || !second.swarm.peer_dids().contains(&first.did())
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            },
        )
        .await;
        Ok(())
    }

    #[test]
    fn validate_turn_service_endpoint_rejects_loopback_private_link_local_ula_and_unspecified() {
        let pk = Secp256k1MlKem768SecretKey::random()
            .unwrap()
            .public_key()
            .unwrap();
        for rejected in [
            "turn://127.0.0.1:3478",
            "turn://127.1:3478",
            "turn://0x7f000001:3478",
            "turn://10.0.0.1:3478",
            "turn://172.16.0.1:3478",
            "turn://192.168.1.1:3478",
            "turn://169.254.169.254:3478",
            "turn://0.0.0.0:3478",
            "turn://100.64.0.1:3478",
            "turn://[::1]:3478",
            "turn://[::]:3478",
            "turn://[::ffff:127.0.0.1]:3478",
            "turn://[fe80::1]:3478",
            "turn://[fc00::1]:3478",
            "turn://[fd12:3456::1]:3478",
            "turn://localhost:3478",
            "turn://turn.localhost:3478",
            "turn://turn.local:3478",
            "turn://turn.internal:3478",
            "turn://intranet:3478",
            "turn://1.1.1.1:0",
            "turn://user:pass@turn.rings.rs:3478",
            "turn://turn.rings.rs:3478/path",
        ] {
            assert!(
                validate_turn_service_endpoint(rejected, &pk).is_err(),
                "expected {rejected:?} to be rejected"
            );
            assert!(
                TurnServiceOffer::new(rejected, pk.clone()).is_err(),
                "TurnServiceOffer::new must reject {rejected:?}"
            );
        }

        for accepted in [
            "turn://turn.rings.rs:3478",
            "turns://turn.rings.rs:5349?transport=tcp",
            "turn://1.1.1.1:3478?transport=udp",
            "turn://[2606:4700:4700::1111]:3478",
        ] {
            assert!(
                validate_turn_service_endpoint(accepted, &pk).is_ok(),
                "expected {accepted:?} to be accepted"
            );
        }
    }

    #[test]
    fn daemon_config_validates_relay_requirement_and_redacts_server_key() {
        let key = DelegateeKey::new_with_seckey(&SecretKey::random()).unwrap();
        let key_file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(key_file.path(), key.dump().unwrap()).unwrap();
        let mut node_cfg = rings_node::native::config::Config::new(key_file.path());
        node_cfg.advertise_onion_relay = false;
        let kem_hex = "11".repeat(96);
        let secret_hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let turn_cfg = TurnServiceConfig {
            public_ip: Some(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))),
            server_kem_key: Some(kem_hex.clone()),
            ticket_key: Some(secret_hex.to_string()),
            ..TurnServiceConfig::default()
        };
        let debug_repr = format!("{turn_cfg:?}");
        assert!(
            !debug_repr.contains(&kem_hex),
            "TurnServiceConfig Debug must redact server_kem_key"
        );
        assert!(
            !debug_repr.contains(secret_hex),
            "TurnServiceConfig Debug must redact ticket_key"
        );

        let bad = TurnServiceDaemonConfig {
            node: node_cfg.clone(),
            turn_service: turn_cfg.clone(),
        };
        assert!(
            bad.to_processor_builder().is_err(),
            "issue_tickets must fail when node.advertise_onion_relay is false"
        );

        node_cfg.advertise_onion_relay = true;
        let ok = TurnServiceDaemonConfig {
            node: node_cfg,
            turn_service: turn_cfg,
        };
        let (builder, _) = ok.to_processor_builder().unwrap();
        assert!(builder.configured_onion_role().invoke().is_some());
    }

    #[test]
    fn turn_service_config_distinguishes_omitted_vs_empty_allow_dids() {
        let now_ms = 1_700_000_000_000_u128;
        let clock: rings_core::utils::SharedClock = Arc::new(ManualClock::new(now_ms));

        let omitted_cfg: TurnServiceConfig = serde_saphyr::from_str("{}").unwrap();
        assert_eq!(omitted_cfg.allow_dids, None);
        assert_eq!(
            omitted_cfg
                .to_turn_server_config(clock.clone())
                .unwrap()
                .admission,
            TurnAdmissionPolicy::AllowAnyDelegation
        );

        let ticket_only_cfg: TurnServiceConfig = serde_saphyr::from_str("allow_dids: []").unwrap();
        assert_eq!(ticket_only_cfg.allow_dids, Some(Vec::new()));
        let server_cfg = ticket_only_cfg
            .to_turn_server_config(clock.clone())
            .unwrap();
        assert_eq!(
            server_cfg.admission,
            TurnAdmissionPolicy::allowlist(std::iter::empty::<Did>())
        );

        let handler = rings_turn::DelegationAuthHandler::with_keys_and_clock(
            server_cfg.admission,
            server_cfg.server_kem_key,
            server_cfg.ticket_keyring,
            clock,
        )
        .unwrap();
        let account = SecretKey::random();
        let delegatee = DelegateeKey::new_with_seckey_at(&account, 60_000, now_ms).unwrap();
        assert!(
            matches!(
                handler.issue_lease_credentials(&delegatee, None),
                Err(rings_turn::TurnError::DelegatorNotAdmitted(_))
            ),
            "ticket-only allow_dids: Some([]) must reject principal lease issuance"
        );

        let (pending_anon, anon_req) = PendingTurnKemClient::prepare_anonymous_reservation(
            handler.server_kem_pubkey(),
            30_000,
        )
        .unwrap();
        let (issued_anon, subject) = handler.issue_ticket(&anon_req, Some(30_000)).unwrap();
        assert_eq!(subject, TurnTicketSubject::AnonymousReservation);
        let ticket_creds = pending_anon.into_turn_credentials(&issued_anon).unwrap();
        assert!(
            handler
                .authenticate(&ticket_creds.username, "rings", None)
                .is_ok(),
            "ticket-only mode must still admit valid server-issued anonymous reservation tickets"
        );
    }

    #[tokio::test]
    async fn turn_service_registration_publishes_discovers_and_supersedes_invalid_newer_leases(
    ) -> Result<()> {
        let t0: u128 = rings_core::utils::get_epoch_ms();
        let clock = Arc::new(ManualClock::new(t0));
        let account_key = SecretKey::random();
        let delegatee_key = DelegateeKey::new_with_seckey_at(&account_key, 600_000, t0).unwrap();
        let authority = TurnTicketAuthority::random();
        let turn_server_kem_pubkey = authority.server_kem_pubkey().clone();

        let offer =
            TurnServiceOffer::new("turn://turn.rings.rs:3478", turn_server_kem_pubkey.clone())?;
        let config =
            ProcessorConfig::new(1, "".to_string(), delegatee_key.clone(), 15).with_clock(clock);
        let processor = announce_turn_service(
            ProcessorBuilder::from_config(&config)?.advertise_presence(false),
            offer,
        )
        .build()?;

        // Seed BOTH:
        // 1. An older valid descriptor (`expires_at_ms = t0 + 60_000`) for `evil_account` / `epoch_a`.
        // 2. A newer descriptor (`expires_at_ms = t0 + 90_000`) for the SAME `(did, epoch_a)` that
        //    switches `turn_url` to an invalid loopback endpoint (`turn://127.0.0.1:3478`).
        // Deduplicating BEFORE `has_valid_endpoint` must let #2 supersede #1 and then filter #2 out,
        // rather than resurrecting the superseded older lease #1!
        let evil_account = SecretKey::random();
        let evil_delegatee = DelegateeKey::new_with_seckey_at(&evil_account, 600_000, t0).unwrap();
        let epoch_a = OnionProcessEpoch::new([0x42; 16]);
        let evil_kem_pk = Secp256k1MlKem768SecretKey::random()
            .unwrap()
            .public_key()
            .unwrap();
        let older_valid = TurnServiceDescriptor::new_signed(
            TurnServiceDescriptorBody {
                did: evil_delegatee.delegator_did(),
                public_key: evil_delegatee
                    .delegation()
                    .delegator_verification_pubkey()
                    .unwrap(),
                delegatee_public_key: evil_delegatee.delegatee_public_key(),
                process_epoch: epoch_a,
                network_id: 1,
                turn_url: "turn://evil-old.rings.rs:3478".to_string(),
                server_kem_pubkey: evil_kem_pk.clone(),
                fresh_for_ms: 60_000,
                expires_at_ms: u64::try_from(t0 + 60_000).unwrap(),
            },
            MessageSigner::new(evil_delegatee.clone(), 1),
        )
        .unwrap();
        let newer_invalid = TurnServiceDescriptor::new_signed(
            TurnServiceDescriptorBody {
                did: evil_delegatee.delegator_did(),
                public_key: evil_delegatee
                    .delegation()
                    .delegator_verification_pubkey()
                    .unwrap(),
                delegatee_public_key: evil_delegatee.delegatee_public_key(),
                process_epoch: epoch_a,
                network_id: 1,
                turn_url: "turn://127.0.0.1:3478".to_string(),
                server_kem_pubkey: evil_kem_pk,
                fresh_for_ms: 90_000,
                expires_at_ms: u64::try_from(t0 + 90_000).unwrap(),
            },
            MessageSigner::new(evil_delegatee, 1),
        )
        .unwrap();
        processor
            .storage_store(registry_entry(TURN_SERVICES_TOPIC, vec![
                older_valid,
                newer_invalid,
            ])?)
            .await?;

        processor.register_all_once().await?;

        let raw_entry = processor
            .fetch_topic_entry(TURN_SERVICES_TOPIC)
            .await?
            .expect("turn_services entry must exist");
        assert_eq!(
            TurnServiceRegistration::descriptors_from_entry(&raw_entry).len(),
            3,
            "all three descriptors must coexist in the raw DHT entry"
        );

        let discovered = lookup_turn_services(&processor, false).await?;
        assert_eq!(
            discovered.len(),
            1,
            "newer invalid lease must supersede and suppress older valid lease for the same process"
        );
        let desc = &discovered[0];
        assert_eq!(desc.body.did, processor.did());
        assert_eq!(
            desc.body.delegatee_public_key,
            delegatee_key.delegatee_public_key()
        );
        assert_eq!(desc.body.turn_url, "turn://turn.rings.rs:3478");
        assert_eq!(desc.body.server_kem_pubkey, turn_server_kem_pubkey);

        let base_url = desc.ice_server_base_url()?;
        assert!(base_url.contains("kem="));
        let signed_url = authority
            .issue_ice_servers(&delegatee_key, &base_url)
            .map_err(Error::CoreError)?;
        assert!(signed_url.starts_with("turn://tkt-"));
        assert!(signed_url.ends_with("@turn.rings.rs:3478"));
        assert!(!signed_url.contains("kem="));
        assert!(!signed_url.contains("pubkey="));
        processor.close().await?;
        Ok(())
    }

    #[test]
    fn multi_process_descriptors_under_same_did_coexist_and_bind_delegatee_key() {
        let t0: u128 = rings_core::utils::get_epoch_ms();
        let shared_account = SecretKey::random();
        let proc1_key = DelegateeKey::new_with_seckey_at(&shared_account, 600_000, t0).unwrap();
        let proc2_key = DelegateeKey::new_with_seckey_at(&shared_account, 600_000, t0).unwrap();
        let epoch1 = OnionProcessEpoch::new([0x11; 16]);
        let epoch2 = OnionProcessEpoch::new([0x22; 16]);
        let shared_authority = TurnTicketAuthority::random();
        let shared_kem_pk = shared_authority.server_kem_pubkey().clone();

        let desc1 = TurnServiceDescriptor::new_signed(
            TurnServiceDescriptorBody {
                did: proc1_key.delegator_did(),
                public_key: proc1_key
                    .delegation()
                    .delegator_verification_pubkey()
                    .unwrap(),
                delegatee_public_key: proc1_key.delegatee_public_key(),
                process_epoch: epoch1,
                network_id: 1,
                turn_url: "turn://turn-a.rings.rs:3478".to_string(),
                server_kem_pubkey: shared_kem_pk.clone(),
                fresh_for_ms: 90_000,
                expires_at_ms: u64::try_from(t0 + 90_000).unwrap(),
            },
            MessageSigner::new(&proc1_key, 1),
        )
        .unwrap()
        .heard_at(t0);

        let desc2 = TurnServiceDescriptor::new_signed(
            TurnServiceDescriptorBody {
                did: proc2_key.delegator_did(),
                public_key: proc2_key
                    .delegation()
                    .delegator_verification_pubkey()
                    .unwrap(),
                delegatee_public_key: proc2_key.delegatee_public_key(),
                process_epoch: epoch2,
                network_id: 1,
                turn_url: "turn://turn-b.rings.rs:3478".to_string(),
                server_kem_pubkey: shared_kem_pk.clone(),
                fresh_for_ms: 90_000,
                expires_at_ms: u64::try_from(t0 + 90_050).unwrap(),
            },
            MessageSigner::new(&proc2_key, 1),
        )
        .unwrap()
        .heard_at(t0);

        // Forged delegatee_public_key (signing with proc1_key while claiming proc2's delegatee_public_key)
        // must be rejected both at signing and verification.
        assert!(TurnServiceDescriptor::new_signed(
            TurnServiceDescriptorBody {
                delegatee_public_key: proc2_key.delegatee_public_key(),
                ..desc1.body.clone()
            },
            MessageSigner::new(&proc1_key, 1),
        )
        .is_err());

        let by_proc = TurnServiceDescriptor::latest_valid_by_process(
            vec![desc1.clone(), desc2.clone()],
            t0,
            1,
            false,
        );
        assert_eq!(
            by_proc.len(),
            2,
            "two processes sharing one DID with distinct process_epochs must both remain addressable"
        );

        let (pending, rpc_req) =
            prepare_turn_ticket_onion_invoke(by_proc, None, Duration::from_secs(30), None).unwrap();
        assert_eq!(rpc_req.eligible_stages.as_ref().unwrap().len(), 2);

        // Completing against process #1's stage response selects `turn-a.rings.rs` (`epoch1`)
        // even though process #2 had a later `expires_at_ms`!
        let req_bytes = base64::decode(&rpc_req.input_base64).unwrap();
        let decoded_req = decode_turn_ticket_request(&req_bytes).unwrap();
        let (grant, _) = shared_authority
            .issue_with_policy_at(
                &rings_turn::TurnTicketControlRequest {
                    kem_capsule: decoded_req.kem_capsule,
                    intent: rings_turn::TurnTicketIntent::AnonymousReservation {
                        ttl_ms: decoded_req.ttl_ms,
                    },
                },
                |_| true,
                Some(60_000),
                t0,
            )
            .unwrap();
        let out_frame = encode_turn_ticket_outcome(&TurnTicketOutcome::Issued {
            grant,
            server_kem_fingerprint: keccak256(&shared_kem_pk.to_bytes()),
        })
        .unwrap();
        let acquired = pending
            .complete(
                &OnionInvokeRpcResponse {
                    stage_did: proc1_key.delegator_did(),
                    stage_process_epoch: epoch1,
                    stage_delegatee_public_key: proc1_key.delegatee_public_key(),
                    output_base64: base64::encode(&out_frame),
                },
                t0,
            )
            .unwrap();
        assert!(acquired.ice_url.starts_with("turn://tkt-"));
        assert!(acquired.ice_url.ends_with("@turn-a.rings.rs:3478"));
        assert_eq!(acquired.turn_process_epoch, epoch1);

        // When processes advertise distinct KEM keys, `prepare_turn_ticket_onion_invoke` pins
        // `eligible_stages` to descriptors matching the encapsulated `server_kem_pubkey`.
        let distinct_kem_pk = Secp256k1MlKem768SecretKey::random()
            .unwrap()
            .public_key()
            .unwrap();
        let desc2_distinct = TurnServiceDescriptor::new_signed(
            TurnServiceDescriptorBody {
                server_kem_pubkey: distinct_kem_pk,
                ..desc2.body
            },
            MessageSigner::new(&proc2_key, 1),
        )
        .unwrap()
        .heard_at(t0);
        let (_pending_distinct, rpc_req_distinct) = prepare_turn_ticket_onion_invoke(
            vec![desc1, desc2_distinct],
            None,
            Duration::from_secs(30),
            None,
        )
        .unwrap();
        assert_eq!(rpc_req_distinct.eligible_stages.as_ref().unwrap().len(), 1);
    }

    #[cfg(not(feature = "dummy"))]
    static WEBRTC_TEST_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> =
        std::sync::OnceLock::new();

    #[cfg(not(feature = "dummy"))]
    pub(crate) async fn webrtc_test_guard() -> tokio::sync::MutexGuard<'static, ()> {
        WEBRTC_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await
    }

    struct OverlayTestNode {
        processor: Arc<Processor>,
        provider: Arc<Provider>,
        stop: rings_core::lifecycle::StopSource,
        listen_task: tokio::task::JoinHandle<Result<()>>,
    }

    impl OverlayTestNode {
        async fn new_with_options(
            role: OnionRole<rings_node::onion::OnionExitOffer>,
            turn_offer: Option<TurnServiceOffer>,
            install_custom_rpc: bool,
        ) -> Result<Self> {
            let key = DelegateeKey::new_with_seckey(&SecretKey::random()).unwrap();
            let advertise_presence = role.registers_relay();
            let config = ProcessorConfig::new(1, "".to_string(), key, 1).onion_role(role);
            let mut builder = ProcessorBuilder::from_config(&config)?
                .advertise_presence(advertise_presence)
                .storage(Box::new(rings_core::storage::MemStorage::new()))
                .replay_storage(Box::new(rings_core::storage::MemStorage::new()));
            if let Some(offer) = turn_offer {
                builder = announce_turn_service(builder, offer);
            }
            let processor = Arc::new(builder.build()?);
            let provider = Arc::new(Provider::from_processor(Arc::clone(&processor)));
            let _ = provider.onion_pipeline()?;
            provider.set_backend()?;
            if install_custom_rpc {
                install_turn_client_rpc(&provider)?;
            }
            let stop = rings_core::lifecycle::StopSource::new();
            let stop_token = stop.token();
            let listen_provider = Arc::clone(&provider);
            let listen_task =
                tokio::spawn(async move { listen_provider.listen_with(stop_token).await });
            Ok(Self {
                processor,
                provider,
                stop,
                listen_task,
            })
        }

        async fn new(
            role: OnionRole<rings_node::onion::OnionExitOffer>,
            turn_offer: Option<TurnServiceOffer>,
        ) -> Result<Self> {
            Self::new_with_options(role, turn_offer, false).await
        }

        async fn shutdown(self) -> Result<()> {
            self.stop.request_stop();
            let _ = self.listen_task.await;
            self.processor.close().await
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn turn_ticket_onion_invoke_works_over_builtin_rings_node_rpc_and_relays_udp(
    ) -> Result<()> {
        #[cfg(not(feature = "dummy"))]
        let _webrtc_serial = webrtc_test_guard().await;
        let t0: u128 = rings_core::utils::get_epoch_ms();
        let turn_clock = Arc::new(ManualClock::new(t0));

        // Start a strict TURN server (`allowlist([])`, `max_reservations = 2`) bound locally on
        // loopback while advertising a public IP in the DHT descriptor.
        let mut turn_cfg = TurnServerConfig::loopback_ephemeral();
        turn_cfg.admission = TurnAdmissionPolicy::allowlist(std::iter::empty());
        turn_cfg.clock = turn_clock.clone();
        turn_cfg.max_allocations = 4;
        turn_cfg.max_reservations = 2;
        turn_cfg.relay = RelayAddressConfig::Static {
            relay_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        };
        let turn_server = Arc::new(
            TurnServer::start(turn_cfg)
                .await
                .map_err(|e| Error::InvalidConfig(e.to_string()))?,
        );

        let invoke_policy = OnionInvokePolicy {
            max_concurrent: 16,
            max_invocations_per_minute: 64,
        };
        let advertised_turn_url = format!("turn://1.1.1.1:{}", turn_server.local_addr().port());
        let turn_offer = TurnServiceOffer::new(
            &advertised_turn_url,
            turn_server.server_kem_pubkey().clone(),
        )?;

        // Notice `install_custom_rpc = false`: `client` is a stock `rings-node` Provider with NO
        // `install_turn_client_rpc` installed, matching shipped `librings_node` FFI and `rings-node`
        // browser WASM builds!
        let client = OverlayTestNode::new_with_options(OnionRole::Client, None, false).await?;
        let turn_node = OverlayTestNode::new(
            OnionRole::Invoke(turn_ticket_invoke_offer(invoke_policy)?),
            Some(turn_offer),
        )
        .await?;
        register_turn_ticket_invoke_backend(
            &turn_node.provider.onion_pipeline()?,
            invoke_policy,
            Arc::clone(&turn_server),
        )?;

        let mut relays = Vec::with_capacity(4);
        for _ in 0..4 {
            relays.push(OverlayTestNode::new(OnionRole::Relay, None).await?);
        }

        let all_refs = std::iter::once(&client)
            .chain(std::iter::once(&turn_node))
            .chain(relays.iter())
            .collect::<Vec<_>>();
        for i in 0..all_refs.len() {
            for j in (i + 1)..all_refs.len() {
                signal_edge(&all_refs[i].processor, &all_refs[j].processor).await?;
            }
        }

        with_hang_guard(
            "await DHT convergence for Phase A turn.ticket test",
            Duration::from_secs(30),
            async {
                loop {
                    let online = client
                        .provider
                        .lookup_registry_raw("online_nodes")
                        .await
                        .map(|r| r.elements.len())
                        .unwrap_or(0);
                    let invokes = client
                        .provider
                        .lookup_registry_raw("onion_invokes")
                        .await
                        .map(|r| r.elements.len())
                        .unwrap_or(0);
                    let turns = client
                        .provider
                        .lookup_registry_raw(TURN_SERVICES_TOPIC)
                        .await
                        .map(|r| r.elements.len())
                        .unwrap_or(0);
                    if online >= 5 && invokes >= 1 && turns >= 1 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
        )
        .await;

        // 1. Client acquires ticket #1 via `request_turn_ticket` (which uses `lookup_registry_raw` +
        //    `onion_invoke_raw`), requesting 3600s and verifying server clamps to 60s (`DEFAULT_MAX_RESERVATION_TTL`).
        let acquired_1 = with_hang_guard(
            "acquire turn ticket #1",
            Duration::from_secs(10),
            request_turn_ticket(&client.provider, Duration::from_secs(3_600), None),
        )
        .await?;
        assert!(acquired_1.ice_url.starts_with("turn://tkt-"));
        assert_eq!(
            acquired_1.expires_at_ms,
            t0 + rings_turn::DEFAULT_MAX_RESERVATION_TTL.as_millis()
        );
        assert!(!acquired_1
            .ice_url
            .contains(&client.processor.did().to_string()));
        assert!(!format!("{acquired_1:?}").contains(&{
            let parsed: rings_transport::ice_server::IceServer =
                acquired_1.ice_url.parse().unwrap();
            parsed.credential
        }));

        // 2. Client acquires ticket #2 (reaches `max_reservations = 2`).
        let _acquired_2 = with_hang_guard(
            "acquire turn ticket #2",
            Duration::from_secs(10),
            request_turn_ticket(
                &client.provider,
                Duration::from_secs(30),
                Some(turn_node.processor.did()),
            ),
        )
        .await?;
        assert_eq!(turn_server.active_reservation_count().await, 2);

        // 3. Anonymous flood attempt #3 is rejected at the per-server reservation cap (`2`).
        let third_err = with_hang_guard(
            "acquire turn ticket #3 over cap",
            Duration::from_secs(10),
            request_turn_ticket(&client.provider, Duration::from_secs(30), None),
        )
        .await
        .expect_err("3rd unclaimed ticket must be rejected by max_reservations=2");
        assert!(
            third_err.to_string().contains("capacity reached"),
            "unexpected rejection error: {third_err}"
        );

        // 4. Advance clock past 60s so both unclaimed reservations expire, then drive ONLY
        //    `Provider::request_internal("lookupRegistry")` + `Provider::request_internal("onionInvoke")`
        //    (the exact JSON-RPC surface of shipped `librings_node` C FFI & `rings-node` WASM!) and
        //    verify an unmodified TURN UDP client allocates and relays datagrams with the ticket!
        turn_clock.set(t0 + 60_001);
        let raw_lookup_json = with_hang_guard(
            "lookupRegistry builtin RPC",
            Duration::from_secs(10),
            client.provider.request_internal(
                "lookupRegistry".to_string(),
                serde_json::json!({ "topic": TURN_SERVICES_TOPIC }),
            ),
        )
        .await?;
        let lookup_resp: LookupRegistryResponse = serde_json::from_value(raw_lookup_json)?;
        let services = decode_turn_services_from_registry_response(&lookup_resp, false)?;
        assert_eq!(services.len(), 1);
        let (pending, invoke_req) = prepare_turn_ticket_onion_invoke(
            services,
            Some(client.processor.did()),
            Duration::from_secs(30),
            None,
        )?;
        let raw_invoke_json = with_hang_guard(
            "onionInvoke builtin RPC",
            Duration::from_secs(10),
            client.provider.request_internal(
                "onionInvoke".to_string(),
                serde_json::to_value(&invoke_req)?,
            ),
        )
        .await?;
        let invoke_resp: OnionInvokeRpcResponse = serde_json::from_value(raw_invoke_json)?;
        let acquired_via_builtin_rpc = pending.complete(&invoke_resp, t0 + 60_001)?;

        let parsed_ice: rings_transport::ice_server::IceServer = acquired_via_builtin_rpc
            .ice_url
            .parse()
            .map_err(|e| Error::InvalidConfig(format!("invalid ICE URL: {e}")))?;
        assert!(parsed_ice.username.starts_with("tkt-"));
        assert!(!parsed_ice.credential.is_empty());

        // 5. Synchronize `turn_clock` to wall-clock `now_ms`, then request a 100ms TTL ticket over
        //    the 500ms `L(f)` onion invoke quantum: it arrives already expired, and
        //    `acquire_turn_ticket` (sampling `processor.clock().now_ms()` after invocation) must
        //    reject it rather than returning a dead ICE URL.
        turn_clock.set(rings_core::utils::get_epoch_ms());
        let sub_quantum_res = with_hang_guard(
            "sub-quantum TTL acquire_turn_ticket",
            Duration::from_secs(10),
            acquire_turn_ticket(
                &client.processor,
                &client.provider.onion_pipeline()?,
                Duration::from_millis(100),
                None,
            ),
        )
        .await;
        assert!(
            sub_quantum_res.is_err(),
            "ticket whose TTL elapsed during 500ms onion invoke must be rejected on arrival"
        );

        // 6. Serve the client node's real internal HTTP JSON-RPC router (`serve_internal_api_on_listener`)
        //    on loopback and verify out-of-process CLI helpers (`lookup_turn_services_via_rpc` and
        //    `request_turn_ticket_via_rpc_with_now`) succeed end-to-end over `rings_rpc::jsonrpc::Client`!
        let now_wall = rings_core::utils::get_epoch_ms();
        turn_clock.set(now_wall + 60_001);
        let api_token = "0123456789abcdef0123456789abcdef";
        let api_security = Arc::new(
            rings_node::native::api_auth::ApiSecurity::new(api_token.to_string(), &[], false)
                .map_err(|e| Error::InvalidConfig(e.to_string()))?,
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| Error::InvalidConfig(e.to_string()))?;
        let listen_addr = listener
            .local_addr()
            .map_err(|e| Error::InvalidConfig(e.to_string()))?;
        let mut api_tasks = tokio::task::JoinSet::new();
        let api_node = Arc::clone(&client.processor);
        api_tasks.spawn(async move {
            rings_node::native::endpoint::serve_internal_api_on_listener(
                listener,
                api_node,
                None,
                api_security,
            )
            .await
        });

        let endpoint_url = format!("http://{listen_addr}");
        let rpc_client = rings_rpc::jsonrpc::Client::new(&endpoint_url)
            .and_then(|c| c.with_bearer_token(api_token))
            .map_err(|e| Error::RemoteRpcError(e.to_string()))?;

        let rpc_services = with_hang_guard(
            "lookup_turn_services_via_rpc over HTTP",
            Duration::from_secs(10),
            lookup_turn_services_via_rpc(&rpc_client, false),
        )
        .await?;
        assert_eq!(rpc_services.len(), 1);
        assert_eq!(rpc_services[0].body.did, turn_node.processor.did());

        let acquired_over_http = with_hang_guard(
            "request_turn_ticket_via_rpc over HTTP",
            Duration::from_secs(10),
            request_turn_ticket_via_rpc_with_now(
                &rpc_client,
                Duration::from_secs(30),
                None,
                move || now_wall + 60_501,
            ),
        )
        .await?;
        let webrtc_ice = acquired_over_http.to_webrtc_ice_server()?;
        assert!(webrtc_ice
            .username
            .as_deref()
            .is_some_and(|u| u.starts_with("tkt-")));
        assert!(webrtc_ice
            .credential
            .as_deref()
            .is_some_and(|c| !c.is_empty()));

        api_tasks.abort_all();
        while api_tasks.join_next().await.is_some() {}

        turn_server.close().await.unwrap();
        client.shutdown().await?;
        turn_node.shutdown().await?;
        for relay in relays {
            relay.shutdown().await?;
        }
        Ok(())
    }

    #[test]
    fn sign_ice_servers_offline_enforces_horizon_and_kem_fail_closed() {
        let account_key = SecretKey::random();
        let now_ms = 1_700_000_000_000_u128;
        let delegatee_key =
            DelegateeKey::new_with_seckey_at(&account_key, 3_600_000, now_ms).unwrap();
        let handler = rings_turn::DelegationAuthHandler::with_clock(
            TurnAdmissionPolicy::AllowAnyDelegation,
            Arc::new(ManualClock::new(now_ms)),
        );
        let template = format_turn_server_url(
            "turn://203.0.113.10:3478?transport=tcp",
            handler.server_kem_pubkey(),
        )
        .unwrap();

        let signed = issue_ice_servers_with_delegatee_key(
            &format!("stun://stun.l.google.com:19302;{template}"),
            &handler,
            &delegatee_key,
            now_ms,
        )
        .expect("valid ?kem= template and horizon must issue ticket");
        assert_eq!(signed.webrtc_ice_servers.len(), 2);
        assert!(signed.webrtc_ice_servers[0].username.is_none());
        assert!(signed.webrtc_ice_servers[1]
            .username
            .as_deref()
            .is_some_and(|u| u.starts_with("tkt-")));
        assert!(signed.webrtc_ice_servers[1].credential.is_some());

        // Malformed `?kem=` must fail closed rather than silently passing unsigned.
        assert!(issue_ice_servers_with_delegatee_key(
            "turn://203.0.113.10:3478?kem=not-a-valid-kem-pubkey",
            &handler,
            &delegatee_key,
            now_ms,
        )
        .is_err());

        // Legacy `?pubkey=` must also fail closed.
        assert!(issue_ice_servers_with_delegatee_key(
            "turn://203.0.113.10:3478?pubkey=legacy-classical",
            &handler,
            &delegatee_key,
            now_ms,
        )
        .is_err());

        // Past the signing horizon (`e - 25s`), credential issuance must refuse.
        assert!(issue_ice_servers_with_delegatee_key(
            &template,
            &handler,
            &delegatee_key,
            now_ms + 3_600_000,
        )
        .is_err());

        // Operator keyring minting also strips `?kem=` and rejects legacy `?pubkey=`.
        let keyring = TurnTicketKeyring::from_active_key(0, [0x42; 32]);
        let minted = mint_ice_servers_with_ticket_keyring(
            &format!("stun://stun.l.google.com:19302;{template}"),
            &keyring,
            TurnTicketSubject::PrincipalLease(delegatee_key.delegator_did()),
            u64::try_from(now_ms + 3_600_000).unwrap(),
        )
        .expect("operator keyring minting must succeed");
        assert_eq!(minted.webrtc_ice_servers.len(), 2);
        assert!(minted.webrtc_ice_servers[1]
            .username
            .as_deref()
            .is_some_and(|u| u.starts_with("tkt-")));
    }
}
