use std::sync::Arc;
use std::time::Duration;

use rings_core::dht::Did;
use rings_core::ecc::SecretKey;
use rings_native_example::build_delegatee_key;
use rings_native_example::example_message_request;
use rings_native_example::parse_cli_args;
use rings_native_example::peer_is_connected;
use rings_native_example::Example;
use rings_native_example::ExampleShell;
use rings_native_example::REPLY_WINDOW_SECONDS;
use rings_node::logging::init_logging;
use rings_node::logging::LogLevel;
use rings_node::native::config::DEFAULT_NETWORK_ID;
use rings_node::native::stores::NodeStores;
use rings_node::node::NodeBuilder;
use rings_node::node::NodeConfig;
use rings_rpc::method::Method;
use rings_rpc::protos::rings_node::*;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    init_logging(LogLevel::default());

    // Generate a random secret key and its did.
    let key = SecretKey::random();
    let did = Did::from(key.address());

    let key_str = serde_json::to_string(&key)?;
    println!("===> Current key: {key_str}"); // Useful when reproducing the same DID.
    println!("===> Current did: {did}");

    // Build the node's delegatee key through the external delegation flow.
    // The helper keeps the delegator secret key out of the node API.
    let sk = build_delegatee_key(&key)?;

    // Build canonical Node directly without an intermediate Provider wrapper.
    let config = NodeConfig::new(
        DEFAULT_NETWORK_ID,
        "stun://stun.l.google.com:19302".to_string(),
        sk,
        3,
    );
    println!("===> Use network_id: {DEFAULT_NETWORK_ID}");

    // The node's stores live in one directory, reused on every run, so its replay windows
    // survive a restart (#1022).
    let stores = NodeStores::open_under(&std::env::temp_dir().join("rings-native-example")).await?;
    let node = Arc::new(
        NodeBuilder::from_config(&config)?
            .storage(stores.data)
            .relay_storage(stores.relay)
            .replay_storage(stores.replay)
            .onion_entry_guard_storage(stores.guards)
            .build()?,
    );

    // Install the direct namespace router so inbound namespaced messages are dispatched to
    // registered protocols, then register this example's protocol so a peer running the
    // same binary has a handler for the `example` namespace.
    node.set_backend()?;
    node.register_protocol(Example, ExampleShell)?;
    node.install_relay_onion_runtime()?;

    // Listen for messages from peers.
    let listening_node = Arc::clone(&node);
    tokio::spawn(async move {
        listening_node.listen().await;
    });

    // Join remote network via URL then send message to the destination DID.
    let args = parse_cli_args(std::env::args())?;

    println!("===> request ConnectPeerViaHttp api...");
    let resp: ConnectPeerViaHttpResponse = serde_json::from_value(
        node.request(Method::ConnectPeerViaHttp, ConnectPeerViaHttpRequest {
            url: args.seed_url,
            api_token: None,
        })
        .await?,
    )?;
    println!("<=== ConnectPeerViaHttpResponse: {resp:?}");

    let remote_did = resp.did;

    let connected = 'connected: {
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_secs(1)).await;

            println!("===> request ListPeers api...");
            let resp: ListPeersResponse = serde_json::from_value(
                node.request(Method::ListPeers, ListPeersRequest {}).await?,
            )?;
            println!("<=== ListPeersResponse: {resp:?}");

            if peer_is_connected(&resp.peers, &remote_did) {
                break 'connected true;
            }
        }
        false
    };

    if !connected {
        return Err("failed to connect to remote peer".into());
    }

    let rpc_req = example_message_request(args.destination_did);
    println!("===> request SendBackendMessage api...");
    let resp = node.request(Method::SendBackendMessage, rpc_req).await?;
    println!("<=== SendBackendMessage: {resp:?}");

    println!("<=== waiting {REPLY_WINDOW_SECONDS}s for example replies...");
    tokio::time::sleep(Duration::from_secs(REPLY_WINDOW_SECONDS)).await;
    Ok(())
}
