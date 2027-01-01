# proxbox

Disposable Linux boxes on your own Proxmox VE, for people and AI agents.
Create a box from any container image in seconds, run commands in it, move
files in and out, and let it delete itself when you stop using it.

[Quick start](#quick-start) · [Everyday commands](#everyday-commands) ·
[AI agents (MCP)](#ai-agents-mcp) · [Node setup](docs/nodes.md) ·
[Help](#troubleshooting) · [Design](SPEC.md)

![proxbox in a terminal: create a box, list it, run a command in it, push a file and delete it](docs/cli.svg)

A **box** is an unprivileged Linux container on Proxmox VE, made from an OCI
image such as `debian:trixie`. Boxes are for short jobs: builds, tests,
experiments, and work an AI agent should not do on your own machine.

- **Fast:** a box from a cached image is ready in about 15 seconds.
- **Like a local command:** `exec` streams output, passes your input and
  returns the command's own exit code, with no time limit.
- **Safe file copies:** `push` and `pull` check every file's SHA-256 at both
  ends.
- **Self-cleaning:** a box is deleted after it has been idle for its lease
  (6 hours by default), and 1 day after it was made however much it is used.
- **Isolated:** a box reaches the internet, but not your Proxmox nodes, your
  other boxes or your private networks, and nothing can connect into it.
  See [Box network](#box-network).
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
systemctl disable --now dnsmasq
echo net.ipv4.ip_forward=1 > /etc/sysctl.d/90-proxbox.conf && sysctl --system
```

| Step | Why |
| --- | --- |
| `skopeo` | Proxmox uses it to pull OCI images |
| `dnsmasq`, then `disable --now dnsmasq` | Proxmox SDN starts its own dnsmasq to give boxes addresses; the package's default service would conflict with it |
| `net.ipv4.ip_forward=1` | Lets the node pass box traffic out to the internet; Proxmox has it off by default |

[Box network](#box-network) explains why boxes need these and what to check
first.

**2. Set up the cluster, on any one node:**

```sh
proxbox init
```

`init` creates a `proxbox` pool, roles, a service user, the private box
network and its firewall rules. It is safe to run again. If a node gets its
address from DHCP, run `init` on that node too, so boxes on other nodes
cannot reach it.

Box isolation needs the datacenter firewall on, which Proxmox has off by
default. `init` stops and explains if it is off. To let it turn the firewall
on, run `proxbox init --enable-firewall`.

This changes the whole cluster: existing firewall rules on other guests
start to apply. If no incoming policy is set, `init` sets it to `ACCEPT`, so
traffic to the nodes is not cut off. [Node
setup](docs/nodes.md#the-datacenter-firewall) has the details.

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

**Expected result:** `✓ Logged in to pve1 as alice@pve!laptop`, then the
saved context and the next command to try.

The CLI saves the URL, token and certificate fingerprint in
`~/.config/proxbox/config.toml`, readable only by you. Log in to several
clusters and pick one with `--context NAME`.

**3. Make a box and use it:**

```sh
proxbox create --name build --cpu 2 --mem 4 --disk 12 --image docker.io/library/debian:trixie
proxbox exec build sh -c 'apt-get update && apt-get install -y make'
proxbox push build ./src.tar.gz /root/
proxbox exec build tar -xzf /root/src.tar.gz -C /root
proxbox pull build /root/out.bin ./out.bin
proxbox delete build
```

## Box network

On a standard Proxmox VE install, a container on `vmbr0` joins your local
network: your router gives it an address, and it can reach every machine
there. That is the right default for servers you run, but not for boxes,
which run code that you or an agent do not fully trust.

So boxes do not use `vmbr0`. `proxbox init` creates a separate private
network with the Proxmox SDN feature (software-defined networking, part of
Proxmox VE 9), and the firewall decides what boxes can reach:

```mermaid
flowchart LR
    box["box<br/>10.248.0.x"] --> gw["proxbr0 on the node<br/>gateway 10.248.0.1"]
    gw -- "NAT: leaves with the node's address" --> vmbr0["vmbr0"] --> router["your router"] --> internet["internet"]
    gw -. "dropped by the firewall" .-> lan["your LAN, the nodes,<br/>other boxes, VPNs"]
```

| From a box to | Result | Why |
| --- | --- | --- |
| Public internet (IPv4) | Allowed | Group `proxbox` allows it; the node's NAT sends it out |
| The DNS server set with `--dns` (default `1.1.1.1`) | Allowed | The first rules of group `proxbox`, so a private DNS server works too |
| `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`: your LAN, other boxes | Dropped | Group `proxbox` |
| `100.64.0.0/10` (Tailscale), `169.254.0.0/16` | Dropped | Group `proxbox` |
| Any IPv6 address | Dropped | Group `proxbox`, and a datacenter rule that drops IPv6 arriving on `proxbr0` |
| The node it runs on, at any IPv4 address | Dropped, except DHCP | Group `proxbox-host`, the first datacenter rule |
| Other nodes, at any IPv4 address in IP set `proxbox-nodes`, public ones included | Dropped | Group `proxbox` |
| From anywhere into a box | Dropped | Each box's firewall has incoming policy `DROP`; NAT alone does not do this |

Boxes get IPv4 only. They have no IPv6 network, but the kernel still gives
each box a link-local `fe80::` address, so the firewall drops IPv6 too.

A box's traffic to another node leaves through NAT with its own node's
address, so the other node cannot tell it from normal cluster traffic. Only
the box's own firewall can stop it, so IP set `proxbox-nodes` lists the
addresses of every node.

`init` fills the set with each node's cluster address, the addresses in each
node's network config, and every address on the node where it runs. It only
adds. Addresses from DHCP are not in the network config, so `init` finds
them only on their own node.

When a node's address is not in the set, that node's service logs a warning
at start (`journalctl -u proxbox`). Run `proxbox init` on a node after you
add it or change its addresses.

### What `init` sets up

- SDN zone `proxbox` (type simple, DHCP by dnsmasq, Proxmox IPAM) and VNet
  `proxbr0`. SDN config is cluster-wide, so every node gets the network.
- Subnet `10.248.0.0/24` with gateway `10.248.0.1`, source NAT (SNAT), a DHCP
  range and the DNS server for boxes. `init` then applies the SDN config.
- IP set `proxbox-nodes`, firewall groups `proxbox` (for boxes) and
  `proxbox-host` (for the nodes), and the datacenter rule that drops IPv6
  arriving on `proxbr0`.
- On every box it creates, the service puts the network card on `proxbr0`
  with DHCP, and turns on the box firewall with group `proxbox`, both
  policies `DROP` and the MAC address filter.

### What you set up, and check, before `init`

| On | Do | If you skip it |
| --- | --- | --- |
| Every node | Install `dnsmasq` and disable its default service (step 1) | `init` stops: SDN cannot give boxes addresses |
| Every node | `net.ipv4.ip_forward=1` (step 1) | `init` stops; on a node added later, the service logs a warning and its boxes have no internet |
| Every node | `/etc/network/interfaces` contains `source /etc/network/interfaces.d/*` | `init` stops: SDN writes its bridges there. Nodes upgraded from old Proxmox versions can miss the line. |
| The cluster | The datacenter firewall is on, or run `init --enable-firewall` | `init` stops and `create` refuses: Proxmox ignores box firewall rules while it is off. [Details](docs/nodes.md#the-datacenter-firewall). |
| The cluster | `10.248.0.0/24` is not used by your LAN or VPN | Boxes cannot reach the overlapping addresses. Pick another range with `init --subnet`. |
| The cluster | No unapplied SDN changes (Datacenter > SDN) | `init` stops, so it does not apply someone else's half-finished changes |

To let boxes use a DNS server on your LAN, give its address with `--dns` the
first time you run `init`. Boxes cannot reach other private addresses.
`--subnet` and `--dns` apply only when `init` creates the subnet; later runs
keep the existing one.

Tested on Proxmox VE 9.3 with the default firewall settings.

### Check that it works

```sh
proxbox create --name nettest --ttl 10m
proxbox exec nettest getent hosts deb.debian.org
proxbox exec nettest apt-get update
proxbox exec nettest --timeout 5 bash -c '</dev/tcp/192.168.1.1/80'
proxbox delete nettest
```

- `getent` prints the addresses of `deb.debian.org`: DNS works.
- `apt-get update` downloads package lists: the internet works.
- The `bash` line connects to `192.168.1.1` (use your router's address). It
  exits with `124` after 5 seconds: the firewall dropped it.

## Everyday commands

Replace `BOX` with a box ID or name.

| Task | Command |
| --- | --- |
| Make a box (prints its ID) | `proxbox create [--name N] [--cpu 2] [--mem 4] [--disk 12] [--image IMAGE]` |
| Make a box on a given node | `proxbox create --node pve2` |
| Keep a box for 30 minutes or 2 hours of idle time (at most the maximum box age, 1 day by default) | `proxbox create --ttl 30m` / `2h` |
| Label a box, give it a default user | `proxbox create --label project=web --user dev` |
| List your boxes and your other tokens' boxes, or those with a label | `proxbox list [--label project=web]` |
| See what your boxes use and the nodes | `proxbox info` |
| Run a command | `proxbox exec BOX COMMAND [ARGS...]` |
| Run it in a directory, with variables | `proxbox exec -w /src -e RUST_LOG=debug BOX cargo test` |
| Open a shell in a box | `proxbox shell BOX` |
| Run an interactive program, such as `top` or `vim` | `proxbox exec -it BOX top` |
| Run as another user, with a time limit | `proxbox exec BOX --user nobody --timeout 60 COMMAND` |
| Start a long command in the background | `proxbox exec -d BOX make` (prints a job ID) |
| List, follow and stop background jobs | `proxbox jobs BOX`, `proxbox logs -f BOX JOB`, `proxbox kill BOX JOB` |
| Copy a file or a directory into a box | `proxbox push [-r] BOX ./src /path/in/box` |
| Copy a file or a directory out of a box | `proxbox pull [-r] BOX /path/in/box ./dest` |
| Change CPU and memory, grow the disk | `proxbox resize BOX --cpu 4 --mem 8 --disk 40` |
| Snapshot a box, roll it back | `proxbox snapshot create BOX before`, `proxbox snapshot rollback BOX before` |
| Copy a box into a new one | `proxbox clone BOX [--snapshot before] [--name N]` |
| Delete a box | `proxbox delete BOX` |
| Delete all your boxes, or those with a label | `proxbox sweep [--label project=web]` |
| Serve the tools to an MCP client | `proxbox mcp` (stdio) or `proxbox mcp --listen ADDR` (HTTP) |

Add `--json` to `create`, `list`, `info`, `jobs`, `clone`, `snapshot list`
and `sweep` for output a script can read. Data goes to standard output;
messages go to standard error.

At a terminal, proxbox shows colour, a spinner with the elapsed time, the
step under way (such as pulling an image) and transfer progress. Set
`NO_COLOR=1` to turn colour off. When standard output is not a terminal,
`create` and `clone` print the new box ID there, `exec -d` the job ID and
`sweep` the deleted IDs, so `ID=$(proxbox create)` works.

### Leases

- Every box is deleted after it is idle for its lease time: 6 hours by
  default. No box is exempt.
- Every box is also deleted at the maximum box age, 1 day after it was made
  by default, even while it is in use. Boxes are for one task: make a new box
  for the next one. `proxbox info` shows the node's maximum age.
- `create`, `exec`, `push` and `pull` each restart a box's lease, but never
  past the maximum age.
- A running `exec` or background job keeps the box alive until the maximum
  age.
- Processes you start yourself and leave running in the box do not count;
  start them with `exec -d` instead, or use a longer `--ttl`.
- `list` shows the time left: the idle lease or the maximum age, whichever
  ends first.
- `sweep` deletes every box of your token, or with `--label` only the boxes
  with those labels. It asks first at a terminal; `--yes` skips the question.
  Several people or agents can share one token, so prefer labels.

### Background jobs

`exec -d` starts the command and returns its job ID at once. The box's node
keeps the last 8 MiB of its standard output and of its standard error;
`logs` prints them, and `logs -f` follows the job to its end and exits with
its exit code. `kill` sends SIGTERM to the job's processes, then SIGKILL 2
seconds later. The node forgets a finished job after an hour. A restart of
the node's service ends the output a job keeps; the command itself may go on
in the box.

### Snapshots, clones and resizing

Snapshots and clones of running boxes need storage that can take snapshots,
such as LVM-thin (`local-lvm`) or ZFS; on directory storage they fail.
A rollback restarts the box, so its running commands and jobs end. A clone
is a full copy on the same node. `resize` changes CPU and memory at once;
disks only grow. The node needs the clone and snapshot privileges that
`proxbox init` from 0.7 grants.

A new disk must fit in the real free space of the node's box storage: a
create, clone or disk resize that asks for more fails with HTTP 507
`no_space`. Existing boxes count for what they use, so they can still grow
into their disks and fill the storage; watch its use. Start with a small
disk and grow it with `proxbox resize BOX --disk GB` when needed.

### Commands and files

How `exec` reads its arguments:

- It runs the command directly, not through a shell. For pipes and
  redirects, use `sh -c '...'`.
- Options go before the command: everything from the command on belongs to
  it, as with `docker exec`.
- A `--` before the command is allowed but not needed.
- Your standard input always goes to the command, as `docker exec -i` does.
  `-i` is accepted for that habit.

With `-t`, the command runs on a terminal in the box, as with `docker exec
-t`. You get a prompt, colours, Ctrl-C, and a terminal that follows your
window size. It needs a terminal here, and the node must run proxbox 0.6.0
or later. Output and errors then both arrive on standard output.

`proxbox shell BOX` is `exec -it` with a login shell: bash when the image has
it, else sh. Add `--user NAME` for another user. Closing the window or
losing the connection ends the shell; reattaching is not built yet.

| Detail | Value |
| --- | --- |
| User | root, unless `--user NAME` or `--user UID` |
| Working directory | `/` |
| Environment | The image's own, plus `HOME`, `USER` and `LOGNAME` |
| Input and output | Your standard input goes to the command; its output comes back on the matching stream |
| Exit code | The command's own; 124 when `--timeout` stopped it; 255 when proxbox could not run it |
| Connection drops | The command is stopped |

`push` and `pull` copy one file of any size, or a directory with `-r`, as
`scp -r` does. A file appears under its final name only after its SHA-256
matches, and keeps its permission bits. `push --extract` unpacks a local
`.tar`, `.tar.gz` or `.tar.xz` into a directory in the box.

```sh
proxbox push -r build ./src /root/            # makes /root/src
proxbox push --user dev -p build ./notes.md /home/dev/docs/notes.md
proxbox pull -r build /root/src/target/release ./out
```

Files are read and written as root of the box unless `--user` names another
user; that user then owns what it writes, and the box's own permissions
decide, as for `exec --user`. `-p` makes missing directories. Paths in the
box are absolute; a path that is a directory takes the file under its own
name. A path resolves inside the box, so `..`, symlinks and `/proc` cannot
reach the node.

### Clusters

Log in to any one node. Without `--node`, `create` picks the online node with
the most free memory. Every command reaches a box through the node you logged
in to, which forwards it to the box's node; the two nodes check each other's
Proxmox certificate.

`list` also shows the boxes of your other tokens on the same Proxmox user,
for example an agent's token, with an `OWNER` column. Only the token that
made a box can run commands in it, copy files, change or delete it; other
tokens get HTTP 403 with the owner's name.

## AI agents (MCP)

An agent gets the same operations as [MCP](https://modelcontextprotocol.io)
tools. It can do exactly what its Proxmox token can do through the CLI.
Every tool declares the shape of what it returns (`outputSchema`) and answers
with structured content and the same JSON as text.

| Tool | Does |
| --- | --- |
| `info` | The token, what its boxes use, the nodes' free memory and CPU load, and what boxes cannot do. |
| `create_box` | Makes a box and waits until it runs (`labels`, `user` for a default user). Optional `request_id` makes retries safe; after 45 seconds the call stops and asks for a retry with that ID, so a gateway's time limit never loses a box. |
| `list_boxes` | Lists the boxes of every token of the token's Proxmox user on every node, optionally by `labels`, as `{boxes}` with CPU, memory, disk, labels and `owner`. Only the owner token can use a box. |
| `exec` | Runs `argv`, or `command` as a shell line (`stdin`, `user`, `cwd`, `env`, `timeout_secs`). Waits up to `wait_secs` (45 by default); a command still running then goes on as a job. Keeps 1 MiB of each output stream. |
| `job_output`, `list_jobs`, `kill_job` | Read a job's output from an offset (waiting up to 30 seconds for more), list a box's jobs, stop one. |
| `push_file` | Writes a file from text or base64 (`user`, `parents`, `mode`). Up to 16 MiB a call; larger files go in parts (`upload`, `offset`, `last`, `file_sha256`). `extract` unpacks a tar, tar.gz or tar.xz into a directory. |
| `pull_file` | Reads a file as UTF-8 text or base64 (`encoding`). Up to 16 MiB a call; larger files in ranges (`offset`, `length`, `eof`). `archive` returns a directory as a tar, tar.gz or tar.xz. |
| `resize_box` | Changes CPU and memory, grows the disk. |
| `clone_box` | Makes a new box with a copy of a box's disk, now or at a snapshot. |
| `snapshot_box`, `list_snapshots`, `rollback_box`, `delete_snapshot` | Snapshots of a box. |
| `delete_box` | Deletes a box. |
| `sweep_boxes` | Deletes every box of the token, or those with `labels`; needs `confirm: true`. |

Many gateways stop a tool call after about 60 seconds. `exec` and
`create_box` return before that; long commands go on as jobs.

To leave a tool out, such as `sweep_boxes` when several agents share one
token, start the server with `proxbox mcp --disable-tool sweep_boxes`, or
for `/mcp` on the nodes set `mcp_disabled_tools = ["sweep_boxes"]` in
`/etc/pve/priv/proxbox/config.toml`.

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

### MCP server on another machine

To run the MCP server next to your gateway instead of on a node, use
`proxbox mcp --listen`. It serves the same tools at `http://ADDR/mcp` and
sends each call to a node with the caller's own token, so it stores no
secret:

```sh
PROXBOX_URL=https://pve1.example.com:8009 proxbox mcp --listen 127.0.0.1:8080
```

In a container, listen on `0.0.0.0:8080` inside it, publish no port, and add
the container name with `--allow-host`, so only containers on the same
private network can reach it.

| Setting | Meaning |
| --- | --- |
| `PROXBOX_URL` | The node to use. Without it, the saved context. |
| `PROXBOX_FINGERPRINT` | Optional: pin the node certificate instead of trusting public CAs |
| `--listen ADDR` | Address and port for plain HTTP, for example `127.0.0.1:8080` |
| `--allow-host NAME` | A host name callers use, such as a container name; repeat for more. Loopback and the listen address always work. |

Callers send `Authorization: PVEAPIToken=USER@REALM!NAME=SECRET`. The
server asks the node about the token first, so a missing or rejected token
gets HTTP 401 and a token without the `ProxboxUser` role gets 403. It speaks plain
HTTP, so keep it on loopback or a private network, such as a Docker network
that only the gateway joins.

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
proxbox exec "$ID" sh /root/ci.sh
```

## Upgrading to 0.7

- Install the package on every node, then run `proxbox init` once. It adds
  `VM.Clone`, `VM.Snapshot` and `VM.Snapshot.Rollback` to the service role;
  without them `clone` and `snapshot` fail with a Proxmox permission error.
- Upgrade every node before you use labels or `create --user`. A 0.6 node
  that renews a box's lease writes its description again without them.
- An answer for too many running jobs is now `429` with `"code": "quota"`, not `403`.
- MCP results changed shape: `list_boxes` returns `{"boxes": [...]}`;
  `pull_file` returns `{"encoding", "content", ...}`; `exec` returns
  `exit_code`, `stdout`, `stderr` and, for a command still running, a `job`.

## Troubleshooting

| Problem | Next step |
| --- | --- |
| `the node certificate is ..., not the expected ...` | The node has a new certificate (renewal or `pvecm updatecerts`). Check it in the web UI, then run `proxbox login` again. |
| `token ... lacks VM.Audit, VM.Console, Pool.Audit on /pool/proxbox` | Grant the role: `pveum acl modify /pool/proxbox --roles ProxboxUser --tokens 'USER@REALM!NAME'`. |
| `Proxmox rejected the API token` | Check the full token ID and the secret; tokens made with `--privsep 1` need their own ACL entry. |
| `... has N GB free, so a M GB disk does not fit` | The box storage is nearly full. Delete a box, ask for a smaller disk and grow it later, or add storage. |
| `... is longer than 4d, the longest ttl` or `ttl must be from 1 minute to 1d` | Boxes cannot be kept. Use a `--ttl` no longer than the node's maximum box age (`proxbox info`); each `exec`, `push`, `pull` or `shell` starts the lease again. |
| `clone` or `snapshot`: `Permission check failed (... VM.Clone)` or `VM.Snapshot` | The service role is from before 0.7: run `proxbox init` on any node. |
| `snapshot feature is not available` | The box's storage cannot snapshot (a directory or plain LVM). Use LVM-thin or ZFS for `--rootfs-storage`. |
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
