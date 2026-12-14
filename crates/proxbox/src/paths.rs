//! Every file path proxbox uses on a Proxmox node and on a client.

use std::path::PathBuf;

/// Exists only on a Proxmox VE node.
pub const PVE_LOCAL: &str = "/etc/pve/local";

/// Cluster-wide proxbox directory. Proxmox replicates `/etc/pve` to every
/// cluster node, and only root can read `/etc/pve/priv`.
pub const CLUSTER_DIR: &str = "/etc/pve/priv/proxbox";

/// Service token, as `proxbox@pve!service=SECRET`.
pub const SERVICE_TOKEN: &str = "/etc/pve/priv/proxbox/service-token";

/// Cluster-wide server settings written by `proxbox init`.
pub const CLUSTER_CONFIG: &str = "/etc/pve/priv/proxbox/config.toml";

/// Custom node certificate (for example from ACME), used by `pveproxy` when present.
pub const PVEPROXY_CERT: &str = "/etc/pve/local/pveproxy-ssl.pem";
pub const PVEPROXY_KEY: &str = "/etc/pve/local/pveproxy-ssl.key";

/// Node certificate signed by the cluster CA.
pub const PVE_CERT: &str = "/etc/pve/local/pve-ssl.pem";
pub const PVE_KEY: &str = "/etc/pve/local/pve-ssl.key";

/// The local Proxmox API.
pub const PVE_API: &str = "https://127.0.0.1:8006";

/// Datacenter firewall config, shared by every cluster node.
pub const CLUSTER_FIREWALL: &str = "/etc/pve/firewall/cluster.fw";

/// Cluster members with their addresses, kept by the cluster filesystem.
pub const PVE_MEMBERS: &str = "/etc/pve/.members";

/// One directory per node, holding that node's certificates.
pub const PVE_NODES: &str = "/etc/pve/nodes";

/// Proxmox cluster locks: `mkdir` there is atomic across the cluster, and
/// the cluster filesystem drops a lock it has known for 120 seconds when a
/// waiter asks.
pub const CLUSTER_LOCKS: &str = "/etc/pve/priv/lock";

/// Boxes being created, one file per VMID, so a create on any node skips
/// their VMIDs before their containers exist.
pub const RESERVATIONS: &str = "/etc/pve/priv/proxbox/reservations";

/// System user that runs the network-facing half of `proxbox serve`.
pub const SERVICE_USER: &str = "proxbox";

/// Client config: `$XDG_CONFIG_HOME/proxbox/config.toml`, else
/// `~/.config/proxbox/config.toml`.
pub fn client_config() -> anyhow::Result<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|d| !d.is_empty()) {
        return Ok(PathBuf::from(dir).join("proxbox/config.toml"));
    }
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty());
    let home = home.ok_or_else(|| anyhow::anyhow!("HOME is not set; set XDG_CONFIG_HOME"))?;
    Ok(PathBuf::from(home).join(".config/proxbox/config.toml"))
}
