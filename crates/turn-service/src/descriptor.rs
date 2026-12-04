//! Signed `TurnServiceDescriptor` DHT lease records, endpoint validation, and lookup helpers.

use std::borrow::Borrow;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rings_core::delegation::DelegateeKey;
use rings_core::dht::Did;
use rings_core::domain_tag;
use rings_core::ecc::kem::Secp256k1MlKem768PublicKey;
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
use rings_node::node::LookupRegistryResponse;
use rings_node::node::Node;
use rings_node::onion::OnionProcessEpoch;
use rings_node::prelude::entry;
use rings_node::processor::Processor;
use rings_node::processor::ProcessorBuilder;
use rings_node::registration::validate_schedule;
use rings_node::registration::DhtRegistrationPublisher;
use rings_node::registration::LeaseTerms;
use rings_node::registration::RegistrationContext;
use rings_node::registration::RegistrationTask;
use rings_node::registration::TimingKeys;
use rings_turn::extract_turn_server_kem_pubkey;
use rings_turn::format_turn_server_url;
use serde::Deserialize;
use serde::Serialize;
use url::Url;

/// Global DHT registry topic on which TURN service hosts publish [`TurnServiceDescriptor`]s.
pub const TURN_SERVICES_TOPIC: &str = "turn_services";

/// Message family of the TURN service descriptor signature.
pub const TURN_SERVICE_DESCRIPTOR_DOMAIN_TAG: DomainTag =
    domain_tag!("rings-turn:service-descriptor");

/// Default heartbeat interval for TURN service descriptor republication.
pub const DEFAULT_TURN_SERVICE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// Default freshness window (TTL) for TURN service descriptors (three heartbeats).
pub const DEFAULT_TURN_SERVICE_TTL: Duration = Duration::from_secs(90);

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
