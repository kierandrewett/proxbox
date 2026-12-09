//! The Proxmox firewall objects that isolate boxes.
//!
//! `proxbox init` creates two datacenter security groups and one datacenter
//! rule:
//!
//! - group `proxbox`, which every box gets: outbound IPv4 internet only,
//!   nothing to private, shared or VPN ranges, so no other box, node or home
//!   network, and no IPv6 at all;
//! - group `proxbox-host`, referenced from the datacenter rules, so the nodes
//!   drop IPv4 traffic from the box subnet on every address they have,
//!   public ones included;
//! - a datacenter rule that drops IPv6 arriving on the box bridge. Boxes have
//!   no IPv6 network, but the kernel gives each box and the node's bridge a
//!   link-local address, and through it a box reached the node's services
//!   (checked on Proxmox VE 9.3). Group rules cannot name an interface, so
//!   this one is a datacenter rule.
//!
//! Proxmox applies guest rules only while the datacenter firewall is on
//! (checked on Proxmox VE 9.3), so the worker refuses to create a box when
//! it is off.

use serde_json::Value;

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
/// allowed first, in case it is a private address.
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

#[cfg(test)]
mod tests {
    //! Ways the firewall checks could fail, written before these tests:
    //! 1. `enable: 1` under another section, such as a security group
    //!    comment or `[RULES]`, is taken as the datacenter switch;
    //! 2. `enable: 0` after an earlier `enable: 1` is ignored;
    //! 3. a group whose rules are right but out of order, or with one
    //!    disabled, is taken as correct, so `init` never repairs it;
    //! 4. empty strings that `pvesh` returns for unset fields fail the match,
    //!    so `init` rewrites the group on every run.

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
}
