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
    /// Largest box one request may ask for.
    pub max_cpu: u32,
    pub max_mem_gb: u32,
    pub max_disk_gb: u32,
    /// Most boxes one API token may have at once.
    pub max_boxes_per_token: u32,
    /// Most memory, in GB, all of one API token's boxes may have together.
    pub max_mem_gb_per_token: u32,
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
            max_cpu: 16,
            max_mem_gb: 64,
            max_disk_gb: 200,
            max_boxes_per_token: 10,
            max_mem_gb_per_token: 64,
            mcp_allowed_hosts: Vec::new(),
            mcp_disabled_tools: Vec::new(),
        }
    }
}

impl Settings {
    /// Reads the cluster settings, or the defaults when the file is missing.
    pub fn load() -> anyhow::Result<Self> {
        match std::fs::read_to_string(paths::CLUSTER_CONFIG) {
            Ok(text) => toml::from_str(&text).with_context(|| format!("{} is not valid", paths::CLUSTER_CONFIG)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", paths::CLUSTER_CONFIG)),
        }
    }

    pub fn to_toml(&self) -> String {
        toml::to_string_pretty(self).expect("Settings always serialise")
    }
}
