//! Core, UI-free helpers for the Rings TCP/UDP relay examples.
//!
//! A relay turns a Rings overlay link into a transparent byte pipe: a **server** node
//! exposes a local socket address under a service name, and a **client** node binds a
//! local listener that forwards every connection/flow to that service across the
//! overlay. The same code path drives TCP and UDP — only the `TransportKind` differs.
//!
//! These helpers are shared by the runnable examples (`tcp.rs`, `udp.rs`) and the
//! integration test, so the demo and the test exercise exactly the same flow.
#![deny(clippy::missing_docs_in_private_items)]
#![cfg_attr(
    test,
    allow(clippy::allow_attributes, clippy::missing_docs_in_private_items)
)]

use std::error::Error;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use rings_core::delegation::DelegateeKey;
use rings_core::dht::Did;
use rings_core::ecc::SecretKey;
use rings_core::swarm::OfferReply;
use rings_node::extension::protocols::relay::RelayHandle;
use rings_node::native::stores::NodeStores;
use rings_node::node::Node;
use rings_node::node::NodeBuilder;
use rings_node::node::NodeConfig;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::net::UdpSocket;

/// A boxed error result for the example/test glue.
pub type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Build a fresh node and start its message loop.
///
/// The relay is an opt-in extension that owns its engine, so we install it explicitly
/// (`RelayHandle::install`) on [`Node::extensions`] and attach the direct namespace router via
/// [`Node::set_backend`]. Returns the canonical [`Node`] handle and its [`RelayHandle`].
pub async fn spawn_node() -> (Arc<Node>, RelayHandle) {
    let key = SecretKey::random();
    let delegatee_key = DelegateeKey::new_with_seckey(&key).expect("session sk");
    let config = NodeConfig::new(
        0,
        "stun://stun.l.google.com:19302".to_string(),
        delegatee_key,
        3,
    );
    // Each node keeps its stores in a directory of its own (#1022).
    let root = std::env::temp_dir().join(format!("rings-relay-example-{}", key.address()));
    let stores = NodeStores::open_under(&root).await.expect("node stores");
    let node = Arc::new(
        NodeBuilder::from_config(&config)
            .expect("node builder")
            .storage(stores.data)
            .relay_storage(stores.relay)
            .replay_storage(stores.replay)
            .onion_entry_guard_storage(stores.guards)
            .build()
            .expect("build node"),
    );
    let relay = RelayHandle::install(&node.extensions()).expect("install relay");
    node.set_backend().expect("install backend");

    let listening = Arc::clone(&node);
    tokio::spawn(async move { listening.listen().await });

    (node, relay)
}

/// Establish an overlay link between two nodes via the offer/answer handshake, then
/// wait until the connection reports `connected` (or time out).
pub async fn connect(a: &Arc<Node>, b: &Arc<Node>) -> Result<()> {
    let mut offer = a.swarm.create_offer(b.swarm.did()).await?;
    for _ in 0..5 {
        match b.swarm.answer_offer_step(offer).await? {
            OfferReply::Answer(Some(answer)) => match a.swarm.accept_answer_step(answer).await? {
                Some(next_offer) => offer = next_offer,
                None => break,
            },
            OfferReply::Answer(None) => break,
            OfferReply::CounterOffer(mut counter_offer) => {
                for _ in 0..5 {
                    let answer = a
                        .swarm
                        .answer_offer_step(counter_offer)
                        .await?
                        .answer()
                        .ok_or("a counter-offer must be answered, not countered again")?
                        .ok_or("missing responder answer step")?;
                    match b.swarm.accept_answer_step(answer).await? {
                        Some(next_offer) => counter_offer = next_offer,
                        None => break,
                    }
                }
                break;
            }
        }
    }

    if !wait_connected(a, b.swarm.did(), Duration::from_secs(30)).await {
        return Err("peers did not reach the connected state in time".into());
    }
    Ok(())
}

/// Poll `a`'s connection table until `peer` is connected, or `timeout` elapses.
pub async fn wait_connected(a: &Arc<Node>, peer: Did, timeout: Duration) -> bool {
    let peer = peer.to_string();
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        let connected = a
            .swarm
            .peers()
            .iter()
            .any(|p| p.did == peer && p.state.to_lowercase().contains("connected"));
        if connected {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    false
}

/// Reserve a free `127.0.0.1` port by binding and immediately dropping a listener.
pub async fn free_local_addr() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral");
    let addr = listener.local_addr().expect("local addr");
    drop(listener);
    addr
}

/// Start a local TCP echo server, returning the address it listens on.
pub async fn spawn_tcp_echo() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind echo");
    let addr = listener.local_addr().expect("echo addr");
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let (mut r, mut w) = stream.split();
                let _ = tokio::io::copy(&mut r, &mut w).await;
            });
        }
    });
    addr
}

/// Start a local UDP echo server, returning the address it is bound to.
pub async fn spawn_udp_echo() -> SocketAddr {
    let socket = UdpSocket::bind("127.0.0.1:0").await.expect("bind udp echo");
    let addr = socket.local_addr().expect("udp echo addr");
    tokio::spawn(async move {
        let mut buf = vec![0u8; 65_536];
        loop {
            let Ok((n, peer)) = socket.recv_from(&mut buf).await else {
                break;
            };
            let _ = socket.send_to(&buf[..n], peer).await;
        }
    });
    addr
}

/// Run the full TCP relay round-trip and return what the relay echoed back.
///
/// Server exposes a local echo service; client binds a tunnel that forwards to it over
/// the overlay; we then talk plain TCP to the tunnel and read the echoed bytes.
pub async fn tcp_round_trip(request: &[u8]) -> Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;

    let (server, server_relay) = spawn_node().await;
    let (client, client_relay) = spawn_node().await;
    connect(&client, &server).await?;

    let echo_addr = spawn_tcp_echo().await;
    server_relay
        .register_tcp_service("echo".to_string(), echo_addr)
        .await?;

    let tunnel_addr = free_local_addr().await;
    client_relay
        .open_tcp_tunnel(tunnel_addr, server.swarm.did(), "echo".to_string())
        .await?;
    // Give the tunnel listener a moment to bind.
    tokio::time::sleep(Duration::from_millis(300)).await;

    let mut stream = TcpStream::connect(tunnel_addr).await?;
    stream.write_all(request).await?;

    let mut got = vec![0u8; request.len()];
    stream.read_exact(&mut got).await?;
    Ok(got)
}

/// Run the same TCP relay flow, but hand an already-accepted stream to the relay handle.
///
/// This is the path used by higher-level local ingress protocols such as HTTP CONNECT: they
/// accept the client connection themselves, parse the first protocol message, then transfer the
/// remaining byte stream into the relay.
pub async fn tcp_stream_relay_round_trip(request: &[u8]) -> Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;

    let (server, server_relay) = spawn_node().await;
    let (client, client_relay) = spawn_node().await;
    connect(&client, &server).await?;

    let echo_addr = spawn_tcp_echo().await;
    server_relay
        .register_tcp_service("echo".to_string(), echo_addr)
        .await?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let proxy_addr = listener.local_addr()?;
    let peer = server.swarm.did();
    tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let _ = client_relay
                .relay_tcp_stream(stream, peer, "echo".to_string())
                .await;
        }
    });

    let mut stream = TcpStream::connect(proxy_addr).await?;
    stream.write_all(request).await?;

    let mut got = vec![0u8; request.len()];
    stream.read_exact(&mut got).await?;
    Ok(got)
}

/// Relay an HTTP request to a real external host **through a peer**: `A → B → host`.
pub async fn relay_http_get(target: &str, request: &[u8]) -> Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;

    let (server, server_relay) = spawn_node().await;
    let (client, client_relay) = spawn_node().await;
    connect(&client, &server).await?;

    // B's exit service → the external host (resolved to a socket address).
    let target_addr = tokio::net::lookup_host(target)
        .await?
        .next()
        .ok_or("could not resolve target host")?;
    server_relay
        .register_tcp_service("web".to_string(), target_addr)
        .await?;

    let tunnel_addr = free_local_addr().await;
    client_relay
        .open_tcp_tunnel(tunnel_addr, server.swarm.did(), "web".to_string())
        .await?;

    // Talk HTTP to the local tunnel; bytes flow A → overlay → B → target and back.
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let Ok(mut stream) = TcpStream::connect(tunnel_addr).await else {
            continue;
        };
        if stream.write_all(request).await.is_err() {
            continue;
        }
        let mut body = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(15), stream.read_to_end(&mut body)).await;
        if body.starts_with(b"HTTP/") {
            return Ok(body);
        }
    }
    Err("relay did not return an HTTP response from the target".into())
}

/// Run the full UDP relay round-trip and return what the relay echoed back.
pub async fn udp_round_trip(request: &[u8]) -> Result<Vec<u8>> {
    let (server, server_relay) = spawn_node().await;
    let (client, client_relay) = spawn_node().await;
    connect(&client, &server).await?;

    let echo_addr = spawn_udp_echo().await;
    server_relay
        .register_udp_service("echo".to_string(), echo_addr)
        .await?;

    let tunnel_addr = free_local_addr().await;
    client_relay
        .open_udp_tunnel(tunnel_addr, server.swarm.did(), "echo".to_string())
        .await?;
    tokio::time::sleep(Duration::from_millis(300)).await;

    let socket = UdpSocket::bind("127.0.0.1:0").await?;
    socket.send_to(request, tunnel_addr).await?;

    let mut buf = vec![0u8; request.len()];
    let (n, _) = tokio::time::timeout(Duration::from_secs(5), socket.recv_from(&mut buf)).await??;
    Ok(buf[..n].to_vec())
}
