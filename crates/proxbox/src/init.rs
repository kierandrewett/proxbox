//! `proxbox init`: one-time cluster setup, run as root on any node.
//!
//! It uses `pvesh`, which root can run on a node without an API token. Every
//! step checks what exists first, so running `init` again is safe.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use proxbox_api::types::{FIREWALL_GROUP, HOST_FIREWALL_GROUP, POOL};
use serde_json::Value;

use crate::firewall::{self, Rule};
use crate::paths;
use crate::settings::Settings;

const SERVICE_USER_ID: &str = "proxbox@pve";
const SERVICE_TOKEN_NAME: &str = "service";
const USER_ROLE: &str = "ProxboxUser";
const SERVICE_ROLE: &str = "ProxboxService";
const USER_PRIVILEGES: &str = "VM.Audit,VM.Console,Pool.Audit";
/// What the service token may do in the pool. `VM.Clone` and the snapshot
/// privileges are for clone and snapshots (0.7); rerunning `init` adds them.
const SERVICE_PRIVILEGES: &str = "VM.Allocate,VM.Audit,VM.Console,VM.PowerMgmt,VM.Config.CPU,VM.Config.Memory,\
VM.Config.Disk,VM.Config.Network,VM.Config.Options,VM.Clone,VM.Snapshot,VM.Snapshot.Rollback,\
Datastore.AllocateSpace,Datastore.AllocateTemplate,Datastore.Audit,SDN.Use,Pool.Audit,Sys.AccessNetwork,Sys.Audit";

#[derive(Debug, clap::Args)]
pub struct InitArgs {
    /// Storage for box root disks.
    #[arg(long, default_value = "local-lvm")]
    rootfs_storage: String,
    /// File-based storage for pulled OCI images.
    #[arg(long, default_value = "local")]
    image_storage: String,
    /// IPv4 subnet for the box network, with NAT to the outside.
    #[arg(long, default_value = "10.248.0.0/24")]
    subnet: String,
    /// DNS server that DHCP gives to boxes.
    #[arg(long, default_value = "1.1.1.1")]
    dns: Ipv4Addr,
    /// Turn the datacenter firewall on if it is off. Box isolation needs it.
    /// If no incoming policy is set, init sets ACCEPT, so traffic to the
    /// nodes is filtered as it was before.
    #[arg(long)]
    enable_firewall: bool,
}

pub fn run(args: &InitArgs) -> anyhow::Result<()> {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        bail!("proxbox init must run as root on a Proxmox VE node");
    }
    if !Path::new(paths::PVE_LOCAL).exists() {
        bail!("{} is missing; run proxbox init on a Proxmox VE node", paths::PVE_LOCAL);
    }
    check_prerequisites()?;
    let net = Subnet::parse(&args.subnet)?;
    let mut settings = Settings::load()?;
    settings.rootfs_storage.clone_from(&args.rootfs_storage);
    settings.image_storage.clone_from(&args.image_storage);

    ensure_pool()?;
    ensure_role(USER_ROLE, USER_PRIVILEGES)?;
    ensure_role(SERVICE_ROLE, SERVICE_PRIVILEGES)?;
    ensure_service_user()?;
    ensure_service_token()?;
    let network = ensure_network(&settings, &net, args.dns)?;
    let mut acl_paths = vec![
        format!("/pool/{POOL}"),
        format!("/storage/{}", settings.rootfs_storage),
        format!("/storage/{}", settings.image_storage),
        format!("/sdn/zones/{}", settings.zone),
        "/nodes".to_owned(),
    ];
    acl_paths.dedup();
    for path in &acl_paths {
        pvesh(&["set", "/access/acl", "--path", path, "--roles", SERVICE_ROLE, "--users", SERVICE_USER_ID])?;
    }
    step(&format!("service permissions on {}", acl_paths.join(", ")));
    if network.changed {
        apply_sdn()?;
    }
    ensure_firewall(&network, &settings.vnet, args.enable_firewall)?;

    std::fs::create_dir_all(paths::CLUSTER_DIR).with_context(|| format!("cannot create {}", paths::CLUSTER_DIR))?;
    std::fs::write(paths::CLUSTER_CONFIG, settings.to_toml())
        .with_context(|| format!("cannot write {}", paths::CLUSTER_CONFIG))?;
    step(&format!("settings in {}", paths::CLUSTER_CONFIG));

    // Restart the local service so it reads the new settings. Other nodes
    // pick up the token on their own; restart them after changing settings.
    let _ = Command::new("systemctl").args(["try-restart", "proxbox.service"]).status();

    println!();
    println!("proxbox is set up. To let a user's API token use proxbox:");
    println!("  pveum acl modify /pool/{POOL} --roles {USER_ROLE} --users USER@REALM --tokens 'USER@REALM!TOKEN'");
    println!("Then, on their machine:");
    println!("  proxbox login https://NODE:{}", proxbox_api::types::DEFAULT_PORT);
    Ok(())
}

fn step(done: &str) {
    println!("ok  {done}");
}

fn check_prerequisites() -> anyhow::Result<()> {
    if !Path::new("/usr/bin/skopeo").exists() {
        bail!("skopeo is missing; Proxmox needs it to pull OCI images: apt install skopeo");
    }
    if !Path::new("/usr/sbin/dnsmasq").exists() {
        bail!(
            "dnsmasq is missing; Proxmox SDN needs it for DHCP: \
             apt install dnsmasq && systemctl disable --now dnsmasq"
        );
    }
    let interfaces = std::fs::read_to_string("/etc/network/interfaces").unwrap_or_default();
    if !interfaces.lines().any(|l| l.trim_start().starts_with("source /etc/network/interfaces.d/")) {
        bail!("/etc/network/interfaces must contain `source /etc/network/interfaces.d/*` for Proxmox SDN");
    }
    // SDN turns forwarding on for the box bridge only; NAT to the outside
    // also needs it globally (checked on Proxmox VE 9.3).
    if !ip_forwarding() {
        bail!(
            "IPv4 forwarding is off, so boxes would have no internet; on every node run: \
             echo net.ipv4.ip_forward=1 > /etc/sysctl.d/90-proxbox.conf && sysctl --system"
        );
    }
    Ok(())
}

/// True when the kernel forwards IPv4 between interfaces.
pub fn ip_forwarding() -> bool {
    std::fs::read_to_string("/proc/sys/net/ipv4/ip_forward").is_ok_and(|v| v.trim() == "1")
}

/// Runs `pvesh` with JSON output.
///
/// For calls that start a worker task, `pvesh` waits for the task, prints its
/// log, and prints the result (the task ID) on the last line.
fn pvesh(args: &[&str]) -> anyhow::Result<Value> {
    let output =
        Command::new("pvesh").args(args).args(["--output-format", "json"]).output().context("cannot run pvesh")?;
    if !output.status.success() {
        bail!("pvesh {} failed: {}", args.join(" "), String::from_utf8_lossy(&output.stderr).trim());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let text = stdout.trim();
    if text.is_empty() {
        return Ok(Value::Null);
    }
    if let Ok(value) = serde_json::from_str(text) {
        return Ok(value);
    }
    let last = text.lines().last().unwrap_or_default();
    serde_json::from_str(last).with_context(|| format!("pvesh {} printed no JSON result", args.join(" ")))
}

/// True when `list` (a `pvesh get` array) has an entry whose `key` is `id`.
fn has_entry(list: &Value, key: &str, id: &str) -> bool {
    list.as_array().is_some_and(|items| items.iter().any(|item| item.get(key).and_then(Value::as_str) == Some(id)))
}

fn ensure_pool() -> anyhow::Result<()> {
    if !has_entry(&pvesh(&["get", "/pools"])?, "poolid", POOL) {
        pvesh(&["create", "/pools", "--poolid", POOL, "--comment", "proxbox boxes"])?;
    }
    step(&format!("pool {POOL}"));
    Ok(())
}

fn ensure_role(role: &str, privileges: &str) -> anyhow::Result<()> {
    if has_entry(&pvesh(&["get", "/access/roles"])?, "roleid", role) {
        pvesh(&["set", &format!("/access/roles/{role}"), "--privs", privileges])?;
    } else {
        pvesh(&["create", "/access/roles", "--roleid", role, "--privs", privileges])?;
    }
    step(&format!("role {role}"));
    Ok(())
}

fn ensure_service_user() -> anyhow::Result<()> {
    if !has_entry(&pvesh(&["get", "/access/users"])?, "userid", SERVICE_USER_ID) {
        pvesh(&["create", "/access/users", "--userid", SERVICE_USER_ID, "--comment", "proxbox service account"])?;
    }
    step(&format!("user {SERVICE_USER_ID}"));
    Ok(())
}

/// Creates the service token, or keeps it when both the token and its saved
/// secret exist. A token without a saved secret is replaced, because Proxmox
/// shows a secret only once.
fn ensure_service_token() -> anyhow::Result<()> {
    let tokens_path = format!("/access/users/{SERVICE_USER_ID}/token");
    let token_path = format!("{tokens_path}/{SERVICE_TOKEN_NAME}");
    let exists = has_entry(&pvesh(&["get", &tokens_path])?, "tokenid", SERVICE_TOKEN_NAME);
    let saved = Path::new(paths::SERVICE_TOKEN).exists();
    if exists && saved {
        step("service token (kept)");
        return Ok(());
    }
    if exists {
        pvesh(&["delete", &token_path])?;
    }
    // privsep 0: the token has the service user's permissions, so the ACLs
    // granted to the user are the whole permission set.
    let created = pvesh(&["create", &token_path, "--privsep", "0", "--comment", "proxbox node service"])?;
    let full_id = created.get("full-tokenid").and_then(Value::as_str).context("pvesh returned no token ID")?;
    let secret = created.get("value").and_then(Value::as_str).context("pvesh returned no token secret")?;
    std::fs::create_dir_all(paths::CLUSTER_DIR).with_context(|| format!("cannot create {}", paths::CLUSTER_DIR))?;
    std::fs::write(paths::SERVICE_TOKEN, format!("{full_id}={secret}\n"))
        .with_context(|| format!("cannot write {}", paths::SERVICE_TOKEN))?;
    step(&format!("service token in {}", paths::SERVICE_TOKEN));
    Ok(())
}

/// The box network as it is after `ensure_network`.
struct Network {
    /// True when anything changed and the SDN config needs applying.
    changed: bool,
    cidr: String,
    dns: String,
}

/// Creates the SDN zone, VNet and subnet if missing.
fn ensure_network(settings: &Settings, net: &Subnet, dns: Ipv4Addr) -> anyhow::Result<Network> {
    refuse_foreign_pending_sdn(settings)?;
    let mut changed = false;
    if !has_entry(&pvesh(&["get", "/cluster/sdn/zones"])?, "zone", &settings.zone) {
        pvesh(&[
            "create",
            "/cluster/sdn/zones",
            "--zone",
            &settings.zone,
            "--type",
            "simple",
            "--dhcp",
            "dnsmasq",
            "--ipam",
            "pve",
        ])?;
        changed = true;
    }
    step(&format!("SDN zone {}", settings.zone));
    if !has_entry(&pvesh(&["get", "/cluster/sdn/vnets"])?, "vnet", &settings.vnet) {
        pvesh(&["create", "/cluster/sdn/vnets", "--vnet", &settings.vnet, "--zone", &settings.zone])?;
        changed = true;
    }
    step(&format!("SDN VNet {}", settings.vnet));
    let subnets_path = format!("/cluster/sdn/vnets/{}/subnets", settings.vnet);
    let subnets = pvesh(&["get", &subnets_path])?;
    let existing: Vec<&Value> = subnets.as_array().map(|items| items.iter().collect()).unwrap_or_default();
    let (cidr, dns) = if let Some(first) = existing.first() {
        let field = |key: &str| first.get(key).and_then(Value::as_str).map(str::to_owned);
        let cidr = field("cidr").context("the proxbox subnet has no CIDR")?;
        step(&format!("SDN subnet {cidr} (kept)"));
        (cidr, field("dhcp-dns-server").unwrap_or_else(|| dns.to_string()))
    } else {
        let range = format!("start-address={},end-address={}", net.first_dhcp, net.last_dhcp);
        pvesh(&[
            "create",
            &subnets_path,
            "--type",
            "subnet",
            "--subnet",
            &net.cidr,
            "--gateway",
            &net.gateway.to_string(),
            "--snat",
            "1",
            "--dhcp-range",
            &range,
            "--dhcp-dns-server",
            &dns.to_string(),
        ])?;
        changed = true;
        step(&format!("SDN subnet {} (gateway {}, DHCP {}-{})", net.cidr, net.gateway, net.first_dhcp, net.last_dhcp));
        (net.cidr.clone(), dns.to_string())
    };
    // An earlier `init` may have created these and stopped before applying.
    let left_pending = pending_sdn(settings)?.iter().any(|p| p.ours);
    Ok(Network { changed: changed || left_pending, cidr, dns })
}

/// Creates the node IP set and the two security groups, adds the host group
/// and the IPv6 rule to the datacenter rules, and checks that the datacenter
/// firewall is on.
fn ensure_firewall(network: &Network, vnet: &str, enable: bool) -> anyhow::Result<()> {
    // Group `proxbox` refers to the IP set, so the set comes first.
    ensure_nodes_ipset()?;
    ensure_group(FIREWALL_GROUP, "proxbox boxes: internet only", &firewall::box_rules(&network.dns))?;
    ensure_group(HOST_FIREWALL_GROUP, "proxbox: boxes cannot reach the nodes", &firewall::host_rules(&network.cidr))?;

    // Proxmox puts a new rule first, so no datacenter rule an admin added
    // earlier accepts the traffic before these.
    let rules = pvesh(&["get", "/cluster/firewall/rules"])?;
    let referenced = rules.as_array().is_some_and(|items| {
        items.iter().any(|r| {
            r.get("type").and_then(Value::as_str) == Some("group")
                && r.get("action").and_then(Value::as_str) == Some(HOST_FIREWALL_GROUP)
        })
    });
    if !referenced {
        pvesh(&[
            "create",
            "/cluster/firewall/rules",
            "--type",
            "group",
            "--action",
            HOST_FIREWALL_GROUP,
            "--enable",
            "1",
            "--comment",
            "proxbox: boxes cannot reach the nodes",
        ])?;
    }
    step(&format!("datacenter firewall rule for group {HOST_FIREWALL_GROUP}"));
    let ipv6 = firewall::host_ipv6_rule(vnet);
    if !firewall::has_rule(&rules, &ipv6) {
        let mut args = ipv6.create_args("/cluster/firewall/rules");
        args.extend(["--comment".to_owned(), "proxbox: no IPv6 from boxes to the nodes".to_owned()]);
        pvesh(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
    }
    step(&format!("datacenter firewall rule: drop IPv6 arriving on {vnet}"));

    let options = pvesh(&["get", "/cluster/firewall/options"])?;
    let on = options.get("enable").is_some_and(|e| e.as_u64() == Some(1) || e.as_str() == Some("1"));
    if on {
        step("datacenter firewall is on");
        return Ok(());
    }
    if !enable {
        bail!(
            "the datacenter firewall is off, and boxes are isolated only while it is on. Turning it on \
             changes the whole cluster: with no incoming policy set, Proxmox drops traffic to the nodes \
             that no rule allows, and firewall rules other guests already have start to apply. Turn it \
             on yourself under Datacenter > Firewall > Options, or run `proxbox init --enable-firewall`, \
             which also sets the incoming policy to ACCEPT if none is set"
        );
    }
    let mut set = vec!["set", "/cluster/firewall/options", "--enable", "1"];
    let policy_set = options.get("policy_in").and_then(Value::as_str).is_some_and(|p| !p.is_empty());
    if !policy_set {
        set.extend(["--policy_in", "ACCEPT"]);
    }
    pvesh(&set)?;
    step(if policy_set {
        "datacenter firewall turned on"
    } else {
        "datacenter firewall turned on, incoming policy ACCEPT"
    });
    Ok(())
}

/// Creates the IP set of node addresses and adds every IPv4 address it can
/// find: this node's interfaces, each node's cluster address, and the
/// addresses in each node's network config. It only adds, so addresses that
/// an earlier `init` found on another node (such as one from DHCP, which the
/// network config does not show) stay.
fn ensure_nodes_ipset() -> anyhow::Result<()> {
    let name = firewall::NODES_IPSET;
    if !has_entry(&pvesh(&["get", "/cluster/firewall/ipset"])?, "name", name) {
        pvesh(&[
            "create",
            "/cluster/firewall/ipset",
            "--name",
            name,
            "--comment",
            "proxbox: boxes cannot reach these",
        ])?;
    }
    let path = format!("/cluster/firewall/ipset/{name}");
    let listing = pvesh(&["get", &path])?;
    let existing: Vec<String> = listing
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.get("cidr").and_then(Value::as_str).map(str::to_owned))
        .collect();

    let mut found: BTreeMap<Ipv4Addr, String> = BTreeMap::new();
    let status = pvesh(&["get", "/cluster/status"])?;
    let nodes =
        status.as_array().into_iter().flatten().filter(|e| e.get("type").and_then(Value::as_str) == Some("node"));
    for node in nodes {
        let Some(node_name) = node.get("name").and_then(Value::as_str) else { continue };
        let mut add = |ip: Option<&str>| {
            // Accept `address/prefix` too, in case a field holds CIDR text.
            let ip = ip.map(|ip| ip.split('/').next().unwrap_or(ip));
            if let Some(ip) = ip.and_then(|ip| ip.parse::<Ipv4Addr>().ok()).filter(|ip| !ip.is_loopback()) {
                found.entry(ip).or_insert_with(|| node_name.to_owned());
            }
        };
        add(node.get("ip").and_then(Value::as_str));
        if node.get("local").and_then(Value::as_u64) == Some(1) {
            for ip in firewall::local_addresses()? {
                add(Some(&ip.to_string()));
            }
        }
        match pvesh(&["get", &format!("/nodes/{node_name}/network")]) {
            Ok(interfaces) => {
                for interface in interfaces.as_array().into_iter().flatten() {
                    add(interface.get("address").and_then(Value::as_str));
                }
            }
            Err(e) => println!("!!  cannot read the network config of node {node_name}: {e:#}; run proxbox init there"),
        }
    }

    let mut added = 0;
    for (ip, node_name) in &found {
        if !firewall::ipset_covers(&existing, *ip) {
            pvesh(&["create", &path, "--cidr", &ip.to_string(), "--comment", node_name])?;
            added += 1;
        }
    }
    step(&format!("IP set {name} ({} node addresses found, {added} added)", found.len()));
    Ok(())
}

/// Creates a security group with exactly `rules`, replacing the rules of an
/// existing group of that name when they differ.
fn ensure_group(name: &str, comment: &str, rules: &[Rule]) -> anyhow::Result<()> {
    if !has_entry(&pvesh(&["get", "/cluster/firewall/groups"])?, "group", name) {
        pvesh(&["create", "/cluster/firewall/groups", "--group", name, "--comment", comment])?;
    }
    let path = format!("/cluster/firewall/groups/{name}");
    let current = pvesh(&["get", &path])?;
    if firewall::rules_match(&current, rules) {
        step(&format!("firewall group {name} (kept)"));
        return Ok(());
    }
    // Remove from the last position down, so positions do not shift.
    for pos in (0..current.as_array().map_or(0, Vec::len)).rev() {
        pvesh(&["delete", &format!("{path}/{pos}")])?;
    }
    for rule in rules.iter().rev() {
        let args = rule.create_args(&path);
        pvesh(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
    }
    if !firewall::rules_match(&pvesh(&["get", &path])?, rules) {
        bail!("firewall group {name} does not hold the expected rules after writing them");
    }
    step(&format!("firewall group {name} ({} rules)", rules.len()));
    Ok(())
}

/// One SDN object with changes that are not applied yet.
struct Pending {
    what: String,
    ours: bool,
}

/// Every pending SDN change. Applying SDN config applies controllers, zones,
/// VNets, subnets, fabrics, route maps and prefix lists; IPAM and DNS
/// settings have no pending state and are not part of an apply.
fn pending_sdn(settings: &Settings) -> anyhow::Result<Vec<Pending>> {
    let mut pending = Vec::new();
    collect_pending(&mut pending, "/cluster/sdn/zones", "zone", |id| id == settings.zone)?;
    // With --pending, Proxmox lists every VNet, changed or not.
    let vnets = collect_pending(&mut pending, "/cluster/sdn/vnets", "vnet", |id| id == settings.vnet)?;
    for vnet in vnets.as_array().into_iter().flatten().filter_map(|v| v.get("vnet").and_then(Value::as_str)) {
        // Every subnet of proxbox's own VNet is proxbox's.
        let path = format!("/cluster/sdn/vnets/{vnet}/subnets");
        collect_pending(&mut pending, &path, "subnet", |_| vnet == settings.vnet)?;
    }
    for (path, key) in [
        ("/cluster/sdn/controllers", "controller"),
        ("/cluster/sdn/fabrics/all", "id"),
        ("/cluster/sdn/route-maps/entries", "route-map-id"),
        ("/cluster/sdn/prefix-lists", "id"),
    ] {
        collect_pending(&mut pending, path, key, |_| false)?;
    }
    Ok(pending)
}

/// Adds every entry with a pending `state` in one SDN listing to `pending`
/// and returns the listing. Listings differ in shape (a list, or an object of
/// lists), so entries are found at any depth.
fn collect_pending(
    pending: &mut Vec<Pending>,
    path: &str,
    key: &str,
    is_ours: impl Fn(&str) -> bool,
) -> anyhow::Result<Value> {
    fn walk(value: &Value, key: &str, is_ours: &dyn Fn(&str) -> bool, pending: &mut Vec<Pending>) {
        match value {
            Value::Array(items) => items.iter().for_each(|item| walk(item, key, is_ours, pending)),
            Value::Object(map) if map.get("state").and_then(Value::as_str).is_some() => {
                let id = map.get(key).and_then(Value::as_str).unwrap_or("?");
                pending.push(Pending { what: format!("{key} {id}"), ours: is_ours(id) });
            }
            Value::Object(map) => map.values().for_each(|v| walk(v, key, is_ours, pending)),
            _ => {}
        }
    }
    let listing = pvesh(&["get", path, "--pending", "1"])?;
    walk(&listing, key, &is_ours, pending);
    Ok(listing)
}

/// Applying SDN config applies every pending change in the cluster. Refuse
/// when someone else has changes waiting, so `init` never applies them.
/// Pending changes to proxbox's own zone and VNet (from an earlier `init`
/// that stopped part-way) are fine.
fn refuse_foreign_pending_sdn(settings: &Settings) -> anyhow::Result<()> {
    let foreign: Vec<String> = pending_sdn(settings)?.into_iter().filter(|p| !p.ours).map(|p| p.what).collect();
    if !foreign.is_empty() {
        bail!(
            "the cluster has SDN changes that are not applied yet ({}); apply or revert them first",
            foreign.join(", ")
        );
    }
    Ok(())
}

fn apply_sdn() -> anyhow::Result<()> {
    let upid = pvesh(&["set", "/cluster/sdn"])?;
    if let Some(upid) = upid.as_str() {
        wait_task(upid, Duration::from_secs(300))?;
    }
    step("SDN config applied");
    Ok(())
}

fn wait_task(upid: &str, timeout: Duration) -> anyhow::Result<()> {
    // UPID:NODE:...: the node is the second field.
    let node = upid.split(':').nth(1).context("malformed task ID")?;
    let path = format!("/nodes/{node}/tasks/{upid}/status");
    let deadline = Instant::now() + timeout;
    loop {
        let status = pvesh(&["get", &path])?;
        if status.get("status").and_then(Value::as_str) == Some("stopped") {
            let exit = status.get("exitstatus").and_then(Value::as_str).unwrap_or_default();
            if exit == "OK" || exit.starts_with("WARNINGS") {
                return Ok(());
            }
            bail!("task {upid} failed: {exit}");
        }
        if Instant::now() >= deadline {
            bail!("task {upid} did not finish in {} seconds", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// An IPv4 subnet with the gateway and DHCP range proxbox uses in it.
struct Subnet {
    cidr: String,
    gateway: Ipv4Addr,
    first_dhcp: Ipv4Addr,
    last_dhcp: Ipv4Addr,
}

impl Subnet {
    /// Gateway is the first address; DHCP runs from the 10th address to the
    /// 6th from the end.
    fn parse(cidr: &str) -> anyhow::Result<Self> {
        let (addr, prefix) = cidr.split_once('/').context("subnet must look like 10.248.0.0/24")?;
        let addr: Ipv4Addr = addr.parse().context("subnet address is not IPv4")?;
        let prefix: u32 = prefix.parse().context("subnet prefix is not a number")?;
        if !(16..=27).contains(&prefix) {
            bail!("subnet prefix must be between /16 and /27");
        }
        let mask = u32::MAX << (32 - prefix);
        let network = u32::from(addr) & mask;
        if network != u32::from(addr) {
            bail!("{cidr} is not a network address; use {}/{prefix}", Ipv4Addr::from(network));
        }
        let broadcast = network | !mask;
        Ok(Self {
            cidr: cidr.to_owned(),
            gateway: Ipv4Addr::from(network + 1),
            first_dhcp: Ipv4Addr::from(network + 10),
            last_dhcp: Ipv4Addr::from(broadcast - 5),
        })
    }
}

#[cfg(test)]
mod tests {
    //! Ways subnet parsing could fail, written before these tests:
    //! 1. a host address instead of a network address is silently changed;
    //! 2. very small or very large prefixes give an empty or huge range;
    //! 3. the DHCP range overlaps the gateway or the broadcast address.

    use super::*;

    #[test]
    fn computes_gateway_and_range() {
        let net = Subnet::parse("10.248.0.0/24").unwrap();
        assert_eq!(net.gateway, Ipv4Addr::new(10, 248, 0, 1));
        assert_eq!(net.first_dhcp, Ipv4Addr::new(10, 248, 0, 10));
        assert_eq!(net.last_dhcp, Ipv4Addr::new(10, 248, 0, 250));
    }

    #[test]
    fn rejects_host_addresses_and_odd_prefixes() {
        assert!(Subnet::parse("10.248.0.5/24").is_err());
        assert!(Subnet::parse("10.0.0.0/8").is_err());
        assert!(Subnet::parse("10.248.0.0/30").is_err());
        assert!(Subnet::parse("fd00::/64").is_err());
    }
}
