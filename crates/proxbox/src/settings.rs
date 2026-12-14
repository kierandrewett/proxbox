//! Cluster-wide server settings, stored in `/etc/pve/priv/proxbox/config.toml`.

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::paths;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Address `proxbox serve` listens on.
    pub listen: String,
    /// Storage for box root disks.
    pub rootfs_storage: String,
    /// File-based storage for pulled OCI images.
    pub image_storage: String,
    /// Proxmox SDN zone and VNet that boxes attach to.
    pub zone: String,
    pub vnet: String,
    /// Image used when `create` names none.
    pub default_image: String,
    /// Idle lease when `create` names none.
    pub default_ttl_secs: u64,
    /// Host names `/mcp` accepts besides each node's own names and
    /// addresses, for example a gateway or reverse proxy in front of it.
    /// Left out of the file when empty, so nodes of earlier versions, which
    /// refuse unknown fields, can still read it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mcp_allowed_hosts: Vec<String>,
    /// MCP tools `/mcp` does not offer, such as `sweep_boxes` behind a
    /// gateway many agents share one token through. Left out of the file
    /// when empty, as above.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mcp_disabled_tools: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            listen: format!("[::]:{}", proxbox_api::types::DEFAULT_PORT),
            rootfs_storage: "local-lvm".into(),
            image_storage: "local".into(),
            zone: "proxbox".into(),
            vnet: "proxbr0".into(),
            default_image: "docker.io/library/debian:trixie".into(),
            default_ttl_secs: 6 * 3600,
            mcp_allowed_hosts: Vec::new(),
            mcp_disabled_tools: Vec::new(),
        }
    }
}

/// Keys that nodes before 0.9 wrote and this version no longer has: the
/// largest box one request may ask for, and the per-token box count and
/// memory quota. They are dropped on read, because `deny_unknown_fields`
/// would refuse the file otherwise; `proxbox init` writes it without them.
const RETIRED: [&str; 5] = ["max_cpu", "max_mem_gb", "max_disk_gb", "max_boxes_per_token", "max_mem_gb_per_token"];

impl Settings {
    /// Reads the cluster settings, or the defaults when the file is missing.
    pub fn load() -> anyhow::Result<Self> {
        let invalid = || format!("{} is not valid", paths::CLUSTER_CONFIG);
        match std::fs::read_to_string(paths::CLUSTER_CONFIG) {
            Ok(text) => {
                let mut table: toml::Table = toml::from_str(&text).with_context(invalid)?;
                for key in RETIRED {
                    table.remove(key);
                }
                toml::Value::Table(table).try_into().with_context(invalid)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", paths::CLUSTER_CONFIG)),
        }
    }

    pub fn to_toml(&self) -> String {
        toml::to_string_pretty(self).expect("Settings always serialise")
    }
}
