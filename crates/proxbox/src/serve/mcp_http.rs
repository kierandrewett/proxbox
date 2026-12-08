//! `/mcp` on a node: the MCP tools of `crate::mcp` over Streamable HTTP.
//!
//! Stateless: every request stands alone, so a gateway may send each call
//! to any node. The front checks the caller's token before a request gets
//! here; each tool then calls this node's own API with that token.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};

use crate::mcp::Tools;
use crate::settings::Settings;

/// Largest MCP request body: a 16 MiB `push_file` as base64, with room.
const MAX_BODY: usize = 24 << 20;

pub fn service(
    listen: SocketAddr,
    node: &str,
    fingerprint: &str,
    settings: &Settings,
) -> StreamableHttpService<Tools, NeverSessionManager> {
    let base = format!("https://{}", SocketAddr::new(loopback(listen.ip()), listen.port()));
    let fingerprint = fingerprint.to_owned();
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_max_request_body_bytes(MAX_BODY)
        .with_allowed_hosts(allowed_hosts(node, &settings.mcp_allowed_hosts));
    StreamableHttpService::new(
        move || Ok(Tools::local(base.clone(), fingerprint.clone())),
        Arc::new(NeverSessionManager::default()),
        config,
    )
}

/// The address this node's own API answers on: loopback for a wildcard
/// listener, else the listen address itself.
fn loopback(listen: IpAddr) -> IpAddr {
    match listen {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    }
}

/// Names a client may reach this node by, for the `Host` check that stops
/// DNS rebinding: the node name, every address on its interfaces, the names
/// `/etc/hosts` gives those addresses (a Proxmox node lists its FQDN
/// there), loopback, and `mcp_allowed_hosts` from the settings for gateways
/// and proxies.
fn allowed_hosts(node: &str, extra: &[String]) -> Vec<String> {
    let mut addresses: BTreeSet<IpAddr> = BTreeSet::new();
    match nix::ifaddrs::getifaddrs() {
        Ok(interfaces) => {
            for interface in interfaces {
                let Some(address) = interface.address else { continue };
                if let Some(v4) = address.as_sockaddr_in() {
                    addresses.insert(IpAddr::V4(v4.ip()));
                } else if let Some(v6) = address.as_sockaddr_in6() {
                    addresses.insert(IpAddr::V6(v6.ip()));
                }
            }
        }
        Err(e) => eprintln!("[mcp] cannot list this node's addresses: {e}"),
    }
    let mut hosts: BTreeSet<String> = ["localhost", node].into_iter().map(str::to_owned).collect();
    let etc_hosts = std::fs::read_to_string("/etc/hosts").unwrap_or_default();
    hosts.extend(names_for(&etc_hosts, &addresses));
    hosts.extend(addresses.iter().map(IpAddr::to_string));
    hosts.extend(extra.iter().cloned());
    hosts.into_iter().collect()
}

/// Host names `/etc/hosts` text gives any of `addresses`.
fn names_for(etc_hosts: &str, addresses: &BTreeSet<IpAddr>) -> Vec<String> {
    etc_hosts
        .lines()
        .map(|line| line.split('#').next().unwrap_or_default())
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let address: IpAddr = fields.next()?.parse().ok()?;
            addresses.contains(&address).then(|| fields.map(str::to_owned).collect::<Vec<_>>())
        })
        .flatten()
        .collect()
}
