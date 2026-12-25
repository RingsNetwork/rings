//! Anonymous `turn.ticket` onion `invoke` protocol (`invoke<4096,1024,500ms>`), client helpers,
//! and operator ICE credential helpers (#1292, #1403).

use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rings_core::crypto::hybrid::kem::Secp256k1MlKem768Ciphertext;
use rings_core::crypto::hybrid::kem::Secp256k1MlKem768PublicKey;
use rings_core::delegation::DelegateeKey;
use rings_core::dht::Did;
use rings_core::ecc::keccak256;
use rings_node::error::Error;
use rings_node::error::Result;
use rings_node::node::LocalRpcMethod;
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
use rings_node::node::LookupRegistryResponse;
use rings_node::node::Node;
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
use rings_node::processor::Processor;
use rings_node::provider::Provider;
use rings_turn::extract_turn_server_kem_pubkey;
use rings_turn::IssuedTurnTicket;
use rings_turn::PendingTurnKemClient;
use serde::Deserialize;
use serde::Serialize;

use crate::decode_turn_services_from_registry_response;
use crate::lookup_turn_services;
#[cfg(all(feature = "browser", target_family = "wasm"))]
use crate::lookup_turn_services_via_provider;
use crate::validate_turn_service_endpoint;
use crate::TurnServiceDescriptor;
use crate::TURN_SERVICES_TOPIC;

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

/// Request payload sent inside the `4096`-byte carried input of [`TURN_TICKET_INVOKE_SHAPE`] to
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

/// Encode a [`TurnTicketRequest`] into the canonical `4096`-byte input frame of
/// [`TURN_TICKET_INVOKE_SHAPE`].
pub fn encode_turn_ticket_request(request: &TurnTicketRequest) -> Result<Vec<u8>> {
    encode_fixed_frame(request, TURN_TICKET_INVOKE_SHAPE.input().bytes())
}

/// Decode a [`TurnTicketRequest`] from a canonical `4096`-byte input frame.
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
        .map_err(|e| Error::CoreError(e.into()))?;
    let parsed = rings_transport::ice_server::parse_ice_servers_strict(&signed)
        .map_err(|e| Error::InvalidConfig(e.to_string()))?;
    let webrtc_ice_servers = parsed.into_iter().map(WebrtcIceServerJson::from).collect();
    Ok(SignedIceServersOutput {
        ice_servers: signed,
        webrtc_ice_servers,
    })
}

/// Operator helper minting direct [`rings_turn::StatelessTurnTicket`] credentials from a server
/// [`rings_turn::TurnTicketKeyring`] across every `?kem=`-tagged `turn://` / `turns://` entry in
/// `spec`, leaving bare third-party `turn://` entries and `stun://` entries untouched.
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
        .map_err(|e| Error::CoreError(e.into()))?;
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
                .map_err(|e| Error::CoreError(e.into()))?;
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

    let (pending_kem, kem_capsule) = PendingTurnKemClient::encapsulate_capsule(&selected_kem_pk)
        .map_err(|e| Error::CoreError(e.into()))?;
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
            .map_err(|e| Error::CoreError(e.into()))?;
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
#[derive(Clone, Debug)]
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
