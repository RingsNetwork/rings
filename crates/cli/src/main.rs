//! Unified Rings Network command-line entrypoint (`rings-cli`).

#[cfg(not(any(feature = "node", feature = "tui", feature = "turn")))]
compile_error!("rings-cli requires at least one feature: `node`, `tui`, or `turn`");

#[cfg(feature = "node")]
use anyhow::Context;
use clap::Parser;
#[cfg(feature = "node")]
use cli::payload_arg_or_stdin;
use cli::Cli;
#[cfg(feature = "node")]
use cli::ClientArgs;
use cli::Command;
#[cfg(feature = "node")]
use cli::ConnectCommand;
#[cfg(feature = "node")]
use cli::OnionCommand;
#[cfg(feature = "node")]
use cli::PeerCommand;
#[cfg(feature = "node")]
use cli::RegistryCommand;
#[cfg(feature = "node")]
use cli::RunCommand;
#[cfg(feature = "node")]
use cli::SendCommand;
#[cfg(feature = "node")]
use cli::ServiceCommand;
#[cfg(feature = "turn")]
use cli::TurnSubcommand;
#[cfg(feature = "node")]
use futures::pin_mut;
#[cfg(feature = "node")]
use futures::StreamExt;
#[cfg(feature = "node")]
use rings_node::logging::init_logging;
#[cfg(feature = "node")]
use rings_node::native::api_auth::load_api_token_file;
#[cfg(feature = "node")]
use rings_node::native::api_auth::load_or_create_api_token;
#[cfg(feature = "node")]
use rings_node::native::config;
#[cfg(feature = "node")]
use rings_node::native::daemon::run_foreground_node;
#[cfg(feature = "node")]
use rings_node::native::daemon::NativeNodeRunOptions;
#[cfg(feature = "node")]
use rings_node::onion::OnionExitTarget;
#[cfg(feature = "node")]
use rings_node::provider::OnionInvokeRpcRequest;
#[cfg(feature = "node")]
use rings_node::seed::Seed;
#[cfg(feature = "node")]
use rings_node::util::loader::ResourceLoader;
#[cfg(feature = "node")]
use tokio::io;
#[cfg(feature = "node")]
use tokio::io::AsyncBufReadExt;

/// The command line: the top-level parser, its subcommands and their arguments.
mod cli;
#[cfg(feature = "node")]
mod node_cli;

/// Run the node in the foreground until a signal or a service stops it.
#[cfg(feature = "node")]
async fn foreground_run(mut args: RunCommand) -> anyhow::Result<()> {
    let config_path = args.config_args.config.clone();
    let mut c = config::Config::read_fs(&config_path)?;
    apply_run_overrides(&mut c, &mut args, &config_path).await?;
    let mut options = NativeNodeRunOptions::new(config_path, c);
    options.storage_path = args.storage_path;
    options.storage_capacity = args.storage_capacity;
    options.reassembly_limits = args.reassembly_profile.limits();
    options.api_token_path_override = args.api_token_path;
    options.api_allowed_origins_override = args.api_allowed_origins;
    options.allow_remote_external_api_override = args.allow_remote_external_api;
    run_foreground_node(options, ()).await
}

/// Apply the run's command-line overrides to the configuration read from `config_path`.
#[cfg(feature = "node")]
async fn apply_run_overrides(
    c: &mut config::Config,
    args: &mut RunCommand,
    config_path: &str,
) -> anyhow::Result<()> {
    if let Some(ice_servers) = args.ice_servers.take() {
        c.ice_servers = ice_servers;
    }
    if let Some(external_ip) = args.external_ip.take() {
        c.external_ip = Some(external_ip);
    }
    if args.udp_port_min.is_some() {
        c.udp_port_min = args.udp_port_min;
    }
    if args.udp_port_max.is_some() {
        c.udp_port_max = args.udp_port_max;
    }
    if let Some(stabilize_interval) = args.stabilize_interval.take() {
        c.stabilize_interval = stabilize_interval;
    }
    if let Some(source) = args.bootstrap_seed.take() {
        let seed = Seed::load(source.as_str())
            .await
            .with_context(|| format!("loading bootstrap seed {source}"))?;
        c.bootstrap.peers.extend(seed.peers);
    }
    if let Some(proxy_url) = args.remote_rpc_proxy_url.take() {
        c.remote_rpc_proxy_url = Some(proxy_url);
    }
    if let Some(external_api_addr) = args.external_api_addr.take() {
        c.external_api_addr = external_api_addr;
    }
    if let Some(internal_api_port) = args.internal_api_port.take() {
        c.internal_api_port = internal_api_port;
    }
    if args.advertise_onion_relay {
        c.advertise_onion_relay = true;
    }
    if args.advertise_onion_exit {
        c.advertise_onion_exit = true;
    }
    if !args.onion_exit_service.is_empty() {
        c.onion_exit_services = std::mem::take(&mut args.onion_exit_service);
    }
    if !args.onion_exit_allow_target.is_empty() {
        c.onion_exit_policy.allowed_targets =
            parse_onion_exit_targets(std::mem::take(&mut args.onion_exit_allow_target))?;
    }
    if !args.onion_exit_deny_target.is_empty() {
        c.onion_exit_policy.denied_targets =
            parse_onion_exit_targets(std::mem::take(&mut args.onion_exit_deny_target))?;
    }
    if let Some(max_sessions) = args.onion_exit_max_sessions.take() {
        c.onion_exit_policy.max_sessions = max_sessions;
    }
    if let Some(max_bytes_per_minute) = args.onion_exit_max_bytes_per_minute.take() {
        c.onion_exit_policy.max_bytes_per_minute = max_bytes_per_minute;
    }
    if let Some(interval_secs) = args.onion_exit_heartbeat_interval_secs.take() {
        c.onion_exit_heartbeat_interval_secs = interval_secs;
    }
    if let Some(ttl_secs) = args.onion_exit_ttl_secs.take() {
        c.onion_exit_ttl_secs = ttl_secs;
    }
    #[cfg(feature = "proxy")]
    if let Some(addr) = args.onion_http_proxy_addr.take() {
        c.onion_http_proxy_addr = Some(addr);
    }
    #[cfg(feature = "proxy")]
    if let Some(timeout_secs) = args.onion_http_proxy_header_timeout_secs.take() {
        c.onion_http_proxy_header_timeout_secs = timeout_secs;
    }
    #[cfg(feature = "proxy")]
    if let Some(max_connections) = args.onion_http_proxy_max_connections.take() {
        c.onion_http_proxy_max_connections = max_connections;
    }
    #[cfg(feature = "tun")]
    if args.gateway {
        let Some(gateway) = c.gateway.as_mut() else {
            anyhow::bail!(
                "--gateway requires a gateway section in {config_path}; `rings init` writes one \
                 into a new config file, or append this to the existing file:\n{}",
                config::NativeGatewayConfig::disabled_default().to_yaml_section()?
            );
        };
        gateway.enabled = true;
    }
    #[cfg(not(feature = "tun"))]
    let _ = config_path;
    Ok(())
}

#[cfg(feature = "node")]
fn parse_onion_exit_targets(targets: Vec<String>) -> anyhow::Result<Vec<OnionExitTarget>> {
    let mut parsed = Vec::with_capacity(targets.len());
    for target in targets {
        parsed.push(OnionExitTarget::parse(target)?);
    }
    Ok(parsed)
}

#[cfg(feature = "node")]
async fn pubsub_run(client_args: ClientArgs, topic: String) -> anyhow::Result<()> {
    let mut stdin = io::BufReader::new(io::stdin()).lines();

    let client = client_args.new_client().await?;
    let stream = client.subscribe_topic(topic.clone()).await;
    pin_mut!(stream);

    loop {
        tokio::select! {
            line = stdin.next_line() => {
                match line? {
                    Some(line) => {
                        client.publish_message_to_topic(&topic, &line).await?;
                    }
                    None => return Ok(()),
                }
            }
            msg = stream.next() => {
                match msg {
                    Some(msg) => println!("{msg}"),
                    None => return Ok(()),
                }
            }
        }
    }
}

#[cfg(feature = "node")]
fn manages_own_logging(command: &Command) -> bool {
    match command {
        #[cfg(feature = "tui")]
        Command::Tui(_) => true,
        #[cfg(feature = "turn")]
        Command::Turn(_) => true,
        _ => false,
    }
}

fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();

    let cli = Cli::parse();
    #[cfg(feature = "node")]
    if !manages_own_logging(&cli.command) {
        init_logging(cli.log_level);
    }
    let runtime = cli.runtime.build()?;
    runtime.block_on(run(cli))
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    match cli.command {
        #[cfg(feature = "node")]
        Command::Run(args) => foreground_run(*args).await,
        #[cfg(feature = "node")]
        Command::Pubsub(args) => pubsub_run(args.client_args, args.topic).await,
        #[cfg(feature = "node")]
        Command::Connect(ConnectCommand::Node(args)) => {
            let remote_api_token = args
                .remote_api_token_file
                .as_deref()
                .map(load_api_token_file)
                .transpose()?
                .map(|token| token.into_secret());
            args.client_args
                .new_client()
                .await?
                .connect_peer_via_http_with_token(args.node_url.as_str(), remote_api_token)
                .await?
                .display();
            Ok(())
        }
        #[cfg(feature = "node")]
        Command::Connect(ConnectCommand::Did(args)) => {
            args.client_args
                .new_client()
                .await?
                .connect_with_did(args.did.as_str())
                .await?
                .display();
            Ok(())
        }
        #[cfg(feature = "node")]
        Command::Connect(ConnectCommand::Seed(args)) => {
            args.client_args
                .new_client()
                .await?
                .connect_with_seed(args.source.as_str())
                .await?
                .display();
            Ok(())
        }
        #[cfg(feature = "node")]
        Command::Connect(ConnectCommand::Offer(args)) => {
            args.client_args
                .new_client()
                .await?
                .create_offer(args.did.as_str())
                .await?
                .display();
            Ok(())
        }
        #[cfg(feature = "node")]
        Command::Connect(ConnectCommand::Answer(args)) => {
            let offer = payload_arg_or_stdin(args.offer.as_str())?;
            args.client_args
                .new_client()
                .await?
                .answer_offer(offer.as_str())
                .await?
                .display();
            Ok(())
        }
        #[cfg(feature = "node")]
        Command::Connect(ConnectCommand::Accept(args)) => {
            let answer = payload_arg_or_stdin(args.answer.as_str())?;
            args.client_args
                .new_client()
                .await?
                .accept_answer(answer.as_str())
                .await?
                .display();
            Ok(())
        }
        #[cfg(feature = "node")]
        Command::Peer(PeerCommand::List(args)) => {
            args.client_args
                .new_client()
                .await?
                .list_peers()
                .await?
                .display();
            Ok(())
        }
        #[cfg(feature = "node")]
        Command::Peer(PeerCommand::Disconnect(args)) => {
            args.client_args
                .new_client()
                .await?
                .disconnect(args.address.as_str())
                .await?
                .display();
            Ok(())
        }
        #[cfg(feature = "node")]
        Command::Send(SendCommand::Message(args)) => {
            args.client_args
                .new_client()
                .await?
                .send_message(
                    args.to_did.as_str(),
                    args.namespace.as_str(),
                    args.data.as_str(),
                )
                .await?
                .display();
            Ok(())
        }
        #[cfg(feature = "node")]
        Command::Service(ServiceCommand::Register(args)) => {
            args.client_args
                .new_client()
                .await?
                .register_service(args.name.as_str())
                .await?
                .display();
            Ok(())
        }
        #[cfg(feature = "node")]
        Command::Service(ServiceCommand::Lookup(args)) => {
            args.client_args
                .new_client()
                .await?
                .lookup_service(args.name.as_str())
                .await?
                .display();
            Ok(())
        }
        #[cfg(feature = "node")]
        Command::Registry(RegistryCommand::Lookup(args)) => {
            args.client_args
                .new_client()
                .await?
                .lookup_registry(args.topic.as_str(), args.json)
                .await?
                .display();
            Ok(())
        }
        #[cfg(feature = "node")]
        Command::Onion(OnionCommand::Exits(args)) => {
            let service = args.service.as_ref().map(|svc| svc.as_str());
            args.client_args
                .new_client()
                .await?
                .lookup_onion_exits(service, args.include_expired, args.json)
                .await?
                .display();
            Ok(())
        }
        #[cfg(feature = "node")]
        Command::Onion(OnionCommand::Invoke(args)) => {
            let eligible_dids = (!args.eligible_dids.is_empty()).then_some(args.eligible_dids);
            let req = OnionInvokeRpcRequest {
                shape: args.shape,
                backend: args.backend,
                constants_base64: args.constants_base64,
                input_base64: args.input_base64,
                eligible_dids,
                eligible_stages: None,
                timeout_ms: args.timeout_ms,
            };
            args.client_args
                .new_client()
                .await?
                .onion_invoke(&req, args.json)
                .await?
                .display();
            Ok(())
        }
        #[cfg(feature = "node")]
        Command::Init(args) => {
            let delegatee_key_path = args.delegation_args.new_delegation_then_write_to_fs()?;
            let stored_key_path =
                config::Config::key_path_for_config(delegatee_key_path, &args.location)?;
            let config = config::Config::new(stored_key_path);
            let p = config.write_fs(&args.location)?;
            load_or_create_api_token(&p, config.api_token_path.as_deref())?;
            println!("Your config file has saved to: {p}");
            println!("API authentication token file initialized.");
            Ok(())
        }
        #[cfg(feature = "node")]
        Command::NewDelegation(args) => {
            args.delegation_args.new_delegation_then_write_to_fs()?;
            Ok(())
        }
        #[cfg(feature = "node")]
        Command::Inspect(args) => {
            args.client_args
                .new_client()
                .await?
                .inspect()
                .await?
                .display();
            Ok(())
        }
        #[cfg(feature = "tui")]
        Command::Tui(args) => rings_tui::run_from_args(*args)
            .await
            .map_err(|error| anyhow::anyhow!("{error}")),
        #[cfg(feature = "turn")]
        Command::Turn(TurnSubcommand::Server(args)) => rings_turn::cli::run_server(*args)
            .await
            .map_err(|error| anyhow::anyhow!("{error}")),
        #[cfg(feature = "turn")]
        Command::Turn(TurnSubcommand::Mint(args)) => {
            rings_turn::cli::run_mint(&args).map_err(|error| anyhow::anyhow!("{error}"))
        }
        #[cfg(feature = "turn")]
        Command::Turn(TurnSubcommand::Service(cmd)) => {
            rings_turn_service::cli::run_command(cmd).await
        }
    }
}

#[cfg(all(test, feature = "node"))]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    use clap::CommandFactory;
    use clap::FromArgMatches;
    use rings_node::logging::LogLevel;
    use rings_node::native::daemon::await_foreground_exit_with_signal;
    use rings_node::native::daemon::await_gateway_startup;
    use rings_node::native::daemon::await_task_cleanup;
    use rings_node::native::daemon::spawn_processor;
    use rings_node::native::daemon::start_gateway;
    use rings_node::native::daemon::OwnedTask;
    use rings_node::processor::ProcessorBuilder;
    use rings_node::processor::ProcessorConfig;
    use tokio::task::JoinSet;

    use super::Cli;

    fn parse_without_log_level_env<const N: usize>(args: [&str; N]) -> Result<Cli, clap::Error> {
        let matches = Cli::command()
            .mut_arg("log_level", |arg| arg.env(None::<&'static str>))
            .try_get_matches_from(args)?;
        Cli::from_arg_matches(&matches)
    }

    #[test]
    fn test_cli_default_log_level_is_error() {
        let parsed =
            parse_without_log_level_env(["rings", "--runtime", "current-thread", "new-delegation"]);

        assert!(matches!(
            parsed,
            Ok(Cli {
                log_level: LogLevel::Error,
                ..
            })
        ));
    }

    #[test]
    fn test_cli_explicit_log_level_overrides_default() {
        let parsed = parse_without_log_level_env([
            "rings",
            "--log-level",
            "debug",
            "--runtime",
            "current-thread",
            "new-delegation",
        ]);

        assert!(matches!(
            parsed,
            Ok(Cli {
                log_level: LogLevel::Debug,
                ..
            })
        ));
    }

    #[test]
    fn test_cli_parses_registry_and_onion_subcommands() {
        let reg =
            parse_without_log_level_env(["rings", "registry", "lookup", "turn_services", "--json"]);
        assert!(matches!(
            reg,
            Ok(Cli {
                command: super::Command::Registry(super::RegistryCommand::Lookup(args)),
                ..
            }) if args.topic == "turn_services" && args.json
        ));

        let exits = parse_without_log_level_env([
            "rings",
            "onion",
            "exits",
            "--service",
            "udp",
            "--include-expired",
            "--json",
        ]);
        assert!(matches!(
            exits,
            Ok(Cli {
                command: super::Command::Onion(super::OnionCommand::Exits(args)),
                ..
            }) if args.include_expired && args.json && args.service.as_ref().map(|s| s.as_str()) == Some("udp")
        ));

        let invoke = parse_without_log_level_env([
            "rings",
            "onion",
            "invoke",
            "--shape",
            "invoke<64,1024,500ms>",
            "--backend",
            "turn.ticket",
            "--input-base64",
            "AAAA",
            "--timeout-ms",
            "5000",
            "--json",
        ]);
        assert!(matches!(
            invoke,
            Ok(Cli {
                command: super::Command::Onion(super::OnionCommand::Invoke(args)),
                ..
            }) if args.backend.as_str() == "turn.ticket" && args.timeout_ms == Some(5000) && args.json
        ));
    }

    #[tokio::test]
    async fn processor_cleanup_gets_a_cooperative_stop_window() {
        let stop = rings_node::prelude::StopSource::new();
        let token = stop.token();
        let flushed = Arc::new(AtomicBool::new(false));
        let task_flushed = Arc::clone(&flushed);
        let mut task = OwnedTask::spawn(async move {
            token.stopped().await;
            task_flushed.store(true, Ordering::Release);
            Ok(())
        });
        stop.request_stop();

        let cleanup = await_task_cleanup(&mut task, "test processor cleanup").await;

        assert!(cleanup.is_ok());
        assert!(flushed.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn foreground_shutdown_closes_processor_network() -> anyhow::Result<()> {
        let key = rings_node::prelude::rings_core::ecc::SecretKey::random();
        let delegatee_key =
            rings_node::prelude::rings_core::delegation::DelegateeKey::new_with_seckey(&key)?;
        let processor_config =
            ProcessorConfig::new(0, "stun://127.0.0.1:3478".to_string(), delegatee_key, 200)
                .dht_virtual_nodes(0);
        let replay = Box::new(rings_node::prelude::rings_core::storage::MemStorage::new());
        let processor = Arc::new(
            ProcessorBuilder::from_config(&processor_config)?
                .replay_storage(replay)
                .build()?,
        );
        let stop = rings_node::prelude::StopSource::new();
        let mut tasks = JoinSet::new();
        let task_stop = stop.token();
        tasks.spawn(async move {
            task_stop.stopped().await;
            Ok(())
        });
        let gateway_task = start_gateway(None, stop.token()).await?;
        let processor_task = spawn_processor(Arc::clone(&processor), stop.token());
        let swarm = Arc::clone(&processor.swarm);

        await_foreground_exit_with_signal(
            async { Ok(()) },
            stop,
            tasks,
            gateway_task,
            processor_task,
            processor,
            false,
            &mut (),
        )
        .await?;

        let peer = rings_node::prelude::rings_core::ecc::SecretKey::random()
            .address()
            .into();
        assert!(matches!(
            swarm.create_offer(peer).await,
            Err(rings_node::prelude::rings_core::error::Error::SwarmClosed)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn gateway_startup_barrier_reports_early_failure() {
        let (started, startup) = tokio::sync::oneshot::channel();
        drop(started);
        let mut task = OwnedTask::spawn(async {
            Err(anyhow::anyhow!("gateway activation failed before startup"))
        });

        let result = await_gateway_startup(true, startup, &mut task).await;

        assert!(matches!(
            result,
            Err(error) if error.to_string().contains("activation failed before startup")
        ));
    }

    #[tokio::test]
    async fn test_run_remote_rpc_proxy_url_override_applies_to_config() {
        let parsed = parse_without_log_level_env([
            "rings",
            "run",
            "--remote-rpc-proxy-url",
            "http://127.0.0.1:18080",
        ]);
        let mut cfg = super::config::Config::new("delegatee_key");
        assert_eq!(cfg.remote_rpc_proxy_url, None);

        if let Ok(Cli {
            command: super::Command::Run(mut run_args),
            ..
        }) = parsed
        {
            assert!(
                super::apply_run_overrides(&mut cfg, &mut run_args, "config.yaml")
                    .await
                    .is_ok()
            );
        }
        assert_eq!(
            cfg.remote_rpc_proxy_url.as_deref(),
            Some("http://127.0.0.1:18080")
        );
    }

    #[test]
    fn test_connect_answer_and_accept_help_describes_counter_offer_flow() {
        let mut cmd = Cli::command();
        let connect = cmd.find_subcommand_mut("connect");
        assert!(connect.is_some());
        if let Some(connect) = connect {
            let answer_help = connect
                .find_subcommand_mut("answer")
                .map(|sub| sub.render_long_help().to_string())
                .unwrap_or_default();
            assert!(
                answer_help.contains("counter-offer"),
                "connect answer help should explain counter-offer: {answer_help}"
            );
            assert!(
                answer_help.contains("connect accept"),
                "connect answer help should mention connect accept: {answer_help}"
            );

            let accept_help = connect
                .find_subcommand_mut("accept")
                .map(|sub| sub.render_long_help().to_string())
                .unwrap_or_default();
            assert!(
                accept_help.contains("counter-offer"),
                "connect accept help should explain counter-offer: {accept_help}"
            );
            assert!(
                accept_help.contains("connect answer"),
                "connect accept help should point to connect answer: {accept_help}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_raise_nofile_soft_limit_reaches_recommended_minimum() {
        use rings_node::native::daemon::raise_nofile_soft_limit;
        use rings_node::native::daemon::MIN_RECOMMENDED_NOFILE_SOFT_LIMIT;

        let limits = raise_nofile_soft_limit();
        assert!(limits.is_some());
        if let Some((soft, hard)) = limits {
            assert!(soft <= hard);
            if hard >= MIN_RECOMMENDED_NOFILE_SOFT_LIMIT {
                assert!(
                    soft >= MIN_RECOMMENDED_NOFILE_SOFT_LIMIT,
                    "expected soft RLIMIT_NOFILE ({soft}) >= {MIN_RECOMMENDED_NOFILE_SOFT_LIMIT} when hard limit is {hard}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_install_script_and_contrib_service_definitions() {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let repo_root = manifest_dir.parent().and_then(std::path::Path::parent);
        assert!(repo_root.is_some());
        if let Some(repo_root) = repo_root {
            let script = repo_root.join("scripts/test-install.sh");
            let output = std::process::Command::new("sh")
                .arg(script.as_os_str())
                .output();
            assert!(output.is_ok());
            if let Ok(output) = output {
                assert!(
                    output.status.success(),
                    "scripts/test-install.sh failed:\nstdout: {}\nstderr: {}",
                    String::from_utf8_lossy(output.stdout.as_slice()),
                    String::from_utf8_lossy(output.stderr.as_slice())
                );
            }
        }
    }
}

#[cfg(all(test, any(feature = "tui", feature = "turn")))]
mod feature_cli_tests {
    use clap::Parser;

    use super::Cli;
    use super::Command;

    #[cfg(feature = "tui")]
    #[test]
    fn tui_subcommand_parses() {
        let parsed = Cli::try_parse_from(["rings", "tui", "--config", "/tmp/rings.yaml"]);
        assert!(matches!(
            parsed,
            Ok(Cli {
                command: Command::Tui(_),
                ..
            })
        ));
    }

    #[cfg(feature = "turn")]
    #[test]
    fn turn_subcommands_parse() {
        let server = Cli::try_parse_from(["rings", "turn", "server", "--listen", "127.0.0.1:3478"]);
        assert!(matches!(
            server,
            Ok(Cli {
                command: Command::Turn(super::TurnSubcommand::Server(_)),
                ..
            })
        ));

        let lookup = Cli::try_parse_from(["rings", "turn", "lookup", "--json"]);
        assert!(matches!(
            lookup,
            Ok(Cli {
                command: Command::Turn(super::TurnSubcommand::Service(
                    rings_turn_service::cli::Commands::Lookup(_)
                )),
                ..
            })
        ));

        let ticket = Cli::try_parse_from(["rings", "turn", "ticket", "--ttl-secs", "30", "--json"]);
        assert!(matches!(
            ticket,
            Ok(Cli {
                command: Command::Turn(super::TurnSubcommand::Service(
                    rings_turn_service::cli::Commands::Ticket(_)
                )),
                ..
            })
        ));
    }
}
