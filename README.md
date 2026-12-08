# proxbox

Disposable Linux boxes on your own Proxmox VE nodes, for people and AI agents.

```sh
proxbox create --cpu 2 --mem 4     # prints a box ID
proxbox exec ID -- uname -a
proxbox push ID ./build.sh /root/
proxbox delete ID
```

proxbox is one binary in one Debian package. On a Proxmox VE node it runs the
node service; on any other machine it is the command-line client. Proxmox
itself provides users, API tokens, permissions, certificates, networking,
image pulls and box state, so there is no separate server, database or agent
inside the boxes.

Status: early. Box create, list, delete, exec, push and pull work on one node
or across a cluster, from the CLI or an MCP client, with idle reaping,
`sweep`, quotas and firewall isolation. `shell` comes next; see
[SPEC.md](SPEC.md).

---

## Install on Proxmox VE nodes

Requires Proxmox VE 9 (Debian 13). Run on every node as root:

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
systemctl disable --now dnsmasq   # Proxmox SDN starts its own dnsmasq per network
# Boxes reach the internet through NAT, which needs IPv4 forwarding.
echo net.ipv4.ip_forward=1 > /etc/sysctl.d/90-proxbox.conf && sysctl --system
```

Then, once per cluster, on any one node:

```sh
proxbox init
```

`init` creates, and on later runs keeps:

| Item | Purpose |
| --- | --- |
| pool `proxbox` | holds every box |
| role `ProxboxUser` | `VM.Audit`, `VM.Console`, `Pool.Audit`: what a user needs |
| user `proxbox@pve` and its token | the only identity that creates and deletes boxes |
| role `ProxboxService` | the service token's permissions, on the pool, storages, network and nodes |
| SDN zone `proxbox`, VNet `proxbr0` | private box network with NAT and DHCP |
| firewall group `proxbox` | every box gets it: outbound internet only, nothing to private, VPN or link-local ranges |
| firewall group `proxbox-host`, first datacenter rule | nodes drop traffic from boxes, except DHCP |
| `/etc/pve/priv/proxbox/` | service token and settings, shared by all cluster nodes |

Options: `--rootfs-storage` (default `local-lvm`), `--image-storage` (default
`local`), `--subnet` (default `10.248.0.0/24`), `--dns` (default `1.1.1.1`).

Box isolation needs the datacenter firewall on, and Proxmox has it off by
default. `init` stops if it is off, because turning it on changes the whole
cluster: with no incoming policy set, Proxmox drops traffic to the nodes that
no rule allows, and firewall rules other guests already have start to apply.
Turn it on under Datacenter > Firewall > Options, or run `proxbox init
--enable-firewall`, which also sets the incoming policy to ACCEPT if none is
set. `create` refuses to make a box while the firewall is off.

Quotas and limits are in `/etc/pve/priv/proxbox/config.toml`; restart
`proxbox.service` on each node after changing it. The defaults allow 10 boxes
and 64 GB of memory per API token (`max_boxes_per_token`,
`max_mem_gb_per_token`). `mcp_allowed_hosts` lists extra host names `/mcp`
answers to, such as a gateway or reverse proxy name (see [MCP](#mcp)).

## Give a user access

Create a Proxmox API token for the user, then grant the role on the pool:

```sh
pveum user token add alice@pve laptop --privsep 1
pveum acl modify /pool/proxbox --roles ProxboxUser --users alice@pve --tokens 'alice@pve!laptop'
```

Users get no right to edit container settings, so they cannot change a box's
owner or lease.

## Use

```sh
proxbox login https://node1.example.com:8009
proxbox create --name build --cpu 4 --mem 8 --disk 20 --image docker.io/library/debian:trixie
proxbox list
proxbox exec build -- sh -c 'apt-get update && apt-get install -y make'
proxbox push build ./src.tar.gz /root/
proxbox pull build /root/out.bin ./out.bin
proxbox delete build
proxbox sweep                     # delete all your boxes
```

A box is deleted after it has been idle for its lease: 6 hours unless
`create --ttl 30m|2h|3d` says otherwise, or never with `create --keep`. Every
`create`, `exec`, `push` and `pull` restarts the lease, and a running `exec`
keeps the box. Processes you leave running in the box do not count. `list`
shows the idle time left. `sweep` deletes every box of your API token and asks
first at a terminal; `--yes` skips the question.

Boxes reach the internet but not the Proxmox nodes, other boxes, or private,
VPN and link-local addresses, and nothing can connect into a box.

In a cluster, log in to any one node. `create` puts the box on
`--node NAME`, or else on the online node with the most free memory. Every
command reaches a box through the node you logged in to: that node forwards
the request to the box's node, and each end checks the other's Proxmox node
certificate. Quotas count a token's boxes on every node.

`exec` runs the command directly, not through a shell, as root unless
`--user NAME|UID` says otherwise, in `/`, with the image's environment plus
`HOME`, `USER` and `LOGNAME`. Your standard input goes to the command and its
output comes back on the matching stream. The exit code is the command's own,
124 when `--timeout SECONDS` stopped it, or 255 when proxbox could not run
it. If the connection drops, the command is stopped, with the processes it
started that stay in its process group.

`push` and `pull` copy one regular file and check its SHA-256 at both ends;
the file appears under its final name only after the check passes. Paths in
the box are absolute; a path that is a directory takes the file under its
own name. Files are written as the box's root user, keep their permission
bits, and cannot reach outside the box through `..`, symlinks or `/proc`.

`login` shows the node certificate's SHA-256 fingerprint for you to compare
with the one in the Proxmox web UI, then saves it. From then on the CLI
trusts that exact certificate, or a certificate for the same host name that a
public CA signed, so a node that renews an ACME certificate keeps working. In
scripts, set `PROXBOX_URL`, `PROXBOX_TOKEN` and optionally
`PROXBOX_FINGERPRINT` instead.

## MCP

AI agents use the same operations as MCP tools: `create_box`, `list_boxes`,
`exec`, `push_file`, `pull_file`, `delete_box` and `sweep_boxes` (which needs
`confirm: true`). `exec` returns the exit code with standard output and
standard error, keeping the first 1 MiB of each; `push_file` and
`pull_file` move files of up to 16 MiB as text or base64.

Two ways in:

- **stdio:** `proxbox mcp` serves the tools to a local MCP client, with the
  current context from `proxbox login`.
- **HTTP:** every node serves them at `https://NODE:8009/mcp` (Streamable
  HTTP, stateless). Send the user's token on each request as
  `Authorization: PVEAPIToken=USER@REALM!NAME=SECRET`; the tools can do
  exactly what that token can do through the CLI. Any node reaches boxes on
  every node.

To stop DNS rebinding, `/mcp` answers only to the node's own names and
addresses: its node name, the names `/etc/hosts` gives its addresses, and
the addresses themselves. Add other names, such as a gateway's, to
`mcp_allowed_hosts` in the settings.

## Build

```sh
just check   # fmt and clippy
just test    # unit tests
just deb     # Debian package in target/debian/
```

Licence: AGPL-3.0.
