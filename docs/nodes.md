# Node setup

This page is for the Proxmox admin. It covers what to install on the nodes,
what `proxbox init` changes, the settings file, upgrades and removal. For the
short version, see the [quick start](../README.md#quick-start).

## Requirements

| Item | Why |
| --- | --- |
| Proxmox VE 9 (Debian 13) on every node | proxbox uses the OCI image pull and SDN of Proxmox VE 9 |
| `skopeo` | Proxmox pulls OCI images with it |
| `dnsmasq` installed, service off | Proxmox SDN runs one dnsmasq per network for box DHCP |
| `net.ipv4.ip_forward=1` on every node | Boxes reach the internet through NAT |
| Datacenter firewall on | Box isolation rules only apply while it is on |
| Port 8009/tcp reachable from users | The proxbox service listens there on every node |

## Install

Run on **every** node, as root:

```sh
curl -fsSL https://kierandrewett.github.io/proxbox/proxbox.gpg -o /usr/share/keyrings/proxbox.gpg
cat > /etc/apt/sources.list.d/proxbox.sources <<'EOF'
Types: deb
URIs: https://kierandrewett.github.io/proxbox
Suites: trixie
Components: main
Signed-By: /usr/share/keyrings/proxbox.gpg
EOF
apt update && apt install proxbox skopeo dnsmasq
systemctl disable --now dnsmasq
echo net.ipv4.ip_forward=1 > /etc/sysctl.d/90-proxbox.conf && sysctl --system
```

The package holds the `proxbox` binary and `proxbox.service`. The service
starts only on Proxmox VE nodes, and waits until `proxbox init` has run on
any node of the cluster.

## `proxbox init`

Run once per cluster, on any node, as root. It is safe to run again: it keeps
what already exists and fixes what is missing.

| It creates | Purpose |
| --- | --- |
| Pool `proxbox` | Holds every box |
| Role `ProxboxUser` | `VM.Audit`, `VM.Console`, `Pool.Audit`: all a user needs |
| User `proxbox@pve` and its API token | The only identity that creates and deletes boxes |
| Role `ProxboxService` | The service token's rights, on the pool, the storages, the box network and the nodes |
| SDN zone `proxbox`, VNet `proxbr0` | A private box network with NAT and DHCP |
| Firewall group `proxbox` | Every box gets it: IPv4 internet out, nothing to the nodes or to private, shared, VPN or link-local ranges, no IPv6, nothing in |
| Firewall IP set `proxbox-nodes` | Every node's IPv4 addresses, so boxes cannot reach other nodes, public addresses included |
| Firewall group `proxbox-host`, as the first datacenter rule | Nodes drop IPv4 traffic from the box network, except DHCP |
| Datacenter rule on `proxbr0` | Nodes drop IPv6 arriving on the box network |
| `/etc/pve/priv/proxbox/` | The service token and the settings, shared by every node; only root can read it |

| Option | Default | Meaning |
| --- | --- | --- |
| `--rootfs-storage` | `local-lvm` | Storage for box root disks; they mount with `discard`, so deleted files free thin storage at once |
| `--image-storage` | `local` | File storage for pulled OCI images |
| `--subnet` | `10.248.0.0/24` | The box network, with NAT to the outside |
| `--dns` | `1.1.1.1` | DNS server that DHCP gives to boxes |
| `--enable-firewall` | off | Turn the datacenter firewall on if it is off |

### The datacenter firewall

Proxmox applies a guest's firewall rules only while the datacenter firewall
is on, and it is off by default. Turning it on changes the whole cluster:
with no incoming policy set, Proxmox drops traffic to the nodes that no rule
allows, and firewall rules that other guests already have start to apply.
So `init` stops and explains when it is off.

- Turn it on yourself under **Datacenter > Firewall > Options**, then run
  `init` again, or
- run `proxbox init --enable-firewall`, which turns it on and sets the
  incoming policy to `ACCEPT` if none is set, so traffic to the nodes is
  filtered as before.

`create` refuses to make a box while the firewall is off.

## Settings

`/etc/pve/priv/proxbox/config.toml` holds the settings for the whole
cluster. `init` writes it. After you change it, restart the service on every
node: `systemctl restart proxbox`.

| Key | Default | Meaning |
| --- | --- | --- |
| `listen` | `[::]:8009` | Address and port of the service |
| `rootfs_storage` | `local-lvm` | Storage for box root disks |
| `image_storage` | `local` | Storage for pulled images |
| `zone`, `vnet` | `proxbox`, `proxbr0` | The box network |
| `default_image` | `docker.io/library/debian:trixie` | Image when `create` names none |
| `default_ttl_secs` | `21600` (6 hours) | Idle lease when `create` names none |
| `max_cpu`, `max_mem_gb`, `max_disk_gb` | `16`, `64`, `200` | Largest box one request may ask for |
| `max_boxes_per_token` | `10` | Most boxes one API token may have at once, on all nodes |
| `max_mem_gb_per_token` | `64` | Most memory all of one token's boxes may have together |
| `mcp_allowed_hosts` | empty | Extra host names `/mcp` answers to, such as a gateway or reverse proxy |

`/mcp` already answers to each node's name, the addresses on its interfaces,
the names `/etc/hosts` gives those addresses, and loopback.

## Certificates

The service uses the node's Proxmox certificate: the custom or ACME one if
set, else the one the cluster CA signed. Users trust it the same way they
trust the web UI.

When it changes (an ACME renewal or `pvecm updatecerts`), the service
restarts itself within a minute to load it. Users whose CLI pinned the old
certificate run `proxbox login` again, unless the new certificate is publicly
trusted for the same host name.

## Clusters

Install the package on every node; run `init` on one. Nodes installed later
pick up the token and settings on their own. A request for a box on another
node is forwarded there; nodes check each other's certificate against the
list in `/etc/pve`. Quotas and the create lock are cluster-wide.

## Upgrades and logs

Upgrade with `apt update && apt upgrade` on each node; the service restarts
with the new version. Then run `proxbox init` again on one node, so the
cluster gets any new firewall rules, and also on every node that gets an
address from DHCP: `init` sees those addresses only on their own node. Read
the service log with `journalctl -u proxbox`.

After you add a node or change a node's addresses, run `proxbox init` on
that node. If you skip it, the node's service logs at start that its
addresses are not in IP set `proxbox-nodes`, and boxes on other nodes can
reach those addresses.

## Removal

`apt remove proxbox` stops and removes the service on that node. Boxes and
the cluster-wide setup (pool, roles, service user, network, firewall groups,
IP set, the two proxbox datacenter firewall rules and
`/etc/pve/priv/proxbox/`) stay, because other nodes may still use them.
Delete boxes first with `proxbox sweep` or from the web UI, then remove the
rest by hand when no node runs proxbox.
