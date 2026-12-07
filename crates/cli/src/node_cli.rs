//! Node-specific CLI argument definitions for `rings-cli`.

use anyhow::Context;
use clap::ArgAction;
use clap::Args;
use clap::Subcommand;
use clap::ValueEnum;
use rings_node::native::api_auth::load_api_token;
use rings_node::native::cli::Client;
use rings_node::native::config;
use rings_node::native::horizon::write_delegatee_key_atomically;
use rings_node::onion::OnionBackendName;
use rings_node::onion::OnionInvokeShape;
use rings_node::onion::OnionServiceName;
use rings_node::prelude::rings_core::chunk::ReassemblyLimits;
use rings_node::prelude::rings_core::delegation::DelegateeKey;
use rings_node::prelude::rings_core::dht::Did;
use rings_node::prelude::rings_core::ecc::SecretKey;
use rings_node::prelude::rings_core::utils::get_epoch_ms;

/// Reassembly Profile.
#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum ReassemblyProfile {
    /// Production.
    Production,
    /// Constrained.
    Constrained,
}

impl ReassemblyProfile {
    /// Limits.
    pub(crate) fn limits(self) -> ReassemblyLimits {
        match self {
            Self::Production => ReassemblyLimits::production(),
            Self::Constrained => ReassemblyLimits::constrained(),
        }
    }
}

/// Parse a singular onion-exit service name from the CLI.
fn parse_onion_exit_service(raw: &str) -> Result<OnionServiceName, String> {
    OnionServiceName::parse(raw).map_err(|error| error.to_string())
}

/// Parse an `invoke<In,Out,L>` shape symbol from the CLI.
fn parse_onion_invoke_shape(raw: &str) -> Result<OnionInvokeShape, String> {
    OnionInvokeShape::parse(raw).map_err(|error| error.to_string())
}

/// Parse a canonical open `invoke` backend name from the CLI.
fn parse_onion_backend_name(raw: &str) -> Result<OnionBackendName, String> {
    OnionBackendName::parse(raw).map_err(|error| error.to_string())
}

/// Resolves a handshake payload argument that may be `-`, meaning "read it from stdin".
///
/// The base58-check offer/answer strings are long and awkward to pass inline, so the
/// manual-handshake subcommands accept `-` and consume stdin (trimmed) instead.
pub(crate) fn payload_arg_or_stdin(value: &str) -> anyhow::Result<String> {
    if value != "-" {
        return Ok(value.to_string());
    }

    let mut buf = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)
        .context("failed to read handshake payload from stdin")?;
    Ok(buf.trim().to_string())
}

/// Node Command.
#[derive(Subcommand, Debug)]
#[command(rename_all = "kebab-case")]
pub(crate) enum NodeCommand {
    /// Initializes a node with the given configuration.
    #[command(about = "Initializes a node with the given configuration.")]
    Init(InitCommand),
    /// Creates a new delegatee signing key.
    #[command(about = "Creates a new delegatee signing key.")]
    NewDelegation(NewDelegationCommand),
    /// Runs a foreground, composable Rings node.
    #[command(about = "Runs a foreground, composable Rings node.")]
    Run(Box<RunCommand>),
    /// Provides chat room-like functionality on the Rings Network.
    #[command(about = "Provides chat room-like functionality on the Rings Network.")]
    Pubsub(PubsubCommand),
    /// Connects to a remote peer.
    #[command(about = "Connects to a remote peer.", subcommand)]
    Connect(ConnectCommand),
    /// Manages peers on the network.
    #[command(about = "Manages peers on the network.", subcommand)]
    Peer(PeerCommand),
    /// Sends a message to another peer.
    #[command(about = "Sends a message to another peer.", subcommand)]
    Send(SendCommand),
    /// Registers or looks up a service on the network.
    #[command(about = "Registers or looks up a service on the network.", subcommand)]
    Service(ServiceCommand),
    /// Reads raw normalized elements of a DHT registry topic.
    #[command(
        about = "Reads raw normalized elements of a DHT registry topic.",
        subcommand
    )]
    Registry(RegistryCommand),
    /// Inspects onion exit descriptors or invokes 1-stage Kleisli onion loops.
    #[command(
        about = "Inspects onion exit descriptors or invokes 1-stage Kleisli onion loops.",
        subcommand
    )]
    Onion(OnionCommand),
    /// Show information of swarm. Include transport table, successors, predecessor, and finger table.
    #[command(
        about = "Show information of swarm. Include transport table, successors, predecessor, and finger table."
    )]
    Inspect(InspectCommand),
}

/// Config Args.
#[derive(Args, Debug)]
pub(crate) struct ConfigArgs {
    /// Config file location.
    #[arg(
        long,
        short = 'c',
        env,
        default_value = "~/.rings/config.yaml",
        help = "Config file location"
    )]
    pub config: String,
}

/// Init Command.
#[derive(Args, Debug)]
pub(crate) struct InitCommand {
    /// Delegation args.
    #[command(flatten)]
    pub(crate) delegation_args: DelegationArgs,

    /// The location of config file.
    #[arg(
        long,
        default_value = "~/.rings/config.yaml",
        help = "The location of config file"
    )]
    pub location: String,
}

/// New Delegation Command.
#[derive(Args, Debug)]
pub(crate) struct NewDelegationCommand {
    /// Delegation args.
    #[command(flatten)]
    pub(crate) delegation_args: DelegationArgs,
}

/// Run Command.
#[derive(Args, Debug)]
pub(crate) struct RunCommand {
    /// Start the native L3 TUN interface from the config's gateway section for this run; the section alone never starts it (rings init writes it with enabled: false).
    #[cfg(feature = "tun")]
    #[arg(
        long,
        alias = "tun",
        action = ArgAction::SetTrue,
        help = "Start the native L3 TUN interface from the config's gateway section for this run; the section alone never starts it (rings init writes it with enabled: false)",
        env
    )]
    pub gateway: bool,

    /// Rings node external api listen address. If not provided, use external_api_addr in config file or 127.0.0.1:50001.
    #[arg(
        long,
        help = "Rings node external api listen address. If not provided, use external_api_addr in config file or 127.0.0.1:50001",
        env
    )]
    pub external_api_addr: Option<String>,

    /// Rings node internal api listen port. If not provided, use internal_api_port in config file or 50000.
    #[arg(
        long,
        help = "Rings node internal api listen port. If not provided, use internal_api_port in config file or 50000"
    )]
    pub internal_api_port: Option<u16>,

    /// API Bearer token file guarding the internal API and the external status and registry reads; the external handshake (nodeDid, answerOffer) is public. Relative paths are resolved next to the node config file.
    #[arg(
        long,
        help = "API Bearer token file guarding the internal API and the external status and registry reads; the external handshake (nodeDid, answerOffer) is public. Relative paths are resolved next to the node config file",
        env
    )]
    pub api_token_path: Option<String>,

    /// Exact browser origin permitted to call the authenticated API; repeat as needed.
    #[arg(
        long = "api-allowed-origin",
        action = ArgAction::Append,
        help = "Exact browser origin permitted to call the authenticated API; repeat as needed",
        env,
        value_delimiter = ','
    )]
    pub api_allowed_origins: Vec<String>,

    /// Explicitly permit external_api_addr to bind a non-loopback address.
    #[arg(
        long,
        action = ArgAction::SetTrue,
        help = "Explicitly permit external_api_addr to bind a non-loopback address",
        env
    )]
    pub allow_remote_external_api: bool,

    /// ICE server list. If not provided, use ice_servers in config file or stun://stun.l.google.com:19302.
    #[arg(
        long,
        help = "ICE server list. If not provided, use ice_servers in config file or stun://stun.l.google.com:19302",
        env
    )]
    pub ice_servers: Option<String>,

    /// Stabilization interval in seconds. If not provided, use stabilize_interval in config file or 15.
    #[arg(
        long,
        help = "Stabilization interval in seconds. If not provided, use stabilize_interval in config file or 15",
        env
    )]
    pub stabilize_interval: Option<u64>,

    /// Seed document URL (file:// or http(s)://) whose peers join the managed bootstrap targets of the config's bootstrap section; the run redials each target through its HTTP endpoint whenever it stops being reachable through the overlay.
    #[arg(
        long,
        help = "Seed document URL (file:// or http(s)://) whose peers join the managed bootstrap targets of the config's bootstrap section; the run redials each target through its HTTP endpoint whenever it stops being reachable through the overlay",
        env
    )]
    pub bootstrap_seed: Option<String>,

    /// HTTP(S) proxy URL for remote JSON-RPC endpoints (seed and HTTP handshakes); local loopback RPC always bypasses proxies.
    #[arg(
        long,
        help = "HTTP(S) proxy URL for remote JSON-RPC endpoints (seed and HTTP handshakes); local loopback RPC always bypasses proxies",
        env
    )]
    pub remote_rpc_proxy_url: Option<String>,

    /// external ip address.
    #[arg(long, help = "external ip address", env)]
    pub external_ip: Option<String>,

    /// Minimum local UDP port used for transport candidate gathering. Must be paired with --udp-port-max.
    #[arg(
        long,
        alias = "webrtc-udp-port-min",
        help = "Minimum local UDP port used for transport candidate gathering. Must be paired with --udp-port-max.",
        env
    )]
    pub udp_port_min: Option<u16>,

    /// Maximum local UDP port used for transport candidate gathering. Must be paired with --udp-port-min.
    #[arg(
        long,
        alias = "webrtc-udp-port-max",
        help = "Maximum local UDP port used for transport candidate gathering. Must be paired with --udp-port-min.",
        env
    )]
    pub udp_port_max: Option<u16>,

    /// Storage files location. If not provided, use data_storage.path in config file or ~/.rings/data.
    #[arg(
        long,
        help = "Storage files location. If not provided, use data_storage.path in config file or ~/.rings/data",
        env
    )]
    pub storage_path: Option<String>,

    /// Storage capacity. If not provided, use data_storage.capacity in config file or 200000000.
    #[arg(
        long,
        default_value = "200000000",
        help = "Storage capacity. If not provided, use data_storage.capacity in config file or 200000000",
        env
    )]
    pub storage_capacity: Option<u32>,

    /// Inbound chunk reassembly memory profile.
    #[arg(
        long,
        value_enum,
        default_value = "production",
        env,
        help = "Inbound chunk reassembly memory profile"
    )]
    pub reassembly_profile: ReassemblyProfile,

    /// Advertise this node as an onion relay in the online-node registry.
    #[arg(
        long,
        action = ArgAction::SetTrue,
        help = "Advertise this node as an onion relay in the online-node registry",
        env
    )]
    pub advertise_onion_relay: bool,

    /// Advertise onion exit.
    #[cfg(feature = "exit")]
    #[arg(
        long,
        action = ArgAction::SetTrue,
        help = concat!(
            "Publish this node as an onion exit in the application-layer exit registry; ",
            "requires --advertise-onion-relay",
        ),
        env
    )]
    pub advertise_onion_exit: bool,

    /// Onion exit service to serve: tcp, https, or udp. May be repeated.
    #[cfg(feature = "exit")]
    #[arg(
        long,
        value_parser = parse_onion_exit_service,
        help = "Onion exit service to serve: tcp, https, or udp. May be repeated.",
        env
    )]
    pub onion_exit_service: Vec<OnionServiceName>,

    /// Allow-list target for onion exit policy. May be repeated.
    #[cfg(feature = "exit")]
    #[arg(
        long,
        help = "Allow-list target for onion exit policy. May be repeated.",
        env
    )]
    pub onion_exit_allow_target: Vec<String>,

    /// Deny-list target for onion exit policy. May be repeated.
    #[cfg(feature = "exit")]
    #[arg(
        long,
        help = "Deny-list target for onion exit policy. May be repeated.",
        env
    )]
    pub onion_exit_deny_target: Vec<String>,

    /// Maximum onion sessions this exit will serve.
    #[cfg(feature = "exit")]
    #[arg(long, help = "Maximum onion sessions this exit will serve", env)]
    pub onion_exit_max_sessions: Option<u32>,

    /// Maximum bytes per minute this exit will serve.
    #[cfg(feature = "exit")]
    #[arg(long, help = "Maximum bytes per minute this exit will serve", env)]
    pub onion_exit_max_bytes_per_minute: Option<u64>,

    /// Onion-exit registry heartbeat interval in seconds.
    #[cfg(feature = "exit")]
    #[arg(long, help = "Onion-exit registry heartbeat interval in seconds", env)]
    pub onion_exit_heartbeat_interval_secs: Option<u64>,

    /// Onion-exit registry descriptor TTL in seconds.
    #[cfg(feature = "exit")]
    #[arg(long, help = "Onion-exit registry descriptor TTL in seconds", env)]
    pub onion_exit_ttl_secs: Option<u64>,

    /// Bind a local HTTP CONNECT proxy that routes client TCP streams through onion exits, e.g. 127.0.0.1:18080.
    #[cfg(feature = "proxy")]
    #[arg(
        long,
        help = "Bind a local HTTP CONNECT proxy that routes client TCP streams through onion exits, e.g. 127.0.0.1:18080",
        env
    )]
    pub onion_http_proxy_addr: Option<String>,

    /// Maximum seconds to wait for one HTTP CONNECT header.
    #[cfg(feature = "proxy")]
    #[arg(
        long,
        help = "Maximum seconds to wait for one HTTP CONNECT header",
        env
    )]
    pub onion_http_proxy_header_timeout_secs: Option<u64>,

    /// Maximum concurrent local HTTP CONNECT proxy connections.
    #[cfg(feature = "proxy")]
    #[arg(
        long,
        help = "Maximum concurrent local HTTP CONNECT proxy connections",
        env
    )]
    pub onion_http_proxy_max_connections: Option<usize>,

    /// Config args.
    #[command(flatten)]
    pub(crate) config_args: ConfigArgs,
}

/// Client Args.
#[derive(Args, Debug)]
pub(crate) struct ClientArgs {
    /// rings-node endpoint url. If not provided, use endpoint_url in config file or http://127.0.0.1:50000.
    #[arg(
        long,
        short = 'u',
        help = "rings-node endpoint url. If not provided, use endpoint_url in config file or http://127.0.0.1:50000",
        env
    )]
    endpoint_url: Option<String>,

    /// API Bearer token file of the local node's internal API. Relative paths are resolved next to the node config file.
    #[arg(
        long,
        help = "API Bearer token file of the local node's internal API. Relative paths are resolved next to the node config file",
        env
    )]
    pub(crate) api_token_path: Option<String>,

    /// Config args.
    #[command(flatten)]
    pub(crate) config_args: ConfigArgs,
}

impl ClientArgs {
    /// New client.
    pub(crate) async fn new_client(&self) -> anyhow::Result<Client> {
        let c = config::Config::read_fs(&self.config_args.config)?;
        let endpoint_url = self.endpoint_url.as_ref().unwrap_or(&c.endpoint_url);
        let configured_path = self
            .api_token_path
            .as_deref()
            .or(c.api_token_path.as_deref());
        let token = load_api_token(&self.config_args.config, configured_path)?;
        Client::with_api_token(endpoint_url, token.into_secret())
    }
}

/// Delegation Args.
#[derive(Args, Debug)]
pub(crate) struct DelegationArgs {
    /// The location of delegatee_key file.
    #[arg(
        long,
        short = 's',
        default_value = "~/.rings/delegatee_key",
        help = "The location of delegatee_key file"
    )]
    pub delegatee_key: String,

    /// Your ecdsa_key. If not provided, a random key will be used.
    #[arg(
        long,
        short = 'k',
        help = "Your ecdsa_key. If not provided, a random key will be used"
    )]
    pub ecdsa_key: Option<SecretKey>,

    /// Read your ECDSA key from a file instead of passing it on the command line.
    #[arg(
        long = "key-file",
        value_name = "FILE",
        conflicts_with = "ecdsa_key",
        help = "Read your ECDSA key from a file instead of passing it on the command line"
    )]
    pub ecdsa_key_file: Option<String>,

    /// The ttl of delegation file in seconds; a node using it exits 25 s before it \                 ends, when it can send nothing more.
    #[arg(
        long,
        default_value = "2592000",
        help = "The ttl of delegation file in seconds; a node using it exits 25 s before it \
                ends, when it can send nothing more"
    )]
    pub ttl: u64,
}

impl DelegationArgs {
    /// New delegation then write to fs.
    pub(crate) fn new_delegation_then_write_to_fs(&self) -> anyhow::Result<&std::path::Path> {
        let key = self.load_or_create_key()?;
        let ssk =
            DelegateeKey::new_with_seckey_at(&key, self.ttl.saturating_mul(1000), get_epoch_ms())?;
        let ssk_path = std::path::Path::new(&self.delegatee_key);
        write_delegatee_key_atomically(ssk_path, &ssk)?;
        println!(
            "Your delegatee_key file has saved to: {}",
            ssk_path.display()
        );

        Ok(ssk_path)
    }

    /// Load or create key.
    fn load_or_create_key(&self) -> anyhow::Result<SecretKey> {
        if let Some(key) = &self.ecdsa_key {
            return Ok(key.clone());
        }

        if let Some(key_file) = &self.ecdsa_key_file {
            return read_secret_key_file(key_file);
        }

        let rand_key = SecretKey::random();
        println!("Your random ecdsa key is: {}", rand_key.to_string());
        Ok(rand_key)
    }
}

/// Read secret key file.
fn read_secret_key_file(path: &str) -> anyhow::Result<SecretKey> {
    rings_node::native::horizon::read_delegator_secret_key(path).map_err(Into::into)
}

/// Connect Command.
#[derive(Subcommand, Debug)]
#[command(rename_all = "kebab-case")]
pub(crate) enum ConnectCommand {
    /// Connects to a node using its URL.
    #[command(about = "Connects to a node using its URL.")]
    Node(ConnectUrlCommand),
    /// Connects to a node using its DID via DHT.
    #[command(about = "Connects to a node using its DID via DHT.")]
    Did(ConnectWithDidCommand),
    /// Connects to a node using its seed from a URL or file.
    #[command(about = "Connects to a node using its seed from a URL or file.")]
    Seed(ConnectWithSeedCommand),
    /// Creates a manual-handshake offer targeting a peer DID; prints the encoded offer.
    #[command(
        about = "Creates a manual-handshake offer targeting a peer DID; prints the encoded offer.",
        long_about = "Creates a manual-handshake offer targeting a peer DID and prints the encoded offer.\n\n\
                      Manual handshakes take three steps: `connect offer <peer-did>` -> peer runs \
                      `connect answer <offer>` -> offerer finishes with `connect accept <answer>`."
    )]
    Offer(ConnectOfferCommand),
    /// Answers a peer's offer; prints the encoded answer (or counter-offer on a simultaneous-offer tie-break).
    #[command(
        about = "Answers a peer's offer; prints the encoded answer (or counter-offer on a simultaneous-offer tie-break).",
        long_about = "Answers a peer's offer in the three-step manual handshake (`connect offer` -> \
                      `connect answer` -> `connect accept`) and prints the encoded reply payload to stdout \
                      with a status notice on stderr.\n\n\
                      Normally the reply is a responder answer (`ConnectStep::FinalAnswer`), which \
                      the offerer completes with `rings connect accept <answer>`.\n\n\
                      When both sides offer simultaneously and this node's pending offer prevails on the \
                      DID tie-break (glare), the printed payload is a counter-offer (`ConnectStep::InitialOffer`) \
                      instead of an answer: pass it to the peer so the peer runs \
                      `rings connect answer <counter-offer>`, then finish on this node with \
                      `rings connect accept <answer>`."
    )]
    Answer(ConnectAnswerCommand),
    /// Accepts a peer's answer, completing the manual handshake (if given a counter-offer, run `connect answer` instead).
    #[command(
        about = "Accepts a peer's answer, completing the manual handshake (if given a counter-offer, run `connect answer` instead).",
        long_about = "Accepts a peer's responder answer (`ConnectStep::FinalAnswer`), completing the \
                      three-step manual handshake (`connect offer` -> `connect answer` -> `connect accept`).\n\n\
                      If `connect answer` on the peer returned a counter-offer (`ConnectStep::InitialOffer`) \
                      because both nodes offered simultaneously and the peer won the DID tie-break, \
                      do not pass it to `connect accept`: run `rings connect answer <counter-offer>` \
                      on this node and return that answer to the peer's `rings connect accept`."
    )]
    Accept(ConnectAcceptCommand),
}

/// Connect Url Command.
#[derive(Args, Debug)]
pub(crate) struct ConnectUrlCommand {
    /// Client args.
    #[command(flatten)]
    pub(crate) client_args: ClientArgs,

    /// Node url.
    pub(crate) node_url: String,

    /// Bearer token file for a remote peer that gates its handshake behind its token; not needed by default, since the external handshake (nodeDid, answerOffer) is public.
    #[arg(
        long,
        help = "Bearer token file for a remote peer that gates its handshake behind its token; not needed by default, since the external handshake (nodeDid, answerOffer) is public",
        env = "RINGS_REMOTE_API_TOKEN_FILE"
    )]
    pub(crate) remote_api_token_file: Option<String>,
}

/// Connect With Did Command.
#[derive(Args, Debug)]
pub(crate) struct ConnectWithDidCommand {
    /// Client args.
    #[command(flatten)]
    pub(crate) client_args: ClientArgs,

    /// Did.
    pub(crate) did: String,
}

/// Connect With Seed Command.
#[derive(Args, Debug)]
pub(crate) struct ConnectWithSeedCommand {
    /// Client args.
    #[command(flatten)]
    pub(crate) client_args: ClientArgs,

    /// Source.
    pub(crate) source: String,
}

/// Connect Offer Command.
#[derive(Args, Debug)]
pub(crate) struct ConnectOfferCommand {
    /// Client args.
    #[command(flatten)]
    pub(crate) client_args: ClientArgs,

    /// DID of the peer this offer targets.
    pub(crate) did: String,
}

/// Connect Answer Command.
#[derive(Args, Debug)]
pub(crate) struct ConnectAnswerCommand {
    /// Client args.
    #[command(flatten)]
    pub(crate) client_args: ClientArgs,

    /// Encoded offer produced by the peer's `connect offer`, or `-` to read it from stdin.
    pub(crate) offer: String,
}

/// Connect Accept Command.
#[derive(Args, Debug)]
pub(crate) struct ConnectAcceptCommand {
    /// Client args.
    #[command(flatten)]
    pub(crate) client_args: ClientArgs,

    /// Encoded answer produced by the peer's `connect answer`, or `-` to read it from stdin.
    pub(crate) answer: String,
}

/// Peer Command.
#[derive(Subcommand, Debug)]
#[command(rename_all = "kebab-case")]
pub(crate) enum PeerCommand {
    /// List peers.
    #[command(about = "List peers")]
    List(PeerListCommand),
    /// Disconnect peer.
    #[command(about = "Disconnect peer")]
    Disconnect(PeerDisconnectCommand),
}

/// Peer List Command.
#[derive(Args, Debug)]
pub(crate) struct PeerListCommand {
    /// Client args.
    #[command(flatten)]
    pub(crate) client_args: ClientArgs,
}

/// Peer Disconnect Command.
#[derive(Args, Debug)]
pub(crate) struct PeerDisconnectCommand {
    /// Client args.
    #[command(flatten)]
    pub(crate) client_args: ClientArgs,

    /// Address.
    pub(crate) address: String,
}

/// Send Command.
#[derive(Subcommand, Debug)]
#[command(rename_all = "kebab-case")]
pub(crate) enum SendCommand {
    /// Sends a namespaced message to a peer.
    #[command(about = "Sends a namespaced message to a peer.")]
    Message(SendMessageCommand),
}

/// Pubsub Command.
#[derive(Args, Debug)]
pub(crate) struct PubsubCommand {
    /// Client args.
    #[command(flatten)]
    pub(crate) client_args: ClientArgs,
    /// Topic.
    pub(crate) topic: String,
}

/// Send Message Command.
#[derive(Args, Debug)]
pub(crate) struct SendMessageCommand {
    /// Client args.
    #[command(flatten)]
    pub(crate) client_args: ClientArgs,
    /// To did.
    pub(crate) to_did: String,
    /// Namespace.
    pub(crate) namespace: String,
    /// Data.
    pub(crate) data: String,
}

/// Service Command.
#[derive(Subcommand, Debug)]
#[command(rename_all = "kebab-case")]
pub(crate) enum ServiceCommand {
    /// Register.
    Register(ServiceRegisterCommand),
    /// Lookup.
    Lookup(ServiceLookupCommand),
}

/// Service Register Command.
#[derive(Args, Debug)]
pub(crate) struct ServiceRegisterCommand {
    /// Client args.
    #[command(flatten)]
    pub(crate) client_args: ClientArgs,

    /// Name.
    pub(crate) name: String,
}

/// Service Lookup Command.
#[derive(Args, Debug)]
pub(crate) struct ServiceLookupCommand {
    /// Client args.
    #[command(flatten)]
    pub(crate) client_args: ClientArgs,

    /// Name.
    pub(crate) name: String,
}

/// Inspect Command.
#[derive(Args, Debug)]
pub(crate) struct InspectCommand {
    /// Client args.
    #[command(flatten)]
    pub(crate) client_args: ClientArgs,
}

/// Registry Command.
#[derive(Subcommand, Debug)]
#[command(rename_all = "kebab-case")]
pub(crate) enum RegistryCommand {
    /// Reads raw normalized elements of a DHT registry topic (`lookupRegistry`).
    #[command(about = "Reads raw normalized elements of a DHT registry topic (`lookupRegistry`).")]
    Lookup(RegistryLookupCommand),
}

/// Registry Lookup Command.
#[derive(Args, Debug)]
pub(crate) struct RegistryLookupCommand {
    /// Client args.
    #[command(flatten)]
    pub(crate) client_args: ClientArgs,

    /// DHT registry topic name (for example `online_nodes`, `onion_exits`, `onion_invokes`).
    pub(crate) topic: String,

    /// Format the registry snapshot as pretty-printed JSON.
    #[arg(
        long,
        action = ArgAction::SetTrue,
        help = "Format the registry snapshot as pretty-printed JSON"
    )]
    pub(crate) json: bool,
}

/// Onion Command.
#[derive(Subcommand, Debug)]
#[command(rename_all = "kebab-case")]
pub(crate) enum OnionCommand {
    /// Lists signed onion-exit descriptors advertised on the overlay (`lookupOnionExits`).
    #[command(
        about = "Lists signed onion-exit descriptors advertised on the overlay (`lookupOnionExits`)."
    )]
    Exits(OnionExitsCommand),
    /// Evaluates a 1-stage Kleisli `invoke` loop over a guard-closed Sphinx circuit (`onionInvoke`).
    #[command(
        about = "Evaluates a 1-stage Kleisli `invoke` loop over a guard-closed Sphinx circuit (`onionInvoke`)."
    )]
    Invoke(OnionInvokeCommand),
}

/// Onion Exits Command.
#[derive(Args, Debug)]
pub(crate) struct OnionExitsCommand {
    /// Client args.
    #[command(flatten)]
    pub(crate) client_args: ClientArgs,

    /// Optional world-facing exit service filter: tcp, https, or udp.
    #[arg(
        long,
        value_parser = parse_onion_exit_service,
        help = "Optional world-facing exit service filter: tcp, https, or udp"
    )]
    pub(crate) service: Option<OnionServiceName>,

    /// Include expired descriptors still held in local storage.
    #[arg(
        long,
        action = ArgAction::SetTrue,
        help = "Include expired descriptors still held in local storage"
    )]
    pub(crate) include_expired: bool,

    /// Format the exit descriptor list as pretty-printed JSON.
    #[arg(
        long,
        action = ArgAction::SetTrue,
        help = "Format the exit descriptor list as pretty-printed JSON"
    )]
    pub(crate) json: bool,
}

/// Onion Invoke Command.
#[derive(Args, Debug)]
pub(crate) struct OnionInvokeCommand {
    /// Client args.
    #[command(flatten)]
    pub(crate) client_args: ClientArgs,

    /// Closed invoke shape symbol, e.g. `invoke<64,1024,500ms>`.
    #[arg(
        long,
        value_parser = parse_onion_invoke_shape,
        help = "Closed invoke shape symbol, e.g. `invoke<64,1024,500ms>`"
    )]
    pub(crate) shape: OnionInvokeShape,

    /// Canonical open backend name, e.g. `echo.test`.
    #[arg(
        long,
        value_parser = parse_onion_backend_name,
        help = "Canonical open backend name, e.g. `echo.test`"
    )]
    pub(crate) backend: OnionBackendName,

    /// Base64-encoded fixed-width input frame (empty for `0`-byte Unit input).
    #[arg(
        long,
        default_value = "",
        help = "Base64-encoded fixed-width input frame (empty for `0`-byte Unit input)"
    )]
    pub(crate) input_base64: String,

    /// Optional base64-encoded inline constants (at most 61 bytes).
    #[arg(
        long,
        help = "Optional base64-encoded inline constants (at most 61 bytes)"
    )]
    pub(crate) constants_base64: Option<String>,

    /// Optional eligible stage host DID allowlist; may be repeated.
    #[arg(
        long = "did",
        action = ArgAction::Append,
        help = "Optional eligible stage host DID allowlist; may be repeated"
    )]
    pub(crate) eligible_dids: Vec<Did>,

    /// Optional caller timeout in milliseconds.
    #[arg(long, help = "Optional caller timeout in milliseconds")]
    pub(crate) timeout_ms: Option<u64>,

    /// Format the full `OnionInvokeRpcResponse` as pretty-printed JSON instead of raw base64 output.
    #[arg(
        long,
        action = ArgAction::SetTrue,
        help = "Format the full `OnionInvokeRpcResponse` as pretty-printed JSON instead of raw base64 output"
    )]
    pub(crate) json: bool,
}
