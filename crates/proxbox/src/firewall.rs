//! The Proxmox firewall objects that isolate boxes.
//!
//! `proxbox init` creates two datacenter security groups, one IP set and one
//! datacenter rule:
//!
//! - group `proxbox`, which every box gets: outbound IPv4 internet only,
//!   nothing to the nodes, private, shared or VPN ranges, so no other box,
//!   node or home network, and no IPv6 at all;
//! - IP set `proxbox-nodes`: the IPv4 addresses of every node. A box's
//!   traffic to another node leaves through NAT with its own node's
//!   address, so the other node cannot tell it from cluster traffic; only
//!   the box's own firewall can stop it, and it needs the addresses for
//!   that, public ones included;
//! - group `proxbox-host`, referenced from the datacenter rules, so the nodes
//!   drop IPv4 traffic from the box subnet on every address they have;
//! - a datacenter rule that drops IPv6 arriving on the box bridge. Boxes have
//!   no IPv6 network, but the kernel gives each box and the node's bridge a
//!   link-local address, and through it a box reached the node's services
//!   (checked on Proxmox VE 9.3). Group rules cannot name an interface, so
//!   this one is a datacenter rule.
//!
//! Proxmox applies guest rules only while the datacenter firewall is on
//! (checked on Proxmox VE 9.3), so the worker refuses to create a box when
//! it is off.

use std::collections::BTreeSet;
use std::net::Ipv4Addr;

use serde_json::Value;

/// The cluster IP set that holds every node's IPv4 addresses.
pub const NODES_IPSET: &str = "proxbox-nodes";

/// Destinations a box may not reach: RFC 1918, shared address space (also
/// used by Tailscale and other VPNs), IPv4 link-local, and all of IPv6.
const BLOCKED: [&str; 6] = ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "100.64.0.0/10", "169.254.0.0/16", "::/0"];

/// One firewall rule, in the fields `pvesh` takes and returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub direction: &'static str,
    pub action: &'static str,
    pub proto: Option<&'static str>,
    pub dport: Option<&'static str>,
    pub source: Option<String>,
    pub dest: Option<String>,
    pub iface: Option<String>,
}

impl Rule {
    fn new(direction: &'static str, action: &'static str) -> Self {
        Self { direction, action, proto: None, dport: None, source: None, dest: None, iface: None }
    }

    /// `pvesh create` arguments that add this rule under `path`. Proxmox
    /// puts a new rule first and ignores `--pos` on create (checked on
    /// Proxmox VE 9.3), so callers add a list of rules last to first.
    pub fn create_args(&self, path: &str) -> Vec<String> {
        let mut args: Vec<String> =
            ["create", path, "--type", self.direction, "--action", self.action, "--enable", "1"]
                .map(str::to_owned)
                .into();
        let optional = [("--proto", self.proto.map(str::to_owned)), ("--dport", self.dport.map(str::to_owned))];
        let optional = optional.into_iter().chain([
            ("--source", self.source.clone()),
            ("--dest", self.dest.clone()),
            ("--iface", self.iface.clone()),
        ]);
        for (flag, value) in optional {
            if let Some(value) = value {
                args.extend([flag.to_owned(), value]);
            }
        }
        args
    }

    /// True when `entry`, one rule as `pvesh get` lists it, is this rule
    /// and is enabled.
    fn is(&self, entry: &Value) -> bool {
        let field = |key: &str| entry.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
        let enabled = entry.get("enable").is_some_and(|e| e.as_u64() == Some(1) || e.as_str() == Some("1"));
        enabled
            && field("type") == Some(self.direction)
            && field("action") == Some(self.action)
            && field("proto") == self.proto
            && field("dport") == self.dport
            && field("source") == self.source.as_deref()
            && field("dest") == self.dest.as_deref()
            && field("iface") == self.iface.as_deref()
    }
}

/// Rules of the `proxbox` group, in order. DNS to the configured server is
/// allowed first, in case it is a private address or a node.
pub fn box_rules(dns: &str) -> Vec<Rule> {
    let mut rules = Vec::new();
    for proto in ["udp", "tcp"] {
        rules.push(Rule {
            proto: Some(proto),
            dport: Some("53"),
            dest: Some(dns.to_owned()),
            ..Rule::new("out", "ACCEPT")
        });
    }
    rules.push(Rule { dest: Some(format!("+dc/{NODES_IPSET}")), ..Rule::new("out", "DROP") });
    for range in BLOCKED {
        rules.push(Rule { dest: Some(range.to_owned()), ..Rule::new("out", "DROP") });
    }
    rules.push(Rule::new("out", "ACCEPT"));
    rules
}

/// Rules of the `proxbox-host` group: DHCP from boxes to the node, nothing
/// else from the box subnet.
pub fn host_rules(subnet: &str) -> Vec<Rule> {
    vec![
        Rule { proto: Some("udp"), dport: Some("67"), source: Some(subnet.to_owned()), ..Rule::new("in", "ACCEPT") },
        Rule { source: Some(subnet.to_owned()), ..Rule::new("in", "DROP") },
    ]
}

/// The datacenter rule that makes the nodes drop all IPv6 arriving on the
/// box bridge `vnet`. Source `::/0` limits it to IPv6, so box DHCP, which
/// the `proxbox-host` group handles, is not affected.
pub fn host_ipv6_rule(vnet: &str) -> Rule {
    Rule { source: Some("::/0".to_owned()), iface: Some(vnet.to_owned()), ..Rule::new("in", "DROP") }
}

/// True when `listing`, rules as `pvesh get` lists them, holds `rule`
/// enabled at any position.
pub fn has_rule(listing: &Value, rule: &Rule) -> bool {
    listing.as_array().is_some_and(|items| items.iter().any(|entry| rule.is(entry)))
}

/// True when `listing`, the rules of a group as `pvesh get` lists them, is
/// exactly `rules` in order.
pub fn rules_match(listing: &Value, rules: &[Rule]) -> bool {
    let mut entries: Vec<&Value> = listing.as_array().map(|a| a.iter().collect()).unwrap_or_default();
    entries.sort_by_key(|e| e.get("pos").and_then(Value::as_u64).unwrap_or(u64::MAX));
    entries.len() == rules.len() && entries.iter().zip(rules).all(|(entry, rule)| rule.is(entry))
}

/// True when the datacenter firewall in `cluster.fw` text is on. A missing
/// file, section or option means off, as it does for Proxmox.
pub fn datacenter_enabled(cluster_fw: &str) -> bool {
    let mut in_options = false;
    let mut enabled = false;
    for line in cluster_fw.lines().map(str::trim) {
        if line.starts_with('[') {
            in_options = line.eq_ignore_ascii_case("[OPTIONS]");
        } else if in_options
            && let Some((key, value)) = line.split_once(':')
            && key.trim() == "enable"
        {
            enabled = value.trim() == "1";
        }
    }
    enabled
}

/// The entries of IP set `name` in `cluster.fw` text, without comments.
/// Proxmox writes a section `[IPSET name] # comment` with one address or
/// CIDR per line, `!` in front for an exception.
pub fn ipset_entries(cluster_fw: &str, name: &str) -> Vec<String> {
    let mut inside = false;
    let mut entries = Vec::new();
    for line in cluster_fw.lines() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.starts_with('[') {
            inside = line.strip_prefix("[IPSET ").and_then(|rest| rest.strip_suffix(']')).map(str::trim) == Some(name);
        } else if inside && !line.is_empty() {
            entries.push(line.to_owned());
        }
    }
    entries
}

/// True when `entries` (addresses or CIDRs, as in an IP set) cover
/// `address`: one entry covers it and no exception (`!entry`) does, as
/// Proxmox matches a set.
pub fn ipset_covers(entries: &[String], address: Ipv4Addr) -> bool {
    let covers = |entry: &str| {
        let (net, prefix) = entry.split_once('/').unwrap_or((entry, "32"));
        let (Ok(net), Ok(prefix)) = (net.parse::<Ipv4Addr>(), prefix.parse::<u32>()) else { return false };
        let mask = u32::MAX.checked_shl(32 - prefix.min(32)).unwrap_or(0);
        u32::from(net) & mask == u32::from(address) & mask
    };
    let (exceptions, matches): (Vec<&String>, Vec<&String>) = entries.iter().partition(|e| e.starts_with('!'));
    matches.iter().any(|e| covers(e)) && !exceptions.iter().any(|e| covers(&e[1..]))
}

/// The IPv4 addresses on this node's interfaces, without loopback.
pub fn local_addresses() -> anyhow::Result<BTreeSet<Ipv4Addr>> {
    let interfaces = nix::ifaddrs::getifaddrs()?;
    Ok(interfaces
        .filter_map(|interface| interface.address?.as_sockaddr_in().map(|v4| v4.ip()))
        .filter(|ip| !ip.is_loopback())
        .collect())
}

#[cfg(test)]
mod tests {
    //! Ways the firewall checks could fail, written before these tests:
    //! 1. `enable: 1` under another section, such as a security group
    //!    comment or `[RULES]`, is taken as the datacenter switch;
    //! 2. `enable: 0` after an earlier `enable: 1` is ignored;
    //! 3. a group whose rules are right but out of order, or with one
    //!    disabled, is taken as correct, so `init` never repairs it;
    //! 4. empty strings that `pvesh` returns for unset fields fail the match,
    //!    so `init` rewrites the group on every run;
    //! 5. entries of another IP set, or of a set whose name only starts with
    //!    `proxbox-nodes`, are taken as node addresses, so the service never
    //!    warns about a missing address;
    //! 6. a comment after an entry or after the section header breaks the
    //!    parse, so every address looks missing;
    //! 7. an exception entry (`!address`) counts as covering the address;
    //! 8. a CIDR entry that covers an address is not seen as covering it, or
    //!    a `/0` entry overflows the mask.

    use super::*;
    use serde_json::json;

    #[test]
    fn datacenter_switch_is_read_from_options_only() {
        assert!(datacenter_enabled("[OPTIONS]\n\nenable: 1\npolicy_in: ACCEPT\n"));
        assert!(!datacenter_enabled(""));
        assert!(!datacenter_enabled("[OPTIONS]\npolicy_in: DROP\n[RULES]\nenable: 1\n"));
        assert!(!datacenter_enabled("[group proxbox]\nenable: 1\n"));
        assert!(!datacenter_enabled("[OPTIONS]\nenable: 1\nenable: 0\n"));
    }

    fn listing(rules: &[Rule]) -> Value {
        let entries: Vec<Value> = rules
            .iter()
            .enumerate()
            .map(|(pos, r)| {
                json!({
                    "pos": pos, "type": r.direction, "action": r.action, "enable": 1,
                    "proto": r.proto.unwrap_or(""), "dport": r.dport.unwrap_or(""),
                    "source": r.source.clone().unwrap_or_default(), "dest": r.dest.clone(),
                })
            })
            .collect();
        Value::Array(entries)
    }

    #[test]
    fn group_rules_must_match_in_order_and_enabled() {
        let rules = box_rules("1.1.1.1");
        assert!(rules_match(&listing(&rules), &rules));

        let mut swapped = listing(&rules);
        let items = swapped.as_array_mut().expect("array");
        items.swap(2, 3);
        items[2]["pos"] = json!(2);
        items[3]["pos"] = json!(3);
        assert!(!rules_match(&swapped, &rules));

        let mut disabled = listing(&rules);
        disabled[0]["enable"] = json!(0);
        assert!(!rules_match(&disabled, &rules));

        assert!(!rules_match(&listing(&rules[1..]), &rules));
    }

    #[test]
    fn node_ipset_is_read_from_its_own_section() {
        let fw = "[OPTIONS]\nenable: 1\n\n[IPSET proxbox-nodes] # proxbox: node addresses\n\n\
                  203.0.113.10 # pve1\n!203.0.113.11\n198.51.100.0/24\n\n\
                  [IPSET proxbox-nodes-old]\n192.0.2.1\n\n[IPSET other]\n192.0.2.2\n";
        let entries = ipset_entries(fw, NODES_IPSET);
        assert_eq!(entries, ["203.0.113.10", "!203.0.113.11", "198.51.100.0/24"]);
        let covers = |ip: &str| ipset_covers(&entries, ip.parse().expect("address"));
        assert!(covers("203.0.113.10"));
        assert!(!covers("203.0.113.11"));
        assert!(covers("198.51.100.77"));
        let with_exception = ["198.51.100.0/24".to_owned(), "!198.51.100.7".to_owned()];
        assert!(!ipset_covers(&with_exception, Ipv4Addr::new(198, 51, 100, 7)));
        assert!(ipset_covers(&with_exception, Ipv4Addr::new(198, 51, 100, 8)));
        assert!(!covers("192.0.2.1"));
        assert!(!covers("192.0.2.2"));
        assert!(ipset_covers(&["0.0.0.0/0".to_owned()], Ipv4Addr::new(8, 8, 8, 8)));
        assert!(ipset_entries("[OPTIONS]\nenable: 1\n", NODES_IPSET).is_empty());
    }
}
