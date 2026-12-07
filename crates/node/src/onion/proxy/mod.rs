//! Client-side onion proxy planning.
//!
//! This module is runtime-neutral: native can bind it to a local HTTP CONNECT listener, while
//! browser callers can use the same target and service mapping before handing requests to a
//! browser-specific adapter. A proxy protocol is target-agnostic: it fixes the symbol, each
//! request supplies its own target authority, and the pipeline's loop shape fixes the route
//! length (#834 D5).

use rings_core::dht::Did;

use crate::onion::OnionExitDescriptor;
use crate::onion::OnionExitPolicy;
pub use crate::onion::OnionProxyTarget;
use crate::onion::OnionRoute;
use crate::onion::OnionServiceName;
use crate::onion::OnionUdpBindMode;
use crate::online::OnlineNodeType;

#[cfg(all(rings_native, feature = "proxy"))]
pub mod http;

/// Default deadline for receiving a complete CONNECT header.
pub const DEFAULT_CONNECT_HEADER_TIMEOUT_SECS: u64 = 10;
/// Default concurrent connection bound for the native CONNECT ingress.
pub const DEFAULT_MAX_CONNECT_CONNECTIONS: usize = 1024;

/// Return the default CONNECT header deadline in seconds.
pub const fn default_connect_header_timeout_secs() -> u64 {
    DEFAULT_CONNECT_HEADER_TIMEOUT_SECS
}

/// Return the default native CONNECT ingress concurrency bound.
pub const fn default_max_connect_connections() -> usize {
    DEFAULT_MAX_CONNECT_CONNECTIONS
}

/// Proxy protocol requested by the client ingress.
///
/// The protocol fixes the world-facing symbol, `TcpConnect ↦ tcp` and `HttpsProxy ↦ https`:
/// `https` is a request/response fetch only, so every byte tunnel, TLS included, is `tcp`, and
/// an operator who wants HTTPS-only egress registers `tcp` restricted to `*:443` (#834 D1′).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OnionProxyProtocol {
    /// HTTP CONNECT, a captured gateway flow, or any other byte tunnel. Requires a native `tcp`
    /// exit.
    TcpConnect,
    /// One HTTPS request/response exchange through an `https` exit.
    HttpsProxy,
    /// Bound OS UDP datagram socket session. Requires a native `udp` exit.
    UdpDatagram,
}

impl OnionProxyProtocol {
    /// Return the world-facing symbol this protocol applies.
    pub const fn exit_service_name(self) -> OnionServiceName {
        match self {
            Self::TcpConnect => OnionServiceName::tcp(),
            Self::HttpsProxy => OnionServiceName::https(),
            Self::UdpDatagram => OnionServiceName::udp(),
        }
    }

    /// Return a stable diagnostic label for this proxy protocol.
    pub const fn label(self) -> &'static str {
        match self {
            Self::TcpConnect => "tcp-connect",
            Self::HttpsProxy => "https-proxy",
            Self::UdpDatagram => "udp-datagram",
        }
    }

    /// Whether `descriptor`'s runtime can interpret this protocol's symbol: only native and FFI
    /// nodes have OS sockets, so only they serve `tcp` and `udp`. Route selection has already kept
    /// only the exits that register the symbol.
    pub(crate) fn accepts_exit_descriptor(self, descriptor: &OnionExitDescriptor) -> bool {
        match self {
            Self::TcpConnect | Self::UdpDatagram => matches!(
                descriptor.node_type,
                OnlineNodeType::Native | OnlineNodeType::Ffi
            ),
            Self::HttpsProxy => true,
        }
    }

    /// Whether `policy` admits opening a session of this protocol with open `target`.
    pub(crate) fn admits_target(self, policy: &OnionExitPolicy, target: &OnionProxyTarget) -> bool {
        match self {
            Self::TcpConnect | Self::HttpsProxy => policy.allows_target(target),
            Self::UdpDatagram => {
                OnionUdpBindMode::from_target(target).is_ok_and(|mode| policy.allows_udp_bind(mode))
            }
        }
    }
}

/// A proxy route selected for a target.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OnionProxyRoute {
    /// Target requested by the local client.
    pub target: OnionProxyTarget,
    /// Selected route ending at the exit.
    pub route: OnionRoute,
}

impl OnionProxyRoute {
    /// Return the selected exit DID.
    pub fn exit_did(&self) -> Did {
        self.route.exit_did()
    }

    /// Return the exit service used for route selection.
    pub fn exit_service(&self) -> &str {
        self.route.service()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use crate::error::Result;

    /// The protocol alone fixes the symbol: a byte tunnel is always `tcp`, a fetch `https`.
    #[test]
    fn test_proxy_protocol_fixes_its_symbol() {
        assert_eq!(
            OnionProxyProtocol::TcpConnect.exit_service_name(),
            OnionServiceName::tcp()
        );
        assert_eq!(
            OnionProxyProtocol::HttpsProxy.exit_service_name(),
            OnionServiceName::https()
        );
        assert_eq!(
            OnionProxyProtocol::UdpDatagram.exit_service_name(),
            OnionServiceName::udp()
        );
    }

    #[test]
    fn test_target_authority_parses_domain_targets() -> Result<()> {
        let target = OnionProxyTarget::parse_authority("Example.COM.:443")?;

        assert_eq!(target.host(), "example.com");
        assert_eq!(target.port(), 443);
        assert_eq!(target.authority(), "example.com:443");
        Ok(())
    }

    #[test]
    fn test_target_authority_parses_ipv6_targets() -> Result<()> {
        let target = OnionProxyTarget::parse_authority("[2001:db8::1]:8443")?;

        assert_eq!(target.host(), "2001:db8::1");
        assert_eq!(target.port(), 8443);
        assert_eq!(target.authority(), "[2001:db8::1]:8443");
        Ok(())
    }

    #[test]
    fn test_target_authority_rejects_missing_port() {
        assert!(matches!(
            OnionProxyTarget::parse_authority("example.com"),
            Err(Error::OnionProxyTarget(
                crate::onion::OnionProxyTargetError::MissingPort
            ))
        ));
    }
}
