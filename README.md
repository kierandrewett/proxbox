# proxbox

Disposable Linux boxes on your own Proxmox VE, for people and AI agents.
Create a box from any container image in seconds, run commands in it, move
files in and out, and let it delete itself when you stop using it.

[Quick start](#quick-start) · [Everyday commands](#everyday-commands) ·
[AI agents (MCP)](#ai-agents-mcp) · [Node setup](docs/nodes.md) ·
[Help](#troubleshooting) · [Design](SPEC.md)

```console
$ proxbox create --name build --cpu 2 --mem 2
Creating box...
Created box krncllxy5q (build) on pve1, VMID 100.
krncllxy5q
$ proxbox exec build -- uname -a
Linux build 7.0.14-32-pve #1 SMP PREEMPT_DYNAMIC PMX 7.0.14-32 (2026-12-02T18:38Z) x86_64 GNU/Linux
$ proxbox delete build
Deleted build.
```

A **box** is an unprivileged Linux container on Proxmox VE, made from an OCI
image such as `debian:trixie`. Boxes are for short jobs: builds, tests,
experiments, and work an AI agent should not do on your own machine.

- **Fast:** a box from a cached image is ready in about 15 seconds.
- **Like a local command:** `exec` streams output, passes your input and
  returns the command's own exit code, with no time limit.
- **Safe file copies:** `push` and `pull` check every file's SHA-256 at both
  ends.
- **Self-cleaning:** a box is deleted after it has been idle for its lease
  (6 hours by default).
- **Isolated:** a box reaches the internet, but not your Proxmox nodes, your
  other boxes or your private networks, and nothing can connect into it.
- **Whole cluster:** log in to any node and use boxes on every node.
- **For agents too:** the same operations are MCP tools, over stdio or HTTP.

proxbox is one binary. On a Proxmox VE node it runs the node service; on any
other machine it is the command-line client. Proxmox provides the users, API
tokens, permissions, certificates, networking and box state, so there is no
extra server, database or agent inside the boxes.

## Quick start

There are two roles. A **Proxmox admin** sets proxbox up once per cluster.
**Users** (people or agents) then need only an API token.

### Admin: set up the cluster (once)

Needs Proxmox VE 9 (Debian 13) and root on each node.

**1. Install the package on every node:**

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
echo net.ipv4.ip_forward=1 > /etc/sysctl.d/90-proxbox.conf && sysctl --system
```

Boxes reach the internet through NAT, which needs IPv4 forwarding.

**2. Set up the cluster, on any one node:**

```sh
proxbox init
```

`init` creates a `proxbox` pool, roles, a service user, a private box network
and two firewall groups. It is safe to run again.

Box isolation needs the datacenter firewall on, which Proxmox has off by
default. `init` stops and explains if it is off; to let it turn the firewall
on, run `proxbox init --enable-firewall`. [Node setup](docs/nodes.md) lists
what `init` changes, its options and the settings file.

**Expected result:** a list of `ok` lines and `proxbox is set up.`

**3. Give a user access:**

```sh
pveum user token add alice@pve laptop --privsep 1
pveum acl modify /pool/proxbox --roles ProxboxUser --users alice@pve --tokens 'alice@pve!laptop'
```

Give the user three things: the node URL (`https://NODE:8009`), the token ID
(`alice@pve!laptop`) and the secret that `pveum` printed.

The `ProxboxUser` role holds only the rights to see and use boxes, so a user
cannot change a box's owner, lease or resources.

### User: install, log in, make a box

**1. Install the client.** On Linux x86-64 (glibc 2.36 or newer, for example
Debian 12, Ubuntu 23.04, Fedora 37 and later):

```sh
curl -fsSL https://kierandrewett.github.io/proxbox/install.sh | sh
```

This installs the latest release to `~/.local/bin` after checking its
SHA-256. On Debian or Ubuntu you can also add the APT repository from step 1
above and run `apt install proxbox`. For other systems, [build from
source](#build-from-source).

**2. Log in:**

```sh
proxbox login https://pve1.example.com:8009
```

| Prompt | What to enter |
| --- | --- |
| Certificate fingerprint | Compare it with Node > System > Certificates in the Proxmox web UI, then answer `y` |
| Proxmox API token ID | `USER@REALM!NAME`, for example `alice@pve!laptop` |
| Token secret | The secret from `pveum user token add` (hidden while you type) |

**Expected result:** `Logged in to node pve1 as alice@pve!laptop (context pve1.example.com).`

The CLI saves the URL, token and certificate fingerprint in
`~/.config/proxbox/config.toml`, readable only by you. Log in to several
clusters and pick one with `--context NAME`.

**3. Make a box and use it:**

```sh
proxbox create --name build --cpu 2 --mem 4 --disk 12 --image docker.io/library/debian:trixie
proxbox exec build -- sh -c 'apt-get update && apt-get install -y make'
proxbox push build ./src.tar.gz /root/
proxbox exec build -- tar -xzf /root/src.tar.gz -C /root
proxbox pull build /root/out.bin ./out.bin
proxbox delete build
```

<details>
<summary>Example output of <code>proxbox list</code></summary>

```text
ID          NAME   NODE  STATUS   AGE  IDLE LEFT  IMAGE
krncllxy5q  build  pve1  running  15s  5h         docker.io/library/debian:trixie
```

</details>

## Everyday commands

Replace `BOX` with a box ID or name.

| Task | Command |
| --- | --- |
| Make a box (prints its ID) | `proxbox create [--name N] [--cpu 2] [--mem 4] [--disk 12] [--image IMAGE]` |
| Make a box on a given node | `proxbox create --node pve2` |
| Keep a box for 30 minutes, 2 hours or 3 days of idle time | `proxbox create --ttl 30m` / `2h` / `3d` |
| Keep a box until you delete it | `proxbox create --keep` |
| List your boxes | `proxbox list` |
| Run a command | `proxbox exec BOX -- COMMAND [ARGS...]` |
| Run as another user, with a time limit | `proxbox exec BOX --user nobody --timeout 60 -- COMMAND` |
| Copy a file into a box | `proxbox push BOX ./file /path/in/box` |
| Copy a file out of a box | `proxbox pull BOX /path/in/box ./file` |
| Delete a box | `proxbox delete BOX` |
| Delete all your boxes | `proxbox sweep` |
| Serve the tools to an MCP client | `proxbox mcp` |

Add `--json` to `create`, `list` and `sweep` for output a script can read.
Data goes to standard output; messages go to standard error.

### Leases

- `create`, `exec`, `push` and `pull` each restart a box's lease.
- A running `exec` keeps the box alive.
- Processes you leave running in the box do not count. For a background
  job, use `--keep` or a longer `--ttl`.
- `list` shows the idle time left.
- `sweep` deletes every box of your token. It asks first at a terminal;
  `--yes` skips the question.

### Commands and files

`exec` runs the command directly, not through a shell. For pipes and
redirects, use `sh -c '...'`.

| Detail | Value |
| --- | --- |
| User | root, unless `--user NAME` or `--user UID` |
| Working directory | `/` |
| Environment | The image's own, plus `HOME`, `USER` and `LOGNAME` |
| Input and output | Your standard input goes to the command; its output comes back on the matching stream |
| Exit code | The command's own; 124 when `--timeout` stopped it; 255 when proxbox could not run it |
| Connection drops | The command is stopped |

`push` and `pull` copy one regular file. The file appears under its final
name only after its SHA-256 matches. Files keep their permission bits.

Paths in the box are absolute; a path that is a directory takes the file
under its own name. A path cannot reach outside the box through `..`,
symlinks or `/proc`.

### Clusters

Log in to any one node. Without `--node`, `create` picks the online node with
the most free memory. Every command reaches a box through the node you logged
in to, which forwards it to the box's node; the two nodes check each other's
Proxmox certificate. Quotas count your boxes on every node.

## AI agents (MCP)

An agent gets the same operations as [MCP](https://modelcontextprotocol.io)
tools. It can do exactly what its Proxmox token can do through the CLI.

| Tool | Does |
| --- | --- |
| `create_box` | Makes a box and waits until it runs. Optional `request_id` makes retries safe. |
| `list_boxes` | Lists the token's boxes on every node. |
| `exec` | Runs a command (`argv`, optional `stdin`, `user`, `timeout_secs`). Returns the exit code, standard output and standard error, keeping the first 1 MiB of each. |
| `push_file` | Writes a file of up to 16 MiB, from text or base64. |
| `pull_file` | Reads a file of up to 16 MiB, as text or base64. |
| `delete_box` | Deletes a box. |
| `sweep_boxes` | Deletes every box of the token; needs `confirm: true`. |

### Local agents: stdio

Log in once with `proxbox login`, then add `proxbox mcp` to the agent. It
uses your saved context and its pinned certificate.

| Client | Setup |
| --- | --- |
| Claude Code | `claude mcp add proxbox -- proxbox mcp` |
| Codex | In `~/.codex/config.toml`: `[mcp_servers.proxbox]` with `command = "proxbox"` and `args = ["mcp"]` |
| Other clients | `{"mcpServers": {"proxbox": {"command": "proxbox", "args": ["mcp"]}}}` |

To give an agent its own token, log in with a separate context
(`proxbox login URL --name agent`) and set `PROXBOX_CONTEXT=agent` in the MCP
server's environment.

### Remote agents and gateways: HTTP

Every node serves the tools at `https://NODE:8009/mcp` (Streamable HTTP,
stateless), so a gateway may send each call to any node. Send the token on
every request:

```text
Authorization: PVEAPIToken=alice@pve!agent=SECRET
```

```sh
claude mcp add --transport http proxbox https://pve1.example.com:8009/mcp \
  --header "Authorization: PVEAPIToken=alice@pve!agent=SECRET"
```

Two things to check for HTTP:

- **Certificate:** HTTP clients check the node certificate as a browser
  does. Give the node a trusted certificate (Proxmox ACME), or add the
  cluster CA from `/etc/pve/pve-root-ca.pem` to the client's trust store.
- **Host name:** against DNS rebinding, `/mcp` answers only to the node's
  own names and addresses. If a gateway or proxy uses another name, add it
  to `mcp_allowed_hosts` in the [settings](docs/nodes.md#settings).

## Scripts and CI

Skip `login` with environment variables:

| Variable | Value |
| --- | --- |
| `PROXBOX_URL` | `https://NODE:8009` |
| `PROXBOX_TOKEN` | `USER@REALM!NAME=SECRET` |
| `PROXBOX_FINGERPRINT` | Optional: the node certificate's SHA-256 fingerprint |
| `PROXBOX_CONTEXT` | Optional: a saved context to use instead |

```sh
ID=$(proxbox create --ttl 1h)
trap 'proxbox delete "$ID"' EXIT
proxbox push "$ID" ./ci.sh /root/
proxbox exec "$ID" -- sh /root/ci.sh
```

## Troubleshooting

| Problem | Next step |
| --- | --- |
| `the node certificate is ..., not the expected ...` | The node has a new certificate (renewal or `pvecm updatecerts`). Check it in the web UI, then run `proxbox login` again. |
| `token ... lacks VM.Audit, VM.Console, Pool.Audit on /pool/proxbox` | Grant the role: `pveum acl modify /pool/proxbox --roles ProxboxUser --tokens 'USER@REALM!NAME'`. |
| `Proxmox rejected the API token` | Check the full token ID and the secret; tokens made with `--privsep 1` need their own ACL entry. |
| `... has 10 boxes; the limit is 10` | Delete a box or ask the admin to raise `max_boxes_per_token`. |
| `the datacenter firewall is off` | The admin turns it on, or runs `proxbox init --enable-firewall`. |
| A box has no internet | On every node: `sysctl net.ipv4.ip_forward` must be `1`. |
| `/mcp` answers `403 Forbidden` | The host name is not the node's own: add it to `mcp_allowed_hosts`. |
| `/mcp` answers `401` | Send `Authorization: PVEAPIToken=USER@REALM!NAME=SECRET` on every request. |
| The service waits for the token and settings | Run `proxbox init` on any node. Read the log with `journalctl -u proxbox`. |

[Report an issue](https://github.com/kierandrewett/proxbox/issues) with the
command, `proxbox --version`, the Proxmox VE version and the error. Remove
token secrets first.

## Build from source

Needs Rust 1.88 or later and a C toolchain with `cmake`.

```sh
git clone https://github.com/kierandrewett/proxbox.git
cd proxbox
cargo install --locked --path crates/proxbox
```

For development: `just check` (format and lints), `just test` (unit tests),
`just deb` (Debian package), and `just e2e` / `just e2e-cluster` for live
runs against test nodes; see [SPEC.md](SPEC.md#testing-strategy).

## License

[GNU Affero General Public License v3.0](LICENSE).
