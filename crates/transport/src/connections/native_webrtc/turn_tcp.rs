use std::collections::HashMap;
use std::collections::VecDeque;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex as SyncMutex;
use std::sync::PoisonError;
use std::time::Duration;

use rings_network_policy::is_forbidden_turn_tcp_addr;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_rustls::rustls;
use tokio_rustls::TlsConnector;
use tokio_util::sync::CancellationToken;
use url::Url;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::peer_connection::policy::ice_transport_policy::RTCIceTransportPolicy;
use webrtc::util::vnet::net::Net;
use webrtc::util::vnet::net::NetConfig;
use webrtc::util::Conn;

use crate::error::Error;
use crate::error::Result;
use crate::ice_server::IceServer;
pub(crate) use crate::turn_tcp_framing::encode_turn_tcp_frame;
use crate::turn_tcp_framing::is_valid_turn_tcp_datagram;
use crate::turn_tcp_framing::STUN_HEADER_BYTES;
use crate::turn_tcp_framing::STUN_MAGIC_COOKIE;

/// STUN `ERROR-CODE` attribute (`400 Bad Request`) returned locally when `gather_candidates_srflx`
/// probes the local UDP TURN-over-TCP bridge address.
const STUN_BINDING_BAD_REQUEST_BODY: [u8; 8] = [
    0x00, 0x09, // ATTR_ERROR_CODE (0x0009)
    0x00, 0x04, // attribute length = 4 bytes (no reason phrase)
    0x00, 0x00, // reserved
    0x04, 0x00, // class = 4, number = 0 (400 Bad Request)
];
/// Default port for plaintext `turn:` URLs.
const DEFAULT_TURN_PORT: u16 = 3478;
/// Default port for TLS `turns:` URLs.
const DEFAULT_TURNS_PORT: u16 = 5349;
/// Overall timeout for establishing a TURN TCP or TLS connection.
const TURN_TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// Per-resolved-address connect timeout when trying multiple TURN TCP addresses.
const TURN_TCP_PER_ADDR_CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);
/// Timeout for reading the remaining body of a framed TURN TCP message.
const TURN_TCP_FRAME_BODY_TIMEOUT: Duration = Duration::from_secs(10);
/// Timeout for writing a framed TURN message onto the TCP stream.
const TURN_TCP_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Timeout for delivering a relayed packet back into the local virtual UDP socket.
const TURN_TCP_LOCAL_DELIVERY_TIMEOUT: Duration = Duration::from_millis(200);
/// Poll interval while draining remaining outbound UDP packets during bridge shutdown.
const TURN_TCP_UDP_DRAIN_POLL_TIMEOUT: Duration = Duration::from_millis(5);
/// Maximum time [`TurnTcpBridgeGuard::shutdown`] waits for bridge tasks to drain before hard cancel.
const TURN_TCP_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
/// Timeout for the loopback UDP probe in [`can_use_os_udp`].
const OS_UDP_PROBE_TIMEOUT: Duration = Duration::from_millis(50);
/// Maximum STUN/TURN frame buffer size handled by the local UDP bridge.
const BRIDGE_UDP_MTU: usize = STUN_HEADER_BYTES + (u16::MAX as usize);
/// Maximum UDP payload length deliverable over an IPv4 loopback socket.
const MAX_LOCAL_UDP_PAYLOAD_LEN: usize = 65_507;
/// Bounded outbound packet queue capacity per TURN TCP bridge session.
const SESSION_QUEUE_CAPACITY: usize = 256;
/// Maximum concurrent local client sessions kept open by a single bridge task.
const MAX_BRIDGE_SESSIONS: usize = 8;
/// Maximum recent STUN transaction IDs cached for local error synthesis.
const RECENT_STUN_TX_IDS_CAPACITY: usize = 32;

/// Maximum TURN servers gathered per single `RTCPeerConnection` (#1316, #1317).
///
/// Bounding per-connection TURN allocations to 1 (chosen round-robin across the configured TURN
/// server pool) eliminates redundant unselected `turn::client::RelayConn` instances that otherwise
/// hold 3 extra UDP sockets and server relay ports open forever per peer and emit `437 Allocation
/// Mismatch` permission-refresh errors every 120s once their idle NAT mappings expire.
const MAX_TURN_SERVERS_PER_CONNECTION: usize = 1;

/// Global round-robin cursor selecting which TURN server is allocated per connection.
static TURN_SERVER_ROUND_ROBIN: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Cached result of probing whether OS UDP loopback sockets are usable.
static CAN_USE_OS_UDP_CACHE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

#[cfg(test)]
static FORCE_OS_UDP_BLOCKED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Guard that keeps any spawned TURN-over-TCP bridge tasks alive for the lifetime of a
/// native `RTCPeerConnection` and drains queued outbound teardown frames before cancelling.
pub(crate) struct TurnTcpBridgeGuard {
    /// Cancellation token stopping inbound relayed packet injection during quiesce.
    inbound_cancel: CancellationToken,
    /// Cancellation token signaling bridge tasks to drain outbound frames and exit.
    drain_cancel: CancellationToken,
    /// Hard cancellation token aborting all remaining bridge I/O.
    cancel: CancellationToken,
    /// Join handles for spawned bridge tasks.
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl TurnTcpBridgeGuard {
    /// Construct a [`TurnTcpBridgeGuard`] managing `tasks` with the given cancellation tokens.
    fn new(
        inbound_cancel: CancellationToken,
        drain_cancel: CancellationToken,
        cancel: CancellationToken,
        tasks: Vec<tokio::task::JoinHandle<()>>,
    ) -> Self {
        Self {
            inbound_cancel,
            drain_cancel,
            cancel,
            tasks,
        }
    }

    /// Stop inbound TCP-to-local relayed data injection before `RTCPeerConnection::close()`.
    pub(crate) fn quiesce_inbound(&self) {
        self.inbound_cancel.cancel();
    }

    /// Drain queued outbound teardown frames before hard cancellation.
    pub(crate) async fn shutdown(mut self) {
        self.inbound_cancel.cancel();
        self.drain_cancel.cancel();
        let tasks = std::mem::take(&mut self.tasks);
        let _ = tokio::time::timeout(TURN_TCP_SHUTDOWN_DRAIN_TIMEOUT, async move {
            for task in tasks {
                let _ = task.await;
            }
        })
        .await;
        self.cancel.cancel();
    }
}

impl Drop for TurnTcpBridgeGuard {
    fn drop(&mut self) {
        self.inbound_cancel.cancel();
        self.drain_cancel.cancel();
        self.cancel.cancel();
    }
}

/// Target endpoint for a TCP-based TURN or TURNS server.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct TurnTcpEndpoint {
    /// Hostname or IP address of the TURN server.
    pub(crate) host: String,
    /// TCP port of the TURN server.
    pub(crate) port: u16,
    /// Whether to wrap the TCP connection in TLS (`turns:`).
    pub(crate) use_tls: bool,
}

/// Prepared ICE server configuration and optional virtual network for a native `RTCPeerConnection`.
pub(crate) struct PreparedNativeIceConfig {
    /// Selected `webrtc-rs` ICE server entries.
    pub(crate) ice_servers: Vec<RTCIceServer>,
    /// Effective ICE transport policy (e.g. `All` or `Relay`).
    pub(crate) ice_transport_policy: RTCIceTransportPolicy,
    /// Optional virtual network hosting local UDP sockets for TURN-over-TCP bridging.
    pub(crate) vnet: Option<Arc<Net>>,
    /// Optional lifecycle guard for spawned TURN-over-TCP bridge tasks.
    pub(crate) bridge_guard: Option<TurnTcpBridgeGuard>,
    /// Whether mDNS candidate gathering should be disabled on this peer connection.
    pub(crate) disable_mdns: bool,
}

/// Parse a `turn:` or `turns:` URL and return `Some(TurnTcpEndpoint)` when it uses TCP transport
/// (`turn:host[:port]?transport=tcp` or `turns:host[:port][?transport=tcp]`).
pub(crate) fn parse_turn_tcp_url(raw_url: &str) -> Option<TurnTcpEndpoint> {
    let trimmed = raw_url.trim();
    let normalized;
    let to_parse = if !trimmed.contains("://") {
        let (scheme_part, rest) = trimmed.split_once(':')?;
        if rest.is_empty() || rest.starts_with('/') {
            return None;
        }
        normalized = format!("{scheme_part}://{rest}");
        normalized.as_str()
    } else {
        trimmed
    };

    let parsed = Url::parse(to_parse).ok()?;
    let scheme = parsed.scheme();
    let is_turn = scheme.eq_ignore_ascii_case("turn");
    let is_turns = scheme.eq_ignore_ascii_case("turns");
    if !is_turn && !is_turns {
        return None;
    }

    let host = parsed
        .host_str()?
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    if host.is_empty() {
        return None;
    }

    let mut transport_param: Option<String> = None;
    for (k, v) in parsed.query_pairs() {
        if k.eq_ignore_ascii_case("transport") {
            transport_param = Some(v.into_owned());
        }
    }

    let is_tcp = match transport_param.as_deref() {
        Some(proto) if proto.eq_ignore_ascii_case("tcp") => true,
        Some(_) => false,
        None => is_turns,
    };
    if !is_tcp {
        return None;
    }

    let port = parsed.port().unwrap_or(if is_turns {
        DEFAULT_TURNS_PORT
    } else {
        DEFAULT_TURN_PORT
    });

    Some(TurnTcpEndpoint {
        host,
        port,
        use_tls: is_turns,
    })
}

/// Extract the 12-byte STUN transaction ID if `pkt` is a STUN Request (RFC 5389 §6 class `0b00`).
fn stun_request_transaction_id(pkt: &[u8]) -> Option<[u8; 12]> {
    let &[b0, b1, ..] = pkt else {
        return None;
    };
    // Top two bits 00 (STUN) and class bits (bit 0 of b0, bit 4 of b1) both 0 (Request).
    if (b0 & 0b1100_0001) != 0 || (b1 & 0b0001_0000) != 0 {
        return None;
    }
    if pkt.get(4..8) != Some(&STUN_MAGIC_COOKIE) {
        return None;
    }
    let tx_slice = pkt.get(8..STUN_HEADER_BYTES)?;
    <[u8; 12]>::try_from(tx_slice).ok()
}

/// If `pkt` is a STUN `Binding Request` (RFC 5389 method `0x001`, class `0b00`), build a 28-byte
/// STUN `Binding Error Response` (`400 Bad Request`) with the matching transaction ID so
/// `webrtc-ice`'s `gather_candidates_srflx` probe terminates immediately without opening a TCP
/// TURN session or waiting out `STUN_GATHER_TIMEOUT` (5 s).
pub(crate) fn stun_binding_bad_request_response(pkt: &[u8]) -> Option<[u8; 28]> {
    let &[b0, b1, ..] = pkt else {
        return None;
    };
    if b0 != 0x00 || b1 != 0x01 || pkt.get(4..8) != Some(&STUN_MAGIC_COOKIE) {
        return None;
    }
    let tx_id = pkt.get(8..STUN_HEADER_BYTES)?;
    let mut resp = [0u8; 28];
    resp[0] = 0x01;
    resp[1] = 0x11; // Binding Error Response (0x0111)
    resp[2] = 0x00;
    resp[3] = 0x08; // Message Length = 8 bytes
    resp[4..8].copy_from_slice(&STUN_MAGIC_COOKIE);
    resp[8..STUN_HEADER_BYTES].copy_from_slice(tx_id);
    resp[STUN_HEADER_BYTES..].copy_from_slice(&STUN_BINDING_BAD_REQUEST_BODY);
    Some(resp)
}

/// Extract the 12-byte STUN transaction ID if `pkt` is a STUN Success or Error Response
/// (RFC 5389 §6 class `0b10` or `0b11`, where bit 0 of byte 0 `C1 == 1`).
pub(crate) fn stun_response_transaction_id(pkt: &[u8]) -> Option<[u8; 12]> {
    let &b0 = pkt.first()?;
    if (b0 & 0b1100_0001) != 0b0000_0001 || pkt.get(4..8) != Some(&STUN_MAGIC_COOKIE) {
        return None;
    }
    <[u8; 12]>::try_from(pkt.get(8..STUN_HEADER_BYTES)?).ok()
}

/// Lifecycle phase of a local TURN-over-TCP bridge (`Active -> Quiescing -> Draining -> Cancelled`).
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub(crate) enum TurnBridgePhase {
    /// Normal operation: forwards TURN control and relayed data in both directions.
    #[default]
    Active,
    /// Teardown quiescence (`quiesce_inbound` before `RTCPeerConnection::close()`): drops
    /// inbound relayed data (`ChannelData` and STUN `Indication`s) while still forwarding
    /// outbound traffic and inbound STUN control responses (`Refresh(0)` teardown).
    Quiescing,
    /// Outbound drain barrier (`shutdown` after `RTCPeerConnection::close()`): drains any
    /// remaining local UDP datagrams and flushes queued outbound TCP frames (`DTLS close_notify`
    /// and `TURN Refresh(0)`) before hard cancellation.
    Draining,
    /// Terminated (`cancel()` or after `shutdown()` completes).
    Cancelled,
}

impl TurnBridgePhase {
    /// Project the current phase from `(inbound_cancel, drain_cancel, cancel)`.
    pub(crate) fn from_tokens(
        inbound_cancel: &CancellationToken,
        drain_cancel: &CancellationToken,
        cancel: &CancellationToken,
    ) -> Self {
        if cancel.is_cancelled() {
            Self::Cancelled
        } else if drain_cancel.is_cancelled() {
            Self::Draining
        } else if inbound_cancel.is_cancelled() {
            Self::Quiescing
        } else {
            Self::Active
        }
    }
}

/// Classification of an outbound UDP datagram arriving at the local TURN-over-TCP bridge.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum OutboundTurnClass {
    /// Bare STUN `Binding Request` (`0x0001`) from `webrtc-ice`'s `gather_candidates_srflx`.
    StunBindingRequest([u8; 12]),
    /// TURN/STUN Request other than `0x0001` (`Allocate`, `Refresh`, `CreatePermission`, `ChannelBind`).
    TurnControlRequest([u8; 12]),
    /// TURN `ChannelData` (`0x4000..=0x7FFF`) or STUN `Send Indication` (`0x0016`).
    RelayedDataOrIndication,
    /// Malformed datagram that is not a valid RFC 5389 / RFC 5766 frame.
    Malformed,
}

/// Pure outbound decision taken by the TURN-over-TCP bridge (`Phase × OutboundTurnClass -> Decision`).
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum OutboundTurnDecision {
    /// Drop the datagram without opening or writing to the TCP stream.
    Drop,
    /// Reply locally on the UDP socket with a 28-byte STUN `400 Bad Request` Error Response.
    RejectBindingRequestLocally([u8; 12]),
    /// Forward the TURN control request (`tx_id`) over the TCP TURN stream.
    ForwardControlRequest([u8; 12]),
    /// Forward relayed data / indication over the TCP TURN stream.
    ForwardData,
}

/// Pure inbound decision taken by the TURN-over-TCP bridge (`Phase × is_stun_response -> Decision`).
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum InboundTurnDecision {
    /// Drop the inbound TCP frame without delivering to the local UDP socket.
    Drop,
    /// Deliver the STUN control response to the local UDP socket.
    DeliverControlResponse,
    /// Deliver relayed peer data (`ChannelData` or STUN `Data Indication`) to the local UDP socket.
    DeliverRelayedData,
}

/// Classify an outbound UDP datagram into its [`OutboundTurnClass`] without heap allocation.
pub(crate) fn classify_outbound_turn_datagram(datagram: &[u8]) -> OutboundTurnClass {
    if !is_valid_turn_tcp_datagram(datagram) {
        return OutboundTurnClass::Malformed;
    }
    if let Some(tx_id) = stun_request_transaction_id(datagram) {
        if datagram.first() == Some(&0x00) && datagram.get(1) == Some(&0x01) {
            OutboundTurnClass::StunBindingRequest(tx_id)
        } else {
            OutboundTurnClass::TurnControlRequest(tx_id)
        }
    } else {
        OutboundTurnClass::RelayedDataOrIndication
    }
}

/// Pure transition `TurnBridgePhase × OutboundTurnClass -> OutboundTurnDecision`.
pub(crate) const fn turn_bridge_outbound_decision(
    phase: TurnBridgePhase,
    class: OutboundTurnClass,
) -> OutboundTurnDecision {
    match (phase, class) {
        (TurnBridgePhase::Cancelled, _) | (_, OutboundTurnClass::Malformed) => {
            OutboundTurnDecision::Drop
        }
        (
            TurnBridgePhase::Active | TurnBridgePhase::Quiescing | TurnBridgePhase::Draining,
            OutboundTurnClass::StunBindingRequest(tx_id),
        ) => OutboundTurnDecision::RejectBindingRequestLocally(tx_id),
        (
            TurnBridgePhase::Active | TurnBridgePhase::Quiescing | TurnBridgePhase::Draining,
            OutboundTurnClass::TurnControlRequest(tx_id),
        ) => OutboundTurnDecision::ForwardControlRequest(tx_id),
        (
            TurnBridgePhase::Active | TurnBridgePhase::Quiescing | TurnBridgePhase::Draining,
            OutboundTurnClass::RelayedDataOrIndication,
        ) => OutboundTurnDecision::ForwardData,
    }
}

/// Return whether an unmapped local client peer may initiate a new outbound TCP/TLS session.
pub(crate) const fn may_spawn_turn_tcp_session(phase: TurnBridgePhase) -> bool {
    matches!(phase, TurnBridgePhase::Active | TurnBridgePhase::Quiescing)
}

/// Pure transition `TurnBridgePhase × is_stun_control_response -> InboundTurnDecision`.
pub(crate) const fn turn_bridge_inbound_decision(
    phase: TurnBridgePhase,
    is_stun_control_response: bool,
) -> InboundTurnDecision {
    match (phase, is_stun_control_response) {
        (TurnBridgePhase::Draining | TurnBridgePhase::Cancelled, _) => InboundTurnDecision::Drop,
        (TurnBridgePhase::Active | TurnBridgePhase::Quiescing, true) => {
            InboundTurnDecision::DeliverControlResponse
        }
        (TurnBridgePhase::Active, false) => InboundTurnDecision::DeliverRelayedData,
        (TurnBridgePhase::Quiescing, false) => InboundTurnDecision::Drop,
    }
}

/// Read a single RFC 5766 STUN message or `ChannelData` frame from a TCP/TLS stream.
pub(crate) async fn read_turn_tcp_frame<R>(reader: &mut R) -> std::io::Result<Vec<u8>>
where R: AsyncRead + Unpin {
    crate::turn_tcp_framing::read_turn_tcp_frame(
        reader,
        BRIDGE_UDP_MTU,
        TURN_TCP_FRAME_BODY_TIMEOUT,
    )
    .await
}

/// Probe whether the host OS permits loopback UDP sockets, caching positive results.
async fn can_use_os_udp() -> bool {
    #[cfg(test)]
    if FORCE_OS_UDP_BLOCKED.load(std::sync::atomic::Ordering::SeqCst) {
        return false;
    }
    if let Some(&cached) = CAN_USE_OS_UDP_CACHE.get() {
        return cached;
    }

    let ok = async {
        let Ok(sock) = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await else {
            return false;
        };
        let Ok(addr) = sock.local_addr() else {
            return false;
        };
        let probe = *b"ping";
        if sock.send_to(&probe, addr).await.is_err() {
            return false;
        }
        let mut recv_buf = [0u8; 8];
        matches!(
            tokio::time::timeout(OS_UDP_PROBE_TIMEOUT, sock.recv_from(&mut recv_buf)).await,
            Ok(Ok((4, _))) if recv_buf.get(..4) == Some(&probe)
        )
    }
    .await;
    if ok {
        let _ = CAN_USE_OS_UDP_CACHE.set(true);
    }
    ok
}

/// Build a `rustls` [`TlsConnector`] configured with `webpki-roots` for TURNS connections.
pub(super) fn build_tls_connector() -> std::io::Result<TlsConnector> {
    let root_store = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.into(),
    };
    build_tls_connector_with_roots(root_store)
}

/// Build a TURNS `rustls` [`TlsConnector`] backed by `aws-lc-rs` (`X25519MLKEM768` preferred)
/// and trusting `root_store`.
pub(super) fn build_tls_connector_with_roots(
    root_store: rustls::RootCertStore,
) -> std::io::Result<TlsConnector> {
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| std::io::Error::other(e.to_string()))?
    .with_root_certificates(root_store)
    .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

/// Recent STUN transaction ID cache paired with optional cached credentials for bridge replies.
type StunTxCache = Arc<SyncMutex<VecDeque<([u8; 12], Option<Vec<u8>>)>>>;

/// Pump framed STUN/TURN traffic bidirectionally between `stream` and the local virtual UDP `bridge_conn`.
async fn run_stream_io<S>(
    stream: S,
    mut outbound_rx: mpsc::Receiver<Vec<u8>>,
    bridge_conn: Arc<dyn Conn + Send + Sync>,
    client_addr: SocketAddr,
    inbound_cancel: CancellationToken,
    drain_cancel: CancellationToken,
    cancel: CancellationToken,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    let stun_tx_cache: StunTxCache = Arc::new(SyncMutex::new(VecDeque::with_capacity(
        RECENT_STUN_TX_IDS_CAPACITY,
    )));
    let io_abort = cancel.child_token();
    let cache_for_write = Arc::clone(&stun_tx_cache);
    let bridge_for_write = Arc::clone(&bridge_conn);
    let io_abort_write = io_abort.clone();
    let write_fut = async move {
        loop {
            let maybe_pkt = tokio::select! {
                _ = io_abort_write.cancelled() => break,
                pkt = outbound_rx.recv() => pkt,
            };
            let Some(pkt) = maybe_pkt else {
                break;
            };
            if let Some(tx_id) = stun_request_transaction_id(&pkt) {
                let duplicate_action = {
                    let mut guard = cache_for_write
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if let Some((_, cached_resp)) = guard.iter().find(|(id, _)| *id == tx_id) {
                        Some(cached_resp.clone())
                    } else {
                        if guard.len() >= RECENT_STUN_TX_IDS_CAPACITY {
                            guard.pop_front();
                        }
                        guard.push_back((tx_id, None));
                        None
                    }
                };
                if let Some(maybe_cached_resp) = duplicate_action {
                    if let Some(resp) = maybe_cached_resp {
                        if resp.len() <= MAX_LOCAL_UDP_PAYLOAD_LEN {
                            let _ = tokio::time::timeout(
                                TURN_TCP_LOCAL_DELIVERY_TIMEOUT,
                                bridge_for_write.send_to(&resp, client_addr),
                            )
                            .await;
                        }
                    }
                    continue;
                }
            }
            let write_res = tokio::time::timeout(TURN_TCP_WRITE_TIMEOUT, async {
                writer.write_all(&pkt).await?;
                writer.flush().await
            })
            .await;
            if !matches!(write_res, Ok(Ok(()))) {
                break;
            }
        }
        io_abort_write.cancel();
        let _ = tokio::time::timeout(TURN_TCP_WRITE_TIMEOUT, writer.shutdown()).await;
    };

    let cache_for_read = Arc::clone(&stun_tx_cache);
    let io_abort_read = io_abort.clone();
    let read_fut = async move {
        let mut drained = false;
        loop {
            let frame_res = tokio::select! {
                _ = io_abort_read.cancelled() => break,
                _ = drain_cancel.cancelled() => {
                    drained = true;
                    break;
                }
                res = read_turn_tcp_frame(&mut reader) => res,
            };
            let Ok(frame) = frame_res else {
                break;
            };
            if frame.len() > MAX_LOCAL_UDP_PAYLOAD_LEN {
                continue;
            }
            let is_stun_control_response = if let Some(tx_id) = stun_response_transaction_id(&frame)
            {
                let mut guard = cache_for_read
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if let Some((_, slot)) = guard.iter_mut().find(|(id, _)| *id == tx_id) {
                    *slot = Some(frame.clone());
                } else {
                    if guard.len() >= RECENT_STUN_TX_IDS_CAPACITY {
                        guard.pop_front();
                    }
                    guard.push_back((tx_id, Some(frame.clone())));
                }
                true
            } else {
                false
            };
            let phase =
                TurnBridgePhase::from_tokens(&inbound_cancel, &drain_cancel, &io_abort_read);
            if turn_bridge_inbound_decision(phase, is_stun_control_response)
                == InboundTurnDecision::Drop
            {
                continue;
            }
            let send_res = tokio::select! {
                _ = io_abort_read.cancelled() => break,
                res = tokio::time::timeout(
                    TURN_TCP_LOCAL_DELIVERY_TIMEOUT,
                    bridge_conn.send_to(&frame, client_addr),
                ) => match res {
                    Ok(inner) => inner,
                    Err(_) => continue,
                },
            };
            if send_res.is_err() {
                break;
            }
        }
        if !drained {
            io_abort_read.cancel();
        }
    };

    tokio::select! {
        _ = cancel.cancelled() => {},
        _ = async { tokio::join!(write_fut, read_fut); } => {},
    }
}

/// Resolve and connect to `endpoint` over TCP, skipping forbidden addresses and applying per-address timeouts.
async fn connect_turn_tcp_endpoint(endpoint: &TurnTcpEndpoint) -> std::io::Result<TcpStream> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((endpoint.host.as_str(), endpoint.port))
        .await?
        .filter(|addr| !is_forbidden_turn_tcp_addr(&endpoint.host, *addr))
        .collect();
    if addrs.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            "no allowed socket addresses resolved for TURN TCP endpoint",
        ));
    }
    let addr_count = u32::try_from(addrs.len()).unwrap_or(u32::MAX).max(1);
    let per_addr_timeout = (TURN_TCP_CONNECT_TIMEOUT / addr_count)
        .max(Duration::from_millis(500))
        .min(TURN_TCP_PER_ADDR_CONNECT_TIMEOUT);
    let mut last_err: Option<std::io::Error> = None;
    for addr in addrs {
        match tokio::time::timeout(per_addr_timeout, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(err)) => last_err = Some(err),
            Err(_) => {
                last_err = Some(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("timed out connecting to TURN TCP address {addr}"),
                ));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "failed to connect to any resolved TURN TCP address",
        )
    }))
}

/// Connect one client TURN TCP/TLS session and run its bidirectional stream relay loop.
async fn run_client_tcp_session(
    endpoint: TurnTcpEndpoint,
    outbound_rx: mpsc::Receiver<Vec<u8>>,
    bridge_conn: Arc<dyn Conn + Send + Sync>,
    client_addr: SocketAddr,
    inbound_cancel: CancellationToken,
    drain_cancel: CancellationToken,
    cancel: CancellationToken,
) {
    let connect_res = tokio::select! {
        _ = cancel.cancelled() => return,
        res = tokio::time::timeout(
            TURN_TCP_CONNECT_TIMEOUT,
            connect_turn_tcp_endpoint(&endpoint),
        ) => res,
    };
    let Ok(Ok(tcp_stream)) = connect_res else {
        return;
    };
    let _ = tcp_stream.set_nodelay(true);

    if endpoint.use_tls {
        let Ok(connector) = build_tls_connector() else {
            return;
        };
        let Ok(server_name) = rustls::pki_types::ServerName::try_from(endpoint.host.clone()) else {
            return;
        };
        let tls_res = tokio::select! {
            _ = cancel.cancelled() => return,
            res = tokio::time::timeout(
                TURN_TCP_CONNECT_TIMEOUT,
                connector.connect(server_name, tcp_stream),
            ) => res,
        };
        if let Ok(Ok(tls_stream)) = tls_res {
            run_stream_io(
                tls_stream,
                outbound_rx,
                bridge_conn,
                client_addr,
                inbound_cancel,
                drain_cancel,
                cancel,
            )
            .await;
        }
    } else {
        run_stream_io(
            tcp_stream,
            outbound_rx,
            bridge_conn,
            client_addr,
            inbound_cancel,
            drain_cancel,
            cancel,
        )
        .await;
    }
}

/// Active per-client-address TURN TCP relay session tracked by [`spawn_turn_tcp_bridge`].
struct BridgeSession {
    /// Outbound packet sender feeding the session's TCP writer loop.
    tx: mpsc::Sender<Vec<u8>>,
    /// Per-session cancellation token triggered on eviction or shutdown.
    cancel: CancellationToken,
    /// Last timestamp this session forwarded a packet, used for LRU eviction.
    last_active: Instant,
}

/// Spawn a background bridge task multiplexing local virtual UDP sockets onto TCP/TLS sessions to `endpoint`.
pub(crate) fn spawn_turn_tcp_bridge(
    bridge_conn: Arc<dyn Conn + Send + Sync>,
    endpoint: TurnTcpEndpoint,
    inbound_cancel: CancellationToken,
    drain_cancel: CancellationToken,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut sessions: HashMap<SocketAddr, BridgeSession> = HashMap::new();
        let mut session_tasks = tokio::task::JoinSet::new();
        let mut buf = vec![0u8; BRIDGE_UDP_MTU];
        let mut draining = false;
        let mut drain_budget = SESSION_QUEUE_CAPACITY;

        loop {
            let recv_res = if draining {
                if drain_budget == 0 {
                    break;
                }
                drain_budget -= 1;
                let Ok(res) = tokio::time::timeout(
                    TURN_TCP_UDP_DRAIN_POLL_TIMEOUT,
                    bridge_conn.recv_from(&mut buf),
                )
                .await
                else {
                    break;
                };
                res
            } else {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = drain_cancel.cancelled() => {
                        draining = true;
                        continue;
                    }
                    res = bridge_conn.recv_from(&mut buf) => res,
                }
            };
            let Ok((n, client_addr)) = recv_res else {
                break;
            };
            let Some(datagram) = buf.get(..n) else {
                continue;
            };
            let phase = TurnBridgePhase::from_tokens(&inbound_cancel, &drain_cancel, &cancel);
            match turn_bridge_outbound_decision(phase, classify_outbound_turn_datagram(datagram)) {
                OutboundTurnDecision::Drop => continue,
                OutboundTurnDecision::RejectBindingRequestLocally(_) => {
                    if let Some(err_resp) = stun_binding_bad_request_response(datagram) {
                        let _ = tokio::time::timeout(
                            TURN_TCP_LOCAL_DELIVERY_TIMEOUT,
                            bridge_conn.send_to(&err_resp, client_addr),
                        )
                        .await;
                    }
                    continue;
                }
                OutboundTurnDecision::ForwardControlRequest(_)
                | OutboundTurnDecision::ForwardData => {}
            }
            let Some(mut framed) = encode_turn_tcp_frame(datagram) else {
                continue;
            };

            sessions.retain(|_, session| !session.tx.is_closed());
            let now = Instant::now();

            if let Some(existing) = sessions.get_mut(&client_addr) {
                existing.last_active = now;
                match existing.tx.try_send(framed) {
                    Ok(()) => continue,
                    Err(mpsc::error::TrySendError::Full(_)) => continue,
                    Err(mpsc::error::TrySendError::Closed(returned)) => {
                        sessions.remove(&client_addr);
                        framed = returned;
                    }
                }
            }

            if !may_spawn_turn_tcp_session(phase) {
                continue;
            }

            if sessions.len() >= MAX_BRIDGE_SESSIONS {
                if let Some(oldest_addr) = sessions
                    .iter()
                    .min_by_key(|(_, s)| s.last_active)
                    .map(|(addr, _)| *addr)
                {
                    if let Some(evicted) = sessions.remove(&oldest_addr) {
                        evicted.cancel.cancel();
                    }
                }
            }

            let (tx, rx) = mpsc::channel(SESSION_QUEUE_CAPACITY);
            let _ = tx.try_send(framed);
            let session_cancel = cancel.child_token();
            let session_inbound_cancel = inbound_cancel.child_token();
            let session_drain_cancel = drain_cancel.child_token();
            sessions.insert(client_addr, BridgeSession {
                tx,
                cancel: session_cancel.clone(),
                last_active: now,
            });
            let session_endpoint = endpoint.clone();
            let session_conn = Arc::clone(&bridge_conn);
            session_tasks.spawn(async move {
                run_client_tcp_session(
                    session_endpoint,
                    rx,
                    session_conn,
                    client_addr,
                    session_inbound_cancel,
                    session_drain_cancel,
                    session_cancel,
                )
                .await;
            });
        }

        drop(sessions);
        while session_tasks.join_next().await.is_some() {}
        let _ = bridge_conn.close().await;
    })
}

/// Select the subset of `ice_servers` used for one `RTCPeerConnection`: all STUN servers are
/// retained, while at most [`MAX_TURN_SERVERS_PER_CONNECTION`] TURN server is selected per peer
/// connection in round-robin order across the configured pool (#1316, #1317).
pub(crate) async fn select_ice_servers_for_connection(ice_servers: &[IceServer]) -> Vec<IceServer> {
    let os_udp_ok = can_use_os_udp().await;
    select_ice_servers_with_cursor_and_udp(
        ice_servers,
        TURN_SERVER_ROUND_ROBIN.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        os_udp_ok,
    )
}

#[cfg(test)]
pub(crate) fn select_ice_servers_with_cursor(
    ice_servers: &[IceServer],
    cursor: usize,
) -> Vec<IceServer> {
    select_ice_servers_with_cursor_and_udp(ice_servers, cursor, true)
}

/// Select STUN servers and at most one round-robin TURN server according to `cursor` and `os_udp_ok`.
pub(crate) fn select_ice_servers_with_cursor_and_udp(
    ice_servers: &[IceServer],
    cursor: usize,
    os_udp_ok: bool,
) -> Vec<IceServer> {
    fn is_turn_url(url: &str) -> bool {
        let Some((scheme, _)) = url.trim().split_once(':') else {
            return false;
        };
        scheme.eq_ignore_ascii_case("turn") || scheme.eq_ignore_ascii_case("turns")
    }

    let mut stun_servers = Vec::new();
    let mut udp_turn_servers = Vec::new();
    let mut tcp_turn_servers = Vec::new();
    for server in ice_servers {
        let mut stun_urls = Vec::new();
        let mut turn_urls = Vec::new();
        for url in &server.urls {
            if is_turn_url(url) {
                turn_urls.push(url.clone());
            } else {
                stun_urls.push(url.clone());
            }
        }
        if !stun_urls.is_empty() {
            let mut s = server.clone();
            s.urls = stun_urls;
            stun_servers.push(s);
        }
        for turn_url in turn_urls {
            let mut t = server.clone();
            t.urls = vec![turn_url.clone()];
            if parse_turn_tcp_url(&turn_url).is_some() {
                tcp_turn_servers.push(t);
            } else {
                udp_turn_servers.push(t);
            }
        }
    }

    let push_selected = |out: &mut Vec<IceServer>, pool: &[IceServer]| {
        if pool.len() <= MAX_TURN_SERVERS_PER_CONNECTION {
            out.extend_from_slice(pool);
            return;
        }
        let len = pool.len();
        for offset in 0..MAX_TURN_SERVERS_PER_CONNECTION {
            if let Some(chosen) = pool.get((cursor.wrapping_add(offset)) % len) {
                out.push(chosen.clone());
            }
        }
    };

    if os_udp_ok || tcp_turn_servers.is_empty() {
        push_selected(&mut stun_servers, &udp_turn_servers);
    }
    push_selected(&mut stun_servers, &tcp_turn_servers);
    stun_servers
}

/// Prepare the `RTCIceServer` list, `RTCIceTransportPolicy`, and optional `VNet` + TCP TURN
/// bridges for `create_peer_connection_with_config`.
pub(crate) async fn prepare_native_ice_config(
    ice_servers: &[IceServer],
) -> Result<PreparedNativeIceConfig> {
    let os_udp_ok = can_use_os_udp().await;
    let selected_servers = select_ice_servers_with_cursor_and_udp(
        ice_servers,
        TURN_SERVER_ROUND_ROBIN.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        os_udp_ok,
    );
    let ice_servers = selected_servers.as_slice();
    let mut tcp_turn_urls = 0usize;
    for server in ice_servers {
        for url in &server.urls {
            if parse_turn_tcp_url(url).is_some() {
                tcp_turn_urls += 1;
            }
        }
    }

    if tcp_turn_urls == 0 {
        return Ok(PreparedNativeIceConfig {
            ice_servers: ice_servers
                .iter()
                .cloned()
                .map(RTCIceServer::from)
                .collect(),
            ice_transport_policy: RTCIceTransportPolicy::All,
            vnet: None,
            bridge_guard: None,
            disable_mdns: !os_udp_ok,
        });
    }

    let use_vnet_relay_only = !os_udp_ok;
    let net = if use_vnet_relay_only {
        Arc::new(Net::new(Some(NetConfig::default())))
    } else {
        Arc::new(Net::new(None))
    };

    let cancel = CancellationToken::new();
    let drain_cancel = cancel.child_token();
    let inbound_cancel = drain_cancel.child_token();
    let mut bridge_guard = TurnTcpBridgeGuard::new(
        inbound_cancel.clone(),
        drain_cancel.clone(),
        cancel.clone(),
        Vec::with_capacity(tcp_turn_urls),
    );
    let mut bridged_servers = Vec::with_capacity(ice_servers.len());

    for server in ice_servers {
        let mut rewritten_urls = Vec::with_capacity(server.urls.len());
        for url in &server.urls {
            if let Some(endpoint) = parse_turn_tcp_url(url) {
                let bridge_conn = net
                    .bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                    .await
                    .map_err(|e| Error::Webrtc(webrtc::error::Error::Util(e)))?;
                let bridge_addr = bridge_conn
                    .local_addr()
                    .map_err(|e| Error::Webrtc(webrtc::error::Error::Util(e)))?;
                bridge_guard.tasks.push(spawn_turn_tcp_bridge(
                    bridge_conn,
                    endpoint,
                    inbound_cancel.child_token(),
                    drain_cancel.child_token(),
                    cancel.child_token(),
                ));
                rewritten_urls.push(format!("turn:{bridge_addr}"));
            } else if !use_vnet_relay_only {
                rewritten_urls.push(url.clone());
            }
        }

        if !rewritten_urls.is_empty() {
            let mut adapted = server.clone();
            adapted.urls = rewritten_urls;
            bridged_servers.push(RTCIceServer::from(adapted));
        }
    }

    Ok(PreparedNativeIceConfig {
        ice_servers: bridged_servers,
        ice_transport_policy: if use_vnet_relay_only {
            RTCIceTransportPolicy::Relay
        } else {
            RTCIceTransportPolicy::All
        },
        vnet: use_vnet_relay_only.then_some(net),
        bridge_guard: Some(bridge_guard),
        disable_mdns: use_vnet_relay_only || !os_udp_ok,
    })
}

#[cfg(test)]
pub(crate) fn set_force_os_udp_blocked_for_test(blocked: bool) {
    FORCE_OS_UDP_BLOCKED.store(blocked, std::sync::atomic::Ordering::SeqCst);
}
