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

Status: early. Box create, list, delete, exec, push and pull work. Idle
reaping, multi-node forwarding and MCP come next; see [SPEC.md](SPEC.md).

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
| `/etc/pve/priv/proxbox/` | service token and settings, shared by all cluster nodes |

Options: `--rootfs-storage` (default `local-lvm`), `--image-storage` (default
`local`), `--subnet` (default `10.248.0.0/24`), `--dns` (default `1.1.1.1`).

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
```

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

## Build

```sh
just check   # fmt and clippy
just test    # unit tests
just deb     # Debian package in target/debian/
```

Licence: AGPL-3.0.
