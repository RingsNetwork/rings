#![doc = include_str!("../README.md")]
#![deny(missing_docs)]
#![deny(clippy::missing_docs_in_private_items)]
#![cfg_attr(
    test,
    allow(
        clippy::allow_attributes,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::missing_docs_in_private_items,
        clippy::panic,
        clippy::unwrap_used
    )
)]

#[cfg(all(feature = "cli", not(target_family = "wasm")))]
pub mod cli;
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
mod daemon;
mod descriptor;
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
mod tests;
#[cfg(all(
    test,
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
mod tests_phase_b;
mod ticket;

#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
pub use daemon::run_turn_service_daemon;
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
pub use daemon::TurnServiceConfig;
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
pub use daemon::TurnServiceDaemonConfig;
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
pub use daemon::TurnServiceDaemonError;
pub use descriptor::announce_turn_service;
pub use descriptor::decode_turn_services_from_registry_response;
pub use descriptor::lookup_turn_services;
pub use descriptor::lookup_turn_services_via_provider;
pub use descriptor::validate_turn_service_endpoint;
pub use descriptor::TurnServiceDescriptor;
pub use descriptor::TurnServiceDescriptorBody;
pub use descriptor::TurnServiceOffer;
pub use descriptor::TurnServiceRegistration;
pub use descriptor::DEFAULT_TURN_SERVICE_HEARTBEAT_INTERVAL;
pub use descriptor::DEFAULT_TURN_SERVICE_TTL;
pub use descriptor::TURN_SERVICES_TOPIC;
pub use descriptor::TURN_SERVICE_DESCRIPTOR_DOMAIN_TAG;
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
pub use ticket::acquire_turn_ticket;
pub use ticket::acquire_turn_ticket_over_route;
pub use ticket::decode_turn_ticket_outcome;
pub use ticket::decode_turn_ticket_request;
pub use ticket::default_turn_ticket_invoke_policy;
pub use ticket::encode_turn_ticket_outcome;
pub use ticket::encode_turn_ticket_request;
pub use ticket::install_turn_client_rpc;
pub use ticket::install_turn_client_rpc_on_node;
pub use ticket::issue_ice_servers_with_delegatee_key;
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
pub use ticket::lookup_turn_services_via_rpc;
pub use ticket::mint_ice_servers_with_ticket_keyring;
pub use ticket::prepare_turn_ticket_onion_invoke;
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
pub use ticket::register_turn_ticket_invoke_backend;
pub use ticket::request_turn_ticket;
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
pub use ticket::request_turn_ticket_via_rpc;
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
pub use ticket::request_turn_ticket_via_rpc_with_now;
pub use ticket::turn_ticket_invoke_offer;
pub use ticket::turn_ticket_pipeline;
#[cfg(all(feature = "browser", target_family = "wasm"))]
pub use ticket::wasm_lookup_turn_services;
#[cfg(all(feature = "browser", target_family = "wasm"))]
pub use ticket::wasm_request_turn_ticket;
pub use ticket::AcquiredTurnTicket;
pub use ticket::PendingTurnTicketAttempt;
pub use ticket::SignedIceServersOutput;
#[cfg(all(
    any(feature = "native", feature = "dummy"),
    not(target_family = "wasm")
))]
pub use ticket::TurnTicketInvokeBackend;
pub use ticket::TurnTicketOutcome;
pub use ticket::TurnTicketRejection;
pub use ticket::TurnTicketRequest;
pub use ticket::WebrtcIceServerJson;
pub use ticket::DEFAULT_TURN_TICKET_MAX_CONCURRENT;
pub use ticket::DEFAULT_TURN_TICKET_MAX_INVOCATIONS_PER_MINUTE;
pub use ticket::DEFAULT_TURN_TICKET_TTL_MS;
pub use ticket::TURN_TICKET_INVOKE_BACKEND;
pub use ticket::TURN_TICKET_INVOKE_SHAPE;
